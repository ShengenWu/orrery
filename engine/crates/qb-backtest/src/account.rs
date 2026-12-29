use super::constraints::{self, LotSize, MinNotional, PriceLimits, TPlusOne};
use super::costs::{
    Costs, ExecutionCap, FeeQuote, FillCap, FillCapContext, ParticipationCap, unfilled_qty,
};
use super::lifecycle::{Lifecycle, reduction_target};
use super::orders::{
    IntrabarMode, OrderBook, OrderFill, OrderSchedule, OrderSettlement, POSITION_TOLERANCE, make_fill,
};
use super::rule::{RuleAccount, RuleWarnings};
use super::state::{PortfolioTracker, PositionTracker, SettledState};
use super::{
    BacktestCancelled, CallbackAction, OrderSource, OverlayRebalance, PendingRebalance, RebalancePlan,
    SettlementExpressions, SignalTargets, SimResult, TradeReason, benchmark_return, financing,
    callback_failure, callback_position, open_price, reason_code, rebalance_reason,
    update_basis_on_trade, vwap_next_return, vwap_price,
};
use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{
    AccountConfig, EquityPoint, ExecutionConfig, FillPrice, ImpactModel, InstrumentInfo,
    MarketConstraints, TradeRecord, TradeSide,
};
use std::collections::{HashMap, VecDeque};

pub fn validate_account_config(config: Option<&AccountConfig>, market: &str) -> Result<()> {
    let Some(config) = config else { return Ok(()) };
    ensure!(
        config.initial_capital.is_finite() && config.initial_capital > 0.0,
        "account.initial_capital must be finite and greater than 0"
    );
    let (initial, maintenance) = margin_rates(config, market);
    ensure!(
        0.0 < maintenance && maintenance <= initial && initial <= 1.0,
        "account margin rates must be finite and satisfy 0 < maintenance_margin_rate <= initial_margin_rate <= 1 after applying the {market} preset"
    );
    Ok(())
}

fn margin_rates(config: &AccountConfig, market: &str) -> (f64, f64) {
    let (initial, maintenance) = if market == "US" {
        (0.5, 0.25)
    } else {
        (1.0, 1.0)
    };
    (
        config.initial_margin_rate.unwrap_or(initial),
        config.maintenance_margin_rate.unwrap_or(maintenance),
    )
}

#[derive(Clone, Copy)]
struct InstrumentMeta {
    multiplier: f64,
    initial_rate: f64,
    maintenance_rate: f64,
    shortable: bool,
    lot_size: Option<f64>,
}

impl InstrumentMeta {
    fn for_market(market: &str, (initial_rate, maintenance_rate): (f64, f64)) -> Self {
        Self {
            multiplier: 1.0,
            initial_rate,
            maintenance_rate,
            shortable: matches!(market, "US" | "HK"),
            lot_size: None,
        }
    }

    fn with_adapter_info(mut self, info: &InstrumentInfo) -> Result<Self> {
        if let Some(multiplier) = info.multiplier {
            ensure!(
                multiplier.is_finite() && multiplier > 0.0,
                "{} multiplier must be finite and greater than 0",
                info.id
            );
            self.multiplier = multiplier;
        }
        if let Some(rate) = info.margin_rate {
            ensure!(
                rate.is_finite() && rate > 0.0 && rate <= 1.0,
                "{} margin_rate must be finite and within (0, 1]",
                info.id
            );
            // Preserve the account's maintenance-to-initial ratio on instrument overrides.
            self.maintenance_rate = rate * (self.maintenance_rate / self.initial_rate);
            self.initial_rate = rate;
        }
        self.shortable = info.shortable.unwrap_or(self.shortable);
        Ok(self)
    }
}

pub(super) struct Settings {
    initial_capital: f64,
    borrow_rate_annual: f64,
    instruments: Vec<InstrumentMeta>,
    min_commission: Option<f64>,
    sqrt_impact_k: Option<f64>,
    max_participation: Option<f64>,
    price_limits: Option<PriceLimits>,
    t_plus_one: bool,
    min_notional: Option<f64>,
}

impl Settings {
    pub(super) fn resolve(
        execution: &ExecutionConfig,
        panel: &MarketPanel,
        instruments: &HashMap<String, InstrumentInfo>,
        constraints: Option<&MarketConstraints>,
    ) -> Result<Option<Self>> {
        let constraints =
            constraints::resolve(constraints, &panel.market, execution.account.is_some())?;
        let Some(config) = &execution.account else {
            return Ok(None);
        };
        validate_account_config(Some(config), &panel.market)?;
        let account_rates = margin_rates(config, &panel.market);
        let instruments = panel
            .symbols
            .iter()
            .map(|symbol| {
                let market = symbol
                    .split_once(':')
                    .map(|(market, _)| market)
                    .unwrap_or(&panel.market);
                let mut meta = InstrumentMeta::for_market(market, account_rates);
                let info = instruments.get(symbol);
                if let Some(info) = info {
                    meta = meta.with_adapter_info(info)?;
                }
                if constraints
                    .as_ref()
                    .is_some_and(|rules| rules.lot_size == Some(true))
                {
                    let lot = info.and_then(|info| info.lot_size);
                    constraints::validate_lot_size(symbol, lot)?;
                    meta.lot_size = lot.or_else(|| (market == "CN").then_some(100.0));
                }
                Ok(meta)
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self {
            initial_capital: config.initial_capital,
            borrow_rate_annual: execution.borrow_rate_annual.unwrap_or_default(),
            instruments,
            min_commission: execution.min_commission,
            sqrt_impact_k: execution.impact.as_ref().map(|ImpactModel::Sqrt { k }| *k),
            max_participation: execution.max_participation,
            price_limits: constraints
                .as_ref()
                .map(|rules| PriceLimits::new(panel, rules.limit_pct)),
            t_plus_one: constraints
                .as_ref()
                .is_some_and(|rules| rules.t_plus_one == Some(true)),
            min_notional: constraints.and_then(|rules| rules.min_notional),
        }))
    }

    pub(super) fn costs(
        &self,
        total_bps: f64,
        commission_bps: f64,
        slip_and_spread_bps: f64,
    ) -> Costs {
        Costs::new(
            total_bps,
            commission_bps,
            slip_and_spread_bps,
            self.min_commission,
            self.sqrt_impact_k,
        )
    }
}

#[derive(Clone, Default)]
struct Position {
    quantity: f64,
    basis: Option<(usize, f64)>,
    last_fill: Option<f64>,
    last_close: Option<f64>,
    short_warning: bool,
}

impl Position {
    fn close_mark(&self) -> f64 {
        self.last_close.or(self.last_fill).unwrap_or(0.0)
    }

    fn last_tradable(&self) -> Option<f64> {
        self.last_close.filter(|px| *px > 0.0).or(self.last_fill)
    }
}

struct Ledger<'a> {
    cash: f64,
    positions: Vec<Position>,
    instruments: &'a [InstrumentMeta],
    costs: Costs,
    participation: Option<ParticipationCap>,
    market_rules: Option<MarketRules<'a>>,
    used_notional: Vec<f64>,
    missing_impact_inputs_count: usize,
    position_state: Vec<PositionTracker>,
    entry_atr: &'a [f64],
}

struct MarketRules<'a> {
    price_limits: &'a PriceLimits,
    t_plus_one: Option<TPlusOne>,
    min_notional: MinNotional,
}

impl MarketRules<'_> {
    fn temporary_cap(&self, order: FillCapContext<'_>) -> f64 {
        if let Some(t_plus_one) = &self.t_plus_one {
            ExecutionCap(&[self.price_limits, t_plus_one]).allowed_qty(order)
        } else {
            ExecutionCap(&[self.price_limits]).allowed_qty(order)
        }
    }

    fn eligible_qty(&self, order: FillCapContext<'_>, lot_size: &LotSize) -> (f64, f64) {
        let rounded = lot_size.allowed_qty(&order);
        let eligible = ExecutionCap(&[&self.min_notional]).allowed_qty(FillCapContext {
            requested_qty: rounded,
            ..order
        });
        (rounded, eligible)
    }
}

struct CappedFill {
    target: f64,
    remaining: f64,
    market_locked: bool,
}

struct RebalanceRemainder {
    delta: f64,
    generation: Option<usize>,
    decision_bar: usize,
    reason: Option<TradeReason>,
}

struct MarginOrder {
    symbol: usize,
    held: f64,
    reduced: f64,
    opening: f64,
    unit_notional: f64,
    unit_margin: f64,
    fee: FeeQuote,
}

impl Ledger<'_> {
    fn weight(&self, s: usize, price: f64, equity: f64) -> f64 {
        if equity > 0.0 {
            self.positions[s].quantity * price * self.instruments[s].multiplier / equity
        } else {
            0.0
        }
    }

    fn equity(&self, marks: &[f64]) -> f64 {
        self.cash
            + self
                .positions
                .iter()
                .zip(self.instruments)
                .zip(marks)
                .map(|((position, meta), &price)| position.quantity * price * meta.multiplier)
                .sum::<f64>()
    }

    fn close_margins(&self) -> (f64, f64) {
        self.positions.iter().zip(self.instruments).fold(
            (0.0, 0.0),
            |(init, maint), (position, meta)| {
                let notional = position.quantity.abs() * position.close_mark() * meta.multiplier;
                (
                    init + notional * meta.initial_rate,
                    maint + notional * meta.maintenance_rate,
                )
            },
        )
    }

    /// Apply reductions in full, then use available initial margin for new exposure.
    fn cap_opening_quantities(
        &self,
        proposed: &mut [f64],
        marks: &[f64],
        equity: f64,
        panel: &MarketPanel,
        decision_t: impl Fn(usize) -> Option<usize>,
    ) -> bool {
        let Some(cost_rate) = self.costs.linear_rate() else {
            return self.cap_openings_with_fees(proposed, marks, equity, panel, decision_t);
        };
        let (target_margin, total_fees) = self
            .positions
            .iter()
            .zip(self.instruments)
            .zip(marks)
            .zip(proposed.iter())
            .fold(
                (0.0, 0.0),
                |(margin, fees), (((position, meta), &price), &target)| {
                    let unit_notional = price * meta.multiplier;
                    (
                        margin + target.abs() * unit_notional * meta.initial_rate,
                        fees + (target - position.quantity).abs() * unit_notional * cost_rate,
                    )
                },
            );
        if target_margin + total_fees <= equity {
            return false;
        }
        let mut reduced = Vec::with_capacity(proposed.len());
        let mut committed = 0.0;
        let mut requested = 0.0;
        for (((position, meta), &price), &target) in self
            .positions
            .iter()
            .zip(self.instruments)
            .zip(marks)
            .zip(proposed.iter())
        {
            let held = position.quantity;
            let base = if held * target > 0.0 {
                held.signum() * held.abs().min(target.abs())
            } else {
                0.0
            };
            let unit_notional = price * meta.multiplier;
            committed +=
                unit_notional * (base.abs() * meta.initial_rate + (base - held).abs() * cost_rate);
            requested += (target - base).abs() * unit_notional * (meta.initial_rate + cost_rate);
            reduced.push(base);
        }
        if requested == 0.0 {
            return false;
        }
        let scale = ((equity - committed) / requested).clamp(0.0, 1.0);
        for (target, base) in proposed.iter_mut().zip(reduced) {
            *target = base + (*target - base) * scale;
        }
        scale < 1.0
    }

    fn cap_openings_with_fees(
        &self,
        proposed: &mut [f64],
        marks: &[f64],
        equity: f64,
        panel: &MarketPanel,
        decision_t: impl Fn(usize) -> Option<usize>,
    ) -> bool {
        let quotes: Vec<_> = proposed
            .iter()
            .enumerate()
            .filter_map(|(s, &target)| {
                let held = self.positions[s].quantity;
                (target != held).then(|| {
                    let reduced = if target.signum() == held.signum() {
                        held.signum() * held.abs().min(target.abs())
                    } else {
                        0.0
                    };
                    let unit_notional = marks[s] * self.instruments[s].multiplier;
                    let unit_margin = unit_notional * self.instruments[s].initial_rate;
                    MarginOrder {
                        symbol: s,
                        held,
                        reduced,
                        opening: target - reduced,
                        unit_notional,
                        unit_margin,
                        fee: self.costs.quote(panel, decision_t(s), s),
                    }
                })
            })
            .collect();
        let fixed_margin: f64 = proposed
            .iter()
            .enumerate()
            .filter(|&(s, &target)| target == self.positions[s].quantity)
            .map(|(s, target)| {
                target.abs()
                    * marks[s]
                    * self.instruments[s].multiplier
                    * self.instruments[s].initial_rate
            })
            .sum();
        let required = |scale: f64| {
            fixed_margin
                + quotes
                    .iter()
                    .map(|order| {
                        let target = order.reduced + order.opening * scale;
                        target.abs() * order.unit_margin
                            + order
                                .fee
                                .charge((target - order.held).abs() * order.unit_notional)
                    })
                    .sum::<f64>()
        };
        if required(1.0) <= equity || quotes.iter().all(|order| order.opening == 0.0) {
            return false;
        }
        // A minimum fee can jump at the first nonzero fill, while impact grows
        // nonlinearly. Keep reductions and find the largest affordable opening scale.
        let mut low = 0.0;
        let mut high = 1.0;
        for _ in 0..52 {
            let mid = (low + high) * 0.5;
            if required(mid) <= equity {
                low = mid;
            } else {
                high = mid;
            }
        }
        for order in quotes {
            proposed[order.symbol] = order.reduced + order.opening * low;
        }
        true
    }

    fn fill_context<'a>(
        &self,
        panel: &'a MarketPanel,
        t: usize,
        s: usize,
        price: f64,
        target: f64,
        is_liquidation: bool,
    ) -> FillCapContext<'a> {
        let current_qty = self.positions[s].quantity;
        let delta = target - current_qty;
        FillCapContext {
            panel,
            t,
            symbol_idx: s,
            side: if delta > 0.0 {
                TradeSide::Buy
            } else {
                TradeSide::Sell
            },
            requested_qty: delta.abs(),
            fill_price: price,
            multiplier: self.instruments[s].multiplier,
            current_qty,
            is_close_all: target == 0.0,
            is_liquidation,
            used_notional_on_symbol: self.used_notional[s],
        }
    }

    fn cap_fill(
        &self,
        panel: &MarketPanel,
        t: usize,
        s: usize,
        price: f64,
        target: f64,
        is_liquidation: bool,
    ) -> CappedFill {
        let order = self.fill_context(panel, t, s, price, target, is_liquidation);
        let delta = target - order.current_qty;
        let requested = order.requested_qty;
        let participation = self.participation.as_ref().map(|cap| cap as &dyn FillCap);
        let participating =
            ExecutionCap(participation.as_slice()).allowed_qty(FillCapContext { ..order });
        let Some(rules) = &self.market_rules else {
            let target = if participating < requested {
                order.current_qty + delta.signum() * participating
            } else {
                target
            };
            return CappedFill {
                target,
                remaining: unfilled_qty(requested, (target - order.current_qty).abs())
                    .copysign(delta),
                market_locked: false,
            };
        };
        let available = rules.temporary_cap(FillCapContext {
            requested_qty: participating,
            ..order
        });
        let lot_size = LotSize {
            lot: self.instruments[s].lot_size,
            tolerance: 1e-9,
        };
        let (rounded, allowed) = rules.eligible_qty(
            FillCapContext {
                requested_qty: available,
                ..order
            },
            &lot_size,
        );
        let remaining = if available < requested {
            let (_, eligible) = rules.eligible_qty(FillCapContext { ..order }, &lot_size);
            // Remove discarded tails from the original request. The difference
            // between the rounded sizes can include a whole lot held back by a cap.
            unfilled_qty(eligible, rounded)
        } else {
            0.0
        };
        CappedFill {
            target: if allowed == requested {
                target
            } else {
                order.current_qty + delta.signum() * allowed
            },
            remaining: remaining.copysign(delta),
            market_locked: is_liquidation && rules.temporary_cap(order) < requested,
        }
    }

    fn resize_after_margin(
        &self,
        panel: &MarketPanel,
        t: usize,
        s: usize,
        price: f64,
        target: f64,
    ) -> f64 {
        let Some(rules) = &self.market_rules else {
            return target;
        };
        let order = self.fill_context(panel, t, s, price, target, false);
        let lot_size = LotSize {
            lot: self.instruments[s].lot_size,
            tolerance: 0.0,
        };
        let (_, allowed) = rules.eligible_qty(FillCapContext { ..order }, &lot_size);
        if allowed == order.requested_qty {
            target
        } else {
            order.current_qty + (target - order.current_qty).signum() * allowed
        }
    }

    fn fill(
        &mut self,
        panel: &MarketPanel,
        s: usize,
        t: usize,
        decision_t: Option<usize>,
        price: f64,
        target: f64,
    ) -> (f64, Option<f64>, Option<usize>) {
        let position = &mut self.positions[s];
        if let Some(rules) = &mut self.market_rules
            && let Some(t_plus_one) = &mut rules.t_plus_one
            && target > position.quantity
        {
            t_plus_one.record_buy(s, position.quantity, target);
        }
        let notional = (target - position.quantity) * price * self.instruments[s].multiplier;
        let quote = self.costs.quote(panel, decision_t, s);
        self.missing_impact_inputs_count += usize::from(quote.missing_impact_inputs);
        self.used_notional[s] += notional.abs();
        let fee = quote.charge(notional.abs());
        self.cash -= notional + fee;
        let (pnl, days) = update_basis_on_trade(
            &mut position.basis,
            t,
            price,
            position.quantity,
            target,
            0.0,
        );
        position.quantity = target;
        if let Some(tracker) = self.position_state.get_mut(s) {
            let average = position.basis.map_or(f64::NAN, |(_, avg)| avg);
            tracker.fill(target, price, average, self.entry_atr[panel.idx(t, s)]);
        }
        (fee, pnl, days)
    }
}

pub(super) fn fill_at(panel: &MarketPanel, i: usize, fill_price: &FillPrice) -> Option<f64> {
    let price = match fill_price {
        FillPrice::NextOpen => open_price(panel, i),
        FillPrice::NextClose => panel.close[i],
        FillPrice::VwapNext => return vwap_price(panel, i),
    };
    (price.is_finite() && price > 0.0).then_some(price)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn simulate(
    settings: &Settings,
    boundaries: Option<&super::Boundaries>,
    panel: &MarketPanel,
    signal_targets: SignalTargets<'_>,
    rebalance: &RebalancePlan<'_>,
    reason_at: &dyn Fn(usize, usize) -> String,
    fill_price: &FillPrice,
    costs: Costs,
    cash_daily_rate: f64,
    bench_idx: Option<usize>,
    run_id: &str,
    record_trades: bool,
    range: (usize, usize),
    is_cancelled: &(dyn Fn() -> bool + Sync),
    orders: Option<OrderSchedule<'_>>,
    settlement: SettlementExpressions<'_>,
    turnover_cap: Option<f64>,
) -> Result<SimResult> {
    let n = panel.n_symbols();
    let SettlementExpressions { rules, overlay, lifecycle, entry_atr, track_portfolio, .. } = settlement;
    let segments = panel.segments_by_column();
    let mut lifecycle = lifecycle.map(Lifecycle::new);
    let mut book = Ledger {
        cash: settings.initial_capital,
        positions: vec![Position::default(); n],
        instruments: &settings.instruments,
        costs,
        participation: settings.max_participation.map(ParticipationCap),
        market_rules: settings
            .price_limits
            .as_ref()
            .map(|price_limits| MarketRules {
                price_limits,
                t_plus_one: settings.t_plus_one.then(|| TPlusOne(vec![0.0; n])),
                min_notional: MinNotional(settings.min_notional),
            }),
        used_notional: vec![0.0; n],
        missing_impact_inputs_count: 0,
        position_state: if entry_atr.is_empty() { Vec::new() } else { vec![PositionTracker::default(); n] },
        entry_atr,
    };
    let mut out = SimResult {
        liquidated: 0,
        had_short: false,
        equity_curve: Vec::with_capacity(range.1 - range.0 + 1),
        trades: Vec::new(),
        realized_weights: if record_trades {
            vec![0.0; panel.n_dates() * n]
        } else {
            Vec::new()
        },
        warnings: Vec::new(),
    };
    let mut pending = VecDeque::new();
    let mut portfolio = (track_portfolio || overlay.is_some()).then(|| PortfolioTracker::new(range.1 - range.0 + 1));
    let mut rule_exposure = 1.0;
    let mut overlay_rebalance = OverlayRebalance::default();
    let callback = signal_targets.callback();
    let mut order_book = if orders.is_some() || callback.is_some() || rules.is_some() || lifecycle.is_some() {
        Some(OrderBook::new(orders.map_or(IntrabarMode::WorstCase, |schedule| schedule.intrabar))?)
    } else {
        None
    };
    let multipliers: Vec<_> = if rules.is_some() || lifecycle.is_some() {
        book.instruments.iter().map(|instrument| instrument.multiplier).collect()
    } else {
        Vec::new()
    };
    let mut rule_warnings = (rules.is_some() && record_trades).then(RuleWarnings::default);
    let mut liquidation: Option<Vec<f64>> = None;
    let mut bankrupt = false;
    let mut margin_warning = false;
    let mut liquidation_lock_warning = false;
    let mut liquidation_market_locked = vec![false; n];
    let mut last_target = rebalance.drift_trigger.map(|_| vec![0.0; n]);
    let mut peak = 1.0_f64;
    let mut period_start_equity = settings.initial_capital;
    let mut bench_equity = 1.0_f64;
    let mut bench_peak = 1.0_f64;
    let mut fill_prices = vec![None; n];
    let mut marks = vec![0.0; n];
    let mut close_marks = vec![0.0; n];
    let mut weights = vec![0.0; n];
    let mut quantities = vec![0.0; n];
    let mut capped_quantities = vec![0.0; n];
    let mut cap_remainders = vec![0.0; n];
    let mut pending_weights = vec![0.0; n];
    let funding_rates = panel.extra.get("funding_rate");
    let borrow_rates = panel.extra.get("borrow_rate");
    let bars_per_year = panel.effective_bars_per_year();
    let mut remainders: Vec<Option<RebalanceRemainder>> = (0..n).map(|_| None).collect();

    for t in range.0..=range.1 {
        if callback.is_some() || (t - range.0) % 256 == 0 {
            ensure!(!is_cancelled(), BacktestCancelled);
        }
        let completed_trades = out.trades.len();
        if boundaries.is_some(){
            for (s,pos) in book.positions.iter_mut().enumerate(){
                if let Some(d)=segments[s].and_then(|seg|seg.dispute.as_ref())
                    && t==d.freeze_bar(panel) && let Some(price)=d.price{
                    pos.last_close=Some(price);
                    pos.last_fill=Some(price);
                }
            }
        }
        if let Some(life) = &mut lifecycle {
            life.start_bar();
        }
        book.used_notional.fill(0.0);
        liquidation_market_locked.fill(false);
        if let Some(t_plus_one) = book
            .market_rules
            .as_mut()
            .and_then(|rules| rules.t_plus_one.as_mut())
            && t > range.0
            && panel.bar_date(t) != panel.bar_date(t - 1)
        {
            t_plus_one.0.fill(0.0);
        }
        let mut fees = 0.0;
        if let Some(boundaries) = boundaries {
            for (&(_, s), &ratio) in boundaries.ratios.range((t, 0)..=(t, usize::MAX)) {
                let position = &mut book.positions[s];
                position.quantity *= ratio;
                if let Some((_, average)) = &mut position.basis {
                    *average /= ratio;
                }
                position.last_close = position.last_close.map(|p| p / ratio);
                position.last_fill = position.last_fill.map(|p| p / ratio);
                if let Some(tracker) = book.position_state.get_mut(s) {
                    tracker.adjust_split(ratio);
                }
                if let Some(locked) = book.market_rules.as_mut().and_then(|m| m.t_plus_one.as_mut()) {
                    locked.0[s] *= ratio;
                }
                if let Some(target) = &mut liquidation {
                    target[s] *= ratio;
                }
                if let Some(remainder) = &mut remainders[s] {
                    remainder.delta *= ratio;
                }
                if let Some(orders) = &mut order_book {
                    orders.adjust_split(s, ratio);
                }
            }
            if let Some(orders) = &mut order_book {
                orders.retain(|order, _| boundaries.ends.get(order.symbol_idx).is_none_or(|&end| t < end));
            }
            for (s, &end) in boundaries.ends.iter().enumerate() {
                if t != end { continue; }
                remainders[s] = None;
                if let Some(target) = &mut liquidation {
                    target[s] = 0.0;
                }
                if book.positions[s].quantity != 0.0 {
                    let (price_t, price, reason) = super::Boundaries::exit_price(panel, t, s);
                    fees += record_fill(
                        &mut book, &mut out, panel, run_id, t, s, price, 0.0, period_start_equity,
                        Some(TradeReason::Legacy(reason.into())), Some(price_t), false,
                    );
                    out.liquidated += 1;
                }
            }
        }
        if !bankrupt && let Some(rates) = funding_rates {
            for (s, (position, instrument)) in
                book.positions.iter().zip(book.instruments).enumerate()
            {
                let i = panel.idx(t, s);
                book.cash += financing::funding_cash_flow(
                    position.quantity,
                    instrument.multiplier,
                    rates[i],
                    panel.open[i],
                    || position.last_tradable(),
                );
            }
        }
        for (s, position) in book.positions.iter_mut().enumerate() {
            let price = fill_at(panel, panel.idx(t, s), fill_price)
                .filter(|_| segments[s].is_none() || (panel.volume[panel.idx(t,s)] > 0.0 && panel.close[panel.idx(t,s)] > 0.0))
                .filter(|_| boundaries.is_none_or(|r| t < r.ends[s]));
            fill_prices[s] = price;
            position.last_fill = price.or(position.last_fill);
            marks[s] = if price.is_none() && segments[s].is_some() {
                position.last_close.or(position.last_fill)
            } else {
                position.last_fill.or(position.last_close)
            }.unwrap_or(0.0);
            quantities[s] = position.quantity;
        }
        let mut fill_equity = book.equity(&marks);
        for (s, weight) in weights.iter_mut().enumerate() {
            *weight = book.weight(s, marks[s], fill_equity);
        }

        if callback.is_none() && overlay.is_none() && lifecycle.is_none() && !bankrupt
            && rebalance.drift_trigger.is_none()
            && let Some(decision_bar) = t.checked_sub(usize::from(rebalance.lag > 0))
            && decision_bar >= range.0
            && let Some(fill_bar) = decision_bar.checked_add(rebalance.lag)
            && fill_bar <= range.1
            && rebalance.is_scheduled(decision_bar)
        {
            pending.push_back(PendingRebalance::new(
                decision_bar,
                fill_bar,
                signal_targets,
                &weights,
            ));
        }
        let order = if pending.front().is_some_and(|order| order.fill_bar == t) {
            pending.pop_front()
        } else {
            None
        };

        let liquidating = liquidation.is_some();
        if liquidating || order.is_some() {
            remainders.fill_with(|| None);
            if !liquidating && lifecycle.is_none() && let Some(order_book) = &mut order_book {
                order_book.clear_remainders();
            }
        }
        // A conditional exit can settle before today's queued rank/fixed target.
        // Reprice that target from the resulting account and apply the symbol's fill restrictions.
        if !bankrupt && !liquidating
            && let (Some(life), Some(order_book)) = (&mut lifecycle, &mut order_book)
        {
            let regular_target = order.as_ref().filter(|order| order.overlay_adjustment.is_none());
            fees += match_account_orders(
                order_book, &mut book, &mut out, panel, run_id, t, fill_price,
                &mut marks, &mut quantities, rules.is_some(), rebalance.v2_reasons, Some(life),
                |s, held, life| regular_target.is_some_and(|order| {
                    let target = life.target_weight(s, order.target(signal_targets, n)[s], held);
                    !order.holds(s) && rebalance.trades(target, held)
                }),
            )?;
            fill_equity = book.equity(&marks);
            for (s, position) in book.positions.iter().enumerate() {
                quantities[s] = position.quantity;
                weights[s] = book.weight(s, marks[s], fill_equity);
            }
        }
        if let Some(mut target) = liquidation.take() {
            let mut retry = false;
            for (s, quantity) in target.iter_mut().enumerate() {
                let requested = *quantity;
                if requested == book.positions[s].quantity {
                    continue;
                }
                let price = fill_prices[s].or_else(|| {
                    bankrupt
                        .then(|| book.positions[s].last_tradable())
                        .flatten()
                });
                if let Some(price) = price {
                    let CappedFill {
                        target: capped,
                        remaining,
                        market_locked,
                    } = book.cap_fill(panel, t, s, price, requested, true);
                    retry |= remaining != 0.0;
                    liquidation_lock_warning |= market_locked;
                    liquidation_market_locked[s] = market_locked;
                    if book.market_rules.is_some() {
                        *quantity = capped + remaining;
                    }
                    if capped != book.positions[s].quantity {
                        fees += record_fill(
                            &mut book,
                            &mut out,
                            panel,
                            run_id,
                            t,
                            s,
                            price,
                            capped,
                            fill_equity,
                            Some(TradeReason::Source(OrderSource::Liquidation)),
                            t.checked_sub(1),
                            remaining != 0.0,
                        );
                    }
                } else {
                    retry = true;
                }
            }
            if retry {
                liquidation = Some(target);
            }
            if let Some(order_book) = &mut order_book {
                order_book.clear_after_liquidation(|s| {
                    book.positions.get(s).map(|position| position.quantity)
                });
            }
        } else if !bankrupt
            && fill_equity > 0.0
            && (order.is_some() || remainders.iter().any(Option::is_some))
        {
            if let Some(order) = &order {
                let target = order.target(signal_targets, n);
                let scale = super::available_scale(panel,t,&weights,target,boundaries);
                for (s, &desired) in target.iter().enumerate() {
                    let desired = desired * scale;
                    let position = &mut book.positions[s];
                    if order.holds(s) || lifecycle.as_ref().is_some_and(|life| {
                        life.holds_target(s) || (order.overlay_adjustment.is_some() && life.blocks_overlay(s))
                    }) {
                        pending_weights[s] = weights[s];
                        continue;
                    }
                    let desired = lifecycle.as_ref().map_or(desired, |life| life.target_weight(s, desired, weights[s]));
                    let desired = if desired < 0.0 && !book.instruments[s].shortable {
                        if !position.short_warning && record_trades {
                            out.warnings.push(format!(
                                "{} 不可卖空 (shortable = false)，空头目标已置零",
                                panel.symbols[s]
                            ));
                            position.short_warning = true;
                        }
                        0.0
                    } else {
                        desired
                    };
                    pending_weights[s] = desired;
                    let below_minimum = desired != 0.0
                        && rebalance
                            .min_trade_weight
                            .is_some_and(|min| (desired - weights[s]).abs() < min);
                    if !below_minimum && let Some(price) = fill_prices[s] {
                        quantities[s] =
                            desired * fill_equity / (price * book.instruments[s].multiplier);
                    }
                }
                if let Some(last) = &mut last_target {
                    last.copy_from_slice(&pending_weights);
                }
            } else {
                for (s, remainder) in remainders.iter().enumerate() {
                    if let Some(remainder) = remainder
                        && fill_prices[s].is_some()
                        && remainder.generation.is_none_or(|generation| generation == book.position_state[s].generation())
                        && lifecycle.as_ref().is_none_or(|life| !life.holds_target(s))
                    {
                        let held = quantities[s];
                        let target = held + remainder.delta;
                        quantities[s] = if lifecycle.as_ref().is_some_and(|life| life.blocks_entry(s)) {
                            reduction_target(target, held)
                        } else {
                            target
                        };
                        if !book.instruments[s].shortable {
                            quantities[s] = quantities[s].max(0.0);
                        }
                    }
                }
            }
            let decision_t = |s: usize| {
                order
                    .as_ref()
                    .map(|o| o.decision_bar)
                    .or_else(|| remainders[s].as_ref().map(|r| r.decision_bar))
            };
            let mut margin_limited = book.cap_opening_quantities(
                &mut quantities,
                &marks,
                fill_equity,
                panel,
                decision_t,
            );
            capped_quantities.copy_from_slice(&quantities);
            cap_remainders.fill(0.0);
            if book.participation.is_some() || book.market_rules.is_some() {
                for (s, capped) in capped_quantities.iter_mut().enumerate() {
                    if let Some(price) = fill_prices[s] {
                        let CappedFill {
                            target, remaining, ..
                        } = book.cap_fill(panel, t, s, price, *capped, false);
                        let held = book.positions[s].quantity;
                        let unit_notional = price * book.instruments[s].multiplier;
                        if book.market_rules.is_none()
                            && remaining != 0.0
                            && (target - held).abs() * unit_notional <= 1e-12 * fill_equity
                        {
                            cap_remainders[s] = *capped - held;
                            *capped = held;
                        } else {
                            cap_remainders[s] = remaining;
                            *capped = target;
                        }
                    }
                }
                if cap_remainders.iter().any(|&remaining| remaining != 0.0)
                    || (book.market_rules.is_some() && capped_quantities != quantities)
                {
                    // A blocked reduction can leave less margin for other symbols.
                    loop {
                        let before_margin = book
                            .market_rules
                            .is_some()
                            .then(|| capped_quantities.clone());
                        if !book.cap_opening_quantities(
                            &mut capped_quantities,
                            &marks,
                            fill_equity,
                            panel,
                            decision_t,
                        ) {
                            break;
                        }
                        margin_limited = true;
                        let Some(before_margin) = before_margin else {
                            break;
                        };
                        let mut recheck = false;
                        for (s, target) in capped_quantities.iter_mut().enumerate() {
                            if let Some(price) = fill_prices[s]
                                && *target != before_margin[s]
                            {
                                let resized = book.resize_after_margin(panel, t, s, price, *target);
                                // Rounding a reversal can leave some of the original exposure in place.
                                recheck |= resized.abs() > target.abs();
                                *target = resized;
                            }
                        }
                        if !recheck {
                            break;
                        }
                    }
                }
            }
            if margin_limited && !margin_warning && record_trades {
                out.warnings.push(format!(
                    "{} 初始保证金不足，缩减开仓与加仓数量",
                    panel.bar_label(t)
                ));
                margin_warning = true;
            }
            for (s, &quantity) in quantities.iter().enumerate() {
                let Some(price) = fill_prices[s] else {
                    continue;
                };
                let prior = remainders[s].take();
                let multiplier = book.instruments[s].multiplier;
                let held = book.positions[s].quantity;
                let notional = (quantity - held) * price * multiplier;
                // Ignore rounding noise before settlement, regardless of record collection.
                if notional.abs() <= 1e-12 * fill_equity {
                    continue;
                }
                let capped = capped_quantities[s];
                let remaining = cap_remainders[s];
                let filled = (capped - held).abs() * price * multiplier > 1e-12 * fill_equity;
                let (decision_bar, reason) = if let Some(prior) = prior {
                    (prior.decision_bar, prior.reason)
                } else {
                    let order = order
                        .as_ref()
                        .expect("quantity change has a rebalance decision");
                    let reason = record_trades.then(|| {
                        let weight_after = quantity * price * multiplier / fill_equity;
                        rebalance_reason(rebalance, order, reason_at, s, weights[s], weight_after)
                    });
                    (order.decision_bar, reason)
                };
                if filled {
                    fees += record_fill(
                        &mut book,
                        &mut out,
                        panel,
                        run_id,
                        t,
                        s,
                        price,
                        capped,
                        fill_equity,
                        reason.clone(),
                        Some(decision_bar),
                        remaining != 0.0,
                    );
                }
                if remaining != 0.0 {
                    remainders[s] = Some(RebalanceRemainder {
                        delta: remaining,
                        generation: lifecycle.as_ref().map(|_| book.position_state[s].generation()),
                        decision_bar,
                        reason,
                    });
                }
            }
        }

        if let Some(order_book) = &mut order_book {
            if lifecycle.is_none() && !bankrupt && !liquidating {
                fees += match_account_orders(
                    order_book, &mut book, &mut out, panel, run_id, t, fill_price,
                    &mut marks, &mut quantities, rules.is_some(), rebalance.v2_reasons, None, |_, _, _| false,
                )?;
            } else if bankrupt || liquidating {
                // Consume time-in-force on the liquidation bar as on the legacy path.
                order_book.process_bar_with(panel, t, fill_price, |_, _| Some(OrderSettlement::default()))?;
            }
            if let Some(life) = &mut lifecycle {
                life.retire(order_book, &book.position_state);
            }
            order_book.retire_unreducible(|s| book.positions.get(s).map(|position| position.quantity));
        }

        // Both borrow fees and rebates use the same mark, before last_close rolls forward.
        let mut short_mv = 0.0;
        // Margin and drift decisions only use information available at this bar's close.
        for (s, position) in book.positions.iter_mut().enumerate() {
            let i = panel.idx(t, s);
            let close = panel.close[i];
            if !bankrupt && position.quantity < 0.0 {
                out.had_short = true;
                let price = financing::positive_price(close)
                    .or(fill_prices[s]).or_else(|| position.last_tradable()).unwrap_or_default();
                let value = position.quantity.abs() * price * book.instruments[s].multiplier;
                short_mv += value;
                book.cash -= financing::borrow_fee(
                    value, borrow_rates.map(|rates| rates[i]), settings.borrow_rate_annual, bars_per_year,
                );
            }
            position.last_close = (close.is_finite() && close >= 0.0)
                .then_some(close)
                .or(fill_prices[s])
                .or(position.last_close);
            close_marks[s] = position.close_mark();
            if let Some(tracker) = book.position_state.get_mut(s) {
                tracker.mark(panel.high[i], panel.low[i], close);
            }
        }
        let close_equity = book.equity(&close_marks);
        let (mut init_margin, maint_margin) = book.close_margins();
        if !bankrupt && close_equity <= 0.0 {
            bankrupt = true;
            pending.clear();
            liquidation = Some(vec![0.0; n]);
            if record_trades {
                out.warnings
                    .push(format!("{} 账户穿仓，平仓后停止交易", panel.bar_label(t)));
            }
        } else if !bankrupt && close_equity < maint_margin {
            let keep_ratio = (close_equity / init_margin).clamp(0.0, 1.0);
            let targets = liquidation
                .get_or_insert_with(|| book.positions.iter().map(|p| p.quantity).collect());
            for (s, (target, position)) in targets.iter_mut().zip(&book.positions).enumerate() {
                let latest = position.quantity.abs() * keep_ratio;
                *target = position.quantity.signum()
                    * if book.participation.is_some() && !liquidation_market_locked[s] {
                        latest
                    } else {
                        target.abs().min(latest)
                    };
            }
            if record_trades {
                out.warnings.push(format!(
                    "{} 维持保证金不足，下一根 bar 强平减仓",
                    panel.bar_label(t)
                ));
            }
        }

        if !bankrupt
            && let Some(order_book) = &mut order_book
            && let Some(submitted) = orders.and_then(|schedule| schedule.orders.get(&t))
        {
            OrderSchedule::submit(order_book, submitted.iter().cloned())?;
        }
        if let Some(callback) = callback && !bankrupt {
            for (s, weight) in pending_weights.iter_mut().enumerate() {
                *weight = book.weight(s, close_marks[s], close_equity);
            }
            let decision = (|| {
                let action = callback.advance(panel, t, &pending_weights, close_equity, book.cash, &mut || {
                    book.positions.iter().enumerate().filter(|(_, position)| position.quantity != 0.0)
                        .map(|(s, position)| {
                            let snapshot = callback_position(t, position.quantity, pending_weights[s],
                                close_marks[s], position.basis);
                            (panel.symbols[s].clone(), snapshot)
                        }).collect()
                })?;
                match action {
                    Some(CallbackAction::Orders(orders)) => {
                        OrderSchedule::submit(order_book.as_mut().expect("callback has an order book"), orders)?;
                    }
                    Some(CallbackAction::Target(weights)) => {
                        if let Some(fill_bar) = t.checked_add(rebalance.lag).filter(|&fill| fill <= range.1) {
                            pending.push_back(PendingRebalance::from_callback(t, fill_bar, weights));
                        }
                    }
                    None => {}
                }
                Ok(())
            })();
            decision.map_err(|error| callback_failure(error, &mut out.equity_curve, &mut out.trades, completed_trades))?;
        }

        if portfolio.is_some() || rules.is_some() || lifecycle.is_some() {
            for (s, position) in book.positions.iter().enumerate() {
                quantities[s] = position.quantity;
                pending_weights[s] = if position.quantity.abs() > POSITION_TOLERANCE {
                    book.weight(s, close_marks[s], close_equity)
                } else {
                    0.0
                };
            }
            if let Some(portfolio) = &mut portfolio {
                portfolio.mark(close_equity / settings.initial_capital, &pending_weights);
            }
        }
        let state = SettledState { positions: &book.position_state, portfolio: portfolio.as_ref() };
        if let Some(life) = &mut lifecycle {
            if t < range.1 && !bankrupt && !liquidating && liquidation.is_none() {
                let fill_bar = t.checked_add(rebalance.lag).filter(|&fill| fill <= range.1);
                let regular = rules.is_none() && fill_bar.is_some()
                    && rebalance.decides(t, &pending_weights, last_target.as_deref(), pending.is_empty());
                life.start_decisions();
                life.advance_cooldowns(t, regular);
                let account = RuleAccount {
                    quantities: &quantities,
                    weights: &mut pending_weights,
                    multipliers: &multipliers,
                    equity: close_equity,
                    state: &state,
                };
                let order_book = order_book.as_mut().expect("lifecycle requires an order book");
                life.submit_reductions(t, &account, &book.position_state, order_book)?;
                if let Some(rules) = rules {
                    rules.submit(
                        t, account, order_book, overlay, &mut rule_exposure, rule_warnings.as_mut(),
                        Some((life, &book.position_state)),
                    )?;
                } else {
                    let mut exposure = 1.0;
                    if let Some(overlay) = overlay {
                        let next = overlay.exposure(t, n, &state, overlay_rebalance.exposure);
                        exposure = next.value;
                        overlay_rebalance.decide(
                            t, range.1, next, rebalance, signal_targets, account.weights,
                            last_target.as_deref(), turnover_cap, &mut pending, Some(life),
                        );
                    } else if regular {
                        pending.push_back(PendingRebalance::decision(
                            t, fill_bar.unwrap(), signal_targets, account.weights, true, Some(life),
                        ));
                    }
                    if regular && let Some(order) = pending.back().filter(|order| order.decision_bar == t) {
                        for (s, (&target, &held)) in order.target(signal_targets, n).iter().zip(account.weights.iter()).enumerate() {
                            if !order.holds(s) && rebalance.trades(target, held) {
                                life.mark_rule(s);
                            }
                        }
                    }
                    life.submit_adds(t, &account, &book.position_state, order_book, exposure)?;
                    if !regular
                        && let Some(order) = pending.back_mut().filter(|order| order.decision_bar == t)
                        && let Some(held_symbols) = &mut order.held_symbols
                    {
                        for (s, held) in held_symbols.iter_mut().enumerate() {
                            *held |= life.blocks_overlay(s);
                        }
                    }
                }
            }
        } else if t < range.1 && !bankrupt && !liquidating && liquidation.is_none()
            && let (Some(rules), Some(order_book)) = (rules, &mut order_book)
        {
            rules.submit(t, RuleAccount {
                quantities: &quantities,
                weights: &mut pending_weights,
                multipliers: &multipliers,
                equity: close_equity,
                state: &state,
            }, order_book, overlay, &mut rule_exposure, rule_warnings.as_mut(), None)?;
        }

        if lifecycle.is_none() && let Some(overlay) = overlay {
            if !bankrupt && !liquidating && liquidation.is_none() {
                if rules.is_none() {
                    let exposure = overlay.exposure(t, n, &state, overlay_rebalance.exposure);
                    overlay_rebalance.decide(
                        t, range.1, exposure, rebalance, signal_targets, &pending_weights,
                        last_target.as_deref(), turnover_cap, &mut pending, None,
                    );
                } else if t == range.1 {
                    overlay.exposure(t, n, &state, rule_exposure);
                }
            }
        } else if lifecycle.is_none() && !bankrupt
            && let (Some(threshold), Some(last)) = (rebalance.drift_trigger, &last_target)
            && let Some(fill_bar) = t.checked_add(rebalance.lag)
            && fill_bar <= range.1
        {
            let scheduled = rebalance.is_scheduled(t);
            if scheduled || pending.is_empty() {
                for (s, weight) in pending_weights.iter_mut().enumerate() {
                    *weight = book.weight(s, close_marks[s], close_equity);
                }
                if scheduled
                    || pending_weights
                        .iter()
                        .zip(last)
                        .any(|(&held, &target)| (held - target).abs() > threshold)
                {
                    pending.push_back(PendingRebalance::new(
                        t,
                        fill_bar,
                        signal_targets,
                        &pending_weights,
                    ));
                }
            }
        }

        if bankrupt && t == range.1 && liquidation.is_some() {
            // The window has no next fill. Unwind at the last tradable price.
            for s in 0..n {
                if book.positions[s].quantity != 0.0
                    && let Some(price) = book.positions[s].last_tradable()
                {
                    let CappedFill {
                        target: capped,
                        remaining,
                        market_locked,
                    } = book.cap_fill(panel, t, s, price, 0.0, true);
                    liquidation_lock_warning |= market_locked;
                    if capped != book.positions[s].quantity {
                        fees += record_fill(
                            &mut book,
                            &mut out,
                            panel,
                            run_id,
                            t,
                            s,
                            price,
                            capped,
                            close_equity,
                            Some(TradeReason::Source(OrderSource::Liquidation)),
                            t.checked_sub(1),
                            remaining != 0.0,
                        );
                    }
                }
            }
            init_margin = book.close_margins().0;
        }

        let (mut gross_exposure, mut net_exposure) = (0.0, 0.0);
        for (s, weight) in weights.iter_mut().enumerate() {
            *weight = book.weight(s, marks[s], fill_equity);
            gross_exposure += weight.abs();
            net_exposure += *weight;
        }
        if record_trades {
            out.realized_weights[t * n..(t + 1) * n].copy_from_slice(&weights);
        }

        if !bankrupt {
            // Settle interest on post-fill cash, with this bar's fees added back to its base.
            if let Some(rules) = boundaries {
                book.cash += (book.cash + fees - short_mv) * cash_daily_rate + short_mv * rules.rebate;
            } else {
                book.cash += (book.cash + fees) * cash_daily_rate;
            }
        }
        for (s, mark) in marks.iter_mut().enumerate() {
            let i = panel.idx(t, s);
            let interval_return = match fill_price {
                FillPrice::NextOpen => panel.open_to_next_open_ret[i],
                FillPrice::NextClose => panel.close_to_next_close_ret[i],
                FillPrice::VwapNext => vwap_next_return(panel, t, s).unwrap_or(f64::NAN),
            };
            if t + 1 < panel.n_dates() {
                let next = panel.idx(t + 1, s);
                if !matches!(fill_price, FillPrice::VwapNext) || interval_return.is_finite() {
                    // The next quote is ex-split, but the ledger still holds pre-split units.
                    let ratio = boundaries.and_then(|r| r.ratios.get(&(t + 1, s))).copied().unwrap_or(1.0);
                    *mark = fill_at(panel, next, fill_price).map_or(*mark, |price| price * ratio);
                }
                let dividend = panel.dividend[next];
                // The position held across the ex-date boundary earns (or owes) this cash flow.
                if !bankrupt && dividend.is_finite() {
                    book.cash +=
                        book.positions[s].quantity * dividend * book.instruments[s].multiplier;
                }
            }
        }
        let equity_value = book.equity(&marks);
        let equity = equity_value / settings.initial_capital;
        ensure!(
            equity.is_finite() && book.cash.is_finite() && init_margin.is_finite(),
            "account values overflow at {}",
            panel.bar_label(t)
        );
        peak = peak.max(equity);
        bench_equity *= 1.0 + benchmark_return(panel, t, fill_price, bench_idx, boundaries);
        bench_peak = bench_peak.max(bench_equity);
        out.equity_curve.push(EquityPoint {
            date: panel.bar_label(t),
            equity,
            drawdown: equity / peak - 1.0,
            benchmark_equity: bench_equity,
            benchmark_drawdown: bench_equity / bench_peak - 1.0,
            daily_return: if period_start_equity > 0.0 {
                equity_value / period_start_equity - 1.0
            } else {
                0.0
            },
            gross_exposure,
            cash: Some(book.cash),
            margin_used: Some(init_margin),
            net_exposure: Some(net_exposure),
        });
        period_start_equity = equity_value;
    }
    if record_trades && book.missing_impact_inputs_count > 0 {
        out.warnings.push(format!(
            "{} 笔成交缺少有效的冲击成本输入 sigma 或 adv20，已跳过这些成交的冲击成本",
            book.missing_impact_inputs_count,
        ));
    }
    if record_trades && liquidation_lock_warning {
        out.warnings
            .push("强平受一字板或 T+1 锁仓限制，受限部分顺延".into());
    }
    if let Some(warnings) = rule_warnings {
        warnings.append_to(&mut out.warnings);
    }
    if record_trades && let Some(life) = lifecycle {
        life.append_warnings(&mut out.warnings);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn match_account_orders(
    order_book: &mut OrderBook,
    book: &mut Ledger<'_>,
    out: &mut SimResult,
    panel: &MarketPanel,
    run_id: &str,
    t: usize,
    fill_price: &FillPrice,
    marks: &mut [f64],
    quantities: &mut [f64],
    rule_orders: bool,
    v2_reasons: bool,
    mut lifecycle: Option<&mut Lifecycle<'_>>,
    rebalance_takes_priority: impl Fn(usize, f64, &Lifecycle<'_>) -> bool,
) -> Result<f64> {
    let prioritized = lifecycle.is_some();
    let mut fees = 0.0;
    let mut addition_entries = prioritized.then(|| vec![0.0; marks.len()]);
    order_book.process_bar_prioritized(panel, t, fill_price, |order| {
        if prioritized { Lifecycle::priority(order) } else { 0 }
    }, |order, price, source| {
        let s = order.symbol_idx;
        let held = book.positions[s].quantity;
        if let Some(life) = &mut lifecycle {
            if !life.prepare_fill(order, held, &book.position_state[s]) {
                return None;
            }
            if reason_code(&order.reason) == "scale_add" {
                let prior_mark = std::mem::replace(&mut marks[s], price);
                let equity = book.equity(marks);
                for (s, weight) in quantities.iter_mut().enumerate() {
                    *weight = book.weight(s, marks[s], equity);
                }
                marks[s] = prior_mark;
                let held_weight = quantities[s];
                if rebalance_takes_priority(s, held_weight, life) || !life.cap_add_fill(
                    order, quantities, addition_entries.as_mut().unwrap(),
                    price * book.instruments[s].multiplier / equity,
                ) {
                    return None;
                }
            }
        }
        if order.reduce_only {
            order.quantity = order.reducible_quantity(held)?;
        } else if reason_code(&order.reason) == "overlay" && rule_orders
            && !super::lifecycle::adds_to_position(order.side, held)
        {
            return None;
        }
        let decision_bar = lifecycle.as_ref().and_then(|life| life.decision_bar(order)).or_else(|| t.checked_sub(1));
        let (settlement, fee) = settle_order(
            book, out, panel, run_id, t, &make_fill(order, price), marks, quantities, decision_bar,
            source.filter(|_| v2_reasons),
        );
        if settlement.quantity > 0.0 && let Some(life) = &mut lifecycle {
            life.record_fill(order, t, settlement.position_closed);
        }
        fees += fee;
        Some(settlement)
    })?;
    Ok(fees)
}

#[allow(clippy::too_many_arguments)]
fn settle_order(
    book: &mut Ledger<'_>,
    out: &mut SimResult,
    panel: &MarketPanel,
    run_id: &str,
    t: usize,
    fill: &OrderFill,
    marks: &mut [f64],
    quantities: &mut [f64],
    decision_bar: Option<usize>,
    source: Option<OrderSource>,
) -> (OrderSettlement, f64) {
    let s = fill.symbol_idx;
    let held = book.positions[s].quantity;
    let mut target = match fill.side {
        TradeSide::Buy => held + fill.quantity,
        TradeSide::Sell => held - fill.quantity,
    };
    if !book.instruments[s].shortable {
        target = target.max(0.0);
    }
    let previous_mark = std::mem::replace(&mut marks[s], fill.price);
    let equity = book.equity(marks);
    for (quantity, position) in quantities.iter_mut().zip(&book.positions) {
        *quantity = position.quantity;
    }
    quantities[s] = target;
    book.cap_opening_quantities(quantities, marks, equity, panel, |_| decision_bar);
    marks[s] = previous_mark;

    let target = quantities[s];
    let target = if target.abs() <= POSITION_TOLERANCE { 0.0 } else { target };
    let CappedFill {
        target, remaining, ..
    } = book.cap_fill(panel, t, s, fill.price, target, false);
    let quantity = (target - held).abs();
    let mut settlement = OrderSettlement {
        quantity,
        remaining: remaining.abs(),
        position_closed: false,
    };
    if quantity == 0.0 {
        return (settlement, 0.0);
    }
    let fee = record_fill(
        book,
        out,
        panel,
        run_id,
        t,
        s,
        fill.price,
        target,
        equity,
        Some(source.map_or_else(|| TradeReason::Legacy(fill.reason.clone()), TradeReason::Source)),
        decision_bar,
        remaining != 0.0,
    );
    settlement.position_closed = book.positions[s].quantity.abs() <= POSITION_TOLERANCE;
    (settlement, fee)
}

#[allow(clippy::too_many_arguments)]
fn record_fill(
    book: &mut Ledger<'_>,
    out: &mut SimResult,
    panel: &MarketPanel,
    run_id: &str,
    t: usize,
    s: usize,
    price: f64,
    target: f64,
    fill_equity: f64,
    reason: Option<TradeReason>,
    decision_t: Option<usize>,
    partial: bool,
) -> f64 {
    let quantity = target - book.positions[s].quantity;
    let weight_before = book.weight(s, price, fill_equity);
    let (fee, realized_pnl_pct, holding_days) = book.fill(panel, s, t, decision_t, price, target);
    if let Some(reason) = reason
        && !out.realized_weights.is_empty()
    {
        let weight_after = book.weight(s, price, fill_equity);
        let reason=reason.into_record_reason();
        let forced=matches!(reason.as_str(),"segment_gap_liquidation"|"data_end_liquidation");
        out.trades.push(TradeRecord {
            segment: panel.segment_fill(t, s, fee, forced),
            id: format!("tr_{:05}", out.trades.len() + 1),
            run_id: run_id.into(),
            date: panel.fill_label(t,s,forced),
            symbol: panel.display_at(t, s).into(),
            side: if quantity > 0.0 {
                TradeSide::Buy
            } else {
                TradeSide::Sell
            },
            price,
            weight_before,
            weight_after,
            weight_delta: weight_after - weight_before,
            realized_pnl_pct,
            holding_days,
            reason,
            quantity: Some(quantity),
            partial: partial.then_some(true),
        });
    }
    fee
}

#[cfg(test)]
mod tests {
    use super::super::simulate_with_cost;
    use super::*;

    fn panel<const N: usize>(prices: &[[f64; N]]) -> MarketPanel {
        let dates = (1..=prices.len())
            .map(|day| format!("2024-01-{day:02}"))
            .collect();
        let symbols = (0..N).map(|s| format!("US:S{s}")).collect();
        let prices = prices.as_flattened().to_vec();
        let len = prices.len();
        MarketPanel::from_prices(
            dates,
            symbols,
            prices.clone(),
            prices,
            vec![0.0; len],
            vec![true; len],
        )
    }

    fn plan(min_trade_weight: Option<f64>) -> RebalancePlan<'static> {
        RebalancePlan {
            scheduled: None,
            v2_reasons: false,
            lag: 0,
            drift_trigger: None,
            min_trade_weight,
        }
    }

    fn run<const N: usize>(
        panel: &MarketPanel,
        targets: &[[f64; N]],
        multipliers: [f64; N],
        plan: &RebalancePlan<'_>,
        bps: f64,
        record_trades: bool,
    ) -> SimResult {
        let instruments = multipliers
            .into_iter()
            .map(|multiplier| InstrumentMeta {
                multiplier,
                ..InstrumentMeta::for_market("US", (0.5, 0.25))
            })
            .collect();
        simulate(
            &Settings {
                initial_capital: 1000.0,
                borrow_rate_annual: 0.0,
                instruments,
                min_commission: None,
                sqrt_impact_k: None,
                max_participation: None,
                price_limits: None,
                t_plus_one: false,
                min_notional: None,
            },
            None,
            panel,
            SignalTargets::Precomputed(targets.as_flattened()),
            plan,
            &|_, _| "rebalance".into(),
            &FillPrice::NextOpen,
            Costs::new(bps, bps, 0.0, None, None),
            0.0,
            Some(0),
            "account",
            record_trades,
            (0, panel.n_dates() - 1),
            &|| false,
            None,
            SettlementExpressions::default(),
            None,
        )
        .unwrap()
    }

    fn run_costs(
        panel: &MarketPanel,
        targets: &[f64],
        scheduled: &[bool],
        lag: usize,
        costs: Costs,
        max_participation: Option<f64>,
    ) -> SimResult {
        let execution = ExecutionConfig {
            account: Some(AccountConfig {
                initial_capital: 1000.0,
                initial_margin_rate: None,
                maintenance_margin_rate: None,
            }),
            max_participation,
            ..ExecutionConfig::preset("US")
        };
        run_with_rules(
            panel,
            targets,
            scheduled,
            lag,
            costs,
            &execution,
            &HashMap::new(),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_with_rules(
        panel: &MarketPanel,
        targets: &[f64],
        scheduled: &[bool],
        lag: usize,
        costs: Costs,
        execution: &ExecutionConfig,
        instruments: &HashMap<String, InstrumentInfo>,
        orders: Option<OrderSchedule<'_>>,
    ) -> SimResult {
        let settings = Settings::resolve(
            execution,
            panel,
            instruments,
            execution.constraints.as_ref(),
        )
        .unwrap()
        .unwrap();
        simulate(
            &settings,
            None,
            panel,
            SignalTargets::Precomputed(targets),
            &RebalancePlan {
                scheduled: Some(scheduled),
                lag,
                ..plan(None)
            },
            &|_, _| "rebalance".into(),
            &FillPrice::NextOpen,
            costs,
            0.0,
            Some(0),
            "costs",
            true,
            (0, panel.n_dates() - 1),
            &|| false,
            orders,
            SettlementExpressions::default(),
            None,
        )
        .unwrap()
    }

    fn near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "{actual:.12} != {expected:.12}"
        );
    }

    fn market_panel<const N: usize>(market: &str, prices: &[[f64; N]]) -> MarketPanel {
        let mut panel = panel(prices);
        panel.market = market.into();
        panel.symbols = (0..N).map(|s| format!("{market}:S{s}")).collect();
        panel.symbol_to_idx = panel.symbols.iter().cloned().zip(0..N).collect();
        panel.high.clone_from(&panel.open);
        panel.low.clone_from(&panel.open);
        panel
    }

    fn cn_4h(prices: &[f64]) -> MarketPanel {
        let mut panel = market_panel("CN", &prices.iter().map(|&p| [p]).collect::<Vec<_>>());
        let midnight = panel.bars[0];
        panel.timeframe = qb_schema::Timeframe::H4;
        panel.timezone = "Asia/Shanghai".into();
        for (t, start) in panel.bars.iter_mut().enumerate() {
            // 09:30 and 13:00 local time on each trading day.
            let offset = if t % 2 == 0 { 90 } else { 300 };
            *start = midnight + ((t / 2) as i64 * 1440 + offset) * 60_000;
            panel.bar_ends[t] = *start + 120 * 60_000;
        }
        panel.bar_to_idx = panel.bars.iter().copied().zip(0..).collect();
        panel
    }

    fn market_execution(market: &str, rules: Option<MarketConstraints>) -> ExecutionConfig {
        ExecutionConfig {
            account: Some(AccountConfig {
                initial_capital: 1000.0,
                initial_margin_rate: Some(0.5),
                maintenance_margin_rate: Some(0.25),
            }),
            constraints: rules,
            ..ExecutionConfig::preset(market)
        }
    }

    fn rules() -> MarketConstraints {
        MarketConstraints {
            preset: false,
            limit_pct: None,
            t_plus_one: None,
            lot_size: None,
            min_notional: None,
        }
    }

    fn instrument(symbol: &str, lot_size: Option<f64>, shortable: bool) -> InstrumentInfo {
        InstrumentInfo {
            id: symbol.into(),
            source_id: "test".into(),
            start: "2024-01-01".into(),
            end: "2024-01-31".into(),
            name: None,
            kind: None,
            lot_size,
            tick_size: None,
            multiplier: None,
            margin_rate: None,
            shortable: Some(shortable),
        }
    }

    fn zero_cost() -> Costs {
        Costs::new(0.0, 0.0, 0.0, None, None)
    }

    fn market_run(
        panel: &MarketPanel,
        targets: &[f64],
        scheduled: &[bool],
        rules: MarketConstraints,
    ) -> SimResult {
        run_with_rules(
            panel,
            targets,
            scheduled,
            0,
            zero_cost(),
            &market_execution(&panel.market, Some(rules)),
            &HashMap::new(),
            None,
        )
    }

    fn fills(panel: &MarketPanel, out: &SimResult) -> Vec<(usize, f64, bool)> {
        out.trades
            .iter()
            .map(|trade| {
                (
                    panel.bar_index_for_label(&trade.date).unwrap(),
                    trade.quantity.unwrap(),
                    trade.partial == Some(true),
                )
            })
            .collect()
    }

    #[test]
    fn no_constraints_keeps_fractional_same_day_fills_even_with_limit_fields() {
        let mut panel = cn_4h(&[100.0; 4]);
        panel.extra.insert("limit_up".into(), vec![100.0; 4]);
        panel.extra.insert("limit_down".into(), vec![100.0; 4]);
        let execution = market_execution("CN", None);
        let out = run_with_rules(
            &panel,
            &[0.25, 0.0, 0.0, 0.0],
            &[true, true, false, false],
            0,
            zero_cost(),
            &execution,
            &HashMap::new(),
            None,
        );
        assert_eq!(fills(&panel, &out), [(0, 2.5, false), (1, -2.5, false)]);
        near(out.equity_curve[3].cash.unwrap(), 1000.0);
    }

    #[test]
    fn one_word_limits_use_the_previous_cn_trading_day_and_cancel_on_new_rebalance() {
        let mut panel = cn_4h(&[98.0, 100.0, 110.0, 110.0, 109.0]);
        let rules = MarketConstraints {
            preset: true,
            lot_size: Some(false),
            ..rules()
        };
        let weights = [0.0, 0.0, 0.55, 0.0, 0.0];
        let scheduled = [false, false, true, false, false];
        let out = market_run(&panel, &weights, &scheduled, rules.clone());
        assert_eq!(fills(&panel, &out), [(4, 5.0, false)]);

        panel.close[0] = 100.0;
        panel.close[1] = f64::NAN;
        let out = market_run(&panel, &weights, &scheduled, rules.clone());
        assert_eq!(fills(&panel, &out), [(4, 5.0, false)]);

        let cancelled = market_run(
            &panel,
            &weights,
            &[false, false, true, true, false],
            rules.clone(),
        );
        assert!(cancelled.trades.is_empty());

        panel.low[3] = 109.0;
        let out = market_run(&panel, &weights, &scheduled, rules);
        assert_eq!(fills(&panel, &out), [(3, 5.0, false)]);
    }

    #[test]
    fn reported_limits_override_both_computed_bands() {
        let mut panel = market_panel("CN", &[[100.0], [108.0], [107.0], [92.0], [93.0]]);
        panel.extra.insert(
            "limit_up".into(),
            vec![f64::NAN, 108.0, 0.0, f64::NAN, f64::NAN],
        );
        panel.extra.insert(
            "limit_down".into(),
            vec![f64::NAN, f64::NAN, f64::NAN, 92.0, f64::NAN],
        );
        let out = market_run(
            &panel,
            &[0.0, 0.54, 0.0, 0.0, 0.0],
            &[false, true, false, true, false],
            MarketConstraints {
                limit_pct: Some(0.1),
                ..rules()
            },
        );
        assert_eq!(fills(&panel, &out), [(2, 5.0, false), (4, -5.0, false)]);
    }

    #[test]
    fn t_plus_one_blocks_same_day_sale_and_reversal_until_the_next_cn_session() {
        let panel = cn_4h(&[100.0; 5]);
        let execution = market_execution(
            "CN",
            Some(MarketConstraints {
                t_plus_one: Some(true),
                ..rules()
            }),
        );
        for (shortable, target, day_two_sale) in [(false, 0.0, -5.0), (true, -0.5, -10.0)] {
            let symbol = &panel.symbols[0];
            let meta = HashMap::from([(symbol.clone(), instrument(symbol, None, shortable))]);
            let out = run_with_rules(
                &panel,
                &[0.0, 0.0, 0.5, target, 0.0],
                &[false, false, true, true, false],
                0,
                zero_cost(),
                &execution,
                &meta,
                None,
            );
            assert_eq!(
                fills(&panel, &out),
                [(2, 5.0, false), (4, day_two_sale, false)]
            );
        }
    }

    #[test]
    fn t_plus_one_accounts_for_conditional_fills_and_their_same_bar_stop() {
        use super::super::orders::{IntrabarMode, OrderKind, OrderSpec, TimeInForce};
        use std::collections::BTreeMap;
        let panel = cn_4h(&[100.0; 5]);
        let stop = OrderSpec {
            id: "stop".into(),
            symbol_idx: 0,
            side: TradeSide::Sell,
            quantity: 3.0,
            reduce_only: false,
            kind: OrderKind::Stop { stop_price: 100.0 },
            tif: TimeInForce::Gtc,
            oco_group: None,
            attached_stop: None,
            on_full_close: None,
            reason: "stop".into(),
        };
        let orders = BTreeMap::from([(
            1,
            vec![OrderSpec {
                id: "entry".into(),
                symbol_idx: 0,
                side: TradeSide::Buy,
                quantity: 5.0,
                reduce_only: false,
                kind: OrderKind::Limit { limit_price: 100.0 },
                tif: TimeInForce::Gtc,
                oco_group: None,
                attached_stop: Some(Box::new(stop)),
                on_full_close: None,
                reason: "limit".into(),
            }],
        )]);
        let execution = market_execution(
            "CN",
            Some(MarketConstraints {
                t_plus_one: Some(true),
                ..rules()
            }),
        );
        let symbol = &panel.symbols[0];
        let meta = HashMap::from([(symbol.clone(), instrument(symbol, None, true))]);
        let out = run_with_rules(
            &panel,
            &[-0.2, 0.0, 0.0, 0.0, 0.0],
            &[true, false, false, false, false],
            0,
            zero_cost(),
            &execution,
            &meta,
            Some(OrderSchedule {
                orders: &orders,
                intrabar: IntrabarMode::WorstCase,
            }),
        );
        assert_eq!(
            fills(&panel, &out),
            [(0, -2.0, false), (2, 5.0, false), (4, -3.0, false)]
        );
        assert_eq!(out.trades[2].reason, "stop");
    }

    #[test]
    fn liquidation_sells_unlocked_shares_and_retries_intraday_purchases_next_day() {
        let mut panel = cn_4h(&[100.0, 100.0, 100.0, 30.0, 30.0]);
        panel.close[2] = 30.0;
        let out = market_run(
            &panel,
            &[0.2, 0.0, 1.8, 0.0, 0.0],
            &[true, false, true, false, false],
            MarketConstraints {
                t_plus_one: Some(true),
                ..rules()
            },
        );
        assert_eq!(
            fills(&panel, &out),
            [
                (0, 2.0, false),
                (2, 16.0, false),
                (3, -2.0, true),
                (4, -16.0, false)
            ]
        );
        assert!(
            out.trades[2..]
                .iter()
                .all(|trade| trade.reason == "liquidation")
        );
        assert_eq!(
            out.warnings
                .iter()
                .filter(|w| w.contains("T+1 锁仓限制"))
                .count(),
            1
        );
    }

    #[test]
    fn liquidation_waits_out_a_one_word_limit_down_and_warns_once() {
        let mut panel = market_panel("CN", &[[100.0], [100.0], [27.0], [27.0], [28.0]]);
        panel.close[1] = 30.0;
        panel.extra.insert(
            "limit_down".into(),
            vec![f64::NAN, f64::NAN, 27.0, 27.0, f64::NAN],
        );
        let out = market_run(
            &panel,
            &[1.8; 5],
            &[true, false, false, false, false],
            MarketConstraints {
                limit_pct: Some(0.1),
                ..rules()
            },
        );
        assert_eq!(fills(&panel, &out), [(0, 18.0, false), (4, -18.0, false)]);
        assert_eq!(out.trades[1].reason, "liquidation");
        assert_eq!(
            out.warnings
                .iter()
                .filter(|w| w.contains("一字板或 T+1"))
                .count(),
            1
        );
    }

    #[test]
    fn lot_sizes_drop_tails_and_apply_the_cn_fallback_and_hk_metadata() {
        let panel = market_panel("CN", &[[1.0]; 5]);
        let lot_rules = MarketConstraints {
            preset: true,
            ..rules()
        };
        let out = market_run(
            &panel,
            &[0.25, 0.0, 0.05, 0.0, 0.0],
            &[true, false, true, false, false],
            lot_rules.clone(),
        );
        assert_eq!(fills(&panel, &out), [(0, 200.0, false), (2, -100.0, false)]);
        let boundary = market_run(
            &panel,
            &[(100.0 - 1e-12) / 1000.0; 5],
            &[true, false, false, false, false],
            lot_rules.clone(),
        );
        assert_eq!(fills(&panel, &boundary), [(0, 100.0, false)]);

        for (market, metadata_lot, expected) in [
            ("HK", None, 250.0),
            ("HK", Some(60.0), 240.0),
            ("CN", Some(60.0), 240.0),
        ] {
            let panel = market_panel(market, &[[1.0]; 2]);
            let symbol = &panel.symbols[0];
            let meta = HashMap::from([(symbol.clone(), instrument(symbol, metadata_lot, false))]);
            let execution = market_execution(market, Some(lot_rules.clone()));
            let out = run_with_rules(
                &panel,
                &[0.25; 2],
                &[true, false],
                0,
                zero_cost(),
                &execution,
                &meta,
                None,
            );
            assert_eq!(fills(&panel, &out), [(0, expected, false)]);
        }
    }

    #[test]
    fn participation_defers_whole_lots_without_carrying_a_non_round_target_tail() {
        let mut panel = market_panel("CN", &[[1.0]; 4]);
        panel.volume = vec![300.0, 200.0, 1000.0, 1000.0];
        let mut execution = market_execution(
            "CN",
            Some(MarketConstraints {
                lot_size: Some(true),
                ..rules()
            }),
        );
        execution.max_participation = Some(0.5);
        let out = run_with_rules(
            &panel,
            &[0.25; 4],
            &[true, false, false, false],
            0,
            zero_cost(),
            &execution,
            &HashMap::new(),
            None,
        );
        assert_eq!(fills(&panel, &out), [(0, 100.0, true), (1, 100.0, false)]);
        near(out.equity_curve[3].cash.unwrap(), 800.0);
    }

    #[test]
    fn truncated_odd_lot_close_conserves_the_entire_close_quantity() {
        let mut panel = market_panel("CN", &[[1.0]; 3]);
        panel.volume = vec![300.0, 200.0, 100.0];
        let mut ledger = Ledger {
            cash: 750.0,
            positions: vec![Position {
                quantity: 250.0,
                ..Position::default()
            }],
            instruments: &[InstrumentMeta {
                lot_size: Some(100.0),
                ..InstrumentMeta::for_market("CN", (1.0, 1.0))
            }],
            costs: zero_cost(),
            participation: Some(ParticipationCap(0.5)),
            market_rules: Some(MarketRules {
                price_limits: &PriceLimits::new(&panel, None),
                t_plus_one: None,
                min_notional: MinNotional(Some(1000.0)),
            }),
            used_notional: vec![0.0],
            missing_impact_inputs_count: 0,
            position_state: Vec::new(),
            entry_atr: &[],
        };
        for (t, (expected_target, expected_remaining)) in
            [(150.0, -150.0), (50.0, -50.0), (0.0, 0.0)]
                .into_iter()
                .enumerate()
        {
            ledger.used_notional.fill(0.0);
            let fill = ledger.cap_fill(&panel, t, 0, 1.0, 0.0, false);
            assert_eq!(
                (fill.target, fill.remaining),
                (expected_target, expected_remaining)
            );
            ledger.fill(&panel, 0, t, None, 1.0, fill.target);
        }
        near(ledger.cash, 1000.0);
    }

    #[test]
    fn a_participation_remainder_uses_the_next_fill_price_for_minimum_notional() {
        let mut panel = market_panel("CN", &[[1.0], [2.0], [2.0]]);
        panel.volume = vec![400.0, 1000.0, 1000.0];
        let mut execution = market_execution(
            "CN",
            Some(MarketConstraints {
                lot_size: Some(true),
                min_notional: Some(150.0),
                ..rules()
            }),
        );
        execution.max_participation = Some(0.5);
        let out = run_with_rules(
            &panel,
            &[0.3; 3],
            &[true, false, false],
            0,
            zero_cost(),
            &execution,
            &HashMap::new(),
            None,
        );
        assert_eq!(fills(&panel, &out), [(0, 200.0, true), (1, 100.0, false)]);
    }

    #[test]
    fn minimum_notional_is_checked_after_rounding_and_exempts_closes() {
        let mut panel = market_panel("CN", &[[1.0], [1.0], [2.0], [1.0], [1.0]]);
        panel.volume.fill(10_000.0);
        let out = market_run(
            &panel,
            &[0.25, 0.35, 0.0, 0.0, 0.0],
            &[true, true, false, true, false],
            MarketConstraints {
                lot_size: Some(true),
                min_notional: Some(225.0),
                ..rules()
            },
        );
        assert_eq!(fills(&panel, &out), [(1, 300.0, false), (3, -300.0, false)]);

        let below = market_run(
            &panel,
            &[0.25; 5],
            &[true, false, false, false, false],
            MarketConstraints {
                lot_size: Some(true),
                min_notional: Some(225.0),
                ..rules()
            },
        );
        assert!(below.trades.is_empty());
        let close = market_run(
            &panel,
            &[0.0, 0.0, 0.4, 0.0, 0.0],
            &[false, false, true, true, false],
            MarketConstraints {
                lot_size: Some(true),
                min_notional: Some(225.0),
                ..rules()
            },
        );
        assert_eq!(
            fills(&panel, &close),
            [(2, 200.0, false), (3, -200.0, false)]
        );
    }

    #[test]
    fn second_margin_check_preserves_lots_and_minimum_notional() {
        let mut panel = market_panel("CN", &[[1.0, 3.0]; 3]);
        panel.extra.insert(
            "limit_down".into(),
            vec![f64::NAN, f64::NAN, 1.0, f64::NAN, f64::NAN, f64::NAN],
        );
        for (min_notional, expected) in [
            (
                None,
                vec![(0, 1000.0, false), (1, 300.0, false), (2, -1000.0, false)],
            ),
            (Some(920.0), vec![(0, 1000.0, false), (2, -1000.0, false)]),
        ] {
            let out = market_run(
                &panel,
                &[1.0, 0.0, 0.0, 2.0, 0.0, 0.0],
                &[true, true, false],
                MarketConstraints {
                    lot_size: Some(true),
                    min_notional,
                    ..rules()
                },
            );
            assert_eq!(fills(&panel, &out), expected);
        }
    }

    #[test]
    fn margin_precheck_charges_the_minimum_commission_for_each_symbol() {
        let panel = panel(&[[100.0; 2]; 2]);
        let out = run_costs(
            &panel,
            &[1.0, 1.0, 0.0, 0.0],
            &[true, false],
            0,
            Costs::new(0.0, 0.0, 0.0, Some(10.0), None),
            None,
        );
        assert_eq!(out.trades.len(), 2);
        for trade in &out.trades {
            near(trade.quantity.unwrap(), 9.8);
        }
        near(out.equity_curve[0].equity, 0.98);
        near(out.equity_curve[0].margin_used.unwrap(), 980.0);
        near(out.equity_curve[0].cash.unwrap(), -980.0);
    }

    #[test]
    fn participation_splits_a_rebalance_and_charges_each_fill_only() {
        let mut panel = panel(&[[100.0]; 4]);
        panel.volume = vec![6.0, 0.0, 6.0, 10.0];
        panel
            .extra
            .insert("amount".into(), vec![f64::NAN, 2000.0, f64::NAN, f64::NAN]);
        let out = run_costs(
            &panel,
            &[0.8; 4],
            &[true, false, false, false],
            0,
            Costs::new(20.0, 10.0, 10.0, Some(2.0), None),
            Some(0.5),
        );
        let trades: Vec<_> = out
            .trades
            .iter()
            .map(|t| (&*t.date, t.quantity, t.partial))
            .collect();
        assert_eq!(
            trades,
            [
                ("2024-01-01", Some(3.0), Some(true)),
                ("2024-01-03", Some(3.0), Some(true)),
                ("2024-01-04", Some(2.0), None),
            ]
        );
        let cash: Vec<_> = out.equity_curve.iter().map(|p| p.cash.unwrap()).collect();
        // Each 300 fill pays 2.30, the 200 fill pays 2.20, and the empty bar pays zero.
        for (actual, expected) in cash.into_iter().zip([697.70, 697.70, 395.40, 193.20]) {
            near(actual, expected);
        }
    }

    #[test]
    fn new_rebalance_cancels_old_remainder_and_uses_actual_holdings() {
        let mut panel = panel(&[[100.0]; 4]);
        panel.volume = vec![10.0, 6.0, 6.0, 100.0];
        let out = run_costs(
            &panel,
            &[0.8, 0.1, 0.0, 0.0],
            &[true, true, false, false],
            1,
            Costs::new(0.0, 0.0, 0.0, None, None),
            Some(0.5),
        );
        let [initial, replacement] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!((initial.quantity, initial.partial), (Some(3.0), Some(true)));
        assert_eq!(
            (replacement.quantity, replacement.partial),
            (Some(-2.0), None)
        );
        assert_eq!(replacement.date, panel.bar_label(2));
        near(out.equity_curve[3].cash.unwrap(), 900.0);
    }

    #[test]
    fn participation_blocked_reduction_cannot_finance_an_opening() {
        let mut panel = panel(&[[100.0; 2]; 3]);
        panel.volume = vec![100.0, 100.0, 0.0, 100.0, 100.0, 100.0];
        let out = run_costs(
            &panel,
            &[2.0, 0.0, 0.0, 2.0, 0.0, 0.0],
            &[true, true, false],
            0,
            Costs::new(0.0, 0.0, 0.0, None, None),
            Some(0.5),
        );
        let [entry, exit] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!((entry.quantity, exit.quantity), (Some(20.0), Some(-20.0)));
        assert_eq!(
            (entry.symbol.as_str(), exit.symbol.as_str()),
            ("US:S0", "US:S0")
        );
        assert_eq!(exit.date, panel.bar_label(2));
    }

    #[test]
    fn liquidation_is_limited_and_recomputed_at_the_next_close() {
        let mut panel = MarketPanel::from_prices(
            (1..=4).map(|day| format!("2024-01-{day:02}")).collect(),
            vec!["US:A".into()],
            vec![100.0, 100.0, 50.0, 55.0],
            vec![100.0, 50.0, 55.0, 55.0],
            vec![0.0; 4],
            vec![true; 4],
        );
        panel.volume = vec![100.0, 100.0, 4.0, 100.0];
        let out = run_costs(
            &panel,
            &[1.8, 0.0, -1.0, 0.0],
            &[true, false, true, false],
            0,
            Costs::new(0.0, 0.0, 0.0, None, None),
            Some(0.5),
        );
        let [entry, partial, complete] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(entry.quantity, Some(18.0));
        assert_eq!(
            (partial.reason.as_str(), partial.quantity, partial.partial),
            ("liquidation", Some(-2.0), Some(true))
        );
        assert_eq!(
            (
                complete.reason.as_str(),
                complete.date.as_str(),
                complete.partial
            ),
            ("liquidation", panel.bar_label(3).as_str(), None)
        );
        // After selling 2 at 50, cash is -700 and close equity is -700 + 16 * 55 = 180.
        // Recomputed target is 180 / (55 * 0.5) shares, versus 4 from the previous close.
        near(complete.quantity.unwrap(), 180.0 / (55.0 * 0.5) - 16.0);
        assert_eq!(
            out.warnings
                .iter()
                .filter(|w| w.contains("维持保证金不足"))
                .count(),
            2
        );
    }

    #[test]
    fn bankruptcy_keeps_the_liquidation_remainder_and_blocks_openings() {
        let mut panel = panel(&[[100.0], [30.0], [30.0], [30.0], [30.0]]);
        panel.volume = vec![100.0, 100.0, 8.0, 0.0, 100.0];
        let out = run_costs(
            &panel,
            &[1.8, -1.0, -1.0, -1.0, -1.0],
            &[true, false, true, true, true],
            0,
            Costs::new(0.0, 0.0, 0.0, None, None),
            Some(0.5),
        );
        let [entry, partial, complete] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(entry.quantity, Some(18.0));
        assert_eq!(
            (partial.quantity, partial.partial, partial.reason.as_str()),
            (Some(-4.0), Some(true), "liquidation")
        );
        assert_eq!(
            (
                complete.quantity,
                complete.partial,
                complete.reason.as_str()
            ),
            (Some(-14.0), None, "liquidation")
        );
        assert_eq!(complete.date, panel.bar_label(4));
        near(out.equity_curve[4].cash.unwrap(), -260.0);
    }

    #[test]
    fn impact_charges_the_decision_sample_and_leaves_fill_price_untouched() {
        let decision = 20;
        let fill = decision + 1;
        let prices: Vec<_> = (0..25)
            .map(|t| [if t % 2 == 0 { 100.0 } else { 125.0 }])
            .collect();
        let original = panel(&prices);
        let shuffled_prices: Vec<_> = prices
            .iter()
            .enumerate()
            .map(|(t, &[price])| [if t >= fill { 10.0 * price } else { price }])
            .collect();
        let mut changed = panel(&shuffled_prices);
        for t in fill..prices.len() {
            changed.volume[t] *= 10.0;
            changed.adv20[t] = (t - 19..=t)
                .map(|i| changed.close[i] * changed.volume[i])
                .sum::<f64>()
                / 20.0;
        }
        assert!(changed.adv20[fill] > 5.0 * original.adv20[fill]);
        let mut scheduled = [false; 25];
        scheduled[decision] = true;
        let costs = Costs::new(0.0, 0.0, 0.0, None, Some(0.5));
        let sample_sigma = (20.0_f64 * 0.225_f64.powi(2) / 19.0).sqrt();
        let expected = 0.5 * sample_sigma * (500.0_f64 / 112_500_000.0).sqrt() * 500.0;
        for (panel, fill_price) in [(&original, 125.0), (&changed, 1250.0)] {
            let out = run_costs(panel, &[0.5; 25], &scheduled, 1, costs, None);
            let [trade] = out.trades.as_slice() else {
                panic!("{:?}", out.trades)
            };
            assert_eq!(trade.price, fill_price);
            assert_eq!(trade.date, panel.bar_label(fill));
            near(trade.quantity.unwrap() * trade.price, 500.0);
            near(500.0 - out.equity_curve[fill].cash.unwrap(), expected);
            assert!(out.warnings.is_empty());
        }
    }

    #[test]
    fn missing_impact_inputs_are_counted_once_per_fill_and_zero_sigma_is_valid() {
        let mut panel = panel(&[[100.0]; 24]);
        panel.adv20[2] = 100_000_000.0;
        panel.adv20[20] = 0.0;
        panel.adv20[21] = f64::NAN;
        let mut scheduled = [false; 24];
        let mut targets = [0.0; 24];
        for (t, weight) in [(2, 0.25), (20, 0.5), (21, 0.25), (22, 0.0)] {
            scheduled[t] = true;
            targets[t] = weight;
        }
        let out = run_costs(
            &panel,
            &targets,
            &scheduled,
            1,
            Costs::new(0.0, 0.0, 0.0, None, Some(1.0)),
            None,
        );
        assert_eq!(out.trades.len(), 4);
        for (t, cash) in [(3, 750.0), (21, 500.0), (22, 750.0), (23, 1000.0)] {
            near(out.equity_curve[t].cash.unwrap(), cash);
        }
        let [warning] = out.warnings.as_slice() else {
            panic!("{:?}", out.warnings)
        };
        assert!(
            warning.starts_with("3 笔成交") && warning.contains("sigma 或 adv20"),
            "{warning}"
        );

        let mut zero_only = [false; 24];
        zero_only[22] = true;
        targets[22] = 0.25;
        let zero = run_costs(
            &panel,
            &targets,
            &zero_only,
            1,
            Costs::new(0.0, 0.0, 0.0, None, Some(1.0)),
            None,
        );
        assert_eq!(zero.trades.len(), 1);
        near(zero.equity_curve[23].cash.unwrap(), 750.0);
        assert!(zero.warnings.is_empty());
    }

    #[test]
    fn account_records_fee_induced_microfill_without_a_configured_threshold() {
        let panel = panel(&[[100.0]; 2]);
        let out = run(&panel, &[[0.1]; 2], [1.0], &plan(None), 10.0, true);
        assert_eq!(out.trades.len(), 2, "opening buy and fee-induced microfill");
        assert_eq!(out.trades[0].quantity, Some(1.0));
        let sell = &out.trades[1];
        assert_eq!(sell.date, panel.bar_label(1));
        assert_eq!(sell.side, TradeSide::Sell);
        assert_eq!(sell.reason, "rebalance");
        let quantity = sell.quantity.unwrap();
        let fee = quantity.abs() * 100.0 * 0.001;
        let cash = out.equity_curve[1].cash.unwrap();
        assert!((quantity + 0.0001).abs() < 1e-12);
        assert!((fee - 0.00001).abs() < 1e-12);
        assert!((cash - 899.90999).abs() < 1e-9);
        println!(
            "hand calculation: second quantity {quantity:.12}, fee {fee:.12}, cash {cash:.12}"
        );
    }

    #[test]
    fn account_multi_asset_trade_records_reconstruct_cash_with_or_without_recording() {
        let panel = panel(&[[100.0, 50.0], [100.0, 50.0], [100.0, 50.0], [101.0, 49.0]]);
        let targets = [[0.1, 0.2], [0.1, 0.2], [0.15, 0.125], [0.15002, 0.12497]];
        let multipliers = [1.0, 3.0];
        let plan = plan(None);
        let recorded = run(&panel, &targets, multipliers, &plan, 10.0, true);
        let unrecorded = run(&panel, &targets, multipliers, &plan, 10.0, false);
        assert!(unrecorded.trades.is_empty() && unrecorded.realized_weights.is_empty());
        assert_eq!(recorded.equity_curve.len(), unrecorded.equity_curve.len());

        let mut notional = 0.0;
        let mut fees = 0.0;
        let mut max_cash_error = 0.0_f64;
        for (saved, unsaved) in recorded.equity_curve.iter().zip(&unrecorded.equity_curve) {
            for trade in recorded
                .trades
                .iter()
                .filter(|trade| trade.date == saved.date)
            {
                let multiplier = multipliers[panel.symbol_to_idx[&trade.symbol]];
                let value = trade.quantity.unwrap() * trade.price * multiplier;
                notional += value;
                fees += value.abs() * 0.001;
            }
            let rebuilt_cash = 1000.0 - notional - fees;
            let cash_error = (saved.cash.unwrap() - rebuilt_cash).abs();
            assert!(
                cash_error < 1e-9,
                "{}: ledger cash {:?}, rebuilt {rebuilt_cash:.12}, error {cash_error:.12e}",
                saved.date,
                saved.cash
            );
            max_cash_error = max_cash_error.max(cash_error);
            assert_eq!(saved.date, unsaved.date);
            assert_eq!(saved.cash, unsaved.cash);
            assert_eq!(saved.equity, unsaved.equity);
            assert_eq!(saved.daily_return, unsaved.daily_return);
            assert_eq!(saved.drawdown, unsaved.drawdown);
            assert_eq!(saved.margin_used, unsaved.margin_used);
            assert_eq!(saved.net_exposure, unsaved.net_exposure);
            assert_eq!(saved.gross_exposure, unsaved.gross_exposure);
        }
        assert!(
            recorded
                .trades
                .iter()
                .any(|trade| trade.weight_delta.abs() < 1e-4)
        );
        println!(
            "trade reconstruction max cash error: {max_cash_error:.12e}; final ledger cash: {:.12}",
            recorded.equity_curve.last().unwrap().cash.unwrap()
        );
    }

    #[test]
    fn account_roundoff_target_neither_fills_nor_charges_fees() {
        let panel = panel(&[[100.0]; 2]);
        let held_weight = 100.0_f64 / 999.9;
        let noisy_target = held_weight + 2.0e-16;
        assert!(((noisy_target - held_weight) / held_weight).abs() > 1e-15);
        let out = run(
            &panel,
            &[[0.1], [noisy_target]],
            [1.0],
            &plan(Some(0.0)),
            10.0,
            true,
        );
        assert_eq!(out.trades.len(), 1);
        assert_eq!(out.equity_curve[0].cash, Some(899.9));
        assert_eq!(out.equity_curve[1].cash, out.equity_curve[0].cash);
        assert_eq!(out.equity_curve[1].equity, out.equity_curve[0].equity);
    }

    #[test]
    fn account_zero_fee_trade_comparison_uses_v1_reporting_threshold_only_by_default() {
        let panel = panel(&[[100.0, 50.0]; 4]);
        let targets = [
            [0.1, 0.2],
            [0.100015, 0.19998],
            [0.15, 0.25],
            [0.149955, 0.24998],
        ];
        for minimum in [None, Some(0.000001), Some(0.0001)] {
            let plan = plan(minimum);
            let out = run(&panel, &targets, [1.0, 1.0], &plan, 0.0, true);
            let legacy = simulate_with_cost(
                None,
                &panel,
                SignalTargets::Precomputed(targets.as_flattened()),
                &plan,
                &|_, _| "rebalance".into(),
                &FillPrice::NextOpen,
                0.0,
                0.0,
                Some(0),
                "v1",
                true,
                (0, panel.n_dates() - 1),
                &|| false,
                None,
                None,
            )
            .unwrap();

            // V1 suppresses small trade records by default. Compare unfiltered records
            // when an explicit min_trade_weight moves the v1 reporting threshold to zero.
            let comparable: Vec<_> = out
                .trades
                .iter()
                .filter(|trade| minimum.is_some() || trade.weight_delta.abs() > 1e-4)
                .collect();
            if minimum.is_none() {
                assert!(out.trades.len() > comparable.len());
            }
            assert_eq!(comparable.len(), legacy.trades.len());
            for (actual, expected) in comparable.into_iter().zip(&legacy.trades) {
                assert_eq!(
                    (
                        &actual.date,
                        &actual.symbol,
                        actual.side,
                        actual.price,
                        &actual.reason
                    ),
                    (
                        &expected.date,
                        &expected.symbol,
                        expected.side,
                        expected.price,
                        &expected.reason
                    )
                );
                assert!((actual.weight_before - expected.weight_before).abs() < 1e-9);
                assert!((actual.weight_after - expected.weight_after).abs() < 1e-9);
            }
            for (t, (actual, expected)) in out
                .equity_curve
                .iter()
                .zip(&legacy.equity_curve)
                .enumerate()
            {
                assert!((actual.equity - expected.equity).abs() < 1e-9);
                assert!((actual.gross_exposure - expected.gross_exposure).abs() < 1e-9);
                let nav = expected.equity * 1000.0;
                let mut market_value = 0.0;
                for s in 0..panel.n_symbols() {
                    let i = panel.idx(t, s);
                    let weight = legacy.realized_weights[i];
                    assert!((out.realized_weights[i] - weight).abs() < 1e-9);
                    let qty: f64 = out
                        .trades
                        .iter()
                        .filter(|tr| tr.symbol == panel.symbols[s] && tr.date <= actual.date)
                        .map(|tr| tr.quantity.unwrap())
                        .sum();
                    assert!((qty - weight * nav / panel.open[i]).abs() < 1e-9);
                    market_value += weight * nav;
                }
                assert!((actual.cash.unwrap() - (nav - market_value)).abs() < 1e-9);
            }
        }
    }
}
