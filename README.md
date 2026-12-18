# quant-bench

> **Agent-Native 量化研究工作台**：Rust 高性能引擎 + 统一开放契约 + macOS 原生 Liquid Glass 壳子 + TradingView 级 K 线复盘。

`quant-bench` 不是又一个绑定特定数据源或脚本风格的回测脚本库，而是一个**契约驱动的量化研究工作台（Workbench Shell）**：

- **壳子与引擎解耦**：无论是行情数据、因子计算还是策略回测，都通过统一强类型契约驱动。默认内置高性能 **Rust Core Engine**，同时允许任意外部脚本/ML 模型（Python、LightGBM、GP 等）通过标准 Parquet/JSON 契约注册因子与实验结果。
- **Agent-Native（一等公民）**：人类使用的 macOS 原生 UI 与 AI Agent（通过 MCP / CLI）是**平等客户端**，共享同一套引擎契约与实时视口上下文（Shared Gaze）。人类在 K 线上框选回撤区间或点选交易，Agent 无需粘贴 Prompt 即可实时共视并完成归因、批注、改策略重跑与切屏对比。
- **原生 macOS Liquid Glass + TradingView 级 K 线**：外层基于 macOS 26 SwiftUI 原生悬浮纯图标 Liquid Glass 导航与 `Swift Charts` 构建高密度看板（坚持用纯视觉与交互 Affordance 引导操作，零冗余提示小字）；K 线视图离线内嵌 TradingView Lightweight Charts，直接叠加策略买卖点、均线、因子副图与 Agent 批注。
- **把真实账务与研究纪律焊死在引擎里**：严格 T+1 成交（语法层阻断未来函数）、逐日时点成分掩码（消除幸存者偏差）、真实持仓漂移与 4 档摩擦成本敏感性测试，并自动记录父子实验演化谱系（Lineage）。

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
| [02-contract-and-agent-protocol.md](docs/02-contract-and-agent-protocol.md) | 核心数据契约（Schema）、MCP/CLI 协议、Agent 双向共享视野与研究护栏 |
| [03-engine-and-dsl.md](docs/03-engine-and-dsl.md) | Rust Core Engine 设计、因子 DSL 语法与算子、外部信号接入与真实账务回测器 |
| [04-macos-ui-design.md](docs/04-macos-ui-design.md) | macOS 26 纯图标悬浮玻璃 UI 架构、零小字设计铁律与 TradingView K 线桥接协议 |
| [05-roadmap.md](docs/05-roadmap.md) | 分阶段演进里程碑（M0–M10，v1 为 M5–M9）与当前实施进度 |
| [06-data-model.md](docs/06-data-model.md) | 数据底座：数据源注册制、标准格式、Rust 适配器进程协议、标的池与逻辑解耦 |
| [07-agent-ux-and-interactive-bench.md](docs/07-agent-ux-and-interactive-bench.md) | Agent 灵动光环（Agent Ring）、共享视野共鸣（Shared Gaze）、零小字对比交互与实时调参沙盒 |
| [08-quant-depth-and-extensibility.md](docs/08-quant-depth-and-extensibility.md) | 精确组合漂移账务、市场微观约束、全市场 `< 400ms` 性能优化、行业中性化与开放策略子进程协议 |
| [09-agent-native-research-coverage.md](docs/09-agent-native-research-coverage.md) | Agent Native 研究台的覆盖范围、三层架构、分阶段策略、Python 桥与引擎强制的研究纪律 |
| [10-open-source-landscape.md](docs/10-open-source-landscape.md) | 开源量化框架调研（Qlib、Zipline、vectorbt、LEAN、NautilusTrader、skfolio、RD-Agent 等）与借鉴清单 |
| [11-agent-native-criteria-and-research-gaps.md](docs/11-agent-native-criteria-and-research-gaps.md) | Agent Native 的六条判定标准，量化 Agent 研究的已有工作与空白（在线 FDR、选题泄露、零假设市场基准） |
| [12-quantdinger-hands-on-comparison.md](docs/12-quantdinger-hands-on-comparison.md) | QuantDinger 本机实测对照：数据深度、因子检验、同规则回测结论差异、纪律与 Agent 接口，以及由此产生的待办 |
| [13-strategy-spec-v2-blueprint.md](docs/13-strategy-spec-v2-blueprint.md) | StrategySpec v2 蓝图：时间轴、执行账务、声明式策略与子进程协议，v1 覆盖 4 小时及以上频率的 99% 策略 |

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

