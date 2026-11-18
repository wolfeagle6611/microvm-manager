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
    workspace: WorkspaceId,
}

impl Fixture {
    async fn new() -> Self {
        let store = Store::connect(&dsn()).await.expect("connect");
        store.migrate().await.expect("migrate");
        let driver = Arc::new(MockDriver::new());
        let lifecycle = Lifecycle::new(
            Store::connect(&dsn()).await.expect("connect"),
            driver.clone(),
            NodeId::parse("n-1").expect("valid"),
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
            workspace,
        }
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
