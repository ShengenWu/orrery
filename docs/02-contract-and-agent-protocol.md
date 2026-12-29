# 02. 核心契约与 Agent-Native 协议

本文定义 Orrery 的**单一事实源契约**（Core Schemas）以及 **Agent-Native 交互协议**（MCP / CLI / UI 双向联动）。

核心原则：**所有 Schema 由 Rust 结构体定义并通过 `schemars` 自动导出 JSON Schema，Swift 客户端与 MCP Tool 定义严格与之对齐。**

---

## 1. 核心领域对象（Core Schemas）

### 1.1 数据源、标的与标的池

旧的 `Dataset` 已拆分为 `Source`（数据源）、`Instrument`（标的，全局 ID 如 `US:AAPL`）和 `Universe`（标的池），定义、标准数据格式与注册流程见 [06-data-model.md](06-data-model.md)。

```json
{
  "id": "alpaca_us_etf_daily",
  "name": "Alpaca 美股 ETF 日线",
  "market": "US",
  "frequency": "1d",
  "timezone": "America/New_York",
  "currency": "USD",
  "adjustment": "split",
  "fields": ["open", "high", "low", "close", "volume", "vwap", "dividend", "split_ratio"],
  "coverage": { "symbols": 38, "date_range": ["2016-01-04", "2026-12-11"] }
}
```

`InstrumentInfo` 可包含数据源提供的 `lot_size`、`tick_size`、`multiplier`、`margin_rate` 和 `shortable`。账户按 `股数或合约数 × 价格 × multiplier` 计算名义金额。乘数默认 `1.0`，适配器指定的值须为有限正数。`margin_rate` 指定标的初始保证金率，取值为 `(0, 1]`，维持保证金率按 `margin_rate × 账户维持保证金率 / 账户初始保证金率` 计算。手数与最小报价变动目前随元数据透传。

`shortable` 默认在 US 和 HK 为 `true`，在 CN、CRYPTO 及其他市场为 `false`。适配器可覆盖该值。标的列表不可用或缺少相应字段时，账户使用市场预设。

#### 适配器凭据初始化

引擎在每次启动或重启适配器的 `serve` 进程时检查注册表参数。普通参数仍通过 `--key value` 传递。顶层参数本身或任一子孙键命中凭据规则时，整个顶层参数移入进程收到的第一行 stdin 请求 `{"op":"init","args":{…}}`。字符串原样传递，表和数组保留 JSON 结构。进程命令行和环境变量均不携带这些值。授信预览中的对应顶层参数显示为 `<redacted>`。没有凭据参数时，首包沿用原有请求。

使用新版 Rust 或 Python SDK 的适配器会在构造前合并 `init.args`，同名 stdin 参数覆盖命令行参数，结构化值可从字符串参数映射中按 JSON 解析。手写协议适配器须在首个业务请求前接受 `init` 并返回 `{"ok":true,"result":{"init":true}}`。拒绝、无效确认或超时将数据源标为 `unavailable`，错误为“适配器不支持凭据初始化，请升级 qb-adapter-sdk / quant_bench SDK”。

只有 `serve` 接收 `init`。SDK 的独立 `test` 子命令不读取 stdin。校验带凭据的数据源时，先在 `registry.toml` 登记并人工授信，再运行 `qb source test <id>`。

引擎收集并去重本次 `init` 的所有字符串叶子及数字叶子的十进制文本，布尔值不参与匹配。诊断流以原始字节匹配，长值优先，匹配项替换为 `<redacted>` 后才解码 UTF-8。截断时丢弃不完整的行，防止保留跨越截断边界的秘密残片。若任一待匹配值短于 4 字节（包括空字符串和短数字文本），子进程 stderr 整体扣留，诊断仅记录 `stderr withheld: credential shorter than 4 bytes`。协议错误中回显的 stdout 和适配器返回的错误文本同样经过脱敏。

#### 工作区本地注册表

工作区可在 `quant-bench.toml` 同级放置可选的 `registry.toml`。引擎按 ID 整条替换 `[sources]`、`[universes]` 和 `[markets]` 中的同名全局条目，其余条目从全局继承。两层可以互相引用数据源，引用在合并后校验。内置全市场池由生效的数据源生成。全局和本地路径指向同一文件时，该文件按全局层处理。

`$QB_REGISTRY` 指定全局注册表路径，工作区覆盖照常生效。本地文件为只读层，自定义适配器需要工作区授信。本地相对数据和适配器路径以工作区为基准解析为规范化绝对路径。磁盘 ReadCache 和 M8.2 冻结证据使用解析后的数据路径，M7.2c 的 Dataset 字段查重使用生效的数据源。

HTTP 和 CLI 注册或删除数据源、标的池，以及设置市场默认数据源时，始终写全局文件。工作区内的 CLI 写操作读取本地层以识别遮蔽。全局变更被本地同名条目遮蔽时，HTTP 响应返回 `X-QB-Warning`，CLI 在 `stderr` 提示。修改本地条目需编辑文件后重载，v1 无 `--local` 写回方式。

成功写入会重新序列化全局 `registry.toml`，手写注释与格式可能丢失，常规数据源登记在抽样失败时保留原文件的所有字节，强制登记仍可写入抽样失败的源。

`GET /api/v1/sources` 和 `GET /api/v1/workspace` 保留当前工作区的所有数据源。`SourceInfo.status` 可为 `active`、`conflict` 或 `unavailable`。可用源省略 `status`。停用源的 `status_detail` 给出原因及处理办法，`conflicting_fields` 在有冲突时给出按字母排列、去重的字段名。无说明或冲突字段时省略相应字段。

App 回测编辑器在打开时预选可用的市场默认数据源，未选中时选择器显示「未选择」，主源停用时须手动选择可用源。

配置了至少一个 Dataset 的工作区在启动与 `POST /api/v1/registry/reload` 时，在注册表锁外并行探测两层合并后的 Bars 源。探测使用独立进程，超时默认 5 秒，可通过 `QB_ADAPTER_PROBE_TIMEOUT_MS` 设置。事件源在解析候选字段、显式探测或登记校验时按需探测。没有 Dataset 时 Bars 适配器保持懒启动。全局和本地数据源与 Dataset 字段冲突时，仅在此工作区停用。Bars 源启动探测失败时标记 `unavailable`，首次实际使用会在锁外重新探测一次，列表与登记校验不会消耗这次机会。重载会刷新探测状态。使用停用源读取数据或标的池、评估因子、计算相关性、回测与重放时返回 HTTP `409`，`error` 原样使用 `status_detail`。

#### 工作区信任模型

信任记录保存在用户数据目录下的 `quant-bench/trusted-workspaces.json`，macOS 默认为 `~/Library/Application Support/quant-bench/trusted-workspaces.json`。可通过 `QB_TRUSTED_WORKSPACES` 指定其他工作区外的路径。记录按工作区的规范化绝对路径索引，并保存授信时间和本地 `registry.toml` 原始字节的 SHA-256。没有本地文件或该文件与全局注册表指向同一路径时，摘要为 `null`。仅当记录值与当前值严格相等时工作区受信任。增删文件或修改一个字节（含空格、注释和换行）都会使信任失效。

本机可从 App 托管工作区的授信弹窗或 `qb workspace trust [--workspace <dir>]` 核对路径、摘要和脱敏后的适配器完整参数后授信。无人值守调用需要显式传入 `--yes`。使用 `--expect-sha256 <hex|none>` 可将确认绑定到已经核对的摘要，摘要不匹配时保留已有记录原样。用 `qb workspace status [--json]` 查询，用 `qb workspace untrust` 撤销。HTTP 和 MCP 通过工作区信息公开只读的 `trust` 字段，授信与撤销由本机 App 或 CLI 执行。仅当 `qb serve --init-if-missing` 本次创建了 `quant-bench.toml` 且目录中没有 `registry.toml` 时，才自动写入空摘要的授信记录。

打开未信任工作区时，引擎在执行任何由本地自定义适配器指定的程序前完成信任判断，也不会运行其 Cargo `build.rs`。本地自定义源保持可见，状态为 `unavailable`，且不参与探测、运行、缓存读取或首次重试。同名本地源继续覆盖全局条目。其他全局源及本地 `standard` 源照常可用。重载重新校验摘要与信任库。撤销后旧适配器停止提供服务，旧面板与因子缓存失效。

Unix 上执行 `qb workspace untrust` 或变更 `registry.toml` 并重载后，运行中的工作区策略子进程与本地自定义适配器及来自冻结证据的自定义适配器一起按进程组终止，主动调用 `setsid` 脱离进程组的后代除外。受撤销影响的策略回测、预览或重放请求返回 `409 Conflict`，正式回测和重放照常将部分结果写入 `runs/failed/<run_id>/`。

撤销先终止仍在处理请求或探测的进程组，再等待重载；Dataset 登记遇到被撤销中断的探测时跳过该源，并在响应中保留登记告警。

未信任时，重放的冻结主源和标的池源只允许 `standard`，或与当前全局注册表同 ID 条目逐字段相等的自定义适配器。MCP 的 `test_adapter` 查询引擎的信任状态，未信任时在执行适配器或 `cargo build --release` 前拒绝。HTTP 和 MCP 新增或替换非 `standard` 的全局源同样需要授信，包含强制登记；与现有全局同 ID 条目逐字段相等时可校验现有条目。已信任工作区可以通过 HTTP 和 MCP 登记并运行自定义适配器。本机终端显式运行 `qb source register` 仍可登记全局自定义源。

#### 分类型 `Dataset`

分类型 Dataset 是工作区内独立注册的标签表，按全局标的 ID（如 `US:AAPL`）和标签生效时间对齐到行情面板。例如，`my_sector` 可以供 `group_rank(close, my_sector)`、`cs_neutralize(close, my_sector)`、`filters`、`select.rank.group_by` 和 `budget.max_group_weight` 使用，后者也适用于 `select.rule`。回测、因子评估和因子相关性请求会自动加载所需标签。

- `POST /api/v1/datasets?id=<id>&source=<说明>[&name=<名称>]` 上传 `application/vnd.apache.arrow.stream` 原始 Arrow IPC stream。成功返回 `201 Created` 和 `DatasetInfo`。ID 须非空，允许 ASCII 字母、数字、`-` 和 `_`。
- `GET /api/v1/datasets` 返回工作区的 Dataset 列表。`GET /api/v1/datasets/{id}` 返回单个 `DatasetInfo`，合法 ID 未注册时返回 `404`。
- `qb dataset register --workspace . --id sectors --file labels.parquet --source vendor --name "行业标签"` 使用相同校验和归档逻辑，可读取 Parquet 或 Arrow IPC stream（`.arrow`、`.ipc`），输出 `DatasetInfo` JSON。`--source` 缺省为 `cli`，`--workspace` 缺省为当前目录。CLI 直接写入配置的工作区状态目录，运行中的服务下一次请求即可读取。

Arrow 表须含非空值的 `symbol: Utf8` 和 `ts: Date32` 或 `ts: Timestamp(Millisecond, UTC)`，以及至少一个可空的 `Utf8` 标签列。`Date32` 以当天 00:00 UTC 生效。标签列名须非空且互异，键列、标准或派生 bar 字段及 `member` 为保留名。其他 Dataset 和所有可描述的数据源（包括因冲突停用的源）声明的数值、分类字段一并参与查重。注册复用已知声明，必要时用有界 `describe` 探测。无法描述的数据源会跳过，告警随 HTTP `X-QB-Warning` 或 CLI `stderr` 返回。后续健康检查发现冲突时会停用该源。主动注册数据源或 Dataset 发现字段冲突仍返回 HTTP `400` 或 CLI 错误，拒绝写入。无效 schema、键空值或重复的 `(symbol, ts)` 也返回 `400`。

引擎按 `(symbol, ts)` 排序并归档到 `<storage.state_dir>/datasets/<id>/data.parquet`，同目录下的 `dataset.toml` 记录按字母序排列的字段、行数、来源、时间和 Parquet 原始字节的 SHA-256。覆盖同一 ID 保留 `created_at`，并提交带有新 `updated_at` 的版本。

对最终面板每根 bar 的每个标的，取满足 `ts_ms < panel.bar_ends[t]` 的最后一条标签记录。排他端点确保 CRYPTO 的 2024-01-02 日线可以读到当天任意盘中生效的记录，恰在 2024-01-03 00:00 UTC 生效的标签从次日才可见。显式 `null` 清除原标签。找不到符合时间条件的记录或最新记录为 `null` 时，使用缺失编码。

Dataset 与原生分类列一样为池内和池外标的保留有效标签。选股和截面算子根据当根 bar 的成员资格决定参与标的。标的移出动态池后，未平仓的持仓仍按标签计入分组额度。

`PanelKey` 包含请求字段，以及实际引用的 Dataset ID 和内容哈希。Parquet 内容变化后，下一次相关请求会重建面板，使用已有的面板实例标识重新计算相应因子。`FactorSpec` 和 `FactorCache` 沿用原有字段和键定义。

#### 事件型数据源（M7.3b）

注册表与适配器 `describe` 均声明 `kind = "events"`，`frequency` 可为 `"events"` 或省略。缺省 `kind` 为 `"bars"`。事件源与 Bars 源共用健康检查和工作区信任规则。行情面板、回测、因子评估、相关性及 `POST /api/v1/bars` 的主源必须是 Bars 源。Rust 和 Python 适配器 SDK 均通过 `read_events` 和 `EventSink` 输出事件源。

- 每批 Arrow IPC 包含非空 `symbol: Utf8` 和 `event_time: Timestamp(Millisecond, UTC)`。`available_at` 存在时必须为同一时间戳型，每行均非空且不早于 `event_time`。只有整列缺失且注册表显式配置了正整数 `delay`（`m`、`h`、`d`、`w`）时，才用带溢出检查的 `event_time + delay` 计算可见时刻。适配器按 `available_at` 的 UTC 日期执行包含首尾的读请求。由 `delay` 合成的源按 `event_time` 的 UTC 日期执行请求，引擎相应提前读起点并按毫秒过滤。
- `fields` 声明可空的 `Float64` 数值，`categorical_fields` 声明可空的 `Utf8` 分类，两者合计至少一列。事件列名及其派生的 `<field>_count` 在生效的源和工作区 Dataset 之间全局唯一。事件字段保留标准 bar 字段、`symbol`、`ts`、`event_time`、`available_at`、`member` 和 `_count` 后缀。DSL 直接按字段名引用，既有主源字段和 Dataset 保有解析优先级。纯 Bars 请求无需探测事件源。
- 同一标的在 `(bar_ends[t-1], bar_ends[t]]` 内到达的行归入 `t`，第 0 根 bar 的计数区间为 `[bars[0], bar_ends[0]]`。最后一根 bar 之后的可见时间超出窗口。同桶按 `(available_at, event_time, 流内行序)` 升序；修订保留为单独观测，原先可见的历史结果保持不变。`tf` 按目标周期的 bar 结束时间重新对齐。
- 数值聚合跳过 null 和非有限值，支持 `last`（默认）、`first`、`sum`、`mean`、`max`、`min`。分类取最后一个非 null 值，可用于分组运算和选股。每个数值字段及显式请求计数的分类字段对应一个 `Float64` `<field>_count`，无有效值时为 `0.0`。
- 值列默认稀疏，`ffill_max_age` 可配置正整数 bar 数或目标周期支持的 `Nd`、`Nw`。窗口内从最近一次有效观测的 bar 起计龄，超过上限恢复缺值。读起点回溯到前序交易时段，以前序 bar 收盘边界计算预取观测年龄。`bars[0]` 之前的有效观测可在限龄内提供起始值，首 bar 的 `_count` 只统计起点及之后到达的观测，后续 bar 的 `_count` 也始终只反映本桶。
- 缓存键记录实际引用的事件源 ID 和配置 SHA-256。正式回测在私有重放输入中冻结实际使用的脱敏事件源配置，主面板和相关粗周期面板的逐标哈希覆盖事件列。重放重读并对齐事件数据，依照当前健康状态及信任设置恢复适配器。未授信工作区中，自定义冻结事件源须与当前全局同 ID 配置逐字段相等。无事件源的既有证据保持原参数哈希。

### 1.2 `FactorSpec`（因子定义）
统一抽象“引擎内 DSL 因子”和“外部物化因子”。引擎从 DSL 表达式自动推导 `requires`（所需字段）与 `scope`（`time_series` / `cross_sectional`），运行时从数据源或工作区 Dataset 解析字段。外部因子注册时记录 `coverage`（覆盖的市场、标的与日期），只能在覆盖范围内使用。

```json
{
  "id": "mom_20_vol_adj",
  "name": "20D Vol-Adjusted Momentum",
  "version": "1.0.0",
  "category": "momentum",
  "source": {
    "type": "dsl",
    "expression": "cs_zscore(ts_ret(close, 20) / (ts_std(ts_ret(close, 1), 20) + 1e-6))"
  },
  "tags": ["price_volume", "daily"],
  "description": "20日收益率除以20日波动率后做截面标准化",
  "created_by": "agent:antigravity"
}
```

当因子来自 Python / LightGBM / GP 等外部流程时，`source` 切换为 `artifact`（支持 Parquet 与 CSV）：

```json
{
  "source": {
    "type": "artifact",
    "path": ".quant-bench/factors/lgbm_v10_pred.parquet",
    "date_col": "date",
    "symbol_col": "symbol",
    "value_col": "score"
  }
}
```

### 1.3 `StrategySpec`（策略组合规格）
描述如何把一个或多个因子组合成可执行的组合策略。策略**不含数据源、标的池和时间窗**，这些在提交运行时给出（见 1.4）；执行规则默认取市场预设（见 06 文档 3.5），策略可覆盖。

`spec_version` 省略、为 `null` 或为 `1` 时使用 v1 契约。v1 要求 `direction`、`selection`、`weighting` 和 `rebalance`，`allow_leverage` 缺省按 `false` 处理。以下旧策略仍可提交。

```json
{
  "id": "etf_mom_quality_v1",
  "name": "ETF 动量+趋势组合 v1",
  "signals": [
    { "factor_id": "mom_20_vol_adj", "weight": 0.6 },
    { "factor_id": "donchian_80_pos", "weight": 0.4 }
  ],
  "portfolio": {
    "direction": "long_only",
    "selection": { "type": "top_n", "n": 5 },
    "weighting": "inv_vol20d",
    "rebalance": "weekly_mon",
    "max_position_weight": 0.30,
    "allow_leverage": false
  },
  "execution_overrides": {
    "slippage_bps": 5.0
  }
}
```

`spec_version: 2` 使用 `portfolio.sizing`，并可指定 `portfolio.budget`。选股型定仓需要 `portfolio.select` 和至少一个信号，`fixed` 的配置见下文。v1 与 v2 的选股、定仓和预算字段互斥。以下是波动率倒数定仓的配置。

```json
{
  "spec_version": 2,
  "id": "etf_mom_v2",
  "name": "ETF 动量组合 v2",
  "timeframe": "1d",
  "signals": [{ "factor_id": "mom_20_vol_adj", "weight": 1.0 }],
  "portfolio": {
    "select": { "type": "rank", "long": { "type": "top_n", "n": 5 } },
    "sizing": { "type": "inv_vol", "window": "20" },
    "budget": { "gross_max": 1.0, "max_position_weight": 0.30 },
    "rebalance_config": { "schedule": { "type": "calendar", "period": "week", "nth_bar": 1 } }
  }
}
```

- `select.type: "rank"` 至少指定 `long` 或 `short`。显式规则先从高分端选多头，再从剩余候选的低分端选空头，两侧严格互斥。空头 `threshold` 比较取负后的分数。两侧都支持 `top_n_buffer`。缓冲规则在本侧前 `keep_n` 名中优先保留同向持仓，再按排名补足至 `entry_n`，要求 `1 <= entry_n <= keep_n`。
- `match_long` 仅用于 `select.short`，须配置多头且两侧均不可用缓冲。候选数 `m >= 2` 时从全体候选的低分端取 `max(1, min(入选多头数, floor(m / 2)))` 只。若两侧重叠，空头权重覆盖多头权重，沿用 v1 `long_short` 的行为。候选少于两只时不开空。
- 分组选股须同时配置 `group_by` 和正整数 `per_group_n`，且 `group_by` 须为数据源或工作区 Dataset 提供的非空分类字段。每组先预留高分端最多 `per_group_n` 名给多头，再从组内剩余候选的低分端为短边预留同样数量。合并各组的候选池后分别应用全局多空规则。分类缺失的候选会被跳过，运行摘要汇总受影响的格数和决策 bar 数。分组与任一侧的 `top_n_buffer` 或 `match_long` 互斥。
- `equal` 按等权，`signal` 按绝对得分（下限 `1e-4`），`inv_vol` 按窗口内样本波动率的倒数分配。三种策略都将权重归一化到本侧预算，并在单票触顶时把超出部分分配给未触顶的标的。
- `risk_parity` 使用 `window` 和可选的 `cov`。缺省 `diag` 与同窗 `inv_vol` 完全一致。`full` 用决策 bar 及其之前窗口内所有入选标的均有有效收益的 bar 估计样本协方差，对角加上平均方差的 `1e-8` 倍，再用循环坐标下降求等风险贡献并应用同一侧预算。单侧超过 300 个标的、完整行少于 `max(10, floor(window / 2))`、协方差无效或 500 轮内未收敛时退回 `diag`。
- `vol_target` 对本侧每只入选标的，用目标年化波动率 `annual` 除以 `window` 内样本波动率的年化值，再除以本侧入选数。年化系数为有效每年 bar 数的平方根。无有效正波动率的标的权重归零。
- `atr_risk` 的单票权重绝对值为 `risk_per_trade / (stop_atr * ATR / close)`。Wilder ATR 以首批 `atr_window` 个有效真实波幅的算术平均为种子，之后按 `(前值 * (窗口 - 1) + 当前真实波幅) / 窗口` 更新。真实波幅取高低价差和高、低价相对前一有效收盘价的绝对差中的最大值。首根有效 bar 取非负高低价差，缺失 OHLC 跳过状态更新。无有效正 ATR 或收盘价的标的权重归零。DSL 的 `atr(n)` 复用此计算，通过 `high`、`low` 和 `close` 求值。窗口支持正整数 bar 数和当前周期可换算的时长，例如 `atr(20)`、`atr(20d)` 和 `atr('20d')`。在 `intraday` 内用细粒度 bar 整数，`tf` 使用目标周期的窗口单位。
- `fixed` 读取 `weights` 里的标的及权重，如 `{"US:SPY":0.6,"US:TLT":0.4}`。允许省略 `portfolio.select` 或配置 `select.rule`，`signals` 可省略或传空数组，摘要仍输出 `"signals":[]`。权重须有限，映射须非空。标的须存在于行情面板，绑定静态池时还须列在池内。两个提交端点在递增样本外访问计数前校验标的。省略 `select` 时，固定调仓使用有符号权重，支持日历与漂移触发。决策时已出池、收盘价无效或过滤未通过的标的权重归零，空出的资金留作现金。负权重受份额账户的卖空规则约束。
- 窗口字段 `window` 与 `atr_window` 接受正整数字符串（bar 数）、`Nd` 和 `Nw`，日和周按 DSL 的交易日口径换算。周线只接受 bar 数和 `Nw`，`4h` 属于周期而非窗口写法。`annual`、`risk_per_trade` 和 `stop_atr` 须为有限正数。
- `strategy.timeframe` 和请求顶层的 `timeframe` 可以任设其一，两处均指定时须相同。均省略时沿用数据源的原生周期规则。
- 两个提交端点对版本不合法、字段混用和周期冲突返回 HTTP 400。发现 `scale` 或 `exit` 时返回 HTTP 400，文案包含「待 M6.4/M6.5 实现」。含非空 `overlay` 的策略须使用 `spec_version: 2`。
- 引擎在内存中解析 v1 策略。运行摘要的 `spec` 保存原有格式，历史运行可用原策略重放。Swift 应用可展示 v2 运行摘要，实时调参沙盒暂仅支持 v1。

#### 工作区子进程策略（M7.1b）

在 `spec_version: 2` 的策略顶层设置 [`subprocess`](../spec/SubprocessSpec.schema.json)，例如 `{"strategy_id":"pairs","params":{"entry_z":2.5},"timeout_ms":30000}`，并提供 `portfolio`。HTTP 和 MCP 通过 `strategy_id` 绑定 `<workspace>/strategies/<id>/`。ID 使用 1–64 个小写 ASCII 字母、数字、下划线或连字符。回测和预览的请求禁止提交启动字段 `command`、`argv`、`path`、`cmd`、`args`、`exe`。参数对象仅传入策略协议。子进程策略须省略非空 `signals` 及 `portfolio.select`、`sizing`、`scale`、`exit`、`overlay`、`rebalance_config`。可设置 `execution_overrides`。目标权重模式支持 `portfolio.budget`，订单模式要求生效的 `accounting: "shares"`。

工作区作者在策略目录提供 `strategy.toml`。配置包含 `lookback_bars`，可选的 `fields`、`factors`、`params`、`command`、`name` 和 `description`，并兼容 M7.2a 模板的 `id`、`lang`、`template` 元数据。引擎按名称投影行情字段及注册因子。请求参数逐键覆盖文件默认值，传入与合并后的 JSON 对象各限 64 KiB。每次协议应答的 `timeout_ms` 缺省为 30,000，范围为 1–600,000 毫秒。

省略文件内的 `command` 时执行 `strategy.py`，解释器取 `QB_PYTHON`，缺省为 `python3`。文件内也可指定 `python`、`python3`、与宿主 `QB_PYTHON` 一致的解释器或策略目录内的可执行文件。Python 脚本须位于同一策略目录。目录及其内容拒绝符号链接和非普通条目。可哈希文件合计限 64 MiB，跳过点文件、`__pycache__`、`.pyc`，并单独哈希 `strategy.toml`。启动时校验工作区信任，未信任返回 HTTP 409。进程以策略目录为工作目录，只继承 `PATH`、`HOME`、`LANG`、`TMPDIR` 及 `QB_*`，并设置 `PYTHONHASHSEED=0`。授信允许以引擎进程的系统用户权限运行工作区中的代码。

`POST /api/v1/runs` 创建正式运行。`POST /api/v1/backtests/preview` 与 `POST /api/v1/runs/preview` 共用预览处理，应用相同的身份、信任和样本外检查。首次决策发送截至当根的历史窗口，后续发送自上次决策后新增的 bar。返回 `next_wakeup_bars: n` 时，下次在第 `n` 根新 bar 调用，之间的持仓随价格漂移。目标权重按回测执行配置撮合，最早在下一根 bar 执行。订单在下一根 bar 开始撮合。策略触发的成交以 `subprocess` 为原因。成本敏感性使用同一组策略决策计算不同费用下的结果。

`GET /api/v1/strategies/local` 与 MCP `list_local_strategies` 只读扫描工作区策略目录，按 ID 返回 [`LocalStrategyInfo`](../spec/LocalStrategyInfo.schema.json) 的 `id`、`name`、`description`、`valid`、`error`。目录缺失时返回 `[]`。扫描不会启动策略，也不返回源码、配置内容或启动命令。

超时、崩溃、非法决策及包括 stdout 单条超过 16 MiB 在内的协议错误会终止进程组。正式运行失败时在 `<state_dir>/runs/failed/<run_id>/` 保存已完成 bar 的 `equity.parquet`、`trades.parquet`、最多 1 MiB 的 `stderr.log` 和 `error.json`。目录最多保留最近 20 个失败。HTTP 失败正文含 `error`、`completed_bars`、`last_bar`、`last_equity`、`stderr_tail` 和 `failed_dir`。预览失败的 `failed_dir` 为 `null`。失败不登记运行或试验，启动前扣除的样本外额度不退回。

#### `select.rule`

`entry_long`、`entry_short`、`exit_long` 和 `exit_short` 各接收一条规则，至少提供一条入场规则。规则的 `when` 使用 DSL，有限且大于零时触发。`order` 可省略，默认市价单，也可指定 `{"type":"stop","price":"…"}` 或 `{"type":"limit","price":"…"}`。条件单的 `price` 使用决策 bar 收盘可得的数据，价格须有限且为正。订单从下一根 bar 起撮合。条件单默认 `tif: "next_bar"`，可设 `"gtc"` 持续挂单。同标的同方向有未成交挂单或可重试余单时，跳过新的同向订单。

每根决策 bar 收盘时，按实际成交后的 `qty` 推导持仓状态，`abs(qty) <= 1e-12` 视为空仓。空仓时双向入场条件同时成立则保持空仓并汇总告警。持仓时先判断本侧离场，离场独立于池成员资格和 `filters`。同根决策 bar 上离场与反向入场同时成立时，反手单仅在下一根 bar 的平仓单全额成交且持仓归零后才参与撮合。平仓未触发、被拒、部分成交，或反手价未触及，均使本次反手作废，反手的 `gtc` 也只在该根 bar 有效。入场要求标的在池内、收盘价有效且通过全部过滤。市价入场和离场分别记为 `entry_rule` 和 `rule_exit`，条件入场和离场按单型记为 `stop` 或 `limit`。

规则选股要求 `accounting: "shares"`，禁止同时配置 `rebalance_config`，允许省略 `signals`。`sizing` 仅支持 `atr_risk`、`vol_target` 和 `fixed`。其中 `vol_target` 按逐标的 `n_side = 1` 定仓，`fixed` 取配置权重的绝对值，再按入场方向加符号。用决策收盘价 `ref_price = close[t, s]` 将新仓权重换算为股数或合约数。`budget` 先扣除当根未提交离场单的已有仓位占用，再依次对当根新仓施加 `gross_max`（缺省为 `1.0`）、`net_max`、`net_min`、`max_position_weight` 和 `max_group_weight`。`target_vol` 与 `max_turnover` 禁用。

`exit_long` 和 `exit_short` 的 `when` 与 `price` 可使用 `pos.*` 和 `portfolio.*`。含状态的部分在成交结算后，仅对对应方向的实仓求值。纯行情子表达式预先计算。例如，`pos.mae_atr > 2 or pos.return < -0.05` 可触发离场，`pos.peak_price * 0.92` 可作为多头跟踪止损价。

#### DSL 逻辑与状态变量

- `and`、`or`、`not` 不区分大小写。优先级从低到高为 `or`、`and`、比较、加减、乘除、一元 `-` 与 `not`、滞后索引 `[k]`。有限且大于零的值为真，逻辑运算输出 `1.0` 或 `0.0`。
- 持仓变量为 `pos.side`、`pos.units`、`pos.entry_price`、`pos.last_entry_price`、`pos.avg_price`、`pos.peak_price`、`pos.trough_price`、`pos.return`、`pos.bars_held`、`pos.mfe`、`pos.mae`、`pos.mfe_atr`、`pos.mae_atr`。`side` 为多头 `1`、空仓 `0`、空头 `-1`。`units` 用当前持仓绝对数量除以首次成交的实际数量。全部平仓后清空持仓状态，反手从新段开始。
- 入场 bar 的最高价和最低价只取首次成交价与当根收盘价的较大、较小值，此后纳入有效的 bar 高低价与收盘价。`bars_held` 从入场 bar 收盘记为 1。`return`、`mfe`、`mae` 以加权均价为基准并按多空方向取值。`mae` 和 `mae_atr` 以非负数表示不利幅度。ATR 倍数使用入场 bar 固定的 Wilder ATR，窗口由 `atr_risk.atr_window` 决定，其余定仓方式用 20 根 bar。
- 组合变量为 `portfolio.nav`、`portfolio.drawdown`、`portfolio.gross`、`portfolio.net`、`portfolio.ret(n)` 和 `portfolio.vol(n)`。净值以初始资金归一化，组合状态按决策收盘估值。`drawdown` 以非负数表示相对峰值的跌幅。`ret(n)` 是相对 n 根 bar 前的累计收益。`vol(n)` 是最近 n 根收益的样本标准差，至少需 `max(ceil(n / 2), 2)` 个有效样本，使用原周期数值。窗口接受正整数和时长字面量。样本不足返回 `NaN`。
- `StateVars` 变量可用于规则的 `exit_*`、`scale`、`exit` 与下述 `overlay`。因子注册、`signals`、`portfolio.filters` 和规则 `entry_*` 中使用状态变量会返回 HTTP 400。状态变量也禁止嵌套在 `ts_*`、`cs_*`、`group_*`、`tf`、`intraday`、`[k]`、`atr` 或 `ref` 中。

#### `portfolio.scale`、`portfolio.exit` 与冷却

这两个数组可省略。配置非空规则需要 `spec_version: 2` 和 `execution_overrides.accounting: "shares"`。每根 bar 收盘后，只对实仓标的计算 `when` 与条件单的 `price`。它们可读取 `pos.*`、`portfolio.*` 及行情，遵循同一套状态变量嵌套限制。`when > 0` 时触发，`NaN` 不触发。挂单从下一根 bar 起撮合。

- `scale` 的 `action` 可为 `{"type":"add_units","units":2,"max_units":2.5}` 或 `{"type":"reduce","fraction":0.5}`。`unit_qty` 取该段持仓首次实际成交的数量。若首单成交 10 股、当前持有 10 股，上例最多再加 15 股。`budget` 从当前仓位和挂单占用后的剩余容量缩减新加部分。减仓按决策时的实际持仓数量乘比例提交仅减仓单。省略 `order` 使用市价单。`once: true` 在成功提交订单时消耗一次机会，仓位归零或反手时重置。成交原因记录为 `scale_add:<idx>` 或 `scale_reduce:<idx>`。
- `exit` 的 `action` 可为 `{"type":"close"}` 或 `{"type":"reduce","fraction":0.5}`，生成仅减仓单。`signal` 需要 `when`，可省略 `order` 并使用市价单。多个信号同根命中时优先清仓，其次取最大减仓比例，比例相同时取最早配置的规则。市价、止损和限价成交分别记为 `rule_exit:<idx>`、`stop:<idx>` 和 `limit:<idx>`。
- `exit` 的 `order` 写法使用 `stop` 或 `limit`，可省略 `when`。每根收盘撤销该规则的未触发旧单，根据当时持仓方向和新价格重挂，例如用 `pos.peak_price * 0.92` 跟踪多头止损。价格须有限且为正，无效价格跳过并汇总告警。已触发的部分成交余单继续结算。同标的当根新挂的保护单组成 OCO，止损和止盈在同一 bar 触及时先撮合止损，成交后撤销另一腿。
- `cooldown` 从带冷却的 `exit` **实际成交**的 bar 生效，部分成交也启动冷却。若仅挂单，冷却等待成交。`{"type":"bars","n":2}` 在成交的 bar `t` 收盘起禁入，随后两个决策 bar 仍禁入，`t+3` 收盘可再次决定入场，市价单最快在 `t+4` 成交。`{"type":"next_rebalance"}` 在严格晚于成交的首次再平衡决策 bar 上解除。若成交恰逢再平衡，跳过当次，到下一次再平衡才允许重新入场。冷却标的在截面选股前过滤，也拦截固定权重重新建仓和规则选股入场或反手。`select.rule` 只支持 `bars` 冷却。
- 同标的同 bar 优先级为强平 > `exit` > `scale reduce` > `select.rule` 离场或入场 > `scale add` > `overlay`。强平压过其余动作。`exit` 收盘信号触发或保护单成交时跳过加仓；清仓另外压过减仓、规则选股及 overlay。缩减仓位优先于加仓。固定权重和截面选股在普通调仓日与非调仓日均检查实仓的加减仓、离场和保护单。普通调仓日以收盘后的冷却状态决定候选集。

#### `portfolio.overlay`

v2 策略可配置一组 `{"when":"portfolio.drawdown > 0.1","exposure":0.5}` 规则。每条规则的 `when` 须为非空 DSL，`exposure` 须为 `[0, 1]` 内的有限数。缺省 `symbol` 时只允许组合变量与字面量。指定 `symbol` 时也可读取该标的的行情，引用标的仅追加数据，选股依据原池成员资格。`pos.*` 在 overlay 中禁用。

每根收盘对每条规则求值一次，取命中规则的最小敞口，均未命中时取 `1.0`。敞口变化超过 `1e-12` 时触发调仓，原因记录为 `overlay:<idx>`，未命中规则时的恢复记为 `overlay`。强平和穿仓优先。固定权重与截面选股在两个账本中均使用最新未缩放的普通目标乘以当前敞口。同根若已有普通调仓决策，两者合为一笔。成交沿用信号滞后和市场约束，收盘决策至少滞后一根 bar。

规则选股先决定规则离场，当根有规则离场的标的跳过 overlay 调仓。新入场按当前敞口定量。敞口下降时按新旧敞口之比缩减或取消旧入场挂单及其反手子单，汇总一条告警。现有离场和保护止损保留原数量，并在结算时按实际持仓截断。敞口下降对实仓按比例提交仅减仓单，涨跌停、T+1 和参与率照常约束成交及余单。回升只放大仍持有的仓位，已取消的订单作废。从零恢复时，等待之后的入场信号建立新仓。

未触发的旧 GTC 离场和保护止损保留在订单簿，overlay 可同时提交仅减仓单。各单成交时以当时持仓数量为上限。已有触发后的规则离场余单会继续尝试清仓，overlay 对该标的跳过减仓。当标的仍有仅减仓挂单时，敞口回升跳过加仓。每根 bar 结算后清理已无法减少现有持仓的离场和保护止损，避免旧单影响之后开的仓位。

冻结证据重放按保存的策略重新准备状态表达式，使用同一组冻结 Dataset 处理行情子树和粗周期输入，保留引用标的与盘中预热。

#### 交易原因码表（M6.6）

仅显式指定 `spec_version: 2` 的原生策略启用码表，适用于 `shares` 和 `weights`。省略版本或显式指定 `spec_version: 1` 时，两种记账模式都保留原有原因文案。`TradeRecord.reason` 是字符串，格式为 `<code>` 或 `<code>:<idx>`，其中 `idx` 是规则在对应数组中从 0 开始的序号。订单分次成交时，各次成交沿用原决策的原因及序号。

| 原因码 | 成交归因 | 格式 |
| --- | --- | --- |
| `entry_rank` | 截面选股或固定权重开仓，包括空头开仓和反手开新仓 | `entry_rank` |
| `entry_rule` | `select.rule` 市价入场 | `entry_rule` |
| `buffer_keep` | 常规调仓中，保留在 `top_n_buffer` 的同向持仓发生权重调整 | `buffer_keep` |
| `rebalance_exit` | 截面选股或固定权重调仓清仓，包括跌出排名或缓冲区 | `rebalance_exit` |
| `rule_exit` | `select.rule` 市价离场，或 `portfolio.exit` 的市价 `signal` | `rule_exit` 或 `rule_exit:<idx>` |
| `stop` | `select.rule` 止损型入场或离场，或 `portfolio.exit` 的止损单 | `stop` 或 `stop:<idx>` |
| `limit` | `select.rule` 限价入场或离场，或 `portfolio.exit` 的限价单 | `limit` 或 `limit:<idx>` |
| `scale_add` | `portfolio.scale` 的 `add_units` 加仓 | `scale_add:<idx>` |
| `scale_reduce` | `portfolio.scale` 的 `reduce` 减仓 | `scale_reduce:<idx>` |
| `overlay` | 敞口变化带来的调整，包括降至零。并列最小敞口取首条命中规则，均未命中且恢复至 1 时省略序号 | `overlay:<idx>` 或 `overlay` |
| `budget` | 其余存量仓位的权重再平衡，包括预算截断和常规权重调整 | `budget` |
| `drift` | 漂移触发的存量仓位调整 | `drift` |
| `liquidation` | 强平或穿仓平仓，v1 和 v2 均使用此码 | `liquidation` |
| `subprocess` | 策略子进程输出的目标权重或订单 | `subprocess` |

截面选股与固定权重调仓先归类开仓、反手和清仓，再对存量仓位调整依次匹配 `drift`、`buffer_keep`、`budget`。调度与漂移在同一根 bar 触发时，采用常规调度归因。敞口变化与普通调仓合并的决定按 `overlay` 归因。`select.rule` 条件单使用无序号的 `stop` 或 `limit`，`portfolio.exit` 的 `signal` 与 `order` 条件单按实际单型附加规则序号。

调仓策略的 `budget` 在每次调仓决策中按固定顺序执行一遍。

1. `gross_max` 缺省为 `1.0`。对 `equal`、`signal`、`inv_vol` 和 `risk_parity`，同时配置多空时两侧各取 `gross_max / 2`，只配置一侧时取 `min(gross_max, 1)`。定仓阶段按侧分配权重，单票触及 `max_position_weight` 时将可用余量分给该侧尚有容量的标的。`vol_target`、`atr_risk` 和 `fixed` 以定仓规则给出的原始权重进入第 2 步。
2. `target_vol` 使用截至决策 bar（含）的 `window` 内，所有当前目标持仓的收益均有效的完整观测行。按样本全协方差估计年化组合波动率，乘以 `min(annual / 波动率, max_leverage)`。窗口单位同 `inv_vol.window`。完整观测少于 `max(10, floor(window / 2))` 或波动率无效时跳过缩放，并在摘要汇总告警。
3. 总敞口先按 `gross_max` 等比缩减，再减小多头以满足 `net_max`，或减小空头以满足 `net_min`。`net_min`、`net_max` 须有限，且同时给定时下限不大于上限。减到零仍无法达到边界时汇总告警。
4. 对缩放后的权重再次施加单票上限，然后按字段名顺序施加 `max_group_weight` 中的各分类上限。每组以 `sum(abs(weight))` 计算敞口，超限时组内等比缩减，分类缺失的标的免于该字段约束。截断释放的权重留作现金。
5. `max_turnover` 使用双边换手 `sum(abs(w_new - w_old))`，其中 `w_old` 是决策时漂移后的实际权重。目标超限时从 `w_old` 向 `w_new` 线性插值。实际持仓已漂移超限时，插值目标仍可能超出第 3、4 步的边界。换手上限约束决策目标，决策到成交之间的价格变动可使实际成交换手不同。强平和穿仓平仓独立执行。

`gross_max`、`max_position_weight`、`max_turnover`、`target_vol.annual`、`target_vol.max_leverage` 和每个分组上限均须为有限正数。`max_group_weight` 的键须为数据源或工作区 Dataset 提供的非空分类字段。v1 与只配置基础总敞口和单票上限的归一化定仓沿用第 1 步。`vol_target`、`atr_risk` 和 `fixed` 始终应用第 3、4 步的默认总敞口和已配置的单票上限，余量留作现金。各类汇总告警只统计主模拟的决策，按类型写入 `summary.snooping_guard.compliance_warnings`，成本敏感性网格独立计算。

设置 `portfolio.rebalance_config` 后，引擎按其中的 `schedule` 调仓，v1 的 `portfolio.rebalance` 仍须提供。v2 缺省使用每日第一根 bar。

- `{"type":"every_n_bars","n":3}` 从回测窗口首根 bar 起，每隔 `n` 根生成一次调仓决策。
- `{"type":"calendar","period":"month","nth_bar":-1}` 按整个面板（含预热区间）的 UTC 日期分组。周期支持 `day`、ISO `week`、`month`、`quarter`。正数从组首计数，负数从组尾倒数。已结束的周期按组长夹取。面板末根所在的周期仅在已达到正数指定的序号时触发，负 `nth_bar` 等到周期结束明确后才可触发。回测窗口首根 bar 始终生成决策。
- `daily` 等同于 `calendar { day, 1 }`。4 小时面板按 UTC 日期取每日第一根，逐 bar 调仓使用 `every_n_bars { n: 1 }`。
- `drift_trigger` 在收盘检查持仓权重相对上次目标的偏差。超出阈值且没有待成交决策时，加入一笔调仓决策。启用漂移触发时，成交至少滞后一根 bar。
- `min_trade_weight` 跳过绝对权重变化小于阈值的交易，清仓照常成交。其余目标权重保持原值，现金吸收差额，成本和换手按实际成交计算。

`POST /api/v1/runs` 和 `POST /api/v1/runs/preview` 在回测前校验 `rebalance_config`。`n` 须至少为 1，`nth_bar` 须为非零整数，`drift_trigger` 须为有限正数，`min_trade_weight` 须为 `[0, 1)` 内的有限数。非法配置返回 HTTP 400，响应体为 `{"error":"..."}`。

设置 `strategy.execution_overrides.fill_price` 为 `"vwap_next"` 后，权重回测和股数账本均在配置的成交 bar 使用正且有限的 VWAP，原生 VWAP 和重采样聚合的 VWAP 均可用。无 `vwap` 列或该格 VWAP 无效时，若 `high`、`low`、`close` 均为正且有限，则用 `(high + low + close) / 3`，否则用正且有限的 `close`。原生 VWAP 缺失或无效时，面板用 `close` 回填并通过 `vwap_filled` 标记；DSL 的 `vwap` 仍读取回填值，`vwap_next` 使用上述回退价格。没有可用价格的 bar 无法成交。组合和基准的收益区间使用相邻成交参考价及区间末端分红，任一端缺价时该标的区间收益按零处理，强平和漂移检查仍按收盘价估值。

止损和限价单供股数账本内部使用，同一 bar 内按最不利顺序撮合。`intrabar: fine` 需要细粒度数据，v1 暂未实现。

#### 账户 v2

v1 可配置 `strategy.execution_overrides.account` 启用股数账本，例如 `{"initial_capital":100000,"initial_margin_rate":0.5,"maintenance_margin_rate":0.25}`。显式设置 `accounting` 时，`"shares"` 须同时提供 `account`，`"weights"` 须省略 `account`，冲突返回 HTTP 400。省略 `accounting` 时，仍按是否提供账户选择股数或权重账本，运行记录继续省略该键。

v2 的 `execution_overrides.accounting` 取 `"shares"` 或 `"weights"`，缺省为 `"shares"`（`DEFAULT_V2_ACCOUNTING`）。启用股数账本时，省略 `account` 将使用账户币种的 `1_000_000` 初始资金（`DEFAULT_V2_INITIAL_CAPITAL`）以及市场保证金预设。运行摘要在 `execution` 中记录解析后的模式和账户。显式指定 `"weights"` 时须省略 `account`，同时设置将返回 HTTP 400。融资与交易成本的账户前置校验以解析后的账户为准。

`initial_capital` 为账户币种金额，须为有限正数。US 的初始与维持保证金率预设为 `0.5/0.25`。CN、HK、CRYPTO 与其余市场为 `1.0/1.0`。两个保证金率可分别覆盖，解析结果须为有限数并满足 `0 < maintenance_margin_rate <= initial_margin_rate <= 1`。`POST /api/v1/runs` 与 `POST /api/v1/runs/preview` 在加载因子前校验账户配置，非法值返回 HTTP 400。

账户保留小数股数，沿用策略方向、杠杆配置和成交时点。对于禁止卖空的标的，空头目标归零并生成提示。初始保证金不足时，账户执行减仓并按可用保证金比例缩减新开仓或加仓量。佣金、滑点和全额点差按实际成交名义金额统一计费，成交价取原始价格。每根 bar 的现金利息按成交后本次费用扣除前的现金和每 bar 利率计算，卖空所得现金也计入基数。

三种成交模式的 `daily_return` 均为本根 bar 的实际结算权益除以上一根的实际结算权益，再减 1。首根使用 `initial_capital` 作分母，分母非正时收益记为零。报价恢复带来的补估值变动计入首次反映该价格的结算点。分母为正时，逐根连乘 `1 + daily_return` 可还原净值。

强平仅用收盘价判断，盘中最低价不参与判断。收盘价缺失时沿用最近有效价格。权益低于维持保证金时，按统一的持仓保留比例减仓，目标是使收盘估值下的初始保证金等于当时权益。强平在下一根 bar 按配置的成交价执行，独立于 `signal_lag_bars`。强平优先于同一根 bar 到期的常规调仓，该调仓单直接丢弃。强平照常扣费，成交原因记为 `liquidation`。权益降至零或以下时全部平仓，常规交易及后续现金计息停止，净值保留实际亏损。下一根 bar 无法成交时，穿仓持仓按最近可交易价格平仓。

#### 融资与分红

- `strategy.execution_overrides.borrow_rate_annual` 为可选年化融券费率，例如 `0.03` 表示年化 3%。费率须为有限非负数，并须配置 `account`。`POST /api/v1/runs` 与 `POST /api/v1/runs/preview` 在加载因子前校验，非法配置返回 HTTP 400。启用股数账本时，服务端自动加载数据源声明的 `funding_rate` 和 `borrow_rate` 数值列。
- `funding_rate` 表示每个结算时点的费率。重采样默认对桶内结算费率求和，可通过 `field_aggregations` 覆写。每根 bar 在调仓或强平前按进入该 bar 的持仓结算，现金变动为 `-qty * open * multiplier * funding_rate`。开盘价无效时使用进入该 bar 前的最近可交易价格。费率缺失或非有限时按零处理。调仓参考当根扣除资金费后的权益，区间收益沿用上一根实际结算权益作为分母。资金费与 `cash_rate_annual` 现金计息分别计算。
- `borrow_rate` 表示各标的逐 bar 的年化融券费率。有限非负的字段值（含零）覆盖 `borrow_rate_annual`，缺失或无效时回退至配置，配置缺省时费率为零。每根 bar 成交后、收盘强平检查前，空头现金扣除 `abs(qty) * close * multiplier * annual_rate / effective_bars_per_year`。收盘价无效时使用最近有效盯市价。穿仓后停止资金费、融券费和分红结算。
- `raw` 与 `split` 价格口径保留现金分红。股数账本在除息日开盘前按已有持仓结算 `qty * dividend * multiplier`，多头收取，空头支付。当日开盘新开仓从下次除息起参与结算，前一根 bar 收盘建仓享有本次分红权属。v1 在除息日直接入账现金，`dividend_pay_date` 暂为可选，派息日假设将在 M8 的 `execution_assumptions` 中披露。原有权重回测通过派生收益计入分红。
- `total_return` 价格已含分红，数据层在重采样和派生收益之前将 `dividend` 清零。发现有限非零分红时计一条数据质量警告。`qb source test` 对同时声明 `total_return` 和 `dividend` 的源提示此规则。

旧权重路径的漂移分母以扣费前权益近似，净值已计入费用。股数账本使用真实持仓与扣费后的现金。有费用时，费用率与后续收益或换手的乘积会形成二阶净值差异。M5.5 合成回归矩阵逐 bar 验证了此差异小于累计费用率加 `1e-9` 数值余量。

#### 交易成本与成交额占比

`strategy.execution_overrides` 可设置以下参数。两个运行端点均在加载因子前校验。参数缺省时沿用原账户规则，持久化运行的 `execution` 保留已配置的参数。设置任意一项须启用 `execution.account`，否则返回 HTTP 400，错误包含「须启用 execution.account」。

- `min_commission` 为账户币种金额，须为有限非负数。每笔实际成交的佣金取按 `commission_bps` 计算的金额与最低佣金的较大值，滑点和全额点差另计。拆成多笔的订单逐笔计费，无成交的 bar 不收费。
- `impact` 接受 `{"type":"sqrt","k":0.2}`，`k` 须为有限非负数。冲击费用为 `k * sigma * sqrt(notional / adv20) * notional`，其中 `notional` 为绝对成交数量乘以成交价和合约乘数。费用从现金扣除，成交价保持原值。调仓及关联的剩余单使用截至决策 bar 的数据，强平及无关联决策的订单使用成交前一根 bar。`sigma` 取最近 20 根 bar 的 `panel.ret` 样本标准差（`ddof=1`），至少需要 10 个有限收益率。`adv20` 同样取自该回看截止 bar。有限的零波动率产生零冲击且无需告警。`sigma` 缺失或非有限，或 `adv20` 缺失、非有限或不大于零时，该笔跳过冲击费用，回测结束后汇总告警一次并报告受影响笔数。
- `max_participation` 须为 `(0, 1]` 内的有限数。启用后数据源须声明 `volume`，否则两个运行端点均返回 HTTP 400，文案为「max_participation 需要数据源提供 volume」。非有限或非正的 `volume` 表示这根 bar 停牌，市价单、止损单和限价单均无法成交，即使 `amount` 有效。同标的同一 bar 的所有成交共享额度。成交额优先使用正且有限的 `amount`，其他情况以 `volume * fill_price * multiplier` 估算，再乘以占比上限。使用成交 bar 自身的成交量或成交额计算占比上限属于行业惯例，带有轻微前视。

因成交额上限截断的可执行余量按原方向顺延到下一根 bar，以届时的价格和额度成交。新调仓到期时旧剩余单作废，从实际持仓计算新目标。强平优先并受相同额度约束。收盘后若维持保证金仍不足，则以最新目标覆盖旧强平余量。穿仓后停开新仓，余量继续受限。已触发的剩余单遇到零额度会继续顺延。本来只在下一根 bar 有效的条件单若完全未成交，当 bar 到期。GTC 单继续有效。

`TradeRecord.partial` 在该笔成交后仍有可执行余量时为 `true`。最后一笔满足全部剩余请求时省略该字段，旧交易也省略。

`cost_sensitivity_bps` 的各档位按原佣金、滑点和点差的比例分摊总 bps。原总费率为零时，档位值全部分给佣金。网格只缩放 bps 部分，已配置的最低佣金仍适用于 0 bps 档，冲击模型和参与率也按原配置执行。

#### 市场约束

新建 v2 股数记账策略省略 `strategy.execution_overrides.constraints` 时，按下表启用市场预设。要完全关闭市场约束，传入 `{"preset":false}` 且不配置任何其他字段。v1 省略约束时保持关闭，启用时须显式提供 `account`。权重记账沿用原有配置规则。运行与预览端点在加载因子前校验配置，非法参数返回 HTTP 400，缺少账户时错误包含「须启用 execution.account」。预览与保存的运行在 `execution.constraints` 中返回生效配置，重放沿用冻结的执行配置。

`preset` 默认为 `true`，按下表填充省略字段。显式设置覆盖预设，例如 A 股配置 `{"t_plus_one":false}` 时仍使用 A 股的涨跌幅和整手预设。配置 `preset: false` 并指定其他约束字段时，使用显式配置及数据源提供的涨跌停价。v1 中若显式提供约束对象，`preset: false` 仍使用数据源提供的涨跌停价。`limit_pct` 须为 `(0, 1)` 内的有限数，`min_notional` 须为有限非负数。

| 市场 | `limit_pct` | `t_plus_one` | `lot_size` | `min_notional` |
|---|---|---|---|---|
| CN | 0.10 | `true` | `true`，优先使用标的手数，缺省为 100 股 | 无 |
| HK | 无 | `false` | `true`，使用标的手数，缺省时不取整 | 无 |
| US | 无 | `false` | `false` | 无 |
| CRYPTO 及其他 | 无 | `false` | `false` | 无 |

- **涨跌停**。启用约束时自动请求数据源声明的 `limit_up` 和 `limit_down`。每侧优先用有限正的字段值，其次用上一本地交易日最后一个有限正的收盘价和 `limit_pct` 计算。缺少基准时该侧不拦截。开盘价达到涨停且最高价与最低价在相对容差内相等时拦买，一字跌停时拦卖。v1 的比例预设统一适用于 A 股。ST、科创板和创业板的差异由数据源提供的涨跌停价表达。
- **T+1**。A 股当日新增的多头股数在下一交易日解锁。4h 的上午和下午属于同一交易日。允许卖空的标的也须等锁仓解锁才能从多头翻为空头。`shortable` 沿用股数账本规则。
- **整手与最小成交额**。先应用参与率、涨跌停和 T+1，再向下取整到整手，最后用成交量乘以成交价和合约乘数检查 `min_notional`。启用整手的标的如提供 `InstrumentInfo.lot_size`，其值须有限且大于零。卖出平多和买入平空均可用零股一次清仓，清仓豁免最小成交额。市价成交价保留原精度，暂不应用 `tick_size`。
- **剩余单与强平**。参与率、一字板或 T+1 截断的可执行数量使用原有剩余单机制，整手尾差和不足最小成交额的数量不会单独顺延。新调仓到期时从实际持仓计算目标。强平在受限时先成交可卖部分并顺延受限余量，遇到一字板或 T+1 锁仓时在合规告警中汇总一条。

### 1.4 `BacktestRun`（回测结果）
一次不可变的回测运行记录（Immutable Run Artifact）。**数据在这里绑定**：提交运行时指定策略、标的池、数据源、样本内外窗口与成本敏感性档位：

```json
{
  "strategy_id": "etf_mom_quality_v1",
  "parent_run_id": null,
  "universe_id": "us_etf_38",
  "source_id": "alpaca_us_etf_daily",
  "timeframe": "1d",
  "window": { "in_sample": ["2016-01-04", "2022-12-31"], "out_of_sample": ["2023-01-01", "2026-12-11"] },
  "benchmark": "US:SPY",
  "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
}
```

运行结果：

```json
{
  "run_id": "run_20261216_083012_a1b2",
  "strategy_id": "etf_mom_quality_v1",
  "universe_id": "us_etf_38",
  "source_id": "alpaca_us_etf_daily",
  "parent_run_id": null,
  "status": "completed",
  "created_at": "2026-12-16T08:30:12Z",
  "created_by": "agent:antigravity",
  "verdict": "insufficient_evidence",
  "snooping_guard": {
    "oos_window": ["2023-01-01", "2026-12-11"],
    "oos_access_count": 3,
    "is_truly_unseen": false
  },
  "metrics": {
    "full": { "cagr": 0.112, "sharpe": 0.94, "sortino": 1.32, "max_dd": -0.148, "calmar": 0.76, "turnover_annual": 4.2, "win_rate": 0.54 },
    "in_sample": { "cagr": 0.125, "sharpe": 1.02, "max_dd": -0.148 },
    "out_of_sample": { "cagr": 0.091, "sharpe": 0.81, "max_dd": -0.112 },
    "benchmark_oos": { "cagr": 0.142, "sharpe": 1.05, "max_dd": -0.105 }
  },
  "cost_sensitivity": [
    { "total_bps": 2.0, "oos_cagr": 0.096, "oos_sharpe": 0.85 },
    { "total_bps": 7.0, "oos_cagr": 0.091, "oos_sharpe": 0.81 },
    { "total_bps": 15.0, "oos_cagr": 0.083, "oos_sharpe": 0.74 }
  ],
  "artifacts": {
    "equity_curve": "runs/run_.../equity.parquet",
    "positions": "runs/run_.../positions.parquet",
    "trades": "runs/run_.../trades.parquet",
    "factor_ic": "runs/run_.../factor_ic.parquet"
  }
}
```

账户 v2 的 `EquityPoint.equity` 等于账户权益除以初始资金，使用开盘到下根开盘或收盘到下根收盘的收益区间。`cash` 是该区间结算后的现金，`margin_used` 是当根 bar 收盘时的初始保证金占用，两者都是账户币种金额。`gross_exposure` 是成交后、结算费用与区间收益前的绝对权重之和，`net_exposure` 是同一时点的有符号权重之和。两者以当时的成交参考权益归一化。`TradeRecord.quantity` 为有符号股数或合约数，买入为正，卖出为负。

### 1.5 `RunSymbolSummary`（运行标的汇总）

每行包含 `symbol`、`trade_count`、`closed_count`、`win_rate`、`cum_realized_pnl` 和 `ending_weight`。引擎按 `(date, id)` 排列每只标的的全量成交。已实现盈亏严格大于零的成交计为胜笔，胜率以有已实现盈亏的成交为分母。累计已实现盈亏按这些成交的 `1 + realized_pnl_pct` 连乘后减一。无已实现盈亏时，这两项均为 `null`。期末权重取最后一笔成交的 `weight_after`。

### 1.6 `TradeMarker` & `ChartAnnotation`（K 线买卖点与批注）
用于把回测成交记录和 Agent 分析直接映射到 TradingView K 线图上。

```json
{
  "markers": [
    {
      "id": "tr_0042_in",
      "time": "2022-03-15",
      "symbol": "US:QQQ",
      "side": "buy",
      "price": 326.40,
      "weight_after": 0.20,
      "reason": "rank=2/25, mom_20=1.84, donchian_80=1.0"
    },
    {
      "id": "tr_0042_out",
      "time": "2022-04-22",
      "symbol": "US:QQQ",
      "side": "sell",
      "price": 318.10,
      "pnl_pct": -0.0254,
      "reason": "rebalance drop to rank=14/25"
    }
  ],
  "annotations": [
    {
      "id": "ann_01",
      "author": "agent:antigravity",
      "time": "2022-04-22",
      "symbol": "US:QQQ",
      "severity": "warning",
      "title": "加息预期引发假突破回撤",
      "body": "该笔在 80 日通道边缘入场后遭遇连续跳空低开，占 2022 年总回撤的 18%。"
    }
  ]
}
```

`ChartBundle.total_trades` 在指定运行的日线图中给出该标的的成交总数，`trades` 最多返回 2000 笔。未指定运行或查询日内图时省略该字段。

---

## 2. Agent-Native 协议设计

### 2.1 MCP Tools 清单（同时镜像为 `qb` CLI 子命令与 HTTP REST）

MCP 的 `test_adapter` 不接受凭据参数。带凭据的数据源请在 `registry.toml` 登记，人工授信后运行 `qb source test <id>`。

| 分类 | MCP Tool 名 | 作用 |
|---|---|---|
| **数据** | `list_sources` / `list_universes` / `list_instruments` | 列出已注册的数据源、标的池，按关键字搜索标的 |
| | `validate_source` | 按标准格式校验一份数据，逐条返回可操作的错误 |
| | `scaffold_adapter` / `test_adapter` | 生成 Rust 适配器工程模板（读取原始数据并实时输出标准格式）；抽样读取、校验并报告耗时 |
| | `register_source` / `register_universe` | 注册数据源（原始数据路径 + 适配器）与标的池 |
| **因子** | `list_factors` | 列出已注册因子（含自动推导的 `requires`、`scope` 或外部因子的 `coverage`） |
| | `register_factor` | 注册 DSL 因子或外部 Parquet / CSV 因子 |
| | `evaluate_factor` | 在指定标的池、数据源与窗口上计算 IC / RankIC / ICIR / 分层收益 / 换手率 |
| | `factor_correlation` | 计算多个因子在同一标的池与窗口上的截面因子值秩相关矩阵与 RankIC 相关矩阵 |
| **策略与回测** | `run_backtest` | 提交策略 + 标的池 + 数据源 + 窗口执行回测（`inputSchema` 直接内联 `qb-schema` 强类型定义） |
| | `import_run` | 导入外部研究结果（逐日目标仓位表交由引擎回放，或导入净值/日收益序列重算指标） |
| | `list_runs` / `get_run` | 查询回测运行列表、完整指标、成本敏感性与谱系 |
| | `get_run_evidence` | 查询已校验的冻结证据与完整执行假设 |
| | `replay_run` | 按冻结证据重跑并保存为新运行，样本外重放使用原课题的额度 |
| | `list_local_strategies` | 列出工作区策略 ID、说明与校验状态 |
| | `compare_runs` | 横向对比多个 `run_id`（同起点样本外净值、超额、回撤、换手、分年表现） |
| | `get_run_symbols` | 按累计已实现盈亏或成交数排序，返回 `{"total": total, "symbols": [...]}`。默认最多返回 50 只标的 |
| | `query_trades` | 按标的、年份和盈亏筛选逐笔成交，始终返回 `{"total": total, "offset": offset, "trades": [...]}`。默认偏移为 0 |
| | `set_verdict` | 为某次运行标记结论（`supported` / `unsupported` / `insufficient_evidence`）及理由 |
| **K 线与诊断** | `get_chart_bundle` | 获取某标的（可指定数据源）的 OHLCV + 指定运行的买卖点 + 因子副图序列 |
| | `add_annotation` | 在指定标的与日期上添加文字批注，实时渲染在 K 线上 |
| **UI 双向控制** | `ui_get_context` | 读取人类当前在 macOS 窗口中的共享视野（视图、run、标的、时间窗、框选区间、选中交易） |
| | `ui_focus` | 控制 macOS 窗口切换视图 / 标的 / 日期区间 / 高亮交易，或触发多因子 / 多运行横向对比 |

### 2.2 回测查询与预览 HTTP 接口

- `GET /api/v1/runs/{run_id}/symbols` 返回标的汇总数组。`sort_by=pnl`（默认）按累计已实现盈亏、成交数降序排列，`sort_by=count` 交换这两个排序条件。两者均以标的 ID 升序打破最终平局，有盈亏数据的行排在空值前。`limit` 可选，传入时限制在 1–5000，省略时返回全量。`X-Total-Count` 为截断前标的数。无成交的运行返回 `200 []`，不存在的运行返回 `404`，非法运行 ID 或排序值返回 `400`。
- `GET /api/v1/runs/{run_id}/trades` 仍返回成交数组。`offset` 默认 0，`limit` 默认 500，传入时限制在 1–5000。`X-Total-Count` 为筛选后、分页前的成交数。偏移达到总数时返回空数组，不存在的运行也返回空数组。
- `POST /api/v1/runs/preview` 可同时携带 `X-QB-Preview-Session`（1–128 字节）和 `X-QB-Preview-Gen`（无符号 64 位整数）。首次请求可从 0 开始。同会话中新一代到达时立即使旧一代过期，相同或更低代数和计算中被取代的请求均返回 `409 {"error":"preview_superseded"}`。仅提供一个头或值无效时返回 `400`。省略两个头时照常执行预览。引擎最多追踪最近使用的 256 个会话。
- MCP 的 `get_run_symbols` 和 `query_trades` 均从 `X-Total-Count` 读取返回对象中的 `total`。

#### 面板导出 HTTP 接口

`POST /api/v1/panel` 接收 [`PanelRequest`](../spec/PanelRequest.schema.json) JSON 请求体。省略 `universe_id` 时使用工作区默认标的池，省略 `source_id` 时使用该标的池所在市场的默认数据源。可用 `start` 和 `end` 限制时间窗，并通过 `extra_symbols` 补充标的。`YYYY-MM-DD` 按 UTC 日期计算，起始日和结束日均包含全天的 bar。RFC3339 按精确时刻计算，包含落在边界上的 bar。省略 `fields` 或传入空数组时导出 `open`、`high`、`low`、`close`、`volume`。字段按首次出现的顺序去重。未知字段、保留列名 `symbol`、`ts`、`member` 以及无效的数据源或标的池返回 HTTP 400。

成功响应的 `Content-Type` 为 `application/vnd.apache.arrow.stream`。Arrow IPC 长表先输出三个非空列，再按请求顺序输出字段列。

| 列 | Arrow 类型 | 可空 |
|---|---|---|
| `symbol` | `Utf8`，全局标的 ID | 否 |
| `ts` | `1d` / `1w` 为 `Date32`，`4h` 为 `Timestamp(ms, UTC)`，记录 bar 开始时刻 | 否 |
| `member` | `Boolean`，该 bar 最后一个实际交易日的 PIT 成分标记 | 否 |
| 数值字段 | `Float64`，非有限值写为 `null` | 是 |
| 分类字段 | `Utf8`，缺失值写为 `null`，保留空字符串 | 是 |

Schema metadata 包含 `source_id`、`universe_id`、`timezone`（来自数据源，回退到 `UTC`）和 `timeframe`（`1d`、`4h` 或 `1w`）。行按 `(ts, symbol)` 升序排列，仅输出满足 `member || close.is_finite()` 的格子。响应每批最多覆盖 64 根 bar，零行的 IPC 流同样包含 schema 和结束标记。

流开始前，引擎检查 `bar 数 × 标的数 × (3 + 字段数)`。超过 5000 万格时返回 HTTP 413 和 JSON `{"error": "..."}`，错误体给出格子数并提示缩小时间窗或减少字段。面板导出通过 HTTP 流式提供，大体积表格不进入 MCP 工具响应。

因子评估、引擎回测创建和预览使用相同的 UTC 时间窗规则。时间戳必须含时区偏移或 `Z`，换算后倒置的窗口返回 HTTP 400。

#### 原始 bar 导出 HTTP 接口

`POST /api/v1/bars` 接收 [`BarsRequest`](../spec/BarsRequest.schema.json) JSON 请求体。`source_id` 指定已注册的数据源，以其原生周期（`1d`、`4h`、`1h`、`5m`、`1m`）返回 bar。`symbols` 指定非空的标的列表，按首次出现的顺序去重后最多 500 个。`start` 和 `end` 必填，按面板接口的 UTC 时间窗规则处理。同一 UTC 日期的起止日期包含全天，RFC3339 边界包含时间窗内恰好落在端点上的毫秒级 bar。`fields` 省略或为空时使用 `open`、`high`、`low`、`close`、`volume`。字段按首次出现的顺序去重，须由数据源声明，保留列 `symbol` 和 `ts` 由接口提供。无效请求返回 HTTP 400。

`max_rows` 必须为正整数，默认 500 万。引擎按标的数、UTC 日期区间内的常规交易日数（`CRYPTO` 按日历日）和源周期的常规时段 bar 数估算行数。超出上限时，在读取原始 bar 前返回 HTTP 413，错误体给出估算行数与 `max_rows`。若已开始输出后发现实际行数超限，或读取、编码失败，HTTP 流以错误终止。

成功响应为 `application/vnd.apache.arrow.stream`。Arrow IPC 长表以非空 `symbol`（`Utf8`）和 `ts`（所有周期统一为 `Timestamp(ms, UTC)`，记录 bar 开始时刻）开头，随后按请求顺序输出可空的 `Float64` 数值列和 `Utf8` 分类列。Schema metadata 包含 `source_id`、`frequency`、`timezone` 和 `adjustment`。当 `adjustment` 为 `total_return` 且请求含 `dividend` 时，非空分红值置为 `0.0`、空值保留，并在 metadata 中附加 `warning`。

接口按日历分块直接读取适配器，绕开磁盘 `ReadCache`，无需物化 `MarketPanel`。零行结果也包含 Arrow schema 和 IPC 结束标记。Python SDK 的 `client.bars(...)` 返回可逐批消费的 `pyarrow.RecordBatch` 迭代器。

#### 目标周期与重采样

`PanelRequest`、`FactorEvalRequest`、`FactorCorrelationRequest` 和 `BacktestRequest` 都接受可选的 `timeframe`。对应接口为 `POST /api/v1/panel`、`POST /api/v1/factors/{id}/evaluate`、`POST /api/v1/factors/correlation`、`POST /api/v1/runs` 和 `POST /api/v1/runs/preview`。省略时使用原生 `1d` 或 `4h`。显式请求同频也直接读取原生面板。

| 源周期 | 可重采样的目标周期 |
|---|---|
| `1m` / `5m` / `1h` | `4h`、`1d`、`1w` |
| `4h` | `1d`、`1w` |
| `1d` | `1w` |

请求比源更细的周期、细粒度源省略 `timeframe`，或无法按内置时段锚定的重采样请求，均返回 HTTP 400。内置时段涵盖 US、CN、HK、CRYPTO。US 日内重采样从 1987 年起支持，CN 与 HK 的午休分隔 4h 桶。盘前、盘后及时段间的细粒度数据在重采样时丢弃并计入数据质量警告。

`4h` 的 `ts` 为按交易时段锚定的 UTC 开始时刻，`1d` 为交易日 UTC 零点，`1w` 为该 ISO 周第一个实际交易日的 UTC 零点。末桶中最后一根源 bar 的结束早于名义结束时刻时，丢弃该末桶。名义日线结束为常规收盘，名义周线结束为周五收盘（CRYPTO 为周日 UTC 24:00）。当数据最后一周的周五为节假日时，该末尾周会被保守丢弃。有后续数据确认结束的中间桶予以保留，包括后面还有下一交易日的半日市。重采样后根据聚合结果重新计算收益和 ADV。

数据源可配置 `field_aggregations` 控制自定义数值字段的聚合，并用 `bars_per_year` 覆盖指定周期的年化 bar 数。时长字面量仍按市场与目标周期的每日 bar 数换算。

回测摘要的 `timeframe` 记录运行周期。旧摘要缺省时按 `1d` 解读。`4h` 运行的净值点和交易日期为 UTC RFC3339（如 `2024-01-02T04:00:00Z`）。交易记录的 `holding_days` 按 bar 计数，字段名保留至 M6.1。App 的 4h 图表计划在 M5.9 支持。

#### DSL 多周期对齐 `tf(target, expr)`

`target` 必须为 `"4h"`、`"1d"` 或 `"1w"` 字符串字面量。按 `4h < 1d < 1w` 排序，目标周期必须严格粗于当前面板周期，嵌套调用逐层执行同一规则。注册因子时检查语法和嵌套周期，求值时结合面板周期检查。求值请求的周期不合法时返回 HTTP 400。

`expr` 在目标周期面板上求值，截面与分组算子使用该周期的成员状态，时长与滞后按该周期解释。`ref` 引用随表达式加载到对应面板，池外标的仍保持非成员。注册返回的 `requires` 记录主面板的字段需求，粗周期字段在求值时按各自的面板加载。

每个当前 bar 按标的 ID 对齐到结束时间 `coarse.bar_end <= current.bar_end` 的最后一根粗周期 bar。没有已收盘的粗周期 bar 或找不到对应标的时，结果为 `NaN`。例如日线上的 `tf("1w", close)` 在周中读取上周周线，本周周线从其实际收盘时起可用。美股 4 小时线上的 `tf("1d", close)` 在第一根 bar 结束时读取前一交易日，在第二根 bar 结束时可读取当日日线。

窗口查询从原始请求起点按主周期与目标周期的年化 bar 数比例前推预热期，粗周期保留原始请求终点并沿用重采样末桶规则。未指定窗口时使用全量数据。

窗口开头尚无已收盘粗周期 bar 的时点为 `NaN`。

#### DSL 盘中聚合 `intraday(fine, expr, reducer)`

`fine` 必须为 `"1m"`、`"5m"` 或 `"1h"` 字符串字面量，并与所选数据源的原生频率完全一致。主面板显式选择更粗的 `4h`、`1d` 或 `1w`。原生频率不匹配返回 HTTP 400。

`expr` 在细粒度 bar 上求值，支持 `let`、`ref`、`x[k]` 和 `ts_*`。窗口按细粒度 bar 的整数个数计，可跨交易日。盘中 ts_ema 为有限窗口 EMA，与主面板 ts_ema 的全历史递推不同。window 同时决定回看长度和平滑系数，扩大窗口会改变周期，无法据此复现原周期的全历史 EMA。细粒度表达式禁止时长字面量、`cs_*`、`group_*`、`tf` 和嵌套 `intraday`。`tf` 内也禁止调用 `intraday`。细粒度字段和参照标的单独加载，外层可对聚合后的值做截面计算。

每个主面板 bar 只聚合 `bar_start <= fine_ts < bar_end` 的细粒度值。忽略非有限值。`reducer` 可取 `"sum"`、`"mean"`、`"std"`、`"last"` 或 `"first"`，无有效值时返回 `NaN`。`std` 计算样本标准差（`ddof = 1`），有效值少于两个时返回 `NaN`。`first` 和 `last` 按细粒度 bar 的时间顺序选值。

因子评估、相关性、回测信号与组合过滤器都支持盘中聚合。因子缓存未命中时，引擎按交易日分块（默认 20 个交易日）读取细粒度数据，并为每块加载必要的预热。单块估算超过内存上限（默认 512 MiB）时，额外读取前返回 HTTP 400。盘中原始块绕过读取缓存，不写入磁盘缓存。读取上限只约束盘中聚合的额外读取；主面板按既有重采样路径构建。

图表副图在出图周期严格粗于数据源原生频率且原生频率匹配因子要求时支持盘中聚合。同周期、更细周期或源频率不匹配时返回 HTTP 400。因子副图与蜡烛按出图周期逐 bar 对齐，预热或其他缺值对应的点仍保留时间戳，`value` 为 `null`。

### 2.3 双向联动典型场景

1. **Agent 主动引导人类复盘（Agent → UI）**
   - 人类问：*“帮我找出 `etf_mom_quality_v1` 在 2022 年回撤最大的两笔交易，在图上指给我看。”*
   - Agent 调用 `query_trades(run_id=..., year=2022, sort_by="pnl_asc", limit=2)` 并读取 `trades` → 调用 `add_annotation(...)` 写下归因 → 调用 `ui_focus(tab="chart", instrument_id="US:QQQ", range=["2022-02-01", "2022-06-01"], run_id=..., highlight_trade_id="tr_0042_out")`。
   - macOS 窗口通过 WebSocket 收到 `ui.command`，立刻平滑跳转到 `QQQ` 2022 年春季的 K 线，高亮该笔买卖点并展开右侧批注卡。

2. **人类在图上点选，Agent 接手深挖（UI → Agent）**
   - 人类在 K 线上拖动选区或点击某一笔亏损卖出，转头对 Agent 说：*“看看我选中的这笔为什么触发了，如果加上 200 日均线过滤会怎样？”*
   - Agent 调用 `ui_get_context()`，拿到：
     ```json
     {
       "active_tab": "chart",
       "active_run_id": "run_20261216_083012_a1b2",
       "instrument_id": "US:QQQ",
       "source_id": "alpaca_us_etf_daily",
       "visible_range": ["2022-02-01", "2022-06-01"],
       "selected_trade_id": "tr_0042_out",
       "brushed_range": ["2022-03-10", "2022-04-28"]
     }
     ```
   - Agent 基于该 `parent_run_id` 衍生出带 `ma200` 过滤的新 `StrategySpec` → 调 `run_backtest` → 调 `compare_runs` → 再把对比结果推回 UI。

### 2.4 研究纪律与实验谱系护栏（Guardrails）
- **单一事实源 Schema 防漂移**：Swift 客户端结构体与 MCP `tools/list` 的 `inputSchema` 严格对齐 `qb-schema` 自动导出的 JSON Schema，避免手工维护两份字段命名。
- **实验演化谱系（Lineage）**：每次 `run_backtest` 记录 `parent_run_id`、`change_note` 与完整策略配方 `spec`，SQLite 自动维护演化树，清晰追溯每一次参数或因子调整带来的边际变化。
- **实战稳健性检验（替代教条式盲测计数）**：通过**样本内 vs 样本外（IS/OOS）衰减对比**、**年化换手率**与**4 档交易成本敏感性测试**检验策略真实容量；当 `signal_lag_bars < 1` 或零摩擦成本时，自动生成 `compliance_warnings` 并在 UI 醒目标示。

### 2.5 研究纪律（M8.1）

MCP 发往引擎的请求统一带 `X-QB-Actor: agent`，并继续带 `X-QB-Agent-Tool` 供界面显示工具活动。研究纪律接口在 HTTP 请求省略 `X-QB-Actor` 时按 human 处理。该头只接受值 `agent`，其他值返回 HTTP 400。它服务于本地单用户工作流，请求方可以伪造该头。

| 操作 | REST | MCP |
|---|---|---|
| 列出课题，可按 `status`、`family` 筛选 | `GET /api/v1/hypotheses` | `list_hypotheses` |
| 创建草稿课题 | `POST /api/v1/hypotheses` | `create_hypothesis` |
| 读取课题、结论、批准记录和关联试验 | `GET /api/v1/hypotheses/{id}` | `get_hypothesis` |
| 归档课题 | `POST /api/v1/hypotheses/{id}/archive` | `archive_hypothesis` |
| 追加研究结论 | `POST /api/v1/hypotheses/{id}/findings` | `create_finding` |
| 人工批准样本外访问 | `POST /api/v1/hypotheses/{id}/oos-grants` | 仅 human HTTP |
| 列出因子评估，可按 `hypothesis_id`、`factor_id` 筛选 | `GET /api/v1/factor-evals` | `list_factor_evals` |
| 读取工作区试验计数 | `GET /api/v1/trials` | `get_trial_counts` |

Agent 提交正式回测、回测预览或因子评估时须提供 `hypothesis_id`。Human 可省略，提供的课题必须存在且未归档。首个成功保存的回测、评估或通过预检的 Sweep 会将课题从 `draft` 转为 `active`。追加 `supported` 或 `rejected` 的 Finding 才能形成结论，`inconclusive` 保持原状态。更改已有结论时，`supersedes` 须指向同一课题下的旧 Finding。归档课题仍可查询历史记录，归档后拒绝新增试验和 Finding。研究对象没有 DELETE 路由。

每个新课题默认有 1 次 agent 样本外访问额度，第 2 次起须人工批准。已有课题保留库中额度。Human 可批准正整数 `delta`，并填写非空的 `reason`。Agent 对批准接口的请求返回 HTTP 403。每次 agent 正式回测或预览显式包含样本外窗口时，引擎在第一次读取样本外面板前，在同个 SQLite 事务中确认剩余额度、扣减一次并向 `oos_accesses` 追加访问记录。额度不足时返回 HTTP 403「需要人工批准」，请求不读取面板。扣款后即使读取、计算或保存失败也不退款。访问日志保留课题、访问类型、窗口、发起方和时间，成功保存的正式运行会在同个保存事务里补上 `run_id`。

预览仅返回内存中的结果，保持原有全局 `oos_access_count` 和课题状态。Human 预览不检查或消耗课题额度。Human 的正式样本外回测仍计入原有的全局访问计数。正式回测的 `actor` 与 `purpose` 随摘要保存，导入回测的 `origin` 继续描述导入来源。

每次成功的因子评估都保存 FactorEval，包含绑定的数据源、标的池、周期、窗口、结果和因子哈希。DSL 表达式折叠空白后取 SHA-256，Artifact 以本次计算读取的原始文件字节取 SHA-256。新保存的 DSL 因子评估将展开 `let` 前的数值和时长字面量个数写入 `param_count`，没有字面量时写入 0。Artifact 因子评估的 `param_count` 在库中为 `NULL`，JSON 省略该键。工作区和同一 `family` 的试验次数均实时统计研究用途的回测，以及关联课题的因子评估，旧回测按 `research` 计入。未关联课题的因子评估属于查看因子，仍保存记录，但不计入试验次数，`trial.counted` 返回 `false`。课题关联的因子从回测信号及因子评估反推。用 `register_factor` 或 `POST /api/v1/factors` 写入 `parent_factor_id` 时，父因子必须已注册，派生链须无环。

Finding 的每个 `run_ids` 和 `eval_ids` 引用都必须存在且归属于该 Finding 的课题。缺失、未关联课题和跨课题引用均返回 HTTP 400。

### 2.6 多重检验校正（M8.4）

通过 `GET /api/v1/runs/{id}/dsr` 或 MCP `get_run_dsr` 读取 `DsrReport`。可选 `segment` 接受 `full`（默认）、`in_sample` 和 `out_of_sample`。无效分段返回 HTTP 400，运行不存在返回 HTTP 404。带证据的运行缺失私有 `replay_inputs` 或冻结输入无效时返回 HTTP 409。读取报告不消耗样本外访问额度。

- 分段先按闭区间选取净值，再用段内相邻净值计算逐 bar 收益，前一点净值不大于零时该期收益为零。`bars` 是实际收益数 \(T\)，因此有 \(k\) 个净值点的分段有 \(k-1\) 个收益（\(k\ge 1\)）。`bar_sharpe` 使用样本标准差，并按运行周期从 `cash_rate_annual` 复利折算逐 bar 无风险利率。年化频率使用运行的市场与周期，原生回测也读取数据源当前登记的频率覆盖值。`kurtosis` 是原始峰度 γ₄，正态分布的值为 3。
- 家族与全局校正分别使用对应范围的研究回测与关联课题的因子评估试验数。`replay` 和 `robustness` 既不增加试验数，也不参与估计方差。家族方差使用同一 `family` 至少两个有效逐 bar 夏普值的正样本方差，每个运行使用自己的分段边界、周期和利率。否则回退到 \(1/(T-1)\)。未关联课题的运行以一次试验计算家族 PSR，全局 DSR 仍使用工作区试验数。
- `effective_dsr` 取家族与全局 DSR 的较小值。样本不足 30、波动率为零或统计量无效时，相关字段在逻辑上为 `null`，JSON 省略对应的可选键，并提供 `reason`。任一 DSR 未定义时也省略 `effective_dsr`。空段或仅一个收益时，未能估计回退方差的 `sharpe_variance` 记为 0。
- 策略报告的 `param_count` 汇总信号因子、过滤器、`select.rule` 的 `when` 与 `order.price`，以及 `overlay`、`scale`、`exit` 规则中的内联 DSL 字面量。DSL 在展开 `let` 前统计数值和时长字面量，支持规则中合法的 `pos.*` 与 `portfolio.*` 表达式。带证据的运行使用冻结的信号因子定义，历史运行使用当前注册的信号因子。Artifact 因子计 0。组合参数计入 `select`、`sizing`、`budget`、`rebalance_config` 的数值和非空窗口字符串，以及规则中的 `exposure`、`units`、`max_units`、`fraction` 和冷却 bar 数等数值叶子。普通字符串和布尔值不计。v1 也计入 `selection` 与 `max_position_weight`。两个及以上信号时，每个信号权重各计 1。子进程策略加计实际传给握手的合并参数键数。[策略蓝图 §7](13-strategy-spec-v2-blueprint.md#7-研究纪律接入)

### 2.7 冻结证据与重放（M8.2）

正式回测和重放在运行目录保存 `evidence.json`，与净值、成交文件同代发布。运行摘要的 `evidence_sha256` 对应该文件的原始字节。证据包含引擎版本、策略及参数哈希、绑定的数据源、按实际读取跨度冻结的标的池、主要面板的逐标 SHA-256，以及实际计算使用的 Artifact 文件哈希。使用 Dataset 时，`datasets` 记录主面板和粗面板实际读取的 Dataset ID 和 Parquet SHA-256。`dataset_coarse_hashes` 记录引用了 Dataset 或事件字段的粗面板哈希。同一次计算的各面板使用固定版本，重放会为新运行保存当次实际读取的版本。历史证据可省略这两个字段。PIT 标的池保存与读取期（含预热）相交的原始成员区间和成员表来源。回测预览仅返回内存结果。

- `GET /api/v1/runs/{id}/evidence` 返回 [RunEvidence](../spec/RunEvidence.schema.json)。运行或历史证据不存在时返回 HTTP 404。已保存摘要哈希的证据丢失或校验失败时返回 HTTP 409。
- `POST /api/v1/runs/{id}/replay` 接收 [ReplayRequest](../spec/ReplayRequest.schema.json)，按原策略、因子定义、窗口、基准和实际执行配置重建数据，并保存父级为原运行的新运行。重放使用新读取的数据，返回 [ReplayResult](../spec/ReplayResult.schema.json)，逐标列出面板差异，比较净值、日收益和摘要指标。证据校验失败或 Artifact 文件发生漂移时返回 HTTP 409。传入 `{"allow_artifact_drift":true}` 可使用仍可读取的新版 Artifact，结果列出发生漂移的因子和警告。
- 子进程运行在 `RunEvidence.subprocess` 保存 [`SubprocessSnapshot`](../spec/SubprocessSnapshot.schema.json)，包括本地 ID、代码与配置 SHA-256、可选代码版本、已排序的依赖清单及其 SHA-256，以及实际使用的合并参数。Python 清单包含解释器版本。重放再次校验工作区信任，并分别比较代码、配置与依赖。漂移默认返回 HTTP 409，列出 `strategy_drift` 中的 `code`、`config` 或 `deps`。HTTP 或 MCP `replay_run` 传入 `allow_strategy_drift: true` 后可重放并在结果中查看漂移和警告。
- REST 与 MCP 的重放均支持独立的 `allow_dataset_drift`，默认值为 `false`。已冻结的 Dataset 发生内容哈希变化时默认返回 HTTP 409。传入 `{"allow_dataset_drift":true}` 可使用完整且仍提供所需字段的新版本，响应在 `drifted_datasets` 中列出相应 ID，并给出警告。Dataset 缺失、损坏或不可读时均返回 HTTP 409。`mismatched_symbols` 汇总主面板与已记录的粗面板中发生哈希变化的标的。
- 数据源快照在适配器参数中识别凭据键。键名按下划线、连字符、点、空格和驼峰边界切分，再转小写。任一词为 `token`、`secret`、`password`、`passwd`、`pwd`、`passphrase`、`credential`、`credentials` 或 `apikey` 时脱敏。单独的 `key`，以及紧邻 `api`、`secret`、`access`、`private`、`auth`、`app`、`client`、`signing`、`encryption` 或 `master` 的后置 `key` 同样脱敏。新运行保留 `primary_key`、`sort_key`、`keyword` 等普通参数。历史证据以明文保存旧规则未覆盖的 `pwd`、`passwd`、`passphrase`、`credential` 等键的值，新规则仅对新运行生效，历史证据保持原样。脱敏值替换为 `"<redacted>"`，顶层参数以键名记录，嵌套参数以 JSON Pointer 记录。重放按证据自身的 `redacted_keys` 从当前同名数据源补回原来列出的参数（包括旧证据中的 `primary_key`），缺失时返回错误。其他配置取自原运行。
- 重放继承原运行的课题，以本次请求的身份保存，并标记 `purpose = replay`。Agent 必须具备原课题，有样本外窗口时在读取行情、Artifact 或 Dataset 内容前原子扣减该课题额度，并记录访问。预检通过数据源声明及 Dataset 元数据校验面板字段，普通请求引用未知字段时返回 HTTP 400 并保留额度。重放计入样本外访问记录，工作区和课题族试验次数保持不变。

摘要的 [execution_assumptions](../spec/ExecutionAssumptionsSummary.schema.json) 提供实际周期、核算模式、成交价、信号延迟、基础费率和执行配置标记。证据保存 [完整执行假设](../spec/ExecutionAssumptionsFull.schema.json)，含账户、融资、冲击、参与率与解析后的市场约束。两处均披露按本次配置及数据触发的已知局限。

### 2.8 参数扫描与滚动前推（M8.3）

| 操作 | REST | MCP |
|---|---|---|
| 提交 [CreateSweepRequest](../spec/CreateSweepRequest.schema.json)，返回 HTTP 202 和 [SweepSummary](../spec/SweepSummary.schema.json) | `POST /api/v1/sweeps` | `create_sweep` |
| 按创建时间从新到旧列出扫描 | `GET /api/v1/sweeps` | `list_sweeps` |
| 读取 [SweepDetail](../spec/SweepDetail.schema.json)，包括组合、统计及可选热力图 | `GET /api/v1/sweeps/{id}` | `get_sweep` |
| 请求取消并返回当前摘要，终态可以重复调用 | `POST /api/v1/sweeps/{id}/cancel` | `cancel_sweep` |

提交的 `base` 使用 [BacktestRequest](../spec/BacktestRequest.schema.json)。两个样本外端点均须为空，半填窗口也返回 HTTP 400。MCP 以 Agent 身份调用，须提供 `base.hypothesis_id`，组合或折数上限为 256。Human 默认上限为 256，可用 `max_combinations` 调整至 1–1000。Human 提供课题时，课题必须存在且未归档。通过预检并保存扫描后，关联课题从 `draft` 转为 `active`。扫描只在样本内运行，样本外额度与访问记录保持原值。

`grid`、`walk_forward`、`stability` 遇到 `base.strategy.subprocess` 均返回 HTTP 400「子进程策略暂不支持 Sweep」。该检查先于扫描落库、子进程启动与样本外扣额。

- `kind.type = "grid"` 对 `axes` 取笛卡尔积。每轴的 `pointer` 是相对 `base.strategy` 的 RFC 6901 JSON Pointer，例如 `/portfolio/select/long/n`。路径须已存在、互不重复，`values` 须非空。引擎先校验组合数，再逐项替换、解析并校验展开的策略。全部组合共用数据源、标的池和周期。首轴索引变化最快，两个轴时以首轴作列、第二轴作行，缺失或未完成单元格为 `null`。
- `kind.type = "walk_forward"` 按共享面板的实际样本内 bar 编号切分，`train_bars`、`test_bars`、`step_bars` 均为正整数。第 `k` 折的训练结束索引（不含）为 `train_bars + k * step_bars`，测试从该索引开始并取 `test_bars` 根 bar。`anchored = true` 时训练从首根样本内 bar 开始，否则训练保留固定长度。行参数的 `train_window` 和 `test_window` 保留原始标签，重采样折同时提供 `train_actual_window` 和 `test_actual_window`。实际终点取末桶排他覆盖终点前 1 毫秒、母窗口终点与下一桶起点的共同限制。日线或周线用 UTC 日期表示可容纳的闭区间，精确端点与 4h 用 UTC 时间戳。子运行及其证据使用实际测试窗口。训练段及更早的历史提供因子输入，策略参数沿用提交值，业绩和成交限定在测试段。
- 重采样末桶仅用实际窗口内的观测按单跑规则确认，Sweep 不借用后桶。末桶不完整时丢弃，剩余不足两根 bar 的折记录失败。单 bar 测试折同样记录失败。失败行无子运行，不计入试验。共享证据冻结实际发生的末桶丢弃，重放时取舍变化返回 HTTP 409。
- 静态校验失败返回 HTTP 400。滚动前推完成静态校验后，经正常缓存加载一次含预热的样本内主面板，在计算因子前核实折数。零折或超限返回 HTTP 400，并报告实际 bar 数和折数，扫描、课题和试验记录保持原值。
- 工作项共享一次主面板读取和哈希，并按周期共享粗周期面板。共享投影覆盖各组合所需字段、额外标的和最长预热跨度。引擎在读取前一起固定主面板和粗周期的 Dataset 版本。每个子运行的证据均绑定共享投影及其 Dataset 版本，包括仅兄弟组合使用的字段。共享 Dataset 漂移默认返回 HTTP 409，`allow_dataset_drift=true` 时重放披露漂移。
- 普通回测、预览和 Sweep 先把 DSL 的整数或时长窗口转换成对应周期的 bar 数，再用数据源年化 bar 数换算成自然日。预热取最长依赖路径，保留历史预热下限。各组合和前推折在共享投影内按单跑预热起点与实际终点截取，`EMA`、`ATR` 等因子从该起点初始化。相同数据、参数与实际窗口的结果与单跑逐位一致。共享子运行冻结切片边界，普通运行仅在超出旧预热范围时冻结新计划。缺省时重放沿用原 400 天及粗周期规则。
- 同一盘中引用在扫描内复用计算结果。默认并发为 CPU 线程数的一半，范围为 1–4，可请求更低值。以 512 MiB 为预算，按面板大小和并发度估算内存开销并逐级降至串行。
- Grid 和滚动前推的成功子运行按 `research` 保存，各计入工作区和关联假设族一次试验。成功子运行均带 `sweep_id`、`combo_index` 和 `evidence_sha256`。共用的读取计划纳入参数哈希，重放时恢复相同的面板投影和预热起点，并使用原先子运行的交易窗口。`GET /api/v1/runs` 默认包含扫描子运行，可用 `sweep_id` 仅选指定扫描，或用 `exclude_sweep_children=true` 排除所有扫描子运行。
- 统计仅使用 `completed` 行中的有限值。对升序排列的 `n` 个值使用 R-7 分位数，在零基位置 `(n-1)*p` 的两侧线性插值。返回样本数、最小值、25% 分位数、中位数、75% 分位数、最大值。
- 单个运行失败会记录行错误，其余组合可继续。有成功项且未取消时扫描结束为 `completed`，全部失败时为 `failed`。引擎受理取消后跳过排队组合，并尝试中止运算中的组合，已经保存的子运行保留。取消处理完成时状态为 `cancelled`。重启时将遗留的 `running` 扫描及其待处理行标为 `failed`，保留已完成的子运行。查询或取消不存在的扫描返回 HTTP 404。

#### 结论稳定性检验

`kind.type = "stability"` 先按市场预设与策略覆盖项解析生效的执行配置，再按以下顺序生成 6 行。每个扰动只改一个维度，所有行使用同一样本内窗口。

| 行键 | 执行配置 |
|---|---|
| `baseline` | 原样执行基准请求 |
| `signal_lag_plus_1` | 生效信号滞后增加一根 bar |
| `fill_price_<口径>`（两行） | 按 `next_open`、`next_close`、`vwap_next` 的顺序选取基准之外的两个口径 |
| `cost_0.5x`、`cost_1.5x` | 生效佣金、滑点、价差及已配置的最低佣金和平方根冲击系数分别乘以 0.5、1.5 |

六行共用一次主面板读取。数据源声明 VWAP 时一并投影，成交价格按普通回测的 VWAP 规则解析。引擎无法应用某项扰动时，该行按扫描的失败行处理。可在 `kind.alternate_sources` 中按顺序指定备选源，每个源额外产生一行 `source_<id>`。ID 须已注册、非空、唯一且不同于基准源。备选源只替换数据源，沿用基准的标的池、执行配置及周期，并须覆盖基准样本内的首末有效 bar。各源单独共享其面板读计划并冻结相应的 Dataset 版本和证据。总组合数仍受 `max_combinations` 限制。

`SweepDetail.stability` 从已保存的组合行和成交序列重建。持仓比较取双方成交 bar 的并集，在每根 bar 依成交顺序用 `weight_after` 更新权重，无新成交的标的延续上次权重，绝对值不超过 `1e-12` 时移除。设 `w[i,s]` 是运行 `i` 对标的 `s` 的权重，`w⁺ = max(w, 0)`，`w⁻ = max(-w, 0)`。每根 bar 的重合度为

```text
Σ_s [min(w⁺[1,s], w⁺[2,s]) + min(w⁻[1,s], w⁻[2,s])]
—————————————————————————————————————————————————
           max(Σ_s |w[1,s]|, Σ_s |w[2,s]|)
```

双方均空仓时该 bar 计 1。并集为空时返回重合度 1、bar 数 0。逐行对并集中各 bar 取均值，基准与自身为 1，基准或该行未完成时重合度为空。报告还给出已完成非基准行重合度的最小值和均值。

夏普比率、CAGR 和最大回撤分别报告基准值、已完成行的最小及最大有限值，以及和基准值的最大绝对差。每个已完成行还给出相对基准的有符号差值，缺少有限基准值时差值为空。Human 和 Agent 的稳定性子运行（含基准）均以 `purpose = robustness` 保存，工作区和假设族的 `total_trials` 及 DSR 家族方差均保持原值。报告在引擎重启后仍可查询。
