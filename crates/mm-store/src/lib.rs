//! Postgres 仓储层。正确性由数据库的事务与条件更新提供，不靠调用方自律。
//!
//! 两条不变式：
//! 1. 每个 Workspace 同时只有一台活着的 Machine（部分唯一索引）。
//! 2. 每次状态迁移与 Lease 授予都是条件写；旧版本、旧 Epoch 的写入影响 0 行。

use mm_core::{
    Epoch, MachineEvent, MachineId, MachineState, NodeId, NodeState, SandboxClass, Spec, TenantId,
    WorkerId, WorkspaceId,
};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use std::net::SocketAddr;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("workspace {workspace} is not at epoch {expected}")]
    EpochConflict { workspace: String, expected: u64 },
    #[error("workspace {workspace} not found")]
    WorkspaceNotFound { workspace: String },
    #[error("workspace {workspace} already exists")]
    WorkspaceExists { workspace: String },
    #[error("machine {id} not found")]
    MachineNotFound { id: String },
    #[error("machine {id} is at version {actual}, expected {expected}")]
    VersionConflict {
        id: String,
        actual: u64,
        expected: u64,
    },
    #[error("machine {id} has unknown state {raw:?}")]
    UnknownState { id: String, raw: String },
    #[error("machine {id} has unparseable address {raw:?}")]
    BadAddr { id: String, raw: String },
    #[error(transparent)]
    IllegalTransition(#[from] mm_core::TransitionError),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

/// 一台新 Machine 的创建参数。
pub struct NewMachine<'a> {
    pub id: &'a MachineId,
    pub node_id: &'a NodeId,
    pub worker_id: &'a WorkerId,
    pub lease_expires_at_ms: u64,
}

/// 一次成功迁移的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub state: MachineState,
    pub version: u64,
}

/// Workspace 的只读快照。控制面需要它来决定起机参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub epoch: Epoch,
    pub spec: Spec,
    pub sandbox_class: SandboxClass,
}

/// 当前占着 Workspace 的那台 Machine。终态的不算。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMachine {
    pub machine_id: MachineId,
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub state: MachineState,
    pub version: u64,
    pub addr: Option<SocketAddr>,
}

/// 一台注册到控制面的 Node。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRecord {
    pub node_id: NodeId,
    pub addr: String,
    pub state: NodeState,
    pub heartbeat_at_ms: u64,
    pub cpu_total: u32,
    pub mem_mib_total: u32,
}

/// 某台 Node 上占着 active Machine 的 Workspace。失联时按它递增 Epoch。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineOnNode {
    pub workspace_id: WorkspaceId,
    pub machine_id: MachineId,
    pub version: u64,
}

/// 久未推进的 Machine。sweeper 用它续跑。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalledMachine {
    pub machine_id: MachineId,
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub state: MachineState,
    pub version: u64,
    pub addr: Option<SocketAddr>,
    pub lease_expires_at_ms: u64,
}

pub struct Store {
    pool: PgPool,
}

impl Store {
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new().max_connections(8).connect(url).await?;
        Ok(Self { pool })
    }

    /// 由 sqlx 的迁移执行器跑，带 advisory lock，因此多副本同时启动也安全。
    pub async fn migrate(&self) -> Result<(), StoreError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    pub async fn create_workspace(
        &self,
        id: &WorkspaceId,
        tenant_id: &TenantId,
        spec: Spec,
        sandbox_class: SandboxClass,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(
            "insert into workspaces (id, tenant_id, spec_vcpu, spec_mem_mib, sandbox_class, state_epoch)
             values ($1, $2, $3, $4, $5, 1)
             on conflict (id) do nothing",
        )
        .bind(id.as_str())
        .bind(tenant_id.as_str())
        .bind(i16::from(spec.vcpu()))
        .bind(spec.mem_mib() as i32)
        .bind(sandbox_class.as_str())
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(StoreError::WorkspaceExists {
                workspace: id.to_string(),
            });
        }
        Ok(())
    }

    /// 读 Workspace 的起机参数与当前 Epoch。
    pub async fn workspace(&self, id: &WorkspaceId) -> Result<WorkspaceSnapshot, StoreError> {
        let row = sqlx::query(
            "select state_epoch, spec_vcpu, spec_mem_mib, sandbox_class from workspaces where id = $1",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::WorkspaceNotFound {
            workspace: id.to_string(),
        })?;

        let vcpu: i16 = row.try_get("spec_vcpu")?;
        let mem_mib: i32 = row.try_get("spec_mem_mib")?;
        let raw_class: String = row.try_get("sandbox_class")?;

        Ok(WorkspaceSnapshot {
            epoch: epoch_from_i64(row.try_get("state_epoch")?)?,
            spec: Spec::new(u8::try_from(vcpu).unwrap_or(0), u32::try_from(mem_mib).unwrap_or(0))
                .map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string())))?,
            sandbox_class: SandboxClass::parse(&raw_class).ok_or_else(|| {
                StoreError::Db(sqlx::Error::Protocol(format!(
                    "bad sandbox class {raw_class:?}"
                )))
            })?,
        })
    }

    /// 当前占着该 Workspace 的 Machine。终态的不返回。
    pub async fn active_machine(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<ActiveMachine>, StoreError> {
        let row = sqlx::query(
            "select id, workspace_id, epoch, state, version, addr from machines
             where workspace_id = $1 and state not in ('stopped', 'failed')",
        )
        .bind(workspace_id.as_str())
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let id: String = row.try_get("id")?;
        let workspace: String = row.try_get("workspace_id")?;
        let raw_state: String = row.try_get("state")?;
        let raw_addr: Option<String> = row.try_get("addr")?;

        Ok(Some(ActiveMachine {
            workspace_id: WorkspaceId::parse(&workspace)
                .map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string())))?,
            state: MachineState::parse(&raw_state).ok_or_else(|| StoreError::UnknownState {
                id: id.clone(),
                raw: raw_state,
            })?,
            addr: match raw_addr {
                Some(raw) => Some(raw.parse().map_err(|_| StoreError::BadAddr {
                    id: id.clone(),
                    raw,
                })?),
                None => None,
            },
            machine_id: MachineId::parse(&id)
                .map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string())))?,
            epoch: epoch_from_i64(row.try_get("epoch")?)?,
            version: u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or(0),
        }))
    }

    /// 记录起机后的可达地址。幂等：同一地址重复写入结果一致。
    pub async fn record_endpoint(
        &self,
        machine_id: &MachineId,
        addr: SocketAddr,
        now_ms: u64,
    ) -> Result<(), StoreError> {
        let result = sqlx::query("update machines set addr = $2, updated_at_ms = $3 where id = $1")
            .bind(machine_id.as_str())
            .bind(addr.to_string())
            .bind(now_ms as i64)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::MachineNotFound {
                id: machine_id.to_string(),
            });
        }
        Ok(())
    }

    /// 注册或重新注册。幂等：同一 Node 重复注册只刷新地址与容量。
    ///
    /// 心跳已经断过的 Node 重新注册时回到 `Active`；它名下的 Machine 由对账清掉。
    pub async fn register_node(
        &self,
        node_id: &NodeId,
        addr: &str,
        cpu_total: u32,
        mem_mib_total: u32,
        now_ms: u64,
    ) -> Result<NodeState, StoreError> {
        let row = sqlx::query(
            "insert into nodes (id, addr, cpu_total, mem_mib_total, state, heartbeat_at_ms)
             values ($1, $2, $3, $4, 'active', $5)
             on conflict (id) do update set
                 addr = excluded.addr,
                 cpu_total = excluded.cpu_total,
                 mem_mib_total = excluded.mem_mib_total,
                 heartbeat_at_ms = excluded.heartbeat_at_ms,
                 state = case when nodes.state = 'draining' then 'draining' else 'active' end
             returning state",
        )
        .bind(node_id.as_str())
        .bind(addr)
        .bind(cpu_total as i32)
        .bind(mem_mib_total as i32)
        .bind(now_ms as i64)
        .fetch_one(&self.pool)
        .await?;

        node_state(row.try_get("state")?)
    }

    /// 刷新心跳。未知 Node 返回 `None`。返回该 Node 是否应停止接新机。
    pub async fn heartbeat(
        &self,
        node_id: &NodeId,
        now_ms: u64,
    ) -> Result<Option<bool>, StoreError> {
        let row = sqlx::query(
            "update nodes set heartbeat_at_ms = $2,
                 state = case when nodes.state in ('suspect', 'dead') then 'active' else nodes.state end
             where id = $1
             returning state",
        )
        .bind(node_id.as_str())
        .bind(now_ms as i64)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let state = node_state(row.try_get("state")?)?;
        Ok(Some(state.refuses_new_machines()))
    }

    pub async fn set_node_state(
        &self,
        node_id: &NodeId,
        expected: NodeState,
        next: NodeState,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query("update nodes set state = $3 where id = $1 and state = $2")
            .bind(node_id.as_str())
            .bind(expected.as_str())
            .bind(next.as_str())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }

    /// 心跳早于 `before_ms` 且仍为 `Active` 的 Node。
    pub async fn stale_active_nodes(
        &self,
        before_ms: u64,
    ) -> Result<Vec<NodeId>, StoreError> {
        let rows = sqlx::query_scalar::<_, String>(
            "select id from nodes where state = 'active' and heartbeat_at_ms < $1",
        )
        .bind(before_ms as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|id| NodeId::parse(&id).map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string()))))
            .collect()
    }

    /// 心跳早于 `before_ms` 且已为 `Suspect` 的 Node。
    pub async fn stale_suspect_nodes(
        &self,
        before_ms: u64,
    ) -> Result<Vec<NodeId>, StoreError> {
        let rows = sqlx::query_scalar::<_, String>(
            "select id from nodes where state = 'suspect' and heartbeat_at_ms < $1",
        )
        .bind(before_ms as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|id| NodeId::parse(&id).map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string()))))
            .collect()
    }

    /// 该 Node 上还活着的 Machine。
    pub async fn machines_on_node(
        &self,
        node_id: &NodeId,
    ) -> Result<Vec<MachineOnNode>, StoreError> {
        let rows = sqlx::query(
            "select id, workspace_id, version from machines
             where node_id = $1 and state not in ('stopped', 'failed')",
        )
        .bind(node_id.as_str())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id")?;
                let workspace: String = row.try_get("workspace_id")?;
                Ok(MachineOnNode {
                    machine_id: MachineId::parse(&id)
                        .map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string())))?,
                    workspace_id: WorkspaceId::parse(&workspace)
                        .map_err(|e| StoreError::Db(sqlx::Error::Protocol(e.to_string())))?,
                    version: u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or(0),
                })
            })
            .collect()
    }

    /// 单独递增 Epoch，不建 Machine。用于 Node 失联后的写者隔离。
    pub async fn advance_epoch(
        &self,
        workspace_id: &WorkspaceId,
        expected: Epoch,
    ) -> Result<Epoch, StoreError> {
        let row = sqlx::query(
            "update workspaces set state_epoch = state_epoch + 1
             where id = $1 and state_epoch = $2
             returning state_epoch",
        )
        .bind(workspace_id.as_str())
        .bind(expected.get() as i64)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::EpochConflict {
            workspace: workspace_id.to_string(),
            expected: expected.get(),
        })?;
        epoch_from_i64(row.try_get("state_epoch")?)
    }

    /// 久未推进且未落终态的 Machine。sweeper 的输入。
    ///
    /// 按 `node_id` 过滤：一台节点只能续跑自己名下的 Machine，否则会用错的驱动去起机。
    pub async fn stalled_machines(
        &self,
        node_id: &NodeId,
        before_ms: u64,
        limit: i64,
    ) -> Result<Vec<StalledMachine>, StoreError> {
        let rows = sqlx::query(
            "select id, workspace_id, epoch, state, version, addr, lease_expires_at_ms
             from machines
             where node_id = $1 and state not in ('stopped', 'failed') and updated_at_ms < $2
             order by updated_at_ms
             limit $3",
        )
        .bind(node_id.as_str())
        .bind(before_ms as i64)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id")?;
                let raw_state: String = row.try_get("state")?;
                let raw_addr: Option<String> = row.try_get("addr")?;
                let workspace_id: String = row.try_get("workspace_id")?;
                Ok(StalledMachine {
                    state: MachineState::parse(&raw_state).ok_or_else(|| {
                        StoreError::UnknownState {
                            id: id.clone(),
                            raw: raw_state,
                        }
                    })?,
                    addr: match raw_addr {
                        Some(raw) => Some(raw.parse().map_err(|_| StoreError::BadAddr {
                            id: id.clone(),
                            raw,
                        })?),
                        None => None,
                    },
                    machine_id: MachineId::parse(&id).map_err(|e| {
                        StoreError::Db(sqlx::Error::Protocol(e.to_string()))
                    })?,
                    workspace_id: WorkspaceId::parse(&workspace_id).map_err(|e| {
                        StoreError::Db(sqlx::Error::Protocol(e.to_string()))
                    })?,
                    epoch: epoch_from_i64(row.try_get("epoch")?)?,
                    version: u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or(0),
                    lease_expires_at_ms: u64::try_from(
                        row.try_get::<i64, _>("lease_expires_at_ms")?,
                    )
                    .unwrap_or(0),
                })
            })
            .collect()
    }

    pub async fn epoch_of(&self, id: &WorkspaceId) -> Result<Epoch, StoreError> {
        let row = sqlx::query("select state_epoch from workspaces where id = $1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::WorkspaceNotFound {
                workspace: id.to_string(),
            })?;
        let raw: i64 = row.try_get("state_epoch")?;
        epoch_from_i64(raw)
    }

    /// 递增 Epoch 并创建一台 Pending Machine。两者在同一事务里。
    ///
    /// `expected_epoch` 是调用方读到的当前 Epoch。不匹配说明别人已经先动手，返回冲突。
    ///
    /// 条件里带「无活跃 Machine」：只有 Epoch 一个条件不够。先建的那台还活着时，
    /// Epoch 已被顶高，第二个副本用新 Epoch 还能再加一次，插出第二台活 Machine。
    /// 加上这个条件后，整段 CAS 由行锁串行化，双向不变式成立。
    pub async fn grant_lease(
        &self,
        workspace_id: &WorkspaceId,
        expected_epoch: Epoch,
        new_machine: NewMachine<'_>,
    ) -> Result<Epoch, StoreError> {
        let mut tx = self.pool.begin().await?;

        let bumped = sqlx::query(
            "update workspaces w set state_epoch = w.state_epoch + 1
             where w.id = $1 and w.state_epoch = $2
               and not exists (
                   select 1 from machines m
                   where m.workspace_id = w.id and m.state not in ('stopped', 'failed')
               )
             returning w.state_epoch",
        )
        .bind(workspace_id.as_str())
        .bind(expected_epoch.get() as i64)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = bumped else {
            let exists: Option<i64> =
                sqlx::query_scalar("select state_epoch from workspaces where id = $1")
                    .bind(workspace_id.as_str())
                    .fetch_optional(&mut *tx)
                    .await?;
            return match exists {
                Some(_) => Err(StoreError::EpochConflict {
                    workspace: workspace_id.to_string(),
                    expected: expected_epoch.get(),
                }),
                None => Err(StoreError::WorkspaceNotFound {
                    workspace: workspace_id.to_string(),
                }),
            };
        };

        let epoch = epoch_from_i64(row.try_get("state_epoch")?)?;

        sqlx::query(
            "insert into machines (id, workspace_id, node_id, worker_id, epoch, state, version, lease_expires_at_ms)
             values ($1, $2, $3, $4, $5, 'pending', 1, $6)",
        )
        .bind(new_machine.id.as_str())
        .bind(workspace_id.as_str())
        .bind(new_machine.node_id.as_str())
        .bind(new_machine.worker_id.as_str())
        .bind(epoch.get() as i64)
        .bind(new_machine.lease_expires_at_ms as i64)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(epoch)
    }

    /// 按版本号条件推进状态机。版本不匹配时影响 0 行并返回冲突。
    pub async fn apply_transition(
        &self,
        machine_id: &MachineId,
        expected_version: u64,
        event: MachineEvent,
        now_ms: u64,
    ) -> Result<Transition, StoreError> {
        let mut tx = self.pool.begin().await?;

        let row = sqlx::query("select state, version from machines where id = $1 for update")
            .bind(machine_id.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::MachineNotFound {
                id: machine_id.to_string(),
            })?;

        let raw_state: String = row.try_get("state")?;
        let actual_version = u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or(0);

        if actual_version != expected_version {
            return Err(StoreError::VersionConflict {
                id: machine_id.to_string(),
                actual: actual_version,
                expected: expected_version,
            });
        }

        let state = MachineState::parse(&raw_state).ok_or_else(|| StoreError::UnknownState {
            id: machine_id.to_string(),
            raw: raw_state,
        })?;
        let next = state.on(event).ok_or(mm_core::TransitionError {
            from: state,
            event,
        })?;

        sqlx::query(
            "update machines set state = $2, version = version + 1, updated_at_ms = $4
             where id = $1 and version = $3",
        )
        .bind(machine_id.as_str())
        .bind(next.as_str())
        .bind(expected_version as i64)
        .bind(now_ms as i64)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(Transition {
            state: next,
            version: expected_version + 1,
        })
    }
}

fn node_state(raw: String) -> Result<NodeState, StoreError> {
    NodeState::parse(&raw)
        .ok_or_else(|| StoreError::Db(sqlx::Error::Protocol(format!("bad node state {raw:?}"))))
}

fn epoch_from_i64(raw: i64) -> Result<Epoch, StoreError> {
    u64::try_from(raw)
        .ok()
        .and_then(Epoch::from_persisted)
        .ok_or_else(|| StoreError::Db(sqlx::Error::Protocol(format!("bad epoch {raw}"))))
}
