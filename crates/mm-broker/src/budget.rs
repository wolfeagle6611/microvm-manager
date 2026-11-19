//! 脏页预算。§5.2 的两级上限：每 Machine 256 MiB、每 Node 8 GiB。
//!
//! 归属说清楚：单机上限由 broker 自己执行（它就服务一台 Machine）；
//! 节点上限必须由节点侧汇总执行，因为 broker 只看得见自己的脏页。
//! 这个结构是给 `mm-node-agent` 用的：准入新 Machine 前先 `reserve`，
//! 拿不到额度就要求某些 Machine 提前刷盘，而不是让整台节点 OOM。

use std::collections::BTreeMap;

use mm_core::MachineId;

/// 每 Machine 的脏页上限。§5.2。
pub const DEFAULT_PER_MACHINE_MAX: usize = 256 * 1024 * 1024;
/// 每 Node 的脏页上限。§5.2：按物理内存配置，默认 8 GiB。
pub const DEFAULT_NODE_MAX: usize = 8 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BudgetError {
    #[error("machine would exceed its {limit} byte dirty limit")]
    MachineLimit { limit: usize },
    #[error("node would exceed its {limit} byte dirty limit")]
    NodeLimit { limit: usize },
}

/// 节点级脏页账本。纯记账，不做 IO。
#[derive(Debug, Clone)]
pub struct DirtyBudget {
    per_machine_max: usize,
    node_max: usize,
    machine: BTreeMap<MachineId, usize>,
}

impl DirtyBudget {
    pub fn new(per_machine_max: usize, node_max: usize) -> Self {
        Self {
            per_machine_max,
            node_max,
            machine: BTreeMap::new(),
        }
    }

    pub fn node_bytes(&self) -> usize {
        self.machine.values().sum()
    }

    pub fn machine_bytes(&self, machine: &MachineId) -> usize {
        self.machine.get(machine).copied().unwrap_or(0)
    }

    /// 申请额度。两级上限都要过。
    pub fn reserve(&mut self, machine: &MachineId, bytes: usize) -> Result<(), BudgetError> {
        let current = self.machine_bytes(machine);
        if current + bytes > self.per_machine_max {
            return Err(BudgetError::MachineLimit {
                limit: self.per_machine_max,
            });
        }
        if self.node_bytes() + bytes > self.node_max {
            return Err(BudgetError::NodeLimit {
                limit: self.node_max,
            });
        }
        self.machine.insert(machine.clone(), current + bytes);
        Ok(())
    }

    /// 刷盘后归还额度。
    pub fn release(&mut self, machine: &MachineId, bytes: usize) {
        let current = self.machine_bytes(machine);
        let remaining = current.saturating_sub(bytes);
        if remaining == 0 {
            self.machine.remove(machine);
        } else {
            self.machine.insert(machine.clone(), remaining);
        }
    }

    /// Machine 销毁时整笔销账。
    pub fn forget(&mut self, machine: &MachineId) {
        self.machine.remove(machine);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(raw: &str) -> MachineId {
        MachineId::parse(raw).expect("valid")
    }

    #[test]
    fn machine_limit_is_enforced() {
        let mut budget = DirtyBudget::new(100, 1_000);
        budget.reserve(&machine("m-1"), 100).expect("fits");
        assert_eq!(
            budget.reserve(&machine("m-1"), 1),
            Err(BudgetError::MachineLimit { limit: 100 })
        );
    }

    #[test]
    fn node_limit_is_enforced_across_machines() {
        // 每台 100，但节点只有 150：第二台只能要到 50。
        let mut budget = DirtyBudget::new(100, 150);
        budget.reserve(&machine("m-1"), 100).expect("fits");
        assert_eq!(
            budget.reserve(&machine("m-2"), 60),
            Err(BudgetError::NodeLimit { limit: 150 })
        );
        budget.reserve(&machine("m-2"), 50).expect("fits");
        assert_eq!(budget.node_bytes(), 150);
        assert_eq!(budget.machine_bytes(&machine("m-1")), 100);
        assert_eq!(budget.machine_bytes(&machine("m-2")), 50);
    }

    #[test]
    fn release_returns_capacity() {
        let mut budget = DirtyBudget::new(100, 100);
        budget.reserve(&machine("m-1"), 100).expect("fits");
        budget.release(&machine("m-1"), 100);
        assert_eq!(budget.node_bytes(), 0);
        assert_eq!(budget.machine_bytes(&machine("m-1")), 0);
        budget.reserve(&machine("m-2"), 100).expect("容量已归还");
    }

    #[test]
    fn forget_clears_a_dead_machine() {
        let mut budget = DirtyBudget::new(100, 100);
        budget.reserve(&machine("m-1"), 80).expect("fits");
        budget.forget(&machine("m-1"));
        assert_eq!(budget.node_bytes(), 0);
    }

    #[test]
    fn release_never_goes_negative() {
        let mut budget = DirtyBudget::new(100, 100);
        budget.reserve(&machine("m-1"), 10).expect("fits");
        budget.release(&machine("m-1"), 99);
        assert_eq!(budget.node_bytes(), 0);
    }
}
