#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::{Datelike, Days, NaiveDate};
use qb_data::{SourceEntry, UniverseSel, sources::FactorPanel};
use qb_schema::{
    BacktestRunSummary, ChartBundle, FactorEvaluation, FactorSpec, Timeframe, TradeRecord,
    TradeSide,
};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap, convert::Infallible, fs, future::poll_fn, os::unix::fs::PermissionsExt,
    path::PathBuf, sync::Arc,
};

const UNIVERSE: &str = "us";
const MEMBERS: [&str; 5] = ["US:A", "US:B", "US:C", "US:D", "US:E"];
const SYMBOLS: [&str; 6] = ["US:A", "US:B", "US:C", "US:D", "US:E", "US:SPY"];
const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];
const START: &str = "2024-03-11";
const END: &str = "2024-04-05";
const HOLIDAY: &str = "2024-03-29";
const FUTURE: &str = "2024-03-25";

fn date(label: &str) -> NaiveDate {
    NaiveDate::parse_from_str(label, "%Y-%m-%d").unwrap()
}

fn price(day: NaiveDate, symbol: &str, second_bar: bool) -> f64 {
    let s = SYMBOLS
        .iter()
        .position(|&candidate| candidate == symbol)
        .unwrap();
    let intraday = if second_bar { 0.5 } else { 0.0 };
    100.0 + 40.0 * s as f64 + (day - date("2018-01-01")).num_days() as f64 + intraday
}

fn bars(
    timeframe: Timeframe,
    [start, end]: [&str; 2],
    symbols: &[&str],
    perturb: bool,
) -> RecordBatch {
    let last = date(end);
    let sessions = date(start)
        .iter_days()
        .take_while(|day| *day <= last)
        .filter(|day| day.weekday().number_from_monday() <= 5 && *day != date(HOLIDAY));
    let h4 = timeframe == Timeframe::H4;
    let rows: Vec<_> = sessions
        .flat_map(|day| {
            (0..if h4 { 2 } else { 1 })
                .flat_map(move |bar| symbols.iter().map(move |&symbol| (day, bar, symbol)))
        })
        .collect();
    let times: ArrayRef = if h4 {
        // These fixture dates are in U.S. daylight time. NYSE anchors are 13:30 and 17:30 UTC.
        Arc::new(
            TimestampMillisecondArray::from_iter_values(rows.iter().map(|(day, bar, _)| {
                day.and_hms_opt(13 + 4 * bar, 30, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis()
            }))
            .with_timezone("UTC"),
        )
    } else {
        let epoch = date("1970-01-01");
        Arc::new(Date32Array::from_iter_values(
            rows.iter()
                .map(|(day, _, _)| (*day - epoch).num_days() as i32),
        ))
    };
    let mut fields = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", times.data_type().clone(), false),
    ];
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
        times,
    ];
    for field in FIELDS {
        fields.push(Field::new(field, DataType::Float64, false));
        columns.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
            |&(day, bar, symbol)| {
                let close = price(day, symbol, bar == 1)
                    * if perturb && day >= date(FUTURE) {
                        10.0
                    } else {
                        1.0
                    };
                match field {
                    "open" => close - 0.25,
                    "high" => close + 0.5,
                    "low" => close - 0.5,
                    "volume" => 1_000_000.0,
                    _ => close,
                }
            },
        ))));
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
}

struct Fixture {
    root: PathBuf,
    state: Arc<EngineState>,
    app: Router,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-tf-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'TF test'\ndefault_universe = 'us'\n",
        )
        .unwrap();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!("[universes.us]\nmarket = 'US'\ntype = 'static'\nsymbols = {MEMBERS:?}\n"),
        )
        .unwrap();
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        let app = build_router(state.clone());
        Self { root, state, app }
    }

    fn add_source(&self, id: &str, timeframe: Timeframe, start: &str, perturb: bool) {
        self.add_source_with_ranges(id, timeframe, start, perturb, &[]);
    }

    fn add_source_with_ranges(
        &self,
        id: &str,
        timeframe: Timeframe,
        start: &str,
        perturb: bool,
        ranges: &[[&str; 2]],
    ) {
        let dir = self.root.join(id);
        fs::create_dir(&dir).unwrap();
        let adapter = dir.join("adapter");
        fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            case "$request" in
                *'"fields":["close"]'*) selection=pool_ref ;;
                *'"symbols":["US:A","US:B","US:C","US:D","US:E","US:SPY"]'*) selection=pool_ref ;;
                *'"symbols":["US:A","US:B","US:C","US:D","US:E"]'*) selection=pool ;;
                *'"symbols":["US:A","US:SPY"]'*) selection=single_ref ;;
                *'"symbols":["US:A"]'*) selection=single ;;
                *) printf '%s\n' '{"ok":false,"error":"unexpected fixture symbol request"}'; continue ;;
            esac
            start=$(printf '%s\n' "$request" | sed -n 's/.*"start":"\([^"]*\)".*/\1/p')
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            file="$3/$selection-$start-$end.arrow"
            if [ ! -f "$file" ]; then file="$3/$selection.arrow"; fi
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$file"
            ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let description = json!({"ok": true, "result": {
            "market": "US", "frequency": timeframe, "timezone": "America/New_York",
            "currency": "USD", "adjustment": "raw", "fields": FIELDS, "natural_order": "by_time"
        }});
        let instruments = json!({"ok": true, "result": SYMBOLS.map(|symbol| json!({"symbol": symbol, "start": start, "end": END}))});
        fs::write(dir.join("description.json"), format!("{description}\n")).unwrap();
        fs::write(dir.join("instruments.json"), format!("{instruments}\n")).unwrap();
        for (selection, symbols) in [
            ("pool_ref", SYMBOLS.as_slice()),
            ("pool", MEMBERS.as_slice()),
            ("single_ref", ["US:A", "US:SPY"].as_slice()),
            ("single", ["US:A"].as_slice()),
        ] {
            for range in std::iter::once(None).chain(ranges.iter().copied().map(Some)) {
                let (window, name) = match range {
                    Some([lower, upper]) => (
                        [lower.max(start), upper.min(END)],
                        format!("{selection}-{lower}-{upper}"),
                    ),
                    None => ([start, END], selection.into()),
                };
                let batch = bars(timeframe, window, symbols, perturb);
                let file = fs::File::create(dir.join(format!("{name}.arrow"))).unwrap();
                let mut writer = StreamWriter::try_new(file, &batch.schema()).unwrap();
                writer.write(&batch).unwrap();
                writer.finish().unwrap();
            }
        }
        self.state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    id.into(),
                    SourceEntry {
                        name: id.into(),
                        market: "US".into(),
                        frequency: timeframe.to_string(),
                        timezone: "America/New_York".into(),
                        currency: "USD".into(),
                        adjustment: "raw".into(),
                        path: dir.to_str().unwrap().into(),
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
    }

    async fn request(&self, path: &str, payload: Option<Value>, expected: StatusCode) -> Value {
        let request = match payload {
            Some(payload) => Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string())),
            None => Request::get(path).body(Body::empty()),
        }
        .unwrap();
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

    async fn register(&self, id: &str, expression: &str) -> FactorSpec {
        serde_json::from_value(
            self.request(
                "/api/v1/factors",
                Some(json!({
                    "id": id, "name": id, "source": {"type": "dsl", "expression": expression},
                })),
                StatusCode::CREATED,
            )
            .await,
        )
        .unwrap()
    }

    async fn chart(&self, factor: &str, source: &str) -> ChartBundle {
        serde_json::from_value(
            self.request(
                &format!("/api/v1/chart/US:A?source={source}&factor_id={factor}"),
                None,
                StatusCode::OK,
            )
            .await,
        )
        .unwrap()
    }

    fn panel(
        &self,
        source: &str,
        window: Option<[&str; 2]>,
        timeframe: Timeframe,
        extras: &[String],
    ) -> FactorPanel {
        let (start, end) = window.map_or((None, None), |[s, e]| (Some(s), Some(e)));
        self.state
            .data
            .factor_panel_at(
                source,
                &UniverseSel::Registered(UNIVERSE.into()),
                start,
                end,
                extras,
                &[],
                Some(timeframe),
            )
            .unwrap()
    }

    fn cached(
        &self,
        panel: &FactorPanel,
        coarse: &[(Timeframe, &FactorPanel)],
        factor: &FactorSpec,
    ) -> Arc<Vec<f64>> {
        self.state
            .data
            .factor_cache()
            .get_or_compute_with_coarse(panel, coarse, &factor.source, None, || {
                panic!(
                    "HTTP request did not cache {} against these panel builds",
                    factor.id
                )
            })
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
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

fn points(chart: &ChartBundle, warmup_bars: usize) -> BTreeMap<&str, f64> {
    assert_eq!(chart.sub_series.len(), 1);
    let points = &chart.sub_series[0].points;
    assert_eq!(points.len(), chart.candles.len());
    assert_eq!(points.iter().filter(|point| point.value.is_none()).count(), warmup_bars);
    points.iter()
        .filter_map(|point| point.value.map(|value| (point.date.as_str(), value)))
        .collect()
}

fn backtest(source: &str, signal: &str, window: [&str; 2], filters: &[&str]) -> Value {
    json!({
        "source_id": source, "universe_id": UNIVERSE, "benchmark": "US:A",
        "window": {"in_sample": window},
        "strategy": {
            "id": "tf", "name": "TF", "signals": [{"factor_id": signal, "weight": 1.0}],
            "portfolio": {"direction": "long_only", "weighting": "equal", "rebalance": "daily",
                          "selection": {"type": "top_n", "n": 1}, "filters": filters}
        }
    })
}

#[tokio::test]
async fn weekly_close_first_appears_when_the_week_finishes() {
    let fixture = Fixture::new();
    fixture.add_source("daily", Timeframe::D1, START, false);
    let factor = fixture.register("weekly", "tf('1w', close)").await;
    assert!(factor.requires.is_empty());
    let chart = fixture.chart("weekly", "daily").await;
    let series = points(&chart, 4);
    assert!(!series.contains_key("2024-03-13"));
    assert_eq!(
        series["2024-03-20"],
        price(date("2024-03-15"), "US:A", false)
    );
    assert_eq!(
        series["2024-03-22"],
        price(date("2024-03-22"), "US:A", false)
    );
}

#[tokio::test]
async fn daily_close_is_visible_at_the_end_of_the_second_us_four_hour_bar() {
    let fixture = Fixture::new();
    fixture.add_source("four_hour", Timeframe::H4, START, false);
    fixture.register("daily", "tf('1d', close)").await;
    let chart = fixture.chart("daily", "four_hour").await;
    let series = points(&chart, 1);
    assert_eq!(
        series["2024-03-26T13:30:00Z"],
        price(date("2024-03-25"), "US:A", true)
    );
    assert_eq!(
        series["2024-03-26T17:30:00Z"],
        price(date("2024-03-26"), "US:A", true)
    );
}

#[tokio::test]
async fn a_week_with_a_friday_holiday_uses_thursday_close_when_followed_by_later_data() {
    let fixture = Fixture::new();
    fixture.add_source("daily", Timeframe::D1, START, false);
    fixture.register("weekly", "tf('1w', close)").await;
    let chart = fixture.chart("weekly", "daily").await;
    let series = points(&chart, 4);
    assert_eq!(
        series["2024-03-27"],
        price(date("2024-03-22"), "US:A", false)
    );
    assert_eq!(
        series["2024-03-28"],
        price(date("2024-03-28"), "US:A", false)
    );
    assert!(!series.contains_key(HOLIDAY));
    assert!(series.contains_key("2024-04-01"));

    let weekly = fixture.panel("daily", None, Timeframe::W1, &[]);
    let daily = fixture.panel("daily", None, Timeframe::D1, &[]);
    assert_eq!(
        weekly.bar_ends[weekly.bar_index_for_label("2024-03-25").unwrap()],
        daily.bar_ends[daily.bar_index_for_label("2024-03-28").unwrap()]
    );
}

#[tokio::test]
async fn a_wednesday_cutoff_drops_the_incomplete_week_and_caches_the_previous_close() {
    let fixture = Fixture::new();
    let end = "2024-03-27";
    let main = ["2023-02-19", end];
    let coarse = ["2018-12-03", end];
    fixture.add_source_with_ranges("daily", Timeframe::D1, START, false, &[main, coarse]);
    let factor = fixture.register("weekly", "tf('1w', close)").await;
    let request =
        json!({"source_id":"daily", "window":["2024-03-25", end], "forward_days":1, "quantiles":2});
    let response = fixture
        .request(
            "/api/v1/factors/weekly/evaluate",
            Some(request.clone()),
            StatusCode::OK,
        )
        .await;
    let result: FactorEvaluation = serde_json::from_value(response.clone()).unwrap();
    assert_eq!(result.ic_series[0].date, "2024-03-25");

    // Use the actual cached result from the endpoint, including its final bar which IC cannot score.
    let daily = fixture.panel("daily", Some(main), Timeframe::D1, &[]);
    let weekly = fixture.panel("daily", Some(coarse), Timeframe::W1, &[]);
    assert_eq!(weekly.bar_label(weekly.n_dates() - 1), "2024-03-18");
    assert_eq!(daily.bar_label(daily.n_dates() - 1), end);
    let cell = daily.idx(daily.n_dates() - 1, daily.resolve_symbol("US:A").unwrap());
    let key = [(Timeframe::W1, &weekly)];
    let matrix = fixture.cached(&daily, &key, &factor);
    assert_eq!(matrix[cell], price(date("2024-03-22"), "US:A", false));
    let again = fixture
        .request(
            "/api/v1/factors/weekly/evaluate",
            Some(request),
            StatusCode::OK,
        )
        .await;
    assert_eq!(response, again);
    assert!(Arc::ptr_eq(&matrix, &fixture.cached(&daily, &key, &factor)));

    let mut changed = (*weekly).clone();
    changed.close.iter_mut().for_each(|price| *price *= 10.0);
    let cache = fixture.state.data.factor_cache();
    let rebuilt = cache.snapshot(Arc::new(changed));
    let recalculated = qb_factor::compute_factor_cached_with_coarse(
        cache,
        &daily,
        &[(Timeframe::W1, &rebuilt)],
        &factor,
        &fixture.root,
    )
    .unwrap();
    assert_eq!(recalculated[cell], matrix[cell] * 10.0);
    assert!(!Arc::ptr_eq(&matrix, &recalculated));
}

#[tokio::test]
async fn future_daily_and_weekly_prices_cannot_change_any_earlier_tf_value() {
    let fixture = Fixture::new();
    fixture.add_source("original", Timeframe::H4, START, false);
    fixture.add_source("perturbed", Timeframe::H4, START, true);
    for (factor, timeframe, changed_bar) in [
        ("daily", "1d", "2024-03-25T17:30:00Z"),
        ("weekly", "1w", "2024-03-28T17:30:00Z"),
    ] {
        fixture
            .register(factor, &format!("tf('{timeframe}', close)"))
            .await;
        let original = fixture.chart(factor, "original").await;
        let perturbed = fixture.chart(factor, "perturbed").await;
        let warmup_bars = if factor == "daily" { 1 } else { 9 };
        let before = points(&original, warmup_bars);
        let after = points(&perturbed, warmup_bars);
        let earlier_bars: Vec<_> = original
            .candles
            .iter()
            .map(|bar| bar.time.as_str())
            .filter(|time| *time < FUTURE)
            .collect();
        assert_eq!(earlier_bars.len(), 20);
        assert_eq!(
            earlier_bars
                .iter()
                .filter(|&&time| before.contains_key(time))
                .count(),
            if factor == "daily" { 19 } else { 11 },
        );
        for time in earlier_bars {
            assert_eq!(
                before.get(time).map(|v| v.to_bits()),
                after.get(time).map(|v| v.to_bits()),
                "{factor} at {time}"
            );
        }
        assert_eq!(
            after[changed_bar].to_bits(),
            (before[changed_bar] * 10.0).to_bits()
        );
        assert_ne!(after[changed_bar].to_bits(), before[changed_bar].to_bits());
    }
}

#[tokio::test]
async fn short_requests_have_warm_weekly_values_on_the_first_bar() {
    let fixture = Fixture::new();
    let start = "2024-04-01";
    let main_start = date(start)
        .checked_sub_days(Days::new(400))
        .unwrap()
        .to_string();
    let coarse_start = date(start)
        .checked_sub_days(Days::new(1939))
        .unwrap()
        .to_string();
    let main = [main_start.as_str(), END];
    let coarse = [coarse_start.as_str(), END];
    fixture.add_source_with_ranges(
        "history",
        Timeframe::D1,
        "2018-01-01",
        false,
        &[main, coarse],
    );
    let mean = fixture
        .register("weekly_mean", "tf('1w', ts_mean(close, 20))")
        .await;
    let long_mean = fixture
        .register("weekly_long_mean", "tf('1w', ts_mean(close, 100))")
        .await;
    fixture
        .request(
            "/api/v1/factors/weekly_mean/evaluate",
            Some(json!({
                "source_id":"history", "window":[start, END], "forward_days":1, "quantiles":2,
            })),
            StatusCode::OK,
        )
        .await;
    let corr = fixture
        .request(
            "/api/v1/factors/correlation",
            Some(json!({
                "source_id":"history", "window":[start, END], "forward_days":1,
                "factor_ids":["weekly_mean", "weekly_long_mean"],
            })),
            StatusCode::OK,
        )
        .await;
    assert!(corr["sample_dates"].as_u64().unwrap() > 0);

    let daily = fixture.panel("history", Some(main), Timeframe::D1, &[]);
    let weekly = fixture.panel("history", Some(coarse), Timeframe::W1, &[]);
    let coarse_index = weekly.bar_index_for_label("2024-03-25").unwrap();
    let first = daily.bar_index_for_label(start).unwrap();
    for (factor, lookback) in [(&mean, 20), (&long_mean, 100)] {
        let matrix = fixture.cached(&daily, &[(Timeframe::W1, &weekly)], factor);
        for s in 0..daily.n_symbols() {
            let expected = (coarse_index + 1 - lookback..=coarse_index)
                .map(|t| weekly.close[weekly.idx(t, s)])
                .sum::<f64>()
                / lookback as f64;
            let actual = matrix[daily.idx(first, s)];
            assert!(
                actual.is_finite() && (actual - expected).abs() < 1e-10,
                "{factor:?}: {actual} vs {expected}"
            );
        }
    }
}

#[tokio::test]
async fn illegal_tf_returns_bad_request_and_writes_no_run() {
    let fixture = Fixture::new();
    fixture.add_source("daily", Timeframe::D1, START, false);
    let invalid = "tf('4h', close)";
    fixture.register("invalid_tf", invalid).await;
    fixture.register("valid_tf", "tf('1w', close)").await;
    let evaluation = fixture
        .request(
            "/api/v1/factors/invalid_tf/evaluate",
            Some(json!({"source_id":"daily"})),
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(
        evaluation["error"]
            .as_str()
            .unwrap()
            .contains("strictly coarser")
    );
    for (signal, filters) in [("invalid_tf", vec![]), ("valid_tf", vec![invalid])] {
        let mut request = backtest("daily", signal, [START, "2024-03-22"], &filters);
        request["window"]["out_of_sample"] = json!(["2024-03-25", END]);
        let run = fixture
            .request("/api/v1/runs", Some(request), StatusCode::BAD_REQUEST)
            .await;
        assert!(run["error"].as_str().unwrap().contains("strictly coarser"));
    }
    assert_eq!(
        fixture.request("/api/v1/runs", None, StatusCode::OK).await,
        json!([])
    );
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    let mut request = backtest("daily", "valid_tf", [START, "2024-03-22"], &[]);
    request["window"]["out_of_sample"] = json!(["2024-03-25", END]);
    let valid: BacktestRunSummary = serde_json::from_value(
        fixture
            .request("/api/v1/runs", Some(request), StatusCode::CREATED)
            .await,
    )
    .unwrap();
    assert_eq!(valid.snooping_guard.oos_access_count, 1);
}

#[tokio::test]
async fn nested_tf_ref_and_filters_drive_trades_without_adding_spy_to_the_pool() {
    let fixture = Fixture::new();
    fixture.add_source("four_hour", Timeframe::H4, START, false);
    let factor = fixture
        .register("nested", "tf('1d', tf('1w', close + ref('US:SPY', close)))")
        .await;
    assert!(factor.requires.is_empty());
    let chart = fixture.chart("nested", "four_hour").await;
    let series = points(&chart, 9);
    let friday = date("2024-03-22");
    assert_eq!(
        series["2024-03-26T13:30:00Z"],
        price(friday, "US:A", true) + price(friday, "US:SPY", true)
    );

    let window = ["2024-03-25", END];
    let filter = "tf('1w', close < ref('US:SPY', close) - 55)";
    for (filters, winner) in [(vec![], "US:E"), (vec![filter], "US:D")] {
        let result = fixture
            .request(
                "/api/v1/runs",
                Some(backtest("four_hour", "nested", window, &filters)),
                StatusCode::CREATED,
            )
            .await;
        let summary: BacktestRunSummary = serde_json::from_value(result).unwrap();
        assert_eq!(summary.timeframe, Some(Timeframe::H4));
        assert_eq!(summary.spec.portfolio.filters, filters);
        assert!(
            fixture
                .state
                .store
                .get_run(&summary.run_id)
                .unwrap()
                .is_some()
        );
        let trades: Vec<TradeRecord> = serde_json::from_value(
            fixture
                .request(
                    &format!("/api/v1/runs/{}/trades", summary.run_id),
                    None,
                    StatusCode::OK,
                )
                .await,
        )
        .unwrap();
        assert!(!trades.is_empty());
        assert!(trades.iter().all(|trade| trade.symbol == winner));
        assert!(matches!(trades[0].side, TradeSide::Buy));
    }

    let panel_start = date(window[0])
        .checked_sub_days(Days::new(400))
        .unwrap()
        .to_string();
    let daily_start = date(window[0])
        .checked_sub_days(Days::new(800))
        .unwrap()
        .to_string();
    let weekly_start = date(window[0])
        .checked_sub_days(Days::new(3877))
        .unwrap()
        .to_string();
    let h4 = fixture.panel(
        "four_hour",
        Some([&panel_start, END]),
        Timeframe::H4,
        &["US:A".into()],
    );
    let daily = fixture.panel("four_hour", Some([&daily_start, END]), Timeframe::D1, &[]);
    let weekly = fixture.panel(
        "four_hour",
        Some([&weekly_start, END]),
        Timeframe::W1,
        &["US:SPY".into()],
    );
    assert_eq!(h4.symbols, MEMBERS);
    assert_eq!(daily.symbols, MEMBERS);
    let spy = weekly.resolve_symbol("US:SPY").unwrap();
    assert!((0..weekly.n_dates()).all(|t| !weekly.is_member(t, spy)));
    let matrix = fixture.cached(
        &h4,
        &[(Timeframe::D1, &daily), (Timeframe::W1, &weekly)],
        &factor,
    );
    let t = h4.bar_index_for_label("2024-03-26T13:30:00Z").unwrap();
    assert_eq!(
        matrix[h4.idx(t, h4.resolve_symbol("US:A").unwrap())],
        series["2024-03-26T13:30:00Z"]
    );
}
