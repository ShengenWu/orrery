use qb_schema::BudgetSpec;

pub(super) fn weight_budget(
    budget: &BudgetSpec,
    has_both_sides: bool,
    is_from_v1: bool,
) -> (f64, f64) {
    let gross = budget.gross_max.unwrap_or(1.0);
    let leg_budget = if has_both_sides { gross / 2.0 } else { gross };
    let cap = budget.max_position_weight.unwrap_or(leg_budget);
    let cap = if is_from_v1 { cap.clamp(1e-4, 1.0) } else { cap };
    (leg_budget, cap.min(leg_budget))
}
