#![cfg(unix)]

use std::{
    convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt, path::PathBuf,
    sync::Arc,
};

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_ipc::writer::StreamWriter;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::NaiveDate;
use qb_data::SourceEntry;
use qb_schema::{BacktestRunSummary, TradeRecord, TradeSide};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};

const A: &str = "US:A";
const B: &str = "US:B";
const C: &str = "US:C";
const RUNS: &str = "/api/v1/runs";

fn date(bar: usize) -> String {
    format!("2024-01-{:02}", bar + 1)
}

#[derive(Clone, Copy)]
struct Bar {
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    score: f64,
}

impl Bar {
    fn at(price: f64, score: f64) -> Self {
        Self {
            open: price,
            high: price,
            low: price,
            close: price,
            volume: 1000.,
            score,
        }
    }
}

struct Fixture {
    root: PathBuf,
    router: Router,
    last: usize,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new<const N: usize>(bars: &[[Bar; N]]) -> Self {
        let root = std::env::temp_dir().join(format!("qb-trade-reasons-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Trade reasons'\ndefault_universe = 'test'\n",
        )
        .unwrap();
        let symbols = &[A, B, C][..N];
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!("[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = {symbols:?}\n",),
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
    *'"op":"read"'*) printf '%s\n' '{"ok":true,"stream":true}'; cat "$3/bars.arrow" ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let last = bars.len() - 1;
        let fields = ["open", "high", "low", "close", "volume", "score", "tag"];
        let instruments: Vec<_> = symbols
            .iter()
            .map(|symbol| json!({"symbol":symbol,"start":date(0),"end":date(last)}))
            .collect();
        for (name, result) in [
            ("instruments.json", json!(instruments)),
            (
                "description.json",
                json!({
                    "market":"US","frequency":"1d","timezone":"America/New_York","currency":"USD",
                    "adjustment":"raw","natural_order":"by_time","fields":fields
                }),
            ),
        ] {
            fs::write(
                root.join(name),
                format!("{}\n", json!({"ok":true,"result":result})),
            )
            .unwrap();
        }
        let first = (NaiveDate::from_ymd_opt(2024, 1, 1).unwrap()
            - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap())
        .num_days() as i32;
        let timestamps = (0..bars.len()).flat_map(|bar| [first + bar as i32; N]);
        let batch = RecordBatch::try_from_iter([
            (
                "symbol",
                Arc::new(StringArray::from(symbols.repeat(bars.len()))) as ArrayRef,
            ),
            (
                "ts",
                Arc::new(Date32Array::from_iter_values(timestamps)) as _,
            ),
            (
                "open",
                Arc::new(Float64Array::from_iter_values(
                    bars.iter().flatten().map(|b| b.open),
                )) as _,
            ),
            (
                "high",
                Arc::new(Float64Array::from_iter_values(
                    bars.iter().flatten().map(|b| b.high),
                )) as _,
            ),
            (
                "low",
                Arc::new(Float64Array::from_iter_values(
                    bars.iter().flatten().map(|b| b.low),
                )) as _,
            ),
            (
                "close",
                Arc::new(Float64Array::from_iter_values(
                    bars.iter().flatten().map(|b| b.close),
                )) as _,
            ),
            (
                "volume",
                Arc::new(Float64Array::from_iter_values(
                    bars.iter().flatten().map(|b| b.volume),
                )) as _,
            ),
            (
                "score",
                Arc::new(Float64Array::from_iter_values(
                    bars.iter().flatten().map(|b| b.score),
                )) as _,
            ),
            (
                "tag",
                Arc::new(Float64Array::from_iter_values(
                    (0..bars.len()).flat_map(|b| [b as f64; N]),
                )) as _,
            ),
        ])
        .unwrap();
        let mut writer = StreamWriter::try_new(
            fs::File::create(root.join("bars.arrow")).unwrap(),
            &batch.schema(),
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();

        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    "test".into(),
                    SourceEntry {
                        name: "Test".into(),
                        market: "US".into(),
                        frequency: "1d".into(),
                        timezone: "America/New_York".into(),
                        currency: "USD".into(),
                        adjustment: "raw".into(),
                        path: root.to_str().unwrap().into(),
                        adapter: adapter.to_str().unwrap().into(),
                        bars_per_year: Default::default(),
                        kind: Default::default(),
                        delay: None,
                        ffill_max_age: None,
                        field_aggregations: Default::default(),
                        adapter_args: Default::default(),
                    },
                );
                Ok(())
            })
            .unwrap();
        let factor = serde_json::from_value(json!({
            "id":"rank","name":"Rank","source":{"type":"dsl","expression":"score"}
        }))
        .unwrap();
        state.store.upsert_factor(&factor).unwrap();
        Self {
            root,
            router: build_router(state),
            last,
        }
    }

    async fn request(&self, path: &str, body: Option<Value>, expected: StatusCode) -> Value {
        let request = match body {
            Some(body) => Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => Request::get(path).body(Body::empty()),
        }
        .unwrap();
        let response = send(self.router.clone().into_service::<Body>(), request).await;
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

    fn run_body(&self, portfolio: Value, ledger: &str) -> Value {
        let mut body = json!({
            "source_id":"test",
            "strategy":{
                "spec_version":2,"id":"reasons","name":"Reasons","portfolio":portfolio,
                "execution_overrides":{
                    "accounting":ledger,"signal_lag_bars":1,"fill_price":"next_open",
                    "commission_bps":0,"spread_bps":0,"slippage_bps":0,
                    "cash_rate_annual":0
                }
            },
            "window":{"in_sample":[date(0), date(self.last)]},"cost_sensitivity_bps":[]
        });
        if ledger == "shares" {
            body["strategy"]["execution_overrides"]["borrow_rate_annual"] = json!(0);
            body["strategy"]["execution_overrides"]["account"] = json!({
                "initial_capital":1000,"initial_margin_rate":0.5,"maintenance_margin_rate":0.4
            });
        }
        body
    }

    async fn trades(&self, body: Value) -> Vec<TradeRecord> {
        let run: BacktestRunSummary =
            serde_json::from_value(self.request(RUNS, Some(body), StatusCode::CREATED).await)
                .unwrap();
        serde_json::from_value(
            self.request(
                &format!("{RUNS}/{}/trades", run.run_id),
                None,
                StatusCode::OK,
            )
            .await,
        )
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

fn rank(body: &mut Value) {
    body["strategy"]["signals"] = json!([{"factor_id":"rank","weight":1}]);
}

fn at(trade: &TradeRecord, bar: usize, symbol: &str, side: TradeSide, price: f64, reason: &str) {
    assert_eq!(
        (
            trade.date.as_str(),
            trade.symbol.as_str(),
            trade.side,
            trade.price,
            trade.reason.as_str()
        ),
        (date(bar).as_str(), symbol, side, price, reason),
    );
}

fn quantity(trade: &TradeRecord, expected: f64) {
    assert!(
        (trade.quantity.unwrap() - expected).abs() < 1e-9,
        "{trade:?}, expected {expected}"
    );
}

#[tokio::test]
async fn drift_beats_buffer_but_a_scheduled_decision_beats_drift_in_both_ledgers() {
    use TradeSide::{Buy, Sell};

    let f = Fixture::new(&[
        [Bar::at(100., 3.), Bar::at(100., 2.), Bar::at(100., 1.)],
        [
            Bar {
                high: 120.,
                close: 120.,
                ..Bar::at(100., 2.)
            },
            Bar::at(100., 3.),
            Bar::at(100., 1.),
        ],
        [Bar::at(120., 1.), Bar::at(100., 3.), Bar::at(100., 2.)],
        [Bar::at(120., 1.), Bar::at(100., 3.), Bar::at(100., 2.)],
    ]);
    for ledger in ["shares", "weights"] {
        for (n, expected) in [(5, "drift"), (1, "buffer_keep")] {
            let mut body = f.run_body(json!({
                "select":{"type":"rank","long":{"type":"top_n_buffer","entry_n":1,"keep_n":2}},
                "sizing":{"type":"equal"},
                "budget":{"max_position_weight":0.5},
                "rebalance_config":{"schedule":{"type":"every_n_bars","n":n},"drift_trigger":0.02}
            }), ledger);
            rank(&mut body);
            let trades = f.trades(body).await;
            assert_eq!(trades.len(), if n == 1 { 4 } else { 2 }, "{trades:?}");
            at(&trades[0], 1, A, Buy, 100., "entry_rank");
            at(&trades[1], 2, A, Sell, 120., expected);
            assert!((trades[1].weight_before - 6. / 11.).abs() < 1e-12);
            assert!((trades[1].weight_after - 0.5).abs() < 1e-12);
            if ledger == "shares" {
                quantity(&trades[1], -5. / 12.);
            }
            if n == 1 {
                at(&trades[2], 3, A, Sell, 120., "rebalance_exit");
                at(&trades[3], 3, B, Buy, 100., "entry_rank");
            }
        }
        let mut body = f.run_body(
            json!({
                "select":{"type":"rank","long":{"type":"top_n","n":1}},
                "sizing":{"type":"equal"},
                "budget":{"max_position_weight":0.5},
                "rebalance_config":{"schedule":{"type":"every_n_bars","n":5},"drift_trigger":0.02}
            }),
            ledger,
        );
        rank(&mut body);
        let trades = f.trades(body).await;
        assert_eq!(trades.len(), 3, "{trades:?}");
        at(&trades[0], 1, A, Buy, 100., "entry_rank");
        at(&trades[1], 2, A, Sell, 120., "rebalance_exit");
        at(&trades[2], 2, B, Buy, 100., "entry_rank");
    }
}

#[tokio::test]
async fn rank_short_entries_and_reversals_and_legacy_reasons_are_distinct() {
    use TradeSide::{Buy, Sell};

    let f = Fixture::new(&[
        [Bar::at(100., 2.), Bar::at(100., 1.)],
        [Bar::at(100., 1.), Bar::at(100., 2.)],
        [Bar::at(100., 1.), Bar::at(100., 2.)],
    ]);
    for ledger in ["shares", "weights"] {
        let mut body = f.run_body(json!({
            "select":{"type":"rank","long":{"type":"top_n","n":1},"short":{"type":"top_n","n":1}},
            "sizing":{"type":"equal"}
        }), ledger);
        rank(&mut body);
        let trades = f.trades(body).await;
        assert_eq!(trades.len(), 4, "{trades:?}");
        for (trade, (bar, symbol, side, after, shares)) in trades.iter().zip([
            (1, A, Buy, 0.5, 5.),
            (1, B, Sell, -0.5, -5.),
            (2, A, Sell, -0.5, -10.),
            (2, B, Buy, 0.5, 10.),
        ]) {
            at(trade, bar, symbol, side, 100., "entry_rank");
            assert_eq!(trade.weight_after, after);
            if ledger == "shares" {
                quantity(trade, shares);
            }
        }
    }

    for (version, ledger) in [(None, "weights"), (Some(1), "weights"), (Some(1), "shares")] {
        let mut body = f.run_body(
            json!({
                "direction":"long_only","selection":{"type":"top_n","n":1},
                "weighting":"equal","rebalance":"daily","max_position_weight":1.0
            }),
            ledger,
        );
        let strategy = body["strategy"].as_object_mut().unwrap();
        strategy.remove("spec_version");
        if let Some(version) = version {
            strategy.insert("spec_version".into(), json!(version));
        }
        rank(&mut body);
        let trades = f.trades(body).await;
        assert_eq!(trades.len(), 3);
        at(
            &trades[0],
            1,
            A,
            Buy,
            100.,
            "rank=1/2, score=2.000, rank=2.00",
        );
        at(
            &trades[1],
            2,
            A,
            Sell,
            100.,
            "rank=2/2, score=1.000, rank=1.00",
        );
        at(
            &trades[2],
            2,
            B,
            Buy,
            100.,
            "rank=1/2, score=2.000, rank=2.00",
        );
    }
}

#[tokio::test]
async fn fixed_budget_and_overlay_zero_choose_the_first_minimum_in_both_ledgers() {
    use TradeSide::{Buy, Sell};

    let quiet = Bar::at(100., 1.);
    let f = Fixture::new(&[
        [quiet],
        [Bar {
            high: 125.,
            close: 125.,
            ..quiet
        }],
        [Bar::at(125., 1.)],
        [Bar::at(125., 1.)],
        [Bar::at(125., 1.)],
        [Bar::at(125., 1.)],
    ]);
    for ledger in ["shares", "weights"] {
        let body = f.run_body(
            json!({
                "sizing":{"type":"fixed","weights":{"US:A":0.4}},
                "overlay":[
                    {"symbol":A,"when":"tag == 2","exposure":0.75},
                    {"symbol":A,"when":"tag == 2","exposure":0.0},
                    {"symbol":A,"when":"tag == 2","exposure":0.0}
                ]
            }),
            ledger,
        );
        let trades = f.trades(body).await;
        assert_eq!(trades.len(), 4, "{trades:?}");
        at(&trades[0], 1, A, Buy, 100., "entry_rank");
        at(&trades[1], 2, A, Sell, 125., "budget");
        at(&trades[2], 3, A, Sell, 125., "overlay:1");
        at(&trades[3], 4, A, Buy, 125., "overlay");
        for (trade, weight) in trades.iter().zip([0.4, 0.4, 0., 0.4]) {
            assert!((trade.weight_after - weight).abs() < 1e-12);
        }
        if ledger == "shares" {
            quantity(&trades[1], -0.48);
            quantity(&trades[2], -3.52);
            quantity(&trades[3], 3.52);
        }
    }
}

#[tokio::test]
async fn conditional_select_orders_settle_at_their_prices_and_keep_exit_remainders() {
    use TradeSide::{Buy, Sell};

    let quiet = Bar::at(100., 1.);
    let f = Fixture::new(&[
        [quiet],
        [Bar {
            high: 110.,
            low: 90.,
            ..quiet
        }],
        [Bar {
            high: 110.,
            low: 90.,
            volume: 1.,
            ..quiet
        }],
        [quiet],
        [quiet],
    ]);
    for (entry, entry_price, exit, exit_price) in
        [("stop", 105., "limit", 106.), ("limit", 95., "stop", 94.)]
    {
        let mut body = f.run_body(json!({
            "select":{
                "type":"rule",
                "entry_long":{"when":"tag == 0","order":{"type":entry,"price":entry_price.to_string()}},
                "exit_long":{"when":"tag == 1","order":{"type":exit,"price":exit_price.to_string(),"tif":"gtc"}}
            },
            "sizing":{"type":"fixed","weights":{"US:A":0.4}},
            "overlay":[{"symbol":A,"when":"tag == 2","exposure":0.0}]
        }), "shares");
        body["strategy"]["execution_overrides"]["max_participation"] = json!(1.0);
        let trades = f.trades(body).await;
        assert_eq!(trades.len(), 3, "{trades:?}");
        for (trade, (bar, side, price, reason, qty, partial)) in trades.iter().zip([
            (1, Buy, entry_price, entry, 4., None),
            (2, Sell, exit_price, exit, -1., Some(true)),
            (3, Sell, 100., exit, -3., None),
        ]) {
            at(trade, bar, A, side, price, reason);
            quantity(trade, qty);
            assert_eq!(trade.partial, partial);
        }
        assert_eq!(trades[2].weight_after, 0.);
    }
}

#[tokio::test]
async fn lifecycle_indices_survive_budget_scaling_partial_fills_and_cooldown() {
    use TradeSide::{Buy, Sell};

    let quiet = Bar::at(100., 1.);
    let mut bars = [[quiet]; 11];
    bars[2][0].volume = 1.;
    bars[5][0] = Bar {
        high: 110.,
        low: 85.,
        volume: 1.,
        ..quiet
    };
    let f = Fixture::new(&bars);
    let mut body = f.run_body(json!({
        "select":{
            "type":"rule","entry_long":{"when":"tag == 0 or tag >= 5"},
            "exit_long":{"when":"tag == 4","order":{"type":"limit","price":"105"}}
        },
        "sizing":{"type":"fixed","weights":{"US:A":0.4}},
        "budget":{"gross_max":0.65},
        "scale":[
            {"when":"false","action":{"type":"add_units","units":1,"max_units":2}},
            {"when":"tag == 1","once":true,"action":{"type":"add_units","units":2,"max_units":3}},
            {"when":"tag == 3","action":{"type":"reduce","fraction":0.5}}
        ],
        "exit":[
            {"type":"signal","when":"false","action":{"type":"close"}},
            {"type":"order","when":"tag == 4","order":{"type":"stop","price":"90","tif":"gtc"},
             "action":{"type":"close"},"cooldown":{"type":"bars","n":2}}
        ]
    }), "shares");
    body["strategy"]["execution_overrides"]["max_participation"] = json!(1.0);
    let trades = f.trades(body).await;
    assert_eq!(trades.len(), 7, "{trades:?}");
    for (trade, (bar, side, price, reason, qty, partial)) in trades.iter().zip([
        (1, Buy, 100., "entry_rule", 4., None),
        (2, Buy, 100., "scale_add:1", 1., Some(true)),
        (3, Buy, 100., "scale_add:1", 1.5, None),
        (4, Sell, 100., "scale_reduce:2", -3.25, None),
        (5, Sell, 90., "stop:1", -1., Some(true)),
        (6, Sell, 100., "stop:1", -2.25, None),
        (10, Buy, 100., "entry_rule", 3.96, None),
    ]) {
        at(trade, bar, A, side, price, reason);
        quantity(trade, qty);
        assert_eq!(trade.partial, partial);
    }
}

#[tokio::test]
async fn indexed_exit_order_kinds_and_market_select_exit_are_distinct() {
    use TradeSide::{Buy, Sell};

    let quiet = Bar::at(100., 1.);
    let f = Fixture::new(&[
        [quiet],
        [quiet],
        [Bar {
            high: 110.,
            low: 90.,
            ..quiet
        }],
        [quiet],
    ]);
    for (rule, kind, price, reason) in [
        ("signal", "market", 100., "rule_exit:1"),
        ("signal", "stop", 95., "stop:1"),
        ("signal", "limit", 105., "limit:1"),
        ("order", "limit", 105., "limit:1"),
        ("select", "market", 100., "rule_exit"),
    ] {
        let mut portfolio = json!({
            "select":{"type":"rule","entry_long":{"when":"tag == 0"}},
            "sizing":{"type":"fixed","weights":{"US:A":0.4}}
        });
        if rule == "select" {
            portfolio["select"]["exit_long"] = json!({"when":"tag == 1"});
        } else {
            let order = if kind == "market" {
                json!({"type":kind})
            } else {
                json!({"type":kind,"price":price.to_string()})
            };
            portfolio["exit"] = json!([
                {"type":"signal","when":"false","action":{"type":"close"}},
                {"type":rule,"when":"tag == 1","order":order,"action":{"type":"close"}}
            ]);
        }
        let trades = f.trades(f.run_body(portfolio, "shares")).await;
        assert_eq!(trades.len(), 2, "{trades:?}");
        at(&trades[0], 1, A, Buy, 100., "entry_rule");
        at(&trades[1], 2, A, Sell, price, reason);
        quantity(&trades[1], -4.);
    }
}

#[tokio::test]
async fn fixed_remainders_keep_entry_source_and_margin_liquidation_has_its_own_code() {
    use TradeSide::{Buy, Sell};

    let quiet = Bar::at(100., 1.);
    let f = Fixture::new(&[
        [quiet],
        [Bar {
            volume: 2.,
            ..quiet
        }],
        [quiet],
        [quiet],
    ]);
    let mut body = f.run_body(
        json!({
            "sizing":{"type":"fixed","weights":{"US:A":0.4}},
            "rebalance_config":{"schedule":{"type":"every_n_bars","n":10}}
        }),
        "shares",
    );
    body["strategy"]["execution_overrides"]["max_participation"] = json!(1.0);
    let trades = f.trades(body).await;
    assert_eq!(trades.len(), 2);
    for (trade, bar) in trades.iter().zip([1, 2]) {
        at(trade, bar, A, Buy, 100., "entry_rank");
        quantity(trade, 2.);
    }
    assert_eq!(trades[0].partial, Some(true));
    assert_eq!(trades[1].partial, None);

    let f = Fixture::new(&[
        [quiet],
        [Bar {
            low: 55.,
            close: 55.,
            ..quiet
        }],
        [Bar::at(60., 1.)],
        [Bar::at(60., 1.)],
    ]);
    let body = f.run_body(
        json!({
            "sizing":{"type":"fixed","weights":{"US:A":1.8}},
            "budget":{"gross_max":2.0},
            "rebalance_config":{"schedule":{"type":"every_n_bars","n":10}}
        }),
        "shares",
    );
    let trades = f.trades(body).await;
    assert_eq!(trades.len(), 2, "{trades:?}");
    at(&trades[0], 1, A, Buy, 100., "entry_rank");
    quantity(&trades[0], 18.);
    at(&trades[1], 2, A, Sell, 60., "liquidation");
    quantity(&trades[1], 190. / 27.5 - 18.);
}
