# Write a data adapter

[中文](write-adapter.md) · [Data model and formats](../06-data-model.md)

A Rust adapter reads your raw files in place and emits Arrow IPC in the engine's standard schema. The [demo workspace](../../examples/demo-workspace) uses the built-in `standard` adapter, so it can be opened before granting trust or installing Python.

## 1. Generate a Rust project

```sh
qb source scaffold ~/qb-adapters/my_source
cd ~/qb-adapters/my_source
```

The generated project uses `qb-adapter-sdk` and provides a starting implementation in `src/main.rs`.

## 2. Implement the `Adapter` trait

```rust
impl Adapter for MySource {
    fn describe(&self) -> Result<SourceDescription>;
    fn instruments(&self) -> Result<Vec<InstrumentEntry>>;
    fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> Result<()>;
    fn membership(&self, name: &str) -> Result<Vec<MembershipRow>>;
}
```

`describe` declares market, frequency, time zone, currency, adjustment, fields, and natural order. `instruments` lists each symbol's coverage dates. Implement optional `membership` for historical universe membership.

- Push filters into file reads. For `NaturalOrder::BySymbol`, open only the symbols in `req.symbols` (`None` means all). For `NaturalOrder::ByTime`, open only files in the inclusive date range. The request provides `wants_symbol`, `wants_date`, and `wants_date_str`.
- Emit global IDs such as `US:AAPL` with the market prefix declared in `describe`. Use `Ts::Date` for daily bars and `Ts::Millis` for intraday bar starts in UTC milliseconds. Timestamps must be strictly increasing within each symbol. Use per-share prices and volume in shares or coins. Missing optional values use `None`.
- Keep `instruments` fast. For date-partitioned files, build an index on the first scan and reuse it. Send logs to stderr and reserve stdout for the wire protocol.
- Read extra registry keys via `args.get("calendar")` for an entry such as `calendar = "nyse"`. The engine passes these as `--calendar nyse`.

## 3. Test locally

```sh
cargo run --release -- test --path /path/to/raw/data
cargo run --release -- test --path /path/to/raw/data --symbols US:AAPL,US:MSFT
```

The test calls `describe` and `instruments`, samples full histories and a recent cross-section, validates the results, and reports timings and `RESULT: PASS` or `RESULT: FAIL`.

## 4. Build and register

```sh
cargo build --release
qb source register my_source \
  --name "My data source" --market US --frequency 1d --timezone America/New_York \
  --currency USD --adjustment split \
  --path /path/to/raw/data --adapter ~/qb-adapters/my_source
```

`--adapter` accepts an executable or a Cargo project directory. For a Cargo project the engine runs `target/release/<package-name>`. Registration runs sample checks, and `--force` allows registration despite a failed check. After changes, rebuild and run `qb source test my_source` to validate the new executable.

## 5. Run the adapter

On first use the engine starts `<adapter> serve --path <path> --market … [--key value]…`. This process receives line-delimited JSON on stdin and sends Arrow IPC streams on stdout for reads. If the adapter exits unexpectedly, the engine reports the request failure and can restart it on a later read.

Configure credentials in `registry.toml`. Each time the engine starts a credentialed source's `serve` process, it sends `{"op":"init","args":{…}}` over stdin before the first operation. Current SDKs merge these arguments before constructing the adapter. Handwritten adapters must merge `args`, giving the init values precedence over matching command-line arguments, and respond with `{"ok":true,"result":{"init":true}}`. Tables and arrays retain their JSON structure. Sources without credentials keep the existing startup protocol. The standalone `test` command leaves stdin unread. To test a source with credentials, register it in `registry.toml`, authorize the workspace locally, and run `qb source test <id>`. See [credential initialization and diagnostic redaction](../02-contract-and-agent-protocol.md#适配器凭据初始化).

## 6. Write an event source with the Rust SDK

Return `SourceKind::Events` in `describe` and set `kind = "events"` in the source registry entry. Use `frequency = "events"` or omit it. Declare numeric and categorical event columns rather than an OHLCV schema. The trait still requires `read`; implement event reads in `read_events(&self, req: &ReadRequest, sink: &mut EventSink) -> Result<()>`.

Send each symbol, `event_time` and `available_at` in UTC epoch milliseconds, and the fields projected by the request. Filter request dates inclusively by the UTC date of `available_at`. If the registry supplies an explicit positive `delay` such as `1d`, the adapter may omit the whole `available_at` column, including on empty streams via `EventSink::omit_available_at()`. In that case filter by `event_time`. Use `EventValue::Null` for missing projected values.

The engine aligns visibility to the target bar's end using `available_at` or `event_time + delay`. Retain revisions as separate rows with their own availability timestamps. The same `cargo run --release -- test --path …` command calls the SDK's `self_test`, which exercises `read_events` and validates the Arrow event output. [Event-source contract](../02-contract-and-agent-protocol.md#事件型数据源m73b)

## 7. Write a Python adapter

The Python SDK supports `bars` and `events`. The default `kind` is `"bars"`. Bars adapters implement `read` using `BarSink`. See the [SDK implementation](../../sdk/python/src/quant_bench/adapter.py) and the [synthetic bars adapter](../../sdk/python/examples/sample_adapter.py).

In your Python 3.11+ environment, install the release wheel with `pip install quant_bench-0.1.2-py3-none-any.whl`. For source development, run `pip install -e sdk/python` from the repository root. Run the source checkout's sample from that root with `qb` on `PATH`.

```sh
python3 sdk/python/examples/sample_adapter.py test --path examples/demo-workspace/data --frequency 4h
```

The sample produces its own bars. The test uses a temporary registry and invokes `qb source test`. It finds `qb` on `PATH` or via `QB_BIN`.

### Event sources

Set `kind = "events"` in the registry and in `SourceDescription`. Set `frequency` to `"events"` or leave it empty. Build projected PyArrow batches in `read_events` and emit them with `EventSink.write_batch`. `sink.schema` supplies the event key and field types for the request. This example emits an initial release and a revision with the same `event_time`.

```python
from datetime import datetime, timezone

import pyarrow as pa

from quant_bench import Adapter, EventSink, InstrumentEntry, ReadRequest, SourceDescription, run


class Earnings(Adapter):
    def __init__(self, args):
        self.symbol = "US:AAPL"

    def describe(self):
        return SourceDescription(
            "US", "events", "UTC", "USD", "raw", ["eps"], "by_symbol",
            ["rating"], kind="events",
        )

    def instruments(self):
        return [InstrumentEntry(self.symbol, "2024-01-02", "2024-01-04")]

    def read(self, req, sink):
        raise NotImplementedError

    def read_events(self, req: ReadRequest, sink: EventSink) -> None:
        event_time = datetime(2024, 1, 2, 15, tzinfo=timezone.utc)
        releases = [
            (datetime(2024, 1, 3, 21, tzinfo=timezone.utc), 2.0, "initial"),
            (datetime(2024, 1, 4, 20, tzinfo=timezone.utc), 1.8, "revised"),
        ]
        schema = sink.schema
        columns = {field.name: [] for field in schema}
        for available_at, eps, rating in releases:
            if req.wants_symbol(self.symbol) and req.wants_date(available_at.date().isoformat()):
                row = dict(symbol=self.symbol, event_time=event_time,
                           available_at=available_at, eps=eps, rating=rating)
                for name in columns:
                    columns[name].append(row[name])
        sink.write_batch(pa.RecordBatch.from_arrays(list(columns.values()), schema=schema))


if __name__ == "__main__":
    run(Earnings)
```

With explicit availability, every `available_at` must be present and at or after `event_time`. Filter by the UTC date of `available_at`. With a positive registry `delay`, such as `delay = "1d"`, call `sink.omit_available_at()` before reading `sink.schema` to omit the entire column, then filter by the UTC date of `event_time`. Save the example as `earnings.py` and run `python3 earnings.py test --path .`. For the version that omits the column, pass `--delay 1d` to the self-test.

## 8. Use a workspace-local registry

Add or override entries in the `registry.toml` next to `quant-bench.toml`. The engine replaces whole source, universe, and market entries with matching IDs and resolves local relative paths from the workspace directory. See the [demo registry](../../examples/demo-workspace/registry.toml) for local paths and market overrides. `qb source register` writes the global registry. Edit the local file directly to define a workspace-only source.

A local custom adapter stays disabled before trust, including when it shadows a same-ID global source. Review the registry and executable, then grant trust via the app prompt or run `qb workspace trust --workspace /path/to/workspace`. The trust record binds the exact bytes of the local registry. Edit and reload the registry to refresh its configuration, then review and grant trust again after any byte change. `qb workspace untrust` revokes trust and terminates in-flight local adapter process groups on macOS. [Workspace trust contract](../02-contract-and-agent-protocol.md#工作区信任模型)
