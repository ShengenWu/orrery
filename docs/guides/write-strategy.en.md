# Write a Python strategy subprocess

[中文](write-strategy.md) · [Python SDK](../../sdk/python) · [Run request](../../spec/BacktestRequest.schema.json)

## Scaffold a strategy

From your workspace, run:

```sh
qb strategy scaffold --lang python --template pairs --name my_pairs
```

The three templates are `pairs` (trailing OLS pair trading), `rolling-ml` (rolling training with LightGBM), and `mvo` (mean-variance optimization with CVXPY). Choose a lowercase ID of 1–64 ASCII letters, digits, underscores, or hyphens. The default output is `strategies/<id>/`, relative to the current directory.

```text
<workspace>/strategies/<id>/
  strategy.py
  strategy.toml
  README.md
```

Install the SDK and any template dependencies in your selected Python 3.11+ environment. In `strategy.toml`, set `lookback_bars` and declare the market `fields`, registered `factors`, and default `params` the strategy uses. The scaffold writes `command = ["python", "strategy.py"]`. Remove that line to use `QB_PYTHON` or the default `python3`.

## Bind a backtest to a local ID

Set the strategy's `spec_version` to `2` and provide `portfolio` (which may be empty). `StrategySpec.subprocess` resolves the worker by `strategy_id` inside the current workspace. The HTTP and MCP request schema uses `deny_unknown_fields`, so `command`, `argv`, `path`, `cmd`, `args`, and `exe` are rejected in `subprocess`. Optional `params` override TOML parameter defaults by key. Optional `timeout_ms` sets the per-response timeout (default 30,000 ms).

Omit nonempty `signals` and the declarative `portfolio.select`, `sizing`, `scale`, `exit`, `overlay`, and `rebalance_config` fields. Target-weight strategies may use `portfolio.budget`. The [demo request](../../examples/demo-workspace/specs/04_subprocess_momentum.json) provides a complete example.

## Configure the local process

- Only workspace-authored `strategy.toml` can set `command`. Its first element must be `python`, `python3`, the configured `QB_PYTHON`, or an executable inside the strategy directory. For a Python interpreter command, use a local script. Before the script, pass only `-u`, `-B`, `-O`, `-OO`, `-s`, `-S`, or `-q`. An optional `--` ends the flag list. Inline commands (`-c`) and module execution (`-m`) are rejected.
- The strategy directory and its contents must be real directories or regular files. Symlinks are rejected. Files included in the hash must total at most 64 MiB. Dotfiles, `__pycache__`, and `.pyc` files are skipped by hashing. The TOML file has its own hash.
- The process starts in its strategy directory. The engine keeps `PATH`, `HOME`, `LANG`, `TMPDIR`, and `QB_*` from the host environment and adds `PYTHONHASHSEED=0`. Install the SDK in the selected interpreter, because the engine clears `PYTHONPATH`. With a daemon, set `QB_PYTHON` before starting the daemon.

## Read the window and return a decision

Subclass `quant_bench.strategy.Strategy` and call `run_strategy` in the script entry point. The SDK receives the initial Arrow IPC history through the decision bar, then only bars since the previous callback. `ctx.window()` retains up to `lookback_bars + 1` timestamps across callbacks, and `ctx.latest()` selects the newest timestamp. Use `ctx.members` for current universe membership. Return `next_wakeup_bars: n` via the decision object to run again on the *n*th new bar. Holdings drift with prices between callbacks.

Use `Targets` for the default `target_weights` capability. The engine applies targets using the effective execution configuration, at the earliest on the next bar. For `orders`, declare `capability = "orders"`, return `Orders`, and use `accounting = "shares"`. These orders become eligible on the next bar.

## Universe Membership Mask

When the engine supplies the mask, `ctx.window()` and `ctx.latest()` end with a non-nullable Boolean column, `in_universe`. It indicates whether the symbol belonged to the universe at the row's `ts`. The lookback window may contain rows from before a symbol joined or after it left. Before selecting symbols at a historical timestamp, keep rows where `in_universe == True`. Use `ctx.window(only_members=True)` to apply this filter at each row's timestamp. For candidate selection on the current bar, use `ctx.members` to confirm current membership.

By default, `ctx.window()` retains all rows. Older engines send Arrow data without a membership mask. The raw window remains readable, and `ctx.window(only_members=True)` raises `ValueError`. The helper also raises this error before the first Arrow stream arrives. If the SDK does not advertise mask support, run evidence warns of membership look-ahead risk. Choose a different name for custom fields or factors in `strategy.toml` because `in_universe` is reserved.

## Trust, replay, and diagnose failures

Review the workspace and strategy, then grant trust via the app prompt or `qb workspace trust --workspace <dir>`. An untrusted run returns HTTP 409 before launching the strategy. On macOS, `qb workspace untrust --workspace <dir>` during a long run tells the running engine to terminate its strategy and local adapter process groups. The interrupted request returns HTTP 409. A descendant that creates a new session with `setsid` can escape group termination. Trusted code runs with the engine user's OS permissions. [Workspace trust contract](../02-contract-and-agent-protocol.md#工作区信任模型)

A saved run records SHA-256 evidence for strategy files (`code`), `strategy.toml` (`config`), and the dependency list (`deps`), which includes the interpreter version for Python. Replay checks trust and these hashes. Drift returns HTTP 409 with the affected categories by default. If you intentionally accept drift, pass `allow_strategy_drift: true` in the replay request and inspect the reported changes.

For failed formal runs, inspect `<state_dir>/runs/failed/<run_id>/` for partial equity and trade records, `error.json`, and `stderr.log` capped at 1 MiB. The engine keeps the latest 20 failed runs. Grid, walk-forward, and stability `Sweep` requests with subprocess strategies are rejected before any worker starts.

## Run the demo

In the Python environment that will run the strategy, install the release wheel with `pip install quant_bench-0.1.2-py3-none-any.whl`. For source development, install with `pip install -e sdk/python` from the repository root. The example starts at the repository root.

```sh
cd examples/demo-workspace
qb workspace trust
qb backtest --workspace . --spec specs/04_subprocess_momentum.json
```

[The demo strategy directory](../../examples/demo-workspace/strategies/demo_momentum/) contains a deterministic 20-session momentum Top-3 with equal weights. It reuses `demo_us_daily` and `demo_us_8`. [Demo walkthrough](../../examples/demo-workspace/README.md)
