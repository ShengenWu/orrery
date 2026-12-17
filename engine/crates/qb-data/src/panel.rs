//! Aligned daily panel [T x N] built from adapter output, plus a per-date universe membership mask.

use anyhow::{Context, Result, anyhow, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::{Date32Type, Float64Type};
use arrow_array::{Array, RecordBatch};
use arrow_schema::DataType;
use qb_adapter_sdk::date_from_days;
use qb_schema::OhlcvBar;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// Contiguous row-major [T x N] panel of aligned OHLCV + total-return fields.
#[derive(Debug, Clone)]
pub struct MarketPanel {
    pub source_id: String,
    pub source_name: String,
    pub universe_id: String,
    pub market: String,
    pub price_adjusted: bool,
    pub has_dividends: bool,
    pub has_vwap: bool,
    /// Number of data-quality warnings the source produced while building this panel.
    pub quality_warnings: usize,
    pub dates: Vec<String>,
    /// Global ids (`US:SPY`).
    pub symbols: Vec<String>,
    pub date_to_idx: HashMap<String, usize>,
    pub symbol_to_idx: HashMap<String, usize>,
    /// [T x N]: whether the symbol belongs to the universe on that date. Cross-sectional operators,
    /// factor evaluation and portfolio selection only use members; non-members (e.g. the benchmark,
    /// or an index constituent before it joined) still have prices for time-series calculations.
    pub member: Vec<bool>,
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

/// Fields a DSL expression may read, and the raw fields each one needs.
pub fn field_requirements(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "open" => &["open"],
        "high" => &["high"],
        "low" => &["low"],
        "close" => &["close"],
        "volume" => &["volume"],
        "vwap" => &["vwap"],
        "dividend" => &["dividend"],
        "ret" => &["close"],
        "adv20" => &["close", "volume"],
        _ => return None,
    })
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
    #[inline]
    pub fn is_member(&self, t: usize, s: usize) -> bool {
        self.member[t * self.symbols.len() + s]
    }

    /// Approximate memory footprint, for the panel cache.
    pub fn approx_bytes(&self) -> usize {
        let cells = self.dates.len() * self.symbols.len();
        cells * (11 * 8 + 1) + (self.dates.len() + self.symbols.len()) * 48
    }

    /// Raw fields the source provides in this panel.
    pub fn available_fields(&self) -> Vec<&'static str> {
        let mut v = vec!["open", "high", "low", "close", "volume", "ret", "adv20"];
        if self.has_vwap {
            v.push("vwap");
        }
        if self.has_dividends {
            v.push("dividend");
        }
        v
    }

    pub fn field(&self, name: &str) -> Option<&[f64]> {
        match name {
            "open" => Some(&self.open),
            "high" => Some(&self.high),
            "low" => Some(&self.low),
            "close" => Some(&self.close),
            "volume" => Some(&self.volume),
            "vwap" if self.has_vwap => Some(&self.vwap),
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
            .ok_or_else(|| anyhow!("instrument '{}' has no data in source '{}'", symbol, self.source_id))?;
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

    /// Resolve a symbol written in an external file: a global id, or a bare code in this panel's market.
    pub fn resolve_symbol(&self, raw: &str) -> Option<usize> {
        if let Some(&i) = self.symbol_to_idx.get(raw) {
            return Some(i);
        }
        if !raw.contains(':') {
            return self.symbol_to_idx.get(&format!("{}:{}", self.market, raw.to_uppercase())).copied();
        }
        None
    }

    /// Load an external CSV artifact (date, symbol, value) aligned to this panel.
    /// Returns the matrix and how many rows fell outside the panel.
    pub fn load_artifact_csv(&self, path: &Path, date_col: &str, symbol_col: &str, value_col: &str) -> Result<(Vec<f64>, usize)> {
        let mut rdr = csv::Reader::from_path(path).with_context(|| format!("failed to open artifact csv {}", path.display()))?;
        let headers = rdr.headers()?.clone();
        let pos = |c: &str| headers.iter().position(|h| h == c).ok_or_else(|| anyhow!("column '{}' not found in {}", c, path.display()));
        let (d_idx, s_idx, v_idx) = (pos(date_col)?, pos(symbol_col)?, pos(value_col)?);
        let mut mat = vec![f64::NAN; self.dates.len() * self.symbols.len()];
        let n = self.symbols.len();
        let mut outside = 0usize;
        for rec in rdr.records() {
            let rec = rec?;
            let d = rec.get(d_idx).unwrap_or("").trim();
            let s = rec.get(s_idx).unwrap_or("").trim();
            let v: f64 = rec.get(v_idx).unwrap_or("").trim().parse().unwrap_or(f64::NAN);
            match (self.date_to_idx.get(d), self.resolve_symbol(s)) {
                (Some(&ti), Some(si)) => mat[ti * n + si] = v,
                _ => outside += 1,
            }
        }
        Ok((mat, outside))
    }
}

#[derive(Default, Clone, Copy)]
struct Row {
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    vwap: f64,
    dividend: f64,
}

/// Accumulates standard daily bar batches into a panel.
#[derive(Default)]
pub struct PanelBuilder {
    rows: BTreeMap<String, Vec<(i32, Row)>>,
    has_vwap: bool,
    has_dividend_col: bool,
}

impl PanelBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_batch(&mut self, b: &RecordBatch) -> Result<()> {
        let sym = b.column_by_name("symbol").ok_or_else(|| anyhow!("batch has no 'symbol' column"))?;
        let ts = b.column_by_name("ts").ok_or_else(|| anyhow!("batch has no 'ts' column"))?;
        if ts.data_type() != &DataType::Date32 {
            bail!("daily panel needs Date32 'ts', got {:?}", ts.data_type());
        }
        let sym = sym.as_string::<i32>();
        let ts = ts.as_primitive::<Date32Type>();
        let col = |n: &str| b.column_by_name(n).map(|c| c.as_primitive::<Float64Type>().clone());
        let (o, h, l, c, v, vw, dv) = (col("open"), col("high"), col("low"), col("close"), col("volume"), col("vwap"), col("dividend"));
        self.has_vwap |= vw.is_some();
        self.has_dividend_col |= dv.is_some();
        let get = |a: &Option<arrow_array::PrimitiveArray<Float64Type>>, i: usize| -> f64 {
            match a {
                Some(a) if !a.is_null(i) => a.value(i),
                _ => f64::NAN,
            }
        };
        for i in 0..b.num_rows() {
            let row = Row {
                open: get(&o, i),
                high: get(&h, i),
                low: get(&l, i),
                close: get(&c, i),
                volume: get(&v, i),
                vwap: get(&vw, i),
                dividend: get(&dv, i),
            };
            self.rows.entry(sym.value(i).to_string()).or_default().push((ts.value(i), row));
        }
        Ok(())
    }

    pub fn finish(
        self,
        source_id: &str,
        source_name: &str,
        universe_id: &str,
        market: &str,
        price_adjusted: bool,
        is_member: impl Fn(&str, &str) -> bool,
        quality_warnings: usize,
    ) -> Result<MarketPanel> {
        let mut all_days: BTreeSet<i32> = BTreeSet::new();
        for rows in self.rows.values() {
            for (d, r) in rows {
                if r.close.is_finite() {
                    all_days.insert(*d);
                }
            }
        }
        let day_list: Vec<i32> = all_days.into_iter().collect();
        let day_idx: HashMap<i32, usize> = day_list.iter().enumerate().map(|(i, d)| (*d, i)).collect();
        let dates: Vec<String> = day_list.iter().map(|d| date_from_days(*d).format("%Y-%m-%d").to_string()).collect();
        let symbols: Vec<String> = self.rows.keys().cloned().collect();
        let (t_len, n_len) = (dates.len(), symbols.len());
        let total = t_len * n_len;

        let mut open = vec![f64::NAN; total];
        let mut high = vec![f64::NAN; total];
        let mut low = vec![f64::NAN; total];
        let mut close = vec![f64::NAN; total];
        let mut volume = vec![f64::NAN; total];
        let mut vwap = vec![f64::NAN; total];
        let mut dividend = vec![0.0; total];
        let mut has_dividends = false;
        for (s, rows) in self.rows.values().enumerate() {
            for (d, r) in rows {
                if !r.close.is_finite() {
                    continue;
                }
                let Some(&t) = day_idx.get(d) else { continue };
                let i = t * n_len + s;
                open[i] = r.open;
                high[i] = r.high;
                low[i] = r.low;
                close[i] = r.close;
                volume[i] = if r.volume.is_finite() { r.volume } else { 0.0 };
                vwap[i] = if r.vwap.is_finite() { r.vwap } else { r.close };
                if r.dividend.is_finite() && r.dividend != 0.0 {
                    dividend[i] = r.dividend;
                    has_dividends = true;
                }
            }
        }

        let mut member = vec![false; total];
        for (s, sym) in symbols.iter().enumerate() {
            for (t, date) in dates.iter().enumerate() {
                member[t * n_len + s] = is_member(sym, date);
            }
        }

        let (ret, open_to_next_open_ret, close_to_next_close_ret, adv20) = derive(&open, &close, &volume, &dividend, t_len, n_len);
        Ok(MarketPanel {
            source_id: source_id.to_string(),
            source_name: source_name.to_string(),
            universe_id: universe_id.to_string(),
            market: market.to_string(),
            price_adjusted,
            has_dividends: has_dividends || self.has_dividend_col,
            has_vwap: self.has_vwap,
            quality_warnings,
            date_to_idx: dates.iter().enumerate().map(|(i, d)| (d.clone(), i)).collect(),
            symbol_to_idx: symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect(),
            dates,
            symbols,
            member,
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
}

#[allow(clippy::type_complexity)]
fn derive(open: &[f64], close: &[f64], volume: &[f64], dividend: &[f64], t_len: usize, n_len: usize) -> (Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
    let total = t_len * n_len;
    let mut ret = vec![f64::NAN; total];
    let mut o2o = vec![f64::NAN; total];
    let mut c2c = vec![f64::NAN; total];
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
                    o2o[i] = (open[next] + dividend[next]) / open[i] - 1.0;
                }
                if close[i].is_finite() && close[i] > 0.0 && close[next].is_finite() {
                    c2c[i] = (close[next] + dividend[next]) / close[i] - 1.0;
                }
            }
            let dv = if close[i].is_finite() && volume[i].is_finite() { close[i] * volume[i] } else { f64::NAN };
            dv_buf.push(dv);
            if t + 1 >= 20 {
                let (mut sum, mut cnt) = (0.0, 0usize);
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
    (ret, o2o, c2c, adv20)
}
