# quant-bench

> **Agent-Native 量化研究工作台**：Rust 高性能引擎 + 统一开放契约 + macOS 原生 Liquid Glass 壳子 + TradingView 级 K 线复盘。

`quant-bench` 不是又一个绑定特定数据源或脚本风格的回测脚本库，而是一个**契约驱动的量化研究工作台（Workbench Shell）**：

- **壳子与引擎解耦**：无论是行情数据、因子计算还是策略回测，都通过统一强类型契约驱动。默认内置高性能 **Rust Core Engine**，同时允许任意外部脚本/ML 模型（Python、LightGBM、GP 等）通过标准 Parquet/JSON 契约注册因子与实验结果。
- **Agent-Native（一等公民）**：人类使用的 macOS 原生 UI 与 AI Agent（通过 MCP / CLI）是**平等客户端**，共享同一套引擎契约与实时事件流。Agent 不仅能提交因子、跑回测，还能直接控制 UI 焦点、给 K 线加批注，并读取人类当前在屏幕上选中的标的、区间与交易。
- **原生 macOS Liquid Glass + TradingView 级 K 线**：外层基于 macOS 26 SwiftUI 原生 Liquid Glass 与 `Swift Charts` 构建看板；K 线视图离线内嵌 TradingView Lightweight Charts，支持在 K 线上直接叠加策略买卖点、持仓区间、指标与 Agent 批注。
- **把研究纪律焊死在引擎里**：强制 T+1 成交（防未来函数）、强制点差与滑点成本敏感性、强制样本内外切分与基准对比，并自动记录实验谱系（Lineage）与样本外查看计数（防过拟合）。

---

## 系统总览

```text
  ┌──────────────────────────────┐       ┌────────────────────────────────┐
  │   macOS 原生壳子 (SwiftUI)    │       │   AI Agents (AGY / Claude / …) │
  │   Liquid Glass + SwiftCharts │       │   MCP Server / CLI 客户端       │
  │   + 离线 TV Lightweight K线   │       │                                │
  └──────────────┬───────────────┘       └───────────────┬────────────────┘
                 │ HTTP + WebSocket (实时状态 & UI控制)    │ MCP / CLI (同一套 Schema)
                 └───────────────────┬───────────────────┘
                                     ▼
                  ┌──────────────────────────────────────┐
                  │       quant-bench-engine (Rust)      │
                  │  • 统一契约网关 & Workspace 状态同步   │
                  │  • 因子 DSL 求值器 (Arrow / Polars)   │
                  │  • 强制纪律回测器 (T+1 / 成本 / OOS)  │
                  │  • 实验谱系 & 样本外防窥视计数         │
                  └──────────────────┬───────────────────┘
                                     │ 标准 Parquet / JSON 契约
                          ┌──────────┴──────────┐
                          │ 外部数据源 & ML 产出 │
                          │ (Python/LGBM/GP/…)  │
                          └─────────────────────┘
```

---

## 设计文档

| 文档 | 内容 |
|---|---|
| [01-architecture.md](docs/01-architecture.md) | 整体架构、进程模型、Rust 与 Python 边界、数据流与实时事件机制 |
| [02-contract-and-agent-protocol.md](docs/02-contract-and-agent-protocol.md) | 核心数据契约（Schema）、MCP/CLI 协议、Agent 双向控制 UI 与防过拟合护栏 |
| [03-engine-and-dsl.md](docs/03-engine-and-dsl.md) | Rust Core Engine 设计、因子 DSL 语法与算子、外部信号注册与强制纪律回测器 |
| [04-macos-ui-design.md](docs/04-macos-ui-design.md) | macOS 26 Liquid Glass UI 信息架构、五大视图与 TradingView K 线桥接协议 |
| [05-roadmap.md](docs/05-roadmap.md) | 分阶段里程碑（M0–M4）、目录规划与首个工作区（`alpha-usmart`）对接计划 |
| [06-data-model.md](docs/06-data-model.md) | 数据层：数据源注册制、标准数据格式、Rust 适配器（读取时实时转换）、标的与标的池，因子与策略和数据解耦 |

---

## 环境目标

- **Engine**：Rust 1.94+（单二进制 daemon，零运行时依赖）
- **macOS App**：macOS 26+ / Xcode 27+（SwiftUI + Liquid Glass + Swift Charts + 离线 WKWebView Lightweight Charts）
- **Agent 集成**：标准 MCP（stdio / Streamable HTTP）与 `qb` CLI

---

## 快速启动（Quick Start）

1. **启动 Rust Core Engine**（挂载任意包含 `quant-bench.toml` 的研究工作区，例如 `alpha-usmart`）：
   ```bash
   cargo run --release --manifest-path engine/Cargo.toml --bin qb -- serve --workspace /Users/shengen/code/alpha-usmart --port 17321
   ```
2. **启动 macOS 26 原生 Liquid Glass 看板**（自动打包为 `.app` Bundle 以启用完整 macOS 26 Tahoe 悬浮玻璃侧栏与工具栏）：
   ```bash
   ./app/scripts/run-app.sh
   ```
3. **接入 AI Agent（MCP stdio Server）**：
   ```bash
   ./engine/target/release/qb mcp --engine-url http://127.0.0.1:17321
   ```

