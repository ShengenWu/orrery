use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, anyhow};
use qb_data::MarketPanel;
use qb_schema::{
    CooldownSpec, ExitAction, ExitRule, PortfolioConfig, RuleOrderSpec, ScaleAction, TradeSide,
};

use crate::budget::{apply_new_entry_limits, cap_turnover};
use crate::orders::{OrderBook, OrderKind, OrderSpec, POSITION_TOLERANCE, TimeInForce};
use crate::resolve::ResolvedBudget;
use crate::rule::{RuleAccount, RuleOrder, RulePoint, RuleValue, order, time_in_force};
use crate::state::{CooldownTracker, PositionTracker, StateExpression, StateExpressions};
use crate::{OrderSource, reason_code};

pub(super) struct LifecycleRules<'a> {
    panel: &'a MarketPanel,
    budget: &'a ResolvedBudget,
    scale: Vec<Scale<'a>>,
    exit: Vec<Exit<'a>>,
}

struct Scale<'a> {
    when: &'a StateExpression<'a>,
    action: &'a ScaleAction,
    once: bool,
    order: RuleOrder<'a>,
}

struct Exit<'a> {
    when: Option<&'a StateExpression<'a>>,
    action: &'a ExitAction,
    order: RuleOrder<'a>,
    cooldown: Option<&'a CooldownSpec>,
    protective: bool,
}

impl<'a> LifecycleRules<'a> {
    pub fn new(
        portfolio: &'a PortfolioConfig,
        states: &'a StateExpressions<'a>,
        panel: &'a MarketPanel,
        budget: &'a ResolvedBudget,
    ) -> Result<Option<Self>> {
        if portfolio.scale.is_empty() && portfolio.exit.is_empty() {
            return Ok(None);
        }
        let expression = |input: &str| {
            states
                .get(input)
                .ok_or_else(|| anyhow!("missing lifecycle state expression for '{input}'"))
        };
        let compile_order = |order: Option<&RuleOrderSpec>| {
            Ok::<_, anyhow::Error>(match order {
                None | Some(RuleOrderSpec::Market) => RuleOrder::Market,
                Some(RuleOrderSpec::Stop { price, tif }) => {
                    RuleOrder::Stop(RuleValue::State(expression(price)?), time_in_force(*tif))
                }
                Some(RuleOrderSpec::Limit { price, tif }) => {
                    RuleOrder::Limit(RuleValue::State(expression(price)?), time_in_force(*tif))
                }
            })
        };
        let scale = portfolio
            .scale
            .iter()
            .map(|rule| {
                Ok(Scale {
                    when: expression(&rule.when)?,
                    action: &rule.action,
                    once: rule.once,
                    order: compile_order(rule.order.as_ref())?,
                })
            })
            .collect::<Result<_>>()?;
        let exit = portfolio
            .exit
            .iter()
            .map(|rule| {
                let (when, order, action, cooldown, protective) = match rule {
                    ExitRule::Signal {
                        when,
                        order,
                        action,
                        cooldown,
                    } => (Some(when.as_str()), order.as_ref(), action, cooldown, false),
                    ExitRule::Order {
                        order,
                        action,
                        when,
                        cooldown,
                    } => (when.as_deref(), Some(order), action, cooldown, true),
                };
                Ok(Exit {
                    when: when.map(expression).transpose()?,
                    action,
                    order: compile_order(order)?,
                    cooldown: cooldown.as_ref(),
                    protective,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self {
            panel,
            budget,
            scale,
            exit,
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Exit(usize),
    Scale(usize),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Activity {
    #[default]
    None,
    ScaleAdd,
    Rule,
    ScaleReduce,
    ExitReduce,
    ExitClose,
}

#[derive(Clone, Copy)]
struct ActiveOrder {
    source: Source,
    generation: usize,
    decision_bar: usize,
    max_units: Option<f64>,
    activity: Activity,
}

struct SymbolState {
    generation: usize,
    once: Vec<bool>,
    cooldown: CooldownTracker,
    activity: Activity,
    closed_by_lifecycle: bool,
}

pub(super) struct Lifecycle<'a> {
    rules: &'a LifecycleRules<'a>,
    symbols: Vec<SymbolState>,
    active: HashMap<String, ActiveOrder>,
    invalid_price: usize,
    unreachable_budget: bool,
}

impl<'a> Lifecycle<'a> {
    pub fn new(rules: &'a LifecycleRules<'a>) -> Self {
        let symbols = (0..rules.panel.n_symbols())
            .map(|_| SymbolState {
                generation: 0,
                once: vec![false; rules.scale.len()],
                cooldown: CooldownTracker::default(),
                activity: Activity::None,
                closed_by_lifecycle: false,
            })
            .collect();
        Self {
            rules,
            symbols,
            active: HashMap::new(),
            invalid_price: 0,
            unreachable_budget: false,
        }
    }

    pub fn start_bar(&mut self) {
        for symbol in &mut self.symbols {
            symbol.activity = Activity::None;
            symbol.closed_by_lifecycle = false;
        }
    }

    pub fn start_decisions(&mut self) {
        for symbol in &mut self.symbols {
            if symbol.activity <= Activity::Rule {
                symbol.activity = Activity::None;
            }
        }
    }

    pub fn advance_cooldowns(&mut self, t: usize, rebalances: bool) {
        for symbol in &mut self.symbols {
            symbol.cooldown.advance(t, rebalances);
        }
    }

    pub fn blocks_entry(&self, s: usize) -> bool {
        self.symbols[s].cooldown.blocks_entry()
    }

    pub fn holds_target(&self, s: usize) -> bool {
        matches!(
            self.symbols[s].activity,
            Activity::ScaleReduce | Activity::ExitClose
        )
    }

    pub fn target_weight(&self, s: usize, target: f64, held: f64) -> f64 {
        if self.holds_target(s) {
            held
        } else if self.blocks_entry(s) || self.symbols[s].activity == Activity::ExitReduce {
            reduction_target(target, held)
        } else {
            target
        }
    }

    pub fn blocks_rule(&self, s: usize) -> bool {
        self.holds_target(s)
    }

    pub fn blocks_overlay(&self, s: usize) -> bool {
        matches!(
            self.symbols[s].activity,
            Activity::ExitClose | Activity::ScaleReduce | Activity::ScaleAdd
        )
    }

    pub fn mark_rule(&mut self, s: usize) {
        self.mark(s, Activity::Rule);
    }

    fn mark(&mut self, s: usize, activity: Activity) {
        self.symbols[s].activity = self.symbols[s].activity.max(activity);
    }

    pub fn priority(order: &OrderSpec) -> u8 {
        match reason_code(&order.reason) {
            "exit" => 0,
            "scale_reduce" => 1,
            "scale_add" => 3,
            "overlay" => 4,
            _ => 2,
        }
    }

    pub fn owns(&self, order: &OrderSpec) -> bool {
        self.active.contains_key(&order.id)
    }

    fn is_protective(&self, order: &OrderSpec) -> bool {
        self.active
            .get(&order.id)
            .is_some_and(|meta| match meta.source {
                Source::Exit(index) => self.rules.exit[index].protective,
                Source::Scale(_) => false,
            })
    }

    pub fn prepare_fill(
        &self,
        order: &mut OrderSpec,
        held: f64,
        tracker: &PositionTracker,
    ) -> bool {
        let s = order.symbol_idx;
        let symbol = &self.symbols[s];
        if let Some(meta) = self.active.get(&order.id) {
            if meta.generation != tracker.generation() {
                return false;
            }
            if let Some(max_units) = meta.max_units {
                if symbol.activity >= Activity::Rule || !adds_to_position(order.side, held) {
                    return false;
                }
                let room = (max_units * tracker.unit_qty() - held.abs()).max(0.0);
                order.quantity = order.quantity.min(room);
            } else if meta.activity == Activity::ScaleReduce
                && symbol.activity == Activity::ExitClose
            {
                return false;
            }
        } else if symbol.activity == Activity::ExitClose
            || symbol.activity == Activity::ScaleReduce
            || (!order.reduce_only && self.blocks_entry(s) && !adds_to_position(order.side, held))
            || (reason_code(&order.reason) == "entry_rule"
                && (symbol.closed_by_lifecycle
                    || (held.abs() > POSITION_TOLERANCE && !adds_to_position(order.side, held))))
            || (reason_code(&order.reason) == "overlay" && self.blocks_overlay(s))
        {
            return false;
        }
        order.quantity > POSITION_TOLERANCE
    }

    pub fn decision_bar(&self, order: &OrderSpec) -> Option<usize> {
        self.active.get(&order.id).map(|meta| meta.decision_bar)
    }

    pub fn record_fill(&mut self, order: &OrderSpec, t: usize, position_closed: bool) {
        let s = order.symbol_idx;
        if let Some(meta) = self.active.get(&order.id).copied() {
            self.mark(s, meta.activity);
            self.symbols[s].closed_by_lifecycle |= position_closed;
            if let Source::Exit(index) = meta.source
                && let Some(cooldown) = self.rules.exit[index].cooldown
            {
                self.symbols[s].cooldown.record_exit(cooldown, t);
            }
        } else if matches!(reason_code(&order.reason), "rule_exit" | "entry_rule") {
            self.mark_rule(s);
        }
    }

    pub fn retire(&mut self, book: &mut OrderBook, positions: &[PositionTracker]) {
        book.retain(|order, _| {
            let s = order.symbol_idx;
            self.active.get(&order.id).map_or_else(
                || {
                    !(reason_code(&order.reason) == "entry_rule"
                        && (self.symbols[s].closed_by_lifecycle || self.blocks_entry(s)))
                },
                |meta| {
                    meta.generation == positions[s].generation()
                        && !(meta.activity == Activity::ScaleAdd
                            && self.symbols[s].activity >= Activity::ScaleReduce)
                },
            )
        });
        let pending: HashSet<_> = book
            .pending()
            .iter()
            .map(|order| order.id.as_str())
            .collect();
        self.active.retain(|id, _| pending.contains(id.as_str()));
    }

    pub fn submit_reductions(
        &mut self,
        t: usize,
        account: &RuleAccount<'_>,
        positions: &[PositionTracker],
        book: &mut OrderBook,
    ) -> Result<()> {
        // Replace dormant protective orders. Triggered remainders retain their original quantity and cooldown.
        book.retain(|order, triggered| triggered || !self.is_protective(order));
        for (s, &held) in account.quantities.iter().enumerate() {
            let generation = positions[s].generation();
            let symbol = &mut self.symbols[s];
            if symbol.generation != generation {
                symbol.generation = generation;
                symbol.once.fill(false);
            }
            if held.abs() <= POSITION_TOLERANCE {
                continue;
            }
            let point = RulePoint {
                t,
                s,
                n: positions.len(),
                state: account.state,
            };
            let side = if held > 0.0 {
                TradeSide::Sell
            } else {
                TradeSide::Buy
            };
            let mut signal = None;
            for (i, rule) in self.rules.exit.iter().enumerate() {
                if !rule.when.is_none_or(|when| condition(when, &point)) {
                    continue;
                }
                let (activity, fraction) = exit_size(rule.action);
                if rule.protective {
                    self.submit_exit(
                        book,
                        &point,
                        i,
                        generation,
                        side,
                        held.abs() * fraction,
                        activity,
                    )?;
                } else if signal.is_none_or(|(_, prior, size)| (activity, fraction) > (prior, size))
                {
                    signal = Some((i, activity, fraction));
                }
            }
            if let Some((i, activity, fraction)) = signal {
                self.mark(s, activity);
                self.submit_exit(
                    book,
                    &point,
                    i,
                    generation,
                    side,
                    held.abs() * fraction,
                    activity,
                )?;
            }
            if self.symbols[s].activity != Activity::ExitClose {
                for (i, scale) in self.rules.scale.iter().enumerate() {
                    let ScaleAction::Reduce { fraction } = *scale.action else {
                        continue;
                    };
                    if self.eligible_scale(book, &point, i) {
                        let meta = ActiveOrder {
                            source: Source::Scale(i),
                            generation,
                            decision_bar: t,
                            max_units: None,
                            activity: Activity::ScaleReduce,
                        };
                        if self.submit(
                            book,
                            &point,
                            side,
                            held.abs() * fraction,
                            scale.order,
                            meta,
                        )? {
                            self.mark(s, Activity::ScaleReduce);
                        }
                    }
                }
            }
        }
        book.retain(|order, _| {
            self.active.get(&order.id).is_none_or(|meta| {
                meta.activity != Activity::ScaleAdd
                    || self.symbols[order.symbol_idx].activity < Activity::ScaleReduce
            })
        });
        Ok(())
    }

    fn pending_source(&self, book: &OrderBook, s: usize, source: Source) -> bool {
        book.pending().iter().any(|order| {
            order.symbol_idx == s
                && self
                    .active
                    .get(&order.id)
                    .is_some_and(|meta| meta.source == source)
        })
    }

    fn eligible_scale(&self, book: &OrderBook, point: &RulePoint<'_>, i: usize) -> bool {
        !self.symbols[point.s].once[i]
            && !self.pending_source(book, point.s, Source::Scale(i))
            && condition(self.rules.scale[i].when, point)
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_exit(
        &mut self,
        book: &mut OrderBook,
        point: &RulePoint<'_>,
        i: usize,
        generation: usize,
        side: TradeSide,
        quantity: f64,
        activity: Activity,
    ) -> Result<()> {
        let source = Source::Exit(i);
        let same_source = |order: &OrderSpec| {
            order.symbol_idx == point.s
                && self
                    .active
                    .get(&order.id)
                    .is_some_and(|meta| meta.source == source)
        };
        book.retain(|order, triggered| triggered || !same_source(order));
        if book.has_triggered(same_source) {
            return Ok(());
        }
        let meta = ActiveOrder {
            source,
            generation,
            decision_bar: point.t,
            max_units: None,
            activity,
        };
        self.submit(book, point, side, quantity, self.rules.exit[i].order, meta)?;
        Ok(())
    }

    pub fn submit_adds(
        &mut self,
        t: usize,
        account: &RuleAccount<'_>,
        positions: &[PositionTracker],
        book: &mut OrderBook,
        exposure: f64,
    ) -> Result<()> {
        if exposure <= 0.0 || account.equity <= 0.0 || self.rules.scale.is_empty() {
            return Ok(());
        }
        let panel = self.rules.panel;
        let n = positions.len();
        let weight_per_qty =
            |s| panel.close[panel.idx(t, s)] * account.multipliers[s] / account.equity;
        let mut committed: Vec<_> = account
            .quantities
            .iter()
            .zip(account.weights.iter())
            .enumerate()
            .map(|(s, (&held, &weight))| {
                let value = weight_per_qty(s);
                if value.is_finite() && value > 0.0 {
                    held * value
                } else {
                    weight
                }
            })
            .collect();
        let mut reserved = vec![0.0; n];
        for pending in book.pending() {
            let s = pending.symbol_idx;
            let unit_weight = weight_per_qty(s);
            if !unit_weight.is_finite() || unit_weight <= 0.0 {
                continue;
            }
            if !pending.reduce_only {
                committed[s] += signed_qty(pending) * unit_weight;
                if self
                    .active
                    .get(&pending.id)
                    .is_some_and(|meta| meta.max_units.is_some())
                {
                    reserved[s] += pending.quantity;
                }
            }
            if let Some(child) = &pending.on_full_close {
                committed[s] = signed_qty(child) * unit_weight;
            }
        }
        let mut entries = vec![0.0; n];
        let mut proposals = Vec::new();
        for (s, &held) in account.quantities.iter().enumerate() {
            let unit_weight = weight_per_qty(s);
            if held.abs() <= POSITION_TOLERANCE
                || self.symbols[s].activity != Activity::None
                || !unit_weight.is_finite()
                || unit_weight <= 0.0
            {
                continue;
            }
            let point = RulePoint {
                t,
                s,
                n,
                state: account.state,
            };
            let side = if held > 0.0 {
                TradeSide::Buy
            } else {
                TradeSide::Sell
            };
            let unit_qty = positions[s].unit_qty();
            for (i, scale) in self.rules.scale.iter().enumerate() {
                let ScaleAction::AddUnits { units, max_units } = *scale.action else {
                    continue;
                };
                let current = (held.abs() + reserved[s]) / unit_qty;
                let add = units.min((max_units - current).max(0.0));
                if add <= POSITION_TOLERANCE || !self.eligible_scale(book, &point, i) {
                    continue;
                }
                let Some(kind) = scale.order.at(&point) else {
                    self.invalid_price += 1;
                    continue;
                };
                let quantity = add * unit_qty * exposure;
                if !quantity.is_finite() || quantity <= POSITION_TOLERANCE {
                    continue;
                }
                let meta = ActiveOrder {
                    source: Source::Scale(i),
                    generation: positions[s].generation(),
                    decision_bar: t,
                    max_units: Some(max_units),
                    activity: Activity::ScaleAdd,
                };
                reserved[s] += quantity;
                entries[s] += quantity.copysign(held) * unit_weight;
                proposals.push((s, side, quantity, kind, meta));
            }
        }
        if proposals.is_empty() {
            return Ok(());
        }
        let raw = entries.clone();
        self.limit_additions(t, &committed, &mut entries);
        if let Some(cap) = self.rules.budget.max_turnover {
            cap_turnover(&mut entries, &vec![0.0; n], cap);
        }
        for (s, side, quantity, kind, meta) in proposals {
            let quantity = quantity * (entries[s] / raw[s]).clamp(0.0, 1.0);
            if quantity > POSITION_TOLERANCE {
                self.enqueue(book, s, side, quantity, kind, meta)?;
                self.mark(s, Activity::ScaleAdd);
            }
        }
        Ok(())
    }

    /// Recheck outstanding additions against the account at their fill, using
    /// the submitting decision's grouping. Only the increment is resizable.
    pub fn cap_add_fill(
        &mut self,
        order: &mut OrderSpec,
        existing: &[f64],
        entries: &mut [f64],
        weight_per_qty: f64,
    ) -> bool {
        if !weight_per_qty.is_finite() || weight_per_qty <= 0.0 {
            return false;
        }
        let s = order.symbol_idx;
        entries[s] = signed_qty(order) * weight_per_qty;
        self.limit_additions(self.active[&order.id].decision_bar, existing, entries);
        order.quantity = order.quantity.min(entries[s].abs() / weight_per_qty);
        entries[s] = 0.0;
        order.quantity > POSITION_TOLERANCE
    }

    fn limit_additions(&mut self, t: usize, existing: &[f64], entries: &mut [f64]) {
        let budget = self.rules.budget;
        self.unreachable_budget |= apply_new_entry_limits(
            self.rules.panel,
            t,
            budget,
            existing,
            entries,
            &BTreeMap::new(),
        );
        if let Some(cap) = budget.max_position_weight {
            for (entry, &held) in entries.iter_mut().zip(existing) {
                *entry = entry
                    .abs()
                    .min((cap - held.abs()).max(0.0))
                    .copysign(*entry);
            }
        }
    }

    fn submit(
        &mut self,
        book: &mut OrderBook,
        point: &RulePoint<'_>,
        side: TradeSide,
        quantity: f64,
        spec: RuleOrder<'_>,
        meta: ActiveOrder,
    ) -> Result<bool> {
        if !quantity.is_finite() || quantity <= POSITION_TOLERANCE {
            return Ok(false);
        }
        let Some(kind) = spec.at(point) else {
            self.invalid_price += 1;
            return Ok(false);
        };
        self.enqueue(book, point.s, side, quantity, kind, meta)?;
        Ok(true)
    }

    fn enqueue(
        &mut self,
        book: &mut OrderBook,
        s: usize,
        side: TradeSide,
        quantity: f64,
        kind: (OrderKind, TimeInForce),
        meta: ActiveOrder,
    ) -> Result<()> {
        let (reason, index, source) = match meta.source {
            Source::Exit(index) => ("exit", index, OrderSource::ExitRule(index, kind.0)),
            Source::Scale(index) => match self.rules.scale[index].action {
                ScaleAction::AddUnits { .. } => ("scale_add", index, OrderSource::ScaleAdd(index)),
                ScaleAction::Reduce { .. } => ("scale_reduce", index, OrderSource::ScaleReduce(index)),
            },
        };
        let mut submitted = order(meta.decision_bar, s, side, quantity, kind, reason);
        submitted.id.push_str(&format!(":{index}"));
        submitted.reduce_only = meta.max_units.is_none();
        if let Source::Exit(i) = meta.source
            && self.rules.exit[i].protective
        {
            submitted.oco_group = Some(format!("exit_oco:{}:{s}", meta.decision_bar));
        }
        let id = submitted.id.clone();
        book.submit_attributed(submitted, source, None)?;
        self.active.insert(id, meta);
        if let Source::Scale(i) = meta.source
            && self.rules.scale[i].once
        {
            self.symbols[s].once[i] = true;
        }
        Ok(())
    }

    pub fn append_warnings(&self, warnings: &mut Vec<String>) {
        if self.invalid_price > 0 {
            warnings.push(format!(
                "scale and exit skipped {} orders with an invalid stop or limit price",
                self.invalid_price
            ));
        }
        if self.unreachable_budget {
            warnings.push(
                "budget net exposure bound could not be reached by reducing scale additions".into(),
            );
        }
    }
}

fn condition(expression: &StateExpression<'_>, point: &RulePoint<'_>) -> bool {
    expression.eval(point.t, Some(point.s), point.n, point.state) > 0.0
}

fn exit_size(action: &ExitAction) -> (Activity, f64) {
    match action {
        ExitAction::Close => (Activity::ExitClose, 1.0),
        ExitAction::Reduce { fraction } => (Activity::ExitReduce, *fraction),
    }
}

fn signed_qty(order: &OrderSpec) -> f64 {
    if order.side == TradeSide::Buy {
        order.quantity
    } else {
        -order.quantity
    }
}

pub(super) fn adds_to_position(side: TradeSide, held: f64) -> bool {
    held.abs() > POSITION_TOLERANCE && (held > 0.0) == (side == TradeSide::Buy)
}

pub(super) fn reduction_target(target: f64, held: f64) -> f64 {
    if held * target > 0.0 {
        target.abs().min(held.abs()).copysign(held)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{account_context, spec_top1};
    use crate::{
        BacktestOutput, RuleMatrices, RunContext, resolve_strategy,
        run_resolved_strategy_with_state,
    };
    use chrono::{Days, NaiveDate};
    use qb_schema::{
        BudgetSpec, OverlayRule, RebalanceConfig, RebalanceTrigger, RuleClause, RuleTimeInForce,
        ScaleRule, SelectSpec, SelectionRule, SizingSpec, TradeRecord,
    };

    const QUIET: [f64; 4] = [100.0, 101.0, 99.0, 100.0];

    fn panel<const N: usize>(bars: &[[[f64; 4]; N]]) -> MarketPanel {
        let start = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let dates = (0..bars.len())
            .map(|t| (start + Days::new(t as u64)).to_string())
            .collect();
        let symbols = (0..N)
            .map(|s| format!("US:{}", char::from(b'A' + s as u8)))
            .collect();
        let col = |i| bars.iter().flatten().map(|row| row[i]).collect();
        let len = bars.len() * N;
        let mut panel = MarketPanel::from_prices(
            dates,
            symbols,
            col(0),
            col(3),
            vec![0.; len],
            vec![true; len],
        );
        panel.high = col(1);
        panel.low = col(2);
        panel.extra.insert(
            "tag".into(),
            (0..bars.len()).flat_map(|t| [t as f64; N]).collect(),
        );
        panel
    }

    fn context(panel: &MarketPanel) -> RunContext {
        let mut ctx = account_context(panel);
        ctx.execution.commission_bps = 0.0;
        ctx.execution.cash_rate_annual = 0.0;
        ctx.execution.borrow_rate_annual = Some(0.0);
        ctx.execution.signal_lag_bars = 1;
        ctx.execution.fill_price = qb_schema::FillPrice::NextOpen;
        let account = ctx.execution.account.as_mut().unwrap();
        account.initial_margin_rate = Some(0.25);
        account.maintenance_margin_rate = Some(0.2);
        ctx
    }

    fn run(panel: &MarketPanel, portfolio: PortfolioConfig, ctx: &RunContext) -> BacktestOutput {
        let mut spec = spec_top1("lifecycle");
        spec.spec_version = Some(2);
        spec.portfolio = portfolio;
        if !matches!(spec.portfolio.select, Some(SelectSpec::Rank { .. })) {
            spec.signals.clear();
        }
        let strategy =
            resolve_strategy(&spec, ctx.execution.clone(), &panel.market, panel.timeframe).unwrap();
        let mut inputs = Vec::new();
        let mut collect = |when: Option<&String>, order: Option<&RuleOrderSpec>| {
            inputs.extend(when.cloned());
            if let Some(RuleOrderSpec::Stop { price, .. } | RuleOrderSpec::Limit { price, .. }) =
                order
            {
                inputs.push(price.clone());
            }
        };
        for rule in &spec.portfolio.scale {
            collect(Some(&rule.when), rule.order.as_ref());
        }
        for rule in &spec.portfolio.exit {
            match rule {
                ExitRule::Signal { when, order, .. } => collect(Some(when), order.as_ref()),
                ExitRule::Order { when, order, .. } => collect(when.as_ref(), Some(order)),
            }
        }
        let mut rule_matrices = HashMap::new();
        if let Some(SelectSpec::Rule {
            entry_long,
            entry_short,
            exit_long,
            exit_short,
        }) = &spec.portfolio.select
        {
            for clause in [entry_long, entry_short, exit_long, exit_short]
                .into_iter()
                .flatten()
            {
                if qb_dsl::analyze(&clause.when).unwrap().uses_state {
                    collect(Some(&clause.when), clause.order.as_ref());
                } else {
                    rule_matrices.insert(
                        clause.when.clone(),
                        qb_dsl::eval(panel, &clause.when).unwrap(),
                    );
                }
            }
        }
        inputs.extend(spec.portfolio.overlay.iter().map(|rule| rule.when.clone()));
        inputs.sort_unstable();
        inputs.dedup();
        let compiled: HashMap<_, _> = inputs
            .into_iter()
            .map(|input| {
                let expr =
                    qb_dsl::compile_stateful(&input, &panel.market, panel.timeframe).unwrap();
                let slots: Vec<_> = expr
                    .slots
                    .iter()
                    .map(|slot| qb_dsl::eval(panel, slot).unwrap())
                    .collect();
                (input, (expr, slots))
            })
            .collect();
        let states = compiled
            .iter()
            .map(|(input, (expression, slots))| {
                (
                    input.clone(),
                    StateExpression {
                        expression,
                        slots: slots.iter().map(Vec::as_slice).collect(),
                    },
                )
            })
            .collect();
        let matrices: RuleMatrices = rule_matrices
            .iter()
            .map(|(input, values)| (input.clone(), values.as_slice()))
            .collect();
        let factor: Vec<_> = (0..panel.n_dates())
            .flat_map(|_| (0..panel.n_symbols()).map(|s| -(s as f64)))
            .collect();
        run_resolved_strategy_with_state(
            panel,
            &HashMap::from([("f".into(), factor)]),
            &[],
            &matrices,
            &states,
            &strategy,
            ctx,
            &HashMap::new(),
            "lifecycle",
            0,
            &|| false,
        )
        .unwrap()
    }

    fn at(panel: &MarketPanel, trades: &[TradeRecord], expected: &[(usize, &str, f64)]) {
        assert_eq!(trades.len(), expected.len(), "{trades:#?}");
        for (trade, &(bar, reason, qty)) in trades.iter().zip(expected) {
            assert_eq!(trade.date, panel.bar_label(bar), "{trade:?}");
            assert_eq!(trade.reason, reason);
            let actual = trade.quantity.unwrap();
            assert!((actual - qty).abs() < 1e-9, "{actual} vs {qty}");
        }
    }

    fn make_portfolio() -> PortfolioConfig {
        let mut portfolio = spec_top1("lifecycle").portfolio;
        portfolio.direction = None;
        portfolio.selection = None;
        portfolio.weighting = None;
        portfolio.rebalance = None;
        portfolio.allow_leverage = None;
        portfolio.budget = Some(BudgetSpec {
            gross_max: Some(3.),
            ..Default::default()
        });
        portfolio
    }

    fn fixed(weight: f64, every: u32) -> PortfolioConfig {
        let mut portfolio = make_portfolio();
        portfolio.sizing = Some(SizingSpec::Fixed {
            weights: BTreeMap::from([("US:A".into(), weight)]),
        });
        portfolio.rebalance_config = Some(schedule(every));
        portfolio
    }

    fn schedule(n: u32) -> RebalanceConfig {
        RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n },
            drift_trigger: None,
            min_trade_weight: None,
        }
    }

    fn clause(when: &str) -> Option<RuleClause> {
        Some(RuleClause {
            when: when.into(),
            order: None,
        })
    }

    fn rule(entry: &str) -> PortfolioConfig {
        let mut portfolio = fixed(1.0, 1);
        portfolio.rebalance_config = None;
        select_rule(&mut portfolio, [Some(entry), None, None, None]);
        portfolio
    }

    fn select_rule(portfolio: &mut PortfolioConfig, clauses: [Option<&str>; 4]) {
        let [entry_long, entry_short, exit_long, exit_short] =
            clauses.map(|when| when.and_then(clause));
        portfolio.select = Some(SelectSpec::Rule {
            entry_long,
            entry_short,
            exit_long,
            exit_short,
        });
    }

    fn rank(n: u32) -> PortfolioConfig {
        let mut portfolio = make_portfolio();
        portfolio.sizing = Some(SizingSpec::Equal);
        portfolio.select = Some(SelectSpec::Rank {
            long: Some(SelectionRule::TopN { n: 1 }),
            short: None,
            group_by: None,
            per_group_n: None,
        });
        portfolio.rebalance_config = Some(schedule(n));
        portfolio
    }

    fn add(when: &str, units: f64, max_units: f64) -> ScaleRule {
        ScaleRule {
            when: when.into(),
            action: ScaleAction::AddUnits { units, max_units },
            once: false,
            order: None,
        }
    }

    fn reduce(when: &str, fraction: f64) -> ScaleRule {
        ScaleRule {
            when: when.into(),
            action: ScaleAction::Reduce { fraction },
            once: false,
            order: None,
        }
    }

    fn signal(when: &str, action: ExitAction, cooldown: Option<CooldownSpec>) -> ExitRule {
        ExitRule::Signal {
            when: when.into(),
            action,
            order: None,
            cooldown,
        }
    }

    fn stop(price: &str, when: Option<&str>, cooldown: Option<CooldownSpec>) -> ExitRule {
        ExitRule::Order {
            order: RuleOrderSpec::Stop {
                price: price.into(),
                tif: Some(RuleTimeInForce::Gtc),
            },
            action: ExitAction::Close,
            when: when.map(str::to_owned),
            cooldown,
        }
    }

    fn limit(price: &str, tif: RuleTimeInForce) -> RuleOrderSpec {
        RuleOrderSpec::Limit {
            price: price.into(),
            tif: Some(tif),
        }
    }

    #[test]
    fn scale_caps_units_and_budget_without_resizing_the_existing_position() {
        let panel = panel(&[[QUIET]; 6]);
        for long in [true, false] {
            let sign = if long { 1.0 } else { -1.0 };
            let mut portfolio = rule("tag == 0");
            select_rule(
                &mut portfolio,
                if long {
                    [Some("tag == 0"), None, None, None]
                } else {
                    [None, Some("tag == 0"), None, None]
                },
            );
            portfolio.scale = vec![add("pos.bars_held >= 1 and portfolio.nav == 1", 2., 2.5)];
            let ctx = context(&panel);
            let full = run(&panel, portfolio.clone(), &ctx);
            // Decision 0 enters on bar 1, whose close requests the 15-share increment.
            at(
                &panel,
                &full.trades,
                &[(1, "entry_rule", 10. * sign), (2, "scale_add:0", 15. * sign)],
            );

            let budget = portfolio.budget.as_mut().unwrap();
            budget.max_position_weight = Some(1.2);
            budget.gross_max = Some(1.2);
            let capped = run(&panel, portfolio, &ctx);
            at(
                &panel,
                &capped.trades,
                &[(1, "entry_rule", 10. * sign), (2, "scale_add:0", 2. * sign)],
            );
        }
    }

    #[test]
    fn once_is_consumed_on_submission_and_resets_after_a_close_or_reversal() {
        let panel = panel(&[[QUIET]; 11]);
        let ctx = context(&panel);
        let mut portfolio = rule("tag == 0 or tag == 6");
        portfolio.scale = vec![ScaleRule {
            once: true,
            ..add("true", 1., 4.)
        }];
        portfolio.exit = vec![signal("tag == 4", ExitAction::Close, None)];
        let out = run(&panel, portfolio.clone(), &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (2, "scale_add:0", 10.),
                (5, "rule_exit:0", -20.),
                (7, "entry_rule", 10.),
                (8, "scale_add:0", 10.),
            ],
        );

        portfolio.exit.clear();
        select_rule(
            &mut portfolio,
            [Some("tag == 0"), Some("tag == 4"), Some("tag == 4"), None],
        );
        let out = run(&panel, portfolio.clone(), &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (2, "scale_add:0", 10.),
                (5, "rule_exit", -20.),
                (5, "entry_rule", -10.),
                (6, "scale_add:0", -10.),
            ],
        );

        select_rule(&mut portfolio, [Some("tag == 0"), None, None, None]);
        portfolio.scale[0].order =
            Some(limit("where(tag == 1, 50, 100)", RuleTimeInForce::NextBar));
        let out = run(&panel, portfolio, &ctx);
        at(&panel, &out.trades, &[(1, "entry_rule", 10.)]);
    }

    #[test]
    fn scale_reduction_and_exit_close_take_priority_over_lower_actions() {
        let panel = panel(&[[QUIET]; 6]);
        let mut portfolio = rule("tag == 0");
        select_rule(
            &mut portfolio,
            [Some("tag == 0"), Some("tag == 1"), Some("tag == 1"), None],
        );
        portfolio.scale = vec![add("tag == 1", 1., 3.), reduce("tag == 1", 0.5)];
        portfolio.overlay = vec![OverlayRule {
            when: "portfolio.gross > 0.75".into(),
            symbol: None,
            exposure: 0.5,
        }];
        let ctx = context(&panel);
        let reduced = run(&panel, portfolio.clone(), &ctx);
        at(
            &panel,
            &reduced.trades,
            &[(1, "entry_rule", 10.), (2, "scale_reduce:1", -5.)],
        );

        portfolio.exit = vec![
            signal("tag == 1", ExitAction::Reduce { fraction: 0.9 }, None),
            signal("tag == 1", ExitAction::Close, None),
        ];
        let closed = run(&panel, portfolio, &ctx);
        at(
            &panel,
            &closed.trades,
            &[(1, "entry_rule", 10.), (2, "rule_exit:1", -10.)],
        );
    }

    #[test]
    fn exit_reductions_choose_largest_fraction_then_rule_index_and_block_adds() {
        let panel = panel(&[[QUIET]; 8]);
        let mut portfolio = rule("tag == 0");
        portfolio.scale = vec![add("tag == 1", 1., 3.)];
        portfolio.exit = vec![
            signal("tag == 1", ExitAction::Reduce { fraction: 0.25 }, None),
            signal("tag == 1", ExitAction::Reduce { fraction: 0.5 }, None),
            ExitRule::Signal {
                when: "tag == 1".into(),
                action: ExitAction::Reduce { fraction: 0.5 },
                order: Some(limit("1000", RuleTimeInForce::NextBar)),
                cooldown: None,
            },
        ];
        let out = run(&panel, portfolio, &context(&panel));
        at(
            &panel,
            &out.trades,
            &[(1, "entry_rule", 10.), (2, "rule_exit:1", -5.)],
        );
    }

    #[test]
    fn trailing_stop_and_take_profit_are_oco_on_both_sides() {
        for long in [true, false] {
            let mut bars = [[QUIET]; 6];
            bars[1] = [[100., 150., 50., 100.]];
            bars[2] = if long {
                [[100., 120., 95., 116.]]
            } else {
                [[100., 105., 80., 84.]]
            };
            bars[3] = if long {
                [[116., 127., 105., 112.]]
            } else {
                [[84., 95., 73., 87.]]
            };
            let panel = panel(&bars);
            let mut portfolio = rule("tag == 0");
            if !long {
                select_rule(&mut portfolio, [None, Some("tag == 0"), None, None]);
            }
            portfolio.exit = vec![
                stop(
                    "where(pos.side > 0, pos.peak_price * 0.9, pos.trough_price * 1.1)",
                    None,
                    None,
                ),
                ExitRule::Order {
                    order: limit("where(pos.side > 0, 125, 75)", RuleTimeInForce::Gtc),
                    action: ExitAction::Close,
                    when: None,
                    cooldown: None,
                },
            ];
            let out = run(&panel, portfolio, &context(&panel));
            let sign = if long { 1. } else { -1. };
            // Entry bar extremes were 150/50. The bar 1 close places a 90/110 stop.
            // Bar 2 updates it to 108/88, which wins the two-leg touch on bar 3.
            at(
                &panel,
                &out.trades,
                &[(1, "entry_rule", 10. * sign), (3, "stop:0", -10. * sign)],
            );
            assert!((out.trades[1].price - if long { 108. } else { 88. }).abs() < 1e-10);
        }
    }

    #[test]
    fn entry_bar_extrema_and_fixed_entry_atr_feed_later_decisions() {
        let mut bars = [[QUIET]; 25];
        bars[21] = [[100., 150., 50., 100.]];
        bars[22] = [[100., 110., 95., 100.]];
        let panel = panel(&bars);
        for window in [20, 3] {
            let mut portfolio = if window == 20 {
                fixed(1., 30)
            } else {
                rule("tag == 20")
            };
            if window == 3 {
                portfolio.sizing = Some(SizingSpec::AtrRisk {
                    atr_window: "3".into(),
                    stop_atr: 1.,
                    risk_per_trade: 0.02,
                });
            }
            portfolio.scale = vec![reduce(
                "tag == 21 and pos.peak_price == 100 and pos.trough_price == 100 and pos.mfe == 0",
                0.25,
            )];
            let atr = (2. * (window as f64 - 1.) + 100.) / window as f64;
            portfolio.exit = vec![signal(
                &format!(
                    "tag == 22 and abs(pos.mfe_atr - {}) < 0.000001 and abs(pos.mae_atr - {}) < 0.000001",
                    10. / atr,
                    5. / atr
                ),
                ExitAction::Close,
                None,
            )];
            let mut ctx = context(&panel);
            ctx.window.in_sample[0] = panel.bar_label(20);
            let out = run(&panel, portfolio, &ctx);
            let entry_reason = if window == 20 {
                "entry_rank"
            } else {
                "entry_rule"
            };
            at(
                &panel,
                &out.trades,
                &[
                    (21, entry_reason, 10.),
                    (22, "scale_reduce:0", -2.5),
                    (23, "rule_exit:0", -7.5),
                ],
            );
        }
    }

    #[test]
    fn triggered_exit_remainder_survives_replacement_and_regular_rebalance() {
        let mut bars = [[QUIET]; 7];
        bars[2] = [[100., 101., 85., 100.]];
        let mut panel = panel(&bars);
        panel.volume[2] = 4.;
        let mut ctx = context(&panel);
        ctx.execution.max_participation = Some(1.0);
        let mut portfolio = rank(1);
        portfolio.exit = vec![stop(
            "pos.peak_price * 0.9",
            None,
            Some(CooldownSpec::Bars { n: 2 }),
        )];
        let out = run(&panel, portfolio, &ctx);
        at(
            &panel,
            &out.trades,
            &[(1, "entry_rank", 10.), (2, "stop:0", -4.), (3, "stop:0", -6.)],
        );
        assert_eq!(out.trades[1].partial, Some(true));
        assert_eq!(out.trades[2].price, 100.);
    }

    #[test]
    fn cap_and_pending_sources_keep_partial_scale_additions_within_max_units() {
        let mut panel = panel(&[[QUIET]; 7]);
        panel.volume[1] = 10.;
        panel.volume[2] = 4.;
        let mut ctx = context(&panel);
        ctx.execution.max_participation = Some(1.0);
        let mut portfolio = rule("tag == 0");
        portfolio.scale = vec![add("true", 2., 2.5)];
        let out = run(&panel, portfolio, &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (2, "scale_add:0", 4.),
                (3, "scale_add:0", 11.),
            ],
        );
        assert_eq!(out.trades[1].partial, Some(true));
    }

    #[test]
    fn first_partial_entry_fill_sets_the_unit_for_later_scaling() {
        let mut panel = panel(&[[QUIET]; 6]);
        panel.volume[1] = 10.;
        let mut ctx = context(&panel);
        ctx.execution.max_participation = Some(1.0);
        let mut portfolio = rule("tag == 0");
        portfolio.sizing = fixed(2.0, 1).sizing;
        portfolio.scale = vec![add("tag == 2", 2., 2.5)];
        let out = run(&panel, portfolio, &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (2, "entry_rule", 10.),
                (3, "scale_add:0", 5.),
            ],
        );
        assert_eq!(out.trades[0].partial, Some(true));
    }

    #[test]
    fn invalid_prices_are_reported_without_submitting_orders() {
        let panel = panel(&[[QUIET]; 6]);
        let mut portfolio = rule("tag == 0");
        portfolio.scale = vec![ScaleRule {
            order: Some(limit("0", RuleTimeInForce::Gtc)),
            ..add("tag == 2", 1., 3.)
        }];
        portfolio.exit = vec![stop(
            "-1",
            Some("tag == 1"),
            Some(CooldownSpec::Bars { n: 2 }),
        )];
        let out = run(&panel, portfolio, &context(&panel));
        at(&panel, &out.trades, &[(1, "entry_rule", 10.)]);
        assert!(
            out.summary
                .snooping_guard
                .compliance_warnings
                .iter()
                .any(|warning| {
                    warning.contains(
                        "scale and exit skipped 2 orders with an invalid stop or limit price",
                    )
                })
        );
    }

    #[test]
    fn liquidation_has_priority_over_signal_and_working_exit() {
        let mut bars = [[QUIET]; 6];
        bars[2] = [[100., 101., 49., 50.]];
        bars[3] = [[50., 51., 39., 50.]];
        bars[4..].fill([[50., 51., 49., 50.]]);
        let panel = panel(&bars);
        let mut portfolio = rule("tag == 0");
        portfolio.sizing = fixed(1.8, 1).sizing;
        portfolio.scale = vec![reduce("tag == 2", 0.5)];
        portfolio.exit = vec![
            signal("tag == 2", ExitAction::Close, None),
            stop("40", None, None),
        ];
        let out = run(&panel, portfolio, &context(&panel));
        at(
            &panel,
            &out.trades,
            &[(1, "entry_rule", 18.), (3, "liquidation", -10.)],
        );
    }

    #[test]
    fn bars_cooldown_blocks_decisions_then_rank_uses_its_next_candidate() {
        let panel = panel(&[[QUIET, QUIET]; 8]);
        let exit = signal(
            "tag == 1",
            ExitAction::Close,
            Some(CooldownSpec::Bars { n: 2 }),
        );
        let mut rule_portfolio = rule("true");
        rule_portfolio.exit = vec![exit.clone()];
        let ctx = context(&panel);
        let out = run(&panel, rule_portfolio, &ctx);
        // Exit decided at 1 and filled at 2. Decision 5 is the first entry again.
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (2, "rule_exit:0", -10.),
                (6, "entry_rule", 10.),
            ],
        );
        let mut portfolio = rank(1);
        portfolio.exit = vec![exit.clone()];
        let out = run(&panel, portfolio, &ctx);
        assert_eq!(
            out.trades
                .iter()
                .map(|trade| trade.symbol.as_str())
                .collect::<Vec<_>>(),
            ["US:A", "US:A", "US:B", "US:A", "US:B"]
        );
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rank", 10.),
                (2, "rule_exit:0", -10.),
                (3, "entry_rank", 10.),
                (6, "entry_rank", 10.),
                (6, "rebalance_exit", -10.),
            ],
        );

        let mut fixed = fixed(1.0, 1);
        fixed.exit = vec![exit];
        let out = run(&panel, fixed, &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rank", 10.),
                (2, "rule_exit:0", -10.),
                (6, "entry_rank", 10.),
            ],
        );
    }

    #[test]
    fn next_rebalance_releases_on_the_first_decision_strictly_after_fill() {
        let panel = panel(&[[QUIET, QUIET]; 9]);
        let ctx = context(&panel);
        for (when, exit_fill, first_candidate, reentry) in
            [("tag == 1", 2, "US:A", 4), ("tag == 2", 3, "US:B", 7)]
        {
            let mut portfolio = rank(3);
            portfolio.exit = vec![signal(
                when,
                ExitAction::Close,
                Some(CooldownSpec::NextRebalance),
            )];
            let out = run(&panel, portfolio, &ctx);
            assert_eq!(out.trades[1].date, panel.bar_label(exit_fill));
            assert_eq!(out.trades[2].symbol, first_candidate);
            assert_eq!(out.trades[2].date, panel.bar_label(4));
            let next_a = out
                .trades
                .iter()
                .skip(2)
                .find(|trade| trade.symbol == "US:A")
                .unwrap();
            assert_eq!(next_a.date, panel.bar_label(reentry));
        }
    }

    #[test]
    fn unfilled_stops_do_not_start_cooldown_or_allow_old_adds_after_reversal() {
        let mut bars = [[QUIET]; 7];
        bars[3] = [[100., 101., 75., 100.]];
        let panel = panel(&bars);
        let ctx = context(&panel);
        let mut portfolio = rule("tag == 0");
        select_rule(
            &mut portfolio,
            [Some("tag == 0"), Some("tag == 2"), Some("tag == 2"), None],
        );
        portfolio.scale = vec![ScaleRule {
            order: Some(limit("80", RuleTimeInForce::Gtc)),
            ..add("pos.side > 0", 1., 3.)
        }];
        portfolio.exit = vec![stop(
            "50",
            Some("pos.side > 0"),
            Some(CooldownSpec::Bars { n: 3 }),
        )];
        let out = run(&panel, portfolio, &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (3, "rule_exit", -10.),
                (3, "entry_rule", -10.),
            ],
        );
    }

    #[test]
    fn rule_overlay_zero_retires_protection_and_allows_a_new_position_on_recovery() {
        let mut bars = [[QUIET]; 7];
        bars[3] = [[100., 101., 40., 100.]];
        let panel = panel(&bars);
        let mut portfolio = rule("tag == 0 or tag == 3");
        portfolio.exit = vec![stop("50", None, Some(CooldownSpec::Bars { n: 2 }))];
        portfolio.overlay = vec![OverlayRule {
            symbol: Some("US:A".into()),
            when: "tag == 1 or tag == 2".into(),
            exposure: 0.,
        }];
        let out = run(&panel, portfolio, &context(&panel));
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rule", 10.),
                (2, "overlay:0", -10.),
                (4, "entry_rule", 10.),
            ],
        );
    }

    #[test]
    fn rank_checks_lifecycle_between_rebalances_and_overlay_restores_fixed_exposure() {
        let panel = panel(&[[QUIET]; 8]);
        let ctx = context(&panel);
        let mut portfolio = rank(10);
        portfolio.scale = vec![add("tag == 2", 1., 3.)];
        portfolio.exit = vec![signal("tag == 4", ExitAction::Close, None)];
        let out = run(&panel, portfolio, &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rank", 10.),
                (3, "scale_add:0", 10.),
                (5, "rule_exit:0", -20.),
            ],
        );

        let mut fixed = fixed(1., 20);
        fixed.scale = vec![add("false", 1., 3.)];
        fixed.overlay = vec![OverlayRule {
            symbol: Some("US:A".into()),
            when: "tag == 2".into(),
            exposure: 0.,
        }];
        let out = run(&panel, fixed, &ctx);
        at(
            &panel,
            &out.trades,
            &[
                (1, "entry_rank", 10.),
                (3, "overlay:0", -10.),
                (4, "overlay", 10.),
            ],
        );
    }
}
