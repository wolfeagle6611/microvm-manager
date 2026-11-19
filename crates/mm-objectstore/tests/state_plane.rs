//! 状态平面行为。同一套用例跑两个后端：内存与本地文件。
//!
//! ```sh
//! cargo test -p mm-objectstore
//! ```

use mm_core::{Epoch, WorkspaceId};
use mm_objectstore::local_fs::LocalFsStore;
use mm_objectstore::memory::MemoryStore;
use mm_objectstore::{
    CommitError, Head, Hash, ObjectStore, PutOutcome, WorkspaceStore, CHUNK_MAX_BYTES,
};

fn ws() -> WorkspaceId {
    WorkspaceId::parse("ws-1").expect("valid")
}

fn temp_root() -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("mm-objectstore-{nanos}"))
}

/// 两个后端共用的主场景。
async fn state_plane_scenario<S: ObjectStore>(store: S) {
    let plane = WorkspaceStore::new(store);
    let workspace = ws();

    // 1. 还没有 HEAD。
    assert_eq!(plane.load_head(&workspace).await.expect("load"), None);

    // 2. chunk 内容寻址：同内容重复写不报错。
    let first = plane.put_chunk(b"hello").await.expect("chunk");
    let again = plane.put_chunk(b"hello").await.expect("chunk again");
    assert_eq!(first, again);
    assert_eq!(first, Hash::of(b"hello"));

    // 3. 超过 512 KiB 的 chunk 被拒。
    let too_big = vec![0u8; CHUNK_MAX_BYTES + 1];
    assert!(plane.put_chunk(&too_big).await.is_err(), "超限 chunk 必须被拒");

    // 4. manifest 与 tree 也是不可变对象。
    let manifest = plane.put_manifest(&[first]).await.expect("manifest");
    let tree = plane.put_tree(&workspace, 1, b"/a.txt\x00chunk-list").await.expect("tree");
    assert_eq!(tree, Hash::of(b"/a.txt\x00chunk-list"));

    // 5. 首次提交用 If-None-Match，第二次同条件必须冲突。
    let head = Head {
        epoch: Epoch::initial(),
        generation: 1,
        prev_generation: None,
        tree,
    };
    let first_commit = plane.commit(&workspace, None, &head).await.expect("first commit");
    assert_eq!(first_commit.head, head);
    assert!(matches!(
        plane.commit(&workspace, None, &head).await,
        Err(CommitError::Conflict { .. })
    ));

    // 6. 带正确 ETag 可以提交下一代；带过期 ETag 被拒。
    let next = Head {
        generation: 2,
        prev_generation: Some(1),
        ..head
    };
    plane
        .commit(&workspace, Some(&first_commit.etag), &next)
        .await
        .expect("second commit");
    assert!(
        matches!(
            plane.commit(&workspace, Some(&first_commit.etag), &next).await,
            Err(CommitError::Conflict { .. })
        ),
        "旧 ETag 必须被拒"
    );

    // 7. Epoch 递增只改 epoch，不改 generation。
    let bumped = plane
        .bump_epoch(&workspace, Epoch::initial())
        .await
        .expect("bump");
    assert_eq!(bumped.head.epoch.get(), 2);
    assert_eq!(bumped.head.generation, 2, "递增 epoch 不得推进 generation");
    assert_eq!(bumped.head.prev_generation, Some(1));

    // 8. Epoch 不匹配时拒绝，不静默 +1。
    assert!(matches!(
        plane.bump_epoch(&workspace, Epoch::initial()).await,
        Err(CommitError::EpochMismatch { .. })
    ));

    // 9. 没有 HEAD 的 Workspace 无法 bump。
    let other = WorkspaceId::parse("ws-2").expect("valid");
    assert!(matches!(
        plane.bump_epoch(&other, Epoch::initial()).await,
        Err(CommitError::NoHead { .. })
    ));

    // 10. manifest 内容可读回，键是内容哈希。
    let stored = plane
        .get_manifest(&manifest)
        .await
        .expect("manifest readable");
    assert_eq!(stored, vec![first]);
}

#[tokio::test]
async fn memory_backend_behaves_like_the_state_plane() {
    state_plane_scenario(MemoryStore::new()).await;
}

#[tokio::test]
async fn local_fs_backend_behaves_like_the_state_plane() {
    let root = temp_root();
    let store = LocalFsStore::open(&root).expect("open");
    state_plane_scenario(store).await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn local_fs_survives_reopen() {
    let root = temp_root();
    let workspace = ws();
    let tree = {
        let plane = WorkspaceStore::new(LocalFsStore::open(&root).expect("open"));
        let tree = plane.put_tree(&workspace, 1, b"tree-body").await.expect("tree");
        plane
            .commit(
                &workspace,
                None,
                &Head {
                    epoch: Epoch::initial(),
                    generation: 1,
                    prev_generation: None,
                    tree,
                },
            )
            .await
            .expect("commit");
        tree
    };

    // 重新打开：HEAD 与对象都还在，内容逐字节一致。
    let plane = WorkspaceStore::new(LocalFsStore::open(&root).expect("reopen"));
    let restored = plane.load_head(&workspace).await.expect("load").expect("head");
    assert_eq!(restored.head.tree, tree);
    assert_eq!(restored.head.generation, 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stale_writer_is_rejected_on_head() {
    // 阶段二验收第 2 条：伪造旧 epoch 的写者不得提交。
    let root = temp_root();
    let plane = WorkspaceStore::new(LocalFsStore::open(&root).expect("open"));
    let workspace = ws();
    let tree = plane.put_tree(&workspace, 1, b"tree").await.expect("tree");
    let head = Head {
        epoch: Epoch::initial(),
        generation: 1,
        prev_generation: None,
        tree,
    };
    let mine = plane.commit(&workspace, None, &head).await.expect("commit");

    // 另一个写者读到同一个 HEAD，然后先提交。
    let theirs = plane
        .commit(
            &workspace,
            Some(&mine.etag),
            &Head {
                generation: 2,
                ..head
            },
        )
        .await
        .expect("their commit");

    // 我用过期 ETag 提交，必须被拒；库里的 HEAD 仍是对方的。
    assert!(matches!(
        plane
            .commit(
                &workspace,
                Some(&mine.etag),
                &Head {
                    generation: 3,
                    ..head
                },
            )
            .await,
        Err(CommitError::Conflict { .. })
    ));
    let current = plane.load_head(&workspace).await.expect("load").expect("head");
    assert_eq!(current.head.generation, theirs.head.generation);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn put_if_absent_reports_existing_object() {
    let store = MemoryStore::new();
    let key = WorkspaceStore::<MemoryStore>::block_key(&Hash::of(b"x"));
    assert!(matches!(
        store.put_if_absent(&key, b"x").await.expect("put"),
        PutOutcome::Written(_)
    ));
    assert_eq!(
        store.put_if_absent(&key, b"x").await.expect("put again"),
        PutOutcome::AlreadyExists,
        "412 语义：调用方按成功处理"
    );
}
