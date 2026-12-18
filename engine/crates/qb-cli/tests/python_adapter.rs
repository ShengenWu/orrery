#![cfg(unix)]

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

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
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!("qb-python-cli '{}' {nonce}", std::process::id()));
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
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec {} {} \"$@\"\n",
            shell_word(&python),
            shell_word(&sample)
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();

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
