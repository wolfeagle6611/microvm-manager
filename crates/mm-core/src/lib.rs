//! 领域类型。不依赖 IO，不含业务编排。
//!
//! 这里定义不可表达的状态：非法迁移在类型层面返回错误，非法 Epoch 无法构造。

pub mod ids;
pub mod lease;
pub mod machine;
pub mod node;
pub mod spec;

pub use ids::{IdError, MachineId, NodeId, TenantId, WorkerId, WorkspaceId};
pub use lease::{Epoch, Lease, LeaseError};
pub use machine::{Machine, MachineEvent, MachineState, TransitionError};
pub use node::NodeState;
pub use spec::{SandboxClass, Spec, SpecError, TierError, DEFAULT_TIERS};
