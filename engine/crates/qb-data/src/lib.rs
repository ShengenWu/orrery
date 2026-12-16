use anyhow::{Context, Result, anyhow};
use qb_schema::{DatasetInfo, OhlcvBar};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceConfig {
    pub workspace: WorkspaceSection,
    #[serde(default)]
    pub datasets: BTreeMap<String, DatasetConfig>,
    #[serde(default)]
    pub storage: StorageSection,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceSection {
    pub name: String,
    #[serde(default = "default_currency")]
    pub base_currency: String,
    #[serde(default = "default_benchmark")]
    pub default_benchmark: String,
}

fn default_currency() -> String {
    "USD".into()
}
fn default_benchmark() -> String {
    "SPY".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatasetConfig {
    pub name: Option<String>,
    #[serde(default = "default_format")]
    pub format: String,
    pub path: String,
    #[serde(default = "default_freq")]
    pub frequency: String,
    #[serde(default = "default_true")]
    pub price_adjusted: bool,
    #[serde(default)]
    pub schema: ColumnMapping,
}

fn default_format() -> String {
    "csv_dir".into()
}
fn default_freq() -> String {
    "1d".into()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct ColumnMapping {
    #[serde(default = "col_date")]
    pub date: String,
    #[serde(default = "col_open")]
    pub open: String,
    #[serde(default = "col_high")]
    pub high: String,
    #[serde(default = "col_low")]
    pub low: String,
    #[serde(default = "col_close")]
    pub close: String,
    #[serde(default = "col_volume")]
    pub volume: String,
    #[serde(default = "col_vwap")]
    pub vwap: String,
    #[serde(default = "col_dividend")]
    pub dividend: String,
}

impl Default for ColumnMapping {
    fn default() -> Self {
        Self {
            date: col_date(),
            open: col_open(),
            high: col_high(),
            low: col_low(),
            close: col_close(),
            volume: col_volume(),
            vwap: col_vwap(),
            dividend: col_dividend(),
        }
    }
}

fn col_date() -> String { "date".into() }
fn col_open() -> String { "open".into() }
fn col_high() -> String { "high".into() }
fn col_low() -> String { "low".into() }
fn col_close() -> String { "close".into() }
fn col_volume() -> String { "volume".into() }
fn col_vwap() -> String { "vwap".into() }
fn col_dividend() -> String { "dividend".into() }

#[derive(Debug, Clone, Deserialize)]
pub struct StorageSection {
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self {
            state_dir: default_state_dir(),
        }
    }
}

fn default_state_dir() -> String {
    ".quant-bench".into()
}

impl WorkspaceConfig {
    pub fn load(workspace_root: &Path) -> Result<Self> {
        let cfg_path = workspace_root.join("quant-bench.toml");
        let raw = fs::read_to_string(&cfg_path)
            .with_context(|| format!("failed to read {}", cfg_path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse {}", cfg_path.display()))?;
        Ok(cfg)
    }

    pub fn state_dir_path(&self, workspace_root: &Path) -> PathBuf {
        workspace_root.join(&self.storage.state_dir)
    }
}

/// Contiguous row-major [T x N] panel of aligned OHLCV + total-return fields.
#[derive(Debug, Clone)]
pub struct MarketPanel {
    pub id: String,
    pub name: String,
    pub frequency: String,
    pub price_adjusted: bool,
    pub has_dividends: bool,
    pub dates: Vec<String>,
    pub symbols: Vec<String>,
    pub date_to_idx: HashMap<String, usize>,
    pub symbol_to_idx: HashMap<String, usize>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub vwap: Vec<f64>,
    pub dividend: Vec<f64>,
    /// Close-to-close total return including dividend: (close_t + div_t) / close_{t-1} - 1
    pub ret: Vec<f64>,
    /// Open-to-open total return from t open to t+1 open: (open_{t+1} + div_{t+1}) / open_t - 1
    pub open_to_next_open_ret: Vec<f64>,
    /// Close-to-next-close total return from t close to t+1 close: (close_{t+1} + div_{t+1}) / close_t - 1
    pub close_to_next_close_ret: Vec<f64>,
    /// 20-day rolling average dollar volume
    pub adv20: Vec<f64>,
}

impl MarketPanel {
    pub fn n_dates(&self) -> usize {
        self.dates.len()
    }
    pub fn n_symbols(&self) -> usize {
        self.symbols.len()
    }
    #[inline]
    pub fn idx(&self, t: usize, s: usize) -> usize {
        t * self.symbols.len() + s
    }

    pub fn info(&self) -> DatasetInfo {
        let start = self.dates.first().cloned().unwrap_or_default();
        let end = self.dates.last().cloned().unwrap_or_default();
        DatasetInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            frequency: self.frequency.clone(),
            symbol_count: self.symbols.len(),
            symbols: self.symbols.clone(),
            date_range: [start, end],
            price_adjusted: self.price_adjusted,
            has_dividends: self.has_dividends,
        }
    }

    pub fn field(&self, name: &str) -> Option<&[f64]> {
        match name {
            "open" => Some(&self.open),
            "high" => Some(&self.high),
            "low" => Some(&self.low),
            "close" => Some(&self.close),
            "volume" => Some(&self.volume),
            "vwap" => Some(&self.vwap),
            "dividend" => Some(&self.dividend),
            "ret" => Some(&self.ret),
            "adv20" => Some(&self.adv20),
            _ => None,
        }
    }

    pub fn symbol_candles(&self, symbol: &str) -> Result<Vec<OhlcvBar>> {
        let &s = self
            .symbol_to_idx
            .get(symbol)
            .ok_or_else(|| anyhow!("symbol '{}' not found in dataset '{}'", symbol, self.id))?;
        let n = self.symbols.len();
        let mut out = Vec::with_capacity(self.dates.len());
        for (t, date) in self.dates.iter().enumerate() {
            let i = t * n + s;
            let c = self.close[i];
            if !c.is_finite() {
                continue;
            }
            out.push(OhlcvBar {
                time: date.clone(),
                open: self.open[i],
                high: self.high[i],
                low: self.low[i],
                close: c,
                volume: if self.volume[i].is_finite() { self.volume[i] } else { 0.0 },
                dividend: if self.dividend[i].is_finite() { self.dividend[i] } else { 0.0 },
            });
        }
        Ok(out)
    }

    /// Load an external CSV artifact (date, symbol, value) aligned to this panel.
    pub fn load_artifact_csv(
        &self,
        path: &Path,
        date_col: &str,
        symbol_col: &str,
        value_col: &str,
    ) -> Result<Vec<f64>> {
        let mut rdr = csv::Reader::from_path(path)
            .with_context(|| format!("failed to open artifact csv {}", path.display()))?;
        let headers = rdr.headers()?.clone();
        let d_idx = headers
            .iter()
            .position(|h| h == date_col)
            .ok_or_else(|| anyhow!("column '{}' not found in {}", date_col, path.display()))?;
        let s_idx = headers
            .iter()
            .position(|h| h == symbol_col)
            .ok_or_else(|| anyhow!("column '{}' not found in {}", symbol_col, path.display()))?;
        let v_idx = headers
            .iter()
            .position(|h| h == value_col)
            .ok_or_else(|| anyhow!("column '{}' not found in {}", value_col, path.display()))?;

        let mut mat = vec![f64::NAN; self.dates.len() * self.symbols.len()];
        let n = self.symbols.len();
        for rec in rdr.records() {
            let rec = rec?;
            let d = rec.get(d_idx).unwrap_or("").trim();
            let s = rec.get(s_idx).unwrap_or("").trim();
            let v: f64 = rec.get(v_idx).unwrap_or("").trim().parse().unwrap_or(f64::NAN);
            if let (Some(&ti), Some(&si)) = (self.date_to_idx.get(d), self.symbol_to_idx.get(s)) {
                mat[ti * n + si] = v;
            }
        }
        Ok(mat)
    }
}

struct RawRow {
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    vwap: f64,
    dividend: f64,
}

pub fn load_dataset(
    workspace_root: &Path,
    id: &str,
    cfg: &DatasetConfig,
) -> Result<MarketPanel> {
    if cfg.format != "csv_dir" {
        return Err(anyhow!(
            "unsupported dataset format '{}' for '{}' (currently supported: csv_dir)",
            cfg.format,
            id
        ));
    }
    let dir = if Path::new(&cfg.path).is_absolute() {
        PathBuf::from(&cfg.path)
    } else {
        workspace_root.join(&cfg.path)
    };
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("failed to read dataset directory {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("csv") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                files.push((stem.to_uppercase(), path));
            }
        }
    }
    if files.is_empty() {
        return Err(anyhow!("no CSV files found in {}", dir.display()));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut all_dates: BTreeSet<String> = BTreeSet::new();
    let mut per_symbol: Vec<(String, HashMap<String, RawRow>)> = Vec::with_capacity(files.len());
    let mut has_dividends = false;

    for (sym, path) in files {
        let mut rdr = csv::Reader::from_path(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let headers = rdr.headers()?.clone();
        let find = |name: &str| headers.iter().position(|h| h == name);
        let i_date = find(&cfg.schema.date)
            .ok_or_else(|| anyhow!("missing date column '{}' in {}", cfg.schema.date, path.display()))?;
        let i_open = find(&cfg.schema.open)
            .ok_or_else(|| anyhow!("missing open column '{}' in {}", cfg.schema.open, path.display()))?;
        let i_high = find(&cfg.schema.high)
            .ok_or_else(|| anyhow!("missing high column '{}' in {}", cfg.schema.high, path.display()))?;
        let i_low = find(&cfg.schema.low)
            .ok_or_else(|| anyhow!("missing low column '{}' in {}", cfg.schema.low, path.display()))?;
        let i_close = find(&cfg.schema.close)
            .ok_or_else(|| anyhow!("missing close column '{}' in {}", cfg.schema.close, path.display()))?;
        let i_vol = find(&cfg.schema.volume);
        let i_vwap = find(&cfg.schema.vwap);
        let i_div = find(&cfg.schema.dividend);

        let mut rows = HashMap::new();
        for rec in rdr.records() {
            let rec = rec?;
            let date = rec.get(i_date).unwrap_or("").trim().to_string();
            if date.is_empty() {
                continue;
            }
            let parse_f = |idx: usize| -> f64 {
                rec.get(idx).unwrap_or("").trim().parse().unwrap_or(f64::NAN)
            };
            let close = parse_f(i_close);
            if !close.is_finite() {
                continue;
            }
            let div = i_div.map(parse_f).unwrap_or(0.0);
            let div = if div.is_finite() { div } else { 0.0 };
            if div.abs() > 0.0 {
                has_dividends = true;
            }
            let vwap = i_vwap.map(parse_f).unwrap_or(close);
            let row = RawRow {
                open: parse_f(i_open),
                high: parse_f(i_high),
                low: parse_f(i_low),
                close,
                volume: i_vol.map(parse_f).unwrap_or(0.0),
                vwap: if vwap.is_finite() { vwap } else { close },
                dividend: div,
            };
            all_dates.insert(date.clone());
            rows.insert(date, row);
        }
        per_symbol.push((sym, rows));
    }

    let dates: Vec<String> = all_dates.into_iter().collect();
    let symbols: Vec<String> = per_symbol.iter().map(|(s, _)| s.clone()).collect();
    let t_len = dates.len();
    let n_len = symbols.len();
    let total = t_len * n_len;

    let date_to_idx: HashMap<String, usize> = dates
        .iter()
        .enumerate()
        .map(|(i, d)| (d.clone(), i))
        .collect();
    let symbol_to_idx: HashMap<String, usize> = symbols
        .iter()
        .enumerate()
        .map(|(i, s)| (s.clone(), i))
        .collect();

    let mut open = vec![f64::NAN; total];
    let mut high = vec![f64::NAN; total];
    let mut low = vec![f64::NAN; total];
    let mut close = vec![f64::NAN; total];
    let mut volume = vec![f64::NAN; total];
    let mut vwap = vec![f64::NAN; total];
    let mut dividend = vec![0.0; total];

    for (s_idx, (_sym, rows)) in per_symbol.into_iter().enumerate() {
        for (date, r) in rows {
            if let Some(&t_idx) = date_to_idx.get(&date) {
                let i = t_idx * n_len + s_idx;
                open[i] = r.open;
                high[i] = r.high;
                low[i] = r.low;
                close[i] = r.close;
                volume[i] = r.volume;
                vwap[i] = r.vwap;
                dividend[i] = r.dividend;
            }
        }
    }

    let mut ret = vec![f64::NAN; total];
    let mut open_to_next_open_ret = vec![f64::NAN; total];
    let mut close_to_next_close_ret = vec![f64::NAN; total];
    let mut adv20 = vec![f64::NAN; total];

    for s in 0..n_len {
        let mut dv_buf = Vec::with_capacity(t_len);
        for t in 0..t_len {
            let i = t * n_len + s;
            if t > 0 {
                let prev = (t - 1) * n_len + s;
                if close[prev].is_finite() && close[prev] > 0.0 && close[i].is_finite() {
                    ret[i] = (close[i] + dividend[i]) / close[prev] - 1.0;
                }
            }
            if t + 1 < t_len {
                let next = (t + 1) * n_len + s;
                if open[i].is_finite() && open[i] > 0.0 && open[next].is_finite() {
                    open_to_next_open_ret[i] = (open[next] + dividend[next]) / open[i] - 1.0;
                }
                if close[i].is_finite() && close[i] > 0.0 && close[next].is_finite() {
                    close_to_next_close_ret[i] = (close[next] + dividend[next]) / close[i] - 1.0;
                }
            }
            let dv = if close[i].is_finite() && volume[i].is_finite() {
                close[i] * volume[i]
            } else {
                f64::NAN
            };
            dv_buf.push(dv);
            if t + 1 >= 20 {
                let mut sum = 0.0;
                let mut cnt = 0usize;
                for &v in &dv_buf[(t + 1 - 20)..=t] {
                    if v.is_finite() {
                        sum += v;
                        cnt += 1;
                    }
                }
                if cnt >= 10 {
                    adv20[i] = sum / cnt as f64;
                }
            }
        }
    }

    Ok(MarketPanel {
        id: id.to_string(),
        name: cfg.name.clone().unwrap_or_else(|| id.to_string()),
        frequency: cfg.frequency.clone(),
        price_adjusted: cfg.price_adjusted,
        has_dividends,
        dates,
        symbols,
        date_to_idx,
        symbol_to_idx,
        open,
        high,
        low,
        close,
        volume,
        vwap,
        dividend,
        ret,
        open_to_next_open_ret,
        close_to_next_close_ret,
        adv20,
    })
}
