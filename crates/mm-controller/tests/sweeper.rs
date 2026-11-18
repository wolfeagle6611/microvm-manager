//! sweeper：停滞的 Machine 必须被续跑或落终态，不能永远占着活跃槽位。
//!
//! ```sh
//! MM_TEST_DATABASE_URL=postgres://localhost/mm_test cargo test -p mm-controller -- --ignored
//! ```

use std::sync::Arc;

use mm_controller::Lifecycle;
use mm_core::{MachineEvent, MachineId, MachineState, NodeId, SandboxClass, Spec, TenantId, WorkspaceId};
use mm_sandbox::mock::MockDriver;
use mm_store::{NewMachine, Store};

const NOW_MS: u64 = 1_700_000_000_000;
const TTL_MS: u64 = 60_000;
const STALL_MS: u64 = 30_000;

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

struct Fixture {
    lifecycle: Lifecycle,
    store: Store,
    driver: Arc<MockDriver>,
    node: NodeId,
    workspace: WorkspaceId,
}

impl Fixture {
    async fn new() -> Self {
        let store = Store::connect(&dsn()).await.expect("connect");
        store.migrate().await.expect("migrate");
        let driver = Arc::new(MockDriver::new());
        let node = NodeId::parse(&unique("n")).expect("valid");
        let lifecycle = Lifecycle::new(
            Store::connect(&dsn()).await.expect("connect"),
            Arc::new(mm_controller::node::SandboxNode::new(driver.clone())),
            node.clone(),
            TTL_MS,
            "vsock://3",
        );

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

        Self {
            lifecycle,
            store,
            driver,
            node,
            workspace,
        }
    }

    /// 模拟"副本抢到 Lease 后立刻崩溃"：库里留下 Pending 的 Machine，没人推进。
    async fn crashed_after_grant(&self) -> MachineId {
        let epoch = self.store.epoch_of(&self.workspace).await.expect("epoch");
        let next = epoch.next().expect("room");
        let machine_id =
            MachineId::parse(&format!("{}-e{}", self.workspace, next.get())).expect("valid");
        let worker_id = mm_core::WorkerId::parse(machine_id.as_str()).expect("valid");
        self.store
            .grant_lease(
                &self.workspace,
                epoch,
                NewMachine {
                    id: &machine_id,
                    node_id: &self.node,
                    worker_id: &worker_id,
                    lease_expires_at_ms: NOW_MS + TTL_MS,
                },
            )
            .await
            .expect("grant");
        machine_id
    }

    async fn state_of(&self) -> Option<MachineState> {
        self.store
            .active_machine(&self.workspace)
            .await
            .expect("query")
            .map(|m| m.state)
    }
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn stuck_pending_is_advanced_to_ready() {
    let fixture = Fixture::new().await;
    let machine = fixture.crashed_after_grant().await;

    let report = fixture
        .lifecycle
        .sweep(NOW_MS + STALL_MS + 1, STALL_MS, 10)
        .await
        .expect("sweep");

    assert_eq!(report.advanced, 1, "必须续跑：{report:?}");
    assert_eq!(fixture.driver.start_count(), 1);
    assert_eq!(fixture.state_of().await, Some(MachineState::Ready));
    assert!(fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("active")
        .addr
        .is_some());
    // version: pending(1) → starting(2) → mounted(3) → ready(4)
    let active = fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("active");
    assert_eq!(active.version, 4);
    assert_eq!(active.machine_id, machine);
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn stuck_starting_is_advanced_to_ready() {
    let fixture = Fixture::new().await;
    let machine = fixture.crashed_after_grant().await;
    fixture
        .store
        .apply_transition(&machine, 1, MachineEvent::Begin, NOW_MS)
        .await
        .expect("begin");

    let report = fixture
        .lifecycle
        .sweep(NOW_MS + STALL_MS + 1, STALL_MS, 10)
        .await
        .expect("sweep");

    assert_eq!(report.advanced, 1, "{report:?}");
    assert_eq!(fixture.state_of().await, Some(MachineState::Ready));
    assert_eq!(fixture.driver.start_count(), 1);
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn ready_with_valid_lease_is_skipped() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");

    let report = fixture
        .lifecycle
        .sweep(NOW_MS + STALL_MS + 1, STALL_MS, 10)
        .await
        .expect("sweep");

    assert_eq!(report.skipped, 1, "{report:?}");
    assert_eq!(fixture.driver.stop_count(), 0, "租约未过期不得停机");
    assert_eq!(fixture.state_of().await, Some(MachineState::Ready));
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn ready_with_expired_lease_is_suspended() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");

    let report = fixture
        .lifecycle
        .sweep(NOW_MS + TTL_MS + 1, 0, 10)
        .await
        .expect("sweep");

    assert_eq!(report.suspended, 1, "{report:?}");
    assert_eq!(fixture.driver.stop_count(), 1);
    assert!(fixture.state_of().await.is_none(), "必须落终态");
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn stuck_draining_is_finished() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");
    let active = fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("active");
    // 模拟"置为 Draining 后崩溃"：状态到了 Draining，停机没发生。
    fixture
        .store
        .apply_transition(&active.machine_id, active.version, MachineEvent::Drain, NOW_MS)
        .await
        .expect("drain");

    let report = fixture
        .lifecycle
        .sweep(NOW_MS + STALL_MS + 1, STALL_MS, 10)
        .await
        .expect("sweep");

    assert_eq!(report.suspended, 1, "{report:?}");
    assert_eq!(fixture.driver.stop_count(), 1);
    assert!(fixture.state_of().await.is_none());
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn sweep_does_not_abort_on_one_failure() {
    let fixture = Fixture::new().await;
    fixture.crashed_after_grant().await;
    fixture.driver.fail_next_start(mm_sandbox::SandboxError::StartFailed {
        machine_id: "injected".to_owned(),
        reason: "injected".to_owned(),
    });

    let report = fixture
        .lifecycle
        .sweep(NOW_MS + STALL_MS + 1, STALL_MS, 10)
        .await
        .expect("sweep must not propagate the driver error");

    assert_eq!(report.failed, 1, "{report:?}");
    assert!(fixture.state_of().await.is_none(), "失败的 Machine 必须落终态");
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn run_sweeper_recovers_a_stuck_machine_without_being_asked() {
    let fixture = Fixture::new().await;
    fixture.crashed_after_grant().await;

    // 间隔 20ms，stall 窗口 0，跑 400ms 后停。人手不介入。
    let report = fixture
        .lifecycle
        .run_sweeper(
            std::time::Duration::from_millis(20),
            0,
            10,
            &|| NOW_MS,
            tokio::time::sleep(std::time::Duration::from_millis(400)),
        )
        .await
        .expect("sweeper must keep running");

    assert!(report.rounds >= 2, "应该扫过好几轮：{report:?}");
    assert_eq!(report.advanced, 1, "只该续跑一次，之后的轮次扫不到它");
    assert_eq!(fixture.state_of().await, Some(MachineState::Ready));
}
