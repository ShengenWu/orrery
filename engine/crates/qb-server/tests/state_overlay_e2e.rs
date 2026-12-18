#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use chrono::{Days, NaiveDate};
use qb_data::SourceEntry;
use qb_schema::{
    BacktestPreview, BacktestRunSummary, DatasetInfo, FactorSpec, ReplayResult, RunEvidence,
    TradeRecord,
};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::fs;
use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

const RUNS: &str = "/api/v1/runs";
const PREVIEW: &str = "/api/v1/runs/preview";
const STOCK: &str = "US:A";
const REFERENCE: &str = "US:SPY";
const STUDY: &str = "overlay-study";

fn date(t: usize) -> String {
    (NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() + Days::new(t as u64)).to_string()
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
        Self::with_frequency("1d")
    }

    fn with_frequency(frequency: &str) -> Self {
        let fine = frequency == "5m";
        let root = std::env::temp_dir().join(format!("qb-state-overlay-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'State and overlay tests'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!("[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['{STOCK}']\n"),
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
            start=$(printf '%s\n' "$request" | sed -n 's/.*"start":"\([^"]*\)".*/\1/p')
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            case "$request" in
                *'"US:SPY"'*) scope=all ;;
                *) scope=stock ;;
            esac
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/schema.ipc"
            for file in "$3/$scope/"*.ipc; do
                day=${file##*/}
                day=${day%.ipc}
                [ -n "$start" ] && [ "$day" \< "$start" ] && continue
                [ -n "$end" ] && [ "$day" \> "$end" ] && continue
                cat "$file"
            done
            cat "$3/end.ipc" ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let fields = ["open", "high", "low", "close", "volume", "tag"];
        for (name, metadata) in [
            (
                "description.json",
                json!({
                    "market": "US", "frequency": frequency, "timezone": "America/New_York",
                    "currency": "USD", "adjustment": "raw", "fields": fields,
                    "natural_order": "by_time", "memberships": [],
                }),
            ),
            (
                "instruments.json",
                json!([STOCK, REFERENCE].map(|symbol| json!({
                    "symbol": symbol, "start": date(0), "end": date(39),
                }))),
            ),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok": true, "result": metadata})),
            )
            .unwrap();
        }

        let schema = Arc::new(Schema::new(
            [
                Field::new("symbol", DataType::Utf8, false),
                Field::new(
                    "ts",
                    if fine {
                        DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()))
                    } else {
                        DataType::Date32
                    },
                    false,
                ),
            ]
            .into_iter()
            .chain(fields.map(|name| Field::new(name, DataType::Float64, false)))
            .collect::<Vec<_>>(),
        ));
        let bars = (0..40)
            .flat_map(|t| {
                let a = match t {
                    21 => [100.0, 120.0, 70.0, 105.0],
                    22 => [105.0, 114.0, 99.0, 110.0],
                    23 => [110.0, 111.0, 93.0, 94.0],
                    24 => [97.0, 99.0, 69.0, 70.0],
                    25.. => [70.0, 71.0, 69.0, 70.0],
                    _ => [100.0, 101.0, 99.0, 100.0],
                };
                [a, [200.0, 201.0, 199.0, 200.0]]
                    .map(|[o, h, l, c]| [o, h, l, c, 100_000.0, f64::from(t)])
            })
            .collect::<Vec<_>>();
        let start = (NaiveDate::from_ymd_opt(2024, 1, 1).unwrap()
            - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap())
        .num_days() as i32;
        for (scope, n) in [("stock", 1), ("all", 2)] {
            fs::create_dir(root.join(scope)).unwrap();
            for t in 0..40 {
                let times = if fine {
                    &[14 * 60 + 30, 14 * 60 + 35][..]
                } else {
                    &[0][..]
                };
                let indices: Vec<_> = times
                    .iter()
                    .flat_map(|&minute| (0..n).map(move |s| (minute, s)))
                    .collect();
                let day = start + t as i32;
                let ts: ArrayRef = if fine {
                    Arc::new(
                        TimestampMillisecondArray::from_iter_values(indices.iter().map(
                            |&(minute, _)| i64::from(day) * 86_400_000 + i64::from(minute) * 60_000,
                        ))
                        .with_timezone("UTC"),
                    )
                } else {
                    Arc::new(Date32Array::from(vec![day; n]))
                };
                let mut columns: Vec<ArrayRef> = vec![
                    Arc::new(StringArray::from_iter_values(
                        indices.iter().map(|&(_, s)| [STOCK, REFERENCE][s]),
                    )),
                    ts,
                ];
                for i in 0..fields.len() {
                    columns.push(Arc::new(Float64Array::from_iter_values(
                        indices.iter().map(|&(_, s)| bars[t * 2 + s][i]),
                    )));
                }
                let mut writer = StreamWriter::try_new(Vec::new(), &schema).unwrap();
                let schema_end = writer.get_ref().len();
                writer
                    .write(&RecordBatch::try_new(schema.clone(), columns).unwrap())
                    .unwrap();
                let batch_end = writer.get_ref().len();
                let stream = writer.into_inner().unwrap();
                if t == 0 && n == 1 {
                    fs::write(root.join("schema.ipc"), &stream[..schema_end]).unwrap();
                    fs::write(root.join("end.ipc"), &stream[batch_end..]).unwrap();
                }
                fs::write(
                    root.join(scope).join(format!("{}.ipc", date(t))),
                    &stream[schema_end..batch_end],
                )
                .unwrap();
            }
        }

        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        state
            .data
            .update_registry(|reg| {
                reg.sources.insert(
                    "source".into(),
                    SourceEntry {
                        name: "State overlay fixture".into(),
                        market: "US".into(),
                        frequency: frequency.into(),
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
            state,
            root,
        }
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
        let response = exchange(self.router.as_service(), request.body(body).unwrap()).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(
            status,
            expected,
            "{uri}: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn both(&mut self, body: &Value) -> Vec<TradeRecord> {
        let preview: BacktestPreview = self
            .request(PREVIEW, Some(body), false, StatusCode::OK)
            .await;
        let run: BacktestRunSummary = self
            .request(RUNS, Some(body), false, StatusCode::CREATED)
            .await;
        let trades: Vec<TradeRecord> = self
            .request(
                &format!("{RUNS}/{}/trades", run.run_id),
                None,
                false,
                StatusCode::OK,
            )
            .await;
        let saved_curve = self.state.store.get_equity_curve(&run.run_id).unwrap();
        assert_eq!(preview.equity_curve.len(), saved_curve.len());
        for (preview, saved) in preview.equity_curve.iter().zip(saved_curve) {
            let preview = serde_json::to_value(preview).unwrap();
            let saved = serde_json::to_value(saved).unwrap();
            for (field, value) in preview.as_object().unwrap() {
                if let (Some(left), Some(right)) = (value.as_f64(), saved[field].as_f64()) {
                    assert!(
                        (left - right).abs() <= 1e-12 * left.abs().max(1.0),
                        "{field}: {left} vs {right}"
                    );
                } else {
                    assert_eq!(*value, saved[field]);
                }
            }
        }
        trades
    }

    async fn upload_replay_group(&mut self) -> DatasetInfo {
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let first = (NaiveDate::from_ymd_opt(2024, 1, 1).unwrap() - epoch).num_days() as i32;
        let symbols = [STOCK, REFERENCE].repeat(40);
        let ts = (first..first + 40).flat_map(|day| [day; 2]);
        let batch = RecordBatch::try_from_iter([
            ("symbol", Arc::new(StringArray::from(symbols)) as ArrayRef),
            ("ts", Arc::new(Date32Array::from_iter_values(ts))),
            (
                "replay_group",
                Arc::new(StringArray::from(vec!["Tech"; 80])),
            ),
        ])
        .unwrap();
        let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
        writer.write(&batch).unwrap();
        let request = Request::post("/api/v1/datasets?id=replay-labels&source=fixture")
            .header(header::CONTENT_TYPE, "application/vnd.apache.arrow.stream")
            .body(Body::from(writer.into_inner().unwrap()))
            .unwrap();
        let response = exchange(self.router.as_service(), request).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn replay_matches(&mut self, trades: &[TradeRecord]) -> ReplayResult {
        let run_id = &trades[0].run_id;
        let replay: ReplayResult = self
            .request(
                &format!("{RUNS}/{run_id}/replay"),
                Some(&json!({})),
                false,
                StatusCode::CREATED,
            )
            .await;
        assert!(replay.evidence_verified && replay.reproduced, "{replay:?}");
        assert_eq!(&replay.original_run_id, run_id);
        assert!(replay.mismatched_symbols.is_empty());
        assert!(replay.drifted_datasets.is_empty());
        let actual: Vec<TradeRecord> = self
            .request(
                &format!("{RUNS}/{}/trades", replay.replay_run_id),
                None,
                false,
                StatusCode::OK,
            )
            .await;
        let mut expected = trades.to_vec();
        for trade in &mut expected {
            trade.run_id.clone_from(&replay.replay_run_id);
        }
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        replay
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

fn request(portfolio: Value, start: usize, end: usize) -> Value {
    json!({
        "source_id": "source", "benchmark": STOCK,
        "window": {"in_sample": [date(start), date(end)]},
        "strategy": {
            "spec_version": 2, "id": "state", "name": "State and overlay", "portfolio": portfolio,
            "execution_overrides": {
                "fill_price": "next_open", "signal_lag_bars": 1, "commission_bps": 0.0,
                "slippage_bps": 0.0, "spread_bps": 0.0, "cash_rate_annual": 0.0,
            }
        },
    })
}

fn fixed(overlay: Value) -> Value {
    json!({
        "sizing": {"type": "fixed", "weights": {(STOCK): 0.4}},
        "rebalance_config": {"schedule": {"type": "every_n_bars", "n": 30}},
        "overlay": overlay
    })
}

fn rules(exit: Value, overlay: Value) -> Value {
    json!({
        "sizing": {"type": "fixed", "weights": {(STOCK): 0.4}},
        "select": {"type": "rule", "entry_long": {"when": "tag == 20"}, "exit_long": exit},
        "overlay": overlay
    })
}

#[tokio::test]
async fn stateful_exits_use_settled_position_and_trailing_stop_price() {
    let mut f = Fixture::new();
    let stop = json!({
        "when": "pos.bars_held >= 1 and portfolio.nav > 0",
        "order": {"type": "stop", "price": "let m = 0.92; pos.peak_price * m + ref('US:SPY', close) - 200"},
    });
    let trades = f.both(&request(rules(stop, json!([])), 0, 28)).await;
    assert_eq!(trades.len(), 2);
    assert_eq!(
        (trades[0].date.as_str(), trades[1].date.as_str()),
        (date(21).as_str(), date(23).as_str())
    );
    assert!((trades[1].price - 114.0 * 0.92).abs() < 1e-10);
    assert_eq!(trades[1].reason, "stop");
    assert_eq!(trades[1].weight_after, 0.0);

    let market = json!({
        "when": "let mean = ts_mean(close, '1d'); pos.return < -.05 and abs(close - mean) < 1"
    });
    let same_bar = json!([{"symbol": REFERENCE, "when": "tag >= 23", "exposure": 0.0}]);
    let trades = f.both(&request(rules(market, same_bar), 0, 28)).await;
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[1].date, date(24));
    assert_eq!(trades[1].reason, "rule_exit");
    assert_eq!(trades[1].weight_after, 0.0);

    let short_only = json!({
        "sizing": {"type": "fixed", "weights": {(STOCK): 0.4}},
        "select": {
            "type": "rule",
            "entry_short": {"when": "tag == 20"},
            "exit_short": {"when": "pos.side == -1 and pos.return < -.05"},
        },
    });
    let trades = f.both(&request(short_only, 0, 28)).await;
    assert_eq!(trades.len(), 2);
    assert_eq!(trades[1].date, date(23));
    assert_eq!(trades[1].reason, "rule_exit");
    assert_eq!(trades[1].weight_after, 0.0);
}

#[tokio::test]
async fn overlay_only_trades_on_changes_in_both_ledgers_and_loads_nonmembers() {
    let mut f = Fixture::new();
    let overlay = json!([
        {"symbol": REFERENCE, "when": "portfolio.nav > 0 and tag >= 2 and tag <= 6", "exposure": 0.75},
        {"symbol": "SPY", "when": "let b = tag; b >= 2 and b <= 6", "exposure": 0.5}
    ]);
    for ledger in ["shares", "weights"] {
        let mut body = request(fixed(overlay.clone()), 0, 11);
        body["strategy"]["execution_overrides"]["accounting"] = json!(ledger);
        body["strategy"]["execution_overrides"]["signal_lag_bars"] = json!(2);
        let trades = f.both(&body).await;
        assert_eq!(trades.len(), 3, "{ledger}");
        assert_eq!(
            trades.iter().map(|t| t.date.clone()).collect::<Vec<_>>(),
            [date(2), date(4), date(9)]
        );
        assert_eq!((trades[1].reason.as_str(), trades[2].reason.as_str()), ("overlay:1", "overlay"));
        for (trade, weight) in trades.iter().zip([0.4, 0.2, 0.4]) {
            assert_eq!(trade.symbol, STOCK);
            assert!((trade.weight_after - weight).abs() < 1e-12, "{trade:?}");
        }
        body["strategy"]["execution_overrides"]["signal_lag_bars"] = json!(1);
        body["strategy"]["portfolio"]["rebalance_config"]["schedule"]["n"] = json!(2);
        let trades = f.both(&body).await;
        assert_eq!(
            trades.len(),
            3,
            "{ledger} must coalesce the two decisions on bar 2"
        );
        assert_eq!(trades[1].date, date(3));
        assert_eq!(trades[1].reason, "overlay:1");

        let mut zero = request(
            fixed(json!([
                {"symbol": REFERENCE, "when": "tag <= 3", "exposure": 0.0},
            ])),
            0,
            11,
        );
        zero["strategy"]["execution_overrides"]["accounting"] = json!(ledger);
        let trades = f.both(&zero).await;
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].date, date(5));
        assert!((trades[0].weight_after - 0.4).abs() < 1e-12);
    }

    let _: Value = f
        .request(
            "/api/v1/factors",
            Some(&json!({
                "id":"rank", "name":"Rank", "source":{"type":"dsl", "expression":"close"},
            })),
            false,
            StatusCode::CREATED,
        )
        .await;
    let mut ranked = request(
        json!({
            "select": {"type":"rank", "long":{"type":"top_n", "n":1}},
            "sizing": {"type":"equal"},
            "rebalance_config": {"schedule": {"type":"every_n_bars", "n":30}},
            "overlay": [{"symbol":REFERENCE, "when":"portfolio.nav > 0 and tf('1w', close > 150)", "exposure":0.5}],
        }),
        0,
        16,
    );
    ranked["strategy"]["signals"] = json!([{"factor_id":"rank","weight":1.0}]);
    let trades = f.both(&ranked).await;
    assert_eq!(trades.len(), 2);
    assert!(trades.iter().all(|trade| trade.symbol == STOCK));
    assert_eq!(trades[1].reason, "overlay:0");
    assert!((trades[1].weight_after - 0.5).abs() < 1e-12);
    let reads = fs::read_to_string(f.root.join("reads.jsonl")).unwrap();
    assert!(
        reads
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|read| {
                read["symbols"]
                    .as_array()
                    .is_some_and(|symbols| symbols.iter().any(|symbol| symbol == REFERENCE))
            })
    );
}

#[tokio::test]
async fn frozen_replay_reexecutes_atr_stateful_exit_and_overlay_with_a_pinned_coarse_dataset() {
    let mut f = Fixture::new();
    let dataset = f.upload_replay_group().await;
    let exit = json!({"when":"pos.return < -.05 and atr(20d) > 0"});
    let overlay = json!([{
        "symbol":REFERENCE,
        "when":"portfolio.nav > 0 and tag == 21 and tf('1w', close > 150 and not group_rank(close, replay_group))",
        "exposure":0.5,
    }]);
    let trades = f.both(&request(rules(exit, overlay), 0, 28)).await;
    assert_eq!(
        trades
            .iter()
            .map(|trade| trade.reason.as_str())
            .collect::<Vec<_>>(),
        ["entry_rule", "overlay:0", "overlay", "rule_exit"]
    );
    assert_eq!(
        trades
            .iter()
            .map(|trade| trade.date.clone())
            .collect::<Vec<_>>(),
        [date(21), date(22), date(23), date(24)]
    );
    assert!(trades.iter().all(|trade| trade.symbol == STOCK));
    assert_eq!(trades[3].weight_after, 0.0);
    let evidence: RunEvidence = f
        .request(
            &format!("{RUNS}/{}/evidence", trades[0].run_id),
            None,
            false,
            StatusCode::OK,
        )
        .await;
    assert_eq!(evidence.datasets.len(), 1);
    assert_eq!(evidence.datasets[0].id, dataset.id);
    assert_eq!(evidence.datasets[0].sha256, dataset.sha256);
    assert_eq!(evidence.dataset_coarse_hashes.len(), 1);
    let replay = f.replay_matches(&trades).await;
    assert!(replay.summary.execution_assumptions.is_some());
}

#[tokio::test]
async fn stateful_overlay_reads_fine_dependencies_before_sampling_the_scalar() {
    let mut f = Fixture::with_frequency("5m");
    let overlay = json!([{
        "symbol": REFERENCE,
        "when": "portfolio.nav > 0 and intraday('5m', let width = atr(3); tag >= 2 and tag <= 6 and width > 0, 'last')",
        "exposure": 0.5,
    }]);
    let mut body = request(fixed(overlay), 0, 16);
    body["timeframe"] = json!("1d");

    let _: Value = f.request("/api/v1/hypotheses", Some(&json!({
        "id":STUDY, "title":"Fine dependencies", "statement":"Check preflight before fine reads",
    })), false, StatusCode::CREATED).await;
    let _: Value = f
        .request(
            &format!("/api/v1/hypotheses/{STUDY}/oos-grants"),
            Some(&json!({
                "delta":1, "reason":"test fine preflight",
            })),
            false,
            StatusCode::CREATED,
        )
        .await;
    let mut invalid = body.clone();
    invalid["hypothesis_id"] = json!(STUDY);
    invalid["window"] =
        json!({"in_sample":[date(0), date(1)], "out_of_sample":[date(2), date(16)]});
    invalid["strategy"]["portfolio"]["overlay"][0]["when"] =
        json!("portfolio.nav > 0 and intraday('5m', missing_fine, 'last')");
    for uri in [PREVIEW, RUNS] {
        let error: Value = f
            .request(uri, Some(&invalid), true, StatusCode::BAD_REQUEST)
            .await;
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("has no field missing_fine"),
            "{error}"
        );
    }
    assert!(!f.root.join("reads.jsonl").exists());
    assert_eq!(
        f.state
            .store
            .hypothesis_detail(STUDY)
            .unwrap()
            .hypothesis
            .oos_used,
        0
    );

    let trades = f.both(&body).await;
    assert_eq!(trades.len(), 3);
    assert!(trades.iter().all(|trade| trade.symbol == STOCK));
    assert_eq!((trades[1].reason.as_str(), trades[2].reason.as_str()), ("overlay:0", "overlay"));
    assert!((trades[1].weight_after - 0.2).abs() < 1e-12);
    f.replay_matches(&trades).await;
    let reads = fs::read_to_string(f.root.join("reads.jsonl")).unwrap();
    assert!(
        reads
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|read| {
                read["fields"]
                    .as_array()
                    .is_some_and(|fields| fields.iter().any(|field| field == "tag"))
            })
    );
}

#[tokio::test]
async fn portfolio_only_overlay_uses_close_drawdown_in_both_ledgers() {
    let mut f = Fixture::new();
    for ledger in ["shares", "weights"] {
        let mut body = request(
            fixed(json!([
                {"when": "portfolio.drawdown > .1", "exposure": 0.0}
            ])),
            19,
            29,
        );
        body["strategy"]["execution_overrides"]["accounting"] = json!(ledger);
        let trades = f.both(&body).await;
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[1].date, date(25));
        assert_eq!(trades[1].reason, "overlay:0");
        assert_eq!(trades[1].weight_after, 0.0);
    }
}

#[tokio::test]
async fn invalid_state_and_overlay_requests_skip_reads_and_both_oos_counters() {
    let mut f = Fixture::new();
    let _: Value = f
        .request(
            "/api/v1/hypotheses",
            Some(&json!({
                "id":STUDY, "title":"Overlay", "statement":"Check close-time exposure",
            })),
            false,
            StatusCode::CREATED,
        )
        .await;
    let _: Value = f
        .request(
            &format!("/api/v1/hypotheses/{STUDY}/oos-grants"),
            Some(&json!({
                "delta":1, "reason":"test preflight",
            })),
            false,
            StatusCode::CREATED,
        )
        .await;

    let base = |portfolio| {
        let mut body = request(portfolio, 0, 11);
        body["hypothesis_id"] = json!(STUDY);
        body["window"] =
            json!({"in_sample":[date(0), date(1)], "out_of_sample":[date(2), date(11)]});
        body
    };
    let mut invalid = Vec::new();
    for expression in ["pos.return", "portfolio.nav"] {
        let payload = json!({
            "id":expression, "name":"State factor", "source":{"type":"dsl", "expression":expression},
        });
        let error: Value = f
            .request(
                "/api/v1/factors",
                Some(&payload),
                false,
                StatusCode::BAD_REQUEST,
            )
            .await;
        assert!(error["error"].as_str().unwrap().contains("状态变量"));
        let legacy: FactorSpec = serde_json::from_value(payload).unwrap();
        f.state.store.upsert_factor(&legacy).unwrap();
        let mut signals = base(fixed(json!([])));
        signals["strategy"]["signals"] = json!([{"factor_id":expression, "weight":1.0}]);
        invalid.push((signals, "signals"));
        let mut filters = base(fixed(json!([])));
        filters["strategy"]["portfolio"]["filters"] = json!([expression]);
        invalid.push((filters, "filters"));
    }

    let mut v1 = base(json!({
        "direction":"long_only", "selection":{"type":"top_n","n":1},
        "weighting":"equal", "rebalance":"daily",
        "overlay":[{"when":"1","exposure":1.0}]
    }));
    v1["strategy"]["spec_version"] = json!(1);
    invalid.push((v1, "requires strategy.spec_version 2"));
    let mut entry = base(rules(json!({"when":"0"}), json!([])));
    entry["strategy"]["portfolio"]["select"]["entry_long"]["when"] = json!("pos.side > 0");
    invalid.push((entry, "entry_*"));
    for (when, symbol, expected) in [
        ("pos.side", Some(REFERENCE), "pos.*"),
        ("close", None, "未指定 symbol"),
        ("", None, "nonempty"),
        ("close > 0", Some("US:MISSING"), "missing from source"),
        (
            "portfolio.nav > 0 and missing_daily",
            Some(REFERENCE),
            "has no field missing_daily",
        ),
        (
            "portfolio.nav > 0 and tf('1w', missing_weekly)",
            Some(REFERENCE),
            "has no field missing_weekly",
        ),
        (
            "portfolio.nav > 0 and intraday('5m', missing_fine, 'last')",
            Some(REFERENCE),
            "缺少原生 5m",
        ),
        ("min(portfolio.nav)", None, "min"),
    ] {
        let mut rule = json!({"when":when, "exposure":0.5});
        if let Some(symbol) = symbol {
            rule["symbol"] = json!(symbol);
        }
        invalid.push((base(fixed(json!([rule]))), expected));
    }
    for exposure in [-0.1, 1.2] {
        invalid.push((
            base(fixed(json!([{"when":"1","exposure":exposure}]))),
            "exposure",
        ));
    }
    for name in ["scale", "exit"] {
        let mut body = base(fixed(json!([])));
        body["strategy"]["portfolio"][name] = Value::Null;
        invalid.push((body, "must be an array"));
    }
    for (body, expected) in invalid {
        for uri in [PREVIEW, RUNS] {
            let error: Value = f
                .request(uri, Some(&body), true, StatusCode::BAD_REQUEST)
                .await;
            assert!(
                error["error"].as_str().unwrap().contains(expected),
                "{uri}: {error}"
            );
        }
    }
    assert!(!f.root.join("reads.jsonl").exists());
    assert!(f.state.store.list_runs().unwrap().is_empty());
    assert_eq!(
        f.state
            .store
            .hypothesis_detail(STUDY)
            .unwrap()
            .hypothesis
            .oos_used,
        0
    );

    let body = base(fixed(json!([{"when":"portfolio.nav > 0","exposure":0.5}])));
    let run: BacktestRunSummary = f
        .request(RUNS, Some(&body), true, StatusCode::CREATED)
        .await;
    assert_eq!(run.snooping_guard.oos_access_count, 1);
    assert_eq!(
        f.state
            .store
            .hypothesis_detail(STUDY)
            .unwrap()
            .hypothesis
            .oos_used,
        1
    );
}
