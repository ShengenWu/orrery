pub mod classic;

use anyhow::{Result, anyhow, bail};
use qb_data::{
    MarketPanel,
    panel::{bar_window_bounds, scan_artifact_coverage},
    sources::{FactorCache, FactorPanel},
};
use qb_dsl::EvalContext;
use qb_schema::{DateValuePoint, FactorCorrelation, FactorEvaluation, FactorScope, FactorSource, FactorSpec, QuantileCurve, Timeframe};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn artifact_path(path: &str, workspace_root: &Path) -> PathBuf {
    if Path::new(path).is_absolute() { PathBuf::from(path) } else { workspace_root.join(path) }
}

/// Fill in what the engine derives for a factor: `requires` + `scope` for DSL, `coverage` for artifacts.
/// Rejects expressions that do not parse or read unknown fields.
pub fn enrich_factor(spec: &mut FactorSpec, workspace_root: &Path) -> Result<()> {
    match &spec.source {
        FactorSource::Dsl { expression } => {
            let a = qb_dsl::analyze(expression).map_err(|e| anyhow!("DSL error in '{}': {}", spec.id, e))?;
            spec.requires = a.requires;
            spec.scope = Some(if a.cross_sectional { FactorScope::CrossSectional } else { FactorScope::TimeSeries });
            spec.coverage = None;
        }
        FactorSource::Artifact { path, date_col, symbol_col, .. } => {
            let full = artifact_path(path, workspace_root);
            let cov = scan_artifact_coverage(&full, date_col, symbol_col)?;
            spec.requires = Vec::new();
            spec.scope = Some(FactorScope::CrossSectional);
            spec.coverage = Some(cov);
        }
    }
    Ok(())
}

/// Refuse to run a factor on a panel that lacks a field it needs (never silently produce NaN).
pub fn check_requirements(panel: &MarketPanel, spec: &FactorSpec) -> Result<()> {
    classic::check_panel(panel, spec)?;
    check_fields(panel, &spec.id, &spec.requires)
}

fn check_fields(panel: &MarketPanel, factor_id: &str, requires: &[String]) -> Result<()> {
    let mut available = panel.available_fields();
    available.extend(panel.categorical_fields());
    let missing: Vec<&String> = requires.iter().filter(|f| !available.contains(*f)).collect();
    if !missing.is_empty() {
        bail!(
            "factor '{}' needs field(s) {} that source '{}' does not provide (it has: {})",
            factor_id,
            missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
            panel.source_id,
            available.join(", ")
        );
    }
    Ok(())
}

/// Compute a factor matrix [T x N] from a FactorSpec (either DSL or external CSV artifact).
pub fn compute_factor(
    panel: &MarketPanel,
    spec: &FactorSpec,
    workspace_root: &Path,
) -> Result<Vec<f64>> {
    compute_factor_with_context(panel, spec, workspace_root, &EvalContext::default())
}

pub fn compute_factor_with_context(
    panel: &MarketPanel,
    spec: &FactorSpec,
    workspace_root: &Path,
    ctx: &EvalContext<'_>,
) -> Result<Vec<f64>> {
    classic::check_panel(panel, spec)?;
    match &spec.source {
        FactorSource::Dsl { expression } => {
            let a = qb_dsl::analyze(expression).map_err(|e| anyhow!("DSL error in '{}': {}", spec.id, e))?;
            check_fields(panel, &spec.id, &a.requires)?;
            for coarse_ref in a.coarse_refs {
                if let Some(coarse) = ctx.coarse_panels.get(&coarse_ref.timeframe) {
                    check_fields(coarse, &spec.id, &coarse_ref.requires)?;
                }
            }
            qb_dsl::eval_with_context(panel, expression, ctx).map_err(|e| anyhow!("DSL error in '{}': {}", spec.id, e))
        }
        FactorSource::Artifact {
            path,
            date_col,
            symbol_col,
            value_col,
        } => {
            let full_path = artifact_path(path, workspace_root);
            let (mat, _outside) = panel.load_artifact(&full_path, date_col, symbol_col, value_col)?;
            if !mat.iter().any(|v| v.is_finite()) {
                bail!(
                    "artifact factor '{}' has no values for source '{}' / universe '{}' in this window: it only covers what it was computed on{}",
                    spec.id,
                    panel.source_id,
                    panel.universe_id,
                    spec.coverage.as_ref().map(|c| format!(" ({} symbols, {}..{})", c.symbols, c.date_range[0], c.date_range[1])).unwrap_or_default()
                );
            }
            Ok(mat)
        }
    }
}

/// Share a computed factor matrix across requests for the same immutable panel build.
pub fn compute_factor_cached(
    cache: &FactorCache,
    panel: &FactorPanel,
    spec: &FactorSpec,
    workspace_root: &Path,
) -> Result<Arc<Vec<f64>>> {
    compute_factor_cached_with_coarse(cache, panel, &[], spec, workspace_root)
}

pub fn compute_factor_cached_with_coarse(
    cache: &FactorCache,
    panel: &FactorPanel,
    coarse: &[(Timeframe, &FactorPanel)],
    spec: &FactorSpec,
    workspace_root: &Path,
) -> Result<Arc<Vec<f64>>> {
    compute_factor_cached_with_context(cache, panel, coarse, spec, workspace_root, || Ok(Default::default()))
}

/// Load the intraday results only on a factor-cache miss, using the same immutable panel key.
pub fn compute_factor_cached_with_context(
    cache: &FactorCache,
    panel: &FactorPanel,
    coarse: &[(Timeframe, &FactorPanel)],
    spec: &FactorSpec,
    workspace_root: &Path,
    load_intraday: impl FnOnce() -> Result<std::collections::BTreeMap<qb_dsl::IntradayKey, Vec<f64>>>,
) -> Result<Arc<Vec<f64>>> {
    classic::check_panel(panel, spec)?;
    let artifact = match &spec.source {
        FactorSource::Dsl { .. } => None,
        FactorSource::Artifact { path, .. } => Some(artifact_path(path, workspace_root)),
    };
    cache.get_or_compute_with_coarse(panel, coarse, &spec.source, artifact.as_deref(), || {
        let intraday = load_intraday()?;
        let ctx = EvalContext {
            coarse_panels: coarse.iter().map(|&(tf, p)| (tf, &**p)).collect(),
            intraday_results: intraday.iter().map(|(key, matrix)| (key.clone(), matrix.as_slice())).collect(),
        };
        compute_factor_with_context(panel, spec, workspace_root, &ctx)
    })
}

/// Evaluate a single factor using strictly out-of-sample next-open forward returns (t+1 open -> t+1+h open).
pub fn evaluate_factor(
    panel: &MarketPanel,
    factor_mat: &[f64],
    factor_id: &str,
    forward_days: usize,
    n_quantiles: usize,
    window: [&str; 2],
) -> Result<FactorEvaluation> {
    evaluate_factor_with_rank(panel, factor_mat, factor_id, forward_days, n_quantiles, window, None)
}

fn evaluate_factor_with_rank(
    panel: &MarketPanel,
    factor_mat: &[f64],
    factor_id: &str,
    forward_days: usize,
    n_quantiles: usize,
    window: [&str; 2],
    mut rank_series: Option<&mut Vec<DateValuePoint>>,
) -> Result<FactorEvaluation> {
    let bounds = bar_window_bounds(window[0], window[1])?;
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let h = forward_days.max(1);
    let q_count = n_quantiles.max(2);

    // Ex-post labels cannot use a disputed decision, entry or exit price.
    // Keep this retrospective mask out of the causal signal and execution panel.
    let disputed:Vec<Vec<(usize,usize)>>=(0..n_len).map(|s|{
        let Some(seg)=panel.segment(s) else {return Vec::new()};
        panel.segments.gaps.iter().filter(|g|g["reason"]=="boundary_unknown" &&
            seg.aliases.iter().any(|a|g["symbol"]==a.symbol)).filter_map(|g|{
                let bounds=bar_window_bounds(g["start"].as_str()?,g["end"].as_str()?).ok()?;
                Some((panel.bar_ends.partition_point(|&end|end<=bounds.start),
                    panel.bars.partition_point(|&start|start<bounds.end)))
            }).collect()
    }).collect();
    let mut excluded_segment_labels=0;
    let mut ic_series = Vec::new();
    let mut ics = Vec::new();
    let mut rank_ics = Vec::new();
    let mut quantile_eq = vec![1.0_f64; q_count];
    let mut quantile_points: Vec<Vec<DateValuePoint>> = (0..q_count).map(|_| Vec::new()).collect();
    let mut prev_top_set: Vec<bool> = vec![false; n_len];
    let mut has_prev_top = false;
    let mut turnovers = Vec::new();

    for t in 0..t_len {
        let entry_t = t + 1;
        let exit_t = entry_t + h;
        if exit_t >= t_len {
            break;
        }
        // Only score dates inside the window (the panel may include warm-up history before it).
        if panel.bars[t] < bounds.start || panel.bars[exit_t] >= bounds.end {
            continue;
        }
        let mut pairs: Vec<(usize, f64, f64, f64)> = Vec::new();
        for s in 0..n_len {
            let fval = factor_mat[t * n_len + s];
            if !fval.is_finite() || !panel.is_member(t, s) {
                continue;
            }
            if disputed[s].iter().any(|&(a,b)|t<b && exit_t>=a)
                || panel.segment(s).and_then(|seg|seg.exit.as_ref()).is_some_and(|exit|{
                    if panel.timeframe==Timeframe::H4 && exit.known_ms.is_some(){
                        panel.bars[t]<exit.trigger() && exit.trigger()<=panel.bars[exit_t]
                    }else{
                        panel.bar_ends[t]<exit.trigger() && exit.trigger()<=panel.bar_ends[exit_t]
                    }
                }) {
                excluded_segment_labels+=1;
                continue;
            }
            // Forward h-day total return starting from t+1 open to t+1+h open
            let mut cum = 1.0;
            let mut ok = true;
            for k in entry_t..exit_t {
                let r = panel.open_to_next_open_ret[k * n_len + s];
                if !r.is_finite() {
                    ok = false;
                    break;
                }
                cum *= 1.0 + r;
            }
            let r1 = panel.open_to_next_open_ret[entry_t * n_len + s];
            if ok && r1.is_finite() {
                pairs.push((s, fval, cum - 1.0, r1));
            }
        }
        if pairs.len() < q_count.max(4) {
            continue;
        }

        let xs: Vec<f64> = pairs.iter().map(|p| p.1).collect();
        let ys: Vec<f64> = pairs.iter().map(|p| p.2).collect();
        if let Some(ic) = pearson(&xs, &ys) {
            ics.push(ic);
            ic_series.push(DateValuePoint {
                date: panel.bar_label(t),
                value: ic,
            });
        }
        if let Some(ric) = spearman(&xs, &ys) {
            rank_ics.push(ric);
            if let Some(series) = &mut rank_series {
                series.push(DateValuePoint { date: panel.bar_label(t), value: ric });
            }
        }

        // Quantile portfolios (daily rebalanced 1-day open-to-open return for clean curve)
        pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
        let m = pairs.len();
        let mut cur_top = vec![false; n_len];
        let entry_label = panel.bar_label(entry_t);
        for q in 0..q_count {
            let lo = q * m / q_count;
            let hi = ((q + 1) * m / q_count).max(lo + 1).min(m);
            let slice = &pairs[lo..hi];
            let avg_r = slice.iter().map(|p| p.3).sum::<f64>() / slice.len() as f64;
            quantile_eq[q] *= 1.0 + avg_r;
            quantile_points[q].push(DateValuePoint {
                date: entry_label.clone(),
                value: quantile_eq[q],
            });
            if q == q_count - 1 {
                for p in slice {
                    cur_top[p.0] = true;
                }
            }
        }
        if has_prev_top {
            let mut diff = 0usize;
            let mut top_cnt = 0usize;
            for s in 0..n_len {
                if cur_top[s] {
                    top_cnt += 1;
                }
                if cur_top[s] != prev_top_set[s] {
                    diff += 1;
                }
            }
            if top_cnt > 0 {
                turnovers.push(diff as f64 / (2.0 * top_cnt as f64));
            }
        }
        prev_top_set = cur_top;
        has_prev_top = true;
    }

    if ics.is_empty() && rank_ics.is_empty() {
        bail!(
            "factor '{}' has no values on universe '{}' ({}) in {}..{}: no date had enough members with a value",
            factor_id,
            panel.universe_id,
            panel.source_id,
            window[0],
            window[1]
        );
    }
    let mean_ic = mean(&ics);
    let std_ic = std_dev(&ics, mean_ic);
    let icir = if std_ic > 1e-12 { mean_ic / std_ic } else { 0.0 };
    let mean_rank_ic = mean(&rank_ics);
    let std_rank_ic = std_dev(&rank_ics, mean_rank_ic);
    let rank_icir = if std_rank_ic > 1e-12 { mean_rank_ic / std_rank_ic } else { 0.0 };
    let ic_positive_ratio = if ics.is_empty() {
        0.0
    } else {
        ics.iter().filter(|&&v| v > 0.0).count() as f64 / ics.len() as f64
    };
    let avg_daily_turnover = mean(&turnovers);

    let n_days = quantile_points.first().map(|p| p.len()).unwrap_or(0) as f64;
    let ann = panel.effective_bars_per_year();
    let years = (n_days / ann).max(1.0 / ann);
    let quantile_cagr: Vec<f64> = quantile_eq
        .iter()
        .map(|&eq| if eq > 0.0 { eq.powf(1.0 / years) - 1.0 } else { -1.0 })
        .collect();
    let long_short_cagr = quantile_cagr.last().copied().unwrap_or(0.0)
        - quantile_cagr.first().copied().unwrap_or(0.0);

    let quantile_curves = quantile_points
        .into_iter()
        .enumerate()
        .map(|(q, points)| QuantileCurve {
            quantile: q + 1,
            label: format!("Q{}", q + 1),
            points,
        })
        .collect();

    Ok(FactorEvaluation {
        excluded_segment_labels:(!panel.segments.items.is_empty()).then_some(excluded_segment_labels),
        factor_id: factor_id.to_string(),
        universe_id: panel.universe_id.clone(),
        source_id: panel.source_id.clone(),
        window: [window[0].to_string(), window[1].to_string()],
        forward_days: h,
        mean_ic,
        std_ic,
        icir,
        mean_rank_ic,
        rank_icir,
        ic_positive_ratio,
        avg_daily_turnover,
        quantile_cagr,
        long_short_cagr,
        ic_series,
        quantile_curves,
    })
}

pub struct HorizonEvaluation {
    pub horizon: usize,
    /// The original single-horizon statistics and curve, suitable for the research record.
    pub legacy: Result<FactorEvaluation>,
    pub rank_ic_series: Vec<DateValuePoint>,
    pub staggered: Option<Result<StaggeredCurve>>,
}

pub struct StaggeredCurve {
    pub quantile_curves: Vec<QuantileCurve>,
    pub quantile_annual: Vec<f64>,
    pub long_short_annual: f64,
    pub turnover: f64,
    pub cohorts: usize,
}

/// Score each requested horizon using the same panel and factor matrix.
pub fn evaluate_factor_horizons(
    panel: &MarketPanel,
    factor_mat: &[f64],
    factor_id: &str,
    horizons: &[usize],
    quantiles: usize,
    window: [&str; 2],
) -> Vec<HorizonEvaluation> {
    horizons.iter().map(|&horizon| {
        let mut rank_ic_series = Vec::new();
        let legacy = evaluate_factor_with_rank(
            panel, factor_mat, factor_id, horizon, quantiles, window, Some(&mut rank_ic_series),
        );
        let staggered = (horizon > 1).then(|| {
            staggered_curve(panel, factor_mat, horizon, quantiles.max(2), window)
        });
        HorizonEvaluation { horizon, legacy, rank_ic_series, staggered }
    }).collect()
}

/// Bartlett-kernel HAC t statistic and effective lag for the supplied ordered observations.
pub fn newey_west(series: &[DateValuePoint], horizon: usize) -> (Option<f64>, usize) {
    let n = series.len();
    let lag = horizon.saturating_sub(1).min(n.saturating_sub(1));
    if n < 2 {
        return (None, lag);
    }
    let mean = series.iter().map(|p| p.value).sum::<f64>() / n as f64;
    let residuals: Vec<_> = series.iter().map(|p| p.value - mean).collect();
    let covariance = |k| {
        residuals[k..].iter().zip(&residuals).map(|(a, b)| a * b).sum::<f64>() / n as f64
    };
    let mut variance = covariance(0);
    for k in 1..=lag {
        variance += 2.0 * (1.0 - k as f64 / (lag + 1) as f64) * covariance(k);
    }
    ((variance.is_finite() && variance > 1e-18).then(|| mean / (variance / n as f64).sqrt()), lag)
}

fn staggered_curve(
    panel: &MarketPanel,
    factor_mat: &[f64],
    horizon: usize,
    quantiles: usize,
    window: [&str; 2],
) -> Result<StaggeredCurve> {
    let bounds = bar_window_bounds(window[0], window[1])?;
    let n = panel.n_symbols();
    let bars = (1..panel.n_dates().saturating_sub(1))
        .filter(|&entry| panel.bars[entry - 1] >= bounds.start && panel.bars[entry + 1] < bounds.end);
    let entries = bars.map(|entry| {
        let t = entry - 1;
        let mut members: Vec<_> = (0..n)
            .filter(|&s| factor_mat[t * n + s].is_finite() && panel.is_member(t, s)
                && panel.open_to_next_open_ret[entry * n + s].is_finite())
            .collect();
        let cohort = if members.len() >= quantiles.max(4) {
            members.sort_by(|&a, &b| factor_mat[t * n + a].total_cmp(&factor_mat[t * n + b]));
            (0..quantiles).map(|q| {
                members[q * members.len() / quantiles..(q + 1) * members.len() / quantiles].to_vec()
            }).collect()
        } else {
            Vec::new()
        };
        (entry, cohort)
    });
    staggered_portfolios(panel, horizon, quantiles, entries)
}

/// Each entry supplies the symbols in each quantile, or an empty cohort for that bar.
fn staggered_portfolios(
    panel: &MarketPanel,
    horizon: usize,
    quantiles: usize,
    entries: impl IntoIterator<Item = (usize, Vec<Vec<usize>>)>,
) -> Result<StaggeredCurve> {
    let n = panel.n_symbols();
    let mut active = VecDeque::new();
    let mut cohorts = 0;
    let mut equity = vec![1.0; quantiles];
    let mut curves: Vec<_> = (1..=quantiles).map(|quantile| QuantileCurve {
        quantile, label: format!("Q{quantile}"), points: Vec::new(),
    }).collect();
    let mut previous_weights = vec![0.0; n];
    let mut weights = vec![0.0; n];
    let mut has_portfolio = false;
    let mut turnovers = Vec::new();
    for (bar, cohort) in entries {
        while active.front().is_some_and(|(entry, _)| bar - entry >= horizon) {
            active.pop_front();
        }
        if !cohort.is_empty() {
            active.push_back((bar, cohort));
            cohorts += 1;
        }
        weights.fill(0.0);
        for (_, cohort) in &active {
            let top = &cohort[quantiles - 1];
            let weight = 1.0 / active.len() as f64 / top.len() as f64;
            for &s in top {
                weights[s] += weight;
            }
        }
        // An empty bar liquidates the book; bars before the first cohort charge nothing.
        if has_portfolio {
            let change: f64 = weights.iter().zip(&previous_weights).map(|(w, prev)| (w - prev).abs()).sum();
            turnovers.push(0.5 * change);
        }
        std::mem::swap(&mut weights, &mut previous_weights);
        has_portfolio |= !active.is_empty();
        // A bar with nothing held emits no point.
        if active.is_empty() {
            continue;
        }
        let returns = &panel.open_to_next_open_ret[bar * n..(bar + 1) * n];
        let label = panel.bar_label(bar);
        for q in 0..quantiles {
            let (mut sum, mut count) = (0.0, 0);
            for (_, cohort) in &active {
                let (mut cohort_sum, mut members) = (0.0, 0);
                for &s in &cohort[q] {
                    if returns[s].is_finite() {
                        cohort_sum += returns[s];
                        members += 1;
                    }
                }
                if members > 0 {
                    sum += cohort_sum / members as f64;
                    count += 1;
                }
            }
            if count > 0 {
                equity[q] *= 1.0 + sum / count as f64;
                curves[q].points.push(DateValuePoint { date: label.clone(), value: equity[q] });
            }
        }
    }
    if curves.iter().all(|curve| curve.points.is_empty()) {
        bail!("no valid bars for staggered quantile portfolios");
    }
    let annual_bars = panel.effective_bars_per_year();
    let quantile_annual: Vec<_> = equity.iter().zip(&curves).map(|(&eq, curve)| {
        let years = (curve.points.len() as f64 / annual_bars).max(1.0 / annual_bars);
        if eq > 0.0 { eq.powf(1.0 / years) - 1.0 } else { -1.0 }
    }).collect();
    let long_short_annual = quantile_annual[quantiles - 1] - quantile_annual[0];
    Ok(StaggeredCurve {
        quantile_curves: curves, quantile_annual, long_short_annual, turnover: mean(&turnovers), cohorts,
    })
}

/// Pairwise factor correlation: value rank correlation and Rank IC series correlation.
/// Samples every `forward_days` dates; each factor is ranked once per date among members.
pub fn factor_correlation(
    panel: &MarketPanel,
    mats: &[(String, impl AsRef<[f64]>)],
    forward_days: usize,
    window: [&str; 2],
    universe_id: &str,
) -> Result<FactorCorrelation> {
    let k = mats.len();
    if k < 2 {
        bail!("need at least two factors");
    }
    let bounds = bar_window_bounds(window[0], window[1])?;
    let t_len = panel.n_dates();
    let n = panel.n_symbols();
    let h = forward_days.max(1);
    let mut value_sum = vec![vec![0.0_f64; k]; k];
    let mut value_cnt = vec![vec![0usize; k]; k];
    let mut ic_series: Vec<Vec<f64>> = vec![Vec::new(); k];
    let mut sampled = 0usize;

    let mut t = 0usize;
    while t + 1 + h < t_len {
        if panel.bars[t] < bounds.start || panel.bars[t + 1 + h] >= bounds.end {
            t += 1;
            continue;
        }
        // Forward return t+1 open -> t+1+h open.
        let fwd: Vec<f64> = (0..n)
            .map(|s| {
                if !panel.is_member(t, s) {
                    return f64::NAN;
                }
                let mut cum = 1.0;
                for kk in (t + 1)..(t + 1 + h) {
                    let r = panel.open_to_next_open_ret[kk * n + s];
                    if !r.is_finite() {
                        return f64::NAN;
                    }
                    cum *= 1.0 + r;
                }
                cum - 1.0
            })
            .collect();
        // Rank each factor once (members with a value); NaN elsewhere.
        let ranks: Vec<Vec<f64>> = mats
            .iter()
            .map(|(_, m)| {
                let m = m.as_ref();
                let idx: Vec<usize> = (0..n).filter(|&s| panel.is_member(t, s) && m[t * n + s].is_finite()).collect();
                let vals: Vec<f64> = idx.iter().map(|&s| m[t * n + s]).collect();
                let r = rank_vec(&vals);
                let mut out = vec![f64::NAN; n];
                for (i, &s) in idx.iter().enumerate() {
                    out[s] = r[i];
                }
                out
            })
            .collect();
        let mut any = false;
        for i in 0..k {
            for j in (i + 1)..k {
                let (xs, ys): (Vec<f64>, Vec<f64>) =
                    (0..n).filter(|&s| ranks[i][s].is_finite() && ranks[j][s].is_finite()).map(|s| (ranks[i][s], ranks[j][s])).unzip();
                if xs.len() >= 5 {
                    if let Some(c) = pearson(&xs, &ys) {
                        value_sum[i][j] += c;
                        value_cnt[i][j] += 1;
                        any = true;
                    }
                }
            }
        }
        for i in 0..k {
            let (xs, ys): (Vec<f64>, Vec<f64>) =
                (0..n).filter(|&s| ranks[i][s].is_finite() && fwd[s].is_finite()).map(|s| (ranks[i][s], fwd[s])).unzip();
            let ic = if xs.len() >= 5 { spearman(&xs, &ys).unwrap_or(f64::NAN) } else { f64::NAN };
            ic_series[i].push(ic);
        }
        if any {
            sampled += 1;
        }
        t += h;
    }
    if sampled == 0 {
        bail!("no dates in the window where the factors overlap");
    }

    let mut value_corr = vec![vec![1.0_f64; k]; k];
    let mut ic_corr = vec![vec![1.0_f64; k]; k];
    for i in 0..k {
        for j in (i + 1)..k {
            let v = if value_cnt[i][j] > 0 { value_sum[i][j] / value_cnt[i][j] as f64 } else { f64::NAN };
            value_corr[i][j] = v;
            value_corr[j][i] = v;
            let (xs, ys): (Vec<f64>, Vec<f64>) = ic_series[i]
                .iter()
                .zip(&ic_series[j])
                .filter(|(a, b)| a.is_finite() && b.is_finite())
                .map(|(a, b)| (*a, *b))
                .unzip();
            let c = pearson(&xs, &ys).unwrap_or(f64::NAN);
            ic_corr[i][j] = c;
            ic_corr[j][i] = c;
        }
    }
    let mean_rank_ic = ic_series
        .iter()
        .map(|v| {
            let f: Vec<f64> = v.iter().copied().filter(|x| x.is_finite()).collect();
            mean(&f)
        })
        .collect();

    Ok(FactorCorrelation {
        factor_ids: mats.iter().map(|(id, _)| id.clone()).collect(),
        universe_id: universe_id.to_string(),
        source_id: panel.source_id.clone(),
        window: [window[0].to_string(), window[1].to_string()],
        forward_days: h,
        sample_dates: sampled,
        value_corr,
        ic_corr,
        mean_rank_ic,
    })
}

fn mean(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        0.0
    } else {
        xs.iter().sum::<f64>() / xs.len() as f64
    }
}

fn std_dev(xs: &[f64], m: f64) -> f64 {
    if xs.len() < 2 {
        return 0.0;
    }
    let var = xs.iter().map(|&v| (v - m) * (v - m)).sum::<f64>() / (xs.len() as f64 - 1.0);
    var.sqrt()
}

fn pearson(xs: &[f64], ys: &[f64]) -> Option<f64> {
    if xs.len() < 3 || xs.len() != ys.len() {
        return None;
    }
    let mx = mean(xs);
    let my = mean(ys);
    let (mut cov, mut vx, mut vy) = (0.0, 0.0, 0.0);
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mx;
        let dy = y - my;
        cov += dx * dy;
        vx += dx * dx;
        vy += dy * dy;
    }
    let denom = (vx * vy).sqrt();
    if denom > 1e-12 {
        Some(cov / denom)
    } else {
        None
    }
}

fn rank_vec(xs: &[f64]) -> Vec<f64> {
    let mut indexed: Vec<(usize, f64)> = xs.iter().copied().enumerate().collect();
    indexed.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut ranks = vec![0.0; xs.len()];
    let mut i = 0;
    while i < indexed.len() {
        let mut j = i;
        while j + 1 < indexed.len() && (indexed[j + 1].1 - indexed[i].1).abs() < 1e-12 {
            j += 1;
        }
        let avg_r = (i + j) as f64 / 2.0 + 1.0;
        for k in i..=j {
            ranks[indexed[k].0] = avg_r;
        }
        i = j + 1;
    }
    ranks
}

fn spearman(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let rx = rank_vec(xs);
    let ry = rank_vec(ys);
    pearson(&rx, &ry)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 12 symbols x 80 days of deterministic, cross-sectionally varied prices.
    fn panel(member: impl Fn(usize, usize) -> bool) -> MarketPanel {
        let (t_len, n) = (80usize, 12usize);
        let dates: Vec<String> = (0..t_len).map(|t| format!("2024-{:02}-{:02}", 1 + t / 28, 1 + t % 28)).collect();
        let symbols: Vec<String> = (0..n).map(|s| format!("US:S{:02}", s)).collect();
        let mut open = vec![0.0; t_len * n];
        for s in 0..n {
            let mut p = 100.0;
            for t in 0..t_len {
                // Pseudo-random daily move per (t, s), different ordering every day.
                let x = ((t * 7919 + s * 104729) % 997) as f64 / 997.0 - 0.5;
                p *= 1.0 + 0.04 * x;
                open[t * n + s] = p;
            }
        }
        let member = (0..t_len * n).map(|i| member(i / n, i % n)).collect();
        MarketPanel::from_prices(dates, symbols, open.clone(), open, vec![0.0; t_len * n], member)
    }

    #[test]
    fn newey_west_truncates_the_bartlett_lag() {
        let points: Vec<_> = [1.0, 2.0, 3.0].into_iter().enumerate().map(|(i, value)| {
            DateValuePoint { date: format!("2024-01-{:02}", 2 * i + 1), value }
        }).collect();
        // Mean 2, residuals [-1, 0, 1], gamma [2/3, 0, -1/3], S = 4/9.
        let (stat, lag) = newey_west(&points, 10);
        assert_eq!(lag, 2);
        assert!((stat.unwrap() - 3.0 * 3.0_f64.sqrt()).abs() < 1e-12);
        let (stat, lag) = newey_west(&points, 1);
        assert_eq!(lag, 0);
        assert!((stat.unwrap() - 3.0 * 2.0_f64.sqrt()).abs() < 1e-12);
        assert_eq!(newey_west(&points[..1], 10), (None, 0));
        assert_eq!(newey_west(&[], 10), (None, 0));
        let constant = vec![points[0].clone(); 3];
        assert_eq!(newey_west(&constant, 10), (None, 2));
    }

    #[test]
    fn newey_west_weights_every_autocovariance_by_hand() {
        let points: Vec<_> = [1.0, 2.0, 4.0, 3.0].into_iter().enumerate().map(|(i, value)| {
            DateValuePoint { date: format!("2024-01-{:02}", 2 * i + 1), value }
        }).collect();
        // Mean 2.5, residuals [-1.5, -0.5, 1.5, 0.5], gamma [5/4, 3/16, -5/8, -3/16].
        let cases: [(usize, usize, f64); 4] = [
            (1, 0, 5.0 / 4.0),
            (2, 1, 5.0 / 4.0 + 3.0 / 16.0),
            (4, 3, 13.0 / 16.0),
            // h - 1 >= n stops the lag at n - 1 instead of reaching for gamma_4.
            (10, 3, 13.0 / 16.0),
        ];
        for (horizon, lag, variance) in cases {
            let (stat, actual) = newey_west(&points, horizon);
            assert_eq!(actual, lag, "h = {horizon}");
            let expected = 2.5 / (variance / 4.0).sqrt();
            assert!((stat.unwrap() - expected).abs() < 1e-12, "h = {horizon}");
        }
    }

    #[test]
    fn staggered_cohort_curve_and_turnover_match_hand_calculation() {
        let mut panel = MarketPanel::from_prices(
            (1..=8).map(|d| format!("2024-01-{d:02}")).collect(),
            ["A", "B", "C"].map(str::to_owned).to_vec(),
            vec![100.0; 24], vec![100.0; 24], vec![0.0; 24], vec![true; 24],
        );
        panel.open_to_next_open_ret = [
            [0.0; 3],
            [0.10, 0.20, 0.30],
            [0.10, 0.20, 0.30],
            [0.10, 0.20, f64::NAN],
            [0.10, 0.20, 0.30],
            [0.10, 0.20, 0.30],
            [0.10, 0.20, 0.30],
            [f64::NAN; 3],
        ].concat();
        let entries = [
            (1, vec![vec![0], vec![1, 2]]),
            (2, vec![vec![1, 2], vec![0]]),
            (3, vec![]),
            (4, vec![vec![0, 1], vec![2]]),
            (5, vec![vec![0], vec![1, 2]]),
            (6, vec![]),
        ];
        let curve = staggered_portfolios(&panel, 2, 2, entries).unwrap();
        assert_eq!(curve.cohorts, 4);
        for (points, returns) in curve.quantile_curves.iter().zip([
            [0.10, 0.175, 0.20, 0.15, 0.125, 0.10],
            [0.25, 0.175, 0.10, 0.30, 0.275, 0.25],
        ]) {
            assert_eq!(points.points.len(), 6);
            let mut expected = 1.0;
            for (i, (point, daily)) in points.points.iter().zip(returns).enumerate() {
                expected *= 1.0 + daily;
                assert_eq!(point.date, panel.bar_label(i + 1));
                assert!((point.value - expected).abs() < 1e-12);
            }
        }
        // Top weights: (0,.5,.5), (.5,.25,.25), (1,0,0), (0,0,1), (0,.25,.75), (0,.5,.5).
        assert!((curve.turnover - 0.5).abs() < 1e-12);
    }

    #[test]
    fn staggered_turnover_charges_the_empty_bars_inside_the_book_only() {
        let panel = MarketPanel::from_prices(
            (1..=7).map(|d| format!("2024-01-{d:02}")).collect(),
            ["A", "B"].map(str::to_owned).to_vec(),
            vec![100.0; 14], vec![100.0; 14], vec![0.0; 14], vec![true; 14],
        );
        let book = || vec![vec![0], vec![1]];
        let entries = [
            (1, Vec::new()),
            (2, book()),
            (3, Vec::new()),
            (4, book()),
            (5, book()),
        ];
        let curve = staggered_portfolios(&panel, 1, 2, entries).unwrap();
        assert_eq!(curve.cohorts, 3);
        assert!(curve.quantile_curves.iter().all(|curve| curve.points.len() == 3));
        // The same book leaves at bar 3 and returns at bar 4: 0.5 out, 0.5 back, then
        // unchanged. Bar 1 precedes the first cohort and charges nothing.
        assert!((curve.turnover - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn staggered_uses_entry_eligibility_without_requiring_later_returns() {
        let mut panel = panel(|t, s| t == 0 && s < 4);
        let matrix = panel.open.clone();
        let second_holding_bar = 2 * panel.n_symbols();
        panel.open_to_next_open_ret[second_holding_bar..second_holding_bar + 4].fill(f64::NAN);
        let window = whole(&panel);
        let results = evaluate_factor_horizons(&panel, &matrix, "test", &[2], 2, [&window[0], &window[1]]);
        let result = &results[0];
        assert!(result.legacy.is_err());
        let curve = result.staggered.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(curve.cohorts, 1);
        assert!(curve.quantile_curves.iter().all(|curve| curve.points.len() == 1));
    }

    /// Factor at t = the very forward return the evaluation scores against (t+1 open -> t+2 open).
    fn oracle(p: &MarketPanel) -> Vec<f64> {
        let (t_len, n) = (p.n_dates(), p.n_symbols());
        let mut f = vec![f64::NAN; t_len * n];
        for t in 0..t_len.saturating_sub(1) {
            for s in 0..n {
                f[t * n + s] = p.open_to_next_open_ret[(t + 1) * n + s];
            }
        }
        f
    }

    fn whole(p: &MarketPanel) -> [String; 2] {
        [p.bar_label(0), p.bar_label(p.n_dates() - 1)]
    }

    #[test]
    fn cached_factor_tracks_dsl_source_and_artifact_versions() {
        use std::fs;
        use std::time::{Duration, UNIX_EPOCH};

        let cache = FactorCache::new(1024 * 1024);
        let p = cache.snapshot(Arc::new(panel(|_, _| true)));
        let dir = std::env::temp_dir().join(format!("qb-cached-artifact-{}", std::process::id()));
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        let file = dir.join("value.csv");
        let write_row = |path: &Path, value, seconds| {
            fs::write(path, format!("date,symbol,value\n{},{},{}\n", p.bar_label(0), p.symbols[0], value)).unwrap();
            fs::OpenOptions::new().write(true).open(path).unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
        };
        write_row(&file, 10, 10_000);
        write_row(&other.join("value.csv"), 30, 10_000);
        let mut spec = test_factor(FactorSource::Artifact {
            path: "value.csv".into(),
            date_col: "date".into(),
            symbol_col: "symbol".into(),
            value_col: "value".into(),
        });
        let first = compute_factor_cached(&cache, &p, &spec, &dir).unwrap();
        assert_eq!(first[0], 10.0);
        let hit = compute_factor_cached(&cache, &p, &spec, &dir).unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        assert_eq!(compute_factor_cached(&cache, &p, &spec, &other).unwrap()[0], 30.0);
        write_row(&file, 20, 20_000); // Same path and length, new mtime.
        assert_eq!(compute_factor_cached(&cache, &p, &spec, &dir).unwrap()[0], 20.0);
        write_row(&file, 100, 20_000); // Same path and mtime, new length.
        assert_eq!(compute_factor_cached(&cache, &p, &spec, &dir).unwrap()[0], 100.0);

        spec.source = FactorSource::Dsl { expression: "close".into() };
        let first = compute_factor_cached(&cache, &p, &spec, &dir).unwrap();
        spec.source = FactorSource::Dsl { expression: "2 * close".into() };
        let changed = compute_factor_cached(&cache, &p, &spec, &dir).unwrap();
        assert_eq!(changed[0], 2.0 * first[0]);
        fs::remove_dir_all(dir).unwrap();
    }

    fn test_factor(source: FactorSource) -> FactorSpec {
        FactorSpec {
            id: "test".into(),
            name: "test".into(),
            version: "1.0.0".into(),
            category: "test".into(),
            source,
            tags: vec![],
            description: String::new(),
            created_by: "test".into(),
            requires: vec![],
            scope: None,
            coverage: None,
            parent_factor_id: None,
        }
    }

    #[test]
    fn tf_requires_custom_fields_only_on_the_target_panel() {
        let daily = panel(|_, _| true);
        let mut weekly = daily.clone();
        weekly.timeframe = Timeframe::W1;
        let mut spec = test_factor(FactorSource::Dsl {
            expression: "tf('1w', weekly_value)".into(),
        });
        let root = Path::new(".");
        enrich_factor(&mut spec, root).unwrap();
        assert!(spec.requires.is_empty());
        let ctx = EvalContext { coarse_panels: [(Timeframe::W1, &weekly)].into(), ..Default::default() };
        let err = compute_factor_with_context(&daily, &spec, root, &ctx).unwrap_err();
        assert!(err.to_string().contains("needs field(s) weekly_value"));

        weekly.extra.insert("weekly_value".into(), vec![17.0; weekly.close.len()]);
        let ctx = EvalContext { coarse_panels: [(Timeframe::W1, &weekly)].into(), ..Default::default() };
        let values = compute_factor_with_context(&daily, &spec, root, &ctx).unwrap();
        assert_eq!(values, vec![17.0; daily.close.len()]);
    }

    #[test]
    fn categorical_requirements_pass_factor_computation() {
        let mut p = panel(|_, _| true);
        p.categorical.insert(
            "sector".into(),
            qb_data::CategoricalColumn {
                dict: vec!["Energy".into(), "Utilities".into()],
                codes: (0..p.close.len()).map(|i| (i % 2) as u32).collect(),
            },
        );
        let mut spec = test_factor(FactorSource::Dsl {
            expression: "group_demean(ret, sector)".into(),
        });
        let root = Path::new(".");
        enrich_factor(&mut spec, root).unwrap();
        assert_eq!(spec.requires, ["close", "sector"]);
        assert_eq!(spec.scope, Some(FactorScope::CrossSectional));
        check_requirements(&p, &spec).unwrap();
        let values = compute_factor(&p, &spec, root).unwrap();
        let n = p.n_symbols();
        assert!(values[..n].iter().all(|v| v.is_nan()));
        assert!(values[n..].iter().all(|v| v.is_finite()));
        for row in values[n..].chunks_exact(n) {
            for parity in 0..2 {
                assert!(row.iter().skip(parity).step_by(2).sum::<f64>().abs() < 1e-12);
            }
        }

        p.categorical.remove("sector");
        assert!(check_requirements(&p, &spec).unwrap_err().to_string().contains("sector"));
        assert!(compute_factor(&p, &spec, root).unwrap_err().to_string().contains("sector"));
    }

    #[test]
    fn labels_crossing_segment_exit_are_counted_and_removed() {
        let mut p=panel(|_,_|true);
        let days=(0..p.n_dates()).map(|t|p.bar_date(t)).collect();
        let prices=(0..10).map(|t|p.bar_date(t)).collect();
        p.segments=qb_data::segments::Index::scan("demo","US:S00",&days,&prices,&[],0).unwrap();
        let window=whole(&p);
        let ev=evaluate_factor(&p,&oracle(&p),"oracle",1,4,[&window[0],&window[1]]).unwrap();
        assert_eq!(ev.excluded_segment_labels,Some(2));
        assert!((ev.mean_rank_ic-1.).abs()<1e-9);
    }

    #[test]
    fn disputed_label_ranges_are_excluded_from_research() {
        let mut p=panel(|_,_|true);
        let days=(0..p.n_dates()).map(|t|p.bar_date(t)).collect();
        p.segments=qb_data::segments::Index::scan("demo","US:S00",&days,&days,&[],63).unwrap();
        p.segments.gaps.push(Default::default());
        p.segments.gaps[0]["reason"]="boundary_unknown".into();
        p.segments.gaps[0]["symbol"]="US:S00".into();
        p.segments.gaps[0]["start"]=p.bar_date(4).to_string().into();
        p.segments.gaps[0]["end"]=p.bar_date(7).to_string().into();
        p.segments.gaps[0]["left_id"]=p.segments.items["US:S00"].segment_id.clone().into();
        let window=whole(&p);
        let ev=evaluate_factor(&p,&oracle(&p),"oracle",1,4,[&window[0],&window[1]]).unwrap();
        assert_eq!(ev.excluded_segment_labels,Some(6));
    }

    #[test]
    fn oracle_factor_scores_perfect_rank_ic() {
        let p = panel(|_, _| true);
        let w = whole(&p);
        let ev = evaluate_factor(&p, &oracle(&p), "oracle", 1, 4, [&w[0], &w[1]]).unwrap();
        assert!((ev.mean_rank_ic - 1.0).abs() < 1e-9, "rank ic {}", ev.mean_rank_ic);
        assert!((ev.ic_positive_ratio - 1.0).abs() < 1e-9);
        // Top quantile beats bottom every day, so long-short is positive and quantiles are ordered.
        assert!(ev.long_short_cagr > 0.0);
        let q = &ev.quantile_cagr;
        assert!(q.windows(2).all(|w| w[0] <= w[1]), "quantile cagr not ordered: {:?}", q);

        let neg: Vec<f64> = oracle(&p).iter().map(|v| -v).collect();
        let ev = evaluate_factor(&p, &neg, "neg", 1, 4, [&w[0], &w[1]]).unwrap();
        assert!((ev.mean_rank_ic + 1.0).abs() < 1e-9);
    }

    #[test]
    fn evaluation_only_scores_universe_members() {
        // Symbols 0..3 are outside the universe; give them a factor that is exactly wrong.
        let p = panel(|_, s| s >= 4);
        let mut f = oracle(&p);
        let n = p.n_symbols();
        for t in 0..p.n_dates() {
            for s in 0..4 {
                f[t * n + s] = -f[t * n + s] * 1000.0;
            }
        }
        let w = whole(&p);
        let ev = evaluate_factor(&p, &f, "masked", 1, 4, [&w[0], &w[1]]).unwrap();
        assert!((ev.mean_rank_ic - 1.0).abs() < 1e-9, "non-members leaked into IC: {}", ev.mean_rank_ic);
    }

    #[test]
    fn factor_without_values_is_an_error() {
        let p = panel(|_, _| true);
        let w = whole(&p);
        let empty = vec![f64::NAN; p.n_dates() * p.n_symbols()];
        let err = evaluate_factor(&p, &empty, "empty", 1, 4, [&w[0], &w[1]]).unwrap_err().to_string();
        assert!(err.contains("no values"), "{}", err);
    }

    #[test]
    fn evaluation_respects_window() {
        let p = panel(|_, _| true);
        let full = whole(&p);
        let a = evaluate_factor(&p, &oracle(&p), "o", 1, 4, [&full[0], &full[1]]).unwrap();
        let start = p.bar_label(40);
        let b = evaluate_factor(&p, &oracle(&p), "o", 1, 4, [&start, &full[1]]).unwrap();
        assert!(b.ic_series.len() < a.ic_series.len());
        assert!(b.ic_series.iter().all(|pt| pt.date >= start));
    }

    #[test]
    fn correlation_of_same_and_opposite_factors() {
        let p = panel(|_, _| true);
        let f = oracle(&p);
        let neg: Vec<f64> = f.iter().map(|v| -v).collect();
        // A monotone transform has the same ranks.
        let cubed: Vec<f64> = f.iter().map(|v| v * v * v).collect();
        let mats = vec![("f".to_string(), f), ("neg".to_string(), neg), ("cubed".to_string(), cubed)];
        let w = whole(&p);
        let c = factor_correlation(&p, &mats, 1, [&w[0], &w[1]], "u").unwrap();
        assert!(c.sample_dates > 10);
        assert!((c.value_corr[0][1] + 1.0).abs() < 1e-9, "{:?}", c.value_corr);
        assert!((c.value_corr[0][2] - 1.0).abs() < 1e-9, "{:?}", c.value_corr);
        assert_eq!(c.value_corr[1][0], c.value_corr[0][1], "matrix is symmetric");
        assert!((c.mean_rank_ic[0] - 1.0).abs() < 1e-9);
        assert!((c.mean_rank_ic[1] + 1.0).abs() < 1e-9);
        assert!(factor_correlation(&p, &mats[..1], 1, [&w[0], &w[1]], "u").is_err(), "one factor is refused");
    }
}
