#![cfg(unix)]

use std::env;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use qb_data::{DataManager, UniverseSel};

fn python_with_pyarrow() -> Option<PathBuf> {
    let python = env::var_os("QB_PYTHON")
        .map(PathBuf::from)
        .or_else(|| {
            let stock =
                PathBuf::from(env::var_os("HOME")?).join("miniconda3/envs/stock/bin/python");
            stock.is_file().then_some(stock)
        })
        .unwrap_or_else(|| PathBuf::from("python3"));
    let output = match Command::new(&python)
        .args([
            "-B",
            "-c",
            "import platform, sys, pyarrow; print(sys.executable, platform.python_version(), 'PyArrow', pyarrow.__version__)",
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) if python == Path::new("python3") && error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping qb-cli Python integration: python3 not found");
            return None;
        }
        Err(error) => panic!("could not run {}: {error}", python.display()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && stderr.contains("No module named 'pyarrow'") {
        eprintln!(
            "skipping qb-cli Python integration: {} has no PyArrow",
            python.display()
        );
        return None;
    }
    assert!(output.status.success(), "{}: {stderr}", python.display());
    eprintln!(
        "running qb-cli Python integration with {}",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Some(python)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT_TEMP_DIR: AtomicUsize = AtomicUsize::new(0);

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let serial = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "qb-python-cli '{}' {nonce}-{serial}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shell_word(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

fn write_launcher(launcher: &Path, python: &Path, script: &Path) {
    fs::write(
        launcher,
        format!(
            "#!/bin/sh\nexec {} -B {} \"$@\"\n",
            shell_word(python),
            shell_word(script)
        ),
    )
    .unwrap();
    fs::set_permissions(launcher, fs::Permissions::from_mode(0o700)).unwrap();
}

fn require_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("debug from user code"));
}

#[test]
fn qb_source_test_validates_python_adapter() {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let qb = env!("CARGO_BIN_EXE_qb");
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sdk/python");
    let source = sdk.join("src");
    let temp = TempDir::new();
    let sample = temp.0.join("sample 'adapter'.py");
    fs::copy(sdk.join("examples/sample_adapter.py"), &sample).unwrap();
    let launcher = temp.0.join("adapter wrapper");
    write_launcher(&launcher, &python, &sample);

    let raw = temp.0.join("raw data");
    fs::create_dir(&raw).unwrap();
    let registry = temp.0.join("registry.toml");
    let isolated = temp.0.join("isolated-sentinel.toml");
    fs::write(&isolated, "sentinel").unwrap();
    for frequency in ["1d", "4h"] {
        let registry_contents = format!(
            r#"[sources.sample]
name = "Sample"
market = "US"
frequency = "{frequency}"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = {raw}
adapter = {launcher}
"#,
            raw = toml::Value::String(raw.to_str().unwrap().into()),
            launcher = toml::Value::String(launcher.to_str().unwrap().into()),
        );
        fs::write(&registry, registry_contents).unwrap();
        let direct = Command::new(qb)
            .args(["source", "test", "sample", "--json"])
            .env("QB_REGISTRY", &registry)
            .env("PYTHONPATH", &source)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap();
        require_success(&direct);
        let report: serde_json::Value = serde_json::from_slice(&direct.stdout).unwrap();
        assert_eq!(report["ok"], true);
        assert_eq!(report["description"]["frequency"], frequency);
        assert_eq!(report["instruments"], 2);
        let samples = report["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 3);
        let rows = if frequency == "1d" {
            [3, 3, 6]
        } else {
            [6, 6, 12]
        };
        for (sample, count) in samples.iter().zip(rows) {
            assert_eq!(sample["rows"], count);
        }
        eprintln!("verified qb source test {frequency}: {rows:?} sample rows");

        let from_python = Command::new(&python)
            .arg(&sample)
            .args(["test", "--path"])
            .arg(&raw)
            .args(["--frequency", frequency])
            .env("QB_BIN", qb)
            .env("QB_REGISTRY", &isolated)
            .env("PYTHONPATH", &source)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap();
        require_success(&from_python);
        let report = String::from_utf8(from_python.stdout).unwrap();
        assert!(report.contains("RESULT: PASS"), "{report}");
        assert!(report.contains(&format!("US {frequency} ")), "{report}");
        assert_eq!(fs::read_to_string(&isolated).unwrap(), "sentinel");
        eprintln!("verified sample_adapter.py test {frequency}: RESULT: PASS");
    }
}

const EVENT_ADAPTER: &str = r#"
from datetime import datetime, timezone

import pyarrow as pa

from quant_bench import Adapter, EventSink, InstrumentEntry, ReadRequest, SourceDescription, run

SYMBOL = "US:AAPL"


def at(day, hour):
    return datetime(2024, 1, day, hour, tzinfo=timezone.utc)


class Events(Adapter):
    def __init__(self, args):
        self.mode = args.get("mode")

    def describe(self):
        return SourceDescription(
            "US", "events", "UTC", "USD", "raw", ["eps"], "by_symbol", ["rating"], kind="events"
        )

    def instruments(self):
        return [InstrumentEntry(SYMBOL, "2024-01-02", "2024-01-04")]

    def read(self, req, sink):
        raise AssertionError("an event source must use read_events")

    def read_events(self, req: ReadRequest, sink: EventSink) -> None:
        print("debug from user code")
        delayed = self.mode == "delay"
        if delayed:
            sink.omit_available_at()
        if not req.wants_symbol(SYMBOL):
            return
        rows = [
            (at(2, 21), at(3, 21), 7.0, "released"),
            (at(2, 20), at(3, 20), 2.0, None),
            (at(3, 20) if delayed else at(2, 21), at(4, 20), -3.0, "updated"),
        ]
        if self.mode == "invalid":
            rows[0] = (at(2, 21), at(2, 20), 7.0, "released")
        schema = sink.schema
        columns = {field.name: [] for field in schema}
        for event_time, available_at, eps, rating in rows:
            visible_date = (event_time if delayed else available_at).date().isoformat()
            if not req.wants_date(visible_date):
                continue
            row = dict(symbol=SYMBOL, event_time=event_time, available_at=available_at,
                       eps=eps, rating=rating)
            for name in columns:
                columns[name].append(row[name])
        sink.write_batch(pa.RecordBatch.from_arrays(list(columns.values()), schema=schema))


run(Events)
"#;

#[test]
fn python_events_align_explicit_revisions_and_delayed_availability() {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let qb = env!("CARGO_BIN_EXE_qb");
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sdk/python");
    let temp = TempDir::new();
    let script = temp.0.join("events 'fixture'.py");
    fs::write(&script, EVENT_ADAPTER).unwrap();
    let events = temp.0.join("event adapter");
    write_launcher(&events, &python, &script);
    let bars = temp.0.join("bars adapter");
    let bars_script = temp.0.join("sample_adapter.py");
    fs::copy(sdk.join("examples/sample_adapter.py"), &bars_script).unwrap();
    write_launcher(&bars, &python, &bars_script);
    symlink(sdk.join("src/quant_bench"), temp.0.join("quant_bench")).unwrap();

    let registry = temp.0.join("registry.toml");
    for mode in ["explicit", "delay"] {
        let delay = if mode == "delay" { "delay = '1d'" } else { "" };
        fs::write(
            &registry,
            format!(
                r#"[sources.bars]
name = "Bars"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "raw"
path = {path}
adapter = {bars}

[sources.events]
name = "Events"
kind = "events"
market = "US"
frequency = "events"
timezone = "UTC"
currency = "USD"
adjustment = "raw"
path = {path}
adapter = {events}
mode = "{mode}"
{delay}
"#,
                path = toml::Value::String(temp.0.to_str().unwrap().into()),
                bars = toml::Value::String(bars.to_str().unwrap().into()),
                events = toml::Value::String(events.to_str().unwrap().into()),
            ),
        )
        .unwrap();
        let direct = Command::new(qb)
            .args(["source", "test", "events", "--json"])
            .current_dir(&temp.0)
            .env("QB_REGISTRY", &registry)
            .output()
            .unwrap();
        require_success(&direct);
        let report: serde_json::Value = serde_json::from_slice(&direct.stdout).unwrap();
        assert_eq!(report["ok"], true);
        assert_eq!(report["description"]["kind"], "events");
        let samples = report["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|sample| sample["rows"] == 3));

        let mut command = Command::new(&python);
        command
            .arg(&script)
            .args(["test", "--path"])
            .arg(&temp.0)
            .args(["--mode", mode])
            .current_dir(&temp.0)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("QB_BIN", qb);
        if mode == "delay" {
            let missing_delay = command.output().unwrap();
            let report = String::from_utf8(missing_delay.stdout).unwrap();
            assert_eq!(missing_delay.status.code(), Some(1), "{report}");
            assert!(
                report.contains("available_at") && report.contains("RESULT: FAIL"),
                "{report}"
            );
            eprintln!("verified Python event self-test rejects omitted available_at without delay");
            command.args(["--delay", "1d"]);
        }
        let self_test = command.output().unwrap();
        require_success(&self_test);
        let report = String::from_utf8(self_test.stdout).unwrap();
        assert!(report.contains("RESULT: PASS"), "{report}");
        eprintln!(
            "verified qb source test and Python event self-test ({mode}): RESULT: PASS, 3 rows per sample"
        );

        let data = DataManager::open(&registry).unwrap();
        let panel = data
            .factor_panel_at(
                "bars",
                &UniverseSel::Symbols(vec!["US:AAPL".into()]),
                Some("2024-01-02"),
                Some("2024-01-04"),
                &[],
                &["eps".into(), "rating".into(), "rating_count".into()],
                None,
            )
            .unwrap();
        assert_eq!(panel.n_dates(), 3);
        assert_eq!(panel.bar_ends[1], 1704315600000); // Jan 3, 21:00 UTC
        let symbol = panel.symbol_to_idx["US:AAPL"];
        let cells = [0, 1, 2].map(|bar| panel.idx(bar, symbol));
        let eps = cells.map(|cell| panel.extra["eps"][cell]);
        let eps_count = cells.map(|cell| panel.extra["eps_count"][cell]);
        let rating = cells.map(|cell| panel.categorical["rating"].get(cell));
        let rating_count = cells.map(|cell| panel.extra["rating_count"][cell]);
        assert!(eps[0].is_nan(), "{mode}: {eps:?}");
        assert_eq!(eps[1..], [7.0, -3.0], "{mode}");
        assert_eq!(eps_count, [0.0, 2.0, 1.0], "{mode}");
        assert_eq!(rating, [None, Some("released"), Some("updated")], "{mode}");
        assert_eq!(rating_count, [0.0, 1.0, 1.0], "{mode}");
        eprintln!(
            "verified Python event PIT ({mode}): eps={eps:?}, eps_count={eps_count:?}, rating_count={rating_count:?}"
        );
    }

    let invalid = Command::new(&python)
        .arg(&script)
        .args(["test", "--path"])
        .arg(&temp.0)
        .args(["--mode", "invalid"])
        .current_dir(&temp.0)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("QB_BIN", qb)
        .output()
        .unwrap();
    let report = String::from_utf8(invalid.stdout).unwrap();
    assert_eq!(invalid.status.code(), Some(1), "{report}");
    assert!(
        report.contains("available_at must be at or after event_time"),
        "{report}"
    );
    assert!(report.contains("RESULT: FAIL"), "{report}");
    eprintln!("verified Python event self-test rejects available_at before event_time");
}
