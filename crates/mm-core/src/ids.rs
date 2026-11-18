use std::fmt;

/// 标识符。只接受非空、≤128 字节、`[A-Za-z0-9_-]`。
///
/// 解析在边界发生一次。内部代码信任已构造的值。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Identifier(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdError {
    Empty,
    TooLong { max: usize },
    BadChar { byte: u8 },
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "identifier is empty"),
            Self::TooLong { max } => write!(f, "identifier longer than {max} bytes"),
            Self::BadChar { byte } => write!(f, "identifier has illegal byte {byte:#x}"),
        }
    }
}

impl std::error::Error for IdError {}

const MAX_ID_LEN: usize = 128;

impl Identifier {
    pub fn parse(raw: &str) -> Result<Self, IdError> {
        if raw.is_empty() {
            return Err(IdError::Empty);
        }
        if raw.len() > MAX_ID_LEN {
            return Err(IdError::TooLong { max: MAX_ID_LEN });
        }
        if let Some(byte) = raw
            .bytes()
            .find(|b| !(b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_'))
        {
            return Err(IdError::BadChar { byte });
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Identifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! id_type {
    ($name:ident, $what:literal) => {
        #[doc = concat!($what, " 的标识符。")]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Identifier);

        impl $name {
            pub fn parse(raw: &str) -> Result<Self, IdError> {
                Identifier::parse(raw).map(Self)
            }

            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

id_type!(TenantId, "租户");
id_type!(WorkspaceId, "Workspace");
id_type!(MachineId, "Machine");
id_type!(WorkerId, "Worker");
id_type!(NodeId, "Node");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_typical_id() {
        let id = WorkspaceId::parse("ws_01H8-abc").expect("valid");
        assert_eq!(id.as_str(), "ws_01H8-abc");
    }

    #[test]
    fn rejects_empty() {
        assert_eq!(WorkspaceId::parse(""), Err(IdError::Empty));
    }

    #[test]
    fn rejects_too_long() {
        let long = "a".repeat(129);
        assert_eq!(
            WorkspaceId::parse(&long),
            Err(IdError::TooLong { max: MAX_ID_LEN })
        );
    }

    #[test]
    fn rejects_slash_and_space() {
        assert_eq!(
            WorkspaceId::parse("a/b"),
            Err(IdError::BadChar { byte: b'/' })
        );
        assert_eq!(
            WorkspaceId::parse("a b"),
            Err(IdError::BadChar { byte: b' ' })
        );
    }

    #[test]
    fn ids_of_different_kinds_do_not_mix() {
        // 编译期保证：不同类型无法互换。这里只证明两者都可用同一解析器。
        let ws = WorkspaceId::parse("x").expect("valid");
        let node = NodeId::parse("x").expect("valid");
        assert_eq!(ws.as_str(), node.as_str());
    }
}
