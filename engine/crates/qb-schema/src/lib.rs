pub mod secrets;
pub mod sha256;
pub use sha256::{Sha256, sha256_bytes, sha256_hex};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Workspace-level metadata returned to clients and agents.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceInfo {
    pub name: String,
    pub root_dir: String,
    pub base_currency: String,
    /// Universe used when a request does not name one.
    pub default_universe: Option<String>,
    /// Path of the global data registry shared by all research projects.
    pub registry_path: String,
    pub sources: Vec<SourceInfo>,
    pub universes: Vec<UniverseInfo>,
    pub markets: Vec<MarketInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<WorkspaceTrustInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceTrustReason {
    NeverTrusted,
    RegistryChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CustomAdapterCommand {
    pub source_id: String,
    pub adapter_path: String,
    pub argv: Vec<String>,
    pub data_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceTrustInfo {
    pub trusted: bool,
    pub has_local_registry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<WorkspaceTrustReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_adapters: Vec<CustomAdapterCommand>,
}

/// What a data source covers.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Coverage {
    pub symbols: usize,
    pub date_range: [String; 2],
}

/// Whether a registered source can be used in this workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    #[default]
    Active,
    Conflict,
    Unavailable,
}

impl SourceStatus {
    pub fn is_active(&self) -> bool {
        *self == Self::Active
    }
}

/// A registered data source (raw data read in place through an adapter).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SourceInfo {
    pub id: String,
    pub name: String,
    /// `US` / `CN` / `HK` / `CRYPTO`.
    pub market: String,
    /// `1w` / `1d` / `4h` / `1h` / `15m` / `5m` / `1m`, or `events`.
    pub frequency: String,
    pub timezone: String,
    pub currency: String,
    /// `raw` / `split` / `total_return`.
    pub adjustment: String,
    /// Raw data location.
    pub path: String,
    /// `standard` or the path of a custom adapter executable.
    pub adapter: String,
    /// Bar fields the adapter provides (empty until the adapter has been started).
    pub fields: Vec<String>,
    /// Categorical (string) bar fields the adapter provides (disjoint from `fields`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categorical_fields: Vec<String>,
    /// `by_symbol` / `by_time`.
    pub natural_order: Option<String>,
    /// Point-in-time membership tables the adapter can serve.
    pub memberships: Vec<String>,
    pub coverage: Option<Coverage>,
    /// Last adapter error, if the source could not be started or read.
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "SourceStatus::is_active")]
    pub status: SourceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicting_fields: Vec<String>,
}

/// A named set of instruments inside one market.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UniverseInfo {
    pub id: String,
    pub name: String,
    pub market: String,
    /// `static` / `membership` / `all`.
    pub kind: String,
    /// For `membership` / `all`: the source that defines membership.
    pub source: Option<String>,
    /// For `membership`: the membership table name.
    pub membership: Option<String>,
    /// For `static`: the fixed list.
    pub symbols: Vec<String>,
}

/// Per-market defaults.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MarketInfo {
    pub market: String,
    pub primary_source: Option<String>,
    pub default_benchmark: String,
    pub execution: ExecutionConfig,
}

/// One instrument offered by a source.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InstrumentInfo {
    /// Global id `MARKET:CODE`.
    pub id: String,
    pub source_id: String,
    pub start: String,
    pub end: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortable: Option<bool>,
}

/// Source definition for a factor: either an engine-native DSL expression or an external artifact.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FactorSource {
    Dsl {
        expression: String,
    },
    Artifact {
        path: String,
        #[serde(default = "default_date_col")]
        date_col: String,
        #[serde(default = "default_symbol_col")]
        symbol_col: String,
        #[serde(default = "default_value_col")]
        value_col: String,
    },
}

fn default_date_col() -> String {
    "date".to_string()
}
fn default_symbol_col() -> String {
    "symbol".to_string()
}
fn default_value_col() -> String {
    "value".to_string()
}

/// Declarative factor definition shared across UI, Engine, and Agents.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FactorSpec {
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_category")]
    pub category: String,
    pub source: FactorSource,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_creator")]
    pub created_by: String,
    /// Derived by the engine for DSL factors: standard fields the expression reads.
    #[serde(default)]
    pub requires: Vec<String>,
    /// Derived by the engine for DSL factors.
    #[serde(default)]
    pub scope: Option<FactorScope>,
    /// Recorded by the engine for artifact factors: what the file covers.
    #[serde(default)]
    pub coverage: Option<Coverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_factor_id: Option<String>,
}

/// Whether a factor needs a universe (`cross_sectional`) or works on any single instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FactorScope {
    TimeSeries,
    CrossSectional,
}

fn default_version() -> String {
    "1.0.0".to_string()
}
fn default_category() -> String {
    "custom".to_string()
}
fn default_creator() -> String {
    "user".to_string()
}

/// Request to evaluate a factor on a universe x source x window.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct FactorEvalRequest {
    /// Defaults to the workspace's default universe.
    #[serde(default)]
    pub universe_id: Option<String>,
    /// Defaults to the market's primary source.
    #[serde(default)]
    pub source_id: Option<String>,
    /// Target bar timeframe. Defaults to the source's native frequency (`1d` or `4h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    /// `[start, end]`, inclusive; defaults to everything the source has.
    #[serde(default)]
    pub window: Option<[String; 2]>,
    #[serde(default = "default_forward_days")]
    pub forward_days: usize,
    #[serde(default = "default_quantiles")]
    pub quantiles: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis_id: Option<String>,
}

/// Pairwise correlation of several factors on one universe / source / window.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FactorCorrelationRequest {
    pub factor_ids: Vec<String>,
    #[serde(default)]
    pub universe_id: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    /// Target bar timeframe. Defaults to the source's native frequency (`1d` or `4h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    #[serde(default)]
    pub window: Option<[String; 2]>,
    #[serde(default = "default_forward_days")]
    pub forward_days: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FactorCorrelation {
    pub factor_ids: Vec<String>,
    pub universe_id: String,
    pub source_id: String,
    pub window: [String; 2],
    pub forward_days: usize,
    /// Dates sampled (every `forward_days`, so forward returns do not overlap).
    pub sample_dates: usize,
    /// [i][j]: mean over sampled dates of the cross-sectional rank correlation of factor i and j values.
    pub value_corr: Vec<Vec<f64>>,
    /// [i][j]: correlation of factor i and j daily Rank IC series.
    pub ic_corr: Vec<Vec<f64>>,
    /// Mean Rank IC of each factor on the sampled dates.
    pub mean_rank_ic: Vec<f64>,
}

fn default_forward_days() -> usize {
    5
}
fn default_quantiles() -> usize {
    5
}

/// Evaluation summary for a single factor on a universe x source x window.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FactorEvaluation {
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub excluded_segment_labels:Option<usize>,
    pub factor_id: String,
    pub universe_id: String,
    pub source_id: String,
    pub window: [String; 2],
    pub forward_days: usize,
    pub mean_ic: f64,
    pub std_ic: f64,
    pub icir: f64,
    pub mean_rank_ic: f64,
    pub rank_icir: f64,
    pub ic_positive_ratio: f64,
    pub avg_daily_turnover: f64,
    pub quantile_cagr: Vec<f64>,
    pub long_short_cagr: f64,
    pub ic_series: Vec<DateValuePoint>,
    pub quantile_curves: Vec<QuantileCurve>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DateValuePoint {
    pub date: String,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct QuantileCurve {
    pub quantile: usize,
    pub label: String,
    pub points: Vec<DateValuePoint>,
}

/// Weighted factor input inside a strategy.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SignalWeight {
    pub factor_id: String,
    pub weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    LongOnly,
    LongShort,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SelectionRule {
    TopN { n: usize },
    TopPct { pct: f64 },
    Threshold { min_score: f64 },
    TopNBuffer { entry_n: usize, keep_n: usize },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShortSelectionRule {
    TopN { n: usize },
    TopPct { pct: f64 },
    Threshold { min_score: f64 },
    TopNBuffer { entry_n: usize, keep_n: usize },
    MatchLong,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WeightingScheme {
    Equal,
    InvVol20d,
    SignalProportional,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebalanceSchedule {
    Daily,
    WeeklyMon,
    MonthlyFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalendarPeriod {
    Day,
    Week,
    Month,
    Quarter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RebalanceTrigger {
    EveryNBars { n: u32 },
    Calendar { period: CalendarPeriod, nth_bar: i32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RebalanceConfig {
    pub schedule: RebalanceTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_trigger: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trade_weight: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleTimeInForce {
    #[default]
    NextBar,
    Gtc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleOrderSpec {
    Market,
    Stop {
        price: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tif: Option<RuleTimeInForce>,
    },
    Limit {
        price: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tif: Option<RuleTimeInForce>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RuleClause {
    pub when: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<RuleOrderSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SelectSpec {
    Rank {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        long: Option<SelectionRule>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        short: Option<ShortSelectionRule>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group_by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        per_group_n: Option<usize>,
    },
    Rule {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_long: Option<RuleClause>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_short: Option<RuleClause>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_long: Option<RuleClause>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_short: Option<RuleClause>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CovarianceMethod {
    #[default]
    Diag,
    Full,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SizingSpec {
    Equal,
    Signal,
    InvVol { window: String },
    RiskParity {
        window: String,
        #[serde(default)]
        cov: CovarianceMethod,
    },
    Fixed { weights: BTreeMap<String, f64> },
    VolTarget { annual: f64, window: String },
    AtrRisk { risk_per_trade: f64, atr_window: String, stop_atr: f64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TargetVolSpec {
    pub annual: f64,
    pub window: String,
    pub max_leverage: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BudgetSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gross_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_vol: Option<TargetVolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_position_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_group_weight: Option<BTreeMap<String, f64>>,
    /// Two-sided turnover: the sum of absolute changes from drifted weights to target weights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turnover: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OverlayRule {
    /// DSL condition evaluated at the decision close.
    pub when: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Target exposure in the inclusive range [0, 1].
    pub exposure: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScaleAction {
    AddUnits { units: f64, max_units: f64 },
    Reduce { fraction: f64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScaleRule {
    pub when: String,
    pub action: ScaleAction,
    #[serde(default)]
    pub once: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<RuleOrderSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExitAction {
    Close,
    Reduce { fraction: f64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CooldownSpec {
    Bars { n: u32 },
    NextRebalance,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExitRule {
    Signal {
        when: String,
        action: ExitAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        order: Option<RuleOrderSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cooldown: Option<CooldownSpec>,
    },
    Order {
        order: RuleOrderSpec,
        action: ExitAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cooldown: Option<CooldownSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PortfolioConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<SelectionRule>,
    /// DSL filter expressions evaluated on decision bar `t`; a symbol passes iff every filter evaluates to `> 0.0` (`NaN` fails).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlay: Vec<OverlayRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scale: Vec<ScaleRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exit: Vec<ExitRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weighting: Option<WeightingScheme>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebalance: Option<RebalanceSchedule>,
    /// Structured rebalance trigger configuration. When set, overrides and ignores the legacy `rebalance` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebalance_config: Option<RebalanceConfig>,
    #[serde(default = "default_max_weight")]
    pub max_position_weight: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_leverage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<SelectSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<SizingSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSpec>,
}

fn default_max_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FillPrice {
    NextOpen,
    NextClose,
    VwapNext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountingMode {
    Weights,
    Shares,
}

pub const DEFAULT_V2_ACCOUNTING: AccountingMode = AccountingMode::Shares;
pub const DEFAULT_V2_SHARES_CONSTRAINTS_PRESET: bool = true;
pub const DEFAULT_V2_INITIAL_CAPITAL: f64 = 1_000_000.0;

/// Enable a share-based account with capital in account currency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AccountConfig {
    pub initial_capital: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_margin_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance_margin_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImpactModel {
    Sqrt { k: f64 },
}

/// Optional market rules for the share-based account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MarketConstraints {
    /// When true (default), unset fields inherit the market preset.
    #[serde(default = "default_true")]
    pub preset: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t_plus_one: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot_size: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_notional: Option<f64>,
}

fn default_true() -> bool {
    true
}

/// Resolved execution rules: the market preset with the strategy's overrides applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionConfig {
    #[serde(default = "default_signal_lag")]
    pub signal_lag_bars: usize,
    #[serde(default = "default_fill_price")]
    pub fill_price: FillPrice,
    #[serde(default)]
    pub commission_bps: f64,
    #[serde(default = "default_slippage_bps")]
    pub slippage_bps: f64,
    #[serde(default = "default_spread_bps")]
    pub spread_bps: f64,
    /// Annualized risk-free cash rate (e.g. `0.04` for 4%/yr); accrues on uninvested cash and is subtracted in Sharpe/Sortino.
    #[serde(default)]
    pub cash_rate_annual: f64,
    /// Annualized short borrow fee rate (e.g. `0.03` for 3%/yr). Requires `account` and is overridden per bar by a panel `borrow_rate` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borrow_rate_annual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_rules: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_rebate_rate_annual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting: Option<AccountingMode>,
    /// Minimum commission per fill, in account currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_commission: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact: Option<ImpactModel>,
    /// Maximum share of a symbol’s traded amount per fill bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_participation: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<MarketConstraints>,
}

fn default_signal_lag() -> usize {
    1
}
fn default_fill_price() -> FillPrice {
    FillPrice::NextOpen
}
fn default_slippage_bps() -> f64 {
    5.0
}
fn default_spread_bps() -> f64 {
    2.0
}

impl ExecutionConfig {
    /// Market default (docs/06 §3.5). All markets fill at the next bar's open after a one-bar signal lag.
    pub fn preset(market: &str) -> Self {
        let (commission_bps, slippage_bps, spread_bps) = match market {
            "CN" => (3.0, 5.0, 2.0),
            "HK" => (8.0, 5.0, 5.0),
            "CRYPTO" => (10.0, 5.0, 2.0),
            _ => (0.0, 5.0, 2.0),
        };
        ExecutionConfig {
            signal_lag_bars: 1,
            fill_price: FillPrice::NextOpen,
            commission_bps,
            slippage_bps,
            spread_bps,
            cash_rate_annual: 0.0,
            borrow_rate_annual: None,
            boundary_rules: Some(1),
            short_rebate_rate_annual: Some(0.0),
            account: None,
            accounting: None,
            min_commission: None,
            impact: None,
            max_participation: None,
            constraints: None,
        }
    }

    pub fn with_overrides(mut self, o: &ExecutionOverrides) -> Self {
        if let Some(v) = o.signal_lag_bars {
            self.signal_lag_bars = v;
        }
        if let Some(v) = &o.fill_price {
            self.fill_price = v.clone();
        }
        if let Some(v) = o.commission_bps {
            self.commission_bps = v;
        }
        if let Some(v) = o.slippage_bps {
            self.slippage_bps = v;
        }
        if let Some(v) = o.spread_bps {
            self.spread_bps = v;
        }
        if let Some(v) = o.cash_rate_annual {
            self.cash_rate_annual = v;
        }
        if let Some(v) = o.short_rebate_rate_annual {
            self.short_rebate_rate_annual = Some(v);
        }
        if let Some(v) = o.borrow_rate_annual {
            self.borrow_rate_annual = Some(v);
        }
        if let Some(v) = &o.account {
            self.account = Some(v.clone());
        }
        if let Some(v) = o.accounting {
            self.accounting = Some(v);
        }
        if let Some(v) = o.min_commission {
            self.min_commission = Some(v);
        }
        if let Some(v) = &o.impact {
            self.impact = Some(v.clone());
        }
        if let Some(v) = o.max_participation {
            self.max_participation = Some(v);
        }
        if let Some(v) = &o.constraints {
            self.constraints = Some(v.clone());
        }
        self
    }
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self::preset("US")
    }
}

/// Default benchmark of a market (docs/06 §3.5).
pub fn default_benchmark(market: &str) -> &'static str {
    match market {
        "CN" => "CN:000300.SH",
        "HK" => "HK:2800",
        "CRYPTO" => "CRYPTO:BTC-USDT",
        _ => "US:SPY",
    }
}

/// Trading bars per year for a market's daily calendar (used for annualizing CAGR, volatility, Sharpe, and IC).
pub fn trading_days_per_year(market: &str) -> f64 {
    match market {
        "CRYPTO" => 365.0,
        "CN" => 242.0,
        "HK" => 246.0,
        _ => 252.0,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub enum Timeframe {
    #[serde(rename = "4h")]
    H4,
    #[default]
    #[serde(rename = "1d")]
    D1,
    #[serde(rename = "1w")]
    W1,
}

impl std::fmt::Display for Timeframe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::H4 => "4h",
            Self::D1 => "1d",
            Self::W1 => "1w",
        })
    }
}

impl std::str::FromStr for Timeframe {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "4h" => Ok(Self::H4),
            "1d" => Ok(Self::D1),
            "1w" => Ok(Self::W1),
            _ => Err(format!("unsupported timeframe '{value}', expected 4h, 1d, or 1w")),
        }
    }
}

/// Trading bars per year for annualized metrics.
pub fn bars_per_year(market: &str, timeframe: Timeframe) -> f64 {
    match timeframe {
        Timeframe::D1 => trading_days_per_year(market),
        Timeframe::W1 => 52.0,
        Timeframe::H4 => match market {
            "CRYPTO" => 2190.0,
            "CN" => 484.0,
            "HK" => 492.0,
            _ => 504.0,
        },
    }
}

/// Trading bars per calendar/trading day for duration-literal conversion.
/// Returns `None` for weekly (`1w`) panels where day-level durations are finer than one bar.
pub fn bars_per_day(market: &str, timeframe: Timeframe) -> Option<usize> {
    match timeframe {
        Timeframe::D1 => Some(1),
        Timeframe::H4 => Some(match market {
            "CRYPTO" => 6,
            _ => 2, // US, CN, HK: 2 session-anchored 4h bars per trading day
        }),
        Timeframe::W1 => None,
    }
}

impl Timeframe {
    /// Parse a positive bar count or a trading-day/week duration on the given panel.
    pub fn parse_window_bars(self, window: &str, market: &str) -> Result<usize, String> {
        let (digits, unit) = match window.as_bytes().last() {
            Some(b'd' | b'w') => window.split_at(window.len() - 1),
            _ => (window, ""),
        };
        let count = digits.parse::<usize>().ok()
            .filter(|&count| count > 0 && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or_else(|| format!("invalid window '{window}': expected a positive integer bar count, Nd, or Nw"))?;
        if unit.is_empty() || (unit == "w" && self == Self::W1) {
            return Ok(count);
        }
        let per_day = bars_per_day(market, self)
            .ok_or_else(|| "day duration is finer than the 1w panel timeframe".to_string())?;
        let days = match (unit, market) {
            ("w", "CRYPTO") => 7,
            ("w", _) => 5,
            _ => 1,
        };
        count.checked_mul(days).and_then(|days| days.checked_mul(per_day))
            .ok_or_else(|| "duration window overflows the bar count".to_string())
    }
}

#[test]
fn spec_window_bars_matches_dsl_durations() {
    assert_eq!(Timeframe::W1.parse_window_bars("20", "US"), Ok(20));
    assert_eq!(Timeframe::D1.parse_window_bars("60d", "US"), Ok(60));
    assert_eq!(Timeframe::H4.parse_window_bars("60d", "US"), Ok(120));
    assert_eq!(Timeframe::D1.parse_window_bars("2w", "US"), Ok(10));
    assert_eq!(Timeframe::H4.parse_window_bars("2w", "CRYPTO"), Ok(84));
    assert_eq!(Timeframe::W1.parse_window_bars("2w", "US"), Ok(2));
    assert!(Timeframe::W1.parse_window_bars("5d", "US").unwrap_err().contains("finer than the 1w"));
    for invalid in ["", "0", "0d", "-1", "+1", "1.5", "4h", "２", "2 d"] {
        assert!(Timeframe::D1.parse_window_bars(invalid, "US").unwrap_err().contains("positive integer"), "{invalid}");
    }
    assert!(Timeframe::D1.parse_window_bars(&format!("{}w", usize::MAX), "US").unwrap_err().contains("overflows"));
}

#[test]
fn bars_per_day_matches_market_calendars() {
    for (market, h4, annual_h4) in [
        ("US", 2, 504.0),
        ("CN", 2, 484.0),
        ("HK", 2, 492.0),
        ("CRYPTO", 6, 2190.0),
    ] {
        assert_eq!(bars_per_day(market, Timeframe::D1), Some(1), "{market}");
        assert_eq!(bars_per_day(market, Timeframe::H4), Some(h4), "{market}");
        assert_eq!(bars_per_day(market, Timeframe::W1), None, "{market}");
        assert_eq!(bars_per_year(market, Timeframe::H4), annual_h4, "{market}");
        assert_eq!(
            bars_per_year(market, Timeframe::H4),
            bars_per_day(market, Timeframe::H4).unwrap() as f64 * trading_days_per_year(market),
            "{market}"
        );
    }
}

/// Strategy-level changes to the market's execution preset. Unset fields keep the preset.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_lag_bars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_price: Option<FillPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commission_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slippage_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash_rate_annual: Option<f64>,
    /// Annualized short borrow fee rate (e.g. `0.03` for 3%/yr). Requires `account` and is overridden per bar by a panel `borrow_rate` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borrow_rate_annual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_rebate_rate_annual: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting: Option<AccountingMode>,
    /// Minimum commission per fill, in account currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_commission: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact: Option<ImpactModel>,
    /// Maximum share of a symbol’s traded amount per fill bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_participation: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<MarketConstraints>,
}

/// In-sample and optional out-of-sample date ranges, inclusive.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunWindow {
    pub in_sample: [String; 2],
    /// Optional out-of-sample range. Omit (or pass `["", ""]`) for a single-window run.
    #[serde(default)]
    pub out_of_sample: [String; 2],
}

impl RunWindow {
    pub fn has_oos(&self) -> bool {
        !self.out_of_sample[0].is_empty() && !self.out_of_sample[1].is_empty()
    }
    pub fn start(&self) -> &str {
        &self.in_sample[0]
    }
    pub fn end(&self) -> &str {
        if self.has_oos() { &self.out_of_sample[1] } else { &self.in_sample[1] }
    }
}

/// Request to run a strategy: this is where data gets bound.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BacktestRequest {
    pub strategy: StrategySpec,
    /// Defaults to the workspace's default universe.
    #[serde(default)]
    pub universe_id: Option<String>,
    /// Defaults to the market's primary source.
    #[serde(default)]
    pub source_id: Option<String>,
    /// Target bar timeframe. Defaults to the source's native frequency (`1d` or `4h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    pub window: RunWindow,
    /// Global instrument id; defaults to the market's benchmark (e.g. `US:SPY`).
    #[serde(default)]
    pub benchmark: Option<String>,
    #[serde(default = "default_cost_grid")]
    pub cost_sensitivity_bps: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis_id: Option<String>,
}

fn default_cost_grid() -> Vec<f64> {
    vec![0.0, 5.0, 10.0, 20.0]
}

/// Complete declarative specification of a factor-combination strategy.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StrategySpec {
    /// Omitted for v1 strategies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub change_note: String,
    #[serde(default)]
    pub signals: Vec<SignalWeight>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subprocess: Option<SubprocessSpec>,
    pub portfolio: PortfolioConfig,
    /// Changes to the market's execution preset; data, universe and window are given per run.
    #[serde(default)]
    pub execution_overrides: ExecutionOverrides,
    #[serde(default = "default_creator")]
    pub created_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubprocessSpec {
    #[schemars(regex(pattern = "^[a-z0-9_-]{1,64}$"))]
    pub strategy_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 600000))]
    pub timeout_ms: Option<u64>,
}

/// Research evidence verdict matching strict scientific discipline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Supported,
    Unsupported,
    InsufficientEvidence,
    Unreviewed,
}

/// Tracks out-of-sample data snooping exposure.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SnoopingGuard {
    pub oos_window: [String; 2],
    pub oos_access_count: u64,
    pub is_truly_unseen: bool,
    pub compliance_warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PerformanceMetrics {
    pub total_return: f64,
    pub cagr: f64,
    pub annual_vol: f64,
    pub sharpe: f64,
    pub sortino: f64,
    pub max_dd: f64,
    pub calmar: f64,
    pub turnover_annual: f64,
    pub win_rate: f64,
    pub trade_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunMetricsBundle {
    pub full: PerformanceMetrics,
    pub in_sample: PerformanceMetrics,
    pub out_of_sample: PerformanceMetrics,
    pub benchmark_full: PerformanceMetrics,
    pub benchmark_oos: PerformanceMetrics,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CostSensitivityPoint {
    pub total_bps: f64,
    pub full_cagr: f64,
    pub full_sharpe: f64,
    pub oos_cagr: f64,
    pub oos_sharpe: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct YearlyReturnRow {
    pub year: i32,
    pub strategy_return: f64,
    pub benchmark_return: f64,
    pub excess_return: f64,
    pub max_dd: f64,
}

/// Immutable record of one backtest execution.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BacktestRunSummary {
    pub run_id: String,
    pub strategy_id: String,
    pub strategy_name: String,
    #[serde(default)]
    pub universe_id: String,
    #[serde(default)]
    pub source_id: String,
    /// Bar timeframe of this run. Absent in runs saved before M5.1b (treated as `1d`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    #[serde(default)]
    pub window: RunWindow,
    #[serde(default)]
    pub benchmark: String,
    /// Execution rules actually used (preset + overrides).
    #[serde(default)]
    pub execution: ExecutionConfig,
    pub parent_run_id: Option<String>,
    pub change_note: String,
    pub created_at: String,
    pub created_by: String,
    pub verdict: Verdict,
    pub verdict_reason: String,
    pub snooping_guard: SnoopingGuard,
    pub metrics: RunMetricsBundle,
    pub cost_sensitivity: Vec<CostSensitivityPoint>,
    pub yearly_returns: Vec<YearlyReturnRow>,
    pub spec: StrategySpec,
    /// Set for runs brought in from outside the engine (`qb import-run`); absent for engine backtests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RunOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Actor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<RunPurpose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_assumptions: Option<ExecutionAssumptionsSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combo_index: Option<u32>,
}

/// Ephemeral backtest result returned by `/api/v1/runs/preview` for UI Live Sandbox sliders (never saved to SQLite).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BacktestPreview {
    pub summary: BacktestRunSummary,
    pub equity_curve: Vec<EquityPoint>,
}

/// Where an imported run came from and how much of it the engine recomputed.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunOrigin {
    pub kind: RunOriginKind,
    /// File the run was imported from (absolute path).
    pub path: String,
    /// Research folder or report the file belongs to, when known.
    #[serde(default)]
    pub report: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunOriginKind {
    /// Daily target weights replayed by the engine on a registered source: curve, trades and costs are the engine's.
    Weights,
    /// Only an equity (or return) series: the engine recomputes metrics; there are no trades.
    Equity,
}

/// `POST /api/v1/runs/import`: bring an existing result into the run list.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImportRunRequest {
    pub name: String,
    /// Defaults to a slug of `name`.
    #[serde(default)]
    pub strategy_id: Option<String>,
    #[serde(default)]
    pub change_note: String,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default = "default_import_creator")]
    pub created_by: String,
    /// Research folder or report this result comes from (shown with the run).
    #[serde(default)]
    pub report: Option<String>,
    /// Market data to replay weights on / take the benchmark from. Defaults like a backtest.
    #[serde(default)]
    pub universe_id: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    pub window: RunWindow,
    #[serde(default)]
    pub benchmark: Option<String>,
    /// Exactly one of `weights` / `equity`.
    #[serde(default)]
    pub weights: Option<ImportWeights>,
    #[serde(default)]
    pub equity: Option<ImportEquity>,
    #[serde(default)]
    pub execution_overrides: ExecutionOverrides,
    #[serde(default = "default_cost_grid")]
    pub cost_sensitivity_bps: Vec<f64>,
}

fn default_import_creator() -> String {
    "import".into()
}

/// A CSV with a `date` column and one column per instrument: the target weight decided at that day's close.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImportWeights {
    pub path: String,
    /// Multiply every weight by this. `equal` (= 1 / number of instrument columns) turns per-instrument
    /// 0/1 positions into an equal-weight portfolio.
    #[serde(default)]
    pub scale: Option<WeightScale>,
    /// Instrument columns to leave out.
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum WeightScale {
    Factor(f64),
    Named(String),
}

/// A CSV with a `date` column and a column holding equity (any starting level) or daily returns.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImportEquity {
    pub path: String,
    pub column: String,
    #[serde(default)]
    pub values: EquityValues,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EquityValues {
    #[default]
    Equity,
    Returns,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EquityPoint {
    pub date: String,
    /// Normalized net asset value. For a share-based account, equity divided by initial capital.
    pub equity: f64,
    pub drawdown: f64,
    pub benchmark_equity: f64,
    pub benchmark_drawdown: f64,
    pub daily_return: f64,
    pub gross_exposure: f64,
    /// Settled cash in account currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash: Option<f64>,
    /// Initial margin occupied at the bar close, in account currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_used: Option<f64>,
    /// Sum of signed position values divided by equity at the fill reference, before fees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_exposure: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TradeSide {
    Buy,
    Sell,
}

// Keep the frozen v1 record representation for legacy result fingerprints.
impl std::fmt::Debug for TradeRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut record = f.debug_struct("TradeRecord");
        record.field("id", &self.id).field("run_id", &self.run_id)
            .field("date", &self.date).field("symbol", &self.symbol)
            .field("side", &self.side).field("price", &self.price)
            .field("weight_before", &self.weight_before).field("weight_after", &self.weight_after)
            .field("weight_delta", &self.weight_delta).field("realized_pnl_pct", &self.realized_pnl_pct)
            .field("holding_days", &self.holding_days).field("reason", &self.reason)
            .field("quantity", &self.quantity).field("partial", &self.partial);
        if let Some(segment) = &self.segment { record.field("segment", segment); }
        record.finish()
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct TradeRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<SegmentFill>,
    pub id: String,
    pub run_id: String,
    pub date: String,
    pub symbol: String,
    pub side: TradeSide,
    pub price: f64,
    pub weight_before: f64,
    pub weight_after: f64,
    pub weight_delta: f64,
    pub realized_pnl_pct: Option<f64>,
    pub holding_days: Option<usize>,
    pub reason: String,
    /// Signed shares or contracts: positive for buys and negative for sells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<f64>,
    /// True if the fill leaves an executable remainder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SegmentFill {
    pub source: String,
    pub segment_id: String,
    pub price_date: String,
    pub stale_sessions: usize,
    pub missing_streak: usize,
    pub fee: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunSymbolSummary {
    pub symbol: String,
    pub trade_count: usize,
    pub closed_count: usize,
    pub win_rate: Option<f64>,
    pub cum_realized_pnl: Option<f64>,
    pub ending_weight: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OhlcvBar {
    pub time: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub dividend: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationSeverity {
    Info,
    Positive,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChartAnnotation {
    pub id: String,
    pub run_id: Option<String>,
    pub symbol: String,
    pub time: String,
    pub author: String,
    pub severity: AnnotationSeverity,
    pub title: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChartValuePoint {
    pub date: String,
    /// Null when the series has no finite value at this bar.
    pub value: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SubSeries {
    pub id: String,
    pub name: String,
    pub points: Vec<ChartValuePoint>,
}

/// Complete chart payload for TradingView Lightweight Charts.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChartBundle {
    pub source_id: String,
    /// At `1m` / `5m` / `15m` / `1h`, candle `time` is the bar's open as UTC epoch seconds.
    #[serde(default = "default_frequency")]
    pub frequency: String,
    /// IANA timezone of the source (e.g. `America/New_York`, `Asia/Shanghai`, `UTC`).
    #[serde(default = "default_timezone")]
    pub timezone: String,
    /// Global instrument id.
    pub symbol: String,
    pub run_id: Option<String>,
    pub candles: Vec<OhlcvBar>,
    pub trades: Vec<TradeRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_trades: Option<usize>,
    pub annotations: Vec<ChartAnnotation>,
    pub overlays: Vec<SubSeries>,
    pub sub_series: Vec<SubSeries>,
}

fn default_frequency() -> String {
    "1d".into()
}

fn default_timezone() -> String {
    "America/New_York".into()
}

/// Shared Viewport Context reported by the macOS UI so Agents know what the human sees.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct UiContext {
    pub active_tab: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub universe_id: Option<String>,
    pub active_run_id: Option<String>,
    pub active_factor_id: Option<String>,
    /// Global instrument id on screen.
    #[serde(default, alias = "symbol")]
    pub instrument_id: Option<String>,
    pub visible_range: Option<[String; 2]>,
    pub brushed_range: Option<[String; 2]>,
    pub selected_trade_id: Option<String>,
    pub updated_at: String,
}

/// Command sent by an Agent (via Engine WS) to control the macOS UI viewport.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UiFocusCommand {
    pub tab: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    pub run_id: Option<String>,
    pub factor_id: Option<String>,
    /// Global instrument id to show.
    #[serde(default, alias = "symbol")]
    pub instrument_id: Option<String>,
    pub visible_range: Option<[String; 2]>,
    pub highlight_trade_id: Option<String>,
    pub message: Option<String>,
    /// Two or more factor ids: the 因子 tab shows their correlation.
    #[serde(default)]
    pub compare_factor_ids: Option<Vec<String>>,
    /// Two or more run ids: the 策略 tab shows them side by side.
    #[serde(default)]
    pub compare_run_ids: Option<Vec<String>>,
}

/// Real-time WebSocket event broadcast from Engine to all connected UIs.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineEvent {
    FactorRegistered { factor: FactorSpec },
    RunCompleted { run: BacktestRunSummary },
    VerdictUpdated { run_id: String, verdict: Verdict, reason: String },
    AnnotationAdded { annotation: ChartAnnotation },
    UiFocus { command: UiFocusCommand },
    UiContextUpdated { context: UiContext },
    /// An Agent tool call started (`active: true`) or finished, seen on requests tagged `x-qb-agent-tool`.
    AgentActivity { tool: String, active: bool },
}

/// Export all core JSON Schemas as a map of name -> JSON Value.
pub fn export_all_schemas() -> BTreeMap<String, serde_json::Value> {
    let mut map = BTreeMap::new();
    map.insert("WorkspaceInfo".into(), serde_json::to_value(schema_for!(WorkspaceInfo)).unwrap());
    map.insert("WorkspaceTrustInfo".into(), serde_json::to_value(schema_for!(WorkspaceTrustInfo)).unwrap());
    map.insert("WorkspaceTrustReason".into(), serde_json::to_value(schema_for!(WorkspaceTrustReason)).unwrap());
    map.insert("CustomAdapterCommand".into(), serde_json::to_value(schema_for!(CustomAdapterCommand)).unwrap());
    map.insert("SourceInfo".into(), serde_json::to_value(schema_for!(SourceInfo)).unwrap());
    map.insert("SourceStatus".into(), serde_json::to_value(schema_for!(SourceStatus)).unwrap());
    map.insert("DatasetInfo".into(), serde_json::to_value(schema_for!(DatasetInfo)).unwrap());
    map.insert("UniverseInfo".into(), serde_json::to_value(schema_for!(UniverseInfo)).unwrap());
    map.insert("InstrumentInfo".into(), serde_json::to_value(schema_for!(InstrumentInfo)).unwrap());
    map.insert("FactorEvalRequest".into(), serde_json::to_value(schema_for!(FactorEvalRequest)).unwrap());
    map.insert("BacktestRequest".into(), serde_json::to_value(schema_for!(BacktestRequest)).unwrap());
    map.insert("ImportRunRequest".into(), serde_json::to_value(schema_for!(ImportRunRequest)).unwrap());
    map.insert("FactorSpec".into(), serde_json::to_value(schema_for!(FactorSpec)).unwrap());
    map.insert("FactorEvaluation".into(), serde_json::to_value(schema_for!(FactorEvaluation)).unwrap());
    map.insert("FactorCorrelationRequest".into(), serde_json::to_value(schema_for!(FactorCorrelationRequest)).unwrap());
    map.insert("FactorCorrelation".into(), serde_json::to_value(schema_for!(FactorCorrelation)).unwrap());
    map.insert("StrategySpec".into(), serde_json::to_value(schema_for!(StrategySpec)).unwrap());
    map.insert("SubprocessSpec".into(), serde_json::to_value(schema_for!(SubprocessSpec)).unwrap());
    map.insert("BacktestRunSummary".into(), serde_json::to_value(schema_for!(BacktestRunSummary)).unwrap());
    map.insert("BacktestPreview".into(), serde_json::to_value(schema_for!(BacktestPreview)).unwrap());
    map.insert("TradeRecord".into(), serde_json::to_value(schema_for!(TradeRecord)).unwrap());
    map.insert("RunSymbolSummary".into(), serde_json::to_value(schema_for!(RunSymbolSummary)).unwrap());
    map.insert("ChartBundle".into(), serde_json::to_value(schema_for!(ChartBundle)).unwrap());
    map.insert("ChartAnnotation".into(), serde_json::to_value(schema_for!(ChartAnnotation)).unwrap());
    map.insert("UiContext".into(), serde_json::to_value(schema_for!(UiContext)).unwrap());
    map.insert("UiFocusCommand".into(), serde_json::to_value(schema_for!(UiFocusCommand)).unwrap());
    map.insert("EngineEvent".into(), serde_json::to_value(schema_for!(EngineEvent)).unwrap());
    map.insert(
        "PanelRequest".into(),
        serde_json::to_value(schema_for!(PanelRequest)).unwrap(),
    );
    map.insert(
        "BarsRequest".into(),
        serde_json::to_value(schema_for!(BarsRequest)).unwrap(),
    );
    map.insert("Hypothesis".into(), serde_json::to_value(schema_for!(Hypothesis)).unwrap());
    map.insert("Finding".into(), serde_json::to_value(schema_for!(Finding)).unwrap());
    map.insert("FactorEvalRecord".into(), serde_json::to_value(schema_for!(FactorEvalRecord)).unwrap());
    map.insert("OosGrant".into(), serde_json::to_value(schema_for!(OosGrant)).unwrap());
    map.insert("CreateHypothesisRequest".into(), serde_json::to_value(schema_for!(CreateHypothesisRequest)).unwrap());
    map.insert("CreateFindingRequest".into(), serde_json::to_value(schema_for!(CreateFindingRequest)).unwrap());
    map.insert("OosGrantRequest".into(), serde_json::to_value(schema_for!(OosGrantRequest)).unwrap());
    map.insert("HypothesisDetail".into(), serde_json::to_value(schema_for!(HypothesisDetail)).unwrap());
    map.insert("TrialCounts".into(), serde_json::to_value(schema_for!(TrialCounts)).unwrap());
    map.insert("DsrEstimate".into(), serde_json::to_value(schema_for!(DsrEstimate)).unwrap());
    map.insert("DsrReport".into(), serde_json::to_value(schema_for!(DsrReport)).unwrap());
    map.insert("ExecutionAssumptionsSummary".into(), serde_json::to_value(schema_for!(ExecutionAssumptionsSummary)).unwrap());
    map.insert("ExecutionAssumptionsFull".into(), serde_json::to_value(schema_for!(ExecutionAssumptionsFull)).unwrap());
    map.insert("PanelSnapshotHash".into(), serde_json::to_value(schema_for!(PanelSnapshotHash)).unwrap());
    map.insert("UniverseSnapshot".into(), serde_json::to_value(schema_for!(UniverseSnapshot)).unwrap());
    map.insert("MembershipRange".into(), serde_json::to_value(schema_for!(MembershipRange)).unwrap());
    map.insert("MembershipSource".into(), serde_json::to_value(schema_for!(MembershipSource)).unwrap());
    map.insert("ArtifactSnapshot".into(), serde_json::to_value(schema_for!(ArtifactSnapshot)).unwrap());
    map.insert("DatasetSnapshot".into(), serde_json::to_value(schema_for!(DatasetSnapshot)).unwrap());
    map.insert("RunEvidence".into(), serde_json::to_value(schema_for!(RunEvidence)).unwrap());
    map.insert("SubprocessSnapshot".into(), serde_json::to_value(schema_for!(SubprocessSnapshot)).unwrap());
    map.insert("LocalStrategyInfo".into(), serde_json::to_value(schema_for!(LocalStrategyInfo)).unwrap());
    map.insert("ReplayRequest".into(), serde_json::to_value(schema_for!(ReplayRequest)).unwrap());
    map.insert("ReplayResult".into(), serde_json::to_value(schema_for!(ReplayResult)).unwrap());
    map.insert("SweepAxis".into(), serde_json::to_value(schema_for!(SweepAxis)).unwrap());
    map.insert("SweepKind".into(), serde_json::to_value(schema_for!(SweepKind)).unwrap());
    map.insert("SweepStatus".into(), serde_json::to_value(schema_for!(SweepStatus)).unwrap());
    map.insert("SweepRowStatus".into(), serde_json::to_value(schema_for!(SweepRowStatus)).unwrap());
    map.insert("CreateSweepRequest".into(), serde_json::to_value(schema_for!(CreateSweepRequest)).unwrap());
    map.insert("SweepSummary".into(), serde_json::to_value(schema_for!(SweepSummary)).unwrap());
    map.insert("SweepComboRow".into(), serde_json::to_value(schema_for!(SweepComboRow)).unwrap());
    map.insert("MetricDistribution".into(), serde_json::to_value(schema_for!(MetricDistribution)).unwrap());
    map.insert("SweepAggregateStats".into(), serde_json::to_value(schema_for!(SweepAggregateStats)).unwrap());
    map.insert("SweepHeatmap".into(), serde_json::to_value(schema_for!(SweepHeatmap)).unwrap());
    map.insert("SweepDetail".into(), serde_json::to_value(schema_for!(SweepDetail)).unwrap());
    map.insert("StabilityReport".into(), serde_json::to_value(schema_for!(StabilityReport)).unwrap());
    map.insert("StabilityMetricRange".into(), serde_json::to_value(schema_for!(StabilityMetricRange)).unwrap());
    map.insert("StabilityPerturbationRow".into(), serde_json::to_value(schema_for!(StabilityPerturbationRow)).unwrap());
    map
}

/// Export a market panel as a long-form Arrow IPC stream.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PanelRequest {
    #[serde(default)]
    pub source_id: Option<String>,
    /// Target bar timeframe. Defaults to the source's native frequency (`1d` or `4h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    #[serde(default)]
    pub universe_id: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub fields: Vec<String>,
    #[serde(default)]
    pub extra_symbols: Vec<String>,
}

/// Export raw bars as a long-form Arrow IPC stream.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BarsRequest {
    pub source_id: String,
    /// At least one symbol and at most 500 distinct symbols.
    pub symbols: Vec<String>,
    /// Inclusive start, as a YYYY-MM-DD date or an RFC3339 timestamp.
    pub start: String,
    /// Inclusive end, as a YYYY-MM-DD date or an RFC3339 timestamp.
    pub end: String,
    /// Defaults to open, high, low, close and volume when omitted or empty.
    #[serde(default)]
    pub fields: Vec<String>,
    /// Maximum rows allowed, defaulting to 5,000,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u64>,
}

pub const DEFAULT_AGENT_OOS_BUDGET: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    Agent,
    Human,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunPurpose {
    #[default]
    Research,
    Robustness,
    Replay,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HypothesisStatus {
    #[default]
    Draft,
    Active,
    Supported,
    Rejected,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingVerdict {
    Supported,
    Rejected,
    Inconclusive,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Hypothesis {
    pub id: String,
    pub title: String,
    pub statement: String,
    pub family: String,
    pub status: HypothesisStatus,
    pub oos_budget: u64,
    pub oos_used: u64,
    pub created_by: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateHypothesisRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    pub statement: String,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Finding {
    pub id: String,
    pub hypothesis_id: String,
    pub verdict: FindingVerdict,
    pub summary: String,
    #[serde(default)]
    pub run_ids: Vec<String>,
    #[serde(default)]
    pub eval_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    pub created_by: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateFindingRequest {
    pub verdict: FindingVerdict,
    pub summary: String,
    #[serde(default)]
    pub run_ids: Vec<String>,
    #[serde(default)]
    pub eval_ids: Vec<String>,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OosGrantRequest {
    /// The number of additional accesses to approve. Must be positive.
    pub delta: u64,
    /// Why the additional accesses were approved. Must be nonempty.
    pub reason: String,
    #[serde(default)]
    pub granted_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OosGrant {
    pub id: String,
    pub hypothesis_id: String,
    pub delta: u64,
    pub reason: String,
    pub granted_by: String,
    pub created_at: String,
    pub new_budget: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FactorEvalRecord {
    pub eval_id: String,
    pub factor_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis_id: Option<String>,
    pub expr_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param_count: Option<u32>,
    pub source_id: String,
    pub universe_id: String,
    pub timeframe: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<[String; 2]>,
    pub metrics: serde_json::Value,
    pub origin: Actor,
    pub purpose: RunPurpose,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TrialCounts {
    pub total_trials: u64,
    pub total_runs: u64,
    pub total_evals: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HypothesisDetail {
    pub hypothesis: Hypothesis,
    pub findings: Vec<Finding>,
    pub oos_grants: Vec<OosGrant>,
    pub run_ids: Vec<String>,
    pub eval_ids: Vec<String>,
    pub factor_ids: Vec<String>,
    pub family_trials: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DsrEstimate {
    pub n_trials: u64,
    pub sr_zero: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsr: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DsrVarianceSource {
    FamilyRuns,
    FallbackSingleTrial,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DsrSegment {
    #[default]
    Full,
    InSample,
    OutOfSample,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DsrReport {
    pub run_id: String,
    pub segment: DsrSegment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    pub bars: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_sharpe: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skewness: Option<f64>,
    /// Raw kurtosis (3 for a normal distribution).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kurtosis: Option<f64>,
    pub sharpe_variance: f64,
    pub variance_source: DsrVarianceSource,
    pub family_dsr: DsrEstimate,
    pub global_dsr: DsrEstimate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_dsr: Option<f64>,
    pub param_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionAssumptionsSummary {
    pub timeframe: Timeframe,
    pub accounting: AccountingMode,
    pub fill_price: FillPrice,
    pub signal_lag_bars: usize,
    pub commission_bps: f64,
    pub slippage_bps: f64,
    pub spread_bps: f64,
    pub has_min_commission: bool,
    pub has_impact: bool,
    pub has_max_participation: bool,
    pub has_constraints: bool,
    pub has_financing: bool,
    pub known_limitations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionAssumptionsFull {
    pub timeframe: Timeframe,
    pub accounting: AccountingMode,
    pub execution: ExecutionConfig,
    pub known_limitations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PanelSnapshotHash {
    pub total_sha256: String,
    pub symbol_sha256: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UniverseSnapshot {
    pub id: String,
    pub kind: String,
    pub market: String,
    pub name: Option<String>,
    pub symbols: Vec<String>,
    pub membership_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership_ranges: Option<Vec<MembershipRange>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership_source: Option<MembershipSource>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct MembershipRange {
    pub symbol: String,
    pub start: String,
    pub end: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MembershipSource {
    pub source_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactSnapshot {
    pub factor_id: String,
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetSnapshot {
    pub id: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segmentation: Option<serde_json::Value>,
    pub schema_version: u32,
    pub run_id: String,
    pub engine_version: String,
    pub created_at: String,
    pub strategy_sha256: String,
    pub params_sha256: String,
    pub source_id: String,
    pub source_snapshot: serde_json::Value,
    pub redacted_keys: Vec<String>,
    pub universe_snapshot: UniverseSnapshot,
    pub data_hash: PanelSnapshotHash,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dataset_coarse_hashes: Vec<PanelSnapshotHash>,
    pub artifacts: Vec<ArtifactSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub datasets: Vec<DatasetSnapshot>,
    pub execution_assumptions: ExecutionAssumptionsFull,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subprocess: Option<SubprocessSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SubprocessSnapshot {
    pub strategy_id: String,
    pub code_hash: String,
    pub config_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_version: Option<String>,
    pub deps_hash: String,
    pub deps: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ReplayRequest {
    #[serde(default)]
    pub allow_artifact_drift: bool,
    #[serde(default)]
    pub allow_dataset_drift: bool,
    #[serde(default)]
    pub allow_strategy_drift: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReplayResult {
    pub original_run_id: String,
    pub replay_run_id: String,
    pub reproduced: bool,
    pub evidence_verified: bool,
    pub mismatched_symbols: Vec<String>,
    pub artifact_drifts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drifted_datasets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strategy_drift: Vec<String>,
    pub restored_redacted_keys: Vec<String>,
    pub warnings: Vec<String>,
    pub summary: BacktestRunSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LocalStrategyInfo {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub valid: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DatasetInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub fields: Vec<String>,
    pub sha256: String,
    pub source: String,
    pub row_count: u64,
    pub created_at: String,
    pub updated_at: String,
}

pub const DEFAULT_SWEEP_MAX_COMBOS: u32 = 256;
pub const MAX_HUMAN_SWEEP_COMBOS: u32 = 1000;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SweepAxis {
    /// RFC 6901 pointer into the serialized strategy.
    pub pointer: String,
    pub values: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SweepKind {
    Grid {
        axes: Vec<SweepAxis>,
    },
    WalkForward {
        train_bars: u32,
        test_bars: u32,
        step_bars: u32,
        #[serde(default)]
        anchored: bool,
    },
    Stability {
        /// Optional alternate source IDs, tested one at a time.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        alternate_sources: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SweepStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SweepRowStatus {
    Pending,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateSweepRequest {
    pub name: Option<String>,
    pub kind: SweepKind,
    pub base: BacktestRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_combinations: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SweepSummary {
    pub sweep_id: String,
    pub name: String,
    pub kind_type: String,
    pub status: SweepStatus,
    pub hypothesis_id: Option<String>,
    pub actor: Actor,
    pub source_id: String,
    pub universe_id: String,
    pub timeframe: Timeframe,
    pub window: RunWindow,
    pub total_combos: u32,
    pub completed_combos: u32,
    pub failed_combos: u32,
    pub cancelled_combos: u32,
    pub concurrency: u32,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SweepComboRow {
    pub combo_index: u32,
    pub label: String,
    pub params: BTreeMap<String, serde_json::Value>,
    pub status: SweepRowStatus,
    pub run_id: Option<String>,
    pub sharpe: Option<f64>,
    pub cagr: Option<f64>,
    pub max_drawdown: Option<f64>,
    pub total_return: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MetricDistribution {
    pub count: u32,
    pub min: f64,
    pub q25: f64,
    pub median: f64,
    pub q75: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SweepAggregateStats {
    pub sharpe: Option<MetricDistribution>,
    pub cagr: Option<MetricDistribution>,
    pub max_drawdown: Option<MetricDistribution>,
    pub total_return: Option<MetricDistribution>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SweepHeatmap {
    pub x_pointer: String,
    pub y_pointer: String,
    pub x_values: Vec<serde_json::Value>,
    pub y_values: Vec<serde_json::Value>,
    pub sharpe: Vec<Vec<Option<f64>>>,
    pub cagr: Vec<Vec<Option<f64>>>,
    pub total_return: Vec<Vec<Option<f64>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StabilityMetricRange {
    pub baseline: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Largest absolute difference from the finite baseline, including the baseline itself.
    pub max_abs_delta: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StabilityPerturbationRow {
    pub combo_index: u32,
    pub key: String,
    pub label: String,
    pub status: SweepRowStatus,
    pub run_id: Option<String>,
    /// Mean long/short holdings overlap in [0, 1], when both runs completed.
    pub holding_overlap: Option<f64>,
    /// Number of bars in the union of both runs' trade bars.
    pub overlap_bars: u32,
    pub sharpe: Option<f64>,
    pub sharpe_delta: Option<f64>,
    pub cagr: Option<f64>,
    pub cagr_delta: Option<f64>,
    pub max_drawdown: Option<f64>,
    pub max_drawdown_delta: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StabilityReport {
    pub baseline_run_id: Option<String>,
    pub perturbations: Vec<StabilityPerturbationRow>,
    pub sharpe_range: StabilityMetricRange,
    pub cagr_range: StabilityMetricRange,
    pub max_drawdown_range: StabilityMetricRange,
    /// Minimum overlap among completed non-baseline perturbations.
    pub min_holding_overlap: Option<f64>,
    /// Mean overlap among completed non-baseline perturbations.
    pub mean_holding_overlap: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SweepDetail {
    pub summary: SweepSummary,
    pub rows: Vec<SweepComboRow>,
    pub stats: SweepAggregateStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heatmap: Option<SweepHeatmap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stability: Option<StabilityReport>,
}
