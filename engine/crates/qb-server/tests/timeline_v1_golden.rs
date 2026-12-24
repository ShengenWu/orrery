use chrono::{Datelike, Days, NaiveDate};
use qb_backtest::{BacktestOutput, RunContext, run_backtest_with_filters};
use qb_data::MarketPanel;
use qb_factor::evaluate_factor;
use qb_schema::{
    Direction, EquityPoint, ExecutionConfig, FillPrice, PortfolioConfig, RebalanceSchedule,
    RunMetricsBundle, RunWindow, SelectionRule, SignalWeight, StrategySpec, TradeRecord,
    WeightingScheme,
};
use serde::Serialize;
use std::collections::HashMap;

const BAR_COUNT: usize = 70;
const DIVIDEND_BAR: usize = 24;
const FILTER: &str = "cs_rank(ts_ret(close, 3)) > 0.5";

fn daily_panel(market: &str, dates: &[NaiveDate]) -> MarketPanel {
    // Four eligible names are needed for IC. The fifth is a priced, non-member benchmark.
    let symbols = ["A", "B", "C", "D", "INDEX"].map(|s| format!("{market}:{s}"));
    let mut open = Vec::new();
    let mut close = Vec::new();
    let mut dividend = Vec::new();
    let mut member = Vec::new();
    for (t, _) in dates.iter().enumerate() {
        for s in 0..symbols.len() {
            let benchmark = s == symbols.len() - 1;
            let base = if benchmark { 180.0 } else { 90.0 };
            let price = base
                + t as f64 * (s + 1) as f64 / 16.0
                + ((t * (s + 3) + s * 11) % 23) as f64 / 4.0;
            open.push(price);
            close.push(price + ((t + s * 3) % 7) as f64 / 8.0);
            dividend.push(if t == DIVIDEND_BAR && !benchmark {
                (s + 1) as f64 / 4.0
            } else {
                0.0
            });
            member.push(!benchmark && !(s == 0 && (30..35).contains(&t)));
        }
    }
    let mut panel = MarketPanel::from_prices(
        dates.iter().map(ToString::to_string).collect(),
        symbols.into(),
        open,
        close,
        dividend,
        member,
    );
    panel.market = market.into();
    panel
}

#[derive(Serialize)]
struct BacktestSnapshot<'a> {
    run_id: &'a str,
    equity_curve: &'a [EquityPoint],
    trades: &'a [TradeRecord],
    metrics: &'a RunMetricsBundle,
}

fn backtests(panel: &MarketPanel, dates: &[NaiveDate], rank: Vec<f64>) -> Vec<BacktestOutput> {
    let factors = HashMap::from([("rank".into(), rank)]);
    let gate = qb_dsl::eval(panel, FILTER).unwrap();
    let benchmark = panel.symbols.last().unwrap().clone();
    let ctx = RunContext {
        window: RunWindow {
            in_sample: [dates[6].to_string(), dates[35].to_string()],
            out_of_sample: [dates[36].to_string(), dates[65].to_string()],
        },
        benchmark,
        execution: ExecutionConfig {
            signal_lag_bars: 1,
            fill_price: FillPrice::NextOpen,
            commission_bps: 3.0,
            slippage_bps: 2.0,
            spread_bps: 1.0,
            cash_rate_annual: 0.0,
            borrow_rate_annual: None,
            boundary_rules: None,
            short_rebate_rate_annual: None,
            account: None,
            accounting: None,
            min_commission: None,
            impact: None,
            max_participation: None,
            constraints: None,
        },
        cost_sensitivity_bps: vec![],
    };
    let cases = [
        (
            "daily_top_n",
            RebalanceSchedule::Daily,
            SelectionRule::TopN { n: 2 },
            false,
        ),
        (
            "daily_filtered",
            RebalanceSchedule::Daily,
            SelectionRule::TopN { n: 2 },
            true,
        ),
        (
            "weekly_buffer",
            RebalanceSchedule::WeeklyMon,
            SelectionRule::TopNBuffer {
                entry_n: 2,
                keep_n: 3,
            },
            false,
        ),
        (
            "monthly_top_n",
            RebalanceSchedule::MonthlyFirst,
            SelectionRule::TopN { n: 2 },
            false,
        ),
    ];
    cases
        .into_iter()
        .map(|(case, rebalance, selection, filtered)| {
            let filters = if filtered {
                vec![FILTER.into()]
            } else {
                vec![]
            };
            let filter_matrices = if filtered {
                vec![gate.as_slice()]
            } else {
                vec![]
            };
            let spec = StrategySpec {
                subprocess: None,
                spec_version: None,
                timeframe: None,
                id: case.into(),
                name: case.into(),
                parent_run_id: None,
                change_note: String::new(),
                signals: vec![SignalWeight {
                    factor_id: "rank".into(),
                    weight: 1.0,
                }],
                portfolio: PortfolioConfig {
                    overlay: vec![],
                    scale: vec![],
                    exit: vec![],
                    direction: Some(Direction::LongOnly),
                    selection: Some(selection),
                    filters,
                    weighting: Some(WeightingScheme::Equal),
                    rebalance: Some(rebalance),
                    rebalance_config: None,
                    max_position_weight: 0.45,
                    allow_leverage: Some(false),
                    select: None,
                    sizing: None,
                    budget: None,
                },
                execution_overrides: Default::default(),
                created_by: "timeline-golden".into(),
            };
            let run_id = format!("timeline-{}-{case}", panel.market);
            let result = run_backtest_with_filters(
                panel,
                &factors,
                &filter_matrices,
                &spec,
                &ctx,
                &run_id,
                1,
                &|| false,
            )
            .unwrap();
            assert_eq!(result.equity_curve.len(), 60, "{run_id}");
            assert!(!result.trades.is_empty(), "{run_id}");
            assert!(
                result
                    .trades
                    .iter()
                    .all(|trade| trade.symbol != ctx.benchmark),
                "{run_id}"
            );
            assert_ne!(
                result.equity_curve.last().unwrap().benchmark_equity,
                1.0,
                "{run_id}"
            );
            for trade in &result.trades {
                let fill = NaiveDate::parse_from_str(&trade.date, "%Y-%m-%d").unwrap();
                let decision = dates.binary_search(&fill).unwrap() - 1;
                if decision == 6 {
                    continue; // The first bar in the window always triggers a rebalance.
                }
                let (cur, prev) = (dates[decision], dates[decision - 1]);
                match spec.portfolio.rebalance.as_ref().expect("v1 golden fixture sets rebalance") {
                    RebalanceSchedule::Daily => {}
                    RebalanceSchedule::WeeklyMon => assert_ne!(cur.iso_week(), prev.iso_week()),
                    RebalanceSchedule::MonthlyFirst => assert_ne!(cur.month(), prev.month()),
                }
            }
            result
        })
        .collect()
}

#[test]
fn daily_timeline_matches_v1() {
    let start = NaiveDate::from_ymd_opt(2023, 12, 18).unwrap();
    let dates: Vec<_> = (0..)
        .map(|day| start.checked_add_days(Days::new(day)).unwrap())
        .filter(|day| day.weekday().number_from_monday() <= 5)
        .take(BAR_COUNT)
        .collect();
    let labels = [dates[6].to_string(), dates[65].to_string()];
    let window = labels.each_ref().map(String::as_str);
    let non_member_date = dates[31].to_string();
    let mut cases = Vec::new();
    let mut annualized = Vec::new();
    for market in ["CN", "CRYPTO"] {
        let panel = daily_panel(market, &dates);
        let i = panel.idx(DIVIDEND_BAR - 1, 0);
        let next = panel.idx(DIVIDEND_BAR, 0);
        assert!(panel.open_to_next_open_ret[i] > panel.open[next] / panel.open[i] - 1.0);

        let temporal = qb_dsl::eval(&panel, "ts_ret(close, 3)").unwrap();
        let rank = qb_dsl::eval(&panel, "cs_rank(close)").unwrap();
        let mut market_annualized = Vec::new();
        for (kind, matrix) in [("temporal", &temporal), ("cross_sectional", &rank)] {
            let id = format!("timeline-{market}-{kind}");
            let evaluation = evaluate_factor(&panel, matrix, &id, 2, 2, window).unwrap();
            assert!(evaluation.ic_series.len() > 40, "{id}");
            assert!(
                !evaluation
                    .ic_series
                    .iter()
                    .any(|point| point.date == non_member_date)
            );
            market_annualized.push(evaluation.quantile_cagr[0]);
            cases.push(serde_json::to_string(&evaluation).unwrap());
        }

        let runs = backtests(&panel, &dates, rank);
        assert_ne!(
            runs[0].realized_weights, runs[1].realized_weights,
            "rank filter has no effect"
        );
        assert!(
            runs[2]
                .trades
                .iter()
                .any(|trade| trade.reason == "buffer_keep")
        );
        assert!(
            runs[2]
                .trades
                .iter()
                .any(|trade| trade.reason == "rebalance_exit")
        );
        assert!(
            runs[3]
                .trades
                .iter()
                .any(|trade| trade.date > dates[8].to_string())
        );
        for run in &runs {
            market_annualized.push(run.summary.metrics.full.annual_vol);
            cases.push(
                serde_json::to_string(&BacktestSnapshot {
                    run_id: &run.summary.run_id,
                    equity_curve: &run.equity_curve,
                    trades: &run.trades,
                    metrics: &run.summary.metrics,
                })
                .unwrap(),
            );
        }
        annualized.push(market_annualized);
    }
    for (cn, crypto) in annualized[0].iter().zip(&annualized[1]) {
        assert_ne!(cn, crypto, "expected market-specific annualization");
    }

    // Keep each complete JSON result on its own line for case-by-case review.
    let actual = format!("[\n{}\n]\n", cases.join(",\n"));
    let expected = include_str!("fixtures/timeline_v1_golden.json");
    if actual != expected {
        let byte = actual
            .bytes()
            .zip(expected.bytes())
            .position(|(actual, expected)| actual != expected)
            .unwrap_or(actual.len().min(expected.len()));
        let line = 1 + actual.as_bytes()[..byte]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        panic!("daily timeline differs from the v1 golden JSON at byte {byte} (line {line})");
    }
}
