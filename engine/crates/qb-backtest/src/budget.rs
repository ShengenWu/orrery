use qb_schema::Direction;

pub(super) fn weight_budget(
    direction: &Direction,
    allow_leverage: bool,
    max_position_weight: f64,
) -> (f64, f64) {
    let leg_budget = match (direction, allow_leverage) {
        (Direction::LongShort, false) => 0.5,
        _ => 1.0,
    };
    let effective_cap = max_position_weight.clamp(1e-4, 1.0).min(leg_budget);
    (leg_budget, effective_cap)
}
