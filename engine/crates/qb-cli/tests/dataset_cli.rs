use qb_schema::{DatasetInfo, sha256_hex};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!("qb-dataset-cli-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("quant-bench.toml"),
            "[workspace]\nname = 'Dataset CLI'\n[storage]\nstate_dir = 'custom state'\n",
        )
        .unwrap();
        Self(path)
    }

    fn registry(&self) -> PathBuf {
        self.0.join("registry.toml")
    }

    fn register(&self, file: &Path, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_qb"))
            .env("QB_REGISTRY", self.registry())
            .current_dir(&self.0)
            .args(["dataset", "register", "--id", "sectors", "--file"])
            .arg(file)
            .args(extra)
            .output()
            .unwrap()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn registered(output: Output) -> DatasetInfo {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn registers_pyarrow_stream_and_parquet_in_configured_state_dir() {
    let python = env::var_os("QB_PYTHON")
        .map(PathBuf::from)
        .or_else(|| {
            let stock =
                PathBuf::from(env::var_os("HOME")?).join("miniconda3/envs/stock/bin/python");
            stock.is_file().then_some(stock)
        })
        .unwrap_or_else(|| PathBuf::from("python3"));
    let workspace = Workspace::new();
    let arrow = workspace.0.join("input.arrow");
    let parquet = workspace.0.join("input.parquet");
    let generated = Command::new(&python).args(["-B", "-c", r#"
import datetime as dt
import sys
import pyarrow as pa
import pyarrow.parquet as pq

table = pa.table({
    'symbol': pa.array(['US:B', 'US:A', 'US:A']),
    'ts': pa.array([dt.date(2024, 1, 2), dt.date(2024, 1, 3), dt.date(2024, 1, 2)], type=pa.date32()),
    'my_sector': pa.array(['Finance', None, 'Tech']),
})
with pa.ipc.new_stream(sys.argv[1], table.schema) as writer:
    writer.write_table(table, max_chunksize=1)
table = table.set_column(2, 'my_sector', pa.array(['Group Two', None, 'Group One']))
pq.write_table(table, sys.argv[2])
print(f'{sys.executable} Python {sys.version.split()[0]} PyArrow {pa.__version__}')
"#]).arg(&arrow).arg(&parquet).output();
    let generated = match generated {
        Ok(output) => output,
        Err(error)
            if python == Path::new("python3") && error.kind() == std::io::ErrorKind::NotFound =>
        {
            eprintln!("skipping dataset CLI interop: python3 not found");
            return;
        }
        Err(error) => panic!("could not run {}: {error}", python.display()),
    };
    let stderr = String::from_utf8_lossy(&generated.stderr);
    if !generated.status.success()
        && stderr.lines().last() == Some("ModuleNotFoundError: No module named 'pyarrow'")
    {
        eprintln!(
            "skipping dataset CLI interop: {} has no PyArrow",
            python.display()
        );
        return;
    }
    assert!(generated.status.success(), "{}: {stderr}", python.display());
    eprintln!(
        "Dataset CLI interop with {}",
        String::from_utf8_lossy(&generated.stdout).trim()
    );

    let engine =
        qb_server::EngineState::load_with_registry(&workspace.0, &workspace.registry()).unwrap();
    assert!(engine.data.list_datasets().unwrap().is_empty());
    let output = workspace.register(&arrow, &["--workspace", workspace.0.to_str().unwrap()]);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line == "没有发现运行中的引擎，App 下次刷新时会读到改动")
    );
    let first = registered(output);
    assert_eq!(first.source, "cli");
    assert_eq!(first.row_count, 3);
    assert_eq!(first.fields, ["my_sector"]);
    assert_eq!(
        engine.data.get_dataset("sectors").unwrap(),
        Some(first.clone())
    );
    let dir = workspace.0.join("custom state/datasets/sectors");
    assert!(dir.join("dataset.toml").is_file());
    assert!(!workspace.0.join(".quant-bench").exists());
    assert_eq!(
        first.sha256,
        sha256_hex(&fs::read(dir.join("data.parquet")).unwrap())
    );

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (reloaded, observed) = std::sync::mpsc::channel();
    let root = workspace.0.clone();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(
        workspace.0.join("custom state/daemon.json"),
        serde_json::json!({"port":port}).to_string(),
    )
    .unwrap();
    let server = runtime.spawn(async move {
        let app = axum::Router::new()
            .route(
                "/api/v1/workspace",
                axum::routing::get(move || async move {
                    axum::Json(serde_json::json!({"root_dir": root}))
                }),
            )
            .route(
                "/api/v1/registry/reload",
                axum::routing::post(move || async move {
                    reloaded.send(()).unwrap();
                }),
            );
        axum::serve(listener, app).await.unwrap();
    });
    let second =
        registered(workspace.register(&parquet, &["--source", "vendor", "--name", "My groups"]));
    observed
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    server.abort();
    assert_eq!(second.source, "vendor");
    assert_eq!(second.name.as_deref(), Some("My groups"));
    assert_eq!(first.created_at, second.created_at);
    assert_ne!(first.sha256, second.sha256);
    let archived = dir.join("data.parquet");
    assert_eq!(second.sha256, sha256_hex(&fs::read(&archived).unwrap()));
    assert_eq!(engine.data.get_dataset("sectors").unwrap(), Some(second));
    let read_back = Command::new(&python)
        .args([
            "-B",
            "-c",
            r#"
import sys
import pyarrow.parquet as pq

labels = pq.read_table(sys.argv[1]).to_pydict()
assert labels['symbol'] == ['US:A', 'US:A', 'US:B'], labels
assert [day.day for day in labels['ts']] == [2, 3, 2], labels
assert labels['my_sector'] == ['Group One', None, 'Group Two'], labels
"#,
        ])
        .arg(archived)
        .output()
        .unwrap();
    assert!(
        read_back.status.success(),
        "{}",
        String::from_utf8_lossy(&read_back.stderr)
    );
}

#[test]
fn pinned_segment_cli_uses_snapshot_and_old_prices() {
    let workspace = Workspace::new();
    let dir = workspace.0.join("bars");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("bars.csv"),"symbol,ts,open,high,low,close,volume\nUS:ANT,2024-01-02,100,100,100,100,1000\nUS:SPY,2024-01-03,50,50,50,50,1000\nUS:ANT,2024-01-04,5,5,5,5,1000\n").unwrap();
    fs::write(workspace.registry(),format!("[sources.daily]\nname='daily'\nmarket='US'\nfrequency='1d'\ntimezone='America/New_York'\ncurrency='USD'\nadjustment='raw'\npath='{}'\nadapter='standard'\nlayout='long'\ngap_threshold_sessions=0\n",dir.display())).unwrap();
    let call = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_qb"))
            .current_dir(&workspace.0)
            .env("QB_REGISTRY", workspace.registry())
            .env("QB_BIN", env!("CARGO_BIN_EXE_qb"))
            .args(["source", "segments", "daily", "--symbol", "US:ANT"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
    };
    let result = call(&[]);
    let old = result["gaps"][0]["left_id"].as_str().unwrap();
    let chart = call(&[
        "--segment-id",
        old,
        "--snapshot",
        result["snapshot"].as_str().unwrap(),
    ]);
    assert_eq!(chart["candles"].as_array().unwrap().len(), 1);
    assert_eq!(chart["candles"][0]["close"], 100.);
}
