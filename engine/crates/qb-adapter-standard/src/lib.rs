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
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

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
        if !args.path.is_dir()
            && !(args.path.is_file() && matches!(ext(&args.path).as_deref(), Some("csv" | "parquet")))
        {
            bail!("data path must be a directory or a CSV/Parquet file: {}", args.path.display());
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
        if matches!(ext(&self.root).as_deref(), Some("csv" | "parquet")) {
            let metadata = fs::metadata(&self.root)?;
            if metadata.is_file() {
                return Ok(vec![FileStamp {
                    path: self.root.clone(),
                    modified: metadata.modified()?,
                    len: metadata.len(),
                }]);
            }
        }
        file_stamps(&self.root, || Ok(()))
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
                    identity_evidence: Vec::new(),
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
            csv_columns(&mut csv::Reader::from_path(&first)?, |_| Ok(()), false)?
        };
        let cols: Vec<_> = columns.iter().map(|(name, _)| name.as_str()).collect();
        let mut fields = Vec::new();
        for f in required_columns(self.layout == Layout::Long) {
            if !cols.contains(&f) {
                match f {
                    "ts" => bail!("{}: missing required column 'ts'", first.display()),
                    "symbol" => bail!(
                        "{}: layout 'long' requires a 'symbol' column",
                        first.display()
                    ),
                    _ => bail!(
                        "{}: missing required column '{}' (columns: {})",
                        first.display(),
                        f,
                        cols.join(", ")
                    ),
                }
            }
        }
        fields.extend(
            REQUIRED_FIELDS
                .iter()
                .chain(OPTIONAL_FIELDS.iter())
                .filter(|f| cols.contains(f))
                .map(|f| f.to_string()),
        );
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
        let daily = self.desc.is_daily();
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

fn file_stamps(root: &Path, mut check_entry: impl FnMut() -> Result<()>) -> Result<Vec<FileStamp>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root).with_context(|| format!("cannot read {}", root.display()))? {
        check_entry()?;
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

fn csv_columns(
    reader: &mut csv::Reader<impl Read>,
    mut observe: impl FnMut(&csv::StringRecord) -> Result<()>,
    allow_byte_limit: bool,
) -> Result<Vec<(String, ColumnKind)>> {
    let headers = reader.headers()?.clone();
    let mut numeric = vec![true; headers.len()];
    for row in reader.records().take(CSV_SAMPLE_ROWS) {
        let row = match row {
            Err(error) if allow_byte_limit && csv_byte_limit(&error) => break,
            result => result?,
        };
        for (is_numeric, cell) in numeric.iter_mut().zip(row.iter()) {
            let cell = cell.trim();
            *is_numeric = *is_numeric && (cell.is_empty() || cell.parse::<f64>().is_ok());
        }
        observe(&row)?;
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

fn csv_byte_limit(error: &csv::Error) -> bool {
    matches!(error.kind(), csv::ErrorKind::Io(error) if error.kind() == ErrorKind::FileTooLarge)
}

const PROBE_FILE_LIMIT: usize = 10_000;
const PROBE_COMPARE_FILES: usize = 20;
const PROBE_CSV_BYTES: u64 = 1024 * 1024;
const PROBE_CELL_CHARS: usize = 200;
pub const PROBE_MAX_SAMPLE_ROWS: usize = 50;

#[derive(Debug)]
pub struct ProbeError {
    pub code: &'static str,
    pub filename: String,
}

impl ProbeError {
    fn new(code: &'static str, path: &Path) -> Self {
        Self {
            code,
            filename: filename(path),
        }
    }

    fn io(error: &io::Error, fallback: &'static str, path: &Path) -> Self {
        let code = match error.kind() {
            ErrorKind::PermissionDenied => "permission_denied",
            ErrorKind::NotFound | ErrorKind::NotADirectory => "path_not_found",
            _ => fallback,
        };
        Self::new(code, path)
    }

    fn read(error: anyhow::Error, fallback: &'static str, path: &Path) -> Self {
        if let Some(error) = error.downcast_ref::<Self>() {
            return Self::new(error.code, path);
        }
        if let Some(error) = error.downcast_ref::<io::Error>() {
            return Self::io(error, fallback, path);
        }
        if let Some(error) = error.downcast_ref::<csv::Error>()
            && let csv::ErrorKind::Io(error) = error.kind()
        {
            return Self::io(error, fallback, path);
        }
        Self::new(fallback, path)
    }
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.filename)
    }
}

impl std::error::Error for ProbeError {}

pub struct SourceProbe {
    pub path: PathBuf,
    pub kind: &'static str,
    pub format: &'static str,
    pub file_count: usize,
    pub total_bytes: u64,
    pub inspected_files: Vec<String>,
    pub layout_guess: &'static str,
    pub columns: Vec<ProbeColumn>,
    pub standard_ready: bool,
    pub missing_required: Vec<&'static str>,
    pub suggested_mapping: BTreeMap<&'static str, String>,
    pub time: Option<ProbeTime>,
    pub symbols: Option<ProbeSymbols>,
    pub sample: Vec<Vec<String>>,
    pub warnings: Vec<String>,
}

pub struct ProbeColumn {
    pub name: String,
    pub kind: &'static str,
    pub arrow_type: Option<String>,
    pub null_ratio: f64,
    pub role_guess: &'static str,
    pub reason: Option<&'static str>,
}

pub struct ProbeTime {
    pub column: String,
    pub min: Option<String>,
    pub max: Option<String>,
    pub frequency_guess: Option<&'static str>,
}

pub struct ProbeSymbols {
    pub column: String,
    pub distinct_in_sample: usize,
    pub examples: Vec<String>,
}

fn filename(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn check_probe_deadline(path: &Path, deadline: Instant) -> Result<(), ProbeError> {
    if Instant::now() >= deadline {
        return Err(ProbeError::new("probe_timeout", path));
    }
    Ok(())
}

fn probe_open(path: &Path) -> Result<fs::File> {
    if !fs::metadata(path)?.is_file() {
        return Err(ProbeError::new("unsupported_file", path).into());
    }
    let file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ProbeError::new("unsupported_file", path).into());
    }
    Ok(file)
}

/// Inspect the original files without constructing an adapter, registry, or cache.
pub fn probe(
    path: &Path,
    sample_rows: usize,
    deadline: Instant,
) -> Result<SourceProbe, ProbeError> {
    if !path.is_absolute() {
        return Err(ProbeError::new("path_not_absolute", path));
    }
    if !(1..=PROBE_MAX_SAMPLE_ROWS).contains(&sample_rows) {
        return Err(ProbeError::new("invalid_sample_rows", path));
    }
    check_probe_deadline(path, deadline)?;
    let canonical =
        fs::canonicalize(path).map_err(|e| ProbeError::io(&e, "unreadable_file", path))?;
    let metadata =
        fs::metadata(&canonical).map_err(|e| ProbeError::io(&e, "unreadable_file", path))?;
    let directory = metadata.is_dir();
    let files = if directory {
        let mut entries = 0;
        file_stamps(&canonical, || {
            entries += 1;
            if entries > PROBE_FILE_LIMIT {
                return Err(ProbeError::new("too_many_files", path).into());
            }
            Ok(check_probe_deadline(path, deadline)?)
        })
        .map_err(|e| ProbeError::read(e, "unreadable_file", path))?
    } else if metadata.is_file() && matches!(ext(&canonical).as_deref(), Some("csv" | "parquet")) {
        vec![FileStamp {
            path: canonical.clone(),
            len: metadata.len(),
            modified: SystemTime::UNIX_EPOCH,
        }]
    } else {
        return Err(ProbeError::new("unsupported_file", path));
    };
    let first = &files
        .first()
        .ok_or_else(|| ProbeError::new("no_data_files", path))?
        .path;
    let parquet = ext(first).as_deref() == Some("parquet");
    let format = if files
        .iter()
        .any(|file| (ext(&file.path).as_deref() == Some("parquet")) != parquet)
    {
        "mixed"
    } else if parquet {
        "parquet"
    } else {
        "csv"
    };
    let mut warnings = Vec::new();
    let inspection = if parquet {
        probe_parquet(first, sample_rows, deadline)
    } else {
        probe_csv(first, sample_rows, deadline, &mut warnings)
    }
    .map_err(|e| ProbeError::read(e, "unreadable_file", first))?;
    let mut inspected_files = vec![filename(first)];
    for file in files.iter().take(PROBE_COMPARE_FILES).skip(1) {
        check_probe_deadline(path, deadline)?;
        let other = &file.path;
        let names =
            probe_header(other).map_err(|e| ProbeError::read(e, "unreadable_file", other))?;
        if names
            .iter()
            .map(String::as_str)
            .ne(inspection.columns.iter().map(|column| column.name.as_str()))
        {
            warnings.push(format!(
                "{}: column names differ from {}",
                filename(other),
                filename(first)
            ));
        }
        inspected_files.push(filename(other));
    }

    let has = |name: &str| inspection.columns.iter().any(|column| column.name == name);
    let layout = if inspection.symbols.is_some() {
        "long"
    } else if inspection.time.is_some() {
        "per_symbol"
    } else {
        "unknown"
    };
    let missing_required: Vec<_> = required_columns(layout == "long")
        .filter(|name| !has(name))
        .collect();
    let mut suggested_mapping = BTreeMap::new();
    for column in &inspection.columns {
        if let Some(role) = named_role(&column.name)
            && !has(role)
        {
            suggested_mapping
                .entry(role)
                .or_insert_with(|| column.name.clone());
        }
    }

    check_probe_deadline(path, deadline)?;
    Ok(SourceProbe {
        path: canonical,
        kind: if directory { "directory" } else { "file" },
        format,
        file_count: files.len(),
        total_bytes: files
            .iter()
            .fold(0u64, |total, file| total.saturating_add(file.len)),
        inspected_files,
        layout_guess: layout,
        columns: inspection.columns,
        standard_ready: missing_required.is_empty(),
        missing_required,
        suggested_mapping,
        time: inspection.time,
        symbols: inspection.symbols,
        sample: inspection.sample,
        warnings,
    })
}

fn required_columns(long: bool) -> impl Iterator<Item = &'static str> {
    REQUIRED_FIELDS
        .into_iter()
        .chain(["ts"])
        .chain(long.then_some("symbol"))
}

fn named_role(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ts" | "date" | "trade_date" | "time" | "datetime" | "timestamp" => Some("ts"),
        "symbol" | "code" | "ticker" => Some("symbol"),
        "open" | "o" => Some("open"),
        "high" | "h" => Some("high"),
        "low" | "l" => Some("low"),
        "close" | "c" => Some("close"),
        "volume" | "vol" => Some("volume"),
        "vwap" => Some("vwap"),
        "amount" => Some("amount"),
        "dividend" => Some("dividend"),
        "split_ratio" => Some("split_ratio"),
        _ => None,
    }
}

fn preferred_column(names: &[String], role: &str) -> Option<usize> {
    names
        .iter()
        .position(|n| n == role)
        .or_else(|| names.iter().position(|n| named_role(n) == Some(role)))
}

fn truncate_cell(cell: &str) -> String {
    cell.chars().take(PROBE_CELL_CHARS).collect()
}

struct CsvBudget<'a> {
    file: fs::File,
    remaining: u64,
    limited: &'a Cell<bool>,
}

impl Read for CsvBudget<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            self.limited.set(true);
            return Err(io::Error::from(ErrorKind::FileTooLarge));
        }
        let len = buffer.len().min(self.remaining as usize);
        let read = self.file.read(&mut buffer[..len])?;
        self.remaining -= read as u64;
        Ok(read)
    }
}

fn probe_csv_reader<'a>(
    path: &Path,
    limited: &'a Cell<bool>,
) -> Result<csv::Reader<CsvBudget<'a>>> {
    let file = probe_open(path)?;
    let len = file.metadata()?.len();
    // Leave room to observe EOF on a file whose actual length is exactly the budget.
    let remaining = if len == PROBE_CSV_BYTES {
        len + 1
    } else {
        PROBE_CSV_BYTES
    };
    Ok(csv::Reader::from_reader(CsvBudget {
        file,
        remaining,
        limited,
    }))
}

fn probe_header(path: &Path) -> Result<Vec<String>> {
    let names: Vec<String> = if ext(path).as_deref() == Some("parquet") {
        let reader = ParquetRecordBatchReaderBuilder::try_new(probe_open(path)?)?;
        reader
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect()
    } else {
        probe_csv_reader(path, &Cell::new(false))?
            .headers()?
            .iter()
            .map(str::to_owned)
            .collect()
    };
    ensure_nonempty_header(&names)?;
    Ok(names)
}

fn ensure_nonempty_header(names: &[String]) -> Result<()> {
    if names.is_empty() {
        bail!("missing header");
    }
    Ok(())
}

#[derive(Default)]
struct ColumnProfile {
    nulls: usize,
    dates: usize,
    timestamps: usize,
}

struct ProbeInspection {
    columns: Vec<ProbeColumn>,
    time: Option<ProbeTime>,
    symbols: Option<ProbeSymbols>,
    sample: Vec<Vec<String>>,
}

struct ProbeRows {
    time_index: Option<usize>,
    symbol_index: Option<usize>,
    times: BTreeMap<i64, String>,
    symbols: HashSet<String>,
    profiles: Vec<ColumnProfile>,
    sample_limit: usize,
    sample: Vec<Vec<String>>,
    rows: usize,
}

impl ProbeRows {
    fn new(names: &[String], sample_limit: usize) -> Self {
        Self {
            time_index: preferred_column(names, "ts"),
            symbol_index: preferred_column(names, "symbol"),
            times: BTreeMap::new(),
            symbols: HashSet::new(),
            profiles: (0..names.len()).map(|_| ColumnProfile::default()).collect(),
            sample_limit,
            sample: Vec::new(),
            rows: 0,
        }
    }

    fn push<'a>(&mut self, cells: impl Iterator<Item = Option<Cow<'a, str>>>, infer_csv: bool) {
        let save = self.sample.len() < self.sample_limit;
        let mut row = Vec::new();
        for (index, cell) in cells.enumerate() {
            let profile = &mut self.profiles[index];
            if let Some(cell) = cell.as_deref() {
                if (infer_csv || self.time_index == Some(index))
                    && let Some((instant, date_only)) = parse_probe_time(cell.trim())
                {
                    profile.dates += usize::from(date_only);
                    profile.timestamps += usize::from(!date_only);
                    if self.time_index == Some(index) {
                        self.times
                            .entry(instant)
                            .or_insert_with(|| truncate_cell(cell.trim()));
                    }
                }
                if self.symbol_index == Some(index) && !cell.trim().is_empty() {
                    self.symbols.insert(cell.trim().to_owned());
                }
            } else {
                profile.nulls += 1;
            }
            if save {
                row.push(cell.as_deref().map_or_else(String::new, truncate_cell));
            }
        }
        if save {
            self.sample.push(row);
        }
        self.rows += 1;
    }

    fn finish(
        self,
        columns: impl Iterator<Item = (String, ColumnKind, Option<DataType>)>,
    ) -> ProbeInspection {
        let mut extra_count = 0;
        let mut seen = HashSet::new();
        let columns: Vec<_> = columns
            .zip(self.profiles)
            .map(|((name, kind, arrow), profile)| {
                let named = named_role(&name);
                let present = self.rows - profile.nulls;
                let kind_name = match arrow.as_ref() {
                    Some(DataType::Date32 | DataType::Date64) => "date",
                    Some(DataType::Timestamp(..)) => "timestamp",
                    None if present != 0 && profile.dates == present => "date",
                    None if present != 0 && profile.dates + profile.timestamps == present => {
                        "timestamp"
                    }
                    _ => match kind {
                        ColumnKind::Numeric if arrow.is_none() && named == Some("symbol") => {
                            "category"
                        }
                        ColumnKind::Numeric => "numeric",
                        ColumnKind::Category => "category",
                        ColumnKind::Other if arrow.is_none() => {
                            if named == Some("symbol") {
                                "category"
                            } else {
                                "text"
                            }
                        }
                        _ => "unsupported",
                    },
                };
                let (role_guess, reason) = if !seen.insert(name.clone()) {
                    ("ignored", Some("duplicate column name"))
                } else if let Some(role) = named {
                    (role, None)
                } else if matches!(kind, ColumnKind::Category) && !is_reserved_field(&name) {
                    ("categorical", None)
                } else if !valid_extra_name(&name) || is_reserved_field(&name) || name == "member" {
                    ("ignored", Some("invalid or reserved column name"))
                } else if kind_name == "numeric" && extra_count < MAX_EXTRA_FIELDS {
                    extra_count += 1;
                    ("extra_numeric", None)
                } else if kind_name == "numeric" {
                    ("ignored", Some("standard adapter extension column limit"))
                } else {
                    ("ignored", Some("type is not a standard extension field"))
                };
                ProbeColumn {
                    name,
                    kind: kind_name,
                    arrow_type: arrow.map(|data_type| format!("{data_type:?}")),
                    null_ratio: if self.rows == 0 {
                        0.0
                    } else {
                        profile.nulls as f64 / self.rows as f64
                    },
                    role_guess,
                    reason,
                }
            })
            .collect();
        let time = self.time_index.map(|index| ProbeTime {
            column: columns[index].name.clone(),
            min: self.times.first_key_value().map(|(_, value)| value.clone()),
            max: self.times.last_key_value().map(|(_, value)| value.clone()),
            frequency_guess: probe_frequency(self.times.keys().copied()),
        });
        let symbols = self.symbol_index.map(|index| {
            let mut examples: Vec<_> = self.symbols.iter().collect();
            examples.sort_unstable();
            ProbeSymbols {
                column: columns[index].name.clone(),
                distinct_in_sample: examples.len(),
                examples: examples
                    .into_iter()
                    .take(10)
                    .map(|value| truncate_cell(value))
                    .collect(),
            }
        });
        ProbeInspection {
            columns,
            time,
            symbols,
            sample: self.sample,
        }
    }
}

fn parse_probe_time(value: &str) -> Option<(i64, bool)> {
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Some((
            date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis(),
            true,
        ));
    }
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| (time.timestamp_millis(), false))
}

fn probe_frequency(times: impl Iterator<Item = i64> + Clone) -> Option<&'static str> {
    let mut counts = BTreeMap::<i64, usize>::new();
    for (a, b) in times.clone().zip(times.skip(1)) {
        *counts.entry(b - a).or_default() += 1;
    }
    match counts
        .into_iter()
        .max_by_key(|&(gap, count)| (count, std::cmp::Reverse(gap)))?
        .0
    {
        60_000 => Some("1m"),
        300_000 => Some("5m"),
        900_000 => Some("15m"),
        3_600_000 => Some("1h"),
        14_400_000 => Some("4h"),
        86_400_000 => Some("1d"),
        604_800_000 => Some("1w"),
        _ => None,
    }
}

fn probe_csv(
    path: &Path,
    sample_limit: usize,
    deadline: Instant,
    warnings: &mut Vec<String>,
) -> Result<ProbeInspection> {
    let limited = Cell::new(false);
    let mut reader = probe_csv_reader(path, &limited)?;
    let names: Vec<_> = reader.headers()?.iter().map(str::to_owned).collect();
    ensure_nonempty_header(&names)?;
    let mut rows = ProbeRows::new(&names, sample_limit);
    let columns = csv_columns(
        &mut reader,
        |row| {
            check_probe_deadline(path, deadline)?;
            rows.push(
                row.iter()
                    .map(|cell| (!cell.trim().is_empty()).then(|| Cow::Borrowed(cell))),
                true,
            );
            Ok(())
        },
        true,
    )?;
    if limited.get() {
        warnings.push(format!(
            "{}: CSV sample reached the byte limit",
            filename(path)
        ));
    }
    Ok(rows.finish(columns.into_iter().map(|(name, kind)| (name, kind, None))))
}

fn probe_parquet(path: &Path, sample_limit: usize, deadline: Instant) -> Result<ProbeInspection> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(probe_open(path)?)?;
    let schema = builder.schema().clone();
    let names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
    ensure_nonempty_header(&names)?;
    let mut rows = ProbeRows::new(&names, sample_limit);
    if builder.metadata().num_row_groups() != 0 {
        let reader = builder
            .with_row_groups(vec![0])
            .with_batch_size(CSV_SAMPLE_ROWS)
            .with_limit(CSV_SAMPLE_ROWS)
            .build()?;
        for batch in reader {
            let batch = batch?;
            for index in 0..batch.num_rows() {
                check_probe_deadline(path, deadline)?;
                rows.push(
                    batch
                        .columns()
                        .iter()
                        .map(|column| parquet_probe_cell(column.as_ref(), index)),
                    false,
                );
            }
        }
    }
    Ok(rows.finish(schema.fields().iter().map(|field| {
        let data_type = field.data_type();
        (
            field.name().clone(),
            parquet_column_kind(data_type),
            Some(data_type.clone()),
        )
    })))
}

fn parquet_probe_cell(column: &dyn Array, row: usize) -> Option<Cow<'_, str>> {
    if column.is_null(row) {
        return None;
    }
    macro_rules! value {
        ($ty:ty) => {
            column.as_primitive::<$ty>().value(row)
        };
    }
    let text = match column.data_type() {
        DataType::Int8 => value!(Int8Type).to_string(),
        DataType::Int16 => value!(Int16Type).to_string(),
        DataType::Int32 => value!(Int32Type).to_string(),
        DataType::Int64 => value!(Int64Type).to_string(),
        DataType::UInt8 => value!(UInt8Type).to_string(),
        DataType::UInt16 => value!(UInt16Type).to_string(),
        DataType::UInt32 => value!(UInt32Type).to_string(),
        DataType::UInt64 => value!(UInt64Type).to_string(),
        DataType::Float16 => value!(Float16Type).to_string(),
        DataType::Float32 => value!(Float32Type).to_string(),
        DataType::Float64 => value!(Float64Type).to_string(),
        DataType::Boolean => column.as_boolean().value(row).to_string(),
        DataType::Date32 => {
            chrono::DateTime::from_timestamp(i64::from(value!(Date32Type)) * 86_400, 0)?
                .date_naive()
                .to_string()
        }
        DataType::Date64 => {
            chrono::DateTime::from_timestamp_millis(value!(arrow_array::types::Date64Type))?
                .date_naive()
                .to_string()
        }
        DataType::Timestamp(unit, _) => {
            let time = match unit {
                TimeUnit::Second => {
                    chrono::DateTime::from_timestamp(value!(TimestampSecondType), 0)?
                }
                TimeUnit::Millisecond => {
                    chrono::DateTime::from_timestamp_millis(value!(TimestampMillisecondType))?
                }
                TimeUnit::Microsecond => {
                    chrono::DateTime::from_timestamp_micros(value!(TimestampMicrosecondType))?
                }
                TimeUnit::Nanosecond => {
                    chrono::DateTime::from_timestamp_nanos(value!(TimestampNanosecondType))
                }
            };
            time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
        }
        _ => {
            return Some(match CategoryArray::new(column) {
                Some(values) => Cow::Borrowed(values.get(row)?),
                None => Cow::Borrowed(""),
            });
        }
    };
    Some(Cow::Owned(text))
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

// Read only the two typed, co-published sidecars of this adapter's own data root.
// Never follow a sidecar symlink, forward vendor errors or expose arbitrary JSON.
fn attach_observations(root:&Path, entries:&mut [InstrumentEntry])->Result<()> {
    use serde_json::{Value,json};
    use std::io::BufRead;
    if !root.is_dir(){return Ok(())}
    let mut rows:BTreeMap<_,_>=entries.iter_mut().map(|e|(e.symbol.clone(),e)).collect();
    for (file,coverage) in [("identity_observations.v1.jsonl",false),("download_coverage.v1.jsonl",true)] {
        let path=root.join(file);
        match path.symlink_metadata(){
            Err(e) if e.kind()==ErrorKind::NotFound=>continue,
            Ok(m) if m.is_file()=>{},
            _=>bail!("invalid observation file {file}"),
        }
        for line in io::BufReader::new(fs::File::open(path)?).lines(){
            let v:Value=serde_json::from_str(&line?)?;
            if coverage {
                let requested=v["requested"].as_object().context("invalid download coverage")?;
                for (symbol,start) in requested {
                    let Some(row)=rows.get_mut(symbol) else {continue};
                    let failed=v["failed"].as_array().is_some_and(|a|a.iter().any(|f|f["symbol"]==*symbol));
                    // Partial batches name each failed symbol. A successful sibling
                    // retains its own coverage only with a per-symbol response count.
                    let reported=v["rows_returned"][symbol].as_u64().is_some()
                        && v["failed"].as_array().is_some_and(|a|!a.is_empty());
                    let bad=failed || (v["complete"]!=true && !reported) || v["asof"]!="-" || v["adjustment"]!="raw";
                    row.identity_evidence.push(json!({"source":v["source"],"symbol":symbol,
                        "origin":"alpaca:bars","valid_from":start,"valid_to":v["end"],
                        "observed_at":v["observed_at"],"known_at":v["finished_at"],
                        "feed":v["feed"],"asof":v["asof"],"adjustment":v["adjustment"],
                        "status":if bad {"incomplete"}else{"covered"}}));
                }
            }else if let Some(row)=v["symbol"].as_str().and_then(|s|rows.get_mut(s)){
                // Never strip a revocation and promote the discarded UUID to a live point.
                if v["revoked"]==true || v["status"]=="revoked" || v["event"]=="revoke" {continue}
                let mut event=json!({});
                if let Some(at)=v["revoked_at"].as_str(){event["revoked_at"]=json!(at);}
                for k in ["source","symbol","alpaca_asset_id","observed_at","known_at","valid_from","valid_to"] {
                    event[k]=v[k].clone();
                }
                if v["origin"]=="alpaca:/v2/assets" {event["origin"]=v["origin"].clone();row.identity_evidence.push(event);}
            }
        }
    }
    for row in rows.values_mut() {
        row.identity_evidence.sort_by_cached_key(Value::to_string);
        row.identity_evidence.dedup();
    }
    Ok(())
}

impl Adapter for StandardAdapter {
    fn describe(&self) -> Result<SourceDescription> {
        Ok(self.desc.clone())
    }

    fn instruments(&self) -> Result<Vec<InstrumentEntry>> {
        let mut rows=self.directory_index()?.instruments.clone();
        attach_observations(&self.root,&mut rows)?;
        Ok(rows)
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
