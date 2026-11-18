# Exec 走数据面，执行身份绑到 Machine 与 Epoch

`Exec` 由 `mm-proxy` 承接并把帧转发到 Node 的 broker，再由 broker 经 vsock 下发 `computerd`。`mm-controller` 只负责 `EnsureRunning`、Lease 与准入。执行身份是 `exec_id = (machine_id, epoch, seq)`。

## 后果

- **控制面不再转发数据面流量。** 输出是长流。让它穿 controller 会把控制面变成瓶颈，也让 controller 副本重启打断正在跑的命令。
- **`exec_id` 只属于一个 Machine 的一个 Epoch。** 换代后旧 id 一律 `EEXEC_LOST`，带原 `machine_id` 与 `epoch`。
- **「丢失」与「不存在」是两种事实。** 不存在的 id 返回 `ENOENT`，不合并成同一个错误。否则调用方无法区分「我传错了 id」与「执行被换代打断」。
- **命令不重放。** 传输在 spawn 之后断开时，proxy 无法判断命令是否已开始。此时报 `EEXEC_LOST`，由调用方决定是否重提。
- **断连即终止进程。** 不留后台进程。`GetExec` 仍可查终态与尾窗，但不提供事件流续传。
- **幂等键与执行身份正交。** 同键在 24 小时内返回原结果；即使 Machine 已换，也不重跑。
- **尾窗在 proxy 内存，全文进 Workspace。** 输出限额只有一处实现（§7.4），后端不得各自定义。
- **执行记录落 Postgres。** 只存 id、状态、退出码、尾窗摘要与全文路径。不存全量输出。

## 被否决的方案

**`Exec` 放控制面（`Exec` 作为 controller 的 gRPC 方法）。** 与「controller 不转发数据面流量」直接冲突，且带来两个失败模式：controller 滚动升级打断执行；输出流把控制面连接占满。

**由 proxy 直接拨 guest。** guest 没有可达的入站网络。所有到 guest 的流量统一走 broker 的 vsock 服务，才能只维护一处认证与端口表。

**`exec_id` 用全局随机数，不绑 Machine。** 换代后旧 id 会落到新进程，等于把「已经丢了的执行」伪装成「还在跑」。上游用 runtime UUID 做同一件事（computer.md I7）。

**断连后让进程继续跑，之后靠 `GetExec` 收尾。** 对 agent 场景是隐性资源泄漏：调用方走了，进程还在烧 CPU，而且没人读输出。上游同样按断连终止处理（computer.md §5.5）。
