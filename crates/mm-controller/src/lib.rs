//! 生命周期用例：把 Workspace 变成可访问的 Machine，或把它收回。
//!
//! 每个操作都是"幂等步骤 + 任意副本可重跑"。重复调用要么返回同一结果，要么被 CAS 拒绝。
//!
//! 阶段一没有 WarmPool：Machine 直接起在 `node_id` 上，`worker_id` 记为该 Machine 自己。

use std::sync::Arc;

use mm_core::{Epoch, MachineEvent, MachineId, MachineState, NodeId, WorkerId, WorkspaceId};
use mm_sandbox::{MachineEndpoint, SandboxDriver, SandboxError, StartRequest};
use mm_store::{NewMachine, Store, StoreError};

#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    #[error("workspace {workspace} already has a machine in state {state}")]
    InProgress {
        workspace: String,
        state: MachineState,
    },
    #[error("epoch space for workspace {workspace} is exhausted")]
    EpochExhausted { workspace: String },
    #[error("internal error: {0}")]
    Internal(String),
    #[error("workspace {workspace} has no endpoint")]
    NoEndpoint { workspace: String },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

pub struct Lifecycle {
    store: Store,
    driver: Arc<dyn SandboxDriver>,
    node_id: NodeId,
    lease_ttl_ms: u64,
    broker_endpoint: String,
}

impl Lifecycle {
    pub fn new(
        store: Store,
        driver: Arc<dyn SandboxDriver>,
        node_id: NodeId,
        lease_ttl_ms: u64,
        broker_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            store,
            driver,
            node_id,
            lease_ttl_ms,
            broker_endpoint: broker_endpoint.into(),
        }
    }

    /// 保证 Workspace 有一台 Ready 的 Machine，并返回它的地址。
    ///
    /// 已有 Ready 的 Machine 时直接返回，不重复起机。
    pub async fn ensure_running(
        &self,
        workspace_id: &WorkspaceId,
        now_ms: u64,
    ) -> Result<MachineEndpoint, LifecycleError> {
        if let Some(active) = self.store.active_machine(workspace_id).await? {
            return match (active.state, active.addr) {
                (MachineState::Ready, Some(addr)) => Ok(MachineEndpoint { addr }),
                (state, _) => Err(LifecycleError::InProgress {
                    workspace: workspace_id.to_string(),
                    state,
                }),
            };
        }

        let snapshot = self.store.workspace(workspace_id).await?;
        let next_epoch = snapshot
            .epoch
            .next()
            .ok_or_else(|| LifecycleError::EpochExhausted {
                workspace: workspace_id.to_string(),
            })?;

        // 由 (workspace, 下一个 Epoch) 推导 Machine ID：同一时刻的两个副本推导出同一个 ID，
        // 因此重复建机在数据库主键上就被挡住。
        let (machine_id, worker_id) = self.machine_id(workspace_id, next_epoch)?;

        let epoch = match self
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
            Ok(epoch) => epoch,
            Err(StoreError::EpochConflict { .. }) => {
                return Err(LifecycleError::InProgress {
                    workspace: workspace_id.to_string(),
                    state: MachineState::Pending,
                })
            }
            Err(other) => return Err(other.into()),
        };

        let mut version = self
            .store
            .apply_transition(&machine_id, 1, MachineEvent::Begin)
            .await?
            .version;

        let endpoint = match self
            .driver
            .start(StartRequest {
                machine_id: machine_id.clone(),
                workspace_id: workspace_id.clone(),
                epoch,
                spec: snapshot.spec,
                sandbox_class: snapshot.sandbox_class,
                broker_endpoint: self.broker_endpoint.clone(),
            })
            .await
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                // 起机失败也必须落终态，否则活跃槽位被永久占住。
                let _ = self
                    .store
                    .apply_transition(&machine_id, version, MachineEvent::Fail)
                    .await;
                return Err(error.into());
            }
        };

        self.store.record_endpoint(&machine_id, endpoint.addr).await?;
        version = self
            .store
            .apply_transition(&machine_id, version, MachineEvent::Mounted)
            .await?
            .version;
        self.store
            .apply_transition(&machine_id, version, MachineEvent::Ready)
            .await?;

        Ok(endpoint)
    }

    /// 收回 Machine。没有活着的 Machine 时直接成功。
    pub async fn suspend(&self, workspace_id: &WorkspaceId) -> Result<(), LifecycleError> {
        let Some(active) = self.store.active_machine(workspace_id).await? else {
            return Ok(());
        };

        let mut version = active.version;
        match active.state {
            MachineState::Ready => {
                version = self
                    .store
                    .apply_transition(&active.machine_id, version, MachineEvent::Drain)
                    .await?
                    .version;
            }
            MachineState::Draining => {}
            // 半启动的 Machine 也必须有出路，否则永远占着活跃槽位。
            MachineState::Pending | MachineState::Starting | MachineState::Mounted => {
                self.store
                    .apply_transition(&active.machine_id, version, MachineEvent::Fail)
                    .await?;
                self.driver.stop(&active.machine_id).await?;
                return Ok(());
            }
            MachineState::Stopped | MachineState::Failed => return Ok(()),
        }

        self.driver.stop(&active.machine_id).await?;
        self.store
            .apply_transition(&active.machine_id, version, MachineEvent::Stopped)
            .await?;
        Ok(())
    }

    fn machine_id(
        &self,
        workspace_id: &WorkspaceId,
        epoch: Epoch,
    ) -> Result<(MachineId, WorkerId), LifecycleError> {
        let machine_id = MachineId::parse(&format!("{workspace_id}-e{}", epoch.get()))
            .map_err(|e| LifecycleError::Internal(e.to_string()))?;
        // 阶段一没有 WarmPool：Machine 就是自己的 Worker。
        let worker_id =
            WorkerId::parse(machine_id.as_str()).map_err(|e| LifecycleError::Internal(e.to_string()))?;
        Ok((machine_id, worker_id))
    }
}
