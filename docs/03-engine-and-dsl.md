# 03. Rust Core Engine 与因子 DSL 设计

本文说明 `quant-bench-engine`（Rust）的内部模块划分、因子表达式 DSL、外部信号接入方式以及强制纪律回测器。

---

## 1. Crate 工作区划分

```text
engine/
├── Cargo.toml                  # Rust workspace
└── crates/
    ├── qb-adapter-sdk/         # 数据适配器 Trait、stdin JSON + stdout Arrow IPC 进程协议与流式校验器
    ├── qb-adapter-standard/    # 内置标准格式（Parquet / CSV，long / per_symbol）适配器
    ├── qb-schema/              # 所有契约结构体 + JSON Schema 导出（无重依赖）
    ├── qb-data/                # 全局数据源注册表、适配器进程监管、读取缓存与对齐面板 [T x N]
    ├── qb-dsl/                 # 因子表达式词法/语法解析 + 向量化求值引擎
    ├── qb-factor/              # 单因子检验（IC / RankIC / ICIR / 分层回测 / 相关性矩阵）
    ├── qb-backtest/            # 组合构建 + 真实漂移 T+1 回测器 + 成本敏感性 + 绩效归因
    ├── qb-store/               # SQLite 元数据谱系库 + 净值/交易产物存储
    ├── qb-server/              # axum HTTP/WS 服务 + Shared Viewport 状态机 + 外部结果导入器
    ├── qb-mcp/                 # MCP Server（stdio / Streamable HTTP）及内置操作指南/提示词
    └── qb-cli/                 # `qb` 命令行客户端与 daemon 入口
```

将 `qb-schema` 单独拆成独立 crate，确保：
- 任意第三方引擎（哪怕用 Python/Go/C++ 重写）都可以直接依据 `qb-schema` 导出的 JSON Schema 对接 `quant-bench` 的 macOS 壳子与 Agent 协议。

---

## 2. 因子 DSL（表达式求值引擎）

为了兼顾**Agent 生成因子的简洁性**与**Rust 执行的毫秒级速度**，DSL 采用接近 Alpha101 / Qlib 的纯函数式风格，底层直接在连续内存二维面板 `[T x N]`（日期 × 标的）上并行求值（`rayon`）。

### 2.1 内置字段
`open`, `high`, `low`, `close`, `volume`, `vwap`, `ret`（日收益率）, `adv20`（20日均成交额）。

### 2.2 第一期核心算子

| 类别 | 算子 | 语义 |
|---|---|---|
| **时序算子 (`ts_*`)** | `ts_delay(x, n)` | 向后平移 `n` 根 bar（禁止负偏移，语法层杜绝未来函数） |
| | `ts_delta(x, n)` / `ts_ret(x, n)` | `x_t - x_{t-n}` 与 `x_t / x_{t-n} - 1` |
| | `ts_mean(x, n)` / `ts_ema(x, n)` | 滚动均值 / 指数移动平均 |
| | `ts_std(x, n)` / `ts_sum(x, n)` | 滚动标准差 / 滚动求和 |
| | `ts_min(x, n)` / `ts_max(x, n)` | 滚动最小 / 最大（可直接表达唐奇安通道） |
| | `ts_rank(x, n)` | 当前值在最近 `n` 根 bar 中的分位排名 `[0, 1]` |
| | `ts_corr(x, y, n)` | 滚动相关系数 |
| **截面算子 (`cs_*`)** | `cs_rank(x)` | 当日仅在池成分股（`is_member`）截面分位排名 `[0, 1]` |
| | `cs_zscore(x)` | 当日在池成分股**先做 MAD / 3σ 去极值（Winsorize），再计算均值与标准差**做标准化（防止单只极端异常值撑爆标准差） |
| | `cs_demean(x)` | 当日在池成分股截面去均值 |
| **数学与逻辑** | `+ - * /`, `abs`, `log`, `sign`, `clip(x, lo, hi)`, `where(cond, a, b)` | 逐元素运算 |

### 2.3 未来函数编译期阻断
- `ts_delay(x, n)` 若 `n < 0` 在 AST 解析阶段直接报错拒绝。
- 表达式不允许访问任何“全样本统计量”（如全局均值/标准差），只能用滚动或当日截面算子。

### 2.4 局部绑定与分类字段

在公式开头可以依次写多个 `let 名称 = 表达式;`，最后接主体表达式。后面的绑定和主体可以引用已定义的名称。自引用、前向引用、重复定义和子表达式内嵌的 `let` 均会报错。绑定名在解析时避开 `let`、内置函数及内置面板字段，在求值时还会检查当前数据源的数值和分类字段。解析器展开绑定引用，所有绑定右侧和主体的展开节点数合计最多为 10,000。因子依赖从展开后的主体提取。

数据源声明的字典编码分类字段可以通过字段名或 `let` 别名引用。分类值只能作为分组算子的第二个参数，或 `cs_neutralize` 的自变量。公式结果、数学运算、比较、滑窗和 `where` 都要求数值。

### 2.5 分组截面算子

| 算子 | 组内计算 |
|---|---|
| `group_demean(x, group)` | 输出 `x` 减去组内均值 |
| `group_zscore(x, group)` | 至少四个有效样本时用中位数 ± 3 × `1.4826 × MAD` 缩尾（尺度大于 `1e-12` 时），再减去均值、除以样本标准差，并限制到 `[-3, 3]`。标准差不超过 `1e-12` 时输出 `NaN` |
| `group_rank(x, group)` | 按数值升序排序，同值按面板内的标的索引排序，输出 `(从 0 起的名次 + 0.5) / 有效样本数` |

每个算子恰好接收一个数值参数 `x` 和一个分类字段 `group`。每天仅使用池内成分股、有限的 `x` 和非缺失的组别。无效样本及有效样本数少于两个的组输出 `NaN`，分类字典为空时整列输出 `NaN`。这些算子将因子标记为截面因子。

```text
let g = sector;
group_demean(ret, g)
```

### 2.6 截面中性化

`cs_neutralize(y, x1, x2, ...)` 每天对数值因变量 `y` 做一次带截距的最小二乘回归，并返回残差。至少提供一个自变量，可用数值序列、标量或分类字段。求值前检查每个分类参数的完整字典长度之和加数值参数个数，合计上限为 256。

回归样本限于当日池内成分股，要求 `y` 与所有数值自变量为有限值、所有分类自变量均有取值。数值自变量在有效样本中中心化、标准化，标准差不超过 `1e-12` 时按零列处理。每个分类自变量只为当日有效样本中出现的水平建立指示列，最小编码作为参照水平。带列主元的 Householder QR 分解处理共线性。无效样本输出 `NaN`。有效样本少于两个，或样本数不大于设计矩阵数值秩时，当日整行输出 `NaN`。

```text
let size = log(market_cap);
cs_neutralize(ret, sector, size)
```

### 2.7 滞后索引与时长窗口

`x[k]` 读取 `k` 根 bar 前的数值。`k` 可以是非负整数字面量或时长字面量。`x[0]` 等价于 `x`，`x[1]` 等价于 `ts_delay(x, 1)`。索引优先于一元负号，`-close[1]` 等价于 `-(close[1])`。可在函数结果上使用索引（如 `ts_max(high, 20)[1]`），也可连续使用（如 `close[1][2]`）。

整数窗口以 bar 为单位。时序函数的窗口参数和滞后索引也可写成带引号的正整数时长，如 `ts_mean(close, "20d")`、`ts_max(high, "4w")`、`close["5d"]`。v1 支持天（`d`）和周（`w`），小时窗口请写成整数 bar 数。日线面板每个交易日为 1 根 bar，4 小时面板每个交易日为 2 根（`CRYPTO` 为 6 根）。在日线和 4 小时面板上，股票市场每周按 5 个交易日换算，`CRYPTO` 每周按 7 天换算。周线面板每周为 1 根 bar，日级时长在周线面板上会报错。

### 2.8 参照标的

`ref("US:SPY", expr)` 在当前数据源和面板周期上计算数值表达式 `expr`，每根 bar 取参照标的对应的值并广播到所有标的。首参是非空字符串字面量，服务端公式请使用当前数据源的全局标的 ID。例如 `close / ref("US:SPY", ts_mean(close, "20d"))` 将股价除以 SPY 的 20 日均价。

因子评估、相关性、回测信号、组合过滤和图表副图会将引用合并进面板的 `extra_symbols`。池外参照标的保留为非成员，选股只使用池内标的。面板缺少参照标的时求值报错。`expr` 内禁止使用 `cs_*` 或 `group_*` 截面算子，`ref` 可参与外层截面运算。多周期 `tf(...)` 和盘中聚合 `intraday(...)` 已支持，语义分别见 [多周期对齐](02-contract-and-agent-protocol.md#dsl-多周期对齐-tftarget-expr)和[盘中聚合](02-contract-and-agent-protocol.md#dsl-盘中聚合-intradayfine-expr-reducer)。

---

## 3. 外部物化因子接入（Python / ML 兼容）

对于无法用简单 DSL 表达的模型因子（例如 LightGBM 截面打分、遗传规划树、另类特征信号），只需输出标准 **Parquet 或 CSV** 文件：

| 默认列名（可映射） | 类型 | 说明 |
|---|---|---|
| `date` (`date_col`) | `Date32` / `YYYY-MM-DD` | 信号生成日期 `t`（收盘后已知） |
| `symbol` (`symbol_col`) | `Utf8` | 标的代码（全局 ID 如 `US:AAPL`，或当前市场裸代码 `AAPL`） |
| `value` (`value_col`) | `Float64` | 因子值（允许 `NaN` / `null` 表示当日无信号） |

通过 MCP 工具 `register_factor` 注册时自动扫描并记录 `coverage`（标的数与起止日期），引擎即可直接将其与 DSL 因子混编组合、评估相关性与 IC、跑回测并在 K 线副图展示。

---

## 4. 真实账务与纪律回测器（`qb-backtest`）

回测引擎将真实组合账务与研究纪律内置为默认行为（深层扩展规范见 [08-quant-depth-and-extensibility.md](08-quant-depth-and-extensibility.md)）：

1. **严格 T+1 成交与停牌锁仓**：
   - `t` 日收盘产生的信号与目标权重，默认最早在 `t+1` 日开盘（`next_open`）成交（可选 `next_close`）。当日停牌（无有效成交价）的标的保持原持仓冻结，禁止无成交隔空平仓。
2. **真实持仓市值漂移（Buy-and-Hold Weight Drift）**：
   - 在非调仓日，各持仓权重按当日真实收益率自然漂移 $w_{t+1,i} = w_{t,i}(1+r_{t,i}) / (1 + r_{p,t})$，严禁在非调仓日做隐式零成本的固定权重重置。
   - 按市场交易日历动态选择年化基数（股票市场 `252`，数字货币 `365`）。
3. **完整成本模型**：
   - 换手成本 = `|w_new - w_old| * (commission_bps + slippage_bps + spread_bps) / 10000`。
   - 每次回测**自动附带 4 档成本敏感性**（默认 0 / 5 / 10 / 20 bps），直接在看板上展示策略对交易摩擦的脆弱度。
4. **按需延迟格式化的逐笔成交记录（为 K 线买卖点服务）**：
   - 仅对实际发生仓位变动的交易延迟生成 `reason` 字符串（包含触发当日排名与各因子贡献分值），避免在全市场未成交候选股上浪费字符串分配，让 K 线图上的每一个箭头点开都能看到“当时为什么买/卖”。
5. **单次运行性能目标**：
   - 38 只 ETF × 10 年日线：`< 5 ms`
   - 500 只 SP500 × 10 年日线：`< 50 ms`
   - 5000 只全市场 × 10 年日线：`< 400 ms`（依赖 DSL 标量广播、公共子表达式消除与 $O(T \cdot N)$ 顺序滑窗）

---

## 5. 历史研究导入器（Legacy Importer）

为了零迁移成本接入现有研究仓库（如 `alpha-usmart/research/` 下的 25+ 个实验目录），`qb-store` 提供 `qb import-run` 命令：
- 允许把已有的 `equity.csv` + `trades.csv` + `report.md` 封装为一个只读的 `BacktestRun`（`source = "imported"`），立刻进入策略对比表和 K 线复盘视图，无需重写历史脚本。
