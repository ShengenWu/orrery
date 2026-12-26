//! Evidence captured from the inputs of a completed backtest, and frozen replay.

use crate::{
    Binding, EngineState, PreparedBacktest, RuleExpressions, new_run_id, research,
    sweep::{SharedPanels, SharedReadPlan, SweepCut, Warmup},
};
use anyhow::{Result, ensure};
use qb_backtest::{BacktestOutput, ResolvedStrategy};
use qb_data::{
    DataManager, MarketPanel, SourceEntry, Timeframe, UniverseEntry, UniverseKind, UniverseSel,
    dataset::PinnedDatasets,
    registry::redact_source_entry,
    sources::{FactorPanel, ResolvedEvents, membership_sha256},
};
use qb_schema::{
    AccountingMode, Actor, ArtifactSnapshot, BacktestRequest, BacktestRunSummary, DatasetSnapshot,
    EquityPoint, ExecutionAssumptionsFull, ExecutionAssumptionsSummary, FactorSource, FactorSpec,
    PanelSnapshotHash, PerformanceMetrics, ReplayRequest, ReplayResult, RunEvidence,
    RunPurpose, SubprocessSnapshot, UniverseSnapshot, sha256_hex,
};
use qb_store::{InvalidRunEvidence, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct EvidenceNotFound;

impl std::fmt::Display for EvidenceNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("运行或证据文件不存在")
    }
}

impl std::error::Error for EvidenceNotFound {}

#[derive(Debug)]
pub(super) struct ArtifactDrift(String);

impl std::fmt::Display for ArtifactDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "因子文件已变更：{}", self.0)
    }
}

impl std::error::Error for ArtifactDrift {}

#[derive(Debug)]
pub(super) struct DatasetDrift(String);

impl std::fmt::Display for DatasetDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dataset 无法按冻结证据重放：{}", self.0)
    }
}

impl std::error::Error for DatasetDrift {}

#[derive(Debug)]
pub(super) struct StrategyDrift(pub Vec<String>);

impl std::fmt::Display for StrategyDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "子进程策略已变更：{}", self.0.join(", "))
    }
}

impl std::error::Error for StrategyDrift {}

/// Private SQLite summary fields. The evidence digest binds these resolved
/// inputs without changing the public strategy or request representation.
#[derive(Serialize, Deserialize)]
pub(super) struct ReplayInputs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) segmentation: Option<Value>,
    pub(super) universe: UniverseEntry,
    pub(super) signal_factors: Vec<FactorSpec>,
    cost_sensitivity_bps: Vec<f64>,
    auxiliary_symbols: BTreeMap<Timeframe, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    universe_source: Option<FrozenSource>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    event_sources: BTreeMap<String, FrozenSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared_read: Option<SharedReadPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) warmup: Option<Warmup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sweep_cut: Option<SweepCut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subprocess_overrides: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct FrozenSource {
    snapshot: serde_json::Value,
    redacted_keys: Vec<String>,
}

pub(super) struct ReplayPlan {
    pub(super) data: DataManager,
    pub(super) universe: UniverseSel,
    pub(super) inputs: ReplayInputs,
    artifacts: Vec<ArtifactSnapshot>,
    allow_artifact_drift: bool,
    datasets: Vec<DatasetSnapshot>,
    allow_dataset_drift: bool,
    subprocess: Option<SubprocessSnapshot>,
    allow_strategy_drift: bool,
}

fn strategy_drift(old: &SubprocessSnapshot, code: &str, config: &str, deps: Option<&str>) -> Vec<String> {
    [
        ("code", old.code_hash != code),
        ("config", old.config_hash != config),
        ("deps", deps.is_some_and(|hash| old.deps_hash != hash)),
    ].into_iter().filter(|(_, changed)| *changed).map(|(name, _)| name.to_owned()).collect()
}

impl ReplayPlan {
    pub(super) fn strategy_config_changed(&self, config: &str) -> bool {
        self.subprocess.as_ref().is_some_and(|snapshot| snapshot.config_hash != config)
    }

    pub(super) fn check_strategy_files(&self, code: &str, config: &str) -> Result<()> {
        self.check_strategy_drift(code, config, None)
    }

    pub(super) fn check_strategy_snapshot(&self, current: &SubprocessSnapshot) -> Result<()> {
        self.check_strategy_drift(&current.code_hash, &current.config_hash, Some(&current.deps_hash))
    }

    fn check_strategy_drift(&self, code: &str, config: &str, deps: Option<&str>) -> Result<()> {
        let frozen = self.subprocess.as_ref().ok_or(InvalidRunEvidence)?;
        let drift = strategy_drift(frozen, code, config, deps);
        ensure!(self.allow_strategy_drift || drift.is_empty(), StrategyDrift(drift));
        Ok(())
    }
}

/// Pin one archive version per dataset before any panel build. Capture evidence
/// from the panels that were actually built or reused.
#[derive(Clone)]
pub(super) struct RunPanels {
    pub(super) datasets: Arc<PinnedDatasets>,
    pub(super) events: ResolvedEvents,
    capture: bool,
    universes: BTreeMap<Timeframe, UniverseSnapshot>,
    used_datasets: BTreeMap<String, DatasetSnapshot>,
    used_events: BTreeMap<String, FrozenSource>,
    dataset_coarse_hashes: Vec<PanelSnapshotHash>,
    dataset_drifts: Vec<String>,
}

impl RunPanels {
    pub(super) fn pin<'a>(
        data: &DataManager,
        source: &str,
        fields: impl Iterator<Item = &'a String>,
        replay: Option<&ReplayPlan>,
        capture: bool,
    ) -> Result<Self> {
        let frozen = replay.map_or(&[][..], |plan| plan.datasets.as_slice());
        let mut unknown: Vec<_> = fields
            .filter(|field| !qb_data::panel::is_bar_field(field))
            .collect();
        if !unknown.is_empty() {
            let desc = data.describe(source)?;
            unknown.retain(|field| {
                !desc.fields.contains(field) && !desc.categorical_fields.contains(field)
            });
        }
        // The pinned Dataset versions establish precedence over event fields.
        // Consult only frozen Datasets on replay when a frozen catalog is present.
        let events = if !unknown.is_empty() && data.registry().sources.values().any(|entry| !entry.kind.is_bars()) {
            let names = if frozen.is_empty() {
                data.dataset_field_names()?
            } else {
                let mut names = BTreeSet::new();
                for version in frozen {
                    let dataset = data.get_dataset(&version.id)
                        .map_err(|error| DatasetDrift(format!("{error:#}")))?
                        .ok_or_else(|| DatasetDrift(format!("dataset '{}' is missing", version.id)))?;
                    names.extend(dataset.fields);
                }
                names
            };
            data.resolve_event_fields(source, unknown.iter().copied().filter(|field| !names.contains(*field)))?
        } else {
            ResolvedEvents::default()
        };
        unknown.retain(|field| !events.contains_field(field));
        let datasets = match data.pin_datasets(&unknown, frozen) {
            Ok(datasets) => datasets,
            Err(error) if replay.is_some() => return Err(DatasetDrift(format!("{error:#}")).into()),
            Err(error) => return Err(error),
        };
        if !frozen.is_empty()
            && let Some(field) = unknown
                .into_iter()
                .find(|field| !datasets.contains_field(field))
        {
            return Err(DatasetDrift(format!("冻结输入缺少字段 {field}")).into());
        }
        Ok(Self {
            datasets: Arc::new(datasets),
            events,
            capture,
            universes: BTreeMap::new(),
            used_datasets: BTreeMap::new(),
            used_events: BTreeMap::new(),
            dataset_coarse_hashes: Vec::new(),
            dataset_drifts: Vec::new(),
        })
    }

    /// Run after the OOS gate and debit, before reading any market or Artifact data.
    pub(super) fn verify(&mut self, replay: Option<&ReplayPlan>) -> Result<()> {
        if !self.capture {
            return Ok(());
        }
        match self.datasets.verify_checksums() {
            Ok(()) => {}
            Err(error) if replay.is_some() => return Err(DatasetDrift(format!("{error:#}")).into()),
            Err(error) => return Err(error),
        }
        if let Some(plan) = replay {
            let frozen: BTreeMap<_, _> = plan
                .datasets
                .iter()
                .map(|version| (version.id.as_str(), version.sha256.as_str()))
                .collect();
            for current in self.datasets.versions() {
                if frozen
                    .get(current.id.as_str())
                    .is_some_and(|sha| *sha != current.sha256)
                {
                    if !plan.allow_dataset_drift {
                        return Err(
                            DatasetDrift(format!("{} 的 SHA-256 已变更", current.id)).into()
                        );
                    }
                    self.dataset_drifts.push(current.id);
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, panel: &FactorPanel, coarse: Option<Timeframe>) {
        if !self.capture {
            return;
        }
        if let Some(timeframe) = coarse {
            if let Some(snapshot) = panel.universe_snapshot() {
                self.universes
                    .entry(timeframe)
                    .or_insert_with(|| snapshot.clone());
            }
            if !panel.dataset_snapshots().is_empty() || !panel.event_sources().is_empty() {
                self.dataset_coarse_hashes
                    .push(panel.snapshot_hash().clone());
            }
        }
        for version in panel.dataset_snapshots() {
            self.used_datasets
                .entry(version.id.clone())
                .or_insert_with(|| version.clone());
        }
        for (id, entry) in panel.event_sources() {
            self.used_events.entry(id.clone()).or_insert_with(|| {
                let (snapshot, redacted_keys) = redact_source_entry(entry);
                FrozenSource { snapshot, redacted_keys }
            });
        }
    }
}

#[derive(Default)]
pub(super) struct RunArtifacts {
    pub(super) snapshots: Vec<ArtifactSnapshot>,
    pub(super) files: BTreeMap<String, research::ArtifactFile>,
    pub(super) drifts: Vec<String>,
}

pub(super) fn snapshot_artifacts(
    st: &EngineState,
    factors: &[FactorSpec],
    replay: Option<&ReplayPlan>,
    strategy_config_changed: bool,
) -> Result<RunArtifacts> {
    let mut expected: BTreeMap<_, _> = replay
        .into_iter()
        .flat_map(|plan| &plan.artifacts)
        .map(|artifact| (artifact.factor_id.as_str(), artifact))
        .collect();
    let mut result = RunArtifacts::default();
    for factor in factors {
        let FactorSource::Artifact { path, .. } = &factor.source else {
            continue;
        };
        if result.files.contains_key(&factor.id) {
            continue;
        }
        let frozen = expected.remove(factor.id.as_str());
        ensure!(
            replay.is_none() || frozen.map_or(strategy_config_changed, |artifact| &artifact.path == path),
            InvalidRunEvidence,
        );
        let file = match research::ArtifactFile::read(st, path) {
            Ok(file) => file,
            Err(error)
                if frozen.is_some()
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
            {
                return Err(ArtifactDrift(format!("{}（文件缺失）", factor.id)).into());
            }
            Err(error) => return Err(error),
        };
        if frozen.is_some_and(|artifact| artifact.sha256 != file.sha256) {
            if !replay.is_some_and(|plan| plan.allow_artifact_drift) {
                return Err(ArtifactDrift(factor.id.clone()).into());
            }
            result.drifts.push(factor.id.clone());
        }
        result.snapshots.push(ArtifactSnapshot {
            factor_id: factor.id.clone(),
            path: path.clone(),
            sha256: file.sha256.clone(),
        });
        result.files.insert(factor.id.clone(), file);
    }
    ensure!(strategy_config_changed || expected.is_empty(), InvalidRunEvidence);
    result
        .snapshots
        .sort_unstable_by(|a, b| a.factor_id.cmp(&b.factor_id));
    result.drifts.sort_unstable();
    Ok(result)
}

fn canonical_hash(value: impl Serialize) -> Result<String> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(sha256_hex(&serde_json::to_vec(&value)?))
}

/// Parse persisted JSON numbers with Rust's round-trip float parser. The default
/// serde_json parser can shift a decimal token by one ULP, invalidating its
/// canonical digest or changing a replay's execution configuration.
fn exact_json(raw: &str) -> Result<Value> {
    fn decode(raw: &RawValue, depth: usize) -> Result<Value> {
        ensure!(depth < 128, InvalidRunEvidence);
        let text = raw.get();
        match text.as_bytes()[0] {
            b'{' => {
                let fields: BTreeMap<String, &RawValue> =
                    serde_json::from_str(text).map_err(|_| InvalidRunEvidence)?;
                Ok(Value::Object(
                    fields
                        .into_iter()
                        .map(|(key, raw)| Ok((key, decode(raw, depth + 1)?)))
                        .collect::<Result<_>>()?,
                ))
            }
            b'[' => {
                let items: Vec<&RawValue> =
                    serde_json::from_str(text).map_err(|_| InvalidRunEvidence)?;
                Ok(Value::Array(
                    items
                        .into_iter()
                        .map(|raw| decode(raw, depth + 1))
                        .collect::<Result<_>>()?,
                ))
            }
            b'-' | b'0'..=b'9' if text.contains(['.', 'e', 'E']) => {
                let float = text.parse::<f64>().map_err(|_| InvalidRunEvidence)?;
                Ok(Value::Number(
                    serde_json::Number::from_f64(float).ok_or(InvalidRunEvidence)?,
                ))
            }
            _ => serde_json::from_str(text).map_err(|_| InvalidRunEvidence.into()),
        }
    }

    let raw: &RawValue = serde_json::from_str(raw).map_err(|_| InvalidRunEvidence)?;
    decode(raw, 0)
}

fn params_hash(
    summary: &BacktestRunSummary,
    inputs: &ReplayInputs,
    hypothesis_id: Option<&str>,
) -> Result<String> {
    canonical_hash(json!({
        "window": summary.window,
        "benchmark": summary.benchmark,
        "source_id": summary.source_id,
        "universe_id": summary.universe_id,
        "timeframe": summary.timeframe,
        "execution": summary.execution,
        "hypothesis_id": hypothesis_id,
        "inputs": inputs,
    }))
}

pub(super) struct RunCapture {
    evidence: RunEvidence,
    assumptions: ExecutionAssumptionsSummary,
    inputs: ReplayInputs,
    artifact_drifts: Vec<String>,
    dataset_drifts: Vec<String>,
    authorization: Option<super::subprocess::RunAuthorization>,
}

impl RunCapture {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        req: &BacktestRequest,
        prior_segmentation: Option<&Value>,
        summary: &BacktestRunSummary,
        panel: &FactorPanel,
        source: &SourceEntry,
        universe: UniverseEntry,
        universe_source: Option<&SourceEntry>,
        signal_factors: Vec<FactorSpec>,
        filters: &[FactorSpec],
        expressions: &RuleExpressions,
        panels: RunPanels,
        artifacts: Vec<ArtifactSnapshot>,
        artifact_drifts: Vec<String>,
        shared: Option<&SharedPanels>,
        sweep_cut: Option<SweepCut>,
        warmup: Option<Warmup>,
        subprocess: Option<SubprocessSnapshot>,
        authorization: Option<super::subprocess::RunAuthorization>,
    ) -> Result<Self> {
        let auxiliary_panels = panels.universes;
        let split_count = if source.adjustment == "raw" {
            let window = qb_data::panel::bar_window_bounds(req.window.start(), req.window.end())?;
            shared.map_or(panel, |shared| &shared.panel).raw_split_count(window)
        } else {
            0
        };
        let (assumptions, full) = execution_assumptions(
            panel,
            summary,
            source,
            signal_factors
                .iter()
                .chain(filters)
                .chain(expressions.panel_inputs().map(|inline| &inline.factor)),
            authorization.as_ref().and_then(|run| run.membership_warning()),
            split_count,
        )?;
        let (source_snapshot, redacted_keys) = redact_source_entry(source);
        let panel = shared.map_or(panel, |shared| &shared.panel);
        let mut universe_snapshot = panel.universe_snapshot().ok_or(InvalidRunEvidence)?.clone();
        if let Some(ranges) = &mut universe_snapshot.membership_ranges
            && !auxiliary_panels.is_empty()
        {
            ranges.extend(
                auxiliary_panels
                    .values()
                    .filter_map(|panel| panel.membership_ranges.as_ref())
                    .flatten()
                    .cloned(),
            );
            ranges.sort_unstable();
            ranges.dedup();
            universe_snapshot.symbols = ranges
                .iter()
                .map(|row| row.symbol.as_str())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(str::to_owned)
                .collect();
            universe_snapshot.membership_sha256 =
                Some(membership_sha256(&universe_snapshot.symbols, Some(ranges))?);
        }
        // External all-universes resolve instrument coverage per read window.
        let auxiliary_symbols = if universe.kind == UniverseKind::All
            && universe
                .source
                .as_ref()
                .is_some_and(|id| id != &summary.source_id)
        {
            auxiliary_panels
                .into_iter()
                .map(|(timeframe, panel)| (timeframe, panel.symbols))
                .collect()
        } else {
            BTreeMap::new()
        };
        let inputs = ReplayInputs {
            segmentation: if let Some(old)=prior_segmentation.filter(|s|s["version"]==1) {
                // Historical replay retains the signed v1 binding verbatim.
                Some(old.clone())
            }else{(summary.execution.boundary_rules == Some(2)).then(|| json!({
                "version":qb_data::segments::SEGMENTATION_VERSION,"calendar_version":"us-v1","gap_threshold_sessions":panel.segments.threshold,
                "knowledge_policy":"published_or_first_seen","selection":"point_in_time_symbol",
                "adjustment_policy":"segment_as_of","snapshot":panel.segments.snapshot,
                "panel_digest":panel.snapshot_hash().total_sha256,
                "bounds":[panel.bar_label(0),panel.bar_label(panel.n_dates()-1)],
                "action_digest":actions_hash(panel),
                "fields":panel.extra.keys().chain(panel.categorical.keys()).collect::<Vec<_>>(),
                "binding":panel.segments,
                "items":panel.segments.items,"gaps":panel.segments.gaps,
            }))},
            universe,
            signal_factors,
            cost_sensitivity_bps: req.cost_sensitivity_bps.clone(),
            auxiliary_symbols,
            universe_source: universe_source.map(|entry| {
                let (snapshot, redacted_keys) = redact_source_entry(entry);
                FrozenSource { snapshot, redacted_keys }
            }),
            event_sources: panels.used_events,
            shared_read: shared.map(|shared| shared.plan.clone()),
            sweep_cut,
            warmup,
            subprocess_overrides: req.strategy.subprocess.as_ref().map(|spec| spec.params.clone()),
        };
        let evidence = RunEvidence {
            segmentation: inputs.segmentation.clone(),
            schema_version: if inputs.segmentation.is_some() { 2 } else { 1 },
            run_id: summary.run_id.clone(),
            engine_version: env!("CARGO_PKG_VERSION").into(),
            created_at: summary.created_at.clone(),
            strategy_sha256: canonical_hash(&summary.spec)?,
            params_sha256: params_hash(summary, &inputs, req.hypothesis_id.as_deref())?,
            source_id: summary.source_id.clone(),
            source_snapshot,
            redacted_keys,
            universe_snapshot,
            data_hash: panel.snapshot_hash().clone(),
            dataset_coarse_hashes: panels.dataset_coarse_hashes,
            artifacts,
            datasets: panels.used_datasets.into_values().collect(),
            execution_assumptions: full,
            subprocess,
        };
        Ok(Self {
            evidence,
            assumptions,
            inputs,
            artifact_drifts,
            dataset_drifts: panels.dataset_drifts,
            authorization,
        })
    }

    pub(super) fn save(
        mut self,
        st: &EngineState,
        output: &mut BacktestOutput,
        access: Option<i64>,
    ) -> Result<()> {
        self.assumptions.known_limitations.extend_from_slice(&output.execution_limitations);
        self.evidence.execution_assumptions.known_limitations.extend_from_slice(&output.execution_limitations);
        output.summary.execution_assumptions = Some(self.assumptions);
        let evidence = serde_json::to_vec_pretty(&self.evidence)?;
        let inputs = serde_json::to_value(self.inputs)?;
        if let Some(authorization) = self.authorization {
            authorization.check(st, output, true)?;
        }
        st.store.save_run_with_evidence(
            &mut output.summary,
            &output.equity_curve,
            &output.trades,
            access,
            &evidence,
            &inputs,
        )
    }
}

fn execution_assumptions<'a>(
    panel: &MarketPanel,
    summary: &BacktestRunSummary,
    source: &SourceEntry,
    factors: impl Iterator<Item = &'a FactorSpec>,
    membership_warning: Option<&str>,
    split_count: usize,
) -> Result<(ExecutionAssumptionsSummary, ExecutionAssumptionsFull)> {
    let execution = &summary.execution;
    let accounting = execution
        .accounting
        .unwrap_or(if execution.account.is_some() {
            AccountingMode::Shares
        } else {
            AccountingMode::Weights
        });
    let mut limitations = vec![
        "市价单与条件单价格不按 tick_size 取整".into(),
        "v1 不支持期货换月".into(),
    ];
    for factor in factors {
        if let FactorSource::Dsl { expression } = &factor.source {
            let expression: String = expression
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            if expression.contains("intraday(") && expression.contains("ts_ema(") {
                limitations
                    .push("盘中 intraday 内 ts_ema 为有限窗口 EMA，与主面板全历史递推不同".into());
                break;
            }
        }
    }
    if accounting == AccountingMode::Weights {
        limitations.push(if execution.boundary_rules >= Some(1) {
            "权重路径不模拟股数、现金、保证金或保证金强平".into()
        } else {
            "权重路径不模拟股数、现金、保证金或强平".into()
        });
    }
    if execution.account.is_some()
        && matches!(source.adjustment.as_str(), "raw" | "split")
        && panel.has_dividends
    {
        limitations.push("分红按除息日入账（未按派息日延迟）".into());
    }
    if execution.account.is_some() && execution.constraints.is_none() {
        limitations.push("市场约束（涨跌停/T+1/整手/最小成交额）未启用".into());
    }
    if let Some(warning) = membership_warning
        && !limitations.iter().any(|existing| existing == warning)
    {
        limitations.push(warning.into());
    }
    if execution.boundary_rules == Some(2) {
        limitations.push(format!("连续缺失超过 {} 个完整交易日或已确认换主时，按旧段末次收盘价清仓并扣费。陈旧价格可能无法实现。", panel.segments.threshold));
    } else if execution.boundary_rules >= Some(1) {
        limitations.push("标的数据结束后首根 bar 按末次收盘价强平，因缺少行情不受涨跌停、T+1、整手和成交量参与上限约束".into());
    } else if split_count > 0 {
        limitations.push(format!(
            "原始价格未复权：区间内有 {split_count} 次拆股，持仓股数与价格未做调整，收益可能失真"
        ));
    }
    let has_financing = execution.cash_rate_annual != 0.0
        || execution.borrow_rate_annual.is_some()
        || (execution.boundary_rules >= Some(1) && execution.short_rebate_rate_annual.unwrap_or_default() != 0.0)
        || (execution.account.is_some()
            && ["funding_rate", "borrow_rate"]
                .iter()
                .any(|&name| panel.extra.contains_key(name)));
    let summary = ExecutionAssumptionsSummary {
        timeframe: panel.timeframe,
        accounting,
        fill_price: execution.fill_price.clone(),
        signal_lag_bars: execution.signal_lag_bars,
        commission_bps: execution.commission_bps,
        slippage_bps: execution.slippage_bps,
        spread_bps: execution.spread_bps,
        has_min_commission: execution.min_commission.is_some(),
        has_impact: execution.impact.is_some(),
        has_max_participation: execution.max_participation.is_some(),
        has_constraints: execution.constraints.is_some(),
        has_financing,
        known_limitations: limitations.clone(),
    };
    let full = ExecutionAssumptionsFull {
        timeframe: panel.timeframe,
        accounting,
        execution: execution.clone(),
        known_limitations: limitations,
    };
    Ok((summary, full))
}

fn read_verified(store: &Store, id: &str) -> Result<(RunEvidence, String)> {
    let (bytes, expected) = store.load_run_evidence(id)?.ok_or(EvidenceNotFound)?;
    let digest = sha256_hex(&bytes);
    ensure!(expected.as_deref() == Some(&digest), InvalidRunEvidence);
    let raw = std::str::from_utf8(&bytes).map_err(|_| InvalidRunEvidence)?;
    let evidence: RunEvidence =
        serde_json::from_value(exact_json(raw)?).map_err(|_| InvalidRunEvidence)?;
    ensure!(
        matches!(evidence.schema_version, 1 | 2) && evidence.run_id == id,
        InvalidRunEvidence
    );
    Ok((evidence, digest))
}

pub(super) fn verified_evidence(store: &Store, id: &str) -> Result<RunEvidence> {
    Ok(read_verified(store, id)?.0)
}

fn stored_replay_inputs(stored: &mut Value) -> Result<ReplayInputs> {
    let value = stored
        .as_object_mut()
        .and_then(|fields| fields.remove("replay_inputs"))
        .ok_or(InvalidRunEvidence)?;
    serde_json::from_value(value).map_err(|_| InvalidRunEvidence.into())
}

fn actions_hash(panel:&FactorPanel)->String{
    let mut hash=qb_schema::Sha256::new();
    for &(t,s,ratio) in &panel.split_adjustments {
        hash.update(&(t as u64).to_le_bytes());
        hash.update(&(s as u64).to_le_bytes());
        hash.update(&ratio.to_bits().to_le_bytes());
    }
    hash.finalize_hex()
}

/// Rebuild a historical chart from the authenticated run panel without publishing a replay.
pub(super) fn chart_panel(st:&EngineState,run:&str,ev:&RunEvidence)->Result<FactorPanel>{
    let raw=st.store.get_run_replay_json(run)?.ok_or(EvidenceNotFound)?;
    let mut stored=exact_json(&raw)?;
    let inputs=stored_replay_inputs(&mut stored)?;
    let original: BacktestRunSummary=serde_json::from_value(stored)?;
    ensure!(params_hash(&original,&inputs,original.hypothesis_id.as_deref())?==ev.params_sha256,InvalidRunEvidence);
    ensure!(ev.segmentation==inputs.segmentation,InvalidRunEvidence);
    let binding=ev.segmentation.as_ref().ok_or(InvalidRunEvidence)?;
    let index:qb_data::segments::Index=serde_json::from_value(binding["binding"].clone())?;
    let id=&ev.source_id;
    let uid=&ev.universe_snapshot.id;
    st.data.require_active_source(id)?;
    let (source,_)=st.data.restore_frozen_source(id,&ev.source_snapshot,&ev.redacted_keys)?;
    let aux=match (&inputs.universe_source,&inputs.universe.source) {
        (Some(s),Some(name))=>{st.data.require_active_source_if_registered(name)?;
            Some((name.clone(),st.data.restore_frozen_source(name,&s.snapshot,&s.redacted_keys)?.0))},
        _=>None,
    };
    let mut data=st.data.from_snapshot(id,source,uid,inputs.universe,aux)?;
    let extra=index.items.values().flat_map(|s|&s.aliases).map(|a|a.symbol.clone()).collect::<BTreeSet<_>>();
    data.freeze_segments(id,index)?;
    let fields:Vec<String>=serde_json::from_value(binding["fields"].clone())?;
    let p=data.factor_panel_at(id,&UniverseSel::Frozen{snapshot:Arc::new(ev.universe_snapshot.clone()),auxiliary_symbols:Arc::new(inputs.auxiliary_symbols)},
        binding["bounds"][0].as_str(),binding["bounds"][1].as_str(),&extra.into_iter().collect::<Vec<_>>(),&fields,
        Some(ev.execution_assumptions.timeframe))?;
    ensure!(p.snapshot_hash()==&ev.data_hash && binding["action_digest"]==actions_hash(&p),"replay_unavailable");
    Ok(p)
}

pub(super) fn frozen_signal_factors(store: &Store, run_id: &str) -> Result<Vec<FactorSpec>> {
    let raw = store.get_run_replay_json(run_id)?.ok_or(EvidenceNotFound)?;
    Ok(stored_replay_inputs(&mut exact_json(&raw)?)?.signal_factors)
}

pub(super) fn replay(
    st: &EngineState,
    id: &str,
    request: ReplayRequest,
    actor: Actor,
) -> Result<ReplayResult> {
    let (evidence, digest) = read_verified(&st.store, id)?;
    let raw = st.store.get_run_replay_json(id)?.ok_or(EvidenceNotFound)?;
    let mut stored = exact_json(&raw)?;
    let inputs = stored_replay_inputs(&mut stored)?;
    ensure!(evidence.segmentation == inputs.segmentation, InvalidRunEvidence);
    let original: BacktestRunSummary =
        serde_json::from_value(stored).map_err(|_| InvalidRunEvidence)?;
    ensure!(
        original.evidence_sha256.as_deref() == Some(&digest),
        InvalidRunEvidence
    );
    let full = &evidence.execution_assumptions;
    ensure!(
        canonical_hash(&original.spec)? == evidence.strategy_sha256
            && params_hash(&original, &inputs, original.hypothesis_id.as_deref())?
                == evidence.params_sha256
            && original.timeframe == Some(full.timeframe)
            && original.execution == full.execution
            && original.source_id == evidence.source_id
            && original.universe_id == evidence.universe_snapshot.id,
        InvalidRunEvidence,
    );
    let mut strategy_spec = original.spec.clone();
    match (&mut strategy_spec.subprocess, &evidence.subprocess, &inputs.subprocess_overrides) {
        (Some(spec), Some(snapshot), Some(overrides)) => {
            ensure!(spec.strategy_id == snapshot.strategy_id && spec.params == snapshot.params, InvalidRunEvidence);
            crate::subprocess::require_trust(&st.data)?;
            spec.params = overrides.clone();
        }
        (None, None, None) => {}
        _ => return Err(InvalidRunEvidence.into()),
    }

    research::check_trial(
        &st.store,
        actor,
        original.hypothesis_id.as_deref(),
        original.window.has_oos(),
    )?;
    let (source, restored_redacted_keys) = st.data.restore_frozen_source(
        &evidence.source_id,
        &evidence.source_snapshot,
        &evidence.redacted_keys,
    )?;
    let universe_source_id = inputs.universe.source.as_deref()
        .filter(|id| *id != evidence.source_id && inputs.universe.kind != UniverseKind::Static);
    let auxiliary = match (&inputs.universe_source, universe_source_id) {
        (Some(frozen), Some(id)) => {
            let (entry, _) = st.data.restore_frozen_source(id, &frozen.snapshot, &frozen.redacted_keys)?;
            Some((id.to_owned(), entry))
        }
        (Some(_), None) => return Err(InvalidRunEvidence.into()),
        // Legacy evidence stores frozen membership/symbols but no auxiliary command.
        (None, id) => id.and_then(|id| st.data.source_entry(id).ok().map(|entry| (id.to_owned(), entry))),
    };
    let event_sources = inputs.event_sources.iter().map(|(id, frozen)| {
        let (entry, _) = st.data.restore_frozen_source(id, &frozen.snapshot, &frozen.redacted_keys)?;
        Ok((id.clone(), entry))
    }).collect::<Result<BTreeMap<_, _>>>()?;
    let universe = evidence.universe_snapshot;
    ensure!(
        universe.kind == inputs.universe.kind.as_str()
            && universe.market == source.market
            && (inputs.universe.kind != UniverseKind::Membership
                || universe.membership_ranges.is_some() && universe.membership_source.is_some())
            && universe.membership_sha256.as_deref()
                == Some(&membership_sha256(
                    &universe.symbols,
                    universe.membership_ranges.as_deref()
                )?),
        InvalidRunEvidence,
    );
    let strategy = ResolvedStrategy::from_frozen_execution(
        &strategy_spec,
        full.execution.clone(),
        &universe.market,
        full.timeframe,
    )?;
    strategy.validate_native_signals()?;
    ensure!(strategy.execution() == &full.execution, InvalidRunEvidence);
    let mut data = st.data.from_snapshot_with_events(
        &evidence.source_id,
        source,
        &universe.id,
        inputs.universe.clone(),
        auxiliary,
        event_sources,
    )?;
    if let Some(binding)=&inputs.segmentation {
        ensure!(binding["version"]==1 || binding["version"]==qb_data::segments::SEGMENTATION_VERSION,"replay_unavailable");
        // No v1 rule can validate a disputed position under the v2 clock.
        ensure!(binding["version"]!=1 || !binding["gaps"].as_array().is_some_and(|gaps|
            gaps.iter().any(|g|g["reason"]=="boundary_unknown")),"replay_unavailable");
        if !binding["snapshot"].as_str().unwrap_or_default().is_empty(){
            let index=serde_json::from_value(binding["binding"].clone()).map_err(|_|anyhow::anyhow!("replay_unavailable"))?;
            data.freeze_segments(&evidence.source_id,index)?;
        }
    }else{data.use_legacy_segments();}
    st.check_backtest_sources(&evidence.source_id, &universe.id, Some(&inputs.universe))?;
    for id in inputs.event_sources.keys() {
        st.data.require_active_source_if_registered(id)?;
        data.require_active_source(id)?;
    }
    let backtest = BacktestRequest {
        strategy: strategy_spec,
        universe_id: Some(universe.id.clone()),
        source_id: Some(evidence.source_id.clone()),
        timeframe: Some(full.timeframe),
        window: original.window.clone(),
        benchmark: Some(original.benchmark.clone()),
        cost_sensitivity_bps: inputs.cost_sensitivity_bps.clone(),
        hypothesis_id: original.hypothesis_id.clone(),
    };
    let binding = Binding {
        universe_id: universe.id.clone(),
        source_id: evidence.source_id,
        market: universe.market.clone(),
    };
    let expressions = EngineState::prepare_strategy_expressions(&data, &binding, full.timeframe, &original.spec)?;
    let frozen_universe = UniverseSel::Frozen {
        snapshot: Arc::new(universe),
        auxiliary_symbols: Arc::new(inputs.auxiliary_symbols.clone()),
    };
    let replay = ReplayPlan {
        data,
        universe: frozen_universe,
        inputs,
        artifacts: evidence.artifacts,
        allow_artifact_drift: request.allow_artifact_drift,
        datasets: evidence.datasets,
        allow_dataset_drift: request.allow_dataset_drift,
        subprocess: evidence.subprocess,
        allow_strategy_drift: request.allow_strategy_drift,
    };
    let shared = replay.inputs.shared_read.as_ref().map(|plan| {
        plan.validate_window(&backtest)?;
        let data = &replay.data;
        let mut panels = RunPanels::pin(data, &binding.source_id, plan.panel_fields(), Some(&replay), true)?;
        panels.verify(Some(&replay))?;
        SharedPanels::load(data, &binding.source_id, &replay.universe, plan.clone(), panels)
            .map(Arc::new)
            .map_err(|error| {
                if error.is::<qb_data::dataset::DatasetReadError>() {
                    DatasetDrift(format!("{error:#}")).into()
                } else {
                    error
                }
            })
    }).transpose()?;
    let prepared = PreparedBacktest {
        binding,
        timeframe: full.timeframe,
        strategy: Arc::new(strategy),
        actor: Some(actor),
        generation: replay.data.factor_cache().generation(),
        expressions: Arc::new(expressions),
        inputs: None,
        warmup: Warmup::default(),
        cut: replay.inputs.sweep_cut.clone(),
        shared,
    };
    let replay_run_id = new_run_id();
    let (mut output, access, capture) = st
        .simulate_frozen_request(
            &backtest,
            prepared,
            &replay_run_id,
            true,
            &|| false,
            Some(&replay),
        )
        .map_err(|error| {
            if error.is::<qb_data::dataset::DatasetReadError>() {
                DatasetDrift(format!("{error:#}")).into()
            } else {
                error
            }
        })?;
    let capture = capture.expect("replay simulation captures evidence");
    if let Some(frozen)=&evidence.segmentation {
        let current=capture.evidence.segmentation.as_ref().ok_or_else(|| anyhow::anyhow!("replay_unavailable"))?;
        ensure!((frozen["action_digest"].is_null() || frozen["action_digest"]==current["action_digest"]) && frozen["snapshot"]==current["snapshot"] && frozen["items"]==current["items"]
            && frozen["gap_threshold_sessions"]==current["gap_threshold_sessions"],"replay_unavailable");
    }
    let data_hash = &capture.evidence.data_hash;
    let coarse_hashes = &capture.evidence.dataset_coarse_hashes;
    let mut mismatched_symbols: BTreeSet<_> = mismatches(&evidence.data_hash, data_hash)
        .into_iter()
        .collect();
    let mut coarse_match = true;
    if !evidence.dataset_coarse_hashes.is_empty() {
        ensure!(
            evidence.dataset_coarse_hashes.len() == coarse_hashes.len(),
            InvalidRunEvidence
        );
        for (old, new) in evidence.dataset_coarse_hashes.iter().zip(coarse_hashes) {
            coarse_match &= old.total_sha256 == new.total_sha256;
            mismatched_symbols.extend(mismatches(old, new));
        }
    }
    if evidence.segmentation.as_ref().is_some_and(|s|s["binding"]["dependencies"].is_object()){
        ensure!(evidence.data_hash.total_sha256==data_hash.total_sha256 && coarse_match && mismatched_symbols.is_empty(),"replay_unavailable");
    }
    let old_curve = st.store.get_verified_run_equity(id, &digest)?;
    let reproduced = evidence.data_hash.total_sha256 == data_hash.total_sha256
        && coarse_match
        && mismatched_symbols.is_empty()
        && same_curve(&old_curve, &output.equity_curve)
        && same_metrics(&original, &output.summary);
    let artifact_drifts = capture.artifact_drifts.clone();
    let drifted_datasets = capture.dataset_drifts.clone();
    let strategy_drift = match (&replay.subprocess, &capture.evidence.subprocess) {
        (Some(old), Some(new)) => strategy_drift(old, &new.code_hash, &new.config_hash, Some(&new.deps_hash)),
        (None, None) => Vec::new(),
        _ => return Err(InvalidRunEvidence.into()),
    };
    let warnings = artifact_drifts
        .iter()
        .map(|id| format!("因子文件已变更：{id}"))
        .chain(
            drifted_datasets
                .iter()
                .map(|id| format!("Dataset SHA-256 已变更：{id}")),
        )
        .chain(strategy_drift.iter().map(|change| format!("子进程策略已变更：{change}")))
        .collect();
    output.summary.hypothesis_id = original.hypothesis_id;
    output.summary.actor = Some(actor);
    output.summary.purpose = Some(RunPurpose::Replay);
    output.summary.parent_run_id = Some(id.into());
    st.publish_backtest(&mut output, access, capture)?;
    Ok(ReplayResult {
        original_run_id: id.into(),
        replay_run_id,
        reproduced,
        evidence_verified: true,
        mismatched_symbols: mismatched_symbols.into_iter().collect(),
        artifact_drifts,
        drifted_datasets,
        strategy_drift,
        restored_redacted_keys,
        warnings,
        summary: output.summary,
    })
}

fn mismatches(old: &PanelSnapshotHash, new: &PanelSnapshotHash) -> Vec<String> {
    old.symbol_sha256
        .keys()
        .chain(new.symbol_sha256.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|symbol| old.symbol_sha256.get(*symbol) != new.symbol_sha256.get(*symbol))
        .cloned()
        .collect()
}

fn same_number(old: f64, new: f64) -> bool {
    old == new || (old - new).abs() <= 1e-12
}

fn same_curve(old: &[EquityPoint], new: &[EquityPoint]) -> bool {
    old.len() == new.len()
        && old.iter().zip(new).all(|(old, new)| {
            old.date == new.date
                && same_number(old.daily_return, new.daily_return)
                && same_number(old.equity, new.equity)
        })
}

fn same_metrics(old: &BacktestRunSummary, new: &BacktestRunSummary) -> bool {
    let values = |m: &PerformanceMetrics| {
        [
            m.total_return,
            m.cagr,
            m.annual_vol,
            m.sharpe,
            m.sortino,
            m.max_dd,
            m.calmar,
            m.turnover_annual,
            m.win_rate,
        ]
    };
    let old = &old.metrics;
    let new = &new.metrics;
    [
        (&old.full, &new.full),
        (&old.in_sample, &new.in_sample),
        (&old.out_of_sample, &new.out_of_sample),
        (&old.benchmark_full, &new.benchmark_full),
        (&old.benchmark_oos, &new.benchmark_oos),
    ]
    .into_iter()
    .all(|(old, new)| {
        old.trade_count == new.trade_count
            && values(old)
                .into_iter()
                .zip(values(new))
                .all(|(a, b)| same_number(a, b))
    })
}
