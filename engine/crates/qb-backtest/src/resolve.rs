use anyhow::{Result, anyhow, bail, ensure};
use qb_schema::{
    AccountConfig, AccountingMode, BudgetSpec, CalendarPeriod, DEFAULT_V2_ACCOUNTING,
    DEFAULT_V2_INITIAL_CAPITAL, Direction, ExecutionConfig, PortfolioConfig, RebalanceConfig,
    RebalanceSchedule, RebalanceTrigger, SelectSpec, SelectionRule, SizingSpec, StrategySpec,
    Timeframe, WeightingScheme,
};

use crate::sizing::Sizing;

/// Strategy and execution choices ready for the backtest. The submitted spec stays
/// intact for the run summary, while the simulator uses only the resolved settings.
#[derive(Debug)]
pub struct ResolvedStrategy {
    pub(super) spec: StrategySpec,
    pub(super) is_from_v1: bool,
    pub(super) timeframe: Timeframe,
    pub(super) select: ResolvedSelect,
    pub(super) sizing: Sizing,
    pub(super) budget: BudgetSpec,
    pub(super) filters: Vec<String>,
    pub(super) rebalance_config: RebalanceConfig,
    pub(super) accounting: AccountingMode,
    execution: ExecutionConfig,
}

#[derive(Debug)]
pub(super) struct ResolvedSelect {
    pub long: Option<SelectionRule>,
    pub short: Option<SelectionRule>,
    pub v1_match_long: bool,
}

impl ResolvedStrategy {
    pub fn execution(&self) -> &ExecutionConfig {
        &self.execution
    }

    pub fn filters(&self) -> &[String] {
        &self.filters
    }
}

struct StrategyParts {
    select: SelectSpec,
    sizing: SizingSpec,
    budget: BudgetSpec,
    rebalance_config: RebalanceConfig,
    v1_match_long: bool,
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

/// Resolve either contract against the execution preset/overrides and the effective panel frequency.
pub fn resolve_strategy(
    spec: &StrategySpec,
    mut execution: ExecutionConfig,
    market: &str,
    timeframe: Timeframe,
) -> Result<ResolvedStrategy> {
    resolve_timeframe(spec.timeframe, Some(timeframe))?;
    let portfolio = &spec.portfolio;
    validate_rebalance_config(portfolio.rebalance_config.as_ref())?;
    let (parts, is_from_v1) = match spec.spec_version.unwrap_or(1) {
        1 => (upgrade_v1(portfolio)?, true),
        2 => (read_v2(portfolio)?, false),
        version => bail!("strategy.spec_version must be 1 or 2, got {version}"),
    };

    let SelectSpec::Rank { long, short } = parts.select;
    if let Some(SelectionRule::TopNBuffer { entry_n, keep_n }) = &long {
        ensure!(
            *entry_n >= 1 && entry_n <= keep_n,
            "top_n_buffer requires 1 <= entry_n <= keep_n"
        );
        ensure!(
            short.is_none() && !parts.v1_match_long,
            "top_n_buffer requires long_only direction"
        );
    }
    ensure!(
        !matches!(short, Some(SelectionRule::TopNBuffer { .. })),
        "top_n_buffer requires long_only direction",
    );

    let sizing = match parts.sizing {
        SizingSpec::Equal => Sizing::Equal,
        SizingSpec::Signal => Sizing::Signal,
        SizingSpec::InvVol { window } => Sizing::InvVol {
            window: timeframe
                .parse_window_bars(&window, market)
                .map_err(|error| anyhow!("portfolio.sizing.window: {error}"))?,
        },
    };

    let accounting = if is_from_v1 {
        let mode = if execution.account.is_some() {
            AccountingMode::Shares
        } else {
            AccountingMode::Weights
        };
        // Preserve the omitted key on v1 execution records.
        execution.accounting = execution.accounting.map(|_| mode);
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

    execution.constraints = crate::constraints::resolve(
        execution.constraints.as_ref(),
        market,
        execution.account.is_some(),
    )?;

    Ok(ResolvedStrategy {
        spec: spec.clone(),
        is_from_v1,
        timeframe,
        select: ResolvedSelect {
            long,
            short,
            v1_match_long: parts.v1_match_long,
        },
        sizing,
        budget: parts.budget,
        filters: portfolio.filters.clone(),
        rebalance_config: parts.rebalance_config,
        accounting,
        execution,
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

    let v1_match_long = matches!(direction, Direction::LongShort);
    let gross_max = if v1_match_long && portfolio.allow_leverage.unwrap_or(false) {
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
        select: SelectSpec::Rank {
            long: Some(selection),
            short: None,
        },
        sizing,
        budget: BudgetSpec {
            gross_max: Some(gross_max),
            max_position_weight: Some(portfolio.max_position_weight),
        },
        rebalance_config,
        v1_match_long,
    })
}

fn read_v2(portfolio: &PortfolioConfig) -> Result<StrategyParts> {
    ensure!(
        portfolio.direction.is_none()
            && portfolio.selection.is_none()
            && portfolio.weighting.is_none()
            && portfolio.rebalance.is_none()
            && portfolio.allow_leverage.is_none(),
        "v2 portfolio cannot contain direction, selection, weighting, rebalance, or allow_leverage",
    );
    let select = portfolio
        .select
        .clone()
        .ok_or_else(|| anyhow!("v2 portfolio requires select"))?;
    ensure!(
        !matches!(
            select,
            SelectSpec::Rank {
                long: None,
                short: None
            }
        ),
        "portfolio.select rank requires a long or short rule",
    );
    let sizing = portfolio
        .sizing
        .clone()
        .ok_or_else(|| anyhow!("v2 portfolio requires sizing"))?;
    let budget = portfolio.budget.clone().unwrap_or_default();
    for (name, value) in [
        ("gross_max", budget.gross_max),
        ("max_position_weight", budget.max_position_weight),
    ] {
        if let Some(value) = value {
            ensure!(
                value.is_finite() && value > 0.0,
                "portfolio.budget.{name} must be finite and greater than 0"
            );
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
        budget,
        rebalance_config,
        v1_match_long: false,
    })
}
