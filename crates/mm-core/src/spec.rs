use std::fmt;

/// vCPU 与内存的档位。WarmPool 分组、配额与计量的单位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Spec {
    vcpu: u8,
    mem_mib: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecError {
    ZeroVcpu,
    ZeroMem,
    VcpuTooLarge { max: u8 },
    MemTooLarge { max: u32 },
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroVcpu => write!(f, "vcpu must be >= 1"),
            Self::ZeroMem => write!(f, "memory must be >= 1 MiB"),
            Self::VcpuTooLarge { max } => write!(f, "vcpu must be <= {max}"),
            Self::MemTooLarge { max } => write!(f, "memory must be <= {max} MiB"),
        }
    }
}

impl std::error::Error for SpecError {}

const MAX_VCPU: u8 = 32;
const MAX_MEM_MIB: u32 = 256 * 1024;

impl Spec {
    pub fn new(vcpu: u8, mem_mib: u32) -> Result<Self, SpecError> {
        if vcpu == 0 {
            return Err(SpecError::ZeroVcpu);
        }
        if vcpu > MAX_VCPU {
            return Err(SpecError::VcpuTooLarge { max: MAX_VCPU });
        }
        if mem_mib == 0 {
            return Err(SpecError::ZeroMem);
        }
        if mem_mib > MAX_MEM_MIB {
            return Err(SpecError::MemTooLarge { max: MAX_MEM_MIB });
        }
        Ok(Self { vcpu, mem_mib })
    }

    pub fn vcpu(&self) -> u8 {
        self.vcpu
    }

    pub fn mem_mib(&self) -> u32 {
        self.mem_mib
    }
}

/// 默认档位表。档位名是线上契约（`Workspace.spec`），数值 `Spec` 是内部表示。
///
/// 档位属于容量配置：改表不改协议。未知档位名返回 `EINVAL`。
pub const DEFAULT_TIERS: &[(&str, u8, u32)] = &[
    ("1c1g", 1, 1024),
    ("2c2g", 2, 2048),
    ("4c8g", 4, 8192),
    ("8c16g", 8, 16384),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TierError {
    Unknown { name: String },
}

impl fmt::Display for TierError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { name } => write!(f, "unknown spec tier {name:?}"),
        }
    }
}

impl std::error::Error for TierError {}

impl Spec {
    /// 线上档位名 → 数值规格。解析在边界发生一次。
    pub fn from_tier(name: &str) -> Result<Self, TierError> {
        let (_, vcpu, mem_mib) = DEFAULT_TIERS
            .iter()
            .find(|(tier, _, _)| *tier == name)
            .ok_or_else(|| TierError::Unknown {
                name: name.to_owned(),
            })?;
        Spec::new(*vcpu, *mem_mib).map_err(|_| TierError::Unknown {
            name: name.to_owned(),
        })
    }

    /// 数值规格 → 档位名。不是标准档位时返回 `None`。
    pub fn tier(&self) -> Option<&'static str> {
        DEFAULT_TIERS
            .iter()
            .find(|(_, vcpu, mem_mib)| *vcpu == self.vcpu && *mem_mib == self.mem_mib)
            .map(|(tier, _, _)| *tier)
    }
}

/// Machine 的底层隔离实现类别。决定节点上由哪个驱动起机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum SandboxClass {
    #[default]
    Firecracker,
    Kata,
}

impl SandboxClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Firecracker => "firecracker",
            Self::Kata => "kata",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "firecracker" => Some(Self::Firecracker),
            "kata" => Some(Self::Kata),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_spec() {
        let spec = Spec::new(2, 2048).expect("valid");
        assert_eq!((spec.vcpu(), spec.mem_mib()), (2, 2048));
    }

    #[test]
    fn rejects_zero_dimensions() {
        assert_eq!(Spec::new(0, 1024), Err(SpecError::ZeroVcpu));
        assert_eq!(Spec::new(1, 0), Err(SpecError::ZeroMem));
    }

    #[test]
    fn rejects_oversized() {
        assert_eq!(
            Spec::new(MAX_VCPU + 1, 1024),
            Err(SpecError::VcpuTooLarge { max: MAX_VCPU })
        );
        assert_eq!(
            Spec::new(1, MAX_MEM_MIB + 1),
            Err(SpecError::MemTooLarge { max: MAX_MEM_MIB })
        );
    }

    #[test]
    fn tier_names_round_trip() {
        for (name, vcpu, mem_mib) in DEFAULT_TIERS {
            let spec = Spec::from_tier(name).expect("known tier");
            assert_eq!((spec.vcpu(), spec.mem_mib()), (*vcpu, *mem_mib));
            assert_eq!(spec.tier(), Some(*name));
        }
    }

    #[test]
    fn unknown_tier_is_rejected() {
        assert_eq!(
            Spec::from_tier("9c999g"),
            Err(TierError::Unknown {
                name: "9c999g".to_owned()
            })
        );
    }

    #[test]
    fn non_standard_spec_has_no_tier() {
        let spec = Spec::new(3, 3000).expect("valid");
        assert_eq!(spec.tier(), None);
    }

    #[test]
    fn spec_is_a_pool_key() {
        // Spec 必须是 Hash + Eq，才能作为 WarmPool 的分组键。
        use std::collections::HashMap;
        let mut pools: HashMap<(Spec, SandboxClass), u32> = HashMap::new();
        let a = Spec::new(2, 2048).expect("valid");
        let b = Spec::new(2, 2048).expect("valid");
        pools.insert((a, SandboxClass::Firecracker), 5);
        assert_eq!(pools.get(&(b, SandboxClass::Firecracker)), Some(&5));
    }
}
