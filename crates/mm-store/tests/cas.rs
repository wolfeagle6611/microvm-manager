//! CAS 行为测试。需要真 Postgres：
//!
//! ```sh
//! MM_TEST_DATABASE_URL=postgres://localhost/mm_test cargo test -p mm-store -- --ignored
//! ```

const NOW: u64 = 1_700_000_000_000;

use mm_core::{
    Epoch, MachineEvent, MachineId, MachineState, NodeId, SandboxClass, Spec, TenantId, WorkerId,
    WorkspaceId,
};
use mm_store::{NewMachine, Store, StoreError};

fn dsn() -> String {
    std::env::var("MM_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/mm_test".to_owned())
}

async fn store() -> Store {
    let store = Store::connect(&dsn()).await.expect("connect");
    store.migrate().await.expect("migrate");
    store
}

/// 每个测试用独立的 id，避免共享数据库时互相干扰。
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

fn ws() -> WorkspaceId {
    WorkspaceId::parse(&unique("ws")).expect("valid")
}

fn machine() -> MachineId {
    MachineId::parse(&unique("m")).expect("valid")
}

fn node() -> NodeId {
    NodeId::parse("n-1").expect("valid")
}

fn worker() -> WorkerId {
    WorkerId::parse(&unique("w")).expect("valid")
}

async fn new_workspace(store: &Store) -> WorkspaceId {
    let id = ws();
    let tenant = TenantId::parse("t-1").expect("valid");
    store
        .create_workspace(&id, &tenant, Spec::new(1, 1024).expect("valid"), SandboxClass::Firecracker)
        .await
        .expect("create");
    id
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn grant_lease_bumps_epoch_and_creates_pending_machine() {
    let store = store().await;
    let ws = new_workspace(&store).await;
    let m = machine();

    let epoch = store
        .grant_lease(
            &ws,
            Epoch::initial(),
            NewMachine {
                id: &m,
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await
        .expect("grant");

    assert_eq!(epoch.get(), 2);
    assert_eq!(store.epoch_of(&ws).await.expect("epoch").get(), 2);

    let t = store
        .apply_transition(&m, 1, MachineEvent::Begin, NOW)
        .await
        .expect("begin");
    assert_eq!(t, mm_store::Transition { state: MachineState::Starting, version: 2 });
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn only_one_concurrent_grant_wins() {
    let store = store().await;
    let ws = new_workspace(&store).await;

    let attempt = |id: MachineId| {
        let store = &store;
        let ws = ws.clone();
        async move {
            store
                .grant_lease(
                    &ws,
                    Epoch::initial(),
                    NewMachine {
                        id: &id,
                        node_id: &node(),
                        worker_id: &worker(),
                        lease_expires_at_ms: u64::MAX / 2,
                    },
                )
                .await
        }
    };

    let (a, b) = tokio::join!(attempt(machine()), attempt(machine()));
    let winners = [&a, &b].iter().filter(|r| r.is_ok()).count();
    assert_eq!(winners, 1, "exactly one grant must win: {a:?} {b:?}");

    let loser = if a.is_err() { a } else { b };
    assert!(matches!(loser, Err(StoreError::EpochConflict { .. })));
    assert_eq!(store.epoch_of(&ws).await.expect("epoch").get(), 2);
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn second_active_machine_for_same_workspace_is_rejected() {
    let store = store().await;
    let ws = new_workspace(&store).await;

    // 第一次授予成功。
    store
        .grant_lease(
            &ws,
            Epoch::initial(),
            NewMachine {
                id: &machine(),
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await
        .expect("first grant");

    // 第二次用旧 Epoch 授予必须失败。
    let second = store
        .grant_lease(
            &ws,
            Epoch::initial(),
            NewMachine {
                id: &machine(),
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await;
    assert!(matches!(second, Err(StoreError::EpochConflict { .. })));
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn stale_version_transition_is_rejected() {
    let store = store().await;
    let ws = new_workspace(&store).await;
    let m = machine();

    store
        .grant_lease(
            &ws,
            Epoch::initial(),
            NewMachine {
                id: &m,
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await
        .expect("grant");

    store
        .apply_transition(&m, 1, MachineEvent::Begin, NOW)
        .await
        .expect("first wins");

    let stale = store.apply_transition(&m, 1, MachineEvent::Begin, NOW).await;
    assert!(
        matches!(stale, Err(StoreError::VersionConflict { actual: 2, expected: 1, .. })),
        "stale write must be rejected: {stale:?}"
    );
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn illegal_transition_is_rejected_by_domain_rule() {
    let store = store().await;
    let ws = new_workspace(&store).await;
    let m = machine();

    store
        .grant_lease(
            &ws,
            Epoch::initial(),
            NewMachine {
                id: &m,
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await
        .expect("grant");

    // Pending 不能直接 Ready。
    let err = store
        .apply_transition(&m, 1, MachineEvent::Ready, NOW)
        .await
        .expect_err("must reject");
    assert!(matches!(err, StoreError::IllegalTransition(_)));
    // 版本没被吃掉，后续合法迁移仍可执行。
    store
        .apply_transition(&m, 1, MachineEvent::Begin, NOW)
        .await
        .expect("version still valid");
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn grant_is_refused_while_a_machine_is_still_active() {
    let store = store().await;
    let ws = new_workspace(&store).await;

    store
        .grant_lease(
            &ws,
            Epoch::initial(),
            NewMachine {
                id: &machine(),
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await
        .expect("first grant");

    // 第二次用「当前」Epoch 授予。Epoch 对得上，但已有活着的 Machine。
    let current = store.epoch_of(&ws).await.expect("epoch");
    let second = store
        .grant_lease(
            &ws,
            current,
            NewMachine {
                id: &machine(),
                node_id: &node(),
                worker_id: &worker(),
                lease_expires_at_ms: u64::MAX / 2,
            },
        )
        .await;

    assert!(
        matches!(second, Err(StoreError::EpochConflict { .. })),
        "有活跃 Machine 时不得再授予：{second:?}"
    );
    assert_eq!(store.epoch_of(&ws).await.expect("epoch"), current, "Epoch 不得被白白顶高");
}
