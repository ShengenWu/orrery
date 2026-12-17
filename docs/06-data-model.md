# 06. 数据模型：数据源注册、标的、标的池与「研究逻辑与数据解耦」

本文是 `quant-bench` 数据层的**单一事实源**。它取代 01/02 中旧的「Dataset（数据集）」概念：旧 Dataset 把「数据从哪来」「有哪些标的」「对齐好的价格面板」三件事混在一起，并被硬绑在因子评估、策略、K 线和样本外计数上。

---

## 1. 核心原则

1. **数据是底座，采用注册制，只存一份。** 用户声明数据放在哪里，`quant-bench` 不搬运、不复制、不强制生成第二份数据。每个数据源都通过一个**适配器**读取：原始数据已经是第 4 节的标准格式时用内置适配器；不是时，用户（通常是用户的 Agent）写一个 **Rust 适配器**注册进来，引擎读取时由它把原始数据**实时转换**成标准格式。
2. **因子和策略与数据解耦。** 它们只引用「标准字段」（`close`、`volume`、`pe_ttm`…），不写死任何数据源或标的。只要数据源能提供所需字段，同一个因子、同一个策略就能在美股、A 股、数字币上评估和回测。
3. **数据只在「运行」这一步绑定。** 一次回测 = 策略 × 标的池（及其数据源）× 时间窗 × 成本口径，产出不可变的运行记录。样本外查看计数也挂在这一层。
4. **Agent 是一等用户。** 每一个需要人写代码或判断的切入点（转换器、字段映射、校验失败修复）都有对应的 MCP 工具和提示词，让 Agent 能独立完成。

---

## 2. 对象一览

```text
 数据底座（注册制）                     研究逻辑（与数据解耦）
 ─────────────────                     ─────────────────────
 数据源 Source                          因子 Factor
   一份已落盘、符合标准格式的行情          DSL 表达式：只引用标准字段
   属性：市场、时区、交易日历、币种、       外部因子：带覆盖范围的信号数据
         频率、复权口径、提供的字段
     │                                  策略 Strategy
     ▼                                    因子组合 + 选股 / 加权 / 调仓
 标的 Instrument                          不含数据源、不含标的
   全局唯一 ID：US:AAPL、CN:600519.SH、
   CRYPTO:BTC-USDT
   一个标的可由多个数据源提供行情
     │
     ▼
 标的池 Universe
   同一市场内的一组标的
   静态列表 / 时点成分 / 某数据源全部标的
                     ╲                ╱
                      ▼              ▼
            运行 Run = 策略 × 标的池 × 数据源 × 时间窗 × 成本
            （不可变；样本外查看计数记在这里）

 K 线视图 = 一个标的 × 一个数据源，可叠加：
            某次运行在该标的上的买卖点 / 因子在该标的上的取值 / 另一数据源对比
```

---

## 3. 对象定义

### 3.1 数据源 `Source`

一份**已经是标准格式**的数据，加上描述它的元信息。

| 字段 | 必填 | 说明 |
|---|---|---|
| `id` | ✓ | 全局唯一，如 `massive_us_daily`、`alpaca_us_etf_daily` |
| `name` | ✓ | 显示名 |
| `market` | ✓ | `US` / `CN` / `HK` / `CRYPTO`（决定交易日历、默认执行规则、默认基准） |
| `frequency` | ✓ | `1d` / `1h` / `5m` / `1m` |
| `timezone` | ✓ | 如 `America/New_York`、`Asia/Shanghai`、`UTC` |
| `currency` | ✓ | `USD` / `CNY` / `USDT`… |
| `adjustment` | ✓ | `raw`（不复权）/ `split`（仅拆股）/ `total_return`（拆股 + 分红再投资） |
| `path` | ✓ | 原始数据所在目录（绝对路径） |
| `adapter` | ✓ | `standard`（内置，数据已是标准格式）或自定义 Rust 适配器的工程路径，见第 5 节 |
| `layout` | `standard` 适配器必填 | `long`（长表）或 `per_symbol`（一标的一文件），见 4.2 |
| `fields` | 自动 | 由适配器声明的可用字段列表 |

### 3.2 标的 `Instrument`

- **全局 ID 格式**：`市场:代码`。
  - 美股：`US:AAPL`、`US:SPY`
  - A 股：`CN:600519.SH`、`CN:000001.SZ`（带交易所后缀，避免沪深代码冲突）
  - 港股：`HK:00700`
  - 数字币：`CRYPTO:BTC-USDT`
- **一个标的、多个数据源。** `US:AAPL` 可以同时由 massive 和 alpaca 提供行情。每个市场在注册表里指定一个**主数据源**；K 线可以切换数据源或叠加另一个数据源做对比。
- 标的元信息（名称、类型 股票/ETF/指数/币、上市与退市日期、所属交易所）来自数据源附带的 `instruments` 表（见 4.4），可选。

### 3.3 标的池 `Universe`

截面因子（`cs_rank`、`cs_zscore`）和组合回测都在一个标的池内进行。

| 类型 | 说明 | 例子 |
|---|---|---|
| `static` | 固定的标的列表 | 美股 38 只 ETF |
| `membership` | 时点成分表：`symbol, start, end`，回测每一天只使用当天的成分 | 历史 SP500 成分（无幸存者偏差） |
| `all` | 某数据源在每一天有数据的全部标的 | 美股全市场 |

约束：**一个标的池只属于一个市场**（不跨交易日历和币种）。跨市场组合留作后续扩展。

### 3.4 因子 `Factor`

| 类型 | 和数据的关系 |
|---|---|
| **DSL 因子** | 纯公式，**与数据完全解耦**。引擎在解析 AST 时自动推导两项属性：<br>• `requires`：用到的字段，如 `[close, volume]`<br>• `scope`：含 `cs_*` 算子为 `cross_sectional`（必须有标的池），否则为 `time_series`（任意单个标的上都能算，可直接显示在 K 线副图） |
| **外部因子** | Python / LightGBM / GP 等产出的 `(date, symbol, value)` 文件。它**本质是信号数据而不是逻辑**，只覆盖当初计算过的标的和日期，注册时自动记录 `coverage`（市场、标的数、日期范围）。只能在覆盖范围内评估和回测，超出时引擎直接拒绝。 |

运行前检查：因子的 `requires` 必须是数据源 `fields` 的子集，否则拒绝运行并明确列出缺失字段，**不允许静默产生 NaN**。

DSL 里除行情字段（`open high low close volume vwap dividend ret adv20`）以外的小写标识符都是**数据源字段**（如 `net_inc`、`equity`）：`requires` 原样记录它，评估、回测、K 线副图时引擎只向数据源多请求这些列。数据源没有声明该字段时报错并列出它有的附加字段；因子在所选标的池和时间窗里一个值都没有时也报错，不返回全零结果。

### 3.5 策略 `Strategy`

- 只描述逻辑：使用哪些因子及权重、选股方式（Top N / 分位）、加权方式、调仓频率、仓位上限。
- **不含** `dataset_id`、数据源、标的列表。
- 执行规则（成交价、信号滞后、成本）按**市场默认值**给出，策略可以覆盖：

| 市场 | 默认成交 | 额外约束 | 默认基准 |
|---|---|---|---|
| `US` | T+1 开盘 | — | `US:SPY` |
| `CN` | T+1 开盘 | 当日买入次日才可卖；涨跌停不可成交；100 股整手 | `CN:000300.SH`（沪深 300） |
| `HK` | T+1 开盘 | 每手股数按标的 | `HK:2800`（盈富基金） |
| `CRYPTO` | 下一根 K 线开盘 | 7×24 交易日历 | `CRYPTO:BTC-USDT` |

### 3.6 运行 `Run`

一次回测或因子评估的不可变记录，**所有数据绑定都在这里**：

```json
{
  "run_id": "run_20261217_101500_a1b2",
  "kind": "backtest",
  "strategy_id": "mom_donchian_v1",
  "universe_id": "us_etf_38",
  "source_id": "alpaca_us_etf_daily",
  "window": { "in_sample": ["2016-01-04", "2022-12-31"], "out_of_sample": ["2023-01-01", "2026-12-11"] },
  "execution": { "preset": "US", "overrides": { "slippage_bps": 5.0 } },
  "benchmark": "US:SPY"
}
```

- 样本外查看计数的主键改为 `(universe_id, source_id, out_of_sample 窗口)`。
- 因子评估同样是一次运行（`kind = "factor_eval"`），绑定标的池、数据源和窗口。

---

## 4. 标准数据格式

标准格式有两个用途：一是**内置适配器**能直接读取的落盘格式；二是**所有适配器输出给引擎的数据格式**（以 Arrow 记录批次传递，列名和类型与下表一致）。自定义适配器不要求原始数据长成这样，只要求它的输出长成这样。

### 4.1 文件格式

- **Parquet**（推荐）或 **CSV**（UTF-8，带表头）。列名和类型必须与下表完全一致，不支持在注册时做列名映射：列名不同的数据用自定义适配器处理。

### 4.2 布局

| `layout` | 结构 | 适用 |
|---|---|---|
| `long` | 目录下任意数量的文件，每行一条 `(symbol, ts, …)` | 全市场、日度分片文件 |
| `per_symbol` | 每个标的一个文件，文件名为不带市场前缀的代码，如 `AAPL.parquet`；文件内可省略 `symbol` 列 | 少量标的 |

### 4.3 K 线表（必需）

| 列 | 类型 | 必需 | 说明 |
|---|---|---|---|
| `symbol` | string | `long` 布局必需 | 全局 ID，如 `US:AAPL` |
| `ts` | date（日线）/ timestamp UTC（日内） | ✓ | 日线为交易日；日内为该根 K 线的**开始**时间 |
| `open` `high` `low` `close` | float64 | ✓ | 按数据源声明的 `adjustment` 口径 |
| `volume` | float64 | ✓ | 成交量（股 / 张 / 币） |
| `vwap` | float64 | 可选 | 成交均价 |
| `amount` | float64 | 可选 | 成交额（计价币种） |
| `dividend` | float64 | 可选 | 当日每股现金分红（用于 `total_return` 口径校验） |
| `split_ratio` | float64 | 可选 | 当日拆股比例，无拆股为 1.0 |

### 4.4 可选附表（与 K 线表放在同一目录下的子目录）

| 子目录 | 列 | 用途 |
|---|---|---|
| `instruments/` | `symbol, name, type, exchange, list_date, delist_date` | 标的元信息、退市处理 |
| `fields/<name>/` | `symbol, ts, value` | 扩展字段（基本面、另类数据）。**`ts` 当天的值只能是那天已公开的信息**（按公告日 / 申报日前向填充），时点对齐由数据源负责 |
| `membership/<universe>/` | `symbol, start, end` | 时点成分，可直接注册为 `membership` 类型标的池 |

### 4.5 校验规则

校验对象是**适配器的输出**，分三个层次，避免为了校验而全量扫描几十 GB 数据：

- **注册时抽样校验**（`qb source validate`，秒级）：抽取若干标的的首、中、尾三段，以及若干个完整交易日的截面，任一条不满足即拒绝注册；
- **读取时随批校验**：引擎每收到一批数据就检查第 1–4 条，开销可以忽略；发现问题时拒绝该次运行并报出具体标的和日期；
- **后台全量审计**（`qb source audit`，可选）：完整扫描一遍，产出覆盖统计与问题清单。

每条错误都要可操作（标的、日期、列名、期望值、实际值、原始文件位置）：

1. 必需列齐全，类型正确；
2. `symbol` 符合 `市场:代码` 格式且市场与声明一致；
3. 同一 `(symbol, ts)` 无重复，且按 `ts` 单调递增；
4. `high ≥ max(open, close)`，`low ≤ min(open, close)`，价格 > 0，`volume ≥ 0`；
5. 日线的 `ts` 落在该市场交易日历上（数字币除外）；
6. 扩展字段的 `available_at ≥ ts`。

覆盖统计（标的数、日期范围、缺失率）由适配器的 `instruments` 接口提供，不需要扫描数据。

---

## 5. 注册与适配器

### 5.1 注册表

全局注册表位于 `~/Library/Application Support/quant-bench/registry.toml`，所有研究项目共享；研究项目的 `quant-bench.toml` 只**引用**数据源和标的池，不再声明数据路径：

```toml
# registry.toml（全局）
[sources.alpaca_us_etf_daily]
name = "Alpaca 美股 ETF 日线"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "split"
path = "/Users/me/code/alpha-usmart/data/alpaca/daily_clean"   # 原始数据，原地读取
adapter = "/Users/me/qb-adapters/alpaca_csv"                     # 自定义 Rust 适配器

[sources.massive_us_1m]
name = "Massive 美股全市场 1 分钟"
market = "US"
frequency = "1m"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = "/Users/me/code/alpha-usmart/data/massive_archive/bars_1m"
adapter = "/Users/me/qb-adapters/massive_npz"

[sources.vendor_parquet_daily]
name = "某数据商日线（已是标准格式）"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "total_return"
path = "/Volumes/data/vendor/daily"
adapter = "standard"
layout = "long"

[universes.us_etf_38]
market = "US"
type = "static"
symbols = ["US:SPY", "US:QQQ", "US:TLT"]   # …

[universes.sp500_pit]
market = "US"
type = "membership"
source = "massive_us_daily"   # 由该数据源适配器的 membership 接口提供成分区间

[markets.US]
primary_source = "massive_us_daily"
```

```toml
# 研究项目内的 quant-bench.toml
[workspace]
name = "alpha-usmart"
default_universe = "us_etf_38"

[storage]
state_dir = ".quant-bench"   # 本项目的因子、策略、运行记录
```

### 5.2 适配器（Rust）

适配器是一个实现了固定接口的 Rust 程序，负责「按需读取原始数据 → 实时输出标准格式」。原始数据只存一份。

**接口**（由 `qb-adapter-sdk` crate 提供 trait，适配器只需实现它）：

| 方法 | 作用 | 要求 |
|---|---|---|
| `describe()` | 声明市场、频率、时区、复权口径、可用字段 | 即时返回 |
| `instruments()` | 列出标的及每个标的的起止日期 | 必须快（秒级）；可以在首次调用时建立小索引并缓存（`massive_daily` 缓存在 `~/Library/Caches/quant-bench/adapters/`） |
| `read(request)` | 按 `symbols`、时间范围、`fields` 读取，以 Arrow 记录批次流式输出 | **必须做下推**：只读请求范围内的标的、时间和列，不允许每次全量扫描 |
| `membership(name)` | 可选：提供时点成分区间 | — |

**附加字段**：`describe().fields` 可以声明行情以外的任意字段（基本面等）。被请求时它们作为 Float64 列和行情走同一个 `read` 流，适配器用 `BarSink::push_with(symbol, ts, &bar, |field| …)` 写入，缺值写 null。每个值必须是**时点值**：`ts` 当天收盘前已经公开的数据（按申报日前向填充）。引擎在 t 日收盘用信号、t+1 开盘成交，因此不会用到未来信息。

适配器还要声明自己的**自然读取顺序**：`by_symbol`（原始数据按标的分文件，取单个标的快）或 `by_time`（按日期分文件，取单日全市场快）。引擎据此规划读取顺序和缓存。

**运行方式：独立进程，常驻，Arrow IPC 通信。**

- 引擎首次用到某个数据源时启动它的适配器进程（`<adapter> serve --path <path> --market … [--key value]…`，注册表里的额外键原样作为参数传入），进程常驻。请求是 stdin 上的一行 JSON；回复先是一行 JSON 状态，数据随后以 Arrow IPC 流写到 stdout。Arrow IPC 是列式内存格式的直接序列化，传输开销接近一次内存拷贝，远小于解压原始文件的开销。适配器的 stderr 被引擎转发到日志，进程启动失败时错误里会带上它最后几行。
- 选择独立进程而不是在引擎内加载动态库，原因有三：Rust 没有稳定的 ABI，动态库要求适配器和引擎用完全相同的编译器版本构建；适配器代码出错（panic、越界）只会让这个进程退出，引擎报错后可以重启它，不会拖垮正在服务 UI 和 Agent 的引擎；改了适配器只需重新编译它，不用重启引擎。
- `qb source scaffold <dir>` 生成 cargo 工程模板：trait 骨架（一个可运行的「一标的一 CSV」示例）、进程通信由 SDK 负责、一个本地测试命令（`cargo run --release -- test --path <原始数据>`，抽样读取并跑 4.5 的校验，打印耗时）。用户（或 Agent）只需要实现「打开原始文件、按请求过滤、填充标准列」。注册表里 `adapter` 写工程目录时，引擎运行 `target/release/<包名>`。
- 内置的 `standard` 适配器直接读取标准格式的 Parquet / CSV，不需要写代码；它同样以独立进程运行（`qb adapter-standard serve …`）。
- 引擎对每批数据做格式检查：结构性问题（缺列、类型、ID 格式、顺序、没做下推）直接拒绝本次读取；数据质量问题（价格非正、高低价不一致、负成交量、非交易日）记为警告，不阻止使用。

**缓存（不落盘，除非用户明确开启）**

- 引擎在内存里按「数据源 × 标的池 × 时间段」缓存构建好的面板，有总内存上限（默认 4 GB，`QB_PANEL_CACHE_MB` 可调），按最近最少使用淘汰；注册表里某个数据源或标的池变了，相关缓存立即作废。
- 可选的磁盘缓存默认**关闭**；用户可以为某个数据源开启并设置容量上限（例如只缓存日线、或只缓存最近一年的分钟线），以换取冷启动速度。它是缓存而不是第二份数据，可以随时清空。

**性能预期**（以 `alpha-usmart` 的真实数据实测；数值为 Python 读取耗时，Rust 适配器应更快）

| 场景 | 原始数据 | 实测 | 结论 |
|---|---|---|---|
| K 线：单标的 10 年 1 分钟线 | `bars_1m/AAPL.npz`，36 MB 压缩，200 万行 | 0.26 秒 | 按标的分文件，适合实时读取 |
| 回测：取单日全市场截面 | `daily_grouped/<日期>.npz`，约 8000 只 | 0.002 秒 | 按日期分文件，截面读取很快 |
| K 线：单标的 10 年日线 | 2754 个按日期分的文件 | 4.6 秒 | **读取顺序与文件组织不匹配**：首次打开慢，之后命中内存缓存；适配器可以在首次读取时建一个小索引改善 |
| 回测：全市场 10 年 1 分钟线 | 68 GB 压缩，约 2.6 万个文件 | 未测，估计数十秒到数分钟 | 属于批处理任务，必须依赖下推（只读需要的标的、时段和字段）；不承诺交互式速度 |

结论：实时转换在「原始文件组织方式和读取方式一致」时完全可行；不一致时首次读取会慢，由内存缓存和适配器自建索引缓解，而不是强制用户另存一份。

### 5.3 Agent 切入点

| 场景 | MCP 工具 | 配套提示词（MCP prompt / resource） |
|---|---|---|
| 了解平台有哪些数据 | `list_sources`、`list_universes`、`list_instruments(query)` | — |
| 判断一份数据能否直接用内置适配器 | `validate_source(path, adapter="standard", layout, market)` | `qb://guides/data-format`：标准格式全文 + 常见错误修复方法 |
| 原始数据需要写适配器 | `scaffold_adapter(name, path)`：生成工程，并附上原始数据的目录结构与抽样内容 | `qb://guides/write-adapter`：接口说明、下推怎么写、自然读取顺序怎么选、校验失败怎么读错误；附三个示例适配器（一标的一 CSV、按日期分片 npz、按标的分片 npz） |
| 测试适配器 | `test_adapter(path)`：抽样读取 + 抽样校验 + 读取耗时 | — |
| 注册数据源 / 标的池 | `register_source`、`register_universe` | `qb://guides/register-source`：市场、复权口径、时区怎么选 |

每个工具的返回值都要能直接指导 Agent 下一步，例如校验失败时返回「哪个标的、哪一天、哪一列、期望什么、实际是什么、原始文件在哪」。

---

## 6. 对现有设计的影响

| 位置 | 现在 | 改为 |
|---|---|---|
| `quant-bench.toml` | `[datasets.*]` 声明数据路径 | 全局注册表声明数据源与标的池；项目文件只引用 |
| `qb-data::MarketPanel` | 由 dataset 一次性加载 | 由「数据源 + 标的池 + 时间窗」向适配器按需请求，内存缓存 |
| 数据读取 | 引擎内置 CSV 目录读取 | 新增 `qb-adapter-sdk`（适配器 trait + Arrow IPC 通信）与内置 `standard` 适配器 |
| `StrategySpec` | 必填 `dataset_id` | 删除；改由运行请求提供 `universe_id`、`source_id`、窗口 |
| `FactorSpec` | 无字段需求声明 | DSL 因子自动推导 `requires`、`scope`；外部因子记录 `coverage` |
| 因子评估接口 | 必填 `dataset_id` | 改为 `universe_id` + `source_id` + 窗口 |
| `oos_access` 表 | 主键 `(dataset_id, 窗口)` | 主键 `(universe_id, source_id, 窗口)` |
| K 线接口 | `/chart/{dataset_id}/{symbol}` | `/chart/{instrument_id}?source=…&run_id=…&factor_id=…` |
| `UiContext` | `active_dataset_id` | `instrument_id`、`source_id`、`universe_id` |
| macOS 工具栏 | 数据集下拉菜单 | 标的搜索（⌘K）；标的池只在因子评估和新建回测时选择 |

### 6.1 `alpha-usmart` 迁移示例

全部原地读取，不生成新数据。

| 现有数据 | 原始格式 | 适配器 | 注册为 |
|---|---|---|---|
| `data/alpaca/daily_clean/*.csv` | 一标的一 CSV，列名多于标准 | `alpaca_csv`：选列、改名、加 `US:` 前缀；自然顺序 `by_symbol` | 数据源 `alpaca_us_etf_daily` + 标的池 `us_etf_38` |
| `data/massive_archive/daily_grouped/*.npz` | 每个交易日一个 npz（全市场截面，float32） | `massive_grouped`：自然顺序 `by_time`，首次读取时建立「标的 → 出现日期」索引 | 数据源 `massive_us_daily` + 标的池 `all` |
| `data/massive_archive/bars_1m/*.npz`、`bars_5m/` | 一标的一 npz，`t_ms` 毫秒时间戳 | `massive_npz`：自然顺序 `by_symbol`，按时间范围切片 | 数据源 `massive_us_1m`、`massive_us_5m` |
| `data/sp500_pit/sp500_historical_components.csv` | 历史成分区间 | 由 `massive_grouped` 的 `membership("sp500")` 提供 | 标的池 `sp500_pit` |
| `data/sp500_pit/sec_fundamentals_pit.npz`、`data/massive/sp500_fundamentals_pit.npz` | 时点基本面，已按 SEC `filed` / Massive `filing_date` 前向填充为 [日 × 标的] | `massive_daily` 的 `--fundamentals a.npz,b.npz`：每个数组成为一个附加字段（重名时前一个文件优先），用到时才加载 | 因子可引用 `net_inc`、`equity`、`shares`、`revenue`、`ebitda`、`sue` 等 |
| `research/*` 历史实验结果 | `report.md` + csv | `qb import-run` | 只读运行，标注为「导入」 |
