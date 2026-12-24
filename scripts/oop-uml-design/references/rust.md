# Rust 领域建模指南

## 构件映射

| DDD 构件 | Rust 表达 |
|---|---|
| 值对象 | newtype 或小 struct，字段私有，`#[derive(Debug, Clone, PartialEq, Eq)]`（能 `Copy` 就加），`TryFrom`/`new` 返回 `Result`。 |
| 实体 ID | newtype：`pub struct OrderId(Uuid);`，不同 ID 类型无法混用。 |
| 实体 / 聚合根 | struct，字段私有，`&mut self` 方法改变状态并返回 `Result<_, DomainError>`。实体不派生 `PartialEq`（或手写为只比较 ID）。 |
| 状态 | `enum`。每个状态可携带自己的数据（如 `Cancelled { reason, at }`），非法组合在类型层面不可表达。 |
| 领域服务 | 无状态 struct 或函数，依赖以泛型参数或 `&dyn Trait` 注入。 |
| 仓储 | 领域模块里定义 `trait`，基础设施 crate/模块实现。 |
| 领域事件 | 一个 `enum OrderEvent { Submitted {..}, Filled {..} }`，或每事件一个 struct。 |
| 多态 / 能力 | trait。不要用 trait 模拟类继承层级。 |

## 惯用写法

### 值对象

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Quantity(u64);

impl Quantity {
    pub fn new(v: u64) -> Result<Self, DomainError> {
        if v == 0 {
            return Err(DomainError::ZeroQuantity);
        }
        Ok(Self(v))
    }
    pub fn value(self) -> u64 { self.0 }
    pub fn checked_add(self, o: Self) -> Option<Self> { self.0.checked_add(o.0).map(Self) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Money {
    amount: rust_decimal::Decimal,
    currency: Currency,
}
```

newtype 字段不加 `pub`，否则外部可以绕过 `new` 构造非法值。

### 状态用 enum 携带数据

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderStatus {
    New,
    Submitted { at: DateTime<Utc> },
    PartiallyFilled,
    Filled,
    Cancelled { reason: CancelReason },
    Rejected { reason: String },
}
```

迁移写在聚合方法里，用 `match (&self.status, ...)` 穷举，编译器会提醒漏掉的分支。不要写 `_ => Ok(())` 这种兜底放行；兜底分支应该返回 `Err(InvalidTransition)`。

### 聚合根

```rust
pub struct Order {
    id: OrderId,
    account_id: AccountId,        // 跨聚合只存 ID
    status: OrderStatus,
    quantity: Quantity,
    filled: u64,
    fills: Vec<Fill>,             // 聚合内实体按值拥有
    events: Vec<OrderEvent>,
}

impl Order {
    pub fn fill(&mut self, qty: Quantity, price: Price, at: DateTime<Utc>) -> Result<(), DomainError> {
        match self.status {
            OrderStatus::Submitted { .. } | OrderStatus::PartiallyFilled => {}
            ref s => return Err(DomainError::InvalidTransition { from: s.clone(), action: "fill" }),
        }
        let new_filled = self.filled.checked_add(qty.value()).ok_or(DomainError::Overflow)?;
        if new_filled > self.quantity.value() {
            return Err(DomainError::Overfill);
        }
        self.fills.push(Fill::new(qty, price, at));
        self.filled = new_filled;
        self.status = if new_filled == self.quantity.value() {
            OrderStatus::Filled
        } else {
            OrderStatus::PartiallyFilled
        };
        self.events.push(OrderEvent::Filled { order_id: self.id.clone(), qty, price, at });
        Ok(())
    }

    pub fn fills(&self) -> &[Fill] { &self.fills }   // 只读借用，外部无法修改
    pub fn take_events(&mut self) -> Vec<OrderEvent> { std::mem::take(&mut self.events) }
}
```

### Typestate（可选）

状态少且流程固定时，可以用泛型状态参数让非法调用编译不过：`Order<Draft>` 才有 `submit()`，返回 `Order<Submitted>`。代价是持久化和集合存储变复杂。默认用 enum；只有在用户强调编译期保证、且状态数少时才建议 typestate，并在"设计取舍"里写明。

### 错误

```rust
#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("quantity must be positive")]
    ZeroQuantity,
    #[error("fill exceeds order quantity")]
    Overfill,
    #[error("cannot {action} in status {from:?}")]
    InvalidTransition { from: OrderStatus, action: &'static str },
}
```

项目没用 `thiserror` 时，手写 `Display` 和 `std::error::Error`，不要为此新增依赖。

### 仓储

```rust
pub trait OrderRepository {
    fn get(&self, id: &OrderId) -> Result<Option<Order>, RepoError>;
    fn save(&self, order: &Order) -> Result<(), RepoError>;
}
```

项目是 async 时用 `async fn`（Rust 1.75+ trait 原生支持）或沿用项目已有的 `async-trait`。

## 模块结构建议

```
src/<context>/
  domain/
    mod.rs        // pub use 对外暴露的类型
    order.rs      // 聚合根 + 聚合内实体
    values.rs     // 值对象
    events.rs
    repository.rs // trait
  app/
  infra/
```

用 `pub(crate)` 限制只在 crate 内使用的构造路径（如持久化重建）。

## 常见反模式

- 所有字段 `pub`，逻辑写在外部 `impl OrderService`。
- `status: String` 或用 `bool` 组合表示状态（`is_filled`, `is_cancelled` 同时为 true）。
- `f64` 表示金额。
- 用 `Rc<RefCell<..>>` 在聚合之间互相持有引用。跨聚合用 ID。
- 为模仿继承定义 `trait Entity` 再让所有类型实现一堆无行为的方法。
