# MicroVM Manager

一个对外提供 VM 能力调用的平台。调用方不关心 VM 在何处运行，只提交 Workspace 上的工作，平台负责把 Workspace 挂到 Machine 上执行。

## Language

### 状态与计算

**Workspace**:
一个租户的权威状态，包含文件与元数据。Workspace 跨计算实例存活，是外部 API 的主体。
_Avoid_: 磁盘, 卷, volume, 沙箱, sandbox

**Machine**:
一次计算实例，把某个 Workspace 投影成可执行环境。suspend 之后 Machine 即销毁，Workspace 不受影响。
_Avoid_: VM, 虚拟机, 容器, 实例, container, instance

**Worker**:
已启动、尚未绑定任何 Workspace 的空 Machine。Worker 被绑定一次后即成为 Machine。
_Avoid_: 空闲 VM, 预留实例, slot, 空机器

**WarmPool**:
按规格分组的 Worker 库存。WarmPool 吸收启动尖峰，不承担延迟指标。
_Avoid_: 缓冲池, 资源池

**Lease**:
Workspace 与 Machine 之间的独占绑定，带过期时间。Lease 冲突时新请求失败，不排队。
_Avoid_: 锁, lock, 会话, session, 占用

**Epoch**:
每次重建 Lease 时单调递增的写入令牌。只有持有当前 Epoch 的一方可以写 Workspace。
_Avoid_: 版本号, version, fencing token, 任期

**HEAD**:
Workspace 在对象存储里的提交指针，携带 Epoch 与当前代。提交与 Epoch 递增都是一次 HEAD 条件写。
_Avoid_: 索引, 目录, meta, tree

**Ignore Path**:
平台声明的路径，内容留在 Machine 的 guest 磁盘上，不进入 Workspace 状态平面，Machine 销毁即丢。
_Avoid_: 缓存目录, 临时目录, tmp, 排除目录

**Route**:
Workspace 到当前 Machine 的映射，由平台维护。Route 随 Lease 的建立与释放变化。
_Avoid_: DNS 记录, 转发规则, 路由表

### 容量

**Node**:
一台物理机，运行由 systemd 管理的 Worker。Node 是故障域与容量单位。
_Avoid_: 宿主, host, 机器

**Spec**:
vCPU 与内存的档位组合。Spec 是 WarmPool 分组、配额与计量的单位。
_Avoid_: 机型, flavor, size

**Sandbox Class**:
Machine 的底层隔离实现类别，例如 firecracker 或 kata。Sandbox Class 决定挂载与起机方式。
_Avoid_: 驱动, driver, 引擎, runtime

### 租户

**Tenant**:
一个外部客户，持有 API Key、配额与一组 Workspace。Tenant 之间不共享任何状态。
_Avoid_: 用户, user, 账号, account, 客户
