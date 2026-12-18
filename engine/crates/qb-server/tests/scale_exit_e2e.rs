#![cfg(unix)]

use std::{fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::{Days, NaiveDate};
use qb_data::SourceEntry;
use qb_schema::{
    BacktestPreview, BacktestRunSummary, DatasetInfo, FactorSpec, ReplayResult, RunEvidence,
    TradeRecord,
};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";
const STUDY: &str = "lifecycle-study";
const SYMBOLS: [&str; 3] = ["US:A", "US:B", "US:REF"];
const DAYS: usize = 31;

fn first_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(2024, 1, 1).unwrap()
}

fn date(t: usize) -> String {
    (first_date() + Days::new(t as u64)).to_string()
}

fn timestamps() -> Date32Array {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    let start = (first_date() - epoch).num_days() as i32;
    Date32Array::from_iter_values((start..start + DAYS as i32).flat_map(|day| [day; SYMBOLS.len()]))
}

struct Fixture {
    root: PathBuf,
    router: Router,
    state: Arc<EngineState>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-scale-exit-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Lifecycle tests'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            "[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B']\n",
        )
        .unwrap();
        let adapter = root.join("adapter");
        fs::write(
            &adapter,
            r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            printf '%s\n' '{"ok":true,"stream":true}'
            case "$request" in
                *'"US:REF"'*) cat "$3/all.arrow" ;;
                *) cat "$3/members.arrow" ;;
            esac ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let fields = ["open", "high", "low", "close", "volume", "tag"];
        for (name, result) in [
            (
                "description.json",
                json!({
                    "market":"US","frequency":"1d","timezone":"America/New_York","currency":"USD",
                    "adjustment":"raw","fields":fields,"natural_order":"by_time","memberships":[]
                }),
            ),
            (
                "instruments.json",
                json!(SYMBOLS.map(|symbol| {
                    json!({"symbol":symbol,"start":date(0),"end":date(DAYS - 1)})
                })),
            ),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok":true,"result":result})),
            )
            .unwrap();
        }
        let rows: Vec<_> = (0..DAYS)
            .flat_map(|t| {
                let a = match t {
                    21 => [100., 150., 50., 100.],
                    22 => [100., 120., 95., 116.],
                    23 => [116., 127., 102., 112.],
                    _ => [100., 101., 99., 100.],
                };
                [a, [80., 81., 79., 80.], [200., 201., 199., 200.]]
                    .into_iter()
                    .enumerate()
                    .map(move |(s, [o, h, l, c])| {
                        [o, h, l, c, 100_000., if s == 0 { t as f64 } else { -1. }]
                    })
            })
            .collect();
        for (file, count) in [("all.arrow", SYMBOLS.len()), ("members.arrow", 2)] {
            let ts: Vec<_> = timestamps()
                .values()
                .iter()
                .step_by(SYMBOLS.len())
                .copied()
                .flat_map(|t| std::iter::repeat_n(t, count))
                .collect();
            let mut columns: Vec<(&str, ArrayRef)> = vec![
                (
                    "symbol",
                    Arc::new(StringArray::from(SYMBOLS[..count].repeat(DAYS))),
                ),
                ("ts", Arc::new(Date32Array::from(ts))),
            ];
            columns.extend(fields.into_iter().enumerate().map(|(i, name)| {
                (
                    name,
                    Arc::new(Float64Array::from_iter_values(
                        rows.chunks_exact(SYMBOLS.len())
                            .flat_map(|day| day[..count].iter().map(move |row| row[i])),
                    )) as ArrayRef,
                )
            }));
            let batch = RecordBatch::try_from_iter(columns).unwrap();
            let mut writer =
                StreamWriter::try_new(fs::File::create(root.join(file)).unwrap(), &batch.schema())
                    .unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
        }

        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "source".into(),
                    SourceEntry {
                        name: "Lifecycle fixture".into(),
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
                    },
                );
                Ok(())
            })
            .unwrap();
        Self {
            router: build_router(state.clone()),
            root,
            state,
        }
    }

    async fn exchange<T: DeserializeOwned>(
        &mut self,
        request: Request<Body>,
        expected: StatusCode,
    ) -> T {
        let response = send(self.router.as_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn request<T: DeserializeOwned>(
        &mut self,
        uri: &str,
        body: Option<&Value>,
        agent: bool,
        expected: StatusCode,
    ) -> T {
        let mut request = if body.is_some() {
            Request::post(uri)
        } else {
            Request::get(uri)
        };
        if agent {
            request = request.header("X-QB-Actor", "agent");
        }
        let body = if let Some(body) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        self.exchange(request.body(body).unwrap(), expected).await
    }

    async fn upload_sector(&mut self) -> DatasetInfo {
        let batch = RecordBatch::try_from_iter([
            (
                "symbol",
                Arc::new(StringArray::from(SYMBOLS.repeat(DAYS))) as ArrayRef,
            ),
            ("ts", Arc::new(timestamps())),
            (
                "sector",
                Arc::new(StringArray::from(vec!["Tech"; DAYS * SYMBOLS.len()])),
            ),
        ])
        .unwrap();
        let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
        writer.write(&batch).unwrap();
        let request = Request::post("/api/v1/datasets?id=lifecycle-labels&source=fixture")
            .header(header::CONTENT_TYPE, "application/vnd.apache.arrow.stream")
            .body(Body::from(writer.into_inner().unwrap()))
            .unwrap();
        self.exchange(request, StatusCode::CREATED).await
    }

    async fn trades(&mut self, run_id: &str) -> Vec<TradeRecord> {
        self.request(
            &format!("{RUNS}/{run_id}/trades"),
            None,
            false,
            StatusCode::OK,
        )
        .await
    }
}

async fn send(
    mut app: impl axum::ServiceExt<
        Request<Body>,
        Response = axum::response::Response,
        Error = std::convert::Infallible,
    >,
    request: Request<Body>,
) -> axum::response::Response {
    poll_fn(|cx| app.poll_ready(cx)).await.unwrap();
    app.call(request).await.unwrap()
}

fn request(portfolio: Value) -> Value {
    json!({
        "source_id":"source","benchmark":"US:A","window":{"in_sample":[date(0),date(30)]},
        "strategy":{
            "spec_version":2,"id":"lifecycle","name":"Lifecycle test","portfolio":portfolio,
            "execution_overrides":{
                "fill_price":"next_open","signal_lag_bars":1,"commission_bps":0,
                "spread_bps":0,"slippage_bps":0,"cash_rate_annual":0,"borrow_rate_annual":0,
                "accounting":"shares",
                "account":{"initial_capital":1000,"initial_margin_rate":0.25,"maintenance_margin_rate":0.2}
            }
        }
    })
}

fn selective() -> Value {
    json!({
        "sizing":{"type":"fixed","weights":{"US:A":1}},
        "select":{"type":"rule","entry_long":{"when":"tag == 20 or tag >= 23"}},
        "budget":{"gross_max":3},
        "scale":[
            {"when":"tag == 21 and pos.mfe == 0 and atr(20) > 0 and tf('1w', group_rank(close, sector) >= 0)",
             "once":true,"action":{"type":"add_units","units":2,"max_units":2.5},
             "order":{"type":"limit","price":"pos.entry_price + ref('US:REF', close) - 200"}}
        ],
        "exit":[
            {"type":"order","when":"portfolio.nav > 0 and pos.side > 0",
             "order":{"type":"stop","price":"pos.peak_price * 0.9","tif":"gtc"},
             "action":{"type":"close"},"cooldown":{"type":"bars","n":2}}
        ]
    })
}

#[tokio::test]
async fn preview_and_run_replay_real_scale_stop_and_cooldown_fills_with_frozen_dataset() {
    let mut fixture = Fixture::new();
    let dataset = fixture.upload_sector().await;
    let body = request(selective());
    let preview: BacktestPreview = fixture
        .request(PREVIEW, Some(&body), false, StatusCode::OK)
        .await;
    let run: BacktestRunSummary = fixture
        .request(RUNS, Some(&body), false, StatusCode::CREATED)
        .await;
    let saved_curve = fixture.state.store.get_equity_curve(&run.run_id).unwrap();
    assert_eq!(preview.equity_curve.len(), saved_curve.len());
    for (preview, saved) in preview.equity_curve.iter().zip(saved_curve) {
        assert_eq!(preview.date, saved.date);
        assert!((preview.equity - saved.equity).abs() < 1e-10);
    }
    let trades = fixture.trades(&run.run_id).await;
    // Decisions on 20, 21 and 22 enter, add and arm the stop that fills on 23.
    // Decisions 23 through 25 are blocked, and 26 re-enters on 27.
    assert_eq!(
        trades
            .iter()
            .map(|trade| (trade.date.clone(), trade.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            (date(21), "entry_rule"),
            (date(22), "scale_add:0"),
            (date(23), "stop:0"),
            (date(27), "entry_rule")
        ]
    );
    for (trade, (qty, price)) in
        trades
            .iter()
            .zip([(10., 100.), (15., 100.), (-25., 108.), (12., 100.)])
    {
        assert_eq!(trade.symbol, "US:A");
        assert!((trade.quantity.unwrap() - qty).abs() < 1e-9);
        assert!((trade.price - price).abs() < 1e-9);
    }
    let evidence: RunEvidence = fixture
        .request(
            &format!("{RUNS}/{}/evidence", run.run_id),
            None,
            false,
            StatusCode::OK,
        )
        .await;
    assert_eq!(evidence.datasets.len(), 1);
    assert_eq!(evidence.datasets[0].sha256, dataset.sha256);
    assert_eq!(evidence.dataset_coarse_hashes.len(), 1);
    let replay: ReplayResult = fixture
        .request(
            &format!("{RUNS}/{}/replay", run.run_id),
            Some(&json!({})),
            false,
            StatusCode::CREATED,
        )
        .await;
    assert!(replay.evidence_verified && replay.reproduced, "{replay:?}");
    let expected: Vec<_> = trades
        .into_iter()
        .map(|mut trade| {
            trade.run_id.clone_from(&replay.replay_run_id);
            trade
        })
        .collect();
    assert_eq!(
        serde_json::to_value(fixture.trades(&replay.replay_run_id).await).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[tokio::test]
async fn lifecycle_validation_precedes_preview_and_run_oos_access() {
    let mut fixture = Fixture::new();
    fixture.upload_sector().await;
    let _: Value = fixture
        .request(
            "/api/v1/hypotheses",
            Some(&json!({"id":STUDY,"title":"Test","statement":"Check lifecycle input preflight"})),
            false,
            StatusCode::CREATED,
        )
        .await;
    let _: Value = fixture
        .request(
            &format!("/api/v1/hypotheses/{STUDY}/oos-grants"),
            Some(&json!({"delta":1,"reason":"test preflight"})),
            false,
            StatusCode::CREATED,
        )
        .await;
    let mut base = request(selective());
    base["hypothesis_id"] = json!(STUDY);
    base["window"] = json!({"in_sample":[date(0),date(19)],"out_of_sample":[date(20),date(30)]});
    let mut invalid = Vec::new();
    for version in [Value::Null, json!(1)] {
        for field in ["scale", "exit"] {
            let mut body = base.clone();
            body["strategy"]["spec_version"] = version.clone();
            body["strategy"]["portfolio"] =
                json!({(field):base["strategy"]["portfolio"][field].clone()});
            invalid.push((body, "spec_version 2"));
        }
    }
    for field in ["scale", "exit"] {
        let mut body = base.clone();
        body["strategy"]["execution_overrides"]["accounting"] = json!("weights");
        if field == "scale" {
            body["strategy"]["execution_overrides"]
                .as_object_mut()
                .unwrap()
                .remove("account");
        }
        body["strategy"]["portfolio"]["select"] = Value::Null;
        body["strategy"]["portfolio"][if field == "scale" { "exit" } else { "scale" }] = json!([]);
        invalid.push((body, "须使用 shares"));
    }
    for (path, value, needle) in [
        (
            "/scale/0/action",
            json!({"type":"reduce","fraction":0}),
            "fraction",
        ),
        (
            "/scale/0/action",
            json!({"type":"add_units","units":0,"max_units":2}),
            "greater than 0",
        ),
        (
            "/scale/0/action",
            json!({"type":"add_units","units":1,"max_units":-1}),
            "greater than 0",
        ),
        (
            "/scale/0/action",
            json!({"type":"add_units","units":3,"max_units":2}),
            "at most max_units",
        ),
        (
            "/exit/0/action",
            json!({"type":"reduce","fraction":1.01}),
            "fraction",
        ),
        (
            "/exit/0/action",
            json!({"type":"reduce","fraction":-0.3}),
            "fraction",
        ),
        (
            "/exit/0/order",
            json!({"type":"market"}),
            "order must be stop or limit",
        ),
        (
            "/exit/0/cooldown",
            json!({"type":"bars","n":0}),
            "at least 1",
        ),
        (
            "/exit/0/cooldown",
            json!({"type":"next_rebalance"}),
            "select.rule 不支持 cooldown.next_rebalance",
        ),
        ("/scale/0/when", json!(""), "must be nonempty"),
        ("/exit/0/order/price", json!(" "), "must be nonempty"),
        ("/exit/0/when", json!("sector"), "numeric"),
        ("/scale/0/order/price", json!("sector"), "numeric"),
        (
            "/exit/0/when",
            json!("pos.side > 0 and missing_signal > 0"),
            "missing_signal",
        ),
        (
            "/exit/0/order/price",
            json!("pos.entry_price + missing_price"),
            "missing_price",
        ),
        (
            "/exit/0/order/price",
            json!("let tag = 1; pos.entry_price * tag"),
            "conflicts with a panel field",
        ),
    ] {
        let mut body = base.clone();
        *body["strategy"]["portfolio"].pointer_mut(path).unwrap() = value;
        invalid.push((body, needle));
    }
    for (path, expression) in [
        ("/scale/0/when", "ts_mean(pos.side, 2)"),
        ("/scale/0/order/price", "cs_rank(pos.peak_price)"),
        ("/exit/0/when", "group_rank(portfolio.nav, sector)"),
        ("/exit/0/order/price", "tf('1w', pos.entry_price)"),
        (
            "/exit/0/order/price",
            "intraday('5m', pos.entry_price, 'last')",
        ),
        ("/exit/0/when", "pos.side[1]"),
    ] {
        let mut body = base.clone();
        *body["strategy"]["portfolio"].pointer_mut(path).unwrap() = json!(expression);
        invalid.push((body, "状态变量"));
    }
    for (when, price) in [
        ("pos.side[1]", "100"),
        ("true", "ts_mean(pos.entry_price, 2)"),
    ] {
        let mut body = base.clone();
        body["strategy"]["portfolio"]["exit"] = json!([{
            "type":"signal","when":when,"action":{"type":"close"},"order":{"type":"limit","price":price}
        }]);
        invalid.push((body, "状态变量"));
    }
    for (body, needle) in invalid {
        for uri in [PREVIEW, RUNS] {
            let error: Value = fixture
                .request(uri, Some(&body), true, StatusCode::BAD_REQUEST)
                .await;
            assert!(
                error["error"].as_str().unwrap().contains(needle),
                "{uri}: {error}"
            );
        }
    }
    assert!(!fixture.root.join("reads.jsonl").exists());
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    let study = fixture.state.store.hypothesis_detail(STUDY).unwrap();
    assert_eq!(study.hypothesis.oos_used, 0);

    let run: BacktestRunSummary = fixture
        .request(RUNS, Some(&base), true, StatusCode::CREATED)
        .await;
    assert_eq!(run.snooping_guard.oos_access_count, 1);
}

#[tokio::test]
async fn rank_checks_scale_and_exit_on_non_rebalance_closes() {
    let mut fixture = Fixture::new();
    let factor: FactorSpec = serde_json::from_value(json!({
        "id":"rank","name":"Order stocks","source":{"type":"dsl","expression":"close"}
    }))
    .unwrap();
    fixture.state.store.upsert_factor(&factor).unwrap();
    let mut body = request(json!({
        "sizing":{"type":"equal"},
        "select":{"type":"rank","long":{"type":"top_n","n":1}},
        "rebalance_config":{"schedule":{"type":"every_n_bars","n":12}},
        "budget":{"gross_max":3},
        "scale":[{"when":"tag == 1","action":{"type":"add_units","units":1,"max_units":2}}],
        "exit":[{"type":"signal","when":"tag == 3","action":{"type":"close"},
                 "cooldown":{"type":"next_rebalance"}}]
    }));
    body["strategy"]["signals"] = json!([{"factor_id":"rank","weight":1}]);
    let _: BacktestPreview = fixture
        .request(PREVIEW, Some(&body), false, StatusCode::OK)
        .await;
    let run: BacktestRunSummary = fixture
        .request(RUNS, Some(&body), false, StatusCode::CREATED)
        .await;
    let trades = fixture.trades(&run.run_id).await;
    assert_eq!(
        trades
            .iter()
            .take(4)
            .map(|trade| (trade.date.clone(), trade.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            (date(1), "entry_rank"),
            (date(2), "scale_add:0"),
            (date(4), "rule_exit:0"),
            (date(13), "entry_rank")
        ]
    );
    assert!(trades.iter().all(|trade| trade.symbol == "US:A"));
}
