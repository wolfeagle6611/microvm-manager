# computerd 跑在 guest 内，host 不运行租户进程

`computerd` 作为 guest 内的 FUSE 守护进程，通过 vsock 与节点级 state broker 通信。host 侧不为单个租户启动进程。

## 后果

- **隔离面更小。** host 上只有系统服务（broker、node agent），没有解析租户数据的进程。对面向外部客户的平台，这是主要收益。
- **缺页要穿 vsock。** 读延迟由 guest→host RPC 主导，不是本地内存拷贝。缓解手段是 broker 的 host 页缓存与小文件预取。
- **必须实现 state broker。** 没有它，懒读性能不成立。broker 是节点级共享服务，负责块缓存、对象存储访问、组提交与 epoch 条件写。
- **`Sandbox Class` 是路由，不是授权。** Firecracker 无 virtio-fs，Kata 有（host 侧 virtiofsd）。换 Class 等于换数据面信任边界，所以 Class 只能由平台白名单决定，不能由请求参数决定。

## 被否决的方案

**host 侧 `computerd` + virtio-fs 直通**。读性能更好（页缓存直接命中），但 host 上出现每租户进程，host 成为租户数据的信任边界内一环，与"外部客户不可信"的前提冲突。另外它在 Firecracker 上根本不可行：Firecracker 只模拟 VirtIO Net / Block / Vsock，没有 virtio-fs 与 9p，设备模型见上游 `docs/design.md`。该方案只能跑在 Kata（host 跑 `virtiofsd`）。所以它不是权衡，是平台约束；Kata 路径接受语义差异，并靠白名单准入隔离。
