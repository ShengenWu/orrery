mod common;

use std::{
    convert::Infallible,
    env, fs,
    future::poll_fn,
    path::{Path, PathBuf},
    process::Command,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use qb_schema::ChartBundle;
use qb_server::{EngineState, build_router};
use serde_json::{Value, json};

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(app: &Router, path: &str, payload: Option<Value>, expected: StatusCode) -> Value {
    let req = match payload {
        Some(payload) => Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string())),
        None => Request::get(path).body(Body::empty()),
    }
    .unwrap();
    async fn send(
        mut service: impl axum::ServiceExt<
            Request<Body>,
            Response = axum::response::Response,
            Error = Infallible,
        >,
        request: Request<Body>,
    ) -> axum::response::Response {
        poll_fn(|cx| service.poll_ready(cx)).await.unwrap();
        service.call(request).await.unwrap()
    }
    let response = send(app.clone().into_service(), req).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(
        status,
        expected,
        "{path}: {}",
        String::from_utf8_lossy(&body)
    );
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn standard_source_extensions_are_available_to_dsl() {
    const FIXTURE_ROOT: &str = "QB_STANDARD_NUMERIC_FIXTURE_ROOT";
    if let Some(root) = env::var_os(FIXTURE_ROOT) {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(exercise(&Path::new(&root).join("workspace")));
        return;
    }

    let workspace =
        Workspace(env::temp_dir().join(format!("qb-standard-numeric-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&workspace.0).unwrap();
    let root = workspace.0.canonicalize().unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "standard_source_extensions_are_available_to_dsl",
            "--nocapture",
        ])
        .env(FIXTURE_ROOT, &root)
        .env("QB_BIN", common::qb_binary())
        .env("QB_READ_CACHE_DIR", root.join("cache"))
        .env("QB_TRUSTED_WORKSPACES", root.join("trust.json"))
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

async fn exercise(root: &Path) {
    let data = root.join("bars");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        root.join("quant-bench.toml"),
        "[workspace]\nname = 'Standard numeric columns'\n",
    )
    .unwrap();
    let registry = root.join("global.toml");
    fs::write(
        &registry,
        "[universes.test]\nmarket = 'US'\ntype = 'static'\nsymbols = ['US:A', 'US:B']\n",
    )
    .unwrap();
    fs::write(
        data.join("prices.csv"),
        "symbol,ts,open,high,low,close,volume,pe_ttm\n\
         US:A,2024-01-02,10,10,10,10,100,20\n\
         US:B,2024-01-02,20,20,20,20,100,10\n\
         US:A,2024-01-03,10,10,10,10,100,5\n\
         US:B,2024-01-03,20,20,20,20,100,15\n\
         US:A,2024-01-04,10,10,10,10,100,\n\
         US:B,2024-01-04,20,20,20,20,100,15\n",
    )
    .unwrap();

    let app = build_router(EngineState::load_with_registry(root, &registry).unwrap());
    request(
        &app,
        "/api/v1/sources",
        Some(json!({
            "id": "prices", "name": "Prices", "market": "US", "frequency": "1d",
            "timezone": "America/New_York", "currency": "USD", "adjustment": "raw",
            "path": data, "adapter": "standard", "layout": "long"
        })),
        StatusCode::CREATED,
    )
    .await;
    request(
        &app,
        "/api/v1/factors",
        Some(json!({
            "id": "pe_rank", "name": "PE rank",
            "source": {"type": "dsl", "expression": "cs_rank(pe_ttm)"}
        })),
        StatusCode::CREATED,
    )
    .await;
    let chart: ChartBundle = serde_json::from_value(
        request(
            &app,
            "/api/v1/chart/US:A?source=prices&factor_id=pe_rank&universe=test",
            None,
            StatusCode::OK,
        )
        .await,
    )
    .unwrap();
    let [rank] = chart.sub_series.as_slice() else {
        panic!("expected one factor series");
    };
    assert_eq!(rank.id, "pe_rank");
    assert_eq!(
        rank.points
            .iter()
            .map(|point| point.value)
            .collect::<Vec<_>>(),
        [Some(0.75), Some(0.25), None],
    );
    let source = request(&app, "/api/v1/sources/prices", None, StatusCode::OK).await;
    assert_eq!(
        source["fields"],
        json!(["open", "high", "low", "close", "volume", "pe_ttm"])
    );
}
