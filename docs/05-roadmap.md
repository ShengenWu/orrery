# 05. 实施路线图（Roadmap）

采用**纵向切片、先跑通闭环再扩能力**的节奏，每个里程碑都产出可验证、可日常使用的成果。

---

## M0：契约冻结与仓库骨架（当前阶段）
- [x] 建立独立仓库 `quant-bench` 并完成架构、契约、引擎、UI 设计文档。
- [ ] 评审并敲定 `qb-schema` 第一版结构体（`Dataset`、`FactorSpec`、`StrategySpec`、`BacktestRun`、`TradeMarker`、`UIContext`、`UICommand`）。
- [ ] 初始化 `engine/`（Rust workspace）与 `app/`（SwiftUI Xcode / SwiftPM 工程）骨架，配置自动导出 JSON Schema。

## M1：Rust Core Engine 最小闭环 + `alpha-usmart` 接入
- [x] `qb-data`：读取 `alpha-usmart/quant-bench.toml`，加载 38 只美股 ETF 日线（CSV）与基准 `SPY`（M2.5 改为注册表）。
- [ ] `qb-dsl` + `qb-factor`：跑通核心时序/截面算子（`ts_ret`, `ts_std`, `ts_max`, `cs_rank`, `cs_zscore` 等）与单因子 IC / 分层评估。
- [ ] `qb-backtest`：实现严格 T+1、含点差/滑点、4 档成本敏感性、逐笔交易导出的回测器，并通过未来函数审计测试。
- [ ] `qb-server` + `qb-mcp` + `qb-cli`：暴露 REST / WebSocket 与首批 MCP Tools，做到纯命令行/Agent 可完成“注册因子 → 跑回测 → 查交易”。
- [ ] `qb import-run`：支持把 `alpha-usmart/research/` 已有回测结果导入展示。

## M2：macOS Liquid Glass 壳子 + K 线买卖点复盘
- [ ] SwiftUI 三栏 Liquid Glass 框架（Sidebar + Main Canvas + Inspector + Agent Status Pill）。
- [ ] 实现 **Overview**、**Factors**、**Strategies & Runs** 视图（原生 `Table` + `Swift Charts` 净值/回撤/IC/分层图）。
- [ ] 实现 **Chart & Replay** 视图：离线打包 TradingView Lightweight Charts，打通 Swift ↔ JS Bridge，在 K 线上渲染买卖点箭头、持仓区间与因子副图，支持点击交易记录自动跳转。

## M2.5：数据层重构（数据底座 + 研究逻辑解耦）
详见 [06-data-model.md](06-data-model.md)。
- [x] 定义标准数据格式并实现 `qb source test`（逐条可操作的错误：标的、时间、列、期望值、实际值）。
- [x] 全局注册表 `registry.toml`：数据源、标的池、各市场主数据源；项目 `quant-bench.toml` 改为只引用（`default_universe`）。
- [x] `qb-adapter-sdk`：适配器 trait、进程通信（stdin 一行 JSON 请求，stdout 回 Arrow IPC 流）、内置 `standard` 适配器（以 `qb adapter-standard` 子进程运行）；`qb source scaffold` 生成适配器模板，`qb source test` / 适配器自带 `test` 抽样读取与校验。
- [x] 引擎侧：适配器进程管理（启动、常驻、协议错误或崩溃后重启一次，错误带上适配器 stderr）、读取下推、面板内存缓存（默认 4 GB 上限，`QB_PANEL_CACHE_MB` 可调，LRU）。磁盘缓存未做。
- [x] 引擎去掉 `dataset_id` 绑定：面板按「数据源 + 标的池 + 时间窗」构建，带逐日成员掩码（截面算子、因子评估、选股只用当日成员）；DSL 因子自动推导 `requires` / `scope`，缺字段直接拒绝；外部因子记录 `coverage`；运行记录绑定 `universe_id` + `source_id` + 窗口；样本外计数改主键。
- [x] 标的全局 ID（`市场:代码`），K 线接口 `/api/v1/chart/{instrument_id}?source=&universe=&run_id=&factor_id=`。
- [x] 市场执行预设（US / CN / HK / CRYPTO 的成交方式、成本与默认基准）。**尚未实现** A 股 T+1 卖出限制、涨跌停不可成交、整手约束。
- [x] MCP：数据相关工具 + `qb://guides/*` 资源（数据格式、写适配器、注册数据源）+ `register_data_source` / `write_adapter` 两个入口提示词。
- [x] macOS：新增「数据」页（数据源、校验、标的池、注册表单）；工具栏改为 ⌘K 标的搜索；因子评估与新建回测加标的池 / 数据源 / 时间窗选择；K 线可切换数据源。
- [ ] 迁移 `alpha-usmart`（全部原地读取）：
  - [x] alpaca ETF 日线（`alpaca_csv` 适配器）、massive 全市场日线（`massive_daily` 适配器：读取时做拆股复权、挂分红，提供 `sp500` 时点成分）；标的池 `us_etf_38`、`sp500_pit`。
  - [x] `qb import-run`（REST `POST /api/v1/runs/import`、MCP `import_run` 工具 + `import_research` 提示词）：逐日目标仓位表由引擎在已注册数据源上回放（与因子回测共用同一段模拟），只有净值或日收益的导入后重算指标；导入的运行标明来源，样本外查看次数记为未知。用 `daily_momentum_v2_on_etf` 核对：逐日收益与研究的相关系数 0.9994。只有汇总表的研究目录不导入。
  - [ ] massive 1/5 分钟线（引擎面板目前只支持日线）、SP500 时点基本面字段（`fields` 接口）。
  - [ ] 现金计息：alpha-usmart 的研究对空仓现金按 DTB3 计息，引擎目前不计，导入回放的年化因此偏低（DMV2 约 0.3 个百分点/年）。

## M3：Agent 双向控制与交互式因子实验室
- [ ] 打通 `ui_focus` 与 `ui_get_context`：Agent 可直接控制 macOS 窗口切标的、缩放到亏损区间、打 K 线批注；人类在 K 线框选区间或点选交易后，Agent 可直接读取上下文并衍生新回测。
- [ ] UI 端「交互式因子组合」：勾选多个因子、调权重与交易成本参数，实时调用 Rust 引擎出新结果并刷新 K 线买卖点。
- [ ] **Lineage** 谱系树视图与 **Snooping Guard**（样本外查看计数告警）。
- [ ] 扩展至大数据集（全市场日线 Parquet，验证 `< 400 ms` 回测延迟）并提供极薄 Python SDK（`quant-bench-py`）用于一键注册 LightGBM / GP 外部因子。

## M4：开源打磨与生态扩展
- [ ] 提供开箱即用的示例 Workspace（含公开样本数据与演示策略），让外部用户 `clone` 后 1 分钟跑起来。
- [ ] 补全英文 README、Schema 文档与自定义引擎适配器示例。
- [ ] 按需要开放仓库为 Public。

---

## 仓库目录规划（演进目标）

```text
quant-bench/
├── README.md
├── docs/                       # 设计与协议文档
├── spec/                       # 由 qb-schema 自动生成的 JSON Schema 与 MCP 定义
├── engine/                     # Rust Core Engine workspace
├── app/                        # macOS 26 SwiftUI 原生应用（Liquid Glass + TV K线）
├── sdk/
│   └── python/                 # 极薄 Python 契约客户端（注册外部 ML 因子与结果）
└── examples/
    └── demo-workspace/         # 开源演示用工作区配置
```
