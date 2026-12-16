use anyhow::{Result, anyhow};
use qb_data::MarketPanel;
use qb_schema::{DateValuePoint, FactorEvaluation, FactorSource, FactorSpec, QuantileCurve};
use std::path::Path;

/// Compute a factor matrix [T x N] from a FactorSpec (either DSL or external CSV artifact).
pub fn compute_factor(
    panel: &MarketPanel,
    spec: &FactorSpec,
    workspace_root: &Path,
) -> Result<Vec<f64>> {
    match &spec.source {
        FactorSource::Dsl { expression } => {
            qb_dsl::eval(panel, expression).map_err(|e| anyhow!("DSL error in '{}': {}", spec.id, e))
        }
        FactorSource::Artifact {
            path,
            date_col,
            symbol_col,
            value_col,
        } => {
            let full_path = if Path::new(path).is_absolute() {
                Path::new(path).to_path_buf()
            } else {
                workspace_root.join(path)
            };
            panel.load_artifact_csv(&full_path, date_col, symbol_col, value_col)
        }
    }
}

/// Evaluate a single factor using strictly out-of-sample next-open forward returns (t+1 open -> t+1+h open).
pub fn evaluate_factor(
    panel: &MarketPanel,
    factor_mat: &[f64],
    factor_id: &str,
    forward_days: usize,
    n_quantiles: usize,
) -> Result<FactorEvaluation> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let h = forward_days.max(1);
    let q_count = n_quantiles.max(2);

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
        let mut pairs: Vec<(usize, f64, f64, f64)> = Vec::new();
        for s in 0..n_len {
            let fval = factor_mat[t * n_len + s];
            if !fval.is_finite() {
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
                date: panel.dates[t].clone(),
                value: ic,
            });
        }
        if let Some(ric) = spearman(&xs, &ys) {
            rank_ics.push(ric);
        }

        // Quantile portfolios (daily rebalanced 1-day open-to-open return for clean curve)
        pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
        let m = pairs.len();
        let mut cur_top = vec![false; n_len];
        for q in 0..q_count {
            let lo = q * m / q_count;
            let hi = ((q + 1) * m / q_count).max(lo + 1).min(m);
            let slice = &pairs[lo..hi];
            let avg_r = slice.iter().map(|p| p.3).sum::<f64>() / slice.len() as f64;
            quantile_eq[q] *= 1.0 + avg_r;
            quantile_points[q].push(DateValuePoint {
                date: panel.dates[entry_t].clone(),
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
    let years = (n_days / 252.0).max(1.0 / 252.0);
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
        factor_id: factor_id.to_string(),
        dataset_id: panel.id.clone(),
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
