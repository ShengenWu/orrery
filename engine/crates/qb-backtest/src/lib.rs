use anyhow::{Result, anyhow};
use chrono::{Datelike, NaiveDate};
use qb_data::MarketPanel;
use qb_schema::{
    BacktestRunSummary, CostSensitivityPoint, Direction, EquityPoint, ExecutionConfig, FillPrice,
    PerformanceMetrics, RebalanceSchedule, RunMetricsBundle, RunOrigin, RunWindow, SelectionRule, SnoopingGuard,
    StrategySpec, TradeRecord, TradeSide, Verdict, WeightingScheme, YearlyReturnRow,
};
use std::collections::{BTreeMap, HashMap};

pub struct BacktestOutput {
    pub summary: BacktestRunSummary,
    pub equity_curve: Vec<EquityPoint>,
    pub trades: Vec<TradeRecord>,
    /// Daily composite signal matrix [T x N] for chart sub-series inspection.
    pub composite_signal: Vec<f64>,
    /// Daily realized portfolio weight matrix [T x N].
    pub realized_weights: Vec<f64>,
}

/// Everything a run binds besides the strategy itself.
#[derive(Debug, Clone)]
pub struct RunContext {
    pub window: RunWindow,
    /// Global id of the benchmark instrument; must be loaded in the panel (falls back to equal-weight members).
    pub benchmark: String,
    /// Resolved execution rules (market preset + strategy overrides).
    pub execution: ExecutionConfig,
    pub cost_sensitivity_bps: Vec<f64>,
}

pub fn run_backtest(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, Vec<f64>>,
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
) -> Result<BacktestOutput> {
    if spec.signals.is_empty() {
        return Err(anyhow!("strategy '{}' must specify at least one signal", spec.id));
    }

    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;

    // The panel may start before the window (warm-up history for rolling factors): trade only inside it.
    let (t_start, t_end) = window_range(panel, &ctx.window)?;

    // 1. Compliance guardrails are checked in run_from_weights (shared with imports).
    let warnings = Vec::new();

    // 2. Universe: candidates on day t are the panel's members on day t (point-in-time).

    // 3. Composite signal matrix [T x N]
    let mut composite = vec![f64::NAN; total];
    let weight_sum: f64 = spec.signals.iter().map(|s| s.weight.abs()).sum::<f64>().max(1e-12);
    for i in 0..total {
        let mut acc = 0.0;
        let mut used = 0.0;
        for sw in &spec.signals {
            let mat = factor_matrices
                .get(&sw.factor_id)
                .ok_or_else(|| anyhow!("missing computed factor '{}'", sw.factor_id))?;
            let v = mat[i];
            if v.is_finite() {
                acc += v * sw.weight;
                used += sw.weight.abs();
            }
        }
        if used > 0.0 {
            composite[i] = acc / weight_sum;
        }
    }

    // 4. Rolling 20-day volatility for InvVol20d weighting
    let mut vol20 = vec![f64::NAN; total];
    for s in 0..n_len {
        for t in 19..t_len {
            let mut sum = 0.0;
            let mut cnt = 0usize;
            for k in (t - 19)..=t {
                let r = panel.ret[k * n_len + s];
                if r.is_finite() {
                    sum += r;
                    cnt += 1;
                }
            }
            if cnt >= 10 {
                let m = sum / cnt as f64;
                let mut var = 0.0;
                for k in (t - 19)..=t {
                    let r = panel.ret[k * n_len + s];
                    if r.is_finite() {
                        let d = r - m;
                        var += d * d;
                    }
                }
                let sd = (var / (cnt as f64 - 1.0)).sqrt();
                if sd > 1e-8 {
                    vol20[t * n_len + s] = sd;
                }
            }
        }
    }

    // 5. Rebalance dates
    let parsed_dates: Vec<Option<NaiveDate>> = panel
        .dates
        .iter()
        .map(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .collect();
    let is_rebalance_day = |t: usize| -> bool {
        match spec.portfolio.rebalance {
            RebalanceSchedule::Daily => true,
            RebalanceSchedule::WeeklyMon => {
                if t == 0 {
                    true
                } else if let (Some(cur), Some(prev)) = (parsed_dates[t], parsed_dates[t - 1]) {
                    cur.iso_week() != prev.iso_week()
                } else {
                    t % 5 == 0
                }
            }
            RebalanceSchedule::MonthlyFirst => {
                if t == 0 {
                    true
                } else if let (Some(cur), Some(prev)) = (parsed_dates[t], parsed_dates[t - 1]) {
                    cur.month() != prev.month() || cur.year() != prev.year()
                } else {
                    t % 21 == 0
                }
            }
        }
    };

    // 6. Compute target weights generated at close of day t
    let mut signal_weights = vec![0.0_f64; total];
    let mut last_target = vec![0.0_f64; n_len];
    let mut trigger_reasons: Vec<Vec<String>> = vec![vec![String::new(); n_len]; t_len];

    for t in 0..t_len {
        if t < t_start || t > t_end {
            // No positions outside the window.
            last_target = vec![0.0_f64; n_len];
            continue;
        }
        if is_rebalance_day(t) || t == t_start {
            let mut candidates: Vec<(usize, f64)> = Vec::new();
            for s in 0..n_len {
                if !panel.is_member(t, s) {
                    continue;
                }
                let v = composite[t * n_len + s];
                if v.is_finite() && panel.close[t * n_len + s].is_finite() {
                    candidates.push((s, v));
                }
            }
            candidates.sort_by(|a, b| b.1.total_cmp(&a.1));

            let mut target = vec![0.0_f64; n_len];
            let m = candidates.len();
            if m > 0 {
                let selected_long: Vec<(usize, f64, usize)> = match &spec.portfolio.selection {
                    SelectionRule::TopN { n } => candidates
                        .iter()
                        .take((*n).min(m))
                        .enumerate()
                        .map(|(r, &(s, v))| (s, v, r + 1))
                        .collect(),
                    SelectionRule::TopPct { pct } => {
                        let k = ((m as f64 * pct.clamp(0.01, 1.0)).ceil() as usize).max(1).min(m);
                        candidates
                            .iter()
                            .take(k)
                            .enumerate()
                            .map(|(r, &(s, v))| (s, v, r + 1))
                            .collect()
                    }
                    SelectionRule::Threshold { min_score } => candidates
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, v))| *v >= *min_score)
                        .map(|(r, &(s, v))| (s, v, r + 1))
                        .collect(),
                };

                assign_weights(
                    &selected_long,
                    1.0,
                    &spec.portfolio.weighting,
                    spec.portfolio.max_position_weight,
                    &vol20,
                    t,
                    n_len,
                    &mut target,
                );

                if matches!(spec.portfolio.direction, Direction::LongShort) && m >= 2 {
                    let k = selected_long.len().min(m / 2).max(1);
                    let selected_short: Vec<(usize, f64, usize)> = candidates
                        .iter()
                        .rev()
                        .take(k)
                        .enumerate()
                        .map(|(r, &(s, v))| (s, v, m - r))
                        .collect();
                    assign_weights(
                        &selected_short,
                        -1.0,
                        &spec.portfolio.weighting,
                        spec.portfolio.max_position_weight,
                        &vol20,
                        t,
                        n_len,
                        &mut target,
                    );
                }

                for (rank_idx, &(s, score)) in candidates.iter().enumerate() {
                    let mut parts = vec![format!("rank={}/{}, score={:.3}", rank_idx + 1, m, score)];
                    for sw in &spec.signals {
                        if let Some(mat) = factor_matrices.get(&sw.factor_id) {
                            let fv = mat[t * n_len + s];
                            if fv.is_finite() {
                                parts.push(format!("{}={:.2}", sw.factor_id, fv));
                            }
                        }
                    }
                    trigger_reasons[t][s] = parts.join(", ");
                }
            }
            last_target = target;
        }
        for s in 0..n_len {
            signal_weights[t * n_len + s] = last_target[s];
        }
    }

    let mut out = run_from_weights(panel, &signal_weights, &trigger_reasons, spec, ctx, run_id, oos_access_count, warnings, None)?;
    out.composite_signal = composite;
    Ok(out)
}

/// Shared second half of every engine-simulated run: target weights decided at each close
/// (T x N, zero outside the window) -> lagged execution, costs, trades, metrics.
/// Factor backtests and imported weight tables both go through here.
#[allow(clippy::too_many_arguments)]
pub fn run_from_weights(
    panel: &MarketPanel,
    signal_weights: &[f64],
    trigger_reasons: &[Vec<String>],
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    mut warnings: Vec<String>,
    origin: Option<RunOrigin>,
) -> Result<BacktestOutput> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;
    let exec = &ctx.execution;
    let lag = exec.signal_lag_bars;
    let total_bps = exec.commission_bps + exec.slippage_bps + exec.spread_bps;
    let (t_start, t_end) = window_range(panel, &ctx.window)?;
    if lag < 1 {
        warnings.push("signal_lag_bars < 1 violates strict T+1 no-lookahead rule".into());
    }
    if total_bps <= 0.0 {
        warnings.push("zero transaction cost (slippage + spread == 0); real trading incurs friction".into());
    }
    // 7. Shift weights by execution lag so signal at t executes at t + lag
    let mut exec_weights = vec![0.0_f64; total];
    let mut exec_reasons: Vec<Vec<String>> = vec![vec![String::new(); n_len]; t_len];
    for t in lag..t_len {
        let src_t = t - lag;
        for s in 0..n_len {
            if src_t >= t_start && src_t <= t_end {
                exec_weights[t * n_len + s] = signal_weights[src_t * n_len + s];
            }
            exec_reasons[t][s] = trigger_reasons[src_t][s].clone();
        }
    }

    // 8. Simulate portfolio & benchmark
    let bench_idx = panel.symbol_to_idx.get(&ctx.benchmark).copied();
    if bench_idx.is_none() {
        warnings.push(format!("benchmark {} has no data in source '{}'; using an equal-weight universe benchmark", ctx.benchmark, panel.source_id));
    }
    let range = (t_start, t_end);
    let sim = simulate_with_cost(
        panel,
        &exec_weights,
        &exec_reasons,
        &exec.fill_price,
        total_bps,
        bench_idx,
        run_id,
        true,
        range,
    );

    // 9. Cost sensitivity grid
    let mut cost_sensitivity = Vec::new();
    for &bps in &ctx.cost_sensitivity_bps {
        let s_run = simulate_with_cost(
            panel,
            &exec_weights,
            &exec_reasons,
            &exec.fill_price,
            bps,
            bench_idx,
            run_id,
            false,
            range,
        );
        let full_m = compute_metrics(&s_run.equity_curve, None, None, &s_run.trades, false);
        let oos_m = compute_metrics(
            &s_run.equity_curve,
            Some(&ctx.window.out_of_sample[0]),
            Some(&ctx.window.out_of_sample[1]),
            &s_run.trades,
            false,
        );
        cost_sensitivity.push(CostSensitivityPoint {
            total_bps: bps,
            full_cagr: full_m.cagr,
            full_sharpe: full_m.sharpe,
            oos_cagr: oos_m.cagr,
            oos_sharpe: oos_m.sharpe,
        });
    }

    // 10. Compute Full / IS / OOS / Benchmark metrics & yearly returns
    let metrics = RunMetricsBundle {
        full: compute_metrics(&sim.equity_curve, None, None, &sim.trades, false),
        in_sample: compute_metrics(
            &sim.equity_curve,
            Some(&ctx.window.in_sample[0]),
            Some(&ctx.window.in_sample[1]),
            &sim.trades,
            false,
        ),
        out_of_sample: compute_metrics(
            &sim.equity_curve,
            Some(&ctx.window.out_of_sample[0]),
            Some(&ctx.window.out_of_sample[1]),
            &sim.trades,
            false,
        ),
        benchmark_full: compute_metrics(&sim.equity_curve, None, None, &[], true),
        benchmark_oos: compute_metrics(
            &sim.equity_curve,
            Some(&ctx.window.out_of_sample[0]),
            Some(&ctx.window.out_of_sample[1]),
            &[],
            true,
        ),
    };

    let yearly_returns = compute_yearly_returns(&sim.equity_curve);

    let summary = BacktestRunSummary {
        run_id: run_id.to_string(),
        strategy_id: spec.id.clone(),
        strategy_name: spec.name.clone(),
        universe_id: panel.universe_id.clone(),
        source_id: panel.source_id.clone(),
        window: ctx.window.clone(),
        benchmark: ctx.benchmark.clone(),
        execution: exec.clone(),
        parent_run_id: spec.parent_run_id.clone(),
        change_note: spec.change_note.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        created_by: spec.created_by.clone(),
        verdict: Verdict::Unreviewed,
        verdict_reason: String::new(),
        snooping_guard: SnoopingGuard {
            oos_window: ctx.window.out_of_sample.clone(),
            oos_access_count,
            is_truly_unseen: oos_access_count <= 1,
            compliance_warnings: warnings,
        },
        metrics,
        cost_sensitivity,
        yearly_returns,
        spec: spec.clone(),
        origin,
    };

    Ok(BacktestOutput {
        summary,
        equity_curve: sim.equity_curve,
        trades: sim.trades,
        composite_signal: Vec::new(),
        realized_weights: exec_weights,
    })
}

fn assign_weights(
    selected: &[(usize, f64, usize)],
    sign: f64,
    scheme: &WeightingScheme,
    max_w: f64,
    vol20: &[f64],
    t: usize,
    n_len: usize,
    target: &mut [f64],
) {
    if selected.is_empty() {
        return;
    }
    let raw: Vec<f64> = selected
        .iter()
        .map(|&(s, score, _)| match scheme {
            WeightingScheme::Equal => 1.0,
            WeightingScheme::InvVol20d => {
                let v = vol20[t * n_len + s];
                if v.is_finite() && v > 1e-8 { 1.0 / v } else { 1.0 }
            }
            WeightingScheme::SignalProportional => score.abs().max(1e-4),
        })
        .collect();
    let sum: f64 = raw.iter().sum::<f64>().max(1e-12);
    for (&(s, _, _), r) in selected.iter().zip(raw.iter()) {
        let w = (r / sum).min(max_w);
        target[s] = sign * w;
    }
}

/// First and last panel index inside the run window.
pub fn window_range(panel: &MarketPanel, window: &RunWindow) -> Result<(usize, usize)> {
    let t_start = panel.dates.iter().position(|d| d.as_str() >= window.start()).ok_or_else(|| {
        anyhow!("no data on or after {} (data ends {})", window.start(), panel.dates.last().cloned().unwrap_or_default())
    })?;
    let t_end = panel.dates.iter().rposition(|d| d.as_str() <= window.end()).unwrap_or(0);
    if t_end <= t_start {
        return Err(anyhow!("window {}..{} contains no trading days", window.start(), window.end()));
    }
    Ok((t_start, t_end))
}

/// Metrics for a result that exists only as an equity series (no positions, so no trades or cost grid).
/// `bench_returns` are the benchmark's daily returns aligned to `dates` (0 where missing).
pub fn run_from_equity(
    dates: &[String],
    equity: &[f64],
    bench_returns: &[f64],
    spec: &StrategySpec,
    ctx: &RunContext,
    universe_id: &str,
    source_id: &str,
    run_id: &str,
    warnings: Vec<String>,
    origin: RunOrigin,
) -> Result<BacktestOutput> {
    if dates.len() != equity.len() || dates.len() != bench_returns.len() || dates.len() < 2 {
        return Err(anyhow!("equity series needs at least 2 aligned points"));
    }
    let base = equity[0];
    let (mut peak, mut b_eq, mut b_peak) = (1.0_f64, 1.0_f64, 1.0_f64);
    let mut curve = Vec::with_capacity(dates.len());
    for i in 0..dates.len() {
        let e = equity[i] / base;
        peak = peak.max(e);
        if i > 0 {
            b_eq *= 1.0 + bench_returns[i];
        }
        b_peak = b_peak.max(b_eq);
        curve.push(EquityPoint {
            date: dates[i].clone(),
            equity: e,
            drawdown: e / peak - 1.0,
            benchmark_equity: b_eq,
            benchmark_drawdown: b_eq / b_peak - 1.0,
            daily_return: if i > 0 { equity[i] / equity[i - 1] - 1.0 } else { 0.0 },
            gross_exposure: 0.0,
        });
    }
    let w = &ctx.window;
    let oos = |bench: bool| compute_metrics(&curve, Some(&w.out_of_sample[0]), Some(&w.out_of_sample[1]), &[], bench);
    let metrics = RunMetricsBundle {
        full: compute_metrics(&curve, None, None, &[], false),
        in_sample: compute_metrics(&curve, Some(&w.in_sample[0]), Some(&w.in_sample[1]), &[], false),
        out_of_sample: oos(false),
        benchmark_full: compute_metrics(&curve, None, None, &[], true),
        benchmark_oos: oos(true),
    };
    let yearly_returns = compute_yearly_returns(&curve);
    let summary = BacktestRunSummary {
        run_id: run_id.to_string(),
        strategy_id: spec.id.clone(),
        strategy_name: spec.name.clone(),
        universe_id: universe_id.to_string(),
        source_id: source_id.to_string(),
        window: w.clone(),
        benchmark: ctx.benchmark.clone(),
        execution: ctx.execution.clone(),
        parent_run_id: spec.parent_run_id.clone(),
        change_note: spec.change_note.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        created_by: spec.created_by.clone(),
        verdict: Verdict::Unreviewed,
        verdict_reason: String::new(),
        snooping_guard: SnoopingGuard {
            oos_window: w.out_of_sample.clone(),
            oos_access_count: 0,
            is_truly_unseen: false,
            compliance_warnings: warnings,
        },
        metrics,
        cost_sensitivity: Vec::new(),
        yearly_returns,
        spec: spec.clone(),
        origin: Some(origin),
    };
    Ok(BacktestOutput { summary, equity_curve: curve, trades: Vec::new(), composite_signal: Vec::new(), realized_weights: Vec::new() })
}

struct SimResult {
    equity_curve: Vec<EquityPoint>,
    trades: Vec<TradeRecord>,
}

#[allow(clippy::too_many_arguments)]
fn simulate_with_cost(
    panel: &MarketPanel,
    exec_weights: &[f64],
    exec_reasons: &[Vec<String>],
    fill_price: &FillPrice,
    total_bps: f64,
    bench_idx: Option<usize>,
    run_id: &str,
    record_trades: bool,
    range: (usize, usize),
) -> SimResult {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let cost_rate = total_bps / 10_000.0;

    let mut equity = 1.0_f64;
    let mut peak = 1.0_f64;
    let mut bench_eq = 1.0_f64;
    let mut bench_peak = 1.0_f64;
    let mut prev_w = vec![0.0_f64; n_len];
    let mut entry_price: Vec<Option<(usize, f64)>> = vec![None; n_len];

    let mut equity_curve = Vec::with_capacity(t_len);
    let mut trades = Vec::new();
    let mut trade_seq = 0usize;

    let _ = t_len;
    for t in range.0..=range.1 {
        let mut turnover = 0.0;
        let mut gross = 0.0;

        for s in 0..n_len {
            let w_new = exec_weights[t * n_len + s];
            let w_old = prev_w[s];
            let dw = w_new - w_old;
            turnover += dw.abs();
            gross += w_new.abs();

            if record_trades && dw.abs() > 1e-4 {
                let px = match fill_price {
                    FillPrice::NextOpen => {
                        let o = panel.open[t * n_len + s];
                        if o.is_finite() { o } else { panel.close[t * n_len + s] }
                    }
                    FillPrice::NextClose => panel.close[t * n_len + s],
                };
                if px.is_finite() && px > 0.0 {
                    trade_seq += 1;
                    let side = if dw > 0.0 { TradeSide::Buy } else { TradeSide::Sell };
                    let (realized_pnl_pct, holding_days) = if w_old.abs() > 1e-4 && w_new.abs() <= 1e-4 {
                        if let Some((ent_t, ent_px)) = entry_price[s].take() {
                            let dir = if w_old > 0.0 { 1.0 } else { -1.0 };
                            (Some(dir * (px / ent_px - 1.0)), Some(t.saturating_sub(ent_t)))
                        } else {
                            (None, None)
                        }
                    } else {
                        if w_old.abs() <= 1e-4 && w_new.abs() > 1e-4 {
                            entry_price[s] = Some((t, px));
                        }
                        (None, None)
                    };
                    trades.push(TradeRecord {
                        id: format!("tr_{:05}", trade_seq),
                        run_id: run_id.to_string(),
                        date: panel.dates[t].clone(),
                        symbol: panel.symbols[s].clone(),
                        side,
                        price: px,
                        weight_before: w_old,
                        weight_after: w_new,
                        weight_delta: dw,
                        realized_pnl_pct,
                        holding_days,
                        reason: exec_reasons[t][s].clone(),
                    });
                }
            }
            prev_w[s] = w_new;
        }

        // Daily portfolio return from holding exec_weights[t] across day t -> t+1
        let mut port_ret = 0.0;
        for s in 0..n_len {
            let w = exec_weights[t * n_len + s];
            if w.abs() > 1e-12 {
                let r = match fill_price {
                    FillPrice::NextOpen => panel.open_to_next_open_ret[t * n_len + s],
                    FillPrice::NextClose => panel.close_to_next_close_ret[t * n_len + s],
                };
                if r.is_finite() {
                    port_ret += w * r;
                }
            }
        }
        let net_ret = port_ret - turnover * cost_rate;
        equity *= 1.0 + net_ret;
        peak = peak.max(equity);
        let dd = equity / peak - 1.0;

        let b_ret = if let Some(bi) = bench_idx {
            let r = match fill_price {
                FillPrice::NextOpen => panel.open_to_next_open_ret[t * n_len + bi],
                FillPrice::NextClose => panel.close_to_next_close_ret[t * n_len + bi],
            };
            if r.is_finite() { r } else { 0.0 }
        } else {
            // Equal-weight universe benchmark fallback
            let mut s_ret = 0.0;
            let mut cnt = 0usize;
            for s in 0..n_len {
                let r = panel.open_to_next_open_ret[t * n_len + s];
                if r.is_finite() && panel.is_member(t, s) {
                    s_ret += r;
                    cnt += 1;
                }
            }
            if cnt > 0 { s_ret / cnt as f64 } else { 0.0 }
        };
        bench_eq *= 1.0 + b_ret;
        bench_peak = bench_peak.max(bench_eq);
        let bench_dd = bench_eq / bench_peak - 1.0;

        equity_curve.push(EquityPoint {
            date: panel.dates[t].clone(),
            equity,
            drawdown: dd,
            benchmark_equity: bench_eq,
            benchmark_drawdown: bench_dd,
            daily_return: net_ret,
            gross_exposure: gross,
        });
    }

    SimResult {
        equity_curve,
        trades,
    }
}

fn compute_metrics(
    curve: &[EquityPoint],
    start: Option<&str>,
    end: Option<&str>,
    trades: &[TradeRecord],
    use_benchmark: bool,
) -> PerformanceMetrics {
    let slice: Vec<&EquityPoint> = curve
        .iter()
        .filter(|p| {
            let ok_s = start.map(|s| p.date.as_str() >= s).unwrap_or(true);
            let ok_e = end.map(|e| p.date.as_str() <= e).unwrap_or(true);
            ok_s && ok_e
        })
        .collect();

    if slice.len() < 2 {
        return PerformanceMetrics {
            total_return: 0.0,
            cagr: 0.0,
            annual_vol: 0.0,
            sharpe: 0.0,
            sortino: 0.0,
            max_dd: 0.0,
            calmar: 0.0,
            turnover_annual: 0.0,
            win_rate: 0.0,
            trade_count: 0,
        };
    }

    let eqs: Vec<f64> = slice
        .iter()
        .map(|p| if use_benchmark { p.benchmark_equity } else { p.equity })
        .collect();
    let rets: Vec<f64> = eqs
        .windows(2)
        .map(|w| if w[0] > 0.0 { w[1] / w[0] - 1.0 } else { 0.0 })
        .collect();

    let total_return = eqs.last().unwrap() / eqs.first().unwrap() - 1.0;
    let years = (rets.len() as f64 / 252.0).max(1.0 / 252.0);
    let cagr = (1.0 + total_return).max(1e-9).powf(1.0 / years) - 1.0;

    let mean_r = rets.iter().sum::<f64>() / rets.len() as f64;
    let var = rets.iter().map(|&r| (r - mean_r).powi(2)).sum::<f64>() / (rets.len() as f64 - 1.0).max(1.0);
    let annual_vol = var.sqrt() * 252.0_f64.sqrt();
    let sharpe = if annual_vol > 1e-12 { (mean_r * 252.0) / annual_vol } else { 0.0 };

    let down_var = rets
        .iter()
        .filter(|&&r| r < 0.0)
        .map(|&r| r * r)
        .sum::<f64>()
        / rets.len() as f64;
    let down_vol = down_var.sqrt() * 252.0_f64.sqrt();
    let sortino = if down_vol > 1e-12 { (mean_r * 252.0) / down_vol } else { 0.0 };

    let mut peak = eqs[0];
    let mut max_dd = 0.0_f64;
    for &e in &eqs {
        peak = peak.max(e);
        max_dd = max_dd.min(e / peak - 1.0);
    }
    let calmar = if max_dd.abs() > 1e-9 { cagr / max_dd.abs() } else { 0.0 };

    let sub_trades: Vec<&TradeRecord> = trades
        .iter()
        .filter(|tr| {
            let ok_s = start.map(|s| tr.date.as_str() >= s).unwrap_or(true);
            let ok_e = end.map(|e| tr.date.as_str() <= e).unwrap_or(true);
            ok_s && ok_e
        })
        .collect();
    let turnover_sum: f64 = sub_trades.iter().map(|t| t.weight_delta.abs()).sum();
    let turnover_annual = turnover_sum / years;
    let closed: Vec<f64> = sub_trades.iter().filter_map(|t| t.realized_pnl_pct).collect();
    let win_rate = if closed.is_empty() {
        0.0
    } else {
        closed.iter().filter(|&&p| p > 0.0).count() as f64 / closed.len() as f64
    };

    PerformanceMetrics {
        total_return,
        cagr,
        annual_vol,
        sharpe,
        sortino,
        max_dd,
        calmar,
        turnover_annual,
        win_rate,
        trade_count: sub_trades.len(),
    }
}

fn compute_yearly_returns(curve: &[EquityPoint]) -> Vec<YearlyReturnRow> {
    let mut by_year: BTreeMap<i32, Vec<&EquityPoint>> = BTreeMap::new();
    for p in curve {
        if let Ok(year) = p.date[0..4].parse::<i32>() {
            by_year.entry(year).or_default().push(p);
        }
    }
    let mut out = Vec::new();
    for (year, pts) in by_year {
        if pts.len() < 2 {
            continue;
        }
        let s_ret = pts.last().unwrap().equity / pts.first().unwrap().equity - 1.0;
        let b_ret = pts.last().unwrap().benchmark_equity / pts.first().unwrap().benchmark_equity - 1.0;
        let mut peak = pts[0].equity;
        let mut mdd = 0.0_f64;
        for p in &pts {
            peak = peak.max(p.equity);
            mdd = mdd.min(p.equity / peak - 1.0);
        }
        out.push(YearlyReturnRow {
            year,
            strategy_return: s_ret,
            benchmark_return: b_ret,
            excess_return: s_ret - b_ret,
            max_dd: mdd,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use qb_schema::{ExecutionConfig, ExecutionOverrides, PortfolioConfig, RunOriginKind, RunWindow, SignalWeight};
    use std::collections::HashMap;

    fn synthetic_panel(spike_after: bool) -> MarketPanel {
        let n_dates = 40;
        let symbols = vec!["US:AAA".to_string(), "US:BBB".to_string()];
        let dates: Vec<String> = (0..n_dates)
            .map(|i| format!("2024-{:02}-{:02}", 1 + i / 28, (i % 28) + 1))
            .collect();
        let n = 2;
        let total = n_dates * n;
        let mut open = vec![100.0; total];
        let mut close = vec![100.0; total];
        for t in 0..n_dates {
            let base_a = 100.0 + t as f64;
            let base_b = 100.0 + (t as f64) * 0.5;
            let extra = if spike_after && t >= 25 { 500.0 } else { 0.0 };
            open[t * n] = base_a + extra;
            close[t * n] = base_a + extra;
            open[t * n + 1] = base_b;
            close[t * n + 1] = base_b;
        }
        let mut ret = vec![f64::NAN; total];
        let mut o2o = vec![f64::NAN; total];
        let mut c2c = vec![f64::NAN; total];
        for s in 0..n {
            for t in 0..n_dates {
                if t > 0 {
                    ret[t * n + s] = close[t * n + s] / close[(t - 1) * n + s] - 1.0;
                }
                if t + 1 < n_dates {
                    o2o[t * n + s] = open[(t + 1) * n + s] / open[t * n + s] - 1.0;
                    c2c[t * n + s] = close[(t + 1) * n + s] / close[t * n + s] - 1.0;
                }
            }
        }
        MarketPanel {
            source_id: "syn".into(),
            source_name: "syn".into(),
            universe_id: "syn".into(),
            market: "US".into(),
            price_adjusted: true,
            has_dividends: false,
            has_vwap: true,
            quality_warnings: 0,
            member: vec![true; total],
            date_to_idx: dates.iter().enumerate().map(|(i, d)| (d.clone(), i)).collect(),
            symbol_to_idx: symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect(),
            dates,
            symbols,
            high: close.clone(),
            low: close.clone(),
            open,
            close: close.clone(),
            volume: vec![1000.0; total],
            vwap: close,
            dividend: vec![0.0; total],
            ret,
            open_to_next_open_ret: o2o,
            close_to_next_close_ret: c2c,
            adv20: vec![100000.0; total],
            extra: Default::default(),
        }
    }

    #[test]
    fn no_lookahead_audit() {
        let p1 = synthetic_panel(false);
        let p2 = synthetic_panel(true);
        let f1 = p1.ret.clone();
        let f2 = p2.ret.clone();
        let mut fm1 = HashMap::new();
        fm1.insert("f".into(), f1);
        let mut fm2 = HashMap::new();
        fm2.insert("f".into(), f2);

        let spec = StrategySpec {
            id: "audit".into(),
            name: "audit".into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![SignalWeight { factor_id: "f".into(), weight: 1.0 }],
            portfolio: PortfolioConfig {
                direction: Direction::LongOnly,
                selection: SelectionRule::TopN { n: 1 },
                weighting: WeightingScheme::Equal,
                rebalance: RebalanceSchedule::Daily,
                max_position_weight: 1.0,
                allow_leverage: false,
            },
            execution_overrides: ExecutionOverrides::default(),
            created_by: "test".into(),
        };
        let ctx = RunContext {
            window: RunWindow {
                in_sample: ["2024-01-01".into(), "2024-01-15".into()],
                out_of_sample: ["2024-01-16".into(), "2024-02-12".into()],
            },
            benchmark: "US:AAA".into(),
            execution: ExecutionConfig::preset("US"),
            cost_sensitivity_bps: vec![5.0],
        };

        let r1 = run_backtest(&p1, &fm1, &spec, &ctx, "r1", 1).unwrap();
        let r2 = run_backtest(&p2, &fm2, &spec, &ctx, "r2", 1).unwrap();

        // Everything strictly before t=24 (since t=24's o2o return uses t=25 open) must be bit-identical
        for t in 0..24 {
            assert!(
                (r1.equity_curve[t].equity - r2.equity_curve[t].equity).abs() < 1e-12,
                "lookahead detected at t={}: {} vs {}",
                t,
                r1.equity_curve[t].equity,
                r2.equity_curve[t].equity
            );
        }
    }

    fn spec_top1(id: &str) -> StrategySpec {
        StrategySpec {
            id: id.into(),
            name: id.into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![SignalWeight { factor_id: "f".into(), weight: 1.0 }],
            portfolio: PortfolioConfig {
                direction: Direction::LongOnly,
                selection: SelectionRule::TopN { n: 1 },
                weighting: WeightingScheme::Equal,
                rebalance: RebalanceSchedule::Daily,
                max_position_weight: 1.0,
                allow_leverage: false,
            },
            execution_overrides: ExecutionOverrides::default(),
            created_by: "test".into(),
        }
    }

    fn ctx_with_costs(bps: Vec<f64>) -> RunContext {
        RunContext {
            window: RunWindow {
                in_sample: ["2024-01-01".into(), "2024-01-15".into()],
                out_of_sample: ["2024-01-16".into(), "2024-02-12".into()],
            },
            benchmark: "US:BBB".into(),
            execution: ExecutionConfig::preset("US"),
            cost_sensitivity_bps: bps,
        }
    }

    /// Picks AAA on even days and BBB on odd days: a full switch every day.
    fn flip_factor(p: &MarketPanel) -> HashMap<String, Vec<f64>> {
        let n = p.n_symbols();
        let mut f = vec![0.0; p.n_dates() * n];
        for t in 0..p.n_dates() {
            f[t * n] = if t % 2 == 0 { 1.0 } else { -1.0 };
            f[t * n + 1] = -f[t * n];
        }
        HashMap::from([("f".to_string(), f)])
    }

    #[test]
    fn cost_grid_falls_as_costs_rise() {
        let p = synthetic_panel(false);
        let grid = vec![0.0, 10.0, 50.0, 200.0];
        let r = run_backtest(&p, &flip_factor(&p), &spec_top1("cost"), &ctx_with_costs(grid.clone()), "c", 1).unwrap();
        let pts = &r.summary.cost_sensitivity;
        assert_eq!(pts.len(), grid.len());
        for w in pts.windows(2) {
            assert!(w[1].full_cagr < w[0].full_cagr, "cagr did not fall from {} to {} bps", w[0].total_bps, w[1].total_bps);
        }
        assert!(r.trades.len() > 10, "flip strategy should trade daily");
    }

    #[test]
    fn equity_import_reproduces_engine_metrics() {
        // Replaying an engine run's own equity curve as an imported series gives the same numbers.
        let p = synthetic_panel(false);
        let ctx = ctx_with_costs(vec![]);
        let spec = spec_top1("parity");
        let r = run_backtest(&p, &flip_factor(&p), &spec, &ctx, "p", 1).unwrap();
        let dates: Vec<String> = r.equity_curve.iter().map(|e| e.date.clone()).collect();
        let equity: Vec<f64> = r.equity_curve.iter().map(|e| e.equity).collect();
        let mut bench = vec![0.0; dates.len()];
        for i in 1..dates.len() {
            bench[i] = r.equity_curve[i].benchmark_equity / r.equity_curve[i - 1].benchmark_equity - 1.0;
        }
        let origin = RunOrigin { kind: RunOriginKind::Equity, path: "/tmp/x.csv".into(), report: None };
        let imp = run_from_equity(&dates, &equity, &bench, &spec, &ctx, "u", "s", "i", vec![], origin).unwrap();
        let (a, b) = (&r.summary.metrics, &imp.summary.metrics);
        for (name, x, y) in [
            ("full cagr", a.full.cagr, b.full.cagr),
            ("full max dd", a.full.max_dd, b.full.max_dd),
            ("full sharpe", a.full.sharpe, b.full.sharpe),
            ("oos cagr", a.out_of_sample.cagr, b.out_of_sample.cagr),
            ("bench oos cagr", a.benchmark_oos.cagr, b.benchmark_oos.cagr),
        ] {
            assert!((x - y).abs() < 1e-9, "{}: engine {} vs import {}", name, x, y);
        }
    }

    #[test]
    fn constant_weight_replay_is_buy_and_hold() {
        // 100% AAA every day, no costs: one entry, never rebalanced, equity tracks AAA's open price.
        let p = synthetic_panel(false);
        let mut ctx = ctx_with_costs(vec![]);
        ctx.execution.commission_bps = 0.0;
        ctx.execution.slippage_bps = 0.0;
        ctx.execution.spread_bps = 0.0;
        let n = p.n_symbols();
        let (t0, t1) = window_range(&p, &ctx.window).unwrap();
        let mut w = vec![0.0; p.n_dates() * n];
        for t in t0..=t1 {
            w[t * n] = 1.0;
        }
        let reasons = vec![vec![String::new(); n]; p.n_dates()];
        let origin = RunOrigin { kind: RunOriginKind::Weights, path: "/tmp/w.csv".into(), report: None };
        let r = run_from_weights(&p, &w, &reasons, &spec_top1("bh"), &ctx, "bh", 0, vec![], Some(origin)).unwrap();
        let buys = r.trades.iter().filter(|t| t.symbol == "US:AAA").count();
        assert_eq!(buys, 1, "constant weight should trade once, got {:?}", r.trades.len());
        // Final equity equals AAA's open-to-open growth over the held days.
        let last = r.equity_curve.last().unwrap().equity;
        let entry = t0 + ctx.execution.signal_lag_bars;
        let exit = p.n_dates() - 1;
        let expected = p.open[exit * n] / p.open[entry * n];
        let expected_close = p.close[exit * n] / p.open[entry * n];
        assert!(
            (last - expected).abs() < 1e-9 || (last - expected_close).abs() < 1e-9,
            "equity {} vs AAA growth {} (open) / {} (close)",
            last,
            expected,
            expected_close
        );
    }
}
