mod account;
mod budget;
pub mod constraints;
pub mod costs;
pub mod financing;
mod lifecycle;
pub mod orders;
mod resolve;
mod rule;
mod select;
mod sizing;
mod state;

pub use account::validate_account_config;
pub use resolve::{ResolvedStrategy, resolve_strategy, resolve_timeframe, validate_rebalance_config};
pub use rule::RuleMatrices;
pub use state::{StateExpression, StateExpressions};

use anyhow::{Result, anyhow, ensure};
use budget::{BudgetWarnings, apply_limits, cap_turnover, weight_budget};
use chrono::Datelike;
use lifecycle::{Lifecycle, LifecycleRules};
use orders::{IntrabarMode, OrderKind, OrderSchedule, OrderSpec};
use qb_data::MarketPanel;
use qb_data::panel::bar_window_bounds;
use qb_schema::{
    AccountingMode, BacktestRunSummary, CalendarPeriod, CostSensitivityPoint, EquityPoint, ExecutionConfig, FillPrice, InstrumentInfo,
    PerformanceMetrics, RebalanceTrigger, RunMetricsBundle,
    RunOrigin, RunWindow, SnoopingGuard, StrategySpec, Timeframe, TradeRecord, TradeSide, Verdict,
    YearlyReturnRow, bars_per_year,
};
use select::{Picks, rank_candidates, select_sides};
use sizing::{Sizing, SizingContext, SizingWarnings, assign_fixed_weights, assign_weights, relative_weights, volatility};
use state::{Overlay, OverlayExposure, PortfolioTracker, SettledState};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;

pub struct BacktestOutput {
    pub execution_limitations: Vec<String>,
    pub summary: BacktestRunSummary,
    pub equity_curve: Vec<EquityPoint>,
    pub trades: Vec<TradeRecord>,
    /// Daily composite signal matrix [T x N] for chart sub-series inspection.
    pub composite_signal: Vec<f64>,
    /// Daily realized portfolio weight matrix [T x N].
    pub realized_weights: Vec<f64>,
}

/// A synchronous decision source. All indices refer to the loaded market panel.
pub trait StrategyCallback {
    fn decide(&mut self, bar: StrategyBar) -> Result<StrategyDecision>;
}

pub struct StrategyBar {
    pub bar_index: usize,
    /// Inclusive indices of the new data, ending at the current decision close.
    pub bar_range: [usize; 2],
    pub positions: BTreeMap<String, StrategyPosition>,
    pub nav: f64,
    pub cash: f64,
    pub drawdown: f64,
    pub gross: f64,
    pub net: f64,
    pub membership_added: Vec<String>,
    pub membership_removed: Vec<String>,
}

pub struct StrategyPosition {
    /// Actual shares in share accounting, implied units in weight accounting.
    pub quantity: f64,
    pub weight: f64,
    pub avg_price: f64,
    pub bars_held: usize,
    pub unrealized_return: Option<f64>,
}

pub enum StrategyDecision {
    TargetWeights {
        weights: BTreeMap<String, f64>,
        reasons: BTreeMap<String, String>,
        next_wakeup_bars: Option<usize>,
    },
    Orders {
        orders: Vec<OrderSpec>,
        next_wakeup_bars: Option<usize>,
    },
}

#[derive(Debug)]
pub struct StrategyCallbackFailure {
    pub error: anyhow::Error,
    pub equity: Vec<EquityPoint>,
    pub trades: Vec<TradeRecord>,
}

impl fmt::Display for StrategyCallbackFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for StrategyCallbackFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// Everything a run binds besides the strategy itself.
#[derive(Debug, Clone)]
pub struct RunContext {
    pub window: RunWindow,
    /// Global id of the benchmark instrument; must be loaded in the panel (falls back to equal-weight members).
    pub benchmark: String,
    /// Resolved execution rules (market preset + strategy overrides).
    pub execution: ExecutionConfig,
    pub cost_sensitivity_bps: Vec<f64>,
}

#[derive(Debug)]
pub struct BacktestCancelled;

impl fmt::Display for BacktestCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("backtest cancelled")
    }
}

impl std::error::Error for BacktestCancelled {}

fn rebalance_schedule(panel: &MarketPanel, schedule: &RebalanceTrigger, t_start: usize) -> Vec<bool> {
    let mut scheduled = vec![false; panel.n_dates()];
    match *schedule {
        RebalanceTrigger::EveryNBars { n } => {
            for t in (t_start..scheduled.len()).step_by(n as usize) {
                scheduled[t] = true;
            }
        }
        RebalanceTrigger::Calendar { period, nth_bar } => {
            let period_key = |t| {
                let date = panel.bar_date(t);
                match period {
                    CalendarPeriod::Day => (date.year(), date.ordinal()),
                    CalendarPeriod::Week => {
                        let week = date.iso_week();
                        (week.year(), week.week())
                    }
                    CalendarPeriod::Month => (date.year(), date.month()),
                    CalendarPeriod::Quarter => (date.year(), date.month0() / 3),
                }
            };
            let offset = nth_bar.unsigned_abs() as usize;
            let mut start = 0;
            let mut key = period_key(start);
            for end in 1..=scheduled.len() {
                let next_key = (end < scheduled.len()).then(|| period_key(end));
                if next_key == Some(key) {
                    continue;
                }
                let len = end - start;
                if let Some(next_key) = next_key {
                    let decision = if nth_bar > 0 { start + offset.min(len) - 1 } else { end - offset.min(len) };
                    scheduled[decision] = true;
                    start = end;
                    key = next_key;
                } else if nth_bar > 0 && offset <= len {
                    // The panel ends before we can know the final period's full length.
                    scheduled[start + offset - 1] = true;
                }
            }
        }
    }
    scheduled[t_start] = true;
    scheduled
}

pub fn run_backtest(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
) -> Result<BacktestOutput> {
    run_backtest_cancellable(panel, factor_matrices, spec, ctx, run_id, oos_access_count, &|| false)
}

pub fn run_backtest_cancellable(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BacktestOutput> {
    run_backtest_with_filters(panel, factor_matrices, &[], spec, ctx, run_id, oos_access_count, is_cancelled)
}

#[allow(clippy::too_many_arguments)]
pub fn run_backtest_with_filters(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    filter_matrices: &[&[f64]],
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BacktestOutput> {
    run_backtest_with_filters_and_meta(
        panel, factor_matrices, filter_matrices, spec, ctx, &HashMap::new(), run_id, oos_access_count, is_cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_backtest_with_filters_and_meta(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    filter_matrices: &[&[f64]],
    spec: &StrategySpec,
    ctx: &RunContext,
    instruments: &HashMap<String, InstrumentInfo>,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BacktestOutput> {
    let strategy = resolve_strategy(spec, ctx.execution.clone(), &panel.market, panel.timeframe)?;
    run_resolved_strategy(
        panel, factor_matrices, filter_matrices, &strategy, ctx, instruments, run_id, oos_access_count, is_cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_resolved_strategy(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    filter_matrices: &[&[f64]],
    strategy: &ResolvedStrategy,
    ctx: &RunContext,
    instruments: &HashMap<String, InstrumentInfo>,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BacktestOutput> {
    run_resolved_strategy_with_rules(
        panel, factor_matrices, filter_matrices, &RuleMatrices::new(), strategy,
        ctx, instruments, run_id, oos_access_count, is_cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_resolved_strategy_with_rules(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    filter_matrices: &[&[f64]],
    rule_matrices: &RuleMatrices<'_>,
    strategy: &ResolvedStrategy,
    ctx: &RunContext,
    instruments: &HashMap<String, InstrumentInfo>,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BacktestOutput> {
    run_resolved_strategy_with_state(
        panel, factor_matrices, filter_matrices, rule_matrices, &StateExpressions::new(),
        strategy, ctx, instruments, run_id, oos_access_count, is_cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_resolved_strategy_with_state(
    panel: &MarketPanel,
    factor_matrices: &HashMap<String, impl AsRef<[f64]>>,
    filter_matrices: &[&[f64]],
    rule_matrices: &RuleMatrices<'_>,
    states: &StateExpressions<'_>,
    strategy: &ResolvedStrategy,
    ctx: &RunContext,
    instruments: &HashMap<String, InstrumentInfo>,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BacktestOutput> {
    ensure!(strategy.subprocess().is_none(), "subprocess strategy requires a decision callback");
    ensure!(strategy.timeframe == panel.timeframe, "resolved strategy timeframe conflicts with panel timeframe");
    strategy.validate_native_signals()?;
    strategy.validate_fixed_symbols(|symbol| panel.symbol_to_idx.contains_key(symbol), "the market panel")?;
    for field in strategy.categorical_fields() {
        ensure!(panel.categorical_field(field).is_some(), "'{field}' must be a categorical field in the market panel");
    }
    let spec = &strategy.spec;
    for expression in states.values() {
        expression.validate(panel)?;
    }
    let overlay = Overlay::new(&spec.portfolio.overlay, states, panel)?;
    let lifecycle = LifecycleRules::new(&spec.portfolio, states, panel, &strategy.budget)?;

    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let total = t_len * n_len;
    ensure!(
        filter_matrices.len() == strategy.filters().len(),
        "expected {} filter matrices, got {}",
        strategy.filters().len(), filter_matrices.len()
    );
    for (i, values) in filter_matrices.iter().enumerate() {
        ensure!(values.len() == total, "filter matrix {i} has length {}; expected {total}", values.len());
    }

    // The panel may start before the window (warm-up history for rolling factors): trade only inside it.
    let (t_start, t_end) = window_range(panel, &ctx.window)?;
    let warnings = Vec::new();

    // 1. Composite signal matrix [T x N]
    let mut composite = vec![f64::NAN; total];
    if total > 0 && !spec.signals.is_empty() {
        let signals: Vec<_> = spec.signals.iter().map(|sw| {
            let matrix = factor_matrices
                .get(&sw.factor_id)
                .ok_or_else(|| anyhow!("missing computed factor '{}'", sw.factor_id))?;
            Ok((matrix.as_ref(), sw.weight))
        }).collect::<Result<_>>()?;
        for (i, dst) in composite.iter_mut().enumerate() {
            let mut acc = 0.0;
            let mut used = 0.0;
            for &(matrix, weight) in &signals {
                let v = matrix[i];
                if v.is_finite() {
                    acc += v * weight;
                    used += weight.abs();
                }
            }
            if used > 0.0 {
                // Missing cs_rank values must not act like the worst rank (0).
                // Preserve the legacy denominator floor for tiny single signals.
                let used = if signals.len() == 1 { used.max(1e-12) } else { used };
                *dst = acc / used;
            }
        }
    }

    ensure!(!is_cancelled(), BacktestCancelled);

    // 2. Indicators used by the resolved sizing rule.
    let volatility = volatility(panel, &strategy.sizing);
    let atr = match strategy.sizing {
        Sizing::AtrRisk { atr_window, .. } => qb_data::wilder_atr(panel, atr_window),
        _ => Vec::new(),
    };
    let sizing = SizingContext { panel, sizing: &strategy.sizing, volatility: &volatility, atr: &atr, warnings: None };

    let rules = rule::RuleOrders::new(
        spec.portfolio.select.as_ref(), rule_matrices, states, filter_matrices, sizing, &strategy.budget,
    )?;
    let track_positions = lifecycle.is_some() || (rules.is_some() && states.values().any(|expr| expr.expression.uses_pos));
    let default_entry_atr = if track_positions && atr.is_empty() {
        qb_data::wilder_atr(panel, 20)
    } else {
        Vec::new()
    };
    let settlement = SettlementExpressions {
        v2_reasons: spec.spec_version == Some(2),
        rules: rules.as_ref(),
        overlay: overlay.as_ref(),
        lifecycle: lifecycle.as_ref(),
        entry_atr: if !track_positions || atr.is_empty() { &default_entry_atr } else { &atr },
        track_portfolio: overlay.is_some() || states.values().any(|expr| expr.expression.uses_portfolio),
    };
    if rules.is_some() {
        let scheduled = vec![false; t_len];
        let mut out = simulate_targets(
            panel, SignalTargets::Precomputed(&[]), &[], Some(&scheduled), &|_, _| String::new(),
            strategy, ctx, run_id, oos_access_count, warnings, None, instruments, is_cancelled, None, settlement,
        )?;
        out.composite_signal = composite;
        return Ok(out);
    }

    ensure!(!is_cancelled(), BacktestCancelled);

    // 3. Prepare targets, deferring buffered selections until positions are known.
    let signal_rebalance = rebalance_schedule(panel, &strategy.rebalance_config.schedule, t_start);
    let drift_trigger = strategy.rebalance_config.drift_trigger;
    // Per rebalance day t: (candidate_count, rank_1based_per_symbol (0 = not ranked))
    let mut day_ranks: HashMap<usize, (usize, Vec<u32>)> = HashMap::new();

    let select = strategy.select.as_ref();
    let has_both_sides = select.is_some_and(|select| select.long.is_some() && select.short.is_some());
    let (leg_budget, effective_cap) = weight_budget(&strategy.budget, has_both_sides, strategy.is_from_v1);
    let builder = TargetBuilder {
        strategy,
        sizing,
        filter_matrices,
        leg_budget,
        effective_cap,
    };
    if lifecycle.is_some() {
        let dynamic = DynamicTargets::Lifecycle { composite: &composite, builder };
        let mut out = simulate_targets(
            panel, SignalTargets::Dynamic(&dynamic), &[], Some(&signal_rebalance), &|_, _| "rebalance".into(),
            strategy, ctx, run_id, oos_access_count, warnings, None, instruments, is_cancelled, None, settlement,
        )?;
        out.composite_signal = composite;
        return Ok(out);
    }
    let mut buffered_candidates = select.is_some_and(resolve::ResolvedSelect::uses_buffer)
        .then(|| vec![Vec::new(); t_len]);
    let mut signal_weights = if buffered_candidates.is_none() { vec![0.0; total] } else { Vec::new() };
    let mut diagnostics = if buffered_candidates.is_none()
        && (select.is_some_and(|select| select.grouping.is_some())
            || strategy.budget.can_warn() || strategy.sizing.can_warn())
    {
        vec![DecisionDiagnostics::default(); t_len]
    } else {
        Vec::new()
    };
    let group_column = select.and_then(|select| select.grouping.as_ref()).map(|group| {
        panel.categorical_field(&group.field).expect("validated selection category")
    });

    for t in t_start..=t_end {
        if (t - t_start) % 64 == 0 {
            ensure!(!is_cancelled(), BacktestCancelled);
        }
        if !signal_rebalance[t] && drift_trigger.is_none() {
            continue;
        }
        let row = t * n_len..(t + 1) * n_len;
        let picks = if let Some(select) = select {
            let candidates = rank_candidates(panel, &composite, filter_matrices, t);
            if let Some(buffered) = &mut buffered_candidates {
                buffered[t] = candidates;
                continue;
            }

            let codes = group_column.map(|column| &column.codes[row.clone()]);
            let picks = select_sides(select, &candidates, codes, None);
            let m = candidates.len();
            if m > 0 {
                let mut ranks = vec![0u32; n_len];
                for (rank_idx, &(s, _)) in candidates.iter().enumerate() {
                    ranks[s] = (rank_idx + 1) as u32;
                }
                day_ranks.insert(t, (m, ranks));
            }
            Some(picks)
        } else {
            None
        };
        let result = builder.size(t, picks.as_ref(), &mut signal_weights[row], None);
        if let Some(bar) = diagnostics.get_mut(t) {
            *bar = result;
        }
    }

    // Lazy reason formatter: only allocates strings for actual executed trades.
    let reason_fn = |src_t: usize, s: usize| -> String {
        let Some((m, ranks)) = day_ranks.get(&src_t) else {
            return String::new();
        };
        let r = ranks[s];
        let score = composite[src_t * n_len + s];
        let mut parts = if r > 0 && score.is_finite() {
            vec![format!("rank={}/{}, score={:.3}", r, m, score)]
        } else {
            vec![format!("rebalance out (pool={})", m)]
        };
        for sw in &spec.signals {
            if let Some(mat) = factor_matrices.get(&sw.factor_id) {
                let fv = mat.as_ref()[src_t * n_len + s];
                if fv.is_finite() {
                    parts.push(format!("{}={:.2}", sw.factor_id, fv));
                }
            }
        }
        parts.join(", ")
    };

    let dynamic = match &buffered_candidates {
        Some(candidates) => Some(DynamicTargets::Buffered { candidates, builder }),
        None => strategy.budget.max_turnover.map(|cap| DynamicTargets::Turnover { weights: &signal_weights, cap }),
    };
    let mut out = simulate_targets(
        panel,
        dynamic.as_ref().map_or(SignalTargets::Precomputed(&signal_weights), SignalTargets::Dynamic),
        &diagnostics,
        Some(&signal_rebalance),
        &reason_fn,
        strategy,
        ctx,
        run_id,
        oos_access_count,
        warnings,
        None,
        instruments,
        is_cancelled,
        None,
        SettlementExpressions {
            v2_reasons: settlement.v2_reasons,
            overlay: overlay.as_ref(),
            ..SettlementExpressions::default()
        },
    )?;
    out.composite_signal = composite;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn run_resolved_strategy_with_callback(
    panel: &MarketPanel,
    filters: &[&[f64]],
    strategy: &ResolvedStrategy,
    ctx: &RunContext,
    instruments: &HashMap<String, InstrumentInfo>,
    run_id: &str,
    oos_access_count: u64,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    lookback: usize,
    callback: &mut dyn StrategyCallback,
) -> Result<BacktestOutput> {
    ensure!(strategy.subprocess().is_some(), "strategy must declare subprocess");
    ensure!(strategy.timeframe == panel.timeframe, "resolved strategy timeframe conflicts with panel timeframe");
    for field in strategy.categorical_fields() {
        ensure!(panel.categorical_field(field).is_some(), "'{field}' must be a categorical field in the market panel");
    }
    let (first, _) = window_range(panel, &ctx.window)?;
    let driver = RefCell::new(CallbackDriver {
        live: Some(callback),
        next_bar: first,
        next_start: first.saturating_sub(lookback),
        members: vec![false; panel.n_symbols()],
        peak: None,
        history: BTreeMap::new(),
        save_decisions: !ctx.cost_sensitivity_bps.is_empty(),
        strategy,
        filters,
        warnings: DecisionWarnings::default(),
    });
    simulate_targets(
        panel, SignalTargets::Callback(&driver), &[], None, &|_, _| "subprocess".into(),
        strategy, ctx, run_id, oos_access_count, Vec::new(), None, instruments,
        is_cancelled, None, SettlementExpressions::default(),
    )
}

/// Backwards-compatible entry point for external daily weight tables (`qb import-run`).
#[allow(clippy::too_many_arguments)]
pub fn run_from_weights(
    panel: &MarketPanel,
    signal_weights: &[f64],
    trigger_reasons: &[Vec<String>],
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    warnings: Vec<String>,
    origin: Option<RunOrigin>,
) -> Result<BacktestOutput> {
    run_from_weights_scheduled(panel, signal_weights, None, trigger_reasons, spec, ctx, run_id, oos_access_count, warnings, origin)
}

/// Replay a daily weight table and generate reasons only for executed trades, using the signal bar.
#[allow(clippy::too_many_arguments)]
pub fn run_from_weights_with_reason(
    panel: &MarketPanel,
    signal_weights: &[f64],
    reason_at: &dyn Fn(usize, usize) -> String,
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    warnings: Vec<String>,
    origin: Option<RunOrigin>,
) -> Result<BacktestOutput> {
    run_from_weights_inner(panel, SignalTargets::Precomputed(signal_weights), None, reason_at, spec, ctx, run_id, oos_access_count, warnings, origin, &HashMap::new(), &|| false, None)
}

/// Like `run_from_weights`, with an explicit `signal_rebalance` mask indicating on which signal dates
/// a rebalance order was emitted (non-rebalance days let held positions drift naturally with market returns).
#[allow(clippy::too_many_arguments)]
pub fn run_from_weights_scheduled(
    panel: &MarketPanel,
    signal_weights: &[f64],
    signal_rebalance: Option<&[bool]>,
    trigger_reasons: &[Vec<String>],
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    warnings: Vec<String>,
    origin: Option<RunOrigin>,
) -> Result<BacktestOutput> {
    let reason_fn = |src_t: usize, s: usize| -> String {
        trigger_reasons.get(src_t).and_then(|row| row.get(s)).cloned().unwrap_or_default()
    };
    run_from_weights_inner(
        panel,
        SignalTargets::Precomputed(signal_weights),
        signal_rebalance,
        &reason_fn,
        spec,
        ctx,
        run_id,
        oos_access_count,
        warnings,
        origin,
        &HashMap::new(),
        &|| false,
        None,
    )
}

/// Replay target weights and share orders through the same account ledger.
/// Orders keyed by panel bar index are submitted at that bar's close and are
/// first eligible on the following bar. Target rebalances settle before orders
/// on a normal bar. Pending liquidations take precedence over new exposure.
#[allow(clippy::too_many_arguments)]
pub fn run_from_weights_with_orders(
    panel: &MarketPanel,
    signal_weights: &[f64],
    signal_rebalance: Option<&[bool]>,
    orders: &BTreeMap<usize, Vec<OrderSpec>>,
    intrabar: IntrabarMode,
    spec: &StrategySpec,
    ctx: &RunContext,
    instruments: &HashMap<String, InstrumentInfo>,
    run_id: &str,
) -> Result<BacktestOutput> {
    run_from_weights_inner(
        panel,
        SignalTargets::Precomputed(signal_weights),
        signal_rebalance,
        &|_, _| String::new(),
        spec,
        ctx,
        run_id,
        0,
        Vec::new(),
        None,
        instruments,
        &|| false,
        Some(OrderSchedule { orders, intrabar }),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_from_weights_inner(
    panel: &MarketPanel,
    signal_targets: SignalTargets<'_>,
    signal_rebalance: Option<&[bool]>,
    reason_at: &dyn Fn(usize, usize) -> String,
    spec: &StrategySpec,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    warnings: Vec<String>,
    origin: Option<RunOrigin>,
    instruments: &HashMap<String, InstrumentInfo>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    orders: Option<OrderSchedule<'_>>,
) -> Result<BacktestOutput> {
    let strategy = resolve_strategy(spec, ctx.execution.clone(), &panel.market, panel.timeframe)?;
    ensure!(spec.portfolio.overlay.is_empty(), "overlay requires native strategy decisions");
    ensure!(
        spec.portfolio.scale.is_empty() && spec.portfolio.exit.is_empty(),
        "scale and exit require native strategy decisions"
    );
    ensure!(orders.is_none() || strategy.accounting == AccountingMode::Shares, "orders require an account configuration");
    simulate_targets(
        panel, signal_targets, &[], signal_rebalance, reason_at, &strategy, ctx, run_id, oos_access_count,
        warnings, origin, instruments, is_cancelled, orders, SettlementExpressions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn simulate_targets(
    panel: &MarketPanel,
    signal_targets: SignalTargets<'_>,
    diagnostics: &[DecisionDiagnostics],
    signal_rebalance: Option<&[bool]>,
    reason_at: &dyn Fn(usize, usize) -> String,
    strategy: &ResolvedStrategy,
    ctx: &RunContext,
    run_id: &str,
    oos_access_count: u64,
    mut warnings: Vec<String>,
    origin: Option<RunOrigin>,
    instruments: &HashMap<String, InstrumentInfo>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    orders: Option<OrderSchedule<'_>>,
    settlement: SettlementExpressions<'_>,
) -> Result<BacktestOutput> {
    let spec = &strategy.spec;
    let config = &strategy.rebalance_config;
    let exec = if ctx.execution.boundary_rules == Some(2) { &ctx.execution } else { strategy.execution() };
    let drift_trigger = config.drift_trigger;
    // With positive lag, v2 dynamic targets use the close-marked decision path
    // even on a purely scheduled run. Infinity prevents extra drift decisions.
    let scheduled_at_close = !strategy.is_from_v1 && exec.signal_lag_bars > 0
        && matches!(signal_targets, SignalTargets::Dynamic(_));
    let close_decisions = drift_trigger.is_some() || settlement.overlay.is_some() || settlement.lifecycle.is_some();
    let callback = signal_targets.callback();
    let rebalance = RebalancePlan {
        scheduled: signal_rebalance,
        v2_reasons: settlement.v2_reasons,
        // Close-time drift decisions require at least one bar of execution lag.
        lag: exec.signal_lag_bars.max(usize::from(close_decisions || callback.is_some())),
        drift_trigger: drift_trigger.or(scheduled_at_close.then_some(f64::INFINITY)),
        min_trade_weight: config.min_trade_weight,
    };
    let total_bps = exec.commission_bps + exec.slippage_bps + exec.spread_bps;
    let annual_days = panel.effective_bars_per_year();
    let (t_start, t_end) = window_range(panel, &ctx.window)?;

    if rebalance.lag != exec.signal_lag_bars {
        let trigger = if callback.is_some() { "subprocess" }
            else if drift_trigger.is_some() { "drift_trigger" }
            else if settlement.overlay.is_some() { "overlay" }
            else { "scale and exit" };
        warnings.push(format!("{trigger} requires at least one bar of execution lag; using signal_lag_bars = 1"));
    } else if rebalance.lag == 0 && settlement.rules.is_none() {
        warnings.push("signal_lag_bars < 1 violates strict T+1 no-lookahead rule".into());
    }
    if total_bps <= 0.0 && exec.min_commission.unwrap_or(0.0) == 0.0 && exec.impact.is_none() {
        warnings.push("zero transaction cost (slippage + spread == 0); real trading incurs friction".into());
    }

    let bench_idx = panel.symbol_to_idx.get(&ctx.benchmark).copied().or_else(||{
        (0..panel.n_symbols()).find(|&s|panel.segment(s).is_some_and(|seg|
            seg.segment_id==ctx.benchmark || seg.aliases.iter().any(|a|a.symbol==ctx.benchmark)))
    });
    if bench_idx.is_none() {
        warnings.push(format!(
            "benchmark {} has no data in source '{}'; using an equal-weight universe benchmark",
            ctx.benchmark, panel.source_id
        ));
    }
    let range = (t_start, t_end);
    let rf_annual = exec.cash_rate_annual;
    financing::validate_short_rebate(exec.short_rebate_rate_annual)?;
    let boundaries = (exec.boundary_rules >= Some(1)).then(|| Boundaries::new(panel, exec, range));
    let cash_daily_rate = if boundaries.is_some() {
        financing::daily_rate(rf_annual, annual_days)
    } else if rf_annual.abs() > 1e-12 && annual_days > 0.0 {
        (1.0 + rf_annual).max(1e-9).powf(1.0 / annual_days) - 1.0
    } else {
        0.0
    };
    let account = account::Settings::resolve(exec, panel, instruments, exec.constraints.as_ref())?;
    let simulate = |bps, record_trades| {
        let warnings = Cell::new(DecisionWarnings::default());
        let signal_targets = if record_trades && (!diagnostics.is_empty()
            || ((strategy.budget.can_warn() || strategy.sizing.can_warn())
                && matches!(signal_targets, SignalTargets::Dynamic(DynamicTargets::Buffered { .. }))))
        {
            SignalTargets::Observed { targets: &signal_targets, diagnostics, warnings: &warnings }
        } else {
            signal_targets
        };
        let mut result = if let Some(account) = &account {
            let spread_and_slippage = exec.slippage_bps + exec.spread_bps;
            let (commission, spread_and_slippage) = if record_trades {
                (exec.commission_bps, spread_and_slippage)
            } else if total_bps == 0.0 {
                (bps, 0.0)
            } else {
                let scale = bps / total_bps;
                (exec.commission_bps * scale, spread_and_slippage * scale)
            };
            account::simulate(
                account, boundaries.as_ref(), panel, signal_targets, &rebalance, reason_at, &exec.fill_price,
                account.costs(bps, commission, spread_and_slippage),
                cash_daily_rate, bench_idx, run_id, record_trades, range, is_cancelled,
                orders, settlement, strategy.budget.max_turnover,
            )
        } else {
            simulate_with_cost(
                boundaries.as_ref(), panel, signal_targets, &rebalance, reason_at, &exec.fill_price,
                bps, cash_daily_rate, bench_idx, run_id, record_trades, range, is_cancelled,
                settlement.overlay, strategy.budget.max_turnover,
            )
        }?;
        warnings.into_inner().append_to(&mut result.warnings);
        Ok::<_, anyhow::Error>(result)
    };
    let sim = simulate(total_bps, true)?;
    warnings.extend(sim.warnings);
    let mut execution_limitations = Vec::new();
    if boundaries.is_some() {
        for (s,symbol) in panel.symbols.iter().enumerate(){
            let Some(seg)=panel.segment(s) else {continue};
            let Some(d)=&seg.dispute else {continue};
            let t=panel.bar_ends.partition_point(|&end|end<qb_data::segments::us_close(d.day));
            if t>range.0 && t<=range.1 && sim.realized_weights.get(panel.idx(t-1,s)).is_some_and(|w|*w!=0.){
                execution_limitations.push(format!("segment_identity_disputed {} {} {} price_date={} price={}",symbol,seg.segment_id,d.day,d.price_day,d.price.unwrap_or_default()));
            }
        }
    }
    if let Some(rules) = &boundaries {
        if rules.invalid > 0 {
            execution_limitations.push(format!("invalid split_ratio {} 处", rules.invalid));
        }
        if sim.liquidated > 0 {
            execution_limitations.push(format!("{} 个标的因数据结束被强平", sim.liquidated));
        }
        if !sim.had_short && exec.short_rebate_rate_annual.unwrap_or_default() != 0.0 {
            execution_limitations.push("short_rebate_rate_annual 非零，区间内无空头仓位".into());
        }
    }
    if let Some(callback) = callback {
        callback.replay_decisions(&mut warnings);
    }

    // Cost sensitivity grid
    let mut cost_sensitivity = Vec::new();
    let has_oos = ctx.window.has_oos();
    let [is_start, is_end] = window_bar_labels(panel, &ctx.window.in_sample)?;
    let [oos_start, oos_end] = if has_oos {
        window_bar_labels(panel, &ctx.window.out_of_sample)?
    } else {
        [is_start.clone(), is_end.clone()]
    };
    for &bps in &ctx.cost_sensitivity_bps {
        ensure!(!is_cancelled(), BacktestCancelled);
        let s_run = simulate(bps, false)?;
        let full_m = compute_metrics(&s_run.equity_curve, None, None, &s_run.trades, false, annual_days, rf_annual);
        let oos_m = if has_oos {
            compute_metrics(
                &s_run.equity_curve,
                Some(&oos_start),
                Some(&oos_end),
                &s_run.trades,
                false,
                annual_days,
                rf_annual,
            )
        } else {
            full_m.clone()
        };
        cost_sensitivity.push(CostSensitivityPoint {
            total_bps: bps,
            full_cagr: full_m.cagr,
            full_sharpe: full_m.sharpe,
            oos_cagr: oos_m.cagr,
            oos_sharpe: oos_m.sharpe,
        });
    }

    let full_metrics = compute_metrics(&sim.equity_curve, None, None, &sim.trades, false, annual_days, rf_annual);
    let is_metrics = compute_metrics(
        &sim.equity_curve,
        Some(&is_start),
        Some(&is_end),
        &sim.trades,
        false,
        annual_days,
        rf_annual,
    );
    let oos_metrics = if has_oos {
        compute_metrics(
            &sim.equity_curve,
            Some(&oos_start),
            Some(&oos_end),
            &sim.trades,
            false,
            annual_days,
            rf_annual,
        )
    } else {
        is_metrics.clone()
    };
    let bench_full = compute_metrics(&sim.equity_curve, None, None, &[], true, annual_days, rf_annual);
    let bench_oos = if has_oos {
        compute_metrics(
            &sim.equity_curve,
            Some(&oos_start),
            Some(&oos_end),
            &[],
            true,
            annual_days,
            rf_annual,
        )
    } else {
        compute_metrics(
            &sim.equity_curve,
            Some(&is_start),
            Some(&is_end),
            &[],
            true,
            annual_days,
            rf_annual,
        )
    };

    let metrics = RunMetricsBundle {
        full: full_metrics,
        in_sample: is_metrics,
        out_of_sample: oos_metrics,
        benchmark_full: bench_full,
        benchmark_oos: bench_oos,
    };

    let yearly_returns = compute_yearly_returns(&sim.equity_curve);

    let summary = BacktestRunSummary {
        run_id: run_id.to_string(),
        strategy_id: spec.id.clone(),
        strategy_name: spec.name.clone(),
        universe_id: panel.universe_id.clone(),
        source_id: panel.source_id.clone(),
        timeframe: Some(panel.timeframe),
        window: ctx.window.clone(),
        benchmark: ctx.benchmark.clone(),
        execution: exec.clone(),
        parent_run_id: spec.parent_run_id.clone(),
        change_note: spec.change_note.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        created_by: spec.created_by.clone(),
        verdict: Verdict::Unreviewed,
        verdict_reason: String::new(),
        snooping_guard: SnoopingGuard {
            oos_window: if has_oos { ctx.window.out_of_sample.clone() } else { ctx.window.in_sample.clone() },
            oos_access_count,
            is_truly_unseen: has_oos && oos_access_count <= 1,
            compliance_warnings: warnings,
        },
        metrics,
        cost_sensitivity,
        yearly_returns,
        spec: spec.clone(),
        origin,
        hypothesis_id: None,
        actor: None,
        purpose: None,
        execution_assumptions: None,
        evidence_sha256: None,
        sweep_id: None,
        combo_index: None,
    };

    Ok(BacktestOutput {
        summary,
        execution_limitations,
        equity_curve: sim.equity_curve,
        trades: sim.trades,
        composite_signal: Vec::new(),
        realized_weights: sim.realized_weights,
    })
}

/// First and last panel index inside the run window.
pub fn window_range(panel: &MarketPanel, window: &RunWindow) -> Result<(usize, usize)> {
    let range = window_bar_indices(panel, window.start(), window.end())?;
    if range.start == panel.n_dates() {
        let last = panel.n_dates().checked_sub(1).map(|t| panel.bar_label(t)).unwrap_or_default();
        return Err(anyhow!("no data on or after {} (data ends {})", window.start(), last));
    }
    if range.len() < 2 {
        return Err(anyhow!("window {}..{} contains no trading days", window.start(), window.end()));
    }
    Ok((range.start, range.end - 1))
}

fn window_bar_indices(panel: &MarketPanel, start: &str, end: &str) -> Result<std::ops::Range<usize>> {
    let bounds = bar_window_bounds(start, end)?;
    Ok(panel.bars.partition_point(|&bar| bar < bounds.start)..panel.bars.partition_point(|&bar| bar < bounds.end))
}

fn window_bar_labels(panel: &MarketPanel, [start, end]: &[String; 2]) -> Result<[String; 2]> {
    let range = window_bar_indices(panel, start, end)?;
    if range.is_empty() {
        // Every bar label sorts after the empty upper bound.
        return Ok([String::new(), String::new()]);
    }
    Ok([panel.bar_label(range.start), panel.bar_label(range.end - 1)])
}

/// Metrics for a result that exists only as an equity series (no positions, so no trades or cost grid).
#[allow(clippy::too_many_arguments)]
pub fn run_from_equity(
    dates: &[String],
    equity: &[f64],
    bench_returns: &[f64],
    spec: &StrategySpec,
    ctx: &RunContext,
    universe_id: &str,
    source_id: &str,
    run_id: &str,
    warnings: Vec<String>,
    origin: RunOrigin,
) -> Result<BacktestOutput> {
    financing::validate_short_rebate(ctx.execution.short_rebate_rate_annual)?;
    let market = ctx.benchmark.split_once(':').map(|(m, _)| m).unwrap_or("US");
    let strategy = resolve_strategy(spec, ctx.execution.clone(), market, spec.timeframe.unwrap_or(Timeframe::D1))?;
    let annual_days = bars_per_year(market, Timeframe::D1);
    if dates.len() != equity.len() || dates.len() != bench_returns.len() || dates.len() < 2 {
        return Err(anyhow!("equity series needs at least 2 aligned points"));
    }
    let base = equity[0];
    let (mut peak, mut b_eq, mut b_peak) = (1.0_f64, 1.0_f64, 1.0_f64);
    let mut curve = Vec::with_capacity(dates.len());
    for (i, date) in dates.iter().enumerate() {
        let e = equity[i] / base;
        peak = peak.max(e);
        if i > 0 {
            b_eq *= 1.0 + bench_returns[i];
        }
        b_peak = b_peak.max(b_eq);
        curve.push(EquityPoint {
            date: date.clone(),
            equity: e,
            drawdown: e / peak - 1.0,
            benchmark_equity: b_eq,
            benchmark_drawdown: b_eq / b_peak - 1.0,
            daily_return: if i > 0 { equity[i] / equity[i - 1] - 1.0 } else { 0.0 },
            gross_exposure: 0.0,
            cash: None,
            margin_used: None,
            net_exposure: None,
        });
    }
    let w = &ctx.window;
    let has_oos = w.has_oos();
    let rf_annual = strategy.execution().cash_rate_annual;
    let is_m = compute_metrics(&curve, Some(&w.in_sample[0]), Some(&w.in_sample[1]), &[], false, annual_days, rf_annual);
    let oos_m = if has_oos {
        compute_metrics(&curve, Some(&w.out_of_sample[0]), Some(&w.out_of_sample[1]), &[], false, annual_days, rf_annual)
    } else {
        is_m.clone()
    };
    let bench_oos = if has_oos {
        compute_metrics(&curve, Some(&w.out_of_sample[0]), Some(&w.out_of_sample[1]), &[], true, annual_days, rf_annual)
    } else {
        compute_metrics(&curve, Some(&w.in_sample[0]), Some(&w.in_sample[1]), &[], true, annual_days, rf_annual)
    };
    let metrics = RunMetricsBundle {
        full: compute_metrics(&curve, None, None, &[], false, annual_days, rf_annual),
        in_sample: is_m,
        out_of_sample: oos_m,
        benchmark_full: compute_metrics(&curve, None, None, &[], true, annual_days, rf_annual),
        benchmark_oos: bench_oos,
    };
    let yearly_returns = compute_yearly_returns(&curve);
    let summary = BacktestRunSummary {
        run_id: run_id.to_string(),
        strategy_id: spec.id.clone(),
        strategy_name: spec.name.clone(),
        universe_id: universe_id.to_string(),
        source_id: source_id.to_string(),
        timeframe: None,
        window: w.clone(),
        benchmark: ctx.benchmark.clone(),
        execution: strategy.execution().clone(),
        parent_run_id: spec.parent_run_id.clone(),
        change_note: spec.change_note.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        created_by: spec.created_by.clone(),
        verdict: Verdict::Unreviewed,
        verdict_reason: String::new(),
        snooping_guard: SnoopingGuard {
            oos_window: if has_oos { w.out_of_sample.clone() } else { w.in_sample.clone() },
            oos_access_count: 0,
            is_truly_unseen: false,
            compliance_warnings: warnings,
        },
        metrics,
        cost_sensitivity: Vec::new(),
        yearly_returns,
        spec: spec.clone(),
        origin: Some(origin),
        hypothesis_id: None,
        actor: None,
        purpose: None,
        execution_assumptions: None,
        evidence_sha256: None,
        sweep_id: None,
        combo_index: None,
    };
    Ok(BacktestOutput {
        summary,
        execution_limitations: Vec::new(),
        equity_curve: curve,
        trades: Vec::new(),
        composite_signal: Vec::new(),
        realized_weights: Vec::new(),
    })
}

/// Reserve the gross allocation of positions with no executable quote.
/// An exit processed on this bar releases its allocation exactly once.
fn available_scale(panel:&MarketPanel,t:usize,held:&[f64],target:&[f64],rules:Option<&Boundaries>)->f64 {
    if panel.segments.items.is_empty() {return 1.0}
    let mut frozen=0.0;
    let mut requested=0.0;
    let mut gross=0.0;
    for (s,weight) in target.iter().enumerate(){
        let i=panel.idx(t,s);
        gross+=weight.abs();
        if rules.is_some_and(|r|t>=r.ends[s]) {continue}
        if !panel.close[i].is_finite()||panel.close[i]<=0.0||panel.volume[i]<=0.0 {
            frozen+=held[s].abs();
        }else{
            requested+=weight.abs();
        }
    }
    if frozen>0.0 && requested>0.0 {((gross-frozen)/requested).clamp(0.0,1.0)}else{1.0}
}

struct Boundaries {
    // First permanently missing bar per symbol, computed over the whole panel.
    ends: Vec<usize>,
    ratios: BTreeMap<(usize, usize), f64>,
    invalid: usize,
    rebate: f64,
}

impl Boundaries {
    fn exit_price(panel: &MarketPanel, t: usize, s: usize) -> (usize, f64, &'static str) {
        if let Some(d)=panel.segment(s).and_then(|seg|seg.dispute.as_ref()) && let Some(price)=d.price{
            let price_t=panel.bar_ends.partition_point(|&end|end<qb_data::segments::us_close(d.price_day)).min(t.saturating_sub(1));
            return (price_t,price,panel.segment(s).unwrap().exit.as_ref().unwrap().reason());
        }
        // Aggregation can retain a final old-owner close inside the exit week.
        let include = panel.timeframe==qb_schema::Timeframe::W1 && panel.segment(s).is_some_and(|seg|seg.exit.is_some());
        let price_t = (0..t+usize::from(include)).rev().find(|&i| {
            let close = panel.close[panel.idx(i, s)];
            close.is_finite() && close > 0.0
        }).expect("open position requires a historical price");
        let reason = panel.segment(s).and_then(|seg| seg.exit.as_ref())
            .filter(|exit| exit.trigger() <= panel.bar_ends[t])
            .map_or("data_end_liquidation", |exit| exit.reason());
        (price_t, panel.close[panel.idx(price_t, s)], reason)
    }

    fn new(panel: &MarketPanel, exec: &ExecutionConfig, range: (usize, usize)) -> Self {
        let ends = (0..panel.n_symbols()).map(|s| {
            if exec.boundary_rules >= Some(2) {
                return panel.segment(s).and_then(|seg| seg.exit.as_ref())
                    .map_or(usize::MAX, |exit| if panel.timeframe==qb_schema::Timeframe::H4 && exit.known_ms.is_some(){
                        panel.bars.partition_point(|&start|start<exit.trigger())
                    }else{panel.bar_ends.partition_point(|&end| end < qb_data::segments::us_close(exit.day))});
            }
            (0..panel.n_dates()).rev().find(|&t| panel.close[panel.idx(t, s)].is_finite())
                .map_or(usize::MAX, |t| t + 1)
        }).collect();
        let mut ratios = BTreeMap::new();
        let mut invalid = 0;
        if !panel.price_adjusted {
            for &(t, s, ratio) in &panel.split_adjustments {
                if !ratio.is_finite() || ratio <= 0.0 {
                    invalid += usize::from((range.0..=range.1).contains(&t));
                } else if ratio != 1.0 {
                    *ratios.entry((t, s)).or_insert(1.0) *= ratio;
                }
            }
        }
        let rebate = financing::daily_rate(exec.short_rebate_rate_annual.unwrap_or_default(), panel.effective_bars_per_year());
        Self { ends, ratios, invalid, rebate }
    }
}

struct SimResult {
    liquidated: usize,
    had_short: bool,
    equity_curve: Vec<EquityPoint>,
    trades: Vec<TradeRecord>,
    realized_weights: Vec<f64>,
    warnings: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct DecisionDiagnostics {
    missing_categories: usize,
    budget: BudgetWarnings,
    sizing: u8,
}

#[derive(Clone, Copy, Default)]
struct DecisionWarnings {
    missing_cells: usize,
    missing_bars: usize,
    target_vol_skipped: usize,
    net_unreachable: usize,
    sizing: u8,
}

impl DecisionWarnings {
    fn record(&mut self, diagnostics: DecisionDiagnostics) {
        self.missing_cells += diagnostics.missing_categories;
        self.missing_bars += usize::from(diagnostics.missing_categories > 0);
        self.target_vol_skipped += usize::from(diagnostics.budget.target_vol_skipped);
        self.net_unreachable += usize::from(diagnostics.budget.net_unreachable);
        self.sizing |= diagnostics.sizing;
    }

    fn append_to(self, warnings: &mut Vec<String>) {
        warnings.extend(SizingWarnings::from_flags(self.sizing).messages());
        if self.missing_cells > 0 {
            warnings.push(format!(
                "select.group_by skipped {} candidates with missing categories across {} decision bars",
                self.missing_cells, self.missing_bars,
            ));
        }
        if self.target_vol_skipped > 0 {
            warnings.push(format!(
                "budget.target_vol skipped on {} decision bars with insufficient complete returns or invalid volatility",
                self.target_vol_skipped,
            ));
        }
        if self.net_unreachable > 0 {
            warnings.push(format!(
                "budget net exposure bound could not be reached by reducing positions on {} decision bars",
                self.net_unreachable,
            ));
        }
    }
}

struct TargetBuilder<'a> {
    strategy: &'a ResolvedStrategy,
    sizing: SizingContext<'a>,
    filter_matrices: &'a [&'a [f64]],
    leg_budget: f64,
    effective_cap: f64,
}

impl TargetBuilder<'_> {
    fn size(
        &self,
        t: usize,
        picks: Option<&Picks>,
        target: &mut [f64],
        lifecycle: Option<&Lifecycle<'_>>,
    ) -> DecisionDiagnostics {
        let warnings = SizingWarnings::default();
        let sizing = SizingContext { warnings: Some(&warnings), ..self.sizing };
        let mut overflow = BTreeMap::new();
        if let Some(picks) = picks {
            for (sign, side) in [(1.0, &picks.long), (-1.0, &picks.short)] {
                // MatchLong assigns shorts second, preserving the legacy overlap overwrite.
                assign_weights(side, sign, self.leg_budget, self.effective_cap, sizing, t, target, &mut overflow);
            }
        } else if let Sizing::Fixed { weights } = sizing.sizing {
            assign_fixed_weights(weights, self.filter_matrices, sizing, t, target);
            if let Some(lifecycle) = lifecycle {
                for (s, weight) in target.iter_mut().enumerate() {
                    if lifecycle.blocks_entry(s) {
                        *weight = 0.0;
                    }
                }
            }
        }
        let budget = &self.strategy.budget;
        let unnormalized = sizing.sizing.is_unnormalized();
        let budget = if !self.strategy.is_from_v1 && (unnormalized || budget.has_additional_limits()) {
            let overflow_log_gross = if unnormalized { relative_weights(target, &overflow) } else { None };
            apply_limits(sizing.panel, t, budget, target, overflow_log_gross)
        } else {
            BudgetWarnings::default()
        };
        DecisionDiagnostics {
            missing_categories: picks.map_or(0, |picks| picks.missing_categories),
            budget,
            sizing: warnings.take(),
        }
    }
}

enum DynamicTargets<'a> {
    Lifecycle {
        composite: &'a [f64],
        builder: TargetBuilder<'a>,
    },
    Buffered {
        candidates: &'a [Vec<(usize, f64)>],
        builder: TargetBuilder<'a>,
    },
    Turnover {
        weights: &'a [f64],
        cap: f64,
    },
}

struct DynamicOrder {
    weights: Vec<f64>,
    retained: Option<Vec<bool>>,
}

impl DynamicTargets<'_> {
    fn order(
        &self,
        t: usize,
        drifted: &[f64],
        apply_turnover: bool,
        lifecycle: Option<&Lifecycle<'_>>,
    ) -> (DynamicOrder, DecisionDiagnostics) {
        let n = drifted.len();
        let (mut order, diagnostics, cap) = match self {
            Self::Lifecycle { composite, builder } => {
                let lifecycle = lifecycle.expect("lifecycle decisions require settled state");
                let panel = builder.sizing.panel;
                let picks = builder.strategy.select.as_ref().map(|select| {
                    let mut candidates = rank_candidates(panel, composite, builder.filter_matrices, t);
                    candidates.retain(|&(s, _)| !lifecycle.blocks_entry(s));
                    let codes = select.grouping.as_ref().map(|group| {
                        &panel.categorical_field(&group.field).unwrap().codes[t * n..(t + 1) * n]
                    });
                    select_sides(select, &candidates, codes, select.uses_buffer().then_some(drifted))
                });
                let mut weights = vec![0.0; n];
                let diagnostics = builder.size(t, picks.as_ref(), &mut weights, Some(lifecycle));
                (DynamicOrder { weights, retained: picks.and_then(|picks| picks.retained) },
                    diagnostics, builder.strategy.budget.max_turnover)
            }
            Self::Buffered { candidates, builder } => {
                let picks = select_sides(
                    builder.strategy.select.as_ref().expect("buffered targets require selection"),
                    &candidates[t],
                    None,
                    Some(drifted),
                );
                let mut weights = vec![0.0; n];
                let diagnostics = builder.size(t, Some(&picks), &mut weights, None);
                (DynamicOrder { weights, retained: picks.retained }, diagnostics, builder.strategy.budget.max_turnover)
            }
            Self::Turnover { weights, cap } => {
                (DynamicOrder { weights: weights[t * n..(t + 1) * n].to_vec(), retained: None },
                    DecisionDiagnostics::default(), Some(*cap))
            }
        };
        if apply_turnover {
            if let Some(lifecycle) = lifecycle {
                for (s, target) in order.weights.iter_mut().enumerate() {
                    *target = lifecycle.target_weight(s, *target, drifted[s]);
                }
            }
            if let Some(cap) = cap {
                cap_turnover(&mut order.weights, drifted, cap);
            }
        }
        (order, diagnostics)
    }
}

#[derive(Clone, Copy)]
enum SignalTargets<'a> {
    Precomputed(&'a [f64]),
    Callback(&'a dyn CallbackSource),
    Dynamic(&'a DynamicTargets<'a>),
    Observed {
        targets: &'a SignalTargets<'a>,
        diagnostics: &'a [DecisionDiagnostics],
        warnings: &'a Cell<DecisionWarnings>,
    },
}

impl<'a> SignalTargets<'a> {
    fn callback(self) -> Option<&'a dyn CallbackSource> {
        match self {
            Self::Callback(driver) => Some(driver),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum CallbackAction {
    Target(Vec<f64>),
    Orders(Vec<OrderSpec>),
}

struct CallbackDriver<'a> {
    live: Option<&'a mut dyn StrategyCallback>,
    next_bar: usize,
    next_start: usize,
    members: Vec<bool>,
    peak: Option<f64>,
    history: BTreeMap<usize, CallbackAction>,
    save_decisions: bool,
    strategy: &'a ResolvedStrategy,
    filters: &'a [&'a [f64]],
    warnings: DecisionWarnings,
}

trait CallbackSource {
    fn advance(
        &self, panel: &MarketPanel, t: usize, held: &[f64], nav: f64, cash: f64,
        positions: &mut dyn FnMut() -> BTreeMap<String, StrategyPosition>,
    ) -> Result<Option<CallbackAction>>;

    fn replay_decisions(&self, warnings: &mut Vec<String>);
}

impl CallbackSource for RefCell<CallbackDriver<'_>> {
    fn advance(
        &self, panel: &MarketPanel, t: usize, held: &[f64], nav: f64, cash: f64,
        positions: &mut dyn FnMut() -> BTreeMap<String, StrategyPosition>,
    ) -> Result<Option<CallbackAction>> {
        let mut driver = self.borrow_mut();
        driver.mark(nav);
        driver.due(t).then(|| driver.step(panel, t, held, nav, cash, positions)).transpose()
    }

    fn replay_decisions(&self, warnings: &mut Vec<String>) {
        let mut driver = self.borrow_mut();
        driver.live = None;
        driver.warnings.append_to(warnings);
    }
}

impl CallbackDriver<'_> {
    fn mark(&mut self, nav: f64) {
        self.peak = Some(self.peak.map_or(nav, |peak| peak.max(nav)));
    }

    fn due(&self, bar: usize) -> bool {
        if self.live.is_some() { bar == self.next_bar } else { self.history.contains_key(&bar) }
    }

    fn step(
        &mut self,
        panel: &MarketPanel,
        t: usize,
        held: &[f64],
        nav: f64,
        cash: f64,
        positions: impl FnOnce() -> BTreeMap<String, StrategyPosition>,
    ) -> Result<CallbackAction> {
        let action = if let Some(live) = &mut self.live {
            ensure!(nav.is_finite() && cash.is_finite(), "non-finite strategy portfolio state");
            let mut membership_added = Vec::new();
            let mut membership_removed = Vec::new();
            for (s, symbol) in panel.symbols.iter().enumerate() {
                let member = panel.is_member(t, s)
                    && self.filters.iter().all(|matrix| matrix[panel.idx(t, s)] > 0.0);
                match (self.members[s], member) {
                    (false, true) => membership_added.push(symbol.clone()),
                    (true, false) => membership_removed.push(symbol.clone()),
                    _ => {}
                }
                self.members[s] = member;
            }
            let decision = live.decide(StrategyBar {
                bar_index: t,
                bar_range: [self.next_start, t],
                positions: positions(),
                nav,
                cash,
                drawdown: self.peak.filter(|peak| *peak > 0.0).map_or(0.0, |peak| nav / peak - 1.0),
                gross: held.iter().map(|w| w.abs()).sum(),
                net: held.iter().sum(),
                membership_added,
                membership_removed,
            })?;
            let (action, wakeup) = match decision {
                StrategyDecision::TargetWeights { weights, reasons, next_wakeup_bars } => {
                    let mut target = vec![0.0; panel.n_symbols()];
                    for (symbol, weight) in weights {
                        let &s = panel.symbol_to_idx.get(&symbol)
                            .ok_or_else(|| anyhow!("unknown strategy symbol '{symbol}'"))?;
                        ensure!(weight.is_finite(), "strategy weight for '{symbol}' must be finite");
                        target[s] = weight;
                    }
                    ensure!(reasons.keys().all(|symbol| panel.symbol_to_idx.contains_key(symbol)), "unknown strategy reason symbol");
                    if self.strategy.spec.portfolio.budget.is_some() {
                        let overflow = relative_weights(&mut target, &BTreeMap::new());
                        let budget = apply_limits(panel, t, &self.strategy.budget, &mut target, overflow);
                        self.warnings.record(DecisionDiagnostics { budget, ..Default::default() });
                    }
                    ensure!(target.iter().map(|w| w.abs()).sum::<f64>().is_finite(), "strategy gross weight overflow");
                    (CallbackAction::Target(target), next_wakeup_bars)
                }
                StrategyDecision::Orders { mut orders, next_wakeup_bars } => {
                    ensure!(self.strategy.accounting == AccountingMode::Shares, "subprocess orders require execution.accounting=shares");
                    for order in &mut orders {
                        ensure!(order.symbol_idx < panel.n_symbols(), "unknown strategy order symbol");
                        order.reason = "subprocess".into();
                    }
                    (CallbackAction::Orders(orders), next_wakeup_bars)
                }
            };
            let wakeup = wakeup.unwrap_or(1);
            ensure!(wakeup > 0, "next_wakeup_bars must be at least 1");
            self.next_bar = t.saturating_add(wakeup);
            self.next_start = t + 1;
            if self.save_decisions {
                self.history.insert(t, action.clone());
            }
            action
        } else {
            self.history[&t].clone()
        };
        Ok(match action {
            CallbackAction::Target(mut target) => {
                if let Some(cap) = self.strategy.budget.max_turnover {
                    cap_turnover(&mut target, held, cap);
                }
                CallbackAction::Target(target)
            }
            orders => orders,
        })
    }
}

fn callback_position(
    t: usize, quantity: f64, weight: f64, mark: f64, basis: Option<(usize, f64)>,
) -> StrategyPosition {
    let (opened, avg_price) = basis.unwrap_or((t, mark));
    let unrealized = quantity.signum() * (mark / avg_price - 1.0);
    StrategyPosition {
        quantity, weight, avg_price, bars_held: t - opened,
        unrealized_return: unrealized.is_finite().then_some(unrealized),
    }
}

fn callback_failure(
    error: anyhow::Error,
    equity: &mut Vec<EquityPoint>,
    trades: &mut Vec<TradeRecord>,
    completed_trades: usize,
) -> anyhow::Error {
    trades.truncate(completed_trades);
    StrategyCallbackFailure { error, equity: std::mem::take(equity), trades: std::mem::take(trades) }.into()
}

struct RebalancePlan<'a> {
    scheduled: Option<&'a [bool]>,
    v2_reasons: bool,
    lag: usize,
    drift_trigger: Option<f64>,
    min_trade_weight: Option<f64>,
}

#[derive(Clone, Copy, Default)]
struct SettlementExpressions<'a> {
    v2_reasons: bool,
    rules: Option<&'a rule::RuleOrders<'a>>,
    overlay: Option<&'a Overlay<'a>>,
    lifecycle: Option<&'a LifecycleRules<'a>>,
    entry_atr: &'a [f64],
    track_portfolio: bool,
}

impl RebalancePlan<'_> {
    fn is_scheduled(&self, t: usize) -> bool {
        self.scheduled.is_none_or(|mask| mask[t])
    }

    fn trades(&self, desired: f64, held: f64) -> bool {
        let change = (desired - held).abs();
        change > orders::POSITION_TOLERANCE
            && (desired == 0.0 || self.min_trade_weight.is_none_or(|min| change >= min))
    }

    fn decides(&self, t: usize, held: &[f64], last_filled: Option<&[f64]>, no_pending: bool) -> bool {
        self.is_scheduled(t) || (no_pending && self.drift_trigger.zip(last_filled).is_some_and(|(threshold, target)| {
            held.iter().zip(target).any(|(&weight, &last)| (weight - last).abs() > threshold)
        }))
    }
}

struct PendingRebalance {
    decision_bar: usize,
    fill_bar: usize,
    dynamic: Option<DynamicOrder>,
    overlay_weights: Option<Vec<f64>>,
    overlay_adjustment: Option<OrderSource>,
    held_symbols: Option<Vec<bool>>,
}

impl PendingRebalance {
    fn from_callback(decision_bar: usize, fill_bar: usize, weights: Vec<f64>) -> Self {
        Self {
            decision_bar, fill_bar,
            dynamic: Some(DynamicOrder { weights, retained: None }),
            overlay_weights: None, overlay_adjustment: None, held_symbols: None,
        }
    }

    fn new(
        decision_bar: usize,
        fill_bar: usize,
        targets: SignalTargets<'_>,
        weights: &[f64],
    ) -> Self {
        Self::decision(decision_bar, fill_bar, targets, weights, true, None)
    }

    fn decision(
        decision_bar: usize,
        fill_bar: usize,
        targets: SignalTargets<'_>,
        weights: &[f64],
        apply_turnover: bool,
        lifecycle: Option<&Lifecycle<'_>>,
    ) -> Self {
        let (base, observer) = match targets {
            SignalTargets::Observed {
                targets,
                diagnostics,
                warnings,
            } => (*targets, Some((diagnostics, warnings))),
            _ => (targets, None),
        };
        let (dynamic, diagnostics) = if let SignalTargets::Dynamic(plan) = base {
            let (order, diagnostics) = plan.order(decision_bar, weights, apply_turnover, lifecycle);
            (Some(order), diagnostics)
        } else {
            (None, DecisionDiagnostics::default())
        };
        if let Some((precomputed, warnings)) = observer {
            let mut counts = warnings.get();
            counts.record(
                precomputed
                    .get(decision_bar)
                    .copied()
                    .unwrap_or(diagnostics),
            );
            warnings.set(counts);
        }
        Self {
            decision_bar,
            fill_bar,
            dynamic,
            overlay_weights: None,
            overlay_adjustment: None,
            held_symbols: lifecycle.filter(|_| apply_turnover).map(|life| {
                (0..weights.len()).map(|s| life.holds_target(s)).collect()
            }),
        }
    }

    fn holds(&self, s: usize) -> bool {
        self.held_symbols.as_ref().is_some_and(|mask| mask[s])
    }

    fn target<'a>(&'a self, targets: SignalTargets<'a>, n_symbols: usize) -> &'a [f64] {
        if let Some(weights) = &self.overlay_weights {
            return weights;
        }
        match targets {
            SignalTargets::Precomputed(weights) => {
                let start = self.decision_bar * n_symbols;
                &weights[start..start + n_symbols]
            }
            SignalTargets::Dynamic(_) | SignalTargets::Callback(_) => &self.dynamic.as_ref().unwrap().weights,
            SignalTargets::Observed { targets, .. } => self.target(*targets, n_symbols),
        }
    }
}

struct OverlayRebalance {
    exposure: f64,
    latest: Option<PendingRebalance>,
}

impl Default for OverlayRebalance {
    fn default() -> Self {
        Self { exposure: 1.0, latest: None }
    }
}

impl OverlayRebalance {
    #[allow(clippy::too_many_arguments)]
    fn decide(
        &mut self,
        t: usize,
        last_bar: usize,
        exposure: OverlayExposure,
        plan: &RebalancePlan<'_>,
        targets: SignalTargets<'_>,
        held: &[f64],
        last_filled: Option<&[f64]>,
        turnover_cap: Option<f64>,
        pending: &mut VecDeque<PendingRebalance>,
        lifecycle: Option<&Lifecycle<'_>>,
    ) {
        let changed = exposure.value != self.exposure;
        self.exposure = exposure.value;
        let Some(fill_bar) = t.checked_add(plan.lag).filter(|&fill| fill <= last_bar) else {
            return;
        };
        let regular = plan.decides(t, held, last_filled, pending.is_empty());
        if regular {
            self.latest = Some(PendingRebalance::decision(t, fill_bar, targets, held, false, lifecycle));
        }
        if (regular || changed) && let Some(latest) = &self.latest {
            let mut weights: Vec<_> = latest.target(targets, held.len()).iter()
                .map(|weight| weight * exposure.value).collect();
            if let Some(lifecycle) = lifecycle {
                for (s, weight) in weights.iter_mut().enumerate() {
                    *weight = lifecycle.target_weight(s, *weight, held[s]);
                }
            }
            if let Some(cap) = turnover_cap {
                cap_turnover(&mut weights, held, cap);
            }
            pending.push_back(PendingRebalance {
                decision_bar: t,
                fill_bar,
                dynamic: latest.dynamic.as_ref().and_then(|order| order.retained.clone()).map(|retained| {
                    DynamicOrder { weights: Vec::new(), retained: Some(retained) }
                }),
                overlay_weights: Some(weights),
                overlay_adjustment: changed.then_some(OrderSource::Overlay(exposure.rule)),
                held_symbols: lifecycle.map(|life| {
                    (0..held.len()).map(|s| life.holds_target(s)).collect()
                }),
            });
        }
    }
}

pub(crate) fn reason_code(reason: &str) -> &str {
    reason.split(':').next().unwrap_or(reason)
}

#[derive(Clone, Copy)]
enum OrderSource {
    RankEntry,
    RebalanceExit,
    BufferKeep,
    Drift,
    Budget,
    SelectEntry(OrderKind),
    SelectExit(OrderKind),
    ExitRule(usize, OrderKind),
    ScaleAdd(usize),
    ScaleReduce(usize),
    Overlay(Option<usize>),
    Liquidation,
}

impl OrderSource {
    fn trade_reason(self) -> String {
        use OrderKind::{Limit, Market, Stop};
        let (code, rule) = match self {
            Self::RankEntry => ("entry_rank", None),
            Self::RebalanceExit => ("rebalance_exit", None),
            Self::BufferKeep => ("buffer_keep", None),
            Self::Drift => ("drift", None),
            Self::Budget => ("budget", None),
            Self::SelectEntry(Market) => ("entry_rule", None),
            Self::SelectExit(Market) => ("rule_exit", None),
            Self::SelectEntry(Stop { .. }) | Self::SelectExit(Stop { .. }) => ("stop", None),
            Self::SelectEntry(Limit { .. }) | Self::SelectExit(Limit { .. }) => ("limit", None),
            Self::ExitRule(index, Market) => ("rule_exit", Some(index)),
            Self::ExitRule(index, Stop { .. }) => ("stop", Some(index)),
            Self::ExitRule(index, Limit { .. }) => ("limit", Some(index)),
            Self::ScaleAdd(index) => ("scale_add", Some(index)),
            Self::ScaleReduce(index) => ("scale_reduce", Some(index)),
            Self::Overlay(index) => ("overlay", index),
            Self::Liquidation => ("liquidation", None),
        };
        match rule {
            Some(index) => format!("{code}:{index}"),
            None => code.into(),
        }
    }
}

#[derive(Clone)]
enum TradeReason {
    Source(OrderSource),
    Legacy(String),
}

impl TradeReason {
    fn into_record_reason(self) -> String {
        match self {
            Self::Source(source) => source.trade_reason(),
            Self::Legacy(reason) => reason,
        }
    }
}

fn rebalance_reason(
    plan: &RebalancePlan<'_>,
    order: &PendingRebalance,
    reason_at: &dyn Fn(usize, usize) -> String,
    s: usize,
    w_old: f64,
    w_new: f64,
) -> TradeReason {
    let retained = order
        .dynamic
        .as_ref()
        .and_then(|order| order.retained.as_ref());
    if plan.v2_reasons {
        let source = if let Some(overlay) = order.overlay_adjustment {
            overlay
        } else if w_new == 0.0 {
            OrderSource::RebalanceExit
        } else if w_old == 0.0 || w_old.is_sign_positive() != w_new.is_sign_positive() {
            OrderSource::RankEntry
        } else if !plan.is_scheduled(order.decision_bar) {
            OrderSource::Drift
        } else if retained.is_some_and(|retained| retained[s]) {
            OrderSource::BufferKeep
        } else {
            OrderSource::Budget
        };
        return TradeReason::Source(source);
    }
    let reason = if order.overlay_adjustment.is_some() {
        "overlay".into()
    } else if let Some(retained) = retained {
        if w_old > 0.0 && w_new <= 0.0 {
            "rebalance_exit"
        } else if w_old <= 0.0 && w_new > 0.0 {
            "entry"
        } else if w_old < 0.0 && w_new >= 0.0 {
            "rebalance_exit"
        } else if w_old >= 0.0 && w_new < 0.0 {
            "entry"
        } else if retained[s] {
            "buffer_keep"
        } else {
            // An intervening fill may have opened this name after the decision bar.
            "rebalance"
        }
        .to_owned()
    } else {
        reason_at(order.decision_bar, s)
    };
    TradeReason::Legacy(reason)
}

fn open_price(panel: &MarketPanel, i: usize) -> f64 {
    let open = panel.open[i];
    if open.is_finite() && open > 0.0 { open } else { panel.close[i] }
}

fn vwap_price(panel: &MarketPanel, i: usize) -> Option<f64> {
    let positive = |price: &f64| price.is_finite() && *price > 0.0;
    // Native panels pad absent VWAP columns with close prices.
    if panel.has_vwap && !panel.is_vwap_filled(i) && let Some(&price) = panel.vwap.get(i).filter(|price| positive(price)) {
        return Some(price);
    }
    let close = panel.close.get(i).copied().filter(positive)?;
    let high = panel.high.get(i).copied().filter(positive);
    let low = panel.low.get(i).copied().filter(positive);
    match (high, low) {
        (Some(high), Some(low)) => {
            let sum = high + low + close;
            if sum.is_finite() {
                Some(sum / 3.0)
            } else {
                let max = high.max(low).max(close);
                Some(((high / max + low / max + close / max) / 3.0) * max)
            }
        }
        _ => Some(close),
    }
}

fn vwap_next_return(panel: &MarketPanel, t: usize, s: usize) -> Option<f64> {
    if t + 1 >= panel.n_dates() {
        return None;
    }
    let next = panel.idx(t + 1, s);
    let dividend = panel.dividend[next];
    let dividend = if dividend.is_finite() { dividend } else { 0.0 };
    let ret = (vwap_price(panel, next)? + dividend) / vwap_price(panel, panel.idx(t, s))? - 1.0;
    ret.is_finite().then_some(ret)
}

fn interval_return(panel: &MarketPanel, t: usize, s: usize, fill: &FillPrice, rules: Option<&Boundaries>) -> f64 {
    let i = panel.idx(t, s);
    if panel.timeframe==qb_schema::Timeframe::W1 && rules.is_some_and(|r|r.ends[s]==t+1)
        && panel.segment(s).is_some_and(|seg|seg.exit.is_some()) && panel.close[i].is_finite() {
        let start=match fill {
            FillPrice::NextOpen=>panel.open[i], FillPrice::NextClose=>panel.close[i],
            FillPrice::VwapNext=>vwap_price(panel,i).unwrap_or(f64::NAN),
        };
        let ratio=rules.and_then(|r|r.ratios.get(&(t+1,s))).copied().unwrap_or(1.);
        let dividend=panel.dividend[panel.idx(t+1,s)];
        return (Boundaries::exit_price(panel,t+1,s).1*ratio + if dividend.is_finite(){dividend}else{0.})/start-1.;
    }
    if let Some(&ratio) = rules.and_then(|r| r.ratios.get(&(t + 1, s))) {
        let next = panel.idx(t + 1, s);
        let price = |i| match fill {
            FillPrice::NextOpen => panel.open[i],
            FillPrice::NextClose => panel.close[i],
            FillPrice::VwapNext => vwap_price(panel, i).unwrap_or(f64::NAN),
        };
        let dividend = panel.dividend[next];
        return if price(i) > 0.0 {
            (price(next) * ratio + if dividend.is_finite() { dividend } else { 0.0 }) / price(i) - 1.0
        } else { f64::NAN };
    }
    match fill {
        FillPrice::NextOpen => panel.open_to_next_open_ret[i],
        FillPrice::NextClose => panel.close_to_next_close_ret[i],
        FillPrice::VwapNext => vwap_next_return(panel, t, s).unwrap_or(f64::NAN),
    }
}

fn benchmark_return(panel: &MarketPanel, t: usize, fill_price: &FillPrice, bench_idx: Option<usize>, rules: Option<&Boundaries>) -> f64 {
    if let Some(bi) = bench_idx {
        let bi = if panel.segment(bi).is_some() && !panel.close[panel.idx(t, bi)].is_finite() {
            (0..panel.n_symbols()).find(|&s| panel.display(s) == panel.display(bi)
                && panel.close[panel.idx(t, s)].is_finite()).unwrap_or(bi)
        } else { bi };
        let r = interval_return(panel, t, bi, fill_price, rules);
        if r.is_finite() { r } else { 0.0 }
    } else {
        let mut s_ret = 0.0;
        let mut cnt = 0usize;
        for s in 0..panel.n_symbols() {
            let fill = if matches!(fill_price, FillPrice::VwapNext) { fill_price } else { &FillPrice::NextOpen };
            let r = interval_return(panel, t, s, fill, rules);
            if r.is_finite() && panel.is_member(t, s) {
                s_ret += r;
                cnt += 1;
            }
        }
        if cnt > 0 { s_ret / cnt as f64 } else { 0.0 }
    }
}

/// Mark weights held after an intrabar fill through this bar's close.
fn weights_at_close(panel: &MarketPanel, t: usize, weights: &[f64], fill_price: &FillPrice) -> (Vec<f64>, f64) {
    let mut marked = Vec::with_capacity(weights.len());
    let mut portfolio_return = 0.0;
    for (s, &weight) in weights.iter().enumerate() {
        let i = panel.idx(t, s);
        let fill = match fill_price {
            FillPrice::NextOpen => open_price(panel, i),
            FillPrice::NextClose => panel.close[i],
            FillPrice::VwapNext => vwap_price(panel, i).unwrap_or(f64::NAN),
        };
        let price_ratio = panel.close[i] / fill;
        let value = if price_ratio.is_finite() && price_ratio > 0.0 { weight * price_ratio } else { weight };
        portfolio_return += value - weight;
        marked.push(value);
    }
    let nav = 1.0 + portfolio_return;
    if nav <= 1e-9 {
        return (weights.to_vec(), nav);
    }
    for weight in &mut marked {
        *weight /= nav;
    }
    (marked, nav)
}

#[allow(clippy::too_many_arguments)]
fn simulate_with_cost(
    rules: Option<&Boundaries>,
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
    overlay: Option<&Overlay<'_>>,
    turnover_cap: Option<f64>,
) -> Result<SimResult> {
    let t_len = panel.n_dates();
    let n_len = panel.n_symbols();
    let cost_rate = total_bps / 10_000.0;

    let mut equity = 1.0_f64;
    let mut peak = 1.0_f64;
    let mut bench_eq = 1.0_f64;
    let mut bench_peak = 1.0_f64;
    // Live portfolio weights entering bar `t` (drifted naturally by market moves on non-rebalance bars).
    let mut cur_w = vec![0.0_f64; n_len];
    let mut last_target = rebalance.drift_trigger.map(|_| vec![0.0; n_len]);
    let trade_epsilon = if rebalance.min_trade_weight.is_some() { 0.0 } else { 1e-4 };
    // Moving-average cost basis `(first_entry_bar_t, avg_entry_price)` per symbol.
    let mut basis: Vec<Option<(usize, f64)>> = vec![None; n_len];
    let mut realized_weights = if record_trades { vec![0.0_f64; t_len * n_len] } else { Vec::new() };

    let mut equity_curve = Vec::with_capacity(range.1.saturating_sub(range.0) + 1);
    let mut trades = Vec::new();
    let mut liquidated = 0;
    let mut had_short = false;
    let mut trade_seq = 0usize;
    let mut pending = VecDeque::new();
    let mut overlay_rebalance = OverlayRebalance::default();
    let mut portfolio = overlay.map(|_| PortfolioTracker::new(range.1 - range.0 + 1));
    let callback = signal_targets.callback();

    for t in range.0..=range.1 {
        if callback.is_some() || (t - range.0) % 256 == 0 {
            ensure!(!is_cancelled(), BacktestCancelled);
        }
        let completed_trades = trades.len();
        let mut turnover = 0.0;
        let mut gross = 0.0;
        // Preserve the existing buffered-selection snapshot for scheduled runs without drift.
        if callback.is_none() && overlay.is_none() && rebalance.drift_trigger.is_none()
            && let Some(decision_bar) = t.checked_sub(usize::from(rebalance.lag > 0))
            && decision_bar >= range.0
            && let Some(fill_bar) = decision_bar.checked_add(rebalance.lag)
            && fill_bar <= range.1
            && rebalance.is_scheduled(decision_bar)
        {
            pending.push_back(PendingRebalance::new(decision_bar, fill_bar, signal_targets, &cur_w));
        }
        let order = if pending.front().is_some_and(|order| order.fill_bar == t) {
            pending.pop_front()
        } else {
            None
        };
        let target = order.as_ref().map(|order| order.target(signal_targets, n_len));
        if let (Some(last), Some(target)) = (&mut last_target, target) {
            last.copy_from_slice(target);
        }

        // Revalue only on the first observable dispute bar. Posting the return to
        // the prior interval would rewrite a decision made before publication.
        let mut repricing=0.;
        if rules.is_some(){
            for (s,w) in cur_w.iter_mut().enumerate() {
                if *w==0. {continue}
                let Some(d)=panel.segment(s).and_then(|seg|seg.dispute.as_ref()) else {continue};
                let clock=qb_data::segments::us_close(d.day);
                if t==0 || panel.bar_ends[t]<clock || panel.bar_ends[t-1]>=clock {continue}
                let Some(price)=d.price else {continue};
                let i=panel.idx(t-1,s);
                let previous=match fill_price {
                    FillPrice::NextOpen=>panel.open[i],FillPrice::NextClose=>panel.close[i],
                    FillPrice::VwapNext=>vwap_price(panel,i).unwrap_or(f64::NAN)
                };
                if previous>0. {
                    let delta=*w*(price/previous-1.);
                    repricing+=delta;*w+=delta;
                }
            }
            if repricing!=0. && repricing> -1. {
                for w in &mut cur_w{*w/=1.+repricing;}
                equity*=1.+repricing;
            }
        }
        let scale = target.map_or(1.0, |row| available_scale(panel,t,&cur_w,row,rules));
        for s in 0..n_len {
            let w_old = cur_w[s];
            let ended = rules.is_some_and(|r| t >= r.ends[s]);
            if let Some(ratio) = rules.and_then(|r| r.ratios.get(&(t, s)))
                && let Some((_, price)) = &mut basis[s]
            {
                *price /= ratio;
            }
            let px = if ended && w_old != 0.0 {
                liquidated += 1;
                Boundaries::exit_price(panel, t, s).1
            } else {
                match fill_price {
                    FillPrice::NextOpen => open_price(panel, t * n_len + s),
                    FillPrice::NextClose => panel.close[t * n_len + s],
                    FillPrice::VwapNext => vwap_price(panel, t * n_len + s).unwrap_or(f64::NAN),
                }
            };
            let tradable = px.is_finite() && px > 0.0 && (ended || panel.segment(s).is_none()
                || (panel.volume[panel.idx(t,s)] > 0.0 && panel.close[panel.idx(t,s)] > 0.0));

            let w_new = if ended {
                0.0
            } else if let Some(target) = target {
                let desired = target[s] * scale;
                let delta = (desired - w_old).abs();
                let below_minimum = desired != 0.0 && rebalance.min_trade_weight.is_some_and(|min| delta < min);
                if below_minimum || (delta > trade_epsilon && !tradable) {
                    w_old
                } else {
                    desired
                }
            } else {
                // Non-rebalance bar: hold drifted weight with zero turnover.
                w_old
            };

            let dw = w_new - w_old;
            turnover += dw.abs();
            gross += w_new.abs();

            if record_trades && ((dw.abs() > trade_epsilon && tradable) || (ended && dw != 0.0)) {
                trade_seq += 1;
                let side = if dw > 0.0 { TradeSide::Buy } else { TradeSide::Sell };
                let (realized_pnl_pct, holding_days) = update_basis_on_trade(&mut basis[s], t, px, w_old, w_new, trade_epsilon);
                let reason = if ended {
                    Boundaries::exit_price(panel, t, s).2.into()
                } else {
                    order.as_ref().map(|order| {
                        rebalance_reason(rebalance, order, reason_at, s, w_old, w_new).into_record_reason()
                    }).unwrap_or_default()
                };
                trades.push(TradeRecord {
                    segment: panel.segment_fill(t, s, equity * dw.abs() * cost_rate, ended),
                    id: format!("tr_{:05}", trade_seq),
                    run_id: run_id.to_string(),
                    date: panel.fill_label(t,s,ended),
                    symbol: panel.display_at(t, s).into(),
                    side,
                    price: px,
                    weight_before: w_old,
                    weight_after: w_new,
                    weight_delta: dw,
                    realized_pnl_pct,
                    holding_days,
                    reason,
                    quantity: None,
                    partial: None,
                });
            }
            cur_w[s] = w_new;
            if record_trades {
                realized_weights[t * n_len + s] = w_new;
            }
        }

        if let Some(callback) = callback {
            let (close_weights, close_factor) = weights_at_close(panel, t, &cur_w, fill_price);
            let nav = equity * (close_factor - turnover * cost_rate);
            let cash = nav * (1.0 - close_weights.iter().sum::<f64>());
            let action = callback.advance(panel, t, &close_weights, nav, cash, &mut || {
                close_weights.iter().enumerate().filter_map(|(s, &weight)| {
                    if weight == 0.0 {
                        return None;
                    }
                    let basis = basis[s];
                    let close = panel.close[panel.idx(t, s)];
                    let mark = if close.is_finite() && close > 0.0 { close }
                        else { basis.map_or(1.0, |(_, avg)| avg) };
                    Some((panel.symbols[s].clone(), callback_position(t, weight * nav / mark, weight, mark, basis)))
                }).collect()
            }).map_err(|error| callback_failure(error, &mut equity_curve, &mut trades, completed_trades))?;
            if let Some(CallbackAction::Target(weights)) = action
                && let Some(fill_bar) = t.checked_add(rebalance.lag).filter(|&fill| fill <= range.1)
            {
                pending.push_back(PendingRebalance::from_callback(t, fill_bar, weights));
            }
        } else if let (Some(overlay), Some(portfolio)) = (overlay, &mut portfolio) {
            let (close_weights, close_factor) = weights_at_close(panel, t, &cur_w, fill_price);
            let nav = equity * (close_factor - turnover * cost_rate);
            portfolio.mark(nav, &close_weights);
            if nav > 0.0 {
                let state = SettledState { positions: &[], portfolio: Some(portfolio) };
                let exposure = overlay.exposure(t, n_len, &state, overlay_rebalance.exposure);
                overlay_rebalance.decide(
                    t, range.1, exposure, rebalance, signal_targets, &close_weights,
                    last_target.as_deref(), turnover_cap, &mut pending, None,
                );
            }
        } else if let (Some(threshold), Some(last_target)) = (rebalance.drift_trigger, &last_target)
            && let Some(fill_bar) = t.checked_add(rebalance.lag)
            && fill_bar <= range.1
        {
            let scheduled = rebalance.is_scheduled(t);
            if scheduled || pending.is_empty() {
                // The return interval below ends on t+1. Only prices known by t close may drive this decision.
                let marked = (!matches!(fill_price, FillPrice::NextClose)).then(|| weights_at_close(panel, t, &cur_w, fill_price).0);
                let close_weights = marked.as_deref().unwrap_or(&cur_w);
                if scheduled || close_weights.iter().zip(last_target).any(|(&held, &last)| (held - last).abs() > threshold) {
                    pending.push_back(PendingRebalance::new(t, fill_bar, signal_targets, close_weights));
                }
            }
        }

        // Daily portfolio return from holding `cur_w` across bar t -> t+1, plus risk-free interest on uninvested cash `(1 - sum w_s)`.
        let mut risky_ret = 0.0;
        let mut net_w = 0.0;
        let mut long = 0.0;
        let mut short = 0.0;
        for s in 0..n_len {
            let w = cur_w[s];
            net_w += w;
            long += w.max(0.0);
            short += (-w).max(0.0);
            if w.abs() > 1e-12 {
                let r = interval_return(panel, t, s, fill_price, rules);
                if r.is_finite() {
                    risky_ret += w * r;
                }
            }
        }
        had_short |= short > 0.0;
        let port_ret = if let Some(rules) = rules {
            risky_ret + (1.0 - long) * cash_daily_rate + short * rules.rebate
        } else {
            risky_ret + (1.0 - net_w) * cash_daily_rate
        };
        let net_ret = port_ret - turnover * cost_rate;
        equity *= 1.0 + net_ret;
        peak = peak.max(equity);
        let dd = equity / peak - 1.0;

        // Drift held weights naturally across bar t -> t+1: w_{t+1, s}^- = w_{t, s} * (1 + r_{t, s}) / (1 + port_ret)
        let denom = 1.0 + port_ret;
        if denom > 1e-9 {
            for s in 0..n_len {
                if cur_w[s].abs() > 1e-12 {
                    let r = interval_return(panel, t, s, fill_price, rules);
                    let r_eff = if r.is_finite() { r } else { 0.0 };
                    cur_w[s] = cur_w[s] * (1.0 + r_eff) / denom;
                } else {
                    cur_w[s] = 0.0;
                }
            }
        }

        let b_ret = benchmark_return(panel, t, fill_price, bench_idx, rules);
        bench_eq *= 1.0 + b_ret;
        bench_peak = bench_peak.max(bench_eq);
        let bench_dd = bench_eq / bench_peak - 1.0;

        equity_curve.push(EquityPoint {
            date: panel.bar_label(t),
            equity,
            drawdown: dd,
            benchmark_equity: bench_eq,
            benchmark_drawdown: bench_dd,
            daily_return: if repricing==0.{net_ret}else{repricing+(1.+repricing)*net_ret},
            gross_exposure: gross,
            cash: None,
            margin_used: None,
            net_exposure: rules.map(|_| net_w),
        });
    }

    Ok(SimResult {
        liquidated,
        had_short,
        equity_curve,
        trades,
        realized_weights,
        warnings: Vec::new(),
    })
}

/// Update moving-average cost basis on a trade and return `(realized_pnl_pct, holding_days)` whenever
/// existing exposure is partially reduced, closed, or flipped.
fn update_basis_on_trade(
    slot: &mut Option<(usize, f64)>,
    t: usize,
    px: f64,
    w_old: f64,
    w_new: f64,
    trade_epsilon: f64,
) -> (Option<f64>, Option<usize>) {
    let was_flat = w_old.abs() <= trade_epsilon;
    let now_flat = w_new.abs() <= trade_epsilon;

    if was_flat && !now_flat {
        *slot = Some((t, px));
        return (None, None);
    }
    if was_flat && now_flat {
        return (None, None);
    }

    let same_dir = w_old * w_new > 0.0;
    if same_dir && w_new.abs() > w_old.abs() {
        // Adding to an existing position: blend moving-average entry price.
        if let Some((ent_t, avg_px)) = *slot {
            let added = w_new.abs() - w_old.abs();
            let blended = (w_old.abs() * avg_px + added * px) / w_new.abs();
            *slot = Some((ent_t, blended));
        } else {
            *slot = Some((t, px));
        }
        return (None, None);
    }

    // Either closing to flat, trimming a partial position, or flipping direction: realize PnL on reduced leg.
    let realized = if let Some((ent_t, avg_px)) = *slot {
        let dir = if w_old > 0.0 { 1.0 } else { -1.0 };
        (Some(dir * (px / avg_px - 1.0)), Some(t.saturating_sub(ent_t)))
    } else {
        (None, None)
    };

    if now_flat {
        *slot = None;
    } else if !same_dir {
        // Flipped sign: remaining opposite leg starts fresh at current fill price.
        *slot = Some((t, px));
    }
    // Partial reduction (`same_dir && w_new.abs() < w_old.abs()`) keeps `(ent_t, avg_px)` for remaining shares.
    realized
}

fn compute_metrics(
    curve: &[EquityPoint],
    start: Option<&str>,
    end: Option<&str>,
    trades: &[TradeRecord],
    use_benchmark: bool,
    annual_days: f64,
    rf_annual: f64,
) -> PerformanceMetrics {
    // A return belongs to its ending bar. Include one prior NAV for the
    // first return and drawdown peak, keeping trades inside the original bounds.
    let first = start.map_or(0, |s| curve.partition_point(|p| p.date.as_str() < s));
    let after = end.map_or(curve.len(), |e| curve.partition_point(|p| p.date.as_str() <= e));
    let slice = curve.get(first.saturating_sub(1)..after).unwrap_or_default();

    if slice.len() < 2 {
        return PerformanceMetrics {
            total_return: 0.0,
            cagr: 0.0,
            annual_vol: 0.0,
            sharpe: 0.0,
            sortino: 0.0,
            max_dd: 0.0,
            calmar: 0.0,
            turnover_annual: 0.0,
            win_rate: 0.0,
            trade_count: 0,
        };
    }

    let eqs: Vec<f64> = slice
        .iter()
        .map(|p| if use_benchmark { p.benchmark_equity } else { p.equity })
        .collect();
    let rets: Vec<f64> = eqs
        .windows(2)
        .map(|w| if w[0] > 0.0 { w[1] / w[0] - 1.0 } else { 0.0 })
        .collect();

    // An account can already be insolvent at the start of a metric window.
    // Use its original normalized capital when there is no positive starting NAV.
    let account_below_water = !use_benchmark && slice[0].cash.is_some() && eqs[0] <= 0.0;
    let return_base = if account_below_water { 1.0 } else { eqs[0] };
    let total_return = eqs.last().unwrap() / return_base - 1.0;
    let ann = annual_days;
    let years = (rets.len() as f64 / ann).max(1.0 / ann);
    let cagr = (1.0 + total_return).max(1e-9).powf(1.0 / years) - 1.0;

    let rf_daily = if rf_annual.abs() > 1e-12 {
        (1.0 + rf_annual).max(1e-9).powf(1.0 / ann) - 1.0
    } else {
        0.0
    };
    let mean_ex_r = rets.iter().map(|&r| r - rf_daily).sum::<f64>() / rets.len() as f64;
    let mean_r = rets.iter().sum::<f64>() / rets.len() as f64;
    let var = rets.iter().map(|&r| (r - mean_r).powi(2)).sum::<f64>() / (rets.len() as f64 - 1.0).max(1.0);
    let annual_vol = var.sqrt() * ann.sqrt();
    let sharpe = if annual_vol > 1e-12 { (mean_ex_r * ann) / annual_vol } else { 0.0 };

    let down_var = rets
        .iter()
        .map(|&r| (r - rf_daily).min(0.0).powi(2))
        .sum::<f64>()
        / rets.len() as f64;
    let down_vol = down_var.sqrt() * ann.sqrt();
    let sortino = if down_vol > 1e-12 { (mean_ex_r * ann) / down_vol } else { 0.0 };

    let mut peak = return_base;
    let mut max_dd = 0.0_f64;
    for &e in &eqs {
        peak = peak.max(e);
        max_dd = max_dd.min(e / peak - 1.0);
    }
    let calmar = if max_dd.abs() > 1e-9 { cagr / max_dd.abs() } else { 0.0 };

    let sub_trades: Vec<&TradeRecord> = trades
        .iter()
        .filter(|tr| {
            let ok_s = start.map(|s| tr.date.as_str() >= s).unwrap_or(true);
            let ok_e = end.map(|e| tr.date.as_str() <= e).unwrap_or(true);
            ok_s && ok_e
        })
        .collect();
    let turnover_sum: f64 = sub_trades.iter().map(|t| t.weight_delta.abs()).sum();
    let turnover_annual = turnover_sum / years;
    let closed: Vec<f64> = sub_trades.iter().filter_map(|t| t.realized_pnl_pct).collect();
    let win_rate = if closed.is_empty() {
        0.0
    } else {
        closed.iter().filter(|&&p| p > 0.0).count() as f64 / closed.len() as f64
    };

    PerformanceMetrics {
        total_return,
        cagr,
        annual_vol,
        sharpe,
        sortino,
        max_dd,
        calmar,
        turnover_annual,
        win_rate,
        trade_count: sub_trades.len(),
    }
}

fn compute_yearly_returns(curve: &[EquityPoint]) -> Vec<YearlyReturnRow> {
    let mut by_year: BTreeMap<i32, Vec<&EquityPoint>> = BTreeMap::new();
    for p in curve {
        if let Ok(year) = p.date[0..4].parse::<i32>() {
            by_year.entry(year).or_default().push(p);
        }
    }
    let mut out = Vec::new();
    let mut previous_close = None;
    for (year, pts) in by_year {
        let end = *pts.last().unwrap();
        let anchor = previous_close.replace(end);
        if anchor.is_none() && pts.len() < 2 {
            continue;
        }
        let start = anchor.unwrap_or(pts[0]);
        let return_base = if start.cash.is_some() && start.equity <= 0.0 { 1.0 } else { start.equity };
        let s_ret = end.equity / return_base - 1.0;
        let b_ret = end.benchmark_equity / start.benchmark_equity - 1.0;
        let mut peak = return_base;
        let mut mdd = 0.0_f64;
        for p in &pts {
            peak = peak.max(p.equity);
            mdd = mdd.min(p.equity / peak - 1.0);
        }
        out.push(YearlyReturnRow {
            year,
            strategy_return: s_ret,
            benchmark_return: b_ret,
            excess_return: s_ret - b_ret,
            max_dd: mdd,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sizing::Sizing;
    use qb_schema::{
        BudgetSpec, Direction, ExecutionConfig, ExecutionOverrides, PortfolioConfig, RebalanceConfig,
        RebalanceSchedule, RunOriginKind, RunWindow, SelectionRule, SignalWeight, WeightingScheme,
    };
    use std::collections::HashMap;

    fn synthetic_panel(spike_after: bool) -> MarketPanel {
        let n_dates = 40;
        let symbols = vec!["US:AAA".to_string(), "US:BBB".to_string()];
        let bars: Vec<i64> = (0..n_dates)
            .map(|i| {
                let date = chrono::NaiveDate::from_ymd_opt(2024, 1 + i as u32 / 28, 1 + i as u32 % 28).unwrap();
                i64::from(date.to_epoch_days()) * 86_400_000
            })
            .collect();
        let n = 2;
        let total = n_dates * n;
        let mut open = vec![100.0; total];
        let mut close = vec![100.0; total];
        for t in 0..n_dates {
            let base_a = 100.0 + t as f64;
            let base_b = 100.0 + (t as f64) * 0.5;
            let extra = if spike_after && t >= 25 { 500.0 } else { 0.0 };
            open[t * n] = base_a + extra;
            close[t * n] = base_a + extra;
            open[t * n + 1] = base_b;
            close[t * n + 1] = base_b;
        }
        let mut ret = vec![f64::NAN; total];
        let mut o2o = vec![f64::NAN; total];
        let mut c2c = vec![f64::NAN; total];
        for s in 0..n {
            for t in 0..n_dates {
                if t > 0 {
                    ret[t * n + s] = close[t * n + s] / close[(t - 1) * n + s] - 1.0;
                }
                if t + 1 < n_dates {
                    o2o[t * n + s] = open[(t + 1) * n + s] / open[t * n + s] - 1.0;
                    c2c[t * n + s] = close[(t + 1) * n + s] / close[t * n + s] - 1.0;
                }
            }
        }
        MarketPanel {
            source_id: "syn".into(),
            source_name: "syn".into(),
            universe_id: "syn".into(),
            market: "US".into(),
            price_adjusted: true,
            has_dividends: false,
            has_vwap: true,
            vwap_filled: Vec::new(),
            quality_warnings: 0,
            segments: Default::default(),
            split_adjustments: Vec::new(),
            member: vec![true; total],
            bar_to_idx: bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect(),
            symbol_to_idx: symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect(),
            bar_ends: bars.iter().map(|&bar| qb_data::sessions::native_bar_end("US", Timeframe::D1, bar)).collect(),
            bars,
            timeframe: Timeframe::D1,
            bars_per_year_override: None,
            timezone: "UTC".into(),
            symbols,
            high: close.clone(),
            low: close.clone(),
            open,
            close: close.clone(),
            volume: vec![1000.0; total],
            vwap: close,
            dividend: vec![0.0; total],
            ret,
            open_to_next_open_ret: o2o,
            close_to_next_close_ret: c2c,
            adv20: vec![100000.0; total],
            extra: Default::default(),
            categorical: BTreeMap::new(),
        }
    }

    // Scalar metrics use 12 significant digits to absorb platform libm rounding.
    // Curves and trades retain round-trippable Debug output; matrices use raw bits.
    struct MatrixScalar(f64);

    impl std::fmt::Debug for MatrixScalar {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let value = if self.0 == 0.0 { 0.0 } else { self.0 };
            write!(f, "{value:.11e}")
        }
    }

    fn matrix_metrics(m: &qb_schema::PerformanceMetrics) -> ([MatrixScalar; 9], usize) {
        ([m.total_return, m.cagr, m.annual_vol, m.sharpe, m.sortino, m.max_dd,
          m.calmar, m.turnover_annual, m.win_rate].map(MatrixScalar), m.trade_count)
    }

    // The spec is compared separately and created_at is assigned by the clock.
    fn v1_matrix_fingerprint(output: &BacktestOutput) -> u128 {
        let s = &output.summary;
        let header = format!("{:?}", (
            &s.run_id, &s.strategy_id, &s.strategy_name, &s.universe_id, &s.source_id,
            &s.timeframe, &s.window, &s.benchmark, &s.parent_run_id, &s.change_note, &s.created_by,
        ));
        let execution = format!("{:?}", s.execution)
            .replace(", boundary_rules: None", "")
            .replace(", short_rebate_rate_annual: None", "")
            .replace(", accounting: None", "")
            .replace(", constraints: None", "");
        let metrics = &s.metrics;
        let metrics = [ &metrics.full, &metrics.in_sample, &metrics.out_of_sample,
            &metrics.benchmark_full, &metrics.benchmark_oos ].map(matrix_metrics);
        let costs: Vec<_> = s.cost_sensitivity.iter().map(|p| {
            [p.total_bps, p.full_cagr, p.full_sharpe, p.oos_cagr, p.oos_sharpe].map(MatrixScalar)
        }).collect();
        let yearly: Vec<_> = s.yearly_returns.iter().map(|p| {
            (p.year, [p.strategy_return, p.benchmark_return, p.excess_return, p.max_dd].map(MatrixScalar))
        }).collect();
        let result = format!("{:?}", (
            &s.verdict, &s.verdict_reason, &s.snooping_guard, metrics, costs,
            yearly, &s.origin, &output.equity_curve, &output.trades,
        ));
        header.bytes().chain(execution.bytes()).chain(result.bytes())
            .chain(output.composite_signal.iter().chain(&output.realized_weights)
                .flat_map(|value| value.to_bits().to_le_bytes()))
            .fold(0x6c62272e07bb014262b821756295c58d_u128, |hash, byte| {
                (hash ^ u128::from(byte)).wrapping_mul(0x0000000001000000000000000000013b)
            })
    }

    #[test]
    fn v1_matrix_scalar_precision_and_exact_records() {
        let a = 9.994804447108903_f64;
        let b = 9.994804447108905_f64;
        assert_eq!(a.to_bits() + 1, b.to_bits());
        assert_eq!(format!("{:?}", MatrixScalar(a)), format!("{:?}", MatrixScalar(b)));
        assert_ne!(format!("{:?}", MatrixScalar(a)), format!("{:?}", MatrixScalar(9.994804448_f64)));
        assert_eq!(format!("{:?}", MatrixScalar(-0.0)), format!("{:?}", MatrixScalar(0.0)));
        assert_ne!(format!("{:?}", MatrixScalar(f64::NAN)), format!("{:?}", MatrixScalar(f64::INFINITY)));
        assert_ne!(format!("{:?}", MatrixScalar(f64::INFINITY)), format!("{:?}", MatrixScalar(f64::NEG_INFINITY)));

        let panel = synthetic_panel(false);
        let mut ctx = full_panel_context(&panel);
        ctx.cost_sensitivity_bps = vec![0.0];
        let factors = flip_factor(&panel);
        let spec = spec_top1("precision");
        let mut output = run_backtest(&panel, &factors, &spec, &ctx, "precision", 1).unwrap();
        output.summary.cost_sensitivity[0].full_cagr = a;
        let original = v1_matrix_fingerprint(&output);
        output.summary.cost_sensitivity[0].full_cagr = b;
        assert_eq!(original, v1_matrix_fingerprint(&output));
        output.summary.cost_sensitivity[0].full_cagr = 9.994804448_f64;
        assert_ne!(original, v1_matrix_fingerprint(&output));
        output.summary.cost_sensitivity[0].full_cagr = a;
        let equity = output.equity_curve[0].equity;
        output.equity_curve[0].equity = f64::from_bits(equity.to_bits() + 1);
        assert_ne!(original, v1_matrix_fingerprint(&output));
        output.equity_curve[0].equity = equity;
        assert!(!output.trades.is_empty());
        let price = output.trades[0].price;
        output.trades[0].price = f64::from_bits(price.to_bits() + 1);
        assert_ne!(original, v1_matrix_fingerprint(&output));
        output.trades[0].price = price;
        let signal = output.composite_signal[0];
        output.composite_signal[0] = f64::from_bits(signal.to_bits() ^ 1);
        assert_ne!(original, v1_matrix_fingerprint(&output));
        output.composite_signal[0] = signal;
        let weight = output.realized_weights[0];
        output.realized_weights[0] = f64::from_bits(weight.to_bits() ^ 1);
        assert_ne!(original, v1_matrix_fingerprint(&output));
    }

    #[test]
    fn v1_strategy_upgrade_matrix() {
        const BASELINE: &str = "
            4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803
            aba90cef3f6c30dbd1247cbbbe41d67b 1a5bcebde8aa55d55902352edba061cf ef4a9ded52061b9e88312b5016711956
            7da36c0664bc0d5a975d84c2d33b7713 932b77e3af19ed9127aa21f43a903969 4143cbce75f8025a5bf3d2f824531919
            eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b
            1a5bcebde8aa55d55902352edba061cf ef4a9ded52061b9e88312b5016711956 7da36c0664bc0d5a975d84c2d33b7713
            932b77e3af19ed9127aa21f43a903969 4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e
            5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b 801976d46310e3c5eb87e6cd4bf4cef3
            6088662184b6f5fdb1dc6fced5df28d2 08287faccd76b30e54405fc28935b69d c02e90316b89c7f698b30bb60f27e8c3
            4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803
            aba90cef3f6c30dbd1247cbbbe41d67b 801976d46310e3c5eb87e6cd4bf4cef3 6088662184b6f5fdb1dc6fced5df28d2
            08287faccd76b30e54405fc28935b69d c02e90316b89c7f698b30bb60f27e8c3 4143cbce75f8025a5bf3d2f824531919
            eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b
            298179f7eba72c6f91280be749eaed2f b09b795523f15611cdb98f522ca3a590 6c7b67ed56a716b4ea0945695e8cb637
            9096b8e8c0ed88df18b92e72f73087e8 4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e
            5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b 298179f7eba72c6f91280be749eaed2f
            b09b795523f15611cdb98f522ca3a590 6c7b67ed56a716b4ea0945695e8cb637 9096b8e8c0ed88df18b92e72f73087e8
            3fe360014ae02eb7017bfea29379e901 27ef3c7cd726a82cf64f0fff7b9d0d17 be1da84d90d87036542cb322a1717868
            e21ab0d48e49a88035e03cd17a047434 3fe360014ae02eb7017bfea29379e901 27ef3c7cd726a82cf64f0fff7b9d0d17
            be1da84d90d87036542cb322a1717868 e21ab0d48e49a88035e03cd17a047434 3fe360014ae02eb7017bfea29379e901
            27ef3c7cd726a82cf64f0fff7b9d0d17 be1da84d90d87036542cb322a1717868 e21ab0d48e49a88035e03cd17a047434
            3fe360014ae02eb7017bfea29379e901 27ef3c7cd726a82cf64f0fff7b9d0d17 be1da84d90d87036542cb322a1717868
            e21ab0d48e49a88035e03cd17a047434 fabced431a57a2daff086cba6e0d1275 ef9eda98aad301566c983371de56ad6a
            d49672f66e4fb0b92677177e11bc8bc9 78a8034c01a0901a73a150e6c12b3806 7ffd0051c6c5e5991e5a7b6eb0f9f62d
            a6af7a3f6089cb2828da909cc5f337f0 010c4a452992ad509fa03dcb5528b6bf 0001c462b8e21180ecc9cdd933e031c9
            fabced431a57a2daff086cba6e0d1275 ef9eda98aad301566c983371de56ad6a d49672f66e4fb0b92677177e11bc8bc9
            78a8034c01a0901a73a150e6c12b3806 7ffd0051c6c5e5991e5a7b6eb0f9f62d a6af7a3f6089cb2828da909cc5f337f0
            010c4a452992ad509fa03dcb5528b6bf 0001c462b8e21180ecc9cdd933e031c9 b1ef45820c8acf64826678780faf890e
            d586d9c9e333ea42d2159ebc54ec90b7 d49672f66e4fb0b92677177e11bc8bc9 6dcab1568ff0636db30ef3d4df6c42cf
            202ba19f3209c471404333b12f6e1db9 6284df9b0bf5e92a97eae998a0379f44 196b033d784e66fba0688eb2f80492db
            1291de25ce4bc48839e6cac4ee54cbea b1ef45820c8acf64826678780faf890e d586d9c9e333ea42d2159ebc54ec90b7
            d49672f66e4fb0b92677177e11bc8bc9 6dcab1568ff0636db30ef3d4df6c42cf 202ba19f3209c471404333b12f6e1db9
            6284df9b0bf5e92a97eae998a0379f44 196b033d784e66fba0688eb2f80492db 1291de25ce4bc48839e6cac4ee54cbea
            4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803
            aba90cef3f6c30dbd1247cbbbe41d67b 1a5bcebde8aa55d55902352edba061cf ef4a9ded52061b9e88312b5016711956
            7da36c0664bc0d5a975d84c2d33b7713 932b77e3af19ed9127aa21f43a903969 4143cbce75f8025a5bf3d2f824531919
            eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b
            1a5bcebde8aa55d55902352edba061cf ef4a9ded52061b9e88312b5016711956 7da36c0664bc0d5a975d84c2d33b7713
            932b77e3af19ed9127aa21f43a903969 4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e
            5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b 801976d46310e3c5eb87e6cd4bf4cef3
            6088662184b6f5fdb1dc6fced5df28d2 08287faccd76b30e54405fc28935b69d c02e90316b89c7f698b30bb60f27e8c3
            4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803
            aba90cef3f6c30dbd1247cbbbe41d67b 801976d46310e3c5eb87e6cd4bf4cef3 6088662184b6f5fdb1dc6fced5df28d2
            08287faccd76b30e54405fc28935b69d c02e90316b89c7f698b30bb60f27e8c3 4143cbce75f8025a5bf3d2f824531919
            eedd3e51c57f271b8b1b0049d05db71e 5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b
            298179f7eba72c6f91280be749eaed2f b09b795523f15611cdb98f522ca3a590 6c7b67ed56a716b4ea0945695e8cb637
            9096b8e8c0ed88df18b92e72f73087e8 4143cbce75f8025a5bf3d2f824531919 eedd3e51c57f271b8b1b0049d05db71e
            5091c8e090429b903770ed47dfff7803 aba90cef3f6c30dbd1247cbbbe41d67b 298179f7eba72c6f91280be749eaed2f
            b09b795523f15611cdb98f522ca3a590 6c7b67ed56a716b4ea0945695e8cb637 9096b8e8c0ed88df18b92e72f73087e8
            0c7c82336c24ac56eddab73172610287 3a93621253d358dd9fc6a0239fa3cdac 9a34ec0b72bb9a18a1faefaecb0f7101
            9ef009a2329aff4aafb9a88c3e837f89 21efe491fef998a3e783f516bc47c163 650d19dd2e47dab54c31ff880e95f34d
            a9be80d759ad2a0bb15a0f3755a756b8 e28b7489e6105a76cd0d1bdb47078ab2 0c7c82336c24ac56eddab73172610287
            3a93621253d358dd9fc6a0239fa3cdac 9a34ec0b72bb9a18a1faefaecb0f7101 9ef009a2329aff4aafb9a88c3e837f89
            21efe491fef998a3e783f516bc47c163 650d19dd2e47dab54c31ff880e95f34d a9be80d759ad2a0bb15a0f3755a756b8
            e28b7489e6105a76cd0d1bdb47078ab2 0c7c82336c24ac56eddab73172610287 3a93621253d358dd9fc6a0239fa3cdac
            9a34ec0b72bb9a18a1faefaecb0f7101 9ef009a2329aff4aafb9a88c3e837f89 26a11c889a2abaf74185f5c91aff185e
            51c8c17a329a9c7d488687e7137b12ed 473bb40825f7c3e8f3b0f55e8bacbd63 9d448faac38bb200c7bd13e63931e5b0
            0c7c82336c24ac56eddab73172610287 3a93621253d358dd9fc6a0239fa3cdac 9a34ec0b72bb9a18a1faefaecb0f7101
            9ef009a2329aff4aafb9a88c3e837f89 26a11c889a2abaf74185f5c91aff185e 51c8c17a329a9c7d488687e7137b12ed
            473bb40825f7c3e8f3b0f55e8bacbd63 9d448faac38bb200c7bd13e63931e5b0 0c7c82336c24ac56eddab73172610287
            3a93621253d358dd9fc6a0239fa3cdac 9a34ec0b72bb9a18a1faefaecb0f7101 9ef009a2329aff4aafb9a88c3e837f89
            4d4b30faea1a6d3e625a3d11109c5127 054798c73f93e3ebaac2680f30f73562 da751d60a392180cb9df0bca9f204086
            db27bb5c9e2ae8171e73b5bdc8ab2918 0c7c82336c24ac56eddab73172610287 3a93621253d358dd9fc6a0239fa3cdac
            9a34ec0b72bb9a18a1faefaecb0f7101 9ef009a2329aff4aafb9a88c3e837f89 4d4b30faea1a6d3e625a3d11109c5127
            054798c73f93e3ebaac2680f30f73562 da751d60a392180cb9df0bca9f204086 db27bb5c9e2ae8171e73b5bdc8ab2918
            c5f81f9c4511b3a78d7e0a98fd249a1b b19a5ba36e4c21d9047ed9eae54a8068 10b0efc7a8bd53e055aa970194a7d7fd
            63672a7869d0e61cb06d8b08a5c10d40 bfb9b92b0c70b273f598a78492ecb0a3 221dd663ead774b5d0bfd911f1d0d0bb
            5281b155d18f21033814f891b44ce4a0 a1f718faf5d7cebed93c3b866a8927d0 ae2e1d20a437fb353bc58f3b24409432
            8f69c4964593d982a55a478d389ee932 902258c71cdfd7608d3a5927d88f047c c1e1e150e5bb545c263ae2ae0336fe28
            396ddf5f38b429be8d87e0012ee60554 276cc0930a6fb57aea0c80dbb953c05b 13903128d36f413d6e5c3e5aea4e8240
            eb843bfdb0761655afa703d3f084052d db4f3bbe4e32674533668c578d12d6a3 f5afcc83981154fc6674a31522057270
            c4a51eb604b2a53587ddea6cba57a65d 211309188ac7b0187bfe43600b1aab60 550115b479acf9ae7c310c32c5c2c481
            88432ca58cbabc724e6199957c6b7d1c b5f42381c89d8fc99b043ea2a34f7daa 95797a2ecfb8c3a0debe10431165f7dc
            ae2e1d20a437fb353bc58f3b24409432 8f69c4964593d982a55a478d389ee932 902258c71cdfd7608d3a5927d88f047c
            c1e1e150e5bb545c263ae2ae0336fe28 b9c119f6c1ebdc4770f3e8f17d6419ab 7a3b0233186b9d3cb3264d1d2e64a39e
            6cd3abe961df9225ed9da4cd64485a8b 3c4b407b4dfacb91e1ea236cc6a66525 7538de2406614ef2433fb4ddb5b7056e
            1626bce6de375edec7319fa7e6e662c2 aa48605fdef6b12f3678f4cbd9f919d4 9cdb915d8524bf92939724927e323ef4
            7efbaad730964c555b88d50b9f0d35a4 becbe2bcd1b49447729e67895e7beb4b 37c96d26ca5b7fab3e1ab7b15a222efa
            e9e965240216f9576b91634ce08b6d3b ae2e1d20a437fb353bc58f3b24409432 8f69c4964593d982a55a478d389ee932
            902258c71cdfd7608d3a5927d88f047c c1e1e150e5bb545c263ae2ae0336fe28 616061b35cea106b0d5b3e2966d4912e
            d0151a85de2f1e340f163378c9f1584d 1dd4d522008d8f8833df9513d0e0f435 3e45a6d2cbf21e616f58adc76390f22a
            5b237dda43a07a77658df1db8774c3f3 70dd69f932320682ba1370fe96e4508c c289124d68f78b49e4326c762447e943
            92b4a1d81e0c4c37a1029d0165ed2318 1f8a3272f43146c5df90c35ddaa1c07c fac98462a6582d76092df54d076e8a2a
            f457804948adb1d01e7cb1dd304e5f15 523d52b269cec8fa51da944a8067ea1f ae2e1d20a437fb353bc58f3b24409432
            8f69c4964593d982a55a478d389ee932 902258c71cdfd7608d3a5927d88f047c c1e1e150e5bb545c263ae2ae0336fe28
            682a1ae30ec0c6d2e47c809052285277 be65bc23d9a58bdd28566e5ef0c6f4d7 251f842c5ed2ad4328b9d16f731d749a
            fdedc3ba0cb8465b5265a197ef2668fa 7dad0b8bdfea06003b8825db0d755b52 8198d8a56beb487c1ba475268fbc9721
            7e0a5868f533680e7905a3ab30d4ed5f f3e12faaf8920e49d64cd07399844d54 09f7abcd6aec114e21abdb8b08514d11
            e6db7c732d2725760321ae2891be936c 04cfb0f7c6f606bd275f6880d6b4f07b d194ec1dd030480d2030753e9ebbefff
            01422272d30cb2c21c3f373949b17e06 da4e9f271fe6c8903c2d41d702bfd8d8 b7a768f00e1d5e7906e26936dd2161df
            8b4c6306290855dceb8881e19a107e6a df994f8a5bae4ba80eb7f7188c703dce 1dc8fc05eeede1cd941be99c3eef5193
            0bf95dc8e5f44644d00152e2904fc072 fca48acca3a2f24f350e402ad2c47bba 3299e59eb7130d7f1ff640e3f0dd01f4
            a8b4d970cea2222aec0769db31bb9269 f10cc1760461e1a50201bca4f3e28976 7f3ac0bbf00f5dbe189cc4f38f39254c
            e32f27d9ce68a3d791ef416f975e7bb8 2e5e11b48420d9e4cad40fdcc384e4cc 901d704f05f9be5192f2183b270f62b9
            a5b905fe5522221eba7bfcbcc87e5b74 9c0648f30e92c2658fa2b6e3cc232f1f a9566d26301a7994d00996603cb608ce
            b7a768f00e1d5e7906e26936dd2161df 32dda1e8d9e973bbb542664e059df643 50ffc0a88d6abc93535df9825373bbc1
            25721152c640e5c58489cbb0255cf6b9 c24474068d3055553393ef3364872370 b353cd99fa90f19c39c6b34249d83f99
            c5f81f9c4511b3a78d7e0a98fd249a1b b19a5ba36e4c21d9047ed9eae54a8068 10b0efc7a8bd53e055aa970194a7d7fd
            63672a7869d0e61cb06d8b08a5c10d40 bfb9b92b0c70b273f598a78492ecb0a3 221dd663ead774b5d0bfd911f1d0d0bb
            5281b155d18f21033814f891b44ce4a0 a1f718faf5d7cebed93c3b866a8927d0 ae2e1d20a437fb353bc58f3b24409432
            8f69c4964593d982a55a478d389ee932 902258c71cdfd7608d3a5927d88f047c c1e1e150e5bb545c263ae2ae0336fe28
            396ddf5f38b429be8d87e0012ee60554 276cc0930a6fb57aea0c80dbb953c05b 13903128d36f413d6e5c3e5aea4e8240
            eb843bfdb0761655afa703d3f084052d db4f3bbe4e32674533668c578d12d6a3 f5afcc83981154fc6674a31522057270
            c4a51eb604b2a53587ddea6cba57a65d 211309188ac7b0187bfe43600b1aab60 550115b479acf9ae7c310c32c5c2c481
            88432ca58cbabc724e6199957c6b7d1c b5f42381c89d8fc99b043ea2a34f7daa 95797a2ecfb8c3a0debe10431165f7dc
            ae2e1d20a437fb353bc58f3b24409432 8f69c4964593d982a55a478d389ee932 902258c71cdfd7608d3a5927d88f047c
            c1e1e150e5bb545c263ae2ae0336fe28 b9c119f6c1ebdc4770f3e8f17d6419ab 7a3b0233186b9d3cb3264d1d2e64a39e
            6cd3abe961df9225ed9da4cd64485a8b 3c4b407b4dfacb91e1ea236cc6a66525 7538de2406614ef2433fb4ddb5b7056e
            1626bce6de375edec7319fa7e6e662c2 aa48605fdef6b12f3678f4cbd9f919d4 9cdb915d8524bf92939724927e323ef4
            7efbaad730964c555b88d50b9f0d35a4 becbe2bcd1b49447729e67895e7beb4b 37c96d26ca5b7fab3e1ab7b15a222efa
            e9e965240216f9576b91634ce08b6d3b ae2e1d20a437fb353bc58f3b24409432 8f69c4964593d982a55a478d389ee932
            902258c71cdfd7608d3a5927d88f047c c1e1e150e5bb545c263ae2ae0336fe28 616061b35cea106b0d5b3e2966d4912e
            d0151a85de2f1e340f163378c9f1584d 1dd4d522008d8f8833df9513d0e0f435 3e45a6d2cbf21e616f58adc76390f22a
        ";
        let mut expected = BASELINE.split_ascii_whitespace();
        let dates: Vec<_> = (0..42)
            .map(|day| (chrono::NaiveDate::from_ymd_opt(2024, 1, 15).unwrap()
                + chrono::Days::new(day)).to_string())
            .collect();
        let symbols = (0..5).map(|s| format!("US:{s}")).collect();
        let prices: Vec<_> = (0..dates.len()).flat_map(|t| (0..5).map(move |s| {
            (100 + 13 * s + (t * (s + 3)) % 17 + t * s) as f64
        })).collect();
        let total = prices.len();
        let panel = MarketPanel::from_prices(
            dates, symbols, prices.clone(), prices, vec![0.0; total], vec![true; total],
        );
        // TopN selects four out of five names and the two lowest names are shorted.
        // Other decision bars reverse the ranks and move the buffer incumbents.
        let signals = (0..total).map(|i| ((i % 5 + i / 15) % 5) as f64 - 2.25).collect::<Vec<_>>();
        let factors = HashMap::from([("f".into(), signals)]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.boundary_rules = None;
        ctx.execution.short_rebate_rate_annual = None;
        ctx.window.in_sample = [panel.bar_label(21), panel.bar_label(30)];
        ctx.window.out_of_sample = [panel.bar_label(31), panel.bar_label(41)];
        ctx.benchmark = "US:0".into();
        ctx.cost_sensitivity_bps = vec![0.0, 5.0, 20.0];
        let mut spec = spec_top1("v1-matrix");
        let mut cases = 0;
        let mut rejected = 0;
        let mut overlap_checked = false;
        for direction in [Direction::LongOnly, Direction::LongShort] {
            for selection in [
                SelectionRule::TopN { n: 4 },
                SelectionRule::TopPct { pct: 0.9 },
                SelectionRule::Threshold { min_score: -1.25 },
                SelectionRule::TopNBuffer { entry_n: 2, keep_n: 4 },
            ] {
                for weighting in [WeightingScheme::Equal, WeightingScheme::InvVol20d, WeightingScheme::SignalProportional] {
                    for leverage in [false, true] {
                        for cap in [0.2, 1.0] {
                            for schedule in 0..4 {
                                let p = &mut spec.portfolio;
                                p.direction = Some(direction.clone());
                                p.selection = Some(selection.clone());
                                p.weighting = Some(weighting.clone());
                                p.allow_leverage = Some(leverage);
                                p.max_position_weight = cap;
                                p.rebalance = Some(match schedule {
                                    1 => RebalanceSchedule::WeeklyMon,
                                    2 => RebalanceSchedule::MonthlyFirst,
                                    _ => RebalanceSchedule::Daily,
                                });
                                p.rebalance_config = (schedule == 3)
                                    .then(|| structured_schedule(RebalanceTrigger::EveryNBars { n: 3 }));
                                cases += 1;
                                let output = run_backtest(&panel, &factors, &spec, &ctx, "v1-matrix", 1);
                                if matches!(direction, Direction::LongShort)
                                    && matches!(selection, SelectionRule::TopNBuffer { .. })
                                {
                                    assert_eq!(output.err().unwrap().to_string(), "top_n_buffer requires long_only direction");
                                    rejected += 1;
                                    continue;
                                }
                                let output = output.unwrap();
                                if matches!(direction, Direction::LongShort)
                                    && matches!(selection, SelectionRule::TopN { .. })
                                {
                                    let overlap = (0..5).find(|&s| factors["f"][21 * 5 + s] == -1.25).unwrap();
                                    assert!(output.realized_weights[22 * 5 + overlap] < 0.0);
                                    overlap_checked = true;
                                }
                                assert_eq!(format!("{:?}", output.summary.spec), format!("{spec:?}"));
                                assert!(output.summary.execution.accounting.is_none());
                                assert_eq!(
                                    v1_matrix_fingerprint(&output),
                                    u128::from_str_radix(expected.next().unwrap(), 16).unwrap(),
                                    "v1 matrix case {cases}: {spec:?}",
                                );
                            }
                        }
                    }
                }
            }
        }
        assert_eq!((cases, rejected, overlap_checked), (384, 48, true));
        assert!(expected.next().is_none());
    }

    #[test]
    fn v2_inv_vol_twenty_bars_matches_v1_bit_for_bit() {
        use qb_schema::{SelectSpec, SizingSpec};

        let panel = synthetic_panel(false);
        let mut ctx = full_panel_context(&panel);
        ctx.window.in_sample[0] = panel.bar_label(19);
        ctx.cost_sensitivity_bps = vec![0.0, 7.0, 20.0];
        let factors = flip_factor(&panel);
        let mut v1 = spec_top1("inv-vol");
        v1.portfolio.selection = Some(SelectionRule::TopN { n: 2 });
        v1.portfolio.weighting = Some(WeightingScheme::InvVol20d);
        let mut v2 = v1.clone();
        v2.spec_version = Some(2);
        v2.portfolio.select = Some(SelectSpec::Rank {
            long: v2.portfolio.selection.take(), short: None, group_by: None, per_group_n: None,
        });
        v2.portfolio.sizing = Some(SizingSpec::InvVol { window: "20".into() });
        v2.portfolio.direction = None;
        v2.portfolio.weighting = None;
        v2.portfolio.rebalance = None;
        v2.portfolio.allow_leverage = None;
        ctx.execution.accounting = Some(AccountingMode::Weights);

        let legacy = run_backtest(&panel, &factors, &v1, &ctx, "inv-vol", 0).unwrap();
        let mut current = run_backtest(&panel, &factors, &v2, &ctx, "inv-vol", 0).unwrap();
        for (trade, legacy_trade) in current.trades.iter_mut().zip(&legacy.trades) {
            let expected = if trade.weight_after == 0.0 {
                "rebalance_exit"
            } else if trade.weight_before == 0.0 {
                "entry_rank"
            } else {
                "budget"
            };
            assert_eq!(trade.reason, expected);
            // Compare the full execution fingerprint after checking the v2 display field.
            trade.reason.clone_from(&legacy_trade.reason);
        }
        assert_eq!(v1_matrix_fingerprint(&legacy), v1_matrix_fingerprint(&current));
        let non_equal = &current.realized_weights[20 * 2..21 * 2];
        assert!(non_equal.iter().all(|weight| *weight > 0.0) && non_equal[0] != non_equal[1]);
    }

    fn v2_sizing(sizing: qb_schema::SizingSpec, long: Option<SelectionRule>) -> StrategySpec {
        let mut spec = spec_top1("sizing");
        spec.spec_version = Some(2);
        spec.portfolio.direction = None;
        spec.portfolio.selection = None;
        spec.portfolio.weighting = None;
        spec.portfolio.rebalance = None;
        spec.portfolio.allow_leverage = None;
        spec.portfolio.select = long.map(|rule| qb_schema::SelectSpec::Rank { long: Some(rule), short: None, group_by: None, per_group_n: None });
        spec.portfolio.sizing = Some(sizing);
        if spec.portfolio.select.is_none() {
            spec.signals.clear();
        }
        spec
    }

    #[test]
    fn sizing_diagonal_risk_parity_matches_inv_vol_bit_for_bit() {
        use qb_schema::{CovarianceMethod, SizingSpec};

        let panel = synthetic_panel(false);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let factors = flip_factor(&panel);
        for window in ["9", "20"] {
            let mut spec = v2_sizing(SizingSpec::InvVol { window: window.into() }, Some(SelectionRule::TopN { n: 2 }));
            let inv = run_backtest(&panel, &factors, &spec, &ctx, "sizing", 0).unwrap();
            spec.portfolio.sizing = Some(SizingSpec::RiskParity { window: window.into(), cov: CovarianceMethod::Diag });
            let diag = run_backtest(&panel, &factors, &spec, &ctx, "sizing", 0).unwrap();
            assert_eq!(v1_matrix_fingerprint(&inv), v1_matrix_fingerprint(&diag));
        }
    }

    #[test]
    fn sizing_fixed_allows_cash_and_applies_membership_price_and_filters() {
        use qb_schema::SizingSpec;

        let mut panel = panel_from_prices(&[[100.0; 2]; 5]);
        panel.member[4] = false;
        panel.close[5] = f64::NAN;
        let mut filter = vec![1.0; 10];
        filter[6] = 0.0;
        filter[7] = f64::INFINITY;
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.execution.accounting = Some(AccountingMode::Weights);
        ctx.execution.fill_price = FillPrice::NextOpen;
        ctx.cost_sensitivity_bps = vec![0.0, 10.0, 20.0];
        for weights in [[0.6, 0.4], [0.4, 0.2]] {
            let mut spec = v2_sizing(SizingSpec::Fixed {
                weights: panel.symbols.iter().cloned().zip(weights).collect(),
            }, None);
            spec.portfolio.filters.push("filter".into());
            let factors = HashMap::<String, Vec<f64>>::new();
            let out = run_backtest_with_filters(&panel, &factors, &[&filter], &spec, &ctx, "fixed", 0, &|| false).unwrap();
            assert!(out.composite_signal.iter().all(|value| value.is_nan()));
            assert_eq!(&out.realized_weights[2..6], &weights.repeat(2));
            assert_eq!(&out.realized_weights[6..], &[0.0; 4]);
            assert_eq!(out.summary.cost_sensitivity.len(), 3);
            assert_eq!(out.summary.snooping_guard.compliance_warnings, ["fixed sizing left cash for ineligible assets"]);
        }
    }

    #[test]
    fn sizing_fixed_supports_calendar_and_drift_orders() {
        use qb_schema::SizingSpec;

        let panel = panel_from_prices(&[[100.0, 100.0], [100.0, 100.0], [200.0, 100.0], [200.0, 100.0], [200.0, 100.0]]);
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.execution.accounting = Some(AccountingMode::Weights);
        ctx.execution.fill_price = FillPrice::NextClose;
        let mut spec = v2_sizing(SizingSpec::Fixed {
            weights: BTreeMap::from([("US:A".into(), 0.4), ("US:B".into(), 0.2)]),
        }, None);
        spec.portfolio.rebalance_config = Some(structured_schedule(RebalanceTrigger::Calendar {
            period: CalendarPeriod::Month, nth_bar: 1,
        }));
        let factors = HashMap::<String, Vec<f64>>::new();
        let scheduled = run_backtest(&panel, &factors, &spec, &ctx, "fixed", 0).unwrap();
        assert!(scheduled.trades.iter().all(|trade| trade.date == panel.bar_label(1)));
        assert!(scheduled.realized_weights[6] > 0.4);

        spec.portfolio.rebalance_config.as_mut().unwrap().drift_trigger = Some(0.1);
        let drifted = run_backtest(&panel, &factors, &spec, &ctx, "fixed", 0).unwrap();
        assert_eq!(&drifted.realized_weights[6..8], &[0.4, 0.2]);
        assert!(drifted.trades.iter().any(|trade| trade.date == panel.bar_label(3)));
    }

    #[test]
    fn sizing_fixed_computes_optional_signals_and_rejects_missing_panel_symbols() {
        use qb_schema::SizingSpec;

        let panel = panel_from_prices(&[[100.0; 2]; 3]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let mut spec = v2_sizing(SizingSpec::Fixed {
            weights: BTreeMap::from([("US:A".into(), 0.4)]),
        }, None);
        spec.signals = vec![SignalWeight { factor_id: "f".into(), weight: 1.0 }];
        let factors = HashMap::from([("f".into(), vec![2.0; 6])]);
        let out = run_backtest(&panel, &factors, &spec, &ctx, "fixed", 0).unwrap();
        assert_eq!(out.composite_signal, vec![2.0; 6]);
        spec.portfolio.sizing = Some(SizingSpec::Fixed {
            weights: BTreeMap::from([("US:ABSENT".into(), 0.4)]),
        });
        let error = run_backtest(&panel, &factors, &spec, &ctx, "fixed", 0).err().unwrap();
        assert!(error.to_string().contains("US:ABSENT' is absent from the market panel"));
    }

    #[test]
    fn sizing_rejects_nonfinite_parameters_from_rust_callers() {
        use qb_schema::SizingSpec;

        for (sizing, field) in [
            (SizingSpec::VolTarget { annual: f64::NAN, window: "20".into() }, "annual"),
            (SizingSpec::AtrRisk { risk_per_trade: f64::INFINITY, stop_atr: 2.0, atr_window: "20".into() }, "risk_per_trade"),
            (SizingSpec::AtrRisk { risk_per_trade: 0.01, stop_atr: f64::NAN, atr_window: "20".into() }, "stop_atr"),
            (SizingSpec::Fixed { weights: BTreeMap::from([("US:A".into(), f64::NEG_INFINITY)]) }, "weights"),
        ] {
            let selection = (!matches!(sizing, SizingSpec::Fixed { .. })).then_some(SelectionRule::TopN { n: 1 });
            let spec = v2_sizing(sizing, selection);
            let error = resolve_strategy(&spec, ExecutionConfig::preset("US"), "US", Timeframe::D1).unwrap_err();
            assert!(error.to_string().starts_with(&format!("portfolio.sizing.{field}")), "{error}");
        }
    }

    #[test]
    fn sizing_new_ranked_rules_work_with_top_n_buffer_and_cost_grid() {
        use qb_schema::{CovarianceMethod, SizingSpec};

        let mut panel = panel_from_prices(&[[100.0; 3]; 20]);
        panel.high.fill(102.0);
        panel.low.fill(98.0);
        for (t, row) in panel.ret.chunks_exact_mut(3).enumerate() {
            row.copy_from_slice(&[
                (t % 3) as f64 * 0.01, (t % 5) as f64 * 0.01, (t % 2) as f64 * 0.01,
            ]);
        }
        let factors = HashMap::from([("f".into(), [3.0, 2.0, 1.0].repeat(20))]);
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.execution.accounting = Some(AccountingMode::Weights);
        ctx.cost_sensitivity_bps = vec![0.0, 10.0, 20.0];
        for (sizing, message, full_budget) in [
            (SizingSpec::RiskParity { window: "12".into(), cov: CovarianceMethod::Full },
                "risk_parity full fell back to diag: too few complete return rows", true),
            (SizingSpec::VolTarget { annual: 0.03, window: "3".into() },
                "vol_target left cash for assets with invalid volatility", false),
            (SizingSpec::AtrRisk { risk_per_trade: 0.01, atr_window: "3".into(), stop_atr: 2.0 },
                "atr_risk left cash for assets with invalid ATR or close", false),
        ] {
            let mut spec = v2_sizing(sizing, Some(SelectionRule::TopNBuffer { entry_n: 2, keep_n: 3 }));
            let out = run_backtest(&panel, &factors, &spec, &ctx, "sizing", 0).unwrap();
            assert!(out.trades.iter().any(|trade| trade.reason == "entry_rank"));
            assert_eq!(out.summary.cost_sensitivity.len(), 3);
            assert_eq!(out.summary.snooping_guard.compliance_warnings, [message]);
            let weights = &out.realized_weights[57..60];
            assert!(weights[0] > 0.0 && weights[1] > 0.0 && weights[2] == 0.0);
            assert_eq!((weights.iter().sum::<f64>() - 1.0).abs() < 1e-12, full_budget);
            if !full_budget {
                spec.portfolio.budget = Some(BudgetSpec { gross_max: Some(0.05), max_position_weight: Some(0.02), ..BudgetSpec::default() });
                let capped = run_backtest(&panel, &factors, &spec, &ctx, "sizing", 0).unwrap();
                let weights = &capped.realized_weights[57..60];
                assert!(weights[..2].iter().all(|w| *w > 0.0 && *w <= 0.02));
                assert!(weights.iter().sum::<f64>() < 0.05);
            }
        }
    }

    #[test]
    fn sizing_cost_grid_cannot_report_buffered_warnings() {
        let panel = panel_from_prices(&[[100.0; 2]]);
        let spec = v2_sizing(qb_schema::SizingSpec::VolTarget { annual: 0.1, window: "20".into() },
            Some(SelectionRule::TopNBuffer { entry_n: 1, keep_n: 2 }));
        let strategy = resolve_strategy(&spec, ExecutionConfig::preset("US"), "US", Timeframe::D1).unwrap();
        let plan = DynamicTargets::Buffered {
            candidates: &[vec![(0, 2.0), (1, 1.0)]],
            builder: TargetBuilder {
                strategy: &strategy,
                sizing: SizingContext {
                    panel: &panel, sizing: &strategy.sizing, volatility: &[1.0, f64::NAN], atr: &[], warnings: None,
                },
                filter_matrices: &[], leg_budget: 1.0, effective_cap: 1.0,
            },
        };
        let warnings = Cell::new(DecisionWarnings::default());
        let targets = SignalTargets::Dynamic(&plan);
        let observed = SignalTargets::Observed { targets: &targets, diagnostics: &[], warnings: &warnings };
        // Different holdings can select different assets in the grid.
        PendingRebalance::new(0, 1, observed, &[0.1, 0.0]);
        let grid = PendingRebalance::new(0, 1, targets, &[0.0, 0.1]);
        assert_eq!(grid.target(targets, 2), &[0.0, 0.0]);
        let mut messages = Vec::new();
        warnings.get().append_to(&mut messages);
        assert!(messages.is_empty());
        PendingRebalance::new(0, 1, observed, &[0.0, 0.1]);
        warnings.get().append_to(&mut messages);
        assert_eq!(messages, ["vol_target left cash for assets with invalid volatility"]);
    }

    #[test]
    fn sizing_fixed_respects_default_gross_and_preserves_cash_below_it() {
        use qb_schema::SizingSpec;

        let panel = panel_from_prices(&[[100.0; 2]; 3]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let factors = HashMap::<String, Vec<f64>>::new();
        for (weights, cap, expected) in [
            ([0.8, 0.5], None, [0.8 / 1.3, 0.5 / 1.3]),
            ([0.4, 0.2], None, [0.4, 0.2]),
            ([0.8, 0.5], Some(0.55), [0.55, 0.5 / 1.3]),
        ] {
            let mut spec = v2_sizing(SizingSpec::Fixed {
                weights: panel.symbols.iter().cloned().zip(weights).collect(),
            }, None);
            spec.portfolio.budget = cap.map(|cap| BudgetSpec {
                max_position_weight: Some(cap), ..BudgetSpec::default()
            });
            let out = run_backtest(&panel, &factors, &spec, &ctx, "fixed-gross", 0).unwrap();
            for (actual, expected) in out.realized_weights[2..4].iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
            }
        }
    }

    #[test]
    fn sizing_fixed_composes_net_group_and_dynamic_turnover_limits() {
        use qb_schema::SizingSpec;

        let mut panel = panel_from_prices(&[[100.0; 3]; 5]);
        panel.categorical.insert("sector".into(), qb_data::CategoricalColumn {
            dict: vec!["one".into(), "two".into()],
            codes: [0, 0, 1].repeat(5),
        });
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.execution.accounting = Some(AccountingMode::Weights);
        ctx.cost_sensitivity_bps = vec![0.0, 20.0, 100.0];
        let mut spec = v2_sizing(SizingSpec::Fixed {
            weights: BTreeMap::from([("US:A".into(), 0.6), ("US:B".into(), 0.3), ("US:C".into(), -0.2)]),
        }, None);
        spec.portfolio.budget = Some(BudgetSpec {
            gross_max: Some(2.0),
            net_min: Some(-0.1),
            net_max: Some(0.4),
            max_group_weight: Some(BTreeMap::from([("sector".into(), 0.3)])),
            max_turnover: Some(0.25),
            ..BudgetSpec::default()
        });
        let factors = HashMap::<String, Vec<f64>>::new();
        let out = run_backtest(&panel, &factors, &spec, &ctx, "fixed-budget", 0).unwrap();
        // Net cap reduces the longs to 0.6. Sector then cuts them to 0.3.
        // The first two decision bars move 0.25 each toward [0.2, 0.1, -0.2].
        for (actual, expected) in out.realized_weights[3..9].iter()
            .zip([0.1, 0.05, -0.1, 0.2, 0.1, -0.2])
        {
            assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
        }
        assert_eq!(out.summary.cost_sensitivity.len(), 3);
        assert!(out.summary.snooping_guard.compliance_warnings.is_empty());

        spec.portfolio.budget = Some(BudgetSpec { net_min: Some(0.0), ..BudgetSpec::default() });
        spec.portfolio.sizing = Some(SizingSpec::Fixed {
            weights: BTreeMap::from([("US:A".into(), 0.2), ("US:B".into(), -0.6)]),
        });
        let out = run_backtest(&panel, &factors, &spec, &ctx, "fixed-net-min", 0).unwrap();
        assert_eq!(&out.realized_weights[3..6], &[0.2, -0.2, 0.0]);
    }

    #[test]
    fn sizing_atr_risk_applies_portfolio_target_vol_before_gross_and_position_caps() {
        use qb_schema::{SizingSpec, TargetVolSpec};

        let mut panel = panel_from_prices(&[[100.0; 2]; 12]);
        for (t, row) in panel.ret.chunks_exact_mut(2).enumerate() {
            let sign = if t % 2 == 0 { 1.0 } else { -1.0 };
            row.copy_from_slice(&[sign * 0.02, sign * 0.01]);
        }
        for (high, low) in panel.high.chunks_exact_mut(2).zip(panel.low.chunks_exact_mut(2)) {
            high.copy_from_slice(&[102.0, 104.0]);
            low.copy_from_slice(&[98.0, 96.0]);
        }
        panel.bars_per_year_override = Some(100.0);
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.window.in_sample[0] = panel.bar_label(9);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let factors = HashMap::from([("f".into(), [2.0, 1.0].repeat(12))]);
        let mut spec = v2_sizing(
            SizingSpec::AtrRisk { risk_per_trade: 0.08, atr_window: "3".into(), stop_atr: 2.0 },
            Some(SelectionRule::TopN { n: 2 }),
        );
        spec.portfolio.budget = Some(BudgetSpec {
            gross_max: Some(0.9), max_position_weight: Some(0.45),
            target_vol: Some(TargetVolSpec {
                annual: 0.8 * 0.025 * (1000.0_f64 / 9.0).sqrt(),
                window: "10".into(), max_leverage: 0.9,
            }),
            ..BudgetSpec::default()
        });
        let out = run_backtest(&panel, &factors, &spec, &ctx, "atr-budget", 0).unwrap();
        // [1.0, 0.5] -> [0.8, 0.4] -> [0.6, 0.3] -> [0.45, 0.3].
        for (actual, expected) in out.realized_weights[20..22].iter().zip([0.45, 0.3]) {
            assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
        }
        assert!(out.summary.snooping_guard.compliance_warnings.is_empty());
    }

    #[test]
    fn sizing_risk_parity_keeps_explicit_rank_sides_mutually_exclusive() {
        use qb_schema::{CovarianceMethod, ShortSelectionRule, SizingSpec};

        let mut panel = panel_from_prices(&[[100.0; 4]; 16]);
        for (t, row) in panel.ret.chunks_exact_mut(4).enumerate() {
            row.copy_from_slice(&[(t % 3) as f64 * 0.01, (t % 5) as f64 * 0.01,
                (t % 2) as f64 * 0.01, (t % 7) as f64 * 0.01]);
        }
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.window.in_sample[0] = panel.bar_label(11);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let factors = HashMap::from([("f".into(), [4.0, 3.0, 2.0, 1.0].repeat(16))]);
        let mut spec = v2_rank(Some(SelectionRule::TopN { n: 3 }), Some(ShortSelectionRule::TopN { n: 3 }));
        spec.portfolio.sizing = Some(SizingSpec::RiskParity { window: "12".into(), cov: CovarianceMethod::Full });
        let out = run_backtest(&panel, &factors, &spec, &ctx, "rp-ranked", 0).unwrap();
        let row = &out.realized_weights[48..52];
        assert!(row[..3].iter().all(|weight| *weight > 0.0));
        assert!((row[..3].iter().sum::<f64>() - 0.5).abs() < 1e-12);
        assert_eq!(row[3], -0.5);
        assert!(out.summary.snooping_guard.compliance_warnings.is_empty());
    }

    #[test]
    fn sizing_dual_and_short_buffers_apply_budget_and_isolate_warnings() {
        use qb_schema::{CovarianceMethod, ShortSelectionRule, SizingSpec, TargetVolSpec};

        let mut panel = panel_from_prices(&[[100.0; 4]; 20]);
        panel.high.fill(102.0);
        panel.low.fill(98.0);
        for (t, row) in panel.ret.chunks_exact_mut(4).enumerate() {
            row.copy_from_slice(&[(t % 3) as f64 * 0.01, (t % 5) as f64 * 0.01,
                (t % 2) as f64 * 0.01, (t % 7) as f64 * 0.01]);
        }
        let factors = HashMap::from([("f".into(), [4.0, 3.0, 2.0, 1.0].repeat(20))]);
        let mut ctx = full_panel_context(&panel);
        ctx.benchmark = "US:A".into();
        ctx.execution.accounting = Some(AccountingMode::Weights);
        ctx.cost_sensitivity_bps = vec![0.0, 100.0, 500.0];
        for two_sided in [true, false] {
            for (sizing, warning) in [
                (SizingSpec::RiskParity { window: "12".into(), cov: CovarianceMethod::Full }, "risk_parity full fell back"),
                (SizingSpec::VolTarget { annual: 0.1, window: "3".into() }, "vol_target left cash"),
                (SizingSpec::AtrRisk { risk_per_trade: 0.02, atr_window: "3".into(), stop_atr: 2.0 }, "atr_risk left cash"),
            ] {
                let mut spec = v2_rank(
                    two_sided.then_some(SelectionRule::TopNBuffer { entry_n: 2, keep_n: 3 }),
                    Some(ShortSelectionRule::TopNBuffer { entry_n: 2, keep_n: 3 }),
                );
                spec.portfolio.sizing = Some(sizing);
                spec.portfolio.budget = Some(BudgetSpec {
                    target_vol: Some(TargetVolSpec { annual: 0.10, window: "12".into(), max_leverage: 2.0 }),
                    max_turnover: Some(0.08),
                    max_position_weight: Some(0.12),
                    ..BudgetSpec::default()
                });
                let out = run_backtest(&panel, &factors, &spec, &ctx, "buffered-budget", 0).unwrap();
                let mut no_grid = ctx.clone();
                no_grid.cost_sensitivity_bps.clear();
                let reference = run_backtest(&panel, &factors, &spec, &no_grid, "buffered-budget", 0).unwrap();
                assert_eq!(out.summary.cost_sensitivity.len(), 3);
                let warnings = &out.summary.snooping_guard.compliance_warnings;
                assert_eq!(*warnings, reference.summary.snooping_guard.compliance_warnings);
                assert_eq!(warnings.iter().filter(|w| w.starts_with(warning)).count(), 1, "{warnings:?}");
                assert_eq!(warnings.iter().filter(|w| w.starts_with("budget.target_vol skipped")).count(), 1, "{warnings:?}");
                let last = &out.realized_weights[76..80];
                assert!(last[2..].iter().all(|w| *w < 0.0));
                if two_sided {
                    assert!(last[..2].iter().all(|w| *w > 0.0));
                } else {
                    assert_eq!(&last[..2], &[0.0, 0.0]);
                }
                assert!(last.iter().all(|w| w.abs() <= 0.12 + 1e-12));
            }
        }
    }

    #[test]
    fn v2_rank_applies_explicit_short_rules_and_budget_caps() {
        use qb_schema::{BudgetSpec, ShortSelectionRule};

        let panel = panel_from_prices(&[[100.0; 5]; 3]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let factors = HashMap::from([("f".into(), [3.0, 2.0, 1.0, -1.0, -2.0].repeat(3))]);
        for (long, short, expected) in [
            (
                Some(SelectionRule::TopN { n: 1 }),
                ShortSelectionRule::TopPct { pct: 0.4 },
                [0.5, 0.0, 0.0, -0.375, -0.375],
            ),
            (
                None,
                ShortSelectionRule::Threshold { min_score: 1.5 },
                [0.0, 0.0, 0.0, 0.0, -0.5],
            ),
        ] {
            let mut spec = v2_rank(long, Some(short));
            spec.portfolio.budget = Some(BudgetSpec {
                gross_max: Some(1.5), max_position_weight: Some(0.5), ..BudgetSpec::default()
            });
            let output = run_backtest(&panel, &factors, &spec, &ctx, "v2-rank", 0).unwrap();
            assert_eq!(output.realized_weights[5..10], expected);
        }
    }

    fn v2_rank(
        long: Option<SelectionRule>,
        short: Option<qb_schema::ShortSelectionRule>,
    ) -> StrategySpec {
        let mut spec = spec_top1("v2-rank");
        spec.spec_version = Some(2);
        spec.portfolio.direction = None;
        spec.portfolio.selection = None;
        spec.portfolio.weighting = None;
        spec.portfolio.rebalance = None;
        spec.portfolio.allow_leverage = None;
        spec.portfolio.select = Some(qb_schema::SelectSpec::Rank {
            long,
            short,
            group_by: None,
            per_group_n: None,
        });
        spec.portfolio.sizing = Some(qb_schema::SizingSpec::Equal);
        spec
    }

    #[test]
    fn v2_match_long_overwrites_overlap_while_explicit_short_uses_remaining_candidates() {
        use qb_schema::ShortSelectionRule;

        let panel = panel_from_prices(&[[100.0; 4]; 3]);
        let factors = HashMap::from([("f".into(), [4.0, 3.0, 2.0, 1.0].repeat(3))]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        for (short, expected) in [
            (
                ShortSelectionRule::MatchLong,
                [1.0 / 6.0, 1.0 / 6.0, -0.25, -0.25],
            ),
            (
                ShortSelectionRule::TopN { n: 3 },
                [1.0 / 6.0, 1.0 / 6.0, 1.0 / 6.0, -0.5],
            ),
        ] {
            let spec = v2_rank(Some(SelectionRule::TopN { n: 3 }), Some(short));
            let out = run_backtest(&panel, &factors, &spec, &ctx, "overlap", 0).unwrap();
            assert_eq!(out.realized_weights[4..8], expected);
        }
    }

    #[test]
    fn v2_short_buffer_keeps_incumbents_then_fills_vacancies_with_symmetric_trade_reasons() {
        use qb_schema::ShortSelectionRule;

        let panel = panel_from_prices(&[
            [100.0; 4],
            [100.0; 4],
            [120.0, 100.0, 100.0, 100.0],
            [120.0; 4],
        ]);
        let scores = [
            [0.0, 1.0, 2.0, 3.0],
            [1.0, 2.0, 0.0, 3.0],
            [1.0, 3.0, 0.0, 2.0],
            [0.0; 4],
        ];
        let factors = HashMap::from([("f".into(), scores.as_flattened())]);
        let spec = v2_rank(
            None,
            Some(ShortSelectionRule::TopNBuffer {
                entry_n: 2,
                keep_n: 3,
            }),
        );
        let mut ctx = full_panel_context(&panel);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let out = run_backtest(&panel, &factors, &spec, &ctx, "short-buffer", 0).unwrap();
        assert_eq!(
            out.realized_weights[4..12],
            [-0.5, -0.5, 0.0, 0.0].repeat(2)
        );
        assert_eq!(out.realized_weights[12..], [-0.5, 0.0, -0.5, 0.0]);
        let reasons = |t| {
            out.trades
                .iter()
                .filter(|trade| trade.date == panel.bar_label(t))
                .map(|trade| (trade.symbol.as_str(), trade.reason.as_str()))
                .collect::<Vec<_>>()
        };
        assert_eq!(reasons(1), [("US:A", "entry_rank"), ("US:B", "entry_rank")]);
        assert_eq!(
            reasons(2),
            [("US:A", "buffer_keep"), ("US:B", "buffer_keep")]
        );
        assert!(reasons(3).contains(&("US:B", "rebalance_exit")));
        assert!(reasons(3).contains(&("US:C", "entry_rank")));
    }

    #[test]
    fn v2_turnover_uses_close_drifted_positions_on_scheduled_and_drift_decisions() {
        use qb_schema::BudgetSpec;

        let scores = [[2.0, 1.0], [1.0, 2.0], [1.0, 2.0]];
        let factors = HashMap::from([("f".into(), scores.as_flattened())]);
        let mut spec = v2_rank(Some(SelectionRule::TopN { n: 1 }), None);
        spec.portfolio.budget = Some(BudgetSpec {
            max_position_weight: Some(0.3),
            max_turnover: Some(0.2),
            ..Default::default()
        });
        for fill_open in [150.0, 350.0] {
            let mut panel = panel_from_prices(&[[100.0; 2], [100.0; 2], [fill_open, 100.0]]);
            panel.close[2] = 400.0;
            for account in [Some(share_account()), None] {
                let mut ctx = account_context(&panel);
                ctx.execution.accounting = Some(if account.is_some() {
                    AccountingMode::Shares
                } else {
                    AccountingMode::Weights
                });
                ctx.execution.account = account;
                for (n, drift_trigger) in [(1, None), (10, Some(0.05))] {
                    spec.portfolio.rebalance_config = Some(RebalanceConfig {
                        schedule: RebalanceTrigger::EveryNBars { n },
                        drift_trigger,
                        min_trade_weight: None,
                    });
                    let out = run_backtest(&panel, &factors, &spec, &ctx, "turnover", 0).unwrap();
                    // 0.20 bought at bar 1 open becomes 0.50 by its close.
                    // The 0.20 cap moves 1/4 of the way to [0.00, 0.30].
                    assert_near(out.realized_weights[4], 0.375, "drifted A");
                    assert_near(out.realized_weights[5], 0.075, "new B");
                    let b = out
                        .trades
                        .iter()
                        .find(|trade| trade.symbol == "US:B")
                        .unwrap();
                    assert_eq!(b.reason, "entry_rank");
                }
            }
        }
    }

    #[test]
    fn v2_turnover_cap_does_not_limit_margin_liquidation_or_insolvency_closeout() {
        use qb_schema::{BudgetSpec, ShortSelectionRule};

        let mut spec = v2_rank(None, Some(ShortSelectionRule::TopN { n: 1 }));
        spec.portfolio.budget = Some(BudgetSpec {
            max_turnover: Some(0.25),
            ..Default::default()
        });
        let factors = HashMap::from([("f".into(), [-1.0; 4])]);
        for (shock, warning, bankrupt) in
            [(450.0, "维持保证金不足", false), (550.0, "账户穿仓", true)]
        {
            let mut panel = panel_from_prices(&[[100.0], [100.0], [shock], [shock]]);
            panel.close[1] = shock;
            let ctx = account_context(&panel);
            let out =
                run_backtest(&panel, &factors, &spec, &ctx, "turnover-liquidation", 0).unwrap();
            assert_near(
                out.trades[0].quantity.unwrap(),
                -2.5,
                "opening short capped by turnover",
            );
            let forced = &out.trades[1];
            assert_eq!(forced.reason, "liquidation");
            assert_eq!(forced.date, panel.bar_label(2));
            assert_eq!(forced.side, TradeSide::Buy);
            if bankrupt {
                assert_near(forced.quantity.unwrap(), 2.5, "full insolvency closeout");
                assert_eq!(out.trades.len(), 2);
                assert!(out.equity_curve[2].equity < 0.0);
            } else {
                assert!((forced.weight_after - forced.weight_before).abs() > 0.25);
                assert!(forced.quantity.unwrap() > 0.0 && forced.quantity.unwrap() < 2.5);
            }
            assert!(
                out.summary
                    .snooping_guard
                    .compliance_warnings
                    .iter()
                    .any(|w| w.contains(warning))
            );
        }
    }

    #[test]
    fn v2_dynamic_budget_warnings_count_own_decisions_and_remain_isolated_across_costs() {
        use qb_schema::{BudgetSpec, TargetVolSpec};

        let panel = panel_from_prices(&[[100.0]; 6]);
        let factors = HashMap::from([("f".into(), [1.0; 6])]);
        let mut spec = v2_rank(
            Some(SelectionRule::TopNBuffer {
                entry_n: 1,
                keep_n: 1,
            }),
            None,
        );
        spec.portfolio.budget = Some(BudgetSpec {
            net_min: Some(0.6),
            max_position_weight: Some(0.5),
            max_turnover: Some(0.5),
            target_vol: Some(TargetVolSpec {
                annual: 0.1,
                window: "10".into(),
                max_leverage: 2.0,
            }),
            ..Default::default()
        });
        spec.portfolio.rebalance_config = Some(RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n: 10 },
            drift_trigger: Some(0.01),
            min_trade_weight: None,
        });
        let mut ctx = account_context(&panel);
        ctx.execution.commission_bps = 1.0;
        ctx.cost_sensitivity_bps = vec![0.0, 1.0, 1000.0];
        let main = run_backtest(&panel, &factors, &spec, &ctx, "warnings", 0).unwrap();
        let warnings = &main.summary.snooping_guard.compliance_warnings;
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("target_vol skipped on 1 decision bars"));
        assert!(warnings[1].contains("reducing positions on 1 decision bars"));
        ctx.cost_sensitivity_bps.clear();
        for point in &main.summary.cost_sensitivity {
            ctx.execution.commission_bps = point.total_bps;
            let replay = run_backtest(&panel, &factors, &spec, &ctx, "grid-replay", 0).unwrap();
            assert_eq!(
                point.full_cagr.to_bits(),
                replay.summary.metrics.full.cagr.to_bits()
            );
            assert_eq!(
                point.full_sharpe.to_bits(),
                replay.summary.metrics.full.sharpe.to_bits()
            );
            if point.total_bps == 1000.0 {
                let grid_warnings = &replay.summary.snooping_guard.compliance_warnings;
                assert!(grid_warnings[0].contains("target_vol skipped on 2 decision bars"));
                assert!(grid_warnings[1].contains("reducing positions on 2 decision bars"));
            }
        }
    }

    #[test]
    fn v2_target_vol_zero_estimate_aggregates_once_for_precomputed_targets() {
        use qb_schema::{BudgetSpec, TargetVolSpec};

        let panel = panel_from_prices(&[[100.0]; 16]);
        let mut ctx = full_panel_context(&panel);
        ctx.window.in_sample[0] = panel.bar_label(10);
        ctx.execution.accounting = Some(AccountingMode::Weights);
        let mut spec = v2_rank(Some(SelectionRule::TopN { n: 1 }), None);
        spec.portfolio.budget = Some(BudgetSpec {
            target_vol: Some(TargetVolSpec {
                annual: 0.1,
                window: "10".into(),
                max_leverage: 2.0,
            }),
            ..Default::default()
        });
        let factors = HashMap::from([("f".into(), [1.0; 16])]);
        let out = run_backtest(&panel, &factors, &spec, &ctx, "zero-vol", 0).unwrap();
        let warnings: Vec<_> = out
            .summary
            .snooping_guard
            .compliance_warnings
            .iter()
            .filter(|w| w.contains("target_vol"))
            .collect();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("on 5 decision bars"));
        assert_eq!(out.realized_weights[11..], [1.0; 5]);
    }

    #[test]
    fn v2_backtest_requires_categorical_fields_even_without_http_validation() {
        use qb_schema::{BudgetSpec, SelectSpec};

        let panel = panel_from_prices(&[[100.0]; 3]);
        let factors = HashMap::from([("f".into(), [1.0; 3])]);
        let ctx = full_panel_context(&panel);
        let mut spec = v2_rank(Some(SelectionRule::TopN { n: 1 }), None);
        spec.portfolio.budget = Some(BudgetSpec {
            max_group_weight: Some(BTreeMap::from([("missing_cap_field".into(), 0.5)])),
            ..Default::default()
        });
        let run =
            |spec: &StrategySpec| run_backtest(&panel, &factors, spec, &ctx, "invalid-category", 0);
        assert!(
            run(&spec)
                .err()
                .unwrap()
                .to_string()
                .contains("missing_cap_field")
        );
        let Some(SelectSpec::Rank {
            group_by,
            per_group_n,
            ..
        }) = &mut spec.portfolio.select
        else {
            unreachable!();
        };
        *group_by = Some("missing_rank_field".into());
        *per_group_n = Some(1);
        assert!(
            run(&spec)
                .err()
                .unwrap()
                .to_string()
                .contains("missing_rank_field")
        );
    }

    #[test]
    fn resolved_strategy_validates_v2_budget_and_maps_v1_execution() {
        use qb_schema::{BudgetSpec, SelectSpec, ShortSelectionRule, SizingSpec};

        let mut spec = spec_top1("resolve");
        spec.spec_version = Some(1);
        spec.portfolio.direction = Some(Direction::LongShort);
        spec.portfolio.allow_leverage = Some(true);
        spec.portfolio.max_position_weight = 0.2;
        spec.portfolio.weighting = Some(WeightingScheme::InvVol20d);
        let resolve = |spec: &StrategySpec, exec| resolve_strategy(spec, exec, "US", Timeframe::D1);
        let legacy = resolve(&spec, ExecutionConfig::preset("US")).unwrap();
        assert!(legacy.is_from_v1 && matches!(legacy.select.as_ref().unwrap().short, Some(resolve::ResolvedShort::MatchLong)));
        assert_eq!(legacy.sizing, Sizing::InvVol { window: 20 });
        assert_eq!(legacy.budget.gross_max, 2.0);
        assert_eq!(legacy.budget.max_position_weight, Some(0.2));
        assert_eq!(legacy.accounting, AccountingMode::Weights);
        assert!(legacy.execution().accounting.is_none());
        let with_account = ExecutionConfig { account: Some(share_account()), ..ExecutionConfig::preset("US") };
        let explicit = resolve(&spec, with_account).unwrap();
        assert_eq!(explicit.accounting, AccountingMode::Shares);
        assert_eq!(explicit.execution().account, Some(share_account()));
        assert!(explicit.execution().accounting.is_none());

        spec.spec_version = Some(2);
        spec.portfolio.selection = None;
        spec.portfolio.select = Some(SelectSpec::Rank {
            long: None, short: Some(ShortSelectionRule::TopN { n: 1 }), group_by: None, per_group_n: None,
        });
        spec.portfolio.sizing = Some(SizingSpec::Signal);
        spec.portfolio.direction = None;
        spec.portfolio.weighting = None;
        spec.portfolio.rebalance = None;
        spec.portfolio.allow_leverage = None;
        let modern = resolve(&spec, ExecutionConfig::preset("US")).unwrap();
        assert!(!modern.is_from_v1 && matches!(modern.select.as_ref().unwrap().short, Some(resolve::ResolvedShort::Rule(_))));
        assert_eq!(modern.accounting, qb_schema::DEFAULT_V2_ACCOUNTING);
        assert_eq!(modern.execution().account.as_ref().unwrap().initial_capital, qb_schema::DEFAULT_V2_INITIAL_CAPITAL);

        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.1] {
            for (budget, field) in [
                (BudgetSpec { gross_max: Some(invalid), ..BudgetSpec::default() }, "gross_max"),
                (BudgetSpec { max_position_weight: Some(invalid), ..BudgetSpec::default() }, "max_position_weight"),
            ] {
                spec.portfolio.budget = Some(budget);
                assert!(resolve(&spec, ExecutionConfig::preset("US")).unwrap_err().to_string().contains(field));
            }
        }
    }

    #[test]
    fn no_lookahead_audit() {
        let p1 = synthetic_panel(false);
        let p2 = synthetic_panel(true);
        let f1 = p1.ret.clone();
        let f2 = p2.ret.clone();
        let mut fm1 = HashMap::new();
        fm1.insert("f".into(), f1);
        let mut fm2 = HashMap::new();
        fm2.insert("f".into(), f2);

        let spec = StrategySpec {
            subprocess: None,
            spec_version: None,
            timeframe: None,
            id: "audit".into(),
            name: "audit".into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![SignalWeight { factor_id: "f".into(), weight: 1.0 }],
            portfolio: PortfolioConfig {
                overlay: vec![],
                scale: vec![],
                exit: vec![],
                direction: Some(Direction::LongOnly),
                selection: Some(SelectionRule::TopN { n: 1 }),
                filters: vec![],
                weighting: Some(WeightingScheme::Equal),
                rebalance: Some(RebalanceSchedule::Daily),
                rebalance_config: None,
                max_position_weight: 1.0,
                allow_leverage: Some(false),
                select: None,
                sizing: None,
                budget: None,
            },
            execution_overrides: ExecutionOverrides::default(),
            created_by: "test".into(),
        };
        let ctx = RunContext {
            window: RunWindow {
                in_sample: ["2024-01-01".into(), "2024-01-15".into()],
                out_of_sample: ["2024-01-16".into(), "2024-02-12".into()],
            },
            benchmark: "US:AAA".into(),
            execution: ExecutionConfig::preset("US"),
            cost_sensitivity_bps: vec![5.0],
        };

        let r1 = run_backtest(&p1, &fm1, &spec, &ctx, "r1", 1).unwrap();
        let r2 = run_backtest(&p2, &fm2, &spec, &ctx, "r2", 1).unwrap();

        for t in 0..24 {
            assert!(
                (r1.equity_curve[t].equity - r2.equity_curve[t].equity).abs() < 1e-12,
                "lookahead detected at t={}: {} vs {}",
                t,
                r1.equity_curve[t].equity,
                r2.equity_curve[t].equity
            );
        }
    }

    pub(super) fn spec_top1(id: &str) -> StrategySpec {
        StrategySpec {
            subprocess: None,
            spec_version: None,
            timeframe: None,
            id: id.into(),
            name: id.into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![SignalWeight { factor_id: "f".into(), weight: 1.0 }],
            portfolio: PortfolioConfig {
                overlay: vec![],
                scale: vec![],
                exit: vec![],
                direction: Some(Direction::LongOnly),
                selection: Some(SelectionRule::TopN { n: 1 }),
                filters: vec![],
                weighting: Some(WeightingScheme::Equal),
                rebalance: Some(RebalanceSchedule::Daily),
                rebalance_config: None,
                max_position_weight: 1.0,
                allow_leverage: Some(false),
                select: None,
                sizing: None,
                budget: None,
            },
            execution_overrides: ExecutionOverrides::default(),
            created_by: "test".into(),
        }
    }

    fn ctx_with_costs(bps: Vec<f64>) -> RunContext {
        RunContext {
            window: RunWindow {
                in_sample: ["2024-01-01".into(), "2024-01-15".into()],
                out_of_sample: ["2024-01-16".into(), "2024-02-12".into()],
            },
            benchmark: "US:BBB".into(),
            execution: ExecutionConfig::preset("US"),
            cost_sensitivity_bps: bps,
        }
    }

    fn flip_factor(p: &MarketPanel) -> HashMap<String, Vec<f64>> {
        let n = p.n_symbols();
        let mut f = vec![0.0; p.n_dates() * n];
        for t in 0..p.n_dates() {
            f[t * n] = if t % 2 == 0 { 1.0 } else { -1.0 };
            f[t * n + 1] = -f[t * n];
        }
        HashMap::from([("f".to_string(), f)])
    }

    fn panel_from_prices<const N: usize>(prices: &[[f64; N]]) -> MarketPanel {
        let dates = (1..=prices.len()).map(|day| format!("2024-01-{day:02}")).collect();
        let symbols = (0..N).map(|s| format!("US:{}", (b'A' + s as u8) as char)).collect();
        let prices = prices.as_flattened().to_vec();
        let total = prices.len();
        MarketPanel::from_prices(dates, symbols, prices.clone(), prices, vec![0.0; total], vec![true; total])
    }

    fn structured_schedule(schedule: RebalanceTrigger) -> RebalanceConfig {
        RebalanceConfig { schedule, drift_trigger: None, min_trade_weight: None }
    }

    fn full_panel_context(panel: &MarketPanel) -> RunContext {
        let mut ctx = ctx_with_costs(vec![]);
        ctx.window = RunWindow {
            in_sample: [panel.bar_label(0), panel.bar_label(panel.n_dates() - 1)],
            ..Default::default()
        };
        ctx
    }

    fn share_account() -> qb_schema::AccountConfig {
        qb_schema::AccountConfig {
            initial_capital: 1000.0,
            initial_margin_rate: None,
            maintenance_margin_rate: None,
        }
    }

    pub(super) fn account_context(panel: &MarketPanel) -> RunContext {
        let mut ctx = full_panel_context(panel);
        ctx.benchmark = panel.symbols[0].clone();
        ctx.execution.slippage_bps = 0.0;
        ctx.execution.spread_bps = 0.0;
        ctx.execution.account = Some(share_account());
        ctx
    }

    fn replay_account(
        panel: &MarketPanel,
        weights: &[f64],
        schedule: &[bool],
        ctx: &RunContext,
    ) -> BacktestOutput {
        run_from_weights_scheduled(
            panel, weights, Some(schedule), &[], &spec_top1("replay"), ctx, "replay", 0, vec![], None,
        ).unwrap()
    }


    #[test]
    fn account_grid_uses_commission_for_a_zero_base_bps_mix() {
        let panel = panel_from_prices(&[[100.0], [100.0], [105.0], [105.0], [105.0]]);
        let weights = [0.5, 0.5, 0.0, 0.0, 0.0];
        let schedule = [true, false, true, false, false];
        let mut ctx = account_context(&panel);
        ctx.cost_sensitivity_bps = vec![10.0];
        let grid = replay_account(&panel, &weights, &schedule, &ctx);
        ctx.cost_sensitivity_bps.clear();
        ctx.execution.commission_bps = 10.0;
        let replay = replay_account(&panel, &weights, &schedule, &ctx);
        let [point] = grid.summary.cost_sensitivity.as_slice() else {
            panic!("expected one cost sensitivity point");
        };
        assert_eq!(point.full_cagr.to_bits(), replay.summary.metrics.full.cagr.to_bits());
        assert_eq!(point.full_sharpe.to_bits(), replay.summary.metrics.full.sharpe.to_bits());
        assert_eq!(replay.trades.len(), 2);
        assert!(replay.trades.iter().all(|trade| trade.partial.is_none()));
        // Buy 5 at 100 and sell 5 at 105. Legacy fees are 0.50 and 0.525.
        assert_near(replay.equity_curve[4].cash.unwrap(), 1023.975, "legacy account cash");
    }

    #[test]
    fn zero_bps_grid_still_charges_minimum_commission_per_trade() {
        let panel = panel_from_prices(&[[100.0], [100.0], [105.0], [105.0], [105.0]]);
        let weights = [0.5, 0.5, 0.0, 0.0, 0.0];
        let schedule = [true, false, true, false, false];
        let mut ctx = account_context(&panel);
        ctx.execution.min_commission = Some(4.0);
        ctx.execution.commission_bps = 5.0;
        ctx.execution.slippage_bps = 15.0;
        ctx.execution.spread_bps = 20.0;
        ctx.cost_sensitivity_bps = vec![0.0, 80.0];
        let grid = replay_account(&panel, &weights, &schedule, &ctx);
        ctx.cost_sensitivity_bps.clear();
        ctx.execution.commission_bps = 0.0;
        ctx.execution.slippage_bps = 0.0;
        ctx.execution.spread_bps = 0.0;
        let replay = replay_account(&panel, &weights, &schedule, &ctx);
        let [zero, doubled] = grid.summary.cost_sensitivity.as_slice() else {
            panic!("expected two cost sensitivity points");
        };
        assert_eq!(zero.full_cagr.to_bits(), replay.summary.metrics.full.cagr.to_bits());
        assert_eq!(zero.full_sharpe.to_bits(), replay.summary.metrics.full.sharpe.to_bits());
        assert_eq!(replay.trades.len(), 2);
        assert_near(
            1025.0 - replay.equity_curve[4].cash.unwrap(),
            replay.trades.len() as f64 * 4.0,
            "minimum commissions at zero bps",
        );

        ctx.execution.commission_bps = 10.0;
        ctx.execution.slippage_bps = 30.0;
        ctx.execution.spread_bps = 40.0;
        let scaled = replay_account(&panel, &weights, &schedule, &ctx);
        assert_eq!(doubled.full_cagr.to_bits(), scaled.summary.metrics.full.cagr.to_bits());
        assert_eq!(doubled.full_sharpe.to_bits(), scaled.summary.metrics.full.sharpe.to_bits());
    }

    fn assert_near(actual: f64, expected: f64, label: &str) -> f64 {
        let difference = (actual - expected).abs() / if expected == 0.0 { 1.0 } else { expected.abs() };
        assert!(difference < 1e-9, "{label}: {actual:.17} vs {expected:.17} (error {difference:e})");
        difference
    }

    fn assert_weight(actual: f64, expected: f64, label: &str) -> f64 {
        let difference = (actual - expected).abs();
        assert!(difference < 1e-9, "{label}: {actual:.17} vs {expected:.17} (error {difference:e})");
        difference
    }

    fn metric_values(m: &PerformanceMetrics) -> [f64; 9] {
        [m.total_return, m.cagr, m.annual_vol, m.sharpe, m.sortino, m.max_dd, m.calmar, m.turnover_annual, m.win_rate]
    }

    #[test]
    fn vwap_next_price_uses_column_then_typical_price_then_close() {
        let mut panel = panel_from_prices(&[[110.0], [110.0], [110.0], [110.0], [f64::NAN]]);
        panel.high = vec![128.0, 128.0, f64::NAN, 128.0, 128.0];
        panel.low = vec![92.0, 92.0, 92.0, 0.0, 92.0];
        panel.vwap = vec![109.0, f64::NAN, f64::INFINITY, 0.0, -1.0];
        panel.has_vwap = true;
        assert_eq!(vwap_price(&panel, 0), Some(109.0));
        assert_eq!(vwap_price(&panel, 1), Some(110.0));
        panel.high[1] = 134.0;
        assert_eq!(vwap_price(&panel, 1), Some(112.0));
        assert_eq!(vwap_price(&panel, 2), Some(110.0));
        assert_eq!(vwap_price(&panel, 3), Some(110.0));
        assert_eq!(vwap_price(&panel, 4), None);
        panel.vwap[1] = panel.close[1];
        assert_eq!(vwap_price(&panel, 1), Some(110.0));
        panel.vwap_filled = vec![false, true, false, false, false];
        assert_eq!(panel.vwap[1], panel.close[1]);
        assert_eq!(qb_dsl::eval(&panel, "vwap").unwrap()[1], 110.0);
        assert_eq!(vwap_price(&panel, 1), Some(112.0));
        panel.vwap_filled[1] = false;
        assert_eq!(vwap_price(&panel, 1), Some(110.0));
        panel.has_vwap = false;
        assert_eq!(vwap_price(&panel, 1), Some(112.0));
    }

    #[test]
    fn vwap_next_replays_portfolio_and_benchmarks_with_dividends_and_missing_prices() {
        let mut panel = panel_from_prices(&[
            [92.0, 195.0], [93.0, 196.0], [118.0, 197.0], [110.0, 198.0],
            [f64::NAN, 199.0], [124.0, 201.0],
        ]);
        panel.has_vwap = true;
        panel.vwap = vec![90.0, 200.0, 100.0, 210.0, f64::NAN, 200.0, f64::NAN, 220.0, f64::NAN, 220.0, 125.0, 220.0];
        panel.high[4] = 130.0;
        panel.low[4] = 112.0;
        panel.high[6] = f64::NAN;
        panel.dividend[4] = 2.0;
        panel.dividend[5] = 4.0;
        panel.dividend[6] = f64::NAN;
        let weights = [1.0, 0.0].repeat(panel.n_dates());
        let schedule = [true, false, false, false, false, false];
        let mut ctx = account_context(&panel);
        ctx.execution.fill_price = FillPrice::VwapNext;
        ctx.benchmark = panel.symbols[1].clone();
        let account = ctx.execution.account.take();
        for config in [None, account] {
            ctx.execution.account = config;
            let out = replay_account(&panel, &weights, &schedule, &ctx);
            assert_eq!(out.summary.execution.fill_price, FillPrice::VwapNext);
            assert_eq!(out.trades.len(), 1);
            assert_eq!(out.trades[0].date, panel.bar_label(1));
            assert_eq!(out.trades[0].price, 100.0);
            assert_eq!(out.trades[0].quantity, ctx.execution.account.as_ref().map(|_| 10.0));
            // The share account keeps the dividend in cash; legacy weights reinvest it.
            let post_dividend_return = if ctx.execution.account.is_some() {
                (1100.0 + 20.0) / (1200.0 + 20.0) - 1.0
            } else {
                110.0 / 120.0 - 1.0
            };
            let recovery_return = if ctx.execution.account.is_some() {
                let gap = &out.equity_curve[4];
                let recovery = &out.equity_curve[5];
                let compounded = out.equity_curve.iter().map(|point| 1.0 + point.daily_return).product::<f64>();
                eprintln!("VWAP gap: equity {:.12}, return {:.12}; recovery: equity {:.12}, return {:.12}; compounded {:.12}",
                    gap.equity, gap.daily_return, recovery.equity, recovery.daily_return, compounded);
                assert_near(gap.equity, 1.12, "gap equity");
                assert_near(recovery.equity, 1.27, "recovery equity");
                assert_weight(compounded, 1.27, "compounded recovery equity");
                1270.0 / 1120.0 - 1.0
            } else {
                0.0
            };
            for (point, expected) in out.equity_curve.iter().zip([0.0, 0.22, post_dividend_return, 0.0, 0.0, recovery_return]) {
                assert_near(point.daily_return, expected, "portfolio interval");
            }
            let mut benchmark = 1.0;
            for (point, ratio) in out.equity_curve.iter().zip([210.0 / 200.0, 204.0 / 210.0, 220.0 / 200.0, 1.0, 1.0, 1.0]) {
                benchmark *= ratio;
                assert_near(point.benchmark_equity, benchmark, "benchmark interval");
            }
            if ctx.execution.account.is_some() {
                assert_near(out.equity_curve[1].cash.unwrap(), 20.0, "dividend cash");
                assert_near(out.equity_curve[1].margin_used.unwrap(), 93.0 * 10.0 * 0.5, "close mark");
            }
        }
        let expected = (0.22 + (204.0 / 210.0 - 1.0)) / 2.0;
        assert_near(benchmark_return(&panel, 1, &FillPrice::VwapNext, None, None), expected, "universe benchmark");
        assert_eq!(benchmark_return(&panel, 3, &FillPrice::VwapNext, Some(0), None), 0.0);
    }

    #[test]
    fn account_returns_compound_to_settled_equity_across_missing_prices() {
        let prices = vec![100.0, 100.0, 108.0, 110.0, f64::NAN, 125.0, 125.0];
        let mut panel = MarketPanel::from_prices(
            (1..=prices.len()).map(|day| format!("2024-01-{day:02}")).collect(),
            vec!["US:A".into()],
            prices.clone(),
            prices,
            vec![0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 0.0],
            vec![true; 7],
        );
        panel.has_vwap = true;
        let mut ctx = account_context(&panel);
        ctx.execution.cash_rate_annual = 0.05;
        let daily_rate = 1.05_f64.powf(1.0 / panel.effective_bars_per_year()) - 1.0;
        let schedule = [true, false, false, false, false, false, false];

        for fill in [FillPrice::NextOpen, FillPrice::NextClose, FillPrice::VwapNext] {
            ctx.execution.fill_price = fill.clone();
            let out = replay_account(&panel, &[0.5; 7], &schedule, &ctx);
            let [trade] = out.trades.as_slice() else { panic!("{fill:?}: {:?}", out.trades) };
            assert_eq!(trade.price, 100.0);
            let curve = &out.equity_curve;
            let start_cash = 1000.0 * (1.0 + daily_rate);
            let shares = trade.quantity.unwrap();
            assert_near(curve[0].cash.unwrap(), start_cash, "pre-entry cash interest");
            assert_near(shares, start_cash * 0.5 / 100.0, "shares at half weight");
            let post_fill_cash = start_cash - shares * trade.price;
            assert_near(curve[1].cash.unwrap(), post_fill_cash * (1.0 + daily_rate) + shares * 2.0,
                "post-fill cash interest and dividend");

            let mut compounded = 1.0;
            let mut max_error = 0.0_f64;
            for (t, point) in curve.iter().enumerate() {
                compounded *= 1.0 + point.daily_return;
                let error = (compounded - point.equity).abs();
                max_error = max_error.max(error);
                if (3..=5).contains(&t) {
                    eprintln!("{fill:?} {}: equity {:.12}, return {:.12}, compounded {:.12}",
                        point.date, point.equity, point.daily_return, compounded);
                }
            }
            eprintln!("{fill:?}: max prefix error {max_error:e}");
            assert!(max_error <= 1e-9, "{fill:?}: max prefix error {max_error:e}");
        }
    }

    fn account_matrix_fixture() -> (MarketPanel, HashMap<String, Vec<f64>>) {
        let dates = (1..=24).map(|d| format!("2024-01-{d:02}")).collect();
        let symbols = ["US:A", "US:B", "US:C", "US:D"].map(str::to_owned).to_vec();
        let opens: Vec<_> = (0..24).flat_map(|t| {
            (0..4).map(move |s| 100.0 + 10.0 * s as f64 + (1 + 2 * s) as f64 * t as f64 + ((3 * t + s) % 5) as f64)
        }).collect();
        let closes = opens.iter().enumerate().map(|(i, &price)| price + (i % 7) as f64 - 3.0).collect();
        let signal = (0..24).flat_map(|t| (0..4).map(move |s| ((s + t / 3) % 4) as f64)).collect();
        let panel = MarketPanel::from_prices(dates, symbols, opens, closes, vec![0.0; 96], vec![true; 96]);
        (panel, HashMap::from([("f".into(), signal)]))
    }

    #[test]
    fn account_equivalence_matrix_checks_zero_cost_and_self_financing_with_fees() {
        let (panel, factors) = account_matrix_fixture();
        let mut max_zero_error = 0.0_f64;
        let (mut max_fee_nav_error, mut spend_at_max_error, mut max_spend) = (0.0_f64, 0.0_f64, 0.0_f64);
        let mut saw_extra_drift_fill = false;
        for fill in [FillPrice::NextOpen, FillPrice::NextClose] {
            for (direction, selection) in [
                (Direction::LongOnly, SelectionRule::TopN { n: 2 }),
                (Direction::LongOnly, SelectionRule::TopNBuffer { entry_n: 2, keep_n: 3 }),
                (Direction::LongShort, SelectionRule::TopN { n: 2 }),
            ] {
                for drift in [None, Some(0.009)] {
                    let mut spec = spec_top1("matrix");
                    spec.portfolio.direction = Some(direction.clone());
                    spec.portfolio.selection = Some(selection.clone());
                    spec.portfolio.max_position_weight = 0.42;
                    spec.portfolio.rebalance_config = Some(RebalanceConfig {
                        schedule: RebalanceTrigger::EveryNBars { n: 6 },
                        drift_trigger: drift,
                        min_trade_weight: Some(0.0001),
                    });
                    let mut ctx = account_context(&panel);
                    ctx.execution.boundary_rules = None;
                    ctx.execution.short_rebate_rate_annual = None;
                    ctx.window.in_sample[1] = panel.bar_label(11);
                    ctx.window.out_of_sample = [panel.bar_label(12), panel.bar_label(23)];
                    ctx.execution.fill_price = fill.clone();
                    ctx.execution.signal_lag_bars = if drift.is_some() { 2 } else { 1 };
                    ctx.execution.cash_rate_annual = 0.05;
                    ctx.execution.account = Some(qb_schema::AccountConfig {
                        initial_margin_rate: Some(0.1),
                        maintenance_margin_rate: Some(0.05),
                        ..share_account()
                    });
                    let mut legacy = ctx.clone();
                    legacy.execution.account = None;
                    let a = run_backtest(&panel, &factors, &spec, &ctx, "account", 0).unwrap();
                    let v1 = run_backtest(&panel, &factors, &spec, &legacy, "legacy", 0).unwrap();
                    assert!(v1.trades.len() > 4);
                    if drift.is_some() {
                        let scheduled: Vec<_> = (0..panel.n_dates()).step_by(6)
                            .filter_map(|t| panel.bars.get(t + 2).map(|_| panel.bar_label(t + 2))).collect();
                        saw_extra_drift_fill |= a.trades.iter().any(|trade| !scheduled.contains(&trade.date));
                    }
                    for (actual, expected) in a.equity_curve.iter().zip(&v1.equity_curve) {
                        assert_eq!(actual.date, expected.date);
                        assert_eq!((expected.cash, expected.margin_used, expected.net_exposure), (None, None, None));
                        max_zero_error = max_zero_error.max(assert_near(actual.equity, expected.equity, "NAV"));
                        max_zero_error = max_zero_error.max(assert_near(actual.gross_exposure, expected.gross_exposure, "gross"));
                    }
                    for (&actual, &expected) in a.realized_weights.iter().zip(&v1.realized_weights) {
                        max_zero_error = max_zero_error.max(assert_weight(actual, expected, "realized weight"));
                    }
                    assert_eq!(a.trades.len(), v1.trades.len());
                    for (actual, expected) in a.trades.iter().zip(&v1.trades) {
                        assert_eq!((&actual.date, &actual.symbol, actual.side, actual.price, &actual.reason),
                            (&expected.date, &expected.symbol, expected.side, expected.price, &expected.reason));
                        max_zero_error = max_zero_error.max(assert_weight(actual.weight_before, expected.weight_before, "trade weight before"));
                        max_zero_error = max_zero_error.max(assert_weight(actual.weight_after, expected.weight_after, "trade weight after"));
                        assert_eq!(expected.quantity, None);
                    }
                    let am = &a.summary.metrics;
                    let vm = &v1.summary.metrics;
                    for (actual, expected) in [
                        (&am.full, &vm.full), (&am.in_sample, &vm.in_sample), (&am.out_of_sample, &vm.out_of_sample),
                        (&am.benchmark_full, &vm.benchmark_full), (&am.benchmark_oos, &vm.benchmark_oos),
                    ] {
                        assert_eq!(actual.trade_count, expected.trade_count);
                        for (actual, expected) in metric_values(actual).into_iter().zip(metric_values(expected)) {
                            max_zero_error = max_zero_error.max(assert_near(actual, expected, "performance metric"));
                        }
                    }

                    for execution in [&mut ctx.execution, &mut legacy.execution] {
                        execution.commission_bps = 5.0;
                        execution.slippage_bps = 3.0;
                        execution.spread_bps = 2.0;
                    }
                    let a = run_backtest(&panel, &factors, &spec, &ctx, "account-cost", 0).unwrap();
                    let v1 = run_backtest(&panel, &factors, &spec, &legacy, "legacy-cost", 0).unwrap();
                    let prices = match fill {
                        FillPrice::NextOpen => &panel.open,
                        FillPrice::NextClose => &panel.close,
                        FillPrice::VwapNext => unreachable!("matrix covers legacy fill prices"),
                    };
                    let daily_rate = 1.05_f64.powf(1.0 / 252.0) - 1.0;
                    let (mut cash, mut shares, mut cumulative_fee_rate) = (1000.0, [0.0; 4], 0.0);
                    let mut first_filled = false;
                    for (t, (actual, expected)) in a.equity_curve.iter().zip(&v1.equity_curve).enumerate() {
                        let fill_marks = &prices[t * 4..(t + 1) * 4];
                        let fill_nav = cash + shares.iter().zip(fill_marks).map(|(q, px)| q * px).sum::<f64>();
                        let mut fee = 0.0;
                        let mut pre_fee_cash = cash;
                        let legacy_turnover = v1.trades.iter().filter(|trade| trade.date == actual.date)
                            .map(|trade| trade.weight_delta.abs()).sum::<f64>();
                        for trade in a.trades.iter().filter(|trade| trade.date == actual.date) {
                            let s = panel.symbol_to_idx[&trade.symbol];
                            let px = fill_marks[s];
                            assert_eq!(trade.price, px);
                            assert_weight(trade.weight_before, shares[s] * px / fill_nav, "fill weight before");
                            let delta = trade.quantity.unwrap();
                            shares[s] += delta;
                            assert_weight(trade.weight_after, shares[s] * px / fill_nav, "fill weight after");
                            pre_fee_cash -= delta * px;
                            fee += (delta * px).abs() * 0.001;
                        }
                        let interest = pre_fee_cash * daily_rate;
                        let output_cash = actual.cash.unwrap();
                        assert!(
                            ((pre_fee_cash + interest - output_cash) - fee).abs() < 1e-9,
                            "bar {t}: notional fee and cash debit"
                        );
                        assert!(
                            ((output_cash + fee - pre_fee_cash) - interest).abs() < 1e-9,
                            "bar {t}: interest on post-fill pre-fee cash"
                        );
                        cash = pre_fee_cash - fee + interest;
                        let end_t = (t + 1).min(panel.n_dates() - 1);
                        let marked = shares.iter().zip(&prices[end_t * 4..(end_t + 1) * 4])
                            .map(|(q, px)| q * px).sum::<f64>();
                        assert_near(output_cash, actual.equity * 1000.0 - marked, "cash / NAV identity");
                        assert_near(actual.equity, (cash + marked) / 1000.0, "independent settled NAV");
                        let mut gross = 0.0;
                        let mut net = 0.0;
                        let mut margin = 0.0;
                        for (s, (&q, &px)) in shares.iter().zip(fill_marks).enumerate() {
                            let weight = q * px / fill_nav;
                            assert_weight(a.realized_weights[t * 4 + s], weight, "weight / NAV identity");
                            gross += weight.abs();
                            net += weight;
                            margin += q.abs() * panel.close[t * 4 + s] * 0.1;
                        }
                        assert_weight(actual.gross_exposure, gross, "gross exposure");
                        assert_weight(actual.net_exposure.unwrap(), net, "net exposure");
                        assert_near(actual.margin_used.unwrap(), margin, "close initial margin");
                        if !first_filled {
                            assert_near(actual.equity, expected.equity, "NAV through first fill");
                            assert_weight(actual.gross_exposure, expected.gross_exposure, "gross through first fill");
                            assert_near(fee, fill_nav * legacy_turnover * 0.001, "fee through first fill");
                            for s in 0..4 {
                                assert_weight(a.realized_weights[t * 4 + s], v1.realized_weights[t * 4 + s], "first fill realized weight");
                            }
                            for (actual, expected) in a.trades.iter().filter(|trade| trade.date == actual.date)
                                .zip(v1.trades.iter().filter(|trade| trade.date == actual.date))
                            {
                                assert_eq!((&actual.date, &actual.symbol, actual.side, actual.price),
                                    (&expected.date, &expected.symbol, expected.side, expected.price));
                                assert_weight(actual.weight_before, expected.weight_before, "first trade weight before");
                                assert_weight(actual.weight_after, expected.weight_after, "first trade weight after");
                            }
                            first_filled = fee > 0.0;
                        }
                        // Empirical guard for this synthetic price matrix, with roundoff allowance.
                        cumulative_fee_rate += legacy_turnover * 0.001;
                        let nav_error = (actual.equity / expected.equity - 1.0).abs();
                        assert!(nav_error <= cumulative_fee_rate + 1e-9, "bar {t}: relative NAV gap {nav_error:e} > fees {cumulative_fee_rate:e}");
                        if nav_error > max_fee_nav_error {
                            max_fee_nav_error = nav_error;
                            spend_at_max_error = cumulative_fee_rate;
                        }
                    }
                    assert!(first_filled);
                    max_spend = max_spend.max(cumulative_fee_rate);
                    assert!(a.summary.snooping_guard.compliance_warnings.is_empty(), "{:?}",
                        a.summary.snooping_guard.compliance_warnings);
                }
            }
        }
        assert!(saw_extra_drift_fill);
        assert!(max_fee_nav_error > 1e-9);
        println!("account matrix (12 scenarios per fee mode): max zero-fee error {max_zero_error:.12e}, max fee NAV gap {max_fee_nav_error:.12e}, cumulative cost there {spend_at_max_error:.12e}, max cumulative cost {max_spend:.12e}");
    }

    #[test]
    fn account_fee_drift_matches_hand_calculation_and_reprices_the_next_order() {
        let panel = panel_from_prices(&[[100.0], [110.0]]);
        let mut ctx = account_context(&panel);
        ctx.execution.signal_lag_bars = 0;
        ctx.execution.commission_bps = 5.0;
        ctx.execution.slippage_bps = 3.0;
        ctx.execution.spread_bps = 2.0;
        ctx.execution.cash_rate_annual = 0.05;
        let mut legacy = ctx.clone();
        legacy.execution.account = None;
        let held = replay_account(&panel, &[0.5, 0.4], &[true, false], &ctx);
        let v1 = replay_account(&panel, &[0.5, 0.4], &[true, false], &legacy);
        assert_eq!(held.trades[0].quantity, Some(5.0));
        assert_eq!(held.trades[0].price, 100.0);
        assert_near(held.equity_curve[0].cash.unwrap(), 499.596_815_253_272, "500 cash - 0.50 fee + interest");
        assert_near(held.equity_curve[0].equity, 1.049_596_815_253_272, "550 market value plus settled cash");
        assert_near(v1.equity_curve[0].equity, 1.049_596_815_253_272, "first legacy NAV");
        assert_near(held.realized_weights[1], 0.524_010_736_320_005_7, "550 divided by fee-adjusted NAV");
        assert_near(v1.realized_weights[1], 0.523_761_230_403_642_4, "550 divided by the gross NAV");
        assert_near(held.equity_curve[1].cash.unwrap(), 499.693_552_437_677_2, "interest on surviving cash");
        assert_near(held.equity_curve[1].equity, 1.049_693_552_437_677_1, "NAV after second interest settlement");

        let adjusted = replay_account(&panel, &[0.5, 0.4], &[true, true], &ctx);
        assert_near(adjusted.trades[1].quantity.unwrap(), -1.183_284_308_169_920_3, "40% target uses fee-adjusted NAV");
        assert_near(adjusted.trades[1].weight_before, 0.524_010_736_320_005_7, "actual weight before resizing");
        assert_near(adjusted.trades[1].weight_after, 0.4, "target weight");
        let final_cash = adjusted.equity_curve[1].cash.unwrap();
        assert_near(629.758_089_151_963_2 + 0.121_940_377_802_659_54 - final_cash, 0.130_161_273_898_691_23, "second fee");
        assert_near(final_cash, 629.749_868_255_867_1, "cash after the second rebalance");
        assert_near(adjusted.equity_curve[1].equity, 1.049_588_594_357_175_9, "NAV after the second rebalance");
    }

    #[test]
    fn account_shortability_uses_market_presets_and_adapter_overrides() {
        let mut spec = spec_top1("shortability");
        spec.portfolio.direction = Some(Direction::LongShort);
        let prices = [[100.0, 100.0], [105.0, 95.0], [115.0, 85.0], [120.0, 80.0]];
        let factors = HashMap::from([("f".into(), vec![2.0, 1.0, 1.0, 2.0, 2.0, 1.0, 2.0, 1.0])]);
        for (market, shortable) in [("US", true), ("HK", true), ("CN", false), ("CRYPTO", false), ("OTHER", false)] {
            let mut panel = panel_from_prices(&prices);
            panel.market = market.into();
            panel.symbols = ["A", "B"].map(|s| format!("{market}:{s}")).to_vec();
            panel.symbol_to_idx = panel.symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect();
            let ctx = account_context(&panel);
            let out = run_backtest(&panel, &factors, &spec, &ctx, "shortability", 0).unwrap();
            let opening = out.trades.iter().find(|tr| tr.symbol == panel.symbols[1] && tr.date == panel.bar_label(1));
            if shortable {
                let sell = opening.unwrap();
                assert_eq!(sell.side, TradeSide::Sell);
                assert!(sell.quantity.unwrap() < 0.0 && sell.weight_after < 0.0);
                let cover = out.trades.iter().find(|tr| tr.symbol == panel.symbols[1] && tr.date == panel.bar_label(2)).unwrap();
                assert_eq!(cover.side, TradeSide::Buy);
                assert!(cover.quantity.unwrap() > 0.0);
                assert_eq!(cover.holding_days, Some(1));
                assert_near(cover.realized_pnl_pct.unwrap(), 1.0 - 85.0 / 95.0, "short cover return");
            } else {
                assert!(opening.is_none());
                assert!(out.realized_weights.iter().all(|&w| w >= 0.0));
                assert_eq!(out.summary.snooping_guard.compliance_warnings.iter()
                    .filter(|w| w.contains(&panel.symbols[1]) && w.contains("不可卖空")).count(), 1);
            }
        }
        let panel = panel_from_prices(&prices);
        let mut info = instrument_info(&panel.symbols[1]);
        info.shortable = Some(false);
        let instruments = HashMap::from([(info.id.clone(), info)]);
        let out = run_backtest_with_filters_and_meta(
            &panel, &factors, &[], &spec, &account_context(&panel), &instruments, "metadata", 0, &|| false,
        ).unwrap();
        assert_eq!(out.realized_weights[3], 0.0);
    }

    fn instrument_info(symbol: &str) -> InstrumentInfo {
        InstrumentInfo {
            id: symbol.into(), source_id: "synthetic".into(),
            start: "2024-01-01".into(), end: "2024-01-31".into(), name: None, kind: None,
            lot_size: None, tick_size: None, multiplier: None, margin_rate: None, shortable: None,
        }
    }

    #[test]
    fn account_short_accumulates_basis_by_shares_and_keeps_age_on_partial_cover() {
        let panel = panel_from_prices(&[[100.0], [80.0], [60.0], [75.0]]);
        let mut ctx = account_context(&panel);
        ctx.execution.signal_lag_bars = 0;
        // -4 shares at 100, add 3 shares at 80, cover 2 at 60 and the other 5 at 75.
        let out = replay_account(&panel, &[-0.4, -560.0 / 1080.0, -300.0 / 1220.0, 0.0], &[true; 4], &ctx);
        let avg = (4.0 * 100.0 + 3.0 * 80.0) / 7.0;
        for (trade, expected) in out.trades.iter().zip([-4.0, -3.0, 2.0, 5.0]) {
            assert_near(trade.quantity.unwrap(), expected, "signed quantity");
        }
        assert_eq!(out.trades[2].holding_days, Some(2));
        assert_eq!(out.trades[3].holding_days, Some(3));
        assert_near(out.trades[2].realized_pnl_pct.unwrap(), 1.0 - 60.0 / avg, "partial short cover");
        assert_near(out.trades[3].realized_pnl_pct.unwrap(), 1.0 - 75.0 / avg, "remaining short cover");
    }

    #[test]
    fn account_close_margin_liquidates_at_next_fill_and_discards_a_lagged_rebalance() {
        let mut panel = panel_from_prices(&[[100.0, 100.0], [100.0, 100.0], [100.0, 100.0],
            [100.0, 100.0], [60.0, 70.0], [60.0, 70.0]]);
        let trigger = panel.idx(3, 0);
        panel.low[trigger..trigger + 2].fill(1.0);
        panel.close[trigger..trigger + 2].fill(55.0);
        let mut ctx = account_context(&panel);
        ctx.execution.signal_lag_bars = 3;
        ctx.execution.commission_bps = 5.0;
        ctx.execution.slippage_bps = 3.0;
        ctx.execution.spread_bps = 2.0;
        let mut targets = vec![0.0; 12];
        targets[..4].copy_from_slice(&[0.9, 0.9, 0.0, 1.0]);
        let mask = [true, true, false, false, false, false];
        let out = replay_account(&panel, &targets, &mask, &ctx);
        assert_eq!(out.trades.len(), 4);
        let close_nav = 1000.0 - 1800.0 - 1.8 + 18.0 * 55.0;
        let close_initial_margin = 18.0 * 55.0 * 0.5;
        let keep = close_nav / close_initial_margin;
        let mut close_cash = -801.8;
        for (s, price) in [60.0, 70.0].into_iter().enumerate() {
            let opened = &out.trades[s];
            assert_eq!(opened.date, panel.bar_label(3));
            assert_eq!(opened.quantity, Some(9.0));
            let forced = &out.trades[s + 2];
            assert_eq!(forced.date, panel.bar_label(4));
            assert_eq!(forced.symbol, panel.symbols[s]);
            assert_eq!(forced.reason, "liquidation");
            assert_eq!(forced.price, price);
            assert_eq!(forced.side, TradeSide::Sell);
            assert_near(forced.quantity.unwrap(), 9.0 * (keep - 1.0), "liquidation delta");
            close_cash += 9.0 * (1.0 - keep) * price * (1.0 - 0.001);
        }
        assert_near(18.0 * keep * 55.0 * 0.5, close_nav, "remaining initial margin at trigger marks");
        assert_near(out.equity_curve[4].cash.unwrap(), close_cash, "liquidation fees deducted");
        assert!(out.summary.snooping_guard.compliance_warnings.iter().any(|w| w.contains("维持保证金不足")));

        panel.close[trigger..trigger + 2].fill(100.0);
        let later_drop = replay_account(&panel, &targets, &mask, &ctx);
        assert!(later_drop.trades.iter().all(|tr| tr.reason != "liquidation"));
    }

    #[test]
    fn account_liquidation_overrides_a_drift_order_due_on_the_same_bar() {
        let mut panel = panel_from_prices(&[[100.0, 100.0], [100.0, 100.0], [60.0, 70.0], [60.0, 70.0]]);
        panel.close[2..4].fill(55.0);
        let mut spec = spec_top1("forced-drift");
        spec.portfolio.rebalance_config = Some(RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n: 10 },
            drift_trigger: Some(0.02),
            min_trade_weight: None,
        });
        let ctx = account_context(&panel);
        let targets = [0.9, 0.9, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0];
        let mask = [true, false, false, false];
        let run = |ctx| run_from_weights_scheduled(
            &panel, &targets, Some(&mask), &[], &spec, ctx, "forced-drift", 0, vec![], None,
        ).unwrap();

        let mut relaxed = ctx.clone();
        relaxed.execution.account.as_mut().unwrap().maintenance_margin_rate = Some(0.1);
        let drift = run(&relaxed);
        let due = drift.trades.iter().find(|tr| tr.date == panel.bar_label(2) && tr.symbol == "US:A").unwrap();
        assert_eq!(due.weight_after, 0.0);
        assert_near(due.quantity.unwrap(), -9.0, "drift order closes the first holding");

        let out = run(&ctx);
        let same_bar: Vec<_> = out.trades.iter().filter(|tr| tr.date == panel.bar_label(2)).collect();
        assert_eq!(same_bar.len(), 2);
        assert!(same_bar.iter().all(|tr| tr.reason == "liquidation" && tr.weight_after > 0.0));
    }

    #[test]
    fn account_bankruptcy_closes_all_positions_and_preserves_negative_nav() {
        let panel = panel_from_prices(&[[100.0, 100.0], [220.0, 100.0], [250.0, 100.0],
            [300.0, 100.0], [320.0, 100.0]]);
        let mut ctx = account_context(&panel);
        ctx.execution.signal_lag_bars = 0;
        let out = replay_account(&panel, &[-1.0, 0.3, 0.5, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0], &[true; 5], &ctx);
        assert_eq!(out.trades.len(), 4);
        for (trade, qty) in out.trades[2..].iter().zip([10.0, -3.0]) {
            assert_eq!(trade.reason, "liquidation");
            assert_eq!(trade.date, panel.bar_label(2));
            assert_eq!(trade.quantity, Some(qty));
        }
        assert_near(out.equity_curve[0].equity, -0.2, "gap NAV");
        for point in &out.equity_curve[2..] {
            assert_near(point.equity, -0.5, "settled insolvency");
            assert_eq!(point.cash, Some(-500.0));
            assert_eq!(point.margin_used, Some(0.0));
            assert_eq!(point.net_exposure, Some(0.0));
            assert_eq!(point.gross_exposure, 0.0);
            assert!(point.drawdown.is_finite() && point.daily_return.is_finite());
        }
        assert!(metric_values(&out.summary.metrics.full).into_iter().all(f64::is_finite));
        assert!(out.summary.yearly_returns[0].strategy_return.is_finite());
        assert!(out.summary.snooping_guard.compliance_warnings.iter().any(|w| w.contains("账户穿仓")));
    }

    #[test]
    fn account_bankruptcy_at_zero_uses_last_tradable_price_when_the_next_bar_is_halted() {
        // At 199.90 the short is worth -1999, exactly offsetting the cash after its opening fee.
        let panel = panel_from_prices(&[[100.0], [199.9], [f64::NAN], [250.0]]);
        let mut ctx = account_context(&panel);
        ctx.execution.signal_lag_bars = 0;
        ctx.execution.commission_bps = 10.0;
        let out = replay_account(&panel, &[-1.0, 1.0, 1.0, 1.0], &[true; 4], &ctx);
        assert_eq!(out.equity_curve[0].equity, 0.0);
        assert_eq!(out.trades.len(), 2);
        let forced = &out.trades[1];
        assert_eq!(forced.reason, "liquidation");
        assert_eq!(forced.date, panel.bar_label(2));
        assert_eq!(forced.price, 199.9);
        assert_eq!(forced.quantity, Some(10.0));
        assert_near(out.equity_curve[3].equity, -0.001_999, "negative NAV after stale-price close fee");
        assert!(metric_values(&out.summary.metrics.full).into_iter().all(f64::is_finite));
    }

    #[test]
    fn account_multiplier_and_opening_margin_limit_use_contract_notional() {
        let panel = panel_from_prices(&[[100.0], [120.0], [120.0]]);
        let mut ctx = account_context(&panel);
        ctx.execution.signal_lag_bars = 0;
        let mut spec = spec_top1("contracts");
        spec.portfolio.max_position_weight = 0.6;
        spec.portfolio.rebalance = Some(RebalanceSchedule::WeeklyMon);
        let factors = HashMap::from([("f".into(), vec![1.0; 3])]);
        let mut info = instrument_info("US:A");
        info.multiplier = Some(10.0);
        info.margin_rate = Some(0.4);
        let instruments = HashMap::from([(info.id.clone(), info)]);
        let out = run_backtest_with_filters_and_meta(&panel, &factors, &[], &spec, &ctx, &instruments, "contracts", 0, &|| false).unwrap();
        assert_eq!(out.trades[0].quantity, Some(0.6));
        assert_near(out.equity_curve[0].equity, 1.12, "contract NAV");
        assert_near(out.equity_curve[0].cash.unwrap(), 400.0, "cash paid for contracts");
        assert_near(out.equity_curve[0].margin_used.unwrap(), 240.0, "instrument-specific initial margin");
        assert_near(out.equity_curve[1].gross_exposure, 720.0 / 1120.0, "gross at fill reference");
        assert_near(out.equity_curve[1].net_exposure.unwrap(), 720.0 / 1120.0, "net at fill reference");

        let capped = replay_account(&panel, &[3.0, 0.0, 0.0], &[true, false, false], &ctx);
        assert_eq!(capped.trades[0].quantity, Some(20.0));
        assert_eq!(capped.equity_curve[0].margin_used, Some(1000.0));
        assert!(capped.summary.snooping_guard.compliance_warnings.iter().any(|w| w.contains("初始保证金不足")));

        let mut invalid = instrument_info("US:A");
        invalid.multiplier = Some(f64::NAN);
        assert!(run_backtest_with_filters_and_meta(
            &panel, &factors, &[], &spec, &ctx, &HashMap::from([(invalid.id.clone(), invalid)]), "bad", 0, &|| false,
        ).err().unwrap().to_string().contains("multiplier"));
    }

    fn decision_bars(panel: &MarketPanel, spec: &StrategySpec, t_start: usize) -> Vec<usize> {
        let strategy = resolve_strategy(spec, ExecutionConfig::preset(&panel.market), &panel.market, panel.timeframe).unwrap();
        rebalance_schedule(panel, &strategy.rebalance_config.schedule, t_start).into_iter().enumerate()
            .skip(t_start).filter_map(|(t, scheduled)| scheduled.then_some(t)).collect()
    }

    #[test]
    fn four_hour_daily_uses_first_utc_bar_and_always_starts_at_window() {
        let mut panel = panel_from_prices(&[[100.0; 2]; 4]);
        panel.timeframe = Timeframe::H4;
        panel.bars = ["2024-01-01T16:00:00Z", "2024-01-01T20:00:00Z", "2024-01-02T00:00:00Z", "2024-01-02T04:00:00Z"]
            .map(|ts| chrono::DateTime::parse_from_rfc3339(ts).unwrap().timestamp_millis()).to_vec();
        panel.bar_to_idx = panel.bars.iter().enumerate().map(|(i, &bar)| (bar, i)).collect();
        let factors = flip_factor(&panel);
        let mut ctx = full_panel_context(&panel);
        let mut spec = spec_top1("four-hour");
        let legacy = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        assert_eq!(decision_bars(&panel, &spec, 0), [0, 2]);
        assert_eq!(&legacy.realized_weights[4..6], &[1.0, 0.0]);

        spec.portfolio.rebalance_config = Some(structured_schedule(RebalanceTrigger::Calendar { period: CalendarPeriod::Day, nth_bar: 1 }));
        assert_eq!(decision_bars(&panel, &spec, 0), [0, 2]);
        assert_eq!(decision_bars(&panel, &spec, 1), [1, 2]);
        ctx.window.in_sample[0] = panel.bar_label(1);
        let started_late = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        assert_eq!(&started_late.realized_weights[4..6], &[0.0, 1.0]);
        spec.portfolio.rebalance_config = None;
        assert_eq!(decision_bars(&panel, &spec, 1), [1, 2]);
        let legacy_late = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        assert_eq!(legacy_late.realized_weights, started_late.realized_weights);

        spec.portfolio.rebalance_config = Some(structured_schedule(RebalanceTrigger::EveryNBars { n: 1 }));
        assert_eq!(decision_bars(&panel, &spec, 0), [0, 1, 2, 3]);
        ctx.window.in_sample[0] = panel.bar_label(0);
        let every_bar = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        assert_eq!(&every_bar.realized_weights[4..6], &[0.0, 1.0]);
    }

    #[test]
    fn every_n_bars_anchors_at_window_start() {
        let panel = panel_from_prices(&[[100.0; 2]; 10]);
        let mut spec = spec_top1("every-n");
        spec.portfolio.rebalance_config = Some(structured_schedule(RebalanceTrigger::EveryNBars { n: 3 }));
        assert_eq!(decision_bars(&panel, &spec, 2), [2, 5, 8]);
        let mut ctx = full_panel_context(&panel);
        ctx.window.in_sample[0] = panel.bar_label(2);
        let out = run_backtest(&panel, &flip_factor(&panel), &spec, &ctx, "test", 0).unwrap();
        let fills: Vec<_> = out.trades.iter().map(|trade| trade.date.clone()).collect();
        assert_eq!(fills, [panel.bar_label(3), panel.bar_label(6), panel.bar_label(6), panel.bar_label(9), panel.bar_label(9)]);
    }

    #[test]
    fn calendar_uses_warmup_iso_weeks_and_full_quarters() {
        let dates = ["2020-12-30", "2020-12-31", "2021-01-01", "2021-01-04", "2021-01-05", "2021-04-01", "2021-04-02"];
        let panel = MarketPanel::from_prices(dates.map(String::from).to_vec(), vec!["US:A".into()],
            vec![100.0; 7], vec![100.0; 7], vec![0.0; 7], vec![true; 7]);
        let mut spec = spec_top1("calendar-boundaries");
        for (period, nth_bar, start, expected) in [
            (CalendarPeriod::Week, 1, 1, &[1, 3, 5][..]),
            (CalendarPeriod::Week, 2, 2, &[2, 4, 6][..]),
            (CalendarPeriod::Quarter, 2, 3, &[3, 6][..]),
            (CalendarPeriod::Quarter, 4, 0, &[0, 1, 4][..]),
            (CalendarPeriod::Quarter, i32::MAX, 0, &[0, 1, 4][..]),
            (CalendarPeriod::Quarter, -1, 0, &[0, 1, 4][..]),
            (CalendarPeriod::Quarter, -2, 0, &[0, 3][..]),
            (CalendarPeriod::Quarter, i32::MIN, 0, &[0, 2][..]),
        ] {
            spec.portfolio.rebalance_config = Some(structured_schedule(RebalanceTrigger::Calendar { period, nth_bar }));
            assert_eq!(decision_bars(&panel, &spec, start), expected, "{period:?}, {nth_bar}, start {start}");
        }
    }

    #[test]
    fn invalid_rebalance_config_is_rejected_before_factors() {
        let panel = panel_from_prices(&[[100.0; 2]; 2]);
        let ctx = full_panel_context(&panel);
        let empty_factors = HashMap::<String, Vec<f64>>::new();
        let mut spec = spec_top1("invalid-rebalance");
        let every = RebalanceTrigger::EveryNBars { n: 1 };
        for (schedule, drift_trigger, min_trade_weight, field) in [
            (RebalanceTrigger::EveryNBars { n: 0 }, None, None, "schedule.n"),
            (RebalanceTrigger::Calendar { period: CalendarPeriod::Day, nth_bar: 0 }, None, None, "schedule.nth_bar"),
            (every.clone(), Some(0.0), None, "drift_trigger"),
            (every.clone(), Some(-0.1), None, "drift_trigger"),
            (every.clone(), Some(f64::NAN), None, "drift_trigger"),
            (every.clone(), Some(f64::INFINITY), None, "drift_trigger"),
            (every.clone(), None, Some(-0.01), "min_trade_weight"),
            (every.clone(), None, Some(1.0), "min_trade_weight"),
            (every.clone(), None, Some(f64::NAN), "min_trade_weight"),
            (every, None, Some(f64::INFINITY), "min_trade_weight"),
        ] {
            spec.portfolio.rebalance_config = Some(RebalanceConfig { schedule, drift_trigger, min_trade_weight });
            let error = run_backtest(&panel, &empty_factors, &spec, &ctx, "test", 0).err().unwrap();
            assert!(error.to_string().starts_with(&format!("rebalance_config.{field} ")), "{error}");
        }
    }

    #[test]
    fn drift_fills_after_lag_and_suppresses_duplicates_while_pending() {
        let mut opens = [[100.0; 4]; 7];
        opens[3..].fill([200.0, 100.0, 100.0, 100.0]);
        let mut closes = opens;
        closes[2][0] = 200.0;
        let panel = MarketPanel::from_prices(
            (1..=7).map(|d| format!("2024-01-{d:02}")).collect(),
            (b'A'..=b'D').map(|s| format!("US:{}", s as char)).collect(),
            opens.as_flattened().to_vec(), closes.as_flattened().to_vec(),
            vec![0.0; 28], vec![true; 28],
        );
        let factors = HashMap::from([("f".into(), [
            [4.0, 3.0, 2.0, 1.0], [4.0, 3.0, 2.0, 1.0], [3.0, 1.0, 4.0, 2.0], [2.0, 3.0, 1.0, 4.0],
            [2.0, 3.0, 1.0, 4.0], [2.0, 3.0, 1.0, 4.0], [2.0, 3.0, 1.0, 4.0],
        ].as_flattened().to_vec())]);
        let mut spec = spec_top1("drift-queue");
        let mut ctx = full_panel_context(&panel);
        ctx.execution.signal_lag_bars = 2;
        ctx.execution.fill_price = FillPrice::NextOpen;
        ctx.cost_sensitivity_bps = vec![3.0, 40.0];
        let config = structured_schedule(RebalanceTrigger::EveryNBars { n: 30 });

        for selection in [SelectionRule::TopN { n: 2 }, SelectionRule::TopNBuffer { entry_n: 2, keep_n: 3 }] {
            spec.portfolio.selection = Some(selection);
            spec.portfolio.rebalance_config = Some(config.clone());
            let scheduled_only = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
            assert!(scheduled_only.trades.iter().all(|trade| trade.date == panel.bar_label(2)));

            spec.portfolio.rebalance_config.as_mut().unwrap().drift_trigger = Some(0.1);
            let drifted = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
            assert_eq!(&drifted.realized_weights[8..12], &[0.5, 0.5, 0.0, 0.0]);
            assert_eq!(&drifted.realized_weights[16..20], &[0.5, 0.0, 0.5, 0.0]);
            assert!(drifted.trades.iter().all(|trade| [panel.bar_label(2), panel.bar_label(4)].contains(&trade.date)));
            assert!(drifted.trades.iter().any(|trade| trade.date == panel.bar_label(4) && trade.symbol == "US:C"));

            for point in &drifted.summary.cost_sensitivity {
                let mut independent = ctx.clone();
                independent.execution.commission_bps = point.total_bps;
                independent.execution.slippage_bps = 0.0;
                independent.execution.spread_bps = 0.0;
                independent.cost_sensitivity_bps.clear();
                let single = run_backtest(&panel, &factors, &spec, &independent, "test", 0).unwrap();
                assert_eq!(point.full_cagr.to_bits(), single.summary.metrics.full.cagr.to_bits());
                assert_eq!(point.full_sharpe.to_bits(), single.summary.metrics.full.sharpe.to_bits());
            }
        }
    }

    #[test]
    fn drift_uses_the_current_close_for_each_fill_price() {
        let mut spec = spec_top1("point-in-time-drift");
        spec.portfolio.selection = Some(SelectionRule::TopN { n: 2 });
        spec.portfolio.rebalance_config = Some(RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n: 30 },
            drift_trigger: Some(0.1),
            min_trade_weight: None,
        });
        let dates: Vec<_> = (1..=5).map(|d| format!("2024-01-{d:02}")).collect();
        let symbols = vec!["US:A".into(), "US:B".into()];
        let opens = [[100.0; 2], [100.0; 2], [200.0, 100.0], [200.0, 100.0], [200.0, 100.0]];
        let factors = HashMap::from([("f".into(), vec![1.0; 10])]);
        for (fill_price, lag, first_spike, expected_fills) in [
            (FillPrice::NextOpen, 1, 1, &[1, 2][..]),
            (FillPrice::NextOpen, 1, 2, &[1, 3][..]),
            (FillPrice::NextClose, 1, 2, &[1, 3][..]),
            (FillPrice::VwapNext, 1, 1, &[1, 2][..]),
            (FillPrice::NextOpen, 0, 2, &[1, 3][..]),
        ] {
            let mut closes = [[100.0; 2]; 5];
            closes[first_spike..].fill([200.0, 100.0]);
            let mut panel = MarketPanel::from_prices(dates.clone(), symbols.clone(), opens.as_flattened().to_vec(),
                closes.as_flattened().to_vec(), vec![0.0; 10], vec![true; 10]);
            if fill_price == FillPrice::VwapNext {
                panel.has_vwap = true;
                panel.vwap.clone_from(&panel.open);
            }
            let mut ctx = full_panel_context(&panel);
            ctx.execution.signal_lag_bars = lag;
            ctx.execution.fill_price = fill_price;
            let out = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
            let fills: Vec<_> = out.trades.iter().map(|trade| trade.date.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            assert_eq!(fills, expected_fills.iter().map(|&t| panel.bar_label(t)).collect::<Vec<_>>());
        }
    }

    #[test]
    fn scheduled_fill_in_queue_suppresses_drift_before_its_execution() {
        let panel = panel_from_prices(&[
            [100.0; 3], [100.0; 3], [100.0; 3], [100.0; 3],
            [200.0, 100.0, 100.0], [200.0, 100.0, 100.0], [200.0, 100.0, 100.0], [200.0, 100.0, 100.0],
        ]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.fill_price = FillPrice::NextClose;
        ctx.execution.signal_lag_bars = 2;
        let mut spec = spec_top1("scheduled-queue");
        spec.portfolio.selection = Some(SelectionRule::TopN { n: 2 });
        spec.portfolio.rebalance_config = Some(RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n: 3 },
            drift_trigger: Some(0.1),
            min_trade_weight: None,
        });
        let mut factors = [[3.0, 2.0, 1.0]; 8];
        factors[4] = [3.0, 1.0, 2.0];
        let out = run_backtest(&panel, &HashMap::from([("f".into(), factors.as_flattened())]), &spec, &ctx, "test", 0).unwrap();
        assert!(out.trades.iter().any(|trade| trade.date == panel.bar_label(5)));
        assert!(out.trades.iter().all(|trade| trade.date == panel.bar_label(2) || trade.date == panel.bar_label(5)));
    }

    #[test]
    fn minimum_trade_weight_keeps_small_adjustments_in_cash_and_charges_actual_turnover() {
        let panel = panel_from_prices(&[[100.0; 3]; 3]);
        let mut ctx = full_panel_context(&panel);
        ctx.execution.commission_bps = 100.0;
        ctx.execution.slippage_bps = 0.0;
        ctx.execution.spread_bps = 0.0;
        ctx.execution.cash_rate_annual = 0.0;
        let mut spec = spec_top1("min-trade-cash");
        spec.portfolio.selection = Some(SelectionRule::TopN { n: 3 });
        spec.portfolio.weighting = Some(WeightingScheme::SignalProportional);
        spec.portfolio.rebalance_config = Some(RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n: 1 },
            drift_trigger: None,
            min_trade_weight: Some(0.05),
        });
        let factors = HashMap::from([("f".into(), vec![0.60, 0.40, f64::NAN, 0.35, 0.43, 0.22, 1.0, 1.0, 1.0])]);
        let out = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        let trades: Vec<_> = out.trades.iter().filter(|trade| trade.date == panel.bar_label(2)).collect();
        assert_eq!(trades.iter().map(|trade| trade.symbol.as_str()).collect::<Vec<_>>(), ["US:A", "US:C"]);
        for (&actual, expected) in out.realized_weights[6..9].iter().zip([0.35, 0.40, 0.22]) {
            assert!((actual - expected).abs() < 1e-12);
        }
        assert!((out.equity_curve[2].gross_exposure - 0.97).abs() < 1e-12);
        assert!((out.equity_curve[2].daily_return + (0.25 + 0.22) * 0.01).abs() < 1e-12);
    }

    #[test]
    fn minimum_trade_weight_liquidates_even_below_the_trade_recording_epsilon() {
        let panel = panel_from_prices(&[[100.0, 100.0], [100.0, 100.0], [0.001, 100.0]]);
        let ctx = full_panel_context(&panel);
        let mut spec = spec_top1("min-trade-exit");
        spec.portfolio.selection = Some(SelectionRule::TopN { n: 2 });
        spec.portfolio.rebalance_config = Some(RebalanceConfig {
            schedule: RebalanceTrigger::EveryNBars { n: 1 },
            drift_trigger: None,
            min_trade_weight: Some(0.1),
        });
        let factors = HashMap::from([("f".into(), vec![1.0, 1.0, f64::NAN, 1.0, f64::NAN, 1.0])]);
        let out = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        let exit = out.trades.iter().find(|trade| trade.date == panel.bar_label(2)).unwrap();
        assert_eq!(exit.symbol, "US:A");
        assert_eq!(exit.side, TradeSide::Sell);
        assert_eq!(exit.weight_after, 0.0);
        assert!(exit.weight_before > 0.0 && exit.weight_before < 1e-4);
        assert_eq!(out.realized_weights[4], 0.0);
        assert!(out.realized_weights[5] < 1.0);
    }

    #[test]
    fn top_n_buffer_rejects_invalid_limits_and_direction() {
        let panel = synthetic_panel(false);
        let factors = flip_factor(&panel);
        let ctx = ctx_with_costs(vec![]);
        let mut spec = spec_top1("buffer");
        for (entry_n, keep_n, direction, expected) in [
            (0, 4, Direction::LongOnly, "1 <= entry_n <= keep_n"),
            (5, 4, Direction::LongOnly, "1 <= entry_n <= keep_n"),
            (2, 4, Direction::LongShort, "long_only"),
        ] {
            spec.portfolio.selection = Some(SelectionRule::TopNBuffer { entry_n, keep_n });
            spec.portfolio.direction = Some(direction);
            let error = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).err().unwrap();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn top_n_buffer_keeps_then_replaces_incumbents_and_records_trade_reasons() {
        let panel = panel_from_prices(&[
            [100.0; 5], [100.0; 5], [120.0, 100.0, 100.0, 100.0, 100.0], [120.0; 5],
        ]);
        let scores = [
            [5.0, 4.0, 3.0, 2.0, 1.0], // A, B, C, D, E
            [4.0, 2.0, 5.0, 3.0, 1.0], // C, A, D, B, E
            [4.0, 1.0, 5.0, 3.0, 2.0], // C, A, D, E, B
            [0.0; 5],
        ];
        let factors = HashMap::from([("f".into(), scores.as_flattened())]);
        let mut spec = spec_top1("buffer");
        spec.portfolio.selection = Some(SelectionRule::TopNBuffer { entry_n: 2, keep_n: 4 });
        let mut ctx = ctx_with_costs(vec![0.0, 125.0]);
        let result = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        assert_eq!(&result.realized_weights[5..15], [0.5, 0.5, 0.0, 0.0, 0.0].repeat(2));
        assert_eq!(&result.realized_weights[15..20], &[0.5, 0.0, 0.5, 0.0, 0.0]);
        let reasons_on = |t: usize| {
            let date = panel.bar_label(t);
            result.trades.iter().filter(|tr| tr.date == date)
                .map(|tr| (tr.symbol.as_str(), tr.reason.as_str())).collect::<Vec<_>>()
        };
        assert_eq!(reasons_on(1), [("US:A", "entry"), ("US:B", "entry")]);
        assert_eq!(reasons_on(2), [("US:A", "buffer_keep"), ("US:B", "buffer_keep")]);
        assert!(reasons_on(3).contains(&("US:B", "rebalance_exit")));
        assert!(reasons_on(3).contains(&("US:C", "entry")));

        // A fresh run with each total cost must agree with the corresponding grid replay.
        ctx.cost_sensitivity_bps.clear();
        ctx.execution.slippage_bps = 0.0;
        ctx.execution.spread_bps = 0.0;
        for point in result.summary.cost_sensitivity {
            ctx.execution.commission_bps = point.total_bps;
            let replay = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
            assert_eq!(point.full_cagr, replay.summary.metrics.full.cagr);
            assert_eq!(point.full_sharpe, replay.summary.metrics.full.sharpe);
        }
    }

    #[test]
    fn top_n_buffer_truncates_excess_held_names_in_rank_order() {
        let panel = panel_from_prices(&[[100.0; 4]]);
        let mut spec = spec_top1("buffer");
        spec.portfolio.selection = Some(SelectionRule::TopNBuffer { entry_n: 2, keep_n: 4 });
        let strategy = resolve_strategy(&spec, ExecutionConfig::preset("US"), "US", Timeframe::D1).unwrap();
        let plan = DynamicTargets::Buffered {
            candidates: &[vec![(3, 4.0), (2, 3.0), (1, 2.0), (0, 1.0)]],
            builder: TargetBuilder {
                strategy: &strategy,
                sizing: SizingContext { panel: &panel, sizing: &strategy.sizing, volatility: &[], atr: &[], warnings: None },
                filter_matrices: &[], leg_budget: 1.0, effective_cap: 1.0,
            },
        };
        let (order, _) = plan.order(0, &[0.3, 0.3, 0.3, 0.0], true, None);
        assert_eq!(order.weights, [0.0, 0.5, 0.5, 0.0]);
        assert_eq!(order.retained.unwrap(), [false, true, true, false]);
    }

    #[test]
    fn top_n_buffer_uses_actual_decision_bar_holdings_with_lag() {
        let mut panel = panel_from_prices(&[[100.0; 3]; 5]);
        let scores = [[3.0, 2.0, 1.0], [2.0, 3.0, 1.0], [2.0, 1.0, 3.0], [0.0; 3], [0.0; 3]];
        let factors = HashMap::from([("f".into(), scores.as_flattened())]);
        let mut spec = spec_top1("lagged-buffer");
        spec.portfolio.selection = Some(SelectionRule::TopNBuffer { entry_n: 1, keep_n: 2 });
        spec.portfolio.max_position_weight = 0.5;
        let mut ctx = ctx_with_costs(vec![]);
        ctx.execution.signal_lag_bars = 2;
        let run = |panel: &MarketPanel| run_backtest(panel, &factors, &spec, &ctx, "test", 0).unwrap();

        let result = run(&panel);
        // Decision 1 sees no fills and picks B. Decision 2 sees A, while B will fill on day 3.
        assert_eq!(&result.realized_weights[6..], &[0.5, 0.0, 0.0, 0.0, 0.5, 0.0, 0.5, 0.0, 0.0]);
        let first_fill = 2 * panel.n_symbols();
        panel.open_to_next_open_ret[first_fill] = -1.0;
        let written_down = run(&panel);
        // The day-2 fill is still recorded, but A's drifted weight is zero before decision 2.
        assert_eq!(written_down.realized_weights[6], 0.5);
        assert_eq!(&written_down.realized_weights[12..], &[0.0, 0.0, 0.5]);
        panel.open_to_next_open_ret[first_fill] = 0.0;
        panel.open[first_fill] = 0.0;
        panel.close[first_fill] = 0.0;
        let halted = run(&panel);
        assert_eq!(halted.realized_weights[6], 0.0);
        assert_eq!(&halted.realized_weights[12..], &[0.0, 0.0, 0.5]);
    }

    #[test]
    fn filters_require_aligned_matrices_and_intersect_before_ranking() {
        let mut panel = panel_from_prices(&[[100.0; 12]; 2]);
        panel.member[8] = false;
        panel.close[9] = f64::NAN;
        let scores = [[2.0, 2.0, 9.0, 8.0, 7.0, 6.0, 5.0, 4.0, 3.0, 3.0, 3.0, f64::NAN], [1.0; 12]];
        let factors = HashMap::from([("f".into(), scores.as_flattened())]);
        let first = [[1.0, 1.0, 0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.0, 1.0, 1.0, 1.0, 1.0], [0.0; 12]];
        let second = [[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0], [0.0; 12]];
        let mut spec = spec_top1("filters");
        spec.portfolio.selection = Some(SelectionRule::TopN { n: 2 });
        spec.portfolio.filters = vec!["first".into(), "second".into()];
        let ctx = ctx_with_costs(vec![]);
        let run = |filters: &[&[f64]]| run_backtest_with_filters(&panel, &factors, filters, &spec, &ctx, "test", 0, &|| false);
        assert!(run(&[]).err().unwrap().to_string().contains("expected 2 filter matrices"));
        assert!(run(&[first.as_flattened(), &second[0]]).err().unwrap().to_string().contains("expected 24"));
        let result = run(&[first.as_flattened(), second.as_flattened()]).unwrap();
        let traded: Vec<_> = result.trades.iter().map(|tr| (tr.symbol.as_str(), tr.reason.as_str())).collect();
        assert_eq!(traded, [("US:A", "rank=2/3, score=2.000, f=2.00"), ("US:K", "rank=1/3, score=3.000, f=3.00")]);
    }

    #[test]
    fn backtest_can_cancel_at_signal_volatility_rebalance_and_cost_checkpoints() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let panel = synthetic_panel(false);
        let factors = flip_factor(&panel);
        let mut spec = spec_top1("cancel");
        spec.portfolio.weighting = Some(WeightingScheme::InvVol20d);
        let ctx = ctx_with_costs(vec![0.0, 5.0]);

        // This window fits within one rebalance and one simulation check interval.
        // Check signal, volatility, rebalance, base simulation, and both cost passes.
        for checkpoint in 0..8 {
            let calls = AtomicUsize::new(0);
            let cancel = || calls.fetch_add(1, Ordering::Relaxed) == checkpoint;
            let result = run_backtest_cancellable(&panel, &factors, &spec, &ctx, "test", 0, &cancel);
            assert!(result.err().unwrap().is::<BacktestCancelled>(), "checkpoint {checkpoint}");
            assert_eq!(calls.load(Ordering::Relaxed), checkpoint + 1);
        }
        let result = run_backtest(&panel, &factors, &spec, &ctx, "test", 0).unwrap();
        assert_eq!(result.summary.cost_sensitivity.len(), 2);
    }

    #[test]
    fn lazy_weight_reasons_match_import_replay_and_only_format_trades() {
        let mut panel = synthetic_panel(false);
        let n = panel.n_symbols();
        panel.open[n] = f64::NAN;
        panel.close[n] = f64::NAN;
        let mut weights = vec![0.0; panel.n_dates() * n];
        for t in 0..3 {
            weights[t * n] = 0.25125;
        }
        for t in 3..6 {
            weights[t * n + 1] = -0.125;
        }
        let reason = |t: usize, s: usize| match weights[t * n + s] {
            0.0 => String::new(),
            weight => format!("导入目标仓位 {:.1}%", weight * 100.0),
        };
        let eager: Vec<_> = (0..panel.n_dates())
            .map(|t| (0..n).map(|s| reason(t, s)).collect())
            .collect();
        let spec = spec_top1("import");
        let context = ctx_with_costs(vec![0.0, 5.0, 10.0, 20.0]);
        let old = run_from_weights(&panel, &weights, &eager, &spec, &context, "import", 0, vec![], None).unwrap();
        let calls = std::cell::Cell::new(0);
        let new = run_from_weights_with_reason(
            &panel, &weights, &|t, s| {
                calls.set(calls.get() + 1);
                reason(t, s)
            },
            &spec, &context, "import", 0, vec![], None,
        ).unwrap();
        assert_eq!(format!("{:?}", old.trades), format!("{:?}", new.trades));
        assert_eq!(format!("{:?}", old.equity_curve), format!("{:?}", new.equity_curve));
        assert_eq!(old.realized_weights, new.realized_weights);
        assert_eq!(calls.get(), new.trades.len());
        assert_eq!(new.trades[0].date, panel.bar_label(2));
        assert_eq!(new.trades[0].reason, "导入目标仓位 25.1%");
        assert!(new.trades.iter().any(|trade| trade.reason == "导入目标仓位 -12.5%"));
        assert!(new.trades.iter().any(|trade| trade.reason.is_empty()));
    }

    #[test]
    fn cost_grid_falls_as_costs_rise() {
        let p = synthetic_panel(false);
        let grid = vec![0.0, 10.0, 50.0, 200.0];
        let r = run_backtest(&p, &flip_factor(&p), &spec_top1("cost"), &ctx_with_costs(grid.clone()), "c", 1).unwrap();
        let pts = &r.summary.cost_sensitivity;
        assert_eq!(pts.len(), grid.len());
        for w in pts.windows(2) {
            assert!(w[1].full_cagr < w[0].full_cagr, "cagr did not fall from {} to {} bps", w[0].total_bps, w[1].total_bps);
        }
        assert!(r.trades.len() > 10, "flip strategy should trade daily");
    }

    fn boundary_run() -> BacktestOutput {
        let dates = ["2022-12-29", "2022-12-30", "2023-01-03", "2023-12-29", "2024-01-02"]
            .map(String::from);
        let mut ctx = ctx_with_costs(vec![]);
        ctx.window = RunWindow {
            in_sample: [dates[1].clone(), dates[2].clone()],
            out_of_sample: ["2023-12-28".into(), dates[4].clone()],
        };
        let origin = RunOrigin { kind: RunOriginKind::Equity, path: "boundary.csv".into(), report: None };
        run_from_equity(
            &dates, &[8.0, 16.0, 12.0, 6.0, 9.0], &[0.0, 0.5, -0.5, 0.25, -0.5],
            &spec_top1("boundary"), &ctx, "u", "s", "boundary", vec![], origin,
        ).unwrap()
    }

    #[test]
    fn window_anchor_includes_first_return_once() {
        let run = boundary_run();
        let m = &run.summary.metrics;
        assert_eq!(m.out_of_sample.total_return, -0.25); // 12 -> 6 -> 9
        assert_eq!(m.out_of_sample.max_dd, -0.5);
        assert_eq!(m.in_sample.total_return, 0.5); // 8 -> 16 -> 12
        assert_eq!(m.benchmark_oos.total_return, -0.375); // 1.25 * 0.5 - 1
        let curve = &run.equity_curve;
        let metrics = |start, end| compute_metrics(curve, Some(start), Some(end), &[], false, 2.0, 0.0);
        let oos = metrics("2023-12-28", "2024-01-02");
        assert_eq!(oos.cagr, -0.25); // Two returns at two bars per year.
        assert!((oos.annual_vol - 1.0).abs() < 1e-12);
        assert_eq!(metrics("2022-12-29", "2024-01-02").total_return, m.full.total_return);
        assert_eq!(metrics("2022-12-29", "2022-12-29").total_return, 0.0);
        assert_eq!(metrics("2023-01-04", "2023-01-05").total_return, 0.0);
        assert_eq!(metrics("2023-01-03", "2023-01-03").total_return, -0.25);

        let mut curve = run.equity_curve;
        curve[1].cash = Some(0.0);
        curve[1].equity = -0.5;
        let day = Some("2023-01-03");
        let recovered = compute_metrics(&curve, day, day, &[], false, 2.0, 0.0);
        assert_eq!(recovered.total_return, 0.5); // 1.5 / original capital - 1
    }

    #[test]
    fn yearly_anchor_compounds_even_for_a_one_bar_year() {
        let run = boundary_run();
        let rows = &run.summary.yearly_returns;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].strategy_return, -0.625); // 16 -> 6
        assert_eq!(rows[1].max_dd, -0.625);
        assert_eq!(rows[1].benchmark_return, -0.375);
        assert_eq!(rows[2].strategy_return, 0.5);
        let strategy = rows.iter().map(|r| 1.0 + r.strategy_return).product::<f64>();
        let benchmark = rows.iter().map(|r| 1.0 + r.benchmark_return).product::<f64>();
        assert_eq!(strategy - 1.0, run.summary.metrics.full.total_return);
        assert_eq!(benchmark - 1.0, run.summary.metrics.benchmark_full.total_return);
        let rows = compute_yearly_returns(&run.equity_curve[1..]);
        assert_eq!(rows[0].year, 2023);
        assert_eq!(rows[0].strategy_return, -0.625);
    }

    #[test]
    fn composite_preserves_single_signal_bits_and_uses_only_finite_ranks() {
        let panel = panel_from_prices(&[[100.0; 2]; 3]);
        let ctx = full_panel_context(&panel);
        let mut spec = spec_top1("ranks");
        let ranks = vec![0.75, 0.25, f64::NAN, f64::NAN, 0.0, 1.0];
        let factors = HashMap::from([
            ("f".into(), ranks.clone()),
            ("g".into(), vec![f64::NAN, 1.0, 0.5, f64::NAN, f64::INFINITY, 0.25]),
        ]);
        for weight in [-0.3_f64, 1e-14, 0.0, 3.0] {
            spec.signals[0].weight = weight;
            let run = run_backtest(&panel, &factors, &spec, &ctx, "single", 0).unwrap();
            for (&x, actual) in ranks.iter().zip(run.composite_signal) {
                let old = if x.is_finite() && weight != 0.0 {
                    (0.0 + x * weight) / weight.abs().max(1e-12)
                } else {
                    f64::NAN
                };
                assert_eq!(actual.to_bits(), old.to_bits());
            }
        }
        spec.signals.push(SignalWeight { factor_id: "g".into(), weight: -1.0 });
        let run = run_backtest(&panel, &factors, &spec, &ctx, "multi", 0).unwrap();
        let scores = run.composite_signal;
        assert_eq!(&scores[..3], &[0.75, -0.0625, -0.5]);
        assert!(scores[3].is_nan());
        assert_eq!(&scores[4..], &[0.0, 0.6875]);
    }

    #[test]
    fn equity_import_reproduces_engine_metrics() {
        let p = synthetic_panel(false);
        let ctx = ctx_with_costs(vec![]);
        let spec = spec_top1("parity");
        let r = run_backtest(&p, &flip_factor(&p), &spec, &ctx, "p", 1).unwrap();
        let dates: Vec<String> = r.equity_curve.iter().map(|e| e.date.clone()).collect();
        let equity: Vec<f64> = r.equity_curve.iter().map(|e| e.equity).collect();
        let mut bench = vec![0.0; dates.len()];
        for (i, value) in bench.iter_mut().enumerate().skip(1) {
            *value = r.equity_curve[i].benchmark_equity / r.equity_curve[i - 1].benchmark_equity - 1.0;
        }
        let origin = RunOrigin { kind: RunOriginKind::Equity, path: "/tmp/x.csv".into(), report: None };
        let imp = run_from_equity(&dates, &equity, &bench, &spec, &ctx, "u", "s", "i", vec![], origin).unwrap();
        let (a, b) = (&r.summary.metrics, &imp.summary.metrics);
        for (name, x, y) in [
            ("full cagr", a.full.cagr, b.full.cagr),
            ("full max dd", a.full.max_dd, b.full.max_dd),
            ("full sharpe", a.full.sharpe, b.full.sharpe),
            ("oos cagr", a.out_of_sample.cagr, b.out_of_sample.cagr),
            ("bench oos cagr", a.benchmark_oos.cagr, b.benchmark_oos.cagr),
        ] {
            assert!((x - y).abs() < 1e-9, "{}: engine {} vs import {}", name, x, y);
        }
    }

    #[test]
    fn constant_weight_replay_is_buy_and_hold() {
        let p = synthetic_panel(false);
        let mut ctx = ctx_with_costs(vec![]);
        ctx.execution.commission_bps = 0.0;
        ctx.execution.slippage_bps = 0.0;
        ctx.execution.spread_bps = 0.0;
        let n = p.n_symbols();
        let (t0, t1) = window_range(&p, &ctx.window).unwrap();
        let mut w = vec![0.0; p.n_dates() * n];
        for t in t0..=t1 {
            w[t * n] = 1.0;
        }
        let reasons = vec![vec![String::new(); n]; p.n_dates()];
        let origin = RunOrigin { kind: RunOriginKind::Weights, path: "/tmp/w.csv".into(), report: None };
        let r = run_from_weights(&p, &w, &reasons, &spec_top1("bh"), &ctx, "bh", 0, vec![], Some(origin)).unwrap();
        let buys = r.trades.iter().filter(|t| t.symbol == "US:AAA").count();
        assert_eq!(buys, 1, "constant weight should trade once, got {:?}", r.trades.len());
        let last = r.equity_curve.last().unwrap().equity;
        let entry = t0 + ctx.execution.signal_lag_bars;
        let exit = p.n_dates() - 1;
        let expected = p.open[exit * n] / p.open[entry * n];
        let expected_close = p.close[exit * n] / p.open[entry * n];
        assert!(
            (last - expected).abs() < 1e-9 || (last - expected_close).abs() < 1e-9,
            "equity {} vs AAA growth {} (open) / {} (close)",
            last,
            expected,
            expected_close
        );
    }

    #[test]
    fn non_rebalance_days_drift_without_free_rebalancing() {
        // AAA goes 100 -> 200 -> 100 (+100%, then -50%, net 0%); BBB stays 100 -> 100 -> 100 (net 0%).
        // Entering 50/50 at day 1 open (decided at day 0 close) under MonthlyFirst (no rebalance on day 2):
        // true buy-and-hold portfolio equity at day 3 open MUST be 1.00, NOT 1.125 (constant-mix phantom gain).
        let dates = vec![
            "2024-01-02".into(),
            "2024-01-03".into(),
            "2024-01-04".into(),
            "2024-01-05".into(),
        ];
        let symbols = vec!["US:AAA".into(), "US:BBB".into()];
        let open = vec![
            100.0, 100.0, // day 0
            100.0, 100.0, // day 1 (entry open)
            200.0, 100.0, // day 2 (AAA doubled, no rebalance!)
            100.0, 100.0, // day 3 (AAA back to 100)
        ];
        let panel = MarketPanel::from_prices(dates, symbols, open.clone(), open, vec![0.0; 8], vec![true; 8]);
        let fm = HashMap::from([("f".to_string(), vec![1.0; 8])]);
        let spec = StrategySpec {
            subprocess: None,
            spec_version: None,
            timeframe: None,
            id: "drift".into(),
            name: "drift".into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![SignalWeight { factor_id: "f".into(), weight: 1.0 }],
            portfolio: PortfolioConfig {
                overlay: vec![],
                scale: vec![],
                exit: vec![],
                direction: Some(Direction::LongOnly),
                selection: Some(SelectionRule::TopN { n: 2 }),
                filters: vec![],
                weighting: Some(WeightingScheme::Equal),
                rebalance: Some(RebalanceSchedule::MonthlyFirst),
                rebalance_config: None,
                max_position_weight: 1.0,
                allow_leverage: Some(false),
                select: None,
                sizing: None,
                budget: None,
            },
            execution_overrides: ExecutionOverrides::default(),
            created_by: "test".into(),
        };
        let mut exec = ExecutionConfig::preset("US");
        exec.commission_bps = 0.0;
        exec.slippage_bps = 0.0;
        exec.spread_bps = 0.0;
        let ctx = RunContext {
            window: RunWindow {
                in_sample: ["2024-01-02".into(), "2024-01-05".into()],
                out_of_sample: [String::new(), String::new()],
            },
            benchmark: "US:BBB".into(),
            execution: exec,
            cost_sensitivity_bps: vec![],
        };
        let out = run_backtest(&panel, &fm, &spec, &ctx, "drift_test", 0).unwrap();
        // Day 2 equity is 1.50 (50% * +100%), Day 3 equity returns strictly to 1.00 (not 1.125).
        assert!((out.equity_curve[1].equity - 1.50).abs() < 1e-12, "day 1->2 eq: {}", out.equity_curve[1].equity);
        assert!((out.equity_curve[2].equity - 1.00).abs() < 1e-12, "phantom rebalance bonus leaked: {}", out.equity_curve[2].equity);
        assert_eq!(out.trades.len(), 2, "only initial 50/50 entry trades should occur");
    }

    #[test]
    fn cap_renormalizes_spillover_and_respects_no_leverage() {
        let mut target = [0.0_f64; 3];
        let selected = vec![(0, 10.0, 1), (1, 1.0, 2), (2, 1.0, 3)];
        let panel = panel_from_prices(&[[100.0; 3]]);
        let sizing = SizingContext {
            panel: &panel, sizing: &Sizing::Signal, volatility: &[], atr: &[], warnings: None,
        };
        assign_weights(&selected, 1.0, 1.0, 0.50, sizing, 0, &mut target, &mut BTreeMap::new());
        // Stock 0 is capped at 0.50; remaining 0.50 redistributes equally to stocks 1 and 2 (0.25 each).
        assert!((target[0] - 0.50).abs() < 1e-12);
        assert!((target[1] - 0.25).abs() < 1e-12);
        assert!((target[2] - 0.25).abs() < 1e-12);
        assert!((target.iter().sum::<f64>() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn confirmed_owner_change_cannot_use_successor_price() {
        use qb_data::segments::Index;
        let dates:Vec<_>=chrono::NaiveDate::from_ymd_opt(2024,1,2).unwrap().iter_days()
            .filter(|d|qb_data::segments::session(*d)).take(7).collect();
        let coverage=dates.iter().copied().collect();
        let evidence=[
            serde_json::json!({"valid_from":dates[0],"valid_to":dates[3],"known_at":"2023-12-31","composite_figi":"BBG000000001"}),
            serde_json::json!({"valid_from":dates[3],"known_at":"2023-12-31","composite_figi":"BBG000000002"}),
        ];
        let segments=Index::scan("synthetic","US:ANT",&coverage,&coverage,&evidence,63).unwrap();
        let old=segments.items.keys().find(|s|s.contains('@')).unwrap().clone();
        for price in [5.0,5000.0] {
            let quotes:Vec<_>=(0..dates.len()).flat_map(|t| if t<3 {[100.0,f64::NAN]}else{[f64::NAN,price]}).collect();
            let mut panel=MarketPanel::from_prices(dates.iter().map(ToString::to_string).collect(),
                vec![old.clone(),"US:ANT".into()],quotes.clone(),quotes,vec![0.0;14],vec![true;14]);
            panel.segments=segments.clone();
            panel.price_adjusted=false;
            for account in [None,Some(share_account())] {
                let mut ctx=account_context(&panel);
                ctx.execution.account=account;
                ctx.execution.boundary_rules=Some(2);
                ctx.execution.commission_bps=10.0;
                let out=replay_account(&panel,&[0.5,0.0].repeat(7),&[true,false,false,false,false,false,false],&ctx);
                assert_eq!(out.trades.len(),2);
                let exit=&out.trades[1];
                assert_eq!(exit.reason,"data_end_liquidation");
                assert_eq!(exit.price,100.0);
                assert_eq!(exit.date,dates[3].to_string());
                assert_eq!(exit.segment.as_ref().unwrap().stale_sessions,1);
                assert!(exit.segment.as_ref().unwrap().fee>0.0);
            }
        }
    }

    #[test]
    fn rework_intraday_waits_for_close() {
        use qb_data::segments::{Index, session};
        let days: Vec<_> = chrono::NaiveDate::from_ymd_opt(2024, 1, 2).unwrap()
            .iter_days().filter(|d| session(*d)).take(65).collect();
        let mut p = panel_from_prices(&[[100.0],[f64::NAN],[f64::NAN]]);
        p.timeframe = qb_schema::Timeframe::H4;
        let time = |h,m| days[64].and_hms_opt(h,m,0).unwrap().and_utc().timestamp_millis();
        p.bars[1..].copy_from_slice(&[time(13,30),time(17,30)]);
        p.bar_ends[1..].copy_from_slice(&[time(17,30),time(20,0)]);
        p.segments=Index::scan("synthetic","US:A",&days.iter().copied().collect(),&[days[0]].into(),&[],63).unwrap();
        let mut exec = account_context(&p).execution;
        exec.boundary_rules=Some(2);
        assert_eq!(Boundaries::new(&p,&exec,(0,2)).ends[0],2);
        p.bar_ends[2]-=1;
        assert!(Boundaries::new(&p,&exec,(0,2)).ends[0]>2);
    }

    #[test]
    fn weekly_exit_uses_wednesday_clock_and_last_daily_price() {
        use qb_data::segments::{Index,session,us_close};
        let last=chrono::NaiveDate::from_ymd_opt(2024,4,17).unwrap();
        let mut days=vec![last];
        while days.len()<67 {
            let mut d=days[0].pred_opt().unwrap();
            while !session(d){d=d.pred_opt().unwrap();}
            days.insert(0,d);
        }
        let mut p=MarketPanel::from_prices(vec!["2024-01-01".into(),"2024-01-08".into(),"2024-01-15".into(),"2024-04-15".into()],
            vec!["US:A".into()],vec![100.,100.,100.,f64::NAN],vec![100.,100.,100.,f64::NAN],vec![1.;4],vec![true;4]);
        p.timeframe=qb_schema::Timeframe::W1;
        p.bar_ends[3]=us_close(last+chrono::Days::new(2));
        p.segments=Index::scan("daily","US:A",&days.iter().copied().collect(),&days[..3].iter().copied().collect(),&[],63).unwrap();
        for account in [None,Some(share_account())]{
            let mut ctx=account_context(&p);
            ctx.execution.account=account;
            ctx.execution.boundary_rules=Some(2);
            ctx.execution.commission_bps=10.;
            let out=replay_account(&p,&[0.5;4],&[true,false,false,false],&ctx);
            assert_eq!(out.trades.len(),2);
            let trade=&out.trades[1];
            assert_eq!(trade.date,last.to_string());
            assert_eq!(trade.reason,"segment_gap_liquidation");
            assert_eq!(trade.price,100.);
            assert_eq!(trade.segment.as_ref().unwrap().stale_sessions,64);
        }
    }

    #[test]
    fn segment_gap_prefixes_preserve_cash_and_exit_once() {
        use qb_data::segments::{Index, session};
        let days: Vec<_> = chrono::NaiveDate::from_ymd_opt(2024, 1, 2).unwrap()
            .iter_days().filter(|d| session(*d)).take(68).collect();
        for missing in [1usize, 63, 64, 65] {
            let dates = &days[..3 + missing];
            let prices: Vec<_> = (0..dates.len()).map(|i| if i < 3 {100.0} else {f64::NAN}).collect();
            let mut panel = MarketPanel::from_prices(dates.iter().map(ToString::to_string).collect(),
                vec!["US:ANT".into()], prices.clone(), prices, vec![0.0;dates.len()],vec![true;dates.len()]);
            panel.segments = Index::scan("synthetic", "US:ANT", &dates.iter().copied().collect(),
                &dates[..3].iter().copied().collect(), &[], 63).unwrap();
            for account in [None, Some(share_account())] {
                for weight in [0.5, -0.5] {
                    let mut ctx = account_context(&panel);
                    ctx.execution.account = account.clone();
                    ctx.execution.boundary_rules = Some(2);
                    ctx.execution.commission_bps = 10.0;
                    let mut schedule = vec![false;dates.len()];
                    schedule[0] = true;
                    let out = replay_account(&panel, &vec![weight; dates.len()], &schedule, &ctx);
                    assert_eq!(out.trades.len(), 1 + usize::from(missing >= 64), "{missing} {weight}");
                    assert!(out.equity_curve[3..dates.len().min(66)].iter().all(|p| p.gross_exposure > 0.0));
                    if missing >= 64 {
                        let trade = &out.trades[1];
                        assert_eq!(trade.reason, "segment_gap_liquidation");
                        assert_eq!(trade.date, days[66].to_string());
                        assert_eq!(trade.price, 100.0);
                        assert_eq!(trade.weight_after, 0.0);
                        let audit = trade.segment.as_ref().unwrap();
                        assert_eq!(audit.price_date, days[2].to_string());
                        assert_eq!((audit.stale_sessions, audit.missing_streak), (64,64));
                        assert!(audit.fee > 0.0);
                        assert!(out.equity_curve[66].equity < out.equity_curve[65].equity);
                    }
                }
            }
        }
    }

    #[test]
    fn no_liquidation_beyond_simulated_window() {
        let p = panel_from_prices(&[[100.0], [100.0], [100.0], [f64::NAN]]);
        let mut ctx = account_context(&p);
        ctx.window.in_sample[1] = p.bar_label(2);
        for account in [Some(share_account()), None] {
            ctx.execution.account = account;
            let out = replay_account(&p, &[0.5; 4], &[true, false, false, false], &ctx);
            assert_eq!(out.trades.len(), 1);
            assert!(out.equity_curve.last().unwrap().gross_exposure > 0.0);
            assert!(out.execution_limitations.is_empty());
        }
    }

    #[test]
    fn suspended_bar_freezes_position() {
        // Hold AAA on day 1, want to switch to BBB on day 2 open, but AAA is suspended (NaN) on day 2.
        let dates = vec!["2024-01-02".into(), "2024-01-03".into(), "2024-01-04".into(), "2024-01-05".into()];
        let symbols = vec!["US:AAA".into(), "US:BBB".into()];
        let open = vec![
            100.0, 100.0,
            100.0, 100.0, // day 1: buy AAA
            f64::NAN, 100.0, // day 2: AAA halted! Cannot sell AAA at day 2 open.
            110.0, 100.0, // day 3: AAA resumes at 110 -> now AAA can be sold!
        ];
        let panel = MarketPanel::from_prices(dates, symbols, open.clone(), open, vec![0.0; 8], vec![true; 8]);
        // Day 0 signal picks AAA; Day 1 & Day 2 signals pick BBB.
        let f = vec![
            1.0, 0.0,
            0.0, 1.0,
            0.0, 1.0,
            0.0, 1.0,
        ];
        let fm = HashMap::from([("f".to_string(), f)]);
        let mut ctx = ctx_with_costs(vec![]);
        ctx.window = RunWindow {
            in_sample: ["2024-01-02".into(), "2024-01-05".into()],
            out_of_sample: [String::new(), String::new()],
        };
        let out = run_backtest(&panel, &fm, &spec_top1("halt"), &ctx, "halt_run", 0).unwrap();
        // At day 2 (index 2), AAA was halted so realized_weights for AAA must still be ~1.0 (frozen), not 0.0!
        assert!(out.realized_weights[2 * 2] > 0.99, "halted position was illegally liquidated: {}", out.realized_weights[2 * 2]);
        // At day 3 (index 3), AAA resumed trading so it gets sold.
        assert!(out.trades.iter().any(|tr| tr.symbol == "US:AAA" && tr.side == TradeSide::Sell && tr.date == "2024-01-05"));
    }

    #[test]
    fn crypto_market_annualizes_with_365_days() {
        // 365 daily returns of (1.20)^(1/365) - 1 across 366 bars in CRYPTO must produce 20.0% CAGR, not ~30%.
        let n_bars = 366;
        let daily_g = 1.20_f64.powf(1.0 / 365.0);
        let mut curve = Vec::with_capacity(n_bars);
        let mut eq = 1.0;
        for i in 0..n_bars {
            if i > 0 {
                eq *= daily_g;
            }
            curve.push(EquityPoint {
                date: format!("2024-{:03}", i),
                equity: eq,
                drawdown: 0.0,
                benchmark_equity: 1.0,
                benchmark_drawdown: 0.0,
                daily_return: if i > 0 { daily_g - 1.0 } else { 0.0 },
                gross_exposure: 1.0,
                cash: None,
                margin_used: None,
                net_exposure: None,
            });
        }
        let m = compute_metrics(&curve, None, None, &[], false, bars_per_year("CRYPTO", Timeframe::D1), 0.0);
        assert!((m.cagr - 0.20).abs() < 1e-9, "expected 20% crypto CAGR, got {}", m.cagr);
    }

    #[test]
    fn cash_rate_accrues_on_uninvested_cash_and_adjusts_sharpe() {
        let p = synthetic_panel(false);
        let zero_weights = vec![0.0; p.n_dates() * p.n_symbols()];
        let mut ctx = ctx_with_costs(vec![]);
        ctx.execution.cash_rate_annual = 0.05;
        let out = run_from_weights(&p, &zero_weights, &[], &spec_top1("cash"), &ctx, "cash_run", 0, vec![], None).unwrap();
        // 100% uninvested cash at 5% annual rate must compound to 5.0% CAGR with 0 excess Sharpe.
        assert!((out.summary.metrics.full.cagr - 0.05).abs() < 1e-9, "expected 5% cash CAGR, got {}", out.summary.metrics.full.cagr);
        assert!(out.summary.metrics.full.sharpe.abs() < 1e-9, "pure risk-free cash must have 0 Sharpe, got {}", out.summary.metrics.full.sharpe);
    }
}
