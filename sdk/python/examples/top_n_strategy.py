"""Equal-weight the highest-scoring current members with usable data."""

from math import isfinite

from quant_bench.strategy import BarContext, StartContext, Strategy, Targets, run_strategy


class TopN(Strategy):
    declared_params = ("n",)

    def on_start(self, ctx: StartContext) -> None:
        self.n = ctx.params.get("n", 3)
        if type(self.n) is not int or self.n < 1:
            raise ValueError("n must be a positive integer")

    def on_bar(self, ctx: BarContext) -> Targets:
        eligible = []
        for row in ctx.latest().select(["symbol", "score", "close"]).to_pylist():
            symbol, score, close = row["symbol"], row["score"], row["close"]
            if symbol in ctx.members and all(v is not None and isfinite(v) for v in (score, close)):
                eligible.append((symbol, score))
        eligible.sort(key=lambda item: (-item[1], item[0]))
        selected = eligible[:self.n]
        return Targets(
            {symbol: 1.0 / len(selected) for symbol, _ in selected},
            {symbol: "top_n" for symbol, _ in selected},
        )


if __name__ == "__main__":
    run_strategy(TopN)
