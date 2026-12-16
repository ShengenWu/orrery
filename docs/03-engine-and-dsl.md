# 03. Rust Core Engine 与因子 DSL 设计

本文说明 `quant-bench-engine`（Rust）的内部模块划分、因子表达式 DSL、外部信号接入方式以及强制纪律回测器。

---

## 1. Crate 工作区划分

```text
engine/
├── Cargo.toml                  # Rust workspace
└── crates/
    ├── qb-schema/              # 所有契约结构体 + JSON Schema 导出（无重依赖）
    ├── qb-data/                # Parquet/CSV 面板加载、对齐、缓存、复权与公司行为
    ├── qb-dsl/                 # 因子表达式词法/语法解析 + 向量化求值引擎
    ├── qb-factor/              # 单因子检验（IC / RankIC / ICIR / 分层回测 / 相关性）
    ├── qb-backtest/            # 组合构建 + 强制 T+1 回测器 + 成本敏感性 + 绩效归因
    ├── qb-store/               # SQLite 谱系库 + Parquet 产物读写 + 历史研究导入器
    ├── qb-server/              # axum HTTP/WS 服务 + Shared Viewport 状态机
    ├── qb-mcp/                 # MCP Server（stdio / Streamable HTTP）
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
| **时序算子 (`ts_*`)** | `ts_delay(x, n)` | 向后平移 `n` 个交易日（禁止负偏移，语法层杜绝未来函数） |
| | `ts_delta(x, n)` / `ts_ret(x, n)` | `x_t - x_{t-n}` 与 `x_t / x_{t-n} - 1` |
| | `ts_mean(x, n)` / `ts_ema(x, n)` | 滚动均值 / 指数移动平均 |
| | `ts_std(x, n)` / `ts_sum(x, n)` | 滚动标准差 / 滚动求和 |
| | `ts_min(x, n)` / `ts_max(x, n)` | 滚动最小 / 最大（可直接表达唐奇安通道） |
| | `ts_rank(x, n)` | 当前值在过去 `n` 日内的分位排名 `[0, 1]` |
| | `ts_corr(x, y, n)` | 滚动相关系数 |
| **截面算子 (`cs_*`)** | `cs_rank(x)` | 当日全标的池截面分位排名 `[0, 1]` |
| | `cs_zscore(x)` | 当日截面去极值（MAD/3σ）+ 标准化 |
| | `cs_demean(x)` | 当日截面去均值 |
| **数学与逻辑** | `+ - * /`, `abs`, `log`, `sign`, `clip(x, lo, hi)`, `where(cond, a, b)` | 逐元素运算 |

### 2.3 未来函数编译期阻断
- `ts_delay(x, n)` 若 `n < 0` 在 AST 解析阶段直接报错拒绝。
- 表达式不允许访问任何“全样本统计量”（如全局均值/标准差），只能用滚动或当日截面算子。

---

## 3. 外部物化因子接入（Python / ML 兼容）

对于无法用简单 DSL 表达的模型因子（例如 LightGBM 截面打分、遗传规划树、基本面 PIT 财务指标、财报事件信号），只需输出标准 Parquet 文件：

| 列名 | 类型 | 说明 |
|---|---|---|
| `date` | `Date32` | 信号生成日期 `t`（收盘后已知） |
| `symbol` | `Utf8` | 标的代码（与 Dataset 一致） |
| `value` | `Float64` | 因子值（允许 `NaN` 表示当日无信号） |

然后通过 `qb factor register --name lgbm_v10 --parquet path/to/file.parquet` 或 MCP 工具 `register_factor` 注册，引擎即可直接将其与 DSL 因子混编组合、评估 IC、跑回测并在 K 线副图展示。

---

## 4. 强制纪律回测器（`qb-backtest`）

回测引擎将研究纪律内置为默认行为：

1. **严格 T+1 成交**：
   - `t` 日收盘产生的信号与目标权重，默认最早在 `t+1` 日开盘（`next_open`）成交（可选 `next_close`，严禁 `same_close` 作为合规回测）。
2. **完整成本模型**：
   - 换手成本 = `|w_new - w_old| * (commission_bps + slippage_bps + spread_bps) / 10000`。
   - 每次回测**自动附带 4 档成本敏感性**（例如 0 / 5 / 10 / 20 bps），直接在看板上展示策略对交易摩擦的脆弱度。
3. **逐笔成交与原因记录（为 K 线买卖点服务）**：
   - 每次调仓生成 `trades.parquet`，记录 `date, symbol, side, fill_price, qty_or_weight_delta, realized_pnl, holding_days, trigger_reason`（包含触发当日各因子的贡献分值），让 K 线图上的每一个箭头点开都能看到“当时为什么买/卖”。
4. **单次运行性能目标**：
   - 25 只 ETF × 10 年日线：`< 5 ms`
   - 500 只 SP500 × 10 年日线：`< 50 ms`
   - 5000 只全市场 × 10 年日线：`< 400 ms`

---

## 5. 历史研究导入器（Legacy Importer）

为了零迁移成本接入现有研究仓库（如 `alpha-usmart/research/` 下的 25+ 个实验目录），`qb-store` 提供 `qb import-run` 命令：
- 允许把已有的 `equity.csv` + `trades.csv` + `report.md` 封装为一个只读的 `BacktestRun`（`source = "imported"`），立刻进入策略对比表和 K 线复盘视图，无需重写历史脚本。
