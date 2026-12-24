# Mermaid 画图约定

## 类图

### 构造型

用 `<<Stereotype>>` 标注每个类型的 DDD 角色：

`<<AggregateRoot>>`、`<<Entity>>`、`<<ValueObject>>`、`<<DomainService>>`、`<<DomainEvent>>`、`<<Repository>>`、`<<Enum>>`

### 聚合边界

每个聚合放进一个 `namespace`，名字用聚合根名加 `Aggregate`。跨聚合的类型不能在同一个 namespace 里。

### 关系

| 关系 | 语法 | 用于 |
|---|---|---|
| 组合 | `Order *-- "0..*" Fill` | 聚合根拥有聚合内实体/值对象，生命周期一致 |
| 依赖（ID 引用） | `Order ..> AccountId : references` | 跨聚合只通过 ID |
| 实现 | `OrderRepository <|.. PgOrderRepository` | 接口/trait 实现（通常只在评审现状图里出现） |
| 关联 | `OrderService --> OrderRepository` | 服务使用仓储 |
| 发布 | `Order ..> OrderFilled : emits` | 聚合产生事件 |

不要画继承箭头 `<|--` 表达 Go 嵌入或 Rust trait。Go 嵌入用组合 `*--` 并在关系上标 `: embeds`；trait/interface 实现用 `<|..`。

### 成员

- 只列对理解模型有用的字段和方法。私有字段用 `-`，公开方法用 `+`。
- 类型写目标语言的类型（`decimal.Decimal`、`Vec~Fill~`）。Mermaid 泛型用 `~T~`。
- 方法写业务行为（`+Cancel(reason) error`），不写 getter/setter。

### 示例

```mermaid
classDiagram
    namespace OrderAggregate {
        class Order {
            <<AggregateRoot>>
            -id OrderID
            -status OrderStatus
            -quantity Quantity
            -filled Quantity
            +Submit(at) error
            +Fill(qty, price, at) error
            +Cancel(reason) error
        }
        class Fill {
            <<Entity>>
            -id FillID
            -qty Quantity
            -price Price
        }
        class OrderStatus {
            <<Enum>>
            New
            Submitted
            PartiallyFilled
            Filled
            Cancelled
        }
    }
    class Quantity {
        <<ValueObject>>
        -value int64
    }
    class AccountID {
        <<ValueObject>>
    }
    class OrderRepository {
        <<Repository>>
        +Get(ctx, id) Order
        +Save(ctx, order) error
    }
    class OrderFilled {
        <<DomainEvent>>
    }

    Order *-- "0..*" Fill
    Order *-- OrderStatus
    Order *-- Quantity
    Order ..> AccountID : references
    Order ..> OrderFilled : emits
    OrderRepository ..> Order : persists
```

注意：Mermaid 不允许同一个类出现在多个 namespace 里。被多个聚合共用的值对象放在 namespace 外。

## 状态图

- 用 `stateDiagram-v2`。
- 迁移标签写触发方法名（和代码一致），必要时加守卫条件：`Submitted --> Filled : Fill [filled == qty]`。
- 起点 `[*] --> New`，终态 `Filled --> [*]`。
- 每条迁移都要能在代码的迁移表 / match 分支里找到对应项，反之亦然。

```mermaid
stateDiagram-v2
    [*] --> New
    New --> Submitted : Submit
    New --> Rejected : Reject
    Submitted --> PartiallyFilled : Fill [filled < qty]
    Submitted --> Filled : Fill [filled == qty]
    PartiallyFilled --> PartiallyFilled : Fill [filled < qty]
    PartiallyFilled --> Filled : Fill [filled == qty]
    Submitted --> Cancelled : Cancel
    PartiallyFilled --> Cancelled : Cancel
    Filled --> [*]
    Cancelled --> [*]
    Rejected --> [*]
```

## 语法自检

输出前检查：

- 类名、namespace 名只含字母数字和下划线。
- 每个 `namespace { }`、`class { }` 括号配对。
- 状态图的状态名不含空格（需要显示中文时用 `state "已提交" as Submitted`）。
