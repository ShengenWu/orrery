# 20-session momentum

At each daily decision, rank current members of `demo_us_8` by `close[t] / close[t-20] - 1` using `demo_us_daily`. The SDK buffers 21 timestamps across incremental messages. Stay in cash during warm-up, skip symbols with missing or invalid endpoint prices, and break score ties by symbol ID. Equal-weight up to three eligible stocks. The engine applies the targets at the next bar using shares accounting.

From the repository root, install the SDK into the Python environment you will use. If you set `QB_PYTHON`, point it to that interpreter before starting the daemon or standalone backtest.

```sh
python3 -m pip install -e sdk/python
cd examples/demo-workspace
qb workspace trust
qb backtest --workspace . --spec specs/04_subprocess_momentum.json
```

See the [demo walkthrough](../../README.md) and the [Python strategy guide](../../../../docs/guides/write-strategy.en.md).
