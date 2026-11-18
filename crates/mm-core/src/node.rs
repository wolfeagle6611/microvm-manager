use std::fmt;

/// Node 的存活状态。`Active` 之外的三态都表示"别往它上面放新 Machine"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeState {
    Active,
    /// 心跳迟到，但还在宽限窗口内。原 Node 可能只是网络抖动。
    Suspect,
    /// 宽限期已过。受影响的 Workspace 必须递增 Epoch 以停掉旧写者。
    Dead,
    /// 管理员主动下线，用于升级与维护。
    Draining,
}

impl NodeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspect => "suspect",
            Self::Dead => "dead",
            Self::Draining => "draining",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "suspect" => Some(Self::Suspect),
            "dead" => Some(Self::Dead),
            "draining" => Some(Self::Draining),
            _ => None,
        }
    }

    /// 是否应当拒绝新的 Machine。
    pub fn refuses_new_machines(self) -> bool {
        !matches!(self, Self::Active)
    }
}

impl fmt::Display for NodeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_strings_round_trip() {
        for state in [
            NodeState::Active,
            NodeState::Suspect,
            NodeState::Dead,
            NodeState::Draining,
        ] {
            assert_eq!(NodeState::parse(state.as_str()), Some(state));
        }
        assert_eq!(NodeState::parse("gone"), None);
    }

    #[test]
    fn only_active_accepts_new_machines() {
        assert!(!NodeState::Active.refuses_new_machines());
        for state in [NodeState::Suspect, NodeState::Dead, NodeState::Draining] {
            assert!(state.refuses_new_machines(), "{state} 不该接新机");
        }
    }
}
