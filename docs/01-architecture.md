# 01. 系统架构设计

本文定义 `quant-bench` 的总体架构、模块边界、进程模型与技术选型决策。

---

## 1. 设计原则

1. **Contract-First（契约先行）**
   UI、Agent、外部计算脚本不直接耦合内部实现，所有交互均通过强类型契约（JSON Schema + Parquet 表规范）完成。`quant-bench` 的前端壳子与 Agent 协议可独立复用，替换后端引擎只需实现同一契约。
2. **Agent 与人类平等（Agent-Native）**
   不是“先做 UI，再补几个脚本接口”，而是 UI 和 Agent 共享同一套控制面（Control Plane）与共享视口状态（Shared Viewport）。
3. **热路径用 Rust，探索态兼容 Python**
   高频交互路径（因子 DSL 求值、截面排序、组合回测、K 线与指标聚合、API/WS 服务）全部由 Rust 承担，确保毫秒到百毫秒级响应；重型机器学习与自定义研究（LightGBM、GP、另类数据清洗）允许由 Python 产出标准 Parquet 信号并注册进引擎。
4. **本地优先（Local-First）**
   数据、回测记录、实验谱系全部落在用户本地工作区目录（Workspace），无云端依赖；K 线引擎离线打包在 App 内，断网也可完整复盘。

---

## 2. 三层架构

```text
+-------------------------------------------------------------------+
| Layer 3: Clients (平等客户端)                                       |
|  - macOS Native App (SwiftUI + Liquid Glass + TV Lightweight)     |
|  - AI Agents via MCP Server (stdio / HTTP)                        |
|  - CLI (`qb`) & 自动化脚本                                          |
+-------------------------------------------------------------------+
                                 |
                  HTTP / WebSocket / MCP (JSON Schema)
                                 |
+-------------------------------------------------------------------+
| Layer 2: Control Plane & Core Engine (`quant-bench-engine`, Rust) |
|  - Contract Router: REST API + WS Event Bus + MCP Bridge          |
|  - UI State Store: Shared Viewport Context & UI Command Queue     |
|  - Data Catalog: Parquet / CSV 面板索引与内存缓存                   |
|  - Factor Engine: 声明式 DSL 求值 + 外部物化信号加载                |
|  - Backtest Engine: T+1 强制纪律回测器 + 成本敏感性 + 绩效归因       |
|  - Lineage Store: SQLite 元数据（实验树、参数 diff、OOS 访问计数）   |
+-------------------------------------------------------------------+
                                 |
                    Arrow / Parquet / Workspace Files
                                 |
+-------------------------------------------------------------------+
| Layer 1: Workspace & External Producers (可插拔数据与研究层)        |
|  - 行情与基本面数据 (Parquet / CSV)                                |
|  - 外部因子产物 (Python / LightGBM / GP 输出的信号 Parquet)         |
|  - 历史研究归档导入 (如已有 research/ 目录)                         |
+-------------------------------------------------------------------+
```

---

## 3. 进程与运行模型

### 3.1 单二进制 Daemon 模式
- `quant-bench-engine` 编译为单个 Rust 可执行文件，监听本地回环地址 `127.0.0.1:<port>`（默认动态分配或固定 `17321`，写入 `<workspace>/.quant-bench/daemon.json` 供 CLI/MCP/App 自动发现）。
- **拉起方式**：
  - 打开 macOS App 时，App 自动检测当前 Workspace 是否已有运行中的 Engine；若无，则以子进程方式拉起，并在退出时按策略优雅关闭或驻留。
  - 纯命令行 / Agent 使用时，通过 `qb serve` 或 MCP server 自动拉起同一个 Engine，不强制打开 GUI。

### 3.2 Workspace 目录模型
一个研究项目（例如 `alpha-usmart`）就是一个 **Workspace**，无需把研究数据搬进 `quant-bench` 仓库，只需在研究目录中放一份 `quant-bench.toml` 声明数据路径：

```toml
[workspace]
name = "alpha-usmart"
base_currency = "USD"
default_benchmark = "SPY"

[datasets.etf_daily]
format = "csv_dir" # 或 "parquet_dir" / "parquet_file"
path = "data/alpaca/daily_clean"
frequency = "1d"
schema = { date = "date", open = "open", high = "high", low = "low", close = "close", volume = "volume" }

[datasets.sp500_pit]
format = "parquet_dir"
path = "data/sp500_pit"
frequency = "1d"

[storage]
state_dir = ".quant-bench" # SQLite 谱系库、物化因子缓存、回测产物
```

这种设计让 `quant-bench` 保持干净的**通用工具**定位，可以同时切换多个不同市场或研究仓库的 Workspace。

---

## 4. 实时事件流与状态同步

Engine 内部维护一条轻量的广播事件总线（`tokio::sync::broadcast`），通过 WebSocket `/ws/events` 推送给所有已连接的 macOS 窗口和监听端：

| 事件类型 | 触发时机 | UI 响应 |
|---|---|---|
| `factor.registered` | Agent 或用户新增/更新因子 | 因子列表实时刷新并展示 IC 摘要 |
| `run.started` / `run.progress` | 回测启动及进度更新 | 顶部状态条显示进度 |
| `run.completed` / `run.failed` | 回测结束 | 自动加入策略榜单并刷新净值对比图 |
| `ui.command` | Agent 下发导航/高亮/批注指令 | macOS 窗口自动切视图、跳转 K 线区间、渲染批注 |
| `ui.context.changed` | 人类在 UI 中切换策略/标的/选区 | 更新 Engine 中的 `UIContext` 快照，供 Agent 随时读取 |

---

## 5. 技术栈清单

| 层级 | 选型 | 理由 |
|---|---|---|
| **Core Engine** | Rust (`axum`, `tokio`, `polars` / `arrow`, `rusqlite`, `serde`, `schemars`) | 毫秒级面板计算与回测、强类型 Schema 自动导出、单二进制零依赖 |
| **Agent 协议** | MCP (`rmcp` 或标准 JSON-RPC stdio/HTTP) + `qb` CLI (`clap`) | 兼容所有主流 Coding Agent 与自动化工作流 |
| **macOS 壳子** | Swift 6 + SwiftUI (macOS 26 Liquid Glass) + `Swift Charts` | 原生视觉质感、极低前端维护成本、原生多窗口与快捷键 |
| **K 线渲染** | TradingView Lightweight Charts (离线打包进 `WKWebView`) | 成熟金融级交互、买卖点 Markers、多副图联动、零重造轮子成本 |
| **外部 ML 桥接** | 可选 Python SDK（极薄的 100 行封装，写 Parquet + 调 HTTP 注册） | 无缝衔接 LightGBM、GP 等现有研究脚本 |
