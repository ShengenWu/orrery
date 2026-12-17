# 10. 开源量化框架调研与借鉴

本文梳理 GitHub 上与 `quant-bench` 相关的开源量化框架（调研时间 2026-12），归纳它们做什么、怎么做、有什么特色，并列出对本项目的具体借鉴与差异定位。设计取舍以 [09](09-agent-native-research-coverage.md) 为准。

> 各项目的星标、版本号与 2026 年发布动态只依据搜索摘要核对，未逐个打开仓库确认。

---

## 1. 六类框架

### 1.1 因子研究平台：Qlib（微软）
- **做法**：表达式引擎 + `DataHandler` 数据处理层 + 模型库（GBDT、深度时序模型）+ 工作流管理器接入 MLflow 记录实验。
- **特色**：内置 `Alpha158` / `Alpha360` 因子集，已成为事实上的对照基准。
- **现状**：官方数据集因合规原因下线，改由社区数据源替代；是 RD-Agent(Q) 的底层回测平台。

### 1.2 声明式因子管线：Zipline-reloaded（Quantopian 遗产）
- **做法**：Pipeline API 把每日截面计算分为三种类型：`Factor`（数值）、`Filter`（布尔）、`Classifier`（分类）。
- **特色**：最贴合截面因子研究的写法；筛选、排序、分组在类型层面区分清楚。
- **局限**：只做回测，不支持实盘；社区维护。

### 1.3 向量化批量回测：vectorbt / vectorbt Pro
- **做法**：NumPy + Numba；参数以数组广播，一次计算覆盖成百上千组参数。
- **特色**：参数扫描速度比事件驱动框架快一个数量级。
- **局限**：Pro 版收费且非开源许可；难以表达复杂的路径依赖与真实撮合。

### 1.4 事件驱动、回测与实盘同构：LEAN / NautilusTrader / backtrader
- **LEAN**（QuantConnect，C#）：策略框架固定为五段——选标的（Universe Selection）→ 出信号（Alpha）→ 组合构建（Portfolio Construction）→ 风控（Risk Management）→ 执行（Execution）。分钟级多年数据的长回测表现稳定。
- **NautilusTrader**：Rust 核心提供确定性事件驱动运行时，Python 作为控制层（PyO3）；回测与实盘共用同一架构与时间模型，策略无需改写即可上线；Rust 原生 v2 运行时仍在推进中。
- **backtrader**：经典 Python 事件驱动框架，生态广，但维护基本停滞。

### 1.5 组合构建与稳健性：skfolio / Riskfolio-Lib / PyPortfolioOpt
- **做法**：沿用 scikit-learn 的估计器接口，优化器可以直接放进 `GridSearchCV`、`cross_val_predict`。
- **特色**（skfolio）：
  - `WalkForward` 按训练 / 测试长度切分，并支持 `purged_size` 处理执行滞后；
  - 组合式清洗交叉验证（CPCV）通过清洗（purging）与禁区（embargo）处理时序依赖，生成多条样本外路径，结果是一组组合而不是一条净值。

### 1.6 Agent 自动研究
| 项目 | 做法 | 特色 |
|---|---|---|
| **RD-Agent(Q)**（微软，NeurIPS 2025） | 研究阶段提出假设并拆成任务 → 开发阶段（Co-STEER）写代码 → 回测 → 反馈 | 多臂老虎机调度下一步研究方向；因子与模型联合优化 |
| **QuantaAlpha**（2026） | 每次挖掘视为一条轨迹，对因子做变异与交叉 | 进化式因子挖掘 |
| **FactorMiner**（2026） | 带技能与经验记忆的自演化 Agent | 维护开放因子库，复用过往经验 |
| **AlphaAgent**（2026） | 受控自演化 | 从随机生成转向反馈驱动的演化 |
| **QRAFTI**（2026） | 多个专门 Agent 把自然语言研究请求翻译成显式的多步计算 | 面向实证资产定价研究 |
| **TradingAgents**（Tauric Research） | 分析师、多空研究员、交易员、风控等角色辩论后给出交易决策 | 是决策框架，不是研究工具 |

### 1.7 综合 AI 交易平台：QuantDinger
- **定位**：开源、自托管、本地优先的「AI 交易操作系统」，覆盖研究、Python 策略、回测、模拟盘到实盘；Apache-2.0；主仓库 OpenByteInc/QuantDinger（约 1.45 万星）。另提供托管 SaaS 与专业服务。
- **技术栈**：Python 3.12 + Flask + Celery；PostgreSQL、两个 Redis（任务与缓存）、Kafka；Vue 网页端与移动端为独立仓库；Docker Compose 部署，带 Prometheus / Grafana。API、交易、策略调度、审计、回测各为独立进程，回测进程每个任务后回收子进程。
- **策略**：基于 Strategy API V2 的 Python 代码，在网页编辑器中粘贴；不受信任的代码在沙盒子进程中执行（语法树白名单 + Linux seccomp / Landlock），隔离无法启用时拒绝执行。
- **因子实验室**：在时点正确的面板上对比最多 40 个因子（技术、基本面、TA-Lib、Qlib）；按时间顺序留出样本、样本外 IC 保留率、**Benjamini-Hochberg 错误发现率控制**、计入成本的打分、因子生命周期标签。
- **策略进化**：随机 / 网格 / TPE 参数搜索；按 K 线根数滚动前推，最后保留盲测样本；**PBO、Deflated Sharpe、分块 bootstrap 蒙特卡洛、成本压力测试**，综合打分并自动淘汰。
- **Agent 网关**：`/api/agent/v1` + MCP + `qd` 命令行。令牌哈希存储、按权限分级、限流、审计日志；Agent 默认只能模拟下单，实盘需令牌（`paper_only=false`）与服务器开关同时放行，服务器开关默认开启。MCP 不接触券商凭据。
- **市场**：加密货币 6 家交易所；IBKR、Alpaca、老虎、Webull 等券商；yfinance、AkShare 数据；只出信号、不连券商的虚拟账户。
- **未说明**：回测是事件驱动还是向量化、是否支持多标的截面组合回测、MCP 工具清单。

## 2. 给 Agent 用的接口

| 项目 | 形态 | 特色 |
|---|---|---|
| QuantConnect MCP | 官方远程 MCP 服务 + 开源 `mcp-server` | 让 Agent 直接使用云端数据、回测与实盘基础设施 |
| openbb-mcp-server | OpenBB ODP 的 REST 接口转 MCP | 工具按需发现：Agent 只激活需要的工具，初始工具列表很短 |
| backtester-mcp | NumPy + Numba 向量化回测 + MCP | 自动计算回测过拟合概率（PBO） |
| manifoldbt-mcp | Rust 回测引擎的 MCP 封装 | — |
| pineforge-backtest-mcp | Docker 中本地运行 Pine Script 回测 | — |

## 3. 国内框架

- **vnpy 4.0**：新增 `vnpy.alpha` 模块，包括表达式引擎、内置 Alpha158（源自 Qlib）、Lasso / LightGBM / MLP 统一模型接口、截面与时序两类策略，以及整合数据、训练、信号、回测的 `lab` 流程。本质是把 Qlib 的研究流程接到实盘框架上。

## 4. 对 quant-bench 的借鉴

| # | 借鉴来源 | 落地方式 | 对应 |
|---|---|---|---|
| 1 | LEAN 五段式 | 六阶段 StrategySpec 的边界与命名参考 LEAN；风控（`overlay` / `exit`）与执行分开 | 09 §4.1 |
| 2 | Zipline 三种类型 | DSL 引入布尔（Filter）与分类（Classifier）类型，作为筛选链与 `group_*` 算子的统一基础 | 09 §4.1、08 §3.1 |
| 3 | Qlib / vnpy 的 Alpha158 | 内置 Alpha158，作为跨平台对照基准 | — |
| 4 | vectorbt 参数广播 | `Sweep` 一次计算覆盖 N 组参数，而不是串行跑 N 次回测 | 09 §6 |
| 5 | skfolio、backtester-mcp | 滚动前推 + CPCV 生成多条样本外路径，配合 PBO 与 Deflated Sharpe | 09 §6 |
| 6 | OpenBB MCP 工具发现 | MCP 工具按需展开，控制 Agent 初始上下文 | 09 §5 |
| 7 | RD-Agent、FactorMiner 的研究循环与经验记忆 | 不内置循环；把假设、试验、结论落进对象模型，供任意编程 Agent 运行此类循环 | 09 §6 |
| 8 | NautilusTrader 的确定性与同构 | 回测可重放；模拟盘与回测共用撮合与账务 | 09 §7 |
| 9 | QuantDinger 的 Agent 网关 | 令牌按权限分级 + 审计日志，作为「只有人能执行的动作」的落地方式 | 11 §1 第 3 条 |
| 10 | QuantDinger 的沙盒 | Python 桥执行不受信任代码时采用进程隔离，隔离无法启用即拒绝执行 | 09 §4.3 |
| 11 | QuantDinger 的回测进程回收与虚拟账户 | 回测进程按任务回收；只出信号的虚拟账户作为模拟盘的最小形态 | 09 §7 |

## 5. 差异定位

现有项目各自覆盖一部分：

- Qlib、RD-Agent 有研究循环，但没有给人核对的界面，也没有研究纪律约束；
- QuantConnect 有完整平台与 MCP，但是云端闭源服务，重心在实盘；
- 各类回测 MCP 只是单个函数调用，没有对象模型与谱系；
- **QuantDinger 已同时具备 Agent 网关与成套的反过拟合检验**（BH 错误发现率、PBO、Deflated Sharpe、滚动前推与盲测样本）。因此「有研究纪律 + 有 Agent 接口」本身不再构成差异。

与 QuantDinger 的区别：

| 维度 | QuantDinger | quant-bench |
|---|---|---|
| 重心 | 交易操作系统，研究服务于实盘 | 研究台，交易不是重点 |
| 研究纪律的形态 | 单次检验工具：在一次因子实验或一次进化内做 FDR / PBO | 跨会话研究账本：统计全部 Agent、全部会话的累计试验，在线 FDR |
| 人工审批的对象 | 资金风险（实盘开关） | 研究可信度（样本外解锁、结论标为「成立」） |
| 研究对象 | 策略代码与回测结果 | 假设、运行、扫描、结论，带谱系 |
| 策略表达 | 沙盒中的 Python 代码 | 分阶段声明式配置 + 子进程逃生通道 |
| 部署 | 多服务、数据库、SaaS | 单个 Rust 引擎 + macOS 原生 App |
| 人的界面 | 功能齐全的网页控制台 | 只放事实的核对界面，与 Agent 共享注意力 |

收窄后的定位：**跨会话、跨 Agent 的在线 FDR 研究账本**；**由人审批研究可信度**；**以结论为单位的核对界面**；**选题泄露审计与零假设市场基准**（见 [11](11-agent-native-criteria-and-research-gaps.md) §3）。

## 6. 参考链接

- Qlib：<https://github.com/microsoft/qlib>
- RD-Agent(Q)：<https://arxiv.org/abs/2505.15155>，代码 <https://github.com/microsoft/RD-Agent>
- QuantaAlpha：<https://arxiv.org/abs/2602.07085>
- FactorMiner：<https://arxiv.org/abs/2602.14670>
- QRAFTI：<https://arxiv.org/abs/2604.18500>
- TradingAgents：<https://github.com/TauricResearch/TradingAgents>
- NautilusTrader：<https://pypi.org/project/nautilus_trader/>
- skfolio：<https://skfolio.org/user_guide/model_selection.html>
- QuantConnect MCP：<https://www.quantconnect.com/mcp>
- openbb-mcp-server：<https://pypi.org/project/openbb-mcp-server/>
- backtester-mcp：<https://lobehub.com/mcp/bcosm-backtester-mcp>
- manifoldbt-mcp：<https://pypi.org/project/manifoldbt-mcp/>
- vnpy：<https://github.com/vnpy/vnpy>
- QuantDinger：<https://github.com/OpenByteInc/QuantDinger>
