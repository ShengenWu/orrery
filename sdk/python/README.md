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

The `ts` column uses `Timestamp(ms, UTC)` for 4h bar starts and `Date32` for daily and weekly data. The Arrow metadata key `b"timeframe"` gives the panel period. The `start` and `end` arguments accept UTC calendar dates or exact RFC3339 timestamps.

Pass `timeframe` in the JSON body of `POST /api/v1/panel` to select the target period. In this example, `engine_url` is the running workspace daemon URL and `us_5m` is the ID of a registered 5-minute source.

```python
import json
from urllib.request import Request, urlopen

import pyarrow as pa

request = Request(
    f"{engine_url}/api/v1/panel",
    data=json.dumps({
        "source_id": "us_5m",
        "timeframe": "1d",
        "start": "2024-01-02",
        "end": "2024-03-28",
        "fields": ["close", "volume"],
    }).encode(),
    headers={"Content-Type": "application/json"},
    method="POST",
)
with urlopen(request) as response:
    daily_panel = pa.ipc.open_stream(response).read_all()
```

Fine sources (`1m`, `5m`, and `1h`) require a target of `4h`, `1d`, or `1w`. The engine returns HTTP 400 when the requested period is finer than the source. Resampling drops the final bucket if the source bars stop before its scheduled end.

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

## 编写 Python 数据适配器

继承 `Adapter`，实现 `describe()`、`instruments()` 和 `read(req, sink)`。使用 `run(AdapterClass)` 作为脚本入口。`AdapterArgs.path` 是原始数据目录，`args.get("key")` 读取额外的 `--key value` 参数。

```python
from quant_bench import Adapter, Bar, InstrumentEntry, SourceDescription, run


class MySource(Adapter):
    def __init__(self, args):
        self.path = args.path

    def describe(self):
        return SourceDescription(
            "US", "1d", "America/New_York", "USD", "raw",
            ["open", "high", "low", "close", "volume", "pe"], "by_symbol",
            categorical_fields=["sector"],
        )

    def instruments(self):
        return [InstrumentEntry("US:SPY", "2024-01-02", "2024-01-02")]

    def read(self, req, sink):
        symbol, day = "US:SPY", "2024-01-02"
        if req.wants_symbol(symbol) and req.wants_date(day):
            sink.push(
                symbol, day, Bar.ohlcv(470, 473, 469, 472, 10_000),
                extra={"pe": 21.5}, categories={"sector": "Broad market"},
            )


if __name__ == "__main__":
    run(MySource)
```

实际读取时按 `req.symbols` 和 `req.start` / `req.end` 下推过滤，日期范围包含两端。每个标的的时间戳必须严格递增。`natural_order` 用 `by_symbol` 或 `by_time` 描述源的物理组织方式。可选的 `membership(name)` 返回 `MembershipRow` 列表，成员区间包含两端，`end=None` 表示仍然在内。

`BarSink.push` 支持标准 `Bar`、额外数值列 `extra` 和字符串分类列 `categories`。数值 `NaN` 和缺失值写为 Arrow null。也可以通过 `sink.write_batch(batch)` 或 `yield batch` 提供 PyArrow `RecordBatch`。用 `sink.schema` 构造批次以匹配列顺序、类型和可空性。三种写法可在同一次读取中按调用或产出顺序混用。`req.fields` 为空时读取所有数值列，分类列需要显式请求。SDK 在内存中收集本次读取的全部批次，成功后写出 Arrow IPC 流。

日线和周线的 `ts` 使用 `Date32`，接受 `date`、`YYYY-MM-DD` 或自 Unix epoch 起的整数天数。`4h` 及更细粒度的 `ts` 使用表示 bar 起点的 `Timestamp(ms, UTC)`，接受 `datetime`、RFC3339 时间戳或 UTC epoch 整数毫秒。无时区的 `datetime` 按 UTC 解释。当前引擎允许注册 `1d`、`4h`、`1h`、`5m` 和 `1m` 原始源，周线由引擎重采样生成。

引擎识别的保留字段包括 `amount`、`vwap`、`dividend`、`funding_rate`、`borrow_rate`、`limit_up`、`limit_down`。按对应语义声明为数值列。`adjustment` 可取 `raw`（不复权）、`split`（仅拆股复权）或 `total_return`（含拆股及分红再投资）。`total_return` 的价格已计入分红，引擎会将 `dividend` 置零以避免重复计算。

### 启动和测试

仓内 [sample_adapter.py](examples/sample_adapter.py) 提供两个标的、可缺失的分类字段和一张时点成分表。`serve` 从 stdin 读取逐行 JSON 请求，通过 stdout 返回 JSON 和 Arrow IPC。默认 stdio 模式会把适配器构造及请求处理期间的 `print()` 和 fd 1 输出重定向到 stderr。`test` 通过临时 `QB_REGISTRY` 调用 `qb source test`，用 `QB_BIN` 指定二进制或从 `PATH` 查找。

```sh
python sdk/python/examples/sample_adapter.py serve --path /path/to/data
QB_BIN=/path/to/qb python sdk/python/examples/sample_adapter.py test \
  --path /path/to/data --frequency 4h
```

### 注册数据源

将注册表的 `adapter` 指向一个可执行脚本，并用绝对路径指定装有 SDK 和 PyArrow 的解释器及适配器脚本。

```sh
#!/bin/sh
exec "/path/to/venv/bin/python" "/path/to/sample_adapter.py" "$@"
```

在 `registry.toml` 添加数据源，将绝对 `path` 指向原始数据目录。引擎会追加 `serve --path <dir>`，并将源元数据和额外配置键作为 `--key value` 传入。脚本自测的临时注册表用 `describe()` 提供默认元数据，显式选项随注册表传入。`name`、`adapter`、`field_aggregations` 和 `bars_per_year` 由注册表保留。

```toml
[sources.sample_us]
name = "Sample US bars"
market = "US"
frequency = "4h"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = "/path/to/data"
adapter = "/path/to/run-sample-adapter"
```

用 `qb source test sample_us` 验证注册后的数据源。
