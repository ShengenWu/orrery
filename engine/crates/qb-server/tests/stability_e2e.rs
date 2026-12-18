#![cfg(unix)]

use arrow_array::{Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use chrono::{Days, NaiveDate};
use qb_schema::{
    Actor, BacktestRunSummary, CreateHypothesisRequest, DsrReport, DsrVarianceSource, FillPrice,
    HypothesisDetail, ImpactModel, ReplayResult, RunEvidence, RunPurpose, StabilityMetricRange,
    SweepDetail, SweepRowStatus, SweepStatus, SweepSummary, TrialCounts, sha256_hex,
};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

const WINDOW: [&str; 2] = ["2024-01-01", "2024-02-17"];
const SYMBOLS: [&str; 3] = ["US:A", "US:B", "US:SPY"];
const KEYS: [&str; 6] = [
    "baseline",
    "signal_lag_plus_1",
    "fill_price_next_close",
    "fill_price_vwap_next",
    "cost_0.5x",
    "cost_1.5x",
];

struct Fixture {
    root: PathBuf,
    state: Option<Arc<EngineState>>,
    app: Option<Router>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.app.take();
        self.state.take();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        Self::with_options(true, false)
    }

    fn with_options(vwap: bool, truncate_alternate: bool) -> Self {
        let root = std::env::temp_dir().join(format!("qb-stability-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Stability study'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description" ;;
        *'"op":"instruments"'*) cat "$3/instruments" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads"
            if [ -e "$3/native-vwap" ]; then
                case "$request" in
                    *'"vwap"'*) ;;
                    *) printf '%s\n' '{"ok":false,"error":"fixture requires VWAP projection"}'; continue ;;
                esac
            fi
            start=$(printf '%s\n' "$request" | sed -n 's/.*"start":"\([^"]*\)".*/\1/p')
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/schema"
            for file in "$3/"*.arrow; do
                date=${file##*/}
                date=${date%.arrow}
                [ -n "$start" ] && [ "$date" \< "$start" ] && continue
                [ -n "$end" ] && [ "$date" \> "$end" ] && continue
                cat "$file"
            done
            cat "$3/end" ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();

        let mut registry = String::from(
            "[markets.US]\nprimary_source = 'base_split'\n\
             [universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B', 'US:SPY']\n",
        );
        for (source, adjustment) in [
            ("base_split", "split"),
            ("alt_total_return", "total_return"),
        ] {
            let path = root.join(source);
            fs::create_dir(&path).unwrap();
            let end = if adjustment == "total_return" && truncate_alternate {
                "2024-02-16"
            } else {
                WINDOW[1]
            };
            write_bars(&path, adjustment, end, vwap);
            registry.push_str(&format!(
                "[sources.{source}]\nname = '{source}'\nmarket = 'US'\nfrequency = '1d'\n\
                 timezone = 'America/New_York'\ncurrency = 'USD'\nadjustment = '{adjustment}'\n\
                 path = '{}'\nadapter = '{}'\n",
                path.display(),
                adapter.display(),
            ));
        }
        fs::write(root.join("registry.toml"), registry).unwrap();
        let mut fixture = Self {
            root,
            state: None,
            app: None,
        };
        fixture.restart();
        fixture.factor("alpha", json!({"type": "dsl", "expression": "alpha"}));
        fixture.factor("close", json!({"type": "dsl", "expression": "close"}));
        fixture
    }

    fn restart(&mut self) {
        self.app.take();
        self.state.take();
        let state =
            EngineState::load_with_registry(&self.root, &self.root.join("registry.toml")).unwrap();
        self.app = Some(build_router(state.clone()));
        self.state = Some(state);
    }

    fn state(&self) -> &EngineState {
        self.state.as_deref().unwrap()
    }

    fn factor(&self, id: &str, source: Value) {
        self.state()
            .register_factor(
                serde_json::from_value(json!({
                    "id": id, "name": id, "source": source,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    fn hypothesis(&self) -> String {
        self.state()
            .store
            .create_hypothesis(
                CreateHypothesisRequest {
                    id: Some("stability-study".into()),
                    title: "Stability study".into(),
                    statement: "The strategy is stable across execution and adjustment assumptions"
                        .into(),
                    family: Some("stability-family".into()),
                    created_by: None,
                },
                Actor::Human,
            )
            .unwrap()
            .id
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        value: Option<Value>,
        actor: Actor,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if actor == Actor::Agent {
            request = request.header("x-qb-actor", "agent");
        }
        let body = if let Some(value) = value {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        } else {
            Body::empty()
        };
        let service = self.app.as_ref().unwrap().clone().into_service::<Body>();
        let response = exchange(service, request.body(body).unwrap()).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> T {
        let (status, value) = self.request(Method::GET, path, None, Actor::Human).await;
        assert_eq!(status, StatusCode::OK, "{path}: {value}");
        serde_json::from_value(value).unwrap()
    }

    async fn start(&self, request: Value, actor: Actor) -> SweepSummary {
        let (status, value) = self
            .request(Method::POST, "/api/v1/sweeps", Some(request), actor)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{value}");
        let result: SweepSummary = serde_json::from_value(value).unwrap();
        assert_eq!(result.status, SweepStatus::Running);
        result
    }

    async fn wait(&self, id: &str) -> SweepDetail {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let detail: SweepDetail = self.get(&format!("/api/v1/sweeps/{id}")).await;
                if detail.summary.status != SweepStatus::Running {
                    assert_eq!(
                        detail.summary.completed_combos
                            + detail.summary.failed_combos
                            + detail.summary.cancelled_combos,
                        detail.summary.total_combos,
                    );
                    return detail;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("sweep did not reach its terminal state")
    }

    async fn ordinary(&self, base: Value) -> BacktestRunSummary {
        let (status, value) = self
            .request(Method::POST, "/api/v1/runs", Some(base), Actor::Human)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        serde_json::from_value(value).unwrap()
    }

    async fn replay(&self, id: &str) {
        let (status, value) = self
            .request(
                Method::POST,
                &format!("/api/v1/runs/{id}/replay"),
                Some(json!({})),
                Actor::Human,
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        let replay: ReplayResult = serde_json::from_value(value).unwrap();
        assert!(replay.reproduced && replay.evidence_verified, "{replay:?}");
        assert_eq!(replay.original_run_id, id);
    }

    fn reads(&self, source: &str) -> Vec<Value> {
        fs::read_to_string(self.root.join(source).join("reads"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

async fn exchange(
    mut service: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
    service.call(request).await.unwrap()
}

fn write_bars(path: &Path, adjustment: &str, end: &str, vwap: bool) {
    let start: NaiveDate = WINDOW[0].parse().unwrap();
    let end: NaiveDate = end.parse().unwrap();
    let rows: Vec<_> = (0..=(end - start).num_days() as u64)
        .flat_map(|day| {
            SYMBOLS.into_iter().enumerate().map(move |(index, symbol)| {
                (
                    start.checked_add_days(Days::new(day)).unwrap(),
                    day,
                    index,
                    symbol,
                )
            })
        })
        .collect();
    let mut fields = vec![
        "open", "high", "low", "close", "volume", "dividend", "alpha",
    ];
    if vwap {
        fields.push("vwap");
        fs::File::create(path.join("native-vwap")).unwrap();
    }
    let mut columns: Vec<(&str, Arc<dyn arrow_array::Array>)> = vec![
        (
            "symbol",
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.3))),
        ),
        (
            "ts",
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|row| row.0.to_epoch_days()),
            )),
        ),
    ];
    for field in &fields {
        columns.push((
            field,
            Arc::new(Float64Array::from_iter_values(rows.iter().map(
                |&(_, day, symbol, _)| {
                    let ex_date = 19;
                    let split = adjustment == "split";
                    let wave = ((day + 5 * symbol as u64) as f64 / (2.0 + symbol as f64)).sin();
                    let gap = if symbol == 0 && day >= ex_date {
                        -12.0
                    } else {
                        0.0
                    };
                    let adjusted = if !split && symbol == 0 && day < ex_date {
                        0.87
                    } else {
                        1.0
                    };
                    let close =
                        (90.0 - 18.0 * symbol as f64 + 0.17 * day as f64 + 4.0 * wave + gap)
                            * adjusted;
                    let open = close - 1.5 * wave;
                    match *field {
                        "open" => open,
                        "high" => close.max(open) + 2.0,
                        "low" => close.min(open) - 2.0,
                        "vwap" => close + 0.75,
                        "volume" => 20_000.0,
                        "dividend" if split && day == ex_date && symbol == 0 => 12.0,
                        "dividend" => 0.0,
                        "alpha" if symbol == 2 => -5.0,
                        "alpha" => f64::from(((day / 3 + symbol as u64) % 2) as u32),
                        _ => close,
                    }
                },
            ))),
        ));
    }
    let batch = RecordBatch::try_from_iter(columns).unwrap();
    for (day, rows) in rows.chunks_exact(SYMBOLS.len()).enumerate() {
        let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
        let schema_end = writer.get_ref().len();
        writer
            .write(&batch.slice(day * SYMBOLS.len(), rows.len()))
            .unwrap();
        let batch_end = writer.get_ref().len();
        let stream = writer.into_inner().unwrap();
        if day == 0 {
            fs::write(path.join("schema"), &stream[..schema_end]).unwrap();
            fs::write(path.join("end"), &stream[batch_end..]).unwrap();
        }
        fs::write(
            path.join(format!("{}.arrow", rows[0].0)),
            &stream[schema_end..batch_end],
        )
        .unwrap();
    }
    let describe = json!({
        "market": "US", "frequency": "1d", "timezone": "America/New_York", "currency": "USD",
        "adjustment": adjustment, "fields": fields, "natural_order": "by_time",
    });
    let instruments = SYMBOLS.map(|symbol| json!({"symbol": symbol, "start": start, "end": end}));
    for (file, result) in [
        ("description", describe),
        ("instruments", json!(instruments)),
    ] {
        fs::write(
            path.join(file),
            format!("{}\n", json!({"ok": true, "result": result})),
        )
        .unwrap();
    }
}

fn request() -> Value {
    json!({
        "kind": {"type": "stability"},
        "base": {
            "strategy": {
                "id": "stability", "name": "Stability", "spec_version": 2,
                "execution_overrides": {"accounting": "weights"},
                "signals": [{"factor_id": "alpha", "weight": 1.0}],
                "portfolio": {"select": {"type": "rank", "long": {"type": "top_n", "n": 1}},
                              "sizing": {"type": "equal"},
                              "rebalance_config": {"schedule": {"type": "every_n_bars", "n": 1}}},
            },
            "window": {"in_sample": WINDOW},
            "cost_sensitivity_bps": [],
        },
    })
}

fn assert_range(actual: &StabilityMetricRange, values: &[f64]) {
    let min = values.iter().copied().reduce(f64::min).unwrap();
    let max = values.iter().copied().reduce(f64::max).unwrap();
    assert_eq!(actual.baseline, Some(values[0]));
    assert_eq!(actual.min, Some(min));
    assert_eq!(actual.max, Some(max));
    assert_close(
        actual.max_abs_delta.unwrap(),
        (min - values[0]).abs().max((max - values[0]).abs()),
    );
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() <= 1e-12 * expected.abs().max(1.0),
        "{actual} != {expected}"
    );
}

fn assert_metrics(detail: &SweepDetail, runs: &[BacktestRunSummary]) {
    let report = detail.stability.as_ref().unwrap();
    for (range, metric, row_metric) in [
        (
            &report.sharpe_range,
            (|r: &BacktestRunSummary| r.metrics.full.sharpe) as fn(&BacktestRunSummary) -> f64,
            (|r: &qb_schema::StabilityPerturbationRow| (r.sharpe, r.sharpe_delta))
                as fn(&qb_schema::StabilityPerturbationRow) -> _,
        ),
        (
            &report.cagr_range,
            |r| r.metrics.full.cagr,
            |r| (r.cagr, r.cagr_delta),
        ),
        (
            &report.max_drawdown_range,
            |r| r.metrics.full.max_dd,
            |r| (r.max_drawdown, r.max_drawdown_delta),
        ),
    ] {
        let values: Vec<_> = runs.iter().map(metric).collect();
        assert_range(range, &values);
        for (row, &value) in report.perturbations.iter().zip(&values) {
            let (actual, delta) = row_metric(row);
            assert_eq!(actual, Some(value));
            assert_close(delta.unwrap(), value - values[0]);
        }
    }
}

async fn completed_runs(
    fixture: &Fixture,
    detail: &SweepDetail,
    actor: Actor,
) -> Vec<BacktestRunSummary> {
    assert_eq!(detail.summary.status, SweepStatus::Completed, "{detail:?}");
    assert_eq!(detail.summary.kind_type, "stability");
    assert_eq!(detail.summary.actor, actor);
    let report = detail.stability.as_ref().unwrap();
    assert_eq!(report.perturbations.len(), detail.rows.len());
    assert!(detail.heatmap.is_none());
    let mut runs: Vec<BacktestRunSummary> = fixture
        .get(&format!(
            "/api/v1/runs?sweep_id={}",
            detail.summary.sweep_id,
        ))
        .await;
    runs.sort_by_key(|run| run.combo_index);
    assert_eq!(runs.len(), detail.rows.len());
    for ((run, row), perturbation) in runs.iter().zip(&detail.rows).zip(&report.perturbations) {
        assert_eq!(run.actor, Some(actor));
        assert_eq!(run.purpose, Some(RunPurpose::Robustness));
        assert_eq!(run.combo_index, Some(row.combo_index));
        assert_eq!(row.status, SweepRowStatus::Completed, "{row:?}");
        assert_eq!(perturbation.status, row.status);
        assert_eq!(perturbation.key, row.params["perturbation"]);
        assert_eq!(perturbation.label, row.label);
        assert_eq!(row.run_id.as_deref(), Some(run.run_id.as_str()));
        assert_eq!(perturbation.run_id, row.run_id);
        let (bytes, digest) = fixture
            .state()
            .store
            .load_run_evidence(&run.run_id)
            .unwrap()
            .unwrap();
        assert_eq!(run.evidence_sha256, digest);
        assert_eq!(digest.unwrap(), sha256_hex(&bytes));
        let evidence: RunEvidence = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(evidence.run_id, run.run_id);
        assert_eq!(evidence.source_id, run.source_id);
        assert_eq!(evidence.execution_assumptions.execution, run.execution);
        assert_eq!(run.window.in_sample, WINDOW);
    }
    assert_eq!(
        report.baseline_run_id,
        runs.first().map(|run| run.run_id.clone())
    );
    runs
}

#[tokio::test]
async fn default_weights_share_one_vwap_projection_match_standalone_and_replay() {
    let fixture = Fixture::new();
    let body = request();
    let accepted = fixture.start(body.clone(), Actor::Human).await;
    assert_eq!(accepted.total_combos, 6);
    let detail = fixture.wait(&accepted.sweep_id).await;
    let runs = completed_runs(&fixture, &detail, Actor::Human).await;
    let report = detail.stability.as_ref().unwrap();
    assert_eq!(
        report
            .perturbations
            .iter()
            .map(|row| row.key.as_str())
            .collect::<Vec<_>>(),
        KEYS
    );
    assert_eq!(report.perturbations[0].holding_overlap, Some(1.0));
    assert!(report.perturbations[0].overlap_bars > 0);
    let overlaps: Vec<_> = report.perturbations[1..]
        .iter()
        .map(|row| row.holding_overlap.unwrap())
        .collect();
    assert_eq!(
        report.min_holding_overlap,
        overlaps.iter().copied().reduce(f64::min)
    );
    assert_close(
        report.mean_holding_overlap.unwrap(),
        overlaps.iter().sum::<f64>() / 5.0,
    );
    assert!((0.0..1.0).contains(&report.min_holding_overlap.unwrap()));
    assert!(
        report.min_holding_overlap <= report.mean_holding_overlap
            && report.mean_holding_overlap <= Some(1.0)
    );
    let reads = fixture.reads("base_split");
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(
        reads[0]["fields"]
            .as_array()
            .unwrap()
            .contains(&json!("vwap"))
    );
    assert!(fixture.reads("alt_total_return").is_empty());
    assert_metrics(&detail, &runs);

    let actual_dates = |id: &str| {
        fixture
            .state()
            .store
            .get_equity_curve(id)
            .unwrap()
            .into_iter()
            .map(|point| point.date)
            .collect::<Vec<_>>()
    };
    let dates = actual_dates(&runs[0].run_id);
    assert_eq!(
        [
            dates.first().unwrap().as_str(),
            dates.last().unwrap().as_str()
        ],
        WINDOW
    );
    let evidence: RunEvidence = fixture
        .get(&format!("/api/v1/runs/{}/evidence", runs[0].run_id))
        .await;
    for run in &runs {
        assert_eq!(actual_dates(&run.run_id), dates);
        let child: RunEvidence = fixture
            .get(&format!("/api/v1/runs/{}/evidence", run.run_id))
            .await;
        assert_eq!(child.data_hash, evidence.data_hash);
    }
    assert_eq!(runs[0].execution.signal_lag_bars, 1);
    assert_eq!(runs[1].execution.signal_lag_bars, 2);
    assert_eq!(runs[2].execution.fill_price, FillPrice::NextClose);
    let vwap = &runs[3];
    assert_eq!(vwap.execution.fill_price, FillPrice::VwapNext);
    let trades = fixture
        .state()
        .store
        .query_trades(&vwap.run_id, None, None, None, 100)
        .unwrap();
    let first = trades.first().unwrap();
    let day = (first.date.parse::<NaiveDate>().unwrap() - WINDOW[0].parse::<NaiveDate>().unwrap())
        .num_days();
    let symbol = SYMBOLS.iter().position(|&s| s == first.symbol).unwrap() as i64;
    let close = 90.0 - 18.0 * symbol as f64
        + 0.17 * day as f64
        + 4.0 * ((day + 5 * symbol) as f64 / (2.0 + symbol as f64)).sin();
    assert_close(first.price, close + 0.75);

    let mut ordinary = body["base"].clone();
    ordinary["strategy"] = json!(vwap.spec);
    let standalone = fixture.ordinary(ordinary).await;
    assert_eq!(json!(standalone.metrics), json!(vwap.metrics));
    let equity = |id| fixture.state().store.get_equity_curve(id).unwrap();
    assert_eq!(
        json!(equity(&standalone.run_id)),
        json!(equity(&vwap.run_id))
    );
    fixture.replay(&vwap.run_id).await;
}

#[tokio::test]
async fn shares_human_and_agent_leave_nonempty_trial_scope_and_variance_unchanged_after_restart() {
    let mut fixture = Fixture::new();
    let hypothesis = fixture.hypothesis();
    let mut body = request();
    body["base"]["hypothesis_id"] = json!(hypothesis);
    body["base"]["strategy"]["execution_overrides"] = json!({
        "accounting": "shares", "account": {"initial_capital": 200_000.0},
        "commission_bps": 10.0, "min_commission": 3.0, "impact": {"type": "sqrt", "k": 0.125},
    });
    let first = fixture.ordinary(body["base"].clone()).await;
    let mut comparator = body["base"].clone();
    comparator["strategy"]["signals"][0]["factor_id"] = json!("close");
    fixture.ordinary(comparator).await;
    let before: TrialCounts = fixture.get("/api/v1/trials").await;
    let hypothesis_path = format!("/api/v1/hypotheses/{hypothesis}");
    let family_before: HypothesisDetail = fixture.get(&hypothesis_path).await;
    let dsr_path = format!("/api/v1/runs/{}/dsr", first.run_id);
    let dsr_before: DsrReport = fixture.get(&dsr_path).await;
    assert_eq!(
        (
            before.total_trials,
            family_before.family_trials,
            dsr_before.family_dsr.n_trials
        ),
        (2, 2, 2)
    );
    assert_eq!(dsr_before.variance_source, DsrVarianceSource::FamilyRuns);
    assert!(dsr_before.sharpe_variance > 0.0);

    let mut reports = Vec::new();
    for actor in [Actor::Human, Actor::Agent] {
        let accepted = fixture.start(body.clone(), actor).await;
        let detail = fixture.wait(&accepted.sweep_id).await;
        let runs = completed_runs(&fixture, &detail, actor).await;
        assert_eq!(runs.len(), 6);
        assert_eq!(runs[0].execution, first.execution);
        for (index, scale) in [(4, 0.5), (5, 1.5)] {
            let mut expected = first.execution.clone();
            expected.commission_bps *= scale;
            expected.slippage_bps *= scale;
            expected.spread_bps *= scale;
            expected.min_commission = Some(3.0 * scale);
            expected.impact = Some(ImpactModel::Sqrt { k: 0.125 * scale });
            assert_eq!(runs[index].execution, expected);
            assert_eq!(
                detail.rows[index].params["commission_bps"],
                json!(expected.commission_bps)
            );
            assert_eq!(
                detail.rows[index].params["min_commission"],
                json!(expected.min_commission)
            );
            assert_eq!(detail.rows[index].params["impact"], json!(expected.impact));
        }
        assert!(runs[4].metrics.full.total_return > runs[5].metrics.full.total_return);
        assert_metrics(&detail, &runs);
        let after: TrialCounts = fixture.get("/api/v1/trials").await;
        let family_after: HypothesisDetail = fixture.get(&hypothesis_path).await;
        assert_eq!(json!(before), json!(after));
        assert_eq!(family_before.family_trials, family_after.family_trials);
        let dsr_after: DsrReport = fixture.get(&dsr_path).await;
        assert_eq!(json!(dsr_before), json!(dsr_after));
        let baseline_dsr: DsrReport = fixture
            .get(&format!("/api/v1/runs/{}/dsr", runs[0].run_id))
            .await;
        assert_eq!(
            baseline_dsr.family_dsr.n_trials,
            dsr_before.family_dsr.n_trials
        );
        assert_eq!(
            baseline_dsr.global_dsr.n_trials,
            dsr_before.global_dsr.n_trials
        );
        assert_eq!(baseline_dsr.variance_source, DsrVarianceSource::FamilyRuns);
        assert_eq!(baseline_dsr.sharpe_variance, dsr_before.sharpe_variance);
        assert_eq!(baseline_dsr.bar_sharpe, dsr_before.bar_sharpe);
        println!(
            "{actor:?}: workspace +0, family +0, N={}, V={:.15}, 6 verified robustness children",
            baseline_dsr.family_dsr.n_trials, baseline_dsr.sharpe_variance
        );
        let path = format!("/api/v1/sweeps/{}", accepted.sweep_id);
        reports.push((fixture.get::<Value>(&path).await, path));
    }
    fixture.restart();
    for (before_restart, path) in reports {
        assert_eq!(fixture.get::<Value>(&path).await, before_restart);
    }
}

#[tokio::test]
async fn quantdinger_split_and_total_return_are_independently_read_and_bound_to_evidence() {
    let fixture = Fixture::new();
    let mut body = request();
    body["kind"]["alternate_sources"] = json!(["alt_total_return"]);
    body["base"]["strategy"]["signals"][0]["factor_id"] = json!("close");
    let accepted = fixture.start(body.clone(), Actor::Human).await;
    let detail = fixture.wait(&accepted.sweep_id).await;
    let runs = completed_runs(&fixture, &detail, Actor::Human).await;
    assert_eq!(runs.len(), 7);
    let row = &detail.stability.as_ref().unwrap().perturbations[6];
    assert_eq!(row.key, "source_alt_total_return");
    assert_eq!(detail.rows[6].params["source_id"], "alt_total_return");
    let (base, alternate) = (&runs[0], &runs[6]);
    assert_eq!(base.source_id, "base_split");
    assert_eq!(alternate.source_id, "alt_total_return");
    assert_eq!(alternate.execution, base.execution);
    assert_eq!(alternate.timeframe, base.timeframe);
    assert_eq!(json!(alternate.window), json!(base.window));
    let base_evidence: RunEvidence = fixture
        .get(&format!("/api/v1/runs/{}/evidence", base.run_id))
        .await;
    let alt_evidence: RunEvidence = fixture
        .get(&format!("/api/v1/runs/{}/evidence", alternate.run_id))
        .await;
    assert_eq!(base_evidence.source_snapshot["adjustment"], "split");
    assert_eq!(alt_evidence.source_snapshot["adjustment"], "total_return");
    assert_ne!(base_evidence.data_hash, alt_evidence.data_hash);
    assert_eq!(fixture.reads("base_split").len(), 1);
    assert_eq!(fixture.reads("alt_total_return").len(), 1);
    assert_eq!(
        fixture.reads("base_split"),
        fixture.reads("alt_total_return")
    );
    let ex_date = "2024-01-20";
    let equity = |id: &str| fixture.state().store.get_equity_curve(id).unwrap();
    let base_equity = equity(&base.run_id);
    let alt_equity = equity(&alternate.run_id);
    let ex_index = base_equity
        .iter()
        .position(|bar| bar.date == ex_date)
        .unwrap();
    assert_eq!(alt_equity[ex_index].date, ex_date);
    assert_ne!(base_equity[ex_index].equity, alt_equity[ex_index].equity);
    assert_ne!(row.cagr_delta, Some(0.0));
    assert_metrics(&detail, &runs);
    fixture.replay(&alternate.run_id).await;
}

#[tokio::test]
async fn invalid_requests_fail_before_publication_and_grid_omits_stability() {
    let fixture = Fixture::new();
    let mut invalid = vec![(request(), Actor::Agent, "hypothesis_id")];
    for out_of_sample in [
        json!(["2024-03-01", "2024-04-01"]),
        json!(["2024-03-01", ""]),
    ] {
        let mut body = request();
        body["base"]["window"]["out_of_sample"] = out_of_sample;
        invalid.push((body, Actor::Human, "样本外"));
    }
    for (sources, message) in [
        (json!(["missing"]), "missing"),
        (json!(["alt_total_return", "alt_total_return"]), "duplicate"),
        (json!(["base_split"]), "baseline"),
        (json!([""]), "empty"),
    ] {
        let mut body = request();
        body["kind"]["alternate_sources"] = sources;
        invalid.push((body, Actor::Human, message));
    }
    let mut limited = request();
    limited["kind"]["alternate_sources"] = json!(["alt_total_return"]);
    limited["max_combinations"] = json!(6);
    invalid.push((limited, Actor::Human, "exceeding limit"));
    for (body, actor, message) in invalid {
        let (status, value) = fixture
            .request(Method::POST, "/api/v1/sweeps", Some(body), actor)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert!(value.to_string().contains(message), "{value}");
    }
    assert!(fixture.reads("base_split").is_empty());
    assert!(fixture.reads("alt_total_return").is_empty());
    let mut body = request();
    body["kind"]["alternate_sources"] = json!(["alt_total_return"]);
    let truncated = Fixture::with_options(true, true);
    let (status, value) = truncated
        .request(Method::POST, "/api/v1/sweeps", Some(body), Actor::Human)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
    assert!(value.to_string().contains("coverage differs"), "{value}");
    for f in [&fixture, &truncated] {
        assert!(
            f.get::<Vec<SweepSummary>>("/api/v1/sweeps")
                .await
                .is_empty()
        );
        assert!(
            f.get::<Vec<BacktestRunSummary>>("/api/v1/runs")
                .await
                .is_empty()
        );
    }
    let mut grid = request();
    grid["kind"] = json!({"type": "grid", "axes": [
        {"pointer": "/portfolio/select/long/n", "values": [1]},
    ]});
    let accepted = fixture.start(grid, Actor::Human).await;
    let detail = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(detail.summary.status, SweepStatus::Completed, "{detail:?}");
    let value: Value = fixture
        .get(&format!("/api/v1/sweeps/{}", accepted.sweep_id))
        .await;
    assert!(!value.as_object().unwrap().contains_key("stability"));
}

#[tokio::test]
async fn missing_native_vwap_uses_engine_fallback_and_one_bar_yields_no_valid_results() {
    let fixture = Fixture::with_options(false, false);
    let accepted = fixture.start(request(), Actor::Human).await;
    let detail = fixture.wait(&accepted.sweep_id).await;
    let runs = completed_runs(&fixture, &detail, Actor::Human).await;
    assert_eq!(runs[3].execution.fill_price, FillPrice::VwapNext);
    assert_eq!(fixture.reads("base_split").len(), 1);
    fixture.replay(&runs[3].run_id).await;

    let mut short = request();
    short["base"]["window"]["in_sample"] = json!([WINDOW[0], WINDOW[0]]);
    let accepted = fixture.start(short, Actor::Human).await;
    let failed = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(failed.summary.status, SweepStatus::Failed);
    assert_eq!(
        failed.summary.error.as_deref(),
        Some("all sweep rows failed")
    );
    assert_eq!(failed.summary.failed_combos, 6);
    assert_empty_report(&failed, SweepRowStatus::Failed);
}

#[tokio::test]
async fn unsupported_rule_lag_fails_just_that_perturbation() {
    let fixture = Fixture::new();
    let mut body = request();
    body["base"]["strategy"]["signals"] = json!([]);
    body["base"]["strategy"]["execution_overrides"] = json!({"accounting": "shares"});
    body["base"]["strategy"]["portfolio"] = json!({
        "select": {"type": "rule", "entry_long": {"when": "close > 0", "order": {"type": "market"}}},
        "sizing": {"type": "fixed", "weights": {"US:A": 0.5, "US:B": 0.5}},
    });
    let accepted = fixture.start(body, Actor::Human).await;
    let detail = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(detail.summary.status, SweepStatus::Completed, "{detail:?}");
    assert_eq!(
        (
            detail.summary.completed_combos,
            detail.summary.failed_combos
        ),
        (5, 1)
    );
    let report = detail.stability.unwrap();
    assert_eq!(report.perturbations[0].holding_overlap, Some(1.0));
    assert_eq!(report.perturbations[1].key, "signal_lag_plus_1");
    assert_eq!(report.perturbations[1].status, SweepRowStatus::Failed);
    assert!(report.perturbations[1].run_id.is_none());
    assert!(report.perturbations[1].holding_overlap.is_none());
    assert!(report.perturbations[1].sharpe_delta.is_none());
    assert!(
        detail.rows[1]
            .error
            .as_deref()
            .unwrap()
            .contains("cannot apply the increased signal lag")
    );
    assert_eq!(fixture.reads("base_split").len(), 1);
}

fn assert_empty_report(detail: &SweepDetail, status: SweepRowStatus) {
    let report = detail.stability.as_ref().unwrap();
    assert!(report.baseline_run_id.is_none());
    assert_eq!(report.perturbations.len(), 6);
    for row in &report.perturbations {
        assert_eq!(row.status, status);
        assert!(row.run_id.is_none() && row.holding_overlap.is_none());
        assert_eq!(row.overlap_bars, 0);
        assert!(
            row.sharpe_delta.is_none()
                && row.cagr_delta.is_none()
                && row.max_drawdown_delta.is_none()
        );
    }
    for range in [
        &report.sharpe_range,
        &report.cagr_range,
        &report.max_drawdown_range,
    ] {
        assert!(
            range.baseline.is_none()
                && range.min.is_none()
                && range.max.is_none()
                && range.max_abs_delta.is_none()
        );
    }
    assert!(report.min_holding_overlap.is_none() && report.mean_holding_overlap.is_none());
}

struct FifoWriter(Child);

impl Drop for FifoWriter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn cancel_stability_leaves_no_runs_when_the_first_worker_is_blocked() {
    let fixture = Fixture::new();
    let fifo = fixture.root.join("slow.csv");
    let factor = b"date,symbol,value\n2024-01-01,US:A,1\n";
    fs::write(&fifo, factor).unwrap();
    fixture.factor("slow", json!({"type": "artifact", "path": "slow.csv"}));
    fs::remove_file(&fifo).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut writer = FifoWriter(
        Command::new("sh")
            .arg("-c")
            .arg(r#"exec 3>"$1"; printf 'ready\n'; cat >&3"#)
            .arg("sh")
            .arg(&fifo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut body = request();
    body["concurrency"] = json!(1);
    body["base"]["strategy"]["signals"][0]["factor_id"] = json!("slow");
    let accepted = fixture.start(body, Actor::Human).await;
    let stdout = writer.0.stdout.take().unwrap();
    let ready = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).unwrap();
            line
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ready, "ready\n");

    let path = format!("/api/v1/sweeps/{}/cancel", accepted.sweep_id);
    let (status, summary) = fixture
        .request(Method::POST, &path, None, Actor::Human)
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["status"], "running");
    writer.0.stdin.take().unwrap().write_all(factor).unwrap();
    assert!(writer.0.wait().unwrap().success());
    let detail = fixture.wait(&accepted.sweep_id).await;
    assert_eq!(detail.summary.status, SweepStatus::Cancelled, "{detail:?}");
    assert_eq!(detail.summary.cancelled_combos, 6);
    assert_empty_report(&detail, SweepRowStatus::Cancelled);
    assert!(
        fixture
            .get::<Vec<BacktestRunSummary>>("/api/v1/runs")
            .await
            .is_empty()
    );
    assert_eq!(
        fixture
            .request(Method::POST, &path, None, Actor::Human)
            .await
            .0,
        StatusCode::OK
    );
}
