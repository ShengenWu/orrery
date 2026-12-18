# 指南：quant-bench 标准数据格式

> 给 Agent 和用户看的操作说明。完整设计见 `docs/06-data-model.md`。

quant-bench 不复制数据。每个数据源注册时声明「原始数据在哪」和「用哪个适配器读」。适配器按需读取原始文件，实时输出下面这份**标准格式**。原始数据如果已经是标准格式，就用内置的 `standard` 适配器，不用写代码。

## 1. K 线表

| 列 | 类型 | 必需 | 说明 |
|---|---|---|---|
| `symbol` | string | 长表必需 | 全局 ID `市场:代码`，如 `US:AAPL`、`CN:600519.SH`、`HK:00700`、`CRYPTO:BTC-USDT` |
| `ts` | 日线：date；日内：UTC 时间戳（毫秒），取 K 线开始时刻 | ✓ | |
| `open` `high` `low` `close` | f64 | ✓ | 价格，必须 > 0 |
| `volume` | f64 | ✓ | 成交量，≥ 0 |
| `vwap` | f64 | | 成交均价 |
| `amount` | f64 | | 成交额 |
| `dividend` | f64 | | 当日除息的每股现金分红（`ts` 为除息日） |
| `split_ratio` | f64 | | 当日拆股比例（2 表示 1 拆 2） |

- 市场：`US`、`CN`、`HK`、`CRYPTO`。
- 频率：`1d`、`1h`、`5m`、`1m`。目前因子评估和回测只在日线（`1d`）上运行。
- 复权口径（注册时声明）：`raw` 不复权，`split` 仅拆股调整，`total_return` 拆股和分红都已调整。

## 2. 用 `standard` 适配器时的文件要求

- 文件格式：Parquet（推荐）或 CSV，放在注册的 `path` 目录下（只读一层，不递归）。
- 布局 `layout`：
  - `long`：一个或多个文件，每行一根 K 线，必须有 `symbol` 列。
  - `per_symbol`：一个标的一个文件，文件名就是代码（`AAPL.parquet` → `US:AAPL`），可以没有 `symbol` 列。
- Parquet 列类型：`ts` 为 `date32`（日线）或 `timestamp`（日内，任意精度，按 UTC 解释）；价格量列为 `float64`；`symbol` 为 `utf8`。
- Parquet 分类列：可用 `sector`、`industry` 等列记录每根 K 线的类别。适配器从首个文件识别类型为 `utf8`、`large_utf8` 或 `dictionary<_, utf8|large_utf8>` 的分类列。列名须避开 `symbol`、`ts`、标准 K 线列以及衍生列 `ret`、`adv20`。`categorical_fields` 声明分类列，`fields` 声明数值列，两者互斥。后续文件缺少已声明的分类列时，该列值为空（null）。
- CSV：日线 `ts` 写 `YYYY-MM-DD`；日内写 RFC 3339（如 `2024-01-02T14:30:00Z`）。本轮 CSV 不支持分类列，除 `symbol`、`ts` 外只读取数值列。

## 3. 校验规则（`qb source test` 会逐条检查）

**格式错误（读取会被拒绝）**：缺列或类型不对；`symbol` 不是 `市场:代码` 或市场前缀与数据源不符；同一标的内 `ts` 不严格递增（重复或倒序）；返回了请求范围以外的标的或日期（没做下推）。

**数据质量警告（不阻止使用）**：价格 ≤ 0 或缺失；`high` 低于 `max(open, close)` 或 `low` 高于 `min(open, close)`；成交量为负；非数字币市场出现周末日期。

每条问题都会给出标的、时间、列、期望值和实际值。
