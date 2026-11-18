//! 生命周期端到端测试：真 Postgres + 假驱动。
//!
//! ```sh
//! MM_TEST_DATABASE_URL=postgres://localhost/mm_test cargo test -p mm-controller -- --ignored
//! ```

use std::sync::Arc;

use mm_controller::{Lifecycle, LifecycleError};
use mm_core::{NodeId, SandboxClass, Spec, TenantId, WorkspaceId};
use mm_sandbox::mock::MockDriver;
use mm_sandbox::SandboxError;
use mm_store::Store;

const NOW_MS: u64 = 1_700_000_000_000;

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
        // 每台 fixture 用自己的 Node：sweeper 按节点过滤，否则会扫到别的测试的 Machine。
        let node = NodeId::parse(&unique("node")).expect("valid");
        let lifecycle = Lifecycle::new(
            Store::connect(&dsn()).await.expect("connect"),
            Arc::new(mm_controller::node::SandboxNode::new(driver.clone())),
            node.clone(),
            60_000,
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

    async fn lifecycle_with_drain_timeout(&self, timeout: std::time::Duration) -> Lifecycle {
        Lifecycle::new(
            Store::connect(&dsn()).await.expect("connect"),
            Arc::new(mm_controller::node::SandboxNode::new(self.driver.clone())),
            self.node.clone(),
            60_000,
            "vsock://3",
        )
        .with_drain_timeout(timeout)
    }

    async fn lifecycle_with_ready_budget(&self, budget: std::time::Duration) -> Lifecycle {
        Lifecycle::new(
            Store::connect(&dsn()).await.expect("connect"),
            Arc::new(mm_controller::node::SandboxNode::new(self.driver.clone())),
            self.node.clone(),
            60_000,
            "vsock://3",
        )
        .with_ready_budget(budget)
    }

    async fn epoch(&self) -> u64 {
        self.store.epoch_of(&self.workspace).await.expect("epoch").get()
    }
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn ensure_running_starts_once_and_is_idempotent() {
    let fixture = Fixture::new().await;

    let first = fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("first");
    let second = fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("second");

    assert_eq!(first, second);
    assert_eq!(fixture.driver.start_count(), 1, "第二次不得重复起机");
    assert_eq!(fixture.epoch().await, 2);

    let active = fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("active");
    assert_eq!(active.state, mm_core::MachineState::Ready);
    assert_eq!(active.addr, Some(first.addr));
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn suspend_is_idempotent() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");

    fixture.lifecycle.suspend(&fixture.workspace, NOW_MS).await.expect("first");
    fixture
        .lifecycle
        .suspend(&fixture.workspace, NOW_MS)
        .await
        .expect("second");

    assert_eq!(fixture.driver.stop_count(), 1, "第二次 suspend 不得重复停");
    assert!(fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .is_none());
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn resume_after_suspend_uses_a_new_epoch_and_machine() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");
    let first_machine = fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("active")
        .machine_id;
    fixture.lifecycle.suspend(&fixture.workspace, NOW_MS).await.expect("suspend");

    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("resume");
    let second = fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("active");

    assert_ne!(first_machine, second.machine_id, "resume 必须换一台 Machine");
    assert_eq!(second.epoch.get(), 3);
    assert_eq!(fixture.epoch().await, 3);
    assert_eq!(fixture.driver.start_count(), 2);
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn start_failure_releases_the_active_slot() {
    let fixture = Fixture::new().await;
    fixture.driver.fail_next_start(SandboxError::StartFailed {
        machine_id: "whatever".to_owned(),
        reason: "injected".to_owned(),
    });

    let err = fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect_err("must fail");
    assert!(matches!(err, LifecycleError::Sandbox(_)));
    assert!(
        fixture
            .store
            .active_machine(&fixture.workspace)
            .await
            .expect("query")
            .is_none(),
        "失败的 Machine 必须落终态，不能占住槽位"
    );

    // 失败之后必须还能起来。
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("retry after failure");
    assert_eq!(fixture.driver.start_count(), 2);
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn concurrent_ensure_running_creates_one_machine() {
    let fixture = Fixture::new().await;

    let (a, b) = tokio::join!(
        fixture.lifecycle.ensure_running(&fixture.workspace, NOW_MS),
        fixture.lifecycle.ensure_running(&fixture.workspace, NOW_MS),
    );

    // 两个调用都是幂等的：谁都可以拿到地址，但只能有一台 Machine。
    let a = a.expect("first caller");
    let b = b.expect("second caller");
    assert_eq!(a, b);
    assert_eq!(fixture.driver.start_count(), 1, "只能起一台");
    assert_eq!(fixture.epoch().await, 2, "只能消耗一个 Epoch");
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn suspend_drains_before_stopping() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");

    fixture
        .lifecycle
        .suspend(&fixture.workspace, NOW_MS)
        .await
        .expect("suspend");

    let calls = fixture.driver.call_log();
    let drain_at = calls
        .iter()
        .position(|c| matches!(c, mm_sandbox::mock::Call::Drain(_)))
        .expect("必须 drain");
    let stop_at = calls
        .iter()
        .position(|c| matches!(c, mm_sandbox::mock::Call::Stop(_)))
        .expect("必须 stop");
    assert!(drain_at < stop_at, "drain 必须在 stop 之前：{calls:?}");
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn drain_timeout_refuses_suspend_and_keeps_the_machine() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");

    // drain 要 10 秒，控制面只等 50 毫秒。
    fixture.driver.block_drain(std::time::Duration::from_secs(10));
    let lifecycle = fixture
        .lifecycle_with_drain_timeout(std::time::Duration::from_millis(50))
        .await;

    let error = lifecycle
        .suspend(&fixture.workspace, NOW_MS)
        .await
        .expect_err("必须拒绝 suspend");
    assert!(
        matches!(error, mm_controller::LifecycleError::DrainTimeout { .. }),
        "意外的错误：{error:?}"
    );

    let active = fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .expect("machine must stay");
    assert_eq!(
        active.state,
        mm_core::MachineState::Draining,
        "超时后必须留在 Draining，不能落终态"
    );
    assert_eq!(fixture.driver.stop_count(), 0, "超时不得停机");
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn sweeper_finishes_a_stuck_drain_after_timeout() {
    let fixture = Fixture::new().await;
    fixture
        .lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect("run");

    fixture.driver.block_drain(std::time::Duration::from_secs(10));
    let lifecycle = fixture
        .lifecycle_with_drain_timeout(std::time::Duration::from_millis(50))
        .await;
    lifecycle
        .suspend(&fixture.workspace, NOW_MS)
        .await
        .expect_err("timeout");

    // 存储恢复：sweeper 下一轮重新 drain 并收尾。
    fixture.driver.unblock_drain();
    let report = fixture
        .lifecycle
        .sweep(NOW_MS + 30_001, 30_000, 10)
        .await
        .expect("sweep");

    assert_eq!(report.suspended, 1, "{report:?}");
    assert!(fixture
        .store
        .active_machine(&fixture.workspace)
        .await
        .expect("query")
        .is_none());
}

#[tokio::test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
async fn request_path_never_starts_a_machine_someone_else_is_starting() {
    use mm_core::{Epoch, MachineEvent, MachineId};

    let fixture = Fixture::new().await;

    // 模拟另一个副本赢得 Begin 后崩溃：库里留下 Starting，没人推进。
    let epoch = fixture.store.epoch_of(&fixture.workspace).await.expect("epoch");
    let next = epoch.next().expect("room");
    let machine_id =
        MachineId::parse(&format!("{}-e{}", fixture.workspace, next.get())).expect("valid");
    fixture
        .store
        .grant_lease(
            &fixture.workspace,
            epoch,
            mm_store::NewMachine {
                id: &machine_id,
                node_id: &fixture.node,
                worker_id: &mm_core::WorkerId::parse(machine_id.as_str()).expect("valid"),
                lease_expires_at_ms: NOW_MS + 60_000,
            },
        )
        .await
        .expect("grant");
    fixture
        .store
        .apply_transition(&machine_id, 1, MachineEvent::Begin, NOW_MS)
        .await
        .expect("begin");

    let lifecycle = fixture
        .lifecycle_with_ready_budget(std::time::Duration::from_millis(100))
        .await;
    let error = lifecycle
        .ensure_running(&fixture.workspace, NOW_MS)
        .await
        .expect_err("必须报忙，不得抢着起机");

    assert!(
        matches!(
            error,
            mm_controller::LifecycleError::Busy {
                state: mm_core::MachineState::Starting,
                ..
            }
        ),
        "意外的错误：{error:?}"
    );
    assert_eq!(fixture.driver.start_count(), 0, "启动权在原主人手里");
    assert!(
        Epoch::initial().get() < next.get(),
        "测试自检：Epoch 已递增"
    );
}
