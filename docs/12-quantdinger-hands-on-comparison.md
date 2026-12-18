# 12. QuantDinger 实测对照

本文记录在本机实际部署 QuantDinger、用同一批研究任务与 `quant-bench` 对照的结果（2026-12-18）。目的是用事实回答：QuantDinger 能否替代本项目服务 alpha-usmart 的研究流程。项目背景见 [10](10-open-source-landscape.md) §1.7，定位讨论见 [11](11-agent-native-criteria-and-research-gaps.md)。

---

## 1. 环境

| | QuantDinger | quant-bench |
|---|---|---|
| 版本 | v7.0.5（GHCR 官方预构建镜像，Docker Compose，16 个容器） | 引擎 0.2.0（release 构建） |
| 运行方式 | 本机 `127.0.0.1`；实盘开关（`LIVE_TRADING_ENABLED`、`AGENT_LIVE_TRADING_ENABLED`）均关闭 | 独立测试引擎（端口 17399），使用全局注册表副本与空工作区，不触碰 alpha-usmart |
| Agent 接入 | Agent 令牌：`R` / `W` / `B` 权限，仅模拟盘，7 天有效 | REST API |
| 数据 | 平台内置行情路由 | alpha-usmart 本地数据（`alpaca_us_etf_daily`、`massive_us_daily`、`sp500_pit`） |

## 2. 数据

| 项目 | QuantDinger | quant-bench |
|---|---|---|
| 美股来源 | yfinance + Finnhub；无本地数据接入入口 | 本地 Massive / Alpaca 数据，经适配器接入 |
| 美股日线深度 | SPY 最早 2021-06-28（约 1376 根） | ETF 自 2016 年起 |
| 分钟线 | 1 分钟线仅最近 5 个交易日 | 1 分钟、5 分钟全量历史 |
| 基本面 | 未配置 Finnhub 密钥时 AAPL 任意日期均不可用；2019 年时点数据不可用 | SEC 时点基本面 |
| S&P 500 成分 | 503 只，`source_version = bundled:2026-10-24`，`valid_from` 一律为 `2023-01-01`；查询 2020 年成分返回空 | 逐日成员掩码 |

**关键问题**：QuantDinger 的 S&P 500「时点成分」实为当前成分表回标到 2023-01-01，因子检验结果却标注 `pointInTimeUniverseApplied: true`。这会引入幸存者偏差，且标注具有误导性。

## 3. 因子检验

任务：S&P 500，2023-01-03 至 2026-12-10，5 日持有期，5 分组。

| | QuantDinger | quant-bench |
|---|---|---|
| 因子 | Alpha158 ROC5（反向）/ ROC20 / ROC60、momentum、cci、amihud_illiquidity、volume_zscore（反向）、Alpha158 CNTP20，共 8 个 | `-ts_ret(close,5)`、`ts_ret(close,20)`、`ts_ret(close,60)` |
| 耗时 | 3 分 41 秒（8 个因子；大部分为联网拉取 490 只股票数据） | 每个约 0.1 秒 |
| 样本 | 197 个不重叠观测，训练 137 / 检验 60 | 983 个交易日的逐日 IC |
| 方法 | 训练 / 检验切分，Benjamini-Hochberg 校正，生命周期分类（dead / candidate 等） | 逐日 IC、RankIC、ICIR、分层年化 |

结果：

- **两边一致**：2023 年以来，S&P 500 上这组动量 / 反转因子基本没有预测力。quant-bench：ROC5 RankIC 0.012（RankICIR 0.07），ROC20 −0.007，ROC60 −0.007。QuantDinger：8 个因子 q 值均为 1.0，无一通过 BH 校正。
- **分类逻辑存疑**：QuantDinger 将 ROC5 排第一并标为 `candidate`，而其检验段多空净收益为 −14.6%、q 值为 1.0。
- **重复因子**：`momentum` 与 `qlib:alpha158:roc60` 的统计量完全相同，未被提示。

## 4. 策略回测：同一规则，结论不同

规则：两边共有的 18 只 ETF（AGG、EEM、EFA、GLD、IEF、IWM、LQD、QQQ、SPY、TLT、XLE、XLF、XLI、XLK、XLP、XLU、XLV、XLY），每周一按 60 日收益率选前 5 只等权持有，佣金 5bp、滑点 5bp，2023-01-03 至 2026-12-10。

- QuantDinger：Strategy API V2 Python 源码，`run_weekly(rebalance, weekday=1)` + `order_target_percent`。
- quant-bench：DSL 因子 `ts_ret(close, 60)` + `top_n = 5`、`equal`、`weekly_mon`。

| | QuantDinger | quant-bench |
|---|---|---|
| 年化 | 3.1% | 6.9% |
| 夏普 | 0.33 | 0.56 |
| 最大回撤 | −21.1% | −17.6% |
| 耗时 | 排队约 2 分 14 秒，计算 7 秒 | 0.13 秒 |

持仓对比（QuantDinger 的 199 个持仓快照日）：每周持仓完全一致的仅 63 个（32%），平均 Jaccard 重合度 0.75。首个调仓日即不同：QuantDinger 选 EFA / XLE / XLI / XLP / XLV，quant-bench 选 EFA / XLF / XLI / XLP / XLU。

差异来源：

| # | 差异 | QuantDinger | quant-bench |
|---|---|---|---|
| 1 | 信号与成交时点 | 上一根完成的日线（周五收盘）出信号，周一开盘成交（`scheduled_current_open`） | 周一收盘出信号，滞后 1 根，周二开盘成交 |
| 2 | 信号价格口径 | 含分红的复权价（`point_in_time_adjusted_signals`） | 仅拆股调整（`adjustment = "split"`） |
| 3 | 分红 | 记为应收 5,371 美元，因缺付款日未入账（`gross_receivable_until_known_payment_date`） | 不计分红 |

两个引擎都没有错到离谱，但同一规则得到不同的研究结论。这是 [11](11-agent-native-criteria-and-research-gaps.md) §2.7 所述「实现风险」与 §3.6「结论稳定性」的一个实测案例。第 3 项同时暴露了 quant-bench 的真实缺口：债券 ETF（AGG、IEF、LQD、TLT）每年少计数个百分点的收益。

## 5. 研究纪律与 Agent 接口

### 5.1 QuantDinger 做得更好的地方
- **冻结证据**：每次回测保存源码哈希、参数、设置，以及每个标的的数据内容哈希与快照编号（`/backtest/runs/{id}/evidence`）。
- **执行假设显式披露**：成交规则、复权口径、分红政策、费用模型逐项写明，并主动列出局限（如「历史交易规则可能使用当前规则表」）。
- **Agent 接口规范**：
  - 所有写操作必须携带 `Idempotency-Key`；
  - 编译 → 保存 → 回测的固定流程，编译错误附修复提示；
  - `capabilities` 接口声明可用能力与预算；
  - 任务进度可经 SSE 推送；
  - 令牌权限分级、审计日志、模拟盘限制。

### 5.2 与本项目设想不同的地方
- **试验计数只存在于单次「策略进化」任务内**（`strategy_evolution/engine.py`）。普通回测与批量回测不计数，Agent 可无限次调参重跑，没有跨任务、跨会话的累计约束。
- **策略为 Python 代码**：表达力强，但每次需编译、排队，单次回测为分钟级；quant-bench 为毫秒级。这决定了 Agent 在固定时间内可执行的试验数量。

## 6. 结论

1. **QuantDinger 解决的是「交易」，本项目解决的是「研究」。** 它在券商对接、实盘、风控、部署上远超本项目；但研究所需的长历史、本地私有数据、真正的时点成分、分钟线历史，它均不具备。对 alpha-usmart 的研究流程，它无法替代本项目。
2. **速度相差三到四个数量级。** Agent 研究依赖大量试验，分钟级与毫秒级引擎支撑的研究方式不同。
3. **跨会话研究账本、跨引擎结论稳定性**仍是本项目独有的方向。

## 7. 由此产生的待办

已写入 [05](05-roadmap.md)：分红进入 M5.7，其余三项进入 M8。

| 待办 | 来源 | 对应 |
|---|---|---|
| 每次运行记录数据快照内容哈希，形成冻结证据 | §5.1 | [09](09-agent-native-research-coverage.md) §5 第 4 条 |
| 支持分红与总回报口径（数据源声明 + 账务入账） | §4 第 3 项 | [06](06-data-model.md) |
| 在运行结果中显式披露执行假设与已知局限 | §5.1 | [09](09-agent-native-research-coverage.md) §5 |
| 跨引擎对照作为结论稳定性检验的案例与测试 | §4 | [11](11-agent-native-criteria-and-research-gaps.md) §3.6 |
