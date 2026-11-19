//! 组提交与 Ignore Path 的行为。全部用内存对象存储，不需要数据库。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use mm_broker::{decode_tree, Broker, BrokerConfig, BrokerError, WriteOutcome};
use mm_core::{Epoch, WorkspaceId};
use mm_objectstore::memory::MemoryStore;
use mm_objectstore::{ObjectStore, WorkspaceStore, CHUNK_MAX_BYTES};

fn workspace() -> WorkspaceId {
    WorkspaceId::parse("ws-broker").expect("valid")
}

fn clock_at(start: u64) -> (Arc<AtomicU64>, impl Fn() -> u64 + Send + Sync + 'static) {
    let now = Arc::new(AtomicU64::new(start));
    let handle = now.clone();
    (now, move || handle.load(Ordering::Relaxed))
}

fn plane_pair() -> (MemoryStore, WorkspaceStore<MemoryStore>) {
    let store = MemoryStore::new();
    (
        store.clone(),
        WorkspaceStore::new(store),
    )
}

async fn open_broker(
    config: BrokerConfig,
) -> (MemoryStore, WorkspaceStore<MemoryStore>, Broker<MemoryStore>) {
    let (store, plane) = plane_pair();
    let (_handle, read) = clock_at(1_000);
    let broker = Broker::open(plane, config, Epoch::initial(), read)
        .await
        .expect("open");
    let plane = WorkspaceStore::new(store.clone());
    (store, plane, broker)
}

/// 从对象存储侧把一份文件读回来：HEAD → tree → manifest → blk。
async fn read_file(
    store: &MemoryStore,
    plane: &WorkspaceStore<MemoryStore>,
    workspace: &WorkspaceId,
    path: &str,
) -> Vec<u8> {
    let head = plane.load_head(workspace).await.expect("load").expect("head");
    let tree = store
        .get(&WorkspaceStore::<MemoryStore>::tree_key(workspace, head.head.generation))
        .await
        .expect("tree")
        .expect("tree body");
    let manifest = decode_tree(&tree.body)
        .get(path)
        .unwrap_or_else(|| panic!("{path} 不在 tree 里"))
        .to_owned();
    let chunks = plane.get_manifest(&manifest).await.expect("manifest");
    let mut out = Vec::new();
    for chunk in chunks {
        let stored = store
            .get(&WorkspaceStore::<MemoryStore>::block_key(&chunk))
            .await
            .expect("blk")
            .expect("blk body");
        out.extend_from_slice(&stored.body);
    }
    out
}

#[tokio::test]
async fn fsync_publishes_one_generation_with_both_files() {
    let (store, plane, broker) = open_broker(BrokerConfig::new(workspace())).await;

    broker.write("/a.txt", 0, b"alpha").await.expect("write a");
    broker.write("/b.txt", 0, b"beta").await.expect("write b");
    assert_eq!(broker.pending_bytes(), 9, "两笔都在脏页表里");

    let summary = broker.fsync().await.expect("fsync").expect("commit");
    assert_eq!((summary.generation, summary.paths, summary.bytes), (1, 2, 9));
    assert_eq!(broker.pending_bytes(), 0);

    assert_eq!(read_file(&store, &plane, &workspace(), "/a.txt").await, b"alpha");
    assert_eq!(read_file(&store, &plane, &workspace(), "/b.txt").await, b"beta");
}

#[tokio::test]
async fn flush_and_close_do_not_commit() {
    let (_, plane, broker) = open_broker(BrokerConfig::new(workspace())).await;

    broker.write("/a.txt", 0, b"alpha").await.expect("write");
    broker.flush("/a.txt").expect("flush");
    broker.flush("/a.txt").expect("close");

    assert_eq!(broker.generation(), 0, "flush/close 只是标记");
    assert_eq!(broker.pending_bytes(), 5);
    assert!(
        plane.load_head(&workspace()).await.expect("load").is_none(),
        "不得因为 flush 产生 HEAD"
    );
}

#[tokio::test]
async fn threshold_write_commits_immediately() {
    let mut config = BrokerConfig::new(workspace());
    config.commit_threshold_bytes = 8;
    let (_, _, broker) = open_broker(config).await;

    assert_eq!(
        broker.write("/a.txt", 0, b"12345678").await.expect("write"),
        WriteOutcome::Committed,
        "触达阈值应当立刻提交"
    );
    assert_eq!(broker.generation(), 1);
    assert_eq!(broker.pending_bytes(), 0);
}

#[tokio::test]
async fn pending_limit_is_enforced() {
    let mut config = BrokerConfig::new(workspace());
    config.max_pending_bytes = 4;
    let (_, _, broker) = open_broker(config).await;

    broker.write("/a.txt", 0, b"1234").await.expect("first fits");
    let error = broker.write("/a.txt", 4, b"5").await.expect_err("must reject");
    assert!(
        matches!(error, BrokerError::PendingLimit { limit: 4 }),
        "{error:?}"
    );
}

#[tokio::test]
async fn ignore_path_never_enters_the_tree() {
    let mut config = BrokerConfig::new(workspace());
    config.ignore_prefixes = vec!["/workspace/node_modules".to_owned()];
    let (_, plane, broker) = open_broker(config).await;

    assert_eq!(
        broker
            .write("/workspace/node_modules/left-pad/index.js", 0, b"x")
            .await
            .expect("write"),
        WriteOutcome::Ignored
    );
    assert_eq!(broker.pending_bytes(), 0, "Ignore Path 不占脏页");
    assert_eq!(broker.fsync().await.expect("fsync"), None, "没有东西可提交");
    assert!(plane.load_head(&workspace()).await.expect("load").is_none());
}

#[tokio::test]
async fn system_directory_is_read_only() {
    let (_, _, broker) = open_broker(BrokerConfig::new(workspace())).await;
    let error = broker
        .write("/.mm/output/x.log", 0, b"x")
        .await
        .expect_err("must reject");
    assert!(matches!(error, BrokerError::ReadOnly { .. }), "{error:?}");
}

#[tokio::test]
async fn relative_and_escaping_paths_are_rejected() {
    let (_, _, broker) = open_broker(BrokerConfig::new(workspace())).await;
    assert!(matches!(
        broker.write("a.txt", 0, b"x").await.expect_err("relative"),
        BrokerError::RelativePath { .. }
    ));
    assert!(matches!(
        broker
            .write("/a/../../etc/passwd", 0, b"x")
            .await
            .expect_err("escape"),
        BrokerError::PathEscape { .. }
    ));
}

#[tokio::test]
async fn stale_epoch_fences_the_broker() {
    let (store, plane) = plane_pair();
    let (_handle, read) = clock_at(1_000);
    let broker = Broker::open(
        WorkspaceStore::new(store.clone()),
        BrokerConfig::new(workspace()),
        Epoch::initial(),
        read,
    )
    .await
    .expect("open");

    // 先成功提交一次，建立 HEAD（epoch 1）。
    broker.write("/a.txt", 0, b"alpha").await.expect("write");
    broker.fsync().await.expect("fsync").expect("commit");

    // 另一个 Lease 把 HEAD 的 epoch 顶到 2。
    plane
        .bump_epoch(&workspace(), Epoch::initial())
        .await
        .expect("bump");

    // 旧 epoch 的写者必须停写，而且停一次就不再接新写。
    broker.write("/b.txt", 0, b"beta").await.expect("write");
    let error = broker.fsync().await.expect_err("must fence");
    assert!(matches!(error, BrokerError::EpochStale { .. }), "{error:?}");
    assert!(broker.is_fenced());
    assert!(matches!(
        broker.write("/c.txt", 0, b"gamma").await.expect_err("fenced"),
        BrokerError::EpochStale { .. }
    ));
}

#[tokio::test]
async fn background_loop_commits_after_the_interval() {
    let mut config = BrokerConfig::new(workspace());
    config.commit_interval = std::time::Duration::from_millis(20);
    let (now, read) = clock_at(0);
    let store = MemoryStore::new();
    let broker = Broker::open(WorkspaceStore::new(store), config, Epoch::initial(), read)
        .await
        .expect("open");

    broker.write("/a.txt", 0, b"alpha").await.expect("write");
    now.store(20, Ordering::Relaxed);

    broker
        .run(tokio::time::sleep(std::time::Duration::from_millis(120)))
        .await
        .expect("loop");
    assert_eq!(broker.generation(), 1, "后台循环应完成一次提交");
}

#[tokio::test]
async fn large_file_is_chunked_and_reassembles() {
    let (store, plane, broker) = open_broker(BrokerConfig::new(workspace())).await;

    let body = vec![7u8; CHUNK_MAX_BYTES + 1024];
    broker.write("/big.bin", 0, &body).await.expect("write");
    broker.fsync().await.expect("fsync");

    let restored = read_file(&store, &plane, &workspace(), "/big.bin").await;
    assert_eq!(restored.len(), body.len());
    assert_eq!(restored, body);
}
