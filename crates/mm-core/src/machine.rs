use std::fmt;

use crate::ids::{MachineId, NodeId, WorkerId, WorkspaceId};
use crate::lease::Epoch;
use crate::spec::{SandboxClass, Spec};

/// Machine 的生命周期状态。终态是 `Stopped` 与 `Failed`，没有出边。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineState {
    Pending,
    Starting,
    Mounted,
    Ready,
    Draining,
    Stopped,
    Failed,
}

/// 推动状态机的事件。事件由控制面发出，节点只上报观测值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineEvent {
    Begin,
    Mounted,
    Ready,
    Drain,
    Stopped,
    Fail,
}

impl MachineState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }

    /// 迁移表。系统的唯一一份状态机定义。
    pub fn on(self, event: MachineEvent) -> Option<Self> {
        use MachineEvent as E;
        use MachineState as S;
        match (self, event) {
            (S::Pending, E::Begin) => Some(S::Starting),
            (S::Starting, E::Mounted) => Some(S::Mounted),
            (S::Mounted, E::Ready) => Some(S::Ready),
            (S::Ready, E::Drain) => Some(S::Draining),
            (S::Draining, E::Stopped) => Some(S::Stopped),
            (S::Pending | S::Starting | S::Mounted | S::Ready | S::Draining, E::Fail) => {
                Some(S::Failed)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Starting => "starting",
            Self::Mounted => "mounted",
            Self::Ready => "ready",
            Self::Draining => "draining",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    /// 存储层的边界解析。不认识的值返回 `None`，不静默降级。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "starting" => Some(Self::Starting),
            "mounted" => Some(Self::Mounted),
            "ready" => Some(Self::Ready),
            "draining" => Some(Self::Draining),
            "stopped" => Some(Self::Stopped),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionError {
    pub from: MachineState,
    pub event: MachineEvent,
}

impl fmt::Display for MachineState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no transition {:?} -> {:?}", self.from, self.event)
    }
}

impl std::error::Error for TransitionError {}

/// 一次计算实例。绑定一个 Workspace 与一个 Epoch。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    id: MachineId,
    workspace_id: WorkspaceId,
    node_id: NodeId,
    worker_id: WorkerId,
    spec: Spec,
    sandbox_class: SandboxClass,
    epoch: Epoch,
    state: MachineState,
    /// CAS 令牌。每次成功迁移加一，存储层按它做条件更新。
    version: u64,
}

impl Machine {
    pub fn new(
        id: MachineId,
        worker_id: WorkerId,
        node_id: NodeId,
        workspace_id: WorkspaceId,
        spec: Spec,
        sandbox_class: SandboxClass,
        epoch: Epoch,
    ) -> Self {
        Self {
            id,
            workspace_id,
            node_id,
            worker_id,
            spec,
            sandbox_class,
            epoch,
            state: MachineState::Pending,
            version: 1,
        }
    }

    pub fn id(&self) -> &MachineId {
        &self.id
    }

    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    pub fn worker_id(&self) -> &WorkerId {
        &self.worker_id
    }

    pub fn spec(&self) -> Spec {
        self.spec
    }

    pub fn sandbox_class(&self) -> SandboxClass {
        self.sandbox_class
    }

    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    pub fn state(&self) -> MachineState {
        self.state
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// 推进状态机。失败时状态与版本都不变，因此可以被安全重试。
    pub fn apply(&mut self, event: MachineEvent) -> Result<(), TransitionError> {
        let next = self
            .state
            .on(event)
            .ok_or(TransitionError {
                from: self.state,
                event,
            })?;
        self.state = next;
        self.version += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> Machine {
        Machine::new(
            MachineId::parse("m-1").expect("valid"),
            WorkerId::parse("w-1").expect("valid"),
            NodeId::parse("n-1").expect("valid"),
            WorkspaceId::parse("ws-1").expect("valid"),
            Spec::new(1, 1024).expect("valid"),
            SandboxClass::Firecracker,
            Epoch::initial(),
        )
    }

    fn drive(m: &mut Machine, events: &[MachineEvent]) {
        for event in events {
            m.apply(*event).expect("transition should be legal");
        }
    }

    #[test]
    fn walks_the_happy_path_to_stopped() {
        use MachineEvent as E;
        let mut m = machine();
        drive(&mut m, &[E::Begin, E::Mounted, E::Ready, E::Drain, E::Stopped]);
        assert_eq!(m.state(), MachineState::Stopped);
        assert!(m.state().is_terminal());
        assert_eq!(m.version(), 6);
    }

    #[test]
    fn terminal_states_have_no_outgoing_edges() {
        use MachineEvent as E;
        let mut stopped = machine();
        drive(&mut stopped, &[E::Begin, E::Mounted, E::Ready, E::Drain, E::Stopped]);
        for event in [E::Begin, E::Mounted, E::Ready, E::Drain, E::Fail] {
            assert_eq!(
                stopped.apply(event),
                Err(TransitionError {
                    from: MachineState::Stopped,
                    event
                })
            );
        }
        assert_eq!(stopped.version(), 6, "failed transition must not bump version");

        let mut failed = machine();
        failed.apply(E::Fail).expect("fail from pending");
        for event in [E::Begin, E::Fail] {
            assert!(failed.apply(event).is_err());
        }
    }

    #[test]
    fn cannot_skip_states() {
        use MachineEvent as E;
        let mut m = machine();
        assert_eq!(
            m.apply(E::Ready),
            Err(TransitionError {
                from: MachineState::Pending,
                event: E::Ready
            })
        );
        m.apply(E::Begin).expect("begin");
        assert!(m.apply(E::Drain).is_err(), "must mount and become ready first");
    }

    #[test]
    fn fail_is_allowed_from_every_non_terminal_state() {
        use MachineEvent as E;
        for prefix in [
            vec![],
            vec![E::Begin],
            vec![E::Begin, E::Mounted],
            vec![E::Begin, E::Mounted, E::Ready],
            vec![E::Begin, E::Mounted, E::Ready, E::Drain],
        ] {
            let mut m = machine();
            drive(&mut m, &prefix);
            m.apply(E::Fail).expect("fail should be legal");
            assert_eq!(m.state(), MachineState::Failed);
        }
    }

    #[test]
    fn double_drain_is_rejected_not_idempotent() {
        // 幂等由存储层的 version CAS 提供，领域层拒绝重复迁移。
        use MachineEvent as E;
        let mut m = machine();
        drive(&mut m, &[E::Begin, E::Mounted, E::Ready, E::Drain]);
        assert!(m.apply(E::Drain).is_err());
    }

    #[test]
    fn state_strings_round_trip_to_storage() {
        for state in [
            MachineState::Pending,
            MachineState::Starting,
            MachineState::Mounted,
            MachineState::Ready,
            MachineState::Draining,
            MachineState::Stopped,
            MachineState::Failed,
        ] {
            assert_eq!(MachineState::parse(state.as_str()), Some(state));
        }
        assert_eq!(MachineState::parse("bogus"), None);
    }

    #[test]
    fn version_is_a_cas_token() {
        let mut m = machine();
        let before = m.version();
        assert!(m.apply(MachineEvent::Ready).is_err());
        assert_eq!(m.version(), before);
        m.apply(MachineEvent::Begin).expect("begin");
        assert_eq!(m.version(), before + 1);
    }
}
