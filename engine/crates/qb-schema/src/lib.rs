use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Workspace-level metadata returned to clients and agents.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceInfo {
    pub name: String,
    pub root_dir: String,
    pub base_currency: String,
    pub default_benchmark: String,
    pub datasets: Vec<DatasetInfo>,
}

/// Summary of an available market dataset.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DatasetInfo {
    pub id: String,
    pub name: String,
    pub frequency: String,
    pub symbol_count: usize,
    pub symbols: Vec<String>,
    pub date_range: [String; 2],
    pub price_adjusted: bool,
    pub has_dividends: bool,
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

/// Evaluation summary for a single factor on a dataset.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FactorEvaluation {
    pub factor_id: String,
    pub dataset_id: String,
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

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SelectionRule {
    TopN { n: usize },
    TopPct { pct: f64 },
    Threshold { min_score: f64 },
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

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PortfolioConfig {
    pub direction: Direction,
    pub selection: SelectionRule,
    pub weighting: WeightingScheme,
    pub rebalance: RebalanceSchedule,
    #[serde(default = "default_max_weight")]
    pub max_position_weight: f64,
    #[serde(default)]
    pub allow_leverage: bool,
}

fn default_max_weight() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FillPrice {
    NextOpen,
    NextClose,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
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

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvaluationConfig {
    pub in_sample: [String; 2],
    pub out_of_sample: [String; 2],
    pub benchmark: String,
    #[serde(default = "default_cost_grid")]
    pub cost_sensitivity_bps: Vec<f64>,
}

fn default_cost_grid() -> Vec<f64> {
    vec![0.0, 5.0, 10.0, 20.0]
}

/// Complete declarative specification of a factor-combination strategy.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StrategySpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent_run_id: Option<String>,
    #[serde(default)]
    pub change_note: String,
    pub dataset_id: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    pub signals: Vec<SignalWeight>,
    pub portfolio: PortfolioConfig,
    pub execution: ExecutionConfig,
    pub evaluation: EvaluationConfig,
    #[serde(default = "default_creator")]
    pub created_by: String,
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
    pub dataset_id: String,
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
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EquityPoint {
    pub date: String,
    pub equity: f64,
    pub drawdown: f64,
    pub benchmark_equity: f64,
    pub benchmark_drawdown: f64,
    pub daily_return: f64,
    pub gross_exposure: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TradeSide {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TradeRecord {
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
pub struct SubSeries {
    pub id: String,
    pub name: String,
    pub points: Vec<DateValuePoint>,
}

/// Complete chart payload for TradingView Lightweight Charts.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChartBundle {
    pub dataset_id: String,
    pub symbol: String,
    pub run_id: Option<String>,
    pub candles: Vec<OhlcvBar>,
    pub trades: Vec<TradeRecord>,
    pub annotations: Vec<ChartAnnotation>,
    pub overlays: Vec<SubSeries>,
    pub sub_series: Vec<SubSeries>,
}

/// Shared Viewport Context reported by the macOS UI so Agents know what the human sees.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct UiContext {
    pub active_tab: String,
    pub active_dataset_id: Option<String>,
    pub active_run_id: Option<String>,
    pub active_factor_id: Option<String>,
    pub symbol: Option<String>,
    pub visible_range: Option<[String; 2]>,
    pub brushed_range: Option<[String; 2]>,
    pub selected_trade_id: Option<String>,
    pub updated_at: String,
}

/// Command sent by an Agent (via Engine WS) to control the macOS UI viewport.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UiFocusCommand {
    pub tab: Option<String>,
    pub dataset_id: Option<String>,
    pub run_id: Option<String>,
    pub factor_id: Option<String>,
    pub symbol: Option<String>,
    pub visible_range: Option<[String; 2]>,
    pub highlight_trade_id: Option<String>,
    pub message: Option<String>,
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
}

/// Export all core JSON Schemas as a map of name -> JSON Value.
pub fn export_all_schemas() -> BTreeMap<String, serde_json::Value> {
    let mut map = BTreeMap::new();
    map.insert("WorkspaceInfo".into(), serde_json::to_value(schema_for!(WorkspaceInfo)).unwrap());
    map.insert("DatasetInfo".into(), serde_json::to_value(schema_for!(DatasetInfo)).unwrap());
    map.insert("FactorSpec".into(), serde_json::to_value(schema_for!(FactorSpec)).unwrap());
    map.insert("FactorEvaluation".into(), serde_json::to_value(schema_for!(FactorEvaluation)).unwrap());
    map.insert("StrategySpec".into(), serde_json::to_value(schema_for!(StrategySpec)).unwrap());
    map.insert("BacktestRunSummary".into(), serde_json::to_value(schema_for!(BacktestRunSummary)).unwrap());
    map.insert("TradeRecord".into(), serde_json::to_value(schema_for!(TradeRecord)).unwrap());
    map.insert("ChartBundle".into(), serde_json::to_value(schema_for!(ChartBundle)).unwrap());
    map.insert("ChartAnnotation".into(), serde_json::to_value(schema_for!(ChartAnnotation)).unwrap());
    map.insert("UiContext".into(), serde_json::to_value(schema_for!(UiContext)).unwrap());
    map.insert("UiFocusCommand".into(), serde_json::to_value(schema_for!(UiFocusCommand)).unwrap());
    map.insert("EngineEvent".into(), serde_json::to_value(schema_for!(EngineEvent)).unwrap());
    map
}
