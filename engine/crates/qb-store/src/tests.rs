use super::*;
use crate::migration::{Hooks, Step};
use crate::run_files::Publication;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qb_schema::TradeSide;
use serde_json::{Value, json};
use std::cell::Cell;
use std::sync::mpsc::channel;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("qb-store-test-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn summary(id: &str) -> BacktestRunSummary {
    let metric = json!({
        "total_return": 0.0, "cagr": 0.0, "annual_vol": 0.0, "sharpe": 0.0,
        "sortino": 0.0, "max_dd": 0.0, "calmar": 0.0, "turnover_annual": 0.0,
        "win_rate": 0.0, "trade_count": 0,
    });
    serde_json::from_value(json!({
        "run_id": id, "strategy_id": "toy", "strategy_name": "toy",
        "timeframe": null,
        "change_note": "", "created_at": "2024-01-01T00:00:00Z", "created_by": "fixture",
        "verdict": "unreviewed", "verdict_reason": "",
        "snooping_guard": {"oos_window": ["", ""], "oos_access_count": 0,
            "is_truly_unseen": false, "compliance_warnings": []},
        "metrics": {"full": metric, "in_sample": metric, "out_of_sample": metric,
            "benchmark_full": metric, "benchmark_oos": metric},
        "cost_sensitivity": [], "yearly_returns": [],
        "spec": {"id": "toy", "name": "toy", "signals": [], "portfolio": {
            "direction": "long_only", "selection": {"type": "top_n", "n": 1},
            "weighting": "equal", "rebalance": "daily",
        }},
    }))
    .unwrap()
}

fn equity(value: f64) -> EquityPoint {
    EquityPoint {
        date: "2024-01-02".into(),
        equity: value,
        drawdown: -0.015,
        benchmark_equity: 110.126_849_821_406_1,
        benchmark_drawdown: -0.0,
        daily_return: 0.025,
        gross_exposure: 0.95,
        cash: None,
        margin_used: None,
        net_exposure: None,
    }
}

fn trade(run_id: &str, id: &str, date: &str, symbol: &str, pnl: Option<f64>) -> TradeRecord {
    TradeRecord {
        segment: None,
        id: id.into(),
        run_id: run_id.into(),
        date: date.into(),
        symbol: symbol.into(),
        side: if pnl.is_some() {
            TradeSide::Sell
        } else {
            TradeSide::Buy
        },
        price: 2.125,
        weight_before: 0.4,
        weight_after: 0.3,
        weight_delta: -0.1,
        realized_pnl_pct: pnl,
        holding_days: pnl.map(|_| 2),
        reason: "策略".into(),
        quantity: None,
        partial: None,
    }
}

fn encode(value: impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

fn open_error(path: &Path) -> anyhow::Error {
    Store::open(path)
        .err()
        .expect("Store::open unexpectedly succeeded")
}

#[test]
fn run_id_whitelist_applies_at_all_path_entry_points() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    for id in ["a", "Ab9_-", &"a".repeat(128)] {
        store.save_run(&summary(id), &[], &[]).unwrap();
        assert!(store.get_equity_curve(id).unwrap().is_empty());
    }
    for id in [
        "",
        ".",
        ".x",
        "../x",
        "a/b",
        "x\\y",
        "é",
        "has space",
        &"a".repeat(129),
    ] {
        for result in [
            store.save_run(&summary(id), &[], &[]).unwrap_err(),
            store.get_equity_curve(id).unwrap_err(),
            store.query_trades(id, None, None, None, 10).unwrap_err(),
            store.summarize_run_symbols(id, None).unwrap_err(),
        ] {
            assert!(result.to_string().contains("invalid run_id"));
        }
    }
    assert!(store.get_equity_curve("missing").unwrap().is_empty());
    assert!(
        store
            .query_trades("missing", None, None, None, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn parquet_round_trips_all_fields_and_writes_empty_schema() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    let mut points = vec![equity(1.0), equity(2.0)];
    points[0].date = "2024-02-02".into();
    points[0].cash = Some(421.25);
    points[0].margin_used = Some(600.0);
    points[0].net_exposure = Some(-0.35);
    let mut samples = vec![
        trade("round", "z", "2024-01-01", "US:Z", None),
        trade("round", "a", "2024-02-01", "US:A", Some(-0.0)),
    ];
    samples[1].quantity = Some(-17.25);
    samples[1].partial = Some(true);
    store
        .save_run(&summary("round"), &points, &samples)
        .unwrap();
    let actual = store.get_equity_curve("round").unwrap();
    assert_eq!(encode(&actual), encode(&points));
    assert_eq!(actual[0].benchmark_drawdown.to_bits(), (-0.0_f64).to_bits());
    let (physical, _) = columnar::read_trades(
        File::open(store.runs.join("round").join(columnar::TRADES)).unwrap(),
        "restored-id",
    )
    .unwrap();
    let expected: Vec<_> = samples
        .iter()
        .rev()
        .cloned()
        .map(|mut row| {
            row.run_id = "restored-id".into();
            row
        })
        .collect();
    assert_eq!(encode(&physical), encode(&expected));
    assert_eq!(
        physical[0].realized_pnl_pct.unwrap().to_bits(),
        (-0.0_f64).to_bits()
    );
    assert_eq!(
        encode(store.query_trades("round", None, None, None, 20).unwrap()),
        encode(&samples),
    );

    store.save_run(&summary("empty"), &[], &[]).unwrap();
    for (name, columns) in [(columnar::EQUITY, 10), (columnar::TRADES, 13)] {
        let open = |id| {
            ParquetRecordBatchReaderBuilder::try_new(
                File::open(store.runs.join(id).join(name)).unwrap(),
            )
            .unwrap()
        };
        let empty = open("empty");
        assert_eq!(empty.schema().fields(), open("round").schema().fields());
        assert_eq!(empty.schema().fields().len(), columns);
        assert_eq!(empty.metadata().file_metadata().num_rows(), 0);
    }
}

#[test]
fn reads_baseline_parquet_without_account_columns() {
    use arrow_array::{ArrayRef, Float64Array, RecordBatch, StringArray, UInt64Array};
    use arrow_schema::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;
    use std::sync::Arc;

    let dir = TempDir::new();
    let write = |name, fields, columns: Vec<ArrayRef>| {
        let path = dir.path().join(name);
        let schema = Arc::new(Schema::new(fields));
        let mut writer = ArrowWriter::try_new(File::create(&path).unwrap(), schema.clone(), None).unwrap();
        writer.write(&RecordBatch::try_new(schema, columns).unwrap()).unwrap();
        writer.close().unwrap();
        File::open(path).unwrap()
    };
    let string = |value: &str| -> ArrayRef { Arc::new(StringArray::from(vec![value])) };
    let float = |value| -> ArrayRef { Arc::new(Float64Array::from(vec![value])) };
    let txt = |name| Field::new(name, DataType::Utf8, false);
    let num = |name| Field::new(name, DataType::Float64, false);

    let point = equity(1.75);
    let file = write(
        columnar::EQUITY,
        vec![txt("date"), num("equity"), num("drawdown"), num("benchmark_equity"),
            num("benchmark_drawdown"), num("daily_return"), num("gross_exposure")],
        vec![string(&point.date), float(point.equity), float(point.drawdown), float(point.benchmark_equity),
            float(point.benchmark_drawdown), float(point.daily_return), float(point.gross_exposure)],
    );
    let (rows, _) = columnar::read_equity(file).unwrap();
    assert_eq!(encode(rows), encode([point]));

    // The baseline stores 11 physical columns. The reader attaches the logical run_id.
    let sample = trade("legacy", "tr_00001", "2024-01-02", "US:TEST", Some(-0.125));
    let file = write(
        columnar::TRADES,
        vec![txt("id"), txt("date"), txt("symbol"), txt("side"), num("price"),
            num("weight_before"), num("weight_after"), num("weight_delta"),
            Field::new("realized_pnl_pct", DataType::Float64, true),
            Field::new("holding_days", DataType::UInt64, true), txt("reason")],
        vec![string(&sample.id), string(&sample.date), string(&sample.symbol), string("sell"),
            float(sample.price), float(sample.weight_before), float(sample.weight_after), float(sample.weight_delta),
            Arc::new(Float64Array::from(vec![sample.realized_pnl_pct])),
            Arc::new(UInt64Array::from(vec![sample.holding_days.map(|days| days as u64)])),
            string(&sample.reason)],
    );
    let (rows, _) = columnar::read_trades(file, "legacy").unwrap();
    assert_eq!(encode(rows), encode([sample]));
}

#[test]
fn reads_account_parquet_without_partial_column() {
    use arrow_array::RecordBatch;
    use arrow_schema::Schema;
    use parquet::arrow::ArrowWriter;
    use std::sync::Arc;

    let dir = TempDir::new();
    let mut sample = trade("legacy", "t1", "2024-01-02", "US:A", None);
    sample.quantity = Some(2.5);
    columnar::write(dir.path(), "test", &[], std::slice::from_ref(&sample)).unwrap();
    let current = File::open(dir.path().join(columnar::TRADES)).unwrap();
    let batch = ParquetRecordBatchReaderBuilder::try_new(current)
        .unwrap()
        .build()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let fields = batch.schema().fields()[..12].to_vec();
    let schema = Arc::new(Schema::new(fields));
    let legacy = RecordBatch::try_new(schema.clone(), batch.columns()[..12].to_vec()).unwrap();
    let path = dir.path().join("legacy.parquet");
    let mut writer = ArrowWriter::try_new(File::create(&path).unwrap(), schema, None).unwrap();
    writer.write(&legacy).unwrap();
    writer.close().unwrap();

    let (rows, _) = columnar::read_trades(File::open(path).unwrap(), "legacy").unwrap();
    assert_eq!(encode(rows), encode([sample]));
}

#[test]
fn sorts_and_filters_trades_with_sqlite_ordering() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    let rows = [
        trade("trades", "old", "2023-01-01", "US:A", Some(0.2)),
        trade("trades", "t2", "2024-01-02", "US:A", Some(0.1)),
        trade("trades", "t10", "2024-01-02", "US:A", Some(0.1)),
        trade("trades", "first", "2024-01-01", "US:A", Some(0.1)),
        trade("trades", "win", "2024-01-02", "US:A", Some(0.9)),
        trade("trades", "none", "2024-01-03", "US:A", None),
        trade("trades", "loss", "2024-01-04", "US:B", Some(-0.2)),
    ];
    store.save_run(&summary("trades"), &[], &rows).unwrap();
    let query = |symbol, year, sort, limit| {
        store
            .query_trades("trades", symbol, year, sort, limit)
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        query(None, None, None, 30),
        ["old", "first", "t10", "t2", "win", "none", "loss"]
    );
    assert_eq!(
        query(Some("us:a"), Some(2024), Some("pnl_asc"), 30),
        ["first", "t10", "t2", "win"]
    );
    assert_eq!(
        query(Some("us:a"), Some(2024), Some("pnl_desc"), 30),
        ["win", "first", "t10", "t2"]
    );
    assert_eq!(query(Some("Us:A"), Some(2024), None, 0), ["first"]);
    let (page, total) = store
        .query_trades_page("trades", Some("us:a"), Some(2024), Some("pnl_asc"), 1, 2)
        .unwrap();
    assert_eq!(total, 4);
    assert_eq!(page.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["t10", "t2"]);
    for offset in [4, usize::MAX] {
        let (page, total) = store
            .query_trades_page("trades", Some("us:a"), Some(2024), Some("pnl_asc"), offset, 2)
            .unwrap();
        assert_eq!(total, 4);
        assert!(page.is_empty());
    }

    let large: Vec<_> = (0..8200)
        .map(|id| trade("large", &format!("{id:04}"), "2024-01-01", "US:A", None))
        .collect();
    store.save_run(&summary("large"), &[], &large).unwrap();
    assert_eq!(
        store
            .query_trades("large", None, None, None, 99999)
            .unwrap()
            .len(),
        5000
    );
    let parquet = File::open(store.runs.join("large").join(columnar::TRADES)).unwrap();
    let builder = ParquetRecordBatchReaderBuilder::try_new(parquet).unwrap();
    assert_eq!(builder.metadata().row_group(0).num_rows(), 8192);
    assert_eq!(builder.metadata().row_group(1).num_rows(), 8);
    let symbols = store.summarize_run_symbols("large", None).unwrap().unwrap();
    assert_eq!(symbols[0].trade_count, 8200);
    assert_eq!(symbols[0].closed_count, 0);
}

#[test]
fn symbol_summaries_match_overview_aggregation_and_total_order() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    let id = "symbols";
    let mut rows = vec![
        trade(id, "a-open", "2024-01-03", "US:A", None),
        trade(id, "a-win", "2024-01-02", "US:A", Some(0.5)),
        trade(id, "a-loss", "2024-01-01", "US:A", Some(-0.2)),
        trade(id, "a-flat", "2024-01-03", "US:A", Some(0.0)),
        trade(id, "b-loss", "2024-01-01", "US:B", Some(-0.5)),
        trade(id, "b-win", "2024-01-02", "US:B", Some(0.5)),
        trade(id, "c-loss", "2024-01-01", "US:C", Some(-0.5)),
        trade(id, "c-win", "2024-01-02", "US:C", Some(0.5)),
        trade(id, "d-open", "2024-01-01", "US:D", None),
        trade(id, "n1", "2024-01-01", "US:N1", Some(f64::NAN)),
        trade(id, "n2", "2024-01-01", "US:N2", Some(f64::NAN)),
        trade(id, "e-win", "2024-01-01", "US:E", Some(0.25)),
    ];
    rows[0].weight_after = 0.8; // Same date as a-flat; the last ID determines ending weight.
    store.save_run(&summary(id), &[], &rows).unwrap();
    for (sort, expected) in [
        (None, ["US:N1", "US:N2", "US:E", "US:A", "US:B", "US:C", "US:D"]),
        (Some("pnl"), ["US:N1", "US:N2", "US:E", "US:A", "US:B", "US:C", "US:D"]),
        (Some("count"), ["US:A", "US:B", "US:C", "US:N1", "US:N2", "US:E", "US:D"]),
    ] {
        let symbols = store.summarize_run_symbols(id, sort).unwrap().unwrap();
        assert_eq!(symbols.iter().map(|row| row.symbol.as_str()).collect::<Vec<_>>(), expected);
        for row in symbols {
            // Reference from OverviewView.summarizeSymbols.
            let mut list: Vec<_> = rows.iter().filter(|trade| trade.symbol == row.symbol).collect();
            list.sort_by_key(|trade| (&trade.date, &trade.id));
            let closed: Vec<_> = list.iter().filter_map(|trade| trade.realized_pnl_pct).collect();
            let wins = closed.iter().filter(|&&pnl| pnl > 0.0).count();
            let win_rate = (!closed.is_empty()).then(|| wins as f64 / closed.len() as f64);
            let cum_pnl = (!closed.is_empty())
                .then(|| closed.iter().fold(1.0, |acc, pnl| acc * (1.0 + pnl)) - 1.0);
            assert_eq!(row.trade_count, list.len());
            assert_eq!(row.closed_count, closed.len());
            assert_eq!(row.win_rate, win_rate);
            assert_eq!(row.cum_realized_pnl.map(f64::to_bits), cum_pnl.map(f64::to_bits));
            assert_eq!(row.ending_weight, list.last().unwrap().weight_after);
        }
    }

    store.save_run(&summary("empty"), &[], &[]).unwrap();
    assert!(store.summarize_run_symbols("empty", None).unwrap().unwrap().is_empty());
    assert!(store.summarize_run_symbols("missing", None).unwrap().is_none());
}

#[test]
fn symbol_summaries_read_legacy_trade_rows() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    store.save_run(&summary("legacy"), &[], &[]).unwrap();
    let sample = trade("legacy", "t1", "2024-01-01", "US:A", Some(0.0));
    {
        let conn = store.writer.lock().unwrap();
        conn.execute("UPDATE runs SET storage = 'sqlite' WHERE run_id = 'legacy'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO run_trades (id, run_id, date, symbol, pnl_pct, trade_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sample.id, sample.run_id, sample.date, sample.symbol, sample.realized_pnl_pct,
                serde_json::to_string(&sample).unwrap()],
        ).unwrap();
    }
    let rows = store.summarize_run_symbols("legacy", None).unwrap().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].symbol, "US:A");
    assert_eq!(rows[0].trade_count, 1);
    assert_eq!(rows[0].closed_count, 1);
    assert_eq!(rows[0].win_rate, Some(0.0));
    assert_eq!(rows[0].cum_realized_pnl, Some(0.0));
}

#[test]
fn holds_process_lock_and_releases_it_at_drop() {
    let dir = TempDir::new();
    let first = Store::open(dir.path()).unwrap();
    let error = open_error(dir.path()).to_string();
    assert!(error.contains("another Orrery process"));
    assert!(error.contains("stop `qb serve` first or use HTTP/MCP"));
    // A child between fork and exec, or any duplicate File, can briefly
    // retain the open file description after the Store closes its own fd.
    let duplicate = first._lock.0.try_clone().unwrap();
    drop(first);
    Store::open(dir.path()).unwrap();
    drop(duplicate);
}

#[test]
fn parquet_io_releases_read_pool_and_uses_open_file_across_overwrite() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    store
        .save_run(&summary("same"), &[equity(1.0)], &[])
        .unwrap();
    std::thread::scope(|scope| {
        let (entered, ready) = channel();
        let (release, resume) = channel();
        let store = &store;
        let opened = scope.spawn(move || {
            store
                .read_run_column("same", columnar::EQUITY, migration::legacy_equity, |file| {
                    assert_eq!(store.readers.idle.lock().unwrap().len(), READ_CONNECTIONS);
                    assert!(store.writer.try_lock().is_ok());
                    entered.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(columnar::read_equity(file)?.0)
                })
                .unwrap()
                .unwrap()
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        store
            .save_run(&summary("same"), &[equity(2.0)], &[])
            .unwrap();
        release.send(()).unwrap();
        assert_eq!(opened.join().unwrap()[0].equity, 1.0);
    });
    assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, 2.0);
    assert_eq!(fs::read_dir(&store.runs).unwrap().count(), 1);
    let forced: Result<Option<Vec<EquityPoint>>> =
        store.read_run_column("same", columnar::EQUITY, migration::legacy_equity, |_| {
            bail!("decoder failure")
        });
    assert!(forced.is_err());
    assert_eq!(store.readers.idle.lock().unwrap().len(), READ_CONNECTIONS);
}

#[test]
fn overwrite_waits_for_reader_file_open_and_rolls_back_sqlite_failure() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    store
        .save_run(&summary("same"), &[equity(1.0)], &[])
        .unwrap();
    let mut pending = Publication::stage(&store.runs, "same", &[equity(2.0)], &[]).unwrap();
    std::thread::scope(|scope| {
        let (parked, is_parked) = channel();
        let (restore, restore_now) = channel();
        let (reading, started_reading) = channel();
        let (done, read) = channel();
        let store = &store;
        scope.spawn(move || {
            let _write = store.publication.write().unwrap();
            let failure = pending.publish(|| {
                assert!(!store.runs.join("same").exists());
                parked.send(()).unwrap();
                restore_now.recv_timeout(Duration::from_secs(5)).unwrap();
                bail!("injected failure between renames")
            });
            assert!(failure.is_err());
            pending.rollback().unwrap();
        });
        is_parked.recv_timeout(Duration::from_secs(5)).unwrap();
        scope.spawn(move || {
            reading.send(()).unwrap();
            done.send(store.get_equity_curve("same").unwrap()[0].equity)
                .unwrap();
        });
        started_reading
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(read.recv_timeout(Duration::from_millis(50)).is_err());
        restore.send(()).unwrap();
        assert_eq!(read.recv_timeout(Duration::from_secs(5)).unwrap(), 1.0);
    });

    store.writer.lock().unwrap().execute_batch(
        "CREATE TRIGGER reject_run BEFORE INSERT ON runs BEGIN SELECT RAISE(ABORT, 'injected transaction failure'); END;",
    ).unwrap();
    let err = store
        .save_run(&summary("same"), &[equity(3.0)], &[])
        .unwrap_err();
    assert!(err.to_string().contains("injected transaction failure"));
    assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, 1.0);
    assert_eq!(fs::read_dir(&store.runs).unwrap().count(), 1);
}

#[test]
fn startup_restores_only_valid_old_copy_and_preserves_unknown_directories() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    store
        .save_run(&summary("same"), &[equity(1.0)], &[])
        .unwrap();
    let root = store.runs.clone();
    let mut pending = Publication::stage(&root, "same", &[equity(2.0)], &[]).unwrap();
    assert!(
        pending
            .publish(|| bail!("interrupted after parking"))
            .is_err()
    );
    let orphan = root.join("orphan");
    fs::create_dir(&orphan).unwrap();
    columnar::write(
        &orphan,
        "orphan",
        &[equity(7.0)],
        &[trade("orphan", "t", "2024-01-02", "US:A", None)],
    )
    .unwrap();
    let old_orphan = root.join(format!("orphan.old-{}", Uuid::new_v4().simple()));
    fs::create_dir(&old_orphan).unwrap();
    let unknown = root.join("keep-me");
    fs::create_dir(&unknown).unwrap();
    fs::write(unknown.join("user-data"), "untouched").unwrap();
    let target = dir.path().join("external-target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("user-data"), "untouched").unwrap();
    #[cfg(unix)]
    let symlink = {
        let path = root.join(format!("mystery.tmp-{}", Uuid::new_v4().simple()));
        std::os::unix::fs::symlink(&target, &path).unwrap();
        path
    };
    let fake_tmp = root.join("mystery.tmp-user-notes");
    fs::create_dir(&fake_tmp).unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, 1.0);
    assert!(!orphan.exists() && !old_orphan.exists());
    assert_eq!(
        fs::read_to_string(unknown.join("user-data")).unwrap(),
        "untouched"
    );
    assert_eq!(
        fs::read_to_string(target.join("user-data")).unwrap(),
        "untouched"
    );
    assert!(fake_tmp.is_dir());
    #[cfg(unix)]
    assert!(fs::symlink_metadata(symlink).unwrap().is_symlink());
    let quarantine = root.join(".orphaned");
    let entries: Vec<_> = fs::read_dir(&quarantine)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    let saved = &entries[0];
    let name = saved.file_name().unwrap().to_str().unwrap();
    let token = name.strip_prefix("orphan-").unwrap();
    assert_eq!(token.len(), 32);
    assert!(Uuid::parse_str(token).is_ok());
    let equity_bytes = fs::read(saved.join(columnar::EQUITY)).unwrap();
    let trades_bytes = fs::read(saved.join(columnar::TRADES)).unwrap();
    assert_eq!(
        columnar::read_equity(File::open(saved.join(columnar::EQUITY)).unwrap())
            .unwrap()
            .0[0]
            .equity,
        7.0
    );
    assert_eq!(
        columnar::read_trades(File::open(saved.join(columnar::TRADES)).unwrap(), "orphan")
            .unwrap()
            .0[0]
            .id,
        "t"
    );
    drop(store);
    drop(Store::open(dir.path()).unwrap());
    assert_eq!(
        fs::read_dir(&quarantine)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>(),
        entries
    );
    assert_eq!(
        fs::read(saved.join(columnar::EQUITY)).unwrap(),
        equity_bytes
    );
    assert_eq!(
        fs::read(saved.join(columnar::TRADES)).unwrap(),
        trades_bytes
    );
    let names: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        !names
            .iter()
            .any(|name| name.to_string_lossy().starts_with("same."))
    );
}

#[test]
fn startup_rejects_invalid_quarantine_destination() {
    for symlink in [false, true] {
        #[cfg(not(unix))]
        if symlink {
            continue;
        }
        let dir = TempDir::new();
        let store = Store::open(dir.path()).unwrap();
        let root = store.runs.clone();
        let orphan = root.join("orphan");
        fs::create_dir(&orphan).unwrap();
        columnar::write(&orphan, "orphan", &[equity(7.0)], &[]).unwrap();
        let destination = root.join(".orphaned");
        let external = dir.path().join("external");
        fs::create_dir(&external).unwrap();
        if symlink {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&external, &destination).unwrap();
        } else {
            fs::write(&destination, "untouched").unwrap();
        }
        drop(store);
        assert!(Store::open(dir.path()).is_err());
        assert_eq!(
            columnar::read_equity(File::open(orphan.join(columnar::EQUITY)).unwrap())
                .unwrap()
                .0[0]
                .equity,
            7.0
        );
        assert!(orphan.join(columnar::TRADES).is_file());
        assert_eq!(fs::read_dir(&external).unwrap().count(), 0);
        if symlink {
            assert!(fs::symlink_metadata(&destination).unwrap().is_symlink());
            assert_eq!(fs::read_link(&destination).unwrap(), external);
        } else {
            assert_eq!(fs::read(&destination).unwrap(), b"untouched");
        }
    }
}

#[test]
fn startup_reconciles_overwrites_with_the_durable_sqlite_generation() {
    for committed in [false, true] {
        let dir = TempDir::new();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_run(&summary("same"), &[equity(1.0)], &[])
            .unwrap();
        let root = store.runs.clone();
        let mut staged = Publication::stage(&root, "same", &[equity(2.0)], &[]).unwrap();
        staged.publish(|| Ok(())).unwrap();
        if committed {
            store
                .writer
                .lock()
                .unwrap()
                .execute(
                    "UPDATE runs SET publication = ?1 WHERE run_id = 'same'",
                    [&staged.generation],
                )
                .unwrap();
        }
        drop(store);
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(
            store.get_equity_curve("same").unwrap()[0].equity,
            if committed { 2.0 } else { 1.0 }
        );
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }
}

fn legacy_db(path: &Path, ids: &[&str]) -> Connection {
    let conn = Connection::open(path.join("state.sqlite")).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE runs(run_id TEXT PRIMARY KEY, strategy_id TEXT NOT NULL, parent_run_id TEXT,
                           created_at TEXT NOT NULL, summary_json TEXT NOT NULL);
         CREATE TABLE run_curves(run_id TEXT PRIMARY KEY, equity_json TEXT NOT NULL);
         CREATE TABLE run_trades(id TEXT NOT NULL, run_id TEXT NOT NULL, date TEXT NOT NULL,
                                 symbol TEXT NOT NULL, pnl_pct REAL, trade_json TEXT NOT NULL,
                                 PRIMARY KEY(run_id, id));
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    for (i, id) in ids.iter().enumerate() {
        conn.execute(
            "INSERT INTO runs VALUES (?1, 'toy', NULL, '2024-01-01', ?2)",
            params![id, serde_json::to_string(&summary(id)).unwrap()],
        )
        .unwrap();
        if i == 0 {
            let values = vec![equity(1.0); 1000];
            conn.execute(
                "INSERT INTO run_curves VALUES (?1, ?2)",
                params![id, serde_json::to_string(&values).unwrap()],
            )
            .unwrap();
            for trade in [
                trade(id, "t2", "2024-01-01", "US:A", None),
                trade(id, "t10", "2024-01-01", "US:B", Some(-0.0)),
            ] {
                conn.execute(
                    "INSERT INTO run_trades VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        trade.id,
                        id,
                        trade.date,
                        trade.symbol,
                        trade.realized_pnl_pct,
                        serde_json::to_string(&trade).unwrap(),
                    ],
                )
                .unwrap();
            }
        }
    }
    conn
}

fn scalar(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn backups(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("state.sqlite.bak.")
        })
        .collect()
}

fn check_migrated(path: &Path, store: &Store) -> Vec<(Value, Value)> {
    let conn = store.readers.borrow();
    assert_eq!(scalar(&conn, "PRAGMA user_version"), 1);
    assert_eq!(
        scalar(&conn, "SELECT count(*) FROM runs WHERE storage = 'parquet'"),
        2
    );
    assert_eq!(scalar(&conn, "SELECT count(*) FROM run_curves"), 0);
    assert_eq!(scalar(&conn, "SELECT count(*) FROM run_trades"), 0);
    assert_eq!(scalar(&conn, "PRAGMA freelist_count"), 0);
    assert_eq!(fs::read_dir(&store.runs).unwrap().count(), 2);
    let files = backups(path);
    assert_eq!(files.len(), 1);
    let backup = Connection::open_with_flags(&files[0], OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        backup
            .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(scalar(&backup, "PRAGMA user_version"), 0);
    assert_eq!(
        scalar(
            &backup,
            "SELECT count(*) FROM runs WHERE storage = 'sqlite'"
        ),
        2
    );
    assert_eq!(scalar(&backup, "SELECT count(*) FROM run_curves"), 1);
    assert_eq!(scalar(&backup, "SELECT count(*) FROM run_trades"), 2);
    assert!(scalar(&conn, "PRAGMA page_count") < scalar(&backup, "PRAGMA page_count"));
    drop(conn);
    ["a", "b"]
        .into_iter()
        .map(|id| {
            let equity = store.get_equity_curve(id).unwrap();
            let trades = store.query_trades(id, None, None, None, 100).unwrap();
            assert_eq!(
                encode(&equity),
                encode(migration::legacy_equity(&backup, id).unwrap())
            );
            assert_eq!(
                encode(&trades),
                encode(migration::legacy_trades(&backup, id).unwrap())
            );
            (encode(equity), encode(trades))
        })
        .collect()
}

#[test]
fn migrates_uncheckpointed_wal_and_restores_original_backup_in_isolation() {
    let dir = TempDir::new();
    let raw = legacy_db(dir.path(), &["a", "b"]);
    let without_wal = dir.path().join("main-only.sqlite");
    fs::copy(dir.path().join("state.sqlite"), &without_wal).unwrap();
    assert_eq!(
        scalar(
            &Connection::open(without_wal).unwrap(),
            "SELECT count(*) FROM runs"
        ),
        0
    );
    assert!(
        fs::metadata(dir.path().join("state.sqlite-wal"))
            .unwrap()
            .len()
            > 0
    );

    let store = Store::open(dir.path()).unwrap();
    let migrated = check_migrated(dir.path(), &store);
    let original = backups(dir.path()).pop().unwrap();
    let original_bytes = fs::read(&original).unwrap();
    drop((store, raw));
    assert_eq!(
        check_migrated(dir.path(), &Store::open(dir.path()).unwrap()),
        migrated
    );
    assert_eq!(fs::read(&original).unwrap(), original_bytes);

    let restored = TempDir::new();
    fs::copy(original, restored.path().join("state.sqlite")).unwrap();
    let conn = Connection::open(restored.path().join("state.sqlite")).unwrap();
    assert_eq!(scalar(&conn, "PRAGMA user_version"), 0);
    assert_eq!(
        scalar(&conn, "SELECT count(*) FROM runs WHERE storage='sqlite'"),
        2
    );
    assert_eq!(scalar(&conn, "SELECT count(*) FROM run_trades"), 2);
}

#[test]
fn fresh_empty_db_has_no_backup_or_vacuum() {
    let dir = TempDir::new();
    let hooks = Hooks {
        space: |_| panic!("fresh DB checked space"),
        checkpoint: |step| {
            assert_eq!(step, Step::Versioned);
            Ok(())
        },
    };
    let store = Store::open_with(dir.path(), &hooks).unwrap();
    assert!(backups(dir.path()).is_empty());
    assert_eq!(scalar(&store.readers.borrow(), "PRAGMA user_version"), 1);
}

#[test]
fn insufficient_space_and_invalid_legacy_id_fail_before_backup_or_data_changes() {
    let dir = TempDir::new();
    let legacy = legacy_db(dir.path(), &["a"]);
    let hooks = Hooks {
        space: |_| Ok(0),
        ..Hooks::default()
    };
    let error = Store::open_with(dir.path(), &hooks).err().unwrap();
    assert!(error.to_string().contains("insufficient disk space"));
    assert_eq!(scalar(&legacy, "SELECT count(*) FROM runs"), 1);
    assert_eq!(scalar(&legacy, "SELECT count(*) FROM run_curves"), 1);
    assert_eq!(scalar(&legacy, "SELECT count(*) FROM run_trades"), 2);
    assert_eq!(
        scalar(
            &legacy,
            "SELECT count(*) FROM pragma_table_info('runs') WHERE name='storage'"
        ),
        0
    );
    assert!(backups(dir.path()).is_empty());
    assert!(!dir.path().join("runs").exists());

    let invalid = TempDir::new();
    let _conn = legacy_db(invalid.path(), &["../escape"]);
    assert!(
        open_error(invalid.path())
            .to_string()
            .contains("invalid run_id")
    );
    assert!(backups(invalid.path()).is_empty());
    assert_eq!(
        fs::read_dir(invalid.path().join("runs")).unwrap().count(),
        0
    );
}

thread_local! {
    static INTERRUPT: Cell<Option<Step>> = const { Cell::new(None) };
}

fn interrupt_at(step: Step) -> Result<()> {
    if INTERRUPT.get() == Some(step) {
        bail!("injected interruption at {step:?}");
    }
    Ok(())
}

#[test]
fn migration_resumes_at_every_durable_boundary() {
    let full = TempDir::new();
    let _conn = legacy_db(full.path(), &["a", "b"]);
    let expected = check_migrated(full.path(), &Store::open(full.path()).unwrap());

    for step in [
        Step::Prepared,
        Step::BackupIntent,
        Step::BackupWritten,
        Step::BackupVerified,
        Step::Staged,
        Step::Parked,
        Step::Published,
        Step::Verified,
        Step::Marked,
        Step::Deleted,
        Step::Vacuumed,
        Step::Versioned,
    ] {
        let dir = TempDir::new();
        let legacy = legacy_db(dir.path(), &["a", "b"]);
        let hooks = Hooks {
            checkpoint: interrupt_at,
            ..Hooks::default()
        };
        if step == Step::Parked {
            INTERRUPT.set(Some(Step::Published));
            assert!(Store::open_with(dir.path(), &hooks).is_err());
        }
        INTERRUPT.set(Some(step));
        let error = Store::open_with(dir.path(), &hooks)
            .err()
            .expect("fault was not triggered");
        INTERRUPT.set(None);
        assert!(format!("{error:#}").contains(&format!("injected interruption at {step:?}")));

        if step == Step::Deleted {
            assert_eq!(scalar(&legacy, "PRAGMA user_version"), 0);
            assert_eq!(scalar(&legacy, "SELECT count(*) FROM run_curves"), 0);
            assert!(scalar(&legacy, "PRAGMA freelist_count") > 0);
        }
        let before = backups(dir.path())
            .into_iter()
            .map(|file| {
                let bytes = fs::read(&file).unwrap();
                (file, bytes)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            check_migrated(dir.path(), &Store::open(dir.path()).unwrap()),
            expected,
            "{step:?}"
        );
        for (file, bytes) in before {
            assert_eq!(fs::read(file).unwrap(), bytes);
        }
    }
}

#[test]
fn verified_backup_requires_migration_provenance() {
    let dir = TempDir::new();
    let _legacy = legacy_db(dir.path(), &["a", "b"]);
    let hooks = Hooks {
        checkpoint: interrupt_at,
        ..Hooks::default()
    };
    INTERRUPT.set(Some(Step::BackupIntent));
    assert!(Store::open_with(dir.path(), &hooks).is_err());
    INTERRUPT.set(None);
    let pending: String = Connection::open(dir.path().join("state.sqlite"))
        .unwrap()
        .query_row("SELECT backup_name FROM run_migration_v1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let fake = dir.path().join(pending);
    Connection::open(&fake)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated(id INT)")
        .unwrap();
    let before = fs::read(&fake).unwrap();
    Store::open(dir.path()).unwrap();
    assert_eq!(backups(dir.path()).len(), 2);
    assert_eq!(fs::read(fake).unwrap(), before);
}

#[test]
fn research_migration_preserves_pre_m81_sqlite_and_parquet() {
    let dir = TempDir::new();
    let db = dir.path().join("state.sqlite");
    let run = summary("old_run");
    let json = serde_json::to_string_pretty(&run).unwrap();
    let factor =
        r#"{"id":"old_factor","name":"Old Factor","source":{"type":"dsl","expression":"close"}}"#;
    let points = [equity(1.25)];
    let trades = [trade(
        "old_run",
        "trade-1",
        "2024-01-02",
        "US:A",
        Some(0.25),
    )];
    let root = run_files::create_root(dir.path()).unwrap();
    let mut publication = Publication::stage(&root, "old_run", &points, &trades).unwrap();
    publication.publish(|| Ok(())).unwrap();
    publication.finish();
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE runs (
                 run_id TEXT PRIMARY KEY, strategy_id TEXT NOT NULL, parent_run_id TEXT,
                 created_at TEXT NOT NULL, summary_json TEXT NOT NULL,
                 storage TEXT NOT NULL DEFAULT 'sqlite', publication TEXT
             );
             CREATE TABLE factors (id TEXT PRIMARY KEY, spec_json TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE TABLE oos_access_v2 (
                 universe_id TEXT NOT NULL, source_id TEXT NOT NULL, oos_start TEXT NOT NULL,
                 oos_end TEXT NOT NULL, access_count INTEGER NOT NULL,
                 PRIMARY KEY (universe_id, source_id, oos_start, oos_end)
             );
             INSERT INTO oos_access_v2 VALUES ('us', 'us_daily', '2024-01-02', '2024-01-05', 7);",
        ).unwrap();
        conn.execute(
            "INSERT INTO runs VALUES (?1, ?2, ?3, ?4, ?5, 'parquet', ?6)",
            params![
                run.run_id,
                run.strategy_id,
                run.parent_run_id,
                run.created_at,
                json,
                publication.generation
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO factors VALUES ('old_factor', ?1, '2024-01-01')",
            [factor],
        )
        .unwrap();
    }

    for _ in 0..2 {
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(
            encode(store.get_run("old_run").unwrap().unwrap()),
            encode(&run)
        );
        assert_eq!(
            encode(store.get_equity_curve("old_run").unwrap()),
            encode(points.clone())
        );
        assert_eq!(
            encode(store.query_trades("old_run", None, None, None, 10).unwrap()),
            encode(trades.clone())
        );
        assert!(
            store
                .get_factor("old_factor")
                .unwrap()
                .unwrap()
                .parent_factor_id
                .is_none()
        );
        let counts = store.trial_counts().unwrap();
        assert_eq!(
            (counts.total_trials, counts.total_runs, counts.total_evals),
            (1, 1, 0)
        );
        let conn = store.readers.borrow();
        let saved = conn.query_row(
            "SELECT run_id, strategy_id, parent_run_id, created_at, summary_json, storage, publication
             FROM runs",
            [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?,
                          row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?, row.get::<_, String>(6)?)),
        ).unwrap();
        assert_eq!(
            saved,
            (
                run.run_id.clone(),
                run.strategy_id.clone(),
                run.parent_run_id.clone(),
                run.created_at.clone(),
                json.clone(),
                "parquet".into(),
                publication.generation.clone()
            )
        );
        assert_eq!(
            conn.query_row("SELECT spec_json FROM factors", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            factor
        );
        assert_eq!(scalar(&conn, "SELECT access_count FROM oos_access_v2"), 7);
        assert_eq!(scalar(&conn, "SELECT count(*) FROM runs WHERE evidence_sha256 IS NULL AND sweep_id IS NULL AND combo_index IS NULL"), 1);
        assert!(store.load_run_evidence("old_run").unwrap().is_none());
        assert_eq!(scalar(&conn, "SELECT count(*) FROM oos_accesses"), 0);
        assert_eq!(scalar(&conn,
            "SELECT count(*) FROM runs WHERE hypothesis_id IS NULL AND actor IS NULL AND purpose IS NULL
             AND subprocess_code_hash IS NULL AND subprocess_deps_hash IS NULL AND subprocess_params_json IS NULL"
        ), 1);
    }
}

fn research_hypothesis(store: &Store, id: &str) {
    store
        .create_hypothesis(
            qb_schema::CreateHypothesisRequest {
                id: Some(id.into()),
                title: id.into(),
                statement: "fixture".into(),
                family: Some("family".into()),
                created_by: None,
            },
            qb_schema::Actor::Human,
        )
        .unwrap();
}

#[test]
fn research_attachment_rolls_back_with_parquet_publication_and_respects_archive() {
    use qb_schema::{Actor, HypothesisStatus, OosGrantRequest, RunPurpose};
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    research_hypothesis(&store, "first");
    research_hypothesis(&store, "second");
    let mut run = summary("research-run");
    run.hypothesis_id = Some("first".into());
    run.actor = Some(Actor::Agent);
    run.purpose = Some(RunPurpose::Research);
    let points = [equity(1.0)];
    store
        .grant_oos_budget(
            "first",
            OosGrantRequest {
                delta: 1,
                reason: "approved".into(),
                granted_by: None,
            },
        )
        .unwrap();
    let access = store
        .consume_oos_budget(
            "first",
            OosAccessKind::Run,
            &["2024-01-02".into(), "2024-01-05".into()],
        )
        .unwrap();
    store.writer.lock().unwrap().execute_batch(
        "CREATE TEMP TRIGGER reject_run BEFORE INSERT ON runs BEGIN SELECT RAISE(ABORT, 'test failure'); END;"
    ).unwrap();
    assert!(
        store
            .save_run_with_oos_access(&run, &points, &[], Some(access))
            .is_err()
    );
    assert!(store.get_run(&run.run_id).unwrap().is_none());
    assert_eq!(fs::read_dir(&store.runs).unwrap().count(), 0);
    let detail = store.hypothesis_detail("first").unwrap();
    assert_eq!(detail.hypothesis.status, HypothesisStatus::Draft);
    assert_eq!(detail.hypothesis.oos_used, 1);
    assert_eq!(
        scalar(
            &store.readers.borrow(),
            "SELECT count(*) FROM oos_accesses WHERE run_id IS NULL"
        ),
        1
    );
    store
        .writer
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_run")
        .unwrap();

    store
        .save_run_with_oos_access(&run, &points, &[], Some(access))
        .unwrap();
    {
        let conn = store.readers.borrow();
        assert_eq!(
            scalar(
                &conn,
                "SELECT count(*) FROM oos_accesses AS a JOIN runs AS r ON r.run_id = a.run_id
             WHERE a.kind = 'run' AND a.origin = r.actor AND r.purpose = 'research'
             AND a.hypothesis_id = r.hypothesis_id"
            ),
            1
        );
    }
    run.hypothesis_id = Some("second".into());
    assert!(store.save_run(&run, &[equity(2.0)], &[]).is_err());
    assert_eq!(
        store.hypothesis_detail("second").unwrap().hypothesis.status,
        HypothesisStatus::Draft
    );
    run.hypothesis_id = Some("first".into());
    store.archive_hypothesis("first").unwrap();
    assert!(store.save_run(&run, &[equity(3.0)], &[]).is_err());
    assert_eq!(
        encode(store.get_run(&run.run_id).unwrap()),
        encode(Some(run))
    );
    assert_eq!(
        encode(store.get_equity_curve("research-run").unwrap()),
        encode(points)
    );
    assert_eq!(fs::read_dir(&store.runs).unwrap().count(), 1);
}

#[test]
fn opening_an_existing_store_preserves_zero_oos_budget() {
    let dir = TempDir::new();
    {
        let store = Store::open(dir.path()).unwrap();
        research_hypothesis(&store, "legacy");
        store
            .writer
            .lock()
            .unwrap()
            .execute("UPDATE hypotheses SET oos_budget = 0 WHERE id = 'legacy'", [])
            .unwrap();
    }

    let store = Store::open(dir.path()).unwrap();
    let legacy = store.hypothesis_detail("legacy").unwrap();
    assert_eq!(legacy.hypothesis.oos_budget, 0);
    assert_eq!(legacy.hypothesis.oos_used, 0);
    assert!(legacy.oos_grants.is_empty());
}

#[test]
fn research_counts_exclude_other_purposes_and_budget_cannot_overflow() {
    use qb_schema::{Actor, DEFAULT_AGENT_OOS_BUDGET, FactorEvalRecord, OosGrantRequest, RunPurpose};
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    research_hypothesis(&store, "a");
    research_hypothesis(&store, "b");
    assert_eq!(
        store.hypothesis_detail("a").unwrap().hypothesis.oos_budget,
        DEFAULT_AGENT_OOS_BUDGET
    );
    for (index, purpose) in [
        RunPurpose::Research,
        RunPurpose::Robustness,
        RunPurpose::Replay,
    ]
    .into_iter()
    .enumerate()
    {
        let mut run = summary(&format!("r{index}"));
        run.hypothesis_id = Some("a".into());
        run.purpose = Some(purpose);
        store.save_run(&run, &[], &[]).unwrap();
        store
            .save_factor_eval(&FactorEvalRecord {
                eval_id: format!("e{index}"),
                factor_id: "factor".into(),
                hypothesis_id: Some("b".into()),
                expr_hash: "hash".into(),
                param_count: None,
                source_id: "s".into(),
                universe_id: "u".into(),
                timeframe: "1d".into(),
                window: None,
                metrics: json!({}),
                origin: Actor::Human,
                purpose,
                created_at: "2024-01-01".into(),
            })
            .unwrap();
    }
    let counts = store.trial_counts().unwrap();
    assert_eq!(
        (counts.total_trials, counts.total_runs, counts.total_evals),
        (2, 1, 1)
    );
    assert_eq!(store.hypothesis_detail("a").unwrap().family_trials, 2);
    let grant = |delta| OosGrantRequest {
        delta,
        reason: "approved".into(),
        granted_by: None,
    };
    assert!(store.grant_oos_budget("a", grant(u64::MAX)).is_err());
    assert_eq!(
        store
            .grant_oos_budget("a", grant(i64::MAX as u64 - DEFAULT_AGENT_OOS_BUDGET))
            .unwrap()
            .new_budget,
        i64::MAX as u64
    );
    assert!(store.grant_oos_budget("a", grant(1)).is_err());
    let detail = store.hypothesis_detail("a").unwrap();
    assert_eq!(detail.hypothesis.oos_budget, i64::MAX as u64);
    assert_eq!(detail.oos_grants.len(), 1);
}

#[test]
fn evaluation_scope_migrates_legacy_rows_without_reusing_them() {
    use qb_schema::{Actor, FactorEvalRecord, RunPurpose};

    let temp = TempDir::new();
    let old = FactorEvalRecord {
        eval_id: "old".into(),
        factor_id: "factor".into(),
        hypothesis_id: None,
        expr_hash: "hash".into(),
        param_count: None,
        source_id: "prices".into(),
        universe_id: "pool".into(),
        timeframe: "1d".into(),
        window: None,
        metrics: json!({"mean_ic": 0.2}),
        origin: Actor::Human,
        purpose: RunPurpose::Research,
        created_at: "2024-01-01".into(),
    };
    let store = Store::open(temp.path()).unwrap();
    store.save_factor_eval(&old).unwrap();
    store.writer.lock().unwrap().execute_batch(
        "DROP INDEX idx_evals_scope; ALTER TABLE factor_evals DROP COLUMN scope_key;",
    ).unwrap();
    drop(store);

    let store = Store::open(temp.path()).unwrap();
    assert_eq!(store.cached_factor_eval("scope", None).unwrap(), None);
    let new = FactorEvalRecord { eval_id: "new".into(), metrics: json!({"mean_ic": 0.3}), ..old };
    assert_eq!(store.save_scoped_factor_eval(&new, "scope").unwrap(), None);
    let winner = store.save_scoped_factor_eval(&new, "scope").unwrap().unwrap();
    assert_eq!(winner, new.metrics.to_string());
    drop(store);

    let store = Store::open(temp.path()).unwrap();
    let old_key: Option<String> = store.readers.borrow().query_row(
        "SELECT scope_key FROM factor_evals WHERE eval_id = 'old'", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(old_key, None);
    assert_eq!(store.cached_factor_eval("scope", None).unwrap(), Some(winner));
    assert_eq!(store.list_factor_evals(None, None).unwrap().len(), 2);
    // Neither row belongs to a hypothesis, so neither is a trial, including the one saved by an older version.
    assert_eq!(store.trial_counts().unwrap().total_evals, 0);
}

#[test]
fn light_eval_mapping_is_additive_upserted_and_can_outlive_a_scope() {
    use qb_schema::FactorEvalRecord;

    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    store.writer.lock().unwrap().execute("DROP TABLE factor_eval_light", []).unwrap();
    drop(store);

    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.factor_eval_light_scope("light").unwrap(), None);
    let record = FactorEvalRecord {
        eval_id: "evaluation".into(),
        factor_id: "factor".into(),
        hypothesis_id: None,
        expr_hash: "hash".into(),
        param_count: None,
        source_id: "prices".into(),
        universe_id: "pool".into(),
        timeframe: "1d".into(),
        window: None,
        metrics: json!({"mean_ic": 0.2}),
        origin: qb_schema::Actor::Human,
        purpose: qb_schema::RunPurpose::Research,
        created_at: "2024-01-01".into(),
    };
    store.save_scoped_factor_eval(&record, "scope").unwrap();
    std::thread::scope(|threads| {
        let first = threads.spawn(|| store.save_factor_eval_light("light", "scope"));
        let second = threads.spawn(|| store.save_factor_eval_light("light", "scope"));
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });
    let rows: i64 = store.readers.borrow().query_row(
        "SELECT count(*) FROM factor_eval_light", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(rows, 1);
    store.writer.lock().unwrap().execute("DELETE FROM factor_evals WHERE scope_key = 'scope'", []).unwrap();
    drop(store);

    let store = Store::open(dir.path()).unwrap();
    let scope = store.factor_eval_light_scope("light").unwrap().unwrap();
    assert_eq!(scope, "scope");
    assert_eq!(store.cached_factor_eval(&scope, None).unwrap(), None);
    store.save_factor_eval_light("light", "new_scope").unwrap();
    assert_eq!(store.factor_eval_light_scope("light").unwrap().as_deref(), Some("new_scope"));
    let version: i64 = store.readers.borrow().query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
    assert_eq!(version, 1);
    store.clear_factor_eval_light().unwrap();
    assert_eq!(store.factor_eval_light_scope("light").unwrap(), None);
}

#[test]
fn evidence_is_republished_and_rolled_back_with_the_run_generation() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    let root = store.runs.clone();
    let mut run = summary("same");
    let inputs = json!({"frozen": true});
    for (value, evidence) in [(1.0, b"first".as_slice()), (2.0, b"second".as_slice())] {
        store.save_run_with_evidence(&mut run, &[equity(value)], &[], None, evidence, &inputs).unwrap();
        assert_eq!(store.load_run_evidence("same").unwrap(), Some((evidence.to_vec(), Some(sha256_hex(evidence)))));
        assert_eq!(store.get_run("same").unwrap().unwrap().evidence_sha256, Some(sha256_hex(evidence)));
        assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, value);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }
    store.update_verdict("same", Verdict::Supported, "verified").unwrap();
    let stored: Value = serde_json::from_str(&store.get_run_replay_json("same").unwrap().unwrap()).unwrap();
    assert_eq!(stored["replay_inputs"], inputs);
    let mut copy = run.clone();
    copy.run_id = "copied-summary".into();
    store.save_run(&copy, &[equity(9.0)], &[]).unwrap();
    assert!(store.get_run("copied-summary").unwrap().unwrap().evidence_sha256.is_none());
    assert!(store.load_run_evidence("copied-summary").unwrap().is_none());

    store.writer.lock().unwrap().execute_batch(
        "CREATE TRIGGER reject_run BEFORE INSERT ON runs BEGIN SELECT RAISE(ABORT, 'injected transaction failure'); END;",
    ).unwrap();
    assert!(store.save_run_with_evidence(&mut run, &[equity(3.0)], &[], None, b"third", &inputs).is_err());
    assert_eq!(store.load_run_evidence("same").unwrap(), Some((b"second".to_vec(), Some(sha256_hex(b"second")))));
    assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, 2.0);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    assert!(store.load_run_evidence("../same").unwrap_err().is::<InvalidRunId>());
}

#[test]
fn startup_recovers_evidence_with_its_parquet_generation() {
    for (promoted, committed) in [(false, false), (true, false), (true, true)] {
        let dir = TempDir::new();
        let store = Store::open(dir.path()).unwrap();
        let mut run = summary("same");
        store.save_run_with_evidence(&mut run, &[equity(1.0)], &[], None, b"first", &json!({})).unwrap();
        let root = store.runs.clone();
        let mut pending = Publication::stage_with_evidence(&root, "same", &[equity(2.0)], &[], Some(b"second")).unwrap();
        if promoted {
            pending.publish(|| Ok(())).unwrap();
        }
        if committed {
            store.writer.lock().unwrap().execute(
                "UPDATE runs SET publication = ?1, evidence_sha256 = ?2 WHERE run_id = 'same'",
                params![pending.generation, sha256_hex(b"second")],
            ).unwrap();
        }
        drop(store);
        let store = Store::open(dir.path()).unwrap();
        let evidence = if committed { b"second".as_slice() } else { b"first".as_slice() };
        assert_eq!(store.load_run_evidence("same").unwrap(), Some((evidence.to_vec(), Some(sha256_hex(evidence)))));
        assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, if committed { 2.0 } else { 1.0 });
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }
}

#[test]
#[cfg(unix)]
fn unknown_files_and_evidence_symlinks_keep_directories_protected() {
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    let mut run = summary("same");
    store.save_run_with_evidence(&mut run, &[equity(1.0)], &[], None, b"first", &json!({})).unwrap();
    let current = store.runs.join("same");
    let unknown = current.join("user-data");
    fs::write(&unknown, b"owned by user").unwrap();
    assert!(store.save_run_with_evidence(&mut run, &[equity(2.0)], &[], None, b"second", &json!({})).is_err());
    assert_eq!(fs::read(&unknown).unwrap(), b"owned by user");
    fs::remove_file(&unknown).unwrap();

    let evidence = current.join(run_files::EVIDENCE);
    fs::remove_file(&evidence).unwrap();
    let external = dir.path().join("external");
    fs::write(&external, b"keep").unwrap();
    std::os::unix::fs::symlink(&external, &evidence).unwrap();
    assert!(store.load_run_evidence("same").unwrap_err().is::<InvalidRunEvidence>());
    assert!(store.save_run_with_evidence(&mut run, &[equity(2.0)], &[], None, b"second", &json!({})).is_err());
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(fs::read_link(&evidence).unwrap(), external);
    assert_eq!(fs::read(external).unwrap(), b"keep");
    assert_eq!(store.get_equity_curve("same").unwrap()[0].equity, 1.0);
}

#[test]
fn findings_validate_every_reference_before_changing_the_hypothesis() {
    use qb_schema::{Actor, CreateFindingRequest, FactorEvalRecord, FindingVerdict, HypothesisStatus, RunPurpose};
    let dir = TempDir::new();
    let store = Store::open(dir.path()).unwrap();
    research_hypothesis(&store, "a");
    research_hypothesis(&store, "b");
    for id in ["a", "b"] {
        let mut run = summary(id);
        run.hypothesis_id = Some(id.into());
        store.save_run(&run, &[], &[]).unwrap();
        store.save_factor_eval(&FactorEvalRecord {
            eval_id: id.into(), factor_id: "factor".into(), hypothesis_id: Some(id.into()),
            expr_hash: "digest".into(), param_count: None, source_id: "source".into(),
            universe_id: "universe".into(), timeframe: "1d".into(), window: None,
            metrics: json!({}), origin: Actor::Human, purpose: RunPurpose::Research,
            created_at: "2024-01-01".into(),
        }).unwrap();
    }
    let finding = |runs: &[&str], evals: &[&str]| CreateFindingRequest {
        verdict: FindingVerdict::Supported, summary: "reviewed".into(),
        run_ids: runs.iter().map(|id| (*id).into()).collect(),
        eval_ids: evals.iter().map(|id| (*id).into()).collect(),
        supersedes: None, created_by: None,
    };
    for invalid in ["b", "missing"] {
        assert!(store.create_finding("a", finding(&["a", invalid], &["a"]), Actor::Human).is_err());
        assert!(store.create_finding("a", finding(&["a"], &["a", invalid]), Actor::Human).is_err());
    }
    let detail = store.hypothesis_detail("a").unwrap();
    assert_eq!(detail.hypothesis.status, HypothesisStatus::Active);
    assert!(detail.findings.is_empty());
    let saved = store.create_finding("a", finding(&["a"], &["a"]), Actor::Human).unwrap();
    assert_eq!(saved.run_ids, ["a"]);
    assert_eq!(saved.eval_ids, ["a"]);
    assert_eq!(store.hypothesis_detail("a").unwrap().hypothesis.status, HypothesisStatus::Supported);
}

#[test]
fn sweep_restart_settles_pending_rows_and_keeps_published_children() {
    use qb_schema::{
        Actor, CreateSweepRequest, RunPurpose, RunWindow, SweepComboRow, SweepRowStatus,
        SweepStatus, SweepSummary, Timeframe,
    };

    let dir = TempDir::new();
    let id = "sweep_recovery";
    let request: CreateSweepRequest = serde_json::from_value(json!({
        "kind": {"type":"grid","axes":[{"pointer":"/portfolio/selection/n","values":[1,2]}]},
        "base": {"strategy": summary("child").spec, "window":{"in_sample":["2024-01-01","2024-01-05"]}}
    }))
    .unwrap();
    let rows = [0, 1].map(|combo_index| SweepComboRow {
        combo_index,
        label: format!("row {combo_index}"),
        params: Default::default(),
        status: SweepRowStatus::Pending,
        run_id: None,
        sharpe: None,
        cagr: None,
        max_drawdown: None,
        total_return: None,
        error: None,
    });
    {
        let store = Store::open(dir.path()).unwrap();
        store
            .insert_sweep(
                &SweepSummary {
                    sweep_id: id.into(),
                    name: "Interrupted sweep".into(),
                    kind_type: "grid".into(),
                    status: SweepStatus::Running,
                    hypothesis_id: None,
                    actor: Actor::Human,
                    source_id: "source".into(),
                    universe_id: "universe".into(),
                    timeframe: Timeframe::D1,
                    window: RunWindow::default(),
                    total_combos: 2,
                    completed_combos: 0,
                    failed_combos: 0,
                    cancelled_combos: 0,
                    concurrency: 1,
                    created_at: "2024-01-01T00:00:00Z".into(),
                    finished_at: None,
                    error: None,
                },
                &request,
                &rows,
            )
            .unwrap();
        let mut child = summary("child");
        child.sweep_id = Some(id.into());
        child.combo_index = Some(0);
        child.purpose = Some(RunPurpose::Research);
        store
            .save_run_with_evidence(&mut child, &[equity(1.0)], &[], None, b"{}", &json!({}))
            .unwrap();
    }

    for _ in 0..2 {
        let store = Store::open(dir.path()).unwrap();
        let (sweep, rows, _) = store.get_sweep(id).unwrap().unwrap();
        let error = "engine restarted before sweep finished";
        assert_eq!(sweep.status, SweepStatus::Failed);
        assert_eq!(sweep.error.as_deref(), Some(error));
        assert!(sweep.finished_at.is_some());
        assert_eq!((sweep.completed_combos, sweep.failed_combos, sweep.cancelled_combos), (1, 1, 0));
        assert_eq!(rows[0].status, SweepRowStatus::Completed);
        assert_eq!(rows[0].run_id.as_deref(), Some("child"));
        assert_eq!(rows[1].status, SweepRowStatus::Failed);
        assert_eq!(rows[1].error.as_deref(), Some(error));
        assert!(rows[1].run_id.is_none());
        assert_eq!(store.list_runs_filtered(Some(id), false).unwrap().len(), 1);
        assert_eq!(store.trial_counts().unwrap().total_trials, 1);
    }
}
