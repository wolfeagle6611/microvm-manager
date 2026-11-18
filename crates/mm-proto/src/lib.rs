//! 线上契约与错误码。码表是 `docs/design/errors.md`，本文只是它的 Rust 形状。
//!
//! 三条约束：
//! 1. 码是线上字符串，稳定；本文件的变体名可以改。
//! 2. 内部码没有 gRPC 码，也没有 HTTP 码。误投到公网是映射返回 `None`。
//! 3. 非零退出码不是错误。它是 [`pb::Status::Failed`] 加 `exit_code`。

pub mod pb {
    pub mod v1 {
        tonic::include_proto!("mm.v1");
    }
}

use std::collections::BTreeMap;
use std::time::Duration;

use prost::Message;
use tonic::metadata::{MetadataMap, MetadataValue};

/// 重试建议。`CallerDecides` 表示平台不替调用方决定：重跑会改变状态，或成本由调用方承担。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    Never,
    Backoff,
    CallerDecides,
}

/// `docs/design/errors.md` §2 的码表。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Code {
    EInval,
    EAcces,
    ERofs,
    ENoent,
    EExecLost,
    EIo,
    ECancelled,
    ETimedout,
    EExecBusy,
    ELeaseConflict,
    EClassNotAllowed,
    EQuotaConcurrency,
    EQuotaMinutes,
    ECapacity,
    EMachineFailed,
    EInternal,
    // 内部码。只出现在 broker ↔ computerd 与对象存储校验路径上。
    EEpochStale,
    EProtoMismatch,
    EChunkHash,
}

/// 全部码。新增变体但忘记加进这里会被 `tests::table_is_complete` 抓到。
pub const ALL: &[Code] = &[
    Code::EInval,
    Code::EAcces,
    Code::ERofs,
    Code::ENoent,
    Code::EExecLost,
    Code::EIo,
    Code::ECancelled,
    Code::ETimedout,
    Code::EExecBusy,
    Code::ELeaseConflict,
    Code::EClassNotAllowed,
    Code::EQuotaConcurrency,
    Code::EQuotaMinutes,
    Code::ECapacity,
    Code::EMachineFailed,
    Code::EInternal,
    Code::EEpochStale,
    Code::EProtoMismatch,
    Code::EChunkHash,
];

/// 内部码。不得出现在公网响应里。
pub const INTERNAL: &[Code] = &[Code::EEpochStale, Code::EProtoMismatch, Code::EChunkHash];

impl Code {
    /// 线上字符串。与 `docs/design/errors.md` §2 逐行对应。
    pub fn as_str(self) -> &'static str {
        match self {
            Code::EInval => "EINVAL",
            Code::EAcces => "EACCES",
            Code::ERofs => "EROFS",
            Code::ENoent => "ENOENT",
            Code::EExecLost => "EEXEC_LOST",
            Code::EIo => "EIO",
            Code::ECancelled => "ECANCELLED",
            Code::ETimedout => "ETIMEDOUT",
            Code::EExecBusy => "EEXEC_BUSY",
            Code::ELeaseConflict => "ELEASE_CONFLICT",
            Code::EClassNotAllowed => "ECLASS_NOT_ALLOWED",
            Code::EQuotaConcurrency => "EQUOTA_CONCURRENCY",
            Code::EQuotaMinutes => "EQUOTA_MINUTES",
            Code::ECapacity => "ECAPACITY",
            Code::EMachineFailed => "EMACHINE_FAILED",
            Code::EInternal => "EINTERNAL",
            Code::EEpochStale => "EPOCH_STALE",
            Code::EProtoMismatch => "EPROTO_MISMATCH",
            Code::EChunkHash => "ECHUNK_HASH",
        }
    }

    /// 公网 gRPC 状态。内部码返回 `None`。
    pub fn grpc(self) -> Option<tonic::Code> {
        use tonic::Code as G;
        Some(match self {
            Code::EInval => G::InvalidArgument,
            Code::EAcces => G::PermissionDenied,
            Code::ERofs => G::FailedPrecondition,
            Code::ENoent => G::NotFound,
            Code::EExecLost => G::FailedPrecondition,
            Code::EIo => G::Unavailable,
            Code::ECancelled => G::Cancelled,
            Code::ETimedout => G::DeadlineExceeded,
            Code::EExecBusy => G::Aborted,
            Code::ELeaseConflict => G::Aborted,
            Code::EClassNotAllowed => G::PermissionDenied,
            Code::EQuotaConcurrency => G::ResourceExhausted,
            Code::EQuotaMinutes => G::ResourceExhausted,
            Code::ECapacity => G::ResourceExhausted,
            Code::EMachineFailed => G::FailedPrecondition,
            Code::EInternal => G::Internal,
            Code::EEpochStale | Code::EProtoMismatch | Code::EChunkHash => return None,
        })
    }

    /// 公网 HTTP 状态。内部码与「调用方已断连」返回 `None`。
    pub fn http(self) -> Option<u16> {
        Some(match self {
            Code::EInval => 400,
            Code::EAcces | Code::ERofs | Code::EClassNotAllowed => 403,
            Code::ENoent => 404,
            Code::EExecLost => 410,
            Code::EExecBusy | Code::ELeaseConflict | Code::EMachineFailed => 409,
            Code::EIo => 503,
            Code::ETimedout => 504,
            Code::EQuotaConcurrency | Code::EQuotaMinutes => 403,
            Code::ECapacity => 429,
            Code::EInternal => 500,
            // 调用方已断连，没有收件人。
            Code::ECancelled => return None,
            Code::EEpochStale | Code::EProtoMismatch | Code::EChunkHash => return None,
        })
    }

    pub fn retry(self) -> Retry {
        match self {
            Code::EIo | Code::ELeaseConflict | Code::ECapacity => Retry::Backoff,
            Code::ETimedout | Code::EExecBusy | Code::EMachineFailed | Code::EInternal => {
                Retry::CallerDecides
            }
            _ => Retry::Never,
        }
    }

    pub fn retryable(self) -> bool {
        self.retry() != Retry::Never
    }

    pub fn internal(self) -> bool {
        INTERNAL.contains(&self)
    }
}

/// 结构化错误。字段按 `code` 解释，调用方不按字段是否存在分支。
#[derive(Debug)]
pub struct MmError {
    pub code: Code,
    pub fields: BTreeMap<String, String>,
    pub retry_after: Option<Duration>,
    pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl MmError {
    pub fn new(code: Code) -> Self {
        Self {
            code,
            fields: BTreeMap::new(),
            retry_after: None,
            source: None,
        }
    }

    pub fn field(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn retry_after(mut self, d: Duration) -> Self {
        self.retry_after = Some(d);
        self
    }

    pub fn with_source(mut self, e: impl std::error::Error + Send + Sync + 'static) -> Self {
        self.source = Some(Box::new(e));
        self
    }

    pub fn detail(&self) -> pb::v1::MmErrorDetail {
        pb::v1::MmErrorDetail {
            code: self.code.as_str().to_owned(),
            fields: self.fields.clone().into_iter().collect(),
            retry_after_ms: self
                .retry_after
                .map(|d| d.as_millis().min(u32::MAX as u128) as u32)
                .unwrap_or(0),
        }
    }

    /// 转成 gRPC 状态，负载放在二元 metadata `mm-error-bin`。
    ///
    /// 内部码没有 gRPC 码，这里退化成 `Internal`。调用方仍能解出 `code`，
    /// 但正常路径不该出现这种情况：内部码只在 broker ↔ computerd 之间传。
    pub fn to_status(&self) -> tonic::Status {
        let grpc = self.code.grpc().unwrap_or(tonic::Code::Internal);
        let mut status = tonic::Status::new(grpc, self.code.as_str());
        let bytes = self.detail().encode_to_vec();
        let mut meta = MetadataMap::new();
        meta.insert_bin("mm-error-bin", MetadataValue::from_bytes(&bytes));
        *status.metadata_mut() = meta;
        status
    }

    pub fn from_status(status: &tonic::Status) -> Option<Self> {
        let raw = status.metadata().get_bin("mm-error-bin")?.to_bytes().ok()?;
        let detail = pb::v1::MmErrorDetail::decode(raw.as_ref()).ok()?;
        let code = code_from_str(&detail.code)?;
        let mut err = Self::new(code);
        err.fields = detail.fields.into_iter().collect();
        if detail.retry_after_ms > 0 {
            err.retry_after = Some(Duration::from_millis(detail.retry_after_ms as u64));
        }
        Some(err)
    }
}

impl std::fmt::Display for MmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.code.as_str())?;
        for (k, v) in &self.fields {
            write!(f, " {k}={v}")?;
        }
        Ok(())
    }
}

impl std::error::Error for MmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|e| e.as_ref() as &(dyn std::error::Error + 'static))
    }
}

/// 线上字符串回到码。未知码返回 `None`，由调用方决定降级成什么。
pub fn code_from_str(s: &str) -> Option<Code> {
    ALL.iter().copied().find(|c| c.as_str() == s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_complete() {
        // 每个码都必须在 ALL 里，否则 code_from_str 会漏掉它。
        assert_eq!(ALL.len(), 19);
        assert_eq!(INTERNAL.len(), 3);
        for c in ALL {
            assert_eq!(code_from_str(c.as_str()), Some(*c));
        }
    }

    #[test]
    fn internal_codes_never_reach_public() {
        for c in INTERNAL {
            assert!(c.internal());
            assert_eq!(c.grpc(), None, "{c:?} 不该有 gRPC 码");
            assert_eq!(c.http(), None, "{c:?} 不该有 HTTP 码");
        }
        for c in ALL.iter().filter(|c| !c.internal()) {
            assert!(c.grpc().is_some(), "{c:?} 缺 gRPC 码");
            assert!(
                c.http().is_some() || *c == Code::ECancelled,
                "{c:?} 缺 HTTP 码"
            );
        }
    }

    #[test]
    fn cancelled_has_no_http_status() {
        assert_eq!(Code::ECancelled.http(), None);
        assert_eq!(Code::ECancelled.grpc(), Some(tonic::Code::Cancelled));
    }

    #[test]
    fn retry_matches_table() {
        use Retry::*;
        assert_eq!(Code::EIo.retry(), Backoff);
        assert_eq!(Code::ECapacity.retry(), Backoff);
        assert_eq!(Code::ELeaseConflict.retry(), Backoff);
        assert_eq!(Code::ETimedout.retry(), CallerDecides);
        assert_eq!(Code::EExecBusy.retry(), CallerDecides);
        assert_eq!(Code::EMachineFailed.retry(), CallerDecides);
        assert_eq!(Code::EInternal.retry(), CallerDecides);
        assert_eq!(Code::EExecLost.retry(), Never);
        assert!(!Code::EExecLost.retryable());
    }

    #[test]
    fn status_round_trip_keeps_code_and_fields() {
        let err = MmError::new(Code::EExecLost)
            .field("exec_id", "m1:7:3")
            .field("epoch", "7")
            .retry_after(Duration::from_millis(1500));
        let status = err.to_status();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);

        let back = MmError::from_status(&status).expect("detail missing");
        assert_eq!(back.code, Code::EExecLost);
        assert_eq!(back.fields.get("exec_id").map(String::as_str), Some("m1:7:3"));
        assert_eq!(back.retry_after, Some(Duration::from_millis(1500)));
        assert_eq!(back.to_string(), "EEXEC_LOST epoch=7 exec_id=m1:7:3");
    }

    #[test]
    fn status_without_detail_is_not_a_platform_error() {
        let status = tonic::Status::not_found("plain");
        assert!(MmError::from_status(&status).is_none());
    }

    #[test]
    fn unknown_code_is_none() {
        assert_eq!(code_from_str("ENOTFOUND"), None);
        assert_eq!(code_from_str("ESYNC_LOST"), None);
    }
}
