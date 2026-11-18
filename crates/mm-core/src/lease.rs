use std::fmt;
use std::num::NonZeroU64;

use crate::ids::{MachineId, WorkspaceId};

/// 写入令牌。每次重建 Lease 时单调递增，只有持有当前 Epoch 的一方可以写 Workspace。
///
/// 零不可表达。只能从 `initial()`、`next()` 或存储层读出后经 `from_persisted()` 构造。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Epoch(NonZeroU64);

impl Epoch {
    pub fn initial() -> Self {
        Self(NonZeroU64::MIN)
    }

    /// 递增。溢出返回 `None`，不回绕。
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    /// 供存储层读出使用。零值被拒绝。
    pub fn from_persisted(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }

    pub fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseError {
    ZeroTtl,
    ExpiryOverflow,
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroTtl => write!(f, "ttl must be >= 1 ms"),
            Self::ExpiryOverflow => write!(f, "expiry overflows the clock"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// Workspace 与 Machine 的独占绑定。时间以 Unix 毫秒表示，判定是纯函数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    workspace_id: WorkspaceId,
    machine_id: MachineId,
    epoch: Epoch,
    expires_at_millis: u64,
}

impl Lease {
    pub fn grant(
        workspace_id: WorkspaceId,
        machine_id: MachineId,
        epoch: Epoch,
        ttl_millis: u64,
        now_millis: u64,
    ) -> Result<Self, LeaseError> {
        if ttl_millis == 0 {
            return Err(LeaseError::ZeroTtl);
        }
        let expires_at_millis = now_millis
            .checked_add(ttl_millis)
            .ok_or(LeaseError::ExpiryOverflow)?;
        Ok(Self {
            workspace_id,
            machine_id,
            epoch,
            expires_at_millis,
        })
    }

    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn machine_id(&self) -> &MachineId {
        &self.machine_id
    }

    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    pub fn expires_at_millis(&self) -> u64 {
        self.expires_at_millis
    }

    pub fn is_expired(&self, now_millis: u64) -> bool {
        now_millis >= self.expires_at_millis
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(raw: &str) -> WorkspaceId {
        WorkspaceId::parse(raw).expect("valid")
    }

    fn machine(raw: &str) -> MachineId {
        MachineId::parse(raw).expect("valid")
    }

    #[test]
    fn epoch_starts_at_one_and_increments() {
        let e1 = Epoch::initial();
        assert_eq!(e1.get(), 1);
        let e2 = e1.next().expect("no overflow");
        assert_eq!(e2.get(), 2);
        assert!(e2 > e1);
    }

    #[test]
    fn epoch_cannot_be_zero() {
        assert_eq!(Epoch::from_persisted(0), None);
        assert_eq!(Epoch::from_persisted(7).map(Epoch::get), Some(7));
    }

    #[test]
    fn epoch_does_not_wrap_on_overflow() {
        let max = Epoch::from_persisted(u64::MAX).expect("valid");
        assert_eq!(max.next(), None);
    }

    #[test]
    fn lease_expiry_is_half_open() {
        let lease = Lease::grant(
            ws("ws-1"),
            machine("m-1"),
            Epoch::initial(),
            1_000,
            10_000,
        )
        .expect("valid");
        assert!(!lease.is_expired(10_999));
        assert!(lease.is_expired(11_000));
        assert!(lease.is_expired(11_001));
    }

    #[test]
    fn lease_rejects_zero_ttl_and_overflow() {
        assert_eq!(
            Lease::grant(ws("ws-1"), machine("m-1"), Epoch::initial(), 0, 0),
            Err(LeaseError::ZeroTtl)
        );
        assert_eq!(
            Lease::grant(
                ws("ws-1"),
                machine("m-1"),
                Epoch::initial(),
                10,
                u64::MAX
            ),
            Err(LeaseError::ExpiryOverflow)
        );
    }
}
