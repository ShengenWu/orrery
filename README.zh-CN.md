<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img src="docs/assets/orrery-banner.png" width="100%" alt="Orrery">
</p>

<p align="center">
  <strong>为人与 Coding Agent 打造的原生量化研究台</strong> · macOS 26 · Apple Silicon<br>
  因子实验室 → 多策略对比 → 成交复盘 → MCP 协同
</p>

<p align="center">
  <a href="https://github.com/ShengenWu/orrery/releases"><strong>下载 macOS .dmg</strong></a> ·
  <a href="#快速上手">快速上手</a> ·
  <a href="#从源码构建">从源码构建</a> ·
  <a href="#开发者">开发者</a>
</p>

<p align="center">
  <a href="https://github.com/ShengenWu/orrery/releases"><img src="https://img.shields.io/badge/GitHub-Releases-24292f?logo=github" alt="GitHub Releases"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache--2.0-2563eb" alt="Apache-2.0"></a>
  <a href="#快速上手"><img src="https://img.shields.io/badge/macOS%2026%2B-Apple%20Silicon-31363f?logo=apple" alt="macOS 26+ · Apple Silicon"></a>
  <a href="#配置-mcp"><img src="https://img.shields.io/badge/MCP-stdio-087f70" alt="MCP · stdio"></a>
</p>

## 在标普 500 成分股中检验因子

日内反转信号能区分未来五个交易日的个股表现吗？在「因子」里选择 **20D Intraday Reversal**，标的池选「标普 500（时点成分）」。先看五组股票的净值曲线如何分化，再从月度 Rank IC 柱状图中找出信号与收益的相关性在哪些月份转为负值。

![20D Intraday Reversal 的五组净值曲线、月度 Rank IC 和分组年化收益，预测期为 5 日，Rank IC 为 +0.009](docs/assets/orrery-us-factors.png)

这次回测中，第一组和第五组的年化收益分别为 **8.9%** 和 **16.3%**。再看中间几组，第四组的 **12.9%** 低于第三组的 **14.1%**，收益没有随分组逐级上升。

## 在同一段行情里对比策略

在「策略」中按住 ⌘ 多选已保存的回测。图中四条曲线都从 1 起步，样本外区间为 2023 年 1 月 1 日至 2026 年 12 月 14 日。动量加低波基线的年化收益为 **+13.87%**，在四组中最高，仍比 SPY 低 **4.44 个百分点**。

![四组标普 500 策略的样本外净值、相对 SPY 的超额收益、最大回撤和换手率](docs/assets/orrery-us-compare.png)

单独选中一次回测，可以查看 2016–2026 年的完整净值曲线和 SPY 基准线。阴影标出了样本外区间。

## 从一笔成交回到当时的信号

打开多因子全天候综合策略，在「交易标的明细」中选择 **US:NVDA**，再点 2026 年 6 月 2 日的成交。策略以 **227.18** 的价格卖出部分持仓，权重从 **3% 降至 2%**。高亮的日 K 线上方显示了当时的选股排名，下方副图可对照查看 **60D Price Momentum**。

![英伟达日 K 线上的买卖标记、60 日价格动量副图和 63 笔成交中选中的 6 月 2 日卖出记录](docs/assets/orrery-us-chart-replay.png)

成交标记和记录只在原回测周期显示。可用的 K 线周期和因子副图取决于数据源。

## 把框选的行情交给编程助手

在 K 线上框选一个区间，点击左下角的圆环。卡片下方显示当前标的 **US:NVDA** 和选中的 **2026 年 5 月 5 日至 6 月 16 日**。[配置 MCP](#配置-mcp) 后，Claude Code、Codex 等客户端可以读取当前页面、标的、日期区间和选中成交等结构化信息。

![Coding Agent 接入卡片列出可配置的客户端，下方显示英伟达的标的代码与框选区间](docs/assets/orrery-us-agent-card.png)

可以试着问助手 **“这段时间还有哪几笔成交改变了仓位？分别记录了什么信号？”** 助手也能评估因子、跑回测、记录研究结论。每个新假设默认有 **一次样本外回测访问额度**，由各个 Agent 共用。额外次数由人在「设置 → 研究」批准。查看图表或已保存的结果不消耗额度。

*以上截图使用本地 Massive 适配器提供的美股历史行情，成交与收益均为回测模拟结果。随包附带的 `demo-workspace` 内置合成数据，无需账号即可离线体验。*

## 快速上手

### 1. 安装 Orrery

需要运行 macOS 26 或更高版本的 Apple 芯片 Mac。发行包公开前，请先[从源码构建](#从源码构建)，然后按第 2 步中的源码版说明操作。

发行包上线后，从 [GitHub Releases](https://github.com/ShengenWu/orrery/releases) 下载 `Orrery-0.1.2-macos-arm64.dmg`，用 `SHA256SUMS.txt` 核对文件。打开磁盘映像，把 `Orrery.app` 拖到「应用程序」，再推出磁盘映像。备用的 `Orrery-0.1.2-macos-arm64.zip` 仅包含 App。解压后将 `Orrery.app` 移入「应用程序」。

<details>
<summary>首次打开、Gatekeeper 和 App 隔离路径</summary>

请从「应用程序」启动 Orrery。如果 macOS 将 App 放在临时隔离路径中运行（App Translocation），Orrery 会停用添加 Agent 客户端的功能。点提示框中的「打开『应用程序』文件夹」，将下载目录或磁盘映像中的原始 App 拖入，再从「应用程序」重新打开。

若 Gatekeeper 拦截临时签名（ad-hoc）版本，请核实来源并校验文件。尝试打开 App 后，前往「系统设置 → 隐私与安全性」，点击「仍要打开」，再确认「打开」。[Apple 支持](https://support.apple.com/zh-cn/102445)

</details>

### 2. 运行 4 小时海龟突破策略

启动 Orrery，在「文件」菜单选择「打开示例工作区」。Orrery 会打开一份可写副本。如果使用已安装的 App 和它的示例副本，请在终端中执行以下命令。

```sh
export PATH="/Applications/Orrery.app/Contents/MacOS:$PATH"
cd "$HOME/Library/Application Support/quant-bench/workspaces/demo"
```

如果使用源码版，请从仓库根目录开始，改用下面两行。

```sh
export PATH="$PWD/app/.build/Orrery.app/Contents/MacOS:$PATH"
cd examples/demo-workspace
```

独立 `qb` CLI 压缩包也附带 `demo-workspace`。将压缩包解压到可写目录，把 `qb` 加入 PATH，然后进入示例目录。接着在同一终端会话中运行回测。这个示例使用合成的加密资产行情，无需安装 Python。

```sh
qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
```

### 3. 回看一笔成交

在 Orrery 中打开第 2 步使用的工作区。选择「打开示例工作区」打开 App 的副本，或按 ⌘O 选择源码或 CLI 包中的示例目录。在「策略」中双击 **Demo · 4-hour Turtle breakout**，再从「交易记录」中选择一行，查看对应的 K 线和信号依据。

## 开发者

### 从源码构建

安装带有 macOS 26 SDK 和 Swift 6.2 或更高版本的 Xcode，以及 [rust-toolchain.toml](rust-toolchain.toml) 指定的 Rust `1.100.1`。在仓库根目录运行以下命令，构建 arm64 应用包及内置命令行工具，完成后不会自动启动 App。

```sh
QB_NO_LAUNCH=1 ./app/scripts/run-app.sh
```

构建后可继续[快速上手](#快速上手)。如果只需独立命令行工具，下面的命令会生成 `engine/target/release/qb`。对应的发行包为 `qb-0.1.2-macos-arm64.tar.gz`。

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml --bin qb
```

### 配置 MCP

从 Agent 卡片复制配置，或直接为支持的客户端添加配置，再由客户端加载。手动配置时，让客户端通过标准输入输出运行以下命令。将 `qb` 换成可执行文件的完整路径。推荐使用 `--follow-app`，让 MCP 随 Orrery 切换当前工作区。

```sh
qb mcp --follow-app
```

单独使用 MCP 时，先运行 `qb serve --workspace /path/to/demo-workspace`，再使用 `qb mcp --workspace /path/to/demo-workspace`。外接引擎时使用 `qb mcp --engine-url <url>`。

- **研究工具**支持通过 MCP 或本地 API 扫描参数、在样本内做滚动检验、改变成交假设。Deflated Sharpe 报告会按假设族和整个工作区已记录的试验数分别校正。对于保存了证据且输入仍可取得的回测，可以重跑并核对结果，定位数据发生变化的标的。
- **样本外额度**可在「设置 → 研究」中增加。为未归档的假设选择「批准更多…」并填写理由。命令行等效操作为 `qb hypothesis grant-oos <id> --reason '…'`。
- **工作区信任**控制自定义适配器和策略子进程的执行。授信前请核对适配器启动命令并另行审阅策略文件。撤销信任生效后，引擎会停止它管理的相关进程组。接入外部数据源、引擎或 AI 服务时，请核对各自的数据访问范围。详见[工作区信任模型](docs/02-contract-and-agent-protocol.md#工作区信任模型)。

### 使用 Python SDK

请在实际运行策略或适配器的 Python 3.11+ 环境中，从仓库根目录安装 SDK 和依赖的 PyArrow。

```sh
python -m pip install -e sdk/python
```

使用虚拟环境时，在启动引擎前将 `QB_PYTHON` 指向该环境的解释器。匹配版本的 wheel 发布后，也可执行 `python -m pip install ./quant_bench-0.1.2-py3-none-any.whl`。

### 本地打包发行版

准备干净的工作树、与 Rust 和 Python 版本一致的本地标签、带有 `rust-docs` 的固定 Rust 工具链，以及已缓存的 Cargo 依赖。使用已安装 `pip` 和 setuptools 77 或更高版本的 Python 3.11+，可用 `QB_PYTHON` 指定解释器。在工作树之外选择一个新目录，确保其父目录已存在。

```sh
./app/scripts/package-release.sh --tag v0.1.2 --out /tmp/orrery-v0.1.2
```

脚本从标签构建，默认给 App 和命令行工具做临时签名。它会以只读方式挂载 DMG、验证应用、在可写副本上运行演示回测，再卸载映像。六份产物包括 DMG、备用 ZIP、命令行压缩包、Python wheel、`BUILDINFO.txt` 和 `SHA256SUMS.txt`。设置 `QB_SIGN_IDENTITY` 可使用 Developer ID 签名，包括 DMG。如需公证，再将 `QB_NOTARY_KEYCHAIN_PROFILE` 设为已配置的钥匙串配置名。

### 文档导航

| 指南 | 内容 |
| --- | --- |
| [演示导览](examples/demo-workspace/README.md) | 合成数据与示例策略 |
| [编写数据适配器](docs/guides/write-adapter.md) | 接入数据源 |
| [编写策略](docs/guides/write-strategy.md) | 运行 Python 策略子进程 |
| [设计与协议文档](docs/) | 引擎、研究对象及 API 契约 |
| [67 份 JSON Schema](spec/) | 应用、引擎和客户端共用的数据格式 |
| [Python SDK](sdk/python) | SDK 源码与用法 |

### 许可证与署名

Orrery 使用 Apache-2.0 许可证。见 [LICENSE](LICENSE)、[NOTICE](NOTICE) 和 [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES)。

图表使用 [TradingView Lightweight Charts™ v4.2.3](https://www.tradingview.com/lightweight-charts/)。Copyright © 2025 TradingView, Inc.
