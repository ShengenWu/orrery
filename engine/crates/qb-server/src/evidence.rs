//! Evidence captured from the inputs of a completed backtest, and frozen replay.

use crate::{Binding, EngineState, InlineExpression, PreparedBacktest, new_run_id, research};
use anyhow::{Result, ensure};
use qb_backtest::{BacktestOutput, resolve_strategy};
use qb_data::{
    DataManager, MarketPanel, SourceEntry, Timeframe, UniverseEntry, UniverseKind, UniverseSel,
    registry::{redact_source_entry, restore_redacted_entry},
    sources::{FactorPanel, membership_sha256},
};
use qb_schema::{
    AccountingMode, Actor, ArtifactSnapshot, BacktestRequest, BacktestRunSummary, EquityPoint,
    ExecutionAssumptionsFull, ExecutionAssumptionsSummary, FactorSource, FactorSpec, FillPrice,
    PanelSnapshotHash, PerformanceMetrics, ReplayRequest, ReplayResult, RunEvidence, RunPurpose,
    UniverseSnapshot, sha256_hex,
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

/// Private SQLite summary fields. The evidence digest binds these resolved
/// inputs without changing the public strategy or request representation.
#[derive(Serialize, Deserialize)]
pub(super) struct ReplayInputs {
    universe: UniverseEntry,
    pub(super) signal_factors: Vec<FactorSpec>,
    cost_sensitivity_bps: Vec<f64>,
    auxiliary_symbols: BTreeMap<Timeframe, Vec<String>>,
}

pub(super) struct ReplayPlan {
    pub(super) data: DataManager,
    pub(super) universe: UniverseSel,
    pub(super) inputs: ReplayInputs,
    artifacts: Vec<ArtifactSnapshot>,
    allow_artifact_drift: bool,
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
            replay.is_none() || frozen.is_some_and(|artifact| &artifact.path == path),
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
    ensure!(expected.is_empty(), InvalidRunEvidence);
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
}

impl RunCapture {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        req: &BacktestRequest,
        summary: &BacktestRunSummary,
        panel: &FactorPanel,
        source: &SourceEntry,
        universe: UniverseEntry,
        signal_factors: Vec<FactorSpec>,
        filters: &[FactorSpec],
        rules: &BTreeMap<String, InlineExpression>,
        auxiliary_panels: BTreeMap<Timeframe, UniverseSnapshot>,
        artifacts: Vec<ArtifactSnapshot>,
        artifact_drifts: Vec<String>,
    ) -> Result<Self> {
        let (assumptions, full) = execution_assumptions(
            panel,
            summary,
            source,
            signal_factors
                .iter()
                .chain(filters)
                .chain(rules.values().map(|inline| &inline.factor)),
        )?;
        let (source_snapshot, redacted_keys) = redact_source_entry(source);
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
            universe,
            signal_factors,
            cost_sensitivity_bps: req.cost_sensitivity_bps.clone(),
            auxiliary_symbols,
        };
        let evidence = RunEvidence {
            schema_version: 1,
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
            artifacts,
            execution_assumptions: full,
            subprocess: None,
        };
        Ok(Self {
            evidence,
            assumptions,
            inputs,
            artifact_drifts,
        })
    }

    pub(super) fn save(
        self,
        store: &Store,
        output: &mut BacktestOutput,
        access: Option<i64>,
    ) -> Result<()> {
        output.summary.execution_assumptions = Some(self.assumptions);
        store.save_run_with_evidence(
            &mut output.summary,
            &output.equity_curve,
            &output.trades,
            access,
            &serde_json::to_vec_pretty(&self.evidence)?,
            &serde_json::to_value(self.inputs)?,
        )
    }
}

fn execution_assumptions<'a>(
    panel: &MarketPanel,
    summary: &BacktestRunSummary,
    source: &SourceEntry,
    factors: impl Iterator<Item = &'a FactorSpec>,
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
    if execution.fill_price == FillPrice::VwapNext && panel.has_vwap {
        limitations.push(
            "vwap_next 在原生数据源有 vwap 列但单格缺失时按 close 成交（M7.2d 前局限）".into(),
        );
    }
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
        limitations.push("权重路径不模拟股数、现金、保证金或强平".into());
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
    let has_financing = execution.cash_rate_annual != 0.0
        || execution.borrow_rate_annual.is_some()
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
        evidence.schema_version == 1 && evidence.run_id == id,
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

    research::check_trial(
        &st.store,
        actor,
        original.hypothesis_id.as_deref(),
        original.window.has_oos(),
    )?;
    let current = if evidence.redacted_keys.is_empty() {
        None
    } else {
        st.data.source_entry(&evidence.source_id).ok()
    };
    let (source, restored_redacted_keys) = restore_redacted_entry(
        &evidence.source_snapshot,
        current.as_ref(),
        &evidence.redacted_keys,
    )?;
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
    let strategy = resolve_strategy(
        &original.spec,
        full.execution.clone(),
        &universe.market,
        full.timeframe,
    )?;
    strategy.validate_native_signals()?;
    ensure!(strategy.execution() == &full.execution, InvalidRunEvidence);
    let data = st.data.from_snapshot(
        &evidence.source_id,
        source,
        &universe.id,
        inputs.universe.clone(),
    );
    let backtest = BacktestRequest {
        strategy: original.spec.clone(),
        universe_id: Some(universe.id.clone()),
        source_id: Some(evidence.source_id.clone()),
        timeframe: Some(full.timeframe),
        window: original.window.clone(),
        benchmark: Some(original.benchmark.clone()),
        cost_sensitivity_bps: inputs.cost_sensitivity_bps.clone(),
        hypothesis_id: original.hypothesis_id.clone(),
    };
    let rules = EngineState::prepare_rule_expressions(
        &data,
        &evidence.source_id,
        full.timeframe,
        &original.spec,
    )?;
    let prepared = PreparedBacktest {
        binding: Binding {
            universe_id: universe.id.clone(),
            source_id: evidence.source_id,
            market: universe.market.clone(),
        },
        timeframe: full.timeframe,
        strategy,
        actor: Some(actor),
        generation: data.factor_cache().generation(),
        rules,
    };
    let replay = ReplayPlan {
        data,
        universe: UniverseSel::Frozen {
            snapshot: Arc::new(universe),
            auxiliary_symbols: Arc::new(inputs.auxiliary_symbols.clone()),
        },
        inputs,
        artifacts: evidence.artifacts,
        allow_artifact_drift: request.allow_artifact_drift,
    };
    let replay_run_id = new_run_id();
    let (mut output, access, capture) = st.simulate_frozen_request(
        &backtest,
        prepared,
        &replay_run_id,
        true,
        &|| false,
        Some(&replay),
    )?;
    let capture = capture.expect("replay simulation captures evidence");
    let data_hash = &capture.evidence.data_hash;
    let mismatched_symbols = mismatches(&evidence.data_hash, data_hash);
    let old_curve = st.store.get_verified_run_equity(id, &digest)?;
    let reproduced = evidence.data_hash.total_sha256 == data_hash.total_sha256
        && mismatched_symbols.is_empty()
        && same_curve(&old_curve, &output.equity_curve)
        && same_metrics(&original, &output.summary);
    let artifact_drifts = capture.artifact_drifts.clone();
    let warnings = artifact_drifts
        .iter()
        .map(|id| format!("因子文件已变更：{id}"))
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
        mismatched_symbols,
        artifact_drifts,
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
