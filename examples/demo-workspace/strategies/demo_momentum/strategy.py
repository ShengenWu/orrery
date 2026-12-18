"""Equal-weight the three strongest 20-session returns in the demo universe."""

from math import isfinite

from quant_bench.strategy import BarContext, Strategy, Targets, run_strategy


class Momentum(Strategy):
    def on_bar(self, ctx: BarContext) -> Targets:
        # The SDK keeps the last 21 timestamps across incremental Arrow streams.
        closes = {}
        for row in ctx.window().select(["ts", "symbol", "close"]).to_pylist():
            closes.setdefault(row["ts"], {})[row["symbol"]] = row["close"]
        if len(closes) < 21:
            return Targets({})

        sessions = sorted(closes)
        previous, current = closes[sessions[-21]], closes[sessions[-1]]
        scores = []
        for symbol in ctx.members:
            today, then = current.get(symbol), previous.get(symbol)
            if not all(price is not None and price > 0 and isfinite(price) for price in (today, then)):
                continue
            momentum = today / then - 1.0
            if isfinite(momentum):
                scores.append((symbol, momentum))

        selected = sorted(scores, key=lambda item: (-item[1], item[0]))[:3]
        if not selected:
            return Targets({})
        return Targets({symbol: 1.0 / len(selected) for symbol, _ in selected})


if __name__ == "__main__":
    run_strategy(Momentum)
