import io
import json
import os
import shlex
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from contextlib import nullcontext
from datetime import date, datetime, timezone
from pathlib import Path
from unittest.mock import patch

import pyarrow as pa

from quant_bench import (
    Adapter,
    AdapterArgs,
    AdapterError,
    Bar,
    EventSink,
    InstrumentEntry,
    MembershipRow,
    ReadRequest,
    SourceDescription,
    bar_schema_with_categories,
    resolve_fields,
    run,
    serve,
)

SAMPLE = Path(__file__).resolve().parents[1] / "examples" / "sample_adapter.py"
BAR = Bar.ohlcv(10, 11, 9, 10, 100)
DAY = "2024-01-02"
SYMBOL = "US:AAPL"
STREAM_HEADER = {"ok": True, "stream": True}


class TestSource(Adapter):
    frequency = "1d"

    def describe(self):
        return SourceDescription(
            "US", self.frequency, "America/New_York", "USD", "raw",
            ["open", "high", "low", "close", "volume", "pe", "vwap"],
            "by_symbol", ["sector"], ["core"],
        )

    def instruments(self):
        return [InstrumentEntry(SYMBOL, DAY, DAY)]

    def membership(self, name):
        if name == "core":
            return [MembershipRow(SYMBOL, DAY)]
        return super().membership(name)

    def read(self, req, sink):
        if req.wants_symbol(SYMBOL) and req.wants_date(DAY):
            ts = DAY if self.frequency == "1d" else DAY + "T00:00:00Z"
            sink.push(SYMBOL, ts, BAR, extra={"pe": float("nan")})


def exchange(adapter, *requests):
    messages = b"".join(
        (json.dumps(request).encode() if isinstance(request, dict) else request) + b"\n"
        for request in requests
    )
    output = io.BytesIO()
    serve(adapter, io.BytesIO(messages), output)
    output.seek(0)
    return output


def one_batch(schema, day):
    return pa.RecordBatch.from_arrays([[SYMBOL], [day], [10.0]], schema=schema)


class AdapterTests(unittest.TestCase):
    def assert_error(self, output, message):
        response = json.loads(output.readline())
        self.assertEqual(set(response), {"ok", "error"})
        self.assertIs(response["ok"], False)
        self.assertIn(message, response["error"])

    def read_table(self, output):
        self.assertEqual(json.loads(output.readline()), STREAM_HEADER)
        with pa.ipc.open_stream(output) as reader:
            return reader.read_all()

    def test_adapter_args(self):
        for command in ("serve", "test"):
            with self.subTest(command=command):
                op, args = AdapterArgs.parse_from(
                    [command, "--path", "data with spaces", "--frequency", "4h", "--tag", "a b"]
                )
                self.assertEqual(op, command)
                self.assertEqual(args.path, Path("data with spaces"))
                self.assertEqual(args.extra, {"frequency": "4h", "tag": "a b"})
                self.assertEqual(args.get("frequency"), "4h")
                self.assertIsNone(args.get("absent"))
        for argv in ([], ["wrong"], ["serve"], ["test", "--path"], ["serve", "--path", ".", "--tag"],
                     ["serve", "--path", ".", "position"], ["serve", "--path", ".", "-tag", "x"]):
            with self.subTest(argv=argv), self.assertRaises(AdapterError):
                AdapterArgs.parse_from(argv)

    def test_resolve_fields_and_pushdown_helpers(self):
        desc = TestSource().describe()
        default = resolve_fields(desc, ReadRequest())
        self.assertEqual(default, desc.fields)
        self.assertIsNot(default, desc.fields)
        self.assertNotIn("sector", default)
        self.assertEqual(
            resolve_fields(desc, ReadRequest(fields=["sector", "close", "pe"])),
            ["sector", "close", "pe"],
        )
        with self.assertRaisesRegex(AdapterError, "missing"):
            resolve_fields(desc, ReadRequest(fields=["missing"]))

        req = ReadRequest([SYMBOL], "2024-01-02", "2024-01-04")
        self.assertTrue(req.wants_symbol(SYMBOL))
        self.assertFalse(req.wants_symbol("US:MSFT"))
        self.assertTrue(ReadRequest().wants_symbol(SYMBOL))
        self.assertFalse(ReadRequest(symbols=[]).wants_symbol(SYMBOL))
        self.assertTrue(req.wants_date("2024-01-02"))
        self.assertTrue(req.wants_date("2024-01-04"))
        self.assertFalse(req.wants_date("2024-01-01"))
        self.assertFalse(req.wants_date("2024-01-05"))
        self.assertEqual(ReadRequest(symbols=[]).to_dict(), {"symbols": []})

    def test_json_records_omit_absent_options(self):
        class InstrumentSource(TestSource):
            def describe(self):
                desc = super().describe()
                desc.categorical_fields.clear()
                return desc

            def instruments(self):
                return [
                    InstrumentEntry(SYMBOL, DAY, DAY),
                    InstrumentEntry("US:MSFT", DAY, DAY, name="Microsoft", kind="stock",
                                    lot_size=100, tick_size=0.01, multiplier=1,
                                    margin_rate=0.5, shortable=False),
                ]

        output = exchange(
            InstrumentSource(), {"op": "describe"}, {"op": "instruments"},
            {"op": "membership", "name": "core"},
        )
        desc = json.loads(output.readline())["result"]
        self.assertNotIn("categorical_fields", desc)
        self.assertEqual(desc["memberships"], ["core"])
        legacy, full = json.loads(output.readline())["result"]
        self.assertEqual(legacy, {"symbol": SYMBOL, "start": DAY, "end": DAY})
        self.assertEqual(full, {
            "symbol": "US:MSFT", "start": DAY, "end": DAY, "name": "Microsoft", "kind": "stock",
            "lot_size": 100, "tick_size": 0.01, "multiplier": 1, "margin_rate": 0.5, "shortable": False,
        })
        self.assertIs(full["shortable"], False)
        self.assertEqual(json.loads(output.readline())["result"], [{"symbol": SYMBOL, "start": DAY}])

    def test_arrow_schema(self):
        for frequencies, ts_type in (
            (("1d", "1w"), pa.date32()),
            (("4h", "1h", "5m", "1m"), pa.timestamp("ms", tz="UTC")),
        ):
            for frequency in frequencies:
                with self.subTest(frequency=frequency):
                    self.assertEqual(
                        bar_schema_with_categories(frequency, ["pe", "sector", "close"], ["sector"]),
                        pa.schema([
                            pa.field("symbol", pa.string(), nullable=False),
                            pa.field("ts", ts_type, nullable=False),
                            pa.field("pe", pa.float64()),
                            pa.field("sector", pa.string()),
                            pa.field("close", pa.float64()),
                        ]),
                    )
        self.assertTrue(Bar.is_standard("split_ratio"))
        self.assertFalse(Bar.is_standard("pe"))

    def test_push_standard_extra_and_categories(self):
        table = self.read_table(exchange(
            TestSource(), {"op": "read", "fields": ["close", "sector", "pe", "vwap"]},
        ))
        self.assertEqual(table.to_pylist(), [{
            "symbol": SYMBOL, "ts": date(2024, 1, 2), "close": 10, "sector": None,
            "pe": None, "vwap": None,
        }])

    def test_timestamp_inputs(self):
        cases = [
            ("1d", [date(2024, 1, 2), "2024-01-03", 19726],
             [date(2024, 1, 2), date(2024, 1, 3), date(2024, 1, 4)],
             [datetime(2024, 1, 2), "2024-01-02T00:00:00Z", "20240102"]),
            ("4h", [datetime(2024, 1, 2), "2024-01-02T05:30:00+01:30", 1704182400000],
             [datetime(2024, 1, 2, hour, tzinfo=timezone.utc) for hour in (0, 4, 8)],
             [date(2024, 1, 2), DAY, "2024-01-02T00:00:00"]),
        ]
        for frequency, times, expected, mismatches in cases:
            with self.subTest(frequency=frequency):
                class TimestampSource(TestSource):
                    def read(self, req, sink):
                        for ts in times:
                            sink.push(SYMBOL, ts, BAR)
                        for ts in mismatches:
                            with testcase.assertRaises(ValueError):
                                sink.push(SYMBOL, ts, BAR)

                testcase = self
                adapter = TimestampSource()
                adapter.frequency = frequency
                table = self.read_table(exchange(adapter, {"op": "read"}))
                self.assertEqual(table["ts"].to_pylist(), expected)

    def test_empty_stream_can_be_followed_by_another_response(self):
        output = exchange(TestSource(), {"op": "read", "symbols": []}, {"op": "describe"})
        table = self.read_table(output)
        self.assertEqual(table.num_rows, 0)
        self.assertEqual(table.schema, bar_schema_with_categories("1d", TestSource().describe().fields))
        self.assertEqual(output.getvalue()[output.tell() - 8:output.tell()], b"\xff\xff\xff\xff\x00\x00\x00\x00")
        self.assertTrue(json.loads(output.readline())["ok"])
        self.assertEqual(output.read(), b"")

    def test_push_write_and_yield_order(self):
        class MixedSource(TestSource):
            def read(self, req, sink):
                sink.push(SYMBOL, "2024-01-02", BAR)
                yield one_batch(sink.schema, date(2024, 1, 3))
                sink.push(SYMBOL, "2024-01-04", BAR)
                sink.write_batch(one_batch(sink.schema, date(2024, 1, 5)))
                sink.push(SYMBOL, "2024-01-06", BAR)

        output = exchange(MixedSource(), {"op": "read", "fields": ["close"]})
        self.assertEqual(json.loads(output.readline()), STREAM_HEADER)
        with pa.ipc.open_stream(output) as reader:
            self.assertEqual(
                [batch.column(1)[0].as_py() for batch in reader],
                [date(2024, 1, i) for i in range(2, 7)],
            )

    def test_flush_rows_aligns_with_rust(self):
        class LargeSource(TestSource):
            def read(self, req, sink):
                for day in range(65_537):
                    sink.push(SYMBOL, day, BAR)

        output = exchange(LargeSource(), {"op": "read", "fields": ["close"]})
        self.assertEqual(json.loads(output.readline()), STREAM_HEADER)
        with pa.ipc.open_stream(output) as reader:
            first, final = list(reader)
        self.assertEqual((first.num_rows, final.num_rows), (65_536, 1))
        self.assertEqual(final.column(1).cast(pa.int32()).to_pylist(), [65_536])

    def test_schema_rejects_wrong_name_type_order_or_nullability(self):
        class WrongBatch(TestSource):
            wrong_schema = None

            def read(self, req, sink):
                if self.wrong_schema is not None:
                    yield pa.RecordBatch.from_arrays(
                        [pa.array([], type=column.type) for column in self.wrong_schema],
                        schema=self.wrong_schema,
                    )

        schema = bar_schema_with_categories("1d", ["close"])
        for bad_schema in (
            schema.set(2, pa.field("other", pa.float64())),
            schema.set(2, pa.field("close", pa.int64())),
            schema.set(0, schema[0].with_nullable(True)),
            pa.schema([schema[1], schema[0], schema[2]]),
        ):
            with self.subTest(schema=bad_schema):
                adapter = WrongBatch()
                adapter.wrong_schema = bad_schema
                output = exchange(adapter, {"op": "read", "fields": ["close"]}, {"op": "describe"})
                self.assert_error(output, "batch schema mismatch")
                self.assertTrue(json.loads(output.readline())["ok"])
                self.assertEqual(output.read(), b"")

    def test_error_during_read_discards_collected_batches_and_recovers(self):
        class FailsAfterYield(TestSource):
            def read(self, req, sink):
                sink.push(SYMBOL, DAY, BAR)
                batch = pa.RecordBatch.from_arrays(
                    [[SYMBOL], [date(2024, 1, 3)], [10.0]], schema=sink.schema
                )
                yield batch
                if req.start is None:
                    raise RuntimeError("read failed after returning a batch")

        output = exchange(
            FailsAfterYield(),
            {"op": "read", "fields": ["close"]},
            {"op": "describe"},
            {"op": "read", "fields": ["close"], "start": DAY},
        )
        self.assert_error(output, "read failed after returning a batch")
        self.assertTrue(json.loads(output.readline())["ok"])
        self.assertEqual(self.read_table(output).num_rows, 2)
        self.assertEqual(output.read(), b"")

    def test_bad_requests_and_nonfinite_json_do_not_end_session(self):
        class NonfiniteSource(TestSource):
            def instruments(self):
                return [InstrumentEntry(SYMBOL, DAY, DAY, lot_size=float("nan"))]

        output = exchange(
            NonfiniteSource(), b"", b'  ', b"{broken", b"\xff", b"[]",
            {"op": "other"}, {"op": "membership"}, {"op": "membership", "name": "other"},
            {"op": "read", "fields": ["absent"]}, {"op": "read", "symbols": SYMBOL},
            b'{"op":"read","start":NaN}', {"op": "instruments"}, {"op": "describe"},
        )
        for message in (
            "Expecting property", "utf-8", "JSON object", "unknown operation",
            "name must be", "does not provide", "absent", "symbols must be", "invalid JSON",
            "Out of range float",
        ):
            self.assert_error(output, message)
        self.assertTrue(json.loads(output.readline())["ok"])
        self.assertEqual(output.read(), b"")

    def test_explicit_streams_preserve_global_stdout(self):
        original = sys.stdout

        class ExplicitSource(TestSource):
            def describe(self):
                testcase.assertIs(sys.stdout, original)
                return super().describe()

        testcase = self
        with patch("os.dup2", side_effect=AssertionError("fd 1 must stay untouched")):
            stdout = io.BytesIO()
            serve(ExplicitSource(), io.StringIO('{"op":"describe"}\n'), stdout)
        self.assertIs(sys.stdout, original)
        self.assertTrue(json.loads(stdout.getvalue())["ok"])

    def test_sample_subprocess_stdout_is_clean(self):
        with tempfile.TemporaryDirectory() as path:
            for frequency in ("1d", "4h"):
                with self.subTest(frequency=frequency):
                    process = subprocess.run(
                        [sys.executable, str(SAMPLE), "serve", "--path", path, "--frequency", frequency],
                        input=b'{"op":"read","fields":["sector"]}\n{"op":"describe"}\n',
                        capture_output=True, timeout=15,
                    )
                    self.assertEqual(process.returncode, 0, process.stderr.decode())
                    self.assertIn(b"debug from user code\n", process.stderr)
                    output = io.BytesIO(process.stdout)
                    table = self.read_table(output)
                    self.assertEqual(table.num_rows, 6 if frequency == "1d" else 12)
                    self.assertIn(None, table["sector"].to_pylist())
                    self.assertEqual(json.loads(output.readline())["result"]["frequency"], frequency)
                    self.assertEqual(output.read(), b"")

    def test_run_redirects_constructor_and_read_and_restores_stdout(self):
        script = textwrap.dedent(r"""
            import ctypes
            import os
            import sys
            from quant_bench import Adapter, SourceDescription, run

            class Noisy(Adapter):
                def __init__(self, args):
                    print("constructor print")
                    os.write(1, b"constructor fd\n")
                    if args.get("fail"):
                        raise RuntimeError("cannot construct")

                def describe(self):
                    return SourceDescription("US", "1d", "UTC", "USD", "raw", [], "by_symbol")

                def instruments(self):
                    return []

                def read(self, req, sink):
                    print("read print")
                    os.write(1, b"read fd\n")
                    ctypes.CDLL(None).printf(b"buffered C stdout\n")

            original = sys.stdout
            try:
                run(Noisy)
            except SystemExit as exc:
                assert sys.stdout is original
                os.write(1, b"restored fd\n")
                raise
        """)
        for fails in (False, True):
            with self.subTest(fails=fails):
                argv = ["--fail", "yes"] if fails else []
                process = subprocess.run(
                    [sys.executable, "-c", script, "serve", "--path", ".", *argv],
                    input=b'{"op":"read"}\n', capture_output=True, timeout=15,
                )
                self.assertIn(b"constructor print\n", process.stderr)
                self.assertIn(b"constructor fd\n", process.stderr)
                output = io.BytesIO(process.stdout)
                if fails:
                    self.assertEqual(process.returncode, 2)
                    self.assertIn(b"cannot construct", process.stderr)
                else:
                    self.assertEqual(process.returncode, 0)
                    for log in (b"read print", b"read fd", b"buffered C stdout"):
                        self.assertIn(log + b"\n", process.stderr)
                    self.assertEqual(self.read_table(output).num_rows, 0)
                self.assertEqual(output.read(), b"restored fd\n")

    def test_test_command_uses_temporary_registry_and_propagates_qb_status(self):
        with tempfile.TemporaryDirectory(prefix="adapter 'test' ") as path:
            root = Path(path)
            script = root / "sample 'adapter'.py"
            script.write_bytes(SAMPLE.read_bytes())
            qb = root / "fake qb"
            helper = root / "fake_qb.py"
            helper.write_text(textwrap.dedent("""
                import os
                import subprocess
                import sys
                import tomllib
                from pathlib import Path

                assert sys.argv[1:] == ["source", "test", "python_adapter"]
                registry = Path(os.environ["QB_REGISTRY"])
                assert registry != Path(os.environ["ORIGINAL_REGISTRY"])
                assert registry.is_absolute()
                source = tomllib.loads(registry.read_text())["sources"]["python_adapter"]
                assert source["frequency"] == "4h"
                assert source["tag"] == 'sample "quoted" 🐍'
                assert source["path"] == str(Path.cwd())
                subprocess.run(
                    [source["adapter"], "serve", "--path", source["path"], "--frequency", "4h",
                     "--tag", source["tag"]],
                    input=b"", check=True,
                )
                print(registry)
                print("qb diagnostics", file=sys.stderr)
                raise SystemExit(7)
            """), encoding="utf-8")
            qb.write_text(
                f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(helper))} "$@"\n',
                encoding="utf-8",
            )
            qb.chmod(0o700)
            existing = root / "existing.toml"
            existing.write_text("sentinel", encoding="utf-8")
            command = [sys.executable, str(script), "test", "--path", ".", "--frequency", "4h",
                       "--tag", 'sample "quoted" 🐍']
            options = {
                "QB_BIN": str(qb),
                "QB_REGISTRY": str(existing),
                "ORIGINAL_REGISTRY": str(existing),
                "PYTHONPATH": str(SAMPLE.parents[1] / "src"),
            }
            process = subprocess.run(
                command, cwd=root, env={**os.environ, **options}, capture_output=True, timeout=15,
            )
            self.assertEqual(process.returncode, 7, process.stderr.decode())
            self.assertEqual(process.stderr, b"qb diagnostics\n")
            self.assertFalse(Path(process.stdout.decode().strip()).exists())
            self.assertEqual(existing.read_text(encoding="utf-8"), "sentinel")

            missing = subprocess.run(
                command, cwd=root,
                env={**os.environ, **options, "QB_BIN": "", "PATH": str(root)},
                capture_output=True, timeout=15,
            )
            self.assertEqual(missing.returncode, 2)
            self.assertIn(b"qb not found", missing.stderr)


class EventAdapterTests(unittest.TestCase):
    timestamp = pa.timestamp("ms", tz="UTC")
    event_time = 1704153600000

    def description(self, **overrides):
        return SourceDescription(**{
            "market": "US", "frequency": "events", "timezone": "UTC", "currency": "USD",
            "adjustment": "raw", "fields": ["eps"], "categorical_fields": ["rating"],
            "natural_order": "by_symbol", "kind": "events", **overrides,
        })

    def batch(self, *, omit=(), **overrides):
        columns = {
            "symbol": pa.array([SYMBOL, SYMBOL]),
            "event_time": pa.array([self.event_time] * 2, type=self.timestamp),
            "available_at": pa.array([self.event_time, self.event_time + 1], type=self.timestamp),
            "eps": pa.array([1.0, None]),
            "rating": pa.array([None, "revised"]),
        }
        columns.update(overrides)
        return pa.record_batch([v for k, v in columns.items() if k not in omit],
                               names=[k for k in columns if k not in omit])

    def source(self, read_events=None, **description):
        testcase = self

        class EventSource(Adapter):
            def describe(self):
                return testcase.description(**description)

            def instruments(self):
                return [InstrumentEntry(SYMBOL, DAY, DAY)]

            def read(self, req, sink):
                raise AssertionError("event sources must dispatch to read_events")

        if read_events is not None:
            EventSource.read_events = read_events
        return EventSource()

    def test_kind_and_event_declarations(self):
        with self.assertRaisesRegex(ValueError, "kind"):
            self.description(kind="invalid")
        self.assertEqual(TestSource().describe().kind, "bars")
        self.assertNotIn("kind", TestSource().describe().to_dict())
        self.assertEqual(self.description().to_dict()["kind"], "events")

        cases = (
            ({"kind": "bars"}, "kind"),
            ({"frequency": "1d"}, "frequency"),
            ({"fields": [], "categorical_fields": []}, "at least one"),
            ({"fields": ["rating"]}, "unique"),
            ({"categorical_fields": ["rating", "rating"]}, "unique"),
        )
        for overrides, message in cases:
            with self.subTest(overrides=overrides), self.assertRaisesRegex(AdapterError, message):
                EventSink(self.description(**overrides))
        for name in ("", "symbol", "ts", "ret", "adv20", "open", "high", "low", "close",
                     "volume", "vwap", "amount", "dividend", "split_ratio", "event_time",
                     "available_at", "member", "eps_count"):
            for column in ("fields", "categorical_fields"):
                with self.subTest(name=name, column=column), self.assertRaisesRegex(
                    AdapterError, "invalid event field name"
                ):
                    EventSink(self.description(**{column: [name]}))
        sink = EventSink(self.description(frequency="", fields=[]))
        self.assertEqual(sink.fields, ("rating",))

    def test_batches_reject_missing_extra_duplicate_null_and_wrong_types(self):
        event = self.event_time
        cases = (
            (self.batch(symbol=pa.array([SYMBOL, None])), "'symbol' must be non-null"),
            (self.batch(symbol=pa.array([SYMBOL, ""])), "global id"),
            (self.batch(symbol=pa.array([1, 2])), "'symbol' must have type"),
            (self.batch(event_time=pa.array([event, None], type=self.timestamp)),
             "'event_time' must be non-null"),
            (self.batch(event_time=pa.array([event, event], type=pa.timestamp("us", tz="UTC"))),
             "'event_time' must have type"),
            (self.batch(available_at=pa.array([event, None], type=self.timestamp)),
             "'available_at' must be non-null"),
            (self.batch(available_at=pa.array([event, event], type=pa.timestamp("ms"))),
             "'available_at' must have type"),
            (self.batch(available_at=pa.array([event, event - 1], type=self.timestamp)),
             "available_at must be at or after event_time"),
            (self.batch(eps=pa.array(["1", "2"])), "'eps' must have type"),
            (self.batch(rating=pa.array([1, 2])), "'rating' must have type"),
            (self.batch(omit=("event_time",)), "missing event column 'event_time'"),
            (self.batch(omit=("eps",)), "missing event column 'eps'"),
            (self.batch(other=pa.array([1.0, 2.0])), "unexpected event column 'other'"),
        )
        for batch, message in cases:
            with self.subTest(message=message), self.assertRaisesRegex(AdapterError, message):
                EventSink(self.description()).write_batch(batch)
        batch = self.batch()
        duplicate = batch.add_column(1, "symbol", batch.column(0))
        with self.assertRaisesRegex(AdapterError, "duplicate columns"):
            EventSink(self.description()).write_batch(duplicate)

    def test_availability_layout_is_consistent_including_empty_batches(self):
        for omitted in (False, True):
            with self.subTest(omitted=omitted):
                sink = EventSink(self.description())
                explicit = self.batch()
                delayed = self.batch(omit=("available_at",))
                first, second = (delayed, explicit) if omitted else (explicit, delayed)
                sink.write_batch(first.slice(0, 0))
                with self.assertRaisesRegex(AdapterError, "for the entire read"):
                    sink.write_batch(second)
                sink.write_batch(first)
                self.assertEqual("available_at" in sink.schema.names, not omitted)

    def test_requested_utc_dates_follow_the_availability_layout(self):
        next_day = self.event_time + 86_400_000
        batch = self.batch(available_at=pa.array([next_day] * 2, type=self.timestamp))
        delayed = batch.select(["symbol", "event_time", "eps", "rating"])
        day_of_event = ReadRequest(start=DAY, end=DAY)
        day_of_release = ReadRequest(start="2024-01-03", end="2024-01-03")
        EventSink(self.description(), day_of_release).write_batch(batch)
        EventSink(self.description(), day_of_event).write_batch(delayed)
        with self.assertRaisesRegex(AdapterError, "available_at is outside"):
            EventSink(self.description(), day_of_event).write_batch(batch)
        with self.assertRaisesRegex(AdapterError, "event_time is outside"):
            EventSink(self.description(), day_of_release).write_batch(delayed)
        with self.assertRaisesRegex(AdapterError, "unrequested symbol"):
            EventSink(self.description(), ReadRequest(symbols=[])).write_batch(batch)

    def test_serve_routes_and_projects_explicit_and_delayed_events(self):
        for omitted in (False, True):
            with self.subTest(omitted=omitted):
                def read_events(adapter, req, sink):
                    visible = ["symbol", "event_time"]
                    if omitted:
                        sink.omit_available_at()
                    else:
                        visible.append("available_at")
                    if req.wants_symbol(SYMBOL):
                        sink.write_batch(self.batch().select([*visible, *reversed(sink.fields)]))

                output = exchange(
                    self.source(read_events), {"op": "describe"}, {"op": "read"},
                    {"op": "read", "symbols": [], "fields": ["rating"]},
                )
                self.assertEqual(json.loads(output.readline())["result"]["kind"], "events")
                self.assertEqual(json.loads(output.readline()), STREAM_HEADER)
                with pa.ipc.open_stream(output) as reader:
                    table = reader.read_all()
                layout = ["symbol", "event_time"] + ([] if omitted else ["available_at"])
                self.assertEqual(table.schema.names, layout + ["eps", "rating"])
                self.assertEqual(table["eps"].to_pylist(), [1.0, None])
                self.assertEqual(table["rating"].to_pylist(), [None, "revised"])
                self.assertEqual(json.loads(output.readline()), STREAM_HEADER)
                with pa.ipc.open_stream(output) as reader:
                    self.assertEqual(reader.schema.names, layout + ["rating"])
                    self.assertEqual(reader.read_all().num_rows, 0)

    def test_serve_rejects_missing_read_events_and_invalid_projection(self):
        for fields, message in (([], "must implement read_events"),
                                (["eps", "eps"], "duplicate requested event field"),
                                (["unknown"], "not provided")):
            with self.subTest(fields=fields):
                output = exchange(self.source(), {"op": "read", "fields": fields})
                response = json.loads(output.readline())
                self.assertFalse(response["ok"])
                self.assertIn(message, response["error"])
                self.assertEqual(output.read(), b"")

    def test_self_test_registers_event_kind_and_optional_delay(self):
        for delay, status in ((None, 0), ("1d", 0), ("0d", 1)):
            with self.subTest(delay=delay):
                def qb_test(command, *, env, stdout):
                    self.assertEqual(command, ["mock-qb", "source", "test", "python_adapter"])
                    registry = Path(env["QB_REGISTRY"])
                    entry = tomllib.loads(registry.read_text())["sources"]["python_adapter"]
                    self.assertEqual(entry["kind"], "events")
                    self.assertEqual(entry["frequency"], "events")
                    self.assertEqual(entry.get("delay"), delay)
                    message = b"RESULT: PASS\n" if status == 0 else b"RESULT: FAIL\n"
                    stdout.write(message)
                    return subprocess.CompletedProcess(command, status)

                out = io.BytesIO()
                argv = ["test", "--path", "."] + ([] if delay is None else ["--delay", delay])
                with patch("quant_bench.adapter._protocol_stdout", return_value=nullcontext(out)), \
                     patch("quant_bench.adapter.subprocess.run", side_effect=qb_test), \
                     patch.dict(os.environ, {"QB_BIN": "mock-qb"}), self.assertRaises(SystemExit) as exc:
                    run(lambda args: self.source(), argv)
                self.assertEqual(exc.exception.code, status)
                self.assertEqual(out.getvalue(), b"RESULT: PASS\n" if status == 0 else b"RESULT: FAIL\n")


class CredentialInitTests(unittest.TestCase):
    def test_serve_init_precedes_construction_and_overrides_argv(self):
        script = textwrap.dedent("""
            import json
            from quant_bench import Adapter, SourceDescription, run

            class Source(Adapter):
                def describe(self):
                    return SourceDescription(
                        "US", "1d", "UTC", "USD", "raw",
                        ["open", "high", "low", "close", "volume"], "by_time",
                    )

                def instruments(self):
                    return []

                def read(self, request, sink):
                    pass

            def make(args):
                assert args.get("apiKey") == 'fixture "多行"\\nvalue '
                assert args.get("empty") == ""
                assert args.get("layout") == "long"
                assert json.loads(args.get("settings")) == {"chain": [1, True, {"mode": "fixture"}]}
                return Source()

            run(make)
        """)
        requests = (
            json.dumps({"op": "init", "args": {
                "apiKey": 'fixture "多行"\nvalue ',
                "empty": "",
                "settings": {"chain": [1, True, {"mode": "fixture"}]},
            }}) + '\n{"op":"describe"}\n'
        ).encode()
        with tempfile.TemporaryDirectory(prefix="qb-init-sdk-") as directory:
            helper = Path(directory) / "adapter.py"
            helper.write_text(script, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, str(helper), "serve", "--path", ".",
                 "--apiKey", "placeholder", "--layout", "long"],
                input=requests, capture_output=True, timeout=15,
            )
            self.assertEqual(result.returncode, 0)
            self.assertEqual(result.stderr, b"")
            init, description = map(json.loads, result.stdout.splitlines())
            self.assertEqual(init, {"ok": True, "result": {"init": True}})
            self.assertEqual(description["result"]["frequency"], "1d")

    def test_test_command_finishes_without_reading_an_open_stdin_pipe(self):
        with tempfile.TemporaryDirectory(prefix="qb-test-open-stdin-") as directory:
            qb = Path(directory) / "qb"
            qb.write_text(
                '#!/bin/sh\n[ "$*" = "source test python_adapter" ] || exit 12\n'
                "printf 'RESULT: PASS\\n'\n",
                encoding="utf-8",
            )
            qb.chmod(0o700)
            unread = b"unread fixture bytes"
            read_fd, write_fd = os.pipe()
            with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "wb") as writer:
                writer.write(unread)
                writer.flush()
                result = subprocess.run(
                    [sys.executable, str(SAMPLE), "test", "--path", directory],
                    stdin=reader, env={**os.environ, "QB_BIN": str(qb)},
                    capture_output=True, timeout=15,
                )
                writer.close()
                self.assertEqual(reader.read(), unread)
            self.assertEqual(result.returncode, 0, result.stderr.decode())
            self.assertEqual(result.stdout, b"RESULT: PASS\n")
            self.assertEqual(result.stderr, b"")


if __name__ == "__main__":
    unittest.main()
