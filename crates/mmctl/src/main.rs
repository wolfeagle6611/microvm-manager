//! 运维 CLI。阶段一只有 mock 驱动，因此可以在没有 KVM 的机器上走通全部路径。
//!
//! 环境变量：
//! - `MM_DATABASE_URL`（默认 `postgres://localhost/mm_test`）
//! - `MM_NODE_ID`（默认 `n-1`）
//! - `MM_LEASE_TTL_MS`（默认 60000）
//!
//! 输出是一行一条 `key=value`，方便肉眼读，也方便脚本断言。

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use mm_controller::Lifecycle;
use mm_core::{NodeId, SandboxClass, Spec, TenantId, WorkspaceId};
use mm_sandbox::{mock::MockDriver, SandboxDriver};
use mm_store::Store;

#[derive(Parser)]
#[command(name = "mmctl", about = "MicroVM Manager 运维 CLI", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 建一个 Workspace。
    CreateWorkspace {
        #[arg(long)]
        id: String,
        #[arg(long)]
        tenant: String,
        /// 档位名，例如 2c2g。与 --vcpu/--mem-mib 二选一。
        #[arg(long)]
        spec: Option<String>,
        #[arg(long)]
        vcpu: Option<u8>,
        #[arg(long)]
        mem_mib: Option<u32>,
        #[arg(long, default_value = "firecracker")]
        class: String,
    },
    /// 保证 Workspace 有一台 Ready 的 Machine。
    Run { workspace: String },
    /// 收回 Machine。
    Suspend { workspace: String },
    /// 续跑停滞的 Machine。
    Sweep {
        #[arg(long, default_value_t = 30_000)]
        stall_ms: u64,
        #[arg(long, default_value_t = 50)]
        limit: i64,
        /// 常驻扫掠，直到 Ctrl-C。
        #[arg(long)]
        watch: bool,
        #[arg(long, default_value_t = 5_000)]
        interval_ms: u64,
    },
    /// 查看 Workspace 与当前 Machine。
    Status { workspace: String },
}

struct Config {
    database_url: String,
    node_id: String,
    lease_ttl_ms: u64,
}

impl Config {
    fn from_env() -> Self {
        let read = |key: &str, default: &str| std::env::var(key).unwrap_or_else(|_| default.to_owned());
        Self {
            database_url: read("MM_DATABASE_URL", "postgres://localhost/mm_test"),
            node_id: read("MM_NODE_ID", "n-1"),
            lease_ttl_ms: read("MM_LEASE_TTL_MS", "60000").parse().unwrap_or(60_000),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::from_env();

    match cli.command {
        Command::CreateWorkspace {
            id,
            tenant,
            spec,
            vcpu,
            mem_mib,
            class,
        } => create_workspace(&config, &id, &tenant, spec, vcpu, mem_mib, &class).await,
        Command::Run { workspace } => run(&config, &workspace).await,
        Command::Suspend { workspace } => suspend(&config, &workspace).await,
        Command::Sweep {
            stall_ms,
            limit,
            watch,
            interval_ms,
        } => {
            if watch {
                watch_sweeper(&config, stall_ms, limit, interval_ms).await
            } else {
                sweep(&config, stall_ms, limit).await
            }
        }
        Command::Status { workspace } => status(&config, &workspace).await,
    }
}

async fn create_workspace(
    config: &Config,
    id: &str,
    tenant: &str,
    tier: Option<String>,
    vcpu: Option<u8>,
    mem_mib: Option<u32>,
    class: &str,
) -> Result<()> {
    let store = open_store(config).await?;
    let workspace = WorkspaceId::parse(id).context("workspace id")?;
    store
        .create_workspace(
            &workspace,
            &TenantId::parse(tenant).context("tenant id")?,
            resolve_spec(tier.as_deref(), vcpu, mem_mib)?,
            SandboxClass::parse(class).ok_or_else(|| anyhow!("unknown sandbox class {class}"))?,
        )
        .await?;
    println!("workspace={workspace}");
    println!("epoch={}", store.epoch_of(&workspace).await?.get());
    Ok(())
}

async fn run(config: &Config, workspace: &str) -> Result<()> {
    let workspace = WorkspaceId::parse(workspace).context("workspace id")?;
    let lifecycle = open_lifecycle(config).await?;
    let endpoint = lifecycle.ensure_running(&workspace, now_ms()).await?;
    println!("workspace={workspace}");
    println!("addr={}", endpoint.addr);
    Ok(())
}

async fn suspend(config: &Config, workspace: &str) -> Result<()> {
    let workspace = WorkspaceId::parse(workspace).context("workspace id")?;
    let lifecycle = open_lifecycle(config).await?;
    lifecycle.suspend(&workspace, now_ms()).await?;
    println!("workspace={workspace}");
    println!("state=suspended");
    Ok(())
}

async fn sweep(config: &Config, stall_ms: u64, limit: i64) -> Result<()> {
    let lifecycle = open_lifecycle(config).await?;
    let report = lifecycle.sweep(now_ms(), stall_ms, limit).await?;
    println!("advanced={}", report.advanced);
    println!("suspended={}", report.suspended);
    println!("failed={}", report.failed);
    println!("skipped={}", report.skipped);
    Ok(())
}

async fn watch_sweeper(config: &Config, stall_ms: u64, limit: i64, interval_ms: u64) -> Result<()> {
    let lifecycle = open_lifecycle(config).await?;
    let stop = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // 没有终端时不要立刻退出，交给外部信号。
            std::future::pending::<()>().await;
        }
    };
    println!("sweeper=running");
    println!("interval_ms={interval_ms}");
    println!("stall_ms={stall_ms}");
    let report = lifecycle
        .run_sweeper(
            std::time::Duration::from_millis(interval_ms),
            stall_ms,
            limit,
            &now_ms,
            stop,
        )
        .await?;
    println!("rounds={}", report.rounds);
    Ok(())
}

async fn status(config: &Config, workspace: &str) -> Result<()> {
    let store = open_store(config).await?;
    let workspace = WorkspaceId::parse(workspace).context("workspace id")?;
    let snapshot = store.workspace(&workspace).await?;
    println!("workspace={workspace}");
    println!("epoch={}", snapshot.epoch.get());
    println!("spec={}vcpu/{}MiB", snapshot.spec.vcpu(), snapshot.spec.mem_mib());
    println!("class={}", snapshot.sandbox_class.as_str());

    match store.active_machine(&workspace).await? {
        Some(active) => {
            println!("machine={}", active.machine_id);
            println!("machine_state={}", active.state);
            println!("machine_version={}", active.version);
            println!(
                "addr={}",
                active
                    .addr
                    .map(|addr| addr.to_string())
                    .unwrap_or_else(|| "-".to_owned())
            );
        }
        None => {
            println!("machine=none");
        }
    }
    Ok(())
}

/// 档位名与数值规格二选一。同时给视为参数错误。
fn resolve_spec(tier: Option<&str>, vcpu: Option<u8>, mem_mib: Option<u32>) -> Result<Spec> {
    match (tier, vcpu, mem_mib) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            Err(anyhow!("--spec 与 --vcpu/--mem-mib 不能同时给"))
        }
        (Some(name), None, None) => Ok(Spec::from_tier(name)?),
        (None, vcpu, mem_mib) => Ok(Spec::new(vcpu.unwrap_or(1), mem_mib.unwrap_or(1024))?),
    }
}

async fn open_store(config: &Config) -> Result<Store> {
    let store = Store::connect(&config.database_url).await?;
    store.migrate().await?;
    Ok(store)
}

async fn open_lifecycle(config: &Config) -> Result<Lifecycle> {
    let driver: Arc<dyn SandboxDriver> = Arc::new(MockDriver::new());
    Ok(Lifecycle::new(
        open_store(config).await?,
        Arc::new(mm_controller::node::SandboxNode::new(driver)),
        NodeId::parse(&config.node_id).context("node id")?,
        config.lease_ttl_ms,
        "vsock://3",
    ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
