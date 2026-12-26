use rayon::prelude::*;

use super::{DslError, Expr, NumericValue, Window, extract_positive_window};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    LegacyExtreme,
    Extreme { maximum: bool, qlib_index: bool },
    Slope { full: bool },
    Rsquare { min_std: f64 },
    Residual,
    Quantile(f64),
}

fn invalid(name: &str, message: &str) -> DslError {
    DslError::InvalidArgs {
        func: name.into(),
        msg: message.into(),
    }
}

pub(super) fn rolling_args(name: &str, args: &[Expr]) -> Result<(Window, Operation), DslError> {
    use Operation::*;
    let required = if name == "ts_quantile" { 3 } else { 2 };
    let max = if name == "ts_resi" { 2 } else { 3 };
    if !(required..=max).contains(&args.len()) {
        return Err(DslError::Arity {
            func: name.into(),
            expected: required,
            got: args.len(),
        });
    }
    let operation = match (name, args) {
        ("ts_argmax" | "ts_argmin", [_, _]) => LegacyExtreme,
        ("ts_argmax" | "ts_argmin", [_, _, Expr::Str(mode)])
            if matches!(mode.as_str(), "first" | "qlib") =>
        {
            Extreme {
                maximum: name == "ts_argmax",
                qlib_index: mode == "qlib",
            }
        }
        ("ts_slope", [_, _]) => Slope { full: false },
        ("ts_slope", [_, _, Expr::Str(mode)]) if mode == "full" => Slope { full: true },
        ("ts_rsquare", [_, _]) => Rsquare { min_std: 0.0 },
        ("ts_rsquare", [_, _, Expr::Number(min_std)]) if min_std.is_finite() && *min_std >= 0.0 => {
            Rsquare { min_std: *min_std }
        }
        ("ts_resi", [_, _]) => Residual,
        ("ts_quantile", [_, _, Expr::Number(q)]) if (0.0..=1.0).contains(q) => Quantile(*q),
        _ => {
            let message = match name {
                "ts_argmax" | "ts_argmin" => {
                    "expected a series, a window, and optionally 'first' or 'qlib'"
                }
                "ts_slope" => "expected a series, a window, and optionally 'full'",
                "ts_rsquare" => {
                    "expected a series, a window, and optionally a nonnegative finite standard deviation threshold"
                }
                "ts_quantile" => "expected a series, a window, and a literal quantile in [0, 1]",
                _ => "expected a series and window",
            };
            return Err(invalid(name, message));
        }
    };
    Ok((extract_positive_window(name, &args[1])?, operation))
}

pub(super) fn scale_args(name: &str, args: &[Expr]) -> Result<f64, DslError> {
    match args {
        [_] => Ok(1.0),
        [_, Expr::Number(amount)] if amount.is_finite() && *amount >= 0.0 => Ok(*amount),
        _ => Err(invalid(
            name,
            "expected a series and optionally a nonnegative finite target",
        )),
    }
}

// Partial-window operators restart at the security boundary without forcing
// a full window. A broadcast may change identity independently of its consumer.
pub(super) struct Starts {
    local: Vec<usize>,
    refs: Vec<usize>,
}

impl Starts {
    pub(super) fn new(panel: &super::MarketPanel, args: &[Expr]) -> Self {
        let local = if panel.segments.items.is_empty() {
            Vec::new()
        } else {
            (0..panel.n_symbols())
                .map(|s| {
                    panel.segment(s).map_or(0, |seg| {
                        let day = seg
                            .start
                            .and_hms_opt(0, 0, 0)
                            .unwrap()
                            .and_utc()
                            .timestamp_millis();
                        let mut t = panel.bar_ends.partition_point(|&end| end <= day);
                        while t < panel.n_dates() && !panel.close[panel.idx(t, s)].is_finite() {
                            t += 1;
                        }
                        t
                    })
                })
                .collect()
        };
        Self {
            local,
            refs: super::reference_cuts(panel, args),
        }
    }

    fn first(&self, date: usize, symbol: usize, window: usize) -> usize {
        let n = self.refs.partition_point(|&cut| cut <= date);
        let start = (date + 1)
            .saturating_sub(window)
            .max(self.local.get(symbol).copied().unwrap_or(0));
        if n == 0 {
            start
        } else {
            start.max(self.refs[n - 1])
        }
    }
}

pub(super) fn rolling(
    operation: Operation,
    input: &NumericValue<'_>,
    dates: usize,
    symbols: usize,
    window: usize,
    starts: &Starts,
) -> Vec<f64> {
    (0..dates * symbols)
        .into_par_iter()
        .map_init(Vec::new, |scratch, index| {
            let date = index / symbols;
            let symbol = index % symbols;
            let start = starts.first(date, symbol, window);
            if start > date {
                return f64::NAN;
            }
            let populated = date + 1 - start;
            let values = (start..=date).map(|t| input.at(t * symbols + symbol));
            let result = match operation {
                Operation::LegacyExtreme => unreachable!(),
                Operation::Extreme {
                    maximum,
                    qlib_index,
                } => offset(values, populated, window, maximum, qlib_index),
                Operation::Quantile(q) => {
                    scratch.clear();
                    scratch.extend(values.filter(|v| v.is_finite()));
                    if scratch.is_empty() {
                        return f64::NAN;
                    }
                    scratch.sort_unstable_by(f64::total_cmp);
                    let position = (scratch.len() - 1) as f64 * q;
                    let lo = scratch[position.floor() as usize];
                    let hi = scratch[position.ceil() as usize];
                    lo * (1.0 - position.fract()) + hi * position.fract()
                }
                _ => regression(operation, values, populated, window, input.at(index)),
            };
            if result.is_finite() { result } else { f64::NAN }
        })
        .collect()
}

fn offset(
    values: impl Iterator<Item = f64>,
    populated: usize,
    window: usize,
    maximum: bool,
    qlib_index: bool,
) -> f64 {
    if !qlib_index && populated < window {
        return f64::NAN;
    }
    let (mut best, mut missing, mut count) = (None, None, 0);
    for (index, value) in values.enumerate() {
        if value.is_finite() {
            count += 1;
            if best.is_none_or(|(_, old)| if maximum { value > old } else { value < old }) {
                best = Some((index, value));
            }
        } else {
            missing.get_or_insert(index);
        }
    }
    match best {
        Some((index, _)) if qlib_index => (missing.unwrap_or(index) + 1) as f64,
        Some((index, _)) if count >= window.div_ceil(2) => (populated - 1 - index) as f64,
        _ => f64::NAN,
    }
}

fn regression(
    operation: Operation,
    values: impl Iterator<Item = f64>,
    populated: usize,
    window: usize,
    latest: f64,
) -> f64 {
    // Online centered sums retain the positions of missing bars and avoid subtracting large raw moments.
    let (mut mean_t, mut mean_y, mut tt, mut ty, mut yy) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let mut n = 0;
    for (t, y) in values.enumerate().filter(|(_, y)| y.is_finite()) {
        n += 1;
        let t = t as f64;
        let dt = t - mean_t;
        let dy = y - mean_y;
        mean_t += dt / n as f64;
        mean_y += dy / n as f64;
        tt += dt * (t - mean_t);
        ty += dt * (y - mean_y);
        yy += dy * (y - mean_y);
    }
    if n < 2 {
        return f64::NAN;
    }
    let slope = ty / tt;
    match operation {
        Operation::Slope { full } if !full || n == window => slope,
        Operation::Rsquare { min_std } if (yy / (n - 1) as f64).sqrt() > min_std => {
            let correlation = ty / tt.sqrt() / yy.sqrt();
            correlation.powi(2).min(1.0)
        }
        Operation::Residual => (latest - mean_y) - slope * ((populated - 1) as f64 - mean_t),
        _ => f64::NAN,
    }
}

pub(super) fn uses_qlib_window(name: &str, args: &[Expr], arity: usize) -> bool {
    matches!(
        name,
        "ts_min" | "ts_max" | "ts_sum" | "ts_mean" | "ts_std" | "ts_rank" | "ts_corr"
    ) && args.len() == arity + 1
        && matches!(&args[arity], Expr::Str(mode) if mode == "qlib")
}

pub(super) fn check_window_arity(name: &str, args: &[Expr], arity: usize) -> Result<(), DslError> {
    if args.len() == arity || uses_qlib_window(name, args, arity) {
        return Ok(());
    }
    Err(DslError::Arity {
        func: name.into(),
        expected: arity,
        got: args.len(),
    })
}

pub(super) fn qlib_rolling(
    name: &str,
    input: &NumericValue<'_>,
    dates: usize,
    symbols: usize,
    window: usize,
    starts: &Starts,
) -> Vec<f64> {
    (0..dates * symbols)
        .into_par_iter()
        .map_init(Vec::new, |samples, index| {
            let date = index / symbols;
            let symbol = index % symbols;
            let start = starts.first(date, symbol, window);
            if start > date {
                return f64::NAN;
            }
            samples.clear();
            samples.extend(
                (start..=date)
                    .map(|t| input.at(t * symbols + symbol))
                    .filter(|v| v.is_finite()),
            );
            if samples.is_empty() {
                return f64::NAN;
            }
            let n = samples.len() as f64;
            match name {
                "ts_min" => samples.iter().copied().fold(f64::INFINITY, f64::min),
                "ts_max" => samples.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                "ts_sum" => samples.iter().sum(),
                "ts_mean" => samples.iter().sum::<f64>() / n,
                "ts_std" => {
                    let mean = samples.iter().sum::<f64>() / n;
                    (samples.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt()
                }
                "ts_rank" => {
                    let target = input.at(index);
                    if !target.is_finite() {
                        return f64::NAN;
                    }
                    let less = samples.iter().filter(|&&v| v < target).count();
                    let equal = samples.iter().filter(|&&v| v == target).count();
                    (less as f64 + (equal as f64 + 1.0) / 2.0) / n
                }
                _ => unreachable!(),
            }
        })
        .collect()
}

pub(super) fn qlib_corr(
    x: &NumericValue<'_>,
    y: &NumericValue<'_>,
    dates: usize,
    symbols: usize,
    window: usize,
    starts: &Starts,
) -> Vec<f64> {
    (0..dates * symbols)
        .into_par_iter()
        .map(|index| {
            let date = index / symbols;
            let symbol = index % symbols;
            let start = starts.first(date, symbol, window);
            if start > date {
                return f64::NAN;
            }
            let mut all_x = Moments::default();
            let mut all_y = Moments::default();
            let mut pair_x = Moments::default();
            let mut pair_y = Moments::default();
            let mut dot = 0.0;
            for t in start..=date {
                let i = t * symbols + symbol;
                let (a, b) = (x.at(i), y.at(i));
                if a.is_finite() {
                    all_x.push(a);
                }
                if b.is_finite() {
                    all_y.push(b);
                }
                if a.is_finite() && b.is_finite() {
                    let dx = a - pair_x.mean;
                    pair_x.push(a);
                    pair_y.push(b);
                    dot += dx * (b - pair_y.mean);
                }
            }
            if pair_x.n < 2
                || all_x.std() <= 2e-5
                || all_y.std() <= 2e-5
                || pair_x.m2 <= 0.0
                || pair_y.m2 <= 0.0
            {
                f64::NAN
            } else {
                (dot / pair_x.m2.sqrt() / pair_y.m2.sqrt()).clamp(-1.0, 1.0)
            }
        })
        .collect()
}

#[derive(Default)]
struct Moments {
    n: usize,
    mean: f64,
    m2: f64,
}

impl Moments {
    fn push(&mut self, value: f64) {
        self.n += 1;
        let delta = value - self.mean;
        self.mean += delta / self.n as f64;
        self.m2 += delta * (value - self.mean);
    }

    fn std(&self) -> f64 {
        (self.m2 / (self.n as f64 - 1.0)).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use crate::{analyze, eval};
    use qb_data::MarketPanel;

    fn panel(values: Vec<f64>, symbols: usize, member: Vec<bool>) -> MarketPanel {
        MarketPanel::from_prices(
            (0..values.len() / symbols)
                .map(|t| format!("day-{t}"))
                .collect(),
            (0..symbols).map(|s| format!("US:S{s}")).collect(),
            values.clone(),
            values.clone(),
            vec![0.0; values.len()],
            member,
        )
    }

    fn assert_matches(actual: &[f64], expected: &[f64]) {
        assert_eq!(actual.len(), expected.len());
        for (i, (&a, &b)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (a.is_nan() && b.is_nan()) || (a - b).abs() <= 1e-12,
                "index {i}: {a} versus {b}",
            );
        }
    }

    #[test]
    fn classic_window_units_ties_missing_and_warmup() {
        let na = f64::NAN;
        let panel = panel(vec![1.0, 4.0, 4.0, na, 4.0, 1.0], 1, vec![true; 6]);
        for (expr, expected) in [
            ("ts_argmax(close, 3)", vec![na, na, 0.0, 1.0, 0.0, 1.0]),
            (
                "ts_argmax(close, 3, 'first')",
                vec![na, na, 1.0, 2.0, 2.0, 1.0],
            ),
            (
                "ts_argmin(close, 3, 'first')",
                vec![na, na, 2.0, 2.0, 2.0, 0.0],
            ),
            (
                "ts_argmax(close, 3, 'qlib')",
                vec![1.0, 2.0, 2.0, 3.0, 2.0, 1.0],
            ),
            (
                "ts_quantile(close, 3, 0.25)",
                vec![1.0, 1.75, 2.5, 4.0, 4.0, 1.75],
            ),
            ("ts_slope(close, 3)", vec![na, 3.0, 1.5, 0.0, 0.0, -3.0]),
            ("ts_slope(close, 3, 'full')", vec![na, na, 1.5, na, na, na]),
            ("ts_rsquare(close, 3)", vec![na, 1.0, 0.75, na, na, 1.0]),
            ("ts_resi(close, 3)", vec![na, 0.0, -0.5, na, 0.0, 0.0]),
            ("ts_corr(close, close, 2)", vec![na; 6]),
            (
                "ts_corr(close, close, 2, 'qlib')",
                vec![na, 1.0, na, na, na, 1.0],
            ),
        ] {
            assert_matches(&eval(&panel, expr).unwrap(), &expected);
        }
    }

    #[test]
    fn scale_uses_only_finite_universe_members() {
        let na = f64::NAN;
        let panel = panel(
            vec![1.0, -3.0, 100.0, 0.0, 0.0, na, 5.0, na, na],
            3,
            vec![true, true, false, true, true, true, true, true, true],
        );
        assert_matches(
            &eval(&panel, "cs_scale(close, 2)").unwrap(),
            &[0.5, -1.5, na, na, na, na, 2.0, na, na],
        );
        assert!(analyze("cs_scale(close)").unwrap().cross_sectional);
        for expr in [
            "ts_slope(close, 0)",
            "ts_rsquare(close, 4, close)",
            "ts_resi(close)",
            "ts_argmax(close, 4, 'latest')",
            "ts_quantile(close, 3, 1.1)",
            "ts_quantile(close, 3, true)",
            "cs_scale(close, -1)",
            "ref('US:S0', cs_scale(close))",
        ] {
            assert!(analyze(expr).is_err(), "{expr}");
        }
    }
}
