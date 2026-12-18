use qb_schema::{DsrEstimate, DsrVarianceSource, StrategySpec};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    f64::consts::{E, SQRT_2},
};

const MIN_BARS: usize = 30;
const INSUFFICIENT_BARS: &str = "样本 bar 数不足 30";
const INV_SQRT_PI: f64 = 0.564_189_583_547_756_3;
const INV_SQRT_2PI: f64 = 0.398_942_280_401_432_7;

fn polynomial(x: f64, coefficients: &[f64]) -> f64 {
    coefficients.iter().fold(0.0, |value, &c| value * x + c)
}

/// Standard normal CDF via Cody's (1969) rational Chebyshev approximations
/// to erf and erfc. Coefficients follow https://netlib.org/specfun/erf.
pub fn norm_cdf(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    let y = x.abs() / SQRT_2;
    let half_erfc = if y <= 0.46875 {
        const A: [f64; 5] = [
            0.185_777_706_184_603_15,
            3.161_123_743_870_565_6,
            113.864_154_151_050_16,
            377.485_237_685_302,
            3209.377_589_138_469_4,
        ];
        const B: [f64; 5] = [
            1.0,
            23.601_290_952_344_12,
            244.024_637_934_444_17,
            1282.616_526_077_372_3,
            2844.236_833_439_170_6,
        ];
        let squared = y * y;
        0.5 * (1.0 - y * polynomial(squared, &A) / polynomial(squared, &B))
    } else if y >= 28.0 {
        // Beyond this point erfc rounds to zero, including at infinity.
        0.0
    } else {
        let scaled_erfc = if y <= 4.0 {
            const C: [f64; 9] = [
                2.153_115_354_744_038_5e-8,
                0.564_188_496_988_670_1,
                8.883_149_794_388_376,
                66.119_190_637_141_63,
                298.635_138_197_400_1,
                881.952_221_241_769_1,
                1712.047_612_634_070_6,
                2051.078_377_826_071_5,
                1230.339_354_797_997_3,
            ];
            const D: [f64; 9] = [
                1.0,
                15.744_926_110_709_833,
                117.693_950_891_312_5,
                537.181_101_862_009_9,
                1621.389_574_566_690_3,
                3290.799_235_733_459_7,
                4362.619_090_143_247,
                3439.367_674_143_721_6,
                1230.339_354_803_749_4,
            ];
            polynomial(y, &C) / polynomial(y, &D)
        } else {
            const P: [f64; 6] = [
                0.016_315_387_137_302_098,
                0.305_326_634_961_232_36,
                0.360_344_899_949_804_44,
                0.125_781_726_111_229_25,
                0.016_083_785_148_742_277,
                0.000_658_749_161_529_837_8,
            ];
            const Q: [f64; 6] = [
                1.0,
                2.568_520_192_289_822_4,
                1.872_952_849_923_460_4,
                0.527_905_102_951_428_4,
                0.060_518_341_312_441_32,
                0.002_335_204_976_268_692,
            ];
            let inv_squared = 1.0 / (y * y);
            (INV_SQRT_PI - inv_squared * polynomial(inv_squared, &P) / polynomial(inv_squared, &Q))
                / y
        };
        // Split the exponent so the square of y keeps its low bits.
        let anchor = (y * 16.0).floor() / 16.0;
        let remainder = (y - anchor) * (y + anchor);
        (-anchor * anchor).exp() * (0.5 * scaled_erfc * (-remainder).exp())
    };
    if x > 0.0 { 1.0 - half_erfc } else { half_erfc }
}

/// Acklam's inverse normal CDF, refined by one Halley step in the lower tail.
pub fn norm_cdf_inv(p: f64) -> f64 {
    const A: [f64; 6] = [
        -39.696_830_286_653_76,
        220.946_098_424_520_5,
        -275.928_510_446_968_7,
        138.357_751_867_269,
        -30.664_798_066_147_16,
        2.506_628_277_459_239,
    ];
    const B: [f64; 6] = [
        -54.476_098_798_224_06,
        161.585_836_858_040_9,
        -155.698_979_859_886_6,
        66.801_311_887_719_72,
        -13.280_681_552_885_72,
        1.0,
    ];
    const C: [f64; 6] = [
        -0.007_784_894_002_430_293,
        -0.322_396_458_041_136_5,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 5] = [
        0.007_784_695_709_041_462,
        0.322_467_129_070_039_8,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
        1.0,
    ];
    if p.is_nan() {
        return f64::NAN;
    }
    if p <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if p >= 1.0 {
        return f64::INFINITY;
    }
    let lower = p.min(1.0 - p);
    let mut x = if lower < 0.02425 {
        let q = (-2.0 * lower.ln()).sqrt();
        polynomial(q, &C) / polynomial(q, &D)
    } else {
        let q = lower - 0.5;
        let squared = q * q;
        q * polynomial(squared, &A) / polynomial(squared, &B)
    };
    let pdf = INV_SQRT_2PI * (-0.5 * x * x).exp();
    if pdf > 0.0 {
        let step = (norm_cdf(x) - lower) / pdf;
        x -= step / (1.0 + 0.5 * x * step);
    }
    if p > 0.5 { -x } else { x }
}

pub struct ReturnStats {
    pub bars: usize,
    pub bar_sharpe: f64,
    pub skewness: f64,
    pub kurtosis: f64,
}

fn sum_squared_deviations(values: &[f64], mean: f64) -> f64 {
    values.iter().map(|&value| (value - mean).powi(2)).sum()
}

pub fn return_stats(
    returns: &[f64],
    annual_days: f64,
    cash_rate_annual: f64,
) -> Result<ReturnStats, &'static str> {
    let bars = returns.len();
    if bars < MIN_BARS {
        return Err(INSUFFICIENT_BARS);
    }
    let n = bars as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let sum_squares = sum_squared_deviations(returns, mean);
    let sigma_sample = (sum_squares / (n - 1.0)).sqrt();
    if !sigma_sample.is_finite() || sigma_sample <= 0.0 || returns.iter().all(|&r| r == returns[0])
    {
        return Err("样本收益标准差非正或非有限");
    }

    // Match the annualizer, compounded cash rate and volatility cutoff in compute_metrics.
    let rf_bar = if cash_rate_annual.abs() > 1e-12 {
        (1.0 + cash_rate_annual).max(1e-9).powf(1.0 / annual_days) - 1.0
    } else {
        0.0
    };
    let mean_excess = returns.iter().map(|&r| r - rf_bar).sum::<f64>() / n;
    let annual_vol = sigma_sample * annual_days.sqrt();
    let bar_sharpe = if annual_vol > 1e-12 {
        mean_excess / sigma_sample
    } else {
        0.0
    };

    let sigma_pop = (sum_squares / n).sqrt();
    let (m3, m4) = returns.iter().fold((0.0, 0.0), |(m3, m4), &ret| {
        let z = (ret - mean) / sigma_pop;
        (m3 + z.powi(3), m4 + z.powi(4))
    });
    let skewness = m3 / n;
    let kurtosis = m4 / n;
    if ![bar_sharpe, skewness, kurtosis]
        .into_iter()
        .all(f64::is_finite)
    {
        return Err("样本收益矩或夏普比率非有限");
    }
    Ok(ReturnStats {
        bars,
        bar_sharpe,
        skewness,
        kurtosis,
    })
}

pub fn sharpe_variance(family_sharpes: &[f64], bars: usize) -> (f64, DsrVarianceSource) {
    if family_sharpes.len() >= 2 {
        let mean = family_sharpes.iter().sum::<f64>() / family_sharpes.len() as f64;
        let variance =
            sum_squared_deviations(family_sharpes, mean) / (family_sharpes.len() - 1) as f64;
        if variance.is_finite()
            && variance > 0.0
            && family_sharpes.iter().any(|&sr| sr != family_sharpes[0])
        {
            return (variance, DsrVarianceSource::FamilyRuns);
        }
    }
    let degrees_of_freedom = bars.saturating_sub(1);
    let fallback = if degrees_of_freedom > 0 {
        1.0 / degrees_of_freedom as f64
    } else {
        0.0
    };
    (fallback, DsrVarianceSource::FallbackSingleTrial)
}

/// Expected maximum Sharpe under the zero-Sharpe null (Bailey and López de Prado, 2014).
fn expected_max_sharpe(n_trials: u64, variance: f64) -> f64 {
    if n_trials <= 1 {
        return 0.0;
    }
    const GAMMA: f64 = 0.577_215_664_9;
    let n = n_trials as f64;
    let z1 = -norm_cdf_inv(1.0 / n);
    let z2 = -norm_cdf_inv(1.0 / (n * E));
    variance.sqrt() * ((1.0 - GAMMA) * z1 + GAMMA * z2)
}

pub fn estimate(
    stats: Result<&ReturnStats, &'static str>,
    n_trials: u64,
    variance: f64,
) -> DsrEstimate {
    let sr_zero = expected_max_sharpe(n_trials, variance);
    let result = stats.and_then(|stats| {
        if stats.bars < MIN_BARS {
            return Err(INSUFFICIENT_BARS);
        }
        let sr = stats.bar_sharpe;
        let denom_sq = 1.0 - stats.skewness * sr + ((stats.kurtosis - 1.0) / 4.0) * sr * sr;
        if !denom_sq.is_finite() || denom_sq <= 0.0 {
            return Err("DSR 分母非正");
        }
        let z = (sr - sr_zero) * ((stats.bars - 1) as f64).sqrt() / denom_sq.sqrt();
        Ok(norm_cdf(z))
    });
    DsrEstimate {
        n_trials,
        sr_zero,
        dsr: result.ok(),
        reason: result.err().map(str::to_owned),
    }
}

pub fn effective_dsr(family: &DsrEstimate, global: &DsrEstimate) -> Option<f64> {
    Some(family.dsr?.min(global.dsr?))
}

pub fn count_strategy_params(spec: &StrategySpec, factor_literals: &HashMap<String, u32>) -> u32 {
    let signals: u32 = spec
        .signals
        .iter()
        .filter_map(|signal| factor_literals.get(&signal.factor_id))
        .sum();
    let filters: u32 = spec
        .portfolio
        .filters
        .iter()
        .filter_map(|expression| qb_dsl::analyze(expression).ok())
        .map(|analysis| analysis.literal_count)
        .sum();
    let portfolio = serde_json::to_value(&spec.portfolio).expect("PortfolioConfig serializes");
    let mut fields = vec![
        "select", "sizing", "budget", "rebalance_config", "overlay", "scale", "exit",
    ];
    if spec.spec_version.unwrap_or(1) == 1 {
        fields.extend(["selection", "max_position_weight"]);
    }
    let portfolio_params: u32 = fields
        .iter()
        .map(|&key| count_numeric_leaves(&portfolio[key]))
        .sum();
    let select = &portfolio["select"];
    let rule_literals: u32 = ["entry_long", "entry_short", "exit_long", "exit_short"]
        .iter()
        .map(|&key| &select[key])
        .chain(
            ["overlay", "scale", "exit"]
                .iter()
                .filter_map(|&key| portfolio[key].as_array())
                .flatten(),
        )
        .flat_map(|rule| [&rule["when"], &rule["order"]["price"]])
        .filter_map(Value::as_str)
        .filter_map(|expression| qb_dsl::literal_count(expression).ok())
        .sum();
    let weights = if spec.signals.len() > 1 {
        spec.signals.len() as u32
    } else {
        0
    };
    let subprocess = spec.subprocess.as_ref().map_or(0, |subprocess| count_subprocess_params(&subprocess.params));
    signals + filters + portfolio_params + weights + rule_literals + subprocess
}

fn count_numeric_leaves(value: &Value) -> u32 {
    match value {
        Value::Number(_) => 1,
        Value::Array(items) => items.iter().map(count_numeric_leaves).sum(),
        Value::Object(object) => object
            .iter()
            .map(|(key, value)| {
                if matches!(key.as_str(), "window" | "atr_window")
                    && value.as_str().is_some_and(|s| !s.trim().is_empty())
                {
                    1
                } else {
                    count_numeric_leaves(value)
                }
            })
            .sum(),
        _ => 0,
    }
}

#[allow(dead_code, reason = "Reserved for M7.1b subprocess strategies")]
pub fn count_subprocess_params(params: &BTreeMap<String, Value>) -> u32 {
    params.len() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cdf_matches_reference_table_and_handles_extreme_inputs() {
        let reference: [(f64, f64); 13] = [
            (-8.0, 6.220_960_574_271_784e-16),
            (-6.0, 9.865_876_450_376_98e-10),
            (-4.0, 3.167_124_183_311_992e-5),
            (-3.0, 0.001_349_898_031_630_094_6),
            (-2.0, 0.022_750_131_948_179_21),
            (-1.0, 0.158_655_253_931_457_05),
            (0.0, 0.5),
            (1.0, 0.841_344_746_068_542_9),
            (2.0, 0.977_249_868_051_820_8),
            (3.0, 0.998_650_101_968_369_9),
            (4.0, 0.999_968_328_758_166_9),
            (6.0, 0.999_999_999_013_412_3),
            (8.0, 0.999_999_999_999_999_3),
        ];
        for (x, expected) in reference {
            let actual = norm_cdf(x);
            assert!(
                (actual / expected - 1.0).abs() < 1e-12,
                "{x}: {actual} vs {expected}"
            );
        }
        assert!(norm_cdf(f64::NAN).is_nan());
        for x in [f64::INFINITY, f64::MAX, 40.0] {
            assert_eq!(norm_cdf(-x), 0.0);
            assert_eq!(norm_cdf(x), 1.0);
        }
        assert!(norm_cdf(-38.0) > 0.0);
    }

    #[test]
    fn inverse_cdf_matches_quantiles_and_round_trips() {
        let quantiles: [(f64, f64); 10] = [
            (0.5, 0.0),
            (0.9, 1.281_551_565_544_600_4),
            (0.975, 1.959_963_984_540_054),
            (0.99, 2.326_347_874_040_840_8),
            (1e-6, -4.753_424_308_822_899),
            (1e-9, -5.997_807_015_007_687),
            (1e-12, -7.034_483_825_301_131),
            (1.0 - 1e-6, 4.753_424_308_817_087),
            (1.0 - 1e-9, 5.997_807_019_601_637),
            (1.0 - 1e-12, 7.034_486_910_047_835_6),
        ];
        for (p, expected) in quantiles {
            let x = norm_cdf_inv(p);
            assert!((x - expected).abs() < 1e-12, "{p}: {x} vs {expected}");
            assert!((norm_cdf(x) - p).abs() < 1e-10, "{p}: {x}");
        }
        for p in [0.0, -0.5, f64::NEG_INFINITY] {
            assert_eq!(norm_cdf_inv(p), f64::NEG_INFINITY);
        }
        for p in [1.0, 1.5, f64::INFINITY] {
            assert_eq!(norm_cdf_inv(p), f64::INFINITY);
        }
        assert!(norm_cdf_inv(f64::NAN).is_nan());
        assert!(norm_cdf_inv(f64::from_bits(1)).is_finite());
    }

    #[test]
    fn expected_max_handles_large_trial_counts_without_upper_tail_roundoff() {
        for (n, expected) in [
            (10_000_000, 0.750_225_554_671_779_9),
            (1_000_000_000_000, 1.006_102_382_503_705_4),
        ] {
            assert!((expected_max_sharpe(n, 0.02) - expected).abs() < 1e-13);
        }
        assert!(expected_max_sharpe(u64::MAX, 0.02).is_finite());
    }

    #[test]
    fn dsr_matches_normal_moments_and_applies_the_stricter_trial_count() {
        let stats = ReturnStats {
            bars: 120,
            bar_sharpe: 0.25,
            skewness: 0.0,
            kurtosis: 3.0,
        };
        let family = estimate(Ok(&stats), 1, 0.02);
        let global = estimate(Ok(&stats), 100, 0.02);
        // z_1 = 2.326347874..., z_2 = 2.680210445..., denom² = 1 + 0.25²/2.
        assert_eq!(family.sr_zero, 0.0);
        assert!((family.dsr.unwrap() - 0.996_379_356_847_580_9).abs() < 1e-14);
        assert!((global.sr_zero - 0.357_881_293_254_564_4).abs() < 1e-14);
        assert!((global.dsr.unwrap() - 0.123_252_999_273_225_8).abs() < 1e-14);
        assert!(family.dsr > global.dsr);
        assert_eq!(effective_dsr(&family, &global), global.dsr);
        assert_eq!(
            effective_dsr(&family, &estimate(Err("invalid"), 100, 0.02)),
            None
        );
    }

    #[test]
    fn return_moments_and_undefined_estimates() {
        let mut returns = [-0.02; 30];
        returns[15..].fill(0.04);
        assert_eq!(
            return_stats(&returns[..29], 252.0, 0.0).err(),
            Some("样本 bar 数不足 30")
        );
        let stats = return_stats(&returns, 252.0, 0.0).unwrap();
        assert_eq!(stats.bars, 30);
        assert!(stats.skewness.abs() < 1e-14);
        assert!((stats.kurtosis - 1.0).abs() < 1e-14);
        assert!((stats.bar_sharpe - 0.01 / (0.03 * (30.0_f64 / 29.0).sqrt())).abs() < 1e-14);
        assert!(estimate(Ok(&stats), 2, 0.01).dsr.is_some());

        assert!(return_stats(&[0.01; 30], 252.0, 0.0).is_err());
        returns[0] = f64::INFINITY;
        assert!(return_stats(&returns, 252.0, 0.0).is_err());

        let invalid = ReturnStats {
            bars: 30,
            bar_sharpe: -1.0,
            skewness: -4.0,
            kurtosis: 1.0,
        };
        let invalid = estimate(Ok(&invalid), 2, 0.01);
        assert_eq!(invalid.dsr, None);
        assert_eq!(invalid.reason.as_deref(), Some("DSR 分母非正"));
    }

    #[test]
    fn family_uses_a_positive_sample_variance_or_falls_back() {
        let (variance, source) = sharpe_variance(&[0.1, 0.5], 30);
        assert!((variance - 0.08).abs() < 1e-15);
        assert_eq!(source, DsrVarianceSource::FamilyRuns);
        for sharpes in [&[][..], &[0.1], &[0.1, 0.1, 0.1]] {
            assert_eq!(
                sharpe_variance(sharpes, 30),
                (1.0 / 29.0, DsrVarianceSource::FallbackSingleTrial)
            );
        }
        assert_eq!(
            sharpe_variance(&[], 0),
            (0.0, DsrVarianceSource::FallbackSingleTrial)
        );
    }

    #[test]
    fn strategy_params_cover_dsl_portfolio_and_weights() {
        let expression = "let w = 20; ts_mean(close, w) + ts_std(close, w)";
        let factor_literals = HashMap::from([(
            "dsl".into(),
            qb_dsl::analyze(expression).unwrap().literal_count,
        )]);
        let mut spec: StrategySpec = serde_json::from_value(json!({
            "spec_version": 2,
            "id": "test",
            "name": "Test",
            "signals": [{"factor_id":"dsl","weight": 0.8}],
            "portfolio": {
                "filters": ["let t = 0.25; close > t + t", "close > ts_mean(close, '10d')"],
                "select": {"type":"rank","long":{"type":"top_n_buffer","entry_n":2,"keep_n":4}},
                "sizing": {"type":"atr_risk","atr_window":"10d","risk_per_trade":0.02,"stop_atr":2.0},
                "budget": {"target_vol":{"annual":0.1,"window":"20","max_leverage":1.5}},
                "rebalance_config": {"schedule":{"type":"every_n_bars","n":5},"min_trade_weight":0.1}
            }
        })).unwrap();
        assert_eq!(count_strategy_params(&spec, &factor_literals), 13);
        spec.signals.push(qb_schema::SignalWeight {
            factor_id: "artifact".into(),
            weight: 0.2,
        });
        assert_eq!(count_strategy_params(&spec, &factor_literals), 15);

        let legacy: StrategySpec = serde_json::from_value(json!({
            "id": "legacy",
            "name": "Legacy",
            "portfolio": {"selection":{"type":"top_n_buffer","entry_n":3,"keep_n":5},"max_position_weight":0.3}
        })).unwrap();
        assert_eq!(count_strategy_params(&legacy, &factor_literals), 3);
        assert_eq!(
            count_subprocess_params(&BTreeMap::from([
                ("window".into(), json!([1, 2, 3])),
                ("enabled".into(), json!(true)),
            ])),
            2
        );
    }

    #[test]
    fn strategy_params_count_each_inline_rule_and_numeric_leaf_once() {
        let mut strategy = json!({
            "spec_version": 2,
            "id": "inline",
            "name": "Inline",
            "portfolio": {
                "filters": ["close > 0"],
                "sizing": {"type":"atr_risk","atr_window":"10d","risk_per_trade":0.02,"stop_atr":2},
                "budget": {"gross_max":1.0}
            }
        });
        let count = |strategy: &Value| {
            let spec = serde_json::from_value(strategy.clone()).unwrap();
            count_strategy_params(&spec, &HashMap::new())
        };
        assert_eq!(count(&strategy), 5);
        strategy["portfolio"]["select"] = json!({
            "type":"rule",
            "entry_long":{"when":"let level = 1; close > level + level and true","order":{"type":"stop","price":"ref('US:SPY', close) * 1.01"}},
            "entry_short":{"when":"close < 3","order":{"type":"limit","price":"close * 1.1"}},
            "exit_long":{"when":"pos.return < -.1","order":{"type":"stop","price":"pos.avg_price * .9"}},
            "exit_short":{"when":"pos.bars_held > 3","order":{"type":"limit","price":"pos.avg_price * .8"}}
        });
        assert_eq!(count(&strategy), 5 + 8);
        strategy["portfolio"]["overlay"] = json!([
            {"symbol":"US:SPY","when":"portfolio.drawdown > .05 and portfolio.ret(\"20d\") < 0","exposure":0.5}
        ]);
        assert_eq!(count(&strategy), 5 + 8 + 4);
        strategy["portfolio"]["scale"] = json!([
            {"when":"pos.bars_held > 3","action":{"type":"add_units","units":1,"max_units":2.5},
             "once":true,"order":{"type":"limit","price":"pos.avg_price * 1.1"}},
            {"when":"pos.mfe > .1 and not false","action":{"type":"reduce","fraction":0.5},
             "once":false,"order":{"type":"stop","price":"pos.peak_price * .96"}}
        ]);
        assert_eq!(count(&strategy), 5 + 8 + 4 + 4 + 3);
        strategy["portfolio"]["exit"] = json!([
            {"type":"signal","when":"pos.return < -.1","action":{"type":"reduce","fraction":0.25},
             "order":{"type":"stop","price":"close * .99"},"cooldown":{"type":"bars","n":2}},
            {"type":"order","when":"pos.units >= 1","action":{"type":"close"},
             "order":{"type":"stop","price":"pos.peak_price - 2 * atr(\"5d\")"},"cooldown":{"type":"bars","n":3}}
        ]);
        assert_eq!(count(&strategy), 5 + 8 + 4 + 4 + 3 + 4 + 4);
    }
}
