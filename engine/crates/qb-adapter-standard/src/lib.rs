//! Built-in adapter for data that is already in the quant-bench standard format
//! (`docs/06-data-model.md` §4): Parquet or CSV, `long` or `per_symbol` layout.
//!
//! Registry adapter args: `layout`, `market`, `frequency`, `timezone`, `currency`, `adjustment`.

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::{Date32Type, Float64Type, TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType};
use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, TimeUnit};
use chrono::NaiveDate;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qb_adapter_sdk::{
    Adapter, AdapterArgs, Bar, BarSink, InstrumentEntry, NaturalOrder, OPTIONAL_FIELDS, REQUIRED_FIELDS, ReadRequest,
    SourceDescription, Ts, date_from_days,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Long,
    PerSymbol,
}

pub struct StandardAdapter {
    root: PathBuf,
    layout: Layout,
    desc: SourceDescription,
}

impl StandardAdapter {
    pub fn new(args: &AdapterArgs) -> Result<Self> {
        let need = |k: &str| -> Result<String> {
            args.get(k)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("standard adapter needs --{} (set it in the registry entry)", k))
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
            desc: SourceDescription {
                market: need("market")?,
                frequency: need("frequency")?,
                timezone: need("timezone")?,
                currency: need("currency")?,
                adjustment: need("adjustment")?,
                fields: Vec::new(),
                natural_order: if layout == Layout::PerSymbol { NaturalOrder::BySymbol } else { NaturalOrder::ByTime },
                memberships: Vec::new(),
            },
        };
        adapter.desc.fields = adapter.detect_fields()?;
        Ok(adapter)
    }

    fn data_files(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.root).with_context(|| format!("cannot read {}", self.root.display()))? {
            let p = e?.path();
            if p.is_file() && matches!(ext(&p).as_deref(), Some("parquet") | Some("csv")) {
                out.push(p);
            }
        }
        out.sort();
        if out.is_empty() {
            bail!("no .parquet or .csv files in {}", self.root.display());
        }
        Ok(out)
    }

    fn detect_fields(&self) -> Result<Vec<String>> {
        let first = self.data_files()?.into_iter().next().unwrap();
        let cols = column_names(&first)?;
        let mut fields = Vec::new();
        for f in REQUIRED_FIELDS {
            if !cols.iter().any(|c| c == f) {
                bail!("{}: missing required column '{}' (columns: {})", first.display(), f, cols.join(", "));
            }
            fields.push(f.to_string());
        }
        for f in OPTIONAL_FIELDS {
            if cols.iter().any(|c| c == f) {
                fields.push(f.to_string());
            }
        }
        if !cols.iter().any(|c| c == "ts") {
            bail!("{}: missing required column 'ts'", first.display());
        }
        if self.layout == Layout::Long && !cols.iter().any(|c| c == "symbol") {
            bail!("{}: layout 'long' requires a 'symbol' column", first.display());
        }
        Ok(fields)
    }

    fn symbol_for_file(&self, p: &Path) -> String {
        let code = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        format!("{}:{}", self.desc.market, code)
    }

    /// Read rows of one file, calling `f(symbol, ts, bar)` for each.
    fn scan_file(&self, p: &Path, fixed_symbol: Option<&str>, fields: &[String], f: &mut dyn FnMut(&str, Ts, &Bar) -> Result<()>) -> Result<()> {
        match ext(p).as_deref() {
            Some("parquet") => self.scan_parquet(p, fixed_symbol, fields, f),
            Some("csv") => self.scan_csv(p, fixed_symbol, f),
            _ => Ok(()),
        }
    }

    fn scan_parquet(&self, p: &Path, fixed_symbol: Option<&str>, fields: &[String], f: &mut dyn FnMut(&str, Ts, &Bar) -> Result<()>) -> Result<()> {
        let file = fs::File::open(p)?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
        let schema = builder.schema().clone();
        let mut wanted: Vec<&str> = vec!["ts"];
        if fixed_symbol.is_none() {
            wanted.push("symbol");
        }
        for fl in fields {
            wanted.push(fl);
        }
        let idx: Vec<usize> = wanted.iter().filter_map(|n| schema.index_of(n).ok()).collect();
        let mask = ProjectionMask::roots(builder.parquet_schema(), idx);
        let reader = builder.with_projection(mask).build()?;
        for batch in reader {
            let batch = batch?;
            emit_batch(&batch, fixed_symbol, p, f)?;
        }
        Ok(())
    }

    fn scan_csv(&self, p: &Path, fixed_symbol: Option<&str>, f: &mut dyn FnMut(&str, Ts, &Bar) -> Result<()>) -> Result<()> {
        let mut rdr = csv::Reader::from_path(p)?;
        let headers = rdr.headers()?.clone();
        let pos = |n: &str| headers.iter().position(|h| h == n);
        let i_ts = pos("ts").ok_or_else(|| anyhow!("{}: missing 'ts' column", p.display()))?;
        let i_sym = pos("symbol");
        let idx: Vec<(&str, Option<usize>)> = REQUIRED_FIELDS.iter().chain(OPTIONAL_FIELDS.iter()).map(|n| (*n, pos(n))).collect();
        let daily = self.desc.frequency == "1d";
        for (line, rec) in rdr.records().enumerate() {
            let rec = rec?;
            let ts_raw = rec.get(i_ts).unwrap_or("").trim();
            let ts = if daily {
                Ts::Date(NaiveDate::parse_from_str(ts_raw, "%Y-%m-%d").with_context(|| format!("{} line {}: ts '{}' is not YYYY-MM-DD", p.display(), line + 2, ts_raw))?)
            } else {
                let dt = chrono::DateTime::parse_from_rfc3339(ts_raw).with_context(|| format!("{} line {}: ts '{}' is not RFC 3339", p.display(), line + 2, ts_raw))?;
                Ts::Millis(dt.timestamp_millis())
            };
            let num = |name: &str| -> f64 {
                idx.iter()
                    .find(|(n, _)| *n == name)
                    .and_then(|(_, i)| *i)
                    .and_then(|i| rec.get(i))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(f64::NAN)
            };
            let opt = |name: &str| -> Option<f64> {
                let v = num(name);
                if v.is_nan() { None } else { Some(v) }
            };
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
            f(&sym, ts, &bar)?;
        }
        Ok(())
    }
}

fn ext(p: &Path) -> Option<String> {
    p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

fn column_names(p: &Path) -> Result<Vec<String>> {
    match ext(p).as_deref() {
        Some("parquet") => {
            let b = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(p)?)?;
            Ok(b.schema().fields().iter().map(|f| f.name().clone()).collect())
        }
        _ => {
            let mut rdr = csv::Reader::from_path(p)?;
            Ok(rdr.headers()?.iter().map(str::to_string).collect())
        }
    }
}

fn ts_values(col: &dyn Array, p: &Path) -> Result<Vec<Ts>> {
    Ok(match col.data_type() {
        DataType::Date32 => col.as_primitive::<Date32Type>().values().iter().map(|&d| Ts::Date(date_from_days(d))).collect(),
        DataType::Timestamp(unit, _) => {
            let ms: Vec<i64> = match unit {
                TimeUnit::Second => col.as_primitive::<TimestampSecondType>().values().iter().map(|v| v * 1000).collect(),
                TimeUnit::Millisecond => col.as_primitive::<TimestampMillisecondType>().values().to_vec(),
                TimeUnit::Microsecond => col.as_primitive::<TimestampMicrosecondType>().values().iter().map(|v| v / 1000).collect(),
                TimeUnit::Nanosecond => col.as_primitive::<TimestampNanosecondType>().values().iter().map(|v| v / 1_000_000).collect(),
            };
            ms.into_iter().map(Ts::Millis).collect()
        }
        other => bail!("{}: column 'ts' must be date32 (daily) or timestamp (intraday), got {:?}", p.display(), other),
    })
}

fn emit_batch(batch: &RecordBatch, fixed_symbol: Option<&str>, p: &Path, f: &mut dyn FnMut(&str, Ts, &Bar) -> Result<()>) -> Result<()> {
    let ts_col = batch.column_by_name("ts").ok_or_else(|| anyhow!("{}: missing 'ts'", p.display()))?;
    let ts = ts_values(ts_col.as_ref(), p)?;
    let syms = match fixed_symbol {
        Some(_) => None,
        None => {
            let c = batch.column_by_name("symbol").ok_or_else(|| anyhow!("{}: missing 'symbol'", p.display()))?;
            if c.data_type() != &DataType::Utf8 {
                bail!("{}: column 'symbol' must be utf8, got {:?}", p.display(), c.data_type());
            }
            Some(c.as_string::<i32>().clone())
        }
    };
    let mut cols: BTreeMap<&str, arrow_array::PrimitiveArray<Float64Type>> = BTreeMap::new();
    for name in REQUIRED_FIELDS.iter().chain(OPTIONAL_FIELDS.iter()) {
        if let Some(c) = batch.column_by_name(name) {
            if c.data_type() != &DataType::Float64 {
                bail!("{}: column '{}' must be float64, got {:?}", p.display(), name, c.data_type());
            }
            cols.insert(name, c.as_primitive::<Float64Type>().clone());
        }
    }
    for i in 0..batch.num_rows() {
        let get = |n: &str| cols.get(n).and_then(|a| if a.is_null(i) { None } else { Some(a.value(i)) });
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
        f(sym, ts[i], &bar)?;
    }
    Ok(())
}

fn ts_date_string(ts: Ts) -> String {
    match ts {
        Ts::Date(d) => d.format("%Y-%m-%d").to_string(),
        Ts::Millis(ms) => chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default(),
    }
}

impl Adapter for StandardAdapter {
    fn describe(&self) -> Result<SourceDescription> {
        Ok(self.desc.clone())
    }

    fn instruments(&self) -> Result<Vec<InstrumentEntry>> {
        let mut ranges: BTreeMap<String, (String, String)> = BTreeMap::new();
        let no_fields: Vec<String> = Vec::new();
        for p in self.data_files()? {
            let fixed = match self.layout {
                Layout::PerSymbol => Some(self.symbol_for_file(&p)),
                Layout::Long => None,
            };
            self.scan_file(&p, fixed.as_deref(), &no_fields, &mut |sym, ts, _| {
                let d = ts_date_string(ts);
                let e = ranges.entry(sym.to_string()).or_insert_with(|| (d.clone(), d.clone()));
                if d < e.0 {
                    e.0 = d.clone();
                }
                if d > e.1 {
                    e.1 = d;
                }
                Ok(())
            })?;
        }
        Ok(ranges
            .into_iter()
            .map(|(symbol, (start, end))| InstrumentEntry { symbol, start, end, name: None, kind: None })
            .collect())
    }

    fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> Result<()> {
        let fields = sink.fields().to_vec();
        let files: Vec<(PathBuf, Option<String>)> = match self.layout {
            Layout::PerSymbol => self
                .data_files()?
                .into_iter()
                .map(|p| {
                    let s = self.symbol_for_file(&p);
                    (p, Some(s))
                })
                .filter(|(_, s)| req.wants_symbol(s.as_deref().unwrap()))
                .collect(),
            Layout::Long => self.data_files()?.into_iter().map(|p| (p, None)).collect(),
        };
        for (p, fixed) in files {
            self.scan_file(&p, fixed.as_deref(), &fields, &mut |sym, ts, bar| {
                if !req.wants_symbol(sym) || !req.wants_date_str(&ts_date_string(ts)) {
                    return Ok(());
                }
                sink.push(sym, ts, bar)
            })?;
        }
        Ok(())
    }
}
