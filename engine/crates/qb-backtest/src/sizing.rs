use qb_data::MarketPanel;
use qb_schema::WeightingScheme;

pub(super) fn vol20(panel: &MarketPanel) -> Vec<f64> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;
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
    vol20
}

/// Assign target weights across `selected` assets totaling up to `leg_budget` (with `sign` +1 or -1),
/// iteratively redistributing excess weight from capped positions (`max_w`) onto remaining uncapped assets.
#[allow(clippy::too_many_arguments)]
pub(super) fn assign_weights(
    selected: &[(usize, f64, usize)],
    sign: f64,
    leg_budget: f64,
    scheme: &WeightingScheme,
    max_w: f64,
    vol20: &[f64],
    t: usize,
    n_len: usize,
    target: &mut [f64],
) {
    if selected.is_empty() || leg_budget <= 0.0 || max_w <= 0.0 {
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
