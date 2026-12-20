#![cfg(unix)]

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use qb_schema::{BacktestRequest, BacktestRunSummary, sha256_hex};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf,
    sync::Arc,
};

const SYMBOLS: [&str; 3] = ["US:A", "US:B", "US:SPY"];
const DAYS: [i32; 9] = [2, 3, 4, 5, 8, 9, 10, 11, 12];

struct Fixture {
    root: PathBuf,
    state: Arc<EngineState>,
    app: Router,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-evidence-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("members")).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Evidence'\ndefault_universe = 'pool'\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
root=$3
while IFS= read -r request; do
    case "$request" in
        *'"op":"init"'*)
            key=${request#*'"api_key":"'}
            key=${key%%'"'*}
            printf '%s\n' '{"ok":true,"result":{"init":true}}'
            continue ;;
    esac
    if [ -f "$root/required-key" ] && [ "$key" != "$(cat "$root/required-key")" ]; then
        printf '%s\n' '{"ok":false,"error":"invalid test credential"}'
        continue
    fi
    case "$request" in
        *'"op":"describe"'*) cat "$root/description.json" ;;
        *'"op":"instruments"'*) cat "$root/instruments.json" ;;
        *'"op":"membership"'*'"name":"custom-pit"'*)
            printf '%s\n' membership >> "$root/reads"
            cat "$root/membership.json" ;;
        *'"op":"read"'*)
            printf '%s\n' bars >> "$root/reads"
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$root/bars.arrow" ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let config = format!(
            r#"
[sources.bars]
name = "Bars"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = "{root}"
adapter = "{adapter}"

[sources.membership]
name = "Separate membership table"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = "{root}/members"
adapter = "{adapter}"

[universes.pool]
type = "static"
market = "US"
symbols = ["US:B", "US:A"]

[universes.pit]
type = "membership"
market = "US"
source = "membership"
membership = "custom-pit"
"#,
            root = root.display(),
            adapter = adapter.display()
        );
        let registry = root.join("registry.toml");
        fs::write(&registry, config).unwrap();

        let desc = json!({
            "market":"US","frequency":"1d","timezone":"America/New_York","currency":"USD",
            "adjustment":"raw","natural_order":"by_time",
            "fields":["open","high","low","close","volume","vwap","dividend"],
        });
        let instruments =
            SYMBOLS.map(|symbol| json!({"symbol":symbol,"start":"2024-01-02","end":"2024-01-12"}));
        for (name, value) in [
            ("description.json", desc),
            ("instruments.json", json!(instruments)),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok":true,"result":value})),
            )
            .unwrap();
        }
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        let app = build_router(state.clone());
        let fixture = Self { root, state, app };
        fixture.write_bars(0.0);
        fixture
    }

    fn write_bars(&self, b_drift: f64) {
        let rows: Vec<_> = DAYS
            .into_iter()
            .flat_map(|day| {
                SYMBOLS
                    .into_iter()
                    .enumerate()
                    .map(move |(index, symbol)| (day, index, symbol))
            })
            .collect();
        let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let cols: Vec<(&str, ArrayRef)> = vec![
            (
                "symbol",
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
            ),
            (
                "ts",
                Arc::new(Date32Array::from_iter_values(
                    rows.iter()
                        .map(|row| (date - epoch).num_days() as i32 + row.0 - 1),
                )),
            ),
        ];
        let mut cols = cols;
        for name in ["open", "high", "low", "close", "volume", "vwap", "dividend"] {
            let values = rows.iter().map(|&(day, index, _)| {
                let price = 10.0
                    + f64::from(day) * (index as f64 + 1.0)
                    + if day == 9 && index == 1 { b_drift } else { 0.0 };
                match name {
                    "high" => Some(price + 1.0),
                    "low" => Some(price - 1.0),
                    "volume" => Some(1_000_000.0),
                    "vwap" if day == 3 => None,
                    "dividend" if day == 9 && index == 1 => Some(0.05),
                    "dividend" => Some(0.0),
                    _ => Some(price),
                }
            });
            cols.push((name, Arc::new(Float64Array::from_iter(values))));
        }
        let batch = RecordBatch::try_from_iter(cols).unwrap();
        let file = fs::File::create(self.root.join("bars.arrow")).unwrap();
        let mut stream = StreamWriter::try_new(file, &batch.schema()).unwrap();
        stream.write(&batch).unwrap();
        stream.finish().unwrap();
    }

    fn write_members(&self, rows: Value) {
        fs::write(
            self.root.join("members/membership.json"),
            format!("{}\n", json!({"ok":true,"result":rows})),
        )
        .unwrap();
    }

    fn write_artifact(&self, changed: bool) {
        let mut csv = String::from("date,symbol,value\n");
        for day in DAYS {
            for (index, symbol) in SYMBOLS.into_iter().enumerate() {
                let score = if changed { 2 - index } else { index };
                csv.push_str(&format!("2024-01-{day:02},{symbol},{score}\n"));
            }
        }
        fs::write(self.root.join("factor.csv"), csv).unwrap();
    }

    fn evidence_path(&self, id: &str) -> PathBuf {
        self.root
            .join(".quant-bench")
            .join("runs")
            .join(id)
            .join("evidence.json")
    }

    fn read_count(&self, relative: &str) -> usize {
        fs::read_to_string(self.root.join(relative))
            .unwrap_or_default()
            .lines()
            .count()
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        actor: Option<&str>,
        body: Value,
        expected: StatusCode,
    ) -> Value {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(actor) = actor {
            request = request.header("x-qb-actor", actor);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = send(self.app.clone().into_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            status,
            expected,
            "{path}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn post(&self, path: &str, body: Value, expected: StatusCode) -> Value {
        self.request(Method::POST, path, None, body, expected).await
    }

    async fn get(&self, path: &str, expected: StatusCode) -> Value {
        self.request(Method::GET, path, None, Value::Null, expected)
            .await
    }

    async fn factor(&self, name: &str, source: Value) {
        self.post(
            "/api/v1/factors",
            json!({"id":name,"name":name,"source":source}),
            StatusCode::CREATED,
        )
        .await;
    }

    async fn hypothesis(&self) {
        self.post(
            "/api/v1/hypotheses",
            json!({"id":"study","title":"Study","statement":"A testable claim","family":"replay"}),
            StatusCode::CREATED,
        )
        .await;
    }
}

fn request(factor: &str, universe: &str, oos: bool) -> Value {
    let window = if oos {
        json!({"in_sample":["2024-01-02","2024-01-05"],"out_of_sample":["2024-01-08","2024-01-12"]})
    } else {
        json!({"in_sample":["2024-01-02","2024-01-12"]})
    };
    json!({
        "strategy":{
            "id":"toy","name":"Toy","signals":[{"factor_id":factor,"weight":1.0}],
            "portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},"weighting":"equal","rebalance":"daily"},
            "execution_overrides":{"fill_price":"vwap_next"}
        },
        "universe_id":universe, "source_id":"bars", "window":window, "cost_sensitivity_bps":[1.5, 8.0],
    })
}

#[tokio::test]
async fn frozen_registry_execution_and_factor_definition_replay_and_symbol_drift() {
    const CHILD: &str = "QB_FROZEN_REGISTRY_REPLAY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = std::env::temp_dir().join(format!("qb-replay-trust-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "frozen_registry_execution_and_factor_definition_replay_and_symbol_drift", "--nocapture"])
            .env(CHILD, "1")
            .env("QB_TRUSTED_WORKSPACES", root.join("trust.json"))
            .status().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success(), "{status}");
        return;
    }
    let f = Fixture::new();
    let old_key = uuid::Uuid::new_v4().to_string();
    let new_key = uuid::Uuid::new_v4().to_string();
    let registry = f.root.join("registry.toml");
    let raw = fs::read_to_string(&registry).unwrap();
    let config = raw.replacen(
        "[sources.bars]",
        &format!("[sources.bars]\napi_key = '{old_key}'\nlayout = 'original'\nprimary_key = 'security_id'"),
        1,
    );
    fs::write(&registry, &config).unwrap();
    fs::write(f.root.join("required-key"), &old_key).unwrap();
    f.post("/api/v1/registry/reload", Value::Null, StatusCode::OK)
        .await;
    f.factor("score", json!({"type":"dsl","expression":"close"}))
        .await;
    f.hypothesis().await;
    let mut req = request("score", "pool", false);
    req["hypothesis_id"] = json!("study");
    let preview = f
        .post("/api/v1/runs/preview", req.clone(), StatusCode::OK)
        .await;
    assert!(preview["summary"].get("evidence_sha256").is_none());
    assert!(!f.evidence_path("preview").exists());

    let run = f.post("/api/v1/runs", req, StatusCode::CREATED).await;
    let id = run["run_id"].as_str().unwrap();
    let root = format!("/api/v1/runs/{id}");
    let evidence_url = format!("{root}/evidence");
    let replay_url = format!("{root}/replay");
    let original_equity = f.get(&format!("{root}/equity"), StatusCode::OK).await;
    let dsr_url = format!("{root}/dsr");
    let original_param_count = f.get(&dsr_url, StatusCode::OK).await["param_count"].clone();
    assert!(original_param_count.is_u64());
    let original_trials = f.get("/api/v1/trials", StatusCode::OK).await;
    let evidence = f.get(&evidence_url, StatusCode::OK).await;
    assert_eq!(evidence["source_id"], run["source_id"]);
    assert_eq!(evidence["source_id"], "bars");
    assert_eq!(
        evidence["source_snapshot"]["path"],
        f.root.to_str().unwrap()
    );
    let bytes = fs::read(f.evidence_path(id)).unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains(&old_key));
    assert_eq!(run["evidence_sha256"], sha256_hex(&bytes));
    assert_eq!(
        f.state
            .store
            .load_run_evidence(id)
            .unwrap()
            .unwrap()
            .1
            .unwrap(),
        sha256_hex(&bytes)
    );
    assert_eq!(evidence["source_snapshot"]["api_key"], "<redacted>");
    assert_eq!(evidence["source_snapshot"]["layout"], "original");
    assert_eq!(evidence["source_snapshot"]["primary_key"], "security_id");
    assert_eq!(evidence["redacted_keys"], json!(["api_key"]));
    assert_eq!(
        evidence["universe_snapshot"]["symbols"],
        json!(["US:A", "US:B"])
    );
    assert_eq!(run["execution_assumptions"]["accounting"], "weights");
    assert_eq!(
        run["execution_assumptions"]["known_limitations"],
        json!([
            "市价单与条件单价格不按 tick_size 取整",
            "v1 不支持期货换月",
            "权重路径不模拟股数、现金、保证金或强平",
        ])
    );
    assert_eq!(
        evidence["execution_assumptions"]["known_limitations"],
        run["execution_assumptions"]["known_limitations"]
    );

    let changed = config
        .replace(&old_key, &new_key)
        .replace("'original'", "'changed'")
        .replacen(
            &format!("path = \"{}\"", f.root.display()),
            "path = \"/no-longer-the-run-path\"",
            1,
        )
        .replace("[universes.pool]", "[universes.renamed]");
    // The frozen source no longer matches the global entry field for field. An untrusted workspace would reject replay.
    qb_data::trust::trust_workspace(&f.root, &registry, None).unwrap();
    fs::write(&registry, changed).unwrap();
    fs::write(f.root.join("required-key"), &new_key).unwrap();
    f.post("/api/v1/registry/reload", Value::Null, StatusCode::OK)
        .await;
    f.factor("score", json!({"type":"dsl","expression":"close * -2"}))
        .await;
    assert_eq!(
        f.get(&dsr_url, StatusCode::OK).await["param_count"],
        original_param_count
    );
    let replay = f.post(&replay_url, json!({}), StatusCode::CREATED).await;
    let replay_id = replay["replay_run_id"].as_str().unwrap();
    assert_eq!(replay["reproduced"], true, "{replay}");
    assert_eq!(replay["evidence_verified"], true);
    assert_eq!(replay["restored_redacted_keys"], json!(["api_key"]));
    assert_eq!(replay["mismatched_symbols"], json!([]));
    assert_eq!(replay["summary"]["purpose"], "replay");
    assert_eq!(replay["summary"]["hypothesis_id"], "study");
    assert_eq!(replay["summary"]["parent_run_id"], id);
    assert_eq!(replay["summary"]["execution"], run["execution"]);
    assert_eq!(
        replay["summary"]["cost_sensitivity"],
        run["cost_sensitivity"]
    );
    assert_eq!(
        f.get(&format!("/api/v1/runs/{replay_id}/equity"), StatusCode::OK)
            .await,
        original_equity
    );
    assert_eq!(
        f.get("/api/v1/trials", StatusCode::OK).await,
        original_trials
    );
    assert_eq!(
        f.get("/api/v1/hypotheses/study", StatusCode::OK).await["family_trials"],
        1
    );
    assert!(
        !fs::read_to_string(f.evidence_path(replay_id))
            .unwrap()
            .contains(&new_key)
    );

    let mut legacy_evidence = evidence.clone();
    let mut legacy_run: BacktestRunSummary = serde_json::from_value(run.clone()).unwrap();
    legacy_run.run_id = "legacy-primary-key".into();
    legacy_evidence["run_id"] = json!(legacy_run.run_id);
    legacy_evidence["source_snapshot"]["primary_key"] = json!("<redacted>");
    legacy_evidence["redacted_keys"] = json!(["api_key", "primary_key"]);
    let stored: Value =
        serde_json::from_str(&f.state.store.get_run_replay_json(id).unwrap().unwrap()).unwrap();
    f.state.store.save_run_with_evidence(
        &mut legacy_run,
        &f.state.store.get_equity_curve(id).unwrap(),
        &[],
        None,
        &serde_json::to_vec(&legacy_evidence).unwrap(),
        &stored["replay_inputs"],
    ).unwrap();
    let legacy_replay = f.post(
        "/api/v1/runs/legacy-primary-key/replay", json!({}), StatusCode::CREATED,
    ).await;
    assert_eq!(legacy_replay["reproduced"], true);
    assert_eq!(legacy_replay["restored_redacted_keys"], json!(["api_key", "primary_key"]));

    f.write_bars(0.3);
    let drift = f.post(&replay_url, json!({}), StatusCode::CREATED).await;
    assert_eq!(drift["reproduced"], false);
    assert_eq!(drift["mismatched_symbols"], json!(["US:B"]));

    fs::write(f.evidence_path(id), b"tampered").unwrap();
    assert_eq!(
        f.get(&evidence_url, StatusCode::CONFLICT).await["error"],
        "证据文件校验失败"
    );
    f.post(&replay_url, json!({}), StatusCode::CONFLICT).await;
    fs::remove_file(f.evidence_path(id)).unwrap();
    f.get(&evidence_url, StatusCode::CONFLICT).await;

    let mut legacy: BacktestRunSummary = serde_json::from_value(run.clone()).unwrap();
    legacy.run_id = "legacy-without-evidence".into();
    legacy.evidence_sha256 = None;
    legacy.execution_assumptions = None;
    f.state
        .store
        .save_run(&legacy, &f.state.store.get_equity_curve(id).unwrap(), &[])
        .unwrap();
    f.get("/api/v1/runs/legacy-without-evidence", StatusCode::OK)
        .await;
    f.get(
        "/api/v1/runs/legacy-without-evidence/evidence",
        StatusCode::NOT_FOUND,
    )
    .await;
    f.post(
        "/api/v1/runs/legacy-without-evidence/replay",
        json!({}),
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn conditional_rule_backtest_replays_frozen_trigger_and_price_expressions() {
    let f = Fixture::new();
    let req = json!({
        "universe_id":"pool","source_id":"bars","cost_sensitivity_bps":[],
        "window":{"in_sample":["2024-01-02","2024-01-12"]},
        "strategy":{
            "spec_version":2,"id":"rule","name":"Conditional rule",
            "portfolio":{
                "select":{"type":"rule",
                    "entry_long":{"when":"close > 0","order":{"type":"limit","price":"close * 2 + 0 * ref('US:SPY', close)"}},
                    "exit_long":{"when":"close > 22"}
                },
                "sizing":{"type":"fixed","weights":{"US:A":0.3,"US:B":0.3}}
            },
            "execution_overrides":{"accounting":"shares","slippage_bps":0.0,"spread_bps":0.0}
        }
    });
    let run = f.post("/api/v1/runs", req, StatusCode::CREATED).await;
    let id = run["run_id"].as_str().unwrap();
    let base = format!("/api/v1/runs/{id}");
    let trades = f.get(&format!("{base}/trades"), StatusCode::OK).await;
    assert!(!trades.as_array().unwrap().is_empty());
    let dsr = f.get(&format!("{base}/dsr"), StatusCode::OK).await;
    assert!(dsr["param_count"].as_u64().unwrap() > 0);
    let replay = f
        .post(&format!("{base}/replay"), json!({}), StatusCode::CREATED)
        .await;
    assert_eq!(replay["reproduced"], true);
    assert_eq!(
        replay["summary"]["spec"]["portfolio"]["select"],
        run["spec"]["portfolio"]["select"]
    );
    let new_id = replay["replay_run_id"].as_str().unwrap();
    let replay_dsr = f
        .get(&format!("/api/v1/runs/{new_id}/dsr"), StatusCode::OK)
        .await;
    assert_eq!(replay_dsr["param_count"], dsr["param_count"]);
}

#[tokio::test]
async fn replay_preserves_exact_execution_numbers_after_a_verdict_update() {
    let f = Fixture::new();
    f.factor("score", json!({"type":"dsl","expression":"close"}))
        .await;
    let mut req: BacktestRequest = serde_json::from_value(request("score", "pool", false)).unwrap();
    let precise = f64::from_bits(0x3fbf9add3746f65a);
    req.strategy.execution_overrides.slippage_bps = Some(precise);
    req.cost_sensitivity_bps = vec![precise];
    let run = f.state.execute_backtest(req).unwrap();
    let base = format!("/api/v1/runs/{}", run.run_id);
    f.request(
        Method::PATCH,
        &format!("{base}/verdict"),
        None,
        json!({"verdict":"supported","reason":"verified"}),
        StatusCode::OK,
    )
    .await;
    let result = f
        .post(&format!("{base}/replay"), json!({}), StatusCode::CREATED)
        .await;
    assert_eq!(result["reproduced"], true);
    let replay_id = result["replay_run_id"].as_str().unwrap();
    let content = fs::read_to_string(f.evidence_path(replay_id)).unwrap();
    assert!(content.contains(&format!(r#""slippage_bps": {precise}"#)));
}

#[tokio::test]
async fn pit_replay_uses_external_membership_intervals_including_warmup() {
    let f = Fixture::new();
    f.write_members(json!([
        {"symbol":"US:B","start":"2024-01-08"},
        {"symbol":"US:A","start":"2023-03-01","end":"2024-01-05"},
        {"symbol":"US:A","start":"2023-03-01","end":"2024-01-05"},
        {"symbol":"US:A","start":"2020-01-01","end":"2020-02-01"},
        {"symbol":"US:EMPTY","start":"2000-01-01","end":"2001-01-01"},
    ]));
    f.factor(
        "score",
        json!({"type":"dsl","expression":"close + tf('1w', close / ref('US:SPY', close))"}),
    )
    .await;
    let run = f
        .post(
            "/api/v1/runs",
            request("score", "pit", false),
            StatusCode::CREATED,
        )
        .await;
    let id = run["run_id"].as_str().unwrap();
    let path = format!("/api/v1/runs/{id}");
    let evidence = f.get(&format!("{path}/evidence"), StatusCode::OK).await;
    let snapshot = &evidence["universe_snapshot"];
    assert_eq!(
        snapshot["membership_source"],
        json!({"source_id":"membership","name":"custom-pit"})
    );
    assert_eq!(
        snapshot["membership_ranges"],
        json!([
            {"symbol":"US:A","start":"2020-01-01","end":"2020-02-01"},
            {"symbol":"US:A","start":"2023-03-01","end":"2024-01-05"},
            {"symbol":"US:B","start":"2024-01-08","end":null},
        ])
    );
    let mut canonical = snapshot["membership_ranges"].clone();
    canonical.sort_all_objects();
    assert_eq!(
        snapshot["membership_sha256"],
        sha256_hex(&serde_json::to_vec(&canonical).unwrap())
    );
    assert_eq!(f.read_count("members/reads"), 1);

    f.write_members(
        json!([{"symbol":"US:A","start":"2024-01-02"},{"symbol":"US:B","start":"2024-01-02"}]),
    );
    let replay = f
        .post(&format!("{path}/replay"), json!({}), StatusCode::CREATED)
        .await;
    let new_id = replay["replay_run_id"].as_str().unwrap();
    assert_eq!(replay["reproduced"], true);
    assert_eq!(f.read_count("members/reads"), 1);
    let original = f.state.store.get_equity_curve(id).unwrap();
    let replayed = f.state.store.get_equity_curve(new_id).unwrap();
    assert_eq!(
        serde_json::to_vec(&original).unwrap(),
        serde_json::to_vec(&replayed).unwrap()
    );
    let replay_evidence = f
        .get(&format!("/api/v1/runs/{new_id}/evidence"), StatusCode::OK)
        .await;
    assert_eq!(replay_evidence["universe_snapshot"], *snapshot);
    assert_eq!(replay_evidence["data_hash"], evidence["data_hash"]);
}

#[tokio::test]
async fn artifact_drift_and_agent_budget_precede_panel_and_artifact_reads() {
    let f = Fixture::new();
    f.write_artifact(false);
    f.factor("score", json!({"type":"artifact","path":"factor.csv","date_col":"date","symbol_col":"symbol","value_col":"value"})).await;
    f.hypothesis().await;
    let mut req = request("score", "pool", true);
    req["hypothesis_id"] = json!("study");
    let run = f.post("/api/v1/runs", req, StatusCode::CREATED).await;
    let id = run["run_id"].as_str().unwrap();
    let path = format!("/api/v1/runs/{id}/replay");
    let reads = f.read_count("reads");
    let evidence = f
        .get(&format!("/api/v1/runs/{id}/evidence"), StatusCode::OK)
        .await;
    assert_eq!(
        evidence["artifacts"][0]["sha256"],
        sha256_hex(&fs::read(f.root.join("factor.csv")).unwrap())
    );
    f.write_artifact(true);
    // Even a replay blocked by drift spends the default access.
    f.request(
        Method::POST,
        &path,
        Some("agent"),
        json!({}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(f.read_count("reads"), reads);
    // A drift response would reveal an Artifact read, so denial must win.
    f.request(
        Method::POST,
        &path,
        Some("agent"),
        json!({}),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(f.read_count("reads"), reads);
    f.post(
        "/api/v1/hypotheses/study/oos-grants",
        json!({"delta":1,"reason":"verify replay"}),
        StatusCode::CREATED,
    )
    .await;

    let allowed = f
        .request(
            Method::POST,
            &path,
            Some("agent"),
            json!({"allow_artifact_drift":true}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(allowed["artifact_drifts"], json!(["score"]));
    assert_eq!(allowed["warnings"].as_array().unwrap().len(), 1);
    assert_eq!(allowed["summary"]["actor"], "agent");
    assert_eq!(allowed["summary"]["hypothesis_id"], "study");
    assert_eq!(allowed["reproduced"], false);
    assert_eq!(f.read_count("reads"), reads + 1);
    let detail = f.get("/api/v1/hypotheses/study", StatusCode::OK).await;
    assert_eq!(detail["hypothesis"]["oos_used"], 2);
    assert_eq!(detail["family_trials"], 1);
    assert_eq!(
        f.get("/api/v1/trials", StatusCode::OK).await["total_trials"],
        1
    );
    f.request(
        Method::POST,
        &path,
        Some("agent"),
        json!({"allow_artifact_drift": true}),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(f.read_count("reads"), reads + 1);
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
