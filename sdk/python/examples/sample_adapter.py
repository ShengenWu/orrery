#!/usr/bin/env python3
"""Synthetic daily and four-hour bars for exercising the adapter protocol."""

from datetime import date, datetime, time, timezone

from quant_bench import (
    Adapter,
    AdapterArgs,
    AdapterError,
    Bar,
    BarSink,
    InstrumentEntry,
    MembershipRow,
    ReadRequest,
    SourceDescription,
    run,
)

DAYS = (date(2024, 1, 2), date(2024, 1, 3), date(2024, 1, 4))
SYMBOLS = ("US:AAPL", "US:MSFT")


class SampleAdapter(Adapter):
    def __init__(self, args: AdapterArgs) -> None:
        self.frequency = args.get("frequency") or "1d"
        if self.frequency not in ("1d", "4h"):
            raise AdapterError("sample frequency must be 1d or 4h")

    def describe(self) -> SourceDescription:
        return SourceDescription(
            market="US",
            frequency=self.frequency,
            timezone="America/New_York",
            currency="USD",
            adjustment="raw",
            fields=["open", "high", "low", "close", "volume", "pe"],
            natural_order="by_symbol",
            categorical_fields=["sector"],
            memberships=["core"],
        )

    def instruments(self) -> list[InstrumentEntry]:
        return [
            InstrumentEntry(
                symbol,
                DAYS[0].isoformat(),
                DAYS[-1].isoformat(),
                name=symbol.split(":")[1],
                kind="stock",
                lot_size=100,
                tick_size=0.01,
                multiplier=1,
                margin_rate=0.5,
                shortable=symbol == "US:MSFT",
            )
            for symbol in SYMBOLS
        ]

    def membership(self, name: str) -> list[MembershipRow]:
        if name != "core":
            return super().membership(name)
        return [
            MembershipRow("US:AAPL", "2024-01-02"),
            MembershipRow("US:MSFT", "2024-01-03", "2024-01-04"),
        ]

    def read(self, req: ReadRequest, sink: BarSink) -> None:
        print("debug from user code")
        for symbol_index, symbol in enumerate(SYMBOLS):
            if not req.wants_symbol(symbol):
                continue
            for day_index, day in enumerate(DAYS):
                if not req.wants_date(day.isoformat()):
                    continue
                times = (day,)
                if self.frequency == "4h":
                    times = tuple(
                        datetime.combine(day, time(hour, 30, tzinfo=timezone.utc))
                        for hour in (14, 18)
                    )
                sector = "Technology" if symbol == "US:AAPL" or day_index != 1 else None
                for slot, ts in enumerate(times):
                    base = 100 + 20 * symbol_index + 2 * day_index + slot
                    sink.push(
                        symbol,
                        ts,
                        Bar.ohlcv(base, base + 2, base - 1, base + 1, 1_000),
                        extra={"pe": 23 + symbol_index},
                        categories={"sector": sector},
                    )


if __name__ == "__main__":
    run(SampleAdapter)
