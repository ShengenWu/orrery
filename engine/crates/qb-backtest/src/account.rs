use super::orders::{OrderBook, OrderFill, OrderSchedule};
use super::{
    BacktestCancelled, PendingRebalance, RebalancePlan, SignalTargets, SimResult, benchmark_return,
    financing, open_price, trade_reason, update_basis_on_trade, vwap_next_return, vwap_price,
};
use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{AccountConfig, EquityPoint, ExecutionConfig, FillPrice, InstrumentInfo, TradeRecord, TradeSide};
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
}

impl InstrumentMeta {
    fn for_market(market: &str, (initial_rate, maintenance_rate): (f64, f64)) -> Self {
        Self {
            multiplier: 1.0,
            initial_rate,
            maintenance_rate,
            shortable: matches!(market, "US" | "HK"),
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
}

impl Settings {
    pub(super) fn resolve(
        execution: &ExecutionConfig,
        panel: &MarketPanel,
        instruments: &HashMap<String, InstrumentInfo>,
    ) -> Result<Option<Self>> {
        let Some(config) = &execution.account else { return Ok(None) };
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
                let defaults = InstrumentMeta::for_market(market, account_rates);
                match instruments.get(symbol) {
                    Some(info) => defaults.with_adapter_info(info),
                    None => Ok(defaults),
                }
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self {
            initial_capital: config.initial_capital,
            borrow_rate_annual: execution.borrow_rate_annual.unwrap_or_default(),
            instruments,
        }))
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
    cost_rate: f64,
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
    fn cap_opening_quantities(&self, proposed: &mut [f64], marks: &[f64], equity: f64) -> bool {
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
                        fees + (target - position.quantity).abs() * unit_notional * self.cost_rate,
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
            committed += unit_notional
                * (base.abs() * meta.initial_rate + (base - held).abs() * self.cost_rate);
            requested +=
                (target - base).abs() * unit_notional * (meta.initial_rate + self.cost_rate);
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

    fn fill(
        &mut self,
        s: usize,
        t: usize,
        price: f64,
        target: f64,
    ) -> (f64, Option<f64>, Option<usize>) {
        let position = &mut self.positions[s];
        let notional = (target - position.quantity) * price * self.instruments[s].multiplier;
        let fee = notional.abs() * self.cost_rate;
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
    panel: &MarketPanel,
    signal_targets: SignalTargets<'_>,
    rebalance: &RebalancePlan<'_>,
    reason_at: &dyn Fn(usize, usize) -> String,
    fill_price: &FillPrice,
    total_bps: f64,
    cash_daily_rate: f64,
    bench_idx: Option<usize>,
    run_id: &str,
    record_trades: bool,
    range: (usize, usize),
    is_cancelled: &(dyn Fn() -> bool + Sync),
    orders: Option<OrderSchedule<'_>>,
) -> Result<SimResult> {
    let n = panel.n_symbols();
    let mut book = Ledger {
        cash: settings.initial_capital,
        positions: vec![Position::default(); n],
        instruments: &settings.instruments,
        cost_rate: total_bps / 10_000.0,
    };
    let mut out = SimResult {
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
    let mut order_book = orders.map(|schedule| OrderBook::new(schedule.intrabar)).transpose()?;
    let mut liquidation: Option<Vec<f64>> = None;
    let mut bankrupt = false;
    let mut margin_warning = false;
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
    let mut pending_weights = vec![0.0; n];
    let funding_rates = panel.extra.get("funding_rate");
    let borrow_rates = panel.extra.get("borrow_rate");
    let bars_per_year = panel.effective_bars_per_year();

    for t in range.0..=range.1 {
        if (t - range.0) % 256 == 0 {
            ensure!(!is_cancelled(), BacktestCancelled);
        }
        if !bankrupt && let Some(rates) = funding_rates {
            for (s, (position, instrument)) in book.positions.iter().zip(book.instruments).enumerate() {
                let i = panel.idx(t, s);
                book.cash += financing::funding_cash_flow(
                    position.quantity, instrument.multiplier, rates[i], panel.open[i],
                    || position.last_tradable(),
                );
            }
        }
        for (s, position) in book.positions.iter_mut().enumerate() {
            let price = fill_at(panel, panel.idx(t, s), fill_price);
            fill_prices[s] = price;
            position.last_fill = price.or(position.last_fill);
            marks[s] = position.last_fill.or(position.last_close).unwrap_or(0.0);
            quantities[s] = position.quantity;
        }
        let fill_equity = book.equity(&marks);
        for (s, weight) in weights.iter_mut().enumerate() {
            *weight = book.weight(s, marks[s], fill_equity);
        }

        if !bankrupt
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

        let mut fees = 0.0;
        let liquidating = liquidation.is_some();
        if let Some(target) = liquidation.take() {
            let mut retry = false;
            for (s, quantity) in target.iter().copied().enumerate() {
                if quantity == book.positions[s].quantity {
                    continue;
                }
                let price = fill_prices[s].or_else(|| {
                    bankrupt
                        .then(|| book.positions[s].last_tradable())
                        .flatten()
                });
                if let Some(price) = price {
                    fees += record_fill(
                        &mut book,
                        &mut out,
                        panel,
                        run_id,
                        t,
                        s,
                        price,
                        quantity,
                        fill_equity,
                        Some("liquidation".into()),
                    );
                } else {
                    retry = true;
                }
            }
            if retry {
                liquidation = Some(target);
            }
        } else if !bankrupt
            && fill_equity > 0.0
            && let Some(order) = order.as_ref()
        {
            let target = order.target(signal_targets, n);
            for (s, &desired) in target.iter().enumerate() {
                let position = &mut book.positions[s];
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
            if book.cap_opening_quantities(&mut quantities, &marks, fill_equity)
                && !margin_warning
                && record_trades
            {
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
                let multiplier = book.instruments[s].multiplier;
                let notional = (quantity - book.positions[s].quantity) * price * multiplier;
                // Ignore rounding noise before settlement, regardless of record collection.
                if notional.abs() <= 1e-12 * fill_equity {
                    continue;
                }
                let reason = record_trades.then(|| {
                    let weight_after = quantity * price * multiplier / fill_equity;
                    trade_reason(order, reason_at, s, weights[s], weight_after)
                });
                fees += record_fill(
                    &mut book,
                    &mut out,
                    panel,
                    run_id,
                    t,
                    s,
                    price,
                    quantity,
                    fill_equity,
                    reason,
                );
            }
        }

        if let Some(order_book) = &mut order_book {
            order_book.process_bar_with(panel, t, fill_price, |fill| {
                if bankrupt || liquidating {
                    return 0.0;
                }
                let (quantity, fee) = settle_order(
                    &mut book, &mut out, panel, run_id, t, fill, &mut marks, &mut quantities,
                );
                fees += fee;
                quantity
            })?;
        }

        // Margin and drift decisions only use information available at this bar's close.
        for (s, position) in book.positions.iter_mut().enumerate() {
            let i = panel.idx(t, s);
            let close = panel.close[i];
            if !bankrupt && position.quantity < 0.0 {
                book.cash -= financing::borrow_fee(
                    position.quantity, book.instruments[s].multiplier, borrow_rates.map(|rates| rates[i]),
                    settings.borrow_rate_annual, bars_per_year, close,
                    || fill_prices[s].or_else(|| position.last_tradable()),
                );
            }
            position.last_close = (close.is_finite() && close >= 0.0)
                .then_some(close)
                .or(fill_prices[s])
                .or(position.last_close);
            close_marks[s] = position.close_mark();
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
            for (target, position) in targets.iter_mut().zip(&book.positions) {
                *target = position.quantity.signum()
                    * target.abs().min(position.quantity.abs() * keep_ratio);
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
            for order in submitted {
                order_book.submit(order.clone())?;
            }
        }

        if !bankrupt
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
                    fees += record_fill(
                        &mut book,
                        &mut out,
                        panel,
                        run_id,
                        t,
                        s,
                        price,
                        0.0,
                        close_equity,
                        Some("liquidation".into()),
                    );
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
            book.cash += (book.cash + fees) * cash_daily_rate;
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
                    *mark = fill_at(panel, next, fill_price).unwrap_or(*mark);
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
        bench_equity *= 1.0 + benchmark_return(panel, t, fill_price, bench_idx);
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
    Ok(out)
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
) -> (f64, f64) {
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
    book.cap_opening_quantities(quantities, marks, equity);
    marks[s] = previous_mark;

    let target = quantities[s];
    let quantity = (target - held).abs();
    if quantity == 0.0 {
        return (0.0, 0.0);
    }
    let fee = record_fill(
        book, out, panel, run_id, t, s, fill.price, target, equity, Some(fill.reason.clone()),
    );
    (quantity, fee)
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
    reason: Option<String>,
) -> f64 {
    let quantity = target - book.positions[s].quantity;
    let weight_before = book.weight(s, price, fill_equity);
    let (fee, realized_pnl_pct, holding_days) = book.fill(s, t, price, target);
    if let Some(reason) = reason
        && !out.realized_weights.is_empty()
    {
        let weight_after = book.weight(s, price, fill_equity);
        out.trades.push(TradeRecord {
            id: format!("tr_{:05}", out.trades.len() + 1),
            run_id: run_id.into(),
            date: panel.bar_label(t),
            symbol: panel.symbols[s].clone(),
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
            partial: None,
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
            },
            panel,
            SignalTargets::Precomputed(targets.as_flattened()),
            plan,
            &|_, _| "rebalance".into(),
            &FillPrice::NextOpen,
            bps,
            0.0,
            Some(0),
            "account",
            record_trades,
            (0, panel.n_dates() - 1),
            &|| false,
            None,
        )
        .unwrap()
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
        println!("hand calculation: second quantity {quantity:.12}, fee {fee:.12}, cash {cash:.12}");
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
