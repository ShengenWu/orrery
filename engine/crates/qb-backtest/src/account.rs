use super::{
    BacktestCancelled, PendingRebalance, RebalancePlan, SignalTargets, SimResult, benchmark_return,
    open_price, trade_reason, update_basis_on_trade,
};
use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{AccountConfig, EquityPoint, FillPrice, InstrumentInfo, TradeRecord, TradeSide};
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
    instruments: Vec<InstrumentMeta>,
}

impl Settings {
    pub(super) fn resolve(
        config: &AccountConfig,
        panel: &MarketPanel,
        instruments: &HashMap<String, InstrumentInfo>,
    ) -> Result<Self> {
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
        Ok(Self {
            initial_capital: config.initial_capital,
            instruments,
        })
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

fn fill_at(panel: &MarketPanel, i: usize, fill_price: &FillPrice) -> Option<f64> {
    let price = match fill_price {
        FillPrice::NextOpen => open_price(panel, i),
        FillPrice::NextClose => panel.close[i],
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
    let mut liquidation: Option<Vec<f64>> = None;
    let mut bankrupt = false;
    let mut margin_warning = false;
    let mut last_target = rebalance.drift_trigger.map(|_| vec![0.0; n]);
    let trade_epsilon = if rebalance.min_trade_weight.is_some() {
        0.0
    } else {
        1e-4
    };
    let mut peak = 1.0_f64;
    let mut bench_equity = 1.0_f64;
    let mut bench_peak = 1.0_f64;
    let mut fill_prices = vec![None; n];
    let mut marks = vec![0.0; n];
    let mut close_marks = vec![0.0; n];
    let mut weights = vec![0.0; n];
    let mut quantities = vec![0.0; n];
    let mut pending_weights = vec![0.0; n];

    for t in range.0..=range.1 {
        if (t - range.0) % 256 == 0 {
            ensure!(!is_cancelled(), BacktestCancelled);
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
                let position = &book.positions[s];
                if quantity == position.quantity || fill_prices[s].is_none() {
                    continue;
                }
                let price = marks[s];
                let weight_after = quantity * price * book.instruments[s].multiplier / fill_equity;
                let reason = (record_trades && (weight_after - weights[s]).abs() > trade_epsilon)
                    .then(|| trade_reason(order, reason_at, s, weights[s], weight_after));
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

        // Margin and drift decisions only use information available at this bar's close.
        for (s, position) in book.positions.iter_mut().enumerate() {
            let close = panel.close[panel.idx(t, s)];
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
            };
            if t + 1 < panel.n_dates() {
                let next = panel.idx(t + 1, s);
                *mark = fill_at(panel, next, fill_price).unwrap_or(*mark);
                let dividend = panel.dividend[next];
                if interval_return.is_finite() && dividend.is_finite() {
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
            daily_return: if fill_equity > 0.0 {
                equity_value / fill_equity - 1.0
            } else {
                0.0
            },
            gross_exposure,
            cash: Some(book.cash),
            margin_used: Some(init_margin),
            net_exposure: Some(net_exposure),
        });
    }
    Ok(out)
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
        });
    }
    fee
}
