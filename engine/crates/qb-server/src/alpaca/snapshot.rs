use super::{Failure, Frequency, Scope, Settings, SymbolFailure, client::VendorBar};
use chrono::{DateTime, Days, NaiveDate, Utc};
use chrono_tz::America::New_York;
use qb_data::registry::SourceEntry;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) const IDENTITY_FILE: &str = "identity_observations.v1.jsonl";
pub(super) const COVERAGE_FILE: &str = "download_coverage.v1.jsonl";
const HEADER: &str = "ts,open,high,low,close,volume,vwap\n";

#[derive(Serialize)]
pub(super) struct Observation {
    pub(super) source: String,
    pub(super) symbol: String,
    pub(super) alpaca_asset_id: Uuid,
    pub(super) origin: &'static str,
    pub(super) observed_at: DateTime<Utc>,
    pub(super) known_at: DateTime<Utc>,
    pub(super) valid_from: Option<DateTime<Utc>>,
    pub(super) valid_to: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
pub(super) struct Coverage {
    pub(super) source: String,
    pub(super) scope: Scope,
    pub(super) frequency: Frequency,
    pub(super) feed: &'static str,
    pub(super) adjustment: &'static str,
    pub(super) asof: &'static str,
    pub(super) origin: &'static str,
    pub(super) observed_at: DateTime<Utc>,
    pub(super) finished_at: DateTime<Utc>,
    pub(super) end: DateTime<Utc>,
    pub(super) complete: bool,
    pub(super) requested: BTreeMap<String, DateTime<Utc>>,
    pub(super) rows_returned: BTreeMap<String, usize>,
    pub(super) failed: Vec<SymbolFailure>,
}

struct SnapshotDir(PathBuf);

impl Drop for SnapshotDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

pub(super) struct Snapshot {
    old: Option<PathBuf>,
    dir: SnapshotDir,
    pub(super) changed: bool,
}

fn check_dir(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        fs::symlink_metadata(path)?.file_type().is_dir(),
        "expected a managed directory"
    );
    Ok(())
}

fn check_file(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        fs::symlink_metadata(path)?.file_type().is_file(),
        "expected a managed file"
    );
    Ok(())
}

pub(super) fn managed_path(root: &Path, source: &str, entry: &SourceEntry) -> Option<PathBuf> {
    let path = Path::new(&entry.path);
    let parent = root.join(source);
    let name = path.strip_prefix(&parent).ok()?.to_str()?;
    Uuid::parse_str(name).ok()?;
    if check_dir(root).is_err() || check_dir(&parent).is_err() || check_dir(path).is_err() {
        return None;
    }
    Some(path.to_owned())
}

impl Snapshot {
    pub(super) fn new(root: &Path, source: &str, old: Option<PathBuf>) -> anyhow::Result<Self> {
        fn ensure_managed_dir(path: &Path) -> anyhow::Result<()> {
            match fs::create_dir(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => check_dir(path),
                Err(error) => Err(error.into()),
            }
        }
        ensure_managed_dir(root)?;
        let parent = root.join(source);
        ensure_managed_dir(&parent)?;
        let dir = parent.join(Uuid::new_v4().to_string());
        fs::create_dir(&dir)?;
        let snapshot = Self {
            old,
            dir: SnapshotDir(dir),
            changed: false,
        };
        if let Some(old) = &snapshot.old {
            for entry in fs::read_dir(old)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                match name.to_str() {
                    Some(IDENTITY_FILE | COVERAGE_FILE) => {
                        check_file(&path)?;
                        fs::copy(&path, snapshot.dir.0.join(&name))?;
                    }
                    Some(name_str)
                        if name_str
                            .strip_suffix(".csv")
                            .is_some_and(super::valid_symbol) =>
                    {
                        check_file(&path)?;
                        fs::hard_link(&path, snapshot.dir.0.join(&name))?;
                    }
                    _ => {}
                }
            }
        }
        Ok(snapshot)
    }

    pub(super) fn path(&self) -> &Path {
        &self.dir.0
    }

    pub(super) fn keep(mut self) {
        self.dir.0.clear();
    }

    pub(super) fn start(&self, symbol: &str, settings: &Settings) -> anyhow::Result<DateTime<Utc>> {
        let since = super::midnight(settings.since);
        let Some(old) = &self.old else {
            return Ok(since);
        };
        let path = old.join(format!("{symbol}.csv"));
        let file = match check_file(&path) {
            Ok(()) => File::open(path)?,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(since);
            }
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        anyhow::ensure!(
            reader.read_line(&mut line)? > 0 && line == HEADER,
            "invalid managed bars header"
        );
        let length = reader.seek(SeekFrom::End(0))?;
        // The engine writes this schema with a fixed number of bounded fields.
        reader.seek(SeekFrom::Start(length.saturating_sub(512)))?;
        let mut tail = String::new();
        reader.read_to_string(&mut tail)?;
        let last = tail.lines().next_back().unwrap_or_default();
        let Some((ts, _)) = last.split_once(',') else {
            return Ok(since);
        };
        let start = match settings.frequency {
            Frequency::Daily => {
                let date = ts
                    .parse::<NaiveDate>()?
                    .checked_sub_days(Days::new(7))
                    .unwrap_or(settings.since);
                super::midnight(date)
            }
            _ => ts.parse::<DateTime<Utc>>()? - chrono::Duration::days(1),
        };
        Ok(start.max(since))
    }

    pub(super) fn merge(
        &mut self,
        symbol: &str,
        frequency: Frequency,
        bars: BTreeMap<DateTime<Utc>, VendorBar>,
    ) -> anyhow::Result<bool> {
        if bars.is_empty() {
            return Ok(false);
        }
        let path = self.dir.0.join(format!("{symbol}.csv"));
        let mut current = BTreeMap::new();
        if path.exists() {
            let mut reader = csv::Reader::from_path(&path)?;
            for row in reader.deserialize::<Bar>() {
                let row = row?;
                current.insert(row.ts.clone(), row);
            }
        }
        let mut changed = false;
        for vendor in bars.into_values() {
            let row = Bar::from_vendor(vendor, frequency);
            if current.get(&row.ts) != Some(&row) {
                changed = true;
                current.insert(row.ts.clone(), row);
            }
        }
        if changed {
            let tmp = self.dir.0.join(format!(".{symbol}.part"));
            let output = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            let mut writer = csv::WriterBuilder::new()
                .has_headers(false)
                .from_writer(output);
            writer.write_record(HEADER.trim_end().split(','))?;
            for row in current.values() {
                writer.serialize(row)?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            fs::rename(tmp, path)?;
            self.changed = true;
        }
        Ok(true)
    }

    pub(super) fn record(
        &mut self,
        observations: &[Observation],
        coverage: &Coverage,
    ) -> anyhow::Result<()> {
        let identity = self.dir.0.join(IDENTITY_FILE);
        let mut latest = BTreeMap::new();
        if identity.exists() {
            for line in BufReader::new(File::open(&identity)?).lines() {
                let entry: IdentityKey = serde_json::from_str(&line?)?;
                latest.insert(entry.symbol, entry.alpaca_asset_id);
            }
        }
        self.changed |= observations
            .iter()
            .any(|entry| latest.get(&entry.symbol) != Some(&entry.alpaca_asset_id));
        let coverage_path = self.dir.0.join(COVERAGE_FILE);
        if coverage.frequency == Frequency::Daily {
            let previous = latest_coverage(self.path())?;
            self.changed |= previous.is_none_or(|previous| {
                previous.end != coverage.end || previous.failed != coverage.failed
            });
        }
        if self.changed {
            append_json_lines(identity, observations.iter())?;
            append_json_lines(coverage_path, [coverage])?;
            File::open(&self.dir.0)?.sync_all()?;
            File::open(self.dir.0.parent().expect("managed snapshot has parent"))?.sync_all()?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct CoverageKey {
    end: DateTime<Utc>,
    failed: Vec<SymbolFailure>,
    pub(super) finished_at: DateTime<Utc>,
}

pub(super) fn latest_coverage(path: &Path) -> anyhow::Result<Option<CoverageKey>> {
    let path = path.join(COVERAGE_FILE);
    if !path.exists() {
        return Ok(None);
    }
    check_file(&path)?;
    let mut latest = None;
    for line in BufReader::new(File::open(path)?).lines() {
        latest = Some(line?);
    }
    Ok(latest.as_deref().map(serde_json::from_str).transpose()?)
}

#[derive(Deserialize)]
struct IdentityKey {
    symbol: String,
    alpaca_asset_id: Uuid,
}

fn append_json_lines<T: Serialize>(
    path: PathBuf,
    rows: impl IntoIterator<Item = T>,
) -> anyhow::Result<()> {
    let output = OpenOptions::new().create(true).append(true).open(path)?;
    let mut writer = BufWriter::new(output);
    for row in rows {
        serde_json::to_writer(&mut writer, &row)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(())
}

#[derive(Deserialize, PartialEq, Serialize)]
struct Bar {
    ts: String,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    vwap: Option<f64>,
}

impl Bar {
    fn from_vendor(bar: VendorBar, frequency: Frequency) -> Self {
        let ts = match frequency {
            Frequency::Daily => bar.t.with_timezone(&New_York).date_naive().to_string(),
            _ => bar.t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        Self {
            ts,
            open: bar.o,
            high: bar.h,
            low: bar.l,
            close: bar.c,
            volume: bar.v,
            vwap: bar.vw,
        }
    }
}

pub(super) fn check_bar(bar: &VendorBar) -> Result<(), Failure> {
    if [bar.o, bar.h, bar.l, bar.c]
        .iter()
        .all(|value| value.is_finite() && *value > 0.0)
        && bar.h >= bar.o.max(bar.c).max(bar.l)
        && bar.l <= bar.o.min(bar.c)
        && bar.v.is_finite()
        && bar.v >= 0.0
        && bar.vw.is_none_or(|value| value.is_finite() && value > 0.0)
    {
        Ok(())
    } else {
        Err(Failure::Symbol)
    }
}
