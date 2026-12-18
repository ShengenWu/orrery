use anyhow::{Result, anyhow, bail, ensure};
use qb_schema::{
    AccountConfig, AccountingMode, BudgetSpec, CalendarPeriod, CooldownSpec, DEFAULT_V2_ACCOUNTING,
    DEFAULT_V2_INITIAL_CAPITAL, DEFAULT_V2_SHARES_CONSTRAINTS_PRESET, Direction, ExecutionConfig,
    ExitAction, ExitRule, MarketConstraints, PortfolioConfig, RebalanceConfig,
    RebalanceSchedule, RebalanceTrigger, RuleOrderSpec, ScaleAction, SelectSpec, SelectionRule, ShortSelectionRule, SizingSpec,
    StrategySpec, Timeframe, WeightingScheme,
};
use std::collections::BTreeMap;

use crate::sizing::Sizing;

/// Strategy and execution choices ready for the backtest. The submitted spec stays
/// intact for the run summary, while the simulator uses only the resolved settings.
#[derive(Debug)]
pub struct ResolvedStrategy {
    pub(super) spec: StrategySpec,
    pub(super) is_from_v1: bool,
    pub(super) timeframe: Timeframe,
    pub(super) select: Option<ResolvedSelect>,
    pub(super) sizing: Sizing,
    pub(super) budget: ResolvedBudget,
    pub(super) filters: Vec<String>,
    pub(super) rebalance_config: RebalanceConfig,
    pub(super) accounting: AccountingMode,
    execution: ExecutionConfig,
}

#[derive(Debug)]
pub(super) struct ResolvedSelect {
    pub long: Option<SelectionRule>,
    pub short: Option<ResolvedShort>,
    pub grouping: Option<SelectionGrouping>,
}

#[derive(Debug)]
pub(super) enum ResolvedShort {
    Rule(SelectionRule),
    MatchLong,
}

#[derive(Debug)]
pub(super) struct SelectionGrouping {
    pub field: String,
    pub per_group_n: usize,
}

#[derive(Debug)]
pub(super) struct ResolvedBudget {
    pub gross_max: f64,
    pub net_min: Option<f64>,
    pub net_max: Option<f64>,
    pub target_vol: Option<ResolvedTargetVol>,
    pub max_position_weight: Option<f64>,
    pub max_group_weight: Option<BTreeMap<String, f64>>,
    pub max_turnover: Option<f64>,
}

#[derive(Debug)]
pub(super) struct ResolvedTargetVol {
    pub annual: f64,
    pub window: usize,
    pub max_leverage: f64,
}

impl ResolvedStrategy {
    /// Resolve a replay against frozen execution settings, including the absence of market rules.
    pub fn from_frozen_execution(
        spec: &StrategySpec,
        execution: ExecutionConfig,
        market: &str,
        timeframe: Timeframe,
    ) -> Result<Self> {
        resolve(spec, execution, market, timeframe, false)
    }

    pub fn execution(&self) -> &ExecutionConfig {
        &self.execution
    }

    pub fn subprocess(&self) -> Option<&qb_schema::SubprocessSpec> {
        self.spec.subprocess.as_ref()
    }

    pub fn filters(&self) -> &[String] {
        &self.filters
    }

    pub fn uses_rules(&self) -> bool {
        matches!(self.spec.portfolio.select, Some(SelectSpec::Rule { .. }))
    }

    /// Weight and equity imports supply their own positions or returns.
    pub fn validate_native_signals(&self) -> Result<()> {
        ensure!(
            !self.spec.signals.is_empty() || matches!(self.sizing, Sizing::Fixed { .. })
                || self.uses_rules() || self.subprocess().is_some(),
            "strategy '{}' must specify at least one signal",
            self.spec.id,
        );
        Ok(())
    }

    pub fn validate_fixed_symbols(
        &self,
        contains: impl Fn(&str) -> bool,
        scope: &str,
    ) -> Result<()> {
        if let Sizing::Fixed { weights } = &self.sizing {
            for symbol in weights.keys() {
                ensure!(
                    contains(symbol),
                    "portfolio.sizing.weights symbol '{symbol}' is absent from {scope}"
                );
            }
        }
        Ok(())
    }

    pub fn categorical_fields(&self) -> impl Iterator<Item = &str> {
        self.select
            .iter()
            .filter_map(|select| select.grouping.as_ref())
            .map(|group| group.field.as_str())
            .chain(
                self.budget
                    .max_group_weight
                    .iter()
                    .flat_map(BTreeMap::keys)
                    .map(String::as_str),
            )
    }
}

struct StrategyParts {
    select: Option<SelectSpec>,
    sizing: SizingSpec,
    budget: BudgetSpec,
    rebalance_config: RebalanceConfig,
}

pub fn resolve_timeframe(
    strategy: Option<Timeframe>,
    request: Option<Timeframe>,
) -> Result<Option<Timeframe>> {
    if let (Some(strategy), Some(request)) = (strategy, request) {
        ensure!(
            strategy == request,
            "strategy.timeframe {strategy} conflicts with request.timeframe {request}"
        );
    }
    Ok(strategy.or(request))
}

/// Validate the structured rebalance settings before loading inputs or running a simulation.
pub fn validate_rebalance_config(config: Option<&RebalanceConfig>) -> Result<()> {
    let Some(config) = config else {
        return Ok(());
    };
    match config.schedule {
        RebalanceTrigger::EveryNBars { n } => {
            ensure!(n >= 1, "rebalance_config.schedule.n must be at least 1")
        }
        RebalanceTrigger::Calendar { nth_bar, .. } => ensure!(
            nth_bar != 0,
            "rebalance_config.schedule.nth_bar must be nonzero"
        ),
    }
    if let Some(value) = config.drift_trigger {
        ensure!(
            value.is_finite() && value > 0.0,
            "rebalance_config.drift_trigger must be finite and greater than 0"
        );
    }
    if let Some(value) = config.min_trade_weight {
        ensure!(
            value.is_finite() && (0.0..1.0).contains(&value),
            "rebalance_config.min_trade_weight must be finite and in [0, 1)"
        );
    }
    Ok(())
}

fn validate_lifecycle(portfolio: &PortfolioConfig) -> Result<()> {
    let fraction = |path: &str, value: f64| {
        ensure!(
            value.is_finite() && value > 0.0 && value <= 1.0,
            "{path}.fraction must be finite and in (0, 1]"
        );
        Ok(())
    };
    let expressions = |path: &str, when: Option<&str>, order: Option<&RuleOrderSpec>| {
        if let Some(when) = when {
            ensure!(!when.trim().is_empty(), "{path}.when must be nonempty");
        }
        if let Some(RuleOrderSpec::Stop { price, .. } | RuleOrderSpec::Limit { price, .. }) = order {
            ensure!(!price.trim().is_empty(), "{path}.order.price must be nonempty");
        }
        Ok(())
    };
    for (i, rule) in portfolio.scale.iter().enumerate() {
        let path = format!("portfolio.scale[{i}]");
        expressions(&path, Some(&rule.when), rule.order.as_ref())?;
        match rule.action {
            ScaleAction::AddUnits { units, max_units } => {
                ensure!(
                    units.is_finite() && max_units.is_finite() && units > 0.0 && max_units > 0.0,
                    "{path}.units and max_units must be finite and greater than 0"
                );
                ensure!(units <= max_units, "{path}.units must be at most max_units");
            }
            ScaleAction::Reduce { fraction: value } => fraction(&path, value)?,
        }
    }
    for (i, rule) in portfolio.exit.iter().enumerate() {
        let path = format!("portfolio.exit[{i}]");
        let (when, order, action, cooldown) = match rule {
            ExitRule::Signal { when, order, action, cooldown } => {
                (Some(when.as_str()), order.as_ref(), action, cooldown)
            }
            ExitRule::Order { when, order, action, cooldown } => {
                ensure!(
                    !matches!(order, RuleOrderSpec::Market),
                    "{path}.order must be stop or limit"
                );
                (when.as_deref(), Some(order), action, cooldown)
            }
        };
        expressions(&path, when, order)?;
        if let ExitAction::Reduce { fraction: value } = action {
            fraction(&path, *value)?;
        }
        match cooldown {
            Some(CooldownSpec::Bars { n }) => ensure!(*n >= 1, "{path}.cooldown.n must be at least 1"),
            Some(CooldownSpec::NextRebalance)
                if portfolio.rebalance_config.is_none() && matches!(portfolio.select, Some(SelectSpec::Rule { .. })) =>
            {
                bail!("select.rule 不支持 cooldown.next_rebalance，请改用 bars");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Resolve either contract against the execution preset/overrides and the effective panel frequency.
pub fn resolve_strategy(
    spec: &StrategySpec,
    execution: ExecutionConfig,
    market: &str,
    timeframe: Timeframe,
) -> Result<ResolvedStrategy> {
    resolve(spec, execution, market, timeframe, true)
}

fn resolve(
    spec: &StrategySpec,
    mut execution: ExecutionConfig,
    market: &str,
    timeframe: Timeframe,
    apply_new_constraint_defaults: bool,
) -> Result<ResolvedStrategy> {
    resolve_timeframe(spec.timeframe, Some(timeframe))?;
    let portfolio = &spec.portfolio;
    if spec.subprocess.is_some() {
        ensure!(spec.spec_version == Some(2), "strategy.subprocess requires strategy.spec_version 2");
        ensure!(
            spec.signals.is_empty() && portfolio.select.is_none() && portfolio.sizing.is_none()
                && portfolio.scale.is_empty() && portfolio.exit.is_empty() && portfolio.overlay.is_empty()
                && portfolio.rebalance_config.is_none(),
            "strategy.subprocess conflicts with signals, select, sizing, scale, exit, overlay and rebalance_config"
        );
    }
    ensure!(
        spec.spec_version == Some(2) || portfolio.overlay.is_empty(),
        "portfolio.overlay requires strategy.spec_version 2"
    );
    for (i, rule) in portfolio.overlay.iter().enumerate() {
        ensure!(!rule.when.trim().is_empty(), "portfolio.overlay[{i}].when must be nonempty");
        ensure!(
            rule.exposure.is_finite() && (0.0..=1.0).contains(&rule.exposure),
            "portfolio.overlay[{i}].exposure must be finite and between 0 and 1"
        );
    }
    let uses_lifecycle = !portfolio.scale.is_empty() || !portfolio.exit.is_empty();
    ensure!(
        !uses_lifecycle || spec.spec_version == Some(2),
        "portfolio.scale and portfolio.exit require strategy.spec_version 2"
    );
    validate_lifecycle(portfolio)?;
    validate_rebalance_config(portfolio.rebalance_config.as_ref())?;
    let (parts, is_from_v1) = match spec.spec_version.unwrap_or(1) {
        1 => (upgrade_v1(portfolio)?, true),
        2 => (read_v2(portfolio, spec.subprocess.is_some())?, false),
        version => bail!("strategy.spec_version must be 1 or 2, got {version}"),
    };

    let select = match parts.select {
        Some(select @ SelectSpec::Rank { .. }) => Some(resolve_select(select, is_from_v1)?),
        _ => None,
    };
    let budget = resolve_budget(parts.budget, is_from_v1, timeframe, market)?;

    let parse_window = |field, window: &str| {
        timeframe
            .parse_window_bars(window, market)
            .map_err(|error| anyhow!("portfolio.sizing.{field}: {error}"))
    };
    let positive = |field, value: f64| {
        ensure!(
            value.is_finite() && value > 0.0,
            "portfolio.sizing.{field} must be finite and greater than 0"
        );
        Ok(())
    };
    let sizing = match parts.sizing {
        SizingSpec::Equal => Sizing::Equal,
        SizingSpec::Signal => Sizing::Signal,
        SizingSpec::InvVol { window } => Sizing::InvVol {
            window: parse_window("window", &window)?,
        },
        SizingSpec::RiskParity { window, cov } => Sizing::RiskParity {
            window: parse_window("window", &window)?,
            cov,
        },
        SizingSpec::Fixed { weights } => {
            ensure!(
                !weights.is_empty(),
                "portfolio.sizing.weights must be nonempty"
            );
            for (symbol, weight) in &weights {
                ensure!(
                    weight.is_finite(),
                    "portfolio.sizing.weights['{symbol}'] must be finite"
                );
            }
            Sizing::Fixed { weights }
        }
        SizingSpec::VolTarget { annual, window } => {
            positive("annual", annual)?;
            Sizing::VolTarget {
                annual,
                window: parse_window("window", &window)?,
            }
        }
        SizingSpec::AtrRisk {
            risk_per_trade,
            atr_window,
            stop_atr,
        } => {
            positive("risk_per_trade", risk_per_trade)?;
            positive("stop_atr", stop_atr)?;
            Sizing::AtrRisk {
                risk_per_trade,
                stop_atr,
                atr_window: parse_window("atr_window", &atr_window)?,
            }
        }
    };

    ensure!(
        !uses_lifecycle || execution.accounting.unwrap_or(DEFAULT_V2_ACCOUNTING) == AccountingMode::Shares,
        "scale 与 exit 须使用 shares 记账模式"
    );
    let accounting = if is_from_v1 {
        let mode = if execution.account.is_some() {
            AccountingMode::Shares
        } else {
            AccountingMode::Weights
        };
        match execution.accounting {
            Some(AccountingMode::Shares) => ensure!(
                mode == AccountingMode::Shares,
                "v1 execution.accounting=shares requires execution.account",
            ),
            Some(AccountingMode::Weights) => ensure!(
                mode == AccountingMode::Weights,
                "v1 execution.accounting=weights conflicts with execution.account",
            ),
            None => {} // Preserve the omitted key on v1 execution records.
        }
        mode
    } else {
        let mode = execution.accounting.unwrap_or(DEFAULT_V2_ACCOUNTING);
        match mode {
            AccountingMode::Weights => ensure!(
                execution.account.is_none(),
                "execution.accounting=weights conflicts with execution.account",
            ),
            AccountingMode::Shares => {
                execution.account.get_or_insert(AccountConfig {
                    initial_capital: DEFAULT_V2_INITIAL_CAPITAL,
                    initial_margin_rate: None,
                    maintenance_margin_rate: None,
                });
            }
        }
        execution.accounting = Some(mode);
        mode
    };

    if matches!(portfolio.select, Some(SelectSpec::Rule { .. })) {
        ensure!(accounting == AccountingMode::Shares, "portfolio.select rule requires execution.accounting=shares");
        // Rule orders are always eligible from the bar after the decision close.
        execution.signal_lag_bars = 1;
    }

    if apply_new_constraint_defaults && !is_from_v1 && accounting == AccountingMode::Shares {
        execution.constraints = match execution.constraints {
            None => Some(MarketConstraints {
                preset: DEFAULT_V2_SHARES_CONSTRAINTS_PRESET,
                limit_pct: None,
                t_plus_one: None,
                lot_size: None,
                min_notional: None,
            }),
            // A complete opt-out also excludes limit prices supplied by the data source.
            Some(MarketConstraints {
                preset: false,
                limit_pct: None,
                t_plus_one: None,
                lot_size: None,
                min_notional: None,
            }) => None,
            explicit => explicit,
        };
    }
    execution.constraints = crate::constraints::resolve(
        execution.constraints.as_ref(),
        market,
        execution.account.is_some(),
    )?;

    Ok(ResolvedStrategy {
        spec: spec.clone(),
        is_from_v1,
        timeframe,
        select,
        sizing,
        budget,
        filters: portfolio.filters.clone(),
        rebalance_config: parts.rebalance_config,
        accounting,
        execution,
    })
}

fn resolve_select(select: SelectSpec, is_from_v1: bool) -> Result<ResolvedSelect> {
    let SelectSpec::Rank {
        long,
        short,
        group_by,
        per_group_n,
    } = select else {
        bail!("expected portfolio.select rank");
    };
    ensure!(
        long.is_some() || short.is_some(),
        "portfolio.select rank requires a long or short rule"
    );
    let short = short.map(|rule| {
        ResolvedShort::Rule(match rule {
            ShortSelectionRule::TopN { n } => SelectionRule::TopN { n },
            ShortSelectionRule::TopPct { pct } => SelectionRule::TopPct { pct },
            ShortSelectionRule::Threshold { min_score } => SelectionRule::Threshold { min_score },
            ShortSelectionRule::TopNBuffer { entry_n, keep_n } => {
                SelectionRule::TopNBuffer { entry_n, keep_n }
            }
            ShortSelectionRule::MatchLong => return ResolvedShort::MatchLong,
        })
    });
    let short_rule = match &short {
        Some(ResolvedShort::Rule(rule)) => Some(rule),
        _ => None,
    };
    let mut buffered = false;
    for rule in [long.as_ref(), short_rule] {
        if let Some(SelectionRule::TopNBuffer { entry_n, keep_n }) = rule {
            ensure!(
                *entry_n >= 1 && entry_n <= keep_n,
                "top_n_buffer requires 1 <= entry_n <= keep_n"
            );
            buffered = true;
        }
    }
    let match_long = matches!(short, Some(ResolvedShort::MatchLong));
    if match_long {
        ensure!(
            long.is_some(),
            "select.short match_long requires select.long"
        );
        if is_from_v1 {
            ensure!(!buffered, "top_n_buffer requires long_only direction");
        } else {
            ensure!(!buffered, "match_long cannot be combined with top_n_buffer");
        }
    }
    let grouping = match (group_by, per_group_n) {
        (Some(field), Some(per_group_n)) => {
            ensure!(!field.trim().is_empty(), "select.group_by must be nonempty");
            ensure!(per_group_n >= 1, "select.per_group_n must be at least 1");
            ensure!(
                !buffered && !match_long,
                "group_by cannot be combined with top_n_buffer or match_long"
            );
            Some(SelectionGrouping { field, per_group_n })
        }
        (None, None) => None,
        _ => bail!("select.group_by and select.per_group_n must be provided together"),
    };
    Ok(ResolvedSelect {
        long,
        short,
        grouping,
    })
}

fn resolve_budget(
    budget: BudgetSpec,
    is_from_v1: bool,
    timeframe: Timeframe,
    market: &str,
) -> Result<ResolvedBudget> {
    let positive = |name: &str, value: f64| {
        ensure!(
            value.is_finite() && value > 0.0,
            "portfolio.budget.{name} must be finite and greater than 0"
        );
        Ok(())
    };
    if !is_from_v1 {
        for (name, value) in [
            ("gross_max", budget.gross_max),
            ("max_position_weight", budget.max_position_weight),
            ("max_turnover", budget.max_turnover),
        ] {
            if let Some(value) = value {
                positive(name, value)?;
            }
        }
    }
    for (name, value) in [("net_min", budget.net_min), ("net_max", budget.net_max)] {
        ensure!(
            value.is_none_or(f64::is_finite),
            "portfolio.budget.{name} must be finite"
        );
    }
    if let (Some(min), Some(max)) = (budget.net_min, budget.net_max) {
        ensure!(min <= max, "portfolio.budget.net_min must be <= net_max");
    }
    let target_vol = if let Some(spec) = budget.target_vol {
        positive("target_vol.annual", spec.annual)?;
        positive("target_vol.max_leverage", spec.max_leverage)?;
        let window = timeframe
            .parse_window_bars(&spec.window, market)
            .map_err(|error| anyhow!("portfolio.budget.target_vol.window: {error}"))?;
        Some(ResolvedTargetVol {
            annual: spec.annual,
            window,
            max_leverage: spec.max_leverage,
        })
    } else {
        None
    };
    for (field, &cap) in budget.max_group_weight.iter().flatten() {
        ensure!(
            !field.trim().is_empty(),
            "portfolio.budget.max_group_weight field must be nonempty"
        );
        positive(&format!("max_group_weight.{field}"), cap)?;
    }
    Ok(ResolvedBudget {
        gross_max: budget.gross_max.unwrap_or(1.0),
        net_min: budget.net_min,
        net_max: budget.net_max,
        target_vol,
        max_position_weight: budget.max_position_weight,
        max_group_weight: budget.max_group_weight,
        max_turnover: budget.max_turnover,
    })
}

fn upgrade_v1(portfolio: &PortfolioConfig) -> Result<StrategyParts> {
    ensure!(
        portfolio.select.is_none() && portfolio.sizing.is_none() && portfolio.budget.is_none(),
        "v1 portfolio cannot contain select, sizing, or budget",
    );
    let direction = portfolio
        .direction
        .as_ref()
        .ok_or_else(|| anyhow!("v1 portfolio requires direction"))?;
    let selection = portfolio
        .selection
        .clone()
        .ok_or_else(|| anyhow!("v1 portfolio requires selection"))?;
    let weighting = portfolio
        .weighting
        .as_ref()
        .ok_or_else(|| anyhow!("v1 portfolio requires weighting"))?;
    let rebalance = portfolio
        .rebalance
        .as_ref()
        .ok_or_else(|| anyhow!("v1 portfolio requires rebalance"))?;

    let short = matches!(direction, Direction::LongShort).then_some(ShortSelectionRule::MatchLong);
    let gross_max = if short.is_some() && portfolio.allow_leverage.unwrap_or(false) {
        2.0
    } else {
        1.0
    };
    let sizing = match weighting {
        WeightingScheme::Equal => SizingSpec::Equal,
        WeightingScheme::InvVol20d => SizingSpec::InvVol {
            window: "20".into(),
        },
        WeightingScheme::SignalProportional => SizingSpec::Signal,
    };
    let rebalance_config = portfolio
        .rebalance_config
        .clone()
        .unwrap_or_else(|| RebalanceConfig {
            schedule: RebalanceTrigger::Calendar {
                period: match rebalance {
                    RebalanceSchedule::Daily => CalendarPeriod::Day,
                    RebalanceSchedule::WeeklyMon => CalendarPeriod::Week,
                    RebalanceSchedule::MonthlyFirst => CalendarPeriod::Month,
                },
                nth_bar: 1,
            },
            drift_trigger: None,
            min_trade_weight: None,
        });
    Ok(StrategyParts {
        select: Some(SelectSpec::Rank {
            long: Some(selection),
            short,
            group_by: None,
            per_group_n: None,
        }),
        sizing,
        budget: BudgetSpec {
            gross_max: Some(gross_max),
            max_position_weight: Some(portfolio.max_position_weight),
            ..BudgetSpec::default()
        },
        rebalance_config,
    })
}

fn read_v2(portfolio: &PortfolioConfig, subprocess: bool) -> Result<StrategyParts> {
    ensure!(
        portfolio.direction.is_none()
            && portfolio.selection.is_none()
            && portfolio.weighting.is_none()
            && portfolio.rebalance.is_none()
            && portfolio.allow_leverage.is_none(),
        "v2 portfolio cannot contain direction, selection, weighting, rebalance, or allow_leverage",
    );
    let sizing = portfolio
        .sizing
        .clone()
        .or_else(|| subprocess.then_some(SizingSpec::Equal))
        .ok_or_else(|| anyhow!("v2 portfolio requires sizing"))?;
    let select = portfolio.select.clone();
    if matches!(sizing, SizingSpec::Fixed { .. }) {
        ensure!(
            !matches!(select, Some(SelectSpec::Rank { .. })),
            "portfolio.sizing.fixed requires omitting portfolio.select"
        );
    } else {
        ensure!(subprocess || select.is_some(), "v2 portfolio requires select");
    }
    if let Some(SelectSpec::Rule { entry_long, entry_short, exit_long, exit_short }) = &select {
        ensure!(entry_long.is_some() || entry_short.is_some(), "portfolio.select rule requires entry_long or entry_short");
        for (name, clause) in [
            ("entry_long", entry_long),
            ("entry_short", entry_short),
            ("exit_long", exit_long),
            ("exit_short", exit_short),
        ] {
            if let Some(clause) = clause {
                ensure!(!clause.when.trim().is_empty(), "portfolio.select.{name}.when must be nonempty");
                if let Some(RuleOrderSpec::Stop { price, .. } | RuleOrderSpec::Limit { price, .. }) = &clause.order {
                    ensure!(!price.trim().is_empty(), "portfolio.select.{name}.order.price must be nonempty");
                }
            }
        }
        ensure!(portfolio.rebalance_config.is_none(), "portfolio.select rule cannot use rebalance_config");
        ensure!(
            matches!(sizing, SizingSpec::AtrRisk { .. } | SizingSpec::VolTarget { .. } | SizingSpec::Fixed { .. }),
            "portfolio.select rule requires atr_risk, vol_target, or fixed sizing"
        );
        if let Some(budget) = &portfolio.budget {
            ensure!(budget.target_vol.is_none() && budget.max_turnover.is_none(), "portfolio.select rule cannot use budget.target_vol or budget.max_turnover");
        }
    }
    let rebalance_config = portfolio
        .rebalance_config
        .clone()
        .unwrap_or(RebalanceConfig {
            schedule: RebalanceTrigger::Calendar {
                period: CalendarPeriod::Day,
                nth_bar: 1,
            },
            drift_trigger: None,
            min_trade_weight: None,
        });
    Ok(StrategyParts {
        select,
        sizing,
        budget: portfolio.budget.clone().unwrap_or_default(),
        rebalance_config,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use qb_schema::TargetVolSpec;

    #[test]
    fn v1_explicit_accounting_must_match_account_presence() {
        let spec = crate::tests::spec_top1("accounting");
        for account in [
            None,
            Some(AccountConfig {
                initial_capital: 1000.0,
                initial_margin_rate: None,
                maintenance_margin_rate: None,
            }),
        ] {
            let expected = if account.is_some() {
                AccountingMode::Shares
            } else {
                AccountingMode::Weights
            };
            for explicit in [
                None,
                Some(AccountingMode::Shares),
                Some(AccountingMode::Weights),
            ] {
                let execution = ExecutionConfig {
                    account: account.clone(),
                    accounting: explicit,
                    ..ExecutionConfig::preset("US")
                };
                let result = resolve_strategy(&spec, execution, "US", Timeframe::D1);
                if explicit.is_some_and(|mode| mode != expected) {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("v1 execution.accounting")
                    );
                } else {
                    let resolved = result.unwrap();
                    assert_eq!(resolved.accounting, expected);
                    assert_eq!(resolved.execution().accounting, explicit);
                    assert_eq!(resolved.execution().account, account);
                }
            }
        }
    }

    #[test]
    fn rank_rejects_invalid_sides_buffers_and_grouping() {
        let long = Some(SelectionRule::TopN { n: 2 });
        let short = Some(ShortSelectionRule::TopN { n: 2 });
        let long_buffer = Some(SelectionRule::TopNBuffer {
            entry_n: 1,
            keep_n: 2,
        });
        let short_buffer = Some(ShortSelectionRule::TopNBuffer {
            entry_n: 1,
            keep_n: 2,
        });
        let matched = Some(ShortSelectionRule::MatchLong);
        for (long, short, field, per_group_n, message) in [
            (None, None, None, None, "requires a long or short"),
            (None, matched.clone(), None, None, "requires select.long"),
            (
                long_buffer.clone(),
                matched.clone(),
                None,
                None,
                "match_long cannot",
            ),
            (
                long.clone(),
                short.clone(),
                Some("sector"),
                None,
                "provided together",
            ),
            (
                long.clone(),
                short.clone(),
                None,
                Some(2),
                "provided together",
            ),
            (long.clone(), short.clone(), Some(" "), Some(2), "nonempty"),
            (
                long.clone(),
                short.clone(),
                Some("sector"),
                Some(0),
                "at least 1",
            ),
            (
                long_buffer,
                short.clone(),
                Some("sector"),
                Some(1),
                "group_by cannot",
            ),
            (
                long.clone(),
                short_buffer,
                Some("sector"),
                Some(1),
                "group_by cannot",
            ),
            (
                long.clone(),
                matched,
                Some("sector"),
                Some(1),
                "group_by cannot",
            ),
        ] {
            let result = resolve_select(
                SelectSpec::Rank {
                    long,
                    short,
                    group_by: field.map(str::to_owned),
                    per_group_n,
                },
                false,
            );
            assert!(
                result.unwrap_err().to_string().contains(message),
                "{message}"
            );
        }
        for (entry_n, keep_n) in [(0, 3), (4, 3), (1, 0)] {
            let invalid_long = Some(SelectionRule::TopNBuffer { entry_n, keep_n });
            let invalid_short = Some(ShortSelectionRule::TopNBuffer { entry_n, keep_n });
            for (long, short) in [(invalid_long, short.clone()), (long.clone(), invalid_short)] {
                let result = resolve_select(
                    SelectSpec::Rank {
                        long,
                        short,
                        group_by: None,
                        per_group_n: None,
                    },
                    false,
                );
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("1 <= entry_n <= keep_n")
                );
            }
        }
    }

    #[test]
    fn budget_rejects_invalid_limits_and_resolves_trading_windows() {
        let resolve = |budget| resolve_budget(budget, false, Timeframe::H4, "US");
        let tv = TargetVolSpec {
            annual: 0.10,
            window: "2w".into(),
            max_leverage: 2.0,
        };
        let resolved = resolve(BudgetSpec {
            target_vol: Some(tv.clone()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(resolved.target_vol.unwrap().window, 20);
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for (budget, field) in [
                (
                    BudgetSpec {
                        net_min: Some(invalid),
                        ..Default::default()
                    },
                    "net_min",
                ),
                (
                    BudgetSpec {
                        net_max: Some(invalid),
                        ..Default::default()
                    },
                    "net_max",
                ),
            ] {
                assert!(resolve(budget).unwrap_err().to_string().contains(field));
            }
        }
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for (budget, field) in [
                (
                    BudgetSpec {
                        max_turnover: Some(invalid),
                        ..Default::default()
                    },
                    "max_turnover",
                ),
                (
                    BudgetSpec {
                        max_group_weight: Some(BTreeMap::from([("sector".into(), invalid)])),
                        ..Default::default()
                    },
                    "max_group_weight",
                ),
                (
                    BudgetSpec {
                        target_vol: Some(TargetVolSpec {
                            annual: invalid,
                            ..tv.clone()
                        }),
                        ..Default::default()
                    },
                    "target_vol.annual",
                ),
                (
                    BudgetSpec {
                        target_vol: Some(TargetVolSpec {
                            max_leverage: invalid,
                            ..tv.clone()
                        }),
                        ..Default::default()
                    },
                    "target_vol.max_leverage",
                ),
            ] {
                assert!(resolve(budget).unwrap_err().to_string().contains(field));
            }
        }
        for (budget, field) in [
            (
                BudgetSpec {
                    net_min: Some(0.5),
                    net_max: Some(0.4),
                    ..Default::default()
                },
                "net_min",
            ),
            (
                BudgetSpec {
                    max_group_weight: Some(BTreeMap::from([(String::new(), 0.5)])),
                    ..Default::default()
                },
                "nonempty",
            ),
            (
                BudgetSpec {
                    target_vol: Some(TargetVolSpec {
                        window: "0".into(),
                        ..tv
                    }),
                    ..Default::default()
                },
                "target_vol.window",
            ),
        ] {
            assert!(resolve(budget).unwrap_err().to_string().contains(field));
        }
    }
}
