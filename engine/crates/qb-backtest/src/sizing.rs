use qb_data::MarketPanel;
use qb_schema::CovarianceMethod;
use std::{cell::Cell, collections::BTreeMap};

#[derive(Debug, PartialEq)]
pub(super) enum Sizing {
    Equal,
    Signal,
    InvVol {
        window: usize,
    },
    RiskParity {
        window: usize,
        cov: CovarianceMethod,
    },
    Fixed {
        weights: BTreeMap<String, f64>,
    },
    VolTarget {
        annual: f64,
        window: usize,
    },
    AtrRisk {
        risk_per_trade: f64,
        atr_window: usize,
        stop_atr: f64,
    },
}

impl Sizing {
    pub(super) fn is_unnormalized(&self) -> bool {
        matches!(
            self,
            Self::Fixed { .. } | Self::VolTarget { .. } | Self::AtrRisk { .. }
        )
    }

    pub(super) fn can_warn(&self) -> bool {
        self.is_unnormalized()
            || matches!(
                self,
                Self::RiskParity {
                    cov: CovarianceMethod::Full,
                    ..
                }
            )
    }
}

/// Express an overflowing target at unit gross and return its original log gross.
/// The budget still determines the actual exposure, including any volatility scaling.
pub(super) fn relative_weights(target: &mut [f64], overflow: &BTreeMap<usize, f64>) -> Option<f64> {
    if !target.iter().map(|w| w.abs()).sum::<f64>().is_infinite() {
        return None;
    }
    let largest_log = if let Some(largest_log) = overflow
        .iter()
        .filter_map(|(&s, &log_weight)| target[s].is_infinite().then_some(log_weight))
        .reduce(f64::max)
    {
        for (s, weight) in target.iter_mut().enumerate() {
            let log_weight = if weight.is_infinite() {
                overflow[&s]
            } else {
                weight.abs().ln()
            };
            *weight = weight.signum() * (log_weight - largest_log).exp();
        }
        largest_log
    } else {
        let largest = target.iter().map(|w| w.abs()).fold(0.0, f64::max);
        for weight in &mut *target {
            *weight /= largest;
        }
        largest.ln()
    };
    let scaled_gross: f64 = target.iter().map(|w| w.abs()).sum();
    for weight in target {
        *weight /= scaled_gross;
    }
    Some(largest_log + scaled_gross.ln())
}

#[derive(Clone, Copy)]
pub(super) struct SizingContext<'a> {
    pub(super) panel: &'a MarketPanel,
    pub(super) sizing: &'a Sizing,
    pub(super) volatility: &'a [f64],
    pub(super) atr: &'a [f64],
    pub(super) warnings: Option<&'a SizingWarnings>,
}

impl SizingContext<'_> {
    fn warn(self, flag: u8) {
        if let Some(warnings) = self.warnings {
            warnings.add(flag);
        }
    }
}

const TOO_MANY_ASSETS: u8 = 1 << 0;
const TOO_FEW_ROWS: u8 = 1 << 1;
const INVALID_COVARIANCE: u8 = 1 << 2;
const DID_NOT_CONVERGE: u8 = 1 << 3;
const INVALID_VOLATILITY: u8 = 1 << 4;
const INVALID_ATR: u8 = 1 << 5;
const FIXED_UNTRADABLE: u8 = 1 << 6;

#[derive(Default)]
pub(super) struct SizingWarnings(Cell<u8>);

impl SizingWarnings {
    pub(super) fn from_flags(flags: u8) -> Self {
        Self(Cell::new(flags))
    }

    pub(super) fn take(&self) -> u8 {
        self.0.take()
    }

    pub(super) fn add(&self, flags: u8) {
        self.0.set(self.0.get() | flags);
    }

    pub(super) fn messages(&self) -> Vec<String> {
        let flags = self.0.get();
        let mut messages = Vec::new();
        let reasons: Vec<_> = [
            (TOO_MANY_ASSETS, "more than 300 assets on one side"),
            (TOO_FEW_ROWS, "too few complete return rows"),
            (INVALID_COVARIANCE, "invalid covariance"),
            (DID_NOT_CONVERGE, "CCD did not converge"),
        ]
        .into_iter()
        .filter_map(|(flag, reason)| (flags & flag != 0).then_some(reason))
        .collect();
        if !reasons.is_empty() {
            messages.push(format!(
                "risk_parity full fell back to diag: {}",
                reasons.join(", ")
            ));
        }
        for (flag, message) in [
            (
                INVALID_VOLATILITY,
                "vol_target left cash for assets with invalid volatility",
            ),
            (
                INVALID_ATR,
                "atr_risk left cash for assets with invalid ATR or close",
            ),
            (
                FIXED_UNTRADABLE,
                "fixed sizing left cash for ineligible assets",
            ),
        ] {
            if flags & flag != 0 {
                messages.push(message.into());
            }
        }
        messages
    }
}

pub(super) fn volatility(panel: &MarketPanel, sizing: &Sizing) -> Vec<f64> {
    match *sizing {
        Sizing::InvVol { window: 20 } | Sizing::RiskParity { window: 20, .. } => vol20(panel),
        Sizing::InvVol { window }
        | Sizing::RiskParity { window, .. }
        | Sizing::VolTarget { window, .. } => rolling_volatility(panel, window),
        _ => Vec::new(),
    }
}

fn vol20(panel: &MarketPanel) -> Vec<f64> {
    rolling_volatility(panel, 20)
}

fn rolling_volatility(panel: &MarketPanel, window: usize) -> Vec<f64> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;
    let mut volatility = vec![f64::NAN; total];
    let offset = window - 1;
    let min_samples = window.div_ceil(2).max(2);
    for s in 0..n_len {
        for t in offset..t_len {
            let mut sum = 0.0;
            let mut cnt = 0usize;
            for k in (t - offset)..=t {
                let r = panel.ret[k * n_len + s];
                if r.is_finite() {
                    sum += r;
                    cnt += 1;
                }
            }
            if cnt >= min_samples {
                let m = sum / cnt as f64;
                let mut var = 0.0;
                for k in (t - offset)..=t {
                    let r = panel.ret[k * n_len + s];
                    if r.is_finite() {
                        let d = r - m;
                        var += d * d;
                    }
                }
                let sd = (var / (cnt as f64 - 1.0)).sqrt();
                if sd > 1e-8 {
                    volatility[t * n_len + s] = sd;
                }
            }
        }
    }
    volatility
}

pub(super) fn assign_fixed_weights(
    weights: &BTreeMap<String, f64>,
    filter_matrices: &[&[f64]],
    ctx: SizingContext<'_>,
    t: usize,
    target: &mut [f64],
) {
    for (symbol, &weight) in weights {
        let s = ctx.panel.symbol_to_idx[symbol];
        let i = ctx.panel.idx(t, s);
        let close = ctx.panel.close[i];
        if ctx.panel.is_member(t, s)
            && close.is_finite()
            && close > 0.0
            && filter_matrices
                .iter()
                .all(|filter| filter[i].is_finite() && filter[i] > 0.0)
        {
            target[s] = weight;
        } else {
            target[s] = 0.0;
            ctx.warn(FIXED_UNTRADABLE);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assign_weights(
    selected: &[(usize, f64, usize)],
    sign: f64,
    leg_budget: f64,
    max_w: f64,
    ctx: SizingContext<'_>,
    t: usize,
    target: &mut [f64],
    overflow: &mut BTreeMap<usize, f64>,
) {
    if selected.is_empty() {
        return;
    }
    match *ctx.sizing {
        Sizing::VolTarget { annual, .. } => {
            let annualizer = ctx.panel.effective_bars_per_year().sqrt();
            let count = selected.len() as f64;
            for &(s, _, _) in selected {
                let annual_vol = ctx.volatility[ctx.panel.idx(t, s)] * annualizer;
                target[s] = if annual_vol.is_finite() && annual_vol > 0.0 {
                    let ratio = annual / annual_vol;
                    let weight = if ratio.is_infinite() {
                        (annual / count) / annual_vol
                    } else {
                        ratio / count
                    };
                    if weight.is_infinite() {
                        overflow.insert(s, annual.ln() - annual_vol.ln() - count.ln());
                    }
                    sign * weight
                } else {
                    ctx.warn(INVALID_VOLATILITY);
                    0.0
                };
            }
            return;
        }
        Sizing::AtrRisk {
            risk_per_trade,
            stop_atr,
            ..
        } => {
            for &(s, _, _) in selected {
                let i = ctx.panel.idx(t, s);
                let (atr, close) = (ctx.atr[i], ctx.panel.close[i]);
                target[s] = if atr.is_finite() && atr > 0.0 && close.is_finite() && close > 0.0 {
                    let relative_atr = atr / close;
                    let distance = stop_atr * relative_atr;
                    let log_weight = || risk_per_trade.ln() - stop_atr.ln() - atr.ln() + close.ln();
                    let weight = if relative_atr.is_normal() && distance.is_normal() {
                        risk_per_trade / distance
                    } else {
                        log_weight().exp()
                    };
                    if weight.is_infinite() {
                        overflow.insert(s, log_weight());
                    }
                    sign * weight
                } else {
                    ctx.warn(INVALID_ATR);
                    0.0
                };
            }
            return;
        }
        _ => {}
    }
    if leg_budget <= 0.0 || max_w <= 0.0 {
        return;
    }
    let raw = match *ctx.sizing {
        Sizing::Equal => vec![1.0; selected.len()],
        Sizing::Signal => selected
            .iter()
            .map(|&(_, score, _)| score.abs().max(1e-4))
            .collect(),
        Sizing::InvVol { .. }
        | Sizing::RiskParity {
            cov: CovarianceMethod::Diag,
            ..
        } => inverse_volatility(selected, ctx, t),
        Sizing::RiskParity {
            window,
            cov: CovarianceMethod::Full,
        } => risk_parity_weights(selected, ctx, t, window, 500),
        _ => unreachable!("ranked sizing requires a selection-based sizing rule"),
    };

    // Redistribute excess weight from capped positions to uncapped assets on this side.
    let k = selected.len();
    let mut alloc = vec![0.0_f64; k];
    let mut capped = vec![false; k];
    let mut remaining = leg_budget;

    for _ in 0..k {
        let uncapped_sum: f64 = raw
            .iter()
            .enumerate()
            .filter(|(i, _)| !capped[*i])
            .map(|(_, r)| *r)
            .sum();
        if uncapped_sum <= 1e-12 || remaining <= 1e-12 {
            break;
        }
        let mut any_exceeded = false;
        for i in 0..k {
            if !capped[i] {
                let proposed = remaining * (raw[i] / uncapped_sum);
                if proposed > max_w + 1e-12 {
                    alloc[i] = max_w;
                    capped[i] = true;
                    remaining = (remaining - max_w).max(0.0);
                    any_exceeded = true;
                }
            }
        }
        if !any_exceeded {
            for i in 0..k {
                if !capped[i] {
                    alloc[i] = remaining * (raw[i] / uncapped_sum);
                }
            }
            break;
        }
    }

    for (i, &(s, _, _)) in selected.iter().enumerate() {
        target[s] = sign * alloc[i];
    }
}

fn inverse_volatility(
    selected: &[(usize, f64, usize)],
    ctx: SizingContext<'_>,
    t: usize,
) -> Vec<f64> {
    selected
        .iter()
        .map(|&(s, _, _)| {
            let v = ctx.volatility[ctx.panel.idx(t, s)];
            if v.is_finite() && v > 1e-8 {
                1.0 / v
            } else {
                1.0
            }
        })
        .collect()
}

fn risk_parity_weights(
    selected: &[(usize, f64, usize)],
    ctx: SizingContext<'_>,
    t: usize,
    window: usize,
    max_iterations: usize,
) -> Vec<f64> {
    if selected.len() == 1 {
        return vec![1.0];
    }
    match covariance(ctx.panel, t, window, selected).and_then(|matrix| {
        equal_risk_contributions(&matrix, max_iterations).ok_or(DID_NOT_CONVERGE)
    }) {
        Ok(weights) => weights,
        Err(flag) => {
            ctx.warn(flag);
            inverse_volatility(selected, ctx, t)
        }
    }
}

fn covariance(
    panel: &MarketPanel,
    t: usize,
    window: usize,
    selected: &[(usize, f64, usize)],
) -> Result<Vec<Vec<f64>>, u8> {
    let k = selected.len();
    if k > 300 {
        return Err(TOO_MANY_ASSETS);
    }
    let rows: Vec<_> = (t.saturating_sub(window - 1)..=t)
        .filter(|&row| {
            selected
                .iter()
                .all(|&(s, _, _)| panel.ret[panel.idx(row, s)].is_finite())
        })
        .collect();
    if rows.len() < (window / 2).max(10) {
        return Err(TOO_FEW_ROWS);
    }
    let count = rows.len() as f64;
    // Center first on one complete row so a constant series has exactly zero variance.
    let origins: Vec<_> = selected
        .iter()
        .map(|&(s, _, _)| panel.ret[panel.idx(rows[0], s)])
        .collect();
    let means: Vec<f64> = selected
        .iter()
        .zip(&origins)
        .map(|(&(s, _, _), &origin)| {
            rows.iter()
                .map(|&row| (panel.ret[panel.idx(row, s)] - origin) / count)
                .sum()
        })
        .collect();
    let mut matrix = vec![vec![0.0; k]; k];
    let mut centered = vec![0.0; k];
    for row in rows {
        for (i, &(s, _, _)) in selected.iter().enumerate() {
            centered[i] = (panel.ret[panel.idx(row, s)] - origins[i]) - means[i];
        }
        for i in 0..k {
            for j in 0..=i {
                matrix[i][j] += (centered[i] / (count - 1.0)) * centered[j];
            }
        }
    }
    let avg_var: f64 = (0..k).map(|i| matrix[i][i] / k as f64).sum();
    if !avg_var.is_finite() || avg_var <= 0.0 {
        return Err(INVALID_COVARIANCE);
    }
    // Scaling by average variance preserves portfolio proportions and improves CCD conditioning.
    // In these units the diagonal shrinkage is 1e-8.
    for i in 0..k {
        for j in 0..=i {
            let value = matrix[i][j] / avg_var;
            matrix[i][j] = value;
            matrix[j][i] = value;
        }
        matrix[i][i] += 1e-8;
    }
    Ok(matrix)
}

fn equal_risk_contributions(matrix: &[Vec<f64>], max_iterations: usize) -> Option<Vec<f64>> {
    let mut weights: Vec<_> = matrix
        .iter()
        .enumerate()
        .map(|(i, row)| 1.0 / row[i].sqrt())
        .collect();
    if weights.iter().any(|x| !x.is_finite() || *x <= 0.0) {
        return None;
    }
    for _ in 0..max_iterations {
        let mut max_change: f64 = 0.0;
        for (i, row) in matrix.iter().enumerate() {
            let off_diagonal: f64 = row[..i]
                .iter()
                .zip(&weights[..i])
                .chain(row[i + 1..].iter().zip(&weights[i + 1..]))
                .map(|(cov, x)| cov * x)
                .sum();
            let half = off_diagonal / 2.0;
            let root = half.hypot(row[i].sqrt());
            // The equivalent reciprocal form avoids cancellation when b is positive.
            let next = if half >= 0.0 {
                1.0 / (root + half)
            } else {
                (root - half) / row[i]
            };
            if !next.is_finite() || next <= 0.0 {
                return None;
            }
            max_change = max_change.max((next - weights[i]).abs() / weights[i].max(1e-12));
            weights[i] = next;
        }
        if max_change <= 1e-10 {
            return Some(weights);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        budget::apply_limits,
        resolve::{ResolvedBudget, ResolvedTargetVol},
    };

    fn budget() -> ResolvedBudget {
        ResolvedBudget {
            gross_max: 1.0,
            net_min: None,
            net_max: None,
            target_vol: None,
            max_position_weight: None,
            max_group_weight: None,
            max_turnover: None,
        }
    }

    fn panel(bars: usize, assets: usize) -> MarketPanel {
        MarketPanel::from_prices(
            (0..bars).map(|t| format!("day-{t}")).collect(),
            (0..assets).map(|s| format!("US:S{s:03}")).collect(),
            vec![100.0; bars * assets],
            vec![100.0; bars * assets],
            vec![0.0; bars * assets],
            vec![true; bars * assets],
        )
    }

    fn selected(assets: usize) -> Vec<(usize, f64, usize)> {
        (0..assets).map(|s| (s, 1.0, s + 1)).collect()
    }

    fn correlated_panel() -> MarketPanel {
        let mut panel = panel(15, 4);
        let block = [
            [-0.02, -0.05, 0.02, f64::NAN],
            [-0.02, 0.01, -0.04, f64::NAN],
            [0.02, -0.01, 0.0, f64::NAN],
            [0.02, 0.05, 0.02, f64::NAN],
        ];
        for t in 1..=12 {
            panel.ret[t * 4..(t + 1) * 4].copy_from_slice(&block[(t - 1) % block.len()]);
        }
        panel.ret[..4].copy_from_slice(&[2.0, -4.0, 6.0, 8.0]);
        panel.ret[52..56].copy_from_slice(&[300.0, f64::NAN, -300.0, 0.0]);
        panel
    }

    #[test]
    fn risk_parity_full_uses_complete_causal_rows_and_equalizes_risk() {
        let mut panel = correlated_panel();
        let selected = selected(3);
        let sizing = Sizing::RiskParity {
            window: 13,
            cov: CovarianceMethod::Full,
        };
        let warnings = SizingWarnings::default();
        let weights = |panel: &MarketPanel| {
            let volatility = volatility(panel, &sizing);
            let ctx = SizingContext {
                panel,
                sizing: &sizing,
                volatility: &volatility,
                atr: &[],
                warnings: Some(&warnings),
            };
            let mut target = [0.0; 4];
            assign_weights(
                &selected,
                1.0,
                0.8,
                1.0,
                ctx,
                13,
                &mut target,
                &mut BTreeMap::new(),
            );
            target
        };
        let target = weights(&panel);
        assert!((target.iter().sum::<f64>() - 0.8).abs() < 1e-12);
        assert!(target[..3].iter().all(|&w| w > 0.0));
        assert_eq!(target[3], 0.0);
        assert!(warnings.messages().is_empty());

        // The 12 complete rows are three repetitions of a centered four-row block.
        let by_row = [[4.0, 4.0, 2.0], [4.0, 13.0, -1.0], [2.0, -1.0, 6.0]];
        let avg_var = (4.0 + 13.0 + 6.0) / 3.0;
        let mut contributions = [0.0; 3];
        let matrix = covariance(&panel, 13, 13, &selected).unwrap();
        for i in 0..3 {
            let mut risk: f64 = 0.0;
            for j in 0..3 {
                let expected = by_row[i][j] / avg_var + if i == j { 1e-8 } else { 0.0 };
                assert!((matrix[i][j] - expected).abs() < 1e-12);
                risk += expected * target[j];
            }
            contributions[i] = target[i] * risk;
        }
        let average = contributions.iter().sum::<f64>() / 3.0;
        assert!(
            contributions
                .iter()
                .all(|rc| ((rc - average) / average).abs() < 1e-8)
        );

        // Change one row outside the lookback, one incomplete row and the next bar.
        for (t, s) in [(0, 0), (13, 2), (14, 1)] {
            panel.ret[t * 4 + s] = 5e6;
        }
        assert_eq!(weights(&panel).map(f64::to_bits), target.map(f64::to_bits));
    }

    #[test]
    fn risk_parity_full_handles_collinear_returns_and_single_selection() {
        let mut panel = panel(12, 3);
        for t in 0..12 {
            for s in 0..3 {
                panel.ret[t * 3 + s] = (t as f64 - 6.0) * (s + 1) as f64 / 1000.0;
            }
        }
        let sizing = Sizing::RiskParity {
            window: 12,
            cov: CovarianceMethod::Full,
        };
        let warnings = SizingWarnings::default();
        let ctx = SizingContext {
            panel: &panel,
            sizing: &sizing,
            volatility: &[],
            atr: &[],
            warnings: Some(&warnings),
        };
        let mut target = [0.0; 3];
        assign_weights(
            &selected(3),
            1.0,
            1.0,
            1.0,
            ctx,
            11,
            &mut target,
            &mut BTreeMap::new(),
        );
        for (w, expected) in target.iter().zip([6.0, 3.0, 2.0]) {
            assert!((w - expected / 11.0).abs() < 1e-8);
        }
        assign_weights(
            &selected(1),
            -1.0,
            0.5,
            1.0,
            ctx,
            0,
            &mut target,
            &mut BTreeMap::new(),
        );
        assert_eq!(target[0], -0.5);
        assert!(warnings.messages().is_empty());
    }

    #[test]
    fn risk_parity_full_fallback_is_diagonal_and_summarizes_each_cause() {
        let panel = correlated_panel();
        let sizing = Sizing::RiskParity {
            window: 13,
            cov: CovarianceMethod::Full,
        };
        let warnings = SizingWarnings::default();
        let volatility = volatility(&panel, &sizing);
        let selected = selected(3);
        let ctx = SizingContext {
            panel: &panel,
            sizing: &sizing,
            volatility: &volatility,
            atr: &[],
            warnings: Some(&warnings),
        };
        for (t, limit) in [(8, 500), (13, 1), (13, 1)] {
            assert_eq!(
                risk_parity_weights(&selected, ctx, t, 13, limit),
                inverse_volatility(&selected, ctx, t),
            );
        }
        let mut constant = panel.clone();
        constant.ret.fill(0.003);
        let constant_ctx = SizingContext {
            panel: &constant,
            ..ctx
        };
        assert_eq!(
            risk_parity_weights(&selected, constant_ctx, 13, 13, 500),
            inverse_volatility(&selected, constant_ctx, 13),
        );
        assert_eq!(
            warnings.messages(),
            [
                "risk_parity full fell back to diag: too few complete return rows, invalid covariance, CCD did not converge",
            ]
        );
    }

    #[test]
    fn risk_parity_full_limits_one_side_to_300_assets() {
        let panel = panel(1, 301);
        let selected = selected(301);
        let warnings = SizingWarnings::default();
        let sizing = Sizing::RiskParity {
            window: 20,
            cov: CovarianceMethod::Full,
        };
        let ctx = SizingContext {
            panel: &panel,
            sizing: &sizing,
            volatility: &[0.1; 301],
            atr: &[],
            warnings: Some(&warnings),
        };
        let diag = Sizing::RiskParity {
            window: 20,
            cov: CovarianceMethod::Diag,
        };
        let mut weights = [0.0; 301];
        let mut expected = [0.0; 301];
        for _ in 0..2 {
            assign_weights(
                &selected,
                -1.0,
                1.0,
                1.0,
                ctx,
                0,
                &mut weights,
                &mut BTreeMap::new(),
            );
        }
        assign_weights(
            &selected,
            -1.0,
            1.0,
            1.0,
            SizingContext {
                sizing: &diag,
                ..ctx
            },
            0,
            &mut expected,
            &mut BTreeMap::new(),
        );
        assert_eq!(weights.map(f64::to_bits), expected.map(f64::to_bits));
        assert_eq!(
            warnings.messages(),
            ["risk_parity full fell back to diag: more than 300 assets on one side"]
        );
    }

    #[test]
    fn vol_target_uses_annualized_sample_volatility_and_leaves_cash() {
        let mut panel = panel(4, 3);
        panel.bars_per_year_override = Some(100.0);
        panel.ret = vec![
            0.0, 0.0, 0.0, 0.01, 0.02, 0.0, 0.02, 0.04, 0.0, 99.0, 99.0, 99.0,
        ];
        let sizing = Sizing::VolTarget {
            annual: 0.06,
            window: 3,
        };
        let warnings = SizingWarnings::default();
        let volatility = volatility(&panel, &sizing);
        let ctx = SizingContext {
            panel: &panel,
            sizing: &sizing,
            volatility: &volatility,
            atr: &[],
            warnings: Some(&warnings),
        };
        let mut target = [0.0; 3];
        assign_weights(
            &selected(3),
            1.0,
            1.0,
            1.0,
            ctx,
            2,
            &mut target,
            &mut BTreeMap::new(),
        );
        apply_limits(&panel, 2, &budget(), &mut target, None);
        for (actual, expected) in target.into_iter().zip([0.2, 0.1, 0.0]) {
            assert!((actual - expected).abs() < 1e-12);
        }
        assert_eq!(
            warnings.messages(),
            ["vol_target left cash for assets with invalid volatility"]
        );
    }

    #[test]
    fn atr_risk_uses_wilder_atr_for_long_and_short_and_leaves_cash() {
        let mut panel = panel(3, 4);
        panel.high[..8].copy_from_slice(&[102.0, 104.0, 100.0, 100.0, 102.0, 104.0, 100.0, 100.0]);
        panel.low[..8].copy_from_slice(&[98.0, 96.0, 100.0, 98.0, 98.0, 96.0, 100.0, 98.0]);
        panel.close[7] = 0.0;
        let sizing = Sizing::AtrRisk {
            risk_per_trade: 0.02,
            atr_window: 2,
            stop_atr: 2.0,
        };
        let atr = qb_data::wilder_atr(&panel, 2);
        let warnings = SizingWarnings::default();
        let ctx = SizingContext {
            panel: &panel,
            sizing: &sizing,
            volatility: &[],
            atr: &atr,
            warnings: Some(&warnings),
        };
        let mut target = [0.0; 4];
        assign_weights(
            &[(0, 0.0, 1), (2, 0.0, 2)],
            1.0,
            0.5,
            0.5,
            ctx,
            1,
            &mut target,
            &mut BTreeMap::new(),
        );
        assign_weights(
            &[(1, 0.0, 1), (3, 0.0, 2)],
            -1.0,
            0.5,
            0.5,
            ctx,
            1,
            &mut target,
            &mut BTreeMap::new(),
        );
        apply_limits(&panel, 1, &budget(), &mut target, None);
        assert_eq!(target, [0.25, -0.125, 0.0, 0.0]);
        assert_eq!(
            warnings.messages(),
            ["atr_risk left cash for assets with invalid ATR or close"]
        );
    }

    #[test]
    fn sizing_budget_scales_gross_then_caps_without_redistributing() {
        let budget = ResolvedBudget {
            max_position_weight: Some(0.5),
            ..budget()
        };
        let panel = panel(1, 2);
        for mut weights in [[1.5, -0.5], [f64::MAX, -f64::MAX / 3.0]] {
            let log_gross = relative_weights(&mut weights, &BTreeMap::new());
            apply_limits(&panel, 0, &budget, &mut weights, log_gross);
            assert!((weights[0] - 0.5).abs() < 1e-12);
            assert!((weights[1] + 0.25).abs() < 1e-12);
        }
    }

    #[test]
    fn sizing_budget_preserves_ratios_when_individual_targets_overflow() {
        let mut panel = panel(1, 2);
        panel.bars_per_year_override = Some(1.0);
        for sizing in [
            Sizing::VolTarget {
                annual: f64::MAX,
                window: 20,
            },
            Sizing::AtrRisk {
                risk_per_trade: f64::MAX,
                atr_window: 20,
                stop_atr: 2.0,
            },
        ] {
            let ctx = SizingContext {
                panel: &panel,
                sizing: &sizing,
                volatility: &[0.1, 0.2],
                atr: &[1.0, 2.0],
                warnings: None,
            };
            let mut weights = [0.0; 2];
            let mut overflow = BTreeMap::new();
            assign_weights(
                &selected(2),
                1.0,
                1.0,
                1.0,
                ctx,
                0,
                &mut weights,
                &mut overflow,
            );
            assert_eq!(overflow.len(), 2);
            let log_gross = relative_weights(&mut weights, &overflow);
            apply_limits(&panel, 0, &budget(), &mut weights, log_gross);
            assert!((weights[0] - 2.0 / 3.0).abs() < 1e-12, "{weights:?}");
            assert!((weights[1] - 1.0 / 3.0).abs() < 1e-12, "{weights:?}");
        }
    }

    #[test]
    fn sizing_budget_target_vol_uses_original_leverage_when_gross_overflows() {
        let mut panel = panel(10, 2);
        for (t, row) in panel.ret.chunks_exact_mut(2).enumerate() {
            let r = if t % 2 == 0 { 0.02 } else { -0.02 };
            row.copy_from_slice(&[r, r / 2.0]);
        }
        let max_leverage = 1e-310;
        let budget = ResolvedBudget {
            target_vol: Some(ResolvedTargetVol {
                annual: 0.2,
                window: 10,
                max_leverage,
            }),
            ..budget()
        };
        let mut weights = [f64::MAX, f64::MAX / 2.0];
        let log_gross = relative_weights(&mut weights, &BTreeMap::new());
        let warnings = apply_limits(&panel, 9, &budget, &mut weights, log_gross);
        assert!(!warnings.target_vol_skipped);
        for (actual, raw) in weights.into_iter().zip([f64::MAX, f64::MAX / 2.0]) {
            assert!((actual - raw * max_leverage).abs() < 1e-12);
        }
    }
}
