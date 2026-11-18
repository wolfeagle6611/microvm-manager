# 提交是一枚指针，块与树不可变

Workspace 在对象存储里只有一处可写：`{wid}/HEAD`。`HEAD` 携带 `{epoch, generation, prev_generation, tree}`。`blk/{sha256}`、`manifests/{sha256}`、`tree/{generation}` 全部不可变。

## 后果

- **原子性只落在一个对象上。** 提交是一次 `If-Match: <HEAD 的 ETag>` 条件写。首次创建用 `If-None-Match: *`。对象存储不需要多对象事务。
- **epoch 递增也是一次 `HEAD` 条件写。** 只改 `epoch`，不改 `generation`。所以 epoch 与树状态永远在同一枚对象里，不存在两个 CAS 点之间的窗口。
- **旧 epoch 不再需要保护 `blk`。** 键是内容哈希，旧写者只能写相同内容。原来「旧 epoch 覆盖已引用块」的洞被寻址方式消掉，不靠 fencing。
- **恢复只需读 `HEAD`。** 三种情况：`HEAD.generation` 等于目标 → 完成；`HEAD.epoch` 大于本地 → `EPOCH_STALE`，停写；其余 → 重放幂等写再试一次。
- **没有批次标记。** 未被 `HEAD` 或 `prev_generation` 引用的对象就是垃圾，由 GC 标记清除。
- **`fsync` 上推的边界是一个 chunk。** chunk 上限 512 KiB。`flush` / `close` 不做 IO，只进脏页表。
- **`HEAD` 是读路径的起点。** 读者必须从 `HEAD` 进，不能从 `tree` 猜当前代。
- **GC 不在写路径。** 保留上一代与宽限窗口，避免与在读 Machine 竞争。

## 被否决的方案

**`tx/{epoch}/{txid}/` + `COMMIT` 标记 + 更新 `meta/tree`。** 三步写不是事务。崩在 `COMMIT` 与 `meta/tree` 之间时，恢复逻辑无法区分「已提交」与「提交到一半」，且 `COMMIT` 存在但没人引用时要额外扫描。上游不用这个形状：它把提交点放在一个数据库行上，其余全是可重放的幂等写（computer.md §5.2、`dofs/src/sync/apply.ts`）。

**整个 Workspace 写成一个大对象。** 每次 `fsync` 重写全量数据，写放大与并发都不可接受。

**用 `{wid}/epoch` 与 `{wid}/meta/tree` 两个条件写对象。** 两个 CAS 点之间必然有不一致窗口，又回到上面的问题。

**位置寻址（`blk/{block_no}`）+ epoch 前缀。** 键不含内容，旧写者能覆盖新代引用的字节，fencing 只能拒 `HEAD`，拒不了块。并发写、去重、GC 三项同时失效。
