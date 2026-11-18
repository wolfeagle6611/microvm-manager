//! 生命周期用例：把 Workspace 变成可访问的 Machine，或把它收回。
//!
//! 只有一条通往 Ready 的路径（`advance_to_ready`），`ensure_running` 与 `sweep` 都走它。
//! 每个步骤都是幂等的，因此任何副本都能在任何时刻接手半途的 Machine。
//!
//! 阶段一没有 WarmPool：Machine 直接起在 `node_id` 上，`worker_id` 记为该 Machine 自己。

use std::sync::Arc;

use mm_core::{Epoch, MachineEvent, MachineId, MachineState, NodeId, WorkerId, WorkspaceId};
use mm_sandbox::MachineEndpoint;
use mm_store::{ActiveMachine, NewMachine, Store, StoreError, WorkspaceSnapshot};

pub mod node;

use node::{NodeClient, NodeError, NodeStartRequest};

/// 等一次 `ensure_running` 收敛的预算。overview §3.3：等待 READY 上限 5 秒。
const DEFAULT_READY_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// 两次重试之间的间隔。冲突意味着别人在推进，让出 CPU 再看，不空转。
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(2);

/// `suspend` 等待 drain 的上限。超时即拒绝 suspend，不落终态。见 overview §3.2。
const DEFAULT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    #[error("workspace {workspace} is busy in state {state}")]
    Busy {
        workspace: String,
        state: MachineState,
    },
    #[error("epoch space for workspace {workspace} is exhausted")]
    EpochExhausted { workspace: String },
    #[error("workspace {workspace} has no endpoint")]
    NoEndpoint { workspace: String },
    #[error("workspace {workspace} did not finish draining in time")]
    DrainTimeout { workspace: String },
    #[error("internal error: {0}")]
    Internal(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Sandbox(#[from] NodeError),
}

/// 节点存活判定一轮的结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NodeReport {
    /// 心跳迟到、刚进宽限窗口的 Node。
    pub suspected: usize,
    /// 宽限期已过、被判定死亡的 Node。
    pub declared_dead: usize,
    /// 因节点死亡而被递增 Epoch 的 Workspace。
    pub workspaces_fenced: usize,
    /// 因节点死亡而被落终态的 Machine。
    pub machines_failed: usize,
}

/// sweeper 一轮的结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    pub advanced: usize,
    pub suspended: usize,
    pub failed: usize,
    pub skipped: usize,
    pub rounds: usize,
}

impl SweepReport {
    fn absorb(&mut self, other: Self) {
        self.advanced += other.advanced;
        self.suspended += other.suspended;
        self.failed += other.failed;
        self.skipped += other.skipped;
    }
}

pub struct Lifecycle {
    store: Store,
    node: Arc<dyn NodeClient>,
    node_id: NodeId,
    lease_ttl_ms: u64,
    broker_endpoint: String,
    drain_timeout: std::time::Duration,
    ready_budget: std::time::Duration,
}

impl Lifecycle {
    pub fn new(
        store: Store,
        node: Arc<dyn NodeClient>,
        node_id: NodeId,
        lease_ttl_ms: u64,
        broker_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            store,
            node,
            node_id,
            lease_ttl_ms,
            broker_endpoint: broker_endpoint.into(),
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            ready_budget: DEFAULT_READY_BUDGET,
        }
    }

    /// 覆盖 drain 上限。测试用短值，生产用默认 60 秒。
    pub fn with_drain_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// 覆盖等待 READY 的预算。
    pub fn with_ready_budget(mut self, budget: std::time::Duration) -> Self {
        self.ready_budget = budget;
        self
    }

    /// 保证 Workspace 有一台 Ready 的 Machine，并返回它的地址。
    ///
    /// 幂等：已有 Ready 的 Machine 直接返回；半途的 Machine 被继续推进。
    /// 并发调用可能都返回同一个地址，这是刻意的——单写者由 Lease 管，不由本函数管。
    /// 收敛方式是在预算内重试：每次失败都表示别人先推了一步，重读即可，不是错误。
    pub async fn ensure_running(
        &self,
        workspace_id: &WorkspaceId,
        now_ms: u64,
    ) -> Result<MachineEndpoint, LifecycleError> {
        let deadline = tokio::time::Instant::now() + self.ready_budget;
        let mut last_state = MachineState::Pending;

        loop {
            match self.store.active_machine(workspace_id).await? {
                Some(active) if active.state == MachineState::Ready && active.addr.is_some() => {
                    return Ok(MachineEndpoint {
                        addr: active.addr.expect("checked above"),
                    });
                }
                Some(active) => {
                    last_state = active.state;
                    match self.advance_to_ready(workspace_id, now_ms, false).await {
                        Ok(endpoint) => return Ok(endpoint),
                        // 三种"别人先走了一步"：版本被换、状态被推进、对方已到 Ready。
                        Err(LifecycleError::Store(StoreError::VersionConflict { .. }))
                        | Err(LifecycleError::Store(StoreError::IllegalTransition(_)))
                        | Err(LifecycleError::Busy { .. }) => {}
                        Err(error) => return Err(error),
                    }
                }
                None => {
                    self.acquire(workspace_id, now_ms).await?;
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(LifecycleError::Busy {
                    workspace: workspace_id.to_string(),
                    state: last_state,
                });
            }
            tokio::time::sleep(RETRY_PAUSE).await;
        }
    }

    /// 收回 Machine。没有活着的 Machine 时直接成功。
    pub async fn suspend(
        &self,
        workspace_id: &WorkspaceId,
        now_ms: u64,
    ) -> Result<(), LifecycleError> {
        let Some(active) = self.store.active_machine(workspace_id).await? else {
            return Ok(());
        };

        match active.state {
            MachineState::Draining => self.drain_and_stop(&active, now_ms).await,
            MachineState::Ready | MachineState::Mounted => {
                let version = self
                    .transition(
                        &active.machine_id,
                        active.version,
                        MachineEvent::Drain,
                        now_ms,
                    )
                    .await?;
                self.drain_and_stop(&ActiveMachine { version, ..active }, now_ms)
                    .await
            }
            // 半启动的 Machine 也必须有出路，否则永远占着活跃槽位。
            MachineState::Pending | MachineState::Starting => {
                self.transition(&active.machine_id, active.version, MachineEvent::Fail, now_ms)
                    .await?;
                self.node.stop_machine(&active.machine_id).await?;
                Ok(())
            }
            MachineState::Stopped | MachineState::Failed => Ok(()),
        }
    }

    /// 续跑停滞的 Machine。可被任意副本调用。
    pub async fn sweep(
        &self,
        now_ms: u64,
        stall_after_ms: u64,
        limit: i64,
    ) -> Result<SweepReport, LifecycleError> {
        let stalled = self
            .store
            .stalled_machines(&self.node_id, now_ms.saturating_sub(stall_after_ms), limit)
            .await?;

        let mut report = SweepReport::default();
        for machine in stalled {
            let outcome = match machine.state {
                MachineState::Ready if machine.lease_expires_at_ms <= now_ms => {
                    self.suspend(&machine.workspace_id, now_ms).await
                }
                MachineState::Draining => self.suspend(&machine.workspace_id, now_ms).await,
                MachineState::Ready => {
                    report.skipped += 1;
                    continue;
                }
                _ => self
                    .advance_to_ready(&machine.workspace_id, now_ms, true)
                    .await
                    .map(|_| ()),
            };

            match outcome {
                Ok(()) => {
                    if machine.state == MachineState::Ready || machine.state == MachineState::Draining
                    {
                        report.suspended += 1;
                    } else {
                        report.advanced += 1;
                    }
                }
                Err(_) => report.failed += 1,
            }
        }
        Ok(report)
    }

    /// 注册 Node。幂等。
    pub async fn register_node(
        &self,
        node_id: &NodeId,
        addr: &str,
        cpu_total: u32,
        mem_mib_total: u32,
        now_ms: u64,
    ) -> Result<mm_core::NodeState, LifecycleError> {
        Ok(self
            .store
            .register_node(node_id, addr, cpu_total, mem_mib_total, now_ms)
            .await?)
    }

    /// 刷新心跳。`None` 表示该 Node 从未注册。`true` 表示应停止接新机。
    pub async fn heartbeat(
        &self,
        node_id: &NodeId,
        now_ms: u64,
    ) -> Result<Option<bool>, LifecycleError> {
        Ok(self.store.heartbeat(node_id, now_ms).await?)
    }

    /// 按 §4.3 判定节点存活：15 秒无心跳进宽限，宽限 10 秒后判死并停掉旧写者。
    ///
    /// 顺序不能倒：先把该节点上的 Machine 落终态，才有资格递增 Epoch——
    /// `advance_epoch` 与 `grant_lease` 一样，撞上活跃 Machine 会拒绝。
    pub async fn detect_dead_nodes(
        &self,
        now_ms: u64,
        suspect_after_ms: u64,
        grace_ms: u64,
    ) -> Result<NodeReport, LifecycleError> {
        let mut report = NodeReport::default();

        for node_id in self
            .store
            .stale_active_nodes(now_ms.saturating_sub(suspect_after_ms))
            .await?
        {
            if self
                .store
                .set_node_state(&node_id, mm_core::NodeState::Active, mm_core::NodeState::Suspect)
                .await?
            {
                report.suspected += 1;
            }
        }

        // 宽限从"最后一次心跳"起算，所以判死阈值是 无心跳 > suspect_after + grace。
        let dead_before_ms = now_ms
            .saturating_sub(suspect_after_ms)
            .saturating_sub(grace_ms);
        for node_id in self.store.stale_suspect_nodes(dead_before_ms).await?
        {
            if !self
                .store
                .set_node_state(&node_id, mm_core::NodeState::Suspect, mm_core::NodeState::Dead)
                .await?
            {
                continue;
            }
            report.declared_dead += 1;

            let machines = self.store.machines_on_node(&node_id).await?;
            let mut fenced: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

            for machine in &machines {
                match self
                    .transition(&machine.machine_id, machine.version, MachineEvent::Fail, now_ms)
                    .await
                {
                    Ok(_) => report.machines_failed += 1,
                    // 别人先落终态了，也达到了目的。
                    Err(_) => {}
                }
                if fenced.insert(machine.workspace_id.to_string()) {
                    let epoch = self.store.workspace(&machine.workspace_id).await?.epoch;
                    if self.store.advance_epoch(&machine.workspace_id, epoch).await.is_ok() {
                        report.workspaces_fenced += 1;
                    }
                }
            }
        }

        Ok(report)
    }

    /// 常驻扫掠。每 `interval` 扫一轮，直到 `stop` 完成。
    ///
    /// 刻意不用 `LISTEN/NOTIFY`：sweeper 不在请求路径上，晚几秒无人受影响；
    /// 而通知会在刚创建的 Machine 上触发，随即被 stall 窗口过滤掉，净效果为零。
    pub async fn run_sweeper(
        &self,
        interval: std::time::Duration,
        stall_after_ms: u64,
        limit: i64,
        clock: &(dyn Fn() -> u64 + Sync),
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<SweepReport, LifecycleError> {
        let mut stop = std::pin::pin!(stop);
        let mut ticker = tokio::time::interval(interval);
        let mut total = SweepReport::default();

        loop {
            tokio::select! {
                _ = &mut stop => return Ok(total),
                _ = ticker.tick() => {
                    let report = self.sweep(clock(), stall_after_ms, limit).await?;
                    total.absorb(report);
                    total.rounds += 1;
                }
            }
        }
    }

    /// 抢占 Lease 并建一台 Pending Machine。`None` 表示别人先动手了。
    async fn acquire(
        &self,
        workspace_id: &WorkspaceId,
        now_ms: u64,
    ) -> Result<Option<()>, LifecycleError> {
        let snapshot = self.store.workspace(workspace_id).await?;
        let next_epoch = snapshot
            .epoch
            .next()
            .ok_or_else(|| LifecycleError::EpochExhausted {
                workspace: workspace_id.to_string(),
            })?;
        let (machine_id, worker_id) = self.identifiers(workspace_id, next_epoch)?;

        match self
            .store
            .grant_lease(
                workspace_id,
                snapshot.epoch,
                NewMachine {
                    id: &machine_id,
                    node_id: &self.node_id,
                    worker_id: &worker_id,
                    lease_expires_at_ms: now_ms + self.lease_ttl_ms,
                },
            )
            .await
        {
            Ok(_) => Ok(Some(())),
            Err(StoreError::EpochConflict { .. }) => Ok(None),
            Err(other) => Err(other.into()),
        }
    }

    /// 唯一的"到达 Ready"路径。
    ///
    /// `may_resume` 决定是否可以从半途接手：
    /// - 请求路径传 `false`：只能从 `Pending` 起机。观察到他人在 `Starting` 时不得再起一台，
    ///   否则两个副本会同时向驱动发起启动。
    /// - sweeper 传 `true`：停滞窗口已过，原主人不可能还在推进，允许接手 `Starting` / `Mounted`。
    async fn advance_to_ready(
        &self,
        workspace_id: &WorkspaceId,
        now_ms: u64,
        may_resume: bool,
    ) -> Result<MachineEndpoint, LifecycleError> {
        let mut active = self
            .store
            .active_machine(workspace_id)
            .await?
            .ok_or_else(|| LifecycleError::NoEndpoint {
                workspace: workspace_id.to_string(),
            })?;

        match active.state {
            MachineState::Pending => {
                active.version = self
                    .transition(&active.machine_id, active.version, MachineEvent::Begin, now_ms)
                    .await?;
                active.state = MachineState::Starting;
                let snapshot = self.store.workspace(workspace_id).await?;
                let endpoint = self.start(&active, &snapshot, now_ms).await?;
                self.finish_ready(&active, now_ms).await?;
                Ok(endpoint)
            }
            MachineState::Starting | MachineState::Mounted if may_resume => {
                let snapshot = self.store.workspace(workspace_id).await?;
                let endpoint = self.start(&active, &snapshot, now_ms).await?;
                self.finish_ready(&active, now_ms).await?;
                Ok(endpoint)
            }
            MachineState::Mounted if active.addr.is_some() => {
                let endpoint = MachineEndpoint {
                    addr: active.addr.expect("checked above"),
                };
                self.finish_ready(&active, now_ms).await?;
                Ok(endpoint)
            }
            MachineState::Ready => active.addr.map(|addr| MachineEndpoint { addr }).ok_or_else(|| {
                LifecycleError::NoEndpoint {
                    workspace: workspace_id.to_string(),
                }
            }),
            MachineState::Starting | MachineState::Mounted | MachineState::Draining
            | MachineState::Stopped | MachineState::Failed => Err(LifecycleError::Busy {
                workspace: workspace_id.to_string(),
                state: active.state,
            }),
        }
    }

    /// `Mounted`（必要时）与 `Ready` 的收尾。可重入：两步都是 CAS。
    async fn finish_ready(
        &self,
        active: &ActiveMachine,
        now_ms: u64,
    ) -> Result<(), LifecycleError> {
        let mut version = active.version;
        if active.state == MachineState::Starting {
            version = self
                .transition(&active.machine_id, version, MachineEvent::Mounted, now_ms)
                .await?;
        }
        self.transition(&active.machine_id, version, MachineEvent::Ready, now_ms)
            .await?;
        Ok(())
    }

    /// 起机（幂等）并记录地址。失败时落终态，避免槽位被永久占住。
    async fn start(
        &self,
        active: &ActiveMachine,
        snapshot: &WorkspaceSnapshot,
        now_ms: u64,
    ) -> Result<MachineEndpoint, LifecycleError> {
        if let Some(addr) = active.addr {
            return Ok(MachineEndpoint { addr });
        }

        let endpoint = match self
            .node
            .start_machine(NodeStartRequest {
                machine_id: active.machine_id.clone(),
                workspace_id: active.workspace_id.clone(),
                epoch: active.epoch,
                spec: snapshot.spec,
                sandbox_class: snapshot.sandbox_class,
                broker_endpoint: self.broker_endpoint.clone(),
            })
            .await
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let _ = self
                    .transition(&active.machine_id, active.version, MachineEvent::Fail, now_ms)
                    .await;
                let _ = self.node.stop_machine(&active.machine_id).await;
                return Err(error.into());
            }
        };

        self.store
            .record_endpoint(&active.machine_id, endpoint.addr, now_ms)
            .await?;
        Ok(endpoint)
    }

    /// 等 drain 完成再停机。超时即失败，Machine 留在 `DRAINING` 等下一轮。
    ///
    /// 不能降级成"先停再传"：那会静默丢已 `fsync` 的数据。
    async fn drain_and_stop(
        &self,
        active: &ActiveMachine,
        now_ms: u64,
    ) -> Result<(), LifecycleError> {
        let timeout_ms = u32::try_from(self.drain_timeout.as_millis()).unwrap_or(u32::MAX);
        let drain = self.node.drain_machine(&active.machine_id, timeout_ms);
        match tokio::time::timeout(self.drain_timeout, drain).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error.into()),
            Err(_elapsed) => {
                return Err(LifecycleError::DrainTimeout {
                    workspace: active.workspace_id.to_string(),
                })
            }
        }
        self.finish_suspend(active, now_ms).await
    }

    async fn finish_suspend(
        &self,
        active: &ActiveMachine,
        now_ms: u64,
    ) -> Result<(), LifecycleError> {
        self.node.stop_machine(&active.machine_id).await?;
        self.transition(
            &active.machine_id,
            active.version,
            MachineEvent::Stopped,
            now_ms,
        )
        .await?;
        Ok(())
    }

    async fn transition(
        &self,
        machine_id: &MachineId,
        version: u64,
        event: MachineEvent,
        now_ms: u64,
    ) -> Result<u64, LifecycleError> {
        Ok(self
            .store
            .apply_transition(machine_id, version, event, now_ms)
            .await?
            .version)
    }

    fn identifiers(
        &self,
        workspace_id: &WorkspaceId,
        epoch: Epoch,
    ) -> Result<(MachineId, WorkerId), LifecycleError> {
        let machine_id = MachineId::parse(&format!("{workspace_id}-e{}", epoch.get()))
            .map_err(|e| LifecycleError::Internal(e.to_string()))?;
        // 阶段一没有 WarmPool：Machine 就是自己的 Worker。
        let worker_id = WorkerId::parse(machine_id.as_str())
            .map_err(|e| LifecycleError::Internal(e.to_string()))?;
        Ok((machine_id, worker_id))
    }
}
