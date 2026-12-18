//! Resolve each symbol's next order from its settled close-time position.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow, ensure};
use qb_dsl::StateVars;
use qb_schema::{RuleClause, RuleOrderSpec, RuleTimeInForce, SelectSpec, TradeSide};

use crate::budget::apply_new_entry_limits;
use crate::lifecycle::Lifecycle;
use crate::orders::{OrderBook, OrderKind, OrderSpec, POSITION_TOLERANCE, TimeInForce};
use crate::resolve::ResolvedBudget;
use crate::sizing::{Sizing, SizingContext, SizingWarnings, assign_weights};
use crate::state::{Overlay, PositionTracker, StateExpression, StateExpressions};
use crate::OrderSource;

/// Precomputed [T × N] matrices keyed by each rule's `when` or `price` expression.
pub type RuleMatrices<'a> = HashMap<String, &'a [f64]>;

#[derive(Clone, Copy)]
pub(super) enum RuleOrder<'a> {
    Market,
    Stop(RuleValue<'a>, TimeInForce),
    Limit(RuleValue<'a>, TimeInForce),
}

#[derive(Clone, Copy)]
pub(super) enum RuleValue<'a> {
    Matrix(&'a [f64]),
    State(&'a StateExpression<'a>),
}

pub(super) struct RulePoint<'a> {
    pub t: usize,
    pub s: usize,
    pub n: usize,
    pub state: &'a dyn StateVars,
}

impl RuleValue<'_> {
    fn at(self, point: &RulePoint<'_>) -> f64 {
        match self {
            Self::Matrix(values) => values[point.t * point.n + point.s],
            Self::State(expr) => expr.eval(point.t, Some(point.s), point.n, point.state),
        }
    }
}

#[derive(Clone, Copy)]
struct Clause<'a> {
    when: RuleValue<'a>,
    order: RuleOrder<'a>,
}

impl Clause<'_> {
    fn matches(self, point: &RulePoint<'_>) -> bool {
        positive(self.when.at(point))
    }

    fn order_at(
        self,
        point: &RulePoint<'_>,
        warnings: Option<&mut RuleWarnings>,
    ) -> Option<(OrderKind, TimeInForce)> {
        let order = self.order.at(point);
        if order.is_none() && let Some(warnings) = warnings {
            warnings.invalid_price = true;
        }
        order
    }
}

impl RuleOrder<'_> {
    pub(super) fn at(self, point: &RulePoint<'_>) -> Option<(OrderKind, TimeInForce)> {
        let (kind, tif, price) = match self {
            Self::Market => return Some((OrderKind::Market, TimeInForce::NextBar)),
            Self::Stop(value, tif) => {
                let price = value.at(point);
                (OrderKind::Stop { stop_price: price }, tif, price)
            }
            Self::Limit(value, tif) => {
                let price = value.at(point);
                (OrderKind::Limit { limit_price: price }, tif, price)
            }
        };
        positive(price).then_some((kind, tif))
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
    pub state: &'a dyn StateVars,
}

#[derive(Default)]
pub(super) struct RuleWarnings {
    dual_entry: bool,
    invalid_price: bool,
    missing_fixed_weight: bool,
    unreachable_budget: bool,
    sizing_flags: u8,
    scaled_orders: usize,
}

impl RuleWarnings {
    pub fn append_to(self, warnings: &mut Vec<String>) {
        warnings.extend(SizingWarnings::from_flags(self.sizing_flags).messages());
        if self.scaled_orders > 0 {
            warnings.push(format!("overlay 缩减或取消 {} 笔入场挂单", self.scaled_orders));
        }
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

pub(super) fn time_in_force(tif: Option<RuleTimeInForce>) -> TimeInForce {
    match tif.unwrap_or_default() {
        RuleTimeInForce::NextBar => TimeInForce::NextBar,
        RuleTimeInForce::Gtc => TimeInForce::Gtc,
    }
}

pub(super) fn order(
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
        states: &'a StateExpressions<'a>,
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
        let value = |expr: &str, allow_state: bool| {
            if allow_state && let Some(state) = states.get(expr)
                && (state.expression.uses_pos || state.expression.uses_portfolio)
            {
                return Ok(RuleValue::State(state));
            }
            let values = matrices
                .get(expr)
                .copied()
                .ok_or_else(|| anyhow!("missing select.rule matrix for '{expr}'"))?;
            ensure!(
                values.len() == total,
                "select.rule matrix for '{expr}' has length {}; expected {total}",
                values.len()
            );
            Ok(RuleValue::Matrix(values))
        };
        let compile = |clause: &Option<RuleClause>, allow_state| -> Result<Option<Clause<'a>>> {
            let Some(clause) = clause else {
                return Ok(None);
            };
            Ok(Some(Clause {
                when: value(&clause.when, allow_state)?,
                order: match &clause.order {
                    None | Some(RuleOrderSpec::Market) => RuleOrder::Market,
                    Some(RuleOrderSpec::Stop { price, tif }) => {
                        RuleOrder::Stop(value(price, allow_state)?, time_in_force(*tif))
                    }
                    Some(RuleOrderSpec::Limit { price, tif }) => {
                        RuleOrder::Limit(value(price, allow_state)?, time_in_force(*tif))
                    }
                },
            }))
        };
        Ok(Some(Self {
            entry_long: compile(entry_long, false)?,
            entry_short: compile(entry_short, false)?,
            exit_long: compile(exit_long, true)?,
            exit_short: compile(exit_short, true)?,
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
        overlay: Option<&Overlay<'_>>,
        exposure: &mut f64,
        mut warnings: Option<&mut RuleWarnings>,
        mut lifecycle: Option<(&mut Lifecycle<'_>, &[PositionTracker])>,
    ) -> Result<()> {
        let panel = self.sizing.panel;
        let mut exits = Vec::new();
        let mut entries = Vec::new();
        for (s, &qty) in account.quantities.iter().enumerate() {
            if lifecycle.as_ref().is_some_and(|(life, _)| life.blocks_rule(s)) {
                continue;
            }
            let i = panel.idx(t, s);
            let point = RulePoint { t, s, n: panel.n_symbols(), state: account.state };
            let can_enter = lifecycle.as_ref().is_none_or(|(life, _)| !life.blocks_entry(s))
                && panel.is_member(t, s)
                && positive(panel.close[i])
                && self.filters.iter().all(|values| positive(values[i]));
            let long = self.entry_long.filter(|clause| clause.matches(&point));
            let short = self.entry_short.filter(|clause| clause.matches(&point));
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
            let pending = match &lifecycle {
                Some((life, _)) => book.pending().iter().any(|order| {
                    order.symbol_idx == s && order.side == side && !life.owns(order)
                }),
                None => book.has_pending(s, side),
            };
            if pending {
                continue;
            }
            let parent = if qty.abs() > POSITION_TOLERANCE {
                let Some(exit) = exit.filter(|clause| clause.matches(&point)) else {
                    continue;
                };
                let Some(kind) = exit.order_at(&point, warnings.as_deref_mut()) else {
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
                    entry.and_then(|clause| clause.order_at(&point, warnings.as_deref_mut()))
            {
                entries.push(Entry {
                    symbol: s,
                    side,
                    order: kind,
                    parent,
                });
            }
        }

        let previous = *exposure;
        let overlay_rule = overlay.and_then(|overlay| {
            let next = overlay.exposure(t, panel.n_symbols(), account.state, previous);
            *exposure = next.value;
            next.rule
        });

        let mut fresh_orders = Vec::new();
        if !entries.is_empty() && *exposure > 0.0 {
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
            if let Some(warnings) = warnings.as_deref_mut() {
                warnings.unreachable_budget |= unreachable;
                warnings.sizing_flags |= sizing_warnings.as_ref().map_or(0, SizingWarnings::take);
            }
            for entry in entries {
                let s = entry.symbol;
                let close = panel.close[panel.idx(t, s)];
                let qty = new_weights[s].abs() * *exposure * account.equity / (close * account.multipliers[s]);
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
        let ratio = if previous > 0.0 { *exposure / previous } else { 1.0 };
        if ratio < 1.0 {
            let changed = book.scale_pending_entries(ratio);
            if let Some(warnings) = warnings {
                warnings.scaled_orders += changed;
            }
        }
        let mut adjustments = Vec::new();
        if *exposure != previous && ratio != 1.0 {
            for (s, &held) in account.quantities.iter().enumerate() {
                let delta = held * (ratio - 1.0);
                if delta.abs() <= POSITION_TOLERANCE || exits.iter().any(|exit| exit.symbol_idx == s) {
                    continue;
                }
                let pending_exit = if ratio < 1.0 {
                    book.has_rule_exit_remainder(s)
                } else {
                    book.pending().iter().any(|order| order.symbol_idx == s && order.reduce_only)
                };
                if pending_exit {
                    continue;
                }
                let side = if delta > 0.0 { TradeSide::Buy } else { TradeSide::Sell };
                adjustments.push(OrderSpec {
                    reduce_only: ratio < 1.0,
                    ..order(t, s, side, delta.abs(), (OrderKind::Market, TimeInForce::NextBar), "overlay")
                });
            }
        }
        let exits = exits.into_iter().map(|order| {
            let source = OrderSource::SelectExit(order.kind);
            let reversal = order.on_full_close.as_ref().map(|entry| OrderSource::SelectEntry(entry.kind));
            (order, source, reversal)
        });
        let entries = fresh_orders.into_iter().map(|order| {
            let source = OrderSource::SelectEntry(order.kind);
            (order, source, None)
        });
        for (order, source, reversal) in exits.chain(entries) {
            if let Some((life, _)) = &mut lifecycle {
                life.mark_rule(order.symbol_idx);
            }
            book.submit_attributed(order, source, reversal)?;
        }
        if let Some((life, positions)) = &mut lifecycle {
            life.submit_adds(t, &account, positions, book, *exposure)?;
        }
        for order in adjustments {
            if lifecycle.as_ref().is_none_or(|(life, _)| !life.blocks_overlay(order.symbol_idx)) {
                book.submit_attributed(order, OrderSource::Overlay(overlay_rule), None)?;
            }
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

    fn run_overlay(
        panel: &MarketPanel,
        spec: &StrategySpec,
        ctx: &RunContext,
        rules: &[(&str, &[f64])],
    ) -> BacktestOutput {
        let strategy = resolve_strategy(spec, ctx.execution.clone(), &panel.market, panel.timeframe).unwrap();
        let matrices = rules.iter().map(|&(expr, values)| (expr.into(), values)).collect();
        let when = &spec.portfolio.overlay[0].when;
        let expression = qb_dsl::compile_stateful(when, &panel.market, panel.timeframe).unwrap();
        let slots: Vec<_> = expression.slots.iter().map(|slot| qb_dsl::eval(panel, slot).unwrap()).collect();
        let states = StateExpressions::from([(
            when.clone(), crate::StateExpression { expression: &expression, slots: slots.iter().map(Vec::as_slice).collect() },
        )]);
        crate::run_resolved_strategy_with_state(
            panel, &HashMap::<String, &[f64]>::new(), &[], &matrices, &states,
            &strategy, ctx, &HashMap::new(), "overlay", 0, &|| false,
        ).unwrap()
    }

    #[test]
    fn overlay_zero_cancels_old_gtc_entries_and_liquidates_each_side_without_reopening() {
        let mut panel = panel(&[[QUIET, QUIET], [QUIET, QUIET], [QUIET, [100.0, 110.0, 90.0, 100.0]], [QUIET, QUIET], [QUIET, QUIET]]);
        panel.extra.insert("gate".into(), vec![0., 0., 1., 0., 0., 0., 0., 0., 0., 0.]);
        let mut ctx = account_context(&panel);
        ctx.cost_sensitivity_bps = vec![0.0, 10.0, 20.0];
        for side in [TradeSide::Buy, TradeSide::Sell] {
            let entry = clause("entry", Some(RuleOrderSpec::Limit { price: "level".into(), tif: Some(RuleTimeInForce::Gtc) }));
            let clauses = if side == TradeSide::Buy {
                [entry, None, None, None]
            } else {
                [None, entry, None, None]
            };
            let mut spec = spec(fixed(&[("US:A", 0.4), ("US:B", 0.4)]), clauses);
            spec.portfolio.overlay = vec![qb_schema::OverlayRule {
                when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.0,
            }];
            let sign = if side == TradeSide::Buy { 1.0 } else { -1.0 };
            let levels = [100.0, 100.0 - sign * 5.0].repeat(5);
            let out = run_overlay(&panel, &spec, &ctx, &[
                ("entry", &[1., 1., 0., 0., 0., 0., 0., 0., 0., 0.]),
                ("level", &levels),
            ]);
            assert_eq!(out.trades.len(), 2, "{:?}", out.trades);
            assert_fill(&out.trades[0], &panel.bar_label(1), "US:A", side, sign * 4.0, 100.0, "limit");
            let closing = if side == TradeSide::Buy { TradeSide::Sell } else { TradeSide::Buy };
            assert_fill(&out.trades[1], &panel.bar_label(2), "US:A", closing, -sign * 4.0, 100.0, "overlay:0");
            assert_eq!(out.trades[1].weight_after, 0.0);
            let warnings: Vec<_> = out.summary.snooping_guard.compliance_warnings.iter()
                .filter(|warning| warning.contains("overlay 缩减或取消")).collect();
            assert_eq!(warnings, ["overlay 缩减或取消 1 笔入场挂单"]);
        }
    }

    #[test]
    fn overlay_retires_old_long_gtc_exit_before_reentry() {
        overlay_retires_old_gtc_exit(TradeSide::Buy);
    }

    #[test]
    fn overlay_retires_old_short_gtc_exit_before_reentry() {
        overlay_retires_old_gtc_exit(TradeSide::Sell);
    }

    fn overlay_retires_old_gtc_exit(side: TradeSide) {
        let (sign, exit_side) = if side == TradeSide::Buy {
            (1.0, TradeSide::Sell)
        } else {
            (-1.0, TradeSide::Buy)
        };
        let mut bars = [[QUIET]; 8];
        bars[6][0] = [100.0, 125.0, 75.0, 100.0];
        let mut panel = panel(&bars);
        panel.extra.insert("gate".into(), vec![0., 0., 1., 1., 0., 0., 0., 0.]);
        let entry = clause("entry", None);
        let exit = clause("exit", Some(RuleOrderSpec::Limit {
            price: "far".into(), tif: Some(RuleTimeInForce::Gtc),
        }));
        let mut spec = spec(fixed(&[("US:A", 0.4)]), if side == TradeSide::Buy {
            [entry, None, exit, None]
        } else {
            [None, entry, None, exit]
        });
        spec.portfolio.overlay = vec![qb_schema::OverlayRule {
            when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.0,
        }];
        let out = run_overlay(&panel, &spec, &account_context(&panel), &[
            ("entry", &[1., 0., 0., 0., 1., 0., 0., 0.]),
            ("exit", &[0., 1., 0., 0., 0., 0., 0., 0.]),
            ("far", &[100.0 + sign * 20.0; 8]),
        ]);
        assert_eq!(out.trades.len(), 3, "{:?}", out.trades);
        assert_fill(&out.trades[0], &panel.bar_label(1), "US:A", side, sign * 4.0, 100.0, "entry_rule");
        assert_fill(&out.trades[1], &panel.bar_label(3), "US:A", exit_side, -sign * 4.0, 100.0, "overlay:0");
        assert_eq!(out.trades[1].weight_after, 0.0);
        assert_fill(&out.trades[2], &panel.bar_label(5), "US:A", side, sign * 4.0, 100.0, "entry_rule");
    }

    #[test]
    fn overlay_and_old_gtc_exit_share_the_actual_quantity_on_both_sides() {
        let mut panel = panel(&[[QUIET], [QUIET], [QUIET], [[100.0, 125.0, 75.0, 100.0]], [QUIET]]);
        panel.volume.fill(10_000.0);
        panel.extra.insert("amount".into(), vec![10_000., 400., 10_000., 10_000., 10_000.]);
        panel.extra.insert("gate".into(), vec![0., 0., 1., 1., 1.]);
        let mut ctx = account_context(&panel);
        ctx.execution.max_participation = Some(0.5);
        for (side, close, sign) in [(TradeSide::Buy, TradeSide::Sell, 1.), (TradeSide::Sell, TradeSide::Buy, -1.)] {
            let entry = clause("entry", None);
            let exit = clause("exit", Some(RuleOrderSpec::Limit {
                price: "far".into(), tif: Some(RuleTimeInForce::Gtc),
            }));
            let mut spec = spec(fixed(&[("US:A", 0.4)]), if sign > 0.0 {
                [entry, None, exit, None]
            } else {
                [None, entry, None, exit]
            });
            spec.portfolio.overlay = vec![qb_schema::OverlayRule {
                when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.,
            }];
            let limit = 100. + sign * 20.;
            let out = run_overlay(&panel, &spec, &ctx, &[
                ("entry", &[1., 0., 0., 0., 0.]),
                ("exit", &[0., 1., 0., 0., 0.]),
                ("far", &[limit; 5]),
            ]);
            assert_eq!(out.trades.len(), 4, "{:?}", out.trades);
            assert_fill(&out.trades[0], &panel.bar_label(1), "US:A", side, sign * 2., 100., "entry_rule");
            assert_fill(&out.trades[1], &panel.bar_label(2), "US:A", side, sign * 2., 100., "entry_rule");
            assert_fill(&out.trades[2], &panel.bar_label(3), "US:A", close, -sign * 2., limit, "limit");
            assert_fill(&out.trades[3], &panel.bar_label(3), "US:A", close, -sign * 2., 100., "overlay:0");
            assert_eq!(out.trades[3].weight_after, 0.);
        }
    }

    #[test]
    fn overlay_recovery_does_not_add_behind_an_old_gtc_exit_on_either_side() {
        let mut panel = panel(&[[QUIET]; 5]);
        panel.extra.insert("gate".into(), vec![1., 1., 0., 0., 0.]);
        for (side, sign) in [(TradeSide::Buy, 1.), (TradeSide::Sell, -1.)] {
            let entry = clause("entry", None);
            let exit = clause("exit", Some(RuleOrderSpec::Limit {
                price: "far".into(), tif: Some(RuleTimeInForce::Gtc),
            }));
            let mut spec = spec(fixed(&[("US:A", 0.4)]), if sign > 0.0 {
                [entry, None, exit, None]
            } else {
                [None, entry, None, exit]
            });
            spec.portfolio.overlay = vec![qb_schema::OverlayRule {
                when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.5,
            }];
            let out = run_overlay(&panel, &spec, &account_context(&panel), &[
                ("entry", &[1., 0., 0., 0., 0.]),
                ("exit", &[0., 1., 0., 0., 0.]),
                ("far", &[100. + sign * 20.; 5]),
            ]);
            assert_eq!(out.trades.len(), 1, "{:?}", out.trades);
            assert_fill(&out.trades[0], &panel.bar_label(1), "US:A", side, sign * 2., 100., "entry_rule");
        }
    }

    #[test]
    fn blocked_market_rule_exit_settles_as_a_remainder_before_overlay() {
        for (sign, use_t_plus_one) in [(1., true), (1., false), (-1., false)] {
            let close = if sign > 0.0 { TradeSide::Sell } else { TradeSide::Buy };
            let mut panel = panel(&[[QUIET]; 5]);
            panel.extra.insert("gate".into(), vec![0., 0., 1., 1., 1.]);
            if use_t_plus_one {
                panel.timeframe = Timeframe::H4;
                panel.bars[2] = panel.bars[1] + 4 * 3_600_000;
                for (end, &start) in panel.bar_ends.iter_mut().zip(&panel.bars) {
                    *end = start + 4 * 3_600_000;
                }
                panel.bar_to_idx = panel.bars.iter().copied().zip(0..).collect();
            } else {
                let field = if sign > 0. { "limit_down" } else { "limit_up" };
                let locked = 100. - sign * 10.;
                panel.extra.insert(field.into(), vec![locked; 5]);
                panel.open[2] = locked;
                panel.high[2] = locked;
                panel.low[2] = locked;
                panel.close[2] = locked;
            }
            let mut ctx = account_context(&panel);
            ctx.execution.constraints = Some(MarketConstraints {
                preset: false, limit_pct: None, t_plus_one: Some(use_t_plus_one), lot_size: None, min_notional: None,
            });
            let entry = clause("entry", None);
            let exit = clause("exit", None);
            let mut spec = spec(fixed(&[("US:A", 0.4)]), if sign > 0.0 {
                [entry, None, exit, None]
            } else {
                [None, entry, None, exit]
            });
            spec.portfolio.overlay = vec![qb_schema::OverlayRule {
                when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.,
            }];
            let out = run_overlay(&panel, &spec, &ctx, &[
                ("entry", &[1., 0., 0., 0., 0.]),
                ("exit", &[0., 1., 0., 0., 0.]),
            ]);
            assert_eq!(out.trades.len(), 2, "{:?}", out.trades);
            assert_fill(&out.trades[1], &panel.bar_label(3), "US:A", close, -sign * 4., 100., "rule_exit");
        }
    }

    #[test]
    fn retiring_flat_or_reversed_protection_preserves_live_remainder_prefix() {
        use crate::orders::{IntrabarMode, OrderSettlement};
        use crate::state::SettledState;

        let panel = panel(&[[QUIET, QUIET]; 4]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let market = (OrderKind::Market, TimeInForce::NextBar);
        let sell_limit = (OrderKind::Limit { limit_price: 120.0 }, TimeInForce::Gtc);
        let buy_stop = (OrderKind::Stop { stop_price: 110.0 }, TimeInForce::Gtc);
        let triggered_stop = (OrderKind::Stop { stop_price: 99.0 }, TimeInForce::Gtc);
        for (s, side, kind) in [(0, TradeSide::Sell, market), (1, TradeSide::Buy, triggered_stop)] {
            book.submit_attributed(
                OrderSpec { reduce_only: true, ..order(0, s, side, 4., kind, "rule_exit") },
                OrderSource::SelectExit(kind.0),
                None,
            ).unwrap();
        }
        book.process_bar_prioritized(
            &panel, 1, &qb_schema::FillPrice::NextOpen, |_| 0, |order, _, source| {
                assert_eq!(order.reason, "rule_exit");
                let filled = if order.symbol_idx == 1 { 1. } else { 0. };
                assert_eq!(source.unwrap().trade_reason(), if filled == 1. { "stop" } else { "rule_exit" });
                Some(OrderSettlement { quantity: filled, remaining: 4. - filled, position_closed: false })
            },
        ).unwrap();
        let mut inactive = order(1, 0, TradeSide::Sell, 4., sell_limit, "rule_exit");
        inactive.reduce_only = true;
        inactive.on_full_close = Some(Box::new(order(1, 0, TradeSide::Sell, 1., market, "reverse")));
        book.submit(inactive).unwrap();
        book.submit(OrderSpec { reduce_only: true, ..order(1, 1, TradeSide::Buy, 2., buy_stop, "attached") }).unwrap();
        book.retire_unreducible(|s| Some([-2., -4.][s]));
        assert!(!book.has_rule_exit_remainder(0));
        assert!(book.has_rule_exit_remainder(1));
        assert_eq!(book.pending().iter().map(|order| order.reason.as_str()).collect::<Vec<_>>(), ["rule_exit", "attached"]);

        let native = spec(fixed(&[("US:B", 0.4)]), [None, clause("entry", None), None, None]);
        let ctx = account_context(&panel);
        let strategy = resolve_strategy(&native, ctx.execution, &panel.market, panel.timeframe).unwrap();
        let matrices = RuleMatrices::from([("entry".into(), &[0.; 8][..])]);
        let expression = qb_dsl::compile_stateful("true", "US", panel.timeframe).unwrap();
        let states = StateExpressions::from([("true".into(), StateExpression { expression: &expression, slots: vec![] })]);
        let specs = [qb_schema::OverlayRule { when: "true".into(), symbol: None, exposure: 0. }];
        let overlay = Overlay::new(&specs, &states, &panel).unwrap();
        let sizing = SizingContext { panel: &panel, sizing: &strategy.sizing, volatility: &[], atr: &[], warnings: None };
        let rules = RuleOrders::new(native.portfolio.select.as_ref(), &matrices, &states, &[], sizing, &strategy.budget).unwrap().unwrap();
        let mut exposure = 1.;
        rules.submit(1, RuleAccount {
            quantities: &[0., -4.], weights: &mut [0., -0.4], multipliers: &[1., 1.],
            equity: 1000., state: &SettledState { positions: &[], portfolio: None },
        }, &mut book, overlay.as_ref(), &mut exposure, None, None).unwrap();
        assert_eq!(exposure, 0.);
        assert_eq!(book.pending().len(), 2, "triggered exit already targets a full close");
        book.clear_remainders();
        assert_eq!(book.pending().len(), 1);
        assert_eq!(book.pending()[0].reason, "attached");
        book.retire_unreducible(|_| Some(0.));
        assert!(book.pending().is_empty());
    }

    #[test]
    fn overlay_recovery_resizes_live_longs_and_shorts_once() {
        let mut panel = panel(&[[QUIET, QUIET]; 6]);
        panel.extra.insert("gate".into(), vec![0., 0., 1., 0., 1., 0., 0., 0., 0., 0., 0., 0.]);
        let mut spec = spec(
            fixed(&[("US:A", 0.4), ("US:B", 0.4)]),
            [clause("long", None), clause("short", None), None, None],
        );
        spec.portfolio.overlay = vec![qb_schema::OverlayRule {
            when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.5,
        }];
        let out = run_overlay(&panel, &spec, &account_context(&panel), &[
            ("long", &[1., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0.]),
            ("short", &[0., 1., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0.]),
        ]);
        assert_eq!(out.trades.len(), 6, "{:?}", out.trades);
        for (trade, (bar, symbol, side, quantity)) in out.trades[2..].iter().zip([
            (2, "US:A", TradeSide::Sell, -2.0), (2, "US:B", TradeSide::Buy, 2.0),
            (4, "US:A", TradeSide::Buy, 2.0), (4, "US:B", TradeSide::Sell, -2.0),
        ]) {
            assert_fill(trade, &panel.bar_label(bar), symbol, side, quantity, 100.0, if bar == 2 { "overlay:0" } else { "overlay" });
        }
    }

    #[test]
    fn overlay_reduction_waits_for_t_plus_one_and_uses_market_remainder() {
        let mut panel = panel(&[[QUIET]; 5]);
        panel.timeframe = Timeframe::H4;
        panel.bars[2] = panel.bars[1] + 4 * 3_600_000;
        for (end, &start) in panel.bar_ends.iter_mut().zip(&panel.bars) {
            *end = start + 4 * 3_600_000;
        }
        panel.bar_to_idx = panel.bars.iter().copied().zip(0..).collect();
        panel.extra.insert("gate".into(), vec![0., 1., 1., 1., 1.]);
        let mut ctx = account_context(&panel);
        ctx.execution.constraints = Some(MarketConstraints {
            preset: false, limit_pct: None, t_plus_one: Some(true), lot_size: None, min_notional: None,
        });
        let mut spec = spec(fixed(&[("US:A", 0.4)]), [clause("entry", None), None, None, None]);
        spec.portfolio.overlay = vec![qb_schema::OverlayRule {
            when: "gate".into(), symbol: Some("US:A".into()), exposure: 0.0,
        }];
        let out = run_overlay(&panel, &spec, &ctx, &[("entry", &[1., 0., 0., 0., 0.])]);
        assert_eq!(out.trades.len(), 2, "{:?}", out.trades);
        assert_fill(&out.trades[0], &panel.bar_label(1), "US:A", TradeSide::Buy, 4.0, 100.0, "entry_rule");
        assert_fill(&out.trades[1], &panel.bar_label(3), "US:A", TradeSide::Sell, -4.0, 100.0, "overlay:0");
        assert_eq!(out.trades[1].weight_after, 0.0);
    }

    #[test]
    fn overlay_scales_remainders_and_contingent_reversals_without_scaling_stops() {
        use crate::orders::{IntrabarMode, OrderSettlement};
        let panel = panel(&[[QUIET]; 4]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let market = (OrderKind::Market, TimeInForce::NextBar);
        let stop = (OrderKind::Stop { stop_price: 95.0 }, TimeInForce::Gtc);
        let mut entry = order(0, 0, TradeSide::Buy, 10.0, market, "entry");
        entry.attached_stop = Some(Box::new(order(0, 0, TradeSide::Sell, 10.0, stop, "attached")));
        book.submit(entry).unwrap();
        book.process_bar_with(&panel, 1, &qb_schema::FillPrice::NextOpen, |_, _| Some(OrderSettlement {
            quantity: 2.0, remaining: 8.0, position_closed: false,
        })).unwrap();
        let mut exit = order(1, 0, TradeSide::Sell, 2.0, market, "rule_exit");
        exit.reduce_only = true;
        exit.on_full_close = Some(Box::new(order(1, 0, TradeSide::Sell, 6.0, market, "reverse")));
        book.submit(exit).unwrap();
        assert_eq!(book.scale_pending_entries(0.5), 2);
        let [remainder, attached, exit] = book.pending() else { panic!("{:?}", book.pending()) };
        assert_eq!(remainder.quantity, 4.0);
        assert_eq!(exit.quantity, 2.0);
        assert_eq!(exit.on_full_close.as_ref().unwrap().quantity, 3.0);
        assert!(attached.reduce_only);
        assert_eq!(attached.quantity, 2.0);
        assert_eq!(attached.reducible_quantity(0.75), Some(0.75));
        assert_eq!(attached.reducible_quantity(-0.75), None);

        assert_eq!(book.scale_pending_entries(0.0), 2);
        assert_eq!(book.pending().len(), 2);
        assert!(book.pending()[1].on_full_close.is_none());
        book.clear_remainders();
        assert_eq!(book.pending().len(), 2, "neither surviving order was a remainder");
        assert_eq!(book.scale_pending_entries(2.0), 0);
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
                "limit",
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
                "stop",
            ),
            (
                "2024-01-22",
                "US:B",
                TradeSide::Buy,
                50.0,
                54.0,
                "stop",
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
                "stop",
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
            "limit",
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
            "stop",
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
            "stop",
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
            "stop",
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
                    // An explicit field keeps the adapter's limit prices active while disabling T+1.
                    constraints.t_plus_one = Some(false);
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
