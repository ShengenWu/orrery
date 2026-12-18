//! Bar-based order matching for the share account.

use crate::account::fill_at;
use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{FillPrice, TradeSide};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OrderKind {
    Market,
    Stop { stop_price: f64 },
    Limit { limit_price: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeInForce {
    #[default]
    NextBar,
    Gtc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IntrabarMode {
    #[default]
    WorstCase,
    Fine,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderSpec {
    pub id: String,
    /// Symbol index in the market panel.
    pub symbol_idx: usize,
    pub side: TradeSide,
    /// Positive share or contract quantity.
    pub quantity: f64,
    pub kind: OrderKind,
    pub tif: TimeInForce,
    pub oco_group: Option<String>,
    pub attached_stop: Option<Box<OrderSpec>>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderFill {
    pub id: String,
    pub symbol_idx: usize,
    pub side: TradeSide,
    pub quantity: f64,
    pub price: f64,
    pub reason: String,
}

#[derive(Clone, Copy)]
pub(super) struct OrderSchedule<'a> {
    pub orders: &'a BTreeMap<usize, Vec<OrderSpec>>,
    pub intrabar: IntrabarMode,
}

/// Orders submitted between calls become eligible on the next processed bar.
pub struct OrderBook {
    pending: Vec<OrderSpec>,
}

impl OrderBook {
    pub fn new(mode: IntrabarMode) -> Result<Self> {
        ensure!(
            mode == IntrabarMode::WorstCase,
            "intrabar fine 需要细粒度数据，v1 暂未实现"
        );
        Ok(Self {
            pending: Vec::new(),
        })
    }

    pub fn submit(&mut self, order: OrderSpec) -> Result<()> {
        validate_order(&order)?;
        if let Some(stop) = &order.attached_stop {
            validate_order(stop)?;
            ensure!(
                matches!(stop.kind, OrderKind::Stop { .. })
                    && stop.side != order.side
                    && stop.symbol_idx == order.symbol_idx
                    && stop.quantity <= order.quantity
                    && stop.attached_stop.is_none(),
                "order '{}' must attach a single opposite-side stop for at most its own quantity",
                order.id,
            );
        }
        self.pending.push(order);
        Ok(())
    }

    pub fn pending(&self) -> &[OrderSpec] {
        &self.pending
    }

    /// Match orders against this bar and return fills in settlement order.
    pub fn process_bar(
        &mut self,
        panel: &MarketPanel,
        t: usize,
        fill_price: &FillPrice,
    ) -> Result<Vec<OrderFill>> {
        let mut fills = Vec::new();
        self.process_bar_with(panel, t, fill_price, |fill| {
            fills.push(fill.clone());
            fill.quantity
        })?;
        Ok(fills)
    }

    /// `settle` reports the executed quantity, so rejected fills cannot cancel
    /// other orders or activate a stop, and partial entries protect only filled size.
    pub(super) fn process_bar_with(
        &mut self,
        panel: &MarketPanel,
        t: usize,
        fill_price: &FillPrice,
        mut settle: impl FnMut(&OrderFill) -> f64,
    ) -> Result<()> {
        ensure!(t < panel.n_dates(), "order bar index {t} is out of range");
        for order in &self.pending {
            ensure!(
                order.symbol_idx < panel.n_symbols(),
                "order '{}' symbol index is out of range",
                order.id
            );
        }
        let mut pending = std::mem::take(&mut self.pending);
        pending.sort_by_key(|order| !matches!(order.kind, OrderKind::Stop { .. }));
        let mut cancelled_groups = HashSet::new();
        for mut order in pending {
            if cancelled(&order, &cancelled_groups) {
                continue;
            }
            let matched = price_for(&order, panel, t, fill_price, None).and_then(|price| {
                let quantity = settle(&make_fill(&order, price));
                (quantity > 0.0).then_some((price, quantity))
            });
            let Some((price, quantity)) = matched else {
                if order.tif == TimeInForce::Gtc {
                    self.pending.push(order);
                }
                continue;
            };
            cancelled_groups.extend(order.oco_group);
            if let Some(mut stop) = order.attached_stop.take()
                && !cancelled(&stop, &cancelled_groups)
            {
                stop.quantity = stop.quantity.min(quantity);
                let stop_filled = price_for(&stop, panel, t, fill_price, Some(price))
                    .is_some_and(|price| settle(&make_fill(&stop, price)) > 0.0);
                if stop_filled {
                    cancelled_groups.extend(stop.oco_group);
                } else if stop.tif == TimeInForce::Gtc {
                    self.pending.push(*stop);
                }
            }
        }
        self.pending
            .retain(|order| !cancelled(order, &cancelled_groups));
        Ok(())
    }
}

fn validate_order(order: &OrderSpec) -> Result<()> {
    let positive = |value: f64| value.is_finite() && value > 0.0;
    ensure!(
        positive(order.quantity),
        "order '{}' quantity must be finite and positive",
        order.id
    );
    match order.kind {
        OrderKind::Market => (),
        OrderKind::Stop { stop_price } => {
            ensure!(
                positive(stop_price),
                "order '{}' stop price must be finite and positive",
                order.id
            );
        }
        OrderKind::Limit { limit_price } => {
            ensure!(
                positive(limit_price),
                "order '{}' limit price must be finite and positive",
                order.id
            );
        }
    }
    Ok(())
}

fn cancelled(order: &OrderSpec, groups: &HashSet<String>) -> bool {
    order
        .oco_group
        .as_ref()
        .is_some_and(|group| groups.contains(group))
}

fn make_fill(order: &OrderSpec, price: f64) -> OrderFill {
    OrderFill {
        id: order.id.clone(),
        symbol_idx: order.symbol_idx,
        side: order.side,
        quantity: order.quantity,
        price,
        reason: order.reason.clone(),
    }
}

fn price_for(
    order: &OrderSpec,
    panel: &MarketPanel,
    t: usize,
    fill_price: &FillPrice,
    entry_fill: Option<f64>,
) -> Option<f64> {
    let i = panel.idx(t, order.symbol_idx);
    if order.kind == OrderKind::Market {
        return fill_at(panel, i, fill_price);
    }
    let (open, high, low, close, volume) = (
        panel.open[i],
        panel.high[i],
        panel.low[i],
        panel.close[i],
        panel.volume[i],
    );
    if [open, high, low, close, volume]
        .iter()
        .any(|&value| !value.is_finite() || value <= 0.0)
    {
        return None;
    }
    // A stop activated after entry on this bar cannot fill at its earlier open.
    let reference = entry_fill.unwrap_or(open);
    match (order.side, order.kind) {
        (TradeSide::Sell, OrderKind::Stop { stop_price }) if low <= stop_price => {
            Some(reference.min(stop_price))
        }
        (TradeSide::Buy, OrderKind::Stop { stop_price }) if high >= stop_price => {
            Some(reference.max(stop_price))
        }
        (TradeSide::Buy, OrderKind::Limit { limit_price }) if low <= limit_price => {
            Some(open.min(limit_price))
        }
        (TradeSide::Sell, OrderKind::Limit { limit_price }) if high >= limit_price => {
            Some(open.max(limit_price))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_from_weights_with_orders;
    use crate::tests::{account_context, spec_top1};
    use qb_schema::InstrumentInfo;
    use std::collections::HashMap;

    const OPEN: &FillPrice = &FillPrice::NextOpen;
    const QUIET: [f64; 5] = [100.0, 103.0, 97.0, 100.0, 10.0];
    const BOTH_TOUCHED: [f64; 5] = [100.0, 106.0, 94.0, 100.0, 10.0];
    const STOP_BUY: OrderKind = OrderKind::Stop { stop_price: 105.0 };
    const STOP_SELL: OrderKind = OrderKind::Stop { stop_price: 95.0 };
    const LIMIT_BUY: OrderKind = OrderKind::Limit { limit_price: 95.0 };
    const LIMIT_SELL: OrderKind = OrderKind::Limit { limit_price: 105.0 };

    fn panel(bars: &[[f64; 5]]) -> MarketPanel {
        let column = |i: usize| bars.iter().map(|bar| bar[i]).collect();
        let mut panel = MarketPanel::from_prices(
            (1..=bars.len())
                .map(|day| format!("2024-01-{day:02}"))
                .collect(),
            vec!["US:A".into()],
            column(0),
            column(3),
            vec![0.0; bars.len()],
            vec![true; bars.len()],
        );
        panel.high = column(1);
        panel.low = column(2);
        panel.volume = column(4);
        panel
    }

    fn order(id: &str, side: TradeSide, kind: OrderKind) -> OrderSpec {
        OrderSpec {
            id: id.into(),
            symbol_idx: 0,
            side,
            quantity: 1.0,
            kind,
            tif: TimeInForce::NextBar,
            oco_group: None,
            attached_stop: None,
            reason: id.into(),
        }
    }

    #[test]
    fn conditional_orders_use_touch_and_open_gap_prices_by_trade_side() {
        for (side, kind, touch, gap, gap_price) in [
            (
                TradeSide::Sell,
                STOP_SELL,
                95.0,
                [90.0, 94.0, 88.0, 91.0, 10.0],
                90.0,
            ),
            (
                TradeSide::Buy,
                STOP_BUY,
                105.0,
                [110.0, 113.0, 106.0, 109.0, 10.0],
                110.0,
            ),
            (
                TradeSide::Buy,
                LIMIT_BUY,
                95.0,
                [90.0, 94.0, 88.0, 91.0, 10.0],
                90.0,
            ),
            (
                TradeSide::Sell,
                LIMIT_SELL,
                105.0,
                [110.0, 113.0, 106.0, 109.0, 10.0],
                110.0,
            ),
        ] {
            let touch_bar = [100.0, 105.0, 95.0, 100.0, 10.0];
            for (bar, expected) in [(touch_bar, touch), (gap, gap_price)] {
                let mut book = OrderBook::new(IntrabarMode::default()).unwrap();
                book.submit(order("conditional", side, kind)).unwrap();
                let fills = book.process_bar(&panel(&[bar]), 0, OPEN).unwrap();
                assert_eq!(fills.len(), 1, "{side:?} {kind:?}");
                assert_eq!(
                    (fills[0].side, fills[0].price),
                    (side, expected),
                    "{kind:?}"
                );
                assert!(book.pending().is_empty());
            }
        }
    }

    #[test]
    fn stops_precede_limits_and_cancel_oco_for_long_and_short_in_either_insertion_order() {
        for (side, stop, limit, stop_price) in [
            (TradeSide::Sell, STOP_SELL, LIMIT_SELL, 95.0),
            (TradeSide::Buy, STOP_BUY, LIMIT_BUY, 105.0),
        ] {
            for same_group in [true, false] {
                for limit_first in [true, false] {
                    let mut stop = order("stop", side, stop);
                    let mut limit = order("limit", side, limit);
                    stop.tif = TimeInForce::Gtc;
                    limit.tif = TimeInForce::Gtc;
                    if same_group {
                        stop.oco_group = Some("exit".into());
                        limit.oco_group = stop.oco_group.clone();
                    }
                    let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
                    for order in if limit_first {
                        [limit, stop]
                    } else {
                        [stop, limit]
                    } {
                        book.submit(order).unwrap();
                    }
                    let panel = panel(&[BOTH_TOUCHED; 2]);
                    let fills = book.process_bar(&panel, 0, OPEN).unwrap();
                    let ids: Vec<_> = fills.iter().map(|fill| fill.id.as_str()).collect();
                    assert_eq!(
                        ids,
                        if same_group {
                            &["stop"][..]
                        } else {
                            &["stop", "limit"][..]
                        }
                    );
                    assert_eq!(fills[0].price, stop_price);
                    assert!(book.pending().is_empty());
                    assert!(book.process_bar(&panel, 1, OPEN).unwrap().is_empty());
                }
            }
        }
    }

    #[test]
    fn attached_stops_fill_after_entries_and_bound_gap_prices_to_the_entry() {
        let buy_limit = OrderKind::Limit { limit_price: 100.0 };
        let sell_limit = OrderKind::Limit { limit_price: 100.0 };
        for (side, entry, stop, bar, fill_mode, prices) in [
            (
                TradeSide::Buy,
                buy_limit,
                STOP_SELL,
                BOTH_TOUCHED,
                OPEN,
                [100.0, 95.0],
            ),
            (
                TradeSide::Sell,
                sell_limit,
                STOP_BUY,
                BOTH_TOUCHED,
                OPEN,
                [100.0, 105.0],
            ),
            (
                TradeSide::Buy,
                buy_limit,
                STOP_SELL,
                [90.0, 101.0, 88.0, 100.0, 10.0],
                OPEN,
                [90.0, 90.0],
            ),
            (
                TradeSide::Sell,
                sell_limit,
                STOP_BUY,
                [110.0, 112.0, 99.0, 100.0, 10.0],
                OPEN,
                [110.0, 110.0],
            ),
            (
                TradeSide::Buy,
                OrderKind::Market,
                STOP_SELL,
                [90.0, 103.0, 88.0, 100.0, 10.0],
                &FillPrice::NextClose,
                [100.0, 95.0],
            ),
            (
                TradeSide::Sell,
                OrderKind::Market,
                STOP_BUY,
                [110.0, 112.0, 98.0, 100.0, 10.0],
                &FillPrice::NextClose,
                [100.0, 105.0],
            ),
            (
                TradeSide::Buy,
                STOP_BUY,
                STOP_SELL,
                BOTH_TOUCHED,
                OPEN,
                [105.0, 95.0],
            ),
            (
                TradeSide::Sell,
                STOP_SELL,
                STOP_BUY,
                BOTH_TOUCHED,
                OPEN,
                [95.0, 105.0],
            ),
        ] {
            let exit = if side == TradeSide::Buy {
                TradeSide::Sell
            } else {
                TradeSide::Buy
            };
            let mut entry = order("entry", side, entry);
            entry.attached_stop = Some(Box::new(order("attached", exit, stop)));
            let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
            book.submit(entry).unwrap();
            let fills = book.process_bar(&panel(&[bar]), 0, fill_mode).unwrap();
            assert_eq!(
                fills
                    .iter()
                    .map(|f| (f.id.as_str(), f.side, f.price))
                    .collect::<Vec<_>>(),
                [("entry", side, prices[0]), ("attached", exit, prices[1])]
            );
            assert!(book.pending().is_empty());
        }
    }

    #[test]
    fn next_bar_orders_expire_while_gtc_orders_roll_until_triggered() {
        let panel = panel(&[QUIET, QUIET, BOTH_TOUCHED]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let mut gtc = order("gtc", TradeSide::Sell, STOP_SELL);
        gtc.tif = TimeInForce::Gtc;
        book.submit(order("next", TradeSide::Sell, STOP_SELL))
            .unwrap();
        book.submit(gtc.clone()).unwrap();
        for t in 0..2 {
            assert!(book.process_bar(&panel, t, OPEN).unwrap().is_empty());
            assert_eq!(book.pending(), std::slice::from_ref(&gtc));
        }
        let fills = book.process_bar(&panel, 2, OPEN).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].id, "gtc");
        assert!(book.pending().is_empty());
    }

    #[test]
    fn attached_gtc_is_inactive_until_entry_and_survives_until_a_later_bar() {
        let first = [100.0, 103.0, 90.0, 100.0, 10.0];
        let entry_bar = [100.0, 106.0, 97.0, 100.0, 10.0];
        let panel = panel(&[first, entry_bar, BOTH_TOUCHED]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let mut stop = order("stop", TradeSide::Sell, STOP_SELL);
        stop.tif = TimeInForce::Gtc;
        let mut entry = order("entry", TradeSide::Buy, STOP_BUY);
        entry.tif = TimeInForce::Gtc;
        entry.attached_stop = Some(Box::new(stop.clone()));
        book.submit(entry).unwrap();
        assert!(book.process_bar(&panel, 0, OPEN).unwrap().is_empty());
        assert_eq!(book.pending()[0].id, "entry");
        assert_eq!(book.process_bar(&panel, 1, OPEN).unwrap()[0].id, "entry");
        assert_eq!(book.pending(), &[stop]);
        assert_eq!(book.process_bar(&panel, 2, OPEN).unwrap()[0].id, "stop");
        assert!(book.pending().is_empty());
    }

    #[test]
    fn invalid_or_suspended_bar_blocks_conditions_without_extending_next_bar_orders() {
        for field in 0..5 {
            for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
                let mut bar = BOTH_TOUCHED;
                bar[field] = invalid;
                let panel = panel(&[bar, BOTH_TOUCHED]);
                let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
                let mut stop = order("stop", TradeSide::Sell, STOP_SELL);
                stop.tif = TimeInForce::Gtc;
                book.submit(stop.clone()).unwrap();
                book.submit(order("limit", TradeSide::Buy, LIMIT_BUY))
                    .unwrap();
                assert!(
                    book.process_bar(&panel, 0, OPEN).unwrap().is_empty(),
                    "field {field}: {invalid}"
                );
                assert_eq!(book.pending(), &[stop]);
                assert_eq!(book.process_bar(&panel, 1, OPEN).unwrap()[0].id, "stop");
            }
        }
    }

    #[test]
    fn market_orders_use_the_configured_fill_price_and_need_a_valid_price() {
        let mut panel = panel(&[BOTH_TOUCHED; 2]);
        panel.has_vwap = true;
        panel.vwap = vec![f64::NAN, 101.0];
        panel.close[0] = f64::NAN;
        panel.volume[1] = 0.0;
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let mut market = order("market", TradeSide::Buy, OrderKind::Market);
        market.tif = TimeInForce::Gtc;
        book.submit(market.clone()).unwrap();
        assert!(
            book.process_bar(&panel, 0, &FillPrice::VwapNext)
                .unwrap()
                .is_empty()
        );
        assert_eq!(book.pending(), &[market]);
        let fills = book.process_bar(&panel, 1, &FillPrice::VwapNext).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].price, 101.0);
    }

    #[test]
    fn fine_mode_is_rejected() {
        let Err(error) = OrderBook::new(IntrabarMode::Fine) else {
            panic!("fine mode accepted")
        };
        assert!(
            error
                .to_string()
                .contains("intrabar fine 需要细粒度数据，v1 暂未实现")
        );
    }

    #[test]
    fn attached_stop_settles_only_the_shares_opened_under_margin_cap() {
        let panel = panel(&[QUIET, BOTH_TOUCHED, QUIET]);
        let mut entry = order("entry", TradeSide::Buy, OrderKind::Market);
        entry.quantity = 30.0;
        let mut stop = order("attached", TradeSide::Sell, STOP_SELL);
        stop.quantity = 30.0;
        entry.attached_stop = Some(Box::new(stop));
        let scheduled = BTreeMap::from([(0, vec![entry])]);
        let mut ctx = account_context(&panel);
        ctx.execution.commission_bps = 100.0;
        let out = run_from_weights_with_orders(
            &panel,
            &[0.0; 3],
            Some(&[false; 3]),
            &scheduled,
            IntrabarMode::WorstCase,
            &spec_top1("automatic-stop"),
            &ctx,
            &HashMap::new(),
            "automatic-stop",
        )
        .unwrap();
        let [entry, stop] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!((&*entry.reason, &*stop.reason), ("entry", "attached"));
        assert_eq!(entry.date, panel.bar_label(1));
        assert_eq!(stop.date, entry.date);
        assert_eq!((entry.price, stop.price), (100.0, 95.0));
        let filled = 1000.0 / 51.0;
        assert!((entry.quantity.unwrap() - filled).abs() < 1e-9);
        assert_eq!(stop.quantity, Some(-entry.quantity.unwrap()));
        assert_eq!(stop.holding_days, Some(0));
        let equity = &out.equity_curve[1];
        let expected_cash = 1000.0 - (5.0 + 1.95) * filled;
        assert!((equity.cash.unwrap() - expected_cash).abs() < 1e-9);
        assert!((equity.equity * 1000.0 - expected_cash).abs() < 1e-9);
        assert_eq!(equity.margin_used, Some(0.0));
    }

    #[test]
    fn account_settles_limit_and_stop_fees_before_close_margin_check() {
        let panel = panel(&[
            QUIET,
            [105.0, 110.0, 95.0, 100.0, 10.0],
            [90.0, 92.0, 20.0, 30.0, 10.0],
            [30.0, 31.0, 29.0, 30.0, 10.0],
        ]);
        let mut entry = order(
            "limit-entry",
            TradeSide::Buy,
            OrderKind::Limit { limit_price: 100.0 },
        );
        entry.quantity = 8.0;
        let mut exit = order(
            "protective-stop",
            TradeSide::Sell,
            OrderKind::Stop { stop_price: 80.0 },
        );
        exit.quantity = 2.0;
        let scheduled = BTreeMap::from([(0, vec![entry]), (1, vec![exit])]);
        let spec = spec_top1("orders");
        let mut ctx = account_context(&panel);
        ctx.execution.commission_bps = 50.0;
        ctx.execution.slippage_bps = 30.0;
        ctx.execution.spread_bps = 20.0;
        let id = panel.symbols[0].clone();
        let instruments = HashMap::from([(
            id.clone(),
            InstrumentInfo {
                id,
                source_id: panel.source_id.clone(),
                start: panel.bar_label(0),
                end: panel.bar_label(3),
                name: None,
                kind: None,
                lot_size: None,
                tick_size: None,
                multiplier: Some(2.0),
                margin_rate: None,
                shortable: None,
            },
        )]);
        let run = |ctx: &crate::RunContext, mode| {
            run_from_weights_with_orders(
                &panel,
                &[0.0; 4],
                Some(&[false; 4]),
                &scheduled,
                mode,
                &spec,
                ctx,
                &instruments,
                "orders",
            )
        };
        let out = run(&ctx, IntrabarMode::WorstCase).unwrap();
        let [entry, exit, liquidation] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(
            (&*entry.reason, entry.price, entry.quantity, &entry.date),
            ("limit-entry", 100.0, Some(8.0), &panel.bar_label(1))
        );
        assert_eq!(
            (&*exit.reason, exit.price, exit.quantity, &exit.date),
            ("protective-stop", 80.0, Some(-2.0), &panel.bar_label(2))
        );
        assert_eq!(exit.holding_days, Some(1));
        let near = |actual: f64, expected: f64| {
            assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}")
        };
        near(exit.realized_pnl_pct.unwrap(), -0.2);
        assert_eq!(
            (&*liquidation.reason, liquidation.price, &liquidation.date),
            ("liquidation", 30.0, &panel.bar_label(3))
        );
        near(liquidation.quantity.unwrap(), 6.0 * 60.8 / 180.0 - 6.0);
        assert!(
            out.summary
                .snooping_guard
                .compliance_warnings
                .iter()
                .any(|w| w.contains("维持保证金不足"))
        );

        let mut cash = 1000.0;
        let mut held = 0.0;
        for (t, point) in out.equity_curve.iter().enumerate() {
            for trade in out.trades.iter().filter(|trade| trade.date == point.date) {
                let quantity = trade.quantity.unwrap();
                let notional = quantity * trade.price * 2.0;
                cash -= notional + notional.abs() * 0.01;
                held += quantity;
            }
            let next_open = panel.open.get(t + 1).copied().unwrap_or(panel.open[t]);
            near(point.cash.unwrap(), cash);
            near(point.equity * 1000.0 - held * next_open * 2.0, cash);
            near(point.margin_used.unwrap(), held * panel.close[t]);
        }
        assert!(
            run(&ctx, IntrabarMode::Fine)
                .err()
                .unwrap()
                .to_string()
                .contains("intrabar fine 需要细粒度数据，v1 暂未实现")
        );
        ctx.execution.account = None;
        assert!(
            run(&ctx, IntrabarMode::WorstCase)
                .err()
                .unwrap()
                .to_string()
                .contains("orders require an account")
        );
    }
}
