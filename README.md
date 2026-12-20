# Quant-Bench

[中文](README.zh-CN.md)

Quant-Bench is a contract-driven, agent-native quantitative research workbench. A Rust engine serves the same typed contracts to the native macOS 26 SwiftUI app, agents over MCP, the `qb` CLI, and the Python SDK. The app uses Liquid Glass navigation and embeds TradingView Lightweight Charts for offline review of candles, fills, and factors. People and agents share the chart selection and run context. [TradingView](https://www.tradingview.com/)

## Download for macOS

Use an Apple Silicon (`arm64`) Mac with macOS 26.0 or newer. Download `QuantBench-0.1.0-macos-arm64.zip` for the app and demo workspace, and `qb-0.1.0-macos-arm64.tar.gz` for the standalone CLI. Extract the archives and open `QuantBench.app` or add `qb` to your `PATH`. [GitHub Releases](https://github.com/ShengenWu/quant-bench/releases)

If Gatekeeper blocks the verified ad-hoc build, try opening it once, then go to System Settings → Privacy & Security → Open Anyway. The archives include bilingual `INSTALL.txt` instructions for the app and CLI. [Apple’s Gatekeeper instructions](https://support.apple.com/en-us/102445)

For Python strategies or adapters, download the matching wheel from the same release and run `pip install quant_bench-0.1.0-py3-none-any.whl` in your Python 3.11+ environment. For SDK development from a source checkout, run `pip install -e sdk/python` from the repository root.

## 1-Minute Quickstart

Use the Quant-Bench app or put `qb` on your `PATH`. The [demo workspace](examples/demo-workspace) ships with synthetic market data and a ready-to-run 4-hour Turtle strategy.

- **App.** Launch Quant-Bench, press ⌘O (File → Open Workspace), and select `demo-workspace` from the app archive or `examples/demo-workspace` in your source checkout. Pick `demo_us_8` or `demo_crypto_4` to view the data. The app can show the saved runs in the same workspace.
- **CLI.** Run the backtest from the demo workspace. A standalone `qb backtest` can run without a daemon.

```sh
cd /path/to/demo-workspace
qb backtest --workspace . --spec specs/02_rule_turtle_4h.json
```

The [demo walkthrough](examples/demo-workspace/README.md) shows how to run the sector-diversified strategy, the out-of-sample research example, and the Python momentum strategy.

## Core v1 Capabilities

- **Market data and factors.** Build `4h`, `1d`, or `1w` timelines with session-aware resampling. The factor DSL supports `intraday`, multi-timeframe `tf`, cross-symbol `ref`, lagged `x[k]`, and duration literals. Categorical `Dataset` labels join as of their effective dates. Event sources use both `event_time` and `available_at` for point-in-time alignment.
- **StrategySpec v2.** Use `select.rank` for grouped or long/short rankings and `select.rule` for per-symbol entry and exit rules. The seven sizing methods are `equal`, `signal`, `inv_vol`, `risk_parity`, `fixed`, `vol_target`, and `atr_risk`. Use `budget` for portfolio limits and `scale`, `exit`, `overlay`, or position and portfolio state variables to express execution rules. Fills carry [14 reason codes](docs/02-contract-and-agent-protocol.md#交易原因码表m66).
- **Shares accounting.** Model position quantities, margin and liquidation, transaction costs, financing, dividends, and market constraints such as price limits and lot sizes. New v2 backtests with `accounting = "shares"` enable the market's constraint preset by default.
- **Python strategy subprocesses.** In a trusted workspace, a local strategy can consume incremental Arrow windows, return target weights or orders, and save evidence for replay.
- **Research discipline.** Record `Hypothesis`, `Finding`, and `FactorEval` objects. Agent runs tied to a hypothesis start with `oos_budget = 1` by default. Formal runs freeze data, configuration, and strategy evidence for `/replay`. Deflated Sharpe Ratio (DSR) accounts for multiple trials. `Sweep` supports grid search, walk-forward, and stability analysis for declarative strategies.
- **Workspaces.** Switch workspaces live in the app. A local `registry.toml` overrides whole source, universe, and market entries by ID. The engine disables sources that conflict with workspace Dataset fields and keeps other sources available.

## Workspace Trust Model

For workspace-defined custom adapters and strategy subprocesses: **Nothing executes before you trust an untrusted workspace**. This includes Cargo build scripts for local adapters. Built-in `standard` sources and existing global sources remain available; a disabled local entry still overrides a global entry with the same ID.

The per-user `trusted-workspaces.json` associates a canonical workspace path with the exact SHA-256 of the raw local `registry.toml` bytes (or a null digest when there is no local layer). The engine compares the digest strictly, including changes to whitespace and comments, and rechecks on reload. Grant trust locally through the app prompt or `qb workspace trust --workspace <dir>`. HTTP and MCP expose read-only trust status.

`qb workspace untrust --workspace <dir>` revokes trust and tells the running engine to terminate in-flight local custom adapters and strategy subprocesses by process group before the registry reload completes. Affected strategy requests return HTTP 409. Trusted code runs with the engine user's OS permissions. Descendants that call `setsid` can escape process-group termination. [Trust and reload details](docs/02-contract-and-agent-protocol.md#工作区信任模型)

The demo's two sources use `standard`, so opening it and running its first three examples require no trust or Python. Before running `04_subprocess_momentum.json`, review the strategy, install the SDK in the selected Python environment, and run `qb workspace trust` for the demo.

## Requirements & Build

Use an Apple Silicon (`arm64`) Mac with macOS 26 or newer. For the app, use Xcode with the macOS 26 SDK and Swift 6.2 or newer. [`rust-toolchain.toml`](rust-toolchain.toml) pins Rust to `1.100.1`. Python 3.11+ and `pyarrow` are optional for the SDK and Python examples.

```sh
cargo build --locked --release --manifest-path engine/Cargo.toml --bin qb
export PATH="$PWD/engine/target/release:$PATH"
./app/scripts/run-app.sh
```

For MCP over stdio, start `qb serve --workspace <dir>` and configure the agent to run `qb mcp --workspace <dir>`. Use the compiled `qb` path in the agent's MCP configuration if needed.

### Package a release locally

From a clean checkout with the release tag available locally, use the pinned Rust toolchain with `rust-docs` and a populated Cargo cache. Set `QB_PYTHON` if needed to select a Python 3.11+ interpreter with `pip` and setuptools 77 or newer already installed. Choose a new output directory under an existing parent outside the checkout.

```sh
./app/scripts/package-release.sh --tag v0.1.0 --out /tmp/quant-bench-v0.1.0
```

The script builds from the tagged source, tests the archives and wheel, and writes five local files. The default is ad-hoc signing. For Developer ID signing, set `QB_SIGN_IDENTITY`. To request notarization with that identity, also set `QB_NOTARY_KEYCHAIN_PROFILE` to a configured keychain profile.

## Documentation

| Guide | English | 中文 |
| --- | --- | --- |
| Write a data adapter | [English](docs/guides/write-adapter.en.md) | [中文](docs/guides/write-adapter.md) |
| Write a strategy subprocess | [English](docs/guides/write-strategy.en.md) | [中文](docs/guides/write-strategy.md) |

[Design and protocol docs](docs/) · [Demo workspace](examples/demo-workspace) · [Python SDK](sdk/python) · [67 JSON Schemas](spec/)

## License

Quant-Bench is licensed under Apache-2.0. See [LICENSE](LICENSE), [NOTICE](NOTICE), and [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).
