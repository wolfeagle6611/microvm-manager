# 错误码

本文件是错误码表的唯一权威。`crates/mm-proto/src/lib.rs` 的 `Code` 是它的 Rust 形状。
新增码的顺序是：先改本文件，再改 `Code`、`ALL`、`grpc()`、`http()`、`retry()`。

## 1. 规则

1. 码是线上字符串，一经发布不再改名。Rust 变体名可以改。
2. 内部码没有 gRPC 码，也没有 HTTP 码。误投到公网时映射返回 `None`。
3. 非零退出码不是错误。它是 `Status::STATUS_FAILED` 加 `exit_code`，不带错误码。
4. 调用方按 `code` 分支，不按 `fields` 里字段是否存在分支。
5. 未知码：`code_from_str()` 返回 `None`，调用方自行降级，不猜。

## 2. 码表

`HTTP` 一列只对公网 HTTP 面生效；gRPC 面用 `gRPC` 一列。

| 码 | 何时出现 | gRPC | HTTP | 重试 |
|---|---|---|---|---|
| `EINVAL` | 请求参数非法：ID 格式、`spec` 未知、`cwd` 非绝对路径、超时超上限 | `InvalidArgument` | 400 | 否，改了再来 |
| `EACCES` | 调用方无权访问该 Workspace 或该 Tenant | `PermissionDenied` | 403 | 否 |
| `EROFS` | 写操作落在只读阶段，例如 drain 期间的写入 | `FailedPrecondition` | 403 | 否 |
| `ENOENT` | Workspace 或 Exec 不存在 | `NotFound` | 404 | 否 |
| `EEXEC_LOST` | `exec_id` 对应的执行已换代（Epoch 变了）或已回收 | `FailedPrecondition` | 410 | 否，重跑会改变状态 |
| `EIO` | 底层 IO 失败：对象存储不可达、块读写错误 | `Unavailable` | 503 | 是，退避 |
| `ECANCELLED` | 调用方断连或主动取消 | `Cancelled` | 无 | 否 |
| `ETIMEDOUT` | 执行超时，或 `suspend` 的 drain 超时 | `DeadlineExceeded` | 504 | 由调用方决定 |
| `EEXEC_BUSY` | 同一 Workspace 已有执行在跑，且请求未带 `allow_concurrent` | `Aborted` | 409 | 由调用方决定 |
| `ELEASE_CONFLICT` | 该 Workspace 的 Lease 被其他调用方持有 | `Aborted` | 409 | 由调用方决定，通常带 `retry_after_ms` |
| `ECLASS_NOT_ALLOWED` | 请求的 Sandbox Class 不在租户白名单内 | `PermissionDenied` | 403 | 否 |
| `EQUOTA_CONCURRENCY` | 租户并发 Machine 数已达上限 | `ResourceExhausted` | 403 | 否，客户自己扩容 |
| `EQUOTA_MINUTES` | 租户机时配额耗尽 | `ResourceExhausted` | 403 | 否，客户自己扩容 |
| `ECAPACITY` | 平台容量不足，池空且无法冷启 | `ResourceExhausted` | 429 | 是，退避；响应带 `retry_after_ms` |
| `EMACHINE_FAILED` | Machine 起机失败或中途死亡 | `FailedPrecondition` | 409 | 由调用方决定 |
| `EINTERNAL` | 平台自身错误 | `Internal` | 500 | 由调用方决定 |

配额与容量刻意分成两个 4xx：

- `403 EQUOTA_*` 表示"你该扩容了"，重试无用。
- `429 ECAPACITY` 表示"平台在扩容"，重试有用。

## 3. 内部码

只出现在 `broker ↔ computerd` 与对象存储校验路径上。公网不得出现，由 `tests::internal_codes_never_reach_public` 守。

| 码 | 何时出现 |
|---|---|
| `EPOCH_STALE` | broker 收到的写入或挂载请求携带的 Epoch 小于当前值。收到方必须立即停写，见 ADR-0002 |
| `EPROTO_MISMATCH` | `InternalService.Hello` 的协议版本不兼容，用于定位哪一侧旧 |
| `ECHUNK_HASH` | 传输块的内容哈希与元数据不符，块必须丢弃重取 |

## 4. 待定

以下语义尚未定稿。定稿前，实现方按当前 `Code` 表执行，不新增码。

1. `ETIMEDOUT` 现在承担两种触发：执行超时与 `suspend` 的 drain 超时。`overview.md` §3.2 写的是"drain 超时返回 409"，而本表的 HTTP 映射是 504。两者需选一：统一为 504，或 drain 超时改用 `EROFS` / `ELEASE_CONFLICT` 一类 409 码。
2. `EROFS` 的确切触发点未定：drain 期间的写入是否拒绝、还是排队。
3. `EEXEC_LOST` 的保留窗口未定。`exec.proto` 的 `GetExec` 要求执行终态可查，但"断连即终止"（ADR-0001 的推论）没有说明终态保留多久。
