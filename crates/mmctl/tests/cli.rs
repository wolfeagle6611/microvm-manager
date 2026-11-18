//! CLI 行为测试：按用户的方式调用二进制，检查用户看得到的输出。
//!
//! ```sh
//! MM_TEST_DATABASE_URL=postgres://localhost/mm_test cargo test -p mmctl -- --ignored
//! ```

use std::process::{Command, Output};

fn unique(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{nanos}{seq}")
}

/// 一个测试内的多次调用必须共用同一个 Node ID，否则 sweeper 扫不到自己的 Machine。
struct Session {
    node_id: String,
}

impl Session {
    fn new() -> Self {
        Self { node_id: unique("n") }
    }

    fn run(&self, args: &[&str]) -> Output {
        let database = std::env::var("MM_TEST_DATABASE_URL")
            .unwrap_or_else(|_| "postgres://localhost/mm_test".to_owned());
        Command::new(env!("CARGO_BIN_EXE_mmctl"))
            .args(args)
            .env("MM_DATABASE_URL", database)
            .env("MM_NODE_ID", &self.node_id)
            .output()
            .expect("run mmctl")
    }
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "mmctl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn value<'a>(output: &'a str, key: &str) -> &'a str {
    output
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key}= in:\n{output}"))
}

#[test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
fn full_lifecycle_from_the_command_line() {
    let session = Session::new();
    let workspace = unique("ws");
    let tenant = unique("t");

    let created = stdout(&session.run(&[
        "create-workspace",
        "--id",
        &workspace,
        "--tenant",
        &tenant,
        "--spec",
        "2c2g",
    ]));
    assert_eq!(value(&created, "epoch"), "1");

    let before = stdout(&session.run(&["status", &workspace]));
    assert_eq!(value(&before, "machine"), "none");
    assert_eq!(value(&before, "spec"), "2vcpu/2048MiB");

    let started = stdout(&session.run(&["run", &workspace]));
    let addr = value(&started, "addr").to_owned();

    // 第二次 run 不得换地址：地址来自库里的 Ready 记录。
    let again = stdout(&session.run(&["run", &workspace]));
    assert_eq!(value(&again, "addr"), addr);

    let running = stdout(&session.run(&["status", &workspace]));
    assert_eq!(value(&running, "machine_state"), "ready");
    assert_eq!(value(&running, "epoch"), "2");

    // 租约仍有 60 秒，扫到也不该停。
    let swept = stdout(&session.run(&["sweep", "--stall-ms", "0"]));
    assert_eq!(value(&swept, "skipped"), "1");
    assert_eq!(value(&swept, "suspended"), "0");

    stdout(&session.run(&["suspend", &workspace]));
    let after = stdout(&session.run(&["status", &workspace]));
    assert_eq!(value(&after, "machine"), "none");

    // suspend 之后可以重新起来，Epoch 递增。
    stdout(&session.run(&["run", &workspace]));
    let resumed = stdout(&session.run(&["status", &workspace]));
    assert_eq!(value(&resumed, "machine_state"), "ready");
    assert_eq!(value(&resumed, "epoch"), "3");
}

#[test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
fn unknown_tier_is_a_clean_error() {
    let session = Session::new();
    let output = session.run(&[
        "create-workspace",
        "--id",
        &unique("ws"),
        "--tenant",
        &unique("t"),
        "--spec",
        "9c999g",
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown spec tier"), "unexpected stderr: {stderr}");
}

#[test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
fn spec_and_numeric_flags_conflict() {
    let session = Session::new();
    let output = session.run(&[
        "create-workspace",
        "--id",
        &unique("ws"),
        "--tenant",
        &unique("t"),
        "--spec",
        "2c2g",
        "--vcpu",
        "2",
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("不能同时给"), "unexpected stderr: {stderr}");
}

#[test]
#[ignore = "needs MM_TEST_DATABASE_URL"]
fn unknown_workspace_is_a_clean_error() {
    let output = Session::new().run(&["status", &unique("missing")]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("not found"), "unexpected stderr: {stderr}");
}
