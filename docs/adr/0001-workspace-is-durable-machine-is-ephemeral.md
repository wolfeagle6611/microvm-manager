# Workspace 是持久实体，Machine 是一次性计算

平台把用户的状态（Workspace）与执行环境（Machine）分开。suspend 会销毁 Machine，Workspace 不受影响。resume 从 WarmPool 取一台新 Worker，挂载同一个 Workspace。

## 后果

- **不做内存快照。** agent-substrate 这类系统用内存快照换取亚秒 resume；我们不需要，因为状态从来不在 Machine 的内存里。
- **suspend 终止所有进程。** 后台任务、长连接、编译中的进程全部丢失。这是对外契约的一部分，写进文档第一行。
- **Machine 崩溃是可重试事件。** 机器半路死掉不丢数据（未 fsync 的写入除外，见 ADR-0002）。调用方重试即可。
- **WarmPool 是延迟手段，不是快照手段。** 池里是活着的、已 boot 的 Worker，被绑定一次即消费掉。

## 被否决的方案

**内存快照 + 恢复**（agent-substrate 路线）。否决理由：我们的权威状态在对象存储里，快照只能补充进程内存；而进程内存对我们是不透明语义（TCP 连接、定时器、随机数连续性）。快照带来的收益是 resume 快，但我们的 resume 延迟由 WarmPool 解决，且预热池没有快照的存储与版本管理成本。
