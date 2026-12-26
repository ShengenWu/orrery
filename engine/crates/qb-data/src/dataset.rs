//! Workspace-scoped categorical labels shared by the API, CLI, and panel builder.

use crate::{CategoricalColumn, DataManager, MISSING_CATEGORY, MarketPanel};
use anyhow::{Context, Result, ensure};
use arrow_array::{
    Array, ArrayRef, Date32Array, RecordBatch, StringArray, TimestampMillisecondArray,
};
use arrow_ipc::reader::StreamReader;
use arrow_schema::{ArrowError, DataType, Field, Schema, TimeUnit};
use chrono::Utc;
use parquet::arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder};
use qb_adapter_sdk::is_reserved_field;
use qb_schema::{DatasetInfo, DatasetSnapshot, sha256_hex};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::Path;
use std::sync::Arc;

const MILLIS_PER_DAY: i64 = 86_400_000;
const DATA: &str = "data.parquet";
const INFO: &str = "dataset.toml";
const NEXT_DATA: &str = ".data.parquet.tmp";
const NEXT_INFO: &str = ".dataset.toml.tmp";
const PREVIOUS_DATA: &str = ".data.parquet.previous";

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid dataset id '{id}': use ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

fn check_path(path: &Path, directory: bool) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) => {
            let valid = if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            };
            ensure!(
                valid,
                "invalid dataset path '{}': expected a real {}",
                path.display(),
                if directory { "directory" } else { "file" }
            );
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn catalog_lock(root: &Path, write: bool) -> Result<Option<File>> {
    if !check_path(root, true)? {
        if !write {
            return Ok(None);
        }
        fs::create_dir_all(root)?;
    }
    let path = root.join(".lock");
    check_path(&path, false)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    if write {
        file.lock()?;
    } else {
        file.lock_shared()?;
    }
    Ok(Some(file))
}

fn read_info(root: &Path, id: &str) -> Result<Option<DatasetInfo>> {
    let dir = root.join(id);
    let path = dir.join(INFO);
    if !check_path(&dir, true)? || !check_path(&path, false)? {
        return Ok(None);
    }
    let info: DatasetInfo = toml::from_str(&fs::read_to_string(&path)?)
        .with_context(|| format!("read dataset metadata {}", path.display()))?;
    ensure!(info.id == id, "mismatched dataset id in {}", path.display());
    Ok(Some(info))
}

// The caller holds the catalog lock while reading metadata and opening any matching Parquet.
fn read_catalog(root: &Path) -> Result<Vec<DatasetInfo>> {
    let mut datasets = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name();
        let Some(id) = id.to_str().filter(|id| validate_id(id).is_ok()) else {
            continue;
        };
        if let Some(info) = read_info(root, id)? {
            datasets.push(info);
        }
    }
    datasets.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    Ok(datasets)
}

pub(crate) fn list(root: &Path) -> Result<Vec<DatasetInfo>> {
    let Some(_lock) = catalog_lock(root, false)? else {
        return Ok(Vec::new());
    };
    read_catalog(root)
}

pub(crate) fn get(root: Option<&Path>, id: &str) -> Result<Option<DatasetInfo>> {
    validate_id(id)?;
    let Some(root) = root else { return Ok(None) };
    let Some(_lock) = catalog_lock(root, false)? else {
        return Ok(None);
    };
    read_info(root, id)
}

pub fn register_from_ipc(
    manager: &DataManager,
    id: &str,
    name: Option<String>,
    source: String,
    input: impl Read,
) -> Result<DatasetInfo> {
    register_from_ipc_with_warnings(manager, id, name, source, input).map(|(info, _)| info)
}

pub fn register_from_ipc_with_warnings(
    manager: &DataManager,
    id: &str,
    name: Option<String>,
    source: String,
    input: impl Read,
) -> Result<(DatasetInfo, Vec<String>)> {
    validate_id(id)?;
    let reader = StreamReader::try_new(input, None).context("invalid Arrow IPC stream")?;
    register(manager, id, name, source, &reader.schema(), reader)
}

pub fn register_from_file(
    manager: &DataManager,
    id: &str,
    name: Option<String>,
    source: String,
    path: &Path,
) -> Result<DatasetInfo> {
    register_from_file_with_warnings(manager, id, name, source, path).map(|(info, _)| info)
}

pub fn register_from_file_with_warnings(
    manager: &DataManager,
    id: &str,
    name: Option<String>,
    source: String,
    path: &Path,
) -> Result<(DatasetInfo, Vec<String>)> {
    validate_id(id)?;
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("parquet") => {
            let reader = ParquetRecordBatchReaderBuilder::try_new(file)?;
            let schema = reader.schema().clone();
            register(manager, id, name, source, &schema, reader.build()?)
        }
        Some("arrow" | "ipc") => register_from_ipc_with_warnings(manager, id, name, source, file),
        _ => anyhow::bail!("expected a .parquet, .arrow or .ipc dataset file"),
    }
}

struct Layout {
    symbol: usize,
    ts: usize,
    ts_type: DataType,
    labels: BTreeMap<String, usize>,
}

impl Layout {
    fn read(schema: &Schema) -> Result<Self> {
        let mut unique = BTreeSet::new();
        let mut labels = BTreeMap::new();
        for (index, field) in schema.fields().iter().enumerate() {
            let name = field.name().as_str();
            ensure!(!name.is_empty(), "dataset field name is empty");
            ensure!(unique.insert(name), "duplicate dataset field '{name}'");
            if matches!(name, "symbol" | "ts") {
                continue;
            }
            ensure!(
                !is_reserved_field(name) && name != "member",
                "reserved dataset field '{name}'"
            );
            ensure!(
                field.data_type() == &DataType::Utf8,
                "dataset field '{name}' must be Utf8"
            );
            labels.insert(name.to_owned(), index);
        }
        ensure!(
            !labels.is_empty(),
            "dataset needs at least one categorical field"
        );
        let symbol = schema.index_of("symbol")?;
        ensure!(
            schema.field(symbol).data_type() == &DataType::Utf8,
            "dataset symbol must be Utf8"
        );
        let ts = schema.index_of("ts")?;
        let ts_type = schema.field(ts).data_type().clone();
        ensure!(
            ts_type == DataType::Date32
                || ts_type == DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            "dataset ts must be Date32 or Timestamp(Millisecond, UTC)"
        );
        Ok(Self {
            symbol,
            ts,
            ts_type,
            labels,
        })
    }

    fn keys<'a>(&self, batch: &'a RecordBatch) -> Result<(&'a StringArray, Times<'a>)> {
        let symbol = batch.column(self.symbol);
        let ts = batch.column(self.ts);
        ensure!(symbol.null_count() == 0, "dataset symbol contains null");
        ensure!(ts.null_count() == 0, "dataset ts contains null");
        let symbol = symbol.as_any().downcast_ref::<StringArray>().unwrap();
        let times = if self.ts_type == DataType::Date32 {
            Times::Days(ts.as_any().downcast_ref::<Date32Array>().unwrap())
        } else {
            Times::Millis(
                ts.as_any()
                    .downcast_ref::<TimestampMillisecondArray>()
                    .unwrap(),
            )
        };
        Ok((symbol, times))
    }
}

enum Times<'a> {
    Days(&'a Date32Array),
    Millis(&'a TimestampMillisecondArray),
}

impl Times<'_> {
    fn millis(&self, row: usize) -> i64 {
        match self {
            Self::Days(days) => i64::from(days.value(row)) * MILLIS_PER_DAY,
            Self::Millis(times) => times.value(row),
        }
    }
}

fn label_columns(batch: &RecordBatch, indices: impl Iterator<Item = usize>) -> Vec<&StringArray> {
    indices
        .map(|index| {
            batch
                .column(index)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
        })
        .collect()
}

fn labels_at(labels: &[&StringArray], row: usize) -> Vec<Option<String>> {
    labels
        .iter()
        .map(|column| (!column.is_null(row)).then(|| column.value(row).to_owned()))
        .collect()
}

type LabelRow = ((String, i64), Vec<Option<String>>);

fn register(
    manager: &DataManager,
    id: &str,
    name: Option<String>,
    source: String,
    schema: &Schema,
    batches: impl Iterator<Item = Result<RecordBatch, ArrowError>>,
) -> Result<(DatasetInfo, Vec<String>)> {
    let root = manager
        .datasets_dir()
        .context("dataset storage is not configured")?;
    let layout = Layout::read(schema)?;
    let mut rows = BTreeMap::new();
    for batch in batches {
        let batch = batch?;
        let (symbols, times) = layout.keys(&batch)?;
        let labels = label_columns(&batch, layout.labels.values().copied());
        for row in 0..batch.num_rows() {
            let symbol = symbols.value(row);
            let time = times.millis(row);
            ensure!(
                rows.insert((symbol.to_owned(), time), labels_at(&labels, row))
                    .is_none(),
                "duplicate dataset row for ({symbol}, {time})"
            );
        }
    }
    let rows: Vec<LabelRow> = rows.into_iter().collect();
    let mut warnings = Vec::new();
    for (source_id, description) in manager.dataset_registration_descriptions() {
        match description {
            Ok(desc) => {
                for field in crate::events::declared_fields(&desc) {
                    ensure!(
                        !layout.labels.contains_key(&field),
                        "dataset field '{field}' is already declared by source '{source_id}'"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(source_id, %error, "skipping unavailable source during dataset field validation");
                warnings.push(format!("source '{source_id}' could not be described and was skipped during dataset field validation"));
            }
        }
    }
    let _lock = catalog_lock(root, true)?;
    for other in read_catalog(root)?
        .into_iter()
        .filter(|other| other.id != id)
    {
        for field in other.fields {
            ensure!(
                !layout.labels.contains_key(&field),
                "dataset field '{field}' is already registered by dataset '{}'",
                other.id
            );
        }
    }
    let dir = root.join(id);
    if !check_path(&dir, true)? {
        fs::create_dir(&dir)?;
    }
    for file in [DATA, INFO, NEXT_DATA, NEXT_INFO, PREVIOUS_DATA] {
        check_path(&dir.join(file), false)?;
    }
    recover(&dir)?;
    let old = read_info(root, id)?;
    let now = Utc::now().to_rfc3339();
    let created_at = old
        .as_ref()
        .map_or_else(|| now.clone(), |info| info.created_at.clone());
    let result = (|| {
        write_parquet(&dir.join(NEXT_DATA), &layout, &rows)?;
        let info = DatasetInfo {
            id: id.to_owned(),
            name,
            fields: layout.labels.keys().cloned().collect(),
            sha256: sha256_hex(&fs::read(dir.join(NEXT_DATA))?),
            source,
            row_count: rows.len() as u64,
            created_at,
            updated_at: now,
        };
        let mut metadata = File::create_new(dir.join(NEXT_INFO))?;
        metadata.write_all(toml::to_string_pretty(&info)?.as_bytes())?;
        metadata.sync_all()?;
        if old.is_some() {
            fs::hard_link(dir.join(DATA), dir.join(PREVIOUS_DATA))?;
        }
        fs::rename(dir.join(NEXT_DATA), dir.join(DATA))?;
        fs::rename(dir.join(NEXT_INFO), dir.join(INFO))?;
        Ok(info)
    })();
    if let Err(error) = recover(&dir) {
        tracing::warn!(dataset_id = id, %error, "could not clean up dataset publication");
    }
    result.map(|info| (info, warnings))
}

/// Renaming the metadata commits the replacement. An interrupted writer leaves
/// the old bytes linked while the pending metadata file still exists.
fn recover(dir: &Path) -> Result<()> {
    let previous = dir.join(PREVIOUS_DATA);
    let next_info = dir.join(NEXT_INFO);
    if check_path(&next_info, false)? {
        if check_path(&previous, false)? {
            fs::rename(&previous, dir.join(DATA))?;
        } else if !check_path(&dir.join(INFO), false)? && check_path(&dir.join(DATA), false)? {
            fs::remove_file(dir.join(DATA))?;
        }
    }
    for path in [previous, next_info, dir.join(NEXT_DATA)] {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn write_parquet(path: &Path, layout: &Layout, rows: &[LabelRow]) -> Result<()> {
    let schema = Arc::new(Schema::new(
        [
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", layout.ts_type.clone(), false),
        ]
        .into_iter()
        .chain(
            layout
                .labels
                .keys()
                .map(|label| Field::new(label, DataType::Utf8, true)),
        )
        .collect::<Vec<_>>(),
    ));
    let mut file = File::create_new(path)?;
    let mut writer = ArrowWriter::try_new(&mut file, schema.clone(), None)?;
    for chunk in rows.chunks(8192) {
        let symbols = StringArray::from_iter_values(chunk.iter().map(|((symbol, _), _)| symbol));
        let times = chunk.iter().map(|((_, time), _)| *time);
        let times: ArrayRef = if layout.ts_type == DataType::Date32 {
            Arc::new(Date32Array::from_iter_values(
                times.map(|time| (time / MILLIS_PER_DAY) as i32),
            ))
        } else {
            Arc::new(TimestampMillisecondArray::from_iter_values(times).with_timezone("UTC"))
        };
        let mut columns = vec![Arc::new(symbols) as ArrayRef, times];
        for index in 0..layout.labels.len() {
            columns.push(Arc::new(StringArray::from_iter(
                chunk.iter().map(|(_, labels)| labels[index].as_deref()),
            )));
        }
        writer.write(&RecordBatch::try_new(schema.clone(), columns)?)?;
    }
    writer.close()?;
    file.sync_all()?;
    Ok(())
}

pub(crate) struct Snapshot {
    pub info: DatasetInfo,
    pub fields: Vec<String>,
    data: File,
}

pub(crate) fn resolve(root: &Path, fields: &[&String]) -> Result<Vec<Snapshot>> {
    Ok(pin(Some(root), fields, &[])?.0)
}

/// The open Parquet files and metadata selected together under the catalog lock.
#[derive(Default)]
pub struct PinnedDatasets(Vec<Snapshot>);

pub(crate) fn pin(
    root: Option<&Path>,
    fields: &[&String],
    frozen: &[DatasetSnapshot],
) -> Result<PinnedDatasets> {
    if fields.is_empty() && frozen.is_empty() {
        return Ok(PinnedDatasets::default());
    }
    let lock = root
        .map(|dir| catalog_lock(dir, false))
        .transpose()?
        .flatten();
    let (Some(root), Some(_lock)) = (root, lock) else {
        ensure!(frozen.is_empty(), "dataset catalog is unavailable");
        return Ok(PinnedDatasets::default());
    };
    let catalog = if frozen.is_empty() {
        read_catalog(root)?
    } else {
        let mut catalog = BTreeMap::new();
        for version in frozen {
            validate_id(&version.id)?;
            let info = read_info(root, &version.id)?
                .with_context(|| format!("dataset '{}' is missing", version.id))?;
            ensure!(
                catalog.insert(version.id.as_str(), info).is_none(),
                "duplicate frozen dataset '{}'",
                version.id
            );
        }
        catalog.into_values().collect()
    };
    let mut snapshots = Vec::new();
    for info in catalog {
        let fields: Vec<_> = fields
            .iter()
            .filter(|field| info.fields.contains(field))
            .map(|field| (*field).clone())
            .collect();
        if fields.is_empty() {
            ensure!(
                frozen.is_empty(),
                "dataset '{}' no longer provides a requested field",
                info.id
            );
            continue;
        }
        let dir = root.join(&info.id);
        let previous = dir.join(PREVIOUS_DATA);
        let path = if check_path(&dir.join(NEXT_INFO), false)? && check_path(&previous, false)? {
            previous
        } else {
            dir.join(DATA)
        };
        ensure!(
            check_path(&path, false)?,
            "missing dataset data '{}'",
            path.display()
        );
        let data =
            File::open(&path).with_context(|| format!("open dataset data '{}'", path.display()))?;
        snapshots.push(Snapshot { info, fields, data });
    }
    Ok(PinnedDatasets(snapshots))
}

impl PinnedDatasets {
    pub fn contains_field(&self, field: &str) -> bool {
        self.0
            .iter()
            .any(|snapshot| snapshot.fields.iter().any(|name| name == field))
    }

    /// Check the archived bytes before a run records or compares their digest.
    pub fn verify_checksums(&self) -> Result<()> {
        for snapshot in &self.0 {
            let mut file = &snapshot.data;
            let mut bytes = Vec::new();
            file.rewind()
                .and_then(|()| file.read_to_end(&mut bytes))
                .with_context(|| format!("read dataset '{}'", snapshot.info.id))?;
            ensure!(
                sha256_hex(&bytes) == snapshot.info.sha256,
                "dataset '{}' Parquet checksum does not match its metadata",
                snapshot.info.id
            );
        }
        Ok(())
    }

    pub fn versions(&self) -> impl Iterator<Item = DatasetSnapshot> + '_ {
        self.0.iter().map(Snapshot::version)
    }

    pub(crate) fn project(&self, fields: &[&String]) -> Result<Vec<Snapshot>> {
        let mut selected = Vec::new();
        for snapshot in &self.0 {
            let fields: Vec<_> = fields
                .iter()
                .filter(|field| snapshot.fields.contains(field))
                .map(|field| (*field).clone())
                .collect();
            if !fields.is_empty() {
                let data = snapshot
                    .data
                    .try_clone()
                    .map_err(|error| DatasetReadError {
                        id: snapshot.info.id.clone(),
                        source: error.into(),
                    })?;
                selected.push(Snapshot {
                    info: snapshot.info.clone(),
                    fields,
                    data,
                });
            }
        }
        Ok(selected)
    }
}

#[derive(Debug)]
pub struct DatasetReadError {
    id: String,
    source: anyhow::Error,
}

impl std::fmt::Display for DatasetReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not read dataset '{}': {:#}", self.id, self.source)
    }
}

impl std::error::Error for DatasetReadError {}

impl Snapshot {
    fn version(&self) -> DatasetSnapshot {
        DatasetSnapshot {
            id: self.info.id.clone(),
            sha256: self.info.sha256.clone(),
        }
    }
}

impl Snapshot {
    pub(crate) fn add_to_panel(self, panel: &mut MarketPanel) -> Result<()> {
        let id = self.info.id.clone();
        self.merge_labels(panel)
            .map_err(|source| DatasetReadError { id, source }.into())
    }

    fn merge_labels(self, panel: &mut MarketPanel) -> Result<()> {
        let reader = ParquetRecordBatchReaderBuilder::try_new(self.data)?;
        let layout = Layout::read(reader.schema())?;
        let indices: Vec<_> =
            self.fields
                .iter()
                .map(|field| {
                    layout.labels.get(field).copied().with_context(|| {
                        format!("dataset '{}' lacks field '{field}'", self.info.id)
                    })
                })
                .collect::<Result<_>>()?;
        let mut histories = vec![Vec::new(); panel.n_symbols()];
        for batch in reader.build()? {
            let batch = batch?;
            let (symbols, times) = layout.keys(&batch)?;
            let labels = label_columns(&batch, indices.iter().copied());
            for row in 0..batch.num_rows() {
                if let Some(symbol) = panel.attribute_at(symbols.value(row), times.millis(row)) {
                    histories[symbol].push((times.millis(row), labels_at(&labels, row)));
                }
            }
        }
        for (column_index, field) in self.fields.into_iter().enumerate() {
            let mut column = CategoricalColumn {
                dict: Vec::new(),
                codes: vec![MISSING_CATEGORY; panel.n_dates() * panel.n_symbols()],
            };
            let mut codes = HashMap::new();
            for (symbol, history) in histories.iter().enumerate() {
                let mut next = history.iter().peekable();
                let mut current = None;
                for (bar, &end) in panel.bar_ends.iter().enumerate() {
                    while next.peek().is_some_and(|(time, _)| *time < end) {
                        let (_, labels) = next.next().unwrap();
                        current = labels[column_index].as_deref();
                    }
                    let i = panel.idx(bar, symbol);
                    if let Some(label) = current {
                        let code = *codes.entry(label).or_insert_with(|| {
                            let code = column.dict.len() as u32;
                            column.dict.push(label.to_owned());
                            code
                        });
                        ensure!(
                            code != MISSING_CATEGORY,
                            "dataset field '{field}' has too many categories"
                        );
                        column.codes[i] = code;
                    }
                }
            }
            panel.categorical.insert(field, column);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PanelBuilder;
    use arrow_array::Float64Array;
    use arrow_ipc::writer::StreamWriter;
    use chrono::NaiveDate;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(test: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("qb-dataset-{test}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn manager(&self) -> DataManager {
            DataManager::open(&self.0.join("registry.toml"))
                .unwrap()
                .with_datasets_dir(self.0.join("datasets"))
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn day(d: u32) -> i32 {
        qb_adapter_sdk::days_since_epoch(NaiveDate::from_ymd_opt(2024, 1, d).unwrap())
    }

    fn label_batch(
        field: &str,
        symbols: StringArray,
        times: ArrayRef,
        labels: ArrayRef,
    ) -> RecordBatch {
        let schema = Schema::new(vec![
            Field::new("symbol", DataType::Utf8, true),
            Field::new("ts", times.data_type().clone(), true),
            Field::new(field, labels.data_type().clone(), true),
        ]);
        RecordBatch::try_new(Arc::new(schema), vec![Arc::new(symbols), times, labels]).unwrap()
    }

    fn days(field: &str, rows: &[(&str, u32, Option<&str>)]) -> RecordBatch {
        label_batch(
            field,
            StringArray::from_iter_values(rows.iter().map(|row| row.0)),
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|row| day(row.1)),
            )),
            Arc::new(StringArray::from_iter(rows.iter().map(|row| row.2))),
        )
    }

    fn upload(manager: &DataManager, id: &str, batches: &[RecordBatch]) -> Result<DatasetInfo> {
        let mut bytes = Vec::new();
        let mut writer = StreamWriter::try_new(&mut bytes, &batches[0].schema())?;
        for batch in batches {
            writer.write(batch)?;
        }
        writer.finish()?;
        drop(writer);
        register_from_ipc(manager, id, None, "tests".into(), bytes.as_slice())
    }

    fn crypto_panel(n_days: u32) -> MarketPanel {
        let rows = (1..=n_days).flat_map(|date| [("CRYPTO:A", date), ("CRYPTO:B", date)]);
        let symbols = StringArray::from_iter_values(rows.clone().map(|row| row.0));
        let times = Date32Array::from_iter_values(rows.map(|row| day(row.1)));
        let mut columns: Vec<(&str, ArrayRef)> =
            vec![("symbol", Arc::new(symbols)), ("ts", Arc::new(times))];
        for field in ["open", "high", "low", "close", "volume"] {
            columns.push((
                field,
                Arc::new(Float64Array::from(vec![10.0; 2 * n_days as usize])),
            ));
        }
        let mut builder = PanelBuilder::new();
        builder
            .add_batch(&RecordBatch::try_from_iter(columns).unwrap())
            .unwrap();
        builder
            .finish(
                "crypto",
                "Crypto",
                "pool",
                "CRYPTO",
                false,
                |symbol, _| symbol == "CRYPTO:A",
                0,
            )
            .unwrap()
    }

    fn snapshot(manager: &DataManager, field: &str) -> Snapshot {
        resolve(manager.datasets_dir().unwrap(), &[&field.to_owned()])
            .unwrap()
            .pop()
            .unwrap()
    }

    fn column(snapshot: Snapshot, panel: &mut MarketPanel) -> Vec<Option<String>> {
        let field = snapshot.fields[0].clone();
        snapshot.add_to_panel(panel).unwrap();
        (0..panel.n_dates())
            .map(|bar| {
                panel.categorical[&field]
                    .get(panel.idx(bar, 0))
                    .map(str::to_owned)
            })
            .collect()
    }

    #[test]
    fn date32_asof_sorted_across_batches_for_members_and_non_members() {
        let fixture = Fixture::new("days");
        let manager = fixture.manager();
        let info = upload(
            &manager,
            "dates",
            &[
                days(
                    "sector",
                    &[
                        ("CRYPTO:B", 2, Some("Outside")),
                        ("CRYPTO:A", 10, Some("Finance")),
                    ],
                ),
                days(
                    "sector",
                    &[
                        ("CRYPTO:A", 12, None),
                        ("CRYPTO:A", 2, Some("Tech")),
                        ("CRYPTO:B", 11, None),
                    ],
                ),
            ],
        )
        .unwrap();
        let mut panel = crypto_panel(13);
        assert_eq!(panel.bar_ends[0], i64::from(day(2)) * MILLIS_PER_DAY);
        assert_eq!(panel.bar_ends[8], i64::from(day(10)) * MILLIS_PER_DAY);
        let labels = column(snapshot(&manager, "sector"), &mut panel);
        assert_eq!(
            labels.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                None,
                Some("Tech"),
                Some("Tech"),
                Some("Tech"),
                Some("Tech"),
                Some("Tech"),
                Some("Tech"),
                Some("Tech"),
                Some("Tech"),
                Some("Finance"),
                Some("Finance"),
                None,
                None,
            ]
        );
        let outside = panel.symbol_to_idx["CRYPTO:B"];
        let sector = &panel.categorical["sector"];
        assert!((0..13).all(|bar| !panel.is_member(bar, outside)));
        assert_eq!(sector.codes[panel.idx(0, outside)], MISSING_CATEGORY);
        assert!((1..10).all(|bar| sector.get(panel.idx(bar, outside)) == Some("Outside")));
        assert!((10..13).all(|bar| sector.codes[panel.idx(bar, outside)] == MISSING_CATEGORY));
        assert_eq!(info.row_count, 5);
        assert_eq!(manager.dataset_field_owner("sector").as_ref(), Some(&info));
        assert!(manager.dataset_field_owner("unknown").is_none());
        let data = fs::read(manager.datasets_dir().unwrap().join("dates").join(DATA)).unwrap();
        assert_eq!(info.sha256, sha256_hex(&data));
    }

    #[test]
    fn crypto_exclusive_midnight_and_utc_millis_asof() {
        let fixture = Fixture::new("boundary");
        let manager = fixture.manager();
        let mut panel = crypto_panel(4);
        let jan_3 = i64::from(day(3)) * MILLIS_PER_DAY;
        assert_eq!(panel.bar_ends[1], jan_3);
        upload(
            &manager,
            "dates",
            &[days(
                "sector",
                &[
                    ("CRYPTO:A", 2, Some("Day two")),
                    ("CRYPTO:A", 3, Some("Day three")),
                ],
            )],
        )
        .unwrap();
        assert_eq!(
            column(snapshot(&manager, "sector"), &mut panel),
            [
                None,
                Some("Day two".into()),
                Some("Day three".into()),
                Some("Day three".into()),
            ]
        );
        let batch = label_batch(
            "intraday_label",
            StringArray::from(vec!["CRYPTO:A"; 3]),
            Arc::new(
                TimestampMillisecondArray::from(vec![jan_3, jan_3 - 1, jan_3 + MILLIS_PER_DAY])
                    .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(vec![
                Some("At midnight"),
                Some("Last millisecond"),
                None,
            ])),
        );
        upload(&manager, "millis", &[batch]).unwrap();
        assert_eq!(
            column(snapshot(&manager, "intraday_label"), &mut panel),
            [
                None,
                Some("Last millisecond".into()),
                Some("At midnight".into()),
                None,
            ]
        );
    }

    #[test]
    fn rejects_invalid_arrow_and_preserves_previous_version() {
        let fixture = Fixture::new("invalid");
        let manager = fixture.manager();
        let valid = days("sector", &[("CRYPTO:A", 2, Some("Tech"))]);
        let info = upload(&manager, "valid", std::slice::from_ref(&valid)).unwrap();
        let valid_symbols = || StringArray::from(vec!["CRYPTO:A"]);
        let valid_times = || Arc::new(Date32Array::from(vec![day(2)]));
        let valid_labels = || Arc::new(StringArray::from(vec!["Tech"]));
        let duplicate_name = RecordBatch::try_from_iter([
            ("symbol", Arc::new(valid_symbols()) as ArrayRef),
            ("ts", valid_times() as ArrayRef),
            ("sector", valid_labels() as ArrayRef),
            ("sector", valid_labels() as ArrayRef),
        ])
        .unwrap();
        for (batch, message) in [
            (
                label_batch(
                    "sector",
                    valid_symbols(),
                    valid_times(),
                    Arc::new(Float64Array::from(vec![1.0])),
                ),
                "must be Utf8",
            ),
            (
                label_batch(
                    "sector",
                    StringArray::from(vec![None::<&str>]),
                    valid_times(),
                    valid_labels(),
                ),
                "symbol contains null",
            ),
            (
                label_batch(
                    "sector",
                    valid_symbols(),
                    Arc::new(Date32Array::from(vec![None])),
                    valid_labels(),
                ),
                "ts contains null",
            ),
            (
                label_batch(
                    "sector",
                    valid_symbols(),
                    Arc::new(TimestampMillisecondArray::from(vec![0])),
                    valid_labels(),
                ),
                "Timestamp(Millisecond, UTC)",
            ),
            (
                days("member", &[("CRYPTO:A", 2, Some("Tech"))]),
                "reserved dataset field",
            ),
            (
                days("close", &[("CRYPTO:A", 2, Some("Tech"))]),
                "reserved dataset field",
            ),
            (
                days("", &[("CRYPTO:A", 2, Some("Tech"))]),
                "field name is empty",
            ),
            (duplicate_name, "duplicate dataset field"),
        ] {
            let error = upload(&manager, "valid", &[batch]).unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        assert!(
            upload(&manager, "valid", &[valid.clone(), valid.clone()])
                .unwrap_err()
                .to_string()
                .contains("duplicate dataset row")
        );
        assert!(
            upload(&manager, "../x", &[valid])
                .unwrap_err()
                .to_string()
                .contains("invalid dataset id")
        );
        assert!(manager.get_dataset("../x").is_err());
        assert_eq!(manager.get_dataset("valid").unwrap(), Some(info.clone()));
        assert_eq!(snapshot(&manager, "sector").info, info);
        assert_eq!(
            column(snapshot(&manager, "sector"), &mut crypto_panel(2))[1].as_deref(),
            Some("Tech")
        );
    }

    #[test]
    fn concurrent_managers_share_uniqueness_and_read_consistent_versions() {
        let fixture = Fixture::new("race");
        let left = fixture.manager();
        let right = fixture.manager();
        let barrier = std::sync::Barrier::new(2);
        let register = |manager: &DataManager, id| {
            barrier.wait();
            upload(manager, id, &[days("unique", &[("CRYPTO:A", 1, Some(id))])])
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| register(&left, "first"));
            let b = scope.spawn(|| register(&right, "second"));
            assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
        });
        let old = snapshot(&left, "unique");
        let id = old.info.id.clone();
        let mut panel = crypto_panel(1);
        std::thread::scope(|scope| {
            let write = scope.spawn(|| {
                for label in ["one", "two", "three", "replacement"] {
                    upload(
                        &right,
                        &id,
                        &[days("unique", &[("CRYPTO:A", 1, Some(label))])],
                    )
                    .unwrap();
                }
            });
            for _ in 0..20 {
                let current = snapshot(&left, "unique");
                let expected = current.info.sha256.clone();
                let mut data = Vec::new();
                (&current.data).read_to_end(&mut data).unwrap();
                assert_eq!(sha256_hex(&data), expected);
            }
            write.join().unwrap();
        });
        assert_eq!(column(old, &mut panel), [Some(id.clone())]);
        assert_eq!(
            column(snapshot(&left, "unique"), &mut panel),
            [Some("replacement".into())]
        );
    }

    #[test]
    fn interrupted_replacement_reads_previous_data_and_recovers() {
        let fixture = Fixture::new("recover");
        let manager = fixture.manager();
        let archived = upload(
            &manager,
            "labels",
            &[days("sector", &[("CRYPTO:A", 1, Some("Old"))])],
        )
        .unwrap();
        upload(
            &manager,
            "other",
            &[days("other_sector", &[("CRYPTO:A", 1, Some("Different"))])],
        )
        .unwrap();
        let root = manager.datasets_dir().unwrap();
        let dir = root.join("labels");
        fs::hard_link(dir.join(DATA), dir.join(PREVIOUS_DATA)).unwrap();
        fs::copy(root.join("other").join(DATA), dir.join(NEXT_DATA)).unwrap();
        fs::write(dir.join(NEXT_INFO), "incomplete metadata").unwrap();
        fs::rename(dir.join(NEXT_DATA), dir.join(DATA)).unwrap();

        let current = snapshot(&manager, "sector");
        assert_eq!(current.info, archived);
        assert_eq!(column(current, &mut crypto_panel(1)), [Some("Old".into())]);
        let updated = upload(
            &manager,
            "labels",
            &[days("sector", &[("CRYPTO:A", 1, Some("New"))])],
        )
        .unwrap();
        assert_eq!(updated.created_at, archived.created_at);
        assert!(!dir.join(PREVIOUS_DATA).exists());
        assert!(!dir.join(NEXT_INFO).exists());
        assert_eq!(
            column(snapshot(&manager, "sector"), &mut crypto_panel(1)),
            [Some("New".into())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_paths_in_storage() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new("symlinks");
        let manager = fixture.manager();
        let root = manager.datasets_dir().unwrap();
        let outside = fixture.0.join("outside");
        fs::create_dir(&outside).unwrap();
        let batch = days("sector", &[("CRYPTO:A", 1, Some("Tech"))]);
        let register = |id| upload(&manager, id, std::slice::from_ref(&batch));
        symlink(&outside, root).unwrap();
        assert!(register("labels").is_err());
        fs::remove_file(root).unwrap();
        fs::create_dir(root).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        assert!(register("escape").is_err());
        assert!(manager.get_dataset("escape").is_err());

        register("labels").unwrap();
        let dir = root.join("labels");
        let target = outside.join(DATA);
        fs::rename(dir.join(DATA), &target).unwrap();
        let bytes = fs::read(&target).unwrap();
        symlink(&target, dir.join(DATA)).unwrap();
        assert!(register("labels").is_err());
        assert!(resolve(root, &[&"sector".into()]).is_err());
        assert_eq!(fs::read(target).unwrap(), bytes);
    }
}
