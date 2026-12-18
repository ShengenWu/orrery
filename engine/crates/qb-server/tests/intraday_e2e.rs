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
use chrono::{Datelike, NaiveDate};
use qb_data::{SourceEntry, Timeframe, UniverseSel, sources::FactorPanel};
use qb_schema::{BacktestRunSummary, ChartBundle, FactorSpec, TradeRecord};
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};
use std::{
    fs,
    future::poll_fn,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use tokio::sync::Mutex;
use tracing::{
    Event, Id, Metadata, Subscriber,
    field::{Field as TraceField, Visit},
    span::{Attributes, Record},
};

const FIELDS: [&str; 5] = ["open", "high", "low", "close", "volume"];
const START: &str = "2024-04-01";
const END: &str = "2024-06-10";
const HOLIDAY: &str = "2024-05-27";
const LIMIT_ERROR: &str = "单块盘中数据估算内存超出上限，请缩小 universe 或时间窗";
// Separate test fixtures publish their main-panel reads to the same process's disk cache.
static CACHE_TESTS: Mutex<()> = Mutex::const_new(());

fn date(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

fn trading_days() -> Vec<NaiveDate> {
    date(START)
        .iter_days()
        .take_while(|d| *d <= date(END))
        .filter(|d| d.weekday().number_from_monday() <= 5 && *d != date(HOLIDAY))
        .collect()
}

fn price(day: NaiveDate, symbol: &str, slot: i32) -> f64 {
    let offset = match symbol.split_once(':').unwrap().1 {
        "A" => 0.0,
        "B" => 40.0,
        "C" => 80.0,
        "D" => 120.0,
        "E" => 160.0,
        "0REF" => 60.0,
        _ => unreachable!(),
    };
    let day = (day - date(START)).num_days() as f64;
    100.0 + offset + day * (0.17 + offset / 1000.0) + f64::from(slot) / 8.0 * (1.0 + offset / 128.0)
}

fn slots(market: &str) -> &'static [i32] {
    if market == "CRYPTO" {
        &[0, 1, 47, 48, 49, 287]
    } else {
        &[0, 1, 46, 47, 48, 49, 77, 78]
    }
}

#[derive(Clone, Copy)]
enum Dividends {
    None,
    All,
    ReferenceOnly,
}

fn daily_batch(
    market: &str,
    frequency: &str,
    day: NaiveDate,
    symbols: &[String],
    dividends: Dividends,
) -> RecordBatch {
    let daily = frequency == "1d";
    let slots = if daily { &[0][..] } else { slots(market) };
    let slots = if matches!(dividends, Dividends::None) || market != "US" {
        slots
    } else {
        &slots[..slots.len() - 1] // Keep only regular-session bars in the dividend fixtures.
    };
    let rows: Vec<_> = slots
        .iter()
        .flat_map(|&slot| {
            symbols
                .iter()
                .filter(move |symbol| {
                    // Sparse coverage for C within a complete market day.
                    daily || day != date(START) || !symbol.ends_with(":C") || slot == 0
                })
                .map(move |symbol| (slot, symbol))
        })
        .collect();
    let ts: ArrayRef = if daily {
        Arc::new(Date32Array::from(vec![
            (day - date("1970-01-01")).num_days()
                as i32;
            rows.len()
        ]))
    } else {
        let open = if market == "CRYPTO" { 0 } else { 13 * 60 + 30 };
        let midnight = day
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        Arc::new(
            TimestampMillisecondArray::from_iter_values(
                rows.iter()
                    .map(|(slot, _)| midnight + i64::from(open + slot * 5) * 60_000),
            )
            .with_timezone("UTC"),
        )
    };
    let mut schema = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", ts.data_type().clone(), false),
    ];
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|(_, symbol)| symbol.as_str()),
        )),
        ts,
    ];
    for field in FIELDS {
        schema.push(Field::new(field, DataType::Float64, false));
        columns.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
            |&(slot, symbol)| {
                let close = match dividends {
                    Dividends::None => price(day, symbol, slot),
                    _ => {
                        // Each day's entire price move occurs at the first fine bar.
                        let base = price(date(START), symbol, 0);
                        if day == date(START) {
                            base
                        } else {
                            base + 10.0
                                + (base - 100.0) / 40.0 * (day - date(START)).num_days() as f64
                        }
                    }
                };
                match field {
                    "high" => close + 1.0,
                    "low" => close - 1.0,
                    "volume" => 1000.0,
                    _ => close,
                }
            },
        ))));
    }
    if !matches!(dividends, Dividends::None) {
        schema.push(Field::new("dividend", DataType::Float64, false));
        columns.push(Arc::new(Float64Array::from_iter_values(rows.iter().map(
            |&(slot, symbol)| {
                let pays = matches!(dividends, Dividends::All) || symbol.ends_with(":0REF");
                if day != date(START) && slot == 0 && pays {
                    5.0
                } else {
                    0.0
                }
            },
        ))));
    }
    RecordBatch::try_new(Arc::new(Schema::new(schema)), columns).unwrap()
}

// The adapter emits a real Arrow IPC stream assembled from per-date messages.
// It honors symbol/date pushdown and logs every invocation of the read operation.
const ADAPTER: &str = r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*) cat "$3/description.json" ;;
        *'"op":"instruments"'*) cat "$3/instruments.json" ;;
        *'"op":"read"'*)
            printf '%s\n' "$request" >> "$3/reads.jsonl"
            case "$request" in
                *':0REF"'*|*'"symbols":null'*) selection=with_ref ;;
                *':B"'*) selection=pool ;;
                *) selection=single ;;
            esac
            start=$(printf '%s\n' "$request" | sed -n 's/.*"start":"\([^"]*\)".*/\1/p')
            end=$(printf '%s\n' "$request" | sed -n 's/.*"end":"\([^"]*\)".*/\1/p')
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/schema.ipc"
            for file in "$3/$selection/"*.ipc; do
                day=${file##*/}
                day=${day%.ipc}
                [ -n "$start" ] && [ "$day" \< "$start" ] && continue
                [ -n "$end" ] && [ "$day" \> "$end" ] && continue
                cat "$file"
            done
            cat "$3/end.ipc"
            ;;
    esac
done
"#;

struct Fixture {
    root: PathBuf,
    market: &'static str,
    members: Vec<String>,
    state: Arc<EngineState>,
    app: Router,
}

impl Fixture {
    fn new(market: &'static str) -> Self {
        let root = std::env::temp_dir().join(format!("qb-intraday-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname = 'Intraday test'\ndefault_universe = 'pool'\n",
        )
        .unwrap();
        let members: Vec<_> = ["A", "B", "C", "D", "E"]
            .map(|code| format!("{market}:{code}"))
            .into();
        let registry = root.join("registry.toml");
        fs::write(
            &registry,
            format!(
                "[universes.pool]\nmarket = '{market}'\ntype = 'static'\nsymbols = {members:?}\n"
            ),
        )
        .unwrap();
        let state = EngineState::load_with_registry(&root, &registry).unwrap();
        let app = build_router(state.clone());
        Self {
            root,
            market,
            members,
            state,
            app,
        }
    }

    fn add_source(&self, id: &str, frequency: &str, days: &[NaiveDate]) {
        self.add_source_with_dividends(id, frequency, days, "raw", Dividends::None);
    }

    fn add_source_with_dividends(
        &self,
        id: &str,
        frequency: &str,
        days: &[NaiveDate],
        adjustment: &str,
        dividends: Dividends,
    ) {
        let dir = self.root.join(id);
        fs::create_dir(&dir).unwrap();
        let adapter = dir.join("adapter");
        fs::write(&adapter, ADAPTER).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let timezone = if self.market == "US" {
            "America/New_York"
        } else {
            "UTC"
        };
        let mut all = self.members.clone();
        all.insert(0, format!("{}:0REF", self.market));
        let mut fields = FIELDS.to_vec();
        if !matches!(dividends, Dividends::None) {
            fields.push("dividend");
        }
        let description = json!({"ok":true, "result":{
            "market":self.market, "frequency":frequency, "timezone":timezone,
            "currency":"USD", "adjustment":adjustment, "fields":fields, "natural_order":"by_time"
        }});
        let instruments: Vec<_> = all
            .iter()
            .map(|s| {
                json!({
                    "symbol":s, "start":days.first().unwrap(), "end":days.last().unwrap()
                })
            })
            .collect();
        fs::write(dir.join("description.json"), format!("{description}\n")).unwrap();
        fs::write(
            dir.join("instruments.json"),
            format!("{}\n", json!({"ok":true,"result":instruments})),
        )
        .unwrap();
        for (selection, symbols) in [
            ("with_ref", all.as_slice()),
            ("pool", &self.members),
            ("single", &self.members[..1]),
        ] {
            fs::create_dir(dir.join(selection)).unwrap();
            for &day in days {
                write_message(
                    &dir,
                    selection,
                    day,
                    &daily_batch(self.market, frequency, day, symbols, dividends),
                );
            }
        }
        self.state
            .data
            .update_registry(|registry| {
                registry.sources.insert(
                    id.into(),
                    SourceEntry {
                        name: id.into(),
                        market: self.market.into(),
                        frequency: frequency.into(),
                        timezone: timezone.into(),
                        currency: "USD".into(),
                        adjustment: adjustment.into(),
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

    fn reads(&self, source: &str) -> Vec<Value> {
        fs::read_to_string(self.root.join(source).join("reads.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn reset_reads(&self, source: &str) {
        fs::write(self.root.join(source).join("reads.jsonl"), "").unwrap();
    }

    fn cache_stats(&self) -> (usize, u64) {
        let stats = self.state.data.read_cache_stats();
        (stats.files, stats.bytes)
    }

    async fn request(&self, path: &str, payload: Option<Value>, expected: StatusCode) -> Value {
        let request = if let Some(payload) = payload {
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
        } else {
            Request::get(path).body(Body::empty())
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
                    "id":id, "name":id, "source":{"type":"dsl", "expression":expression}
                })),
                StatusCode::CREATED,
            )
            .await,
        )
        .unwrap()
    }

    async fn evaluate(
        &self,
        factor: &str,
        source: &str,
        timeframe: &str,
        expected: StatusCode,
    ) -> Value {
        self.request(
            &format!("/api/v1/factors/{factor}/evaluate"),
            Some(
                json!({"source_id":source, "timeframe":timeframe, "forward_days":1, "quantiles":2}),
            ),
            expected,
        )
        .await
    }

    fn panel(&self, source: &str, timeframe: Timeframe) -> FactorPanel {
        self.state
            .data
            .factor_panel_at(
                source,
                &UniverseSel::Registered("pool".into()),
                None,
                None,
                &[],
                &[],
                Some(timeframe),
            )
            .unwrap()
    }

    fn cached(&self, panel: &FactorPanel, factor: &FactorSpec) -> Arc<Vec<f64>> {
        self.state
            .data
            .factor_cache()
            .get_or_compute(panel, &factor.source, None, || {
                panic!("HTTP endpoint did not cache {}", factor.id)
            })
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn write_message(dir: &Path, selection: &str, day: NaiveDate, batch: &RecordBatch) {
    let mut writer = StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
    let schema_end = writer.get_ref().len();
    writer.write(batch).unwrap();
    let batch_end = writer.get_ref().len();
    let stream = writer.into_inner().unwrap();
    if !dir.join("schema.ipc").exists() {
        fs::write(dir.join("schema.ipc"), &stream[..schema_end]).unwrap();
        fs::write(dir.join("end.ipc"), &stream[batch_end..]).unwrap();
    }
    fs::write(
        dir.join(selection).join(format!("{day}.ipc")),
        &stream[schema_end..batch_end],
    )
    .unwrap();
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

#[derive(Default)]
struct DividendWarningCount {
    count: AtomicUsize,
    span_id: AtomicU64,
}

impl Subscriber for DividendWarningCount {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        *meta.level() == tracing::Level::WARN
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(self.span_id.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        const WARNING: &str = "total_return 价格已含分红，dividend 列已置零以避免重复计算";
        struct MatchWarning(bool);
        impl Visit for MatchWarning {
            fn record_debug(&mut self, field: &TraceField, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}") == WARNING;
                }
            }
        }
        let mut message = MatchWarning(false);
        event.record(&mut message);
        if message.0 {
            self.count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[tokio::test]
async fn intraday_and_main_returns_share_the_dividend_policy() {
    let _guard = CACHE_TESTS.lock().await;
    let warnings = Arc::new(DividendWarningCount::default());
    // HTTP requests perform panel IO on blocking threads.
    tracing::subscriber::set_global_default(warnings.clone()).unwrap();
    let fixture = Fixture::new("US");
    let days = trading_days();
    for adjustment in ["total_return", "split", "raw"] {
        fixture.add_source_with_dividends(adjustment, "5m", &days[..6], adjustment, Dividends::All);
    }
    fixture.add_source_with_dividends(
        "pool_out",
        "5m",
        &[
            date(START),
            date("2024-05-20"),
            date("2024-05-21"),
            date("2024-05-22"),
            date("2024-05-23"),
            date("2024-05-24"),
        ],
        "total_return",
        Dividends::ReferenceOnly,
    );
    let multiple = fixture
        .register(
            "dividend_ret",
            "intraday('5m', ret, 'sum') + 0 * intraday('5m', ret, 'last')",
        )
        .await;
    fixture.state.data.set_intraday_chunk_trading_days(1);
    for (adjustment, dividend, expected_warnings) in
        [("total_return", 0.0, 1), ("split", 5.0, 0), ("raw", 5.0, 0)]
    {
        warnings.count.store(0, Ordering::Relaxed);
        fixture
            .evaluate(&multiple.id, adjustment, "1d", StatusCode::OK)
            .await;
        let panel = fixture.panel(adjustment, Timeframe::D1);
        let values = fixture.cached(&panel, &multiple);
        let a = panel.resolve_symbol("US:A").unwrap();
        let cell = panel.idx(panel.bar_index_for_label("2024-04-02").unwrap(), a);
        let expected = (110.0 + dividend) / 100.0 - 1.0;
        eprintln!(
            "{adjustment}: main ret = {:.12}, intraday ret = {:.12}, warnings = {}",
            panel.ret[cell],
            values[cell],
            warnings.count.load(Ordering::Relaxed)
        );
        assert_eq!(panel.dividend[cell], dividend);
        assert_eq!(panel.ret[cell], expected, "{adjustment} main return");
        assert_eq!(values[cell], expected, "{adjustment} intraday return");
        assert_eq!(panel.quality_warnings, expected_warnings);
        assert_eq!(warnings.count.load(Ordering::Relaxed), expected_warnings);
        assert!(fixture.reads(adjustment).len() > 3);

        let mut fields = FIELDS.map(str::to_string).to_vec();
        fields.push("dividend".into());
        let (batches, _) = fixture
            .state
            .data
            .read_raw_chunk(
                adjustment,
                Some(vec!["US:A".into()]),
                Some("2024-04-02".into()),
                Some("2024-04-02".into()),
                fields,
            )
            .unwrap();
        let dividend = batches[0]
            .column_by_name("dividend")
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(dividend.value(0), 5.0, "{adjustment} raw adapter value");
    }

    // The pool has no dividends. Only the intraday references see them,
    // including on the repeated reads across the long closure.
    let expression = "intraday('5m', ret, 'sum') + intraday('5m', ref('0ref', dividend), 'sum') +                      + 0 * intraday('5m', ref('0ref', ret), 'last')";
    for id in ["ref_dividend", "ref_dividend_again"] {
        let factor = fixture
            .register(
                id,
                &format!(
                    "{expression}{}",
                    if id.ends_with("again") { " + 0" } else { "" }
                ),
            )
            .await;
        warnings.count.store(0, Ordering::Relaxed);
        fixture.reset_reads("pool_out");
        fixture.evaluate(id, "pool_out", "1d", StatusCode::OK).await;
        let panel = fixture.panel("pool_out", Timeframe::D1);
        let values = fixture.cached(&panel, &factor);
        let cell = panel.idx(
            panel.bar_index_for_label("2024-05-20").unwrap(),
            panel.resolve_symbol("US:A").unwrap(),
        );
        assert_eq!(panel.quality_warnings, 0);
        assert_eq!(values[cell], panel.ret[cell]);
        assert_eq!(warnings.count.load(Ordering::Relaxed), 1, "{id}");
        let requests = fixture.reads("pool_out");
        let retry_count = requests.iter().filter(|r| r["end"] == "2024-05-20").count();
        assert!(
            retry_count > 3,
            "expected a warmup retry for at least one expression: {requests:?}"
        );
        eprintln!(
            "{id}: cold intraday request emitted one warning; {retry_count} reads ending on 2024-05-20"
        );
    }
}

#[tokio::test]
async fn chunked_and_whole_panels_are_bit_identical_and_reads_are_deduplicated() {
    let _guard = CACHE_TESTS.lock().await;
    let fixture = Fixture::new("US");
    let days = trading_days();
    assert_eq!(days.len(), 50);
    fixture.add_source("chunked", "5m", &days);
    fixture.add_source("whole", "5m", &days);
    let mean = fixture
        .register(
            "mean",
            "let a = ts_mean(ret, 10); intraday('5m', a, 'mean')",
        )
        .await;
    let std = fixture
        .register("std", "intraday('5m', ts_std(close, 8), 'std')")
        .await;
    let repeated = fixture.register("repeated",
        "let a = ts_mean(ret, 10); intraday('5m', a, 'mean') + intraday('5m', ts_mean(ret, 10), 'mean')"
    ).await;
    assert!(mean.requires.is_empty());

    let mut matrices = Vec::new();
    let mut counts = Vec::new();
    for (source, chunk_days) in [("chunked", 3), ("whole", 200)] {
        fixture
            .state
            .data
            .set_intraday_chunk_trading_days(chunk_days);
        let panel = fixture.panel(source, Timeframe::D1);
        assert_eq!(panel.n_dates(), days.len());
        assert_eq!(panel.symbols, fixture.members);
        let baseline = fixture.cache_stats();
        fixture.reset_reads(source);
        let req = json!({"source_id":source, "timeframe":"1d", "forward_days":1,
                         "factor_ids":["mean","std","repeated"]});
        let first = fixture
            .request(
                "/api/v1/factors/correlation",
                Some(req.clone()),
                StatusCode::OK,
            )
            .await;
        assert!(first["sample_dates"].as_u64().unwrap() > 0);
        let reads = fixture.reads(source);
        assert_eq!(
            reads.len(),
            3 * days.len().div_ceil(chunk_days),
            "{reads:?}"
        );
        assert_eq!(fixture.cache_stats(), baseline);
        if chunk_days == 3 {
            let windows: Vec<_> = reads[..days.len().div_ceil(chunk_days)]
                .iter()
                .map(|r| (r["start"].as_str().unwrap(), r["end"].as_str().unwrap()))
                .collect();
            assert_eq!(windows[0], (START, "2024-04-03"));
            assert_eq!(windows[1], (START, "2024-04-08"));
            assert!(
                windows
                    .windows(2)
                    .all(|w| w[0].0 <= w[1].0 && w[0].1 < w[1].1)
            );
        } else {
            assert!(reads.iter().all(|r| r["start"] == START && r["end"] == END));
        }
        fixture.reset_reads(source);
        assert_eq!(
            fixture
                .request("/api/v1/factors/correlation", Some(req), StatusCode::OK)
                .await,
            first
        );
        fixture.evaluate("mean", source, "1d", StatusCode::OK).await;
        assert!(
            fixture.reads(source).is_empty(),
            "a cache hit read the adapter"
        );
        assert_eq!(fixture.cache_stats(), baseline);
        let mean = fixture.cached(&panel, &mean);
        let std = fixture.cached(&panel, &std);
        let repeated = fixture.cached(&panel, &repeated);
        for (a, b) in mean.iter().zip(repeated.iter()) {
            assert!(if a.is_nan() {
                b.is_nan()
            } else {
                (a + a).to_bits() == b.to_bits()
            });
        }
        counts.push(reads.len());
        matrices.push([mean, std]);
    }
    eprintln!(
        "actual intraday reads: 3 trading days = {}, 200 trading days = {}",
        counts[0], counts[1]
    );
    for (chunked, whole) in matrices[0].iter().zip(&matrices[1]) {
        assert!(chunked.iter().any(|v| v.is_nan()));
        assert!(chunked.iter().any(|v| v.is_finite()));
        assert_eq!(chunked.len(), whole.len());
        for (i, (a, b)) in chunked.iter().zip(whole.iter()).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "cell {i}: {a} vs {b}");
        }
    }
}

#[tokio::test]
async fn reducers_use_half_open_daily_and_four_hour_ranges_and_align_reference_columns() {
    let _guard = CACHE_TESTS.lock().await;
    let fixture = Fixture::new("CRYPTO");
    let days: Vec<_> = date(START).iter_days().take(5).collect();
    fixture.add_source("fine", "5m", &days);
    let mut reducers = Vec::new();
    for name in ["sum", "mean", "std", "first", "last"] {
        reducers.push(
            fixture
                .register(name, &format!("intraday('5m', close, '{name}')"))
                .await,
        );
    }
    let reference = fixture
        .register(
            "reference",
            "intraday('5m', close + ref('0ref', close), 'first')",
        )
        .await;
    // The same UTC instant ends the previous CRYPTO day and begins the next.
    // Within either day, 04:00 likewise belongs to the second 4h bar.
    for (timeframe, label, rows) in [
        (
            Timeframe::D1,
            "1d",
            [
                ("2024-04-01", 0, &[0, 1, 47, 48, 49, 287][..]),
                ("2024-04-02", 1, &[0, 1, 47, 48, 49, 287][..]),
            ],
        ),
        (
            Timeframe::H4,
            "4h",
            [
                ("2024-04-01T00:00:00Z", 0, &[0, 1, 47][..]),
                ("2024-04-01T04:00:00Z", 0, &[48, 49][..]),
            ],
        ),
    ] {
        let panel = fixture.panel("fine", timeframe);
        let a = panel.resolve_symbol("CRYPTO:A").unwrap();
        let c = panel.resolve_symbol("CRYPTO:C").unwrap();
        assert_eq!(panel.symbols, fixture.members);
        for factor in &reducers {
            fixture
                .evaluate(&factor.id, "fine", label, StatusCode::OK)
                .await;
            let values = fixture.cached(&panel, factor);
            for (bar, day, slots) in rows {
                let t = panel.bar_index_for_label(bar).unwrap();
                let expected: Vec<_> = slots
                    .iter()
                    .map(|&slot| price(days[day], "CRYPTO:A", slot))
                    .collect();
                let mean = expected.iter().sum::<f64>() / expected.len() as f64;
                let result = match factor.id.as_str() {
                    "sum" => expected.iter().sum(),
                    "mean" => mean,
                    "std" => (expected.iter().map(|v| (v - mean).powi(2)).sum::<f64>()
                        / (expected.len() - 1) as f64)
                        .sqrt(),
                    "first" => expected[0],
                    "last" => *expected.last().unwrap(),
                    _ => unreachable!(),
                };
                assert!(
                    (values[panel.idx(t, a)] - result).abs() < 1e-12,
                    "{bar} {}",
                    factor.id
                );
                if day == 0 && factor.id == "std" {
                    assert!(
                        values[panel.idx(t, c)].is_nan(),
                        "{bar} has fewer than two C prices"
                    );
                }
            }
        }
        fixture
            .evaluate("reference", "fine", label, StatusCode::OK)
            .await;
        let values = fixture.cached(&panel, &reference);
        for (bar, day, slots) in rows {
            let t = panel.bar_index_for_label(bar).unwrap();
            for (s, symbol) in panel.symbols.iter().enumerate().take(2) {
                let expected =
                    price(days[day], symbol, slots[0]) + price(days[day], "CRYPTO:0REF", slots[0]);
                assert_eq!(values[panel.idx(t, s)], expected);
            }
        }
    }
}

#[tokio::test]
async fn sparse_warmup_extends_the_adapter_range_across_a_long_closure() {
    let _guard = CACHE_TESTS.lock().await;
    let fixture = Fixture::new("US");
    let days = [
        date(START),
        date("2024-05-20"),
        date("2024-05-21"),
        date("2024-05-22"),
    ];
    fixture.add_source("fine", "5m", &days);
    fixture.state.data.set_intraday_chunk_trading_days(1);
    let factor = fixture
        .register("lag", "intraday('5m', close[1], 'first')")
        .await;
    let panel = fixture.panel("fine", Timeframe::D1);
    let baseline = fixture.cache_stats();
    fixture.reset_reads("fine");
    fixture.evaluate("lag", "fine", "1d", StatusCode::OK).await;
    let requests = fixture.reads("fine");
    let attempts: Vec<_> = requests
        .iter()
        .filter(|r| r["end"] == "2024-05-20")
        .map(|r| r["start"].as_str().unwrap())
        .collect();
    assert_eq!(attempts, ["2024-04-27", "2024-04-04", START]);
    let values = fixture.cached(&panel, &factor);
    let t = panel.bar_index_for_label("2024-05-20").unwrap();
    let s = panel.resolve_symbol("US:A").unwrap();
    assert_eq!(values[panel.idx(t, s)], price(days[0], "US:A", 78));
    assert_eq!(fixture.cache_stats(), baseline);

    fixture
        .register("limited_lag", "intraday('5m', ts_delay(close, 1), 'first')")
        .await;
    fixture
        .state
        .data
        .set_intraday_chunk_max_bytes(20 * 78 * 5 * 96);
    fixture.reset_reads("fine");
    let error = fixture
        .evaluate("limited_lag", "fine", "1d", StatusCode::BAD_REQUEST)
        .await;
    assert!(error["error"].as_str().unwrap().contains(LIMIT_ERROR));
    let reads = fixture.reads("fine");
    assert_eq!(
        reads.len(),
        2,
        "over-budget retry reached the adapter: {reads:?}"
    );
    assert_eq!(reads[1]["start"], "2024-04-27");
    assert_eq!(fixture.cache_stats(), baseline);
}

#[tokio::test]
async fn chunk_limit_checks_weekly_span_and_rejects_before_any_extra_read() {
    let _guard = CACHE_TESTS.lock().await;
    let fixture = Fixture::new("US");
    fixture.add_source("fine", "5m", &trading_days());
    fixture
        .register("mean", "intraday('5m', close, 'mean')")
        .await;
    for (timeframe, label, limit) in [(Timeframe::D1, "1d", 1), (Timeframe::W1, "1w", 78 * 5 * 96)]
    {
        assert!(fixture.panel("fine", timeframe).n_dates() > 0);
        fixture.state.data.set_intraday_chunk_trading_days(1);
        fixture.state.data.set_intraday_chunk_max_bytes(limit);
        let baseline = fixture.cache_stats();
        fixture.reset_reads("fine");
        let error = fixture
            .evaluate("mean", "fine", label, StatusCode::BAD_REQUEST)
            .await;
        assert!(error["error"].as_str().unwrap().contains(LIMIT_ERROR));
        assert!(fixture.reads("fine").is_empty());
        assert_eq!(fixture.cache_stats(), baseline);
    }
    let start = (date(START) - chrono::Days::new(400)).to_string();
    fixture
        .state
        .data
        .factor_panel_at(
            "fine",
            &UniverseSel::Registered("pool".into()),
            Some(&start),
            Some("2024-04-12"),
            &["US:A".into()],
            &[],
            Some(Timeframe::H4),
        )
        .unwrap();
    fixture.state.data.set_intraday_chunk_max_bytes(1);
    let baseline = fixture.cache_stats();
    fixture.reset_reads("fine");
    for path in ["/api/v1/runs", "/api/v1/runs/preview"] {
        let error = fixture
            .request(
                path,
                Some(backtest("fine", "mean", &[])),
                StatusCode::BAD_REQUEST,
            )
            .await;
        assert!(error["error"].as_str().unwrap().contains(LIMIT_ERROR));
    }
    assert!(fixture.reads("fine").is_empty());
    assert_eq!(fixture.cache_stats(), baseline);
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
}

#[tokio::test]
async fn raw_chunk_reader_honors_pushdown_and_bypasses_the_read_cache() {
    let _guard = CACHE_TESTS.lock().await;
    let fixture = Fixture::new("US");
    fixture.add_source("fine", "5m", &trading_days()[..3]);
    let baseline = fixture.cache_stats();
    let fields = FIELDS.map(str::to_string).into();
    let range = (Some(START.into()), Some(START.into()));
    let (batches, warnings) = fixture
        .state
        .data
        .read_raw_chunk(
            "fine",
            Some(vec!["US:A".into()]),
            range.0.clone(),
            range.1.clone(),
            fields,
        )
        .unwrap();
    assert_eq!(warnings, 0);
    assert_eq!(
        batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
        slots("US").len()
    );
    fixture
        .state
        .data
        .for_each_raw_chunk(
            "fine",
            Some(vec!["US:A".into()]),
            FIELDS.map(str::to_string).into(),
            [
                range,
                (Some("2024-04-02".into()), Some("2024-04-02".into())),
            ],
            |batches, warnings| {
                assert_eq!(warnings, 0);
                assert_eq!(
                    batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
                    slots("US").len()
                );
                Ok(())
            },
        )
        .unwrap();
    let requests = fixture.reads("fine");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["symbols"], json!(["US:A"]));
    assert_eq!(requests[0]["start"], START);
    assert_eq!(requests[2]["end"], "2024-04-02");
    assert_eq!(fixture.cache_stats(), baseline);
}

fn backtest(source: &str, signal: &str, filters: &[&str]) -> Value {
    json!({
        "source_id":source, "universe_id":"pool", "timeframe":"4h", "benchmark":"US:A",
        "window":{"in_sample":[START,"2024-04-05"],"out_of_sample":["2024-04-08","2024-04-12"]},
        "strategy":{"id":"intraday","name":"Intraday","signals":[{"factor_id":signal,"weight":1.0}],
            "portfolio":{"direction":"long_only","weighting":"equal","rebalance":"daily",
                         "selection":{"type":"top_n","n":1},"filters":filters}}
    })
}

#[tokio::test]
async fn http_runs_previews_and_chart_enforce_the_native_source_contract() {
    let _guard = CACHE_TESTS.lock().await;
    let fixture = Fixture::new("US");
    let days = trading_days();
    fixture.add_source("daily", "1d", &days);
    fixture.add_source("fine", "5m", &days);
    fixture
        .register("mean", "intraday('5m', close, 'mean')")
        .await;
    fixture
        .register("one_minute", "intraday('1m', close, 'mean')")
        .await;
    fixture.register("ordinary", "close").await;
    for (source, factor, timeframe, expected) in [
        (
            "daily",
            "mean",
            "1d",
            "缺少原生 5m 细粒度数据源（当前数据源 `daily` 原生频率为 `1d`）",
        ),
        (
            "fine",
            "one_minute",
            "4h",
            "缺少原生 1m 细粒度数据源（当前数据源 `fine` 原生频率为 `5m`）",
        ),
    ] {
        let evaluation = fixture
            .evaluate(factor, source, timeframe, StatusCode::BAD_REQUEST)
            .await;
        assert!(evaluation["error"].as_str().unwrap().contains(expected));
        let mut request = backtest(source, factor, &[]);
        request["timeframe"] = json!(timeframe);
        for path in ["/api/v1/runs", "/api/v1/runs/preview"] {
            let error = fixture
                .request(path, Some(request.clone()), StatusCode::BAD_REQUEST)
                .await;
            assert!(error["error"].as_str().unwrap().contains(expected));
        }
    }
    let invalid_filter = backtest("fine", "mean", &["intraday('1m', close, 'mean')"]);
    let error = fixture
        .request(
            "/api/v1/runs",
            Some(invalid_filter),
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(error["error"].as_str().unwrap().contains("缺少原生 1m"));
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    assert!(fixture.reads("fine").is_empty() && fixture.reads("daily").is_empty());

    let filter = "intraday('5m', close < ref('0ref', close), 'last')";
    let request = backtest("fine", "mean", &[filter]);
    let preview = fixture
        .request(
            "/api/v1/runs/preview",
            Some(request.clone()),
            StatusCode::OK,
        )
        .await;
    assert!(!preview["equity_curve"].as_array().unwrap().is_empty());
    assert!(fixture.state.store.list_runs().unwrap().is_empty());
    assert!(fixture.reads("fine").iter().any(|req| req["symbols"] == json!(["US:0REF","US:A","US:B","US:C","US:D","US:E"])));
    fixture.reset_reads("fine");
    let run: BacktestRunSummary = serde_json::from_value(
        fixture
            .request("/api/v1/runs", Some(request), StatusCode::CREATED)
            .await,
    )
    .unwrap();
    assert_eq!(run.timeframe, Some(Timeframe::H4));
    assert_eq!(run.snooping_guard.oos_access_count, 1);
    assert!(fixture.state.store.get_run(&run.run_id).unwrap().is_some());
    assert!(
        fixture.reads("fine").is_empty(),
        "save should reuse the preview's matrices"
    );
    let trades: Vec<TradeRecord> = serde_json::from_value(
        fixture
            .request(
                &format!("/api/v1/runs/{}/trades", run.run_id),
                None,
                StatusCode::OK,
            )
            .await,
    )
    .unwrap();
    assert!(!trades.is_empty());
    assert!(trades.iter().all(|trade| trade.symbol == "US:B"));

    let same_period = fixture
        .request("/api/v1/chart/US:A?source=fine&factor_id=mean", None, StatusCode::BAD_REQUEST)
        .await;
    assert!(same_period["error"].as_str().unwrap().contains("更粗的图表周期"));
    let wrong_source = fixture
        .request(
            "/api/v1/chart/US:A?source=daily&factor_id=mean",
            None,
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert!(
        wrong_source["error"]
            .as_str()
            .unwrap()
            .contains("缺少原生 5m")
    );
    assert!(fixture.reads("fine").is_empty() && fixture.reads("daily").is_empty());

    let before = fixture.reads("fine").len();
    let chart: ChartBundle = serde_json::from_value(fixture
        .request(
            &format!("/api/v1/chart/US:A?run_id={}&factor_id=mean", run.run_id),
            None,
            StatusCode::OK,
        )
        .await)
        .unwrap();
    let chart_reads = fixture.reads("fine").len() - before;
    assert!(chart_reads > 0);
    assert!(fixture.reads("daily").is_empty());
    assert_eq!(chart.frequency, "4h");
    assert!(!chart.candles.is_empty());
    assert!(chart.candles.iter().map(|bar| &bar.time)
        .eq(chart.sub_series[0].points.iter().map(|point| &point.date)));

    let ordinary = fixture
        .request(
            "/api/v1/chart/US:A?source=fine&factor_id=ordinary",
            None,
            StatusCode::OK,
        )
        .await;
    let plain = fixture
        .request("/api/v1/chart/US:A?source=fine", None, StatusCode::OK)
        .await;
    assert_eq!(ordinary, plain);
    let fine: ChartBundle = serde_json::from_value(ordinary).unwrap();
    assert_eq!(fine.frequency, "5m");
    assert!(!fine.candles.is_empty());
    let daily: ChartBundle = serde_json::from_value(
        fixture
            .request(
                "/api/v1/chart/US:A?source=daily&factor_id=ordinary",
                None,
                StatusCode::OK,
            )
            .await,
    )
    .unwrap();
    assert_eq!(daily.sub_series.len(), 1);
}
