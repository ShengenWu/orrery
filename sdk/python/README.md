# Orrery Python SDK

Use Python 3.11 or newer. Download the SDK wheel from the matching Orrery release and install it in your Python environment.

```sh
pip install quant_bench-0.1.0-py3-none-any.whl
```

For source development, run `pip install -e sdk/python` from the repository root.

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

## 编写 Python 子进程策略（`Strategy`）

继承 `quant_bench.strategy.Strategy`，实现 `on_bar(ctx)`。可通过 `on_start(ctx)`
读取参数和随机种子，通过 `on_end(ctx)` 返回写入运行证据的诊断字典。
`run_strategy(MyStrategy)` 接受策略类、无参工厂或策略实例。传入类或工厂可在
stdout 保护启用后构造策略。

默认能力 `target_weights` 返回 `Targets(weights, reasons={})`，标的键对应目标权重和
决策原因。设置 `capability = "orders"` 时返回 `Orders([Order(...)])`。订单支持
`OrderKind.market()`、`OrderKind.stop(price)`、`OrderKind.limit(price)`，
方向为 `buy` 或 `sell`，有效期为 `next_bar`（默认）或 `gtc`，可设置
`oco_group`。两类结果均可提供 `next_wakeup_bars`。

宿主在同一 stdin 上依次发送 JSON 握手、bar 头和结束消息。有数据的 bar 头之后紧跟
一段 Arrow IPC 流，只增量推送此前未发送的 bar。`BarContext.window()` 返回按时间升序的
长表，最多保留最近 `lookback_bars + 1` 个不同时间戳的所有标的行。
`BarContext.latest()` 只返回最新时间戳的行。空缓冲返回带握手所声明 schema 的空表。
`stream=false` 的步骤沿用缓冲，仍更新 `ctx.members`（当前成分集合）、持仓和状态。
`ts` 在日线和周线上为 `Date32`，在 4 小时线上为 `Timestamp(ms, UTC)`。

协议响应独占 stdout。默认 stdio 模式将策略回调、工厂中的 `print()` 和写到 fd 1 的
扩展输出重定向到 stderr。协议或策略异常会发送 error 响应，堆栈写入 stderr，
子进程以状态码 1 退出。

仓内 [top_n_strategy.py](examples/top_n_strategy.py) 使用 `close` 字段和 `score` 因子
对当前成分股排序，筛除非有限值，同分按标的代码排序，为前 `n` 只标的分配等权。

```sh
qb strategy scaffold --lang python --template pairs --name my-pairs
qb strategy scaffold --lang python --template rolling-ml --name my-model
qb strategy scaffold --lang python --template mvo --name my-optimizer
```

三个模板均生成 `strategy.py`、`strategy.toml` 和 `README.md`。默认写到
`strategies/<name>`，可用 `--out` 指定目录。`--force` 允许更新非空目录内的模板文件。
`pairs` 使用滚动 OLS 和价差 z-score，SDK 之外只需 Python 标准库。
`rolling-ml` 使用已成熟的历史收益标签，运行时需要 `pip install lightgbm numpy`。
`mvo` 以行业和 Beta 中性为约束，并在目标函数中惩罚换手，运行时需要
`pip install cvxpy numpy`。由策略宿主启动脚本，配置命令需指向安装了 SDK 及所需
可选包的解释器，工作目录需能解析脚本路径。`strategy.toml` 预留给 M7.1b 工作区注册。

## Save ML predictions and run a backtest

`save_predictions` accepts a PyArrow table, pandas DataFrame, or polars DataFrame
with date, symbol and score columns. It validates and sorts the data, registers a
workspace artifact, and returns its content hash, factor ID, counts and warnings.
A local workspace connection is required. Missing scores become NaN; the default
maximum missing ratio is 0.5. Pass column names or an explicit `factor_id` as
keyword arguments when needed.

```python
panel = qb.panel(source_id="demo_us_daily", universe_id="demo_us_8",
                 start="2023-03-01", end="2024-12-31", fields=["close"])
predictions = panel.filter(panel["member"]).select(["ts", "symbol", "close"])
result = qb.save_predictions(
    predictions, date_col="ts", score_col="close",
    backtest={
        "source_id": "demo_us_daily", "universe_id": "demo_us_8",
        "window": {"in_sample": ["2023-03-01", "2024-12-31"]},
        "strategy": {
            "spec_version": 2, "id": "ml_example", "name": "ML example",
            "signals": [{"factor_id": "$factor_id", "weight": 1.0}],
            "portfolio": {
                "select": {"type": "rank", "long": {"type": "top_n", "n": 3}},
                "sizing": {"type": "equal"},
                "rebalance_config": {"schedule": {"type": "calendar", "period": "month", "nth_bar": 1}},
            },
        },
    },
)
print(result["factor_id"], result["warnings"], result["run"])
```

This example uses the demo workspace and its synthetic daily data. The backtest request must follow the engine's run API. Exact `"$factor_id"`
string values are replaced recursively in a copy of the request. If the backtest
fails, the exception carries `factor_id` and the registered factor remains.
Date-only artifacts support daily and weekly panels. Four-hour panels require
explicit bar timestamps; use `save_factor` with matching timestamps for those.
