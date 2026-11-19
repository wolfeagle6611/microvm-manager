# MicroVM Manager 整体方案

## 1. 目标与范围

### 目标

对外提供一个平台：调用方把工作提交给一个 Workspace，平台把 Workspace 挂到 Machine 上执行。调用方不关心 Machine 在哪台 Node 上运行，也不关心它何时被创建或销毁。

### 范围内

- Workspace 生命周期：创建、删除、跨 Node 移动。
- Machine 生命周期：create / suspend / resume / destroy。
- WarmPool：预热 Worker 的库存与水化管理。
- Exec RPC：在 Workspace 上执行命令，流式返回输出。
- 入站路由：把 HTTP 流量送到当前承载该 Workspace 的 Machine。
- 多租户：鉴权、配额、审计、用量事件。

### 范围外

- 内存快照与进程级恢复。见 ADR-0001。
- 用户代码的执行语义。平台不解析 payload。
- 计费结算。本阶段只落用量事件。
- Kubernetes 集成。Node 由 systemd 管理。
- 出网策略引擎。第一版只做默认拒绝 + 租户白名单。

### 已接受的约束

| 约束 | 来源 |
|---|---|
| suspend 终止进程，文件不丢 | ADR-0001 |
| 移动一律从对象存储拉 | ADR-0002 |
| `computerd` 在 guest 内，host 不跑租户进程 | ADR-0003 |
| 单集群单点，99.5%，RPO ≤ 5 分钟（控制面元数据），RTO 人工 | 决策 |
| 对外承诺：命中池 P95 ≤ 500ms，冷启 P95 ≤ 3s（到 READY，不含首次缺页） | 决策 |

## 2. 架构总览

```
                         ┌───────────────────────────┐
   调用方 ──HTTPS──────► │ mm-proxy（边缘 TLS 终止） │
          ──gRPC───────► │ ├ 控制面 → controller     │
                         │ └ 数据面 → Node（mTLS）   │
                         └─────────┬─────────────────┘
                                │ Postgres（唯一权威状态 + LISTEN/NOTIFY）
                                │ Redis（可选：仅限流与心跳缓存）
                    ┌───────────┴────────────┐
                    │                        │
              ┌─────▼──────┐          ┌──────▼─────┐
              │ Node A     │          │ Node B     │
              │ mm-node-agent         │ mm-node-agent
              │ mm-broker  │          │ mm-broker  │
              │  ├ 块缓存   │          │            │
              │  └ sandbox │          │            │
              │    ┌───────┴──┐       │            │
              │    │ Firecracker/Kata Machine     │
              │    │  └ computerd (FUSE, guest)   │
              │    └──────────┘       │            │
              └────────────┬──────────┘            │
                           │                       │
                    ┌──────▼───────────────────────▼──┐
                    │ 对象存储（Workspace 权威副本）    │
                    └─────────────────────────────────┘
```

### 组件职责

| 组件 | 职责 | 不该做的事 |
|---|---|---|
| `mm-controller` | API、调度、Lease/Epoch、池水位、配额、审计、sweeper | 不转发数据面流量，不碰 Workspace 数据，不转发 Exec 输出 |
| `mm-proxy` | 边缘 TLS、Header 路由、触发 resume、mTLS 打 Node、Exec 与 HTTP 流式转发 | 不解析 payload，不碰 Workspace 数据 |
| `mm-node-agent` | 注册、心跳、按期望状态起停 Machine、对账、回收孤儿 | 不做调度决策 |
| `mm-broker` | 块缓存、组提交、对象存储读写、Epoch 校验、vsock 服务、exec 中继 | 不感知 Workspace 业务语义 |
| `computerd` | guest 内 FUSE 挂载与同步（已存在） | 不直连对象存储，不持有凭据 |
| `mm-store` | Postgres schema、事务、CAS | 不含业务判断 |

关键原则：**只有 Postgres 是权威状态**。所有 controller 副本完全等价，内存与可选 Redis 全部丢失不影响正确性。

数据面与控制面在 proxy 分叉。`Exec` 的输出帧不经 controller，所以 controller 的可用性不影响正在运行的执行。

## 3. 关键流程

### 3.1 Exec（无运行中的 Machine）

```mermaid
sequenceDiagram
    participant C as 调用方
    participant PX as mm-proxy
    participant CT as mm-controller
    participant DB as Postgres
    participant N as mm-node-agent
    participant B as mm-broker
    participant G as computerd (guest)

    C->>PX: Exec(workspace_id, cmd)
    PX->>CT: EnsureRunning(workspace)
    CT->>DB: CAS: epoch = state_epoch + 1, 建 Lease
    DB-->>CT: epoch = N+1
    CT->>DB: 从 WarmPool 取一台 Worker（按 Spec/Class）
    CT->>N: BindWorkspace(workspace, epoch, backend)
    N->>B: 准备挂载点，校验 epoch
    N->>G: 启动 VM，computerd 连 vsock
    G->>B: Mount(workspace, epoch)
    B-->>G: 目录就绪（懒读）
    N-->>CT: Machine READY + 内网地址
    CT->>DB: 写 Route
    CT-->>PX: READY（内网地址）
    PX->>B: ExecStream(exec_id, cmd) 经 mTLS
    B->>G: 经 vsock 下发
    G-->>B: stdout / stderr / exit 帧
    B-->>PX: 同一组帧
    PX-->>C: 不重排、不聚合
```

### 3.2 Suspend

1. controller 置 Machine 为 `DRAINING`，撤销 Route。
2. `computerd` 发起全量 `fsync`。broker 刷完该 Machine 的全部脏页，完成一次组提交，再 CAS 写 `HEAD`。
3. 60 秒内未完成 → **拒绝 suspend**，返回 `504 ETIMEDOUT` 并告警。不静默丢数据。
4. 刷新确认后，node agent 杀 VM，释放 Lease。
5. **Epoch 不回退**。下次 resume 递增。

刷新只有一处负责人：broker。`computerd` 的 `fsync` 是等待，不是上传。见 ADR-0006。

### 3.3 入站请求触发 resume

1. 请求带 `X-MM-Workspace: <id>`。
2. proxy 查 Route 命中 → mTLS 转发到 Node → Machine。
3. 未命中 → 调 controller 的 `EnsureRunning`，等待 READY（上限 5 秒）。
4. 超时返回 `503` + `Retry-After: 1`。

### 3.4 Machine 状态机

```
PENDING → STARTING → MOUNTED → READY → DRAINING → STOPPED
                            ↘ FAILED ↗
```

`FAILED` 与 `STOPPED` 都必须释放 Lease。状态迁移全部由 controller 通过 CAS 执行，node agent 只上报观测值。任何副本都可以推进任何状态机；卡在中间态超过阈值时，由 sweeper 续跑。

### 3.5 Exec 数据面与执行身份

```mermaid
sequenceDiagram
    autonumber
    participant C as 调用方
    participant PX as mm-proxy
    participant B as mm-broker
    participant G as computerd
    participant DB as Postgres

    C->>PX: Exec(workspace, cmd, idem_key?)
    PX->>DB: 幂等键命中且键相同 → 返回旧结果，不重跑
    PX->>B: ExecStream(exec_id, cmd)
    B->>G: spawn（校验 machine_id 与 epoch）
    G-->>B: 事件帧（序号递增）
    B-->>PX: 转发帧
    PX->>PX: 尾窗进内存，全文写 /.mm/output/<exec_id>.*
    G-->>B: exit
    B-->>PX: 终态
    PX->>DB: 写终态 + 尾窗摘要 + 全文路径
```

`exec_id = (machine_id, epoch, seq)`。一个 `exec_id` 只属于一个 Machine 的一个 Epoch。

| 情形 | 行为 |
|---|---|
| 流中途断连 | 进程随之终止（§7.3）。不留后台进程 |
| 断连后 `GetExec(exec_id)` | 返回终态与尾窗，不再提供事件流 |
| `exec_id` 属于已消失的 Machine | `EEXEC_LOST`，带原 `machine_id` 与 `epoch` |
| `exec_id` 从未存在 | `ENOENT`。与 `EEXEC_LOST` 是两种事实，不合并 |
| `epoch` 已递增 | `EEXEC_LOST`。新 Epoch 不允许挂接旧执行 |

**执行不重放。** 传输在 spawn 之后断开时，proxy 无法判断命令是否已开始。此时报 `EEXEC_LOST`，由调用方决定是否重提。

### 3.6 传输：vsock 与版本握手

`computerd` 在 guest 内，host 侧只有 broker 监听 vsock。依据：Firecracker 只模拟 VirtIO Net / Block / Vsock，没有 virtio-fs。

| 项 | 约定 |
|---|---|
| 方向 | guest 主动连 host（CID 2）。host 不进 guest |
| UDS 路径 | `/run/mm/vsock/<machine_id>_<port>`。每台 Machine 一套，不共用 |
| 端口 | 一块固定表：control / exec / blob。端口值避开 Firecracker 保留的 `[2^30, 2^31)` |
| 绑定校验 | broker 用 `machine_id` 与 `epoch` 校验会话。不信任 guest 自报的 workspace |
| 握手 | 首帧带 `protocol_version` 与 `image_version` |
| 版本不匹配 | Machine 直接 `FAILED`，不降级。错误码 `EPROTO_MISMATCH` |

Node 升级先 drain 再换二进制。滚动窗口内新旧混跑只影响新起的 Machine；已在跑的 Machine 用旧版本跑完。

## 4. 正确性设计

### 4.1 Epoch 是一切写入的唯一凭证

- 每次 Lease 建立，`workspace.state_epoch += 1`（Postgres 行级 CAS）。
- broker 在挂载时校验 epoch，之后每个写回批次携带 epoch。
- `epoch` 的权威在 Postgres，数据面的见证在 `HEAD`。`HEAD` 携带 `epoch`，所以每次提交都是一次「读 `HEAD` → 比对 `epoch` → 条件写 `HEAD`」。
- 只对 `HEAD` 做条件写（`If-Match`）。`blk`、`manifests`、`tree` 不可变，旧 epoch 只能写相同内容，不能覆盖别人引用的字节。见 ADR-0005。
- 旧 epoch 提交失败在 `HEAD` 上，不在每个对象上。
- `computerd` 或 broker 收到 `EPOCH_STALE` → 立即停写、上报、自杀。宁可停，不双写。

### 4.2 控制面无状态

所有 controller 副本等价。没有 leader，没有权威内存状态。要让它成立，遵守四条规则：

1. **状态机全部落库。** 每次迁移是一行 `UPDATE ... WHERE version = $v`。
2. **每一步幂等。** `GrantLease`、`BindWorkspace`、`WriteRoute` 都带 `(machine_id, epoch, version)`。重复执行要么无操作，要么被 CAS 拒绝。
3. **单例任务用 Postgres advisory lock。** 池水位调和、Node 失联判定用 `pg_try_advisory_lock`。持锁副本崩溃时锁随连接释放。
4. **进度靠定时修复，不靠轮询等结果。** sweeper 按固定间隔扫描（默认 5 秒）。它不在请求路径上，因此不需要 `LISTEN/NOTIFY`；请求延迟由同步快路径负责。

**为什么这里不需要 fencing：** fencing 只在锁与数据位于不同系统时才必要。Redis 锁 + Postgres 数据跨两个系统，锁失效时数据照样可写。advisory lock 与数据在同一事务边界内，锁随连接消失，不存在“锁过期但仍可写”的窗口。

**这条论证的边界：** 它只覆盖 Postgres 里的行。文件字节在对象存储，不在同一事务边界内。数据面的单写者由 `epoch` 与 `HEAD` 条件写保证（ADR-0002、ADR-0005）。两者不可互相替代。

```
请求进来的副本：CAS 抢 Lease → 选 Worker → 调 node-agent → 等 READY → 写 Route
                成功即返回；抢不到返回 409；中途崩溃不影响正确性
sweeper：       每 5 秒扫一次「超过阈值未推进」的状态机，续跑到终态
```

代价要说清：每个操作必须写成“幂等步骤 + 任意副本可续跑”。这比“单进程从头做到尾”多一层设计。

### 4.3 孤儿回收

| 对象 | 判定 | 处理者 | 动作 |
|---|---|---|---|
| Machine | Node 上运行，DB 无记录 | node-agent | 立即杀，上报审计 |
| Worker | 池中注册，进程已死 | node-agent | 从池移除，重建 |
| Node | 15 秒无心跳 | controller | 宽限 10 秒后递增受影响 Workspace 的 epoch |
| Lease | 过期且无 Machine | controller | 释放，epoch 留待下次递增 |
| 对象（`blk` / `tree` / `manifests`） | 从 `HEAD` 出发不可达，且超出 `prev_generation` 保留期与宽限窗口 | controller 的 sweeper | 标记清除，不阻塞写入，不碰 `HEAD` |

宽限期不能省：它是给"原 Node 其实还活着但网络抖动"留的停写时间窗。

### 4.4 读路径的保证

懒读意味着命令可能在执行中途读到新鲜数据，也可能读失败。对外只说这一句：**命令看到的文件是已提交状态；broker 不可达时读到 `EIO`**。

| 项 | 约定 |
|---|---|
| 命令启动前 | 只保证挂载元数据就绪（`MOUNTED` → `READY`）。不预取文件内容，不阻塞 `READY` |
| 执行中读失败 | 返回 `EIO` 给进程。命令不重放，不自动重试 |
| broker 缓存未命中 | 按 chunk 拉取。首次缺页延迟单独计量，不进 `activation_latency` |
| `READY` 之后的首次写入 | 走退避组提交，不阻塞命令 |

与 computer.md 的差异要写明：上游 `push` 成功才 spawn（I8），所以命令看到的总是完整推送过的树。本项目是写回模型，挂载即 spawn。因此 `EIO` 是对外契约的一部分，不能当成异常处理。

## 5. 状态平面

### 5.1 对象存储布局

```
{wid}/HEAD                                  提交指针：{epoch, generation, prev_generation, tree}
{wid}/tree/{generation}                     不可变目录树：路径 → inode 元数据 + chunk 列表
{wid}/manifests/{sha256}                    不可变：一个文件的有序 chunk 列表
{wid}/blk/{sha256}                          不可变 chunk 字节，≤ 512 KiB
```

- 键是内容哈希，不是块号。旧 epoch 的写者只能写相同内容，不能覆盖别人引用的块。
- 读：先读 `HEAD`，再按 `tree` 取 chunk 列表，再按 `blk` 取字节。命中本地缓存则不出网。
- 写：先写 `blk` 与 `manifests`（`If-None-Match: *`，返回 412 按成功处理），再写 `tree/{generation}`，最后条件写 `HEAD`。只有 `HEAD` 是提交点。
- 提交是一次条件写：`If-Match: <HEAD 的 ETag>`。首次创建用 `If-None-Match: *`。
- epoch 递增（建 Lease）也是一次 `HEAD` 条件写，只改 `epoch`，不改 `generation`。数据面因此只有一个原子点。
- 没有批次标记。未被 `HEAD` 引用（且不在 `prev_generation` 保留期）的对象是垃圾，由 GC 回收。
- 缓存：host 页缓存 + 本地 NVMe 二级缓存，LRU 淘汰，按 Node 配置字节上限。

**不做变更日志与墓碑。** 写回模型直接覆盖状态，删除也直接落 `tree`。没有第二个存储，就没有需要传播的删除事件。将来若加入 pull 模型，先回来读 ADR-0005，不要直接搭 `vfs_changes`。

### 5.2 写回参数

| 参数 | 值 | 理由 |
|---|---|---|
| 每 Machine write-back 上限 | 256 MiB | 限内存占用 |
| 每 Node 脏页上限 | 按物理内存配置，默认 8 GiB | 20 台 × 256 MiB = 5 GiB，留余量 |
| 后台刷盘 | 30 秒 或 64 MiB | 限制无 `fsync` 时的丢失窗口 |
| `fsync` / `fdatasync` | 立即唤醒该 Machine 的组提交并等待完成；并发 `fsync` 合并为一批 | 不降级。延迟是一批，不是 30 秒。见 ADR-0006 |
| `flush` / `close` | 只进脏页表，不触发 IO | FUSE 的 `flush` 在每次 `close` 调用，不能当 `fsync` |
| chunk 上限 | 512 KiB | 脏区上推上界是一个 chunk；内容寻址后小文件不放大 |
| suspend drain 超时 | 60 秒 | 超时拒绝 suspend |

### 5.3 对外崩溃语义

> 崩溃最多丢失最近一次 `fsync` 之后的写入。`suspend` 成功返回后，不会有任何数据丢失。Ignore Path 下的内容不在本承诺内。

这句话必须原样出现在 API 文档里。`fsync` 能这样承诺，是因为它返回时组提交已完成。

`RPO ≤ 5 分钟`（§1）只指控制面元数据，即 Postgres 备份周期。文件数据的 RPO 由上式决定：`fsync` 已返回的数据 RPO 为 0，其余为最近一批组提交。两个口径不能混着说。

### 5.4 Ignore Path

Ignore Path 是平台声明的路径，内容留在 Machine 的 guest 磁盘上，不进入状态平面。

| 项 | 约定 |
|---|---|
| 归属 | 平台配置。按 Tenant 白名单下发到 Machine 启动参数，不从镜像读，exec 不能改 |
| 语义 | 落在 guest 真实磁盘，不是 tmpfs；broker 不记脏页，不进 `tree`，不参与 drain |
| 可见性 | 只有 Machine 内的进程可见。平台 API 与 HTTP 数据面看不到它 |
| 生命周期 | Machine 销毁即丢 |
| 用途 | 只放可重建内容：`node_modules`、`.venv`、`target/`、`dist/` |

上线条件是这条写进对外文档：**Ignore Path 下的文件不持久**。不写就等于让用户以为文件保存了。

### 5.5 broker 的生命周期

一个 broker 服务一台 Machine，与 `computerd` 通过一条 vsock 连接（§3.6 的 UDS 按 `<machine_id>` 分）。Workspace 的状态平面不随 broker 活在内存里：`HEAD`、`generation`、`blk`、`manifests`、`tree` 都在对象存储。见 ADR-0008。

| 项 | 归属 |
|---|---|
| 每 Machine 脏页上限 256 MiB | broker 自己执行 |
| 每 Node 脏页上限 8 GiB | 节点侧汇总执行（`DirtyBudget`）；准入新 Machine 前先申请额度 |
| `fsync` 返回即已提交 | broker；它随 Machine 消失，因此没有"事后补传"的模糊态 |
| 换 Node 后缓存变冷 | 由 `first_fault_seconds` 单独计量，不进 `activation_latency` |

单写者不因为 broker 数量而变松：同一 Workspace 同时只有一个 Lease，也就只有一个 broker 能提交成功。

## 6. 容量与池

### 6.1 分池

池按 `(Spec, Sandbox Class)` 分组，**不按 Node 分组**。原因：状态可移动（ADR-0002），按 Node 分池只会降低命中率。

### 6.2 水位

```
target = clamp(ceil(λ_1min × boot_seconds), min, max)
低于 target   → 立即补水
低于 low      → 持续 5 分钟后开始裁剪
```

Firecracker 为默认 Class。Kata 只在平台白名单内且租户获得该 Class 授权时使用。

### 6.3 准入控制

顺序检查，先命中先拒绝：

| 检查 | 失败码 |
|---|---|
| 租户并发 Machine 数 | `EQUOTA_CONCURRENCY`（403） |
| 租户月度机时 | `EQUOTA_MINUTES`（403） |
| 池有 Worker 或可冷启 | `ECAPACITY`（429）+ `Retry-After` |
| Workspace 已有 Lease | `ELEASE_CONFLICT`（409） |
| 请求的 Sandbox Class 不在租户白名单 | `ECLASS_NOT_ALLOWED`（403） |

区分 `403` 与 `429` 是刻意的：客户要知道是该自己扩容，还是平台在扩容。

**`sandbox_class` 是路由，不是授权。** 租户只能选白名单内的 Class。Kata 的 virtio-fs 在 host 侧，数据面信任边界与 Firecracker 不同。所以换 Class 等于换信任边界，必须由平台准入决定，不能由请求参数决定。

## 7. 对外 API

### 7.1 HTTP（数据面）

```
POST /v1/workspaces/{id}/http/{port}/{path...}   # Header: X-MM-Workspace
```

MVP 只放 80/443。TLS 在边缘终止，边缘到 Node 用 mTLS。

`{path...}` 原样交给 guest 内监听的端口，平台不解析、不映射到 Workspace。所以这条路径不涉及文件边界规则（§7.5）。

### 7.2 gRPC

```
# 控制面（mm-controller）
CreateWorkspace(tenant, spec, sandbox_class) -> workspace
DeleteWorkspace(id)
ListWorkspaces(tenant)
Suspend(workspace_id)
Resume(workspace_id)
EnsureRunning(workspace_id) -> route
GetUsage(tenant, window) -> usage

# 数据面（mm-proxy）
Exec(workspace_id, cmd, timeout, idem_key?) -> stream{seq, stdout|stderr|exit}
GetExec(exec_id) -> {status, exit_code, tail, full_log_paths}
KillExec(exec_id, signal)
```

`Exec` 的输出帧不经 controller（§2）。原因：输出是长流，不能让控制面变成数据面瓶颈，也不能让 controller 副本重启打断正在跑的命令。

### 7.3 Exec 语义（定型）

| 项 | 语义 |
|---|---|
| 输出 | chunked 流式，stdout/stderr 分离，每帧带 `seq` |
| 断连 | 进程随之终止，不保留。返回 `ECANCELLED`，`GetExec` 仍可查终态 |
| 默认超时 | 30 秒。超时返回 `ETIMEDOUT` |
| 上限 | 10 分钟 |
| 幂等键 | 可选。24 小时内同键返回同一结果，含终态与尾窗 |
| 幂等键命中但 Machine 已换 | 返回原结果，不重跑 |
| 同 Workspace 并发 | 第二个返回 `EEXEC_BUSY`（409），除非显式 `allow_concurrent=true` |
| 执行身份 | `exec_id = (machine_id, epoch, seq)`。见 §3.5 |
| 终态保留 | 终态与尾窗保留 24 小时，与幂等键窗口一致。过期后 `GetExec` 返回 `ENOENT`；全文日志不受此限，它属于 Workspace |

### 7.4 输出契约

单条输出不能无界进内存，也不能无界进上下文。所有执行后端用同一套限额：

| 项 | 约定 |
|---|---|
| 内存尾窗 | 每个流保留最后 64 KiB 或 2000 行，先到者生效 |
| 全文 | 流式写 `/.mm/output/<exec_id>.stdout.log` 与 `.stderr.log`，路径随结果返回 |
| 单流上限 | 512 MiB。超出后丢弃并置 `truncated=true`，不报错 |
| 二进制 | 按字节保存，不转码 |
| 读取 | 调用方用平台文件 API 读全文。图片类内容由调用方自行识别 |

尾窗进内存，全文进 Workspace。全文因此参与 drain，也会进对象存储。上限就是为了不让一次 `yes` 把 Workspace 写满。

### 7.5 路径边界

所有能触及 Workspace 路径的入口（Exec 的 `cwd`、文件 API、挂载点）共用一套规则。

| 规则 | 行为 |
|---|---|
| 必须是绝对路径 | 否则 `EINVAL` |
| 规范化后不得越过 Workspace 根 | 含 `..` 或空段越界 → `EINVAL` |
| 符号链接解析后仍在根内 | 越界 → `EACCES`，不跟随 |
| `/` 下 `/.mm` 是系统目录 | `readdir("/")` 列它，但调用方不可写，`EROFS`；不能在里面建挂载点 |
| Ignore Path | 对外 API 不可见（`ENOENT`），不进 `tree` |
| 写入只读子树 | `EROFS` |

检查在 broker 与 `computerd` 各做一次，不只靠调用方。理由：FUSE 请求来自 guest 内任意进程，与平台 API 不在同一信任级别。

### 7.6 错误码

错误码表在 [`errors.md`](./errors.md)，线上定义在 `crates/mm-proto/proto/mm/v1/errors.proto`。三条约束：

1. 码是线上字符串，稳定；Rust 枚举名可以改。
2. 内部码（`EPOCH_STALE`、`EPROTO_MISMATCH`、`ECHUNK_HASH`）不得出现在公网响应里。
3. 非零退出码不是错误。它是 `Status::Failed` 加 `exit_code`。

## 8. Rust 工作区划分

```
crates/
  mm-proto        gRPC/Protobuf 生成类型与错误码常量        阶段一
  mm-core         领域类型：Workspace/Machine/Worker/Lease/Epoch/Spec  阶段一
  mm-store        Postgres schema 与仓储层（sqlx）          阶段一
  mm-sandbox      SandboxDriver trait + firecracker / kata  阶段一
  mm-controller   控制面服务、幂等步骤与 sweeper              阶段一
  mm-node-agent   节点守护进程                              阶段一
  mm-broker       块缓存 + 组提交 + 对象存储 + vsock 服务 + exec 中继  阶段二
  mm-objectstore  HEAD 条件写客户端（s3/gcs/local-fs）       阶段二
  mm-proxy        入站代理                                  阶段三
  mmctl           运维 CLI                                  阶段一
```

阶段一用 `mm-objectstore` 的 `local-fs` 后端，接口与阶段二一致。这是防止阶段二改协议的关键。

`mm-proto` 拥有错误码表（`docs/design/errors.md`）：`Code` 枚举、`as_str`、`grpc()` / `http()` 映射、`retryable()`。服务边界只做映射，不自拼新码。

线上契约已经落盘：`crates/mm-proto/proto/mm/v1/{common,errors,exec,control,internal}.proto`。`crates/mm-proto` 是可用 crate：`build.rs` 生成三个 service，`src/lib.rs` 实现码表与映射，`cargo test -p mm-proto` 全绿。字段号与命名规则见 `crates/mm-proto/README.md`。

## 9. 可观测性

| 指标 | 标签 | 告警 |
|---|---|---|
| `activation_latency` | `pool_hit` | P95 > 500ms(命中) / 3s(冷启) |
| `broker_cache_hit_ratio` | `node` | < 0.7 持续 10 分钟 |
| `suspend_drain_timeout_total` | — | 任何非零立即告警 |
| `fenced_write_rejected_total` | `epoch` | 任何非零立即告警 |
| `fsync_commit_seconds` | `node` | P99 > 1s |
| `object_put_total` | `kind`(blk/manifest/tree/head) | 与 exec 量不匹配即 Ignore Path 未生效 |
| `object_gc_freed_bytes` | — | — |
| `sweeper_lag_seconds` | — | 存在状态机推进超时 30 秒 |
| `warmpool_depth` | `spec`, `class` | 低于 min 持续 5 分钟 |
| `exec_duration_seconds` / `exec_failures_total` | `code` | — |
| `exec_lost_total` | `reason`(`machine_gone`/`epoch_stale`) | 任何非零看趋势，住宅不告警 |
| `first_fault_seconds` | `node` | P95 > 200ms 持续 10 分钟 |
| `protocol_mismatch_total` | `node` | 任何非零立即告警 |

`fenced_write_rejected_total` 是唯一能早期发现脑裂的信号，必须立即告警，不能只看仪表盘。`sweeper_lag_seconds` 用于发现“状态机卡在中间态”，它比请求错误率更早暴露进度停滞。

`activation_latency` 到 `READY` 为止，不含首次缺页；后者的 SLI 是 `first_fault_seconds`。两个数字分开报，不许合成一个“启动时间”。

## 10. 阶段计划

### 阶段一：单 Node 闭环

范围：`mm-objectstore` 用 `local-fs` 后端承载 Workspace，`computerd` 挂载，create/suspend/resume/destroy/exec 全通。

验收：

1. `suspend` 后 `ps` 查不到用户进程，重 `resume` 后文件完整。
2. `kill -9` 任意一个 controller 副本，Route 与 Machine 状态由其他副本或 sweeper 收敛，无需人工介入。
3. 同时运行两个副本重复推进同一 Machine，落库结果只有一个终态，另一方被 CAS 拒绝。
4. `Exec` 流式输出正常，超时与 409 冲突符合 §7。
5. mock driver 单元测试覆盖状态机全部迁移。
6. `exec_id` 三个分支各一条用例：流断连后 `GetExec` 返回终态；Machine 换代后返回 `EEXEC_LOST`；不存在的 id 返回 `ENOENT`。
7. 输出限额可复现：`yes` 跑满 10 分钟 → 内存不涨，全文文件封顶 512 MiB 且 `truncated=true`，尾窗 64 KiB。
8. 路径边界四条用例：`..` 越界 `EINVAL`、越界符号链接 `EACCES`、写 `/.mm` 得 `EROFS`、Ignore Path 对外 `ENOENT`。
9. 错误码映射单测覆盖 `errors.md` §2 每一行；内部码的 `grpc()` 与 `http()` 返回 `None` 也有用例。

### 阶段二：状态平面

范围：对象存储权威、broker 懒读、write-back、epoch fencing。

验收：

1. Workspace 从 Node A 移到 Node B，数据逐字节一致。
2. 手工触发双写（伪造旧 epoch 的 broker）→ `HEAD` 条件写被拒，`fenced_write_rejected_total` 递增；同一轮对 `blk` 的写入不改变任何已引用字节。
3. `kill -9` broker，数据不丢，重启后自动恢复；未组提交的写入丢失，`fsync` 已返回的写入保留。
4. drain 超时路径可复现：注入慢上传，`suspend` 返回 `504 ETIMEDOUT`。
5. `npm install` 到 Ignore Path → drain 上传 0 字节；同一负载写到非 Ignore Path → 记录 `object_put_total` 与 drain 秒数，与 60 秒上限对照。
6. GC 在写入进行时运行 → 被 `HEAD` 引用的块一个不删；删除后空间回收，`object_gc_freed_bytes` 达标。

### 阶段三：池与对外

范围：WarmPool、Header 路由、边缘 mTLS、配额准入、审计与用量事件。

验收：

1. 命中池 P95 ≤ 500ms，冷启 P95 ≤ 3s，两个数字分开报；同时报 `first_fault_seconds`。
2. 单 Node 20 台交替运行，suspend 期间内存回落至基线 ±15%。
3. 配额满返回 403、容量满返回 429，客户端可区分。
4. 用量事件落库，可按租户按小时聚合。
5. 非白名单 Class 返回 `ECLASS_NOT_ALLOWED`（403），且不消耗池内 Worker。
6. Node 升级窗口内新旧版本混跑：新起 Machine 只落在新版本，握手不匹配得 `EPROTO_MISMATCH` 且 Machine 进 `FAILED`。

未完成事项的完整清单、验收方式与执行顺序见 [`../plan/remaining-work.md`](../plan/remaining-work.md)。

## 11. 风险清单

| 风险 | 影响 | 缓解 |
|---|---|---|
| vsock 缺页 RPC 延迟高于预期 | 命中池 500ms 目标失守 | 阶段二先压测单 Workspace 冷读；必要时加 guest 内预取 |
| 小文件产生大量对象写（依赖树 3.6 万文件） | drain 超时，`suspend` 走 409 | Ignore Path；组提交；`object_put_total` 告警。上游实测见 computer.md §9.2 |
| 组提交把 `fsync` 延迟绑到一批上传 | 小文件批量写慢 | `fsync_commit_seconds` 告警；必要时按目录拆批 |
| `HEAD` 条件写不可用 | 提交无法原子，单写者失效 | 降级为单写者租约 + 启动核对，最坏人工恢复（§12 第 3 项） |
| GC 与在读 Machine 竞争 | 读到已被删的块 | 保留 `prev_generation` 与宽限窗口；GC 不在写路径 |
| 多个副本重复推进同一状态机 | 中间态重复副作用（如多起一台 VM） | 每步带 `version` CAS；node-agent 按 `(machine_id, epoch)` 去重 |
| sweeper 停滞 | 状态机卡在中间态，请求一直 409 | `sweeper_lag_seconds` 告警；sweeper 可被任意副本接管 |
| 单集群单点 | 对外 SLA 不达 99.9% | 对外只承诺 99.5%，故障域写进合同 |
| Kata 与 Firecracker 语义差异 | 同一 Workspace 两种行为 | 白名单准入（§6.3）；文档列出差异 |
| 输出爆炸（`yes` / 日志洪水） | proxy 内存涨、Workspace 写满 | 尾窗 64 KiB + 全文 512 MiB 封顶；`exec` 流带 `seq` 不聚合 |
| 路径逃逸（`..` 或符号链接） | 跨 Workspace 读写 | 统一边界检查（§7.5）；阶段一即写用例 |
| 协议版本漂移（guest 镜像 ↔ broker） | 新旧混跑时挂载失败 | 握手带版本，不匹配直接 `FAILED`；`protocol_mismatch_total` 告警 |
| 阶段一本地后端与阶段二协议漂移 | 返工 | 阶段一即锁定 `mm-objectstore` trait 与对象布局 |

## 12. 未定项

以下三项按推荐值实现。任一项被否决时，第 4 节与第 6 节需要同步修改。

1. **单例任务机制**：使用 Postgres advisory lock。不引入 Redis 到正确性路径。
2. **可选加速层**：Redis 只用于限流计数与心跳缓存，允许整体移除而不影响功能与正确性。
3. **对象存储条件写**：必须对单个 `HEAD` 对象支持 `If-Match` 与 `If-None-Match`；否则降级为单写者租约 + 启动核对。
