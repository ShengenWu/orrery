# 05. 实施路线图（Roadmap）

采用**纵向切片、先打磨高频交互闭环再向底层纵深演进**的节奏，每个里程碑都保持可编译、可日常使用。

---

## M0–M2：核心骨架、最小引擎闭环与初代 macOS 看板（已完成）
- [x] 建立独立仓库 `quant-bench`，完成核心契约 `qb-schema` 与 JSON Schema 自动导出（`spec/*.schema.json`）。
- [x] `qb-dsl` + `qb-factor`：实现第一批时序/截面算子、自动推导 `requires` 与 `scope`、单因子 IC / RankIC / 分层评估与多因子相关性矩阵。
- [x] `qb-backtest` + `qb-store`：跑通 T+1 信号滞后回测、4 档成本敏感性、逐笔交易记录与 SQLite 存储。
- [x] `qb-server` + `qb-mcp` + `qb-cli`：暴露 REST / WebSocket 事件流、`x-qb-agent-tool` 活动感知与 MCP stdio 工具集。
- [x] macOS 26 原生应用：悬浮纯图标 Liquid Glass 胶囊栏、`因子 / 策略 / K 线` 常驻零闪烁切换、`AgentGlow` 全屏流光与离线 TradingView Lightweight Charts 桥接（含区间框选）。

## M2.5：数据底座重构与研究逻辑解耦（已完成主体）
详见 [06-data-model.md](06-data-model.md)。
- [x] 全局注册表 `registry.toml`（数据源、标的池、市场默认数据源）与原地零拷贝读取。
- [x] `qb-adapter-sdk`（独立常驻子进程，`stdin` JSON + `stdout` Arrow IPC）与内置 `standard` 适配器、`qb source scaffold` / `qb source test`。
- [x] 引擎面板按「数据源 × 标的池 × 时间窗」动态构建（带逐日 `member` 掩码、4 GB 内存 LRU 缓存与磁盘读取缓存 `ReadCache`）。
- [x] `qb import-run`（REST + CLI + MCP）：支持外部研究逐日目标仓位回放与净值序列导入。

---

## M3：前端体验打磨、零小字自解释设计与 Agent 原生临场感（已完成）
详见 [04-macos-ui-design.md](04-macos-ui-design.md) 与 [07-agent-ux-and-interactive-bench.md](07-agent-ux-and-interactive-bench.md)。按由简入繁分步推进：

### M3.1 零摩擦高频视觉与交互快赢（已完成）
- [x] **图形语义与配色**：左侧纯图标胶囊替换定制**双蜡烛图 K 线矢量 Glyph**；支持**绿涨红跌 / 红涨绿跌**全局切换（SwiftUI 与 K 线实时联动）。
- [x] **K 线自解释与步进复盘**：修复 `chart.html` 买卖点点击日期匹配（`label(param.time)`）；主图补齐彩色可点击开关的 `SMA 20 / 60` 实时读数，副图补齐因子名与光标读数；支持交易表 `‹ / ›` 与键盘 `← / →` 逐笔步进复盘。
- [x] **零小字多选对比 Affordance**：因子与策略列表行增加**悬停选择圆环**一键并入对比；对比视图顶部增加可增删的**彩色实体胶囊组**。
- [x] **策略页去教条化与配方补全**：Swift 端完整解码 `spec` 与 `execution`，页头展示策略配方；移除「样本外查看次数」大磁贴，替换为**「年化换手」**与**「样本内年化」**对照；左侧运行列表增加上下文副标题区分同策略多次实验。

### M3.2 Agent 灵动光环（Agent Ring）与共享视野（Shared Gaze）（已完成）
- [x] 左下角新增独立悬浮 **Agent Ring**：自动检测本机 `Claude Code`、`Codex`、`ZCode`、`Antigravity`、`Cursor` 是否已配置 `quant-bench` MCP（至少一个已添加即点亮，Agent 调用工具时与 `AgentGlow` 同频旋转）。
- [x] 点击光环弹出原生 Popover：支持五大 Coding Agent 一键无损写入/复制 MCP 配置，展示实时共享视野摘要与**可点击跳转的 Agent 动作轨迹**。
- [x] K 线框选区间完成时触发选区光点与左下角 Agent Ring 的**同色呼吸共鸣**（零 Prompt 拼接）。

### M3.3 数据主视图提级、公式补全、标的归因桥接、实验谱系与实时调参沙盒（已完成）
- [x] 左上角悬浮胶囊新增第 4 主视图**「数据」（`⌘4`，定制三层悬浮数据盘片矢量图标 `DatabaseGlyph`）**，补齐分钟线频率注册选项、UI 端新建标的池与固定标的池成分直达 K 线能力。
- [x] 新建因子弹窗升级：支持 `DSL 公式 / 外部文件` 切换（原生支持 Parquet / CSV）、多行公式框与可用字段/核心算子一键点入。
- [x] 策略详情页底部新增**「交易标的明细」**直达面板（展示各标的交易笔数、胜率、累计盈亏，单击直达该股 K 线买卖点），支持 `Verdict` 结论原地打标与父子实验演化谱系一键跳转/对比。
- [x] 策略页**「实时调参沙盒（Live Sandbox）」**：拖动因子权重、增减因子、切换选股/加权/调仓周期与滑点滑块，通过引擎无落盘 `POST /api/v1/runs/preview` 接口实时叠绘基线虚线与预览净值变形，支持一键固化为子实验。

---

## M3.5：引擎账务校准与契约严格对齐（已完成）
详见 [08-quant-depth-and-extensibility.md](08-quant-depth-and-extensibility.md) §1。
- [x] 修复 `qb-backtest` 非调仓日持仓市值自然漂移（消除隐式免费每日再平衡）、停牌日锁仓、上限截断迭代重归一化、`allow_leverage` 校验、加减仓移动均价盈亏统计与 `trigger_reasons` 按需延迟格式化。
- [x] 支持按市场交易日历动态年化（`CRYPTO` 365、`CN` 242、`HK` 246、`US` 252）与可选现金无风险利率 $R_f$（`cash_rate_annual` 未投现金计息及超额 Sharpe / Sortino 扣减）。
- [x] 修复 `cs_zscore` 先 MAD 去极值后标准化；补齐 `FactorSource::Artifact` 原生 Parquet 读取；`ChartBundle` 下发数据源 `timezone` 修正非美市场日内 K 线时间轴。
- [x] 允许单区间自由回测（`out_of_sample` 可选）；MCP `tools/list` 直接内联 `qb-schema` 导出的强类型 JSON Schema，复用连接池并补齐 `get_run` / `compare_runs` / `get_chart_bundle` 工具。

---

## M4：全市场性能扩展与因子纵深（已完成）
详见 [08-quant-depth-and-extensibility.md](08-quant-depth-and-extensibility.md) §2、§3.1。
- [x] 全市场 `< 400ms` 性能优化：DSL 标量广播 + AST 公共子表达式消除（CSE）+ $O(T \cdot N)$ 行主序流式滑窗；回测 `trigger_reasons` 延迟格式化；因子矩阵 LRU 缓存。
- [x] 存储扩展：`StandardAdapter` Parquet RowGroup 谓词下推与轻量索引；`qb-store` 净值与成交迁移为 Parquet 列式落盘。
- [x] 因子纵深：支持分类字段（Parquet 适配、面板字典编码与 v2 缓存）、`let` 绑定、`group_demean / group_zscore / group_rank` 与 `cs_neutralize` 行业市值中性化。
- [x] **Python 桥（`quant-bench`）**：`POST /api/v1/panel` Arrow IPC 流式读取引擎面板（同一数据源、标的池、时间窗与 PIT 规则）；分析结果一键保存为 `Factor` / `Run`。
- [x] **分阶段 StrategySpec（一）**：`filters` 筛选链（双重排序）与 `TopNBuffer { entry_n, keep_n }` 换手缓冲。
- 原 M4「日内分钟线聚合因子与冲击成本」、「分红与总回报口径」并入 M5；原 M5「分阶段 StrategySpec（二）」（M5.3a，`overlay` 与 `exit`）**暂停**，并入 M6.5。

---

## v1 上线范围：M5–M9

目标：覆盖 4 小时、日、周频率的 99% 策略，所有策略进入同一套账务、证据与研究纪律。设计见 [13-strategy-spec-v2-blueprint.md](13-strategy-spec-v2-blueprint.md)，PR 切分见其 §9。

## M5：时间轴与执行账务
详见 [13](13-strategy-spec-v2-blueprint.md) §3、§5。
- [x] **M5.1 面板时间轴**：`bars` 时间戳、`timeframe`、`bars_per_year`；日线结果逐位不变。
- [x] **M5.2 重采样**：1m / 5m / 1h 按交易时段锚定生成 4h 与周线面板。
- [x] **M5.3a DSL**：时长字面量、`x[k]`、跨标的 `ref(...)`。
- [x] **M5.3b-tf DSL**：多周期 `tf(...)`。
- [x] **M5.3b-intraday DSL**：盘中聚合 `intraday(...)`。
- [x] **M5.4 调仓触发**：`every_n_bars`、`calendar`、`drift_trigger`、`min_trade_weight`。
- [x] **M5.5 账户 v2**：股数记账、空头、保证金与强平。
- [x] **M5.6 订单**：止损单、限价单、`vwap_next`、同一 bar 内成交顺序。
- [x] **M5.7a 成本**：最低佣金、冲击成本、成交额占比上限。
- [x] **M5.7b 融资与分红**：资金费率、融券费、分红与总回报口径（[12](12-quantdinger-hands-on-comparison.md) §4）。
- [x] **M5.8 市场约束**：涨跌停、A 股 T+1、整手、最小成交额、可卖空。
- [x] **M5.9a App**：4h K 线解析与时间显示（`chart.html` RFC3339 对齐、`QB.parseBarTime`、按数据源时区显示与 `timeframe` 标签）。
- [x] **M5.9b App**：账户新字段与交易原因展示、开空/平空标识、K 线页时间周期切换（待 M5.5–M5.8 与 M6.6）；盘中聚合因子副图：按目标周期同步出蜡烛与副图。

## M6：StrategySpec v2
详见 [13](13-strategy-spec-v2-blueprint.md) §4。
- [x] **M6.1** v2 schema 与旧 Spec 自动升级；现有运行重放结果一致。
- [x] **M6.2** `select.rank` 多空双边与分组选股；`budget`（总敞口、净敞口、目标波动率、单票与分组上限、换手上限）。
- [x] **M6.3** `sizing`：等权、得分比例、波动率倒数、风险平价、固定配比、单票目标波动率、ATR 定仓。
- [x] **M6.4** `select.rule` 逐标的状态机（入场、持有、离场、反手）。
- [x] **M6.5** `scale` 加减仓、`exit` 离场、`overlay` 敞口调节与状态变量（吸收原 M5.3a）。
- [x] **M6.6** 交易原因写入成交记录与码表文档（K 线中文映射与复盘展示留 M5.9b）。

## M7：策略子进程与 Python SDK
详见 [13](13-strategy-spec-v2-blueprint.md) §6（原 M7 中的子进程协议提前至 v1）。
- [x] **M7.1** 逐决策 bar 回调协议与 Rust 宿主：握手、Arrow IPC、超时、代码哈希。
  - [x] **M7.1c** 策略子进程接入 M9.1c 撤销控制句柄，回测中撤销授信会终止对应进程组。
- [x] **M7.2** Python `Strategy` 基类、`qb strategy scaffold` 与三个模板（配对交易、滚动训练、均值方差优化），含原生字段（如 vwap）逐格缺失掩码。
  - [x] Python 桥通过 HTTP 接口与 `bars()` 分块流式读取原始 `1m / 5m / 1h` bar：复用 M5.3b-intraday 引擎侧绕开磁盘缓存的分块读取器，以长表 Arrow 批次返回，不物化 `MarketPanel`。
  - [x] 分类型 `Dataset` 使用用户提供的分类标签字段，直接并入面板并以 `CategoricalColumn` 字典编码，供 `group_*`、`cs_neutralize` 与 `filters` 使用；不纳入 `FactorSpec` / `FactorCache`，`PanelKey` 纳入 Dataset 字段。
- [x] **M7.3** Python 数据适配器 SDK（原 M5.1b）。
  - [x] 支持事件型数据源与双时间戳 PIT 对齐：以 `event_time` 和 `available_at` 表示事件及可见时间，按 `available_at <= bar_ends[t]` 判定可见；同一 `(bar, symbol)` 按字段声明聚合（默认 `last`），自动生成 `<field>_count`；修订保留旧行并按 `available_at` as-of，缺少 `available_at` 时拒绝，除非显式声明 `delay`；默认稀疏并支持 `ffill_max_age`。

## M8：研究纪律与自主研究
详见 [09-agent-native-research-coverage.md](09-agent-native-research-coverage.md) §6。
- [x] `Sweep` 对象：参数扫描与滚动前推，结果整体呈现。
- [x] 多重检验校正：按假设族统计试验次数与参数个数（含 [13](13-strategy-spec-v2-blueprint.md) §7 的计数规则），自动给出 Deflated Sharpe。
  - [x] 因子评估（`evaluate`）作为试验对象落库，记录 `hypothesis_id`、表达式哈希与参数个数；课题试验次数为 `Run` 数与该课题下因子评估数之和，未关联课题的评估不计入，同时保留工作区全局累计数，防止拆分课题稀释。
- [x] `Hypothesis`、`Finding` 对象与研究日志：每个 `Run` 挂在假设下，失败尝试同样保留；样本外额度由人批准。
  - [x] `Factor.parent_factor_id` 派生链显式写入，不自动推断；`Run.hypothesis_id` 可选，agent 模式强制填写；不建 `Hypothesis` ↔ `Factor` 显式多对多表，由课题下的 `Run` 与因子评估反推。
- [x] **冻结证据**：每个正式回测记录引擎版本、策略与参数哈希、逐标数据哈希和 Artifact 文件哈希，可按证据重放（[12](12-quantdinger-hands-on-comparison.md) §5.1）。
  - [x] 冻结脱敏后的源条目、展开后的标的池与 PIT 成员区间，支持按原配置重建，并报告数据漂移。
- [x] **执行假设显式披露**：运行结果列出 `execution_assumptions` 与已知局限（[13](13-strategy-spec-v2-blueprint.md) §5.6）。
- [x] **结论稳定性检验**：同一规则在不同信号时点、价格口径、成本假设下重跑并比较持仓重合度与绩效区间；以 QuantDinger 对照为首个案例（[12](12-quantdinger-hands-on-comparison.md) §4、[11](11-agent-native-criteria-and-research-gaps.md) §3.6）。

## M9：v0.1.0 开源打磨与上线（已完成）
- [x] macOS Release App 内嵌 arm64 引擎，自动拉起并托管引擎子进程，支持打开工作区并在重启后切换。
- [x] 支持 macOS App 内多工作区（Workspace）热切换。
- [x] 为原生 App 补充 Swift `testTarget`，将仓外 App 逻辑回归纳入 `swift test`。
- [x] 在 M9.1b 前补齐全局数据源的跨工作区冲突处理：在其他工作区或工作区外注册的全局数据源与当前工作区的 Dataset 字段冲突时，启动仅停用冲突源，其余功能正常启动，App 显示冲突字段与解决办法。
- [x] 提供含公开样本数据与演示策略的 `examples/demo-workspace`，做到 `clone` 后 1 分钟开箱体验。
  - [x] 支持工作区可选的本地 `registry.toml` 覆盖全局注册表，保障 `demo-workspace` clone 即跑。
    - [x] 工作区信任模型与本地自定义适配器人工授信。工作区 `strategies/` 子进程执行与 M7.1b 衔接。
- [x] 补全中英文文档与自定义适配器 / 自定义策略子进程示例。

---

## v0.1.1：流畅度、缓存与 MCP 体验补丁（已完成）
- [x] 页面边框拖拽卡顿。隐藏时固定 ChartReplayView 的 WKWebView frame，JS setVisible(false) 停 autoSize，实时缩放冻结 AgentGlow，按宽度阈值切换布局，用 xctrace 验收 hitch < 5 ms/s、无单帧 > 33 ms。
- [x] PanelCache single-flight 防并发重复建面板。新增 POST /api/v1/panel/warm 复用 FactorEvalRequest，零 Schema 改动，在工作区连接与切换范围后防抖 500 ms 静默只读预热共享行情面板。
- [x] 引擎 factor_evals 轻量预键 light_key，目标是重启 App 后全市场命中由约 6.4 s 降至毫秒级，不写新行不增 trial。
- [x] MCP 紧凑摘要。evaluate_factor 等默认 include_series: false 避免撑爆上下文，补同源 get_guide(topic)、qb://guides/write-strategy、list_datasets，转义 qb hypothesis list 表格中的制表符与换行。新增 `qb mcp --follow-app`，随 App 切换工作区。
- [x] 引擎报错结构化 error_code 与全链路简繁英三语翻译。
- [x] UI 与工程微修。Agent 卡片磨砂底板加深、日线和周线成交日期用 UTC，盘中成交时间用数据源时区。因子页加载指示器占位防折行抖动、中英 README Gatekeeper 支持页链接统一、排查 Rust rust-objcopy @rpath/libLLVM.dylib 告警、后续版本递增 CFBundleVersion。

## v0.1.4：原生布局、提速与回测草稿（已完成）
- [x] App 改用系统原生双栏布局，去除分割线。四个入口和当前页列表统一放入侧栏，列表分组可折叠。
- [x] 因子页「我的」与「经典库」共用同一套详情布局，经典因子可直接试跑。
- [x] 基于当前运行新建回测时，继承父运行的因子、持仓数与加权方式。
- [x] 查看因子不计入试验次数，只有关联课题的因子评估计入。
- [x] 证券分段目录并行构建，证据有效期只解析一次。测试使用独立的读取缓存目录。
- [x] 新增全市场回测基准 `cargo bench -p qb-backtest --bench full_market`。

## v0.2：研究图谱、高并发多 Agent/GP 引擎与量化纵深
- [ ] Git 式全局研究谱系图 DAG。基于 Hypothesis、Factor.parent_factor_id、Run.parent_run_id 可视化因子派生与策略演化树，含参数/公式 Diff、Verdict 红绿标与失败分支，任意两节点一键进多曲线对比。
- [ ] 高并发多 Agent / Subagent / GP 批量研究引擎。evaluate_factors_batch 单 Panel 共享复用、Rayon 全核并行、单事务批量落库、按 RankICIR 排序与高相关聚类剪枝、全局 DSR，SQLite WAL 有界批量写队列、前台 UI 优先调度车道、异步批量回测任务池。
- [ ] 外部 ML 模型（LightGBM / GP / PyTorch）极薄 Python Helper，一行代码将 DataFrame(date, symbol, score) 校验并发布为内容哈希 Parquet Artifact 因子并触发 Rust 引擎回测。
- [ ] 完整「研究」工作台。在 App 接入已有 findings、sweeps（热力图与 Walk-Forward）、runs/{id}/dsr、evidence/replay 漂移检查、annotations 与 factor_evals 历史。
- [ ] 组合与因子纵深。绘制已有 gross_exposure/net_exposure 持仓敞口曲线、月度收益热力图与分年表、滚动夏普/超额/IR/跟踪误差/水下回撤期、多持有期（1d/5d/10d/20d）因子 IC 衰减对比。
- [ ] 零代码数据接入与研究导出。CSV/Parquet 文件夹零代码注册向导、原生 Parquet/Arrow 源加速全市场冷读、一键导出 Tearsheet（HTML/Markdown）与净值/成交/因子 CSV。
- [ ] 安全、协议与分发基建。Agent / Human OOS 审批身份隔离加固，阻止绕过 MCP 冒充人类，MCP validate_factor 空跑校验、真实分阶段进度事件（/ws/events）与可取消计算、Apple Developer ID 正式签名与公证、GitHub Actions CI、自定义 .dmg 背景与图标坐标排版、仓库改名商标核查。

## v1 之后

## M10：组合构建、归因与实盘对照
- [ ] 期货换月（推迟至 M10）。
- [ ] 文本与向量 embedding 作为工作区下带哈希、可追溯的只读研究工件，供 Python 与 M7 子进程读取，不进入 Rust DSL。
- [ ] 风险模型与风格归因。
- [ ] 引擎内置二次规划优化器（v1 由子进程模板提供）。
- [ ] 模拟盘与实盘对照回测、因子衰减监控。
- [x] 带凭据数据源在转发或保存 `stderr_tail` 前将已知秘密值替换为 `<redacted>`（替代丢弃 stderr），并移除非 Unix 直接 `bail`。
- [x] 适配器凭据参数从命令行 `--key value` 改为环境变量或 stdin 初始化消息，避免本机进程列表（`ps`）泄漏。
- [x] 凭据键匹配 `secret_key` 从子串 `"key"` 收窄为单词边界或后缀匹配，避免误伤 `primary_key`、`keyword` 等字段。
- [x] Python 适配器 SDK（`sdk/python/`）补充 `SourceDescription.kind = "events"` 与事件流输出支持（v1 仅支持 `bars`）。
