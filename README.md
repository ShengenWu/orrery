<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img src="docs/assets/orrery-banner.png" width="100%" alt="Orrery">
</p>

<p align="center">
  <strong>Native Quant Workbench for Human + Agent Research</strong> · macOS 26 · Apple Silicon<br>
  Factor Lab → Multi-Run Compare → Fill Replay → MCP
</p>

<p align="center">
  <a href="https://github.com/ShengenWu/quant-bench/releases"><strong>Download macOS .dmg</strong></a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#build-from-source">Build from Source</a> ·
  <a href="#for-developers">For Developers</a>
</p>

<p align="center">
  <a href="https://github.com/ShengenWu/quant-bench/releases"><img src="https://img.shields.io/badge/GitHub-Releases-24292f?logo=github" alt="GitHub Releases"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache--2.0-2563eb" alt="Apache-2.0"></a>
  <a href="#quick-start"><img src="https://img.shields.io/badge/macOS%2026%2B-Apple%20Silicon-31363f?logo=apple" alt="macOS 26+ · Apple Silicon"></a>
  <a href="#configure-mcp"><img src="https://img.shields.io/badge/MCP-stdio-087f70" alt="MCP · stdio"></a>
</p>

## Test a factor on the S&P 500

Does a reversal signal separate stocks over the next five trading days? In **Factors** (因子), select **20D Intraday Reversal** and the S&P 500 constituents as of each date. Compare the five groups, then check the monthly Rank IC to see when the relationship changed sign.

![Five equity curves for 20D Intraday Reversal, with a five-day horizon, Rank IC of +0.009 and annualized returns by group](docs/assets/orrery-us-factors.png)

In this backtest, annualized returns ranged from **8.9%** in the first group to **16.3%** in the fifth. The fourth group broke the upward pattern, returning **12.9%** against the third group’s **14.1%**.

## Compare strategies over the same period

In **Strategies** (策略), hold ⌘ and select saved runs. The four curves below start at 1 and cover the same out-of-sample period, January 1, 2023 through December 14, 2026. The momentum and low-volatility strategy led the four at **+13.87% annualized**, yet trailed SPY by **4.44 percentage points** a year.

![Four S&P 500 backtests with out-of-sample equity, excess returns versus SPY, drawdowns and turnover](docs/assets/orrery-us-compare.png)

Select any one of these runs to see its full 2016–2026 history alongside SPY. The shaded portion marks the holdout period.

## Trace a fill back to its signal

Open the multi-factor run and choose **US:NVDA** under **Traded symbols** (交易标的明细). Select the June 2, 2026 fill. The strategy sold at **227.18**, reducing its weight from **3% to 2%**. The highlighted candle shows the ranking behind that decision. The lower panel plots **60D Price Momentum** for comparison.

![NVIDIA daily candles with the June 2 sell highlighted, a momentum panel and the selected row among 63 fills](docs/assets/orrery-us-chart-replay.png)

Trade markers and fills appear at the original backtest interval. The data source determines which intervals and factor overlays are available.

## Share a chart selection with your coding assistant

Brush a range on the chart and click the ring at the bottom left. The card shows **US:NVDA** and **May 5–June 16, 2026**. After you [configure MCP](#configure-mcp), Claude Code, Codex or another compatible client can read the current page, symbol, dates and selected fill as structured context.

![The Coding Agent setup card lists clients and the selected NVIDIA date range below the chart](docs/assets/orrery-us-agent-card.png)

Try asking **“Which other fills changed the position during this interval, and what signals did they record?”** Your assistant can also evaluate factors, run backtests and record findings. Agents share **one out-of-sample backtest access per new hypothesis** by default. A person can approve additional attempts in **Settings → Research** (设置 → 研究). Reading charts or saved results leaves this budget unchanged.

*These screenshots use historical US equities data from a local Massive adapter. Trades and returns are simulated. The bundled `demo-workspace` uses synthetic data so you can try Orrery offline without an account.*

## Quick Start

### 1. Install Orrery

Use an Apple Silicon Mac running macOS 26 or later. Until the binaries are public, [build from source](#build-from-source) and use the source instructions in step 2.

For a packaged release, download `Orrery-0.1.0-macos-arm64.dmg` from [GitHub Releases](https://github.com/ShengenWu/quant-bench/releases) and verify it against `SHA256SUMS.txt`. Open the disk image, drag `Orrery.app` onto **Applications** and eject the image. The fallback `Orrery-0.1.0-macos-arm64.zip` contains only the app. Unzip it and move `Orrery.app` into **Applications**.

<details>
<summary>First launch, Gatekeeper and App Translocation</summary>

Launch Orrery from **Applications**. If macOS runs the app from a temporary location (App Translocation), Orrery disables adding Agent clients. Use the alert to open **Applications**, drag the original app there from the download or disk image, then reopen the installed copy.

If Gatekeeper blocks an ad-hoc signed build, first verify the download and its source. See [Apple’s instructions](https://support.apple.com/guide/mac-help/open-a-mac-app-from-an-unknown-developer-mh40616/mac) for **System Settings → Privacy & Security → Open Anyway**.

</details>

### 2. Run the four-hour Turtle demo

Launch Orrery and choose **Open Demo Workspace** (打开示例工作区) from the workspace menu. Orrery opens a writable copy. For the installed app and its demo copy, run:

```sh
export PATH="/Applications/Orrery.app/Contents/MacOS:$PATH"
cd "$HOME/Library/Application Support/quant-bench/workspaces/demo"
```

For a source build, start at the repository root and use these two lines instead.

```sh
export PATH="$PWD/app/.build/Orrery.app/Contents/MacOS:$PATH"
cd examples/demo-workspace
```

The standalone `qb` CLI archive also ships a `demo-workspace` folder. Unpack it into a writable directory, add `qb` to your PATH and enter that folder. In the same shell, run the strategy on the synthetic crypto data. This example requires no Python installation.

```sh
qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
```

### 3. Review a trade

In Orrery, open the same workspace you used in step 2. Use **Open Demo Workspace** (打开示例工作区) for the app’s copy, or press ⌘O to select a source or CLI copy. In **Strategies** (策略), double-click **Demo · 4-hour Turtle breakout**. Select a row in **Trades** (交易记录) to see the candle and the recorded signal.

## For Developers

### Build from Source

Install Xcode with the macOS 26 SDK and Swift 6.2 or later, plus Rust `1.100.1` as pinned in [rust-toolchain.toml](rust-toolchain.toml). From the repository root, build the arm64 app and its embedded CLI without launching a window.

```sh
QB_NO_LAUNCH=1 ./app/scripts/run-app.sh
```

Continue with [Quick Start](#quick-start). To build only the standalone CLI at `engine/target/release/qb`, run the command below. The corresponding release archive is `qb-0.1.0-macos-arm64.tar.gz`.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml --bin qb
```

### Configure MCP

In the Agent card, copy the configuration or add it to a supported client, then load it in the client. For manual setup, configure the client to run this stdio command with the full path to `qb` and the workspace open in Orrery.

```sh
qb mcp --workspace /path/to/demo-workspace
```

Update the client when you switch workspaces. Without the app, run `qb serve --workspace /path/to/demo-workspace` first. To use an external engine, point the client at it with `qb mcp --engine-url <url>`.

- **Research tools.** Use MCP or the local API to sweep parameters, run rolling tests within the research period and vary execution assumptions. Deflated Sharpe reports account for trials recorded in the hypothesis family and across the workspace. With saved evidence and available inputs, rerun a backtest to check reproducibility and identify symbols whose data changed.
- **Holdout access.** In **Settings → Research** (设置 → 研究), choose **Approve more…** (批准更多…) on an active hypothesis and provide a reason. The CLI equivalent is `qb hypothesis grant-oos <id> --reason '…'` and requires the companion F1 PR.
- **Workspace trust.** Review the adapter command and inspect strategy files before trusting workspace-defined adapters or strategy subprocesses. Revoking trust stops the related process groups managed by the engine once the change takes effect. Check what external providers, engines and AI services can access. See the [workspace trust model](docs/02-contract-and-agent-protocol.md#工作区信任模型).

### Use the Python SDK

In the Python 3.11+ environment that runs the strategy or adapter, install the SDK and its PyArrow dependency from the repository root.

```sh
python -m pip install -e sdk/python
```

For a virtual environment, point `QB_PYTHON` at its interpreter before starting the engine. When the matching wheel is available, install it with `python -m pip install ./quant_bench-0.1.0-py3-none-any.whl`.

### Package a release locally

Start with a clean checkout, a local tag matching the Rust and Python versions, the pinned Rust toolchain with `rust-docs` and a populated Cargo cache. Use Python 3.11+ with `pip` and setuptools 77+ (select it with `QB_PYTHON` if needed). Choose a new output directory outside the checkout under an existing parent.

```sh
./app/scripts/package-release.sh --tag v0.1.0 --out /tmp/orrery-v0.1.0
```

The script builds from the tag and signs the app and CLI ad hoc by default. It mounts the DMG read-only, verifies the app, runs the demo on a writable copy and detaches the image. The six outputs are the DMG, ZIP, CLI archive, Python wheel, `BUILDINFO.txt` and `SHA256SUMS.txt`. Set `QB_SIGN_IDENTITY` for Developer ID signing, including the DMG. For notarization, also set `QB_NOTARY_KEYCHAIN_PROFILE` to a configured keychain profile.

### Documentation

| Guide | What it covers |
| --- | --- |
| [Demo walkthrough](examples/demo-workspace/README.md) | Synthetic datasets and example strategies |
| [Write an adapter](docs/guides/write-adapter.en.md) | Connect a data source |
| [Write a strategy](docs/guides/write-strategy.en.md) | Run a Python strategy subprocess |
| [Design and protocol docs](docs/) | Engine, research objects and API contracts |
| [67 JSON Schemas](spec/) | Data formats shared by the app, engine and clients |
| [Python SDK](sdk/python) | SDK source and usage |

### License and attribution

Orrery is licensed under Apache-2.0. See [LICENSE](LICENSE), [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).

Charts use [TradingView Lightweight Charts™ v4.2.3](https://www.tradingview.com/lightweight-charts/). Copyright © 2025 TradingView, Inc.
