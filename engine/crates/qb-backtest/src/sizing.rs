use qb_data::MarketPanel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sizing {
    Equal,
    Signal,
    InvVol { window: usize },
}

pub(super) fn volatility(panel: &MarketPanel, sizing: Sizing) -> Vec<f64> {
    match sizing {
        Sizing::InvVol { window: 20 } => vol20(panel),
        Sizing::InvVol { window } => rolling_volatility(panel, window),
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

/// Assign target weights across `selected` assets totaling up to `leg_budget` (with `sign` +1 or -1),
/// iteratively redistributing excess weight from capped positions (`max_w`) onto remaining uncapped assets.
#[allow(clippy::too_many_arguments)]
pub(super) fn assign_weights(
    selected: &[(usize, f64, usize)],
    sign: f64,
    leg_budget: f64,
    sizing: Sizing,
    max_w: f64,
    volatility: &[f64],
    t: usize,
    n_len: usize,
    target: &mut [f64],
) {
    if selected.is_empty() || leg_budget <= 0.0 || max_w <= 0.0 {
        return;
    }
    let raw: Vec<f64> = selected
        .iter()
        .map(|&(s, score, _)| match sizing {
            Sizing::Equal => 1.0,
            Sizing::InvVol { .. } => {
                let v = volatility[t * n_len + s];
                if v.is_finite() && v > 1e-8 { 1.0 / v } else { 1.0 }
            }
            Sizing::Signal => score.abs().max(1e-4),
        })
        .collect();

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
