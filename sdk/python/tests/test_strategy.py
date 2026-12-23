import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace
import unittest
from unittest import mock

import pyarrow as pa

from quant_bench import (
    BarContext,
    EndContext,
    Order,
    OrderKind,
    Orders,
    PortfolioSnapshot,
    PositionSnapshot,
    StartContext,
    Strategy,
    Targets,
    serve_strategy,
)


SCHEMA = pa.schema([
    pa.field("symbol", pa.string(), nullable=False),
    pa.field("ts", pa.date32(), nullable=False),
    pa.field("close", pa.float64()),
    pa.field("industry", pa.string()),
    pa.field("score", pa.float64()),
])
MASKED_SCHEMA = SCHEMA.append(pa.field("in_universe", pa.bool_(), nullable=False))


def line(kind, **fields):
    return (json.dumps({"type": kind, **fields}) + "\n").encode()


def handshake(**overrides):
    return line("handshake", **{
        "protocol_version": 1,
        "timeframe": "1d",
        "symbols": ["A", "B", "C"],
        "fields": ["close", "industry"],
        "categorical_fields": ["industry"],
        "factors": ["score"],
        "lookback_bars": 2,
        "params": {"n": 2},
        "seed": 7,
        **overrides,
    })


def bar(first, last, *, stream=True, added=(), removed=()):
    return line(
        "bar", bar_index=last, bar_range=[first, last], stream=stream,
        positions={"A": {
            "quantity": 5.0, "weight": 0.1, "avg_price": 9.0,
            "side": 1, "bars_held": 2, "unrealized_return": None,
        }},
        portfolio={
            "bar_label": str(last), "nav": 500.0, "cash": 450.0, "drawdown": 0.0,
            "gross": 0.1, "net": 0.1,
        },
        membership_added=added, membership_removed=removed, state={"risk": 0.2},
    )


def arrow(*batches, schema=SCHEMA):
    out = io.BytesIO()
    with pa.ipc.new_stream(out, schema) as writer:
        for rows in batches:
            columns = [
                pa.array(values, type=spec.type)
                for spec, values in zip(schema, zip(*rows))
            ]
            writer.write_batch(pa.RecordBatch.from_arrays(columns, schema=schema))
    return out.getvalue()


def row(symbol, timestamp, close=10.0, score=1.0):
    return symbol, timestamp, close, "tech", score


def end(final=8):
    return line("end", final_bar_index=final, reason="complete")


class Recorder(Strategy):
    declared_params = ("n",)
    code_version = "v1"

    def __init__(self):
        self.bars = []

    def on_start(self, ctx):
        self.start = ctx

    def on_bar(self, ctx):
        self.bars.append(ctx)
        return Targets({"A": 0.5}, {"A": "example"}, next_wakeup_bars=2)

    def on_end(self, ctx):
        self.end = ctx
        return {"steps": len(self.bars)}


class StrategyTest(unittest.TestCase):
    def session(self, strategy, payload):
        stdout, stderr = io.BytesIO(), io.StringIO()
        with contextlib.redirect_stderr(stderr):
            status = serve_strategy(strategy, stdin=io.BytesIO(payload), stdout=stdout)
        return status, [json.loads(msg) for msg in stdout.getvalue().splitlines()], stderr.getvalue()

    def assert_error(self, strategy, payload, text, ack=True):
        status, messages, stderr = self.session(strategy, payload)
        self.assertEqual(status, 1)
        self.assertEqual(messages[-1]["type"], "error")
        self.assertIn(text, messages[-1]["error"])
        self.assertIn("Traceback (most recent call last)", stderr)
        self.assertEqual(messages[0]["type"], "handshake_ack" if ack else "error")

    def test_handshake_and_contexts(self):
        packages = [
            SimpleNamespace(name="zzz", version="2"),
            SimpleNamespace(name="abc", version="1"),
            SimpleNamespace(name="zzz", version="2"),
        ]
        strategy = Recorder()
        with (
            mock.patch("quant_bench.strategy.metadata.distributions", return_value=packages),
            mock.patch("quant_bench.strategy._protocol_stdout", side_effect=AssertionError("explicit streams")),
        ):
            status, messages, stderr = self.session(
                strategy, handshake() + bar(0, 0, stream=False, added=["A"]) + end(None)
            )
        self.assertEqual(status, 0, stderr)
        self.assertEqual(messages, [
            {"type": "handshake_ack", "protocol_version": 1, "capability": "target_weights",
             "declared_params": ["n"], "code_version": "v1", "packages": ["abc==1", "zzz==2"],
             "features": ["in_universe_column"]},
            {"type": "target_weights", "weights": {"A": 0.5}, "reasons": {"A": "example"},
             "next_wakeup_bars": 2},
            {"type": "end_ack", "diagnostics": {"steps": 1}},
        ])
        self.assertEqual(strategy.start, StartContext(
            1, "1d", ["A", "B", "C"], ["close", "industry"], ["industry"], ["score"], 2, {"n": 2}, 7
        ))
        self.assertEqual(strategy.end, EndContext(None, "complete", {"n": 2}, 7))
        ctx = strategy.bars[0]
        self.assertIsInstance(ctx, BarContext)
        self.assertEqual(ctx.positions, {"A": PositionSnapshot(5, 0.1, 9, 1, 2, None)})
        self.assertEqual(ctx.portfolio, PortfolioSnapshot("0", 500.0, 450.0, 0.0, 0.1, 0.1))
        self.assertEqual(ctx.state, {"risk": 0.2})
        self.assertEqual((ctx.bar_index, ctx.bar_range, ctx.params, ctx.seed), (0, (0, 0), {"n": 2}, 7))
        self.assertEqual((ctx.timeframe, ctx.lookback_bars), ("1d", 2))

    def test_window_merges_out_of_order_batches_and_evicts_old_buffers(self):
        old_rows = [row("old" * 3000, 0) for _ in range(300)]
        strategy = Recorder()
        payload = b"".join([
            handshake(),
            bar(0, 0, stream=False, added=["A"]),
            bar(0, 4, added=["B"]),
            arrow([row("B", 4), row("A", 2), *old_rows],
                  [row("A", 4), row("B", 1), row("B", 3)]),
            bar(5, 5, stream=False, added=["C"], removed=["A"]),
            bar(5, 5), arrow(),
            bar(6, 7, added=["A"], removed=["A", "C"]),
            arrow([row("B", 7), row("A", 6)], [row("A", 7)]),
            bar(8, 8), arrow([row("B", 8)]),
            end(),
        ])
        status, messages, stderr = self.session(strategy, payload)
        self.assertEqual(status, 0, stderr)
        self.assertEqual(messages[-1], {"type": "end_ack", "diagnostics": {"steps": 6}})
        expected = [
            ([], [], {"A"}),
            ([2, 3, 4, 4], ["B", "A"], {"A", "B"}),
            ([2, 3, 4, 4], ["B", "A"], {"B", "C"}),
            ([2, 3, 4, 4], ["B", "A"], {"B", "C"}),
            ([4, 4, 6, 7, 7], ["B", "A"], {"A", "B"}),
            ([6, 7, 7, 8], ["B"], {"A", "B"}),
        ]
        for ctx, (times, latest, members) in zip(strategy.bars, expected, strict=True):
            with self.subTest(bar=ctx.bar_range):
                self.assertEqual(ctx.window().schema, SCHEMA)
                with self.assertRaisesRegex(ValueError, "membership mask unavailable"):
                    ctx.window(only_members=True)
                self.assertEqual(ctx.latest().schema, SCHEMA)
                self.assertEqual(ctx.window()["ts"].cast(pa.int32()).to_pylist(), times)
                self.assertEqual(ctx.latest()["symbol"].to_pylist(), latest)
                self.assertEqual(ctx.members, frozenset(members))
                self.assertLess(ctx.window().get_total_buffer_size(), 4096)
        self.assertEqual(strategy.bars[2].membership_added, ["C"])
        self.assertEqual(strategy.bars[2].membership_removed, ["A"])

    def test_masked_window_filters_at_each_rows_timestamp(self):
        strategy = Recorder()
        rows = [
            (*row("A", 0), False), (*row("B", 0), True),
            (*row("A", 1), True), (*row("B", 1), False),
        ]
        payload = (
            handshake() + bar(0, 1, added=["A"])
            + arrow(rows, schema=MASKED_SCHEMA) + end(1)
        )
        status, _, stderr = self.session(strategy, payload)
        self.assertEqual(status, 0, stderr)
        ctx = strategy.bars[0]
        self.assertEqual(ctx.members, {"A"})
        self.assertEqual(ctx.window().schema, MASKED_SCHEMA)
        self.assertEqual(ctx.window()["in_universe"].to_pylist(), [False, True, True, False])
        filtered = ctx.window(only_members=True)
        self.assertEqual(filtered["symbol"].to_pylist(), ["B", "A"])
        self.assertEqual(filtered["ts"].cast(pa.int32()).to_pylist(), [0, 1])
        self.assertEqual(ctx.latest()["in_universe"].to_pylist(), [True, False])

    def test_rejects_changes_to_the_first_stream_schema(self):
        for first, second in [(SCHEMA, MASKED_SCHEMA), (MASKED_SCHEMA, SCHEMA)]:
            with self.subTest(first=first):
                self.assert_error(
                    Recorder(),
                    handshake() + bar(0, 0) + arrow(schema=first)
                    + bar(1, 1) + arrow(schema=second),
                    "Arrow schema mismatch",
                )
        self.assert_error(
            Recorder(),
            handshake() + bar(0, 0)
            + arrow(schema=MASKED_SCHEMA.set(5, pa.field("in_universe", pa.bool_()))),
            "Arrow schema mismatch",
        )
        self.assert_error(
            Recorder(),
            handshake() + bar(0, 0) + arrow([(*row("A", 0), None)], schema=MASKED_SCHEMA),
            "Arrow in_universe must be non-null",
        )

    def test_legacy_field_named_in_universe_is_preserved(self):
        legacy = SCHEMA.set(2, pa.field("in_universe", pa.float64()))
        strategy = Recorder()
        status, _, stderr = self.session(
            strategy, handshake(fields=["in_universe", "industry"])
            + bar(0, 0) + arrow([row("A", 0)], schema=legacy) + end(0),
        )
        self.assertEqual(status, 0, stderr)
        self.assertEqual(strategy.bars[0].window()["in_universe"].to_pylist(), [10.0])
        with self.assertRaisesRegex(ValueError, "membership mask unavailable"):
            strategy.bars[0].window(only_members=True)

    def test_empty_h4_window_uses_timestamp_schema(self):
        strategy = Recorder()
        schema = SCHEMA.set(1, pa.field("ts", pa.timestamp("ms", "UTC"), nullable=False))
        status, _, stderr = self.session(strategy, handshake(timeframe="4h") + bar(0, 0) + arrow(schema=schema) + end())
        self.assertEqual(status, 0, stderr)
        ctx = strategy.bars[0]
        self.assertEqual(ctx.window().schema, schema)
        self.assertEqual(ctx.latest().num_rows, 0)

    def test_rejects_version_range_and_premature_eof(self):
        self.assert_error(Recorder(), handshake(protocol_version=2), "protocol_version", ack=False)
        self.assert_error(Recorder(), handshake(protocol_version=True), "protocol_version", ack=False)
        self.assert_error(Recorder(), handshake() + bar(2, 1), "invalid bar_range")
        self.assert_error(
            Recorder(), handshake() + bar(0, 2) + arrow() + bar(4, 4), "non-contiguous bar_range"
        )
        self.assert_error(Recorder(), handshake() + end()[:-1], "unexpected EOF")
        self.assert_error(Recorder(), handshake() + bar(0, 0) + arrow()[:10], "metadata")

    def test_targets_and_orders_wire_formats(self):
        class Return(Strategy):
            def on_bar(self, ctx):
                return self.decision

        strategy = Return()
        strategy.decision = Targets({"B": 0.25})
        _, messages, _ = self.session(strategy, handshake() + bar(0, 0, stream=False) + end())
        self.assertEqual(messages[1], {"type": "target_weights", "weights": {"B": 0.25}, "reasons": {}})
        self.assertEqual(messages[2], {"type": "end_ack", "diagnostics": {}})
        strategy.capability = "orders"
        strategy.decision = Orders([
            Order("m", "A", "buy", 1, OrderKind.market()),
            Order("s", "A", "sell", 2, OrderKind.stop(11.5), "gtc", "bracket", "stop"),
            Order("l", "A", "sell", 2, OrderKind.limit(20), "gtc", "bracket", "take profit"),
        ])
        status, messages, stderr = self.session(strategy, handshake() + bar(0, 0, stream=False) + end())
        self.assertEqual(status, 0, stderr)
        self.assertEqual(messages[1], {"type": "orders", "orders": [
            {"id": "m", "symbol": "A", "side": "buy", "quantity": 1, "kind": {"type": "market"},
             "tif": "next_bar", "oco_group": None, "reason": ""},
            {"id": "s", "symbol": "A", "side": "sell", "quantity": 2,
             "kind": {"type": "stop", "stop_price": 11.5}, "tif": "gtc", "oco_group": "bracket",
             "reason": "stop"},
            {"id": "l", "symbol": "A", "side": "sell", "quantity": 2,
             "kind": {"type": "limit", "limit_price": 20}, "tif": "gtc", "oco_group": "bracket",
             "reason": "take profit"},
        ]})
        strategy.decision.next_wakeup_bars = 3
        _, messages, _ = self.session(strategy, handshake() + bar(0, 0, stream=False) + end())
        self.assertEqual(messages[1]["next_wakeup_bars"], 3)
        strategy.capability = "target_weights"
        self.assert_error(strategy, handshake() + bar(0, 0, stream=False), "must return Targets")
        strategy.capability = "orders"
        strategy.decision = Targets({})
        self.assert_error(strategy, handshake() + bar(0, 0, stream=False), "must return Orders")

    def test_rejects_nonfinite_json_and_reports_callback_exception(self):
        class Fail(Strategy):
            def on_bar(self, ctx):
                if self.weight is None:
                    raise RuntimeError("strategy exploded")
                return Targets({"A": self.weight})

        for value in (float("nan"), float("inf"), -float("inf")):
            with self.subTest(value=value):
                self.assert_error(Recorder(), handshake(params={"n": value}), "invalid JSON constant", ack=False)
                strategy = Fail()
                strategy.weight = value
                self.assert_error(strategy, handshake() + bar(0, 0, stream=False), "Out of range float")
        self.assert_error(
            Recorder(), handshake(params={"n": "OVERFLOW"}).replace(b'"OVERFLOW"', b'1e999'),
            "JSON number out of range", ack=False,
        )
        strategy = Fail()
        strategy.weight = None
        self.assert_error(strategy, handshake() + bar(0, 0, stream=False), "strategy exploded")

    def test_real_pipe_with_queued_frames_and_stdout_redirection(self):
        script = r"""
import ctypes, os, sys
from quant_bench.strategy import Strategy, Targets, run_strategy

class Echo(Strategy):
    def __init__(self):
        print('factory Python stdout')
        ctypes.CDLL(None).printf(b'factory C stdout\n')
        if sys.argv[1] == 'fail':
            raise RuntimeError('factory failed')
    def on_start(self, ctx):
        print('start Python stdout')
    def on_bar(self, ctx):
        os.write(1, b'bar fd 1\n')
        return Targets({'A': ctx.latest()['score'][0].as_py()})
    def on_end(self, ctx):
        print('end Python stdout')
        return {'index': ctx.final_bar_index}

run_strategy(Echo)
"""
        sdk = Path(__file__).resolve().parents[1] / "src"
        env = {**os.environ, "PYTHONPATH": str(sdk)}
        payload = handshake()
        for index in range(7):
            large_symbol = "long" * 20000
            payload += bar(index, index) + arrow([row("A", index, score=index), row(large_symbol, index)])
        payload += end(6)
        for mode, data in [("ok", payload), ("fail", b"")]:
            with self.subTest(mode=mode):
                result = subprocess.run(
                    [sys.executable, "-c", script, mode], env=env, input=data,
                    capture_output=True, timeout=20,
                )
                messages = [json.loads(msg) for msg in result.stdout.splitlines()]
                self.assertIn(b"factory Python stdout", result.stderr)
                self.assertIn(b"factory C stdout", result.stderr)
                if mode == "fail":
                    self.assertEqual(result.returncode, 1)
                    self.assertEqual(messages, [{"type": "error", "error": "factory failed"}])
                    self.assertIn(b"Traceback (most recent call last)", result.stderr)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual([m["weights"]["A"] for m in messages[1:-1]], list(range(7)))
                    self.assertEqual(messages[-1], {"type": "end_ack", "diagnostics": {"index": 6}})
                    self.assertEqual(result.stderr.count(b"bar fd 1"), 7)
                    self.assertIn(b"start Python stdout", result.stderr)
                    self.assertIn(b"end Python stdout", result.stderr)


if __name__ == "__main__":
    unittest.main()
