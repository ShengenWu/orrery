use super::*;
use arrow_array::{
    ArrayRef, Date32Array, Float64Array, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray,
};
use arrow_schema::{Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions};
use parquet::basic::{ColumnOrder, SortOrder};
use parquet::data_type::{ByteArray, ByteArrayType, DoubleType, Int96, Int96Type};
use parquet::file::metadata::{FileMetaData, ParquetMetaData, ParquetMetaDataWriter};
use parquet::file::properties::{EnabledStatistics, WriterProperties, WriterPropertiesBuilder};
use parquet::file::statistics::{Statistics, ValueStatistics};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::parser::parse_message_type;
use qb_adapter_sdk::days_since_epoch;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn probe_parquet_samples_only_the_first_row_group() {
    let dir = TempDir::new();
    let parquet = dir.0.join("a.parquet");
    let dates = vec!["2024-01-02"; 1002];
    let symbols = vec!["A"; dates.len()];
    let mut dates = dates;
    dates[1000] = "2024-02-01";
    dates[1001] = "2025-01-01";
    write_fixture(&parquet, date_array(&dates), Some(&symbols), |props| {
        props.set_max_row_group_row_count(Some(1001))
    });
    fs::write(dir.0.join("b.CSV"), "ts,open\n2024-01-02,1\n").unwrap();
    let result = probe(
        &fs::canonicalize(&dir.0).unwrap(),
        50,
        probe_test_deadline(),
    )
    .unwrap();
    assert!(result.standard_ready);
    assert_eq!(result.format, "mixed");
    assert_eq!(result.inspected_files, ["a.parquet", "b.CSV"]);
    assert_eq!(result.sample.len(), 50);
    assert_eq!(result.sample[0][0], "2024-01-02");
    assert_eq!(result.columns[0].kind, "date");
    assert_eq!(result.columns[0].arrow_type.as_deref(), Some("Date32"));
    assert_eq!(result.time.unwrap().max.as_deref(), Some("2024-01-02"));
    assert_eq!(result.warnings.len(), 1);

    let groups = dir.0.join("groups.parquet");
    write_fixture(
        &groups,
        date_array(&["2024-01-02", "2025-01-02"]),
        Some(&["A", "B"]),
        |props| props.set_max_row_group_row_count(Some(1)),
    );
    let result = probe(
        &fs::canonicalize(groups).unwrap(),
        50,
        probe_test_deadline(),
    )
    .unwrap();
    assert_eq!(result.sample.len(), 1);
    assert_eq!(result.symbols.unwrap().examples, ["A"]);
}

#[test]
fn probe_truncates_unicode_and_limits_comparison_and_symbol_examples() {
    let dir = TempDir::new();
    let header = "ts,symbol,open,high,low,close,volume,comment";
    let mut data = format!("{header}\n");
    let long = "样".repeat(201);
    for index in 0..12 {
        use std::fmt::Write;
        writeln!(data, "2024-01-02,A{index:02},1,2,1,2,5,{long}").unwrap();
    }
    data.push_str("2024-01-02,,1,2,1,2,5,\n");
    fs::write(dir.0.join("00.csv"), data).unwrap();
    for index in 1..=20 {
        let text = if index == 20 { "bad" } else { header };
        fs::write(dir.0.join(format!("{index:02}.csv")), text).unwrap();
    }
    let result = probe(
        &fs::canonicalize(&dir.0).unwrap(),
        50,
        probe_test_deadline(),
    )
    .unwrap();
    assert_eq!(result.file_count, 21);
    assert_eq!(result.inspected_files.len(), 20);
    assert!(result.warnings.is_empty());
    assert_eq!(result.sample[0][7], "样".repeat(200));
    assert_eq!(result.columns[7].null_ratio, 1.0 / 13.0);
    let symbols = result.symbols.unwrap();
    assert_eq!(symbols.distinct_in_sample, 12);
    assert_eq!(symbols.examples.len(), 10);
}

#[test]
fn probe_rejects_excessive_directory_entries() {
    let dir = TempDir::new();
    let path = fs::canonicalize(&dir.0).unwrap();
    for index in 0..=PROBE_FILE_LIMIT {
        fs::File::create(path.join(format!("{index:05}.csv"))).unwrap();
    }
    assert_eq!(probe_failure(&path), "too_many_files");
}

#[cfg(unix)]
#[test]
fn probe_rejects_unreadable_files_and_special_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    let path = fs::canonicalize(&dir.0).unwrap();
    let denied = path.join("denied.csv");
    fs::write(&denied, "ts\n2024-01-02\n").unwrap();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged test process can read mode-000 files. Validate permission
    // error mapping in that environment using the same I/O error kind.
    match fs::File::open(&denied) {
        Ok(_) => assert_eq!(
            ProbeError::io(
                &io::Error::from(ErrorKind::PermissionDenied),
                "unreadable_file",
                &denied
            )
            .code,
            "permission_denied",
        ),
        Err(_) => assert_eq!(probe_failure(&denied), "permission_denied"),
    }
    let fifo = path.join("blocked.csv");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(probe_failure(&fifo), "unsupported_file");
}

fn probe_test_deadline() -> Instant {
    Instant::now() + std::time::Duration::from_secs(10)
}

fn probe_failure(path: &Path) -> &'static str {
    match probe(path, 20, probe_test_deadline()) {
        Ok(_) => panic!("expected probe failure for {}", path.display()),
        Err(error) => error.code,
    }
}

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("qb-standard-test-{}-{n}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn adapter(dir: &TempDir, layout: &str, frequency: &str) -> StandardAdapter {
    StandardAdapter::new(&AdapterArgs {
        path: dir.0.clone(),
        extra: [
            ("layout", layout),
            ("frequency", frequency),
            ("market", "US"),
            ("timezone", "America/New_York"),
            ("currency", "USD"),
            ("adjustment", "raw"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect(),
    })
    .unwrap()
}

fn day(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
}

fn date_array(dates: &[&str]) -> ArrayRef {
    Arc::new(Date32Array::from_iter_values(
        dates.iter().map(|d| days_since_epoch(day(d))),
    ))
}

fn write_fixture(
    path: &Path,
    ts: ArrayRef,
    symbols: Option<&[&str]>,
    options: impl FnOnce(WriterPropertiesBuilder) -> WriterPropertiesBuilder,
) {
    write_fixture_with_extras(path, ts, symbols, &[], options);
}

fn write_fixture_with_extras(
    path: &Path,
    ts: ArrayRef,
    symbols: Option<&[&str]>,
    extras: &[(&str, ArrayRef)],
    options: impl FnOnce(WriterPropertiesBuilder) -> WriterPropertiesBuilder,
) {
    let mut fields = vec![Field::new("ts", ts.data_type().clone(), false)];
    let count = ts.len();
    let mut arrays = vec![ts];
    if let Some(symbols) = symbols {
        fields.push(Field::new("symbol", DataType::Utf8, false));
        arrays.push(Arc::new(StringArray::from_iter_values(
            symbols.iter().copied(),
        )));
    }
    for (c, name) in REQUIRED_FIELDS.iter().enumerate() {
        fields.push(Field::new(*name, DataType::Float64, false));
        arrays.push(Arc::new(Float64Array::from_iter_values(
            (0..count).map(|r| ((c + 1) * 100 + r) as f64),
        )));
    }
    for (name, array) in extras {
        fields.push(Field::new(*name, array.data_type().clone(), true));
        arrays.push(array.clone());
    }
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema.clone(), arrays).unwrap();
    let properties =
        options(WriterProperties::builder().set_max_row_group_row_count(Some(2))).build();
    let mut writer =
        ArrowWriter::try_new(fs::File::create(path).unwrap(), schema, Some(properties)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
}

fn fixture_fields() -> Vec<String> {
    REQUIRED_FIELDS
        .iter()
        .map(|name| name.to_string())
        .collect()
}

fn request(start: Option<&str>, end: Option<&str>, symbols: Option<&[&str]>) -> ReadRequest {
    ReadRequest {
        start: start.map(str::to_string),
        end: end.map(str::to_string),
        symbols: symbols.map(|list| list.iter().map(|s| s.to_string()).collect()),
        fields: fixture_fields(),
    }
}

fn add_bytes(bytes: &mut Vec<u8>, symbol: &str, ts: Ts, bar: &Bar) {
    bytes.extend_from_slice(&(symbol.len() as u64).to_le_bytes());
    bytes.extend_from_slice(symbol.as_bytes());
    match ts {
        Ts::Date(date) => {
            bytes.push(0);
            bytes.extend_from_slice(&days_since_epoch(date).to_le_bytes());
        }
        Ts::Millis(ms) => {
            bytes.push(1);
            bytes.extend_from_slice(&ms.to_le_bytes());
        }
    }
    for value in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
        bytes.extend_from_slice(&value.to_bits().to_le_bytes());
    }
    for value in [bar.vwap, bar.amount, bar.dividend, bar.split_ratio] {
        bytes.push(u8::from(value.is_some()));
        if let Some(value) = value {
            bytes.extend_from_slice(&value.to_bits().to_le_bytes());
        }
    }
}

fn check_equal(adapter: &StandardAdapter, req: &ReadRequest, want_rows: usize) {
    let read = |prune| {
        let mut bytes = Vec::new();
        let mut count = 0;
        adapter
            .read_rows(req, &req.fields, prune, &mut |symbol, ts, bar, _, _| {
                add_bytes(&mut bytes, symbol, ts, bar);
                count += 1;
                Ok(())
            })
            .unwrap();
        (bytes, count)
    };
    let expected = read(false);
    assert_eq!(expected.1, want_rows);
    assert_eq!(read(true), expected);
}

fn builder(path: &Path) -> ParquetRecordBatchReaderBuilder<fs::File> {
    ParquetRecordBatchReaderBuilder::try_new(fs::File::open(path).unwrap()).unwrap()
}

fn assert_kept(path: &Path, req: &ReadRequest, long: bool, want_groups: &[usize]) {
    let builder = builder(path);
    assert_eq!(
        prune::kept_groups(builder.metadata(), builder.schema(), req, long),
        want_groups
    );
    let expected: usize = want_groups
        .iter()
        .map(|&i| builder.metadata().row_group(i).num_rows() as usize)
        .sum();
    let reader =
        parquet_reader(builder, (!long).then_some("US:A"), &req.fields, Some(req)).unwrap();
    let decoded: usize = reader.map(|batch| batch.unwrap().num_rows()).sum();
    assert_eq!(
        decoded, expected,
        "row-group selection must reach the reader"
    );
}

#[test]
fn date32_and_symbol_pruning_skip_unrelated_groups() {
    let dir = TempDir::new();
    let path = dir.0.join("long.parquet");
    write_fixture(
        &path,
        date_array(&[
            "2024-01-01",
            "2024-01-02",
            "2024-02-01",
            "2024-02-02",
            "2024-02-01",
            "2024-02-02",
            "2024-03-01",
            "2024-03-02",
        ]),
        Some(&[
            "US:A", "US:A", "US:A", "US:Z", "US:Z", "US:Z", "US:A", "US:A",
        ]),
        |p| p,
    );
    let adapter = adapter(&dir, "long", "1d");
    let req = request(Some("2024-02-01"), Some("2024-02-02"), Some(&["US:A"]));
    assert_kept(&path, &req, true, &[1]);
    check_equal(&adapter, &req, 1);
    let none = request(Some("2025-02-01"), None, None);
    assert_kept(&path, &none, true, &[]);
    check_equal(&adapter, &none, 0);
}

fn timestamp_array(unit: TimeUnit, timezone: Option<&'static str>) -> ArrayRef {
    let scale = match unit {
        TimeUnit::Second => 1,
        TimeUnit::Millisecond => 1000,
        TimeUnit::Microsecond => 1_000_000,
        TimeUnit::Nanosecond => 1_000_000_000,
    };
    let at = |date, seconds| {
        (day(date)
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            + seconds)
            * scale
    };
    let values = vec![
        at("2024-01-28", 0),
        at("2024-01-28", 86_400) - 1,
        at("2024-01-31", 0),
        at("2024-01-31", 86_400) - 1,
        at("2024-02-01", 0),
        at("2024-02-01", 86_400) - 1,
        at("2024-02-02", 0),
        at("2024-02-02", 86_400) - 1,
        at("2024-02-03", 0),
        at("2024-02-03", 86_400) - 1,
        at("2024-02-04", 0),
        at("2024-02-04", 86_400) - 1,
    ];
    match unit {
        TimeUnit::Second => {
            Arc::new(TimestampSecondArray::from(values).with_timezone_opt(timezone))
        }
        TimeUnit::Millisecond => {
            Arc::new(TimestampMillisecondArray::from(values).with_timezone_opt(timezone))
        }
        TimeUnit::Microsecond => {
            Arc::new(TimestampMicrosecondArray::from(values).with_timezone_opt(timezone))
        }
        TimeUnit::Nanosecond => {
            Arc::new(TimestampNanosecondArray::from(values).with_timezone_opt(timezone))
        }
    }
}

#[test]
fn timestamp_units_and_timezones_keep_a_full_day_of_padding_at_each_edge() {
    for unit in [
        TimeUnit::Second,
        TimeUnit::Millisecond,
        TimeUnit::Microsecond,
        TimeUnit::Nanosecond,
    ] {
        for timezone in [None, Some("UTC"), Some("Asia/Hong_Kong")] {
            let dir = TempDir::new();
            let path = dir.0.join("A.parquet");
            write_fixture(&path, timestamp_array(unit.clone(), timezone), None, |p| p);
            let adapter = adapter(&dir, "per_symbol", "1m");
            assert_eq!(adapter.describe().unwrap().timezone, "America/New_York");
            let req = request(Some("2024-02-01"), Some("2024-02-02"), Some(&["US:A"]));
            assert_kept(&path, &req, false, &[1, 2, 3, 4]);
            check_equal(&adapter, &req, 4);
        }
    }
}

fn with_statistics(path: &Path, column: usize, values: Vec<Option<Statistics>>) {
    let parsed = builder(path);
    let original = parsed.metadata();
    let groups = original
        .row_groups()
        .iter()
        .zip(values)
        .map(|(row, stats)| {
            let mut row = row.clone().into_builder();
            let mut columns = row.take_columns();
            let chunk = columns[column].clone().into_builder();
            columns[column] = match stats {
                Some(stats) => chunk.set_statistics(stats),
                None => chunk.clear_statistics(),
            }
            .build()
            .unwrap();
            row.set_column_metadata(columns).build().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(groups.len(), original.num_row_groups());
    let metadata = ParquetMetaData::new(original.file_metadata().clone(), groups);
    let mut bytes = fs::read(path).unwrap();
    let footer_len =
        u32::from_le_bytes(bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap()) as usize;
    bytes.truncate(bytes.len() - 8 - footer_len);
    ParquetMetaDataWriter::new(&mut bytes, &metadata)
        .finish()
        .unwrap();
    fs::write(path, bytes).unwrap();
}

#[test]
fn integer_time_bounds_are_not_used_as_exact_index_ranges() {
    let dir = TempDir::new();
    let path = dir.0.join("A.parquet");
    write_fixture(
        &path,
        date_array(&[
            "2024-02-01",
            "2024-02-02",
            "2024-04-01",
            "2024-04-02",
            "2024-05-01",
            "2024-05-02",
            "2024-06-01",
            "2024-06-02",
        ]),
        None,
        |p| p,
    );
    let at = |date| days_since_epoch(day(date));
    with_statistics(
        &path,
        0,
        vec![
            Some(Statistics::Int32(
                ValueStatistics::new(
                    Some(at("2024-01-01")),
                    Some(at("2024-02-20")),
                    None,
                    Some(0),
                    false,
                )
                .with_min_is_exact(false)
                .with_max_is_exact(false),
            )),
            Some(Statistics::int32(
                Some(at("2024-05-01")),
                Some(at("2024-03-01")),
                None,
                Some(0),
                false,
            )),
            Some(Statistics::int32(
                Some(at("2024-05-01")),
                None,
                None,
                Some(0),
                false,
            )),
            Some(Statistics::int32(
                Some(at("2024-05-25")),
                Some(at("2024-06-20")),
                None,
                Some(0),
                true,
            )),
        ],
    );
    let adapter = adapter(&dir, "per_symbol", "1d");
    let req = request(Some("2024-02-01"), Some("2024-02-02"), None);
    assert_kept(&path, &req, false, &[0, 1, 2]);
    check_equal(&adapter, &req, 2);
    let inst = adapter.instruments().unwrap();
    assert_eq!(
        (&*inst[0].start, &*inst[0].end),
        ("2024-02-01", "2024-06-02")
    );
}

#[test]
fn missing_and_truncated_symbol_statistics_keep_matches() {
    let dir = TempDir::new();
    let dates = ["2024-02-01"; 4];
    let symbols = ["US:AAA", "US:AAAA", "US:ZZZ", "US:ZZZZ"];
    let path = dir.0.join("long.parquet");
    let req = request(None, None, Some(&["US:AAAA"]));

    write_fixture(&path, date_array(&dates), Some(&symbols), |p| {
        p.set_statistics_enabled(EnabledStatistics::None)
    });
    let adapter = adapter(&dir, "long", "1d");
    assert_kept(&path, &req, true, &[0, 1]);
    check_equal(&adapter, &req, 1);

    write_fixture(&path, date_array(&dates), Some(&symbols), |p| {
        p.set_statistics_truncate_length(Some(3))
    });
    assert!(
        !builder(&path)
            .metadata()
            .row_group(0)
            .column(1)
            .statistics()
            .unwrap()
            .max_is_exact()
    );
    assert_kept(&path, &req, true, &[0, 1]);
    check_equal(&adapter, &req, 1);

    with_statistics(
        &path,
        1,
        vec![
            Some(Statistics::ByteArray(
                ValueStatistics::new(
                    Some(ByteArray::from("US:")),
                    Some(ByteArray::from("US:")),
                    None,
                    Some(0),
                    false,
                )
                .with_min_is_exact(false)
                .with_max_is_exact(false),
            )),
            Some(Statistics::byte_array(
                Some(ByteArray::from("US:ZZZ")),
                Some(ByteArray::from("US:ZZZZ")),
                None,
                Some(0),
                false,
            )),
        ],
    );
    assert_kept(&path, &req, true, &[0]);
    check_equal(&adapter, &req, 1);
}

#[test]
fn deprecated_symbol_min_max_has_no_unsigned_sort_guarantee() {
    let dir = TempDir::new();
    let path = dir.0.join("long.parquet");
    write_fixture(
        &path,
        date_array(&["2024-02-01"; 4]),
        Some(&["US:Ü", "US:A", "US:Z", "US:Z"]),
        |p| p,
    );
    // Legacy byte-array order treats bytes >= 128 as negative.
    with_statistics(
        &path,
        1,
        vec![
            Some(Statistics::byte_array(
                Some(ByteArray::from("US:Ü")),
                Some(ByteArray::from("US:A")),
                None,
                Some(0),
                true,
            )),
            Some(Statistics::byte_array(
                Some(ByteArray::from("US:Z")),
                Some(ByteArray::from("US:Z")),
                None,
                Some(0),
                true,
            )),
        ],
    );
    assert!(
        builder(&path)
            .metadata()
            .row_group(0)
            .column(1)
            .statistics()
            .unwrap()
            .is_min_max_deprecated()
    );
    let req = request(None, None, Some(&["US:Ü"]));
    assert_kept(&path, &req, true, &[0, 1]);
    check_equal(&adapter(&dir, "long", "1d"), &req, 1);
}

#[test]
fn undefined_order_does_not_use_modern_symbol_bounds() {
    let dir = TempDir::new();
    let path = dir.0.join("long.parquet");
    write_fixture(
        &path,
        date_array(&["2024-02-01"; 4]),
        Some(&["US:A", "US:A", "US:Z", "US:Z"]),
        |p| p,
    );
    let req = request(None, None, Some(&["US:A"]));
    assert_kept(&path, &req, true, &[0]);
    let original = builder(&path);
    let footer = original.metadata().file_metadata();
    let mut orders = footer.column_orders().unwrap().clone();
    assert_eq!(
        orders[1],
        ColumnOrder::TYPE_DEFINED_ORDER(SortOrder::UNSIGNED)
    );
    orders[1] = ColumnOrder::UNDEFINED;
    let altered = FileMetaData::new(
        footer.version(),
        footer.num_rows(),
        footer.created_by().map(str::to_string),
        footer.key_value_metadata().cloned(),
        footer.schema_descr_ptr(),
        Some(orders),
    );
    let altered = Arc::new(ParquetMetaData::new(
        altered,
        original.metadata().row_groups().to_vec(),
    ));
    let arrow = ArrowReaderMetadata::try_new(altered.clone(), ArrowReaderOptions::new()).unwrap();
    assert_eq!(
        prune::kept_groups(&altered, original.schema(), &req, true),
        [0, 1]
    );
    let read = |prune: bool| {
        let reader = parquet_reader(
            ParquetRecordBatchReaderBuilder::new_with_metadata(
                fs::File::open(&path).unwrap(),
                arrow.clone(),
            ),
            None,
            &req.fields,
            prune.then_some(&req),
        )
        .unwrap();
        let mut rows = 0;
        let mut bytes = Vec::new();
        for batch in reader {
            let batch = batch.unwrap();
            rows += batch.num_rows();
            emit_batch(
                &batch,
                None,
                &path,
                &[],
                &BTreeMap::new(),
                &mut |symbol, ts, bar, _, _| {
                    if req.wants_symbol(symbol) && req.wants_date_str(&ts_date_string(ts)) {
                        add_bytes(&mut bytes, symbol, ts, bar);
                    }
                    Ok(())
                },
            )
            .unwrap();
        }
        (rows, bytes)
    };
    let actual = read(true);
    assert_eq!(actual.0, 4);
    assert!(!actual.1.is_empty());
    assert_eq!(actual, read(false));
}

fn int96_file(path: &Path) {
    let schema = parse_message_type(
        "message bars { REQUIRED INT96 ts; REQUIRED BINARY symbol (UTF8);
         REQUIRED DOUBLE open; REQUIRED DOUBLE high; REQUIRED DOUBLE low;
         REQUIRED DOUBLE close; REQUIRED DOUBLE volume; }",
    )
    .unwrap();
    let mut writer = SerializedFileWriter::new(
        fs::File::create(path).unwrap(),
        Arc::new(schema),
        Arc::new(
            WriterProperties::builder()
                .set_statistics_enabled(EnabledStatistics::Chunk)
                .build(),
        ),
    )
    .unwrap();
    for date in ["2024-01-01", "2024-02-01", "2024-03-01"] {
        let mut group = writer.next_row_group().unwrap();
        let mut column = group.next_column().unwrap().unwrap();
        let mut ts = Int96::new();
        ts.set_data(0, 0, (2_440_588 + days_since_epoch(day(date))) as u32);
        column
            .typed::<Int96Type>()
            .write_batch(&[ts], None, None)
            .unwrap();
        column.close().unwrap();
        let mut column = group.next_column().unwrap().unwrap();
        column
            .typed::<ByteArrayType>()
            .write_batch(&[ByteArray::from("US:A")], None, None)
            .unwrap();
        column.close().unwrap();
        while let Some(mut column) = group.next_column().unwrap() {
            column
                .typed::<DoubleType>()
                .write_batch(&[1.0], None, None)
                .unwrap();
            column.close().unwrap();
        }
        group.close().unwrap();
    }
    writer.close().unwrap();
}

#[test]
fn int96_time_falls_back_to_exact_row_filtering() {
    let dir = TempDir::new();
    let path = dir.0.join("legacy.parquet");
    int96_file(&path);
    let adapter = adapter(&dir, "long", "1m");
    let req = request(Some("2024-02-01"), Some("2024-02-01"), None);
    assert_kept(&path, &req, true, &[0, 1, 2]);
    check_equal(&adapter, &req, 1);
}

fn csv(path: &Path, rows: &[&str]) {
    fs::write(
        path,
        format!("ts,open,high,low,close,volume\n{}\n", rows.join("\n")),
    )
    .unwrap();
}

#[test]
fn per_symbol_csv_and_index_cache_track_add_modify_and_delete() {
    let dir = TempDir::new();
    let a = dir.0.join("A.csv");
    let b = dir.0.join("B.csv");
    csv(&a, &["2024-01-01,1,2,0,1,9", "2024-02-01,2,3,1,2,7"]);
    let adapter = adapter(&dir, "per_symbol", "1d");
    let v1 = adapter.data_version().unwrap();
    let i1 = adapter.directory_index().unwrap();
    assert!(Arc::ptr_eq(&i1, &adapter.directory_index().unwrap()));
    assert_eq!(adapter.data_version().unwrap(), v1);
    let req = request(Some("2024-02-01"), None, Some(&["US:A"]));
    check_equal(&adapter, &req, 1);

    csv(&b, &["2024-03-01,5,6,4,5,12"]);
    let v2 = adapter.data_version().unwrap();
    let i2 = adapter.directory_index().unwrap();
    assert_ne!(v2, v1);
    assert!(!Arc::ptr_eq(&i1, &i2));
    assert_eq!(
        adapter
            .instruments()
            .unwrap()
            .iter()
            .map(|i| i.symbol.as_str())
            .collect::<Vec<_>>(),
        ["US:A", "US:B"]
    );

    csv(&a, &["2024-01-01,1,2,0,1,9", "2024-04-01,2,3,1,2,7"]);
    let old_mtime = i1.files[0].modified;
    fs::File::options()
        .write(true)
        .open(&a)
        .unwrap()
        .set_modified(old_mtime + std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(fs::metadata(&a).unwrap().len(), i1.files[0].len);
    let v3 = adapter.data_version().unwrap();
    assert_ne!(v3, v2);
    assert_eq!(&adapter.instruments().unwrap()[0].end, "2024-04-01");

    fs::remove_file(&a).unwrap();
    assert_ne!(adapter.data_version().unwrap(), v3);
    assert_eq!(&adapter.instruments().unwrap()[0].symbol, "US:B");
    check_equal(&adapter, &req, 0);
}

#[test]
fn failed_index_scan_does_not_cache_partial_results_or_influence_reads() {
    let dir = TempDir::new();
    let a = dir.0.join("A.csv");
    let b = dir.0.join("B.csv");
    csv(&a, &["2024-01-01,1,2,0,1,9"]);
    let adapter = adapter(&dir, "per_symbol", "1d");
    let cached = adapter.directory_index().unwrap();
    csv(&b, &["BAD-DATE,1,2,0,1,9"]);
    assert!(adapter.instruments().is_err());
    assert!(Arc::ptr_eq(
        &cached,
        adapter.index.lock().unwrap().as_ref().unwrap()
    ));
    check_equal(&adapter, &request(None, None, Some(&["US:A"])), 1);
    csv(&b, &["2024-02-01,1,2,0,1,9"]);
    assert_eq!(adapter.instruments().unwrap().len(), 2);
}

#[test]
fn categorical_dictionary_preserves_nulls_and_empty_strings_for_all_key_types() {
    fn check<K: ArrowDictionaryKeyType>(keys: arrow_array::PrimitiveArray<K>) {
        for values in [
            Arc::new(StringArray::from(vec![Some(""), None, Some("sector")])) as ArrayRef,
            Arc::new(LargeStringArray::from(vec![Some(""), None, Some("sector")])),
        ] {
            let dict = DictionaryArray::try_new(keys.clone(), values).unwrap();
            let categories = CategoryArray::new(&dict).unwrap();
            assert_eq!(
                (0..dict.len()).map(|row| categories.get(row)).collect::<Vec<_>>(),
                [Some(""), None, None, Some("sector")],
            );
        }
    }

    let keys = [Some(0), Some(1), None, Some(2)];
    check(arrow_array::Int8Array::from_iter(keys));
    check(arrow_array::Int16Array::from_iter(keys.map(|key| key.map(i16::from))));
    check(arrow_array::Int32Array::from_iter(keys.map(|key| key.map(i32::from))));
    check(arrow_array::Int64Array::from_iter(keys.map(|key| key.map(i64::from))));
    check(arrow_array::UInt8Array::from_iter([Some(0), Some(1), None, Some(2)]));
    check(arrow_array::UInt16Array::from_iter([Some(0), Some(1), None, Some(2)]));
    check(arrow_array::UInt32Array::from_iter([Some(0), Some(1), None, Some(2)]));
    check(arrow_array::UInt64Array::from_iter([Some(0), Some(1), None, Some(2)]));
}

fn assert_extension_values(adapter: &StandardAdapter) {
    let mut req = request(None, None, None);
    req.fields = ["market_cap", "pe_ttm", "funding_rate"]
        .map(str::to_string)
        .to_vec();
    let batches =
        qb_adapter_sdk::read_collect(adapter, &adapter.describe().unwrap(), &req).unwrap();
    for (name, expected) in [
        ("market_cap", 1200.0),
        ("pe_ttm", 7.5),
        ("funding_rate", -0.125),
    ] {
        let values = batches[0]
            .column_by_name(name)
            .unwrap()
            .as_primitive::<Float64Type>();
        assert_eq!(values.value(0), expected, "{name}");
        assert!(values.is_null(1), "{name}");
    }
    adapter
        .read_rows(&req, &req.fields, true, &mut |_, ts, _, extra, _| {
            if ts == Ts::Date(day("2024-01-03")) {
                for name in &req.fields {
                    assert_eq!(extra(name), None);
                }
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn parquet_registers_extensions_in_table_order_and_projects_requested_columns() {
    use arrow_array::{Decimal128Array, Float16Array, Float32Array, UInt64Array};

    let dir = TempDir::new();
    let path = dir.0.join("bars.parquet");
    write_fixture_with_extras(
        &path,
        date_array(&["2024-01-02", "2024-01-03"]),
        Some(&["US:A", "US:A"]),
        &[
            (
                "pe_ttm",
                Arc::new(Float32Array::from(vec![Some(7.5), None])),
            ),
            (
                "market_cap",
                Arc::new(UInt64Array::from(vec![Some(1200), None])),
            ),
            ("amount", Arc::new(Float64Array::from(vec![100.0, 100.0]))),
            (
                "funding_rate",
                Arc::new(Float16Array::from_iter([
                    Some(
                        <Float16Type as arrow_array::types::ArrowPrimitiveType>::Native::from_f64(
                            -0.125,
                        ),
                    ),
                    None,
                ])),
            ),
            (
                "sector",
                Arc::new(StringArray::from(vec!["tech", "energy"])),
            ),
            (
                "decimal",
                Arc::new(
                    Decimal128Array::from(vec![50, 60])
                        .with_precision_and_scale(8, 2)
                        .unwrap(),
                ),
            ),
            (
                "flag",
                Arc::new(arrow_array::BooleanArray::from(vec![true, false])),
            ),
        ],
        |props| props,
    );
    let adapter = adapter(&dir, "long", "1d");
    let mut warnings = Vec::new();
    let (fields, categories) = adapter
        .detect_fields(|warning| warnings.push(warning))
        .unwrap();
    assert_eq!(
        &fields[REQUIRED_FIELDS.len()..],
        ["amount", "pe_ttm", "market_cap", "funding_rate"]
    );
    assert_eq!(categories, ["sector"]);
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("\"decimal\": unsupported type Decimal"));
    assert!(warnings[1].contains("\"flag\": unsupported type Boolean"));
    assert_extension_values(&adapter);

    let mut req = request(None, None, None);
    req.fields = vec!["close".into()];
    let reader = parquet_reader(builder(&path), None, &req.fields, Some(&req)).unwrap();
    let batch = reader.into_iter().next().unwrap().unwrap();
    assert_eq!(
        batch
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect::<Vec<_>>(),
        ["ts", "symbol", "close"]
    );

    // A later file has a different type for a registered extension. A close-only
    // read still succeeds through Adapter::read, and requesting the extension fails.
    write_fixture_with_extras(
        &dir.0.join("later.parquet"),
        date_array(&["2024-01-04"]),
        Some(&["US:A"]),
        &[("pe_ttm", Arc::new(StringArray::from(vec!["bad"])))],
        |props| props,
    );
    let read = |req: &ReadRequest| {
        qb_adapter_sdk::read_collect(&adapter, &adapter.describe().unwrap(), req)
    };
    assert_eq!(read(&req).unwrap()[0].num_rows(), 3);
    req.fields.push("pe_ttm".into());
    assert!(
        format!("{:#}", read(&req).unwrap_err()).contains("expected an extension numeric type")
    );
}

#[test]
fn csv_registers_sampled_numeric_columns_and_warns_for_skipped_names() {
    let dir = TempDir::new();
    let path = dir.0.join("bars.csv");
    let mut headers = vec![
        "symbol",
        "ts",
        "open",
        "high",
        "low",
        "close",
        "volume",
        "market_cap",
        "pe_ttm",
        "funding_rate",
        "not-numeric",
        "date",
        "time",
        "member",
        "market_cap",
        "mixed",
    ];
    let names: Vec<_> = (0..62).map(|i| format!("extra_{i}")).collect();
    headers.extend(names.iter().map(String::as_str));
    let mut first = vec![
        "US:A",
        "2024-01-02",
        "10",
        "10",
        "10",
        "10",
        "200",
        "1200",
        "7.5",
        "-0.125",
        "3",
        "4",
        "5",
        "6",
        "99",
        "1",
    ];
    let mut second = vec![
        "US:A",
        "2024-01-03",
        "10",
        "10",
        "10",
        "10",
        "200",
        "",
        "  ",
        "",
        "3",
        "4",
        "5",
        "6",
        "99",
        "text",
    ];
    first.extend(std::iter::repeat_n("1", names.len()));
    second.extend(std::iter::repeat_n("", names.len()));
    fs::write(
        path,
        format!(
            "{}\n{}\n{}\n",
            headers.join(","),
            first.join(","),
            second.join(",")
        ),
    )
    .unwrap();
    let adapter = adapter(&dir, "long", "1d");
    let mut warnings = Vec::new();
    let (fields, categories) = adapter
        .detect_fields(|warning| warnings.push(warning))
        .unwrap();
    assert!(categories.is_empty());
    assert_eq!(fields.len(), REQUIRED_FIELDS.len() + 64);
    assert_eq!(
        &fields[REQUIRED_FIELDS.len()..][..3],
        ["market_cap", "pe_ttm", "funding_rate"]
    );
    assert_eq!(fields.last().unwrap(), "extra_60");
    assert!(!fields.iter().any(|f| f == "mixed"));
    assert_eq!(warnings.len(), 6);
    for detail in [
        "\"not-numeric\": invalid column name",
        "\"date\": reserved column name",
        "\"time\": reserved column name",
        "\"member\": reserved column name",
        "\"market_cap\": duplicate column name",
        "\"extra_61\": 64 extension columns already registered",
    ] {
        assert!(
            warnings.iter().any(|warning| warning.contains(detail)),
            "{detail}"
        );
    }
    assert_extension_values(&adapter);
}

#[test]
fn csv_inference_stops_at_the_sample_boundary() {
    let dir = TempDir::new();
    let path = dir.0.join("bars.csv");
    let mut data = String::from("symbol,ts,open,high,low,close,volume,sampled\n");
    data.push_str(&"US:A,2024-01-02,10,10,10,10,200,1\n".repeat(CSV_SAMPLE_ROWS));
    data.push_str("US:A,2024-01-03,10,10,10,10,200,late text\n");
    fs::write(path, data).unwrap();
    assert_eq!(
        adapter(&dir, "long", "1d")
            .describe()
            .unwrap()
            .fields
            .last()
            .unwrap(),
        "sampled"
    );
}

#[test]
fn csv_precision_check_compares_decimal_integer_magnitudes() {
    for raw in [
        "9007199254740993",
        "-9007199254740993",
        "+0009007199254740993",
        "-10000000000000000000000000000000000000000",
    ] {
        assert!(csv_integer_exceeds_precision(raw), "{raw}");
    }
    for raw in [
        "",
        "0",
        "-000",
        "9007199254740991",
        "9007199254740992",
        "-9007199254740992",
        "+0009007199254740992",
        "9007199254740993.0",
        "-9.007199254740993e15",
        "9007199254740993abc",
        "+-9007199254740993",
    ] {
        assert!(!csv_integer_exceeds_precision(raw), "{raw}");
    }
}

#[test]
fn csv_precision_warnings_are_projected_and_deduplicated_per_file_and_column() {
    use std::cell::RefCell;

    let dir = TempDir::new();
    let paths = [dir.0.join("first.csv"), dir.0.join("second.csv")];
    for path in &paths {
        fs::write(
            path,
            "symbol,ts,open,high,low,close,volume,positive,negative,ignored,non_integer\n\
             US:A,2024-01-02,10,10,10,9007199254740993,200,9007199254740992,-9007199254740992,9007199254740993,9007199254740993.0\n\
             US:A,2024-01-03,10,10,10,9007199254740993,200, +0009007199254740993 ,-9007199254740993,9007199254740993,9.007199254740993e15\n\
             US:A,2024-01-04,10,10,10,9007199254740993,200,9007199254740993,-9007199254740993,9007199254740993,\n",
        )
        .unwrap();
    }
    let adapter = adapter(&dir, "long", "1d");
    let scan = |path: &Path, names: &[&str]| {
        let fields: Vec<_> = names.iter().map(|name| name.to_string()).collect();
        let warnings = RefCell::new(Vec::new());
        adapter
            .scan_csv(
                path,
                None,
                &fields,
                &mut |_, ts, bar, extra, _| {
                    assert_eq!(bar.close, MAX_EXACT_INTEGER as f64);
                    assert_eq!(extra("ignored"), None);
                    if names.contains(&"positive") {
                        assert_eq!(extra("positive"), Some(MAX_EXACT_INTEGER as f64));
                        assert_eq!(extra("negative"), Some(-(MAX_EXACT_INTEGER as f64)));
                        let expected_non_integer =
                            (ts != Ts::Date(day("2024-01-04"))).then_some(MAX_EXACT_INTEGER as f64);
                        assert_eq!(extra("non_integer"), expected_non_integer);
                        if ts == Ts::Date(day("2024-01-02")) {
                            assert!(warnings.borrow().is_empty());
                        }
                    } else {
                        assert_eq!(extra("positive"), None);
                    }
                    Ok(())
                },
                |warning| warnings.borrow_mut().push(warning),
            )
            .unwrap();
        warnings.into_inner()
    };

    for path in &paths {
        assert!(scan(path, &["close"]).is_empty());
        let warnings = scan(path, &["close", "positive", "negative", "non_integer"]);
        assert_eq!(
            warnings,
            [
                integer_precision_warning(path, "positive"),
                integer_precision_warning(path, "negative"),
            ]
        );
    }
}

#[test]
fn parquet_precision_warning_checks_integer_values_before_casting() {
    use arrow_array::{Int64Array, UInt64Array};

    let limit = MAX_EXACT_INTEGER as i64;
    assert!(
        !extra_array(&Int64Array::from(vec![-limit, limit]))
            .unwrap()
            .1
    );
    assert!(
        !extra_array(&UInt64Array::from(vec![MAX_EXACT_INTEGER]))
            .unwrap()
            .1
    );
    for value in [limit + 1, -limit - 1, i64::MIN] {
        assert!(extra_array(&Int64Array::from(vec![value])).unwrap().1);
    }
    assert!(
        extra_array(&UInt64Array::from(vec![MAX_EXACT_INTEGER + 1]))
            .unwrap()
            .1
    );
}

#[test]
fn typed_observations_and_incomplete_coverage(){
    use serde_json::json;
    let dir=TempDir::new();
    let event=json!({"symbol":"US:ANT","source":"daily","origin":"alpaca:/v2/assets",
        "alpaca_asset_id":"12345678-1234-4123-8123-123456789abc","known_at":"2024-01-02T22:01:00Z",
        "observed_at":"2024-01-02T22:01:00Z","valid_from":null,"valid_to":null,"extra":"ignore"});
    fs::write(dir.0.join("identity_observations.v1.jsonl"),format!("{event}\n{event}\n")).unwrap();
    let coverage=json!({"source":"daily","requested":{"US:ANT":"2024-01-02T00:00:00Z"},
        "failed":[{"symbol":"US:ANT"}],"adjustment":"raw","asof":"-","complete":true,
        "end":"2024-01-04T00:00:00Z","finished_at":"2024-01-05T00:00:00Z"});
    fs::write(dir.0.join("download_coverage.v1.jsonl"),coverage.to_string()).unwrap();
    let mut rows:Vec<InstrumentEntry>=serde_json::from_value(json!([{"symbol":"US:ANT","start":"2024-01-02","end":"2024-01-04"}])).unwrap();
    super::attach_observations(&dir.0,&mut rows).unwrap();
    let facts=&rows[0].identity_evidence;
    assert_eq!(facts.len(),2);
    assert!(facts.iter().all(|v|v.get("extra").is_none()));
    assert!(facts.iter().any(|v|v["status"]=="incomplete"));
    assert!(facts.iter().any(|v|v["alpaca_asset_id"]==event["alpaca_asset_id"] && v["valid_from"].is_null()));
}
