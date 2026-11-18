//! 节点面客户端。controller 只通过它与 node-agent 交互。
//!
//! 阶段一的 `SandboxNode` 是 in-process 适配器：把 `NodeClient` 落到 `SandboxDriver`。
//! 将来换成 gRPC 客户端时实现同一个 trait，下面的 pb 转换函数直接复用，
//! 因此转换现在就有测试，而不是等接线时才第一次运行。

use std::sync::Arc;

use async_trait::async_trait;
use mm_core::{Epoch, MachineId, SandboxClass, Spec, WorkspaceId};
use mm_proto::pb::v1;
use mm_sandbox::{MachineEndpoint, SandboxDriver, SandboxError, StartRequest};

/// 起一台 Machine 的请求。档位不进节点面：节点只收具体数值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeStartRequest {
    pub machine_id: MachineId,
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub spec: Spec,
    pub sandbox_class: SandboxClass,
    pub broker_endpoint: String,
}

/// 节点上实际在跑的一台 Machine，仅供对账与诊断。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeMachine {
    pub machine_id: MachineId,
    pub epoch: Epoch,
    pub sandbox_class: SandboxClass,
}

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("node call failed: {0}")]
    Transport(String),
    #[error("node returned an unusable address {raw:?}")]
    BadAddress { raw: String },
}

#[async_trait]
pub trait NodeClient: Send + Sync {
    async fn start_machine(&self, request: NodeStartRequest) -> Result<MachineEndpoint, NodeError>;
    async fn drain_machine(
        &self,
        machine_id: &MachineId,
        timeout_ms: u32,
    ) -> Result<(), NodeError>;
    async fn stop_machine(&self, machine_id: &MachineId) -> Result<(), NodeError>;
    async fn list_machines(&self) -> Result<Vec<NodeMachine>, NodeError>;
}

/// 阶段一：controller 与 sandbox 驱动同进程。node-agent 落地后换成 gRPC 客户端。
pub struct SandboxNode {
    driver: Arc<dyn SandboxDriver>,
}

impl SandboxNode {
    pub fn new(driver: Arc<dyn SandboxDriver>) -> Self {
        Self { driver }
    }
}

#[async_trait]
impl NodeClient for SandboxNode {
    async fn start_machine(&self, request: NodeStartRequest) -> Result<MachineEndpoint, NodeError> {
        // 走一遍 pb 再回来：转换函数在生产路径上就被执行，不是只在测试里。
        let wire = start_request_to_pb(&request);
        let core = start_request_from_pb(&wire).map_err(|e| NodeError::Transport(e.to_string()))?;
        let endpoint = self
            .driver
            .start(StartRequest {
                machine_id: core.machine_id,
                workspace_id: core.workspace_id,
                epoch: core.epoch,
                spec: core.spec,
                sandbox_class: core.sandbox_class,
                broker_endpoint: core.broker_endpoint,
            })
            .await?;
        let response = v1::StartMachineResponse {
            machine_id: request.machine_id.to_string(),
            addr: endpoint.addr.to_string(),
        };
        endpoint_from_pb(&response)
    }

    async fn drain_machine(
        &self,
        machine_id: &MachineId,
        _timeout_ms: u32,
    ) -> Result<(), NodeError> {
        self.driver.drain(machine_id).await?;
        Ok(())
    }

    async fn stop_machine(&self, machine_id: &MachineId) -> Result<(), NodeError> {
        self.driver.stop(machine_id).await?;
        Ok(())
    }

    async fn list_machines(&self) -> Result<Vec<NodeMachine>, NodeError> {
        let response = v1::ListMachinesResponse {
            machines: self
                .driver
                .running()
                .await?
                .into_iter()
                .map(|machine_id| v1::MachineRef {
                    machine_id: machine_id.to_string(),
                    epoch: 0,
                    sandbox_class: String::new(),
                    state: Vec::new(),
                })
                .collect(),
        };
        response.machines.iter().map(machine_ref_from_pb).collect()
    }
}

pub fn start_request_to_pb(request: &NodeStartRequest) -> v1::StartMachineRequest {
    v1::StartMachineRequest {
        machine_id: request.machine_id.to_string(),
        workspace_id: request.workspace_id.to_string(),
        epoch: request.epoch.get() as i64,
        vcpu: u32::from(request.spec.vcpu()),
        mem_mib: request.spec.mem_mib(),
        sandbox_class: request.sandbox_class.as_str().to_owned(),
        broker_endpoint: request.broker_endpoint.clone(),
    }
}

pub fn start_request_from_pb(wire: &v1::StartMachineRequest) -> anyhow::Result<NodeStartRequest> {
    let epoch = u64::try_from(wire.epoch)
        .ok()
        .and_then(Epoch::from_persisted)
        .ok_or_else(|| anyhow::anyhow!("bad epoch {}", wire.epoch))?;
    let sandbox_class = if wire.sandbox_class.is_empty() {
        SandboxClass::default()
    } else {
        SandboxClass::parse(&wire.sandbox_class)
            .ok_or_else(|| anyhow::anyhow!("unknown sandbox class {:?}", wire.sandbox_class))?
    };
    Ok(NodeStartRequest {
        machine_id: MachineId::parse(&wire.machine_id)?,
        workspace_id: WorkspaceId::parse(&wire.workspace_id)?,
        epoch,
        spec: Spec::new(u8::try_from(wire.vcpu).unwrap_or(0), wire.mem_mib)?,
        sandbox_class,
        broker_endpoint: wire.broker_endpoint.clone(),
    })
}

pub fn endpoint_from_pb(wire: &v1::StartMachineResponse) -> Result<MachineEndpoint, NodeError> {
    let addr = wire
        .addr
        .parse()
        .map_err(|_| NodeError::BadAddress {
            raw: wire.addr.clone(),
        })?;
    Ok(MachineEndpoint { addr })
}

pub fn machine_ref_from_pb(wire: &v1::MachineRef) -> Result<NodeMachine, NodeError> {
    let epoch = u64::try_from(wire.epoch)
        .ok()
        .and_then(Epoch::from_persisted)
        .ok_or_else(|| NodeError::Transport(format!("bad epoch {}", wire.epoch)))?;
    let sandbox_class = SandboxClass::parse(&wire.sandbox_class)
        .unwrap_or_default();
    Ok(NodeMachine {
        machine_id: MachineId::parse(&wire.machine_id)
            .map_err(|e| NodeError::Transport(e.to_string()))?,
        epoch,
        sandbox_class,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> NodeStartRequest {
        NodeStartRequest {
            machine_id: MachineId::parse("m-1").expect("valid"),
            workspace_id: WorkspaceId::parse("ws-1").expect("valid"),
            epoch: Epoch::initial().next().expect("room"),
            spec: Spec::new(2, 2048).expect("valid"),
            sandbox_class: SandboxClass::Kata,
            broker_endpoint: "vsock://3".to_owned(),
        }
    }

    #[test]
    fn start_request_survives_the_wire() {
        let original = request();
        let wire = start_request_to_pb(&original);
        let back = start_request_from_pb(&wire).expect("round trip");
        assert_eq!(back, original);
    }

    #[test]
    fn empty_class_means_node_default() {
        let mut wire = start_request_to_pb(&request());
        wire.sandbox_class = String::new();
        let back = start_request_from_pb(&wire).expect("round trip");
        assert_eq!(back.sandbox_class, SandboxClass::default());
    }

    #[test]
    fn unknown_class_is_rejected_not_defaulted() {
        let mut wire = start_request_to_pb(&request());
        wire.sandbox_class = "gvisor".to_owned();
        assert!(start_request_from_pb(&wire).is_err());
    }

    #[test]
    fn zero_epoch_is_rejected() {
        let mut wire = start_request_to_pb(&request());
        wire.epoch = 0;
        assert!(start_request_from_pb(&wire).is_err());
    }

    #[test]
    fn bad_address_is_rejected() {
        let wire = v1::StartMachineResponse {
            machine_id: "m-1".to_owned(),
            addr: "not-an-socket".to_owned(),
        };
        assert!(matches!(
            endpoint_from_pb(&wire),
            Err(NodeError::BadAddress { .. })
        ));
    }
}
