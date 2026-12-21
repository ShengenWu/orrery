#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::NaiveDate;
use qb_data::{SourceEntry, UniverseEntry, UniverseKind, UniverseSel, sources::FactorPanel};
use qb_schema::{DatasetInfo, FactorSpec, Timeframe, TradeRecord, TradeSide, sha256_hex};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf,
    sync::Arc,
};

const DATASETS: &str = "/api/v1/datasets";
const RUNS: &str = "/api/v1/runs";
const SYMBOLS: [&str; 7] = ["US:A", "US:B", "US:C", "US:D", "US:E", "US:F", "US:SPY"];
const DAYS: [i32; 14] = [2, 3, 4, 5, 8, 9, 10, 11, 12, 16, 17, 18, 19, 22];

fn date32(day: i32) -> i32 {
    (NaiveDate::from_ymd_opt(2024, 1, day as u32).unwrap()
        - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap())
    .num_days() as i32
}

fn stream(batch: &RecordBatch) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut bytes, &batch.schema()).unwrap();
        writer.write(batch).unwrap();
        writer.finish().unwrap();
    }
    bytes
}

fn labels(fields: &[(&str, Vec<&str>)]) -> Vec<u8> {
    let mut columns: Vec<(&str, ArrayRef)> = vec![
        ("symbol", Arc::new(StringArray::from(SYMBOLS.to_vec()))),
        (
            "ts",
            Arc::new(Date32Array::from(vec![date32(2); SYMBOLS.len()])),
        ),
    ];
    columns.extend(fields.iter().map(|(name, values)| {
        (
            *name,
            Arc::new(StringArray::from(values.clone())) as ArrayRef,
        )
    }));
    stream(&RecordBatch::try_from_iter(columns).unwrap())
}

struct Fixture {
    root: PathBuf,
    state: Arc<EngineState>,
    router: Router,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-datasets-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Datasets'\ndefault_universe = 'pool'\n[storage]\nstate_dir = 'custom-state'\n",
        ).unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!(
                "[universes.pool]\nmarket = 'US'\ntype = 'static'\nsymbols = {:?}\n",
                &SYMBOLS[..6],
            ),
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"membership"'*) cat "$3/membership.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            attempts=0
            while [ -f "$3/hold-read" ] && [ "$attempts" -lt 500 ]; do
                sleep 0.02
                attempts=$((attempts + 1))
            done
            case "$request" in
                *'"my_sector"'*|*'"regime"'*|*'"resampled_label"'*|*'"weekly_sector"'*) printf '%s\n' '{"ok":false,"error":"dataset field sent to adapter"}' ;;
                *'"US:C"'*'"US:SPY"'*) printf '%s\n' '{"ok":true,"stream":true}'; cat "$3/bars.arrow" ;;
                *'"US:C"'*) printf '%s\n' '{"ok":true,"stream":true}'; cat "$3/pool-bars.arrow" ;;
                *) printf '%s\n' '{"ok":true,"stream":true}'; cat "$3/rotating-bars.arrow" ;;
            esac
            ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let base_fields = ["open", "high", "low", "close", "volume"];
        fs::write(
            root.join("description.json"),
            format!(
                "{}\n",
                json!({
                    "ok": true, "result": {
                        "market": "US", "frequency": "1d", "timezone": "America/New_York",
                        "currency": "USD", "adjustment": "raw", "natural_order": "by_time",
                        "fields": ["open", "high", "low", "close", "volume", "native_numeric"],
                        "categorical_fields": ["native_group"], "memberships": ["rotating"]
                    }
                })
            ),
        )
        .unwrap();
        let instruments = SYMBOLS.map(|id| {
            json!({
                "symbol": id, "start": "2024-01-02", "end": "2024-01-22"
            })
        });
        fs::write(
            root.join("instruments.json"),
            format!("{}\n", json!({"ok": true, "result": instruments})),
        )
        .unwrap();
        fs::write(
            root.join("membership.json"),
            format!(
                "{}\n",
                json!({"ok": true, "result": [
                    {"symbol": "US:A", "start": "2024-01-02", "end": "2024-01-03"},
                    {"symbol": "US:B", "start": "2024-01-04"}
                ]})
            ),
        )
        .unwrap();
        let rotating = ["US:A", "US:B", "US:SPY"];
        for (file, symbols) in [
            ("bars.arrow", &SYMBOLS[..]),
            ("pool-bars.arrow", &SYMBOLS[..6]),
            ("rotating-bars.arrow", &rotating[..]),
        ] {
            let rows = DAYS.into_iter().flat_map(|day| {
                symbols
                    .iter()
                    .copied()
                    .enumerate()
                    .map(move |(symbol, id)| (day, symbol, id))
            });
            let mut columns: Vec<(&str, ArrayRef)> = vec![
                (
                    "symbol",
                    Arc::new(StringArray::from_iter_values(rows.clone().map(|row| row.2))),
                ),
                (
                    "ts",
                    Arc::new(Date32Array::from_iter_values(
                        rows.clone().map(|row| date32(row.0)),
                    )),
                ),
            ];
            for field in base_fields {
                let data = Float64Array::from_iter_values(rows.clone().map(|(day, symbol, id)| {
                    let price = match (file, id) {
                        ("rotating-bars.arrow", _) => 100.0,
                        (_, "US:SPY") => 10_000.0,
                        _ => 100.0 + (symbol + 1) as f64 * f64::from(day),
                    };
                    match field {
                        "high" => price + 1.0,
                        "low" => price - 1.0,
                        "volume" => 1_000_000.0,
                        _ => price,
                    }
                }));
                columns.push((field, Arc::new(data)));
            }
            fs::write(
                root.join(file),
                stream(&RecordBatch::try_from_iter(columns).unwrap()),
            )
            .unwrap();
        }
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                let source = SourceEntry {
                    name: "Fixture".into(),
                    market: "US".into(),
                    frequency: "1d".into(),
                    timezone: "America/New_York".into(),
                    currency: "USD".into(),
                    adjustment: "raw".into(),
                    path: root.to_str().unwrap().into(),
                    adapter: adapter.to_str().unwrap().into(),
                    kind: Default::default(),
                    delay: None,
                    ffill_max_age: None,
                    field_aggregations: Default::default(),
                    bars_per_year: Default::default(),
                    adapter_args: Default::default(),
                };
                registry.sources.insert("test".into(), source.clone());
                registry.universes.insert(
                    "rotating".into(),
                    UniverseEntry {
                        name: None,
                        market: "US".into(),
                        kind: UniverseKind::Membership,
                        symbols: vec![],
                        source: Some("test".into()),
                        membership: None,
                    },
                );
                registry.sources.insert(
                    "unavailable".into(),
                    SourceEntry {
                        adapter: root.join("missing-adapter").to_str().unwrap().into(),
                        ..source
                    },
                );
                Ok(())
            })
            .unwrap();
        let router = build_router(state.clone());
        Self {
            root,
            state,
            router,
        }
    }

    async fn request(&self, request: Request<Body>, expected: StatusCode) -> Value {
        let response = send(self.router.clone().into_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn get(&self, path: &str, expected: StatusCode) -> Value {
        self.request(Request::get(path).body(Body::empty()).unwrap(), expected)
            .await
    }

    fn read_count(&self) -> usize {
        fs::read_to_string(self.root.join("reads.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    async fn upload(&self, id: &str, bytes: Vec<u8>, expected: StatusCode) -> Value {
        self.request(
            Request::post(format!(
                "{DATASETS}?id={id}&source=fixture&name=Test+labels"
            ))
            .header(header::CONTENT_TYPE, "application/vnd.apache.arrow.stream")
            .body(Body::from(bytes))
            .unwrap(),
            expected,
        )
        .await
    }

    async fn post(
        &self,
        path: &str,
        actor: Option<&str>,
        json: &Value,
        expected: StatusCode,
    ) -> Value {
        let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(actor) = actor {
            request = request.header("x-qb-actor", actor);
        }
        self.request(
            request.body(Body::from(json.to_string())).unwrap(),
            expected,
        )
        .await
    }

    async fn factor(&self, id: &str, expression: &str) -> FactorSpec {
        serde_json::from_value(
            self.post(
                "/api/v1/factors",
                None,
                &json!({
                    "id": id, "name": id, "source": {"type": "dsl", "expression": expression}
                }),
                StatusCode::CREATED,
            )
            .await,
        )
        .unwrap()
    }

    async fn trades(&self, spec: &Value) -> Vec<TradeRecord> {
        let run = self.post(RUNS, None, spec, StatusCode::CREATED).await;
        let id = run["run_id"].as_str().unwrap();
        serde_json::from_value(
            self.get(&format!("{RUNS}/{id}/trades"), StatusCode::OK)
                .await,
        )
        .unwrap()
    }

    async fn first_buys(&self, spec: &Value) -> Vec<TradeRecord> {
        let trades = self.trades(spec).await;
        let first = trades
            .iter()
            .map(|trade| &trade.date)
            .min()
            .expect("expected trades");
        let mut buys: Vec<_> = trades
            .iter()
            .filter(|trade| trade.date == *first && matches!(trade.side, TradeSide::Buy))
            .cloned()
            .collect();
        buys.sort_unstable_by(|a, b| a.symbol.cmp(&b.symbol));
        buys
    }

    fn panel(&self, fields: &[&str]) -> FactorPanel {
        self.panel_for("pool", &["US:SPY".into()], fields)
    }

    fn panel_for(&self, universe: &str, extra_symbols: &[String], fields: &[&str]) -> FactorPanel {
        self.state
            .data
            .factor_panel_at(
                "test",
                &UniverseSel::Registered(universe.into()),
                None,
                None,
                extra_symbols,
                &fields
                    .iter()
                    .map(|field| (*field).to_owned())
                    .collect::<Vec<_>>(),
                None,
            )
            .unwrap()
    }

    fn cached_factor(&self, panel: &FactorPanel, factor: &FactorSpec) -> Arc<Vec<f64>> {
        qb_factor::compute_factor_cached(self.state.data.factor_cache(), panel, factor, &self.root)
            .unwrap()
    }
}

async fn send(
    mut app: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
    app.call(request).await.unwrap()
}

fn rank_run() -> Value {
    json!({
        "source_id": "test",
        "strategy": {
            "id": "dataset-rank", "name": "Dataset rank", "spec_version": 2,
            "signals": [{"factor_id": "price", "weight": 1.0}],
            "execution_overrides": {"accounting": "weights"},
            "portfolio": {
                "select": {"type": "rank", "long": {"type": "top_n", "n": 6}},
                "sizing": {"type": "equal"}
            }
        },
        "window": {"in_sample": ["2024-01-02", "2024-01-22"]},
        "cost_sensitivity_bps": []
    })
}

fn buy_symbols(trades: &[TradeRecord]) -> Vec<&str> {
    trades.iter().map(|trade| trade.symbol.as_str()).collect()
}

fn gross_bought(trades: &[TradeRecord]) -> f64 {
    trades.iter().map(|trade| trade.weight_after).sum()
}

#[tokio::test]
async fn asof_uses_final_resampled_bar_coverage_and_honors_null() {
    let f = Fixture::new();
    let columns: [(&str, ArrayRef); 3] = [
        ("symbol", Arc::new(StringArray::from(vec!["US:A"; 3]))),
        (
            "ts",
            Arc::new(Date32Array::from(vec![date32(2), date32(5), date32(8)])),
        ),
        (
            "resampled_label",
            Arc::new(StringArray::from(vec![Some("old"), None, Some("new")])),
        ),
    ];
    let batch = RecordBatch::try_from_iter(columns).unwrap();
    f.upload("weekly", stream(&batch), StatusCode::CREATED)
        .await;
    let panel = f
        .state
        .data
        .factor_panel_at(
            "test",
            &UniverseSel::Registered("pool".into()),
            None,
            None,
            &[],
            &["resampled_label".into()],
            Some(Timeframe::W1),
        )
        .unwrap();
    let symbol = panel.symbol_to_idx["US:A"];
    let category = &panel.categorical["resampled_label"];
    assert_eq!(category.get(panel.idx(0, symbol)), None);
    assert_eq!(category.get(panel.idx(1, symbol)), Some("new"));
}

#[tokio::test]
async fn evaluation_scope_reuses_metrics_without_inflating_global_or_family_trials() {
    let f = Fixture::new();
    f.factor("price", "close").await;
    f.factor(
        "combined",
        "group_rank(close, my_sector) + tf('1w', group_demean(close, weekly_sector))",
    )
    .await;
    for (id, field) in [("daily", "my_sector"), ("weekly", "weekly_sector")] {
        f.upload(
            id,
            labels(&[(field, vec!["T", "T", "T", "F", "F", "F", "X"])]),
            StatusCode::CREATED,
        )
        .await;
    }
    f.post(
        "/api/v1/hypotheses",
        None,
        &json!({"id": "scope", "title": "Scope", "statement": "Check trial reuse", "family": "dataset"}),
        StatusCode::CREATED,
    )
    .await;
    let mut spec = rank_run();
    spec["hypothesis_id"] = json!("scope");
    let run = f.post(RUNS, None, &spec, StatusCode::CREATED).await;
    let dsr = format!("{RUNS}/{}/dsr", run["run_id"].as_str().unwrap());
    let assert_trials = async |evals: usize| {
        let rows = f.get("/api/v1/factor-evals", StatusCode::OK).await;
        assert_eq!(rows.as_array().unwrap().len(), evals);
        let counts = f.get("/api/v1/trials", StatusCode::OK).await;
        assert_eq!(counts, json!({"total_trials": evals + 1, "total_runs": 1, "total_evals": evals}));
        let report = f.get(&dsr, StatusCode::OK).await;
        assert_eq!(report["global_dsr"]["n_trials"], evals + 1);
        assert_eq!(report["family_dsr"]["n_trials"], evals + 1);
    };

    let path = "/api/v1/factors/combined/evaluate";
    let req = json!({"source_id": "test", "hypothesis_id": "scope", "forward_days": 1, "quantiles": 2});
    let evaluate = || f.post(path, None, &req, StatusCode::OK);
    let (first, concurrent) = tokio::join!(evaluate(), evaluate());
    assert_eq!(first, concurrent);
    assert_eq!(first["window"], json!(["2024-01-02", "2024-01-22"]));
    assert_eq!(first, evaluate().await);
    let mut full_window = req.clone();
    full_window["window"] = first["window"].clone();
    assert_eq!(first, f.post(path, None, &full_window, StatusCode::OK).await);
    assert_trials(1).await;

    let mut window = req.clone();
    window["window"] = json!(["2024-01-09", "2024-01-22"]);
    let bounded = f.post(path, None, &window, StatusCode::OK).await;
    assert_eq!(bounded["window"], window["window"]);
    assert_trials(2).await;

    let agent = f.post(path, Some("agent"), &req, StatusCode::OK).await;
    assert_eq!(agent, first);
    assert_eq!(agent, f.post(path, Some("agent"), &req, StatusCode::OK).await);
    assert_trials(3).await;

    f.upload(
        "unused",
        labels(&[("unreferenced", vec!["U"; SYMBOLS.len()])]),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(first, evaluate().await);
    assert_trials(3).await;

    // Replace only the weekly archive. Its field is consumed by the coarse panel.
    f.upload(
        "weekly",
        labels(&[("weekly_sector", vec!["T", "T", "T", "T", "T", "T", "X"])]),
        StatusCode::CREATED,
    )
    .await;
    let new = evaluate().await;
    assert_ne!(new, first);
    assert_eq!(new, evaluate().await);
    assert_trials(4).await;

    let mut invalid = req.clone();
    invalid["window"] = json!(["2024-01-22", "2024-01-02"]);
    f.post(path, None, &invalid, StatusCode::BAD_REQUEST).await;
    f.post("/api/v1/hypotheses/scope/archive", None, &json!({}), StatusCode::OK).await;
    f.post(path, None, &req, StatusCode::BAD_REQUEST).await;
    assert_trials(4).await;
}

#[tokio::test]
async fn replay_pins_main_and_coarse_datasets_and_records_the_replayed_versions() {
    let f = Fixture::new();
    let initial_daily = labels(&[("my_sector", vec!["T", "T", "T", "F", "F", "F", "X"])]);
    let initial_weekly = labels(&[("weekly_sector", vec!["T", "T", "T", "F", "F", "F", "X"])]);
    let next_daily = labels(&[("my_sector", vec!["F", "T", "T", "F", "F", "F", "X"])]);
    let next_weekly = labels(&[("weekly_sector", vec!["T", "T", "T", "T", "F", "F", "X"])]);
    let old_daily = f
        .upload("daily", initial_daily.clone(), StatusCode::CREATED)
        .await;
    let old_weekly = f
        .upload("weekly", initial_weekly.clone(), StatusCode::CREATED)
        .await;
    f.upload(
        "unused",
        labels(&[("unreferenced", vec!["U"; SYMBOLS.len()])]),
        StatusCode::CREATED,
    )
    .await;
    f.factor(
        "combined",
        "group_rank(close, my_sector) + tf('1w', group_demean(close, weekly_sector))",
    )
    .await;
    let mut spec = rank_run();
    spec["strategy"]["signals"][0]["factor_id"] = json!("combined");

    let hold = f.root.join("hold-read");
    fs::write(&hold, "").unwrap();
    let replace_during_read = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while f.read_count() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("original run entered its first adapter read");
        let daily = f.upload("daily", next_daily, StatusCode::CREATED).await;
        let weekly = f
            .upload("weekly", next_weekly.clone(), StatusCode::CREATED)
            .await;
        fs::remove_file(&hold).unwrap();
        (daily, weekly)
    };
    let (original, (new_daily, new_weekly)) = tokio::join!(
        f.post(RUNS, None, &spec, StatusCode::CREATED),
        replace_during_read
    );
    let id = original["run_id"].as_str().unwrap();
    let base = format!("{RUNS}/{id}");
    let original_evidence = f.get(&format!("{base}/evidence"), StatusCode::OK).await;
    assert_eq!(
        original_evidence["datasets"],
        json!([
            {"id":"daily", "sha256":old_daily["sha256"]},
            {"id":"weekly", "sha256":old_weekly["sha256"]}
        ])
    );
    assert_eq!(
        original_evidence["dataset_coarse_hashes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let replay = format!("{base}/replay");
    for args in [json!({}), json!({"allow_artifact_drift":true})] {
        let failure = f.post(&replay, None, &args, StatusCode::CONFLICT).await;
        assert!(failure["error"].as_str().unwrap().contains("daily"));
    }
    let drift = f
        .post(
            &replay,
            None,
            &json!({"allow_dataset_drift":true}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(drift["drifted_datasets"], json!(["daily", "weekly"]));
    assert_eq!(drift["artifact_drifts"], json!([]));
    assert_eq!(drift["warnings"].as_array().unwrap().len(), 2);
    assert_eq!(drift["summary"]["purpose"], "replay");
    assert_eq!(drift["reproduced"], false);
    assert_eq!(drift["mismatched_symbols"], json!(["US:A", "US:D"]));
    let replay_id = drift["replay_run_id"].as_str().unwrap();
    let replayed_evidence = f
        .get(&format!("{RUNS}/{replay_id}/evidence"), StatusCode::OK)
        .await;
    assert_eq!(
        replayed_evidence["datasets"],
        json!([
            {"id":"daily", "sha256":new_daily["sha256"]},
            {"id":"weekly", "sha256":new_weekly["sha256"]}
        ])
    );
    assert_ne!(
        original_evidence["data_hash"]["symbol_sha256"]["US:A"],
        replayed_evidence["data_hash"]["symbol_sha256"]["US:A"]
    );
    assert_eq!(
        original_evidence["data_hash"]["symbol_sha256"]["US:D"],
        replayed_evidence["data_hash"]["symbol_sha256"]["US:D"]
    );
    assert_eq!(
        f.post(
            &format!("{RUNS}/{replay_id}/replay"),
            None,
            &json!({}),
            StatusCode::CREATED
        )
        .await["reproduced"],
        true
    );

    f.upload("daily", initial_daily, StatusCode::CREATED).await;
    f.upload("weekly", initial_weekly, StatusCode::CREATED)
        .await;
    let identical = f.post(&replay, None, &json!({}), StatusCode::CREATED).await;
    assert_eq!(identical["reproduced"], true);
    assert_eq!(identical["mismatched_symbols"], json!([]));
    f.upload("weekly", next_weekly, StatusCode::CREATED).await;
    let coarse_only = f
        .post(
            &replay,
            None,
            &json!({"allow_dataset_drift":true}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(coarse_only["reproduced"], false);
    assert_eq!(coarse_only["drifted_datasets"], json!(["weekly"]));
    assert_eq!(coarse_only["mismatched_symbols"], json!(["US:D"]));
}

#[tokio::test]
async fn replay_rejects_unavailable_dataset_and_does_not_enable_artifact_drift() {
    let f = Fixture::new();
    let dataset = f
        .upload(
            "sectors",
            labels(&[("my_sector", vec!["Tech"; SYMBOLS.len()])]),
            StatusCode::CREATED,
        )
        .await;
    let artifact = f.root.join("score.csv");
    let mut csv = "date,symbol,value\n".to_owned();
    for day in DAYS {
        for (index, symbol) in SYMBOLS.iter().enumerate() {
            csv.push_str(&format!("2024-01-{day:02},{symbol},{index}\n"));
        }
    }
    fs::write(&artifact, &csv).unwrap();
    f.post("/api/v1/factors", None, &json!({
        "id":"score", "name":"score",
        "source":{"type":"artifact", "path":"score.csv", "date_col":"date", "symbol_col":"symbol", "value_col":"value"}
    }), StatusCode::CREATED).await;
    let mut spec = rank_run();
    spec["strategy"]["signals"][0]["factor_id"] = json!("score");
    spec["strategy"]["portfolio"]["select"]["group_by"] = json!("my_sector");
    spec["strategy"]["portfolio"]["select"]["per_group_n"] = json!(1);
    let original = f.post(RUNS, None, &spec, StatusCode::CREATED).await;
    let replay = format!("{RUNS}/{}/replay", original["run_id"].as_str().unwrap());
    fs::write(&artifact, csv.replace(",0\n", ",100\n")).unwrap();
    let failure = f
        .post(
            &replay,
            None,
            &json!({"allow_dataset_drift":true}),
            StatusCode::CONFLICT,
        )
        .await;
    assert!(failure["error"].as_str().unwrap().contains("score"));
    let artifact_drift = f
        .post(
            &replay,
            None,
            &json!({"allow_artifact_drift":true}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(artifact_drift["artifact_drifts"], json!(["score"]));
    assert!(artifact_drift.get("drifted_datasets").is_none());
    fs::write(&artifact, csv).unwrap();

    let dir = f.root.join("custom-state/datasets/sectors");
    let archive = dir.join("data.parquet");
    let kept = f.root.join("kept.parquet");
    fs::rename(&archive, &kept).unwrap();
    let allow = json!({"allow_dataset_drift":true});
    let missing = f.post(&replay, None, &allow, StatusCode::CONFLICT).await;
    assert!(missing["error"].as_str().unwrap().contains("sectors"));
    std::os::unix::fs::symlink(&kept, &archive).unwrap();
    let unreadable = f.post(&replay, None, &allow, StatusCode::CONFLICT).await;
    assert!(unreadable["error"].as_str().unwrap().contains("sectors"));
    fs::remove_file(&archive).unwrap();
    let corrupt = b"not a Parquet file";
    fs::write(&archive, corrupt).unwrap();
    let mismatch = f.post(&replay, None, &allow, StatusCode::CONFLICT).await;
    assert!(mismatch["error"].as_str().unwrap().contains("checksum"));
    let metadata = dir.join("dataset.toml");
    let original_meta = fs::read_to_string(&metadata).unwrap();
    fs::write(
        &metadata,
        original_meta.replace(dataset["sha256"].as_str().unwrap(), &sha256_hex(corrupt)),
    )
    .unwrap();
    let corrupt_format = f.post(&replay, None, &allow, StatusCode::CONFLICT).await;
    assert!(
        corrupt_format["error"]
            .as_str()
            .unwrap()
            .contains("could not read dataset 'sectors'")
    );
}

#[tokio::test]
async fn labeled_non_member_does_not_change_group_rank_or_neutralization() {
    let f = Fixture::new();
    f.upload(
        "sectors",
        labels(&[("my_sector", vec!["Tech"; SYMBOLS.len()])]),
        StatusCode::CREATED,
    )
    .await;
    let with_spy = f.panel(&["my_sector"]);
    let without_spy = f.panel_for("pool", &[], &["my_sector"]);
    assert!(!without_spy.symbol_to_idx.contains_key("US:SPY"));
    assert_eq!(with_spy.bars, without_spy.bars);
    let spy = with_spy.symbol_to_idx["US:SPY"];
    let a = with_spy.symbol_to_idx["US:A"];
    let mut spy_as_member = (*with_spy).clone();
    for t in 0..with_spy.n_dates() {
        let cell = with_spy.idx(t, spy);
        assert!(!with_spy.is_member(t, spy));
        assert_eq!(with_spy.categorical["my_sector"].get(cell), Some("Tech"));
        assert!(with_spy.close[cell] > 20.0 * with_spy.close[with_spy.idx(t, a)]);
        spy_as_member.member[cell] = true;
    }
    for (id, expression) in [
        ("grouped", "group_rank(close, my_sector)"),
        ("neutral", "cs_neutralize(close, my_sector)"),
    ] {
        let factor = f.factor(id, expression).await;
        let present = f.cached_factor(&with_spy, &factor);
        let absent = f.cached_factor(&without_spy, &factor);
        let included = qb_factor::compute_factor(&spy_as_member, &factor, &f.root).unwrap();
        assert_ne!(present[a].to_bits(), included[a].to_bits());
        for t in 0..with_spy.n_dates() {
            assert!(present[with_spy.idx(t, spy)].is_nan());
            for (s, symbol) in without_spy.symbols.iter().enumerate() {
                let expected = absent[without_spy.idx(t, s)];
                let actual = present[with_spy.idx(t, with_spy.symbol_to_idx[symbol])];
                assert!(expected.is_finite());
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "{expression} at {t}, {symbol}"
                );
            }
        }
    }
}

#[tokio::test]
async fn rule_group_cap_counts_a_held_position_after_it_leaves_membership() {
    let f = Fixture::new();
    f.upload(
        "sectors",
        labels(&[("my_sector", vec!["Tech"; SYMBOLS.len()])]),
        StatusCode::CREATED,
    )
    .await;
    let mut rules = rank_run();
    rules["universe_id"] = json!("rotating");
    rules["strategy"]["signals"] = json!([]);
    rules["strategy"]["execution_overrides"] = json!({
        "accounting": "shares", "commission_bps": 0.0, "slippage_bps": 0.0, "spread_bps": 0.0
    });
    rules["strategy"]["portfolio"] = json!({
        "select": {"type": "rule", "entry_long": {"when": "1"}},
        "sizing": {"type": "fixed", "weights": {"US:A": 0.4, "US:B": 0.4}}
    });
    let uncapped = f.trades(&rules).await;
    rules["strategy"]["portfolio"]["budget"] = json!({"max_group_weight": {"my_sector": 0.5}});
    let capped = f.trades(&rules).await;
    rules["strategy"]["portfolio"]["budget"] = json!({"max_group_weight": {"my_sector": 0.4}});
    let full = f.trades(&rules).await;
    for trades in [&uncapped, &capped, &full] {
        assert!(
            trades
                .iter()
                .all(|trade| matches!(trade.side, TradeSide::Buy) && trade.reason == "entry_rule")
        );
        let held = trades.iter().find(|trade| trade.symbol == "US:A").unwrap();
        assert_eq!(held.date, "2024-01-03");
        assert!((held.weight_after - 0.4).abs() < 1e-12);
    }
    assert_eq!(uncapped.len(), 2);
    assert_eq!(capped.len(), 2);
    let uncapped_b = uncapped
        .iter()
        .find(|trade| trade.symbol == "US:B")
        .unwrap();
    let capped_b = capped.iter().find(|trade| trade.symbol == "US:B").unwrap();
    assert_eq!(uncapped_b.date, "2024-01-05");
    assert_eq!(capped_b.date, "2024-01-05");
    let requested = uncapped_b.quantity.unwrap();
    let filled = capped_b.quantity.unwrap();
    assert!(requested > 0.0);
    assert!(
        (filled / requested - 0.25).abs() < 1e-12,
        "filled {filled} of {requested} shares with a 0.5 group cap"
    );
    assert!((gross_bought(&capped) - 0.5).abs() < 1e-12);
    assert_eq!(
        full.len(),
        1,
        "the held position already uses the full 0.4 group cap"
    );

    let panel = f.panel_for("rotating", &["US:SPY".into()], &["my_sector"]);
    let held = panel.symbol_to_idx["US:A"];
    let next = panel.symbol_to_idx["US:B"];
    let decision = (0..panel.n_dates())
        .find(|&t| panel.bar_label(t) == "2024-01-04")
        .unwrap();
    assert!(panel.is_member(decision - 1, held));
    assert!(!panel.is_member(decision, held));
    assert!(panel.is_member(decision, next));
    assert_eq!(
        panel.categorical["my_sector"].get(panel.idx(decision, held)),
        Some("Tech")
    );
    assert_eq!(
        panel.categorical["my_sector"].get(panel.idx(decision, next)),
        Some("Tech")
    );
}

#[tokio::test]
async fn registers_and_lists_archived_datasets_and_reports_conflicts() {
    let f = Fixture::new();
    assert_eq!(f.get(DATASETS, StatusCode::OK).await, json!([]));
    f.get(&format!("{DATASETS}/missing"), StatusCode::NOT_FOUND)
        .await;
    f.get(&format!("{DATASETS}/..%2Fescape"), StatusCode::BAD_REQUEST)
        .await;
    let valid = labels(&[("my_sector", vec!["Tech"; SYMBOLS.len()])]);
    let created = f
        .upload("sectors", valid.clone(), StatusCode::CREATED)
        .await;
    let metadata: DatasetInfo = serde_json::from_value(created.clone()).unwrap();
    assert_eq!(metadata.fields, ["my_sector"]);
    assert_eq!(metadata.row_count, 7);
    assert_eq!(metadata.name.as_deref(), Some("Test labels"));
    assert_eq!(metadata.source, "fixture");
    let dir = f.root.join("custom-state/datasets/sectors");
    assert!(dir.join("dataset.toml").is_file());
    assert_eq!(
        metadata.sha256,
        sha256_hex(&fs::read(dir.join("data.parquet")).unwrap())
    );
    assert_eq!(f.get(DATASETS, StatusCode::OK).await, json!([created]));
    assert_eq!(
        f.get(&format!("{DATASETS}/sectors"), StatusCode::OK).await,
        created
    );

    for field in ["native_group", "native_numeric", "my_sector"] {
        let error = f
            .upload(
                "conflict",
                labels(&[(field, vec!["x"; SYMBOLS.len()])]),
                StatusCode::BAD_REQUEST,
            )
            .await;
        assert!(error["error"].as_str().unwrap().contains(field), "{error}");
    }
    f.upload("..%2Fx", valid, StatusCode::BAD_REQUEST).await;
    f.upload("sectors", b"invalid IPC".to_vec(), StatusCode::BAD_REQUEST)
        .await;
    assert_eq!(
        f.get(&format!("{DATASETS}/sectors"), StatusCode::OK).await,
        created
    );
    assert_eq!(
        metadata.sha256,
        sha256_hex(&fs::read(dir.join("data.parquet")).unwrap())
    );
}

#[tokio::test]
async fn panel_and_factor_cache_refresh_with_downstream_categories() {
    let f = Fixture::new();
    let initial = f
        .upload(
            "sectors",
            labels(&[
                (
                    "my_sector",
                    vec![
                        "Tech",
                        "Tech",
                        "Tech",
                        "Finance",
                        "Finance",
                        "Finance",
                        "Benchmark",
                    ],
                ),
                ("regime", vec!["Bull"; SYMBOLS.len()]),
            ]),
            StatusCode::CREATED,
        )
        .await;
    let price = f.factor("price", "close").await;
    let grouped = f.factor("grouped", "group_rank(close, my_sector)").await;
    let neutral = f.factor("neutral", "cs_neutralize(close, my_sector)").await;
    assert!(grouped.requires.contains(&"my_sector".into()));
    assert!(neutral.requires.contains(&"my_sector".into()));
    let plain = f.panel(&[]);
    let old_price = f.cached_factor(&plain, &price);
    let old = f.panel(&["my_sector"]);
    let regime = f.panel(&["regime"]);
    assert!(old.categorical_field("regime").is_none());
    assert!(regime.categorical_field("my_sector").is_none());
    assert_eq!(regime.categorical["regime"].get(0), Some("Bull"));
    let both = f.panel(&["regime", "my_sector"]);
    assert_eq!(both.categorical.len(), 2);
    assert!(std::ptr::eq(
        &*both,
        &*f.panel(&["my_sector", "regime", "my_sector"])
    ));
    assert_eq!(old.categorical["my_sector"].get(0), Some("Tech"));
    let spy = old.symbol_to_idx["US:SPY"];
    assert!(!old.is_member(0, spy));
    assert_eq!(
        old.categorical["my_sector"].get(old.idx(0, spy)),
        Some("Benchmark")
    );
    let old_factor = f.cached_factor(&old, &grouped);
    assert!((old_factor[0] - 1.0 / 6.0).abs() < 1e-12);
    assert!((f.cached_factor(&old, &neutral)[0] + 2.0).abs() < 1e-12);

    let eval_req = json!({"source_id": "test", "forward_days": 1, "quantiles": 2});
    let eval_path = "/api/v1/factors/grouped/evaluate";
    let first_eval = f.post(eval_path, None, &eval_req, StatusCode::OK).await;
    let corr_req = json!({"source_id": "test", "forward_days": 1, "factor_ids": ["price", "neutral", "grouped"]});
    let corr_path = "/api/v1/factors/correlation";
    let first_corr = f.post(corr_path, None, &corr_req, StatusCode::OK).await;
    assert!(first_corr["sample_dates"].as_u64().unwrap() > 0);
    assert!(first_corr["value_corr"][0][1].as_f64().unwrap() < 0.9);
    f.post(
        "/api/v1/factors/neutral/evaluate",
        None,
        &eval_req,
        StatusCode::OK,
    )
    .await;

    let mut filtered = rank_run();
    filtered["strategy"]["portfolio"]["filters"] = json!(["group_rank(close, my_sector) > 0.8"]);
    assert_eq!(
        buy_symbols(&f.first_buys(&filtered).await),
        ["US:C", "US:F"]
    );
    let mut ranked = rank_run();
    ranked["strategy"]["portfolio"]["select"]["group_by"] = json!("my_sector");
    ranked["strategy"]["portfolio"]["select"]["per_group_n"] = json!(1);
    assert_eq!(buy_symbols(&f.first_buys(&ranked).await), ["US:C", "US:F"]);
    let mut budgeted = rank_run();
    budgeted["strategy"]["portfolio"]["budget"] = json!({"max_group_weight": {"my_sector": 0.5}});
    assert!((gross_bought(&f.first_buys(&budgeted).await) - 1.0).abs() < 1e-10);
    let mut rules = rank_run();
    rules["strategy"]["signals"] = json!([]);
    rules["strategy"]["execution_overrides"] = json!({
        "accounting": "shares", "commission_bps": 0.0, "slippage_bps": 0.0, "spread_bps": 0.0
    });
    rules["strategy"]["portfolio"] = json!({
        "select": {"type": "rule", "entry_long": {"when": "group_rank(close, my_sector) > 0"}},
        "sizing": {"type": "fixed", "weights": {"US:A": 0.4, "US:D": 0.4}},
        "budget": {"max_group_weight": {"my_sector": 0.5}}
    });
    let first_rule = f.first_buys(&rules).await;
    assert_eq!(buy_symbols(&first_rule), ["US:A", "US:D"]);
    assert!(first_rule.iter().all(|trade| trade.reason == "entry_rule"));
    assert!(gross_bought(&first_rule) > 0.79);

    let replaced = f
        .upload(
            "sectors",
            labels(&[
                ("my_sector", vec!["Combined"; SYMBOLS.len()]),
                ("regime", vec!["Bull"; SYMBOLS.len()]),
            ]),
            StatusCode::CREATED,
        )
        .await;
    assert_ne!(initial["sha256"], replaced["sha256"]);
    assert_eq!(initial["created_at"], replaced["created_at"]);
    assert_ne!(initial["updated_at"], replaced["updated_at"]);
    let current = f.panel(&["my_sector"]);
    assert_eq!(current.categorical["my_sector"].get(0), Some("Combined"));
    assert_eq!(old.categorical["my_sector"].get(0), Some("Tech"));
    let new_factor = f.cached_factor(&current, &grouped);
    assert!((new_factor[0] - 1.0 / 12.0).abs() < 1e-12);
    assert!(!Arc::ptr_eq(&old_factor, &new_factor));
    assert!((f.cached_factor(&current, &neutral)[0] + 5.0).abs() < 1e-12);
    let still_plain = f.panel(&[]);
    assert!(std::ptr::eq(&*plain, &*still_plain));
    assert!(Arc::ptr_eq(
        &old_price,
        &f.cached_factor(&still_plain, &price)
    ));

    assert_eq!(buy_symbols(&f.first_buys(&filtered).await), ["US:F"]);
    assert_eq!(buy_symbols(&f.first_buys(&ranked).await), ["US:F"]);
    assert!((gross_bought(&f.first_buys(&budgeted).await) - 0.5).abs() < 1e-10);
    let capped_rule = f.first_buys(&rules).await;
    assert_eq!(buy_symbols(&capped_rule), ["US:A", "US:D"]);
    assert!((0.49..0.53).contains(&gross_bought(&capped_rule)));
    let new_eval = f.post(eval_path, None, &eval_req, StatusCode::OK).await;
    assert!(
        new_eval["mean_rank_ic"].as_f64().unwrap()
            > first_eval["mean_rank_ic"].as_f64().unwrap() + 0.1
    );
    let new_corr = f.post(corr_path, None, &corr_req, StatusCode::OK).await;
    for idx in [1, 2] {
        assert!((new_corr["value_corr"][0][idx].as_f64().unwrap() - 1.0).abs() < 1e-12);
    }

    let proposal = f.post("/api/v1/hypotheses", Some("agent"), &json!({
        "title": "Check dataset OOS", "statement": "Dataset categories are available in OOS runs", "family": "dataset"
    }), StatusCode::CREATED).await;
    let hypothesis = proposal["id"].as_str().unwrap();
    let grant = format!("/api/v1/hypotheses/{hypothesis}/oos-grants");
    filtered["hypothesis_id"] = json!(hypothesis);
    filtered["window"] = json!({
        "in_sample": ["2024-01-02", "2024-01-08"], "out_of_sample": ["2024-01-09", "2024-01-22"]
    });
    f.factor("missing_oos_field", "close + unknown_dataset_field")
        .await;
    let mut invalid = filtered.clone();
    invalid["strategy"]["signals"][0]["factor_id"] = json!("missing_oos_field");
    let reads = f.read_count();
    let detail = format!("/api/v1/hypotheses/{hypothesis}");
    let error = f
        .post(RUNS, Some("agent"), &invalid, StatusCode::BAD_REQUEST)
        .await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("unknown_dataset_field")
    );
    assert_eq!(f.read_count(), reads);
    assert_eq!(
        f.get(&detail, StatusCode::OK).await["hypothesis"]["oos_used"],
        0
    );
    let oos = f
        .post(RUNS, Some("agent"), &filtered, StatusCode::CREATED)
        .await;
    assert_eq!(oos["snooping_guard"]["oos_access_count"], 1);
    let replay = format!("{RUNS}/{}/replay", oos["run_id"].as_str().unwrap());
    let reads = f.read_count();
    let allow = json!({"allow_dataset_drift":true});
    f.post(&replay, Some("agent"), &allow, StatusCode::FORBIDDEN)
        .await;
    assert_eq!(f.read_count(), reads);
    f.post(
        &grant,
        None,
        &json!({"delta":1,"reason":"replay"}),
        StatusCode::CREATED,
    )
    .await;
    let dir = f.root.join("custom-state/datasets/sectors");
    let held = f.root.join("held-dataset");
    fs::rename(&dir, &held).unwrap();
    let missing = f
        .post(&replay, Some("agent"), &allow, StatusCode::CONFLICT)
        .await;
    assert!(missing["error"].as_str().unwrap().contains("sectors"));
    assert_eq!(f.read_count(), reads);
    assert_eq!(
        f.get(&detail, StatusCode::OK).await["hypothesis"]["oos_used"],
        1
    );
    fs::rename(held, dir).unwrap();
    f.upload(
        "sectors",
        labels(&[
            ("my_sector", vec!["Together"; SYMBOLS.len()]),
            ("regime", vec!["Bull"; SYMBOLS.len()]),
        ]),
        StatusCode::CREATED,
    )
    .await;
    let opted_in = f
        .post(&replay, Some("agent"), &allow, StatusCode::CREATED)
        .await;
    assert_eq!(opted_in["drifted_datasets"], json!(["sectors"]));
    assert_eq!(opted_in["summary"]["purpose"], "replay");
    assert_eq!(
        f.get(&detail, StatusCode::OK).await["hypothesis"]["oos_used"],
        2
    );
}
