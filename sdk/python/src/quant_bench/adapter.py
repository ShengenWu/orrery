"""Implement a Quant-Bench data source over stdin/stdout and Arrow IPC."""

from __future__ import annotations

import ctypes
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from abc import ABC, abstractmethod
from collections.abc import Callable, Iterable, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field, fields
from datetime import date, datetime
from itertools import chain
from pathlib import Path
from typing import BinaryIO, NoReturn, TextIO

import pyarrow as pa
import pyarrow.compute as pc

REQUIRED_FIELDS = ("open", "high", "low", "close", "volume")
OPTIONAL_FIELDS = ("vwap", "amount", "dividend", "split_ratio")
FLUSH_ROWS = 65_536

_DATE_FREQUENCIES = ("1d", "1w")
_EVENT_TIMESTAMP = pa.timestamp("ms", tz="UTC")
_EVENT_RESERVED_FIELDS = frozenset(
    (*REQUIRED_FIELDS, *OPTIONAL_FIELDS, "symbol", "ts", "ret", "adv20",
     "event_time", "available_at", "member")
)
_RFC3339 = re.compile(
    r"\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})"
)


class AdapterError(ValueError):
    """An invalid adapter argument, request, or response."""


class _JsonRecord:
    def to_dict(self) -> dict:
        """Return the record with absent optional fields omitted."""
        result = {}
        for item in fields(self):
            value = getattr(self, item.name)
            if value is not None and not (item.metadata.get("omit_empty") and not value):
                result[item.name] = value
        return result


@dataclass
class SourceDescription(_JsonRecord):
    market: str
    frequency: str
    timezone: str
    currency: str
    adjustment: str
    fields: list[str]
    natural_order: str
    categorical_fields: list[str] = field(default_factory=list, metadata={"omit_empty": True})
    memberships: list[str] = field(default_factory=list)
    kind: str = "bars"

    def __post_init__(self) -> None:
        if self.kind not in ("bars", "events"):
            raise ValueError(f"kind must be 'bars' or 'events', got {self.kind!r}")

    def to_dict(self) -> dict:
        result = super().to_dict()
        if self.kind == "bars":
            del result["kind"]  # The wire protocol defaults to bars.
        return result


@dataclass
class InstrumentEntry(_JsonRecord):
    symbol: str
    start: str
    end: str
    name: str | None = None
    kind: str | None = None
    lot_size: float | None = None
    tick_size: float | None = None
    multiplier: float | None = None
    margin_rate: float | None = None
    shortable: bool | None = None


@dataclass
class ReadRequest(_JsonRecord):
    symbols: list[str] | None = None
    start: str | None = None
    end: str | None = None
    fields: list[str] = field(default_factory=list, metadata={"omit_empty": True})

    def wants_symbol(self, symbol: str) -> bool:
        return self.symbols is None or symbol in self.symbols

    def wants_date(self, date_str: str) -> bool:
        return (self.start is None or self.start <= date_str) and (
            self.end is None or date_str <= self.end
        )


@dataclass
class MembershipRow(_JsonRecord):
    symbol: str
    start: str
    end: str | None = None


@dataclass
class Bar(_JsonRecord):
    open: float
    high: float
    low: float
    close: float
    volume: float
    vwap: float | None = None
    amount: float | None = None
    dividend: float | None = None
    split_ratio: float | None = None

    @classmethod
    def ohlcv(cls, open: float, high: float, low: float, close: float, volume: float) -> Bar:
        return cls(open, high, low, close, volume)

    @staticmethod
    def is_standard(name: str) -> bool:
        return name in REQUIRED_FIELDS or name in OPTIONAL_FIELDS


@dataclass
class AdapterArgs:
    path: Path
    extra: dict[str, str] = field(default_factory=dict)

    def get(self, key: str) -> str | None:
        return self.extra.get(key)

    @classmethod
    def parse_from(cls, argv: Sequence[str]) -> tuple[str, AdapterArgs]:
        """Parse arguments after the script name, returning the command and its options."""
        args = iter(argv)
        command = next(args, None)
        if command not in ("serve", "test"):
            raise AdapterError(
                "expected serve or test: <adapter> serve|test --path <dir> [--key value]..."
            )
        path = None
        extra = {}
        for option in args:
            if not option.startswith("--") or option == "--":
                raise AdapterError(f"unexpected argument {option!r}")
            value = next(args, None)
            if value is None:
                raise AdapterError(f"missing value for {option}")
            if option == "--path":
                path = Path(value)
            else:
                extra[option[2:]] = value
        if path is None:
            raise AdapterError("--path <raw data dir> is required")
        return command, cls(path, extra)


def bar_schema_with_categories(
    frequency: str, fields: Sequence[str], categorical_fields: Sequence[str] = ()
) -> pa.Schema:
    ts_type = pa.date32() if frequency in _DATE_FREQUENCIES else pa.timestamp("ms", tz="UTC")
    columns = [
        pa.field("symbol", pa.string(), nullable=False),
        pa.field("ts", ts_type, nullable=False),
    ]
    columns.extend(
        pa.field(name, pa.string() if name in categorical_fields else pa.float64())
        for name in fields
    )
    return pa.schema(columns)


def resolve_fields(desc: SourceDescription, req: ReadRequest) -> list[str]:
    """Return requested fields in output order, including categories by default for events."""
    if desc.kind == "events":
        if not req.fields:
            return [*desc.fields, *desc.categorical_fields]
        if len(set(req.fields)) != len(req.fields):
            raise AdapterError("duplicate requested event field")
    for name in req.fields:
        if name not in desc.fields and name not in desc.categorical_fields:
            raise AdapterError(f"field {name!r} is not provided by this source")
    return list(req.fields or desc.fields)


class BarSink:
    """Collect a read's rows and Arrow batches in the order they were supplied."""

    def __init__(
        self, frequency: str, fields: Sequence[str], categorical_fields: Sequence[str] = ()
    ) -> None:
        self.fields = tuple(fields)
        self.schema = bar_schema_with_categories(frequency, self.fields, categorical_fields)
        self._daily = frequency in _DATE_FREQUENCIES
        self._categories = frozenset(categorical_fields)
        self._columns = [[] for _ in self.schema]
        self._batches: list[pa.RecordBatch] = []

    def push(
        self,
        symbol: str,
        ts: date | datetime | str | int,
        bar: Bar,
        extra: Mapping[str, float | None] | None = None,
        categories: Mapping[str, str | None] | None = None,
    ) -> None:
        """Buffer one bar. Missing and NaN numeric values become Arrow nulls."""
        if not isinstance(symbol, str):
            raise AdapterError("symbol must be a string")
        row = [symbol, self._timestamp(ts)]
        extra = extra if extra is not None else {}
        categories = categories if categories is not None else {}
        for name in self.fields:
            if name in self._categories:
                category = categories.get(name)
                if category is not None and not isinstance(category, str):
                    raise AdapterError(f"categorical field {name!r} must be a string or None")
                row.append(category)
            else:
                value = getattr(bar, name) if Bar.is_standard(name) else extra.get(name)
                row.append(None if value is None or math.isnan(value) else value)
        for column, value in zip(self._columns, row):
            column.append(value)
        if len(self._columns[0]) >= FLUSH_ROWS:
            self._flush()

    def _timestamp(self, ts: date | datetime | str | int) -> date | datetime | int:
        if isinstance(ts, int) and not isinstance(ts, bool):
            return ts
        if self._daily:
            if isinstance(ts, str):
                parsed = date.fromisoformat(ts)
                if parsed.isoformat() == ts:
                    return parsed
            elif isinstance(ts, date) and not isinstance(ts, datetime):
                return ts
            raise AdapterError("daily and weekly bars require a date, YYYY-MM-DD, or epoch days")
        if isinstance(ts, str) and _RFC3339.fullmatch(ts):
            return datetime.fromisoformat(ts.replace("z", "Z"))
        if isinstance(ts, datetime):
            return ts
        raise AdapterError("intraday bars require a datetime, RFC3339 timestamp, or epoch milliseconds")

    def write_batch(self, batch: pa.RecordBatch) -> None:
        """Append an Arrow batch after any buffered rows."""
        if not isinstance(batch, pa.RecordBatch):
            raise AdapterError("read must yield PyArrow RecordBatch objects")
        if not batch.schema.equals(self.schema):
            raise AdapterError(f"batch schema mismatch: expected {self.schema}, got {batch.schema}")
        batch.validate(full=True)
        if batch.column(0).null_count or batch.column(1).null_count:
            raise AdapterError("symbol and ts must be non-null")
        self._flush()
        if batch.num_rows:
            self._batches.append(batch)

    def _flush(self) -> None:
        if self._columns[0]:
            arrays = [
                pa.array(column, type=spec.type)
                for column, spec in zip(self._columns, self.schema)
            ]
            self._batches.append(pa.RecordBatch.from_arrays(arrays, schema=self.schema))
            self._columns = [[] for _ in self.schema]

    def _finish(self) -> list[pa.RecordBatch]:
        self._flush()
        return self._batches


class EventSink:
    """Collect Arrow event batches in request projection order."""

    def __init__(self, desc: SourceDescription, req: ReadRequest | None = None) -> None:
        if desc.kind != "events":
            raise AdapterError("EventSink requires kind='events'")
        if desc.frequency not in ("events", ""):
            raise AdapterError("event frequency must be 'events' or empty")
        names = desc.fields + desc.categorical_fields
        if not names:
            raise AdapterError("declare at least one event field")
        if len(set(names)) != len(names):
            raise AdapterError("event fields must be unique across both field declarations")
        for name in names:
            if not name or name in _EVENT_RESERVED_FIELDS or name.endswith("_count"):
                raise AdapterError(f"invalid event field name {name!r}")

        self._request = req if req is not None else ReadRequest()
        self.fields = tuple(resolve_fields(desc, self._request))
        self._market = desc.market
        self._values = [
            pa.field(name, pa.string() if name in desc.categorical_fields else pa.float64())
            for name in self.fields
        ]
        self._explicit_availability: bool | None = None
        self._batches: list[pa.RecordBatch] = []

    @property
    def schema(self) -> pa.Schema:
        """Return the projected schema. Before the first batch it includes available_at."""
        return self._schema(self._explicit_availability is not False)

    def _schema(self, explicit_availability: bool) -> pa.Schema:
        keys = [
            pa.field("symbol", pa.string(), nullable=False),
            pa.field("event_time", _EVENT_TIMESTAMP, nullable=False),
        ]
        if explicit_availability:
            keys.append(pa.field("available_at", _EVENT_TIMESTAMP, nullable=False))
        return pa.schema([*keys, *self._values])

    def omit_available_at(self) -> None:
        """Use event_time and the registry delay, including when a read emits no batches."""
        if self._explicit_availability is True:
            raise AdapterError("cannot omit available_at after emitting explicit availability")
        self._explicit_availability = False

    def write_batch(self, batch: pa.RecordBatch) -> None:
        """Validate and append an event batch with the read's availability layout."""
        if not isinstance(batch, pa.RecordBatch):
            raise AdapterError("read_events must write PyArrow RecordBatch objects")
        names = batch.schema.names
        actual_names = set(names)
        if len(actual_names) != len(names):
            raise AdapterError("event batch contains duplicate columns")
        explicit = "available_at" in actual_names
        if self._explicit_availability is not None and explicit != self._explicit_availability:
            raise AdapterError("available_at must be supplied or omitted for the entire read")

        schema = self._schema(explicit)
        expected_names = set(schema.names)
        for name in names:
            if name not in expected_names:
                raise AdapterError(f"unexpected event column {name!r}")
        batch.validate(full=True)
        columns = []
        for spec in schema:
            if spec.name not in actual_names:
                raise AdapterError(f"missing event column {spec.name!r}")
            column = batch.column(spec.name)
            if column.type != spec.type:
                raise AdapterError(
                    f"event column {spec.name!r} must have type {spec.type}, got {column.type}"
                )
            if not spec.nullable and column.null_count:
                raise AdapterError(f"event column {spec.name!r} must be non-null")
            columns.append(column)

        if batch.num_rows:
            symbol, event_time = columns[:2]
            pattern = rf"^{re.escape(self._market)}:[\s\S]"
            if not pc.all(pc.match_substring_regex(symbol, pattern)).as_py():
                raise AdapterError(f"event symbol must be a global id {self._market}:CODE")
            if explicit and pc.any(pc.less(columns[2], event_time)).as_py():
                raise AdapterError("available_at must be at or after event_time")
            self._validate_request(
                symbol, columns[2] if explicit else event_time,
                "available_at" if explicit else "event_time",
            )
            self._batches.append(pa.RecordBatch.from_arrays(columns, schema=schema))
        self._explicit_availability = explicit

    def _validate_request(self, symbol: pa.Array, visible: pa.Array, time_column: str) -> None:
        req = self._request
        if req.symbols is not None:
            requested = pa.array(req.symbols, type=pa.string())
            if not pc.all(pc.is_in(symbol, value_set=requested)).as_py():
                raise AdapterError("event stream returned an unrequested symbol")
        epoch = date(1970, 1, 1)
        for bound, compare, offset in ((req.start, pc.less, 0), (req.end, pc.greater_equal, 1)):
            if bound is not None:
                limit = ((date.fromisoformat(bound) - epoch).days + offset) * 86_400_000
                if pc.any(compare(visible.cast(pa.int64()), limit)).as_py():
                    raise AdapterError(f"{time_column} is outside the requested UTC date range")


class Adapter(ABC):
    @abstractmethod
    def describe(self) -> SourceDescription:
        """Return the fixed source metadata."""

    @abstractmethod
    def instruments(self) -> list[InstrumentEntry]:
        """List the available instruments and their coverage."""

    @abstractmethod
    def read(self, req: ReadRequest, sink: BarSink) -> Iterable[pa.RecordBatch] | None:
        """Read only the requested data, emitting each symbol in increasing time order."""

    def read_events(self, req: ReadRequest, sink: EventSink) -> None:
        """Read requested events by UTC date of available_at or event_time with delay."""
        raise NotImplementedError("event source adapters must implement read_events")

    def membership(self, name: str) -> list[MembershipRow]:
        raise AdapterError(f"this adapter does not provide membership {name!r}")


@contextmanager
def _protocol_stdout():
    original = sys.stdout
    raw_out = original.buffer
    inheritable = os.get_inheritable(1)
    with os.fdopen(os.dup(1), "wb") as out:
        os.dup2(sys.stderr.fileno(), 1, inheritable=inheritable)
        sys.stdout = sys.stderr
        try:
            yield out
        finally:
            try:
                # Drain cached Python stdout and C stdio before putting fd 1 back.
                raw_out.flush()
                sys.stderr.flush()
                ctypes.CDLL(None).fflush(None)
            finally:
                sys.stdout = original
                os.dup2(out.fileno(), 1, inheritable=inheritable)


def _json_record(value):
    if isinstance(value, _JsonRecord):
        return value.to_dict()
    raise TypeError(f"{type(value).__name__} is not a JSON value")


def _json_line(value: dict) -> bytes:
    encoded = json.dumps(value, allow_nan=False, default=_json_record, separators=(",", ":"))
    return (encoded + "\n").encode("utf-8")


def _reject_json_constant(value: str) -> NoReturn:
    raise AdapterError(f"invalid JSON constant {value!r}")


def _read_request(request: dict) -> ReadRequest:
    symbols = request.get("symbols")
    start = request.get("start")
    end = request.get("end")
    fields = request.get("fields", [])
    if symbols is not None and (
        not isinstance(symbols, list) or any(not isinstance(s, str) for s in symbols)
    ):
        raise AdapterError("symbols must be an array of strings or null")
    if not isinstance(fields, list) or any(not isinstance(f, str) for f in fields):
        raise AdapterError("fields must be an array of strings")
    if any(bound is not None and not isinstance(bound, str) for bound in (start, end)):
        raise AdapterError("start and end must be date strings or null")
    return ReadRequest(symbols, start, end, fields)


def _collect(
    adapter: Adapter, desc: SourceDescription, req: ReadRequest
) -> tuple[pa.Schema, list[pa.RecordBatch]]:
    if desc.kind == "events":
        events = EventSink(desc, req)
        adapter.read_events(req, events)
        return events.schema, events._batches
    sink = BarSink(desc.frequency, resolve_fields(desc, req), desc.categorical_fields)
    returned = adapter.read(req, sink)
    if returned is not None:
        for batch in returned:
            sink.write_batch(batch)
    return sink.schema, sink._finish()


def _write_stream(stdout: BinaryIO, schema: pa.Schema, batches: list[pa.RecordBatch]) -> None:
    with pa.ipc.new_stream(stdout, schema) as writer:
        for batch in batches:
            writer.write_batch(batch)
    stdout.flush()


def _serve(adapter: Adapter, stdin: Iterable[bytes | str], stdout: BinaryIO) -> None:
    desc = adapter.describe()
    for line in stdin:
        if not line.strip():
            continue
        stream = None
        try:
            if isinstance(line, bytes):
                line = line.decode("utf-8")
            request = json.loads(line, parse_constant=_reject_json_constant)
            if not isinstance(request, dict):
                raise AdapterError("request must be a JSON object")
            op = request.get("op")
            if op == "describe":
                result = desc
            elif op == "instruments":
                result = adapter.instruments()
            elif op == "membership":
                name = request.get("name")
                if not isinstance(name, str):
                    raise AdapterError("membership name must be a string")
                result = adapter.membership(name)
            elif op == "read":
                stream = _collect(adapter, desc, _read_request(request))
            else:
                raise AdapterError(f"unknown operation {op!r}")
            response = (
                {"ok": True, "result": result} if stream is None else {"ok": True, "stream": True}
            )
            header = _json_line(response)
        except Exception as error:
            stream = None
            header = _json_line({"ok": False, "error": str(error)})

        stdout.write(header)
        stdout.flush()
        if stream is not None:
            _write_stream(stdout, *stream)
            del stream


def _receive_init(
    stdin: BinaryIO | TextIO, stdout: BinaryIO, args: AdapterArgs
) -> tuple[Iterable[bytes | str], bool]:
    for line in stdin:
        if not line.strip():
            continue
        try:
            request = json.loads(line, parse_constant=_reject_json_constant)
        except (ValueError, UnicodeError):
            request = None
        if not isinstance(request, dict) or request.get("op") != "init":
            return chain((line,), stdin), False
        values = request.get("args")
        if not isinstance(values, dict):
            stdout.write(_json_line({"ok": False, "error": "init args must be an object"}))
            stdout.flush()
            raise AdapterError("invalid adapter init")
        args.extra.update({
            key: value if isinstance(value, str) else json.dumps(
                value, ensure_ascii=False, separators=(",", ":"),
            )
            for key, value in values.items()
        })
        stdout.write(_json_line({"ok": True, "result": {"init": True}}))
        stdout.flush()
        return stdin, True
    return stdin, False


def serve(
    adapter: Adapter, stdin: BinaryIO | TextIO | None = None, stdout: BinaryIO | None = None
) -> None:
    """Serve until EOF. Global stdout is redirected only with default stdio."""
    if stdin is None and stdout is None:
        with _protocol_stdout() as out:
            _serve(adapter, sys.stdin.buffer, out)
    else:
        _serve(
            adapter,
            sys.stdin.buffer if stdin is None else stdin,
            sys.stdout.buffer if stdout is None else stdout,
        )


def _toml_string(value: str) -> str:
    # JSON basic string escapes are valid in TOML. Keep Unicode scalars intact.
    return json.dumps(value, ensure_ascii=False).replace("\x7f", r"\u007f")


def _test_source(
    qb: str, adapter: Adapter, args: AdapterArgs, script: Path, stdout: BinaryIO
) -> int:
    desc = adapter.describe()
    with tempfile.TemporaryDirectory(prefix="qb-python-adapter-") as directory:
        root = Path(directory)
        wrapper = root / "adapter"
        wrapper.write_text(
            f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(script))} "$@"\n',
            encoding="utf-8",
        )
        wrapper.chmod(0o700)
        source = {
            "name": "Python adapter",
            "path": str(args.path.absolute()),
            "adapter": str(wrapper),
            "market": desc.market,
            "frequency": desc.frequency,
            "timezone": desc.timezone,
            "currency": desc.currency,
            "adjustment": desc.adjustment,
        }
        for key, value in args.extra.items():
            if key in ("name", "adapter", "field_aggregations", "bars_per_year"):
                raise AdapterError(f"--{key} is reserved by the source registry")
            source[key] = value
        if desc.kind == "events":
            source["kind"] = desc.kind
        registry = root / "registry.toml"
        entries = "".join(
            f"{_toml_string(key)} = {_toml_string(value)}\n" for key, value in source.items()
        )
        registry.write_text(f"[sources.python_adapter]\n{entries}", encoding="utf-8")
        command = [qb, "source", "test", "python_adapter"]
        if (symbols := args.get("symbols")) is not None:
            command.extend(["--symbols", symbols])
        status = subprocess.run(
            command, env={**os.environ, "QB_REGISTRY": str(registry)}, stdout=stdout
        )
        return status.returncode if status.returncode >= 0 else 128 - status.returncode


def run(make: Callable[[AdapterArgs], Adapter], argv: Sequence[str] | None = None) -> NoReturn:
    """Run an adapter script's serve or test command and exit with its status."""
    try:
        with _protocol_stdout() as out:
            command, args = AdapterArgs.parse_from(sys.argv[1:] if argv is None else argv)
            stdin = sys.stdin.buffer
            requests: Iterable[bytes | str] = stdin
            initialized = False
            if command == "serve" or not sys.stdin.isatty():
                requests, initialized = _receive_init(stdin, out, args)
            qb = None
            if command == "test" and not initialized:
                qb = os.environ.get("QB_BIN") or shutil.which("qb")
                if not qb:
                    raise AdapterError("qb not found; set QB_BIN or install qb on PATH")
            try:
                adapter = make(args)
            except Exception as error:
                raise AdapterError(f"failed to construct adapter: {error}") from error
            if qb is None:
                _serve(adapter, requests, out)
                code = 0
            else:
                code = _test_source(qb, adapter, args, Path(sys.argv[0]).absolute(), out)
    except Exception as error:
        print(f"adapter error: {error}", file=sys.stderr)
        code = 2
    raise SystemExit(code)
