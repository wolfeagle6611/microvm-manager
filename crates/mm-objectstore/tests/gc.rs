//! GC：从 `HEAD` 与 `prev_generation` 出发的可达性，加上宽限窗口。
//!
//! 关键不变式：被 `HEAD` 引用的一个字节都不删；宽限窗口内的对象即使暂时不可达也不删，
//! 因为在途提交已经写了 `blk` 与 `manifests`，还没写 `HEAD`。

use mm_core::{Epoch, WorkspaceId};
use mm_objectstore::memory::MemoryStore;
use mm_objectstore::{Head, Hash, ObjectStore, WorkspaceStore};

const NOW: u64 = 10_000_000;
const GRACE_MS: u64 = 60_000;

fn ws(raw: &str) -> WorkspaceId {
    WorkspaceId::parse(raw).expect("valid")
}

/// 造一代：写 chunk / manifest / tree，然后条件提交 HEAD。
async fn commit_generation(
    plane: &WorkspaceStore<MemoryStore>,
    generation: u64,
    files: &[(&str, &[u8])],
) -> Head {
    let previous = plane.load_head().await.expect("load");
    let mut entries = std::collections::BTreeMap::new();
    for (path, body) in files {
        let chunk = plane.put_chunk(body).await.expect("chunk");
        let manifest = plane.put_manifest(&[chunk]).await.expect("manifest");
        entries.insert(
            (*path).to_owned(),
            mm_objectstore::TreeEntry {
                manifest,
                size: body.len() as u64,
            },
        );
    }
    let tree_body = mm_objectstore::encode_tree(&entries);
    let tree = plane
        .put_tree(generation, tree_body.as_bytes())
        .await
        .expect("tree");
    let head = Head {
        epoch: Epoch::initial(),
        generation,
        prev_generation: (generation > 1).then(|| generation - 1),
        tree,
    };
    plane
        .commit(previous.as_ref().map(|existing| &existing.etag), &head)
        .await
        .expect("commit");
    head
}

#[tokio::test]
async fn deletes_unreachable_objects_past_grace() {
    let store = MemoryStore::new();
    store.set_now_ms(NOW - GRACE_MS - 1);
    let plane = WorkspaceStore::new(store.clone(), ws("ws-gc"));

    // 第一代只有一个文件，随后被第二代替换掉。
    commit_generation(&plane, 1, &[("/keep.txt", b"old")]).await;
    commit_generation(&plane, 2, &[("/keep.txt", b"new")]).await;

    // 一份从未被引用、且已过宽限的孤儿对象。
    let junk = plane.block_key(&Hash::of(b"orphan"));
    store.put_if_absent(&junk, b"orphan").await.expect("junk");

    let report = plane
        .collect_garbage(NOW, GRACE_MS)
        .await
        .expect("gc");

    assert_eq!(report.deleted, vec![junk], "只有孤儿对象被删");
    assert!(report.kept >= 4, "HEAD / tree / manifest / blk 都要保留");
}

#[tokio::test]
async fn keeps_young_objects_inside_the_grace_window() {
    // 在途提交：对象已写，HEAD 还没写。宽限窗口必须保住它。
    let store = MemoryStore::new();
    store.set_now_ms(NOW);
    let plane = WorkspaceStore::new(store.clone(), ws("ws-inflight"));

    commit_generation(&plane, 1, &[("/a.txt", b"alpha")]).await;
    let inflight = plane.put_chunk(b"still-uploading").await.expect("chunk");

    let report = plane.collect_garbage(NOW, GRACE_MS).await.expect("gc");

    assert!(report.deleted.is_empty(), "宽限窗口内不得删任何东西");
    let key = plane.block_key(&inflight);
    assert!(
        store.get(&key).await.expect("get").is_some(),
        "在途 chunk 必须还在"
    );
}

#[tokio::test]
async fn keeps_previous_generation_blobs() {
    let store = MemoryStore::new();
    store.set_now_ms(NOW - GRACE_MS - 1);
    let plane = WorkspaceStore::new(store.clone(), ws("ws-prev"));

    commit_generation(&plane, 1, &[("/only-in-1.txt", b"gen1")]).await;
    commit_generation(&plane, 2, &[("/only-in-2.txt", b"gen2")]).await;

    let gen1_chunk = plane.block_key(&Hash::of(b"gen1"));
    let report = plane.collect_garbage(NOW, GRACE_MS).await.expect("gc");

    assert!(
        report.deleted.is_empty(),
        "上一代仍被 prev_generation 覆盖：{:?}",
        report.deleted
    );
    assert!(store.get(&gen1_chunk).await.expect("get").is_some());
}

#[tokio::test]
async fn never_deletes_head_even_when_unreachable() {
    let store = MemoryStore::new();
    store.set_now_ms(NOW - GRACE_MS - 1);
    let plane = WorkspaceStore::new(store.clone(), ws("ws-head"));
    commit_generation(&plane, 1, &[("/a.txt", b"alpha")]).await;

    plane.collect_garbage(NOW, GRACE_MS).await.expect("gc");
    assert!(
        store.get(&plane.head_key()).await.expect("get").is_some(),
        "HEAD 是提交点，任何情况下都不删"
    );
}

#[tokio::test]
async fn does_not_touch_another_workspace() {
    let store = MemoryStore::new();
    store.set_now_ms(NOW - GRACE_MS - 1);
    let mine = WorkspaceStore::new(store.clone(), ws("ws-mine"));
    let theirs = WorkspaceStore::new(store.clone(), ws("ws-theirs"));

    commit_generation(&mine, 1, &[("/a.txt", b"alpha")]).await;
    commit_generation(&theirs, 1, &[("/b.txt", b"beta")]).await;

    // 属于对方 Workspace 的孤儿对象。
    let their_junk = theirs.block_key(&Hash::of(b"their-orphan"));
    store
        .put_if_absent(&their_junk, b"their-orphan")
        .await
        .expect("junk");

    let report = mine.collect_garbage(NOW, GRACE_MS).await.expect("gc");

    assert!(report.deleted.is_empty(), "键带 Workspace 前缀，GC 不得越界");
    assert!(store.get(&their_junk).await.expect("get").is_some());
}
