//! Account fees and per-fill execution limits.

use qb_data::MarketPanel;
use qb_schema::TradeSide;

#[derive(Clone, Copy)]
pub(super) struct Costs {
    total_rate: f64,
    commission_rate: f64,
    slip_and_spread_rate: f64,
    min_commission: f64,
    sqrt_impact_k: Option<f64>,
}

impl Costs {
    pub(super) fn new(
        total_bps: f64,
        commission_bps: f64,
        slip_and_spread_bps: f64,
        min_commission: Option<f64>,
        sqrt_impact_k: Option<f64>,
    ) -> Self {
        Self {
            total_rate: total_bps / 10_000.0,
            commission_rate: commission_bps / 10_000.0,
            slip_and_spread_rate: slip_and_spread_bps / 10_000.0,
            min_commission: min_commission.unwrap_or(0.0),
            sqrt_impact_k,
        }
    }

    pub(super) fn linear_rate(self) -> Option<f64> {
        (self.min_commission == 0.0 && self.sqrt_impact_k.is_none()).then_some(self.total_rate)
    }

    pub(super) fn quote(
        self,
        panel: &MarketPanel,
        decision_t: Option<usize>,
        s: usize,
    ) -> FeeQuote {
        let impact = self.sqrt_impact_k.and_then(|k| {
            let t = decision_t?;
            let adv = panel.adv20[panel.idx(t, s)];
            if !adv.is_finite() || adv <= 0.0 {
                return None;
            }
            Some((k * volatility(panel, t, s)?, adv))
        });
        FeeQuote {
            costs: self,
            impact,
            missing_impact_inputs: self.sqrt_impact_k.is_some() && impact.is_none(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FeeQuote {
    costs: Costs,
    impact: Option<(f64, f64)>,
    pub(super) missing_impact_inputs: bool,
}

impl FeeQuote {
    pub(super) fn charge(self, notional: f64) -> f64 {
        if notional == 0.0 {
            return 0.0;
        }
        let costs = self.costs;
        if let Some(rate) = costs.linear_rate() {
            return notional * rate;
        }
        let base = if costs.min_commission == 0.0 {
            notional * costs.total_rate
        } else {
            (notional * costs.commission_rate).max(costs.min_commission)
                + notional * costs.slip_and_spread_rate
        };
        base + self.impact.map_or(0.0, |(k_sigma, adv)| {
            if k_sigma == 0.0 {
                0.0
            } else {
                k_sigma * (notional / adv).sqrt() * notional
            }
        })
    }
}

fn volatility(panel: &MarketPanel, t: usize, s: usize) -> Option<f64> {
    let (mut count, mut mean, mut m2) = (0, 0.0, 0.0);
    for bar in t.saturating_sub(19)..=t {
        let ret = panel.ret[panel.idx(bar, s)];
        if ret.is_finite() {
            count += 1;
            let delta = ret - mean;
            mean += delta / count as f64;
            m2 += delta * (ret - mean);
        }
    }
    if count < 10 {
        return None;
    }
    let sigma = (m2 / (count - 1) as f64).sqrt();
    sigma.is_finite().then_some(sigma)
}

// Position and order flags are available to market rules added to the chain.
#[allow(dead_code)]
pub(super) struct FillCapContext<'a> {
    pub panel: &'a MarketPanel,
    pub t: usize,
    pub symbol_idx: usize,
    pub side: TradeSide,
    pub requested_qty: f64,
    pub fill_price: f64,
    pub multiplier: f64,
    pub current_qty: f64,
    pub is_close_all: bool,
    pub is_liquidation: bool,
    pub used_notional_on_symbol: f64,
}

pub(super) trait FillCap {
    fn allowed_qty(&self, context: &FillCapContext<'_>) -> f64;
}

pub(super) struct ExecutionCap<'a>(pub &'a [&'a dyn FillCap]);

impl ExecutionCap<'_> {
    pub(super) fn allowed_qty(&self, mut context: FillCapContext<'_>) -> f64 {
        for cap in self.0 {
            let allowed = cap.allowed_qty(&context);
            context.requested_qty = context.requested_qty.min(allowed.max(0.0));
        }
        context.requested_qty
    }
}

pub(super) struct ParticipationCap(pub f64);

impl FillCap for ParticipationCap {
    fn allowed_qty(&self, context: &FillCapContext<'_>) -> f64 {
        let i = context.panel.idx(context.t, context.symbol_idx);
        let positive = |v: &f64| v.is_finite() && *v > 0.0;
        let volume = context.panel.volume[i];
        if !positive(&volume) {
            return 0.0;
        }
        let unit_notional = context.fill_price * context.multiplier;
        let amount = context
            .panel
            .extra
            .get("amount")
            .and_then(|values| values.get(i).copied().filter(positive))
            .unwrap_or_else(|| volume * unit_notional);
        if !positive(&amount) {
            return 0.0;
        }
        let available = (self.0 * amount - context.used_notional_on_symbol).max(0.0);
        available / unit_notional
    }
}

pub(super) fn unfilled_qty(requested: f64, filled: f64) -> f64 {
    let remaining = requested - filled;
    if remaining > 1e-12 * requested {
        remaining
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> MarketPanel {
        MarketPanel::from_prices(
            vec!["2024-01-01".into()],
            vec!["US:A".into()],
            vec![100.0],
            vec![100.0],
            vec![0.0],
            vec![true],
        )
    }

    #[test]
    fn commission_floor_replaces_only_commission() {
        let panel = panel();
        let quote = Costs::new(60.0, 20.0, 40.0, Some(2.0), None).quote(&panel, None, 0);
        assert_eq!(quote.charge(100.0), 2.40);
        assert_eq!(quote.charge(2000.0), 12.0);
        assert_eq!(quote.charge(0.0), 0.0);
        for floor in [None, Some(0.0)] {
            let notional = 13.75;
            let quote = Costs::new(8.3, 2.1, 6.2, floor, None).quote(&panel, None, 0);
            assert_eq!(
                quote.charge(notional).to_bits(),
                (notional * (8.3 / 10_000.0)).to_bits()
            );
        }
    }

    fn context(panel: &MarketPanel) -> FillCapContext<'_> {
        FillCapContext {
            panel,
            t: 0,
            symbol_idx: 0,
            side: TradeSide::Sell,
            requested_qty: 20.0,
            fill_price: 100.0,
            multiplier: 2.0,
            current_qty: 20.0,
            is_close_all: true,
            is_liquidation: true,
            used_notional_on_symbol: 100.0,
        }
    }

    #[test]
    fn participation_prefers_amount_then_falls_back_to_volume() {
        let mut panel = panel();
        let participation = ParticipationCap(0.5);
        let cap = ExecutionCap(&[&participation]);
        panel.volume[0] = 10.0;
        assert_eq!(cap.allowed_qty(context(&panel)), 4.5);
        assert_eq!(
            cap.allowed_qty(FillCapContext {
                multiplier: 1.0,
                ..context(&panel)
            }),
            4.0,
        );
        panel.extra.insert("amount".into(), vec![2000.0]);
        assert_eq!(cap.allowed_qty(context(&panel)), 4.5);
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            panel.volume[0] = invalid;
            assert_eq!(cap.allowed_qty(context(&panel)), 0.0, "volume {invalid}");
        }
        panel.volume[0] = 10.0;
        *panel.extra.get_mut("amount").unwrap().first_mut().unwrap() = f64::NAN;
        assert_eq!(cap.allowed_qty(context(&panel)), 4.5);
        panel.extra.clear();
        panel.volume[0] = f64::NAN;
        assert_eq!(cap.allowed_qty(context(&panel)), 0.0);
    }

    #[test]
    fn participation_prefers_reported_amount_when_it_differs_from_contract_volume() {
        let mut panel = panel();
        panel.volume[0] = 10.0;
        panel.extra.insert("amount".into(), vec![2400.0]);
        // Reported amount is 2,400 and the volume fallback is 10 * 100 * 2 = 2,000.
        let cap = ExecutionCap(&[&ParticipationCap(0.5)]);
        assert_eq!(cap.allowed_qty(context(&panel)), 5.5);
        panel.extra.clear();
        assert_eq!(cap.allowed_qty(context(&panel)), 4.5);
    }

    #[test]
    fn execution_cap_chains_rules_on_the_remaining_request() {
        struct Limit(f64);
        impl FillCap for Limit {
            fn allowed_qty(&self, context: &FillCapContext<'_>) -> f64 {
                assert_eq!(context.side, TradeSide::Sell);
                assert_eq!(context.current_qty, 20.0);
                assert!(context.is_close_all && context.is_liquidation);
                self.0
            }
        }

        let mut panel = panel();
        panel.volume[0] = 10.0;
        let participation = ParticipationCap(0.5);
        let custom = Limit(1.0);
        let larger = Limit(7.0);
        let chain = ExecutionCap(&[&participation, &custom, &larger]);
        assert_eq!(chain.allowed_qty(context(&panel)), 1.0);
        let reversed = ExecutionCap(&[&larger, &custom, &participation]);
        assert_eq!(reversed.allowed_qty(context(&panel)), 1.0);
    }
}
