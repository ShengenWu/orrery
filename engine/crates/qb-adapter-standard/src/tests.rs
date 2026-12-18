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
            .read_rows(req, &req.fields, prune, &mut |symbol, ts, bar, _| {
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
            emit_batch(&batch, None, &path, &[], &mut |symbol, ts, bar, _| {
                if req.wants_symbol(symbol) && req.wants_date_str(&ts_date_string(ts)) {
                    add_bytes(&mut bytes, symbol, ts, bar);
                }
                Ok(())
            })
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
