<p align="center">
  <img src="docs/assets/orrery-wordmark-intro.gif" width="420" alt="Orrery 字标动图，光点写出圆环，随后显出完整字样">
</p>

# 在投入真金白银之前，先检验策略在哪些条件下会失效。

为 Apple 芯片 Mac 打造的本地量化研究工作台。检验交易想法、比较回测，并在 K 线中回看成交。接入支持 MCP 的编程助手后，可让助手读取你正在查看的研究上下文。

[体验演示](#体验演示) · [从源码构建](#从源码构建) · [GitHub Releases](https://github.com/ShengenWu/quant-bench/releases) · [English](README.md) · [开发者](#开发者与底层参考)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/orrery-hero-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/orrery-hero-light.png">
  <img src="docs/assets/orrery-hero-light.png" alt="Orrery 策略页展示 4 小时海龟突破演示的净值曲线、回撤和绩效指标">
</picture>

*所有演示均使用合成行情，图中收益为模拟结果。海龟示例只有一个研究区间，没有单独留出的样本外数据。*

## 回到成交发生的 K 线，查看信号依据

还在盈利，为什么就平仓了？在 4 小时海龟突破演示中，选中 `CRYPTO:COIN_A` 在 1 月 25 日的平仓记录。图上会高亮这笔成交，表格的「信号依据」一栏显示「止损触发」。这套策略使用跟踪止损，价格从持仓高点回落时，即使这笔交易仍有盈利，也可能触发平仓。

![在 4 小时 K 线上选中一笔止损成交，再在副图中叠加小时收盘价均值](docs/assets/orrery-chart-replay.gif)

成交记录和标记只在原回测周期显示。可用的图表周期和因子副图取决于数据源。图中另加了一个自定义因子，计算每根 4 小时 K 线内各小时收盘价的均值。

## 改变一个假设，比较两次回测

滑点增加，策略表现会变多少？在「策略」中按住 ⌘ 选中两次已保存的回测，就能叠加净值曲线、对照绩效指标。下图用同一套动量策略和同一段样本外数据，比较 **5 个基点和 35 个基点**两种滑点假设。

![两次合成动量回测在 2024 年 7 月至 12 月的样本外净值曲线，滑点分别为 5 和 35 个基点](docs/assets/orrery-research-compare.png)

按股数记账时，还可以根据市场和账户配置，模拟整手交易、涨跌停和保证金等约束。

想进一步检验结论，可以通过 **MCP 或本地 API** 扫描参数、在样本内做滚动检验，或改变成交假设。查询 Deflated Sharpe 报告时，系统会按假设族和整个工作区已记录的试验数分别校正。对于保存了证据的回测，如果所需输入仍可取得，可以通过同一接口重跑，核对结果能否复现，并查看哪些标的的面板数据发生了变化。

## 让编程助手读到你框选的区间

在 K 线上框选一段日期，点左下角圆环，就能看到可供助手读取的上下文。将 Claude Code、Codex 或其他支持 MCP 的客户端接入同一个运行中的工作区后，助手可以读取当前页面、标的、框选区间和选中成交等结构化信息，协助评估因子、跑回测、记录发现。

![Orrery 的 Agent 配置卡片在客户端列表下方显示 CRYPTO:COIN_A 和框选的日期区间](docs/assets/orrery-agent-card.png)

每个新假设默认有 **一次样本外回测访问额度**，由各个 Agent 共用。额度用尽后，需由人通过本地 API 增加额度，Agent 才能再次使用留出数据做回测。查看图表或已保存的结果不消耗这项额度。

## 离线跑演示，审阅工作区代码

构建完成后，在 Mac 上运行海龟示例无需账号、网络或 Python。接入外部数据源、引擎或 AI 服务时，请核对它们能访问哪些数据、会把数据发往哪里。

工作区自定义适配器和策略子进程需要授信才能执行。你可以在弹窗里核对适配器的启动命令，策略文件需要另行审阅。你也可以在工作区设置中撤销信任。撤销生效时，引擎会停止它管理的相关进程组。

![另一个演示工作区的信任审阅页，列出自定义适配器、数据目录和启动参数，临时路径中的随机标识已遮盖](docs/assets/orrery-trust-sheet.png)

## 体验演示

1. **构建 App 和命令行工具。** 在运行 macOS 26 或更新版本的 Apple 芯片 Mac 上[从源码构建 Orrery](#从源码构建)。应用包内已包含 `qb`。

2. **进入演示工作区。** 从仓库根目录开始，在同一个终端会话里执行以下命令。

   ```sh
   export PATH="$PWD/app/.build/Orrery.app/Contents/MacOS:$PATH"
   cd examples/demo-workspace
   ```

3. **运行 4 小时海龟突破策略，回看一笔成交。** 用自带的合成加密资产行情执行回测。

   ```sh
   qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
   ```

   启动仓库中的 `app/.build/Orrery.app`。按 ⌘O，选择刚才的 `examples/demo-workspace` 目录。在「策略」中双击 **Demo · 4-hour Turtle breakout**，进入 K 线后，在「交易记录」里选择一笔成交。

<details>
<summary>发行包与 macOS 首次打开指引</summary>

发行包上线前，请按上面的源码步骤体验。发布后，[GitHub Releases](https://github.com/ShengenWu/quant-bench/releases) 中的 `Orrery-0.1.0-macos-arm64.zip` 会包含同级的 `Orrery.app` 和 `demo-workspace`。在解压目录中将 `$PWD/Orrery.app/Contents/MacOS` 加入 `PATH`，进入 `demo-workspace`，按第 3 步运行回测并用解压出的 App 打开这个目录。

请用 `SHA256SUMS.txt` 核对压缩包，并阅读随附的 `INSTALL.txt`。如果首次打开临时签名（ad-hoc）版本时 macOS 拦截，只在确认来源可信且文件校验通过后，按 [Apple 的指引](https://support.apple.com/zh-cn/102445) 前往「系统设置 → 隐私与安全性 → 仍要打开」。

</details>

## 开发者与底层参考

### 从源码构建

安装带有 macOS 26 SDK 和 Swift 6.2 或更新版本的 Xcode，以及 [rust-toolchain.toml](rust-toolchain.toml) 指定的 Rust `1.100.1`。在仓库根目录执行以下命令，构建 arm64 应用包和内置命令行工具，完成后不会自动启动 App。

```sh
QB_NO_LAUNCH=1 ./app/scripts/run-app.sh
```

构建完成后可继续[体验演示](#体验演示)。如需独立的命令行工具，下面的命令会生成 `engine/target/release/qb`。发布后，独立命令行工具的压缩包名为 `qb-0.1.0-macos-arm64.tar.gz`。

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml --bin qb
```

### 配置 MCP

在 Agent 卡片中复制配置，或为支持的客户端添加配置，再由客户端加载。手动配置时，让客户端通过标准输入输出运行以下命令，将 `qb` 换成可执行文件路径，工作区指向 Orrery 正在打开的目录。

```sh
qb mcp --workspace /path/to/demo-workspace
```

切换工作区后请同步更新客户端配置。单独使用 MCP 时，先执行 `qb serve --workspace /path/to/demo-workspace`。外接引擎时用 `qb mcp --engine-url <url>` 指向同一引擎。

人工增加样本外额度时，向本地 API 的 `POST /api/v1/hypotheses/{id}/oos-grants` 提交正整数 `delta` 和非空的 `reason`。另见[工作区信任模型](docs/02-contract-and-agent-protocol.md#工作区信任模型)。

### 使用 Python SDK

请在实际运行策略或适配器的 Python 3.11+ 环境中安装 SDK 和依赖的 PyArrow。在仓库根目录执行以下命令。

```sh
pip install -e sdk/python
```

策略子进程使用虚拟环境时，在启动引擎前将 `QB_PYTHON` 指向该环境的解释器。匹配版本的 wheel 发布后，也可执行 `python -m pip install ./quant_bench-0.1.0-py3-none-any.whl`。

### 本地打包发行版

准备干净的工作树、与 Rust 和 Python 版本一致的本地标签、包含 `rust-docs` 的固定 Rust 工具链，以及已缓存的 Cargo 依赖。使用已安装 `pip` 和 setuptools 77 或更新版本的 Python 3.11+，需要时可用 `QB_PYTHON` 指定解释器。在工作树之外选择一个新目录，确保其父目录已存在。

```sh
./app/scripts/package-release.sh --tag v0.1.0 --out /tmp/orrery-v0.1.0
```

脚本从标签构建并在本地自检，默认使用临时签名。使用 Developer ID 签名时设置 `QB_SIGN_IDENTITY`。如需公证，再将 `QB_NOTARY_KEYCHAIN_PROFILE` 设为已配置的钥匙串配置名。

### 文档导航

| 指南 | 内容 |
| --- | --- |
| [演示导览](examples/demo-workspace/README.md) | 合成数据、回测示例与 Python 动量策略 |
| [编写数据适配器](docs/guides/write-adapter.md) | 接入数据源 |
| [编写策略](docs/guides/write-strategy.md) | 运行 Python 策略子进程 |
| [设计与协议文档](docs/) | 引擎、研究对象及 API 契约 |
| [67 份 JSON Schema](spec/) | 应用、引擎和客户端共用的数据格式 |
| [Python SDK](sdk/python) | SDK 源码与用法 |

### 许可证与署名

Orrery 使用 Apache-2.0 许可证。见 [LICENSE](LICENSE)、[NOTICE](NOTICE) 和 [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES)。

图表使用 [TradingView Lightweight Charts™](https://www.tradingview.com/lightweight-charts/)。Copyright © 2025 TradingView, Inc.
