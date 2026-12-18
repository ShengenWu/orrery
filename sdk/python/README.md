# Quant-Bench Python SDK

Use Python 3.11 or newer. Install from the repository root.

```sh
pip install -e sdk/python
```

Start the engine with `qb serve --workspace /path/to/research`. The client discovers the workspace's loopback daemon using `[storage].state_dir` in `quant-bench.toml`.

## Read a market panel

```python
from quant_bench import QuantBench

qb = QuantBench.connect(workspace="/path/to/research")
panel = qb.panel(start="2024-01-02", end="2024-03-28", fields=["close", "volume"])
print(panel.schema.metadata)
```

The engine uses the workspace's default universe and its market's primary source when IDs are omitted. The PyArrow table includes the point-in-time `member` flag. A request above 50 million panel cells returns HTTP 413. Use a shorter date window or request fewer fields.

Select a native 4h source with `source_id`. The `ts` column uses `Timestamp(ms, UTC)` for 4h bar starts and `Date32` for daily data. The Arrow metadata key `b"timeframe"` gives the panel period, such as `b"4h"` or `b"1d"`. The `start` and `end` arguments accept UTC calendar dates or exact RFC3339 timestamps. A date-only end includes every bar that starts on that UTC date.

## Save a factor

```python
member_rows = panel.filter(panel["member"])
factor = member_rows.select(["ts", "symbol", "close"]).rename_columns(
    ["date", "symbol", "value"]
)
registered = qb.save_factor("close_snapshot", factor, name="Daily close snapshot")
```

The workspace default is `artifacts/close_snapshot.parquet`. With `QuantBench.connect(url=...)`, pass an explicit `artifact_dir` on a filesystem the engine can read.

For a 4h factor artifact, retain the Arrow timestamp from `ts` or write an RFC3339 timestamp that matches a panel bar start exactly.

## Import a run

```python
result = qb.save_run(
    "External equity research",
    window={"in_sample": ["2024-01-02", "2024-03-28"]},
    equity={"path": "/path/to/equity.csv", "column": "equity"},
    created_by="python",
)
```

For daily target weights, pass `weights={"path": "/path/to/weights.csv"}` in place of `equity`. The file must be readable by the engine. HTTP errors raise `QuantBenchError` with `status_code` and `message`.

Engine backtest summaries include the run's `timeframe`. Trade records measure `holding_days` in bars across timeframes. The field name is retained through M6.1.
