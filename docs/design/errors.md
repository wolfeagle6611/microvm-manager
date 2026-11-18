# 错误码

本文是 `mm-proto` 的错误码权威表。`mm-core`、`mm-store`、各服务都从这里取码。码是线上字符串，稳定；Rust 枚举名可以改。

## 1. 三条规则

1. **一个码一个意思。** 不许为同一事实在两个服务里各起一个名字。
2. **码走字符串，结构化字段走 map。** 调用方按 `code` 分支，不按字段是否存在分支。
3. **非零退出码不是错误。** 命令失败是 `Status::Failed` + `exit_code`，不是错误码。

## 2. 码表

| 码 | 含义 | 面 | gRPC | HTTP | 可重试 | 字段 |
|---|---|---|---|---|---|---|
| `EINVAL` | 参数不合法：相对路径、`..` 越界、缺必填 | 公网 | `InvalidArgument` | 400 | 否 | `path` |
| `EACCES` | 权限拒绝：符号链接越界、租户不匹配 | 公网 | `PermissionDenied` | 403 | 否 | `path` |
| `EROFS` | 写只读区：`/.mm`、只读挂载根 | 公网 | `FailedPrecondition` | 403 | 否 | `path` |
| `ENOENT` | 对象不存在：路径、`exec_id` 从未存在、Ignore Path 对外不可见 | 公网 | `NotFound` | 404 | 否 | `path` / `exec_id` |
| `EEXEC_LOST` | 执行属于已消失的 Machine 或旧 Epoch | 公网 | `FailedPrecondition` | 410 | 否 | `exec_id`, `machine_id`, `epoch` |
| `EIO` | 底层读失败：broker 不可达、对象存储错误 | 公网 | `Unavailable` | 503 | 是（换请求，不重放同一 exec） | `path` |
| `ECANCELLED` | 调用方取消，或断连导致终止 | 公网 | `Cancelled` | —（连接已断） | 否 | `exec_id` |
| `ETIMEDOUT` | 超过 `timeout` 上限，或 suspend drain 超时 | 公网 | `DeadlineExceeded` | 504 | 是（drain 超时）/ 否（exec 超时） | `exec_id` / `timeout_ms` |
| `EEXEC_BUSY` | 同 Workspace 已有执行在跑，且未给 `allow_concurrent` | 公网 | `Aborted` | 409 | 是（等前一条结束） | `workspace_id`, `running_exec_id` |
| `ELEASE_CONFLICT` | Workspace 已有 Lease | 公网 | `Aborted` | 409 | 是（稍后重试） | `workspace_id`, `holder` |
| `ECLASS_NOT_ALLOWED` | 请求的 Sandbox Class 不在租户白名单 | 公网 | `PermissionDenied` | 403 | 否 | `sandbox_class` |
| `EQUOTA_CONCURRENCY` | 租户并发 Machine 数超限 | 公网 | `ResourceExhausted` | 403 | 否（本窗口） | `tenant`, `limit` |
| `EQUOTA_MINUTES` | 租户月度机时超限 | 公网 | `ResourceExhausted` | 403 | 否（本窗口） | `tenant`, `limit` |
| `ECAPACITY` | 池无 Worker 且无法冷启 | 公网 | `ResourceExhausted` | 429 | 是（按 `retry_after_ms`） | `retry_after_ms` |
| `EMACHINE_FAILED` | Machine 启动或挂载失败，进入 `FAILED` | 公网 | `FailedPrecondition` | 409 | 是（重建 Lease 后重试） | `machine_id`, `phase` |
| `EINTERNAL` | 未分类的服务器错误 | 公网 | `Internal` | 500 | 是（有上限） | — |
| `EPOCH_STALE` | 写者持有的 Epoch 已过期 | 内部 | — | — | 否（写者自杀） | `epoch`, `current_epoch` |
| `EPROTO_MISMATCH` | vsock 握手版本不匹配 | 内部 | — | — | 否（Machine `FAILED`） | `want`, `got` |
| `ECHUNK_HASH` | chunk 内容与声明的哈希不符 | 内部 | — | — | 否 | `path`, `hash` |

`EPOCH_STALE`、`EPROTO_MISMATCH`、`ECHUNK_HASH` 只在内部面出现。它们不得出现在公网响应里。公网只看到 `EEXEC_LOST`、`EIO`、`ECAPACITY` 或 `EINTERNAL`。

## 3. 线上形状

```proto
message MmErrorDetail {
  string code = 1;                  // 上表的字符串，稳定
  map<string, string> fields = 2;   // 按 code 解释
  uint32 retry_after_ms = 3;        // 只对可重试码生效
}
```

gRPC 放在二元 metadata `mm-error-bin`（值为 `MmErrorDetail` 的 protobuf 编码）。HTTP 放在响应体的 `error` 字段。两处共用同一个 `MmErrorDetail`。

定义在 `crates/mm-proto/proto/mm/v1/errors.proto`。`protoc` 校验通过。

## 4. Rust 形状

```rust
pub enum Code { EInval, EAcces, ERofs, ENoEnt, EExecLost, EIo, ... }

impl Code {
    pub fn as_str(self) -> &'static str;   // 线上字符串
    pub fn grpc(self) -> Option<tonic::Code>;
    pub fn http(self) -> Option<u16>;
    pub fn retryable(self) -> bool;
}

pub struct MmError {
    pub code: Code,
    pub fields: BTreeMap<String, String>,
    pub retry_after: Option<Duration>,
    pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
}
```

四件事交给编译器守住：

1. 每个码必须有 `as_str`。新增变体不补映射就编译失败（`match` 穷尽）。
2. 内部码的 `grpc()` 与 `http()` 返回 `None`。误投到公网是类型错误，不是约定。
3. `retryable()` 与 §2 的表一一对应，用同一个 `match` 写。
4. `source` 只用于日志与堆栈，不进线上。

映射发生在服务边界。`mm-core`、`mm-store`、`mm-broker` 的内部函数只返回 `MmError`，不再各自拼字符串。

实现：`crates/mm-proto/src/lib.rs`。七个单测守着上表：表完整性、内部码无公网映射、`ECANCELLED` 无 HTTP 码、重试建议、`Status` 往返、无 detail 的 `Status`、未知码。

```sh
cargo test -p mm-proto
```

## 5. 重试语义

| 情形 | 做法 |
|---|---|
| `ECAPACITY`、`EIO` | 按 `retry_after_ms` 退避重试同一请求 |
| `ELEASE_CONFLICT` | 稍后重试。不排队，不阻塞 |
| `EINTERNAL` | 有上限的重试，超限就报给调用方 |
| `EEXEC_LOST`、`ETIMEDOUT`、`ECANCELLED` | 不自动重试。命令不重放，要不要重提由调用方决定 |
| 幂等键命中 | 直接返回原结果。不重跑，不看 Machine 是否还在 |

## 6. 不许新增的码

| 码 | 理由 | 用什么 |
|---|---|---|
| `ESYNC_LOST` | 本平台没有同步对端。丢掉的数据只在 Machine 销毁时出现 | `ENOENT` 或 `EIO` |
| `ENOTFOUND` / `EUNKNOWN` | 与 `ENOENT`、`EINTERNAL` 同义 | 复用 |
| `ETRUNCATED` | 截断是结果字段，不是错误 | `truncated=true` |
| 各服务私有码（如 `EBROKER_DOWN`） | 同一事实多一个名字 | `EIO` + `fields` |

## 7. 与 §7.5 路径规则、§3.6 握手、§6.3 准入的对应

| 设计位置 | 码 |
|---|---|
| §7.5 相对路径、`..` 越界 | `EINVAL` |
| §7.5 符号链接越界 | `EACCES` |
| §7.5 写 `/.mm`、只读子树 | `EROFS` |
| §7.5 Ignore Path 对外不可见 | `ENOENT` |
| §4.4 broker 不可达 | `EIO` |
| §3.5 / §7.3 执行身份 | `EEXEC_LOST`、`ENOENT`、`ECANCELLED`、`ETIMEDOUT` |
| §7.3 同 Workspace 并发 | `EEXEC_BUSY` |
| §3.4 状态机进 `FAILED` | `EMACHINE_FAILED` |
| §3.6 版本握手 | `EPROTO_MISMATCH`（内部） |
| §6.3 准入 | `ELEASE_CONFLICT`、`ECLASS_NOT_ALLOWED`、`EQUOTA_*`、`ECAPACITY` |
