# 控制面无状态，单例任务用 Postgres advisory lock

控制面的所有副本完全等价。没有 leader，没有权威内存状态。任何副本都能服务任何请求，也能推进任何状态机。需要"只该有一个执行者"的任务（池水位调和、Node 失联判定）用 `pg_try_advisory_lock`。

## 后果

- 每个操作必须写成幂等步骤，带 `(machine_id, epoch, version)`，重复执行被 CAS 拒绝。
- 请求路径是同步快路径（CAS 抢 Lease → 选 Worker → 调 node agent → 写 Route），卡住的部分由 sweeper 续跑。
- 进度推进靠 sweeper 的固定间隔扫描，不靠 `LISTEN/NOTIFY`。sweeper 不在请求路径上，它晚 5 秒不影响任何人；而通知会在刚创建的 Machine 上触发、然后被 stall 窗口过滤掉，净效果为零。
- 不需要 leader epoch，也不需要任何跨系统 fencing。

## 为什么不需要 fencing

fencing 只在锁与数据位于不同系统时才必要。Redis 锁 + Postgres 数据跨两个系统：锁失效时数据照样可写，必须再用单调 epoch 兜底。advisory lock 与数据在同一事务边界内，锁随连接消失，不存在"锁过期但仍可写"的窗口。

这条论证只覆盖 Postgres 里的行。文件字节在对象存储，不在该事务边界内，所以数据面的单写者另由 `epoch` 与 `HEAD` 条件写保证（ADR-0002、ADR-0005）。不要把这两句合成一句：控制面的锁不能替数据面的 fencing，数据面的 fencing 也不能替控制面的 CAS。

## 被否决的方案

**Redis 选主（主备）**。它付了 Redis 的运维成本与脑裂风险，却换不到无状态的好处：因为锁与数据跨系统，仍然要额外的 leader epoch 与行 CAS。**单活实例**。最简单，但每个操作不需要逐步幂等，一旦要上多副本就要重写。
