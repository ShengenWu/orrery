#![cfg(unix)]

#[path = "../../qb-cli/src/scaffold.rs"]
mod scaffold;

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_schema::SchemaRef;
use qb_schema::{Timeframe, TradeSide};
use qb_strategy_host::{
    BarHeader, End, Handshake, HostConfig, PROTOCOL_VERSION, PortfolioSnapshot, StepDecision,
    StrategyCapability, StrategyHost, StrategyOrder, StrategyOrderKind, StrategyTimeInForce,
    bar_slice_schema,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};

fn sdk() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../sdk/python")
        .canonicalize()
        .unwrap()
}

fn python_with_pyarrow() -> Option<&'static Path> {
    static PYTHON: OnceLock<Option<PathBuf>> = OnceLock::new();
    PYTHON.get_or_init(probe_python).as_deref()
}

fn probe_python() -> Option<PathBuf> {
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
            eprintln!("skipping qb-strategy-host Python SDK integration: python3 not found");
            return None;
        }
        Err(error) => panic!("could not run {}: {error}", python.display()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        && stderr.lines().last() == Some("ModuleNotFoundError: No module named 'pyarrow'")
    {
        eprintln!(
            "skipping qb-strategy-host Python SDK integration: {} has no PyArrow",
            python.display()
        );
        return None;
    }
    assert!(output.status.success(), "{}: {stderr}", python.display());
    eprintln!(
        "running qb-strategy-host Python SDK integration with {}",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Some(python)
}

fn worker(python: &Path, args: Vec<String>) -> HostConfig {
    let python = python.to_str().expect("Python path must be valid UTF-8");
    let mut config = HostConfig::new([vec![python.into(), "-B".into()], args].concat());
    config
        .env
        .insert("PYTHONPATH".into(), sdk().join("src").display().to_string());
    config
}

fn hello(timeframe: Timeframe, symbols: &[&str], factors: &[&str], lookback: usize) -> Handshake {
    Handshake {
        protocol_version: PROTOCOL_VERSION,
        timeframe,
        symbols: symbols.iter().map(|name| (*name).into()).collect(),
        fields: vec!["close".into(), "industry".into()],
        categorical_fields: vec!["industry".into()],
        factors: factors.iter().map(|name| (*name).into()).collect(),
        lookback_bars: lookback,
        params: BTreeMap::new(),
        seed: Some(7),
    }
}

fn header(range: [usize; 2], stream: bool, added: &[&str], removed: &[&str]) -> BarHeader {
    BarHeader {
        bar_index: range[1],
        bar_range: range,
        stream,
        positions: BTreeMap::new(),
        portfolio: PortfolioSnapshot {
            bar_label: format!("bar-{}", range[1]),
            nav: 100.0,
            cash: 100.0,
            drawdown: 0.0,
            gross: 0.0,
            net: 0.0,
        },
        membership_added: added.iter().map(|name| (*name).into()).collect(),
        membership_removed: removed.iter().map(|name| (*name).into()).collect(),
        state: BTreeMap::new(),
    }
}

fn end(index: usize) -> End {
    End {
        final_bar_index: Some(index),
        reason: "complete".into(),
    }
}

fn schema(hello: &Handshake) -> SchemaRef {
    bar_slice_schema(
        hello.timeframe,
        &hello.fields,
        &hello.categorical_fields,
        &hello.factors,
        false,
    )
}

#[derive(Clone, Copy)]
struct Row {
    ts: i32,
    symbol: &'static str,
    close: Option<f64>,
    score: Option<f64>,
}

fn batch(hello: &Handshake, rows: &[Row]) -> RecordBatch {
    let ts: ArrayRef = match hello.timeframe {
        Timeframe::D1 | Timeframe::W1 => {
            Arc::new(Date32Array::from_iter_values(rows.iter().map(|row| row.ts)))
        }
        Timeframe::H4 => Arc::new(
            TimestampMillisecondArray::from_iter_values(
                rows.iter().map(|row| i64::from(row.ts) * 14_400_000),
            )
            .with_timezone("UTC"),
        ),
    };
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|row| row.symbol),
        )),
        ts,
        Arc::new(Float64Array::from_iter(rows.iter().map(|row| row.close))),
    ];
    if !hello.categorical_fields.is_empty() {
        columns.push(Arc::new(StringArray::from_iter(
            rows.iter().map(|row| (row.symbol != "D").then_some("tech")),
        )));
    }
    if !hello.factors.is_empty() {
        columns.push(Arc::new(Float64Array::from_iter(
            rows.iter().map(|row| row.score),
        )));
    }
    RecordBatch::try_new(schema(hello), columns).unwrap()
}

fn weights(decision: StepDecision) -> BTreeMap<String, f64> {
    match decision {
        StepDecision::TargetWeights {
            weights,
            next_wakeup_bars: None,
            ..
        } => weights,
        other => panic!("unexpected decision: {other:?}"),
    }
}

fn native_top_n(rows: &[Row], members: &BTreeSet<&str>, n: usize) -> BTreeMap<String, f64> {
    let mut candidates: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let score = row.score?;
            (members.contains(row.symbol) && score.is_finite() && row.close?.is_finite())
                .then_some((row.symbol, score))
        })
        .collect();
    candidates.sort_by(|(left_symbol, left), (right_symbol, right)| {
        right
            .partial_cmp(left)
            .unwrap()
            .then_with(|| left_symbol.cmp(right_symbol))
    });
    candidates.truncate(n);
    let count = candidates.len() as f64;
    candidates
        .into_iter()
        .map(|(symbol, _)| (symbol.into(), 1.0 / count))
        .collect()
}

fn top_n(timeframe: Timeframe) {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let symbols = ["D", "C", "B", "A"];
    let mut hello = hello(timeframe, &symbols, &["score"], 2);
    hello.params.insert("n".into(), json!(2));
    let mut host = StrategyHost::spawn(worker(
        python,
        vec![
            sdk()
                .join("examples/top_n_strategy.py")
                .display()
                .to_string(),
        ],
    ))
    .unwrap();
    let ack = host.handshake(&hello).unwrap();
    assert_eq!(ack.capability, StrategyCapability::TargetWeights);
    assert_eq!(ack.declared_params, ["n"]);
    assert!(
        ack.packages
            .iter()
            .any(|package| package.starts_with("pyarrow=="))
    );

    let panel: Vec<Vec<Row>> = [
        [Some(-2.0), Some(0.0), Some(4.0), Some(1.0)],
        [Some(1.0), Some(0.0), Some(1.0), Some(1.0)],
        [Some(100.0), Some(7.0), Some(7.0), Some(7.0)],
        [Some(1.0), Some(3.0), Some(50.0), Some(2.0)],
        [Some(f64::NAN), None, Some(f64::INFINITY), Some(7.0)],
        [Some(0.0), Some(2.0), Some(3.0), Some(1.0)],
        [Some(2.0), Some(2.0), Some(1.0), Some(9.0)],
        [Some(20.0), Some(5.0), Some(1.0), Some(5.0)],
        [Some(2.0), Some(3.0), Some(4.0), Some(5.0)],
        [Some(1.0), Some(5.0), Some(3.0), Some(2.0)],
    ]
    .into_iter()
    .enumerate()
    .map(|(ts, scores)| {
        symbols
            .into_iter()
            .zip(scores)
            .map(|(symbol, score)| Row {
                ts: ts as i32,
                symbol,
                close: match (ts, symbol) {
                    (3, "C") => None,
                    (4, "A") => Some(f64::NEG_INFINITY),
                    _ => Some(10.0 + ts as f64),
                },
                score,
            })
            .collect()
    })
    .collect();

    // (header, timestamps sent, latest timestamp expected after this step)
    let steps = [
        (
            header([0, 2], true, &["A", "B", "C"], &[]),
            &[2, 0, 1][..],
            2,
        ),
        (header([3, 3], true, &["D"], &["B"]), &[3][..], 3),
        (header([4, 4], true, &[], &[]), &[4][..], 4),
        (header([5, 6], true, &["B"], &["A"]), &[6, 5][..], 6),
        (header([7, 7], false, &["A"], &["C"]), &[][..], 6),
        (header([7, 7], true, &["C"], &["D"]), &[7][..], 7),
        (header([8, 8], true, &[], &["A", "B", "C"]), &[][..], 7),
        (header([9, 9], true, &["B", "D"], &[]), &[9][..], 9),
    ];
    let mut members = BTreeSet::new();
    for (header, sent, latest) in steps {
        for symbol in &header.membership_removed {
            members.remove(symbol.as_str());
        }
        for symbol in &header.membership_added {
            members.insert(
                symbols
                    .iter()
                    .copied()
                    .find(|known| *known == symbol.as_str())
                    .unwrap(),
            );
        }
        // The initial and catch-up frames contain out-of-order timestamps, and
        // every nonempty frame splits one timestamp across two or more batches.
        let rows: Vec<_> = sent
            .iter()
            .flat_map(|&ts| panel[ts].iter().copied())
            .collect();
        let batches: Vec<_> = rows.chunks(3).map(|chunk| batch(&hello, chunk)).collect();
        let actual = weights(host.step(&header, &schema(&hello), &batches).unwrap());
        let expected = native_top_n(&panel[latest], &members, 2);
        assert_eq!(
            actual.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "{timeframe:?} {header:?}"
        );
        for (symbol, value) in expected {
            assert!(
                (actual[&symbol] - value).abs() <= 1e-12,
                "{timeframe:?} {header:?}, {symbol}"
            );
        }
    }
    assert!(host.end(&end(9)).unwrap().diagnostics.is_empty());
    println!("{timeframe:?}: eight real host steps matched native TopN at tolerance 1e-12");
}

#[test]
fn real_top_n_daily_matches_native_each_step() {
    top_n(Timeframe::D1);
}

#[test]
fn real_top_n_four_hour_matches_native_each_step() {
    top_n(Timeframe::H4);
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("qb-strategy-sdk-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn generated_pairs_runs_through_real_host() {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let dir = TempDir::new();
    scaffold::generate("pair", "pairs", Some(&dir.0), false).unwrap();
    let mut config = worker(python, vec!["strategy.py".into()]);
    config.working_dir = Some(dir.0.clone());
    let mut host = StrategyHost::spawn(config).unwrap();
    let mut hello = hello(Timeframe::D1, &["A", "B"], &[], 4);
    hello.fields.truncate(1);
    hello.categorical_fields.clear();
    hello.params.insert("min_observations".into(), json!(3));
    let ack = host.handshake(&hello).unwrap();
    assert_eq!(ack.capability, StrategyCapability::TargetWeights);
    assert!(ack.declared_params.contains(&"entry_z".into()));
    let panel: Vec<_> = [20.5, 21.5, 24.5, 25.5, 33.0, 25.0]
        .into_iter()
        .enumerate()
        .flat_map(|(ts, a)| {
            [
                Row {
                    ts: ts as i32,
                    symbol: "A",
                    close: Some(a),
                    score: None,
                },
                Row {
                    ts: ts as i32,
                    symbol: "B",
                    close: Some(10.0 + ts as f64),
                    score: None,
                },
            ]
        })
        .collect();
    let flat = BTreeMap::from([("A".into(), 0.0), ("B".into(), 0.0)]);
    let first = host
        .step(
            &header([0, 3], true, &["A", "B"], &[]),
            &schema(&hello),
            &[batch(&hello, &panel[..8])],
        )
        .unwrap();
    assert_eq!(weights(first), flat);
    let entry = weights(
        host.step(
            &header([4, 4], true, &[], &[]),
            &schema(&hello),
            &[batch(&hello, &panel[8..10])],
        )
        .unwrap(),
    );
    assert!((entry["A"] - (-1.0 / 2.8)).abs() < 1e-12);
    assert!((entry["B"] - (1.8 / 2.8)).abs() < 1e-12);
    let exit = host
        .step(
            &header([5, 5], true, &[], &[]),
            &schema(&hello),
            &[batch(&hello, &panel[10..])],
        )
        .unwrap();
    assert_eq!(weights(exit), flat);
    let hold_flat = host
        .step(&header([6, 6], false, &[], &["A"]), &schema(&hello), &[])
        .unwrap();
    assert_eq!(weights(hold_flat), flat);
    assert!(host.end(&end(6)).unwrap().diagnostics.is_empty());
    println!("CLI-generated pairs strategy: real OLS entry, exit and end through host");
}

#[test]
fn real_host_accepts_all_order_kinds() {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let script = r#"
from quant_bench.strategy import Order, OrderKind, Orders, Strategy, run_strategy

class Bracket(Strategy):
    capability = 'orders'
    code_version = 'sdk-orders'

    def on_bar(self, ctx):
        assert ctx.latest().num_rows == 2
        assert ctx.members == {'A', 'B'}
        assert ctx.seed == 7
        return Orders([
            Order('market', 'A', 'buy', 3.0, OrderKind.market()),
            Order('stop', 'A', 'sell', 3.0, OrderKind.stop(9.0), 'gtc', 'bracket', 'protect'),
            Order('limit', 'A', 'sell', 3.0, OrderKind.limit(11.0), 'gtc', 'bracket', 'take profit'),
        ], next_wakeup_bars=2)

    def on_end(self, ctx):
        return {'final': ctx.final_bar_index, 'reason': ctx.reason}

run_strategy(Bracket)
"#;
    let hello = hello(Timeframe::H4, &["A", "B"], &[], 1);
    let mut host = StrategyHost::spawn(worker(python, vec!["-c".into(), script.into()])).unwrap();
    let ack = host.handshake(&hello).unwrap();
    assert_eq!(ack.capability, StrategyCapability::Orders);
    assert_eq!(ack.code_version.as_deref(), Some("sdk-orders"));
    let rows = [
        Row {
            ts: 0,
            symbol: "A",
            close: Some(10.0),
            score: None,
        },
        Row {
            ts: 0,
            symbol: "B",
            close: None,
            score: None,
        },
    ];
    let decision = host
        .step(
            &header([0, 0], true, &["A", "B"], &[]),
            &schema(&hello),
            &[batch(&hello, &rows)],
        )
        .unwrap();
    let StepDecision::Orders {
        orders,
        next_wakeup_bars,
    } = decision
    else {
        panic!("unexpected decision: {decision:?}");
    };
    assert_eq!(next_wakeup_bars, Some(2));
    let order = |id: &str, side, kind, tif, oco: Option<&str>, reason: &str| StrategyOrder {
        id: id.into(),
        symbol: "A".into(),
        side,
        quantity: 3.0,
        kind,
        tif,
        oco_group: oco.map(str::to_owned),
        reason: reason.into(),
    };
    assert_eq!(
        orders,
        [
            order(
                "market",
                TradeSide::Buy,
                StrategyOrderKind::Market,
                StrategyTimeInForce::NextBar,
                None,
                ""
            ),
            order(
                "stop",
                TradeSide::Sell,
                StrategyOrderKind::Stop { stop_price: 9.0 },
                StrategyTimeInForce::Gtc,
                Some("bracket"),
                "protect"
            ),
            order(
                "limit",
                TradeSide::Sell,
                StrategyOrderKind::Limit { limit_price: 11.0 },
                StrategyTimeInForce::Gtc,
                Some("bracket"),
                "take profit"
            ),
        ]
    );
    let ack = host.end(&end(0)).unwrap();
    assert_eq!(
        ack.diagnostics,
        BTreeMap::from([
            ("final".into(), json!(0)),
            ("reason".into(), json!("complete"))
        ])
    );
    println!("orders: market, stop and limit decoded by real host with end diagnostics");
}
