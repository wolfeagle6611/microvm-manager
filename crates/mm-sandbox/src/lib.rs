//! Sandbox 驱动接缝。控制面只说"起一台""停一台"，不关心底下是 Firecracker 还是 Kata。
//!
//! 契约：
//! - `start` 幂等。同一 `machine_id` 重复调用返回同一个地址。
//! - `drain` 幂等。已提交完成时立即返回，不重复上传。
//! - `stop` 幂等。机器不存在也算成功。

use std::net::SocketAddr;

use async_trait::async_trait;
use mm_core::{Epoch, MachineId, SandboxClass, Spec, WorkspaceId};

pub mod mock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRequest {
    pub machine_id: MachineId,
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub spec: Spec,
    pub sandbox_class: SandboxClass,
    /// `computerd` 要连的 broker 地址。阶段一为本地假地址。
    pub broker_endpoint: String,
}

/// 起机成功后，Machine 在节点内网上的可达地址。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineEndpoint {
    pub addr: SocketAddr,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    #[error("sandbox runtime rejected start of {machine_id}: {reason}")]
    StartFailed { machine_id: String, reason: String },
    #[error("sandbox runtime failed: {0}")]
    Internal(String),
}

#[async_trait]
pub trait SandboxDriver: Send + Sync {
    async fn start(&self, request: StartRequest) -> Result<MachineEndpoint, SandboxError>;

    /// 等该 Machine 的脏页全部提交完成。已全部提交时立即返回。
    ///
    /// 它只负责"等"，不负责"超时后怎么办"：超时由控制面判定，处置是拒绝 suspend。
    async fn drain(&self, machine_id: &MachineId) -> Result<(), SandboxError>;

    async fn stop(&self, machine_id: &MachineId) -> Result<(), SandboxError>;

    /// 节点上实际在跑的 Machine。对账时与库里的记录比对，找出孤儿。
    async fn running(&self) -> Result<Vec<MachineId>, SandboxError>;
}
