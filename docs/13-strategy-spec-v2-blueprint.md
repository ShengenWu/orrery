# 13. StrategySpec v2 蓝图：v1 覆盖 4 小时及以上频率的 99% 策略

本文是 v1 上线前策略层的目标设计，取代 [09](09-agent-native-research-coverage.md) §4.1 与 §4.2 中尚未实现的部分（已实现的筛选链与 `TopNBuffer` 保留）。实施顺序见 [05](05-roadmap.md) M5–M7。

---

## 1. 目标与「覆盖」的定义

**范围**：bar 周期为 4 小时、日、周的策略，市场为美股、A 股、港股与加密货币（现货与永续）；期货以连续合约形式支持。

**覆盖**的含义：任何这一频率范围内的策略都能在 bench 中运行，并进入同一套账务、证据与研究纪律。它不要求每个策略都能写成声明式 JSON。

| 层 | 目标覆盖 | 内容 |
|---|---|---|
| 原生声明式 | 约 75–80% | 截面多因子与轮动、规则进出场（突破、均线、CTA）、分批加减仓、多空与杠杆预算、目标波动率、偏离阈值调仓 |
| 执行与账务 | 所有层共用 | 时间轴、条件单、成本、资金费率与融券费、分红、市场交易约束 |
| 策略子进程 | 其余约 20% | 配对与统计套利、带约束的优化器、滚动训练的模型、复杂多腿 |

声明式 Spec 不追求图灵完备。超出原生层的逻辑一律走子进程；子进程的结果与原生策略使用同一个撮合与账务内核，因此结论可以直接比较。

## 2. 现状缺口（2026-12-18，main `74272b2`）

| 缺口 | 现状 | 影响 |
|---|---|---|
| 时间轴 | `MarketPanel.dates: Vec<String>`；读取时把 Utf8 截取前 10 个字符、把 Timestamp 转成日期 | 1m、5m 数据只能在 K 线图中查看，无法用于因子与回测；4h 不存在 |
| 年化 | `trading_days_per_year(market)` 按「日」计 | 4h 的波动率、Sharpe、IC 年化错误 |
| 调仓 | `RebalanceSchedule { Daily, WeeklyMon, MonthlyFirst }` | 没有每 N 根 bar、季末、偏离阈值调仓 |
| 方向与杠杆 | `Direction { LongOnly, LongShort }`；`allow_leverage: bool` | 没有净敞口与总敞口预算，不支持纯空头 |
| 定权 | `WeightingScheme { Equal, InvVol20d, SignalProportional }` | 窗口写死为 20 天；没有风险平价、固定权重、目标波动率、ATR 定仓 |
| 状态 | 每个调仓日重新计算全部目标权重 | 没有「持有、不动」状态，没有独立的入场规则，不能分批加减仓 |
| 成交 | `FillPrice { NextOpen, NextClose }` | 没有止损单、限价单、盘中触发 |
| 成本与融资 | 佣金、滑点、价差三个 bps；现金利率 | 没有资金费率、融券费、分红、冲击成本、成交额占比上限 |
| 市场约束 | 只处理停牌（`NaN`） | 没有涨跌停、A 股 T+1、整手 |

## 3. 时间轴 v2（所有后续工作的前提）

### 3.1 面板
- `MarketPanel` 用 `bars: Vec<i64>` 取代 `dates`，值为 bar **开始**时刻的 UTC 毫秒；另存 `timeframe` 与数据源 `timezone`。
- 决策发生在 bar **收盘**时刻；`signal_lag_bars` 与成交时点一律按 bar 计。
- 显示层按数据源时区格式化：日线及以上显示日期，4h 显示日期加时间。
- `timeframe` 取值：`4h`、`1d`、`1w`。v1 的回测与因子不支持 4h 以下的 bar；更细的数据只作为重采样来源与盘中触发判定来源（§5.2）。
- **回归要求**：`timeframe = 1d` 时，现有全部因子与回测结果逐位不变。

### 3.2 重采样
- 引擎可由 1m、5m、1h 数据源生成 4h、1d、1w 面板，结果缓存方式与现有面板相同。
- **锚定规则**：有交易时段的市场从每个交易时段开盘起切分，最后一根截断在收盘（美股 4h：09:30–13:30、13:30–16:00；港股按午休分为上下午两段）；加密货币从 UTC 00:00 起切分。
- OHLCV 聚合：开盘价取首根、最高价与最低价取极值、收盘价取末根、成交量与成交额求和；其他数值字段默认取末值，可在数据源中声明聚合方式。

### 3.3 年化
- `bars_per_year(market, timeframe)`：由交易日历统计每年的 bar 数，可在数据源中覆盖。参考值：美股 4h 为 504，加密货币 4h 为 2190，A 股 1d 为 242。
- 所有年化指标（波动率、Sharpe、Sortino、IC 年化、换手率）改用这个函数。

### 3.4 DSL
- 整数窗口一律表示 **bar 数**，含义与现在相同（日线下即天数）。
- **时长字面量**：`ts_mean(close, "20d")`、`ts_max(high, "4w")`。按 `每个交易时段的 bar 数 × 时段数` 换算成 bar 数，日线下与整数窗口等价。
- **多周期对齐**：`tf("1d", expr)` 在更粗周期的面板上求值，再按 as-of 方式对齐到当前 bar，**只使用已经收盘的更粗周期 bar**，因此不会引入未来数据。v1 只允许引用比当前周期更粗的周期。
- **跨标的引用**：`ref("US:SPY", expr)`，可以与 `tf` 嵌套。
- **盘中聚合因子**（原 M4「日内分钟线聚合因子」）：`intraday("5m", expr, reducer)`，把 bar 内的细粒度数据聚合成一个值（如已实现波动率、收盘前 30 分钟收益），reducer 可取 `sum`、`mean`、`std`、`last`、`first`。

### 3.5 调仓触发
```json
"rebalance": {
  "schedule": {"type": "calendar", "period": "month", "nth_bar": -1},
  "drift_trigger": 0.05,
  "min_trade_weight": 0.005
}
```
- `schedule` 有两种写法：
  - `every_n_bars { n }`；
  - `calendar { period: day | week | month | quarter, nth_bar }`：每个周期的第 `nth_bar` 根 bar，`1` 表示第一根，`-1` 表示最后一根。
- `drift_trigger`：在两个计划调仓时点之间逐 bar 检查，任一持仓的实际权重偏离上次目标权重超过阈值时，提前触发一次调仓。
- `min_trade_weight`：调仓时，目标权重变化小于这个值的标的不交易（不交易区间）。

## 4. StrategySpec v2

### 4.1 总体结构
```json
{
  "spec_version": 2,
  "id": "...", "name": "...",
  "timeframe": "4h",
  "signals": [{"factor_id": "mom", "weight": 1.0}],
  "portfolio": {
    "filters": ["adv('20d') > 5e6"],
    "select": { "...": "截面选股或规则选股，见 4.2" },
    "sizing": { "...": "见 4.3" },
    "scale": [ "...加减仓规则，见 4.4" ],
    "exit": [ "...离场规则，见 4.5" ],
    "overlay": [ "...整体敞口调节，见 4.6" ],
    "budget": { "...": "见 4.6" },
    "rebalance_config": { "...": "见 3.5" }
  },
  "execution_overrides": { "...": "见第 5 节" }
}
```

每根 bar 收盘时，阶段的执行顺序固定为：

```text
筛选 filters → 打分 signals → 选股 select → 定仓 sizing → 加减仓 scale → 离场 exit → 敞口调节 overlay → 预算约束 budget → 生成订单
```

截面选股只在调仓触发时执行；加减仓、离场与敞口调节每根 bar 都会求值。

### 4.2 选股：一条流水线，两种写法

**截面选股**（`type` 为 `rank`）适用于多因子与轮动：
```json
"select": {
  "type": "rank",
  "long":  {"type": "top_n_buffer", "entry_n": 10, "keep_n": 30},
  "short": {"type": "top_n", "n": 10},
  "group_by": "industry", "per_group_n": 2
}
```
- `long` 与 `short` 都可以省略，所以纯多头、纯空头、多空都能表达。`short` 取得分最低的一端。
- 规则沿用现有的 `top_n`、`top_pct`、`threshold`、`top_n_buffer`；`top_n_buffer` 扩展到空头一侧。
- 设置 `group_by` 后，在每个分组内分别选股。

**规则选股**（`type` 为 `rule`）适用于 CTA、突破、波段、择时：
```json
"select": {
  "type": "rule",
  "entry_long":  {"when": "close > ts_max(high, 20)[1]", "order": {"type": "stop", "price": "ts_max(high, 20)"}},
  "entry_short": {"when": "close < ts_min(low, 20)[1]"},
  "exit_long":   {"when": "close < ts_min(low, 10)[1]"},
  "exit_short":  {"when": "close > ts_max(high, 10)[1]"}
}
```
- 每个标的有一个状态：空仓、多头或空头。每根 bar 只对相关状态求值：空仓时看入场条件，持仓时看离场条件。条件都不满足时**保持原状**。
- 同一根 bar 上反向入场与离场同时成立时，先平仓再反手。
- `order` 可省略，默认在下一根 bar 开盘按市价成交；也可以指定止损单或限价单（§5.2）。
- `x[k]` 表示 k 根 bar 之前的值，是 `ts_delay(x, k)` 的简写。

两种写法共用后面所有阶段。

### 4.3 定仓
| `sizing.type` | 参数 | 用途 |
|---|---|---|
| `equal` | | 等权 |
| `signal` | | 与得分成比例 |
| `inv_vol` | `window` | 波动率倒数加权（取代 `InvVol20d`） |
| `risk_parity` | `window`, `cov: diag \| full` | 等风险贡献 |
| `fixed` | `weights: {symbol: w}` | 固定配比，如 60/40 |
| `vol_target` | `annual`, `window` | 每个持仓分别按目标波动率定仓 |
| `atr_risk` | `risk_per_trade`, `atr_window`, `stop_atr` | 每笔交易风险占净值的固定比例（海龟定仓） |

`max_position_weight` 与 `max_group_weight` 在 `budget` 中统一约束。

### 4.4 加减仓
```json
"scale": [
  {
    "when": "pos.side == 1 and close > pos.last_entry_price + 0.5 * atr(20)",
    "action": {"type": "add_units", "units": 1, "max_units": 4}
  },
  {
    "when": "pos.return > 0.3",
    "action": {"type": "reduce", "fraction": 0.5},
    "once": true
  }
]
```
- 一个单位取该段持仓首次成交的实际数量。加仓受 `max_units` 与 `budget` 限制。
- `once: true` 限制同一段持仓只下单一次。可选的 `order` 缺省为市价单。

### 4.5 离场
```json
"exit": [
  {"type": "signal", "when": "pos.mae_atr > 2", "action": {"type": "close"}},
  {
    "type": "order",
    "order": {"type": "stop", "price": "pos.peak_price * 0.92"},
    "when": "pos.side == 1",
    "action": {"type": "close"}
  },
  {
    "type": "signal", "when": "pos.bars_held >= 30",
    "action": {"type": "reduce", "fraction": 0.5}
  },
  {
    "type": "signal", "when": "portfolio.drawdown > 0.15",
    "action": {"type": "close"}, "cooldown": {"type": "bars", "n": 20}
  }
]
```
- `signal` 在收盘时判定，按 `order` 从下一根 bar 起撮合，默认市价。
- `order` 每根收盘重新计算 `stop` 或 `limit` 价格。省略 `when` 表示持仓时持续挂单（§5.2）。
- `cooldown` 从离场实际成交时生效，可配置 `{"type": "bars", "n": 20}` 或 `{"type": "next_rebalance"}`。规则选股支持 `bars`。

### 4.6 敞口调节与预算
```json
"overlay": [{"when": "tf('1d', close < ts_mean(close, 200))", "symbol": "US:SPY", "exposure": 0.5}],
"budget": {
  "gross_max": 1.5, "net_min": -0.2, "net_max": 1.0,
  "target_vol": {"annual": 0.10, "window": "60d", "max_leverage": 2.0},
  "max_position_weight": 0.10, "max_group_weight": {"industry": 0.25},
  "max_turnover": 0.5
}
```
- `overlay` 按比例缩放整个组合的敞口；多条规则同时成立时取最小值。`symbol` 指定在哪个标的上求值，省略时在组合层面求值（只能使用 `portfolio.*` 变量）。
- `budget` 依次施加：先按 `target_vol` 缩放，再用 `gross` 与 `net` 截断，再迭代满足单票与分组上限，最后检查换手上限。

### 4.7 状态变量
| 作用域 | 变量 |
|---|---|
| 组合 | `portfolio.nav`、`drawdown`、`gross`、`net`、`ret(n)`、`vol(n)` |
| 持仓 | `pos.side`（1、0、-1）、`units`、`entry_price`、`last_entry_price`、`avg_price`、`peak_price`、`trough_price`、`return`、`bars_held`、`mfe`、`mae`、`mfe_atr`、`mae_atr` |

状态变量只能用在 `scale`、`exit`、`overlay` 中，以及规则选股的 `exit_*` 中；用在 `signals` 与 `filters` 中会报错，因为它们会被预先计算。

### 4.8 交易原因
每笔成交都记录原因，可取 `entry_rank`、`entry_rule`、`buffer_keep`、`rebalance_exit`、`rule_exit`、`stop`、`limit`、`scale_add`、`scale_reduce`、`overlay`、`budget`、`drift`、`liquidation`、`subprocess`，以及触发它的规则序号。K 线复盘直接显示这些原因。

### 4.9 兼容
- 没有 `spec_version` 的旧 Spec 自动升级为 v2：
  - `direction` 与 `selection` 转为 `select.rank`；
  - `weighting` 转为 `sizing`，其中 `InvVol20d` 转为 `inv_vol { window: 20 }`；
  - `rebalance` 转为 `calendar` 写法；
  - `max_position_weight` 与 `allow_leverage` 转为 `budget`。
- 已经保存的运行保留原始 Spec；重新运行时用升级后的 Spec，结果必须与原结果逐位一致（回归测试）。

## 5. 执行与账务 v2

### 5.1 账户
- 持仓按股数或合约数记账，区分多头与空头。账户维护现金、保证金占用、总敞口与净敞口。
- 标的元数据：`lot_size`、`tick_size`、`multiplier`、`margin_rate`、`shortable`，由数据源或市场预设提供。
- **强平**：权益低于维持保证金时，按持仓比例减仓直到满足要求，原因记为 `liquidation`。

**M5.5 等价性**：零费用时，净值、现金、持仓与实现权重按 `1e-9` 逐项核对。显式设置 `min_trade_weight` 时，两条路径的成交记录直接逐笔核对。省略该设置时，逐笔比较只将 v2 中满足 `|weight_delta| > 1e-4` 的记录与 v1 对齐。这个筛选仅用于对照 v1 的成交表。v2 记录实际执行的微额成交，普通调仓仅将不超过成交参考权益 `1e-12` 倍的变动名义金额视为浮点噪声。每笔费用可由 `|quantity| × price × multiplier × cost_rate` 还原。有费用时，v1 的漂移分母采用扣费前权益，v2 按扣费后的真实现金和股数核对账本。

### 5.2 订单与成交
| 订单 | 成交规则 |
|---|---|
| 市价（默认） | 下一根 bar 开盘价；可选 `next_close`，或 `vwap_next`（有细粒度数据时取下一根 bar 的 VWAP，否则取 `(H+L+C)/3`） |
| 止损单（`stop`） | 下一根 bar 的价格区间触及止损价时成交；跳空越过时按开盘价成交 |
| 限价单（`limit`） | 下一根 bar 的价格区间触及限价时，按限价或更优的开盘价成交 |

原生 VWAP 缺失或无效时，面板用 `close` 回填并通过 `vwap_filled` 标记；DSL 读取回填值，`vwap_next` 回退至 `(H+L+C)/3`，再回退至 `close`。

- **同一根 bar 内多个条件单同时触及**：默认按对策略最不利的顺序成交（止损先于止盈）。如果数据源有 4h 以下的细粒度数据，可设 `intrabar: "fine"`，按细粒度数据的实际先后顺序判定。
- 条件单默认只在下一根 bar 有效；设 `"tif": "gtc"` 后持续有效，直到成交或被规则撤销。

### 5.3 成本
- 佣金：`commission_bps` 加每笔最低佣金 `min_commission`。
- 滑点与价差：沿用现有参数。
- **冲击成本**：`impact: {"model": "sqrt", "k": 0.1}`，即成本 = k·σ·√(成交额 / 平均成交额)。
- **成交额占比上限**：`max_participation`（如 0.1）。超出的部分顺延到下一根 bar，记为部分成交。

### 5.4 融资与现金流
- **资金费率**：数据源提供 `funding_rate` 字段及结算时点（永续合约通常每 8 小时一次），在每个结算时点按持仓名义价值计入现金。
- **融券费**：空头按 `borrow_rate`（字段或年化常数）逐 bar 计提。
- **分红**（原 M4 待办）：数据源声明复权口径（只拆股、含分红）。只拆股的数据按除息日确认、派息日入账现金；含分红的数据不再另行入账，避免重复计算。
- **期货**：连续合约由数据源适配器生成并提供换月日期；引擎在换月日按换月价差计入成本，并按 `multiplier` 与 `margin_rate` 计算保证金。

### 5.5 市场约束（由市场预设启用）

新建 v2 股数记账策略省略 `execution_overrides.constraints` 时使用市场预设。完全关闭时传入 `{"preset":false}`，且省略其余约束字段。

| 约束 | 规则 |
|---|---|
| 涨跌停 | 数据源提供 `limit_up` 与 `limit_down`，或由预设按比例计算。成交 bar 开盘即处于涨停且最高价等于最低价时不能买入，跌停时同理不能卖出；未成交部分顺延 |
| T+1 | A 股当日买入的股数当日不可卖出。按交易日计，与 bar 周期无关 |
| 整手 | 买入数量向下取整到 `lot_size` 的整数倍；卖出允许零股清仓 |
| 最小成交额 | 低于 `min_notional` 的订单不发出 |
| 可卖空 | `shortable = false` 的标的不能开空头 |

### 5.6 执行假设披露
每次运行把以上生效的规则写进结果，作为 `execution_assumptions`（对应 [12](12-quantdinger-hands-on-comparison.md) §5.1）。

## 6. 策略子进程协议 v1

### 6.1 声明
```json
{
  "spec_version": 2, "id": "pairs-study", "name": "配对研究", "timeframe": "1d",
  "subprocess": {
    "strategy_id": "pairs",
    "params": {"entry_z": 2.5},
    "timeout_ms": 30000
  },
  "portfolio": {"budget": {"gross_max": 1.0}}
}
```

- M7.1b 按 `strategy_id` 定位已授信工作区的 `strategies/<id>/`。启动入口、`lookback_bars`、`fields`、`factors` 和默认参数来自该目录的 `strategy.toml`。目录禁止符号链接。请求只提供 ID、参数覆盖和超时。
- 子进程要求 v2。须省略非空 `signals` 及 `select`、`sizing`、`scale`、`exit`、`overlay` 和 `rebalance_config`。原生组合仍通过 `portfolio.rebalance_config` 定义调仓。子进程通过每次决策的 `next_wakeup_bars` 设置自身节奏。
- 引擎执行目标权重或订单的账务与撮合。`budget` 应用于目标权重。订单要求股数记账。完整的启动限制、预览、失败落盘与重放规则见[引擎契约](02-contract-and-agent-protocol.md#工作区子进程策略m71b)。

### 6.2 交互
```text
握手      引擎 → 进程：协议版本、timeframe、标的、字段、params、seed
          进程 → 引擎：能力声明（target_weights | orders）、参数清单、可选代码版本、依赖

每个决策 bar t
          引擎 → 进程：当前持仓、账户、成员变化与 bar 范围
          引擎 → 进程（Arrow IPC）：首次 [t-L, t] 的面板与因子，后续仅推新增 bar
          进程 → 引擎：目标权重或订单（可含止损单与限价单）+ 每个标的的原因
                       可选 next_wakeup_bars：下次需要被调用的间隔

结束      引擎 → 进程：结束消息；进程可回传诊断信息
```
- 引擎只推送 t 及以前的数据，所以协议层面不会出现未来数据。滚动训练在进程内完成，只能使用已经推送的数据。
- **超时**：每步默认 30 秒，可配置；超时或进程崩溃时，运行失败并保留已经完成的部分。
- **可复现**：引擎记录代码、原始 TOML 和握手依赖清单的独立 SHA-256，并保存合并参数。Python 依赖清单包含解释器版本。握手的固定 `seed` 为 0。

### 6.3 Python SDK 与模板
- `quant_bench.strategy.Strategy` 基类：`on_start(ctx)`、`on_bar(ctx) -> Targets | Orders`、`on_end(ctx)`。复用 PR #13 的 Arrow IPC 通道。
- `qb strategy scaffold --lang python`，附带三个官方模板：
  1. **配对交易**：协整检验、对冲比例、按价差偏离开平仓；
  2. **滚动训练**：LightGBM 每 63 根 bar 重新训练一次，输出得分后截面选股；
  3. **均值方差优化**：基于 cvxpy，约束行业中性、Beta 中性，并带换手惩罚。
- 同一套 SDK 也支持用 Python 编写数据适配器（原 M5.1b）。

### 6.4 性能预算
美股 4h 一年 504 根 bar，加密货币 4h 一年 2190 根。10 年的加密货币 4h 策略约 2.2 万次调用，每次 IPC 开销在毫秒级，可以接受。`next_wakeup_bars` 让只在调仓时需要计算的策略跳过中间的 bar。

### 6.5 事件型数据源与双时间戳 PIT 对齐

- 注册表与适配器 `describe` 同时声明 `kind = "events"`，`frequency` 取 `"events"` 或省略。事件源随字段引用加载，行情主源仍使用 `kind = "bars"`。
- Arrow IPC 每批提供非空 `symbol: Utf8`、`event_time: Timestamp(Millisecond, UTC)`。存在的 `available_at` 列须为同一时间戳类型且全列非空。缺列须显式配置 `delay`，格式为正整数与 `m`、`h`、`d` 或 `w`，引擎用带溢出检查的 `event_time + delay` 合成可见时刻。读请求使用 UTC 日期，按可见日期筛选，合成源按事件日期筛选并由引擎提前读起点。
- 事件按 `(bar_ends[t-1], bar_ends[t]]` 落桶，首 bar 计数使用 `[bars[0], bar_ends[0]]`。末 bar 结束后的事件排除在窗口外。桶内按 `(available_at, event_time, 流内行序)` 升序，修订在其可见时刻作为新行出现。粗周期 `tf` 使用粗周期自己的时间轴和结束时刻。
- 可空数值 `Float64` 过滤空值和非有限值后依 `FieldAgg` 聚合（默认 `last`，另有 `first`、`sum`、`mean`、`max`、`min`），可空分类 `Utf8` 取最后一个有效标签。数值自动生成 `<field>_count`，分类可显式请求计数。计数列为 `Float64`，空桶为 `0.0`。
- 值缺省稀疏。`ffill_max_age` 按目标周期解析为正整数 bar 数，允许该周期支持的 `Nd`、`Nw`。填充值的年龄始终从最近的实际观测计起。引擎按前序交易时段预取限龄历史，并回退 `delay` 所需的读取跨度。第 0 根 bar 之前的观测只用于提供限龄起始值。计数始终按实际到达的桶计算。
- 事件值及派生计数名在生效的数据源和工作区 Dataset 中全局唯一，以裸字段名自动解析。事件列名避开 bar 保留字段、双时间戳、`member` 和 `_count` 后缀。分类可用于 DSL 分组与策略选股。正式回测冻结实际命中的脱敏源配置，重放按健康和信任闸门恢复，并比较主面板及相关粗周期面板哈希。[HTTP 与注册表契约](02-contract-and-agent-protocol.md#事件型数据源m73b)

## 7. 研究纪律接入
- 原生层：每条规则中的数值阈值、`sizing` 与 `budget` 参数都计入参数个数。
- 子进程：按实际传给握手的合并参数键数计入 DSR。成功保存的研究运行沿用工作区和课题的试验计数规则。失败与重放不新增试验。
- 这些计数由 M8 的多重检验校正使用。

## 8. 覆盖矩阵

| 策略类型 | 层 | 依赖 |
|---|---|---|
| 截面多因子（纯多、多空、行业中性选股） | 原生 | 现有 + `select.rank`、`group_by` |
| 行业或 ETF 轮动、动量轮动 | 原生 | 现有 |
| 股债固定配比、风险平价 | 原生 | `sizing.fixed`、`risk_parity`、`calendar` 调仓、`drift_trigger` |
| 目标波动率组合 | 原生 | `budget.target_vol` |
| 大盘择时、回撤降仓 | 原生 | `overlay`、`tf`、`ref` |
| 海龟、通道突破、均线交叉 | 原生 | `select.rule`、止损单、`atr_risk`、`scale` |
| 多周期趋势（日线定方向、4h 进出场） | 原生 | `tf` |
| 加密货币永续趋势与多空 | 原生 | 4h 时间轴、资金费率、保证金、强平 |
| 期货 CTA | 原生 | 连续合约、`multiplier`、保证金 |
| 均值回归、波段 | 原生 | `select.rule`、限价单 |
| 事件驱动（财报后、指数调样） | 原生 | 数据源提供事件字段（如 `days_since_earnings`）+ `select.rule` |
| A 股、港股多因子 | 原生 | 涨跌停、T+1、整手 |
| 配对交易与统计套利 | 子进程 | 官方模板 |
| 带约束的组合优化 | 子进程 | 官方模板 |
| 滚动训练的模型 | 子进程 | 官方模板 |
| 期权、复杂多腿、做市 | 不在 v1 范围 | |

## 9. 实施切分（交给 Codex，按顺序合入）

| 阶段 | PR | 内容 | 验收 |
|---|---|---|---|
| M5 时间轴与执行 | 5.1 | 面板时间戳、`timeframe`、`bars_per_year` | 日线结果逐位不变 |
| | 5.2 | 1m、5m、1h 重采样为 4h 与周线；按交易时段锚定 | 美股、港股、加密货币切分边界单元测试 |
| | 5.3 | DSL 时长字面量、`x[k]`、`tf`、`ref`、`intraday` | 多周期对齐无未来数据的测试 |
| | 5.4 | 调仓触发器：`every_n_bars`、`calendar`、`drift_trigger`、`min_trade_weight` | |
| | 5.5 | 账户 v2：股数记账、空头、保证金、强平 | |
| | 5.6 | 订单：止损单、限价单、`vwap_next`、同一 bar 内的成交顺序 | 跳空与同 bar 双触发的测试 |
| | 5.7 | 成本与融资：最低佣金、冲击成本、成交额占比、资金费率、融券费、分红、期货换月 | AGG 总回报与发行方数据对照 |
| | 5.8 | 市场约束：涨跌停、T+1、整手、最小成交额、可卖空 | |
| | 5.9 | App：4h K 线与时间显示、新字段与交易原因展示 | |
| M6 StrategySpec v2 | 6.1 | v2 schema 与旧 Spec 自动升级 | 现有全部运行重放结果一致 |
| | 6.2 | `select.rank` 双边与分组、`budget` | |
| | 6.3 | `sizing` 七种方式 | |
| | 6.4 | `select.rule` 状态机 | 海龟策略的参考实现对照 |
| | 6.5 | `scale`、`exit`、`overlay`、状态变量（**吸收原 M5.3a**） | |
| | 6.6 | 交易原因写入成交记录与 K 线复盘 | |
| M7 子进程 | 7.1 | 协议与 Rust 宿主：握手、逐 bar 调用、超时、证据 | |
| | 7.2 | Python SDK、`scaffold` 与三个模板；Python 数据适配器 | 子进程实现的等权 TopN 与原生结果一致 |

## 10. 不在 v1 范围
- 4h 以下周期的回测与因子；
- 期权及期权组合；
- 逐笔数据与盘口；
- 引擎内置的二次规划优化器（v1 由子进程模板提供）。
