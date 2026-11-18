# mm-proto

线上契约与错误码。阶段一只落这两样，业务逻辑不算这里。

## 文件

| 文件 | 内容 | 承载方 |
|---|---|---|
| `proto/mm/v1/common.proto` | `StreamResult`、`Status` | 两侧共用 |
| `proto/mm/v1/errors.proto` | `MmErrorDetail` | 两侧共用 |
| `proto/mm/v1/exec.proto` | `ExecService`：`Exec` / `GetExec` / `KillExec` | mm-proxy（数据面） |
| `proto/mm/v1/control.proto` | `ControlService`：Workspace / Lease / 池 / 用量 | mm-controller |
| `proto/mm/v1/internal.proto` | `InternalService.Hello`：vsock 握手 | mm-broker ↔ computerd |
| `proto/mm/v1/node.proto` | `NodeService` 起停排干与对账；`NodeControl` 注册与心跳 | mm-controller ↔ mm-node-agent |

`computerd` 的文件系统与 exec RPC 由它自己的协议承担。本仓只固定握手，因为版本协商是平台的责任。

## 五条规则

1. **字段号一经发布不再复用。** 删除字段写 `reserved`。
2. **枚举 0 值必须是 `*_UNSPECIFIED`。** 值名带枚举名前缀，避免包内重名。
3. **载荷一律 `bytes`。** 输出不转码。文本编码由调用方决定。
4. **码是字符串，不是枚举。** 码表在 `docs/design/errors.md`。新增码先改文档，再改 `MmErrorDetail` 的用法。
5. **一个 RPC 一个方法。** 不把 `GetExec` 塞进 `Exec` 流里做双向复用。

## 生成

`build.rs` 用 `tonic-prost-build` 生成 server 与 client。需要 `protoc`（>= 27）。

```sh
cargo build -p mm-proto
cargo test  -p mm-proto
```

只校验 proto 语法，不需要 Rust 工具链：

```sh
protoc -I proto --descriptor_set_out=/tmp/mm.desc proto/mm/v1/*.proto
```

## 错误码实现

`src/lib.rs` 提供 `Code`、`as_str`、`grpc()`、`http()`、`retry()`、`MmError`。

| 项 | 约定 |
|---|---|
| 线上字符串 | `Code::as_str()`，与 `docs/design/errors.md` §2 逐行对应 |
| gRPC | `MmError::to_status()` 把 `MmErrorDetail` 放进二元 metadata `mm-error-bin` |
| HTTP | 取 `MmErrorDetail` 的 JSON 编码，放进响应体 `error` 字段 |
| 未知码 | `code_from_str()` 返回 `None`。调用方自行降级，不猜 |

`INTERNAL` 里的三个码没有 gRPC 码，也没有 HTTP 码。这条由测试守，不靠约定。

## 未定

- `SuspendResponse` 目前为空。需要回传 drain 时长时再加字段，不加方法。
- `Workspace.spec` 是档位标识，不是数值。档位表属于容量配置，不进 proto。
