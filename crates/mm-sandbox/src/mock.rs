//! 测试替身。没有 KVM 的机器上也能跑控制面全部逻辑。

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use mm_core::MachineId;

use crate::{MachineEndpoint, SandboxDriver, SandboxError, StartRequest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Start(MachineId),
    Drain(MachineId),
    Stop(MachineId),
}

#[derive(Default)]
struct State {
    running: BTreeMap<MachineId, MachineEndpoint>,
    calls: Vec<Call>,
    pending_failure: Option<SandboxError>,
    drain_delay: Option<Duration>,
    next_port: u16,
}

pub struct MockDriver {
    state: Mutex<State>,
}

impl Default for MockDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl MockDriver {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                next_port: 10_000,
                ..State::default()
            }),
        }
    }

    pub fn fail_next_start(&self, error: SandboxError) {
        self.lock().pending_failure = Some(error);
    }

    /// 让 `drain` 变慢，用于验证 drain 超时路径。
    pub fn block_drain(&self, delay: Duration) {
        self.lock().drain_delay = Some(delay);
    }

    pub fn unblock_drain(&self) {
        self.lock().drain_delay = None;
    }

    /// 调用序列，用于断言先后顺序。
    pub fn call_log(&self) -> Vec<Call> {
        self.calls()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    pub fn start_count(&self) -> usize {
        self.calls()
            .into_iter()
            .filter(|c| matches!(c, Call::Start(_)))
            .count()
    }

    pub fn stop_count(&self) -> usize {
        self.calls()
            .into_iter()
            .filter(|c| matches!(c, Call::Stop(_)))
            .count()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("mock driver lock")
    }
}

#[async_trait]
impl SandboxDriver for MockDriver {
    async fn start(&self, request: StartRequest) -> Result<MachineEndpoint, SandboxError> {
        let mut state = self.lock();
        state.calls.push(Call::Start(request.machine_id.clone()));

        if let Some(endpoint) = state.running.get(&request.machine_id) {
            return Ok(*endpoint);
        }
        if let Some(error) = state.pending_failure.take() {
            return Err(error);
        }

        let port = state.next_port;
        state.next_port += 1;
        let endpoint = MachineEndpoint {
            addr: SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), port)),
        };
        state.running.insert(request.machine_id, endpoint);
        Ok(endpoint)
    }

    async fn drain(&self, machine_id: &MachineId) -> Result<(), SandboxError> {
        let delay = {
            let mut state = self.lock();
            state.calls.push(Call::Drain(machine_id.clone()));
            state.drain_delay
        };
        // 不持锁等待：否则并发的 drain 会互相阻塞。
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    async fn stop(&self, machine_id: &MachineId) -> Result<(), SandboxError> {
        let mut state = self.lock();
        state.calls.push(Call::Stop(machine_id.clone()));
        state.running.remove(machine_id);
        Ok(())
    }

    async fn running(&self) -> Result<Vec<MachineId>, SandboxError> {
        Ok(self.lock().running.keys().cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{Epoch, SandboxClass, Spec, WorkspaceId};

    fn request(id: &str) -> StartRequest {
        StartRequest {
            machine_id: MachineId::parse(id).expect("valid"),
            workspace_id: WorkspaceId::parse("ws-1").expect("valid"),
            epoch: Epoch::initial(),
            spec: Spec::new(1, 1024).expect("valid"),
            sandbox_class: SandboxClass::Firecracker,
            broker_endpoint: "vsock://3".to_owned(),
        }
    }

    #[tokio::test]
    async fn start_is_idempotent() {
        let driver = MockDriver::new();
        let first = driver.start(request("m-1")).await.expect("start");
        let second = driver.start(request("m-1")).await.expect("start again");
        assert_eq!(first, second, "same machine must get the same address");
        assert_eq!(driver.start_count(), 2);
        assert_eq!(driver.running().await.expect("running").len(), 1);
    }

    #[tokio::test]
    async fn injected_failure_is_consumed_once() {
        let driver = MockDriver::new();
        driver.fail_next_start(SandboxError::StartFailed {
            machine_id: "m-1".to_owned(),
            reason: "test".to_owned(),
        });
        assert!(driver.start(request("m-1")).await.is_err());
        assert!(driver.start(request("m-1")).await.is_ok(), "第二个应当成功");
    }

    #[tokio::test]
    async fn drain_is_recorded() {
        let driver = MockDriver::new();
        let id = MachineId::parse("m-1").expect("valid");
        driver.drain(&id).await.expect("drain");
        driver.drain(&id).await.expect("drain again");
        assert_eq!(
            driver.call_log(),
            vec![Call::Drain(id.clone()), Call::Drain(id)],
            "drain 幂等但每次都留痕"
        );
    }

    #[tokio::test]
    async fn stop_is_idempotent() {
        let driver = MockDriver::new();
        let id = MachineId::parse("m-1").expect("valid");
        driver.start(request("m-1")).await.expect("start");
        driver.stop(&id).await.expect("stop");
        driver.stop(&id).await.expect("stop again");
        assert!(driver.running().await.expect("running").is_empty());
        assert_eq!(driver.stop_count(), 2);
    }
}
