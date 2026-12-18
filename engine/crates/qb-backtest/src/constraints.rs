//! Market rules for share-based fills.

use super::costs::{FillCap, FillCapContext};
use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{MarketConstraints, TradeSide};

/// Resolve market defaults and validate the rules before loading factor data.
pub fn resolve(
    constraints: Option<&MarketConstraints>,
    market: &str,
    has_account: bool,
) -> Result<Option<MarketConstraints>> {
    let Some(mut rules) = constraints.cloned() else {
        return Ok(None);
    };
    ensure!(has_account, "constraints 须启用 execution.account");
    if rules.preset {
        if market == "CN" {
            rules.limit_pct.get_or_insert(0.10);
        }
        rules.t_plus_one.get_or_insert(market == "CN");
        rules.lot_size.get_or_insert(matches!(market, "CN" | "HK"));
    }
    if let Some(v) = rules.limit_pct {
        ensure!(
            v.is_finite() && v > 0.0 && v < 1.0,
            "constraints.limit_pct must be finite and within (0, 1)"
        );
    }
    if let Some(v) = rules.min_notional {
        ensure!(
            v.is_finite() && v >= 0.0,
            "constraints.min_notional must be finite and nonnegative"
        );
    }
    Ok(Some(rules))
}

pub fn validate_lot_size(symbol: &str, lot: Option<f64>) -> Result<()> {
    ensure!(
        lot.is_none_or(positive),
        "{symbol} lot_size must be finite and greater than 0"
    );
    Ok(())
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

pub(super) struct PriceLimits {
    pct: Option<f64>,
    previous_close: Vec<f64>,
}

impl PriceLimits {
    pub(super) fn new(panel: &MarketPanel, pct: Option<f64>) -> Self {
        let mut previous_close = Vec::new();
        if pct.is_some() {
            let n = panel.n_symbols();
            let mut last_close = vec![f64::NAN; n];
            let mut previous_day = last_close.clone();
            previous_close.reserve(panel.close.len());
            for t in 0..panel.n_dates() {
                if t > 0 && panel.bar_date(t) != panel.bar_date(t - 1) {
                    std::mem::swap(&mut previous_day, &mut last_close);
                    last_close.fill(f64::NAN);
                }
                previous_close.extend_from_slice(&previous_day);
                for (s, close) in last_close.iter_mut().enumerate() {
                    let price = panel.close[panel.idx(t, s)];
                    if positive(price) {
                        *close = price;
                    }
                }
            }
        }
        Self {
            pct,
            previous_close,
        }
    }
}

impl FillCap for PriceLimits {
    fn allowed_qty(&self, order: &FillCapContext<'_>) -> f64 {
        const TOLERANCE: f64 = 1e-9;
        let panel = order.panel;
        let i = panel.idx(order.t, order.symbol_idx);
        let (open, high, low) = (panel.open[i], panel.high[i], panel.low[i]);
        if ![open, high, low].into_iter().all(positive)
            || (high - low).abs() > TOLERANCE * open.max(1.0)
        {
            return order.requested_qty;
        }
        let (field, direction) = match order.side {
            TradeSide::Buy => ("limit_up", 1.0),
            TradeSide::Sell => ("limit_down", -1.0),
        };
        let limit = panel
            .extra
            .get(field)
            .and_then(|values| values.get(i).copied().filter(|&v| positive(v)))
            .or_else(|| {
                let close = *self.previous_close.get(i)?;
                let limit = close * (1.0 + direction * self.pct?);
                positive(limit).then_some(limit)
            });
        if limit.is_some_and(|limit| {
            direction * open >= direction * limit * (1.0 - direction * TOLERANCE)
        }) {
            0.0
        } else {
            order.requested_qty
        }
    }
}

pub(super) struct TPlusOne(pub Vec<f64>);

impl TPlusOne {
    pub(super) fn record_buy(&mut self, symbol: usize, held: f64, target: f64) {
        self.0[symbol] += (target.max(0.0) - held.max(0.0)).max(0.0);
    }
}

impl FillCap for TPlusOne {
    fn allowed_qty(&self, order: &FillCapContext<'_>) -> f64 {
        let locked = self.0[order.symbol_idx];
        if order.side == TradeSide::Sell && order.current_qty > 0.0 && locked > 0.0 {
            (order.current_qty - locked).max(0.0)
        } else {
            order.requested_qty
        }
    }
}

pub(super) struct LotSize {
    pub lot: Option<f64>,
    pub tolerance: f64,
}

impl FillCap for LotSize {
    fn allowed_qty(&self, order: &FillCapContext<'_>) -> f64 {
        let Some(lot) = self.lot else {
            return order.requested_qty;
        };
        let abs_pos = order.current_qty.abs();
        let closing_side = (order.current_qty > 0.0 && order.side == TradeSide::Sell)
            || (order.current_qty < 0.0 && order.side == TradeSide::Buy);
        if closing_side && order.is_close_all && abs_pos > 0.0 && order.requested_qty >= abs_pos {
            return abs_pos;
        }
        // Normalize the lot count within floating point tolerance at a whole lot.
        let lots = order.requested_qty / lot;
        if lots.is_finite() {
            (lots + self.tolerance).floor() * lot
        } else {
            order.requested_qty
        }
    }
}

pub(super) struct MinNotional(pub Option<f64>);

impl FillCap for MinNotional {
    fn allowed_qty(&self, order: &FillCapContext<'_>) -> f64 {
        if !order.is_close_all
            && self
                .0
                .is_some_and(|min| order.requested_qty * order.fill_price * order.multiplier < min)
        {
            0.0
        } else {
            order.requested_qty
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lot_size_allows_odd_lot_only_when_closing_the_position() {
        let panel = MarketPanel::from_prices(
            vec!["2024-01-15".into()],
            vec!["HK:TEST".into()],
            vec![100.0],
            vec![100.0],
            vec![1_000.0],
            vec![true],
        );
        let lot = LotSize {
            lot: Some(100.0),
            tolerance: 1e-9,
        };
        let mut order = FillCapContext {
            panel: &panel,
            t: 0,
            symbol_idx: 0,
            side: TradeSide::Buy,
            requested_qty: 35.0,
            fill_price: 100.0,
            multiplier: 1.0,
            current_qty: -35.0,
            is_close_all: true,
            is_liquidation: false,
            used_notional_on_symbol: 0.0,
        };
        assert_eq!(lot.allowed_qty(&order), 35.0);
        order.requested_qty = 30.0;
        assert_eq!(lot.allowed_qty(&order), 0.0);
        order.is_close_all = false;
        order.requested_qty = 35.0;
        assert_eq!(lot.allowed_qty(&order), 0.0);
        order.side = TradeSide::Sell;
        order.requested_qty = 135.0;
        assert_eq!(lot.allowed_qty(&order), 100.0);
        order.current_qty = 35.0;
        order.is_close_all = true;
        order.requested_qty = 35.0;
        assert_eq!(lot.allowed_qty(&order), 35.0);
    }

    #[test]
    fn preset_uses_explicit_values_and_leaves_other_markets_unrestricted() {
        let input = MarketConstraints {
            preset: true,
            limit_pct: None,
            t_plus_one: Some(false),
            lot_size: None,
            min_notional: None,
        };
        let invalid = MarketConstraints {
            limit_pct: Some(f64::NAN),
            ..input.clone()
        };
        assert!(resolve(Some(&invalid), "CN", true).is_err());
        for (market, limit, lot) in [
            ("CN", Some(0.1), true),
            ("HK", None, true),
            ("US", None, false),
            ("CRYPTO", None, false),
            ("OTHER", None, false),
        ] {
            let rules = resolve(Some(&input), market, true).unwrap().unwrap();
            assert_eq!(rules.limit_pct, limit);
            assert_eq!(rules.lot_size, Some(lot));
            assert_eq!(rules.t_plus_one, Some(false));
            assert_eq!(rules.min_notional, None);
        }
        let disabled = MarketConstraints {
            preset: false,
            ..input
        };
        assert_eq!(
            resolve(Some(&disabled), "CN", true).unwrap(),
            Some(disabled)
        );
    }

    #[test]
    fn t_plus_one_tracks_only_long_shares_acquired_when_reversing_a_short() {
        let mut t_plus_one = TPlusOne(vec![0.0, 0.0]);
        t_plus_one.record_buy(0, -5.0, -1.0);
        t_plus_one.record_buy(0, -1.0, 3.0);
        t_plus_one.record_buy(1, 4.0, 5.0);
        assert_eq!(t_plus_one.0, [3.0, 1.0]);
    }
}
