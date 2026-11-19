# broker 随 Machine 起停，状态平面随 Workspace 存活

一个 broker 进程只服务一台 Machine。它通过 vsock 与该 Machine 的 `computerd` 通信，负责脏页记账、组提交与懒读。Workspace 的状态平面（`HEAD`、`generation`、`blk`、`manifests`、`tree`）不属于任何 broker，它在对象存储里，跨 Machine 存活。

## 后果

- **`fsync` 的语义落在 broker 上。** 它返回时组提交已完成；broker 随 Machine 消失，所以没有"事后异步补传"这种模糊状态。
- **脏页上限分两级，归属不同。** 每 Machine 256 MiB 由 broker 自己执行；每 Node 8 GiB 由节点侧汇总执行（broker 只看得见自己的脏页）。后者由 `DirtyBudget` 承担，`mm-node-agent` 在准入新 Machine 前先申请额度。
- **换 Node 后缓存变冷。** 上一台 Node 的页缓存随 broker 进程消失，resume 后首次缺页要回对象存储。这是 `first_fault_seconds` 成为独立 SLI 的原因；它不进 `activation_latency`。
- **单写者仍由 epoch 与 `HEAD` 保证。** broker 数量不构成风险：同一 Workspace 同时只可能有一个 Lease，也就只有一个 broker 能提交成功，其余在提交前被 `EPOCH_STALE` 挡住并自杀。

## 被否决的方案

**一个 broker 服务一个 Workspace 的整个生命周期。** 那样 broker 与 Machine 解耦，`fsync` 时可能没有 Machine 可写，脏页要跨 resume 保留；而 vsock 的 UDS 路径本来就按 `<machine_id>` 分（见 overview §3.6），一个 Workspace 级的 broker 反而要维护多条连接与多份 epoch 视图。收益只是省一个进程。
