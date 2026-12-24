//! Cash settlements for perpetual funding and short borrow fees.

pub fn validate_short_rebate(rate: Option<f64>) -> anyhow::Result<()> {
    anyhow::ensure!(rate.is_none_or(|r| (-1.0..=1.0).contains(&r)),
        "short_rebate_rate_annual 须为 [-1, 1] 内的有限数");
    Ok(())
}

pub(super) fn daily_rate(annual: f64, bars: f64) -> f64 {
    (1.0 + annual).powf(1.0 / bars) - 1.0
}

pub(super) fn funding_cash_flow(
    quantity: f64,
    multiplier: f64,
    rate: f64,
    open: f64,
    last_tradable: impl FnOnce() -> Option<f64>,
) -> f64 {
    if quantity == 0.0 || !rate.is_finite() || rate == 0.0 {
        return 0.0;
    }
    let Some(price) = positive_price(open).or_else(last_tradable) else {
        return 0.0;
    };
    -quantity * price * multiplier * rate
}

pub(super) fn borrow_fee(
    short_value: f64,
    annual_rate: Option<f64>,
    default_rate: f64,
    bars_per_year: f64,
) -> f64 {
    let rate = annual_rate
        .filter(|rate| rate.is_finite() && *rate >= 0.0)
        .unwrap_or(default_rate);
    if rate == 0.0 {
        return 0.0;
    }
    short_value * (rate / bars_per_year)
}

pub(super) fn positive_price(price: f64) -> Option<f64> {
    (price.is_finite() && price > 0.0).then_some(price)
}

#[cfg(test)]
mod tests {
    use crate::{BacktestOutput, RunContext, SignalTargets, run_from_weights_inner};
    use qb_data::MarketPanel;
    use qb_schema::{
        AccountConfig, Direction, ExecutionConfig, FillPrice, InstrumentInfo, PortfolioConfig,
        RebalanceSchedule, RunWindow, SelectionRule, StrategySpec, WeightingScheme,
    };

    #[test]
    fn rebate_rate_must_be_finite_and_bounded() {
        for rate in [-1.0, 0.0, 1.0] {
            assert!(super::validate_short_rebate(Some(rate)).is_ok());
        }
        for rate in [f64::NEG_INFINITY, -1.01, 1.01, f64::INFINITY, f64::NAN] {
            assert!(super::validate_short_rebate(Some(rate)).is_err());
        }
    }

    fn panel<const N: usize>(
        open: &[[f64; N]],
        close: &[[f64; N]],
        dividend: &[[f64; N]],
    ) -> MarketPanel {
        let mut panel = MarketPanel::from_prices(
            (1..=open.len())
                .map(|day| format!("2024-01-{day:02}"))
                .collect(),
            (0..N).map(|s| format!("US:S{s}")).collect(),
            open.as_flattened().to_vec(),
            close.as_flattened().to_vec(),
            dividend.as_flattened().to_vec(),
            vec![true; open.len() * N],
        );
        panel.bars_per_year_override = Some(100.0);
        panel
    }

    fn execution() -> ExecutionConfig {
        ExecutionConfig {
            signal_lag_bars: 0,
            slippage_bps: 0.0,
            spread_bps: 0.0,
            account: Some(AccountConfig {
                initial_capital: 1000.0,
                initial_margin_rate: None,
                maintenance_margin_rate: None,
            }),
            ..ExecutionConfig::preset("US")
        }
    }

    fn run<const N: usize>(
        panel: &MarketPanel,
        weights: &[[f64; N]],
        rebalance: &[bool],
        execution: ExecutionConfig,
    ) -> BacktestOutput {
        let spec = StrategySpec {
            subprocess: None,
            spec_version: None,
            timeframe: None,
            id: "financing".into(),
            name: "Financing".into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![],
            portfolio: PortfolioConfig {
                overlay: vec![],
                scale: vec![],
                exit: vec![],
                direction: Some(Direction::LongShort),
                selection: Some(SelectionRule::TopN { n: 1 }),
                filters: vec![],
                weighting: Some(WeightingScheme::Equal),
                rebalance: Some(RebalanceSchedule::Daily),
                rebalance_config: None,
                max_position_weight: 1.0,
                allow_leverage: Some(false),
                select: None,
                sizing: None,
                budget: None,
            },
            execution_overrides: Default::default(),
            created_by: "test".into(),
        };
        let context = RunContext {
            window: RunWindow {
                in_sample: [panel.bar_label(0), panel.bar_label(panel.n_dates() - 1)],
                ..Default::default()
            },
            benchmark: panel.symbols[0].clone(),
            execution,
            cost_sensitivity_bps: vec![0.0],
        };
        let instruments = panel
            .symbols
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    InstrumentInfo {
                        id: id.clone(),
                        source_id: panel.source_id.clone(),
                        start: panel.bar_label(0),
                        end: panel.bar_label(panel.n_dates() - 1),
                        name: None,
                        kind: None,
                        lot_size: None,
                        tick_size: None,
                        multiplier: Some(2.0),
                        margin_rate: None,
                        shortable: None,
                    },
                )
            })
            .collect();
        run_from_weights_inner(
            panel,
            SignalTargets::Precomputed(weights.as_flattened()),
            Some(rebalance),
            &|_, _| String::new(),
            &spec,
            &context,
            "financing",
            0,
            vec![],
            None,
            &instruments,
            &|| false,
            None,
        )
        .unwrap()
    }

    fn near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    fn cash(out: &BacktestOutput, t: usize) -> f64 {
        out.equity_curve[t].cash.unwrap()
    }

    #[test]
    fn split_and_adjusted_prices_match_in_both_ledgers_and_benchmark() {
        let prices = [[100.0], [100.0], [50.0], [55.0], [55.0]];
        let adjusted = [[50.0], [50.0], [50.0], [55.0], [55.0]];
        let mut raw = panel(&prices, &prices, &[[0.0]; 5]);
        raw.price_adjusted = false;
        raw.split_adjustments.push((2, 0, 2.0));
        let reference = panel(&adjusted, &adjusted, &[[0.0]; 5]);
        for shares in [false, true] {
            for fill in [FillPrice::NextOpen, FillPrice::NextClose, FillPrice::VwapNext] {
                let mut exec = execution();
                exec.fill_price = fill;
                if !shares { exec.account = None; }
                let simulate = |p, e| run(p, &[[0.5], [0.5], [0.5], [0.5], [0.0]],
                    &[true, false, false, false, true], e);
                let actual = simulate(&raw, exec.clone());
                let expected = simulate(&reference, exec.clone());
                for (a, b) in actual.equity_curve.iter().zip(&expected.equity_curve) {
                    near(a.equity, b.equity);
                    near(a.daily_return, b.daily_return);
                    near(a.benchmark_equity, b.benchmark_equity);
                }
                near(actual.equity_curve[1].equity, 1.0);
                near(actual.equity_curve[2].equity, 1.05);
                near(actual.trades[1].realized_pnl_pct.unwrap(), 0.1);
                if shares {
                    assert_eq!(actual.trades[0].quantity, Some(2.5));
                    assert_eq!(actual.trades[1].quantity, Some(-5.0));
                }
                exec.boundary_rules = None;
                near(simulate(&raw, exec).equity_curve[1].equity, 0.75);
            }
        }
    }

    #[test]
    fn short_proceeds_and_rebate_compound_on_both_paths() {
        let p = panel(&[[100.0]; 4], &[[100.0]; 4], &[[0.0]; 4]);
        for shares in [false, true] {
            let mut exec = execution();
            if !shares { exec.account = None; }
            exec.cash_rate_annual = 0.1;
            let simulate = |e| run(&p, &[[-0.5]; 4], &[true, false, false, false], e);
            let zero = simulate(exec.clone());
            exec.short_rebate_rate_annual = Some(0.1);
            let matched = simulate(exec.clone());
            exec.boundary_rules = None;
            exec.short_rebate_rate_annual = None;
            let legacy = simulate(exec);
            for (i, (a, b)) in matched.equity_curve.iter().zip(&legacy.equity_curve).enumerate() {
                let factor = 1.1_f64.powf((i + 1) as f64 / 100.0);
                assert!((a.equity - b.equity).abs() < 1e-12);
                assert!((a.equity - (1.5 * factor - 0.5)).abs() < 1e-12);
                assert!((zero.equity_curve[i].equity - factor).abs() < 1e-12);
                if shares {
                    assert!((cash(&zero, i) - (1000.0 * factor + 500.0)).abs() < 1e-9);
                }
            }
        }
    }

    #[test]
    fn signed_exposure_uses_the_same_weights_as_gross() {
        let p = panel(&[[100.0; 2]; 3], &[[100.0; 2]; 3], &[[0.0; 2]; 3]);
        let mut exec = execution();
        exec.account = None;
        exec.short_rebate_rate_annual = Some(0.03);
        let targets = [[0.3, -0.6], [0.6, -0.3], [0.5, 0.0]];
        let out = run(&p, &targets, &[true; 3], exec.clone());
        assert!(out.execution_limitations.is_empty());
        for (point, w) in out.equity_curve.iter().zip(out.realized_weights.chunks_exact(2)) {
            assert_eq!(point.net_exposure, Some(w[0] + w[1]));
            assert_eq!(point.gross_exposure, w[0].abs() + w[1].abs());
            assert_eq!((point.cash, point.margin_used), (None, None));
        }
        assert_eq!(out.equity_curve[0].net_exposure, Some(-0.3));
        let long = run(&p, &[[0.3, 0.0]; 3], &[true; 3], exec.clone());
        assert_eq!(long.execution_limitations, ["short_rebate_rate_annual 非零，区间内无空头仓位"]);
        exec.boundary_rules = None;
        assert!(run(&p, &targets, &[true; 3], exec).equity_curve.iter().all(|pt| pt.net_exposure.is_none()));
    }

    #[test]
    fn data_end_closes_longs_and_shorts_at_last_close_with_costs_only_once() {
        let mut prices = [[100.0]; 12];
        prices[10..].fill([f64::NAN]);
        let mut closes = prices;
        closes[9] = [101.0];
        let p = panel(&prices, &closes, &[[0.0]; 12]);
        let mut schedule = [false; 12];
        schedule[0] = true;
        for shares in [false, true] {
            for w in [0.5, -0.5] {
                let mut exec = execution();
                if !shares { exec.account = None; }
                exec.commission_bps = 3.0;
                exec.slippage_bps = 5.0;
                exec.spread_bps = 2.0;
                let out = run(&p, &[[w]; 12], &schedule, exec.clone());
                assert_eq!(out.trades.len(), 2);
                let close = &out.trades[1];
                assert_eq!(close.date, p.bar_label(10));
                assert_eq!(close.price, 101.0);
                assert_eq!(close.reason, "data_end_liquidation");
                assert_eq!(close.side, if w < 0.0 { qb_schema::TradeSide::Buy } else { qb_schema::TradeSide::Sell });
                assert_eq!(out.execution_limitations, ["1 个标的因数据结束被强平"]);
                assert_eq!(out.equity_curve[10].gross_exposure, 0.0);
                if shares {
                    assert_eq!(close.quantity, Some(-5.0 * w));
                    near(cash(&out, 10), 1000.0 - 0.5 + 10.0 * w - 0.505);
                } else {
                    near(out.equity_curve[10].daily_return, -0.0005);
                }
                exec.boundary_rules = None;
                let frozen = run(&p, &[[w]; 12], &schedule, exec.clone());
                assert_eq!(frozen.trades.len(), 1);
                assert!(frozen.equity_curve[11].gross_exposure > 0.0);
                let mut resumed = p.clone();
                resumed.close[11] = 100.0;
                resumed.open[11] = 100.0;
                exec.boundary_rules = Some(1);
                assert_eq!(run(&resumed, &[[w]; 12], &schedule, exec).trades.len(), 1);
            }
        }
    }

    #[test]
    fn funding_uses_incoming_quantity_and_open_before_adding_or_closing() {
        for (direction, rate, target) in [
            (1.0, 0.02, 0.8),
            (1.0, -0.02, 0.0),
            (-1.0, 0.02, 0.0),
            (-1.0, -0.02, -0.8),
        ] {
            let mut panel = panel(
                &[[100.0], [120.0], [120.0]],
                &[[105.0], [130.0], [125.0]],
                &[[0.0]; 3],
            );
            panel
                .extra
                .insert("funding_rate".into(), vec![rate, rate, f64::NAN]);
            let out = run(
                &panel,
                &[[direction * 0.5], [target], [target]],
                &[true, true, false],
                execution(),
            );
            let initial_qty = direction * 2.5;
            let funding = -initial_qty * 120.0 * 2.0 * rate;
            let trade = &out.trades[1];
            near(cash(&out, 0), 1000.0 - initial_qty * 100.0 * 2.0);
            near(
                cash(&out, 1),
                cash(&out, 0) + funding - trade.quantity.unwrap() * 120.0 * 2.0,
            );
            near(
                initial_qty + trade.quantity.unwrap(),
                target * (out.equity_curve[0].equity * 1000.0 + funding) / (120.0 * 2.0),
            );
            near(cash(&out, 2), cash(&out, 1));
            assert!(
                out.summary
                    .snooping_guard
                    .compliance_warnings
                    .iter()
                    .all(|warning| !warning.contains("funding_rate"))
            );
        }
    }

    #[test]
    fn funding_with_missing_open_uses_the_previous_tradable_mark() {
        let mut panel = panel(
            &[[100.0], [f64::NAN], [115.0]],
            &[[105.0], [130.0], [115.0]],
            &[[0.0]; 3],
        );
        panel
            .extra
            .insert("funding_rate".into(), vec![0.0, 0.02, 0.0]);
        let out = run(&panel, &[[0.5]; 3], &[true, false, false], execution());
        near(cash(&out, 1) - cash(&out, 0), -2.5 * 105.0 * 2.0 * 0.02);
    }

    #[test]
    fn borrow_fees_use_close_and_resolve_override_zero_invalid_and_missing_rates() {
        let mut opens = [[100.0, 50.0]; 6];
        opens[2][0] = f64::NAN;
        let mut panel = panel(
            &opens,
            &[
                [110.0, 55.0],
                [120.0, 55.0],
                [f64::NAN, 55.0],
                [130.0, 55.0],
                [100.0, 55.0],
                [100.0, 55.0],
            ],
            &[[0.0; 2]; 6],
        );
        let mut execution = execution();
        execution.borrow_rate_annual = Some(0.2);
        let weights = [
            [-0.5, 0.5],
            [-0.5, 0.5],
            [-0.5, 0.5],
            [-0.5, 0.5],
            [-0.5, 0.5],
            [0.0, 0.0],
        ];
        let schedule = [true, false, false, false, false, true];
        let constant_only = run(&panel, &weights, &schedule, execution.clone());
        let qty = 2.5;
        let annual_bars = panel.effective_bars_per_year();
        near(
            cash(&constant_only, 0),
            1000.0 - qty * 110.0 * 2.0 * 0.2 / annual_bars,
        );

        let rates = [0.1, 0.0, f64::NAN, -0.2, f64::INFINITY, 0.5];
        panel.extra.insert(
            "borrow_rate".into(),
            rates.into_iter().flat_map(|rate| [rate, 10.0]).collect(),
        );
        let out = run(&panel, &weights, &schedule, execution);
        let mut expected = 1000.0;
        for (t, (mark, rate)) in [
            (110.0, 0.1),
            (120.0, 0.0),
            (120.0, 0.2),
            (130.0, 0.2),
            (100.0, 0.2),
        ]
        .into_iter()
        .enumerate()
        {
            expected -= qty * mark * 2.0 * rate / annual_bars;
            near(cash(&out, t), expected);
        }
        near(cash(&out, 5), expected);
        assert_eq!(out.trades.len(), 4);
        assert_eq!(
            out.summary.cost_sensitivity[0].full_cagr,
            out.summary.metrics.full.cagr
        );
        assert_ne!(
            out.summary.metrics.full.cagr,
            constant_only.summary.metrics.full.cagr
        );
    }

    #[test]
    fn dividends_follow_ex_date_entitlement_for_raw_and_split_prices() {
        for price_adjusted in [false, true] {
            let mut panel = panel(
                &[[100.0], [f64::NAN], [100.0]],
                &[[100.0]; 3],
                &[[0.0], [2.0], [0.0]],
            );
            panel.price_adjusted = price_adjusted;
            for (fill, weights, ex_date_cash, ending_equity) in [
                (FillPrice::NextOpen, [[0.0], [0.5], [0.5]], 1000.0, 1.0),
                (FillPrice::NextOpen, [[0.5], [0.0], [0.0]], 510.0, 1.01),
                (FillPrice::NextOpen, [[-0.5], [0.0], [0.0]], 1490.0, 0.99),
                (FillPrice::NextClose, [[0.5], [0.0], [0.0]], 510.0, 1.01),
            ] {
                let out = run(
                    &panel,
                    &weights,
                    &[true, true, false],
                    ExecutionConfig {
                        fill_price: fill,
                        ..execution()
                    },
                );
                near(cash(&out, 0), ex_date_cash);
                near(out.equity_curve[2].equity, ending_equity);
                let ex_date_fill = out.trades.last().unwrap();
                assert_eq!(ex_date_fill.date, panel.bar_label(1));
                assert_eq!(ex_date_fill.price, 100.0);
            }
        }
    }

    #[test]
    fn funding_dividends_and_interest_compound_to_net_asset_value() {
        let mut panel = panel(
            &[[100.0], [110.0], [120.0], [115.0]],
            &[[108.0], [118.0], [112.0], [114.0]],
            &[[0.0], [2.0], [0.0], [0.0]],
        );
        panel
            .extra
            .insert("funding_rate".into(), vec![0.03, 0.01, -0.02, 0.0]);
        let mut max_error = 0.0_f64;
        for fill_price in [FillPrice::NextOpen, FillPrice::NextClose] {
            let out = run(
                &panel,
                &[[0.5]; 4],
                &[true, false, false, false],
                ExecutionConfig {
                    fill_price,
                    cash_rate_annual: 0.1,
                    ..execution()
                },
            );
            let qty = out.trades[0].quantity.unwrap();
            let interest_factor = 1.1_f64.powf(1.0 / panel.effective_bars_per_year());
            let first_cash = 500.0 * interest_factor + qty * 2.0 * 2.0;
            near(cash(&out, 0), first_cash);
            near(
                cash(&out, 1),
                (first_cash - qty * 110.0 * 2.0 * 0.01) * interest_factor,
            );
            near(
                cash(&out, 2),
                (cash(&out, 1) + qty * 120.0 * 2.0 * 0.02) * interest_factor,
            );
            let mut compounded = 1.0;
            for point in &out.equity_curve {
                compounded *= 1.0 + point.daily_return;
                max_error = max_error.max((compounded - point.equity).abs());
            }
        }
        assert!(max_error < 1e-9, "max compounding error {max_error:e}");
        println!(
            "Maximum NAV compounding error with funding, dividends and cash interest: {max_error:.12e}"
        );
    }

    #[test]
    fn borrowing_can_trigger_liquidation_and_funding_precedes_the_forced_fill() {
        let mut panel = panel(&[[100.0]; 3], &[[100.0]; 3], &[[0.0]; 3]);
        panel
            .extra
            .insert("borrow_rate".into(), vec![180.0, 0.0, 0.0]);
        panel
            .extra
            .insert("funding_rate".into(), vec![0.0, 0.01, 0.0]);
        let out = run(
            &panel,
            &[[-0.5], [0.8], [0.8]],
            &[true, true, false],
            execution(),
        );
        near(out.equity_curve[0].equity, 0.1);
        assert_eq!(out.trades.len(), 2);
        assert_eq!(out.trades[1].reason, "liquidation");
        near(out.trades[1].quantity.unwrap(), 1.5);
        near(cash(&out, 1), 600.0 + 5.0 - 1.5 * 100.0 * 2.0);
    }

    #[test]
    fn bankruptcy_stops_funding_borrow_and_dividends() {
        let mut panel = panel(&[[100.0]; 3], &[[100.0]; 3], &[[0.0], [5.0], [6.0]]);
        panel
            .extra
            .insert("funding_rate".into(), vec![0.0, 0.5, -0.5]);
        panel.extra.insert("borrow_rate".into(), vec![200.0; 3]);
        let out = run(&panel, &[[-0.5], [-0.7], [-0.5]], &[true; 3], execution());
        assert_eq!(out.trades.len(), 2);
        assert_eq!(out.trades[1].reason, "liquidation");
        near(cash(&out, 0), 500.0);
        near(cash(&out, 1), 0.0);
        near(cash(&out, 2), 0.0);
        assert!(out.equity_curve.iter().all(|point| point.equity == 0.0));
        assert!(
            out.summary
                .snooping_guard
                .compliance_warnings
                .iter()
                .any(|warning| warning.contains("穿仓"))
        );
    }

    #[test]
    fn absent_financing_inputs_preserve_both_paths_and_panel_rates_do_not_affect_weight_path() {
        let mut panel = panel(
            &[[100.0], [110.0], [120.0]],
            &[[100.0], [110.0], [120.0]],
            &[[0.0]; 3],
        );
        let weights = [[0.5]; 3];
        let schedule = [true, false, false];
        let ledger = run(&panel, &weights, &schedule, execution());
        let legacy_execution = ExecutionConfig {
            account: None,
            ..execution()
        };
        let legacy = run(&panel, &weights, &schedule, legacy_execution.clone());
        panel.extra.insert("funding_rate".into(), vec![1.0; 3]);
        panel.extra.insert("borrow_rate".into(), vec![1000.0; 3]);
        let legacy_with_rates = run(&panel, &weights, &schedule, legacy_execution);
        for (t, expected) in [1.05, 1.1, 1.1].into_iter().enumerate() {
            near(ledger.equity_curve[t].equity, expected);
            near(cash(&ledger, t), 500.0);
            near(legacy.equity_curve[t].equity, expected);
            assert_eq!(
                legacy.equity_curve[t].equity,
                legacy_with_rates.equity_curve[t].equity
            );
            assert!(legacy_with_rates.equity_curve[t].cash.is_none());
        }
    }
}
