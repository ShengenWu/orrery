use anyhow::{Result, anyhow, ensure};
use qb_data::MarketPanel;
use qb_dsl::{StateVars, StatefulExpr};
use qb_schema::{CooldownSpec, OverlayRule};
use std::collections::HashMap;

use crate::orders::POSITION_TOLERANCE;

/// A compiled scalar expression and its server-computed panel inputs.
pub struct StateExpression<'a> {
    pub expression: &'a StatefulExpr,
    pub slots: Vec<&'a [f64]>,
}

pub type StateExpressions<'a> = HashMap<String, StateExpression<'a>>;

impl StateExpression<'_> {
    pub(super) fn validate(&self, panel: &MarketPanel) -> Result<()> {
        self.expression.validate_main_bindings(panel)?;
        ensure!(
            self.slots.len() == self.expression.slots.len()
                && self
                    .slots
                    .iter()
                    .all(|slot| slot.len() == panel.n_dates() * panel.n_symbols()),
            "state expression slots must match the compiled expression and the market panel"
        );
        Ok(())
    }

    pub(super) fn eval(&self, t: usize, s: Option<usize>, n: usize, state: &dyn StateVars) -> f64 {
        self.expression.eval_scalar(t, s, &self.slots, n, state)
    }
}

#[derive(Clone, Default)]
pub(super) struct PositionTracker {
    quantity: f64,
    unit_qty: f64,
    entry_price: f64,
    last_entry_price: f64,
    avg_price: f64,
    entry_atr: f64,
    peak_price: f64,
    trough_price: f64,
    close: f64,
    bars_held: usize,
    generation: usize,
}

impl PositionTracker {
    pub(super) fn adjust_split(&mut self, ratio: f64) {
        self.quantity *= ratio;
        self.unit_qty *= ratio;
        self.entry_price /= ratio;
        self.last_entry_price /= ratio;
        self.avg_price /= ratio;
        self.entry_atr /= ratio;
        self.peak_price /= ratio;
        self.trough_price /= ratio;
        self.close /= ratio;
    }

    pub fn fill(&mut self, quantity: f64, price: f64, average: f64, atr: f64) {
        if quantity.abs() <= POSITION_TOLERANCE {
            if self.quantity != 0.0 {
                *self = Self { generation: self.generation + 1, ..Self::default() };
            }
            return;
        }
        if self.quantity.abs() <= POSITION_TOLERANCE || self.quantity.signum() != quantity.signum()
        {
            *self = Self {
                quantity,
                unit_qty: quantity.abs(),
                entry_price: price,
                last_entry_price: price,
                avg_price: average,
                entry_atr: atr,
                peak_price: price,
                trough_price: price,
                close: price,
                bars_held: 0,
                generation: self.generation + 1,
            };
        } else {
            if quantity.abs() > self.quantity.abs() {
                self.last_entry_price = price;
            }
            self.quantity = quantity;
            self.avg_price = average;
        }
    }

    pub fn generation(&self) -> usize {
        self.generation
    }

    pub fn unit_qty(&self) -> f64 {
        self.unit_qty
    }

    pub fn mark(&mut self, high: f64, low: f64, close: f64) {
        if self.quantity.abs() <= POSITION_TOLERANCE {
            return;
        }
        self.close = close;
        if self.bars_held != 0 {
            if high.is_finite() {
                self.peak_price = self.peak_price.max(high);
            }
            if low.is_finite() {
                self.trough_price = self.trough_price.min(low);
            }
        }
        if close.is_finite() {
            self.peak_price = self.peak_price.max(close);
            self.trough_price = self.trough_price.min(close);
        }
        self.bars_held += 1;
    }

    fn get(&self, name: &str) -> f64 {
        if self.quantity.abs() <= POSITION_TOLERANCE {
            return match name {
                "side" | "units" | "bars_held" => 0.0,
                _ => f64::NAN,
            };
        }
        let avg = self.avg_price;
        let (favorable, adverse) = if self.quantity > 0.0 {
            (self.peak_price - avg, avg - self.trough_price)
        } else {
            (avg - self.trough_price, self.peak_price - avg)
        };
        let atr = if self.entry_atr.is_finite() && self.entry_atr > 0.0 {
            self.entry_atr
        } else {
            f64::NAN
        };
        match name {
            "side" => self.quantity.signum(),
            "units" => self.quantity.abs() / self.unit_qty,
            "entry_price" => self.entry_price,
            "last_entry_price" => self.last_entry_price,
            "avg_price" => avg,
            "peak_price" => self.peak_price,
            "trough_price" => self.trough_price,
            "return" => self.quantity.signum() * (self.close - avg) / avg,
            "bars_held" => self.bars_held as f64,
            "mfe" => favorable / avg,
            "mae" => adverse.max(0.0) / avg,
            "mfe_atr" => favorable / atr,
            "mae_atr" => adverse.max(0.0) / atr,
            _ => f64::NAN,
        }
    }
}

#[derive(Default)]
pub(super) struct CooldownTracker {
    through_bar: Option<usize>,
    until_rebalance: Option<usize>,
}

impl CooldownTracker {
    pub fn record_exit(&mut self, cooldown: &CooldownSpec, fill_bar: usize) {
        match cooldown {
            CooldownSpec::Bars { n } => {
                let end = fill_bar.saturating_add(*n as usize);
                self.through_bar = Some(self.through_bar.map_or(end, |prior| prior.max(end)));
            }
            CooldownSpec::NextRebalance => self.until_rebalance = Some(fill_bar),
        }
    }

    pub fn advance(&mut self, t: usize, rebalances: bool) {
        if self.through_bar.is_some_and(|end| t > end) {
            self.through_bar = None;
        }
        if rebalances && self.until_rebalance.is_some_and(|fill| t > fill) {
            self.until_rebalance = None;
        }
    }

    pub fn blocks_entry(&self) -> bool {
        self.through_bar.is_some() || self.until_rebalance.is_some()
    }
}

pub(super) struct PortfolioTracker {
    nav: f64,
    peak: f64,
    gross: f64,
    net: f64,
    nav_history: Vec<f64>,
    ret_history: Vec<f64>,
}

impl PortfolioTracker {
    pub fn new(bars: usize) -> Self {
        Self {
            nav: 1.0,
            peak: 1.0,
            gross: 0.0,
            net: 0.0,
            nav_history: Vec::with_capacity(bars),
            ret_history: Vec::with_capacity(bars.saturating_sub(1)),
        }
    }

    pub fn mark(&mut self, nav: f64, weights: &[f64]) {
        if let Some(&previous) = self.nav_history.last() {
            self.ret_history.push(if previous > 0.0 {
                nav / previous - 1.0
            } else {
                f64::NAN
            });
        }
        self.nav_history.push(nav);
        self.nav = nav;
        self.peak = self.peak.max(nav);
        self.gross = weights.iter().map(|weight| weight.abs()).sum();
        self.net = weights.iter().sum();
    }

    fn get(&self, name: &str) -> f64 {
        match name {
            "nav" => self.nav,
            "drawdown" => (self.peak - self.nav) / self.peak,
            "gross" => self.gross,
            "net" => self.net,
            _ => f64::NAN,
        }
    }

    fn window(&self, name: &str, n: usize) -> f64 {
        match name {
            "ret" => {
                let previous = n
                    .checked_add(1)
                    .and_then(|lag| self.nav_history.len().checked_sub(lag))
                    .map(|index| self.nav_history[index]);
                match previous {
                    Some(nav) if nav > 0.0 => self.nav / nav - 1.0,
                    _ => f64::NAN,
                }
            }
            "vol" => {
                let start = self.ret_history.len().saturating_sub(n);
                let (mut count, mut mean, mut m2) = (0, 0.0, 0.0);
                for &value in self.ret_history[start..].iter().filter(|v| v.is_finite()) {
                    count += 1;
                    let delta = value - mean;
                    mean += delta / count as f64;
                    m2 += delta * (value - mean);
                }
                if count < n.div_ceil(2).max(2) {
                    return f64::NAN;
                }
                let vol = (m2 / (count - 1) as f64).sqrt();
                if vol > 0.0 { vol } else { f64::NAN }
            }
            _ => f64::NAN,
        }
    }
}

pub(super) struct SettledState<'a> {
    pub positions: &'a [PositionTracker],
    pub portfolio: Option<&'a PortfolioTracker>,
}

impl StateVars for SettledState<'_> {
    fn pos(&self, symbol: usize, name: &str) -> f64 {
        self.positions
            .get(symbol)
            .map_or(f64::NAN, |position| position.get(name))
    }

    fn portfolio(&self, name: &str) -> f64 {
        self.portfolio
            .map_or(f64::NAN, |portfolio| portfolio.get(name))
    }

    fn portfolio_window(&self, name: &str, n: usize) -> f64 {
        self.portfolio
            .map_or(f64::NAN, |portfolio| portfolio.window(name, n))
    }
}

pub(super) struct Overlay<'a> {
    rules: Vec<(&'a StateExpression<'a>, Option<usize>, f64)>,
}

pub(super) struct OverlayExposure {
    pub value: f64,
    pub rule: Option<usize>,
}

impl<'a> Overlay<'a> {
    pub fn new(
        rules: &[OverlayRule],
        expressions: &'a StateExpressions<'a>,
        panel: &MarketPanel,
    ) -> Result<Option<Self>> {
        if rules.is_empty() {
            return Ok(None);
        }
        let rules = rules
            .iter()
            .map(|rule| {
                let expr = expressions
                    .get(&rule.when)
                    .ok_or_else(|| anyhow!("missing overlay expression '{}'", rule.when))?;
                ensure!(
                    !expr.expression.uses_pos,
                    "portfolio.overlay 不能使用 pos.* 状态变量"
                );
                ensure!(
                    rule.symbol.is_some() || expr.slots.is_empty(),
                    "未指定 symbol 的 overlay 只能使用 portfolio.*"
                );
                let symbol = rule
                    .symbol
                    .as_deref()
                    .map(|symbol| {
                        panel.resolve_symbol(symbol).ok_or_else(|| {
                            anyhow!("overlay symbol '{symbol}' is missing from the panel")
                        })
                    })
                    .transpose()?;
                Ok((expr, symbol, rule.exposure))
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self { rules }))
    }

    pub fn exposure(&self, t: usize, n: usize, state: &dyn StateVars, current: f64) -> OverlayExposure {
        let mut exposure = 1.0_f64;
        let mut rule = None;
        for (index, &(expr, s, target)) in self.rules.iter().enumerate() {
            let value = expr.eval(t, s, n, state);
            if value.is_finite() && value > 0.0 {
                if target < exposure || (rule.is_none() && target == exposure) {
                    rule = Some(index);
                }
                exposure = exposure.min(target);
            }
        }
        let value = if (exposure - current).abs() <= 1e-12 { current } else { exposure };
        OverlayExposure { value, rule }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_split_keeps_fractional_units_and_trailing_returns() {
        let mut p = PositionTracker::default();
        p.fill(-3.0, 100.0, 100.0, 2.0);
        p.mark(100.0, 100.0, 100.0);
        p.mark(110.0, 90.0, 95.0);
        p.adjust_split(0.5);
        assert_eq!((p.quantity, p.unit_qty), (-1.5, 1.5));
        assert_eq!((p.peak_price, p.trough_price, p.avg_price), (220.0, 180.0, 200.0));
        assert_eq!((p.get("return"), p.get("mfe_atr")), (0.05, 5.0));
    }

    #[test]
    fn position_uses_only_fill_and_close_on_entry_even_after_same_bar_reversal() {
        for sign in [1.0, -1.0] {
            let mut p = PositionTracker::default();
            p.fill(sign * 40.0, 100.0, 100.0, 2.0);
            p.mark(120.0, 80.0, 105.0);
            assert_eq!(p.get("bars_held"), 1.0);
            assert_eq!(p.get("peak_price"), 105.0);
            assert_eq!(p.get("trough_price"), 100.0);
            assert_eq!(p.get("return"), sign * 0.05);
            p.mark(115.0, 95.0, 110.0);
            assert_eq!(p.get("bars_held"), 2.0);
            assert_eq!(p.get("peak_price"), 115.0);
            assert_eq!(p.get("trough_price"), 95.0);
            let (mfe, mae) = if sign > 0.0 { (15.0, 5.0) } else { (5.0, 15.0) };
            assert_eq!(p.get("mfe"), mfe / 100.0);
            assert_eq!(p.get("mae"), mae / 100.0);
            assert_eq!(p.get("mfe_atr"), mfe / 2.0);
            assert_eq!(p.get("mae_atr"), mae / 2.0);

            p.fill(sign * 60.0, 106.0, 102.0, 100.0);
            assert_eq!(p.get("entry_price"), 100.0);
            assert_eq!(p.get("last_entry_price"), 106.0);
            assert_eq!(p.get("avg_price"), 102.0);
            assert_eq!(p.get("units"), 1.5);
            assert_eq!(p.entry_atr, 2.0);
            p.fill(sign * 20.0, 107.0, 102.0, 100.0);
            assert_eq!(p.get("units"), 0.5);
            assert_eq!(p.get("last_entry_price"), 106.0);

            p.fill(0.0, 104.0, f64::NAN, 100.0);
            assert_eq!(p.get("side"), 0.0);
            assert!(p.get("entry_price").is_nan());
            p.fill(-sign * 10.0, 104.0, 104.0, f64::NAN);
            p.mark(150.0, 50.0, 103.0);
            assert_eq!(p.get("bars_held"), 1.0);
            assert_eq!(p.get("peak_price"), 104.0);
            assert_eq!(p.get("trough_price"), 103.0);
            assert_eq!(p.get("units"), 1.0);
            assert!(p.get("mae_atr").is_nan());
        }
    }

    #[test]
    fn cooldown_counts_from_fills_and_releases_at_the_next_decision() {
        let mut cooldown = CooldownTracker::default();
        cooldown.record_exit(&CooldownSpec::Bars { n: 2 }, 10);
        for t in 10..=12 {
            cooldown.advance(t, true);
            assert!(cooldown.blocks_entry());
        }
        cooldown.advance(13, false);
        assert!(!cooldown.blocks_entry());

        cooldown.record_exit(&CooldownSpec::NextRebalance, 15);
        for (t, rebalance) in [(15, true), (16, false)] {
            cooldown.advance(t, rebalance);
            assert!(cooldown.blocks_entry());
        }
        cooldown.advance(17, true);
        assert!(!cooldown.blocks_entry());
    }

    #[test]
    fn portfolio_state_uses_close_history_and_sample_volatility() {
        let mut portfolio = PortfolioTracker::new(3);
        portfolio.mark(1.0, &[0.6, -0.2]);
        portfolio.mark(1.1, &[0.6, -0.2]);
        assert!(portfolio.window("vol", 2).is_nan());
        portfolio.mark(0.99, &[0.7, -0.3]);
        assert_eq!(portfolio.get("nav"), 0.99);
        assert!((portfolio.get("drawdown") - 0.1).abs() < 1e-12);
        assert_eq!(portfolio.get("gross"), 1.0);
        assert!((portfolio.get("net") - 0.4).abs() < 1e-12);
        assert!((portfolio.window("ret", 2) + 0.01).abs() < 1e-12);
        assert!(portfolio.window("ret", 3).is_nan());
        assert!((portfolio.window("vol", 4) - 0.02_f64.sqrt()).abs() < 1e-12);
        assert!(portfolio.window("vol", 5).is_nan());
    }
}
