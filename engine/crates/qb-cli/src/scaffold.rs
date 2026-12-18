//! Strategy template generation shared by the CLI and the strategy-host integration test.

use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const FILES: [&str; 3] = ["strategy.py", "strategy.toml", "README.md"];

pub fn generate(name: &str, template: &str, out: Option<&Path>, force: bool) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "strategy name must contain only ASCII letters, digits, '-' or '_'"
    );
    let (script, settings, readme) = match template {
        "pairs" => (PAIRS_PY, PAIRS_TOML, PAIRS_README),
        "rolling-ml" => (ROLLING_PY, ROLLING_TOML, ROLLING_README),
        "mvo" => (MVO_PY, MVO_TOML, MVO_README),
        _ => anyhow::bail!("unknown strategy template {template:?}"),
    };
    let config = format!(
        "# Reserved for workspace strategy registration wiring in M7.1b.\n\
         id = \"{name}\"\nname = \"{name}\"\nlang = \"python\"\ntemplate = \"{template}\"\n\
         command = [\"python\", \"strategy.py\"]\n{settings}"
    );
    let readme = format!("# {name}\n\n{readme}\n{PROTOCOL_README}");
    let out = out.map_or_else(
        || Path::new("strategies").join(name),
        |path| path.components().collect(),
    );
    fs::create_dir_all(&out)
        .with_context(|| format!("create strategy directory {}", out.display()))?;
    ensure!(
        fs::symlink_metadata(&out)?.is_dir(),
        "strategy output must be a directory: {}",
        out.display()
    );
    ensure!(
        force || fs::read_dir(&out)?.next().transpose()?.is_none(),
        "strategy directory is not empty: {} (use --force to replace generated files)",
        out.display()
    );

    // Stage all files before publishing. The directory also prevents simultaneous
    // scaffold invocations from interleaving writes to the same destination.
    let staging = out.join(".qb-strategy-scaffold");
    fs::create_dir(&staging).with_context(|| format!("create {}", staging.display()))?;
    let result = write_templates(&out, &staging, [script, &config, &readme], force);
    let cleanup = fs::remove_dir_all(staging);
    result?;
    cleanup?;
    Ok(out)
}

fn write_templates(out: &Path, staging: &Path, contents: [&str; 3], force: bool) -> Result<()> {
    for (name, content) in FILES.into_iter().zip(contents) {
        let destination = out.join(name);
        match fs::symlink_metadata(&destination) {
            Ok(entry) => ensure!(
                force && entry.is_file(),
                "cannot replace strategy file {}",
                destination.display()
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::write(staging.join(name), content)?;
    }
    for name in FILES {
        let from = staging.join(name);
        let to = out.join(name);
        // Replace the directory entry without opening an existing file or link.
        if force {
            fs::rename(from, &to)
        } else {
            fs::hard_link(from, &to)
        }
        .with_context(|| format!("publish strategy file {}", to.display()))?;
    }
    Ok(())
}

const PAIRS_TOML: &str = r#"lookback_bars = 60
fields = ["close"]
factors = []

[params]
# Uncomment both to override the first two handshake symbols.
# leg_a = "US:AAA"
# leg_b = "US:BBB"
min_observations = 20
entry_z = 2.0
exit_z = 0.5
# Optional Engle–Granger residual unit-root screen. Supply a calibrated cutoff.
# residual_adf_critical = -3.5
"#;

const PAIRS_README: &str = r#"The pairs strategy fits trailing OLS with an intercept on simultaneous closes
(leg A regressed on leg B). It standardizes the current, out-of-fit residual
using the fitted residual mean and population deviation. Use a positive hedge
ratio and at least `min_observations` paired historical closes. Entry takes the
side opposite the spread at `entry_z`. The position closes at or through the
`exit_z` band or when the pair becomes ineligible. Target notionals are
proportional to 1 and the hedge ratio, normalized to unit gross exposure.

For a cointegration screen, set `residual_adf_critical` to an Engle–Granger
critical value appropriate for the model and sample. The template compares it
to a lag-zero Dickey–Fuller statistic from the OLS residuals. The screen is
disabled by default. This template requires only the SDK and Python standard
library.
"#;

const PAIRS_PY: &str = r#"from math import fsum, isfinite, sqrt
from statistics import mean, pstdev

from quant_bench.strategy import Strategy, Targets, run_strategy


def residual_adf(spreads):
    """Lag-zero Dickey–Fuller t statistic on the fitted residuals."""
    levels = spreads[:-1]
    changes = [after - before for before, after in zip(spreads, spreads[1:])]
    xx = fsum(level * level for level in levels)
    if xx == 0:
        return None
    coefficient = fsum(x * y for x, y in zip(levels, changes)) / xx
    errors = fsum((y - coefficient * x) ** 2 for x, y in zip(levels, changes))
    standard_error = sqrt(errors / (len(changes) - 1) / xx)
    return coefficient / standard_error if standard_error > 0 else None


class Pairs(Strategy):
    declared_params = (
        "leg_a", "leg_b", "min_observations", "entry_z", "exit_z", "residual_adf_critical",
    )

    def on_start(self, ctx):
        self.a = ctx.params.get("leg_a")
        self.b = ctx.params.get("leg_b")
        if self.a is None and self.b is None and len(ctx.symbols) >= 2:
            self.a, self.b = ctx.symbols[:2]
        if self.a == self.b or any(leg not in ctx.symbols for leg in (self.a, self.b)):
            raise ValueError("configure two distinct legs from the handshake symbols")
        self.minimum = ctx.params.get("min_observations", 20)
        self.entry = ctx.params.get("entry_z", 2.0)
        self.exit = ctx.params.get("exit_z", 0.5)
        self.adf_critical = ctx.params.get("residual_adf_critical")
        if type(self.minimum) is not int or not 3 <= self.minimum <= ctx.lookback_bars:
            raise ValueError("min_observations must be between 3 and lookback_bars")
        if not 0 <= self.exit < self.entry or not isfinite(self.entry):
            raise ValueError("thresholds must satisfy 0 <= exit_z < entry_z < infinity")
        if self.adf_critical is not None and not isfinite(self.adf_critical):
            raise ValueError("residual_adf_critical must be finite")
        self.side = 0

    def flat(self, reason):
        self.side = 0
        return Targets({self.a: 0.0, self.b: 0.0}, {self.a: reason, self.b: reason})

    def on_bar(self, ctx):
        if not {self.a, self.b} <= ctx.members:
            return self.flat("pair outside universe")
        prices = {}
        latest = ctx.latest()["ts"]
        if not len(latest):
            return self.flat("no observations")
        now = latest[0].as_py()
        for row in ctx.window().select(["symbol", "ts", "close"]).to_pylist():
            price, symbol = row["close"], row["symbol"]
            if symbol in (self.a, self.b) and price is not None and isfinite(price) and price > 0:
                prices.setdefault(row["ts"], {})[symbol] = price
        current = prices.get(now, {})
        history = [(pair[self.b], pair[self.a]) for ts, pair in prices.items()
                   if ts < now and len(pair) == 2]
        if len(current) < 2 or len(history) < self.minimum:
            return self.flat("insufficient paired prices")

        x, y = zip(*history)
        x_mean, y_mean = mean(x), mean(y)
        x_ss = fsum((value - x_mean) ** 2 for value in x)
        if x_ss == 0:
            return self.flat("constant hedge leg")
        beta = fsum((u - x_mean) * (v - y_mean) for u, v in history) / x_ss
        if not isfinite(beta) or beta <= 0:
            return self.flat("invalid hedge ratio")
        intercept = y_mean - beta * x_mean
        spreads = [v - intercept - beta * u for u, v in history]
        deviation = pstdev(spreads)
        if deviation == 0:
            return self.flat("constant spread")
        if self.adf_critical is not None:
            statistic = residual_adf(spreads)
            if statistic is None or statistic > self.adf_critical:
                return self.flat("residual stationarity screen")
        z = (current[self.a] - intercept - beta * current[self.b] - mean(spreads)) / deviation
        if self.side and self.side * z >= -self.exit:
            return self.flat("spread exit")
        if not self.side:
            if abs(z) < self.entry:
                return self.flat("spread below entry threshold")
            self.side = -1 if z > 0 else 1
        a = self.side / (1 + beta)
        b = -beta * a
        reason = f"spread z={z:.3f}, hedge ratio={beta:.3f}"
        return Targets({self.a: a, self.b: b}, {self.a: reason, self.b: reason})


if __name__ == "__main__":
    run_strategy(Pairs)
"#;

const ROLLING_TOML: &str = r#"lookback_bars = 260
fields = ["close"]
factors = ["mom", "volatility"]

[params]
retrain_every = 63
min_train_rows = 100
n = 10
"#;

const ROLLING_README: &str = r#"Install optional dependencies in the worker environment with
`python -m pip install lightgbm numpy`. The first fit runs once the trailing
window supplies `min_train_rows` complete observations. Subsequent fits are
attempted every `retrain_every` bars. The training pairs use `mom` and
`volatility` at one timestamp and the same symbol's close-to-close return at
the next observed timestamp. The label must have matured by the current
decision. The training sample uses all usable rows in the pushed history.
The model ranks current members with complete data and equal-weights the top
`n` predictions, breaking ties by symbol.
"#;

const ROLLING_PY: &str = r#"from math import isfinite

from quant_bench.strategy import Strategy, Targets, run_strategy


FEATURES = ("mom", "volatility")


def features(row):
    values = [row[name] for name in FEATURES]
    return values if all(value is not None and isfinite(value) for value in values) else None


def valid_close(price):
    return price is not None and isfinite(price) and price > 0


class RollingML(Strategy):
    declared_params = ("retrain_every", "min_train_rows", "n")

    def on_start(self, ctx):
        self.every = ctx.params.get("retrain_every", 63)
        self.min_rows = ctx.params.get("min_train_rows", 100)
        self.n = ctx.params.get("n", 10)
        if any(type(n) is not int or n < 1 for n in (self.every, self.min_rows, self.n)):
            raise ValueError("retrain_every, min_train_rows and n must be positive integers")
        self.seed = 0 if ctx.seed is None else ctx.seed % (2**31 - 1)
        self.model = None
        self.trained_at = None

    def training_rows(self, window):
        snapshots = {}
        for row in window.select(["ts", "symbol", "close", *FEATURES]).to_pylist():
            snapshots.setdefault(row["ts"], {})[row["symbol"]] = row
        history = list(snapshots.values())
        x, y = [], []
        for previous, matured in zip(history, history[1:]):
            for symbol, earlier in previous.items():
                if symbol not in matured:
                    continue
                values = features(earlier)
                before, after = earlier["close"], matured[symbol]["close"]
                if values is None or not valid_close(before) or not valid_close(after):
                    continue
                realized = after / before - 1.0
                if isfinite(realized):
                    x.append(values)
                    y.append(realized)
        return x, y

    def on_bar(self, ctx):
        try:
            import lightgbm
            import numpy as np
        except ImportError as error:
            raise ImportError("rolling-ml requires lightgbm and numpy; run: "
                              "python -m pip install lightgbm numpy") from error

        if self.trained_at is None or ctx.bar_index - self.trained_at >= self.every:
            x, y = self.training_rows(ctx.window())
            if len(y) >= self.min_rows:
                model = lightgbm.LGBMRegressor(random_state=self.seed, n_jobs=1, verbosity=-1)
                model.fit(np.asarray(x), np.asarray(y))
                self.model, self.trained_at = model, ctx.bar_index
        if self.model is None:
            return Targets({})

        symbols, x = [], []
        for row in ctx.latest().select(["symbol", "close", *FEATURES]).to_pylist():
            values = features(row)
            if row["symbol"] in ctx.members and values is not None and valid_close(row["close"]):
                symbols.append(row["symbol"])
                x.append(values)
        if not x:
            return Targets({})
        predictions = self.model.predict(np.asarray(x))
        ranked = sorted((-float(score), symbol) for score, symbol in zip(predictions, symbols)
                        if isfinite(score))[:self.n]
        return Targets({symbol: 1.0 / len(ranked) for _, symbol in ranked},
                       {symbol: "rolling return prediction" for _, symbol in ranked})


if __name__ == "__main__":
    run_strategy(RollingML)
"#;

const MVO_TOML: &str = r#"lookback_bars = 63
fields = ["close", "industry"]
factors = ["beta"]

[params]
risk_aversion = 10.0
turnover_penalty = 0.001
gross_limit = 1.0
min_observations = 20
"#;

const MVO_README: &str = r#"Install optional dependencies in the worker environment with
`python -m pip install cvxpy numpy`. Supply `industry` as a categorical field
and `beta` as a numeric factor. Eligible current members have both exposures
and a complete finite price history over the buffered timestamps. Use at least
`min_observations` aligned close-to-close returns.

The long/short optimization maximizes the sample mean return of the portfolio
minus `risk_aversion` times sample variance and `turnover_penalty` times the sum
of absolute differences from current portfolio weights. Asset weights sum to
zero within each industry, total Beta exposure equals zero, and the L1 norm of
the weights is bounded by `gross_limit`. Excluded members have zero target
weight and their liquidation adds a constant to turnover.
"#;

const MVO_PY: &str = r#"from math import isfinite

from quant_bench.strategy import Strategy, Targets, run_strategy


class MVO(Strategy):
    declared_params = ("risk_aversion", "turnover_penalty", "gross_limit", "min_observations")

    def on_start(self, ctx):
        self.risk = ctx.params.get("risk_aversion", 10.0)
        self.turnover = ctx.params.get("turnover_penalty", 0.001)
        self.gross = ctx.params.get("gross_limit", 1.0)
        self.minimum = ctx.params.get("min_observations", 20)
        if not all(isfinite(value) and value >= 0 for value in (self.risk, self.turnover, self.gross)):
            raise ValueError("risk_aversion, turnover_penalty and gross_limit must be finite and nonnegative")
        if type(self.minimum) is not int or not 2 <= self.minimum <= ctx.lookback_bars:
            raise ValueError("min_observations must be between 2 and lookback_bars")

    def on_bar(self, ctx):
        try:
            import cvxpy as cp
            import numpy as np
        except ImportError as error:
            raise ImportError("mvo requires cvxpy and numpy; run: "
                              "python -m pip install cvxpy numpy") from error

        flat = dict.fromkeys(ctx.positions, 0.0)
        latest = {}
        for row in ctx.latest().select(["symbol", "industry", "beta"]).to_pylist():
            if (row["symbol"] in ctx.members and row["industry"]
                    and row["beta"] is not None and isfinite(row["beta"])):
                latest[row["symbol"]] = row
        history = {}
        for row in ctx.window().select(["ts", "symbol", "close"]).to_pylist():
            history.setdefault(row["ts"], {})[row["symbol"]] = row["close"]
        if len(history) <= self.minimum:
            return Targets(flat)

        symbols, samples = [], []
        for symbol in sorted(latest):
            closes = [snapshot.get(symbol) for snapshot in history.values()]
            if any(price is None or not isfinite(price) or price <= 0 for price in closes):
                continue
            returns = [after / before - 1.0 for before, after in zip(closes, closes[1:])]
            if all(isfinite(value) for value in returns):
                symbols.append(symbol)
                samples.append(returns)
        if not symbols:
            return Targets(flat)

        returns = np.asarray(samples)
        covariance = np.atleast_2d(np.cov(returns, ddof=1))
        industry = [latest[symbol]["industry"] for symbol in symbols]
        exposure = np.asarray([[tag == group for tag in industry] for group in sorted(set(industry))],
                              dtype=float)
        beta = np.asarray([latest[symbol]["beta"] for symbol in symbols])
        prior = np.asarray([ctx.positions[symbol].weight if symbol in ctx.positions else 0.0
                            for symbol in symbols])
        w = cp.Variable(len(symbols))
        objective = (returns.mean(axis=1) @ w
                     - self.risk * cp.quad_form(w, cp.psd_wrap(covariance))
                     - self.turnover * cp.norm1(w - prior))
        problem = cp.Problem(cp.Maximize(objective),
                             [exposure @ w == 0, beta @ w == 0, cp.norm1(w) <= self.gross])
        problem.solve()
        if problem.status != cp.OPTIMAL or w.value is None or not np.isfinite(w.value).all():
            raise RuntimeError(f"mvo solver failed to produce an optimal solution: {problem.status}")
        weights = {**flat, **dict(zip(symbols, map(float, w.value)))}
        return Targets(weights, {symbol: "industry and beta neutral MVO" for symbol in symbols})


if __name__ == "__main__":
    run_strategy(MVO)
"#;

const PROTOCOL_README: &str = r#"## Run with the strategy host

Use a Python environment with Quant-Bench's SDK installed. The host runs
`python strategy.py` with the generated directory as the working directory
or with a path to the script in the command. The worker expects the v1 JSON
handshake, incremental Arrow IPC bar streams and an end message on stdin.
Responses use stdout and strategy logs go to stderr. `strategy.toml`
contains the settings reserved for M7.1b workspace strategy registration.
"#;
