//! 节点存活判定：注册、心跳、15 秒进宽限、宽限 10 秒判死、递增 Epoch 隔离旧写者。
//!
//! 一个文件只放一个场景测试：`detect_dead_nodes` 是全表扫描，同文件并行会互相污染计数。
//!
//! ```sh
//! MM_TEST_DATABASE_URL=postgres://localhost/mm_test cargo test -p mm-controller -- --ignored
//! ```

use std::sync::Arc;

use mm_controller::Lifecycle;
use mm_core::{NodeId, NodeState, SandboxClass, Spec, TenantId, WorkspaceId};
use mm_sandbox::mock::MockDriver;
use mm_store::Store;

const T0: u64 = 1_700_000_000_000;
const SUSPECT_AFTER_MS: u64 = 15_000;
const GRACE_MS: u64 = 10_000;

fn dsn() -> String {
    std::env::var("MM_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/mm_test".to_owned())
}

fn unique(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos}-{seq}")
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn node_lifecycle_scenario() {
    let store = Store::connect(&dsn()).await.expect("connect");
    store.migrate().await.expect("migrate");
    let driver = Arc::new(MockDriver::new());
    let node = NodeId::parse(&unique("node")).expect("valid");
    let lifecycle = Lifecycle::new(
        Store::connect(&dsn()).await.expect("connect"),
        Arc::new(mm_controller::node::SandboxNode::new(driver.clone())),
        node.clone(),
        60_000,
        "vsock://3",
    );

    // 1. 未注册的节点没有心跳记录。
    assert_eq!(lifecycle.heartbeat(&node, T0).await.expect("hb"), None);

    // 2. 注册幂等，心跳返回"可以接活"。
    assert_eq!(
        lifecycle.register_node(&node, "10.0.0.1:9000", 8, 32_768, T0).await.expect("register"),
        NodeState::Active
    );
    assert_eq!(
        lifecycle.register_node(&node, "10.0.0.1:9000", 8, 32_768, T0).await.expect("re-register"),
        NodeState::Active
    );
    assert_eq!(lifecycle.heartbeat(&node, T0).await.expect("hb"), Some(false));

    // 3. 一台 Ready 的 Machine 落在该节点上。
    let workspace = WorkspaceId::parse(&unique("ws")).expect("valid");
    store
        .create_workspace(
            &workspace,
            &TenantId::parse("t-1").expect("valid"),
            Spec::new(1, 1024).expect("valid"),
            SandboxClass::Firecracker,
        )
        .await
        .expect("create workspace");
    lifecycle
        .ensure_running(&workspace, T0)
        .await
        .expect("run");

    // 4. 心跳新鲜：什么都不动。
    let quiet = lifecycle
        .detect_dead_nodes(T0 + 10_000, SUSPECT_AFTER_MS, GRACE_MS)
        .await
        .expect("detect");
    assert_eq!(
        (quiet.suspected, quiet.declared_dead, quiet.workspaces_fenced),
        (0, 0, 0),
        "{quiet:?}"
    );

    // 5. 超过 15 秒：进宽限，但 Machine 不动。
    let suspect = lifecycle
        .detect_dead_nodes(T0 + 16_000, SUSPECT_AFTER_MS, GRACE_MS)
        .await
        .expect("detect");
    assert_eq!((suspect.suspected, suspect.declared_dead), (1, 0), "{suspect:?}");
    assert_eq!(
        store
            .active_machine(&workspace)
            .await
            .expect("query")
            .expect("machine")
            .state,
        mm_core::MachineState::Ready,
        "宽限期内不得停机"
    );

    // 6. 宽限期内恢复心跳：回到 Active。
    assert_eq!(lifecycle.heartbeat(&node, T0 + 17_000).await.expect("hb"), Some(false));
    let recovered = lifecycle
        .detect_dead_nodes(T0 + 17_000, SUSPECT_AFTER_MS, GRACE_MS)
        .await
        .expect("detect");
    assert_eq!((recovered.suspected, recovered.declared_dead), (0, 0), "{recovered:?}");

    // 7. 再次沉默并超过宽限：判死、Machine 落终态、Epoch 递增。
    let again = lifecycle
        .detect_dead_nodes(T0 + 33_000, SUSPECT_AFTER_MS, GRACE_MS)
        .await
        .expect("detect");
    assert_eq!((again.suspected, again.declared_dead), (1, 0), "{again:?}");

    let dead = lifecycle
        .detect_dead_nodes(T0 + 44_000, SUSPECT_AFTER_MS, GRACE_MS)
        .await
        .expect("detect");
    assert_eq!(
        (dead.declared_dead, dead.machines_failed, dead.workspaces_fenced),
        (1, 1, 1),
        "{dead:?}"
    );
    assert!(store.active_machine(&workspace).await.expect("query").is_none());
    assert_eq!(
        store.epoch_of(&workspace).await.expect("epoch").get(),
        3,
        "死节点上的写者必须被 Epoch 隔离"
    );

    // 8. 槽位已释放：同一个 Workspace 可以在别处重新起来。
    lifecycle
        .ensure_running(&workspace, T0 + 45_000)
        .await
        .expect("resume after node death");
    assert_eq!(store.epoch_of(&workspace).await.expect("epoch").get(), 4);

    // 9. 死节点恢复心跳后回到 Active，随后可被主动下线。
    assert_eq!(
        lifecycle.heartbeat(&node, T0 + 46_000).await.expect("hb"),
        Some(false),
        "死节点重新心跳后应恢复接活"
    );
    assert!(store
        .set_node_state(&node, NodeState::Active, NodeState::Draining)
        .await
        .expect("set draining"));
    assert_eq!(
        lifecycle.heartbeat(&node, T0 + 47_000).await.expect("hb"),
        Some(true),
        "下线中的节点应被告知停止接新机"
    );
    assert_eq!(
        lifecycle.register_node(&node, "10.0.0.1:9000", 8, 32_768, T0 + 48_000).await.expect("register"),
        NodeState::Draining,
        "重新注册不得静默取消下线"
    );
}
