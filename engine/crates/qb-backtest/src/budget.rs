use std::collections::BTreeMap;

use qb_data::{MISSING_CATEGORY, MarketPanel};

use crate::resolve::{ResolvedBudget, ResolvedTargetVol};
use crate::sizing::relative_weights;

const TOLERANCE: f64 = 1e-12;

#[derive(Clone, Copy, Default)]
pub(super) struct BudgetWarnings {
    pub target_vol_skipped: bool,
    pub net_unreachable: bool,
}

impl ResolvedBudget {
    pub(super) fn has_additional_limits(&self) -> bool {
        self.can_warn() || self.max_group_weight.is_some() || self.max_turnover.is_some()
    }

    pub(super) fn can_warn(&self) -> bool {
        self.target_vol.is_some() || self.net_min.is_some() || self.net_max.is_some()
    }
}

pub(super) fn weight_budget(
    budget: &ResolvedBudget,
    has_both_sides: bool,
    is_from_v1: bool,
) -> (f64, f64) {
    let gross = budget.gross_max;
    let leg_budget = if has_both_sides {
        gross / 2.0
    } else {
        gross.min(1.0)
    };
    let cap = budget.max_position_weight.unwrap_or(leg_budget);
    let cap = if is_from_v1 {
        cap.clamp(1e-4, 1.0)
    } else {
        cap
    };
    (leg_budget, cap.min(leg_budget))
}

/// Steps (b) through (d) operate on the sized target once, in order.
pub(super) fn apply_limits(
    panel: &MarketPanel,
    t: usize,
    budget: &ResolvedBudget,
    target: &mut [f64],
    overflow_log_gross: Option<f64>,
) -> BudgetWarnings {
    let target_vol_skipped = budget.target_vol.as_ref().is_some_and(|config| {
        // For a unit-gross representation, convert the leverage ceiling into those units.
        // The gross cap can bound this multiplier before it becomes unrepresentable.
        let relative_config = overflow_log_gross.map(|log_gross| ResolvedTargetVol {
            max_leverage: (log_gross + config.max_leverage.ln()).exp().min(budget.gross_max),
            ..*config
        });
        scale_to_target_vol(panel, t, relative_config.as_ref().unwrap_or(config), target)
    });
    if overflow_log_gross.is_some() && (budget.target_vol.is_none() || target_vol_skipped) {
        // The raw gross exceeded f64::MAX, so step (c) must scale it to gross_max.
        target.iter_mut().for_each(|w| *w *= budget.gross_max);
    }
    let net_unreachable = cap_exposure(budget, target);
    if let Some(cap) = budget.max_position_weight {
        for weight in target.iter_mut() {
            *weight = weight.clamp(-cap, cap);
        }
    }
    for (field, &cap) in budget.max_group_weight.iter().flatten() {
        let column = panel
            .categorical_field(field)
            .expect("validated budget category");
        let start = t * panel.n_symbols();
        cap_groups(&column.codes[start..start + target.len()], cap, target);
    }
    BudgetWarnings {
        target_vol_skipped,
        net_unreachable,
    }
}

/// Apply the rule budget to fresh entries with held exposure already committed.
pub(super) fn apply_new_entry_limits(
    panel: &MarketPanel,
    t: usize,
    budget: &ResolvedBudget,
    existing: &[f64],
    entries: &mut [f64],
    overflow: &BTreeMap<usize, f64>,
) -> bool {
    let (existing_long, existing_short) = exposures(existing);
    let room = (budget.gross_max - (existing_long + existing_short)).max(0.0);
    if relative_weights(entries, overflow).is_some() {
        entries.iter_mut().for_each(|w| *w *= room);
    } else {
        let (long, short) = exposures(entries);
        let gross = long + short;
        if gross > room + TOLERANCE {
            entries.iter_mut().for_each(|w| *w *= room / gross);
        }
    }

    let (mut long, short) = exposures(entries);
    let existing_net = existing_long - existing_short;
    let mut unreachable = false;
    if let Some(max) = budget.net_max
        && existing_net + (long - short) > max + TOLERANCE
    {
        let room = max - existing_net + short;
        unreachable = room < -TOLERANCE;
        if long > 0.0 {
            let scale = (room / long).clamp(0.0, 1.0);
            entries.iter_mut().filter(|w| **w > 0.0).for_each(|w| *w *= scale);
            long *= scale;
        }
    }
    if let Some(min) = budget.net_min
        && existing_net + (long - short) < min - TOLERANCE
    {
        let room = existing_net + long - min;
        unreachable |= room < -TOLERANCE;
        if short > 0.0 {
            let scale = (room / short).clamp(0.0, 1.0);
            entries.iter_mut().filter(|w| **w < 0.0).for_each(|w| *w *= scale);
        }
    }
    if let Some(cap) = budget.max_position_weight {
        entries.iter_mut().for_each(|w| *w = w.clamp(-cap, cap));
    }
    for (field, &cap) in budget.max_group_weight.iter().flatten() {
        let column = panel.categorical_field(field).expect("validated budget category");
        let start = t * panel.n_symbols();
        let codes = &column.codes[start..start + entries.len()];
        let mut groups = BTreeMap::<u32, (f64, f64)>::new();
        for ((&code, &held), &entry) in codes.iter().zip(existing).zip(entries.iter()) {
            if code != MISSING_CATEGORY {
                let (held_gross, entry_gross) = groups.entry(code).or_default();
                *held_gross += held.abs();
                *entry_gross += entry.abs();
            }
        }
        for (&code, weight) in codes.iter().zip(entries.iter_mut()) {
            if let Some(&(held, entry)) = groups.get(&code) {
                let room = (cap - held).max(0.0);
                if entry > room + TOLERANCE {
                    *weight *= room / entry;
                }
            }
        }
    }
    unreachable
}

/// Return whether a nonempty portfolio lacked a usable volatility estimate.
fn scale_to_target_vol(
    panel: &MarketPanel,
    t: usize,
    config: &ResolvedTargetVol,
    target: &mut [f64],
) -> bool {
    let active: Vec<_> = target
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, w)| w != 0.0)
        .collect();
    if active.is_empty() {
        return false;
    }
    let n = panel.n_symbols();
    let start = t.saturating_sub(config.window - 1);
    // The sample variance of the projected returns is w'Σw for the full
    // sample covariance matrix Σ. Use complete rows and avoid materializing Σ.
    let returns: Vec<_> = panel.ret[start * n..(t + 1) * n]
        .chunks_exact(n)
        .filter_map(|row| {
            active.iter().try_fold(0.0, |sum, &(s, w)| {
                row[s].is_finite().then(|| sum + w * row[s])
            })
        })
        .collect();
    if returns.len() < (config.window / 2).max(10) {
        return true;
    }
    let first = returns[0];
    let mean_delta = returns.iter().map(|&r| r - first).sum::<f64>() / returns.len() as f64;
    let variance = returns
        .iter()
        .map(|&r| (r - first - mean_delta).powi(2))
        .sum::<f64>()
        / (returns.len() - 1) as f64;
    let vol = (variance * panel.effective_bars_per_year()).sqrt();
    if !vol.is_finite() || vol <= 0.0 {
        return true;
    }
    let scale = (config.annual / vol).min(config.max_leverage);
    target.iter_mut().for_each(|w| *w *= scale);
    false
}

fn exposures(weights: &[f64]) -> (f64, f64) {
    weights.iter().fold((0.0, 0.0), |(long, short), &w| {
        (long + w.max(0.0), short + (-w).max(0.0))
    })
}

fn cap_exposure(budget: &ResolvedBudget, target: &mut [f64]) -> bool {
    let (mut long, mut short) = exposures(target);
    let gross = long + short;
    if gross > budget.gross_max + TOLERANCE {
        let scale = budget.gross_max / gross;
        target.iter_mut().for_each(|w| *w *= scale);
        (long, short) = exposures(target);
    }
    let mut unreachable = false;
    if let Some(max) = budget.net_max
        && long - short > max + TOLERANCE
    {
        let desired_long = short + max;
        unreachable = desired_long < -TOLERANCE;
        let new_long = desired_long.max(0.0);
        if long > 0.0 {
            let scale = new_long / long;
            target
                .iter_mut()
                .filter(|w| **w > 0.0)
                .for_each(|w| *w *= scale);
        }
        long = new_long;
    }
    if let Some(min) = budget.net_min
        && long - short < min - TOLERANCE
    {
        let desired_short = long - min;
        unreachable |= desired_short < -TOLERANCE;
        if short > 0.0 {
            let scale = desired_short.max(0.0) / short;
            target
                .iter_mut()
                .filter(|w| **w < 0.0)
                .for_each(|w| *w *= scale);
        }
    }
    unreachable
}

fn cap_groups(codes: &[u32], cap: f64, target: &mut [f64]) {
    let mut sums = BTreeMap::<u32, f64>::new();
    for (&code, &weight) in codes.iter().zip(target.iter()) {
        if code != MISSING_CATEGORY && weight != 0.0 {
            *sums.entry(code).or_default() += weight.abs();
        }
    }
    for (&code, weight) in codes.iter().zip(target.iter_mut()) {
        if let Some(&sum) = sums.get(&code)
            && sum > cap + TOLERANCE
        {
            *weight *= cap / sum;
        }
    }
}

/// Step (e) caps two-sided turnover at the decision bar.
pub(super) fn cap_turnover(target: &mut [f64], drifted: &[f64], cap: f64) {
    let turnover: f64 = target
        .iter()
        .zip(drifted)
        .map(|(&new, &old)| (new - old).abs())
        .sum();
    if turnover > cap + TOLERANCE {
        let alpha = cap / turnover;
        for (new, &old) in target.iter_mut().zip(drifted) {
            *new = old + alpha * (*new - old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qb_data::CategoricalColumn;

    fn budget() -> ResolvedBudget {
        ResolvedBudget {
            gross_max: 1.0,
            net_min: None,
            net_max: None,
            target_vol: None,
            max_position_weight: None,
            max_group_weight: None,
            max_turnover: None,
        }
    }

    fn panel() -> MarketPanel {
        let dates = (1..=24).map(|day| format!("2024-01-{day:02}")).collect();
        let symbols = ["US:A", "US:B", "US:C"].map(str::to_owned).to_vec();
        let mut panel = MarketPanel::from_prices(
            dates,
            symbols,
            vec![100.0; 72],
            vec![100.0; 72],
            vec![1_000.0; 72],
            vec![true; 72],
        );
        panel.bars_per_year_override = Some(100.0);
        for (t, row) in panel.ret.chunks_exact_mut(3).enumerate() {
            let r = if t % 2 == 0 { -0.02 } else { 0.02 };
            row.copy_from_slice(&[r, -r, 0.0]);
        }
        panel
    }

    fn near(actual: &[f64], expected: &[f64]) {
        assert_eq!(actual.len(), expected.len());
        for (&a, &e) in actual.iter().zip(expected) {
            assert!((a - e).abs() < 1e-12, "{a} != {e}");
        }
    }

    #[test]
    fn rule_budget_caps_net_by_reducing_only_the_excess_side_of_new_entries() {
        let panel = panel();
        let mut config = ResolvedBudget { gross_max: 2.0, net_max: Some(0.9), ..budget() };
        let mut entries = [0.0, 0.4, -0.2];
        let overflow = BTreeMap::new();
        assert!(!apply_new_entry_limits(&panel, 0, &config, &[0.8, 0.0, 0.0], &mut entries, &overflow));
        near(&entries, &[0.0, 0.3, -0.2]);
        config.net_max = Some(0.5);
        assert!(apply_new_entry_limits(&panel, 0, &config, &[0.8, 0.0, 0.0], &mut entries, &overflow));
        near(&entries, &[0.0, 0.0, -0.2]);

        config.net_max = None;
        config.net_min = Some(-0.9);
        entries = [0.0, -0.4, 0.2];
        assert!(!apply_new_entry_limits(&panel, 0, &config, &[-0.8, 0.0, 0.0], &mut entries, &overflow));
        near(&entries, &[0.0, -0.3, 0.2]);
        config.net_min = Some(-0.5);
        assert!(apply_new_entry_limits(&panel, 0, &config, &[-0.8, 0.0, 0.0], &mut entries, &overflow));
        near(&entries, &[0.0, 0.0, 0.2]);
    }

    #[test]
    fn rule_budget_group_room_excludes_missing_category_and_charges_existing_gross() {
        let mut panel = panel();
        panel.categorical.insert("sector".into(), CategoricalColumn {
            dict: vec!["a".into()], codes: [0, 0, MISSING_CATEGORY].repeat(panel.n_dates()),
        });
        let config = ResolvedBudget {
            gross_max: 2.0,
            max_position_weight: Some(0.3),
            max_group_weight: Some(BTreeMap::from([("sector".into(), 0.7)])),
            ..budget()
        };
        let mut entries = [0.0, -0.4, 0.4];
        assert!(!apply_new_entry_limits(&panel, 0, &config, &[-0.6, 0.0, 0.0], &mut entries, &BTreeMap::new()));
        near(&entries, &[0.0, -0.1, 0.3]);
    }

    #[test]
    fn rule_budget_gross_normalizes_overflow_after_existing_exposure() {
        for (mut entries, overflow) in [
            ([0.0, f64::MAX, -f64::MAX], BTreeMap::new()),
            ([0.0, f64::INFINITY, f64::NEG_INFINITY], BTreeMap::from([(1, 800.0), (2, 800.0)])),
        ] {
            let existing = [0.8, 0.0, 0.0];
            assert!(!apply_new_entry_limits(&panel(), 0, &budget(), &existing, &mut entries, &overflow));
            near(&entries, &[0.0, 0.1, -0.1]);
            let config = ResolvedBudget { gross_max: 0.7, ..budget() };
            assert!(!apply_new_entry_limits(&panel(), 0, &config, &existing, &mut entries, &BTreeMap::new()));
            near(&entries, &[0.0; 3]);
        }
    }

    #[test]
    fn initial_leg_budget_caps_single_side_and_splits_two_sides() {
        assert_eq!(
            weight_budget(
                &ResolvedBudget {
                    gross_max: 1.5,
                    ..budget()
                },
                false,
                false
            ),
            (1.0, 1.0)
        );
        assert_eq!(
            weight_budget(
                &ResolvedBudget {
                    gross_max: 2.0,
                    ..budget()
                },
                true,
                false
            ),
            (1.0, 1.0)
        );
    }

    #[test]
    fn target_vol_uses_signed_full_covariance_complete_rows_and_decision_bar() {
        let mut panel = panel();
        // The two assets are perfectly anticorrelated, so the short adds to
        // the first asset's risk. A diagonal approximation gives a different scale.
        let mut config = ResolvedTargetVol {
            annual: 0.3,
            window: 10,
            max_leverage: 3.0,
        };
        let mut target = [0.5, -0.5, 0.0];
        let annual_vol = 0.2 * (10.0_f64 / 9.0).sqrt();
        let scale = config.annual / annual_vol;
        assert!(!scale_to_target_vol(&panel, 9, &config, &mut target));
        near(&target, &[0.5 * scale, -0.5 * scale, 0.0]);
        let mut future_changed = [0.5, -0.5, 0.0];
        panel.ret[30..].fill(9.0);
        assert!(!scale_to_target_vol(
            &panel,
            9,
            &config,
            &mut future_changed
        ));
        assert_eq!(target, future_changed);

        target = [0.5, -0.5, 0.0];
        config.annual = 0.1;
        assert!(!scale_to_target_vol(&panel, 9, &config, &mut target));
        near(&target, &[0.05 / annual_vol, -0.05 / annual_vol, 0.0]);
        target = [0.5, -0.5, 0.0];
        config.annual = 0.8;
        config.max_leverage = 1.25;
        assert!(!scale_to_target_vol(&panel, 9, &config, &mut target));
        assert_eq!(target, [0.625, -0.625, 0.0]);

        panel.ret[1] = f64::NAN;
        assert!(scale_to_target_vol(&panel, 9, &config, &mut target));
        assert_eq!(target, [0.625, -0.625, 0.0]);
        config.window = 22;
        assert!(scale_to_target_vol(&panel, 10, &config, &mut target));
        panel.ret.fill(0.01);
        assert!(scale_to_target_vol(&panel, 22, &config, &mut target));
        assert_eq!(target, [0.625, -0.625, 0.0]);
        assert!(!scale_to_target_vol(&panel, 0, &config, &mut [0.0; 3]));
    }

    #[test]
    fn gross_precedes_net_and_unreachable_net_cannot_increase_the_other_side() {
        let mut budget = ResolvedBudget {
            net_max: Some(0.5),
            ..budget()
        };
        let mut target = [1.0, -0.2, 0.0];
        assert!(!cap_exposure(&budget, &mut target));
        near(&target, &[2.0 / 3.0, -1.0 / 6.0, 0.0]);
        budget.net_max = Some(-0.3);
        target = [0.4, -0.2, 0.0];
        assert!(cap_exposure(&budget, &mut target));
        assert_eq!(target, [0.0, -0.2, 0.0]);
        budget.net_max = None;
        budget.net_min = Some(0.3);
        target = [0.2, -0.4, 0.0];
        assert!(cap_exposure(&budget, &mut target));
        assert_eq!(target, [0.2, 0.0, 0.0]);
    }

    #[test]
    fn position_and_group_caps_leave_cash_after_volatility_scaling() {
        let mut panel = panel();
        panel.categorical.insert(
            "sector".into(),
            CategoricalColumn {
                dict: vec!["A".into()],
                codes: [0, 0, MISSING_CATEGORY].repeat(panel.n_dates()),
            },
        );
        let budget = ResolvedBudget {
            gross_max: 2.0,
            max_position_weight: Some(0.4),
            target_vol: Some(ResolvedTargetVol {
                annual: 0.5,
                window: 10,
                max_leverage: 2.0,
            }),
            max_group_weight: Some(BTreeMap::from([("sector".into(), 0.4)])),
            ..budget()
        };
        let mut target = [0.35, -0.15, 0.1];
        let warnings = apply_limits(&panel, 9, &budget, &mut target, None);
        assert!(!warnings.target_vol_skipped && !warnings.net_unreachable);
        near(&target, &[0.4 * 0.4 / 0.7, -0.3 * 0.4 / 0.7, 0.2]);
        near(&[target.iter().map(|w| w.abs()).sum()], &[0.6]);
    }

    #[test]
    fn turnover_interpolates_from_overweight_drifted_positions_without_reapplying_caps() {
        let old = [0.7, -0.1, 0.0];
        let mut target = [0.3, 0.0, -0.2];
        cap_turnover(&mut target, &old, 0.35);
        near(&target, &[0.5, -0.05, -0.1]);
        near(
            &[target
                .iter()
                .zip(old)
                .map(|(&new, old)| (new - old).abs())
                .sum()],
            &[0.35],
        );
    }
}
