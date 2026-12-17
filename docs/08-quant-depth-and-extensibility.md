# 08. 量化专业纵深、全市场性能扩展与开放策略协议

本文定义 `quant-bench` 核心引擎面向实盘级研究深度（M3.5–M4）的账务校准、全市场性能工程与开放策略扩展架构，旨在消除现有声明式策略层的表达力天花板。

---

## 1. 精确组合账务与市场微观约束（M3.5）

### 1.1 非调仓日真实市值漂移（Buy-and-Hold Weight Drift）
修正非调仓日沿用固定目标权重导致“隐式免费每日再平衡”的账务偏差：
- 设第 $t$ 日开盘调仓（或延续持仓）后的实际持仓权重向量为 $w_t$，空仓现金比例为 $c_t = 1 - \sum_i w_{t,i}$（多空模式下按净现金账户核算）。
- 当日各标的全收益率为 $r_{t,i}$，现金日收益率为 $r_{f,t}$，组合当日毛收益率为：
  $$R_{p,t} = \sum_i w_{t,i} r_{t,i} + c_t r_{f,t}$$
- 若 $t+1$ 日**不是**调仓日，则 $t+1$ 日开盘前的自然漂移权重为：
  $$w_{t+1,i}^{-} = \frac{w_{t,i}(1 + r_{t,i})}{1 + R_{p,t}}$$
  此时换手率 $\Delta w = 0$，不产生任何交易与摩擦成本。
- 若 $t+1$ 日**是**调仓日，换手成本严格按目标新权重与**自然漂移后旧权重**之差 $|w_{t+1,i}^{\text{target}} - w_{t+1,i}^{-}|$ 计提。

### 1.2 仓位上限重归一化、杠杆约束与加减仓均价核算
- **上限截断迭代重分配**：当 `max_position_weight` 截断头部标的权重后，自动将溢出权重按原比例迭代重分配给尚未触及上限的入选标的（直至全部入选标的触顶才保留剩余现金）。
- **`allow_leverage` 严格生效**：当 `allow_leverage == false` 时，强制校验并缩放多空总敞口 $\sum_i |w_i| \le 1.0$；开启杠杆时支持配置融券费率（`short_borrow_bps_annual`）与融资利率。
- **停牌与涨跌停微观制度**：
  - 当日标的无有效成交价（停牌 `NaN`）或触及市场涨跌停限制（如 A 股 $\pm 10\% / \pm 20\%$）无法成交时，该标的仓位被动冻结为漂移权重 $w_{t+1,i}^{-}$，其余可交易标的按剩余可用资金重算比例。
  - A 股市场预设支持 T+1 卖出锁仓与 100 股整手取整（配合参考本金规模 `initial_capital`）。
- **动态日历年化与部分平仓盈亏**：
  - 根据市场实际日历或样本跨度动态计算年化因子（美股 `252`、A 股 `242`、数字货币 `365`，或精确按起止自然日 `/ 365.25` 计算 CAGR），并支持无风险利率 $R_f$ 扣减。
  - 持仓采用移动加权平均成本法跟踪每次加仓与部分减仓，每次减仓均记录准确的 `realized_pnl_pct`，使调仓型策略的胜率统计真实有效。

### 1.3 因子评估统计修正与 Parquet 原生加载
- **`cs_zscore` 先去极值后标准化**：截面在池样本先按中位数绝对偏差（$\text{median} \pm 3 \times 1.4826 \times \text{MAD}$）做 Winsorize 去极值，再计算均值与标准差。
- **重叠收益 ICIR 自相关修正**：当预测期 $h > 1$ 日时，提供 Newey-West 滞后 $h-1$ 阶协方差修正后的 IC t-stat 与年化 ICIR，并支持按调仓周期 $h$ 对齐分层组合净值。
- **Artifact 原生双格式**：`FactorSource::Artifact` 根据文件扩展名（或 Magic Bytes）自动走 Arrow Parquet 列式读取器或 CSV 读取器。
- **日内时区透传**：`ChartBundle` 携带数据源 `timezone` 字段，前端 `Intl.DateTimeFormat` 按数据源声明时区渲染所有日内时间轴。

---

## 2. 全市场（5000 股 × 10 年 `< 400ms`）性能工程（M4）

1. **DSL 标量广播与公共子表达式消除（CSE）**：
   - 求值器内部值类型升级为 `enum Value { Scalar(f64), Panel(Arc<Vec<f64>>) }`，消除常数节点分配 100 MB 面板的内存浪费；
   - 求值前对规范化 AST 子树做哈希去重（CSE），重复出现的子表达式（如通道上下轨共用的滚动极值）单次求值零拷贝复用。
2. **$O(T \cdot N)$ 行主序流式滑窗算子**：
   - 针对 `[T × N]` 行主序内存布局，将 `ts_mean / ts_sum / ts_std / ts_min / ts_max` 从按列跨步长 $O(T \cdot N \cdot W)$ 双重循环重构为按时间行顺序扫描的流式滑窗（维护长度为 $N$ 的滚动累加向量或单调双端队列），消除 L1 Cache Miss 与矩阵转置拷贝。
3. **延迟格式化 `trigger_reasons`**：
   - 回测循环中不再预分配 `T × N` 的 `String` 二维数组，仅在 `record_trades && dw.abs() > 1e-4` 命中的实际成交点现场读取当日排名与因子值生成解释文本。
4. **Parquet 谓词下推与运行产物列式落盘**：
   - `StandardAdapter` 利用 Parquet Footer RowGroup 统计量跳过无关时间区间并缓存轻量标的索引；
   - `qb-store` 将大体积 `equity.parquet` 与 `trades.parquet` 落盘到 `.quant-bench/runs/<run_id>/`，SQLite 仅存轻量索引元数据并升级读写分离连接池。
5. **因子求值 LRU 缓存**：按 `(source_id, universe_id, window, factor_hash)` 缓存已计算的因子面板，K 线切换标的查看截面因子副图时零重算。

---

## 3. 股票多因子纵深与开放策略协议（打破开发天花板）

### 3.1 分类字段与截面中性化算子
- 适配器与 `MarketPanel` 支持字符串/字典编码分类列（Categorical Fields，如申万/GICS 行业 `sector`、`industry`）。
- DSL 新增截面分组与正交化算子：
  - `group_demean(x, group)` / `group_zscore(x, group)` / `group_rank(x, group)`：行业内中性化与行业内排名；
  - `cs_neutralize(y, x1, x2, ...)`：当日截面多元 OLS 回归取残差（如一行表达式同时剔除对数市值 `log(mcap)` 与行业哑变量暴露）。
- DSL 支持 `let name = expr; body` 局部变量绑定与工作区级自定义函数宏（`[macros]`）。

### 3.2 内置组合构建增强（免写脚本覆盖 80% 实战规则）
> 已由 [09](09-agent-native-research-coverage.md) §4.1 分阶段 StrategySpec 取代。

在声明式 `PortfolioConfig` 中渐进扩充高频实战原语：
- **换手缓冲区（Rank Buffer）**：`TopNBuffer { entry_n: 5, keep_n: 15 }`（进前 5 买入，跌出前 15 才卖出，大幅降低边界噪音换手）；
- **单票/组合风控与择时 Overlay**：支持引用一个时序过滤表达式（如大盘 `close > ts_mean(close, 200)`）动态调节组合总仓位上限，以及单票移动回撤止损。

### 3.3 开放策略子进程协议（Strategy Subprocess over Arrow IPC）
> 协议改为逐调仓日回调，见 [09](09-agent-native-research-coverage.md) §4.2。

为了支持任意复杂的机器学习动态组合优化（MVO、风险平价、非线性状态机、配对套利）而不强迫用户放弃引擎的统一撮合、成本压力测试与 K 线复盘，复刻 `qb-adapter-sdk` 的成功模式，开放**跨语言策略子进程协议**：

```text
  quant-bench-engine (Rust)                       外部策略进程 (Python / Rust / C++)
  ─────────────────────────                       ──────────────────────────────────
  1. 加载对齐面板 & 计算所需因子矩阵
  2. Arrow IPC 流推送 (symbol, ts, close, vol, factors...) ──► 3. 执行任意自定义优化器 / 状态机
                                                                  (cvxpy / PyTorch / 自定义风控)
  5. 统一执行 T+1 漂移撮合、停牌约束、           ◄── 4. Arrow IPC 流返回 (symbol, ts, target_weight, reason?)
     4 档成本敏感性、绩效归因与 K 线买卖点落库
```

同时提供百行级零重依赖 **Python Adapter & Strategy SDK（`quant-bench-py`）**，让习惯 Python 生态的研究员既能用 20 行 Python 接入私有数据源（`.h5 / .pkl / DuckDB`），也能用 30 行 Python 编写任意复杂组合优化器，彻底解除平台对策略研发的任何束缚。
