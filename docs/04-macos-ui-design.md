# 04. macOS 原生 UI（Liquid Glass）与 K 线桥接设计

本文定义 `quant-bench` 的 macOS 原生应用（SwiftUI, macOS 26+）信息架构、视觉语言、以及 TradingView Lightweight Charts 离线桥接协议。

---

## 1. 视觉与交互定位

- **目标平台**：macOS 26+（原生 Liquid Glass 设计语言）。
- **设计原则**：
  - **让系统组件干活**：导航栏、侧边栏（`NavigationSplitView`）、顶部工具栏、悬浮控制条、右侧 Inspector 全部采用原生 SwiftUI + `.glassEffect()` / `GlassEffectContainer`，避免手写花哨自定义皮肤。
  - **高信息密度但不拥挤**：默认深色金融研究主题（兼容浅色模式），等宽数字字体（`.monospacedDigit()`），红绿/青红涨跌色可一键切换（美股绿涨红跌 / A股红涨绿跌）。
  - **键盘优先**：`⌘K` 命令面板快速跳标的/策略/因子，`⌘1–5` 切视图，`←/→` 逐笔步进交易记录并自动联动 K 线居中。

---

## 2. 整体布局（三栏结构）

```text
┌───────────────┬─────────────────────────────────────────┬──────────────────────┐
│  Liquid Glass │  Top Glass Toolbar                      │  Floating Inspector  │
│  Sidebar      │  [Workspace] [Dataset] [OOS Guard 徽章]  │  (可折叠 ⌘⌥I)         │
│               ├─────────────────────────────────────────┤                      │
│  • Overview   │                                         │  • 选中项详情         │
│  • Factors    │                                         │  • 因子权重滑块 / 参数 │
│  • Strategies │              Main Canvas                │  • 交易触发原因       │
│  • Chart      │   (Swift Charts 或 TV Lightweight K线)  │  • Agent 批注列表     │
│  • Lineage    │                                         │  • 成本敏感性迷你表   │
│               │                                         │                      │
│  ───────────  │                                         │                      │
│  Live Agent   │                                         │                      │
│  Status Pill  │                                         │                      │
└───────────────┴─────────────────────────────────────────┴──────────────────────┘
```

左下角常驻一颗 **Agent Status Pill**（玻璃胶囊）：显示当前是否有 Agent 正在连接/跑回测，点击可查看最近的 MCP 操作日志或一键锁定“禁止 Agent 接管当前视口”（只读跟随开关）。

---

## 3. 五大核心视图

### 3.1 Overview（工作台总览）
- 当前 Workspace 摘要（数据集规模、因子数、策略运行数、最近一次运行结论）。
- **Top 策略净值叠加图**（`Swift Charts`）：支持勾选多个 `BacktestRun` 与 `Benchmark` 同框对比，并自动用半透明底色标出 **IS（样本内）** 与 **OOS（样本外）** 边界线。

### 3.2 Factors（因子实验室）
- 左侧/主表：原生 SwiftUI `Table`，支持按 `RankIC`、`ICIR`、`多空年化`、`换手率`、`类别` 排序筛选。
- 下方/右侧联动详情（`Swift Charts`）：
  - **5 分位 / 10 分位累计净值曲线**（单调性一眼可见）
  - **滚动 IC 时序柱状图**
  - **因子相关性热力图**（选中多个因子检查冗余）
- 顶部「+ 组合选中因子」按钮：一键把勾选的因子带入策略构建面板。

### 3.3 Strategies & Runs（策略与回测对比）
- 策略运行列表：显示 `CAGR`、`Sharpe`、`MaxDD`、`OOS Sharpe`、`Benchmark 差值`、`样本外查看次数`、`证据结论徽章`。
- **交互式组合面板（Phase 2）**：在 Inspector 中调整因子权重、调仓频率、Top-N 持仓数、滑点 bps，点击「Run」毫秒级调用 Rust 引擎生成新 `BacktestRun` 并实时叠加到对比图上。
- 详情区包含：**净值 + 回撤联动图**、**分年收益对比表**、**成本敏感性折线图**。

### 3.4 Chart & Replay（K 线与买卖点复盘）
- **主图（离线 WKWebView + TradingView Lightweight Charts）**：
  - 蜡烛图 + 成交量副图。
  - **买卖点 Markers**：绿色向上箭头（买入）、红色向下箭头（卖出），悬停/点击显示成交价、仓位变化、单笔盈亏和触发原因。
  - **指标与持仓叠加**：可选叠加策略用到的均线/通道线，以及底部浅色背景条标出“持仓区间”。
  - **Agent 批注气泡**：Agent 通过 `add_annotation` 写入的分析卡片直接锚定在对应日期上。
- **副图（时间轴严格同步）**：
  - 可切换显示该标的的 **合成信号分数 / 单个因子值 / 策略持仓权重**。
- **底部交易明细表**：
  - 点击任意一笔交易，K 线平滑滚动并缩放到该笔交易的前后窗口；反过来点击 K 线上的 Marker，交易表自动高亮对应行。

### 3.5 Lineage（实验谱系树）
- 可视化展示策略从 `parent_run_id` 一步步演化的有向树（节点显示 OOS Sharpe 与结论颜色，边显示参数/因子 diff）。
- 清晰标注哪些节点是由人类手动跑的、哪些是由 Agent 自动探索的，以及对应的 OOS 窥视计数。

---

## 4. TradingView Lightweight Charts 桥接协议

为了保证 100% 离线、零闪烁和透明背景融入 macOS 窗口：

- **资源打包**：将 `lightweight-charts.standalone.production.js` 和 `chart.html` 打包在 App Bundle `Resources/ChartWeb/` 中，`WKWebView` 开启透明背景（`drawsBackground = false`）并随系统暗黑/浅色主题动态切换配色。
- **Swift → JS 调用接口**：
  - `window.qbChart.setCandles(candlesJson)`
  - `window.qbChart.setMarkers(markersJson)`
  - `window.qbChart.setSubSeries(seriesJson)`（因子值 / 权重 / 通道线）
  - `window.qbChart.setAnnotations(annotationsJson)`
  - `window.qbChart.focusRange(fromDate, toDate, highlightMarkerId)`
  - `window.qbChart.setTheme("dark" | "light", colorScheme)`
- **JS → Swift 回调（`WKScriptMessageHandler`）**：
  - `onVisibleRangeChanged({ from, to })` → 节流 300ms 后同步给 Rust Engine 的 `UIContext`。
  - `onMarkerSelected({ tradeId, time })` → 高亮右侧 Inspector 交易详情并同步 `UIContext`。
  - `onRangeBrushed({ from, to })` → 用户按住 `⇧` 框选一段 K 线区间后，同步 `brushed_range` 给 `UIContext`，方便直接让 Agent 分析该区间。
