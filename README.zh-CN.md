# Quant-Bench

[English](README.md)

Quant-Bench 是面向 Agent 的契约驱动量化研究工作台。Rust 核心引擎以同一套强类型契约服务 macOS 26 原生 SwiftUI 应用、通过 MCP 接入的 Agent、`qb` CLI 和 Python SDK。应用使用 Liquid Glass 导航，离线内嵌 TradingView Lightweight Charts，可复盘 K 线、成交与因子。研究者与 Agent 共享图表选区和运行上下文。[TradingView](https://www.tradingview.com/)

## 下载 macOS 版

需要运行 macOS 26.0 或更新版本的 Apple Silicon（`arm64`）Mac。下载 `QuantBench-0.1.0-macos-arm64.zip` 获取应用和演示工作区，下载 `qb-0.1.0-macos-arm64.tar.gz` 获取独立 CLI。解压后打开 `QuantBench.app`，或把 `qb` 加入 `PATH`。[GitHub Releases](https://github.com/ShengenWu/quant-bench/releases)

确认下载来源后，若 Gatekeeper 拦截 ad-hoc 版，请先尝试打开，再前往「系统设置 → 隐私与安全性 → 仍要打开」。压缩包的双语 `INSTALL.txt` 含 App 和 CLI 安装步骤。[Apple 的 Gatekeeper 指引](https://support.apple.com/zh-cn/102445)

运行 Python 策略或适配器时，请下载同次发布的 wheel，并在 Python 3.11+ 环境中运行 `pip install quant_bench-0.1.0-py3-none-any.whl`。从源码开发 SDK 时，请在仓库根目录运行 `pip install -e sdk/python`。

## 1 分钟快速开始

请使用 Quant-Bench 应用，或将 `qb` 加入 `PATH`。[演示工作区](examples/demo-workspace)自带合成行情和可直接运行的 4 小时海龟策略。

- **App。** 启动 Quant-Bench，按 ⌘O（文件 → 打开工作区），选择 App 压缩包中的 `demo-workspace` 或源码仓库中的 `examples/demo-workspace`。选择 `demo_us_8` 或 `demo_crypto_4` 查看行情。应用可以查看同一工作区中已保存的运行。
- **CLI。** 在演示工作区运行回测。`qb backtest` 可独立运行，无须先启动 daemon。

```sh
cd /path/to/demo-workspace
qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
```

[演示说明](examples/demo-workspace/README.md)还介绍行业分散选股、样本外研究和 Python 动量策略。

## v1 核心能力

- **行情与因子。** 按交易时段重采样，构建 `4h`、`1d` 或 `1w` 时间轴。因子 DSL 支持盘中聚合 `intraday`、跨周期 `tf`、跨标的 `ref`、滞后索引 `x[k]` 和时长字面量。分类型 `Dataset` 按标签生效日期对齐。事件源按 `event_time` 和 `available_at` 两类时间戳做时点对齐。
- **StrategySpec v2。** `select.rank` 支持分组和多空排序，`select.rule` 支持逐标的入场与离场。七种 `sizing` 方法分别是 `equal`、`signal`、`inv_vol`、`risk_parity`、`fixed`、`vol_target` 和 `atr_risk`。`budget` 控制组合约束，`scale`、`exit`、`overlay` 及持仓和组合状态变量用于表达交易规则。成交记录包含 [14 种原因码](docs/02-contract-and-agent-protocol.md#交易原因码表m66)。
- **股数记账。** 模拟持仓数量、保证金与强平、交易成本、融资与分红，以及涨跌停和整手等市场约束。新建 v2 策略启用 `accounting = "shares"` 时，默认采用相应市场的约束预设。
- **Python 策略子进程。** 在已授信的工作区中，本地策略可读取 Arrow 增量窗口，输出目标权重或订单，并保存可用于重放的证据。
- **研究纪律。** 记录 `Hypothesis`、`Finding` 和 `FactorEval`。Agent 按假设运行时，默认样本外额度为 `oos_budget = 1`。正式回测冻结数据、配置和策略证据供 `/replay` 使用。Deflated Sharpe Ratio（DSR）校正多次试验。`Sweep` 为声明式策略提供网格扫描、滚动前推和稳定性分析。
- **工作区。** 应用支持多工作区热切换。本地 `registry.toml` 按 ID 整条覆盖全局数据源、标的池和市场条目。引擎仅在当前工作区停用与 Dataset 字段冲突的数据源，其余源照常可用。

## 工作区信任模型

对工作区定义的本地自定义适配器与策略子进程，**授信前不会执行任何工作区代码**，包括本地适配器的 Cargo 构建脚本。内置 `standard` 源和已有全局源照常可用。停用的本地条目仍覆盖同名全局条目。

用户级 `trusted-workspaces.json` 按工作区规范化路径保存本地 `registry.toml` 原始字节的 SHA-256。无本地层时摘要为空值。引擎会严格比对摘要，空格和注释的改动也会影响信任，重载时重新校验。可以通过 App 授信弹窗或 `qb workspace trust --workspace <目录>` 在本机授信。HTTP 和 MCP 仅公开只读信任状态。

执行 `qb workspace untrust --workspace <目录>` 会撤销授信，并通知运行中的引擎在重载完成前按进程组终止在途本地自定义适配器和策略子进程。受影响的策略请求返回 HTTP 409。授信的代码以引擎用户的系统权限执行，主动调用 `setsid` 的后代进程可脱离原进程组。[信任与重载细节](docs/02-contract-and-agent-protocol.md#工作区信任模型)

演示的两套行情都使用 `standard`。打开工作区和运行前三个示例无须授信或安装 Python。运行 `04_subprocess_momentum.json` 前先核对策略代码，在所选 Python 环境安装 SDK，再为演示工作区执行 `qb workspace trust`。

## 环境与构建

使用运行 macOS 26 或更新版本的 Apple Silicon（`arm64`）Mac。构建应用需要包含 macOS 26 SDK 的 Xcode 和 Swift 6.2 或更新版本。[`rust-toolchain.toml`](rust-toolchain.toml) 将 Rust 固定为 `1.100.1`。Python 3.11+ 和 `pyarrow` 为可选依赖，用于 SDK 和 Python 示例。

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml --bin qb
export PATH="$PWD/engine/target/release:$PATH"
./app/scripts/run-app.sh
```

通过 stdio 接入 MCP 时，先启动 `qb serve --workspace <目录>`，再为 Agent 配置 `qb mcp --workspace <目录>`。如有需要，在 Agent 的 MCP 配置中填写 `qb` 的绝对路径。

### 维护者本地打包

在干净且已有本地发布标签的工作区执行。使用固定版本的 Rust 工具链，预装 `rust-docs` 并备好 Cargo 离线缓存。可用 `QB_PYTHON` 指定已安装 `pip` 和 setuptools 77 或更新版本的 Python 3.11+ 解释器。请在仓库外已有的父目录下指定一个新的输出目录。

```sh
./app/scripts/package-release.sh --tag v0.1.0 --out /tmp/quant-bench-v0.1.0
```

脚本从标签归档构建，校验压缩包和 wheel 后写入五个本地文件。默认使用 ad-hoc 签名。通过 `QB_SIGN_IDENTITY` 选用 Developer ID 签名。如需公证，再用 `QB_NOTARY_KEYCHAIN_PROFILE` 指定已配置的钥匙串配置名称。

## 文档

| 指南 | English | 中文 |
| --- | --- | --- |
| 编写数据适配器 | [English](docs/guides/write-adapter.en.md) | [中文](docs/guides/write-adapter.md) |
| 编写策略子进程 | [English](docs/guides/write-strategy.en.md) | [中文](docs/guides/write-strategy.md) |

[设计与协作文档](docs/) · [演示工作区](examples/demo-workspace) · [Python SDK](sdk/python) · [67 份 JSON Schema](spec/)

## 许可证

Quant-Bench 使用 Apache-2.0 许可证。参见 [LICENSE](LICENSE)、[NOTICE](NOTICE) 和 [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES)。
