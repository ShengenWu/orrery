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
|  - Data Registry: 数据源 / 标的 / 标的池注册、格式校验、面板缓存     |
|  - Factor Engine: 声明式 DSL 求值 + 外部物化信号加载 (Parquet/CSV)  |
|  - Backtest Engine: T+1 真实漂移账务回测器 + 成本敏感性 + 绩效归因   |
|  - Lineage Store: SQLite 元数据谱系 + Parquet 净值/交易产物         |
+-------------------------------------------------------------------+
                                 |
                    Arrow / Parquet / Workspace Files
                                 |
+-------------------------------------------------------------------+
| Layer 1: Workspace & External Producers (可插拔数据与研究层)        |
|  - 原始数据（原地读取）+ 内置 / 用户编写的 Rust 适配器              |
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

### 3.2 数据注册表与 Workspace

数据层的完整定义见 [06-data-model.md](06-data-model.md)。要点：

- **数据源采用注册制**：全局注册表 `~/Library/Application Support/quant-bench/registry.toml` 声明每个数据源的位置、适配器、市场、频率、复权口径，以及由数据源组成的标的池。数据留在原处，`quant-bench` 不复制。
- **数据只存一份**：原始数据已是标准格式时用内置适配器读取；否则由用户（或其 Agent）编写 Rust 适配器注册进来，引擎读取时实时转换为标准格式（独立常驻进程，Arrow IPC 通信，内存缓存）。
- **一个研究项目就是一个 Workspace**（例如 `alpha-usmart`），其 `quant-bench.toml` 只引用注册表中的数据源与标的池，并存放本项目的因子、策略与运行记录：

```toml
[workspace]
name = "alpha-usmart"
default_universe = "us_etf_38"

[storage]
state_dir = ".quant-bench" # SQLite 谱系库、物化因子缓存、回测产物
```

- 因子与策略不绑定数据；数据只在「运行」时绑定（策略 × 标的池 × 数据源 × 时间窗 × 成本）。

---

## 4. 实时事件流与状态同步

Engine 内部维护一条轻量的广播事件总线（`tokio::sync::broadcast`），通过 WebSocket `/ws/events` 推送给所有已连接的 macOS 窗口和监听端：

| 事件类型 | 触发时机 | UI 响应 |
|---|---|---|
| `agent_activity` | Agent 通过 MCP 开始/结束工具调用 | 窗口边缘 `AgentGlow` 与左下角 `Agent Ring` 同步流光反馈 |
| `factor_registered` | Agent 或用户新增/更新因子 | 因子列表实时刷新并自动重评 |
| `run_completed` | 回测或外部导入完成 | 自动加入策略运行列表并刷新净值与 K 线买卖点 |
| `verdict_updated` | 更新某次运行的研究结论 | 刷新策略列表与详情页结论状态 |
| `annotation_added` | Agent 或用户在 K 线上添加批注 | K 线图与检查器实时渲染批注 |
| `ui_focus` | Agent 下发导航/高亮/对比指令 | macOS 窗口自动切视图、跳转 K 线区间、触发多因子/多运行对比 |
| `ui_context_updated` | 人类在 UI 中切页/换标的/框选区间/点选交易 | 更新 Engine 中的 `UiContext` 快照，实现与 Agent 的实时共享视野（Shared Gaze） |

---

## 5. 技术栈清单

| 层级 | 选型 | 理由 |
|---|---|---|
| **Core Engine** | Rust (`axum`, `tokio`, `polars` / `arrow`, `rusqlite`, `serde`, `schemars`) | 毫秒级面板计算与回测、强类型 Schema 自动导出、单二进制零依赖 |
| **Agent 协议** | MCP (`rmcp` 或标准 JSON-RPC stdio/HTTP) + `qb` CLI (`clap`) | 兼容所有主流 Coding Agent 与自动化工作流 |
| **macOS 壳子** | Swift 6 + SwiftUI (macOS 26 Liquid Glass) + `Swift Charts` | 原生视觉质感、极低前端维护成本、原生多窗口与快捷键 |
| **K 线渲染** | TradingView Lightweight Charts (离线打包进 `WKWebView`) | 成熟金融级交互、买卖点 Markers、多副图联动、零重造轮子成本 |
| **外部 ML 桥接** | 可选 Python SDK（极薄的 100 行封装，写 Parquet + 调 HTTP 注册） | 无缝衔接 LightGBM、GP 等现有研究脚本 |
