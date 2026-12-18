"""Regenerate the demo's entirely synthetic data beside this script."""

from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from random import Random

import pyarrow as pa
import pyarrow.parquet as pq


DATA = Path(__file__).resolve().parent
US_SYMBOLS = tuple(
    f"US:DEMO_{name}"
    for name in ("ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON", "ZETA", "ETA", "THETA")
)
CRYPTO_SYMBOLS = tuple(f"CRYPTO:COIN_{letter}" for letter in "ABCD")


def bar(symbol, ts, previous, change, noise, spread, volume, rng):
    # Use integer cents for the price path and quantize VWAP to the same grid.
    open_ = max(500, previous + rng.randint(-spread, spread))
    close = max(500, open_ + change + rng.randint(-noise, noise))
    high = max(open_, close) + rng.randint(1, spread)
    low = min(open_, close) - rng.randint(1, spread)
    vwap = (open_ + high + low + 2 * close) // 5
    return (symbol, ts, open_ / 100, high / 100, low / 100, close / 100, volume, vwap / 100), close


def us_bars(rng):
    symbols = (*US_SYMBOLS, "US:BENCH")
    closes = [6_500 + 350 * i for i in range(len(symbols))]
    first, last = date(2023, 1, 3), date(2024, 12, 31)
    session = 0
    for day in range((last - first).days + 1):
        ts = first + timedelta(days=day)
        if ts.weekday() >= 5:
            continue
        market_move = rng.randint(-55, 65)
        for i, symbol in enumerate(symbols):
            # Stagger the stock trends so the relative rankings change over time.
            trend = (18, 2, -14, 6)[(session // 35 + i) % 4]
            drift = market_move + (trend if symbol != "US:BENCH" else 4)
            volume = rng.randint(3_000, 12_000) * 100
            row, closes[i] = bar(symbol, ts, closes[i], drift, 48, 25, volume, rng)
            yield row
        session += 1


def crypto_bars(rng):
    closes = [7_000 + 450 * i for i in range(len(CRYPTO_SYMBOLS))]
    first = datetime(2024, 1, 1, tzinfo=timezone.utc)
    for hour in range(120 * 24):
        ts = first + timedelta(hours=hour)
        for i, symbol in enumerate(CRYPTO_SYMBOLS):
            # Six-day up and down legs with quiet periods between reversals.
            phase = ((hour // 24 + 3 * i) % 16) // 2
            drift = (10, 10, 10, 0, -10, -10, -10, 0)[phase]
            volume = rng.randint(700, 2_200)
            row, closes[i] = bar(symbol, ts, closes[i], drift, 7, 3, volume, rng)
            yield row


def write_bars(directory, ts_type, rows):
    schema = pa.schema([
        ("symbol", pa.string()),
        ("ts", ts_type),
        *((name, pa.float64()) for name in ("open", "high", "low", "close", "volume", "vwap")),
    ])
    table = pa.Table.from_arrays(
        [pa.array(values, type=field.type) for values, field in zip(zip(*rows), schema)],
        schema=schema,
    )
    directory.mkdir(parents=True, exist_ok=True)
    pq.write_table(table, directory / "bars.parquet", compression="snappy")


def write_sectors():
    sectors = ["Tech", "Health", "Finance", "Tech", "Health", "Finance", "Tech", "Finance"]
    table = pa.table({
        "symbol": [*US_SYMBOLS, US_SYMBOLS[0], US_SYMBOLS[4]],
        "ts": pa.array(
            [date(2023, 1, 3)] * len(US_SYMBOLS) + [date(2023, 10, 2), date(2024, 7, 1)],
            type=pa.date32(),
        ),
        "sector": [*sectors, "Finance", "Tech"],
    })
    parquet = DATA / "demo_sector.parquet"
    pq.write_table(table, parquet, compression="snappy")

    # The HTTP registration endpoint accepts Arrow IPC streams.
    table = pq.read_table(parquet)
    with pa.ipc.new_stream(DATA / "demo_sector.arrow", table.schema) as writer:
        writer.write_table(table)


if __name__ == "__main__":
    write_bars(DATA / "us_daily", pa.date32(), us_bars(Random(42)))
    write_bars(DATA / "crypto_hourly", pa.timestamp("ms", tz="UTC"), crypto_bars(Random(43)))
    write_sectors()
