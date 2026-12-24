# Go 领域建模指南

## 构件映射

| DDD 构件 | Go 表达 |
|---|---|
| 值对象 | 小 struct 或具名类型，字段未导出，值接收者方法，构造函数校验后返回值。可比较时直接用 `==`。 |
| 实体 ID | 具名类型 `type OrderID string`，防止不同 ID 互相误传。 |
| 实体 / 聚合根 | struct，字段全部未导出，指针接收者方法修改状态，构造函数 `NewXxx(...) (*Xxx, error)`。 |
| 枚举 / 状态 | `type OrderStatus int` / `string` + `const` 块 + `String()` + `IsValid()`。 |
| 领域服务 | 无状态 struct，依赖通过构造函数注入接口；或纯函数。 |
| 仓储 | 领域包里定义 `interface`，基础设施包里实现。 |
| 领域事件 | 每个事件一个 struct，实现一个小接口（如 `EventName() string`、`OccurredAt() time.Time`）。 |
| 共享行为 | 嵌入（embedding）。只用于复用通用部分，如 `AggregateBase` 收集事件；不表达 is-a。 |
| 多态 | 小接口，在使用方定义（consumer-side interface）。 |

## 惯用写法

### 值对象：构造即校验

```go
type Money struct {
	amount   decimal.Decimal
	currency Currency
}

func NewMoney(amount decimal.Decimal, c Currency) (Money, error) {
	if amount.IsNegative() {
		return Money{}, ErrNegativeAmount
	}
	if !c.IsValid() {
		return Money{}, ErrInvalidCurrency
	}
	return Money{amount: amount, currency: c}, nil
}

func (m Money) Add(o Money) (Money, error) {
	if m.currency != o.currency {
		return Money{}, ErrCurrencyMismatch
	}
	return Money{amount: m.amount.Add(o.amount), currency: m.currency}, nil
}

func (m Money) Amount() decimal.Decimal { return m.amount }
```

注意：含 `decimal.Decimal` 的 struct 不能用 `==` 比较，需要提供 `Equal` 方法。

### 聚合根：字段私有，行为方法守护不变量

```go
type Order struct {
	AggregateBase           // 嵌入：复用事件收集
	id        OrderID
	status    OrderStatus
	quantity  Quantity
	filled    Quantity
	fills     []Fill        // 聚合内实体，按值持有
	accountID AccountID     // 跨聚合只存 ID
}

func (o *Order) Fill(qty Quantity, price Price, at time.Time) error {
	if !o.status.CanTransitionTo(StatusPartiallyFilled) && !o.status.CanTransitionTo(StatusFilled) {
		return fmt.Errorf("fill order %s in status %s: %w", o.id, o.status, ErrInvalidTransition)
	}
	newFilled := o.filled.Add(qty)
	if newFilled.GreaterThan(o.quantity) {
		return ErrOverfill
	}
	o.fills = append(o.fills, newFill(qty, price, at))
	o.filled = newFilled
	if newFilled.Equal(o.quantity) {
		o.status = StatusFilled
	} else {
		o.status = StatusPartiallyFilled
	}
	o.record(OrderFilled{OrderID: o.id, Qty: qty, Price: price, At: at})
	return nil
}
```

要点：

- 没有 `SetStatus`。状态只能通过表达业务意图的方法改变。
- 只读访问器按需提供（`ID()`、`Status()`）；返回切片时返回副本，防止外部修改聚合内部。
- 持久化重建用单独的 `Rehydrate(...)`/`Restore(...)` 函数，跳过业务事件但仍做基本校验，和业务构造函数 `NewOrder` 分开。

### 状态机

```go
var orderTransitions = map[OrderStatus][]OrderStatus{
	StatusNew:             {StatusSubmitted, StatusRejected},
	StatusSubmitted:       {StatusPartiallyFilled, StatusFilled, StatusCancelled},
	StatusPartiallyFilled: {StatusPartiallyFilled, StatusFilled, StatusCancelled},
}

func (s OrderStatus) CanTransitionTo(next OrderStatus) bool {
	return slices.Contains(orderTransitions[s], next)
}
```

迁移表和状态图一一对应，评审时可以直接对照。

### 错误

领域错误用包级 sentinel（`var ErrOverfill = errors.New("...")`）或自定义类型；用 `%w` 包装上下文，调用方用 `errors.Is/As` 判断。

### 事件收集

```go
type AggregateBase struct{ events []DomainEvent }

func (b *AggregateBase) record(e DomainEvent) { b.events = append(b.events, e) }
func (b *AggregateBase) PullEvents() []DomainEvent {
	e := b.events
	b.events = nil
	return e
}
```

### 仓储

```go
type OrderRepository interface {
	Get(ctx context.Context, id OrderID) (*Order, error)
	Save(ctx context.Context, o *Order) error // 整个聚合一起保存
}
```

不要提供 `UpdateStatus(id, status)` 这类绕过聚合的方法。

## 包结构建议

```
internal/<context>/
  domain/        // 实体、值对象、事件、仓储接口、领域服务
  app/           // 应用服务：加载聚合 → 调用行为 → 保存 → 发布事件
  infra/         // 仓储实现、消息发布
```

`domain` 包不依赖 `infra`、数据库驱动、HTTP 框架。

## 常见反模式

- 所有字段导出 + `service` 里写逻辑（贫血模型）。
- `status string` 到处 `if o.Status == "FILLED"`。
- `float64` 表示金额或价格。
- 为了"像 OOP"用嵌入模拟继承，再通过类型断言区分子类。用接口或用 enum 字段 + 方法替代。
- 一个巨大的 `Order` 聚合里放用户、账户、持仓的完整对象。
