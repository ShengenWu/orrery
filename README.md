<p align="center">
  <img src="docs/assets/orrery-wordmark-intro.gif" width="420" alt="Orrery — a ring of light traces the O and reveals the wordmark">
</p>

# Test where your strategy breaks before putting real money at risk.

A native macOS workspace for testing trading ideas, comparing backtests, and reviewing fills on local charts. Connect an MCP-compatible coding assistant to give it context about what you’re inspecting.

[Try the Demo](#try-the-demo) · [Build from Source](#build-from-source) · [GitHub Releases](https://github.com/ShengenWu/quant-bench/releases) · [中文](README.zh-CN.md) · [For Developers](#for-developers)

![Orrery comparing two synthetic momentum backtests with 5 vs. 35 basis points of slippage over July–December 2024](docs/assets/orrery-research-compare.png)

*All examples use synthetic market data and show simulated returns. The chart compares the same momentum strategy over the July–December 2024 holdout period with 5 and 35 basis points of slippage.*

## See what triggered a trade

Why did a profitable position close? In the four-hour Turtle demo, select the January 25 exit for `CRYPTO:COIN_A`. The chart highlights the fill and the **Signal** column (信号依据) shows a stop. This strategy trails the highest price since entry, so a pullback can trigger an exit while the trade is still profitable.

![A selected stop on the four-hour chart and the mean hourly close plotted below the candles](docs/assets/orrery-chart-replay.gif)

Trade markers and rows appear at the original backtest interval. Available intervals and factor overlays depend on the data source. The lower panel here uses a custom factor that averages hourly closes within each four-hour candle.

## Compare two versions of the same idea

How much does slippage matter? In **Strategies** (策略), hold ⌘ and select two saved runs to overlay their equity curves and compare metrics. In the chart at the top of this page, the blue curve (35 bp) finishes below the orange curve (5 bp).

With share-based accounting, you can also model lot sizes, price limits and margin where your market and account settings support them.

For a deeper check, use **MCP or the local API** to sweep parameters, test rolling windows within the research period, and vary execution assumptions. Request a Deflated Sharpe Ratio report to account for recorded trials in the hypothesis family and across the workspace. If a backtest has saved evidence and its inputs are still available, use the same tools to rerun it, check reproducibility and identify symbols whose data changed.

## Give your coding assistant the chart selection

Select a date range, then click the ring in the lower-left corner to see the context available to an assistant. Once configured for the same running workspace, Claude Code, Codex, or another MCP client can read a structured snapshot of the page, symbol, selected dates and fill. It can help you evaluate factors, run backtests and record findings.

![Orrery’s Agent setup card shows the selected symbol CRYPTO:COIN_A and date range below the client list](docs/assets/orrery-agent-card.png)

By default, agents share a budget of **one out-of-sample backtest access per new hypothesis**. Once they use it, a person must increase the budget through the local API before they can test on the holdout again. Reading charts or saved results does not use this budget.

## Run the demo offline and review local code

After building Orrery, you can run the Turtle demo on your Mac without an account, network connection or Python. If you connect a data provider, external engine or AI service, check which data it can access and where it sends it.

Workspace-defined custom adapters and strategy subprocesses require trust. Review the adapter command in the prompt and inspect strategy files separately. When you revoke trust in workspace settings, the engine stops the process groups it manages once the change takes effect.

![Trust prompt in a separate demo workspace showing the custom adapter, data directory and launch arguments with temporary path IDs hidden](docs/assets/orrery-trust-sheet.png)

## Try the Demo

1. **Build the app and CLI.** On an Apple Silicon Mac running macOS 26 or later, [build Orrery from source](#build-from-source). The app includes the `qb` command.

2. **Enter the demo workspace.** From the repository root, run these commands in the same shell.

   ```sh
   export PATH="$PWD/app/.build/Orrery.app/Contents/MacOS:$PATH"
   cd examples/demo-workspace
   ```

3. **Run the four-hour Turtle breakout and inspect a fill.** Run this command on the bundled synthetic crypto data.

   ```sh
   qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
   ```

   Launch `app/.build/Orrery.app` from the checkout. Press ⌘O and choose the same `examples/demo-workspace` folder. In **Strategies** (策略), double-click **Demo · 4-hour Turtle breakout** and select a row in **Trades** (交易记录).

<details>
<summary>Release packages and first launch on macOS</summary>

Until binaries are published, use the source steps above. Once available, download `Orrery-0.1.0-macos-arm64.dmg` from [GitHub Releases](https://github.com/ShengenWu/quant-bench/releases) and verify it against `SHA256SUMS.txt`. Open the disk image, drag `Orrery.app` into **Applications** and copy `demo-workspace` to a writable folder such as Documents. Eject the image. If you use the fallback `Orrery-0.1.0-macos-arm64.zip`, unzip it first and copy the same two items.

Add `/Applications/Orrery.app/Contents/MacOS` to your `PATH`, enter your copy of `demo-workspace` and run the command in step 3. Launch Orrery from **Applications** and open that same folder with ⌘O. See `INSTALL.txt` for details. If macOS blocks an ad-hoc signed build on first launch, proceed only if you trust the source and have verified the file. Follow [Apple’s instructions](https://support.apple.com/en-us/102445) under **System Settings → Privacy & Security → Open Anyway**.

</details>

## For Developers

### Build from Source

Install Xcode with the macOS 26 SDK and Swift 6.2 or newer, plus Rust `1.100.1` as pinned in [rust-toolchain.toml](rust-toolchain.toml). From the repository root, build the arm64 app and its embedded CLI without launching the app.

```sh
QB_NO_LAUNCH=1 ./app/scripts/run-app.sh
```

Continue with [Try the Demo](#try-the-demo). For the standalone CLI, the following command produces `engine/target/release/qb`. The standalone release archive will be `qb-0.1.0-macos-arm64.tar.gz`.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml --bin qb
```

### Configure MCP

In the Agent card, copy the configuration or add it to a supported client, then load it in the client. For manual setup, configure the client to run the following stdio command with the path to your `qb` executable and the workspace currently open in Orrery.

```sh
qb mcp --workspace /path/to/demo-workspace
```

Update the client when you switch workspaces. Without the app, start `qb serve --workspace /path/to/demo-workspace` first. For an external engine, use `qb mcp --engine-url <url>`.

To increase the out-of-sample budget, a person can send a positive integer `delta` and a nonempty `reason` to `POST /api/v1/hypotheses/{id}/oos-grants` on the local API. See also the [workspace trust model](docs/02-contract-and-agent-protocol.md#工作区信任模型).

### Use the Python SDK

From the repository root, install the SDK and its PyArrow dependency in the Python 3.11+ environment that runs your strategy or adapter.

```sh
pip install -e sdk/python
```

For a strategy subprocess in a virtual environment, set `QB_PYTHON` to that interpreter before starting the engine. Once the matching wheel is available, you can install it with `python -m pip install ./quant_bench-0.1.0-py3-none-any.whl`.

### Package a release locally

Use a clean checkout, a local tag matching the Rust and Python versions, the pinned Rust toolchain with `rust-docs`, and a populated Cargo cache. Select a Python 3.11+ interpreter with `pip` and setuptools 77+ via `QB_PYTHON` if needed. Choose a new directory outside the checkout under an existing parent.

```sh
./app/scripts/package-release.sh --tag v0.1.0 --out /tmp/orrery-v0.1.0
```

The script builds from the tag and signs the app and CLI ad hoc by default. It mounts the DMG read-only, verifies the app and runs the demo on a writable copy, then detaches the image. The output contains the DMG, fallback ZIP, CLI archive, Python wheel, build details and checksums. Set `QB_SIGN_IDENTITY` for Developer ID signing, including the DMG. To request notarization, also set `QB_NOTARY_KEYCHAIN_PROFILE` to a configured keychain profile.

### Documentation

| Guide | What it covers |
| --- | --- |
| [Demo walkthrough](examples/demo-workspace/README.md) | Synthetic datasets, example backtests and the Python momentum strategy |
| [Write an adapter](docs/guides/write-adapter.en.md) | Connect a data source |
| [Write a strategy](docs/guides/write-strategy.en.md) | Run a Python strategy subprocess |
| [Design and protocol docs](docs/) | Engine, research objects and API contracts |
| [67 JSON Schemas](spec/) | Data formats shared by the app, engine and clients |
| [Python SDK](sdk/python) | SDK source and usage |

### License and attribution

Orrery is licensed under Apache-2.0. See [LICENSE](LICENSE), [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).

Charts use [TradingView Lightweight Charts™](https://www.tradingview.com/lightweight-charts/). Copyright © 2025 TradingView, Inc.
