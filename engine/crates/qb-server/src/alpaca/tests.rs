use super::*;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::atomic::{AtomicI64, AtomicUsize, Ordering},
    time::Duration as StdDuration,
};

const KEY: &str = "synthetic-alpaca-id";
const SECRET: &str = "synthetic-alpaca-secret";
const FIRST: &str = "673d49af-342f-4289-9b89-1dfb716fded1";
const SECOND: &str = "c53bc129-c604-4c7c-a7cc-f866e4035306";

#[derive(Default)]
struct Stub {
    mode: AtomicUsize,
    rate: AtomicUsize,
    sip_now: AtomicI64,
    queries: Mutex<Vec<BTreeMap<String, String>>>,
}

fn authenticated(headers: &HeaderMap) {
    assert_eq!(headers["apca-api-key-id"], KEY);
    assert_eq!(headers["apca-api-secret-key"], SECRET);
}

async fn assets(State(stub): State<Arc<Stub>>, headers: HeaderMap) -> impl IntoResponse {
    authenticated(&headers);
    let mode = stub.mode.load(Ordering::Relaxed);
    if mode == 3 {
        return (StatusCode::UNAUTHORIZED, Json(json!({"message": SECRET})));
    }
    let id = if mode == 0 { FIRST } else { SECOND };
    (
        StatusCode::OK,
        Json(json!([
            {"symbol":"BRK.B","id":id},
            {"symbol":"BAD"},
            {"symbol":"../file","id":id}
        ])),
    )
}

async fn calendar(headers: HeaderMap) -> Json<Value> {
    authenticated(&headers);
    Json(json!([
        {"date":"2024-01-12","open":"09:30","close":"16:00"},
        {"date":"2024-01-16","open":"09:30","close":"16:00"},
        {"date":"2024-07-03","open":"09:30","close":"13:00"},
        {"date":"2024-07-05","open":"09:30","close":"16:00"}
    ]))
}

fn bar(time: &str, price: f64) -> Value {
    json!({"t":time,"o":price,"h":price+1.0,"l":price-1.0,"c":price,"v":100,"vw":price})
}

async fn bars(
    State(stub): State<Arc<Stub>>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> impl IntoResponse {
    authenticated(&headers);
    let mode = stub.mode.load(Ordering::Relaxed);
    assert_eq!(query["feed"], "sip");
    assert_eq!(query["adjustment"], "raw");
    assert_eq!(query["asof"], "-");
    assert_eq!(query["limit"], "10000");
    stub.queries.lock().unwrap().push(query.clone());
    let sip_now = stub.sip_now.load(Ordering::Relaxed);
    if sip_now != 0 && timestamp(&query["end"]).timestamp() > sip_now - 15 * 60 {
        return (
            StatusCode::FORBIDDEN,
            HeaderMap::new(),
            Json(json!({"message": "subscription does not permit querying recent SIP data"})),
        );
    }
    if mode == 5 {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            HeaderMap::new(),
            Json(json!({"message": SECRET})),
        );
    }
    if mode == 4 {
        return (StatusCode::OK, HeaderMap::new(), Json(json!({"bars":null})));
    }
    let page = if query["symbols"].split(',').any(|symbol| symbol == "BAD") {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            HeaderMap::new(),
            Json(json!({"message": SECRET})),
        );
    } else if !query["symbols"].split(',').any(|symbol| symbol == "BRK.B") {
        json!({"bars": {}})
    } else if mode == 6 {
        let stamps = ["13:15", "13:30", "14:30", "16:45", "17:00"];
        assert_eq!(query["timeframe"], "15Min");
        json!({"bars": {"BRK.B": stamps.map(|time| bar(&format!("2024-07-03T{time}:00Z"), 200.0))}})
    } else if query.contains_key("page_token") {
        let rows = if mode == 0 {
            vec![
                bar("2024-01-05T05:00:00Z", 103.0),
                bar("2024-01-12T05:00:00Z", 107.0),
            ]
        } else {
            vec![
                bar("2024-01-05T05:00:00Z", 300.0),
                bar("2024-01-08T05:00:00Z", 104.0),
                bar("2024-01-12T05:00:00Z", 107.0),
                bar("2024-01-16T05:00:00Z", 115.0),
            ]
        };
        let next_page_token = (mode == 7).then_some("page_two");
        json!({"bars": {"BRK.B": rows}, "next_page_token": next_page_token})
    } else {
        if mode == 0 && stub.rate.fetch_add(1, Ordering::Relaxed) == 0 {
            let mut retry = HeaderMap::new();
            retry.insert("retry-after", "1".parse().unwrap());
            return (
                StatusCode::TOO_MANY_REQUESTS,
                retry,
                Json(json!({"message": SECRET})),
            );
        }
        json!({"bars": {"BRK.B": [
            bar("2024-01-02T05:00:00Z", 100.0), bar("2024-01-03T05:00:00Z", 101.0),
            bar("2024-01-04T05:00:00Z", 102.0), bar("2024-01-05T05:00:00Z", 103.0)
        ]}, "next_page_token":"page_two"})
    };
    (StatusCode::OK, HeaderMap::new(), Json(page))
}

#[tokio::test]
async fn midnight_daily_start_respects_sip_delay_and_keeps_the_close_refresh_scheduled() {
    for (startup, expected_end, close, close_end) in [
        (
            "2024-01-16T04:59:59Z",
            "2024-01-15T04:59:59Z",
            "2024-01-16T21:30:00Z",
            "2024-01-16T21:14:00Z",
        ),
        (
            "2024-01-16T05:00:00Z",
            "2024-01-16T04:44:00Z",
            "2024-01-16T21:30:00Z",
            "2024-01-16T21:14:00Z",
        ),
        (
            "2024-01-16T05:15:00Z",
            "2024-01-16T04:59:00Z",
            "2024-01-16T21:30:00Z",
            "2024-01-16T21:14:00Z",
        ),
        (
            "2024-01-16T05:16:00Z",
            "2024-01-16T04:59:59Z",
            "2024-01-16T21:30:00Z",
            "2024-01-16T21:14:00Z",
        ),
        (
            "2024-07-05T03:59:59Z",
            "2024-07-04T03:59:59Z",
            "2024-07-05T20:30:00Z",
            "2024-07-05T20:14:00Z",
        ),
        (
            "2024-07-05T04:00:00Z",
            "2024-07-05T03:44:00Z",
            "2024-07-05T20:30:00Z",
            "2024-07-05T20:14:00Z",
        ),
        (
            "2024-07-05T04:15:00Z",
            "2024-07-05T03:59:00Z",
            "2024-07-05T20:30:00Z",
            "2024-07-05T20:14:00Z",
        ),
        (
            "2024-07-05T04:16:00Z",
            "2024-07-05T03:59:59Z",
            "2024-07-05T20:30:00Z",
            "2024-07-05T20:14:00Z",
        ),
    ] {
        let fixture = Fixture::new().await;
        fixture.remote.mode.store(1, Ordering::Relaxed);
        let now = timestamp(startup);
        fixture
            .remote
            .sip_now
            .store(now.timestamp(), Ordering::Relaxed);
        connect(
            &fixture,
            "midnight",
            "2024-01-01",
            Frequency::Daily,
            Scope::WholeMarket,
            now,
        );
        fixture.run_at(now).await;
        let status = fixture.status().await;
        assert_eq!(status[0]["error"], Value::Null, "{startup}: {status}");
        assert_eq!(status[0]["state"], "partial");
        assert_eq!(status[0]["next_run"], close, "{startup}: {status}");
        let assert_requests = |end| {
            let mut queries = fixture.remote.queries.lock().unwrap();
            assert!(!queries.is_empty(), "{startup}");
            for query in queries.drain(..) {
                assert_eq!(
                    timestamp(&query["end"]),
                    timestamp(end),
                    "{startup}: {query:?}"
                );
            }
        };
        assert_requests(expected_end);
        let close = timestamp(close);
        fixture
            .remote
            .sip_now
            .store(close.timestamp(), Ordering::Relaxed);
        fixture.run_at(close).await;
        assert_eq!(fixture.status().await[0]["error"], Value::Null);
        assert_requests(close_end);
    }
}

struct Fixture {
    state: Arc<EngineState>,
    root: PathBuf,
    remote: Arc<Stub>,
    client: reqwest::Client,
    base: String,
    tasks: Vec<JoinHandle<()>>,
}

impl Fixture {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("qb-alpaca-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(
            root.join("quant-bench.toml"),
            "[workspace]\nname='Alpaca test'\n",
        )
        .unwrap();
        let registry = root.join("global.toml");
        let mut state = EngineState::load_with_registry(&root, &registry).unwrap();
        let remote = Arc::new(Stub::default());
        let stub_app = Router::new()
            .route("/v2/assets", get(assets))
            .route("/v2/calendar", get(calendar))
            .route("/v2/stocks/bars", get(bars))
            .with_state(remote.clone());
        let (stub_base, stub_task) = Self::serve(stub_app).await;
        let host = reqwest::Url::parse(&stub_base).unwrap();
        Arc::get_mut(&mut state).unwrap().alpaca.client =
            AlpacaClient::with_hosts(host.clone(), host.clone(), host, StdDuration::ZERO).unwrap();
        let (base, app_task) = Self::serve(crate::build_router(state.clone())).await;
        Self {
            state,
            root,
            remote,
            base,
            tasks: vec![stub_task, app_task],
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    async fn serve(app: Router) -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, task)
    }

    async fn call(&self, path: &str, body: Option<Value>, expected: StatusCode) -> Value {
        let url = format!("{}{path}", self.base);
        let request = match body {
            Some(body) => self.client.post(url).json(&body),
            None => self.client.get(url),
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), expected, "{path}");
        response.json().await.unwrap()
    }

    async fn run_at(&self, now: DateTime<Utc>) {
        let service = &self.state.alpaca;
        let work = service.take_due(now).unwrap();
        assert!(
            service.take_due(now).is_none(),
            "same in-flight job was dispatched twice"
        );
        assert!(!service.queue(&work.id, now));
        let result = service.run(&self.state, &work).await;
        service.finish(work, result, now);
    }

    fn path(&self, id: &str) -> PathBuf {
        self.state.data.source_entry(id).unwrap().path.into()
    }

    async fn status(&self) -> Value {
        let value = self
            .call("/api/v1/alpaca/status", None, StatusCode::OK)
            .await;
        assert!(!value.to_string().contains(SECRET));
        value
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn timestamp(value: &str) -> DateTime<Utc> {
    value.parse().unwrap()
}

fn connect(
    fixture: &Fixture,
    id: &str,
    since: &str,
    frequency: Frequency,
    scope: Scope,
    now: DateTime<Utc>,
) {
    let frame = serde_json::to_vec(&json!({
        "op": "connect",
        "source_id": id,
        "key_id": KEY,
        "secret_key": SECRET,
        "settings": { "since": since, "account": "paper", "frequency": frequency, "scope": scope }
    }))
    .unwrap();
    assert!(control(&fixture.state.alpaca, &frame, now));
}

fn json_lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn two_refreshes_append_identity_coverage_and_bars_without_rewriting_saved_run() {
    let fixture = Fixture::new().await;
    let state = &fixture.state;
    let id = "alpaca_daily";
    let first = timestamp("2024-01-12T21:30:00Z");
    let second = timestamp("2024-01-16T21:30:00Z");
    connect(
        &fixture,
        id,
        "2024-01-01",
        Frequency::Daily,
        Scope::WholeMarket,
        first,
    );
    let before = state.data.factor_cache().generation();
    let start = tokio::time::Instant::now();
    fixture.run_at(first).await;
    assert!(start.elapsed() >= StdDuration::from_secs(1));
    assert!(!Arc::ptr_eq(
        &before,
        &state.data.factor_cache().generation()
    ));
    assert!(state.alpaca.take_due(first).is_none());
    let first_status = fixture.status().await;
    assert_eq!(first_status[0]["state"], "partial");
    assert_eq!(
        first_status[0]["failed"],
        json!([{"symbol":"US:BAD","error":"symbol"}])
    );
    assert_eq!(first_status[0]["next_run"], "2024-01-16T21:30:00Z");
    let old = fixture.path(id);
    let old_bytes = fs::read(old.join("BRK.B.csv")).unwrap();
    let first_index=state.data.segment_index(id).unwrap();
    assert_eq!(first_index.observations["US:BRK.B"][0]["alpaca_asset_id"],FIRST);
    assert_eq!(String::from_utf8_lossy(&old_bytes).lines().count(), 6);

    let items = fixture
        .call(
            "/api/v1/sources/alpaca_daily/instruments?q=BRK.B",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(items[0]["id"], "US:BRK.B");
    let validated = fixture
        .call(
            "/api/v1/sources/alpaca_daily/validate",
            Some(json!({"symbols":["US:BRK.B"]})),
            StatusCode::OK,
        )
        .await;
    assert_eq!(validated["ok"], true, "{validated}");
    fixture.call("/api/v1/universes", Some(json!({
        "id":"curated", "name":"Fixture", "market":"US", "type":"static", "symbols":["US:BRK.B"]
    })), StatusCode::CREATED).await;
    state.register_factor(serde_json::from_value(json!({
        "id":"score", "name":"Close", "market":"US", "source":{"type":"dsl","expression":"close"}
    })).unwrap()).unwrap();
    let run = fixture.call("/api/v1/runs", Some(json!({
        "source_id":id, "universe_id":"curated", "benchmark":"US:BRK.B",
        "window":{"in_sample":["2024-01-02","2024-01-12"]},
        "strategy":{"id":"top","name":"Top","signals":[{"factor_id":"score","weight":1.0}],
        "portfolio":{"direction":"long_only","weighting":"equal","rebalance":"daily","selection":{"type":"top_n","n":1}}}
    })), StatusCode::CREATED).await;
    let run_path = format!("/api/v1/runs/{}", run["run_id"].as_str().unwrap());
    let summary = fixture.call(&run_path, None, StatusCode::OK).await;
    let equity_path = format!("{run_path}/equity");
    let equity = fixture.call(&equity_path, None, StatusCode::OK).await;

    fixture.remote.mode.store(1, Ordering::Relaxed);
    let revision=state.data.factor_cache().revision();
    let before = state.data.factor_cache().generation();
    fixture.run_at(second).await;
    assert!(!Arc::ptr_eq(
        &before,
        &state.data.factor_cache().generation()
    ));
    assert_eq!(state.data.factor_cache().revision(),revision+1);
    let fresh = fixture.path(id);
    assert_ne!(fresh, old);
    let rows = fs::read_to_string(fresh.join("BRK.B.csv")).unwrap();
    assert_eq!(rows.lines().count(), 8, "{rows}");
    assert!(rows.contains("2024-01-05,300.0"));
    assert!(rows.contains("2024-01-08,104.0"));
    assert!(rows.contains("2024-01-16,115.0"));
    assert_eq!(fs::read(old.join("BRK.B.csv")).unwrap(), old_bytes);
    assert_eq!(fixture.call(&run_path, None, StatusCode::OK).await, summary);
    assert_eq!(
        fixture.call(&equity_path, None, StatusCode::OK).await,
        equity
    );
    let replay = fixture
        .call(
            &format!("{run_path}/replay"),
            Some(json!({})),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(replay["reproduced"], true, "{replay}");
    assert_eq!(replay["evidence_verified"], true, "{replay}");

    let updated=state.data.segment_index(id).unwrap();
    assert_ne!(updated.snapshot,first_index.snapshot);
    assert_eq!(updated.observations["US:BRK.B"].len(),2);
    assert_eq!(updated.observations["US:BRK.B"][1]["alpaca_asset_id"],SECOND);
    // The stub schedules 2024 bars but records real receipt times. Neither
    // present-day observation may be projected back onto those historical bars.
    assert!(updated.observations["US:BRK.B"].iter().all(|p|timestamp(p["known_at"].as_str().unwrap())>second));
    assert!(updated.items["US:BRK.B"].security_id.is_none());
    assert!(!updated.gaps.iter().any(|gap|gap["reason"]=="boundary_unknown"));
    let instruments=state.data.instruments(id).unwrap();
    let brk=instruments.iter().find(|entry|entry.symbol=="US:BRK.B").unwrap();
    assert_eq!(brk.identity_evidence.iter().filter(|v|v["origin"]=="alpaca:bars" && v["status"]=="covered").count(),2);
    let observations = json_lines(&fresh.join(snapshot::IDENTITY_FILE));
    assert_eq!(observations.len(), 2);
    for (index, uuid) in [FIRST, SECOND].into_iter().enumerate() {
        let observed = &observations[index];
        assert_eq!(observed["alpaca_asset_id"], uuid);
        assert_eq!(observed["origin"], "alpaca:/v2/assets");
        assert_eq!(observed["source"], id);
        assert_eq!(observed["symbol"], "US:BRK.B");
        assert_eq!(observed["observed_at"], observed["known_at"]);
        assert!(observed["valid_from"].is_null() && observed["valid_to"].is_null());
    }
    assert!(
        observations[0]["observed_at"].as_str().unwrap()
            < observations[1]["observed_at"].as_str().unwrap()
    );
    let coverage = json_lines(&fresh.join(snapshot::COVERAGE_FILE));
    assert_eq!(coverage.len(), 2);
    assert_eq!(coverage[1]["adjustment"], "raw");
    assert_eq!(coverage[1]["feed"], "sip");
    assert_eq!(coverage[1]["asof"], "-");
    assert_eq!(coverage[1]["complete"], false);
    assert_eq!(
        coverage[1]["failed"],
        json!([{"symbol":"US:BAD","error":"symbol"}])
    );
    assert_eq!(coverage[1]["requested"]["US:BRK.B"], "2024-01-05T05:00:00Z");

    assert!(state.alpaca.queue(id, second));
    let before = state.data.factor_cache().generation();
    fixture.run_at(second).await;
    assert_eq!(fixture.path(id), fresh);
    assert_eq!(state.data.factor_cache().revision(),revision+1);
    assert!(Arc::ptr_eq(
        &before,
        &state.data.factor_cache().generation()
    ));
    assert_eq!(
        json_lines(&fresh.join(snapshot::IDENTITY_FILE)),
        observations
    );
    let registry = qb_data::Registry::load(&fixture.root.join("global.toml")).unwrap();
    let restored = RefreshService::new(&fixture.root.join(".quant-bench"), &registry).unwrap();
    let jobs = restored.jobs.lock().unwrap();
    assert!(matches!(
        jobs[id].status.state,
        StateValue::NeedsCredentials
    ));
    assert!(jobs[id].status.last_success.is_some());
    assert!(
        !fs::read_to_string(fixture.root.join("global.toml"))
            .unwrap()
            .contains(KEY)
    );
}

#[tokio::test]
async fn total_failure_auth_failure_and_service_failure_leave_previous_snapshot_untouched() {
    let fixture = Fixture::new().await;
    let service = &fixture.state.alpaca;
    let now = timestamp("2024-01-12T21:30:00Z");
    let id = "alpaca_daily";
    fixture.remote.mode.store(1, Ordering::Relaxed);
    connect(
        &fixture,
        id,
        "2024-01-01",
        Frequency::Daily,
        Scope::Curated,
        now,
    );
    fixture.run_at(now).await;
    let symbols: BTreeSet<String> = fixture
        .remote
        .queries
        .lock()
        .unwrap()
        .iter()
        .flat_map(|query| {
            query["symbols"]
                .split(',')
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(symbols.len(), 62);
    let original = fixture.path(id);
    let generation = fixture.state.data.factor_cache().generation();
    for (mode, expected) in [
        (4, "all_symbols_failed"),
        (7, "invalid_response"),
        (5, "service"),
        (3, "authentication"),
    ] {
        fixture.remote.mode.store(mode, Ordering::Relaxed);
        assert!(service.queue(id, now));
        fixture.run_at(now).await;
        let status = fixture.status().await;
        assert_eq!(status[0]["error"], expected);
        assert_eq!(status[0]["state"], "failed");
        assert_eq!(fixture.path(id), original);
        assert!(Arc::ptr_eq(
            &generation,
            &fixture.state.data.factor_cache().generation()
        ));
        assert_eq!(fs::read_dir(original.parent().unwrap()).unwrap().count(), 1);
    }
    assert!(!service.queue(id, now));
}

#[tokio::test]
async fn minute_cadence_and_half_day_filter_drop_incomplete_or_extended_bars() {
    let fixture = Fixture::new().await;
    fixture.remote.mode.store(6, Ordering::Relaxed);
    let now = timestamp("2024-07-03T17:16:00Z");
    fixture
        .remote
        .sip_now
        .store(now.timestamp(), Ordering::Relaxed);
    connect(
        &fixture,
        "minute",
        "2024-07-03",
        Frequency::FifteenMinutes,
        Scope::WholeMarket,
        now,
    );
    fixture.run_at(now).await;
    let queries = fixture.remote.queries.lock().unwrap();
    assert!(!queries.is_empty());
    assert!(
        queries
            .iter()
            .all(|query| timestamp(&query["end"]) == timestamp("2024-07-03T17:00:00Z"))
    );
    drop(queries);
    let status = fixture.status().await;
    assert_eq!(status[0]["next_run"], "2024-07-03T17:31:00Z");
    assert!(
        fixture
            .state
            .alpaca
            .take_due(now + Duration::minutes(5))
            .is_none()
    );
    let rows = fs::read_to_string(fixture.path("minute").join("BRK.B.csv")).unwrap();
    assert_eq!(rows.lines().count(), 4, "{rows}");
    assert!(rows.contains("2024-07-03T13:30:00Z"));
    assert!(rows.contains("2024-07-03T16:45:00Z"));
    assert!(!rows.contains("2024-07-03T17:00:00Z"));
}

#[test]
fn daily_schedule_is_new_york_time_and_skips_calendar_gaps() {
    let calendar = ["2024-03-08", "2024-03-11", "2024-11-01", "2024-11-04"]
        .into_iter()
        .map(|date| date.parse().unwrap())
        .collect();
    for (before, next) in [
        ("2024-03-08T21:29:59Z", "2024-03-08T21:30:00Z"),
        ("2024-03-08T21:30:00Z", "2024-03-11T20:30:00Z"),
        ("2024-11-01T20:29:59Z", "2024-11-01T20:30:00Z"),
        ("2024-11-01T20:30:00Z", "2024-11-04T21:30:00Z"),
    ] {
        assert_eq!(
            next_daily(&calendar, None, timestamp(before)),
            Some(timestamp(next))
        );
    }
}

#[tokio::test]
async fn daily_launch_before_close_and_nontrading_wake_schedule_once() {
    let fixture = Fixture::new().await;
    fixture.remote.mode.store(1, Ordering::Relaxed);
    let launch = timestamp("2024-01-12T20:30:00Z");
    let close = timestamp("2024-01-12T21:30:00Z");
    connect(
        &fixture,
        "startup",
        "2024-01-01",
        Frequency::Daily,
        Scope::WholeMarket,
        launch,
    );
    fixture.run_at(launch).await;
    let first = fixture.path("startup");
    assert!(
        !fs::read_to_string(first.join("BRK.B.csv"))
            .unwrap()
            .contains("2024-01-12")
    );
    assert_eq!(
        fixture.status().await[0]["next_run"],
        "2024-01-12T21:30:00Z"
    );
    fixture.run_at(close).await;
    let second = fixture.path("startup");
    assert_ne!(first, second);
    assert!(
        fs::read_to_string(second.join("BRK.B.csv"))
            .unwrap()
            .contains("2024-01-12")
    );
    assert!(fixture.state.alpaca.take_due(close).is_none());
    assert!(
        fixture
            .state
            .alpaca
            .take_due(timestamp("2024-01-15T21:30:00Z"))
            .is_none()
    );
    assert_eq!(
        fixture.status().await[0]["next_run"],
        "2024-01-16T21:30:00Z"
    );
}

#[tokio::test]
async fn local_source_is_never_replaced_or_written() {
    let fixture = Fixture::new().await;
    let local = fixture.root.join("local.csv");
    let bytes = b"symbol,ts,open,high,low,close,volume\nUS:BRK.B,2024-01-08,1,1,1,1,1\n";
    fs::write(&local, bytes).unwrap();
    fs::write(fixture.root.join("registry.toml"), format!(
        "[sources.local]\nname='Local'\nmarket='US'\nfrequency='1d'\ntimezone='UTC'\ncurrency='USD'\nadjustment='raw'\nadapter='standard'\nlayout='long'\npath={:?}\n",
        local.to_str().unwrap()
    )).unwrap();
    fixture.state.data.reload().unwrap();
    let now = timestamp("2024-01-12T21:30:00Z");
    connect(
        &fixture,
        "local",
        "2024-01-01",
        Frequency::Daily,
        Scope::WholeMarket,
        now,
    );
    fixture.run_at(now).await;
    assert_eq!(fixture.status().await[0]["error"], "source_conflict");
    assert_eq!(fs::read(&local).unwrap(), bytes);
    assert_eq!(fixture.path("local"), local);
    assert!(!fixture.state.alpaca.root.exists());
}
