use crate::MarketPanel;

/// Wilder's average true range in row-major panel order. Missing bars leave the
/// previous valid close, seed and smoothing state intact.
pub fn wilder_atr(panel: &MarketPanel, window: usize) -> Vec<f64> {
    let mut values = vec![f64::NAN; panel.n_dates() * panel.n_symbols()];
    if window == 0 {
        return values;
    }

    let divisor = window as f64;
    for s in 0..panel.n_symbols() {
        let mut prev_close: Option<f64> = None;
        let mut seed_sum = 0.0;
        let mut seed_count = 0;
        let mut atr = None;
        for t in 0..panel.n_dates() {
            let i = panel.idx(t, s);
            let (high, low, close) = (panel.high[i], panel.low[i], panel.close[i]);
            if !(high.is_finite() && low.is_finite() && close.is_finite()) {
                continue;
            }
            let tr = match prev_close {
                Some(pc) => (high - low).max((high - pc).abs()).max((low - pc).abs()),
                None => (high - low).max(0.0),
            };
            prev_close = Some(close);
            atr = match atr {
                Some(previous) => Some((previous * (divisor - 1.0) + tr) / divisor),
                None => {
                    seed_sum += tr;
                    seed_count += 1;
                    (seed_count == window).then(|| seed_sum / divisor)
                }
            };
            if let Some(value) = atr {
                values[i] = value;
            }
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> MarketPanel {
        let close = vec![
            10.0,
            20.0,
            15.0,
            f64::NAN,
            9.0,
            21.0,
            11.0,
            22.0,
            12.0,
            23.0,
        ];
        let mut panel = MarketPanel::from_prices(
            (0..5).map(|t| format!("day-{t}")).collect(),
            vec!["US:A".into(), "US:B".into()],
            close.clone(),
            close,
            vec![0.0; 10],
            vec![true; 10],
        );
        panel.high = vec![
            11.0,
            21.0,
            16.0,
            21.0,
            10.0,
            22.0,
            f64::NAN,
            23.0,
            13.0,
            24.0,
        ];
        panel.low = vec![
            9.0,
            19.0,
            14.0,
            19.0,
            8.0,
            20.0,
            10.0,
            21.0,
            11.0,
            f64::INFINITY,
        ];
        panel
    }

    #[test]
    fn wilder_atr_seeds_and_resumes_after_missing_bars() {
        let expected = [
            f64::NAN,
            f64::NAN,
            f64::NAN,
            f64::NAN,
            5.0,
            f64::NAN,
            f64::NAN,
            2.0,
            14.0 / 3.0,
            f64::NAN,
        ];
        for (actual, expected) in wilder_atr(&panel(), 3).into_iter().zip(expected) {
            if expected.is_nan() {
                assert!(actual.is_nan());
            } else {
                assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
            }
        }
    }

    #[test]
    fn wilder_atr_is_causal_and_handles_zero_and_one() {
        let mut panel = panel();
        assert!(wilder_atr(&panel, 0).iter().all(|value| value.is_nan()));
        let tr = wilder_atr(&panel, 1);
        assert_eq!([tr[0], tr[2], tr[4], tr[8]], [2.0, 6.0, 7.0, 4.0]);
        assert_eq!([tr[1], tr[5], tr[7]], [2.0; 3]);
        let before = wilder_atr(&panel, 3);
        panel.high[8] = 100.0;
        panel.low[9] = 1.0;
        let after = wilder_atr(&panel, 3);
        assert_ne!(before[8], after[8]);
        assert!(
            before[..8]
                .iter()
                .zip(&after)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }
}
