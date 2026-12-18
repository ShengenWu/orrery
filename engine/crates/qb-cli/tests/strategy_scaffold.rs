use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};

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
            eprintln!("skipping qb strategy scaffold Python test: python3 not found");
            return None;
        }
        Err(error) => panic!("could not run {}: {error}", python.display()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        && stderr.lines().last() == Some("ModuleNotFoundError: No module named 'pyarrow'")
    {
        eprintln!(
            "skipping qb strategy scaffold Python test: {} has no PyArrow",
            python.display()
        );
        return None;
    }
    assert!(output.status.success(), "{}: {stderr}", python.display());
    eprintln!(
        "running qb strategy scaffold Python test with {}",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Some(python)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let serial = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "qb-scaffold-{}-{nonce}-{serial}",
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

fn scaffold(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_qb"))
        .current_dir(root)
        .args(["strategy", "scaffold"])
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

const PYTHON_CHECK: &str = r#"
import importlib.util
import py_compile
import sys
from pathlib import Path

import pyarrow as pa
from quant_bench.strategy import Strategy

path = Path(sys.argv[1])
template = sys.argv[2]
py_compile.compile(str(path), cfile=sys.argv[3], doraise=True)
spec = importlib.util.spec_from_file_location('generated_strategy', path)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
classes = {'pairs': 'Pairs', 'rolling-ml': 'RollingML', 'mvo': 'MVO'}
algorithm = getattr(module, classes[template])()
assert isinstance(algorithm, Strategy)
print(f'{sys.executable} Python {sys.version.split()[0]} PyArrow {pa.__version__}: {template} compiled and loaded')

if template == 'rolling-ml':
    window = pa.table({
        'ts': [0, 0, 1, 1, 2],
        'symbol': ['A', 'B', 'A', 'B', 'A'],
        'close': [10.0, 20.0, 15.0, None, 30.0],
        'mom': [1.0, 2.0, 3.0, 4.0, 99.0],
        'volatility': [0.1, 0.2, 0.3, 0.4, 0.9],
    })
    assert algorithm.training_rows(window) == ([[1.0, 0.1], [3.0, 0.3]], [0.5, 1.0])
    print('rolling-ml: only matured, complete historical labels included')

if template != 'pairs':
    package = {'rolling-ml': 'lightgbm', 'mvo': 'cvxpy'}[template]
    if any(importlib.util.find_spec(dep) is None for dep in (package, 'numpy')):
        try:
            algorithm.on_bar(None)
        except ImportError as error:
            hint = f'python -m pip install {package} numpy'
            assert hint in str(error), str(error)
            print(f'{template}: actual missing-package error includes {hint}')
        else:
            raise AssertionError('expected missing-package error')
"#;

#[test]
fn generates_three_templates_and_loads_them_with_python() {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let dir = TempDir::new();
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sdk/python/src");
    for (template, id, lookback) in [
        ("pairs", "pair_A", 60),
        ("rolling-ml", "model-1", 260),
        ("mvo", "mvo", 63),
    ] {
        success(scaffold(
            &dir.0,
            &[
                "--lang",
                "python",
                "--template",
                template,
                "--name",
                id,
                "--out",
                id,
            ],
        ));
        let output = dir.0.join(id);
        let mut files: Vec<_> = fs::read_dir(&output)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        assert_eq!(files, ["README.md", "strategy.py", "strategy.toml"]);
        let source = fs::read_to_string(output.join("strategy.toml")).unwrap();
        assert!(source.contains("M7.1b"));
        let settings: toml::Table = toml::from_str(&source).unwrap();
        assert_eq!(settings["id"].as_str(), Some(id));
        assert_eq!(settings["name"].as_str(), Some(id));
        assert_eq!(settings["lang"].as_str(), Some("python"));
        assert_eq!(settings["template"].as_str(), Some(template));
        assert_eq!(
            settings["command"].as_array().unwrap(),
            &vec![
                toml::Value::from("python"),
                toml::Value::from("strategy.py")
            ]
        );
        assert_eq!(settings["lookback_bars"].as_integer(), Some(lookback));
        assert!(settings["fields"].is_array() && settings["factors"].is_array());
        assert!(!settings["params"].as_table().unwrap().is_empty());
        let checked = success(
            Command::new(&python)
                .env("PYTHONPATH", &sdk)
                .arg("-B")
                .args(["-c", PYTHON_CHECK])
                .arg(output.join("strategy.py"))
                .arg(template)
                .arg(dir.0.join(format!("{id}.pyc")))
                .output()
                .unwrap(),
        );
        print!("{checked}");
    }
}

#[test]
fn defaults_alias_validation_and_force() {
    let dir = TempDir::new();
    success(scaffold(&dir.0, &["--name", "default"]));
    let output = dir.0.join("strategies/default");
    assert!(
        fs::read_to_string(output.join("strategy.toml"))
            .unwrap()
            .contains("template = \"pairs\"")
    );
    fs::write(output.join("strategy.py"), "old strategy").unwrap();
    fs::write(output.join("keep.txt"), "unrelated").unwrap();
    let scaffold_args = ["--name", "default", "--template", "rolling_ml"];
    let existing = scaffold(&dir.0, &scaffold_args);
    assert!(!existing.status.success());
    assert!(String::from_utf8_lossy(&existing.stderr).contains("--force"));
    assert_eq!(
        fs::read_to_string(output.join("strategy.py")).unwrap(),
        "old strategy"
    );
    success(scaffold(
        &dir.0,
        &[&scaffold_args[..], &["--force"]].concat(),
    ));
    assert!(
        fs::read_to_string(output.join("strategy.py"))
            .unwrap()
            .contains("class RollingML")
    );
    assert!(
        fs::read_to_string(output.join("strategy.toml"))
            .unwrap()
            .contains("template = \"rolling-ml\"")
    );
    assert_eq!(
        fs::read_to_string(output.join("keep.txt")).unwrap(),
        "unrelated"
    );

    for invalid in ["../evil", "", "café"] {
        let error = scaffold(&dir.0, &["--name", invalid, "--out", "should-not-exist"]);
        assert!(!error.status.success());
        assert!(String::from_utf8_lossy(&error.stderr).contains("ASCII"));
        assert!(!dir.0.join("should-not-exist").exists());
    }
}

#[cfg(unix)]
#[test]
fn force_never_writes_through_existing_links() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new();
    let output = dir.0.join("target");
    fs::create_dir(&output).unwrap();
    symlink(&output, dir.0.join("linked-dir")).unwrap();
    let linked_dir = scaffold(
        &dir.0,
        &["--out", "linked-dir/", "--name", "fixed", "--force"],
    );
    assert!(!linked_dir.status.success());
    assert!(fs::read_dir(&output).unwrap().next().is_none());
    let outside = dir.0.join("outside");
    fs::write(&outside, "outside content").unwrap();
    fs::write(output.join("strategy.py"), "old strategy").unwrap();
    let config = output.join("strategy.toml");
    symlink(&outside, &config).unwrap();
    let args = ["--out", "target", "--name", "fixed", "--force"];
    let error = scaffold(&dir.0, &args);
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("cannot replace strategy file"));
    assert_eq!(
        fs::read_to_string(output.join("strategy.py")).unwrap(),
        "old strategy"
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside content");
    assert!(fs::symlink_metadata(&config).unwrap().is_symlink());
    fs::remove_file(&config).unwrap();
    fs::hard_link(&outside, &config).unwrap();
    success(scaffold(&dir.0, &args));
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside content");
    assert!(
        fs::read_to_string(config)
            .unwrap()
            .contains("id = \"fixed\"")
    );
}
