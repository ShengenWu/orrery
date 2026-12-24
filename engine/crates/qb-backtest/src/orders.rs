//! Bar-based order matching for the share account.

use crate::{OrderSource, account::fill_at, costs::unfilled_qty, reason_code};
use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{FillPrice, TradeSide};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) const POSITION_TOLERANCE: f64 = 1e-12;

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
    /// Limit settlement to the quantity that offsets the current position.
    pub reduce_only: bool,
    pub kind: OrderKind,
    pub tif: TimeInForce,
    pub oco_group: Option<String>,
    pub attached_stop: Option<Box<OrderSpec>>,
    /// Same-bar entry eligible only after this order fully closes the position.
    pub on_full_close: Option<Box<OrderSpec>>,
    pub reason: String,
}

impl OrderSpec {
    pub(super) fn reducible_quantity(&self, held: f64) -> Option<f64> {
        let closable = match self.side {
            TradeSide::Buy => -held,
            TradeSide::Sell => held,
        };
        (closable > 0.0).then(|| self.quantity.min(closable))
    }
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

#[derive(Default)]
pub(super) struct OrderSettlement {
    pub quantity: f64,
    /// Unexecuted quantity that the account can retry after a fill limit.
    pub remaining: f64,
    pub position_closed: bool,
}

#[derive(Clone, Copy)]
pub(super) struct OrderSchedule<'a> {
    pub orders: &'a BTreeMap<usize, Vec<OrderSpec>>,
    pub intrabar: IntrabarMode,
}

impl OrderSchedule<'_> {
    pub(super) fn submit(book: &mut OrderBook, orders: impl IntoIterator<Item = OrderSpec>) -> Result<()> {
        for order in orders {
            book.submit(order)?;
        }
        Ok(())
    }
}

/// Orders submitted between calls become eligible on the next processed bar.
pub struct OrderBook {
    pending: Vec<OrderSpec>,
    // Native attribution travels with the order ID through GTC orders and
    // triggered remainders. Public orders continue to supply their own reason.
    sources: HashMap<String, OrderSource>,
    // Triggered remainders form a prefix; new submissions append to the end.
    remainder_count: usize,
}

impl OrderBook {
    pub fn new(mode: IntrabarMode) -> Result<Self> {
        ensure!(
            mode == IntrabarMode::WorstCase,
            "intrabar fine 需要细粒度数据，v1 暂未实现"
        );
        Ok(Self {
            pending: Vec::new(),
            sources: HashMap::new(),
            remainder_count: 0,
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
                    && stop.attached_stop.is_none()
                    && stop.on_full_close.is_none(),
                "order '{}' must attach a single opposite-side stop for at most its own quantity",
                order.id,
            );
        }
        if let Some(reverse) = &order.on_full_close {
            validate_order(reverse)?;
            ensure!(
                reverse.side == order.side
                    && reverse.symbol_idx == order.symbol_idx
                    && order.attached_stop.is_none()
                    && reverse.attached_stop.is_none()
                    && reverse.on_full_close.is_none(),
                "order '{}' must attach a standalone same-side reversal for its own symbol",
                order.id,
            );
        }
        self.pending.push(order);
        Ok(())
    }

    pub(super) fn submit_attributed(
        &mut self,
        order: OrderSpec,
        source: OrderSource,
        reversal_source: Option<OrderSource>,
    ) -> Result<()> {
        self.submit(order)?;
        let order = self.pending.last().unwrap();
        self.sources.insert(order.id.clone(), source);
        if let Some((reverse, source)) = order.on_full_close.as_ref().zip(reversal_source) {
            self.sources.insert(reverse.id.clone(), source);
        }
        Ok(())
    }

    pub(super) fn adjust_split(&mut self, symbol: usize, ratio: f64) {
        fn adjust(order: &mut OrderSpec, ratio: f64) {
            order.quantity *= ratio;
            match &mut order.kind {
                OrderKind::Limit { limit_price } => *limit_price /= ratio,
                OrderKind::Stop { stop_price } => *stop_price /= ratio,
                OrderKind::Market => {}
            }
            for child in [&mut order.attached_stop, &mut order.on_full_close].into_iter().flatten() {
                adjust(child, ratio);
            }
        }
        for order in self.pending.iter_mut().filter(|o| o.symbol_idx == symbol) {
            adjust(order, ratio);
        }
    }

    pub fn pending(&self) -> &[OrderSpec] {
        &self.pending
    }

    /// Shrink outstanding entries and contingent reversals, preserving the
    /// relative order and prefix of triggered remainders.
    pub(super) fn scale_pending_entries(&mut self, ratio: f64) -> usize {
        if ratio >= 1.0 {
            return 0;
        }
        let mut changed = 0;
        let mut visited = 0;
        let mut kept_remainders = 0;
        self.pending.retain_mut(|order| {
            let was_remainder = visited < self.remainder_count;
            visited += 1;
            if let Some(reverse) = &mut order.on_full_close
                && !reverse.reduce_only
            {
                changed += 1;
                reverse.quantity *= ratio;
                if reverse.quantity <= POSITION_TOLERANCE {
                    order.on_full_close = None;
                }
            }
            if !order.reduce_only {
                changed += 1;
                order.quantity *= ratio;
                if order.quantity <= POSITION_TOLERANCE {
                    return false;
                }
            }
            kept_remainders += usize::from(was_remainder);
            true
        });
        self.remainder_count = kept_remainders;
        changed
    }

    pub fn has_pending(&self, symbol_idx: usize, side: TradeSide) -> bool {
        self.pending.iter().any(|order| order.symbol_idx == symbol_idx && order.side == side)
    }

    pub(super) fn clear_remainders(&mut self) {
        self.pending
            .drain(..std::mem::take(&mut self.remainder_count));
    }

    /// Preserve the triggered prefix while cancelling orders by their source or position.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&OrderSpec, bool) -> bool) {
        let mut index = 0;
        let mut remainders = 0;
        self.pending.retain(|order| {
            let triggered = index < self.remainder_count;
            index += 1;
            let kept = keep(order, triggered);
            remainders += usize::from(kept && triggered);
            kept
        });
        self.remainder_count = remainders;
    }

    pub(super) fn has_triggered(&self, mut matches: impl FnMut(&OrderSpec) -> bool) -> bool {
        self.pending[..self.remainder_count].iter().any(&mut matches)
    }

    /// Clear the usual remainders and retire exits with no position left to reduce.
    pub(super) fn clear_after_liquidation(&mut self, position_at: impl Fn(usize) -> Option<f64>) {
        self.clear_remainders();
        self.retire_unreducible(position_at);
    }

    pub(super) fn retire_unreducible(&mut self, position_at: impl Fn(usize) -> Option<f64>) {
        self.retain(|order, _| {
            !order.reduce_only
                || position_at(order.symbol_idx)
                    .is_none_or(|held| order.reducible_quantity(held).is_some())
        });
    }

    pub(super) fn has_rule_exit_remainder(&self, symbol_idx: usize) -> bool {
        self.pending[..self.remainder_count].iter().any(|order| {
            order.symbol_idx == symbol_idx && order.reduce_only && reason_code(&order.reason) == "rule_exit"
        })
    }

    /// Match prices and report fills in settlement order without a share ledger.
    pub fn process_bar(
        &mut self,
        panel: &MarketPanel,
        t: usize,
        fill_price: &FillPrice,
    ) -> Result<Vec<OrderFill>> {
        let mut fills = Vec::new();
        self.process_bar_with(panel, t, fill_price, |order, price| {
            fills.push(make_fill(order, price));
            Some(OrderSettlement {
                quantity: order.quantity,
                ..OrderSettlement::default()
            })
        })?;
        Ok(fills)
    }

    /// `settle` can trim the order's quantity before executing it. `None` cancels
    /// the order. A zero settlement follows the normal time-in-force rules.
    pub(super) fn process_bar_with(
        &mut self,
        panel: &MarketPanel,
        t: usize,
        fill_price: &FillPrice,
        mut settle: impl FnMut(&mut OrderSpec, f64) -> Option<OrderSettlement>,
    ) -> Result<()> {
        self.process_bar_prioritized(panel, t, fill_price, |_| 0, |order, price, _| settle(order, price))
    }

    pub(super) fn process_bar_prioritized(
        &mut self,
        panel: &MarketPanel,
        t: usize,
        fill_price: &FillPrice,
        priority: impl Fn(&OrderSpec) -> u8,
        mut settle: impl FnMut(&mut OrderSpec, f64, Option<OrderSource>) -> Option<OrderSettlement>,
    ) -> Result<()> {
        ensure!(t < panel.n_dates(), "order bar index {t} is out of range");
        for order in &self.pending {
            ensure!(
                order.symbol_idx < panel.n_symbols(),
                "order '{}' symbol index is out of range",
                order.id
            );
        }
        let remainder_count = std::mem::take(&mut self.remainder_count);
        let mut pending: Vec<_> = std::mem::take(&mut self.pending)
            .into_iter()
            .enumerate()
            .map(|(i, order)| (order, i < remainder_count))
            .collect();
        pending.sort_by_key(|(order, _)| {
            (priority(order), !matches!(order.kind, OrderKind::Stop { .. }))
        });
        let sources = &self.sources;
        let mut settle = |order: &mut OrderSpec, price| {
            let source = sources.get(&order.id).copied();
            settle(order, price, source)
        };
        let mut remainders = Vec::new();
        let mut cancelled_groups = HashSet::new();
        for (mut order, is_remainder) in pending {
            // A reversal belongs to the first eligible bar, including when the
            // parent itself stays in the book as a GTC order or remainder.
            let reverse = order.on_full_close.take();
            if cancelled(&order, &cancelled_groups) {
                continue;
            }
            let price = if is_remainder {
                fill_at(panel, panel.idx(t, order.symbol_idx), fill_price)
            } else {
                price_for(&order, panel, t, fill_price, None)
            };
            let Some(price) = price else {
                keep_unmatched(order, is_remainder, &mut self.pending, &mut remainders);
                continue;
            };
            let requested = order.quantity;
            let Some(result) = settle(&mut order, price) else {
                continue;
            };
            if result.quantity == 0.0 {
                if is_remainder || (order.kind == OrderKind::Market && result.remaining > 0.0) {
                    enqueue_remainder(&mut remainders, order, &result);
                } else if order.tif == TimeInForce::Gtc {
                    self.pending.push(order);
                }
                continue;
            }
            cancelled_groups.extend(order.oco_group.take());
            if result.remaining <= POSITION_TOLERANCE
                && result.position_closed
                && requested - result.quantity <= POSITION_TOLERANCE
                && let Some(mut reverse) = reverse
                && !cancelled(&reverse, &cancelled_groups)
                && let Some(price) = price_for(&reverse, panel, t, fill_price, None)
                && settle(&mut reverse, price).is_some_and(|result| result.quantity > 0.0)
            {
                cancelled_groups.extend(reverse.oco_group);
            }
            if let Some(mut stop) = order.attached_stop.take()
                && !cancelled(&stop, &cancelled_groups)
            {
                stop.reduce_only = true;
                let protected = stop.quantity.min(result.quantity);
                if result.remaining > 0.0 && stop.quantity > protected {
                    let mut future_stop = stop.clone();
                    future_stop.quantity -= protected;
                    order.attached_stop = Some(future_stop);
                }
                stop.quantity = protected;
                let stop_result = match price_for(&stop, panel, t, fill_price, Some(price)) {
                    Some(price) => settle(&mut stop, price),
                    None => Some(OrderSettlement::default()),
                };
                if let Some(stop_result) = stop_result {
                    if stop_result.quantity > 0.0 {
                        cancelled_groups.extend(stop.oco_group.take());
                        enqueue_remainder(&mut remainders, *stop, &stop_result);
                    } else if stop.tif == TimeInForce::Gtc {
                        self.pending.push(*stop);
                    }
                }
            }
            enqueue_remainder(&mut remainders, order, &result);
        }
        self.pending
            .retain(|order| !cancelled(order, &cancelled_groups));
        remainders.retain(|order| !cancelled(order, &cancelled_groups));
        self.remainder_count = remainders.len();
        self.pending.splice(..0, remainders);
        if !self.sources.is_empty() {
            let pending_ids: HashSet<_> = self.pending.iter().map(|order| order.id.as_str()).collect();
            self.sources.retain(|id, _| pending_ids.contains(id.as_str()));
        }
        Ok(())
    }
}

fn keep_unmatched(
    order: OrderSpec,
    is_remainder: bool,
    pending: &mut Vec<OrderSpec>,
    remainders: &mut Vec<OrderSpec>,
) {
    if is_remainder {
        remainders.push(order);
    } else if order.tif == TimeInForce::Gtc {
        pending.push(order);
    }
}

fn enqueue_remainder(
    remainders: &mut Vec<OrderSpec>,
    mut order: OrderSpec,
    result: &OrderSettlement,
) {
    let remaining = unfilled_qty(order.quantity, result.quantity).min(result.remaining);
    if remaining == 0.0 {
        return;
    }
    order.quantity = remaining;
    order.attached_stop = order.attached_stop.take().and_then(|mut stop| {
        stop.quantity = stop.quantity.min(remaining);
        (stop.quantity > 0.0).then_some(stop)
    });
    remainders.push(order);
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

pub(super) fn make_fill(order: &OrderSpec, price: f64) -> OrderFill {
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
            reduce_only: false,
            kind,
            tif: TimeInForce::NextBar,
            oco_group: None,
            attached_stop: None,
            on_full_close: None,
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
        assert_eq!(book.pending(), &[OrderSpec { reduce_only: true, ..stop }]);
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
    fn triggered_remainders_trade_at_the_next_market_price_and_can_be_cancelled() {
        let panel = panel(&[BOTH_TOUCHED, QUIET, QUIET]);
        let setup = || {
            let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
            let mut stop = order("triggered", TradeSide::Sell, STOP_SELL);
            stop.quantity = 5.0;
            let mut gtc = order(
                "untriggered",
                TradeSide::Buy,
                OrderKind::Limit { limit_price: 1.0 },
            );
            gtc.tif = TimeInForce::Gtc;
            book.submit(stop).unwrap();
            book.submit(gtc).unwrap();
            book.process_bar_with(&panel, 0, OPEN, |order, price| {
                assert_eq!((order.quantity, price), (5.0, 95.0));
                Some(OrderSettlement {
                    quantity: 2.0,
                    remaining: 3.0,
                    ..OrderSettlement::default()
                })
            })
            .unwrap();
            book
        };

        let mut book = setup();
        assert_eq!(book.pending()[0].quantity, 3.0);
        book.process_bar_with(&panel, 1, OPEN, |order, price| {
            assert_eq!((order.quantity, price), (3.0, 100.0));
            Some(OrderSettlement {
                quantity: 0.0,
                remaining: 3.0,
                ..OrderSettlement::default()
            })
        })
        .unwrap();
        let fills = book.process_bar(&panel, 2, OPEN).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(
            (fills[0].id.as_str(), fills[0].quantity, fills[0].price),
            ("triggered", 3.0, 100.0)
        );
        assert_eq!(book.pending()[0].id, "untriggered");

        let mut book = setup();
        book.clear_remainders();
        assert_eq!(book.pending().len(), 1);
        assert_eq!(book.pending()[0].id, "untriggered");
    }

    #[test]
    fn zero_settlement_expires_fresh_next_bar_but_keeps_gtc() {
        let panel = panel(&[BOTH_TOUCHED; 2]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        book.submit(order("next", TradeSide::Sell, STOP_SELL))
            .unwrap();
        let mut gtc = order("gtc", TradeSide::Sell, STOP_SELL);
        gtc.tif = TimeInForce::Gtc;
        book.submit(gtc).unwrap();
        book.process_bar_with(&panel, 0, OPEN, |order, _| {
            Some(OrderSettlement {
                quantity: 0.0,
                remaining: order.quantity,
                ..OrderSettlement::default()
            })
        })
        .unwrap();
        assert_eq!(book.pending().len(), 1);
        assert_eq!(book.pending()[0].id, "gtc");
        assert_eq!(book.process_bar(&panel, 1, OPEN).unwrap()[0].id, "gtc");
    }

    #[test]
    fn rule_gate_parent_retries_never_carry_the_reversal() {
        let panel = panel(&[QUIET, BOTH_TOUCHED]);
        for (kind, first) in [
            (STOP_SELL, None),
            (OrderKind::Market, Some((0.0, 1.0, false))),
            (OrderKind::Market, Some((0.75, 0.25, false))),
            // A discarded tail can leave remaining=0 while shares are still held.
            (OrderKind::Market, Some((0.75, 0.0, false))),
            (OrderKind::Market, Some((1.0, 0.0, false))),
        ] {
            let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
            let mut parent = order("exit", TradeSide::Sell, kind);
            parent.tif = TimeInForce::Gtc;
            parent.on_full_close = Some(Box::new(order("reverse", TradeSide::Sell, OrderKind::Market)));
            book.submit(parent).unwrap();
            let mut attempted = Vec::new();
            book.process_bar_with(&panel, 0, OPEN, |order, _| {
                attempted.push(order.id.clone());
                let (quantity, remaining, position_closed) = first.expect("parent should not trigger");
                Some(OrderSettlement { quantity, remaining, position_closed })
            }).unwrap();
            assert_eq!(attempted.len(), usize::from(first.is_some()));
            let pending = usize::from(first.is_none_or(|(_, remaining, _)| remaining > 0.0));
            assert_eq!(book.pending().len(), pending);
            assert!(book.pending().iter().all(|order| order.on_full_close.is_none()));
            attempted.clear();
            book.process_bar_with(&panel, 1, OPEN, |order, _| {
                attempted.push(order.id.clone());
                Some(OrderSettlement { quantity: order.quantity, remaining: 0.0, position_closed: true })
            }).unwrap();
            assert_eq!(attempted, vec!["exit"; pending]);
        }
    }

    #[test]
    fn rule_gate_untriggered_gtc_reversal_expires_even_after_a_full_close() {
        let panel = panel(&[QUIET, BOTH_TOUCHED]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let mut parent = order("exit", TradeSide::Sell, OrderKind::Market);
        let mut reverse = order("reverse", TradeSide::Sell, STOP_SELL);
        reverse.tif = TimeInForce::Gtc;
        parent.on_full_close = Some(Box::new(reverse));
        book.submit(parent).unwrap();
        book.process_bar_with(&panel, 0, OPEN, |order, _| {
            assert_eq!(order.id, "exit");
            Some(OrderSettlement { quantity: order.quantity, remaining: 0.0, position_closed: true })
        }).unwrap();
        assert!(book.pending().is_empty());
        assert!(book.process_bar(&panel, 1, OPEN).unwrap().is_empty());
    }

    fn run_account_orders(
        panel: &MarketPanel,
        entry: OrderSpec,
        max_participation: Option<f64>,
    ) -> crate::BacktestOutput {
        let mut ctx = account_context(panel);
        ctx.execution.max_participation = max_participation;
        run_order_schedule(panel, &ctx, BTreeMap::from([(0, vec![entry])]))
    }

    fn run_order_schedule(
        panel: &MarketPanel,
        ctx: &crate::RunContext,
        orders: BTreeMap<usize, Vec<OrderSpec>>,
    ) -> crate::BacktestOutput {
        let empty = vec![0.0; panel.n_dates()];
        let no_rebalance = vec![false; panel.n_dates()];
        run_from_weights_with_orders(
            panel,
            &empty,
            Some(&no_rebalance),
            &orders,
            IntrabarMode::WorstCase,
            &spec_top1("capped-orders"),
            ctx,
            &HashMap::new(),
            "capped-orders",
        )
        .unwrap()
    }

    #[test]
    fn split_rescales_pending_limit_and_attached_stop_before_matching() {
        let mut p = panel(&[QUIET, [50.0, 52.0, 44.0, 50.0, 10.0]]);
        p.price_adjusted = false;
        p.split_adjustments.push((1, 0, 2.0));
        let mut entry = order("entry", TradeSide::Buy, LIMIT_BUY);
        let mut stop = order("exit", TradeSide::Sell, OrderKind::Stop { stop_price: 90.0 });
        stop.reduce_only = true;
        entry.attached_stop = Some(Box::new(stop));
        let out = run_account_orders(&p, entry, None);
        assert_eq!(out.trades.len(), 2);
        assert_eq!((out.trades[0].price, out.trades[0].quantity), (47.5, Some(2.0)));
        assert_eq!((out.trades[1].price, out.trades[1].quantity), (45.0, Some(-2.0)));
    }

    #[test]
    fn stop_with_nan_volume_does_not_reach_settlement() {
        let mut illiquid = BOTH_TOUCHED;
        illiquid[4] = f64::NAN;
        let mut panel = panel(&[illiquid, BOTH_TOUCHED]);
        panel.extra.insert("amount".into(), vec![2000.0; 2]);
        let mut stop = order("stop", TradeSide::Buy, STOP_BUY);
        stop.tif = TimeInForce::Gtc;
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        book.submit(stop).unwrap();
        book.process_bar_with(&panel, 0, OPEN, |_, _| {
            panic!("invalid volume reached settlement")
        })
        .unwrap();
        let fills = book.process_bar(&panel, 1, OPEN).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].price, 105.0);
    }

    #[test]
    fn participation_keeps_gtc_limit_and_expires_next_bar_limit_on_a_halt() {
        let mut halted = BOTH_TOUCHED;
        halted[4] = 0.0;
        let mut panel = panel(&[QUIET, halted, BOTH_TOUCHED]);
        panel.extra.insert("amount".into(), vec![2000.0; 3]);
        let limit = order("limit", TradeSide::Buy, LIMIT_BUY);
        let next_bar = run_account_orders(&panel, limit.clone(), Some(0.5));
        assert!(next_bar.trades.is_empty());
        let gtc = run_account_orders(
            &panel,
            OrderSpec {
                tif: TimeInForce::Gtc,
                ..limit
            },
            Some(0.5),
        );
        let [fill] = gtc.trades.as_slice() else {
            panic!("{:?}", gtc.trades)
        };
        assert_eq!(
            (fill.date.as_str(), fill.price),
            (panel.bar_label(2).as_str(), 95.0)
        );
        assert_eq!(gtc.equity_curve[1].cash, Some(1000.0));
    }

    #[test]
    fn market_order_rolls_on_a_halt_with_participation_and_keeps_legacy_fill_without_it() {
        let mut halted = QUIET;
        halted[4] = 0.0;
        let panel = panel(&[QUIET, halted, QUIET]);
        let market = order("market", TradeSide::Buy, OrderKind::Market);
        let legacy = run_account_orders(&panel, market.clone(), None);
        let [legacy_fill] = legacy.trades.as_slice() else {
            panic!("{:?}", legacy.trades)
        };
        assert_eq!(
            (legacy_fill.date.as_str(), legacy_fill.price),
            (panel.bar_label(1).as_str(), 100.0)
        );
        let capped = run_account_orders(&panel, market, Some(0.5));
        let [fill] = capped.trades.as_slice() else {
            panic!("{:?}", capped.trades)
        };
        assert_eq!(
            (fill.date.as_str(), fill.price, fill.partial),
            (panel.bar_label(2).as_str(), 100.0, None)
        );
        assert_eq!(capped.equity_curve[1].cash, Some(1000.0));
    }

    #[test]
    fn attached_stop_shares_entry_bar_cap_and_retries_the_unfilled_exit() {
        let mut panel = panel(&[QUIET, BOTH_TOUCHED, QUIET]);
        panel
            .extra
            .insert("amount".into(), vec![2000.0, 800.0, 2000.0]);
        let mut entry = order("entry", TradeSide::Buy, OrderKind::Market);
        entry.quantity = 3.0;
        let mut stop = order("attached", TradeSide::Sell, STOP_SELL);
        stop.quantity = 3.0;
        entry.attached_stop = Some(Box::new(stop));
        let out = run_account_orders(&panel, entry, Some(0.5));
        let [entry, partial, rest] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(
            (entry.price, entry.quantity, entry.partial),
            (100.0, Some(3.0), None)
        );
        assert_eq!((partial.price, partial.partial), (95.0, Some(true)));
        assert_eq!(partial.date, entry.date);
        let near = |actual: f64, expected: f64| {
            assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}")
        };
        near(-partial.quantity.unwrap() * 95.0, 100.0);
        assert_eq!(
            (rest.date.as_str(), rest.price, rest.partial),
            (panel.bar_label(2).as_str(), 100.0, None)
        );
        near(partial.quantity.unwrap() + rest.quantity.unwrap(), -3.0);
    }

    #[test]
    fn entry_remainder_discards_margin_rejection_and_protects_only_executed_slices() {
        let mut panel = panel(&[QUIET, BOTH_TOUCHED, QUIET, BOTH_TOUCHED]);
        panel
            .extra
            .insert("amount".into(), vec![10_000.0, 2000.0, 10_000.0, 10_000.0]);
        let mut entry = order("entry", TradeSide::Buy, OrderKind::Market);
        entry.quantity = 30.0;
        let mut stop = order("attached", TradeSide::Sell, STOP_SELL);
        stop.quantity = 30.0;
        stop.tif = TimeInForce::Gtc;
        entry.attached_stop = Some(Box::new(stop));
        let out = run_account_orders(&panel, entry, Some(0.5));
        let [first, rest, stop1, stop2] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!((first.quantity, first.partial), (Some(10.0), Some(true)));
        assert_eq!((rest.quantity, rest.partial), (Some(10.0), None));
        for stop in [stop1, stop2] {
            assert_eq!(
                (stop.reason.as_str(), stop.quantity, stop.partial),
                ("attached", Some(-10.0), None)
            );
            assert_eq!(stop.date, panel.bar_label(3));
        }
        assert_eq!(out.equity_curve[3].margin_used, Some(0.0));
    }

    #[test]
    fn conditional_fill_uses_impact_inputs_from_the_previous_close() {
        let original = (0..23).map(|t| if t % 2 == 0 { 100.0 } else { 125.0 });
        let mut closes: Vec<_> = original.collect();
        closes[21] = 1000.0;
        let mut panel = MarketPanel::from_prices(
            (1..=23).map(|day| format!("2024-01-{day:02}")).collect(),
            vec!["US:A".into()],
            vec![100.0; 23],
            closes,
            vec![0.0; 23],
            vec![true; 23],
        );
        panel.low[21] = 99.0;
        let scheduled = BTreeMap::from([(
            20,
            vec![order(
                "limit",
                TradeSide::Buy,
                OrderKind::Limit { limit_price: 100.0 },
            )],
        )]);
        let mut ctx = account_context(&panel);
        ctx.execution.impact = Some(qb_schema::ImpactModel::Sqrt { k: 0.5 });
        let out = run_from_weights_with_orders(
            &panel,
            &[0.0; 23],
            Some(&[false; 23]),
            &scheduled,
            IntrabarMode::WorstCase,
            &spec_top1("conditional-impact"),
            &ctx,
            &HashMap::new(),
            "conditional-impact",
        )
        .unwrap();
        let [trade] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(
            (trade.date.as_str(), trade.price, trade.quantity),
            (panel.bar_label(21).as_str(), 100.0, Some(1.0))
        );
        let sigma = (20.0_f64 * 0.225_f64.powi(2) / 19.0).sqrt();
        let expected = 0.5 * sigma * (100.0_f64 / 112_500_000.0).sqrt() * 100.0;
        let fee = 900.0 - out.equity_curve[21].cash.unwrap();
        assert!((fee - expected).abs() < 1e-9, "{fee} != {expected}");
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
    fn reduce_only_clipping_does_not_turn_a_partial_parent_into_a_reversal() {
        let panel = panel(&[QUIET]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let mut exit = order("exit", TradeSide::Sell, OrderKind::Market);
        exit.reduce_only = true;
        exit.quantity = 100.0;
        exit.on_full_close = Some(Box::new(order(
            "reverse",
            TradeSide::Sell,
            OrderKind::Market,
        )));
        book.submit(exit).unwrap();
        book.process_bar_with(&panel, 0, OPEN, |order, _| {
            assert_eq!(order.id, "exit");
            order.quantity = order.reducible_quantity(60.0).unwrap();
            Some(OrderSettlement {
                quantity: 60.0,
                remaining: 0.0,
                position_closed: true,
            })
        })
        .unwrap();
        assert!(book.pending().is_empty());
    }

    #[test]
    fn reduce_only_gtc_is_removed_after_full_liquidation() {
        let panel = panel(&[QUIET, BOTH_TOUCHED]);
        let mut book = OrderBook::new(IntrabarMode::WorstCase).unwrap();
        let mut exit = order("exit", TradeSide::Sell, LIMIT_SELL);
        exit.reduce_only = true;
        exit.tif = TimeInForce::Gtc;
        exit.quantity = 100.0;
        book.submit(exit).unwrap();
        let mut entry = order("entry", TradeSide::Buy, LIMIT_BUY);
        entry.tif = TimeInForce::Gtc;
        book.submit(entry).unwrap();

        book.clear_after_liquidation(|_| Some(60.0));
        assert_eq!(book.pending()[0].quantity, 100.0);
        assert!(book.process_bar(&panel, 0, OPEN).unwrap().is_empty());
        book.clear_after_liquidation(|_| Some(0.0));
        assert!(!book.has_pending(0, TradeSide::Sell));
        let fills = book.process_bar(&panel, 1, OPEN).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].id, "entry");
        assert!(book.pending().is_empty());
    }

    #[test]
    fn reduce_only_remainder_is_capped_again_after_another_order_fills() {
        let mut panel = panel(&[
            QUIET,
            QUIET,
            QUIET,
            [100.0, 103.0, 90.0, 100.0, 10.0],
            QUIET,
        ]);
        panel.extra.insert(
            "amount".into(),
            vec![20_000.0, 20_000.0, 8_000.0, 20_000.0, 20_000.0],
        );
        let mut ctx = account_context(&panel);
        ctx.execution.account.as_mut().unwrap().initial_capital = 20_000.0;
        ctx.execution.max_participation = Some(0.5);
        let entry = OrderSpec {
            quantity: 100.0,
            ..order("entry", TradeSide::Buy, OrderKind::Market)
        };
        let exit = OrderSpec {
            quantity: 120.0,
            reduce_only: true,
            tif: TimeInForce::Gtc,
            ..order(
                "exit",
                TradeSide::Sell,
                OrderKind::Limit { limit_price: 100.0 },
            )
        };
        let stop = OrderSpec {
            quantity: 30.0,
            tif: TimeInForce::Gtc,
            ..order(
                "stop",
                TradeSide::Sell,
                OrderKind::Stop { stop_price: 90.0 },
            )
        };
        let out = run_order_schedule(
            &panel,
            &ctx,
            BTreeMap::from([(0, vec![entry]), (1, vec![exit, stop])]),
        );
        let expected = [
            ("2024-01-02", "entry", Some(100.0)),
            ("2024-01-03", "exit", Some(-40.0)),
            ("2024-01-04", "stop", Some(-30.0)),
            ("2024-01-04", "exit", Some(-30.0)),
        ];
        let fills: Vec<_> = out
            .trades
            .iter()
            .map(|tr| (tr.date.as_str(), tr.reason.as_str(), tr.quantity))
            .collect();
        assert_eq!(fills, expected);
        assert_eq!(out.trades[1].partial, Some(true));
        assert_eq!(out.trades[3].partial, None);
        assert_eq!(out.trades[3].weight_after, 0.0);
    }

    #[test]
    fn reduce_only_gtc_cancels_on_opposite_position_and_leaves_normal_openings_alone() {
        let panel = panel(&[
            QUIET,
            QUIET,
            BOTH_TOUCHED,
            [100.0, 110.0, 99.0, 100.0, 10.0],
            QUIET,
            [100.0, 110.0, 99.0, 100.0, 10.0],
        ]);
        let mut ctx = account_context(&panel);
        ctx.execution.account.as_mut().unwrap().initial_capital = 20_000.0;
        let entry = OrderSpec {
            quantity: 100.0,
            ..order("entry", TradeSide::Buy, OrderKind::Market)
        };
        let exit = OrderSpec {
            quantity: 100.0,
            reduce_only: true,
            tif: TimeInForce::Gtc,
            ..order(
                "old exit",
                TradeSide::Sell,
                OrderKind::Limit { limit_price: 110.0 },
            )
        };
        let short = OrderSpec {
            quantity: 150.0,
            tif: TimeInForce::Gtc,
            ..order("ordinary stop", TradeSide::Sell, STOP_SELL)
        };
        let long = OrderSpec {
            quantity: 100.0,
            ..order("new long", TradeSide::Buy, OrderKind::Market)
        };
        let out = run_order_schedule(
            &panel,
            &ctx,
            BTreeMap::from([(0, vec![entry]), (1, vec![exit, short]), (3, vec![long])]),
        );
        let [entry, short, long] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(entry.quantity, Some(100.0));
        assert_eq!(
            (short.reason.as_str(), short.quantity),
            ("ordinary stop", Some(-150.0))
        );
        assert!(short.weight_after < 0.0);
        assert_eq!(
            (long.reason.as_str(), long.quantity),
            ("new long", Some(100.0))
        );
        assert!(out.realized_weights[5] > 0.0);
    }

    #[test]
    fn attached_stop_reduce_only_cancels_immediately_when_parent_just_covers_a_short() {
        let panel = panel(&[QUIET, QUIET, BOTH_TOUCHED, BOTH_TOUCHED, BOTH_TOUCHED]);
        let mut ctx = account_context(&panel);
        ctx.execution.account.as_mut().unwrap().initial_capital = 20_000.0;
        let short = OrderSpec {
            quantity: 100.0,
            ..order("short", TradeSide::Sell, OrderKind::Market)
        };
        let stop = OrderSpec {
            quantity: 100.0,
            tif: TimeInForce::Gtc,
            ..order("attached", TradeSide::Sell, STOP_SELL)
        };
        let cover = OrderSpec {
            quantity: 100.0,
            attached_stop: Some(Box::new(stop)),
            ..order("cover", TradeSide::Buy, OrderKind::Market)
        };
        let long = OrderSpec {
            quantity: 50.0,
            ..order("long", TradeSide::Buy, OrderKind::Market)
        };
        let out = run_order_schedule(
            &panel,
            &ctx,
            BTreeMap::from([(0, vec![short]), (1, vec![cover]), (2, vec![long])]),
        );
        let [short, cover, long] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(short.quantity, Some(-100.0));
        assert_eq!(cover.quantity, Some(100.0));
        assert_eq!(cover.weight_after, 0.0);
        assert_eq!(long.quantity, Some(50.0));
        assert!(out.realized_weights[4] > 0.0);
    }

    #[test]
    fn reduce_only_gtc_keeps_temporarily_blocked_quantity_after_clipping() {
        let mut panel = panel(&[QUIET, QUIET, BOTH_TOUCHED, QUIET, QUIET]);
        panel.extra.insert(
            "amount".into(),
            vec![20_000.0, 20_000.0, 7_600.0, 20_000.0, 20_000.0],
        );
        let mut ctx = account_context(&panel);
        ctx.execution.account.as_mut().unwrap().initial_capital = 20_000.0;
        ctx.execution.max_participation = Some(0.5);
        let entry = OrderSpec {
            quantity: 100.0,
            ..order("entry", TradeSide::Buy, OrderKind::Market)
        };
        let stop = OrderSpec {
            quantity: 40.0,
            ..order("stop", TradeSide::Sell, STOP_SELL)
        };
        let exit = OrderSpec {
            quantity: 100.0,
            reduce_only: true,
            tif: TimeInForce::Gtc,
            ..order(
                "exit",
                TradeSide::Sell,
                OrderKind::Limit { limit_price: 100.0 },
            )
        };
        let out = run_order_schedule(
            &panel,
            &ctx,
            BTreeMap::from([(0, vec![entry]), (1, vec![exit, stop])]),
        );
        let [_, stop, exit] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!((stop.quantity, stop.price), (Some(-40.0), 95.0));
        assert_eq!(
            (exit.reason.as_str(), exit.quantity, exit.date.as_str()),
            ("exit", Some(-60.0), "2024-01-04")
        );
        assert_eq!(exit.weight_after, 0.0);
    }

    #[test]
    fn attached_stop_reduce_only_follows_actual_position_after_margin_liquidation() {
        let panel = panel(&[
            QUIET,
            QUIET,
            [50.0, 50.0, 50.0, 50.0, 10.0],
            [50.0, 50.0, 50.0, 50.0, 10.0],
            [50.0, 50.0, 35.0, 40.0, 10.0],
            [40.0, 40.0, 40.0, 40.0, 10.0],
        ]);
        let mut entry = order("entry", TradeSide::Buy, OrderKind::Market);
        entry.quantity = 100.0;
        let mut stop = order(
            "attached",
            TradeSide::Sell,
            OrderKind::Stop { stop_price: 40.0 },
        );
        stop.quantity = 100.0;
        stop.tif = TimeInForce::Gtc;
        entry.attached_stop = Some(Box::new(stop));
        let mut ctx = account_context(&panel);
        let account = ctx.execution.account.as_mut().unwrap();
        account.initial_capital = 6500.0;
        account.initial_margin_rate = Some(0.5);
        account.maintenance_margin_rate = Some(0.4);
        let out = run_from_weights_with_orders(
            &panel,
            &[0.0; 6],
            Some(&[false; 6]),
            &BTreeMap::from([(0, vec![entry])]),
            IntrabarMode::WorstCase,
            &spec_top1("attached"),
            &ctx,
            &HashMap::new(),
            "attached",
        )
        .unwrap();
        let [entry, liquidation, stop] = out.trades.as_slice() else {
            panic!("{:?}", out.trades)
        };
        assert_eq!(
            (entry.reason.as_str(), entry.quantity),
            ("entry", Some(100.0))
        );
        assert_eq!(
            (
                liquidation.reason.as_str(),
                liquidation.quantity,
                liquidation.date.as_str()
            ),
            ("liquidation", Some(-40.0), "2024-01-04")
        );
        assert_eq!(
            (
                stop.reason.as_str(),
                stop.quantity,
                stop.date.as_str(),
                stop.price
            ),
            ("attached", Some(-60.0), "2024-01-05", 40.0)
        );
        assert_eq!(stop.weight_after, 0.0);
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
