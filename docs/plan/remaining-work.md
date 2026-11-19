# 未完成事项

这份文档是全部未完成事项的唯一清单。权威设计在 [`../design/overview.md`](../design/overview.md)，词汇在 [`../../CONTEXT.md`](../../CONTEXT.md)，决策在 [`../adr/`](../adr/)。

规则：

1. 一项做完就删掉，不在本文留"已完成"。
2. 每一项都写清验收方式。没有验收方式的工作不是工作。
3. 标 `本机` 的可以在这台 macOS 上完成并验证；标 `需 Linux` 的必须有一台能开 `/dev/kvm` 的机器。
4. 编号稳定，引用时用编号。

## 0. 现状

```
已实现：mm-core / mm-store / mm-sandbox（trait + mock）/ mm-controller（生命周期、sweeper、节点存活）
        mm-objectstore（local-fs 与内存后端、HEAD 条件写、GC）/ mm-broker（写路径、读路径、组提交、预算）
        mm-proto（五个 service 的契约与错误码）/ mmctl（五个子命令）
测试：无库 86、带库 27、0 warning
未开始：mm-node-agent、mm-proxy、全部指标、全部 gRPC 服务端、S3 后端、WarmPool、配额、用量
```

## 1. 阶段一未完成

| 编号 | 事项 | 验收方式 | 依赖 | 规模 |
|---|---|---|---|---|
| P1-1 | `mm-node-agent`：systemd unit、注册与心跳、按 `NodeService` 起停 Machine、孤儿对账 | 杀掉 node-agent 后 controller 15 秒内判 suspect；重启后按库里记录重建，孤儿 Machine 被杀并写审计 | 本机可测骨架，起机需 Linux | L |
| P1-2 | `FirecrackerDriver`：socket、kernel 参数、rootfs、vsock 设备 | 手工起一台，记录真实冷启耗时至 `computerd` 可 RPC | 需 Linux | L |
| P1-3 | `KataDriver`：仅用于白名单 Class | 同一 Workspace 用两种 Class 各起一次，行为差异记录成表 | 需 Linux | M |
| P1-4 | `NodeService` 与 `NodeControl` 的 gRPC 服务端，含 mTLS | `mmctl` 能通过真实 RPC 注册节点、起停 Machine；mTLS 双向校验失败即拒绝 | 本机可测（假驱动） | M |
| P1-5 | `ControlService` 的 gRPC 服务端（`mmctl` 现在直连 Postgres） | 阶段一验收 4：`Exec` 之外的控制面 RPC 全部可调；错误码按 `errors.md` 映射 | 本机 | M |
| P1-6 | 阶段一验收 1：`suspend` 后 `ps` 查不到用户进程，`resume` 后文件完整 | 见方案 §10 阶段一第 1 条 | 需 Linux + 真 `computerd` | M |
| P1-7 | 阶段一验收 4、6：`Exec` 流式、超时、409，以及 `exec_id` 三个分支（断连后 `GetExec`、换代 `EEXEC_LOST`、不存在 `ENOENT`） | 见 §10 阶段一第 4、6 条 | 需 Linux（`computerd`） | L |
| P1-8 | 阶段一验收 7、8：输出限额（尾窗 64 KiB、全文 512 MiB、`truncated`）与路径边界四条 | 见 §10 阶段一第 7、8 条 | 需 Linux | M |

## 2. 阶段二未完成

| 编号 | 事项 | 验收方式 | 依赖 | 规模 |
|---|---|---|---|---|
| P2-1 | S3/GCS 后端实现 `ObjectStore`，用服务端的 `If-Match` 与 `If-None-Match` | 两进程同时提交同一 `HEAD`，只有一个成功；`412` 按成功处理 | 本机可用 MinIO 测 | M |
| P2-2 | 指标埋点：`fenced_write_rejected_total`、`object_put_total`、`object_gc_freed_bytes`、`broker_cache_hit_ratio`、`fsync_commit_seconds`、`first_fault_seconds` | 每个指标有单测证明会随行为变化；对外格式需定（日志 / `/metrics`） | 本机 | M |
| P2-3 | `mm-brokerd` 可执行：`--workspace --machine --objectstore local-fs` | `write` → `fsync` → `kill -9` → 重启读回：`fsync` 已返回的字节一个不少，未提交的丢失 | 本机 | M |
| P2-4 | 节点级脏页上限接线：`DirtyBudget` 接进 node-agent，超限时要求提前刷盘 | 节点总脏页逼近 8 GiB 时新写入被拒或触发提交，不 OOM | 本机（假驱动） | S |
| P2-5 | 阶段二验收 1：Workspace 从 Node A 移到 Node B，逐字节一致 | 在 A 上写、在 B 上读，比对 SHA-256 | 需两台 Node（或两个进程 + local-fs 共享目录） | M |
| P2-6 | 阶段二验收 4：drain 超时映射到线上 `504 ETIMEDOUT` | 注入慢上传，`suspend` 返回该码 | 需 P1-5 | S |
| P2-7 | 阶段二验收 5：Ignore Path 的 drain 上传 0 字节 | 跑一个真实依赖树到 Ignore Path，`object_put_total` 不增长 | 需 Linux + FUSE | M |
| P2-8 | 每 Node 缓存层：host 页缓存之外再加本地 NVMe 二级缓存与逐出 | 缓存命中率与 `first_fault_seconds` 达标；容量上限可配 | 需 Linux | M |

## 3. 阶段三未完成

| 编号 | 事项 | 验收方式 | 依赖 | 规模 |
|---|---|---|---|---|
| P3-1 | `tenants` 表与配额：并发 Machine 数、月度机时 | 超限返回 `EQUOTA_CONCURRENCY` / `EQUOTA_MINUTES`（403），且不建 Machine | 本机 | M |
| P3-2 | 准入控制顺序与错误码区分 | 阶段三验收 3：配额满 403、容量满 429，客户端可区分 | 本机 | S |
| P3-3 | Sandbox Class 白名单 | 阶段三验收 5：非白名单返回 `ECLASS_NOT_ALLOWED`，且不消耗池内 Worker | 本机 | S |
| P3-4 | `workers` 表与 WarmPool 水位调和（`target = clamp(ceil(λ × boot), min, max)`） | 池深低于 target 时补水，低于 low 持续 5 分钟才裁剪 | 本机（假驱动） | M |
| P3-5 | `usage_events` 表与按租户按小时聚合 | 阶段三验收 4：事件落库，聚合结果与手工核对一致 | 本机 | M |
| P3-6 | `mm-proxy`：Header 路由、边缘 TLS 终止、边缘到 Node mTLS、触发 resume | 未命中的请求触发 `EnsureRunning` 并转发；超 5 秒返回 503 + `Retry-After` | 本机（假驱动） | L |
| P3-7 | 审计事件 | 每条敏感操作（建 Workspace、起停 Machine、Class 变更）落审计表 | 本机 | S |
| P3-8 | 阶段三验收 1、2：命中池 P95 ≤ 500ms、冷启 P95 ≤ 3s、单 Node 20 台内存回落 ±15% | 见方案 §10 阶段三第 1、2 条 | 需 Linux | M |
| P3-9 | 阶段三验收 6：Node 升级窗口新旧混跑，握手不匹配 → `EPROTO_MISMATCH`，Machine 进 `FAILED` | 同版本共存的两种镜像各起一台 | 需 Linux | M |

## 4. 跨阶段欠账

| 编号 | 事项 | 说明 | 验收方式 |
|---|---|---|---|
| X-1 | `InternalService.Hello` 版本握手 | proto 已定义，无实现。端口号、UDS 路径在方案里标为"需实测后确定" | 版本不匹配时 Machine 进 `FAILED`，并计入 `protocol_mismatch_total` |
| X-2 | `mm-proto` 的 `ExecService` 服务端 | 依赖 `computerd` 协议与 P1-7 | 阶段一验收 4、6 |
| X-3 | 阶段一口径的 `local-fs` 后端与阶段二的 S3 后端并存 | 现在只有 local-fs 与内存；方案要求接口一致 | 同一套状态平面测试跑三个后端 |
| X-4 | 单例任务的 advisory lock | §4.2 第 3 条要求池水位与节点失联判定用 `pg_try_advisory_lock`。目前节点判定可被多副本同时执行（幂等但浪费） | 两个副本同时跑判定，只有一个执行、另一个跳过 |
| X-5 | 孤儿对象回收的调度 | `collect_garbage` 已实现，但没有定时器调用它 | 定时触发，`object_gc_freed_bytes` 可观测 |
| X-6 | broker 的 `run` 循环与 `sweep` 的调度 | 两者都需要一个常驻进程把它们串起来；现在只有 `mmctl sweep --watch` | 单个守护进程同时驱动两条循环 |

## 5. 需要实测才能定的假设

这些不是"待写代码"，是"待验证的事实"。假设错了，相关设计要改。

| 编号 | 假设 | 错了会怎样 | 怎么验 |
|---|---|---|---|
| A-1 | vsock 缺页 RPC 延迟可接受 | 命中池 500ms 指标失守，需要 guest 内预取 | 真 VM 上压测单 Workspace 冷读 |
| A-2 | `fsync` 到对象存储的延迟在数十毫秒 | 小文件批量写会很慢，要按目录拆批 | 真 S3/MinIO + 真 FUSE |
| A-3 | 对象存储支持 `HEAD` 的 `If-Match` | 降级为单写者租约 + 启动核对（§12 第 3 项） | MinIO / S3 实测 |
| A-4 | Firecracker 冷启至 `computerd` 可 RPC 的 200ms 是命中池路径 | 对外口径要改（现方案已按"命中 500ms / 冷启 3s"写） | 真 VM 计时 |
| A-5 | 依赖树 3.6 万文件下 drain 能在 60 秒内完成 | `suspend` 会频繁超时，必须依赖 Ignore Path | `npm install` 实验 |
| A-6 | 单 Node 20 台 Machine 的内存超售可靠 | 阶段三验收 2 不达标 | 真 VM 交替起停 |

## 6. 等你决定的事

| 编号 | 待定 | 现状 |
|---|---|---|
| Q-1 | 是否引入 Redis 作可选加速（限流计数、心跳缓存） | 方案 §12 写"允许整体移除"，代码里完全没用到。可以不引入 |
| Q-2 | 指标输出格式 | 未定。影响 P2-2 的实现与 `mm-brokerd` 的接口 |
| Q-3 | 是否保留 `mm-proto` 里的 `KillExec` / `GetExec` 之外的方法 | 已写进契约，实现时若不需要要回来改文档 |
| Q-4 | 阶段三之后是否有阶段四（多集群、跨地域） | 方案未提，按不承诺处理 |

## 7. 建议的执行顺序

```
第一段（本机，无需 KVM）
  P2-2 指标 → P2-3 mm-brokerd → P3-1 P3-2 P3-3 配额与白名单 → P3-5 用量
第二段（有 Linux 机器后）
  P1-1 node-agent → P1-2 Firecracker 驱动 → P1-4 NodeService → P2-3 验收补真机 → P1-6
第三段（对外前）
  P3-4 WarmPool → P3-6 mm-proxy → P3-7 审计 → P3-8 延迟指标
```

理由：指标先做，因为池的水位与准入都要用它证明容量；配额与白名单是"能对外卖"的硬门槛且纯逻辑；真实驱动放在有机器之后，避免凭猜写 Firecracker 的细节。
