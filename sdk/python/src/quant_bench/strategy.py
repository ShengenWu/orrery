"""Python workers for the Orrery v1 strategy subprocess protocol."""

from __future__ import annotations

import json
import math
import sys
import traceback
from abc import ABC, abstractmethod
from collections.abc import Callable, Sequence
from contextlib import nullcontext
from dataclasses import asdict, dataclass, field
from importlib import metadata
from typing import Any, BinaryIO, ClassVar, Literal, NoReturn

import pyarrow as pa

from .adapter import _protocol_stdout


_IN_UNIVERSE_FIELD = pa.field("in_universe", pa.bool_(), nullable=False)


@dataclass
class PositionSnapshot:
    quantity: float
    weight: float
    avg_price: float
    side: Literal[1, 0, -1]
    bars_held: int
    unrealized_return: float | None
    symbol: str | None = None


@dataclass
class PortfolioSnapshot:
    bar_label: str
    nav: float
    cash: float
    drawdown: float
    gross: float
    net: float


@dataclass
class StartContext:
    protocol_version: int
    timeframe: str
    symbols: list[str]
    fields: list[str]
    categorical_fields: list[str]
    factors: list[str]
    lookback_bars: int
    params: dict[str, Any]
    seed: int | None


@dataclass
class BarContext:
    bar_index: int
    bar_range: tuple[int, int]
    positions: dict[str, PositionSnapshot]
    portfolio: PortfolioSnapshot
    membership_added: list[str]
    membership_removed: list[str]
    members: frozenset[str]
    state: dict[str, Any]
    params: dict[str, Any]
    seed: int | None
    timeframe: str
    lookback_bars: int
    _window: pa.Table = field(repr=False)
    _latest: pa.Table = field(repr=False)

    def window(self, *, only_members: bool = False) -> pa.Table:
        """Return up to lookback_bars + 1 timestamps of rows, oldest first.

        With only_members, filter by membership at each row's timestamp.
        Raise ValueError if the host has not supplied a membership mask.
        """
        if not only_members:
            return self._window
        index = self._window.schema.get_field_index(_IN_UNIVERSE_FIELD.name)
        if index < 0 or self._window.schema.field(index) != _IN_UNIVERSE_FIELD:
            raise ValueError("universe membership mask unavailable; use an engine that supplies in_universe")
        return self._window.filter(self._window.column(index))

    def latest(self) -> pa.Table:
        """Return all rows at the newest buffered timestamp."""
        return self._latest


@dataclass
class EndContext:
    final_bar_index: int | None
    reason: str
    params: dict[str, Any]
    seed: int | None


@dataclass
class OrderKind:
    type: Literal["market", "stop", "limit"]
    stop_price: float | None = None
    limit_price: float | None = None

    @classmethod
    def market(cls) -> OrderKind:
        return cls("market")

    @classmethod
    def stop(cls, stop_price: float) -> OrderKind:
        return cls("stop", stop_price=stop_price)

    @classmethod
    def limit(cls, limit_price: float) -> OrderKind:
        return cls("limit", limit_price=limit_price)

    def _to_wire(self) -> dict:
        if self.type == "stop" and self.stop_price is not None:
            return {"type": "stop", "stop_price": self.stop_price}
        if self.type == "limit" and self.limit_price is not None:
            return {"type": "limit", "limit_price": self.limit_price}
        if self.type == "market":
            return {"type": "market"}
        raise ValueError(f"invalid order kind: {self!r}")


@dataclass
class Order:
    id: str
    symbol: str
    side: Literal["buy", "sell"]
    quantity: float
    kind: OrderKind
    tif: Literal["next_bar", "gtc"] = "next_bar"
    oco_group: str | None = None
    reason: str = ""


@dataclass
class Targets:
    weights: dict[str, float]
    reasons: dict[str, str] = field(default_factory=dict)
    next_wakeup_bars: int | None = None


@dataclass
class Orders:
    orders: list[Order]
    next_wakeup_bars: int | None = None


class Strategy(ABC):
    capability: ClassVar[str] = "target_weights"
    declared_params: ClassVar[Sequence[str]] = ()
    code_version: ClassVar[str | None] = None

    def on_start(self, ctx: StartContext) -> None:
        """Initialize a run with the host's window and parameters."""

    @abstractmethod
    def on_bar(self, ctx: BarContext) -> Targets | Orders:
        """Return the decision for this bar."""

    def on_end(self, ctx: EndContext) -> dict[str, Any] | None:
        """Return optional diagnostics for the run's evidence."""
        return None


def _bar_schema(ctx: StartContext, *, include_membership: bool = False) -> pa.Schema:
    ts_type = {"1d": pa.date32(), "1w": pa.date32(), "4h": pa.timestamp("ms", "UTC")}
    categorical = set(ctx.categorical_fields)
    return pa.schema([
        pa.field("symbol", pa.string(), nullable=False),
        pa.field("ts", ts_type[ctx.timeframe], nullable=False),
        *(pa.field(name, pa.string() if name in categorical else pa.float64())
          for name in ctx.fields),
        *(pa.field(name, pa.float64()) for name in ctx.factors),
        *([_IN_UNIVERSE_FIELD] if include_membership else []),
    ])


class _BarWindow:
    def __init__(self, ctx: StartContext):
        self._schema = _bar_schema(ctx)
        self._first_stream_schemas = [self._schema]
        if _IN_UNIVERSE_FIELD.name not in self._schema.names:
            self._first_stream_schemas.append(_bar_schema(ctx, include_membership=True))
        self._capacity = ctx.lookback_bars + 1
        self._batches: dict[int, list[pa.RecordBatch]] = {}
        self._ts_storage = pa.int32() if pa.types.is_date32(self._schema.field("ts").type) else pa.int64()

    def read_stream(self, stream: BinaryIO) -> None:
        with pa.ipc.open_stream(stream) as reader:
            # The first stream confirms the feature. Legacy engines ignore the ACK feature list.
            expected = self._first_stream_schemas or [self._schema]
            if reader.schema not in expected:
                raise ValueError(f"Arrow schema mismatch: expected {expected}, got {reader.schema}")
            self._schema = reader.schema
            self._first_stream_schemas.clear()
            last_column = len(self._schema) - 1
            has_mask = self._schema.field(last_column) == _IN_UNIVERSE_FIELD
            for batch in reader:
                if has_mask and batch.column(last_column).null_count:
                    raise ValueError("Arrow in_universe must be non-null")
                self._append(batch)

    def _append(self, batch: pa.RecordBatch) -> None:
        ts = batch.column(1)
        if batch.column(0).null_count or ts.null_count:
            raise ValueError("Arrow symbol and ts must be non-null")
        rows: dict[int, list[int]] = {}
        for index, timestamp in enumerate(ts.cast(self._ts_storage).to_pylist()):
            rows.setdefault(timestamp, []).append(index)
        kept = sorted(self._batches.keys() | rows.keys())[-self._capacity:]
        # Take copies of retained rows. Slicing could pin an entire evicted batch.
        retained = {}
        for timestamp in kept:
            parts = self._batches.get(timestamp, [])
            if timestamp in rows:
                parts.append(batch.take(pa.array(rows[timestamp], type=pa.int64())))
            retained[timestamp] = parts
        self._batches = retained

    def window(self) -> pa.Table:
        return pa.Table.from_batches(
            [batch for parts in self._batches.values() for batch in parts], self._schema
        )

    def latest(self) -> pa.Table:
        return pa.Table.from_batches(
            next(reversed(self._batches.values()), []), self._schema
        )


def _reject_constant(value: str) -> NoReturn:
    raise ValueError(f"invalid JSON constant {value!r}")


def _finite_float(value: str) -> float:
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"JSON number out of range: {value}")
    return number


def _read_message(stdin: BinaryIO) -> dict:
    line = stdin.readline()
    if not line.endswith(b"\n"):
        raise EOFError("unexpected EOF while reading a strategy message")
    message = json.loads(line.decode("utf-8"), parse_constant=_reject_constant, parse_float=_finite_float)
    if not isinstance(message, dict):
        raise ValueError("strategy message must be a JSON object")
    return message


def _write_message(stdout: BinaryIO, kind: str, **fields) -> None:
    payload = json.dumps({"type": kind, **fields}, allow_nan=False, separators=(",", ":"))
    stdout.write((payload + "\n").encode("utf-8"))
    stdout.flush()


def _write_decision(stdout: BinaryIO, capability: str, decision: Targets | Orders) -> None:
    if capability == "target_weights" and isinstance(decision, Targets):
        fields = {"weights": decision.weights, "reasons": decision.reasons}
    elif capability == "orders" and isinstance(decision, Orders):
        fields = {"orders": [{**asdict(order), "kind": order.kind._to_wire()} for order in decision.orders]}
    else:
        expected = "Targets" if capability == "target_weights" else "Orders"
        raise TypeError(f"{capability} strategy must return {expected}")
    if decision.next_wakeup_bars is not None:
        fields["next_wakeup_bars"] = decision.next_wakeup_bars
    _write_message(stdout, capability, **fields)


def _serve(strategy: Strategy, stdin: BinaryIO, stdout: BinaryIO) -> None:
    hello = _read_message(stdin)
    if hello.pop("type") != "handshake":
        raise ValueError("expected handshake")
    version = hello["protocol_version"]
    if type(version) is not int or version != 1:
        raise ValueError(f"unsupported protocol_version {version!r}; expected 1")
    start = StartContext(**hello)
    if type(start.lookback_bars) is not int or start.lookback_bars < 0:
        raise ValueError("lookback_bars must be a nonnegative integer")
    window = _BarWindow(start)
    capability = strategy.capability
    if capability not in ("target_weights", "orders"):
        raise ValueError(f"unsupported strategy capability {capability!r}")
    packages = sorted({f"{dist.name}=={dist.version}" for dist in metadata.distributions()})
    strategy.on_start(start)
    _write_message(
        stdout, "handshake_ack", protocol_version=1, capability=capability,
        declared_params=list(strategy.declared_params), code_version=strategy.code_version,
        packages=packages, features=["in_universe_column"],
    )

    last_pushed_bar = None
    members: frozenset[str] = frozenset()
    while True:
        message = _read_message(stdin)
        kind = message.pop("type")
        if kind == "end":
            diagnostics = strategy.on_end(
                EndContext(message.get("final_bar_index"), message["reason"], start.params, start.seed)
            )
            if diagnostics is not None and not isinstance(diagnostics, dict):
                raise TypeError("on_end must return a dict or None")
            _write_message(stdout, "end_ack", diagnostics={} if diagnostics is None else diagnostics)
            return
        if kind != "bar":
            raise ValueError(f"expected bar or end, got {kind!r}")
        stream = message["stream"]
        if type(stream) is not bool:
            raise ValueError("bar stream flag must be a boolean")
        first, last = message["bar_range"]
        if stream:
            if any(type(index) is not int or index < 0 for index in (first, last)) or first > last:
                raise ValueError(f"invalid bar_range {first!r}..={last!r}")
            if last != message["bar_index"]:
                raise ValueError("bar_range must end at bar_index")
            if last_pushed_bar is not None and first != last_pushed_bar + 1:
                raise ValueError(f"non-contiguous bar_range: expected {last_pushed_bar + 1}, got {first}")
            # Both decoders consume the same binary stream. Any bytes buffered during
            # readline() or Arrow reads stay available to the next decoder.
            window.read_stream(stdin)
            last_pushed_bar = last
        added, removed = message["membership_added"], message["membership_removed"]
        members = (members - set(removed)) | set(added)
        decision = strategy.on_bar(BarContext(
            bar_index=message["bar_index"],
            bar_range=(first, last),
            positions={key: PositionSnapshot(**value) for key, value in message["positions"].items()},
            portfolio=PortfolioSnapshot(**message["portfolio"]),
            membership_added=added,
            membership_removed=removed,
            members=members,
            state=message["state"],
            params=start.params,
            seed=start.seed,
            timeframe=start.timeframe,
            lookback_bars=start.lookback_bars,
            _window=window.window(),
            _latest=window.latest(),
        ))
        _write_decision(stdout, capability, decision)


def _run(
    strategy_or_factory: Strategy | Callable[[], Strategy],
    stdin: BinaryIO | None,
    stdout: BinaryIO | None,
) -> int:
    default_stdio = stdin is None and stdout is None
    output = _protocol_stdout() if default_stdio else nullcontext(stdout)
    with output as out:
        if out is None:
            out = sys.stdout.buffer
        try:
            strategy = strategy_or_factory if isinstance(strategy_or_factory, Strategy) else strategy_or_factory()
            if not isinstance(strategy, Strategy):
                raise TypeError("strategy factory must return a Strategy")
            _serve(strategy, sys.stdin.buffer if stdin is None else stdin, out)
        except BaseException as error:
            traceback.print_exc()
            try:
                _write_message(out, "error", error=str(error))
            except (OSError, ValueError):
                pass  # The host may already have closed its end of the channel.
            return 1
    return 0


def serve_strategy(
    strategy: Strategy, *, stdin: BinaryIO | None = None, stdout: BinaryIO | None = None,
) -> int:
    """Serve a strategy on binary streams and return the exit status."""
    return _run(strategy, stdin, stdout)


def run_strategy(strategy_or_factory: Strategy | Callable[[], Strategy]) -> NoReturn:
    """Construct or serve a strategy under stdout protection, then exit."""
    raise SystemExit(_run(strategy_or_factory, None, None))
