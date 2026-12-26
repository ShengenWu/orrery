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
    fn new() -> Self {Self::with_legacy(false)}
    fn with_legacy(legacy:bool) -> Self {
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
        let mut state = EngineState::load_with_registry(&root, &registry).unwrap();
        if legacy {std::sync::Arc::get_mut(&mut state).unwrap().data.use_legacy_segments();}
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
    let f = Fixture::with_legacy(true);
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
            "权重路径不模拟股数、现金、保证金或保证金强平",
            "标的数据结束后首根 bar 按末次收盘价强平，因缺少行情不受涨跌停、T+1、整手和成交量参与上限约束",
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

// Captured from f2ee27e7. Only the temporary source paths are relocated.
// Rust float literals keep every bit of the original store values.
#[tokio::test]
async fn frozen_pre_boundary_evidence_replays_exactly() {
    let f = Fixture::new();
    let evidence = json!({
        "schema_version": 1,
        "run_id": "run_20261224_074013_76938f",
        "engine_version": "0.1.1",
        "created_at": "2026-12-24T07:40:13.951367+00:00",
        "strategy_sha256": "a7e3262a1d191a22e952fdb02728b18e11d9d82f75ddb518360648f9d2d850ec",
        "params_sha256": "a0b481919bd724859356e0f351dffd21c23ed47cf846fe1ee8eaeec4cbff4806",
        "source_id": "bars",
        "source_snapshot": {"adapter":f.root.join("adapter"),"adjustment":"raw","currency":"USD","frequency":"1d","market":"US","name":"Bars","path":f.root,"timezone":"America/New_York"},
        "redacted_keys": [],
        "universe_snapshot": {"id":"pool","kind":"static","market":"US","name":null,"symbols":["US:A","US:B"],"membership_sha256":"8d38b4e0e35b7e9c8b6b218c54e135659e3c66d86270623699596e8239173c98"},
        "data_hash": {"total_sha256":"f8bb7fb780db0acadf0d646fd94a9c97197f1ef1cb2406b57b3d233b40912d22","symbol_sha256":{"US:A":"0f82f38b1d1cea349c56731d7d12c86e16c835c33f101f975c5dd9029063b033","US:B":"36680cc6506e62dc448268f501c047789fd0e8517a3753f85e79089f02ae2d18","US:SPY":"07a82587b92bb0b68b6b2b85b0e5a2254892cebe27c218198ffc9b367ece863f"}},
        "artifacts": [],
        "execution_assumptions": {"timeframe":"1d","accounting":"weights","execution":{"signal_lag_bars":1,"fill_price":"vwap_next","commission_bps":0.0,"slippage_bps":0.125,"spread_bps":2.0,"cash_rate_annual":0.0},"known_limitations":["市价单与条件单价格不按 tick_size 取整","v1 不支持期货换月","权重路径不模拟股数、现金、保证金或强平"]}
    });
    let inputs = json!({
        "auxiliary_symbols": {},
        "cost_sensitivity_bps": [0.125],
        "signal_factors": [{"category":"custom","coverage":null,"created_by":"user","description":"","id":"score","name":"score","requires":["close"],"scope":"time_series","source":{"expression":"close","type":"dsl"},"tags":[],"version":"1.0.0"}],
        "universe": {"market":"US","symbols":["US:B","US:A"],"type":"static"}
    });
    let strategy = json!({"total_return":1.128392537202381,"cagr":21559039874.860184,"annual_vol":1.4005809051981535,"sharpe":18.337541230808228,"sortino":0.0,"max_dd":0.0,"calmar":0.0,"turnover_annual":31.5,"win_rate":0.0,"trade_count":1});
    let benchmark = json!({"total_return":1.4210526315789473,"cagr":1247766346089.6028,"annual_vol":1.7051728640865824,"sharpe":17.888379316712275,"sortino":0.0,"max_dd":0.0,"calmar":0.0,"turnover_annual":-0.0,"win_rate":0.0,"trade_count":0});
    let mut original: BacktestRunSummary = serde_json::from_value(json!({
        "metrics": {"full":strategy, "in_sample":strategy, "out_of_sample":strategy,
            "benchmark_full":benchmark, "benchmark_oos":benchmark},
        "run_id": "run_20261224_074013_76938f",
        "strategy_id": "toy",
        "strategy_name": "Toy",
        "universe_id": "pool",
        "source_id": "bars",
        "timeframe": "1d",
        "window": {"in_sample":["2024-01-02","2024-01-12"],"out_of_sample":["",""]},
        "benchmark": "US:SPY",
        "execution": {"signal_lag_bars":1,"fill_price":"vwap_next","commission_bps":0.0,"slippage_bps":0.125,"spread_bps":2.0,"cash_rate_annual":0.0},
        "parent_run_id": null,
        "change_note": "",
        "created_at": "2026-12-24T07:40:13.951367+00:00",
        "created_by": "user",
        "verdict": "unreviewed",
        "verdict_reason": "",
        "snooping_guard": {"oos_window":["2024-01-02","2024-01-12"],"oos_access_count":0,"is_truly_unseen":false,"compliance_warnings":[]},
        "cost_sensitivity": [{"total_bps":0.125,"full_cagr":21680121318.211952,"full_sharpe":18.340493991058974,"oos_cagr":21680121318.211952,"oos_sharpe":18.340493991058974}],
        "yearly_returns": [{"year":2024,"strategy_return":1.128392537202381,"benchmark_return":1.4210526315789473,"excess_return":-0.29266009437656626,"max_dd":0.0}],
        "spec": {"id":"toy","name":"Toy","parent_run_id":null,"change_note":"","signals":[{"factor_id":"score","weight":1.0}],"portfolio":{"direction":"long_only","selection":{"type":"top_n","n":1},"weighting":"equal","rebalance":"daily","max_position_weight":1.0},"execution_overrides":{"fill_price":"vwap_next","slippage_bps":0.125},"created_by":"user"},
        "execution_assumptions": {"timeframe":"1d","accounting":"weights","fill_price":"vwap_next","signal_lag_bars":1,"commission_bps":0.0,"slippage_bps":0.125,"spread_bps":2.0,"has_min_commission":false,"has_impact":false,"has_max_participation":false,"has_constraints":false,"has_financing":false,"known_limitations":["市价单与条件单价格不按 tick_size 取整","v1 不支持期货换月","权重路径不模拟股数、现金、保证金或强平"]},
        "evidence_sha256": "779ac995e338f8b235a9b160ad29762aafe3dab90b62d5ae1a38543b02779bfa"
    })).unwrap();
    let curve: Vec<qb_schema::EquityPoint> = serde_json::from_value(json!([
        {"date":"2024-01-02","equity":1.0,"drawdown":0.0,"benchmark_equity":1.1875,"benchmark_drawdown":0.0,"daily_return":0.0,"gross_exposure":0.0},
        {"date":"2024-01-03","equity":1.1247875,"drawdown":0.0,"benchmark_equity":1.375,"benchmark_drawdown":0.0,"daily_return":0.1247875,"gross_exposure":1.0},
        {"date":"2024-01-04","equity":1.249763888888889,"drawdown":0.0,"benchmark_equity":1.5625000000000002,"benchmark_drawdown":0.0,"daily_return":0.11111111111111116,"gross_exposure":1.0},
        {"date":"2024-01-05","equity":1.6246930555555557,"drawdown":0.0,"benchmark_equity":2.1250000000000004,"benchmark_drawdown":0.0,"daily_return":0.30000000000000004,"gross_exposure":1.0},
        {"date":"2024-01-08","equity":1.7527938541666668,"drawdown":0.0,"benchmark_equity":2.3125000000000004,"benchmark_drawdown":0.0,"daily_return":0.07884615384615379,"gross_exposure":1.0},
        {"date":"2024-01-09","equity":1.8779934151785715,"drawdown":0.0,"benchmark_equity":2.5000000000000004,"benchmark_drawdown":0.0,"daily_return":0.0714285714285714,"gross_exposure":1.0},
        {"date":"2024-01-10","equity":2.0031929761904763,"drawdown":0.0,"benchmark_equity":2.6875000000000004,"benchmark_drawdown":0.0,"daily_return":0.06666666666666665,"gross_exposure":1.0},
        {"date":"2024-01-11","equity":2.128392537202381,"drawdown":0.0,"benchmark_equity":2.875,"benchmark_drawdown":0.0,"daily_return":0.0625,"gross_exposure":1.0},
        {"date":"2024-01-12","equity":2.128392537202381,"drawdown":0.0,"benchmark_equity":2.875,"benchmark_drawdown":0.0,"daily_return":0.0,"gross_exposure":1.0}
    ])).unwrap();
    let trades: Vec<qb_schema::TradeRecord> = serde_json::from_value(json!([{"id":"tr_00001","run_id":"run_20261224_074013_76938f","date":"2024-01-03","symbol":"US:B","side":"buy","price":16.0,"weight_before":0.0,"weight_after":1.0,"weight_delta":1.0,"realized_pnl_pct":null,"holding_days":null,"reason":"rank=1/2, score=14.000, score=14.00"}])).unwrap();
    assert_eq!(original.execution.boundary_rules, None);
    assert_eq!(sha256_hex(&serde_json::to_vec(&curve).unwrap()),
        "2cbc3b3d602244b1e53936c7f00b31cfccb0b55a16f5ca845b536083dfea5f0f");
    let store = &f.state.store;
    store.save_run_with_evidence(&mut original, &curve, &trades, None,
        &serde_json::to_vec(&evidence).unwrap(), &inputs).unwrap();
    let replay = f.post(&format!("/api/v1/runs/{}/replay", original.run_id),
        json!({}), StatusCode::CREATED).await;
    assert_eq!(replay["reproduced"], true);
    assert_eq!(replay["evidence_verified"], true);
    assert_eq!(replay["summary"]["execution"], evidence["execution_assumptions"]["execution"]);
    assert_eq!(replay["summary"]["execution_assumptions"]["known_limitations"],
        evidence["execution_assumptions"]["known_limitations"]);
    let id = replay["replay_run_id"].as_str().unwrap();
    assert_eq!(serde_json::to_vec(&store.get_equity_curve(id).unwrap()).unwrap(),
        serde_json::to_vec(&curve).unwrap(), "frozen equity bytes");
    let mut replayed = store.query_trades(id, None, None, None, 100).unwrap();
    for trade in &mut replayed {
        assert_eq!(trade.run_id, id);
        trade.run_id.clone_from(&original.run_id);
    }
    assert_eq!(serde_json::to_vec(&replayed).unwrap(), serde_json::to_vec(&trades).unwrap());
    let metric_bytes = |id: &str| {
        let raw = store.get_run_replay_json(id).unwrap().unwrap();
        let fields: std::collections::HashMap<String, Box<serde_json::value::RawValue>> =
            serde_json::from_str(&raw).unwrap();
        fields["metrics"].get().to_owned()
    };
    assert_eq!(metric_bytes(id), metric_bytes(&original.run_id));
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
