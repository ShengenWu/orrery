mod common;
use common::qb_binary;

use axum::{
    Router, ServiceExt,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use qb_schema::{
    AccountingMode, Actor, BacktestRunSummary, DatasetInfo, DsrReport, DsrSegment, EquityPoint,
    Finding, Hypothesis, HypothesisDetail, ReplayResult, Timeframe, TradeRecord, TradeSide,
};
use qb_server::{EngineState, build_router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    future::poll_fn,
    path::{Path, PathBuf},
    process::Command,
};

const TEST_ROOT: &str = "QB_DEMO_WORKSPACE_TEST_ROOT";
const DATASET: &str = "demo_sector";
const RUNS: &str = "/api/v1/runs";
const HYPOTHESES: &str = "/api/v1/hypotheses";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Include directories so that even an empty runtime directory changes the snapshot.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn scan(root: &Path, dir: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let file_type = entry.file_type().unwrap();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if file_type.is_dir() {
                entries.insert(relative, None);
                scan(root, &path, entries);
            } else {
                assert!(file_type.is_file(), "unexpected fixture entry: {path:?}");
                entries.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut entries = BTreeMap::new();
    scan(root, root, &mut entries);
    entries
}

#[test]
fn locates_qb_in_cargo_profiles() {
    let root = TempDir(env::temp_dir().join(format!("qb-locate-{}", uuid::Uuid::new_v4())));
    let qb = format!("qb{}", env::consts::EXE_SUFFIX);
    let tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
    let file = |path: &Path, bytes: &[u8]| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    for profile in ["prebuilt/debug", "prebuilt/aarch64-apple-darwin/release", "custom-target/custom-profile"] {
        let profile = root.0.join(profile);
        file(&profile.join(".cargo-lock"), b"");
        for suffix in ["deps/test-bin", "build/qb-server/abc/out/test-bin", "test-bin"] {
            let exe = profile.join(suffix);
            file(&exe, b"");
            let candidate = profile.join(&qb);
            assert_eq!(common::locate_qb_from(&exe), None);
            file(&candidate, b"profile");
            assert_eq!(common::locate_qb_from(&exe), Some(candidate.clone()));
            fs::remove_file(candidate).unwrap();
        }
    }
    for (target, profile) in [("tagged", "debug"), ("tagged2", "aarch64-apple-darwin/release"), ("tagged3", "custom-long-profile-name")] {
        let target = root.0.join(target);
        file(&target.join("CACHEDIR.TAG"), tag);
        let profile = target.join(profile);
        let exe = profile.join("build/pkg/hash/out/test-bin");
        file(&exe, b"");
        file(&profile.join(&qb), b"");
        assert_eq!(common::locate_qb_from(&exe), Some(profile.join(&qb)));
    }
    let target = root.0.join("invalid");
    let exe = target.join("debug/deps/test-bin");
    file(&exe, b"");
    file(&target.join("debug").join(&qb), b"");
    assert_eq!(common::locate_qb_from(&exe), None);
    file(&target.join("CACHEDIR.TAG"), b"Signature: wrong\n");
    assert_eq!(common::locate_qb_from(&exe), None);
    let outer = root.0.join("sim/usr/local/bin");
    file(&outer.join(&qb), b"decoy");
    let exe = outer.join("build/project/target/debug/other/test");
    file(&exe, b"");
    assert_eq!(common::locate_qb_from(&exe), None);
    let profile = root.0.join("nested/target/debug");
    let exe = profile.join("build/deps/abc/out/test-bin");
    file(&exe, b"");
    file(&profile.join(".cargo-lock"), b"");
    file(&profile.join("build").join(&qb), b"decoy");
    assert_eq!(common::locate_qb_from(&exe), None);
    file(&profile.join(&qb), b"");
    assert_eq!(common::locate_qb_from(&exe), Some(profile.join(&qb)));
    let inner = profile.join("build/deps");
    file(&inner.join(".cargo-lock"), b"");
    assert_eq!(common::locate_qb_from(&exe), None);
}

#[test]
fn demo_workspace_end_to_end() {
    if let Some(root) = env::var_os(TEST_ROOT) {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(exercise(Path::new(&root)));
        return;
    }

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../examples/demo-workspace");
    let before = snapshot(&source);
    let bytes: usize = before.values().flatten().map(Vec::len).sum();
    assert!(bytes <= 512_000, "demo workspace has {bytes} bytes");
    assert!(before.keys().all(|path| {
        !path.starts_with(".quant-bench") && path.extension().is_none_or(|ext| ext != "sqlite")
    }));
    let root = TempDir(env::temp_dir().join(format!("qb-demo-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    for name in ["http", "parquet"] {
        let copy = root.0.join(name);
        fs::create_dir(&copy).unwrap();
        for (path, bytes) in &before {
            let dest = copy.join(path);
            match bytes {
                Some(bytes) => fs::write(dest, bytes).unwrap(),
                None => fs::create_dir(dest).unwrap(),
            }
        }
    }
    let tmp = root.0.join("tmp");
    fs::create_dir(&tmp).unwrap();

    // Set isolation only in the child test process and its adapter/CLI descendants.
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", "demo_workspace_end_to_end", "--nocapture"])
        .env(TEST_ROOT, &root.0)
        .env("QB_BIN", qb_binary())
        .env("QB_REGISTRY", root.0.join("global.toml"))
        .env("QB_READ_CACHE_DIR", root.0.join("read-cache"))
        .env(
            "QB_TRUSTED_WORKSPACES",
            root.0.join("trusted-workspaces.json"),
        )
        .env("TMPDIR", tmp)
        .env_remove("QB_PYTHON")
        .output()
        .unwrap();

    let after = snapshot(&source);
    assert!(
        before == after,
        "the demo source tree changed during the test"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for line in stdout.lines().filter(|line| line.starts_with("demo: ")) {
        println!("{line}");
    }
}

async fn exercise(root: &Path) {
    let workspace = root.join("http").canonicalize().unwrap();
    let state = EngineState::load(&workspace).unwrap();
    let registry = state.data.registry();
    assert_eq!(registry.sources.len(), 2);
    for source in registry.sources.values() {
        assert_eq!(source.adapter, "standard");
        assert_eq!(source.adapter_args["layout"].as_str(), Some("long"));
        assert!(Path::new(&source.path).starts_with(workspace.join("data")));
    }
    let router = build_router(state);
    let upload = Request::post(format!("/api/v1/datasets?id={DATASET}&source=demo"))
        .header("content-type", "application/vnd.apache.arrow.stream")
        .body(Body::from(
            fs::read(workspace.join("data/demo_sector.arrow")).unwrap(),
        ))
        .unwrap();
    let ipc: DatasetInfo = request(&router, upload, StatusCode::CREATED).await;
    let parquet_workspace = root.join("parquet");
    let output = Command::new(qb_binary())
        .current_dir(&parquet_workspace)
        .args([
            "dataset",
            "register",
            "--workspace",
            ".",
            "--id",
            DATASET,
            "--source",
            "demo",
            "--file",
            "data/demo_sector.parquet",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parquet: DatasetInfo = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(ipc.id, DATASET);
    assert_eq!(ipc.fields, ["sector"]);
    assert_eq!(ipc.row_count, 10);
    assert_eq!(
        (&ipc.sha256, ipc.row_count, &ipc.fields),
        (&parquet.sha256, parquet.row_count, &parquet.fields)
    );
    println!(
        "demo: Dataset Parquet = HTTP IPC, {} rows, {:?}, SHA-256 {}",
        ipc.row_count, ipc.fields, ipc.sha256
    );

    for factor in serde_json::from_slice::<Vec<Value>>(
        &fs::read(workspace.join("specs/factors.json")).unwrap(),
    )
    .unwrap()
    {
        let registered: Value = post(
            &router,
            "/api/v1/factors",
            &factor,
            Actor::Human,
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(registered["id"], factor["id"]);
    }

    let (rank, _) = run(
        &router,
        &workspace,
        "01_rank_multifactor.json",
        Actor::Human,
    )
    .await;
    assert_eq!(rank.source_id, "demo_us_daily");
    assert_eq!(rank.universe_id, "demo_us_8");
    assert_eq!(rank.benchmark, "US:BENCH");
    assert_eq!(rank.execution.accounting, Some(AccountingMode::Shares));
    assert!(rank.execution.constraints.unwrap().preset);
    replay(&router, &rank.run_id).await;

    let (turtle, trades) = run(&router, &workspace, "02_rule_turtle_4h.json", Actor::Human).await;
    assert_eq!(turtle.source_id, "demo_crypto_hourly");
    assert_eq!(turtle.universe_id, "demo_crypto_4");
    assert_eq!(turtle.benchmark, "CRYPTO:COIN_A");
    assert_eq!(turtle.timeframe, Some(Timeframe::H4));
    let entries = trades
        .iter()
        .filter(|trade| trade.side == TradeSide::Buy && trade.reason == "entry_rule")
        .count();
    let exits = trades
        .iter()
        .filter(|trade| {
            trade.side == TradeSide::Sell
                && trade.weight_after.abs() < 1e-12
                && (trade.reason == "rule_exit" || trade.reason == "stop:0")
        })
        .count();
    assert!(
        entries > 0 && exits > 0,
        "Turtle entries: {entries}, exits: {exits}"
    );
    let reasons: BTreeSet<_> = trades.iter().map(|trade| trade.reason.as_str()).collect();
    println!("demo: Turtle entries {entries}, full exits {exits}, reasons {reasons:?}");
    replay(&router, &turtle.run_id).await;

    let hypothesis: Hypothesis = post(
        &router,
        HYPOTHESES,
        &spec(&workspace, "03_research_hypothesis.json"),
        Actor::Human,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!((hypothesis.oos_budget, hypothesis.oos_used), (1, 0));
    let (research, _) = run(
        &router,
        &workspace,
        "03_research_oos_momentum.json",
        Actor::Agent,
    )
    .await;
    assert_eq!(research.actor, Some(Actor::Agent));
    assert_eq!(
        research.hypothesis_id.as_deref(),
        Some(hypothesis.id.as_str())
    );
    assert!(research.window.has_oos());
    assert!(research.metrics.out_of_sample.trade_count > 0);
    assert_eq!(research.snooping_guard.oos_access_count, 1);
    let hypothesis_path = format!("{HYPOTHESES}/{}", hypothesis.id);
    let detail: HypothesisDetail = get(&router, &hypothesis_path).await;
    assert_eq!(
        (detail.hypothesis.oos_budget, detail.hypothesis.oos_used),
        (1, 1)
    );
    assert_eq!(detail.run_ids, [research.run_id.as_str()]);

    let report: DsrReport = get(
        &router,
        &format!("{RUNS}/{}/dsr?segment=out_of_sample", research.run_id),
    )
    .await;
    assert_eq!(report.run_id, research.run_id);
    assert_eq!(report.segment, DsrSegment::OutOfSample);
    assert!(report.bars > 2 && report.bar_sharpe.is_some());

    let mut finding_spec = spec(&workspace, "03_research_finding.json");
    finding_spec["run_ids"] = json!([research.run_id]);
    let finding: Finding = post(
        &router,
        &format!("{hypothesis_path}/findings"),
        &finding_spec,
        Actor::Human,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(finding.hypothesis_id, hypothesis.id);
    assert_eq!(finding.run_ids, [research.run_id.as_str()]);
    println!(
        "demo: agent OOS used {}/{}, OOS trades {}, DSR bars {} / effective {:?}, Finding {} linked to {}",
        detail.hypothesis.oos_used,
        detail.hypothesis.oos_budget,
        research.metrics.out_of_sample.trade_count,
        report.bars,
        report.effective_dsr,
        finding.id,
        research.run_id,
    );
    replay(&router, &research.run_id).await;
}

fn spec(workspace: &Path, name: &str) -> Value {
    serde_json::from_slice(&fs::read(workspace.join("specs").join(name)).unwrap()).unwrap()
}

async fn run(
    router: &Router,
    workspace: &Path,
    name: &str,
    actor: Actor,
) -> (BacktestRunSummary, Vec<TradeRecord>) {
    let run: BacktestRunSummary = post(
        router,
        RUNS,
        &spec(workspace, name),
        actor,
        StatusCode::CREATED,
    )
    .await;
    let equity: Vec<EquityPoint> = get(router, &format!("{RUNS}/{}/equity", run.run_id)).await;
    let trades: Vec<TradeRecord> = get(router, &format!("{RUNS}/{}/trades", run.run_id)).await;
    assert!(equity.len() > 1, "{name}");
    assert!(!trades.is_empty(), "{name}");
    assert!(
        trades
            .iter()
            .all(|trade| trade.quantity.is_some_and(|qty| qty.abs() > 0.0)),
        "{name}"
    );
    println!(
        "demo: {name}, {} equity points, {} filled trades, run {}",
        equity.len(),
        trades.len(),
        run.run_id
    );
    (run, trades)
}

async fn replay(router: &Router, run_id: &str) {
    let replay: ReplayResult = post(
        router,
        &format!("{RUNS}/{run_id}/replay"),
        &json!({}),
        Actor::Human,
        StatusCode::CREATED,
    )
    .await;
    assert!(replay.reproduced && replay.evidence_verified, "{replay:?}");
    println!(
        "demo: run {run_id}, replay {} reproduced",
        replay.replay_run_id
    );
}

async fn get<T: DeserializeOwned>(router: &Router, path: &str) -> T {
    request(
        router,
        Request::get(path).body(Body::empty()).unwrap(),
        StatusCode::OK,
    )
    .await
}

async fn post<T: DeserializeOwned>(
    router: &Router,
    path: &str,
    spec: &Value,
    actor: Actor,
    expected: StatusCode,
) -> T {
    let mut http = Request::post(path).header("content-type", "application/json");
    if actor == Actor::Agent {
        http = http.header("x-qb-actor", "agent");
    }
    let http = http.body(Body::from(spec.to_string())).unwrap();
    request(router, http, expected).await
}

async fn request<T: DeserializeOwned>(
    router: &Router,
    request: Request<Body>,
    expected: StatusCode,
) -> T {
    let uri = request.uri().clone();
    let mut service = router.clone().into_service();
    async fn send(
        service: &mut impl ServiceExt<
            Request<Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
        request: Request<Body>,
    ) -> axum::response::Response {
        poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
        service.call(request).await.unwrap()
    }
    let (parts, body) = send(&mut service, request).await.into_parts();
    let body = to_bytes(body, 4 * 1024 * 1024).await.unwrap();
    assert_eq!(
        parts.status,
        expected,
        "{uri}: {}",
        String::from_utf8_lossy(&body)
    );
    serde_json::from_slice(&body).unwrap_or_else(|err| panic!("{uri}: {err}"))
}
