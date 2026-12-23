//! Built-in adapter for data that is already in the Orrery standard format
//! (`docs/06-data-model.md` §4): Parquet or CSV, `long` or `per_symbol` layout.
//!
//! Registry adapter args: `layout`, `market`, `frequency`, `timezone`, `currency`, `adjustment`.

mod prune;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::{
    ArrowDictionaryKeyType, Date32Type, Float16Type, Float32Type, Float64Type, Int8Type, Int16Type,
    Int32Type, Int64Type, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, DictionaryArray, Float64Array, LargeStringArray, RecordBatch, StringArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::NaiveDate;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use qb_adapter_sdk::{
    Adapter, AdapterArgs, Bar, BarSink, InstrumentEntry, NaturalOrder, OPTIONAL_FIELDS,
    REQUIRED_FIELDS, ReadRequest, SourceDescription, Ts, date_from_days, is_reserved_field,
};
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Long,
    PerSymbol,
}

#[derive(PartialEq, Eq, Hash)]
struct FileStamp {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

struct DirectoryIndex {
    files: Vec<FileStamp>,
    instruments: Vec<InstrumentEntry>,
}

const MAX_EXTRA_FIELDS: usize = 64;
const CSV_SAMPLE_ROWS: usize = 1000;
const MAX_EXACT_INTEGER: u64 = 1 << 53;

enum ColumnKind {
    Numeric,
    Category,
    Unsupported(DataType),
    Other,
}

type EmitRow<'a> = dyn for<'batch> FnMut(
        &str,
        Ts,
        &Bar,
        &dyn Fn(&str) -> Option<f64>,
        &dyn Fn(&str) -> Option<&'batch str>,
    ) -> Result<()>
    + 'a;

pub struct StandardAdapter {
    root: PathBuf,
    layout: Layout,
    desc: SourceDescription,
    index: Mutex<Option<Arc<DirectoryIndex>>>,
}

impl StandardAdapter {
    pub fn new(args: &AdapterArgs) -> Result<Self> {
        let need = |k: &str| -> Result<String> {
            args.get(k).map(str::to_string).ok_or_else(|| {
                anyhow!(
                    "standard adapter needs --{} (set it in the registry entry)",
                    k
                )
            })
        };
        let layout = match need("layout")?.as_str() {
            "long" => Layout::Long,
            "per_symbol" => Layout::PerSymbol,
            other => bail!("layout must be 'long' or 'per_symbol', got '{}'", other),
        };
        if !args.path.is_dir() {
            bail!("data directory not found: {}", args.path.display());
        }
        let mut adapter = StandardAdapter {
            root: args.path.clone(),
            layout,
            index: Mutex::new(None),
            desc: SourceDescription {
                kind: Default::default(),
                market: need("market")?,
                frequency: need("frequency")?,
                timezone: need("timezone")?,
                currency: need("currency")?,
                adjustment: need("adjustment")?,
                fields: Vec::new(),
                categorical_fields: Vec::new(),
                natural_order: if layout == Layout::PerSymbol {
                    NaturalOrder::BySymbol
                } else {
                    NaturalOrder::ByTime
                },
                memberships: Vec::new(),
            },
        };
        (adapter.desc.fields, adapter.desc.categorical_fields) =
            adapter.detect_fields(|warning| eprintln!("warning: {warning}"))?;
        Ok(adapter)
    }

    fn file_stamps(&self) -> Result<Vec<FileStamp>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.root)
            .with_context(|| format!("cannot read {}", self.root.display()))?
        {
            let path = entry?.path();
            if !matches!(ext(&path).as_deref(), Some("parquet" | "csv")) {
                continue;
            }
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot stat {}", path.display()));
                }
            };
            if metadata.is_file() {
                files.push(FileStamp {
                    path,
                    modified: metadata.modified()?,
                    len: metadata.len(),
                });
            }
        }
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn data_files(&self) -> Result<Vec<FileStamp>> {
        let files = self.file_stamps()?;
        if files.is_empty() {
            bail!("no .parquet or .csv files in {}", self.root.display());
        }
        Ok(files)
    }

    /// An opaque fingerprint of the current sorted list of files, sizes and mtimes.
    pub fn data_version(&self) -> Result<String> {
        let mut hash = DefaultHasher::new();
        self.file_stamps()?.hash(&mut hash);
        Ok(format!("{:016x}", hash.finish()))
    }

    fn directory_index(&self) -> Result<Arc<DirectoryIndex>> {
        let mut cache = self.index.lock().unwrap();
        let files = self.data_files()?;
        if let Some(index) = cache.as_ref().filter(|index| index.files == files) {
            return Ok(index.clone());
        }

        let mut ranges: BTreeMap<String, (String, String)> = BTreeMap::new();
        for file in &files {
            let fixed =
                (self.layout == Layout::PerSymbol).then(|| self.symbol_for_file(&file.path));
            // Scan ts rather than treating inexact numeric footer bounds as actual extrema.
            self.scan_file(
                &file.path,
                fixed.as_deref(),
                &[],
                None,
                &mut |symbol, ts, _, _, _| {
                    let date = ts_date_string(ts);
                    let (start, end) = ranges
                        .entry(symbol.to_string())
                        .or_insert_with(|| (date.clone(), date.clone()));
                    if date < *start {
                        *start = date.clone();
                    }
                    if date > *end {
                        *end = date;
                    }
                    Ok(())
                },
            )?;
        }
        if self.file_stamps()? != files {
            bail!("data files changed while indexing {}", self.root.display());
        }
        let index = Arc::new(DirectoryIndex {
            files,
            instruments: ranges
                .into_iter()
                .map(|(symbol, (start, end))| InstrumentEntry {
                    symbol,
                    start,
                    end,
                    name: None,
                    kind: None,
                    lot_size: None,
                    tick_size: None,
                    multiplier: None,
                    margin_rate: None,
                    shortable: None,
                })
                .collect(),
        });
        *cache = Some(index.clone());
        Ok(index)
    }

    fn detect_fields(&self, mut warn: impl FnMut(String)) -> Result<(Vec<String>, Vec<String>)> {
        let first = self.data_files()?.into_iter().next().unwrap().path;
        let columns = if ext(&first).as_deref() == Some("parquet") {
            let builder = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&first)?)?;
            builder
                .schema()
                .fields()
                .iter()
                .map(|field| (field.name().clone(), parquet_column_kind(field.data_type())))
                .collect()
        } else {
            csv_columns(&first)?
        };
        let cols: Vec<_> = columns.iter().map(|(name, _)| name.as_str()).collect();
        let mut fields = Vec::new();
        for f in REQUIRED_FIELDS {
            if !cols.contains(&f) {
                bail!(
                    "{}: missing required column '{}' (columns: {})",
                    first.display(),
                    f,
                    cols.join(", ")
                );
            }
            fields.push(f.to_string());
        }
        for f in OPTIONAL_FIELDS {
            if cols.contains(&f) {
                fields.push(f.to_string());
            }
        }
        if !cols.contains(&"ts") {
            bail!("{}: missing required column 'ts'", first.display());
        }
        if self.layout == Layout::Long && !cols.contains(&"symbol") {
            bail!(
                "{}: layout 'long' requires a 'symbol' column",
                first.display()
            );
        }
        let mut categorical_fields = Vec::new();
        let mut seen = HashSet::new();
        let mut extra_count = 0;
        for (name, kind) in &columns {
            let name = name.as_str();
            let reason = if !seen.insert(name) {
                "duplicate column name"
            } else if matches!(name, "ts" | "symbol") || Bar::is_standard(name) {
                continue;
            } else if matches!(kind, ColumnKind::Category) && !is_reserved_field(name) {
                // Keep the existing Parquet category naming rules.
                categorical_fields.push(name.to_string());
                continue;
            } else if !valid_extra_name(name) {
                "invalid column name"
            } else if is_reserved_field(name) || matches!(name, "member" | "date" | "time") {
                "reserved column name"
            } else {
                match kind {
                    ColumnKind::Unsupported(data_type) => {
                        warn(format!(
                            "{}: skipping column {name:?}: unsupported type {data_type:?}",
                            first.display()
                        ));
                        continue;
                    }
                    ColumnKind::Numeric if extra_count < MAX_EXTRA_FIELDS => {
                        fields.push(name.to_string());
                        extra_count += 1;
                        continue;
                    }
                    ColumnKind::Numeric => "64 extension columns already registered",
                    _ => continue,
                }
            };
            warn(format!(
                "{}: skipping column {name:?}: {reason}",
                first.display()
            ));
        }
        Ok((fields, categorical_fields))
    }

    fn symbol_for_file(&self, p: &Path) -> String {
        let code = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        format!("{}:{}", self.desc.market, code)
    }

    /// Read rows of one file, passing a borrowed category lookup for each row.
    fn scan_file(
        &self,
        p: &Path,
        fixed_symbol: Option<&str>,
        fields: &[String],
        prune: Option<&ReadRequest>,
        f: &mut EmitRow<'_>,
    ) -> Result<()> {
        match ext(p).as_deref() {
            Some("parquet") => self.scan_parquet(p, fixed_symbol, fields, prune, f),
            Some("csv") => self.scan_csv(p, fixed_symbol, fields, f, |warning| {
                eprintln!("warning: {warning}");
            }),
            _ => Ok(()),
        }
    }

    fn scan_parquet(
        &self,
        p: &Path,
        fixed_symbol: Option<&str>,
        fields: &[String],
        prune: Option<&ReadRequest>,
        f: &mut EmitRow<'_>,
    ) -> Result<()> {
        let file = fs::File::open(p)?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
        let mut category_fields = Vec::new();
        for name in &self.desc.categorical_fields {
            if !fields.contains(name) {
                continue;
            }
            if let Ok(field) = builder.schema().field_with_name(name) {
                if !is_category_type(field.data_type()) {
                    return Err(category_type_error(p, name, field.data_type()));
                }
                category_fields.push(name.as_str());
            }
        }
        let numeric_fields: Vec<_> = fields
            .iter()
            .filter(|name| !Bar::is_standard(name) && self.desc.fields.contains(name))
            .map(String::as_str)
            .collect();
        let reader = parquet_reader(builder, fixed_symbol, fields, prune)?;
        let mut warned = HashSet::new();
        for batch in reader {
            let batch = batch?;
            let mut extras = BTreeMap::new();
            for &name in &numeric_fields {
                if let Some(column) = batch.column_by_name(name) {
                    let (values, imprecise) = extra_array(column.as_ref())
                        .with_context(|| format!("{}: column {name:?}", p.display()))?;
                    if imprecise && warned.insert(name) {
                        eprintln!("warning: {}", integer_precision_warning(p, name));
                    }
                    extras.insert(name, values);
                }
            }
            emit_batch(&batch, fixed_symbol, p, &category_fields, &extras, f)?;
        }
        Ok(())
    }

    fn read_rows(
        &self,
        req: &ReadRequest,
        fields: &[String],
        prune: bool,
        emit: &mut EmitRow<'_>,
    ) -> Result<()> {
        for file in self.data_files()? {
            let fixed =
                (self.layout == Layout::PerSymbol).then(|| self.symbol_for_file(&file.path));
            if fixed
                .as_deref()
                .is_some_and(|symbol| !req.wants_symbol(symbol))
            {
                continue;
            }
            self.scan_file(
                &file.path,
                fixed.as_deref(),
                fields,
                prune.then_some(req),
                &mut |symbol, ts, bar, extra, category| {
                    if req.wants_symbol(symbol) && req.wants_date_str(&ts_date_string(ts)) {
                        emit(symbol, ts, bar, extra, category)?;
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn scan_csv(
        &self,
        p: &Path,
        fixed_symbol: Option<&str>,
        fields: &[String],
        f: &mut EmitRow<'_>,
        warn: impl Fn(String),
    ) -> Result<()> {
        let mut rdr = csv::Reader::from_path(p)?;
        let headers = rdr.headers()?.clone();
        let pos = |n: &str| headers.iter().position(|h| h == n);
        let i_ts = pos("ts").ok_or_else(|| anyhow!("{}: missing 'ts' column", p.display()))?;
        let i_sym = pos("symbol");
        let idx: BTreeMap<_, _> = fields
            .iter()
            .filter(|name| self.desc.fields.contains(name))
            .filter_map(|name| {
                let index = pos(name)?;
                Some((name.as_str(), (index, Cell::new(!Bar::is_standard(name)))))
            })
            .collect();
        let daily = self.desc.frequency == "1d";
        for (line, rec) in rdr.records().enumerate() {
            let rec = rec?;
            let ts_raw = rec.get(i_ts).unwrap_or("").trim();
            let ts = if daily {
                Ts::Date(
                    NaiveDate::parse_from_str(ts_raw, "%Y-%m-%d").with_context(|| {
                        format!(
                            "{} line {}: ts '{}' is not YYYY-MM-DD",
                            p.display(),
                            line + 2,
                            ts_raw
                        )
                    })?,
                )
            } else {
                let dt = chrono::DateTime::parse_from_rfc3339(ts_raw).with_context(|| {
                    format!(
                        "{} line {}: ts '{}' is not RFC 3339",
                        p.display(),
                        line + 2,
                        ts_raw
                    )
                })?;
                Ts::Millis(dt.timestamp_millis())
            };
            let raw_value = |name: &str| {
                let (index, check_precision) = idx.get(name)?;
                Some((rec.get(*index)?.trim(), check_precision))
            };
            let value = |name: &str| -> Option<f64> {
                raw_value(name).and_then(|(raw, _)| raw.parse().ok())
            };
            let extra = |name: &str| -> Option<f64> {
                let (raw, check_precision) = raw_value(name)?;
                if check_precision.get() && csv_integer_exceeds_precision(raw) {
                    warn(integer_precision_warning(p, name));
                    check_precision.set(false);
                }
                raw.parse().ok()
            };
            let num = |name: &str| value(name).unwrap_or(f64::NAN);
            let opt = |name: &str| value(name).filter(|v| !v.is_nan());
            let bar = Bar {
                open: num("open"),
                high: num("high"),
                low: num("low"),
                close: num("close"),
                volume: num("volume"),
                vwap: opt("vwap"),
                amount: opt("amount"),
                dividend: opt("dividend"),
                split_ratio: opt("split_ratio"),
            };
            let sym = match (fixed_symbol, i_sym) {
                (Some(s), _) => s.to_string(),
                (None, Some(i)) => rec.get(i).unwrap_or("").to_string(),
                (None, None) => bail!("{}: missing 'symbol' column", p.display()),
            };
            f(&sym, ts, &bar, &extra, &|_| None)?;
        }
        Ok(())
    }
}

fn parquet_reader(
    builder: ParquetRecordBatchReaderBuilder<fs::File>,
    fixed_symbol: Option<&str>,
    fields: &[String],
    prune: Option<&ReadRequest>,
) -> Result<ParquetRecordBatchReader> {
    let schema = builder.schema().clone();
    let mut wanted: Vec<&str> = vec!["ts"];
    if fixed_symbol.is_none() {
        wanted.push("symbol");
    }
    for fl in fields {
        wanted.push(fl);
    }
    let idx: Vec<usize> = wanted
        .iter()
        .filter_map(|n| schema.index_of(n).ok())
        .collect();
    let mask = ProjectionMask::roots(builder.parquet_schema(), idx);
    let mut builder = builder.with_projection(mask);
    if let Some(req) = prune {
        let kept = prune::kept_groups(builder.metadata(), &schema, req, fixed_symbol.is_none());
        builder = builder.with_row_groups(kept);
    }
    Ok(builder.build()?)
}

fn ext(p: &Path) -> Option<String> {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

fn valid_extra_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn csv_integer_exceeds_precision(raw: &str) -> bool {
    // Compare decimal magnitudes directly, including integers wider than u64.
    const LIMIT: &str = "9007199254740992"; // 2^53
    let digits = raw
        .strip_prefix(['+', '-'])
        .unwrap_or(raw)
        .trim_start_matches('0');
    (digits.len() > LIMIT.len() || (digits.len() == LIMIT.len() && digits > LIMIT))
        && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn integer_precision_warning(path: &Path, name: &str) -> String {
    format!(
        "{}: column {name:?} contains integers with absolute value above 2^53; conversion to f64 may lose precision",
        path.display()
    )
}

fn csv_columns(path: &Path) -> Result<Vec<(String, ColumnKind)>> {
    let mut reader = csv::Reader::from_path(path)?;
    let headers = reader.headers()?.clone();
    let mut numeric = vec![true; headers.len()];
    for row in reader.records().take(CSV_SAMPLE_ROWS) {
        for (is_numeric, cell) in numeric.iter_mut().zip(row?.iter()) {
            let cell = cell.trim();
            *is_numeric = *is_numeric && (cell.is_empty() || cell.parse::<f64>().is_ok());
        }
    }
    Ok(headers
        .iter()
        .zip(numeric)
        .map(|(name, numeric)| {
            let kind = if numeric {
                ColumnKind::Numeric
            } else {
                ColumnKind::Other
            };
            (name.to_string(), kind)
        })
        .collect())
}

fn parquet_column_kind(data_type: &DataType) -> ColumnKind {
    match data_type {
        DataType::Float16
        | DataType::Float32
        | DataType::Float64
        | DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => ColumnKind::Numeric,
        DataType::Decimal32(..)
        | DataType::Decimal64(..)
        | DataType::Decimal128(..)
        | DataType::Decimal256(..)
        | DataType::Boolean => ColumnKind::Unsupported(data_type.clone()),
        data_type if is_category_type(data_type) => ColumnKind::Category,
        _ => ColumnKind::Other,
    }
}

fn extra_array(column: &dyn Array) -> Result<(Float64Array, bool)> {
    macro_rules! cast {
        ($ty:ty, $convert:expr) => {
            column
                .as_primitive::<$ty>()
                .iter()
                .map(|value| value.map($convert))
                .collect()
        };
    }
    let mut imprecise = false;
    let array = match column.data_type() {
        DataType::Float16 => cast!(Float16Type, |value| value.to_f64()),
        DataType::Float32 => cast!(Float32Type, f64::from),
        DataType::Float64 => column.as_primitive::<Float64Type>().clone(),
        DataType::Int8 => cast!(Int8Type, f64::from),
        DataType::Int16 => cast!(Int16Type, f64::from),
        DataType::Int32 => cast!(Int32Type, f64::from),
        DataType::Int64 => cast!(Int64Type, |value: i64| {
            imprecise |= value.unsigned_abs() > MAX_EXACT_INTEGER;
            value as f64
        }),
        DataType::UInt8 => cast!(UInt8Type, f64::from),
        DataType::UInt16 => cast!(UInt16Type, f64::from),
        DataType::UInt32 => cast!(UInt32Type, f64::from),
        DataType::UInt64 => cast!(UInt64Type, |value| {
            imprecise |= value > MAX_EXACT_INTEGER;
            value as f64
        }),
        other => bail!("expected an extension numeric type, got {other:?}"),
    };
    Ok((array, imprecise))
}

fn is_category_type(data_type: &DataType) -> bool {
    match data_type {
        DataType::Utf8 | DataType::LargeUtf8 => true,
        DataType::Dictionary(_, value) => matches!(value.as_ref(), DataType::Utf8 | DataType::LargeUtf8),
        _ => false,
    }
}

fn category_type_error(path: &Path, name: &str, actual: &DataType) -> anyhow::Error {
    anyhow!(
        "{}: categorical column '{}' must be Utf8, LargeUtf8, or a dictionary of those types, got {:?}",
        path.display(),
        name,
        actual
    )
}

trait CategoryKeys {
    fn key_at(&self, row: usize) -> Option<usize>;
}

impl<K: ArrowDictionaryKeyType> CategoryKeys for DictionaryArray<K> {
    fn key_at(&self, row: usize) -> Option<usize> {
        self.key(row)
    }
}

enum CategoryValues<'a> {
    Utf8(&'a StringArray),
    LargeUtf8(&'a LargeStringArray),
}

struct CategoryArray<'a> {
    keys: Option<&'a dyn CategoryKeys>,
    values: CategoryValues<'a>,
}

impl<'a> CategoryArray<'a> {
    fn new(column: &'a dyn Array) -> Option<Self> {
        let (keys, values) = match column.data_type() {
            DataType::Dictionary(key, _) => {
                let keys: &dyn CategoryKeys = match key.as_ref() {
                    DataType::Int8 => column.as_dictionary::<Int8Type>(),
                    DataType::Int16 => column.as_dictionary::<Int16Type>(),
                    DataType::Int32 => column.as_dictionary::<Int32Type>(),
                    DataType::Int64 => column.as_dictionary::<Int64Type>(),
                    DataType::UInt8 => column.as_dictionary::<UInt8Type>(),
                    DataType::UInt16 => column.as_dictionary::<UInt16Type>(),
                    DataType::UInt32 => column.as_dictionary::<UInt32Type>(),
                    DataType::UInt64 => column.as_dictionary::<UInt64Type>(),
                    _ => return None,
                };
                (Some(keys), column.as_any_dictionary().values().as_ref())
            }
            _ => (None, column),
        };
        let values = match values.data_type() {
            DataType::Utf8 => CategoryValues::Utf8(values.as_string::<i32>()),
            DataType::LargeUtf8 => CategoryValues::LargeUtf8(values.as_string::<i64>()),
            _ => return None,
        };
        Some(Self { keys, values })
    }

    fn get(&self, row: usize) -> Option<&'a str> {
        let idx = match self.keys {
            Some(keys) => keys.key_at(row)?,
            None => row,
        };
        match self.values {
            CategoryValues::Utf8(values) => (!values.is_null(idx)).then(|| values.value(idx)),
            CategoryValues::LargeUtf8(values) => (!values.is_null(idx)).then(|| values.value(idx)),
        }
    }
}

fn ts_values(col: &dyn Array, p: &Path) -> Result<Vec<Ts>> {
    Ok(match col.data_type() {
        DataType::Date32 => col
            .as_primitive::<Date32Type>()
            .values()
            .iter()
            .map(|&d| Ts::Date(date_from_days(d)))
            .collect(),
        DataType::Timestamp(unit, _) => {
            let ms: Vec<i64> = match unit {
                TimeUnit::Second => col
                    .as_primitive::<TimestampSecondType>()
                    .values()
                    .iter()
                    .map(|v| v * 1000)
                    .collect(),
                TimeUnit::Millisecond => col
                    .as_primitive::<TimestampMillisecondType>()
                    .values()
                    .to_vec(),
                TimeUnit::Microsecond => col
                    .as_primitive::<TimestampMicrosecondType>()
                    .values()
                    .iter()
                    .map(|v| v.div_euclid(1000))
                    .collect(),
                TimeUnit::Nanosecond => col
                    .as_primitive::<TimestampNanosecondType>()
                    .values()
                    .iter()
                    .map(|v| v.div_euclid(1_000_000))
                    .collect(),
            };
            ms.into_iter().map(Ts::Millis).collect()
        }
        other => bail!(
            "{}: column 'ts' must be date32 (daily) or timestamp (intraday), got {:?}",
            p.display(),
            other
        ),
    })
}

#[cfg(test)]
#[test]
fn timestamp_units_floor_negative_values_to_milliseconds() {
    use arrow_array::{
        TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
        TimestampSecondArray,
    };
    let path = Path::new("bars.parquet");
    for (array, expected) in [
        (&TimestampSecondArray::from(vec![-1, 1]) as &dyn Array, [-1000, 1000]),
        (&TimestampMillisecondArray::from(vec![-1, 1]), [-1, 1]),
        (&TimestampMicrosecondArray::from(vec![-1, 1001]), [-1, 1]),
        (&TimestampNanosecondArray::from(vec![-1, 1_000_001]), [-1, 1]),
    ] {
        assert_eq!(ts_values(array, path).unwrap(), expected.map(Ts::Millis));
    }
}

fn emit_batch(
    batch: &RecordBatch,
    fixed_symbol: Option<&str>,
    p: &Path,
    category_fields: &[&str],
    extras: &BTreeMap<&str, Float64Array>,
    f: &mut EmitRow<'_>,
) -> Result<()> {
    let ts_col = batch
        .column_by_name("ts")
        .ok_or_else(|| anyhow!("{}: missing 'ts'", p.display()))?;
    let ts = ts_values(ts_col.as_ref(), p)?;
    let syms = match fixed_symbol {
        Some(_) => None,
        None => {
            let c = batch
                .column_by_name("symbol")
                .ok_or_else(|| anyhow!("{}: missing 'symbol'", p.display()))?;
            if c.data_type() != &DataType::Utf8 {
                bail!(
                    "{}: column 'symbol' must be utf8, got {:?}",
                    p.display(),
                    c.data_type()
                );
            }
            Some(c.as_string::<i32>().clone())
        }
    };
    let mut cols: BTreeMap<&str, Float64Array> = BTreeMap::new();
    for name in REQUIRED_FIELDS.iter().chain(OPTIONAL_FIELDS.iter()) {
        if let Some(c) = batch.column_by_name(name) {
            if c.data_type() != &DataType::Float64 {
                bail!(
                    "{}: column '{}' must be float64, got {:?}",
                    p.display(),
                    name,
                    c.data_type()
                );
            }
            cols.insert(name, c.as_primitive::<Float64Type>().clone());
        }
    }
    let mut categories = Vec::new();
    for &name in category_fields {
        if let Some(column) = batch.column_by_name(name) {
            let values = CategoryArray::new(column.as_ref())
                .ok_or_else(|| category_type_error(p, name, column.data_type()))?;
            categories.push((name, values));
        }
    }
    for i in 0..batch.num_rows() {
        let get = |n: &str| {
            cols.get(n)
                .and_then(|a| if a.is_null(i) { None } else { Some(a.value(i)) })
        };
        let bar = Bar {
            open: get("open").unwrap_or(f64::NAN),
            high: get("high").unwrap_or(f64::NAN),
            low: get("low").unwrap_or(f64::NAN),
            close: get("close").unwrap_or(f64::NAN),
            volume: get("volume").unwrap_or(f64::NAN),
            vwap: get("vwap"),
            amount: get("amount"),
            dividend: get("dividend"),
            split_ratio: get("split_ratio"),
        };
        let sym = match (&syms, fixed_symbol) {
            (Some(s), _) => s.value(i),
            (None, Some(s)) => s,
            _ => unreachable!(),
        };
        let category = |name: &str| {
            categories.iter().find(|(field, _)| *field == name).and_then(|(_, values)| values.get(i))
        };
        let extra = |name: &str| {
            extras
                .get(name)
                .and_then(|a| (!a.is_null(i)).then(|| a.value(i)))
        };
        f(sym, ts[i], &bar, &extra, &category)?;
    }
    Ok(())
}

fn ts_date_string(ts: Ts) -> String {
    match ts {
        Ts::Date(d) => d.format("%Y-%m-%d").to_string(),
        Ts::Millis(ms) => chrono::DateTime::from_timestamp_millis(ms)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
    }
}

impl Adapter for StandardAdapter {
    fn describe(&self) -> Result<SourceDescription> {
        Ok(self.desc.clone())
    }

    fn instruments(&self) -> Result<Vec<InstrumentEntry>> {
        Ok(self.directory_index()?.instruments.clone())
    }

    fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> Result<()> {
        let fields = sink.fields().to_vec();
        self.read_rows(
            req,
            &fields,
            true,
            &mut |symbol, ts, bar, extra, category| {
                sink.push_with_categories(symbol, ts, bar, extra, category)
            },
        )
    }
}
