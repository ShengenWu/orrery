//! Resolve each symbol's next order from its settled close-time position.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow, ensure};
use qb_schema::{RuleClause, RuleOrderSpec, RuleTimeInForce, SelectSpec, TradeSide};

use crate::budget::apply_new_entry_limits;
use crate::orders::{OrderBook, OrderKind, OrderSpec, POSITION_TOLERANCE, TimeInForce};
use crate::resolve::ResolvedBudget;
use crate::sizing::{Sizing, SizingContext, SizingWarnings, assign_weights};

/// Precomputed [T × N] matrices keyed by each rule's `when` or `price` expression.
pub type RuleMatrices<'a> = HashMap<String, &'a [f64]>;

#[derive(Clone, Copy)]
enum RuleOrder<'a> {
    Market,
    Stop(&'a [f64], TimeInForce),
    Limit(&'a [f64], TimeInForce),
}

#[derive(Clone, Copy)]
struct Clause<'a> {
    when: &'a [f64],
    order: RuleOrder<'a>,
}

impl Clause<'_> {
    fn matches(self, i: usize) -> bool {
        positive(self.when[i])
    }

    fn order_at(
        self,
        i: usize,
        warnings: Option<&mut RuleWarnings>,
    ) -> Option<(OrderKind, TimeInForce)> {
        let (kind, tif, price) = match self.order {
            RuleOrder::Market => return Some((OrderKind::Market, TimeInForce::NextBar)),
            RuleOrder::Stop(values, tif) => (
                OrderKind::Stop {
                    stop_price: values[i],
                },
                tif,
                values[i],
            ),
            RuleOrder::Limit(values, tif) => (
                OrderKind::Limit {
                    limit_price: values[i],
                },
                tif,
                values[i],
            ),
        };
        if positive(price) {
            Some((kind, tif))
        } else {
            if let Some(warnings) = warnings {
                warnings.invalid_price = true;
            }
            None
        }
    }
}

pub(super) struct RuleOrders<'a> {
    entry_long: Option<Clause<'a>>,
    entry_short: Option<Clause<'a>>,
    exit_long: Option<Clause<'a>>,
    exit_short: Option<Clause<'a>>,
    filters: &'a [&'a [f64]],
    sizing: SizingContext<'a>,
    budget: &'a ResolvedBudget,
}

pub(super) struct RuleAccount<'a> {
    pub quantities: &'a [f64],
    pub weights: &'a mut [f64],
    pub multipliers: &'a [f64],
    pub equity: f64,
}

#[derive(Default)]
pub(super) struct RuleWarnings {
    dual_entry: bool,
    invalid_price: bool,
    missing_fixed_weight: bool,
    unreachable_budget: bool,
    sizing_flags: u8,
}

impl RuleWarnings {
    pub fn append_to(self, warnings: &mut Vec<String>) {
        warnings.extend(SizingWarnings::from_flags(self.sizing_flags).messages());
        for (occurred, message) in [
            (
                self.dual_entry,
                "flat_dual_entry: select.rule skipped simultaneous long and short entries",
            ),
            (
                self.invalid_price,
                "select.rule skipped orders with an invalid stop or limit price",
            ),
            (
                self.missing_fixed_weight,
                "select.rule skipped entries with a missing or zero fixed weight",
            ),
            (
                self.unreachable_budget,
                "budget net exposure bound could not be reached by reducing new entries",
            ),
        ] {
            if occurred {
                warnings.push(message.into());
            }
        }
    }
}

struct Entry {
    symbol: usize,
    side: TradeSide,
    order: (OrderKind, TimeInForce),
    parent: Option<usize>,
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn time_in_force(tif: Option<RuleTimeInForce>) -> TimeInForce {
    match tif.unwrap_or_default() {
        RuleTimeInForce::NextBar => TimeInForce::NextBar,
        RuleTimeInForce::Gtc => TimeInForce::Gtc,
    }
}

fn order(
    t: usize,
    s: usize,
    side: TradeSide,
    quantity: f64,
    (kind, tif): (OrderKind, TimeInForce),
    reason: &str,
) -> OrderSpec {
    OrderSpec {
        id: format!("{reason}:{t}:{s}"),
        symbol_idx: s,
        side,
        quantity,
        reduce_only: false,
        kind,
        tif,
        oco_group: None,
        attached_stop: None,
        on_full_close: None,
        reason: reason.into(),
    }
}

impl<'a> RuleOrders<'a> {
    pub fn new(
        select: Option<&SelectSpec>,
        matrices: &RuleMatrices<'a>,
        filters: &'a [&'a [f64]],
        sizing: SizingContext<'a>,
        budget: &'a ResolvedBudget,
    ) -> Result<Option<Self>> {
        let Some(SelectSpec::Rule {
            entry_long,
            entry_short,
            exit_long,
            exit_short,
        }) = select
        else {
            ensure!(
                matrices.is_empty(),
                "rule matrices require portfolio.select rule"
            );
            return Ok(None);
        };
        let total = sizing.panel.n_dates() * sizing.panel.n_symbols();
        let matrix = |expr: &str| {
            let values = matrices
                .get(expr)
                .copied()
                .ok_or_else(|| anyhow!("missing select.rule matrix for '{expr}'"))?;
            ensure!(
                values.len() == total,
                "select.rule matrix for '{expr}' has length {}; expected {total}",
                values.len()
            );
            Ok(values)
        };
        let compile = |clause: &Option<RuleClause>| -> Result<Option<Clause<'a>>> {
            let Some(clause) = clause else {
                return Ok(None);
            };
            Ok(Some(Clause {
                when: matrix(&clause.when)?,
                order: match &clause.order {
                    None | Some(RuleOrderSpec::Market) => RuleOrder::Market,
                    Some(RuleOrderSpec::Stop { price, tif }) => {
                        RuleOrder::Stop(matrix(price)?, time_in_force(*tif))
                    }
                    Some(RuleOrderSpec::Limit { price, tif }) => {
                        RuleOrder::Limit(matrix(price)?, time_in_force(*tif))
                    }
                },
            }))
        };
        Ok(Some(Self {
            entry_long: compile(entry_long)?,
            entry_short: compile(entry_short)?,
            exit_long: compile(exit_long)?,
            exit_short: compile(exit_short)?,
            filters,
            sizing,
            budget,
        }))
    }

    pub fn submit(
        &self,
        t: usize,
        account: RuleAccount<'_>,
        book: &mut OrderBook,
        mut warnings: Option<&mut RuleWarnings>,
    ) -> Result<()> {
        let panel = self.sizing.panel;
        let mut exits = Vec::new();
        let mut entries = Vec::new();
        for (s, &qty) in account.quantities.iter().enumerate() {
            let i = panel.idx(t, s);
            let can_enter = panel.is_member(t, s)
                && positive(panel.close[i])
                && self.filters.iter().all(|values| positive(values[i]));
            let long = self.entry_long.filter(|clause| clause.matches(i));
            let short = self.entry_short.filter(|clause| clause.matches(i));
            let (exit, entry, side) = if qty > POSITION_TOLERANCE {
                (self.exit_long, short, TradeSide::Sell)
            } else if qty < -POSITION_TOLERANCE {
                (self.exit_short, long, TradeSide::Buy)
            } else {
                if !can_enter {
                    continue;
                }
                match (long, short) {
                    (Some(_), Some(_)) => {
                        if let Some(warnings) = warnings.as_deref_mut() {
                            warnings.dual_entry = true;
                        }
                        continue;
                    }
                    (Some(_), None) => (None, long, TradeSide::Buy),
                    (None, Some(_)) => (None, short, TradeSide::Sell),
                    (None, None) => continue,
                }
            };
            if book.has_pending(s, side) {
                continue;
            }
            let parent = if qty.abs() > POSITION_TOLERANCE {
                let Some(exit) = exit.filter(|clause| clause.matches(i)) else {
                    continue;
                };
                let Some(kind) = exit.order_at(i, warnings.as_deref_mut()) else {
                    continue;
                };
                let index = exits.len();
                exits.push(OrderSpec {
                    reduce_only: true,
                    ..order(t, s, side, qty.abs(), kind, "rule_exit")
                });
                account.weights[s] = 0.0;
                Some(index)
            } else {
                None
            };
            if can_enter
                && let Some(kind) =
                    entry.and_then(|clause| clause.order_at(i, warnings.as_deref_mut()))
            {
                entries.push(Entry {
                    symbol: s,
                    side,
                    order: kind,
                    parent,
                });
            }
        }

        let mut fresh_orders = Vec::new();
        if !entries.is_empty() {
            let sizing_warnings = warnings.as_ref().map(|_| SizingWarnings::default());
            let sizing = SizingContext {
                warnings: sizing_warnings.as_ref(),
                ..self.sizing
            };
            let mut new_weights = vec![0.0; panel.n_symbols()];
            let mut overflow = BTreeMap::new();
            for entry in &entries {
                let s = entry.symbol;
                let sign = if entry.side == TradeSide::Buy {
                    1.0
                } else {
                    -1.0
                };
                if let Sizing::Fixed { weights } = sizing.sizing {
                    let weight = weights.get(&panel.symbols[s]).copied().unwrap_or(0.0);
                    new_weights[s] = sign * weight.abs();
                    if weight == 0.0
                        && let Some(warnings) = warnings.as_deref_mut()
                    {
                        warnings.missing_fixed_weight = true;
                    }
                } else {
                    // A one-symbol selection sizes each entry independently.
                    assign_weights(
                        &[(s, 0.0, 0)],
                        sign,
                        1.0,
                        1.0,
                        sizing,
                        t,
                        &mut new_weights,
                        &mut overflow,
                    );
                }
            }
            let unreachable = apply_new_entry_limits(
                panel,
                t,
                self.budget,
                account.weights,
                &mut new_weights,
                &overflow,
            );
            if let Some(warnings) = warnings {
                warnings.unreachable_budget |= unreachable;
                warnings.sizing_flags |= sizing_warnings.as_ref().map_or(0, SizingWarnings::take);
            }
            for entry in entries {
                let s = entry.symbol;
                let close = panel.close[panel.idx(t, s)];
                let qty = new_weights[s].abs() * account.equity / (close * account.multipliers[s]);
                if !qty.is_finite() || qty <= POSITION_TOLERANCE {
                    continue;
                }
                let entry_order = order(t, s, entry.side, qty, entry.order, "entry_rule");
                if let Some(parent) = entry.parent {
                    exits[parent].on_full_close = Some(Box::new(entry_order));
                } else {
                    fresh_orders.push(entry_order);
                }
            }
        }
        for order in exits.into_iter().chain(fresh_orders) {
            book.submit(order)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{account_context, spec_top1};
    use crate::{BacktestOutput, RunContext, resolve_strategy, run_resolved_strategy_with_rules};
    use chrono::{Days, NaiveDate};
    use qb_data::MarketPanel;
    use qb_schema::{
        BudgetSpec, InstrumentInfo, MarketConstraints, SizingSpec, StrategySpec, Timeframe,
        TradeRecord,
    };

    const QUIET: [f64; 4] = [100.0, 100.0, 100.0, 100.0];

    fn panel<const N: usize>(bars: &[[[f64; 4]; N]]) -> MarketPanel {
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let dates = (0..bars.len())
            .map(|t| (start + Days::new(t as u64)).to_string())
            .collect();
        let symbols = (0..N)
            .map(|s| format!("US:{}", (b'A' + s as u8) as char))
            .collect();
        let column = |col: usize| bars.iter().flatten().map(|bar| bar[col]).collect();
        let mut panel = MarketPanel::from_prices(
            dates,
            symbols,
            column(0),
            column(3),
            vec![0.0; bars.len() * N],
            vec![true; bars.len() * N],
        );
        panel.high = column(1);
        panel.low = column(2);
        panel
    }

    fn clause(when: &str, order: Option<RuleOrderSpec>) -> Option<RuleClause> {
        Some(RuleClause {
            when: when.into(),
            order,
        })
    }

    fn spec(
        sizing: SizingSpec,
        [entry_long, entry_short, exit_long, exit_short]: [Option<RuleClause>; 4],
    ) -> StrategySpec {
        let mut spec = spec_top1("select-rule");
        spec.spec_version = Some(2);
        spec.signals.clear();
        spec.portfolio.direction = None;
        spec.portfolio.selection = None;
        spec.portfolio.weighting = None;
        spec.portfolio.rebalance = None;
        spec.portfolio.allow_leverage = None;
        spec.portfolio.sizing = Some(sizing);
        spec.portfolio.select = Some(SelectSpec::Rule {
            entry_long,
            entry_short,
            exit_long,
            exit_short,
        });
        spec
    }

    fn fixed(weights: &[(&str, f64)]) -> SizingSpec {
        SizingSpec::Fixed {
            weights: weights
                .iter()
                .map(|&(symbol, weight)| (symbol.into(), weight))
                .collect(),
        }
    }

    fn run(
        panel: &MarketPanel,
        spec: &StrategySpec,
        ctx: &RunContext,
        rules: &[(&str, &[f64])],
        filters: &[&[f64]],
        instruments: &HashMap<String, InstrumentInfo>,
    ) -> BacktestOutput {
        let strategy =
            resolve_strategy(spec, ctx.execution.clone(), &panel.market, panel.timeframe).unwrap();
        let matrices = rules
            .iter()
            .map(|&(expression, values)| (expression.into(), values))
            .collect();
        run_resolved_strategy_with_rules(
            panel,
            &HashMap::<String, &[f64]>::new(),
            filters,
            &matrices,
            &strategy,
            ctx,
            instruments,
            "select-rule",
            0,
            &|| false,
        )
        .unwrap()
    }

    fn assert_fill(
        trade: &TradeRecord,
        date: &str,
        symbol: &str,
        side: TradeSide,
        qty: f64,
        price: f64,
        reason: &str,
    ) {
        assert_eq!(
            (
                trade.date.as_str(),
                trade.symbol.as_str(),
                trade.side,
                trade.reason.as_str()
            ),
            (date, symbol, side, reason)
        );
        assert!(
            (trade.quantity.unwrap() - qty).abs() < 1e-9,
            "{trade:?}, expected qty {qty}"
        );
        assert!(
            (trade.price - price).abs() < 1e-9,
            "{trade:?}, expected price {price}"
        );
    }

    #[test]
    fn rule_reduce_only_limits_follow_actual_positions_after_margin_liquidation() {
        for (entry_side, capital, adverse, limit) in [
            (TradeSide::Buy, 6500.0, 50.0, 110.0_f64),
            (TradeSide::Sell, 6250.0, 125.0, 90.0),
        ] {
            let panel = panel(&[
                [QUIET],
                [QUIET],
                [[adverse; 4]],
                [[adverse; 4]],
                [[adverse, limit.max(adverse), limit.min(adverse), limit]],
                [[limit; 4]],
            ]);
            let mut ctx = account_context(&panel);
            let account = ctx.execution.account.as_mut().unwrap();
            account.initial_capital = capital;
            account.initial_margin_rate = Some(0.5);
            account.maintenance_margin_rate = Some(0.4);

            let entry = clause("enter", None);
            let exit = clause(
                "exit",
                Some(RuleOrderSpec::Limit {
                    price: "limit".into(),
                    tif: Some(RuleTimeInForce::Gtc),
                }),
            );
            let (clauses, exit_side, sign) = match entry_side {
                TradeSide::Buy => ([entry, None, exit, None], TradeSide::Sell, 1.0),
                TradeSide::Sell => ([None, entry, None, exit], TradeSide::Buy, -1.0),
            };
            let mut spec = spec(fixed(&[("US:A", 10_000.0 / capital)]), clauses);
            spec.portfolio.budget = Some(BudgetSpec {
                gross_max: Some(2.0),
                ..BudgetSpec::default()
            });
            let out = run(
                &panel,
                &spec,
                &ctx,
                &[
                    ("enter", &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                    ("exit", &[0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
                    ("limit", &[limit; 6]),
                ],
                &[],
                &HashMap::new(),
            );

            // After the adverse move, equity / initial margin is exactly 0.6
            // on either side. The liquidation settles before the GTC limit touches.
            let [entry, liquidation, exit] = out.trades.as_slice() else {
                panic!("{:?}", out.trades)
            };
            assert_fill(
                entry,
                "2024-01-02",
                "US:A",
                entry_side,
                100.0 * sign,
                100.0,
                "entry_rule",
            );
            assert_fill(
                liquidation,
                "2024-01-04",
                "US:A",
                exit_side,
                -40.0 * sign,
                adverse,
                "liquidation",
            );
            assert_fill(
                exit,
                "2024-01-05",
                "US:A",
                exit_side,
                -60.0 * sign,
                limit,
                "rule_exit",
            );
            assert_eq!(exit.weight_after, 0.0);
            assert_eq!(&out.realized_weights[4..], &[0.0, 0.0]);
        }
    }

    #[test]
    fn rule_reduce_only_gtc_expires_after_bankruptcy_liquidates_entire_position() {
        let panel = panel(&[
            [QUIET],
            [QUIET],
            [[35.0; 4]],
            [[35.0; 4]],
            [[35.0, 110.0, 35.0, 110.0]],
        ]);
        let mut ctx = account_context(&panel);
        ctx.execution.account.as_mut().unwrap().initial_capital = 6500.0;
        let mut spec = spec(
            fixed(&[("US:A", 10_000.0 / 6500.0)]),
            [
                clause("enter", None),
                None,
                clause(
                    "exit",
                    Some(RuleOrderSpec::Limit {
                        price: "limit".into(),
                        tif: Some(RuleTimeInForce::Gtc),
                    }),
                ),
                None,
            ],
        );
        spec.portfolio.budget = Some(BudgetSpec {
            gross_max: Some(2.0),
            ..BudgetSpec::default()
        });
        let out = run(
            &panel,
            &spec,
            &ctx,
            &[
                ("enter", &[1.0, 0.0, 0.0, 0.0, 0.0]),
                ("exit", &[0.0, 1.0, 0.0, 0.0, 0.0]),
                ("limit", &[110.0; 5]),
            ],
            &[],
            &HashMap::new(),
        );
        let [entry, liquidation] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_fill(
            entry,
            "2024-01-02",
            "US:A",
            TradeSide::Buy,
            100.0,
            100.0,
            "entry_rule",
        );
        assert_fill(
            liquidation,
            "2024-01-04",
            "US:A",
            TradeSide::Sell,
            -100.0,
            35.0,
            "liquidation",
        );
        assert_eq!(&out.realized_weights[3..], &[0.0, 0.0]);
    }

    #[test]
    fn rule_turtle_sixty_bars_matches_hand_calculated_fills() {
        const BREAKOUT: &str = "close > ts_max(high, 20)[1]";
        const STOP: &str = "ts_max(high, 20)";
        const EXIT: &str = "close < ts_min(low, 10)[1]";
        const FILLS: [(&str, &str, TradeSide, f64, f64, &str); 4] = [
            (
                "2024-01-22",
                "US:A",
                TradeSide::Buy,
                100.0,
                108.0,
                "entry_rule",
            ),
            (
                "2024-01-22",
                "US:B",
                TradeSide::Buy,
                50.0,
                54.0,
                "entry_rule",
            ),
            (
                "2024-01-24",
                "US:B",
                TradeSide::Sell,
                -50.0,
                46.0,
                "rule_exit",
            ),
            (
                "2024-02-11",
                "US:A",
                TradeSide::Sell,
                -100.0,
                102.0,
                "rule_exit",
            ),
        ];

        let mut bars = [[[100.0, 102.0, 98.0, 100.0], [50.0, 52.0, 48.0, 50.0]]; 60];
        bars[20] = [[100.0, 104.0, 100.0, 103.0], [50.0, 54.0, 50.0, 53.0]];
        bars[21] = [[108.0, 109.0, 107.0, 108.0], [54.0, 55.0, 53.0, 54.0]];
        for bar in &mut bars[22..40] {
            bar[0] = [108.0, 110.0, 106.0, 108.0];
        }
        bars[40][0] = [108.0, 109.0, 102.0, 103.0];
        for bar in &mut bars[41..] {
            bar[0] = [102.0, 105.0, 101.0, 103.0];
        }
        bars[22][1] = [51.0, 53.0, 46.0, 47.0];
        for bar in &mut bars[23..] {
            bar[1] = [46.0, 49.0, 45.0, 47.0];
        }

        // Bars 0–19 seed ATR at 4 for both symbols. Bar 20 also has TR 4,
        // so (19 × 4 + 4) / 20 = 4. Both closes (103 and 53) exceed the prior
        // 20 highs (102 and 52). With equity 80,000, the risk allotment is 800
        // and the stop distance is 8. Multipliers 1 and 2 yield 100 and 50 units.
        // On bar 21 the stops are 104 and 54. A gaps to 108, B opens at 54.
        // A's close clears another high on bar 21 while A is already long.
        // B closes at 47 on bar 22, below the prior ten-bar low of 48, and
        // exits at the bar 23 open of 46. A closes at 103 on bar 40, below
        // the prior ten lows of 106, and exits at the bar 41 open of 102.
        // These are the input signals at the rule engine's matrix boundary.
        let mut breakout = [0.0; 120];
        breakout[40..43].fill(1.0);
        let mut stops = [f64::NAN; 120];
        stops[40..43].copy_from_slice(&[104.0, 54.0, 109.0]);
        let mut exit = [0.0; 120];
        exit[45] = 1.0;
        exit[80] = 1.0;

        let panel = panel(&bars);
        let mut ctx = account_context(&panel);
        ctx.execution.account.as_mut().unwrap().initial_capital = 80_000.0;
        let spec = spec(
            SizingSpec::AtrRisk {
                risk_per_trade: 0.01,
                atr_window: "20".into(),
                stop_atr: 2.0,
            },
            [
                clause(
                    BREAKOUT,
                    Some(RuleOrderSpec::Stop {
                        price: STOP.into(),
                        tif: None,
                    }),
                ),
                None,
                clause(EXIT, None),
                None,
            ],
        );
        let instruments = HashMap::from([(
            "US:B".into(),
            InstrumentInfo {
                id: "US:B".into(),
                source_id: "synthetic".into(),
                start: "2024-01-01".into(),
                end: "2024-02-29".into(),
                name: None,
                kind: None,
                multiplier: Some(2.0),
                lot_size: None,
                tick_size: None,
                margin_rate: None,
                shortable: None,
            },
        )]);
        let out = run(
            &panel,
            &spec,
            &ctx,
            &[(BREAKOUT, &breakout), (STOP, &stops), (EXIT, &exit)],
            &[],
            &instruments,
        );
        assert!(out.composite_signal.iter().all(|value| value.is_nan()));
        assert_eq!(out.trades.len(), FILLS.len(), "{:?}", out.trades);
        for (trade, (date, symbol, side, qty, price, reason)) in out.trades.iter().zip(FILLS) {
            assert_fill(trade, date, symbol, side, qty, price, reason);
        }
    }

    #[test]
    fn rule_state_dual_flat_entry_warns_once_even_with_cost_grid() {
        let panel = panel(&[[QUIET]; 5]);
        let mut ctx = account_context(&panel);
        ctx.cost_sensitivity_bps = vec![0.0, 20.0, 50.0];
        let spec = spec(
            fixed(&[("US:A", 0.4)]),
            [clause("both", None), clause("both", None), None, None],
        );
        let out = run(
            &panel,
            &spec,
            &ctx,
            &[("both", &[1.0; 5])],
            &[],
            &HashMap::new(),
        );
        assert!(out.trades.is_empty());
        assert_eq!(out.summary.cost_sensitivity.len(), 3);
        assert_eq!(
            out.summary
                .snooping_guard
                .compliance_warnings
                .iter()
                .filter(|w| w.contains("flat_dual_entry"))
                .count(),
            1
        );
    }

    #[test]
    fn rule_state_gtc_uses_the_original_price_and_next_bar_can_resubmit() {
        let panel = panel(&[
            [QUIET],
            [QUIET],
            [[100.0, 105.0, 98.0, 100.0]],
            [QUIET],
            [[112.0, 114.0, 111.0, 112.0]],
        ]);
        for (tif, date, price) in [
            (RuleTimeInForce::Gtc, "2024-01-05", 112.0),
            (RuleTimeInForce::NextBar, "2024-01-03", 104.0),
        ] {
            let entry = clause(
                "enter",
                Some(RuleOrderSpec::Stop {
                    price: "trigger".into(),
                    tif: Some(tif),
                }),
            );
            let spec = spec(fixed(&[("US:A", -0.2)]), [entry, None, None, None]);
            let out = run(
                &panel,
                &spec,
                &account_context(&panel),
                &[
                    ("enter", &[1.0; 5]),
                    ("trigger", &[110.0, 104.0, 100.0, 100.0, 100.0]),
                ],
                &[],
                &HashMap::new(),
            );
            let [trade] = out.trades.as_slice() else {
                panic!("{:?}", out.trades)
            };
            assert_fill(
                trade,
                date,
                "US:A",
                TradeSide::Buy,
                2.0,
                price,
                "entry_rule",
            );
        }
    }

    #[test]
    fn rule_state_limit_uses_decision_bar_and_invalid_prices_warn_once() {
        let panel = panel(&[
            [QUIET],
            [QUIET],
            [QUIET],
            [[105.0, 108.0, 96.0, 106.0]],
            [QUIET],
        ]);
        let entry = clause(
            "enter",
            Some(RuleOrderSpec::Limit {
                price: "trigger".into(),
                tif: None,
            }),
        );
        let spec = spec(fixed(&[("US:A", 0.25)]), [entry, None, None, None]);
        let out = run(
            &panel,
            &spec,
            &account_context(&panel),
            &[
                ("enter", &[1.0; 5]),
                ("trigger", &[f64::NAN, 0.0, 97.0, 1.0, -1.0]),
            ],
            &[],
            &HashMap::new(),
        );
        let [trade] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_fill(
            trade,
            "2024-01-04",
            "US:A",
            TradeSide::Buy,
            2.5,
            97.0,
            "entry_rule",
        );
        assert_eq!(
            out.summary
                .snooping_guard
                .compliance_warnings
                .iter()
                .filter(|w| w.contains("invalid stop or limit price"))
                .count(),
            1
        );
    }

    #[test]
    fn rule_state_reverses_both_ways_after_the_market_exit() {
        let panel = panel(&[
            [QUIET],
            [QUIET],
            [[100.0, 106.0, 94.0, 100.0]],
            [[100.0, 106.0, 94.0, 100.0]],
            [QUIET],
        ]);
        let spec = spec(
            fixed(&[("US:A", -0.4)]),
            [
                clause(
                    "long",
                    Some(RuleOrderSpec::Stop {
                        price: "long_stop".into(),
                        tif: None,
                    }),
                ),
                clause(
                    "short",
                    Some(RuleOrderSpec::Stop {
                        price: "short_stop".into(),
                        tif: None,
                    }),
                ),
                clause("exit_long", None),
                clause("exit_short", None),
            ],
        );
        let mut ctx = account_context(&panel);
        ctx.cost_sensitivity_bps = vec![0.0, 100.0];
        let out = run(
            &panel,
            &spec,
            &ctx,
            &[
                ("long", &[1.0, 0.0, 1.0, 0.0, 0.0]),
                ("short", &[0.0, 1.0, 0.0, 0.0, 0.0]),
                ("exit_long", &[0.0, 1.0, 0.0, 0.0, 0.0]),
                ("exit_short", &[0.0, 0.0, 1.0, 0.0, 0.0]),
                ("long_stop", &[100.0, 0.0, 105.0, 0.0, 0.0]),
                ("short_stop", &[95.0; 5]),
            ],
            &[],
            &HashMap::new(),
        );
        let [buy, exit_long, short, exit_short, long] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_fill(
            buy,
            "2024-01-02",
            "US:A",
            TradeSide::Buy,
            4.0,
            100.0,
            "entry_rule",
        );
        assert_fill(
            exit_long,
            "2024-01-03",
            "US:A",
            TradeSide::Sell,
            -4.0,
            100.0,
            "rule_exit",
        );
        assert_fill(
            short,
            "2024-01-03",
            "US:A",
            TradeSide::Sell,
            -4.0,
            95.0,
            "entry_rule",
        );
        assert_fill(
            exit_short,
            "2024-01-04",
            "US:A",
            TradeSide::Buy,
            4.0,
            100.0,
            "rule_exit",
        );
        assert_fill(
            long,
            "2024-01-04",
            "US:A",
            TradeSide::Buy,
            3.92,
            105.0,
            "entry_rule",
        );
        assert_eq!(exit_long.weight_after, 0.0);
        assert_eq!(exit_short.weight_after, 0.0);
        let [base, cost] = out.summary.cost_sensitivity.as_slice() else {
            panic!("missing cost grid")
        };
        assert!(cost.full_cagr < base.full_cagr);
    }

    #[test]
    fn rule_state_exits_ignore_membership_and_filters_on_both_sides() {
        let mut panel = panel(&[[QUIET; 2]; 4]);
        panel.member[2] = false;
        let mut spec = spec(
            fixed(&[("US:A", 0.3), ("US:B", 0.2)]),
            [
                clause("long", None),
                clause("short", None),
                clause("exit", None),
                clause("exit", None),
            ],
        );
        spec.portfolio.filters.push("filter".into());
        let out = run(
            &panel,
            &spec,
            &account_context(&panel),
            &[
                ("long", &[1.0, 0.0, 0.0, 1.0, f64::INFINITY, 0.0, 0.0, 0.0]),
                ("short", &[0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                ("exit", &[0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            ],
            &[&[1.0, 1.0, 1.0, f64::NAN, 1.0, 1.0, 1.0, 1.0]],
            &HashMap::new(),
        );
        let [_, _, sell, cover] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_fill(
            sell,
            "2024-01-03",
            "US:A",
            TradeSide::Sell,
            -3.0,
            100.0,
            "rule_exit",
        );
        assert_fill(
            cover,
            "2024-01-03",
            "US:B",
            TradeSide::Buy,
            2.0,
            100.0,
            "rule_exit",
        );
    }

    #[test]
    fn rule_state_reversal_is_discarded_after_locked_or_partial_exit() {
        for cap in ["T+1", "limit down", "participation"] {
            let mut panel = panel(&[[QUIET]; 5]);
            let mut constraints = MarketConstraints {
                preset: false,
                limit_pct: None,
                t_plus_one: None,
                lot_size: None,
                min_notional: None,
            };
            match cap {
                "T+1" => {
                    panel.timeframe = Timeframe::H4;
                    panel.bars[2] = panel.bars[1] + 4 * 3_600_000;
                    for (end, &start) in panel.bar_ends.iter_mut().zip(&panel.bars) {
                        *end = start + 4 * 3_600_000;
                    }
                    panel.bar_to_idx = panel.bars.iter().copied().zip(0..).collect();
                    constraints.t_plus_one = Some(true);
                }
                "limit down" => {
                    panel.extra.insert("limit_down".into(), vec![90.0; 5]);
                    panel.open[2] = 90.0;
                    panel.close[2] = 90.0;
                    panel.high[2] = 90.0;
                    panel.low[2] = 90.0;
                }
                "participation" => {
                    panel.extra.insert(
                        "amount".into(),
                        vec![10_000.0, 10_000.0, 200.0, 10_000.0, 10_000.0],
                    );
                }
                _ => unreachable!(),
            }
            let mut ctx = account_context(&panel);
            ctx.execution.constraints = Some(constraints);
            ctx.execution.max_participation = (cap == "participation").then_some(0.5);
            let spec = spec(
                fixed(&[("US:A", 0.4)]),
                [
                    clause("long", None),
                    clause("reverse", None),
                    clause("exit", None),
                    None,
                ],
            );
            let out = run(
                &panel,
                &spec,
                &ctx,
                &[
                    ("long", &[1.0, 0.0, 0.0, 0.0, 0.0]),
                    ("reverse", &[0.0, 1.0, 0.0, 0.0, 0.0]),
                    ("exit", &[0.0, 1.0, 1.0, 0.0, 0.0]),
                ],
                &[],
                &HashMap::new(),
            );
            assert_fill(
                &out.trades[0],
                &panel.bar_label(1),
                "US:A",
                TradeSide::Buy,
                4.0,
                100.0,
                "entry_rule",
            );
            assert!(out.realized_weights[2] > 0.0, "{cap}: {:?}", out.trades);
            assert_eq!(
                out.trades.len(),
                if cap == "participation" { 3 } else { 2 },
                "{cap}: {:?}",
                out.trades
            );
            if cap == "participation" {
                assert_fill(
                    &out.trades[1],
                    &panel.bar_label(2),
                    "US:A",
                    TradeSide::Sell,
                    -1.0,
                    100.0,
                    "rule_exit",
                );
            }
            let qty = if cap == "participation" { -3.0 } else { -4.0 };
            assert_fill(
                out.trades.last().unwrap(),
                &panel.bar_label(3),
                "US:A",
                TradeSide::Sell,
                qty,
                100.0,
                "rule_exit",
            );
            assert_eq!(out.realized_weights[3..], [0.0, 0.0]);
        }
    }

    #[test]
    fn rule_state_vol_target_sizes_each_simultaneous_entry_independently() {
        let mut panel = panel(&[[QUIET; 2]; 4]);
        panel.ret[..4].copy_from_slice(&[-0.1, 0.1, 0.1, -0.1]);
        panel.bars_per_year_override = Some(2.0);
        let spec = spec(
            SizingSpec::VolTarget {
                annual: 0.04,
                window: "2".into(),
            },
            [clause("entry", None), None, None, None],
        );
        let out = run(
            &panel,
            &spec,
            &account_context(&panel),
            &[("entry", &[0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0])],
            &[],
            &HashMap::new(),
        );
        let [a, b] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        // Both sample variances are 0.02. Annualized volatility is 0.20,
        // giving each symbol 0.20 of the account and two shares at 100.
        assert_fill(
            a,
            "2024-01-03",
            "US:A",
            TradeSide::Buy,
            2.0,
            100.0,
            "entry_rule",
        );
        assert_fill(
            b,
            "2024-01-03",
            "US:B",
            TradeSide::Buy,
            2.0,
            100.0,
            "entry_rule",
        );
    }

    #[test]
    fn rule_state_budget_leaves_existing_position_and_only_sizes_fresh_entries() {
        let panel = panel(&[
            [QUIET; 3],
            [QUIET; 3],
            [[600.0; 4], QUIET, QUIET],
            [[600.0; 4], QUIET, QUIET],
        ]);
        let mut spec = spec(
            fixed(&[("US:A", 0.4), ("US:B", 0.5), ("US:C", 0.5)]),
            [clause("entry", None), None, None, None],
        );
        spec.portfolio.budget = Some(BudgetSpec {
            max_position_weight: Some(0.4),
            ..BudgetSpec::default()
        });
        let out = run(
            &panel,
            &spec,
            &account_context(&panel),
            &[(
                "entry",
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0],
            )],
            &[],
            &HashMap::new(),
        );
        let [a, b, c] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_fill(
            a,
            "2024-01-02",
            "US:A",
            TradeSide::Buy,
            4.0,
            100.0,
            "entry_rule",
        );
        assert_fill(
            b,
            "2024-01-04",
            "US:B",
            TradeSide::Buy,
            3.0,
            100.0,
            "entry_rule",
        );
        assert_fill(
            c,
            "2024-01-04",
            "US:C",
            TradeSide::Buy,
            3.0,
            100.0,
            "entry_rule",
        );
        assert_eq!(out.realized_weights[9], 0.8);
    }
}
