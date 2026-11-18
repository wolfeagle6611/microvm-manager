# 对象存储是 Workspace 的权威副本，写入用 epoch fencing

Workspace 的权威副本存在对象存储里。Node 本地只有缓存，丢了不影响正确性。Workspace 因此可以跨 Node 移动，Node 故障后也能在别处恢复。

## 后果

- **移动一律从对象存储拉，不从上一台 Node 直传。** 否则源 Node 死亡后无法移动，跨 Node 能力只在源 Node 存活时成立，等于没有。
- **读路径是懒读。** `computerd` 通过 FUSE 按需拉块，由节点级 state broker 缓存热块。resume 是常数时间，但启动路径的缺页延迟依赖 broker 缓存命中率，这是核心 SLI。
- **写路径是 write-back。** 每 Machine 上限 256MB，30 秒或 64MB 触发刷盘。`fsync` 返回时组提交已完成（见 ADR-0006）。
- **suspend 强制 drain。** 60 秒未刷完则拒绝 suspend 并告警。静默丢已提交数据不可接受。
- **崩溃最多丢失最近一次 fsync 之后的写入。** 对外按此表述。Ignore Path 下的内容不在承诺内。
- **单写者由 epoch 保证，不只由租约保证。** 每次写入携带单调递增 epoch，提交是对 `HEAD` 的条件写，旧 epoch 被拒绝；`computerd` 收到 epoch 过期立即自杀。这防住网络分区下的双写撕裂。块与树的寻址见 ADR-0005。

## 被否决的方案

**只靠租约超时**。租约在网络分区下必然失效，两份状态交错覆盖无法自动修复。**从上一台 Node 直传状态**。省一次上传，但失去故障后移动的能力。
