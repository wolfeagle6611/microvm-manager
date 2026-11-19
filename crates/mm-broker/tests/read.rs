//! 读路径：懒读、缺页计量、EIO 映射。
//!
//! §4.4：命令启动前不预取内容；执行中读失败返回 `EIO`；缺页延迟单独计量。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use mm_broker::{Broker, BrokerConfig, BrokerError};
use mm_core::{Epoch, MachineId, WorkspaceId};
use mm_objectstore::memory::MemoryStore;
use mm_objectstore::{ObjectStore, WorkspaceStore, CHUNK_MAX_BYTES};

fn workspace() -> WorkspaceId {
    WorkspaceId::parse("ws-read").expect("valid")
}

fn machine() -> MachineId {
    MachineId::parse("m-read").expect("valid")
}

fn config() -> BrokerConfig {
    BrokerConfig::new(workspace(), machine())
}

fn clock() -> (Arc<AtomicU64>, impl Fn() -> u64 + Send + Sync + 'static) {
    let now = Arc::new(AtomicU64::new(1_000));
    let handle = now.clone();
    (now, move || handle.load(Ordering::Relaxed))
}

async fn open(config: BrokerConfig) -> (MemoryStore, Broker<MemoryStore>) {
    let store = MemoryStore::new();
    let (_handle, read) = clock();
    let broker = Broker::open(
        WorkspaceStore::new(store.clone(), workspace()),
        config,
        Epoch::initial(),
        read,
    )
    .await
    .expect("open");
    (store, broker)
}

#[tokio::test]
async fn reads_dirty_bytes_before_commit() {
    let (_store, broker) = open(config()).await;
    broker.write("/a.txt", 0, b"alpha").await.expect("write");

    assert_eq!(broker.read("/a.txt", 0, 100).await.expect("read"), b"alpha");
    assert_eq!(broker.read("/a.txt", 1, 3).await.expect("read"), b"lph");
    assert_eq!(broker.getattr("/a.txt").await.expect("attr").size, 5);
}

#[tokio::test]
async fn reads_committed_bytes_from_a_fresh_broker() {
    // 证明读路径真的从状态平面取数据，而不是靠内存里的那台 broker。
    let store = MemoryStore::new();
    let (_handle, read) = clock();
    let writer = Broker::open(
        WorkspaceStore::new(store.clone(), workspace()),
        config(),
        Epoch::initial(),
        read,
    )
    .await
    .expect("open writer");
    writer.write("/a.txt", 0, b"committed").await.expect("write");
    writer.fsync().await.expect("fsync").expect("commit");

    let (_handle, read) = clock();
    let reader = Broker::open(
        WorkspaceStore::new(store, workspace()),
        config(),
        Epoch::initial(),
        read,
    )
    .await
    .expect("open reader");

    assert_eq!(
        reader.read("/a.txt", 0, 100).await.expect("read"),
        b"committed",
        "新 broker 必须从对象存储读回"
    );
    assert!(reader.cache_stats().misses >= 1, "首次读必然缺页");
}

#[tokio::test]
async fn partial_read_and_short_read_at_eof() {
    let (store, broker) = open(config()).await;
    broker.write("/a.txt", 0, b"0123456789").await.expect("write");
    broker.fsync().await.expect("fsync");

    let (_handle, read) = clock();
    let reader = Broker::open(
        WorkspaceStore::new(store, workspace()),
        config(),
        Epoch::initial(),
        read,
    )
    .await
    .expect("open reader");

    assert_eq!(reader.read("/a.txt", 2, 3).await.expect("read"), b"234");
    assert_eq!(
        reader.read("/a.txt", 8, 100).await.expect("short read"),
        b"89",
        "越界读要短读，不报错"
    );
    assert_eq!(reader.read("/a.txt", 10, 1).await.expect("eof"), b"");
}

#[tokio::test]
async fn readdir_lists_children_not_grandchildren() {
    let (_store, broker) = open(config()).await;
    broker.write("/a.txt", 0, b"a").await.expect("write");
    broker.write("/dir/b.txt", 0, b"b").await.expect("write");
    broker.write("/dir/sub/c.txt", 0, b"c").await.expect("write");

    assert_eq!(broker.readdir("/").await.expect("root"), vec!["a.txt", "dir"]);
    assert_eq!(
        broker.readdir("/dir").await.expect("dir"),
        vec!["b.txt", "sub"]
    );
    assert_eq!(
        broker.readdir("/dir/sub").await.expect("sub"),
        vec!["c.txt"]
    );
}

#[tokio::test]
async fn getattr_does_not_fetch_chunks() {
    // 大小来自 tree，所以 getattr 不该产生缺页。
    let (store, broker) = open(config()).await;
    let body = vec![9u8; CHUNK_MAX_BYTES + 10];
    broker.write("/big.bin", 0, &body).await.expect("write");
    broker.fsync().await.expect("fsync");

    let (_handle, read) = clock();
    let reader = Broker::open(
        WorkspaceStore::new(store, workspace()),
        config(),
        Epoch::initial(),
        read,
    )
    .await
    .expect("open reader");

    assert_eq!(
        reader.getattr("/big.bin").await.expect("attr").size,
        body.len() as u64
    );
    assert_eq!(
        reader.cache_stats().misses,
        0,
        "getattr 不得读 chunk：{:?}",
        reader.cache_stats()
    );
}

#[tokio::test]
async fn repeated_reads_hit_the_cache() {
    let (store, broker) = open(config()).await;
    broker.write("/a.txt", 0, b"alpha").await.expect("write");
    broker.fsync().await.expect("fsync");

    let (_handle, read) = clock();
    let reader = Broker::open(
        WorkspaceStore::new(store, workspace()),
        config(),
        Epoch::initial(),
        read,
    )
    .await
    .expect("open reader");

    reader.read("/a.txt", 0, 100).await.expect("first");
    let after_first = reader.cache_stats();
    reader.read("/a.txt", 0, 100).await.expect("second");
    let after_second = reader.cache_stats();

    assert_eq!(after_first.misses, 1);
    assert_eq!(after_second.hits, 1, "第二次必须命中缓存");
    assert!(after_second.hit_ratio() > 0.0);
    assert!(after_second.average_fault_ms() >= 0.0);
}

#[tokio::test]
async fn missing_chunk_surfaces_as_an_error() {
    // 对象被外部删掉时，读路径要报错而不是静默返回空数据。
    let (store, broker) = open(config()).await;
    broker.write("/a.txt", 0, b"alpha").await.expect("write");
    broker.fsync().await.expect("fsync");

    let plane = WorkspaceStore::new(store.clone(), workspace());
    let head = plane.load_head().await.expect("load").expect("head");
    let tree = plane
        .get(&plane.tree_key(head.head.generation))
        .await
        .expect("tree")
        .expect("tree body");
    let manifest = mm_objectstore::decode_tree(&tree.body)
        .get("/a.txt")
        .expect("entry")
        .manifest;
    let chunk = plane
        .get_manifest(&manifest)
        .await
        .expect("manifest")
        .remove(0);
    store
        .delete(&plane.block_key(&chunk))
        .await
        .expect("delete chunk");

    let error = broker.read("/a.txt", 0, 100).await.expect_err("must fail");
    assert!(matches!(error, BrokerError::Store(_)), "{error:?}");
}

#[tokio::test]
async fn unknown_path_is_not_found() {
    let (_store, broker) = open(config()).await;
    assert!(matches!(
        broker.read("/nope.txt", 0, 10).await.expect_err("missing"),
        BrokerError::NotFound { .. }
    ));
    assert!(matches!(
        broker.getattr("/nope.txt").await.expect_err("missing"),
        BrokerError::NotFound { .. }
    ));
}
