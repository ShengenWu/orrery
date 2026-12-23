#![cfg(unix)]

use arrow_array::{
    ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use qb_schema::{Timeframe, TradeSide};
use qb_strategy_host::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const STOCK_PYTHON: &str = "/Users/shengen/miniconda3/envs/stock/bin/python";
const SHORT_TIMEOUT: Duration = Duration::from_millis(200);
const PRELUDE: &str = r#"
import json, os, subprocess, sys, time

def receive(kind):
    message = json.loads(sys.stdin.buffer.readline())
    assert message['type'] == kind, message
    return message

def send(kind, **fields):
    print(json.dumps(dict(type=kind, **fields)), flush=True)

def ack(version=1, capability='target_weights', code_version=None, packages=()):
    send('handshake_ack', protocol_version=version, capability=capability,
         declared_params=['lambda'], code_version=code_version, packages=packages)

def spawn_grandchild():
    child = subprocess.Popen(['/bin/sleep', '60'])
    print(f'grandchild_pid={child.pid}', file=sys.stderr, flush=True)
    return child.pid
"#;

fn config(script: &str) -> HostConfig {
    let python = std::env::var("QB_PYTHON").unwrap_or_else(|_| {
        if Path::new(STOCK_PYTHON).is_file() {
            STOCK_PYTHON.into()
        } else {
            "python3".into()
        }
    });
    let mut config = HostConfig::new(vec![
        python,
        "-u".into(),
        "-c".into(),
        format!("{PRELUDE}\n{script}"),
    ]);
    config.handshake_timeout = Duration::from_secs(5);
    config.step_timeout = Duration::from_secs(5);
    config
}

fn handshake(timeframe: Timeframe) -> Handshake {
    Handshake {
        protocol_version: PROTOCOL_VERSION,
        timeframe,
        symbols: vec!["A".into(), "B".into()],
        fields: vec!["close".into(), "industry".into()],
        categorical_fields: vec!["industry".into()],
        factors: vec!["mom".into()],
        lookback_bars: 2,
        params: BTreeMap::from([("lambda".into(), json!(0.5))]),
        seed: Some(7),
    }
}

fn bar(first: usize, last: usize, stream: bool) -> BarHeader {
    BarHeader {
        bar_index: last,
        bar_range: [first, last],
        stream,
        positions: BTreeMap::from([(
            "A".into(),
            PositionSnapshot {
                symbol: None,
                quantity: 2.0,
                weight: 0.2,
                avg_price: 10.0,
                side: 1,
                bars_held: 1,
                unrealized_return: Some(0.05),
            },
        )]),
        portfolio: PortfolioSnapshot {
            bar_label: format!("bar-{last}"),
            nav: 100.0,
            cash: 80.0,
            drawdown: 0.0,
            gross: 0.2,
            net: 0.2,
        },
        membership_added: vec![],
        membership_removed: vec![],
        state: BTreeMap::from([("vol".into(), json!(0.12))]),
    }
}

fn end() -> End {
    End {
        final_bar_index: Some(9),
        reason: "complete".into(),
    }
}

fn schema(handshake: &Handshake) -> arrow_schema::SchemaRef {
    bar_slice_schema(
        handshake.timeframe,
        &handshake.fields,
        &handshake.categorical_fields,
        &handshake.factors,
        false,
    )
}

fn batch(hello: &Handshake, first: i32, last: i32) -> RecordBatch {
    let indexes = first..=last;
    let ts: ArrayRef = match hello.timeframe {
        Timeframe::D1 | Timeframe::W1 => Arc::new(Date32Array::from_iter_values(indexes.clone())),
        Timeframe::H4 => Arc::new(
            TimestampMillisecondArray::from_iter_values(
                indexes.clone().map(|index| i64::from(index) * 14_400_000),
            )
            .with_timezone("UTC"),
        ),
    };
    RecordBatch::try_new(
        schema(hello),
        vec![
            Arc::new(StringArray::from_iter_values(
                indexes.clone().map(|i| if i % 2 == 0 { "A" } else { "B" }),
            )),
            ts,
            Arc::new(Float64Array::from_iter_values(
                indexes.clone().map(|i| f64::from(i) + 10.0),
            )),
            Arc::new(StringArray::from_iter(
                indexes
                    .clone()
                    .map(|i| if i % 2 == 0 { Some("tech") } else { None }),
            )),
            Arc::new(Float64Array::from_iter_values(
                indexes.map(|i| f64::from(i) / 100.0),
            )),
        ],
    )
    .unwrap()
}

const ARROW_WORKER: &str = r#"
import pyarrow as pa

hello = receive('handshake')
assert hello['protocol_version'] == 1 and hello['lookback_bars'] == 2
assert hello['params'] == {'lambda': 0.5} and hello['seed'] == 7
assert hello['symbols'] == ['A', 'B']
assert hello['fields'] == ['close', 'industry']
assert hello['categorical_fields'] == ['industry'] and hello['factors'] == ['mom']
intraday = hello['timeframe'] == '4h'
capability = 'orders' if intraday else 'target_weights'
ack(capability=capability, code_version='fake-v1', packages=[f'pyarrow=={pa.__version__}'])
ts = pa.timestamp('ms', 'UTC') if intraday else pa.date32()
expected_schema = pa.schema([
    pa.field('symbol', pa.string(), nullable=False), pa.field('ts', ts, nullable=False),
    pa.field('close', pa.float64()), pa.field('industry', pa.string()), pa.field('mom', pa.float64()),
])

decoded = []
batch_counts = []
for start, stop, stream, expected_batches in [(4, 6, True, 2), (6, 6, False, 0), (7, 9, True, 1)]:
    bar = receive('bar')
    assert bar['bar_range'] == [start, stop] and bar['bar_index'] == stop and bar['stream'] == stream
    assert bar['positions']['A']['quantity'] == 2.0 and 'symbol' not in bar['positions']['A']
    assert bar['portfolio']['nav'] == 100.0 and bar['state'] == {'vol': 0.12}
    assert bar['membership_added'] == (['B'] if stop == 9 else [])
    assert bar['membership_removed'] == (['A'] if stop == 9 else [])
    if stream:
        reader = pa.ipc.open_stream(sys.stdin.buffer)
        assert reader.schema.equals(expected_schema), reader.schema
        batches = list(reader)
        assert len(batches) == expected_batches
        table = pa.Table.from_batches(batches, schema=reader.schema)
        assert table.num_rows == stop - start + 1
        bars = list(range(start, stop + 1))
        assert table['symbol'].to_pylist() == ['A' if i % 2 == 0 else 'B' for i in bars]
        assert table['ts'].cast(pa.int64() if intraday else pa.int32()).to_pylist() == [
            i * 14400000 if intraday else i for i in bars
        ]
        assert table['close'].to_pylist() == [i + 10.0 for i in bars]
        assert table['industry'].to_pylist() == ['tech' if i % 2 == 0 else None for i in bars]
        assert table['mom'].to_pylist() == [i / 100.0 for i in bars]
        decoded.append(table.num_rows)
    else:
        decoded.append(0)
    batch_counts.append(expected_batches)
    if capability == 'orders':
        send('orders', next_wakeup_bars=2, orders=[
            dict(id='s1', symbol='A', side='sell', quantity=3.0, kind=dict(type='stop', stop_price=8.0),
                 tif='gtc', oco_group='exit', reason='protect'),
            dict(id='l1', symbol='A', side='sell', quantity=3.0, kind=dict(type='limit', limit_price=18.0),
                 tif='next_bar', oco_group='exit', reason='take profit'),
        ])
    else:
        send('target_weights', weights={'A': 0.6, 'B': -0.25}, reasons={'A': 'rank'})

finish = receive('end')
assert finish == {'type': 'end', 'final_bar_index': 9, 'reason': 'complete'}
send('end_ack', diagnostics=dict(rows=decoded, batches=batch_counts, arrow=pa.__version__,
                                 python=sys.version.split()[0], executable=sys.executable,
                                 response=capability, ts=str(ts)))
"#;

fn arrow_lifecycle(timeframe: Timeframe, capability: StrategyCapability) {
    let config = config(ARROW_WORKER);
    let configured_python = config.command[0].clone();
    let mut host = StrategyHost::spawn(config).unwrap();
    let hello = handshake(timeframe);
    let ack = host
        .handshake(&hello)
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(ack.capability, capability);
    assert_eq!(ack.declared_params, ["lambda"]);
    assert_eq!(ack.code_version.as_deref(), Some("fake-v1"));
    assert_eq!(ack.packages.len(), 1);
    let schema = schema(&hello);
    let mut incremental = bar(7, 9, true);
    incremental.membership_added = vec!["B".into()];
    incremental.membership_removed = vec!["A".into()];
    for (header, batches) in [
        (
            bar(4, 6, true),
            vec![batch(&hello, 4, 5), batch(&hello, 6, 6)],
        ),
        (bar(6, 6, false), vec![]),
        (incremental, vec![batch(&hello, 7, 9)]),
    ] {
        match host
            .step(&header, &schema, &batches)
            .unwrap_or_else(|error| panic!("{error:?}"))
        {
            StepDecision::TargetWeights {
                weights,
                reasons,
                next_wakeup_bars,
            } => {
                assert_eq!(capability, StrategyCapability::TargetWeights);
                assert_eq!(
                    weights,
                    BTreeMap::from([("A".into(), 0.6), ("B".into(), -0.25)])
                );
                assert_eq!(reasons["A"], "rank");
                assert_eq!(next_wakeup_bars, None);
            }
            StepDecision::Orders {
                orders,
                next_wakeup_bars,
            } => {
                assert_eq!(capability, StrategyCapability::Orders);
                assert_eq!(orders.len(), 2);
                assert_eq!(
                    orders[0],
                    StrategyOrder {
                        id: "s1".into(),
                        symbol: "A".into(),
                        side: TradeSide::Sell,
                        quantity: 3.0,
                        kind: StrategyOrderKind::Stop { stop_price: 8.0 },
                        tif: StrategyTimeInForce::Gtc,
                        oco_group: Some("exit".into()),
                        reason: "protect".into(),
                    }
                );
                assert_eq!(
                    orders[1].kind,
                    StrategyOrderKind::Limit { limit_price: 18.0 }
                );
                assert_eq!(orders[1].tif, StrategyTimeInForce::NextBar);
                assert_eq!(orders[1].oco_group.as_deref(), Some("exit"));
                assert_eq!(next_wakeup_bars, Some(2));
            }
        }
    }

    let diagnostics = host
        .end(&end())
        .unwrap_or_else(|error| panic!("{error:?}"))
        .diagnostics;
    assert_eq!(diagnostics["rows"], json!([3, 0, 3]));
    assert_eq!(diagnostics["batches"], json!([2, 0, 1]));
    assert_eq!(
        ack.packages[0],
        format!("pyarrow=={}", diagnostics["arrow"].as_str().unwrap())
    );
    if Path::new(&configured_python).is_absolute() {
        assert_eq!(diagnostics["executable"], configured_python);
    }
    eprintln!(
        "Python Arrow IPC {:?}: {}",
        capability,
        serde_json::to_string(&diagnostics).unwrap()
    );
}

#[test]
fn pyarrow_target_weights_lifecycle() {
    arrow_lifecycle(Timeframe::D1, StrategyCapability::TargetWeights);
}

#[test]
fn pyarrow_orders_lifecycle() {
    arrow_lifecycle(Timeframe::H4, StrategyCapability::Orders);
}

#[test]
fn refuses_to_push_a_gap_or_duplicate() {
    let script = r#"
import pyarrow as pa
receive('handshake')
ack()
receive('bar')
assert pa.ipc.open_stream(sys.stdin.buffer).read_all().num_rows == 3
send('target_weights', weights={}, reasons={})
time.sleep(60)
"#;
    let hello = handshake(Timeframe::D1);
    let schema = schema(&hello);
    for next_bar in [bar(8, 9, true), bar(6, 7, true)] {
        let mut host = StrategyHost::spawn(config(script)).unwrap();
        host.handshake(&hello).unwrap();
        host.step(&bar(4, 6, true), &schema, &[batch(&hello, 4, 6)])
            .unwrap();
        let error = host.step(&next_bar, &schema, &[]).unwrap_err();
        assert!(
            matches!(error, HostError::Protocol { message, .. } if message.contains("non-contiguous"))
        );
    }
}

fn pid_from_tail(tail: &str) -> u32 {
    tail.lines()
        .find_map(|line| line.strip_prefix("grandchild_pid="))
        .unwrap_or_else(|| panic!("missing grandchild PID in {tail:?}"))
        .parse()
        .unwrap()
}

fn assert_gone(pid: u32, case: &str) {
    let start = Instant::now();
    loop {
        let probe = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .output()
            .unwrap();
        if !probe.status.success() {
            let stderr = String::from_utf8_lossy(&probe.stderr);
            assert!(
                stderr.contains("No such process"),
                "kill -0 PID {pid}: {stderr}"
            );
            eprintln!("{case}: /bin/kill -0 {pid} confirmed process gone ({stderr:?})");
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{case}: PID {pid} survived process group cleanup"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn step_timeout_reaps_group_with_inherited_stdio() {
    let script = r#"
receive('handshake')
ack()
receive('bar')
spawn_grandchild()
print('strategy waiting', file=sys.stderr, flush=True)
time.sleep(60)
"#;
    let mut config = config(script);
    config.step_timeout = SHORT_TIMEOUT;
    let hello = handshake(Timeframe::D1);
    let mut host = StrategyHost::spawn(config).unwrap();
    host.handshake(&hello).unwrap();
    let start = Instant::now();
    let error = host
        .step(&bar(0, 0, false), &schema(&hello), &[])
        .unwrap_err();
    let HostError::Timeout {
        stage: HostStage::Step,
        timeout: SHORT_TIMEOUT,
        stderr_tail,
    } = error
    else {
        panic!("expected step timeout, got {error:?}");
    };
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(stderr_tail.contains("strategy waiting"));
    eprintln!(
        "step timeout {:?} after {:?}, stderr={stderr_tail:?}",
        SHORT_TIMEOUT,
        start.elapsed()
    );
    assert_gone(pid_from_tail(&stderr_tail), "step timeout");
}

#[test]
fn stdout_limit_accepts_exact_boundary_and_reaps_group_on_overflow() {
    let script = r#"
receive('handshake')
ack()
receive('bar')
line = b'{"type":"target_weights","weights":{},"reasons":{}}'
sys.stdout.buffer.write(line.ljust(16 * 1024 * 1024 - 1) + b'\n')
sys.stdout.buffer.flush()
receive('bar')
spawn_grandchild()
sys.stdout.buffer.write(b'x' * (16 * 1024 * 1024 + 1))
sys.stdout.buffer.flush()
time.sleep(60)
"#;
    let hello = handshake(Timeframe::D1);
    let mut host = StrategyHost::spawn(config(script)).unwrap();
    host.handshake(&hello).unwrap();
    host.step(&bar(0, 0, false), &schema(&hello), &[]).unwrap();
    let error = host.step(&bar(1, 1, false), &schema(&hello), &[]).unwrap_err();
    let HostError::Protocol { message, stderr_tail } = error else {
        panic!("expected stdout protocol error, got {error:?}");
    };
    assert!(message.contains("16 MiB"));
    assert_gone(pid_from_tail(&stderr_tail), "stdout overflow");
}

#[test]
fn handshake_timeout_covers_blocked_json_write() {
    let mut config = config("time.sleep(60)");
    config.handshake_timeout = SHORT_TIMEOUT;
    let mut hello = handshake(Timeframe::D1);
    hello.symbols.push("A".repeat(4 * 1024 * 1024));
    let mut host = StrategyHost::spawn(config).unwrap();
    let start = Instant::now();
    let error = host.handshake(&hello).unwrap_err();
    assert!(
        matches!(
            error,
            HostError::Timeout {
                stage: HostStage::Handshake,
                timeout: SHORT_TIMEOUT,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    eprintln!(
        "blocked handshake JSON write stopped in {:?}",
        start.elapsed()
    );
}

#[test]
fn step_timeout_covers_blocked_arrow_write() {
    let script = r#"
receive('handshake')
ack()
receive('bar')
spawn_grandchild()
print('Arrow stream left unread', file=sys.stderr, flush=True)
time.sleep(60)
"#;
    let mut config = config(script);
    config.step_timeout = SHORT_TIMEOUT;
    let hello = handshake(Timeframe::D1);
    let mut host = StrategyHost::spawn(config).unwrap();
    host.handshake(&hello).unwrap();
    let batch = batch(&hello, 0, 500_000);
    let start = Instant::now();
    let error = host
        .step(&bar(0, 0, true), &batch.schema(), &[batch])
        .unwrap_err();
    let HostError::Timeout {
        stage: HostStage::Step,
        timeout: SHORT_TIMEOUT,
        stderr_tail,
    } = error
    else {
        panic!("expected Arrow write timeout, got {error:?}");
    };
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(stderr_tail.contains("Arrow stream left unread"));
    eprintln!(
        "blocked Arrow IPC write stopped in {:?}, stderr={stderr_tail:?}",
        start.elapsed()
    );
    assert_gone(pid_from_tail(&stderr_tail), "Arrow write timeout");
}

#[test]
fn captures_early_crash_and_large_stderr_tail() {
    let script = r#"
receive('handshake')
sys.stderr.write('discard-this-prefix\n' + 'e' * (512 * 1024) + '\nlast diagnostic\n')
sys.stderr.flush()
sys.exit(23)
"#;
    let mut host = StrategyHost::spawn(config(script)).unwrap();
    let error = host.handshake(&handshake(Timeframe::D1)).unwrap_err();
    let HostError::Crashed {
        exit_code: Some(23),
        stderr_tail,
    } = error
    else {
        panic!("expected strategy crash, got {error:?}");
    };
    assert_eq!(stderr_tail.len(), 64 * 1024);
    assert!(!stderr_tail.contains("discard-this-prefix"));
    assert!(stderr_tail.ends_with("last diagnostic\n"));
}

#[test]
fn rejects_invalid_worker_messages_and_cleans_up() {
    let script = r#"
receive('handshake')
spawn_grandchild()
if os.environ['CASE'] == 'version':
    ack(version=99)
else:
    ack()
    receive('bar')
    case = os.environ['CASE']
    if case == 'unknown':
        send('target_weights', weights={'MISSING': 0.3}, reasons={})
    elif case == 'non-finite':
        send('target_weights', weights={'A': float('nan')}, reasons={})
    elif case == 'capability':
        send('orders', orders=[])
    elif case == 'rebalance':
        send('target_weights', weights={}, reasons={}, next_wakeup_bars=2)
    elif case == 'zero':
        send('target_weights', weights={}, reasons={}, next_wakeup_bars=0)
    elif case == 'error':
        send('error', error='requested worker error')
    else:
        raise AssertionError(case)
time.sleep(60)
"#;
    let hello = handshake(Timeframe::D1);
    for (case, expected) in [
        ("version", "version"),
        ("unknown", "unknown symbol"),
        ("non-finite", "expected value"),
        ("capability", "capability"),
        ("rebalance", "conflicts with rebalance_config"),
        ("zero", "must be at least 1"),
        ("error", "requested worker error"),
    ] {
        let mut config = config(script);
        config.env.insert("CASE".into(), case.into());
        config.has_rebalance_config = case == "rebalance";
        let mut host = StrategyHost::spawn(config).unwrap();
        let error = if case == "version" {
            host.handshake(&hello).unwrap_err()
        } else {
            host.handshake(&hello).unwrap();
            host.step(&bar(0, 0, false), &schema(&hello), &[])
                .unwrap_err()
        };
        let tail = match error {
            HostError::Protocol {
                message,
                stderr_tail,
            } if case != "error" => {
                assert!(message.contains(expected), "{case}: {message}");
                stderr_tail
            }
            HostError::WorkerError {
                message,
                stderr_tail,
            } if case == "error" => {
                assert_eq!(message, expected);
                stderr_tail
            }
            error => panic!("{case}: unexpected error {error:?}"),
        };
        assert_gone(pid_from_tail(&tail), case);
    }
}

#[test]
fn normal_end_cleans_descendants_and_drop_leaves_other_groups_alone() {
    let script = r#"
receive('handshake')
pid = spawn_grandchild()
ack(code_version=str(pid))
receive('end')
send('end_ack', diagnostics={'grandchild_pid': pid})
assert sys.stdin.buffer.read() == b''
"#;
    let hello = handshake(Timeframe::D1);
    let mut dropped = StrategyHost::spawn(config(script)).unwrap();
    let dropped_pid = dropped
        .handshake(&hello)
        .unwrap()
        .code_version
        .unwrap()
        .parse()
        .unwrap();
    let mut finished = StrategyHost::spawn(config(script)).unwrap();
    let finished_pid: u32 = finished
        .handshake(&hello)
        .unwrap()
        .code_version
        .unwrap()
        .parse()
        .unwrap();
    drop(dropped);
    assert_gone(dropped_pid, "drop");
    let ack = finished.end(&end()).unwrap();
    assert_eq!(ack.diagnostics["grandchild_pid"], finished_pid);
    assert_gone(finished_pid, "normal end");
}

#[test]
fn end_ack_does_not_extend_exit_deadline() {
    let script = r#"
receive('handshake')
ack()
receive('end')
spawn_grandchild()
send('end_ack')
time.sleep(60)
"#;
    let mut config = config(script);
    config.step_timeout = SHORT_TIMEOUT;
    let mut host = StrategyHost::spawn(config).unwrap();
    host.handshake(&handshake(Timeframe::D1)).unwrap();
    let start = Instant::now();
    let error = host.end(&end()).unwrap_err();
    let HostError::Timeout {
        stage: HostStage::End,
        timeout: SHORT_TIMEOUT,
        stderr_tail,
    } = error
    else {
        panic!("expected exit timeout after end_ack, got {error:?}");
    };
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_gone(pid_from_tail(&stderr_tail), "end exit timeout");
}
