"""Canonicalize prediction tables for factor registration."""

from collections import Counter
from datetime import date
import hashlib
import math
import re


def prepare_predictions(table, date_col, symbol_col, score_col, max_missing_ratio):
    import pyarrow as pa

    columns = [date_col, symbol_col, score_col]
    if not isinstance(table, pa.Table):
        try:
            import pandas as pd
        except ImportError:
            pd = None
        try:
            import polars as pl
        except ImportError:
            pl = None
        if pd is not None and isinstance(table, pd.DataFrame):
            for col in columns:
                if list(table.columns).count(col) != 1:
                    raise ValueError(f"column {col!r} must exist exactly once")
            table = pa.Table.from_pandas(table.loc[:, columns], preserve_index=False)
        elif pl is not None and isinstance(table, pl.DataFrame):
            for col in columns:
                if table.columns.count(col) != 1:
                    raise ValueError(f"column {col!r} must exist exactly once")
            table = table.select(columns).to_arrow()
        else:
            raise TypeError("table must be a pyarrow.Table, pandas.DataFrame, or polars.DataFrame")
    if not isinstance(max_missing_ratio, (int, float)) or not 0 <= max_missing_ratio <= 1:
        raise ValueError("max_missing_ratio must be between 0 and 1")
    for col in (date_col, symbol_col, score_col):
        if table.column_names.count(col) != 1:
            raise ValueError(f"column {col!r} must exist exactly once")
    if not table.num_rows:
        raise ValueError("table must not be empty")
    dates, symbols, scores = (table[col].combine_chunks() for col in (date_col, symbol_col, score_col))
    dtype = dates.type
    if dates.null_count:
        raise ValueError("date contains null values")
    if pa.types.is_timestamp(dtype):
        if dtype.tz is not None:
            raise ValueError("timezone-aware timestamps must first be converted to exchange local dates")
        units_per_day = {"s": 86400, "ms": 86400000, "us": 86400000000, "ns": 86400000000000}[dtype.unit]
        raw = dates.cast(pa.int64()).to_pylist()
        bad = [v for v in raw if v % units_per_day][:5]
        if bad:
            raise ValueError(f"timestamps must be midnight: {bad}")
        dates = dates.cast(pa.date32())
    elif pa.types.is_date(dtype):
        dates = dates.cast(pa.date32())
    elif pa.types.is_string(dtype) or pa.types.is_large_string(dtype):
        values = dates.to_pylist()
        bad = []
        parsed = []
        for value in values:
            try:
                if not re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", value):
                    raise ValueError
                parsed.append(date.fromisoformat(value))
            except ValueError:
                if len(bad) < 5:
                    bad.append(value)
        if bad:
            raise ValueError(f"invalid dates (expected YYYY-MM-DD): {bad}")
        dates = pa.array(parsed, type=pa.date32())
    else:
        raise ValueError(f"unsupported date type: {dtype}")
    if not (pa.types.is_string(symbols.type) or pa.types.is_large_string(symbols.type)):
        raise ValueError("symbol must have string type")
    syms = symbols.to_pylist()
    bad = [s for s in syms if s is None or not s or s != s.strip()][:5]
    if bad:
        raise ValueError(f"invalid symbols: {bad}")
    if not (pa.types.is_integer(scores.type) or pa.types.is_floating(scores.type)):
        raise ValueError("score must have integer or floating type")
    if pa.types.is_integer(scores.type):
        bad = [v for v in scores.to_pylist() if v is not None and abs(v) > 2**53][:5]
        if bad:
            raise ValueError(f"score column {score_col!r} has integers outside the exact float64 range: {bad}")
    vals = scores.cast(pa.float64()).to_pylist()
    bad = [v for v in vals if v is not None and math.isinf(v)][:5]
    if bad:
        raise ValueError(f"infinite scores: {bad}")
    vals = [float('nan') if v is None or math.isnan(v) else v for v in vals]
    missing = sum(math.isnan(v) for v in vals)
    if missing == len(vals) or missing / len(vals) > max_missing_ratio:
        raise ValueError(f"missing score ratio {missing / len(vals):.3f} exceeds limit or all scores are missing")
    days = dates.to_pylist()
    keys = list(zip(days, syms))
    counts = Counter(keys)
    duplicates = [key for key, count in counts.items() if count > 1][:5]
    if duplicates:
        raise ValueError(f"duplicate (date, symbol) keys: {duplicates}")
    ordered = sorted(zip(days, syms, vals), key=lambda row: (row[0], row[1]))
    canonical = pa.table({
        "date": pa.array([r[0] for r in ordered], type=pa.date32()),
        "symbol": pa.array([r[1] for r in ordered], type=pa.string()),
        "value": pa.array([r[2] for r in ordered], type=pa.float64()),
    })
    sink = pa.BufferOutputStream()
    with pa.ipc.new_stream(sink, canonical.schema) as writer:
        writer.write_table(canonical)
    digest = hashlib.sha256(sink.getvalue().to_pybytes()).hexdigest()
    warnings = []
    unqualified = sorted({s for s in syms if ':' not in s})
    if unqualified:
        warnings.append(f"symbols usually include a market prefix such as US:SPY: {unqualified[:5]}")
    distinct_days = set(days)
    if len(distinct_days) < 20:
        warnings.append(f"only {len(distinct_days)} distinct dates; at least 20 are recommended")
    valid = Counter(d for d, v in zip(days, vals) if not math.isnan(v))
    sparse = [(d.isoformat(), valid[d]) for d in sorted(distinct_days) if valid[d] < 4]
    if sparse:
        warnings.append(f"fewer than 4 valid symbols on dates: {sparse[:5]}")
    return canonical, digest, len(distinct_days), len(set(syms)), warnings
