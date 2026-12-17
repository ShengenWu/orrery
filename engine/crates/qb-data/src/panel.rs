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
    /// Source-specific [T x N] fields beyond bars (fundamentals, …), by name.
    pub extra: BTreeMap<String, Vec<f64>>,
}

/// Fields every panel derives from bars; any other name is a source field (see `MarketPanel::extra`).
pub fn is_bar_field(name: &str) -> bool {
    field_requirements(name).is_some()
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
        cells * ((11 + self.extra.len()) * 8 + 1) + (self.dates.len() + self.symbols.len()) * 48
    }

    /// Raw fields the source provides in this panel.
    pub fn available_fields(&self) -> Vec<String> {
        let mut v: Vec<String> = ["open", "high", "low", "close", "volume", "ret", "adv20"].iter().map(|s| s.to_string()).collect();
        if self.has_vwap {
            v.push("vwap".into());
        }
        if self.has_dividends {
            v.push("dividend".into());
        }
        v.extend(self.extra.keys().cloned());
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
            other => self.extra.get(other).map(|v| v.as_slice()),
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

impl MarketPanel {
    /// A panel from aligned [T x N] prices, for tests and synthetic studies. Returns are derived
    /// exactly as for adapter data (total return with `dividend`).
    pub fn from_prices(
        dates: Vec<String>,
        symbols: Vec<String>,
        open: Vec<f64>,
        close: Vec<f64>,
        dividend: Vec<f64>,
        member: Vec<bool>,
    ) -> MarketPanel {
        let (t_len, n_len) = (dates.len(), symbols.len());
        let total = t_len * n_len;
        assert!(open.len() == total && close.len() == total && dividend.len() == total && member.len() == total);
        let volume = vec![1_000_000.0; total];
        let (ret, open_to_next_open_ret, close_to_next_close_ret, adv20) = derive(&open, &close, &volume, &dividend, t_len, n_len);
        MarketPanel {
            source_id: "synthetic".into(),
            source_name: "synthetic".into(),
            universe_id: "synthetic".into(),
            market: "US".into(),
            price_adjusted: true,
            has_dividends: dividend.iter().any(|d| *d != 0.0),
            has_vwap: false,
            quality_warnings: 0,
            date_to_idx: dates.iter().enumerate().map(|(i, d)| (d.clone(), i)).collect(),
            symbol_to_idx: symbols.iter().enumerate().map(|(i, s)| (s.clone(), i)).collect(),
            dates,
            symbols,
            member,
            high: close.clone(),
            low: close.clone(),
            vwap: close.clone(),
            open,
            close,
            volume,
            dividend,
            ret,
            open_to_next_open_ret,
            close_to_next_close_ret,
            adv20,
            extra: BTreeMap::new(),
        }
    }
}

/// Whether `date` falls in any membership range (`start` and `end` inclusive; no `end` = still a member).
pub fn in_membership(ranges: &[(String, Option<String>)], date: &str) -> bool {
    ranges.iter().any(|(s, e)| date >= s.as_str() && e.as_deref().map(|e| date <= e).unwrap_or(true))
}

/// Accumulates standard daily bar batches into a panel.
#[derive(Default)]
pub struct PanelBuilder {
    rows: BTreeMap<String, Vec<(i32, Row)>>,
    /// Source fields beyond bars, in first-seen order; `extra_rows` holds their values per row.
    extra_names: Vec<String>,
    extra_rows: BTreeMap<String, Vec<Vec<f64>>>,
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
        // Any other numeric column is a source field.
        let mut extras: Vec<(usize, arrow_array::PrimitiveArray<Float64Type>)> = Vec::new();
        for f in b.schema().fields().iter() {
            let name = f.name();
            if matches!(name.as_str(), "symbol" | "ts" | "open" | "high" | "low" | "close" | "volume" | "vwap" | "dividend" | "amount" | "split_ratio")
                || f.data_type() != &DataType::Float64
            {
                continue;
            }
            let slot = match self.extra_names.iter().position(|n| n == name) {
                Some(i) => i,
                None => {
                    self.extra_names.push(name.clone());
                    self.extra_names.len() - 1
                }
            };
            extras.push((slot, b.column_by_name(name).unwrap().as_primitive::<Float64Type>().clone()));
        }
        let n_extra = self.extra_names.len();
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
            if !extras.is_empty() {
                let mut vals = vec![f64::NAN; n_extra];
                for (slot, a) in &extras {
                    if !a.is_null(i) {
                        vals[*slot] = a.value(i);
                    }
                }
                let list = self.extra_rows.entry(sym.value(i).to_string()).or_default();
                // Rows of this symbol without extras so far stay aligned with NaN.
                let have = self.rows[sym.value(i)].len() - 1;
                while list.len() < have {
                    list.push(Vec::new());
                }
                list.push(vals);
            }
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

        let mut extra: BTreeMap<String, Vec<f64>> = self.extra_names.iter().map(|n| (n.clone(), vec![f64::NAN; total])).collect();
        for (s, (sym, rows)) in self.rows.iter().enumerate() {
            let Some(vals) = self.extra_rows.get(sym) else { continue };
            for ((d, r), v) in rows.iter().zip(vals.iter()) {
                if !r.close.is_finite() {
                    continue;
                }
                let Some(&t) = day_idx.get(d) else { continue };
                for (k, name) in self.extra_names.iter().enumerate() {
                    if let Some(x) = v.get(k) {
                        extra.get_mut(name).unwrap()[t * n_len + s] = *x;
                    }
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
            extra,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_return_includes_dividend() {
        // Close 100 -> 99 with a 2.00 dividend on day 1 is +1%, not -1%.
        let p = MarketPanel::from_prices(
            vec!["2024-01-02".into(), "2024-01-03".into()],
            vec!["US:A".into()],
            vec![100.0, 99.0],
            vec![100.0, 99.0],
            vec![0.0, 2.0],
            vec![true, true],
        );
        assert!((p.ret[1] - 0.01).abs() < 1e-12);
        assert!((p.open_to_next_open_ret[0] - 0.01).abs() < 1e-12);
        assert!(p.ret[0].is_nan(), "no return on the first day");
        assert!(p.open_to_next_open_ret[1].is_nan(), "no forward return on the last day");
    }

    #[test]
    fn membership_ranges_are_inclusive() {
        let r = vec![("2020-01-01".to_string(), Some("2020-06-30".to_string())), ("2021-01-01".to_string(), None)];
        assert!(!in_membership(&r, "2019-12-31"));
        assert!(in_membership(&r, "2020-01-01"));
        assert!(in_membership(&r, "2020-06-30"));
        assert!(!in_membership(&r, "2020-07-01"));
        assert!(!in_membership(&r, "2020-12-31"));
        assert!(in_membership(&r, "2021-01-01"));
        assert!(in_membership(&r, "2030-01-01"), "open-ended range stays a member");
        assert!(!in_membership(&[], "2020-01-01"));
    }

    use qb_adapter_sdk::{Adapter, Bar, BarSink, InstrumentEntry, NaturalOrder, ReadRequest, SourceDescription, Ts, read_collect};

    /// Two symbols, five days; BBB has no bar on day 3 and no vwap anywhere; AAA pays a dividend on day 4.
    struct ToyAdapter;

    impl Adapter for ToyAdapter {
        fn describe(&self) -> anyhow::Result<SourceDescription> {
            Ok(SourceDescription {
                market: "US".into(),
                frequency: "1d".into(),
                timezone: "America/New_York".into(),
                currency: "USD".into(),
                adjustment: "split".into(),
                fields: ["open", "high", "low", "close", "volume", "vwap", "dividend", "book"].iter().map(|s| s.to_string()).collect(),
                natural_order: NaturalOrder::BySymbol,
                memberships: vec![],
            })
        }
        fn instruments(&self) -> anyhow::Result<Vec<InstrumentEntry>> {
            Ok(vec![])
        }
        fn read(&self, req: &ReadRequest, sink: &mut BarSink) -> anyhow::Result<()> {
            for sym in ["US:AAA", "US:BBB"] {
                if !req.wants_symbol(sym) {
                    continue;
                }
                for d in 1..=5u32 {
                    let ts = Ts::date(2024, 1, d + 1);
                    if !req.wants_date_str(&format!("2024-01-{:02}", d + 1)) || (sym == "US:BBB" && d == 3) {
                        continue;
                    }
                    let px = if sym == "US:AAA" { 100.0 + d as f64 } else { 50.0 };
                    let mut bar = Bar::ohlcv(px, px, px, px, 1000.0);
                    if sym == "US:AAA" {
                        bar.vwap = Some(px);
                        bar.dividend = Some(if d == 4 { 1.0 } else { 0.0 });
                    }
                    // `book` is a source field: AAA reports it from day 2 on, BBB never.
                    let book = if sym == "US:AAA" && d >= 2 { Some(px * 2.0) } else { None };
                    sink.push_with(sym, ts, &bar, |f| if f == "book" { book } else { None })?;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn adapter_stream_builds_aligned_panel() {
        let a = ToyAdapter;
        let desc = a.describe().unwrap();
        let req = ReadRequest { symbols: None, start: Some("2024-01-03".into()), end: None, fields: vec![] };
        let batches = read_collect(&a, &desc, &req).unwrap();
        let mut b = PanelBuilder::new();
        for batch in &batches {
            b.add_batch(batch).unwrap();
        }
        // BBB joins the universe from 2024-01-05.
        let p = b.finish("toy", "Toy", "u", "US", true, |sym, date| sym == "US:AAA" || date >= "2024-01-05", 0).unwrap();

        assert_eq!(p.dates, vec!["2024-01-03", "2024-01-04", "2024-01-05", "2024-01-06"], "start is pushed down");
        assert_eq!(p.symbols, vec!["US:AAA", "US:BBB"]);
        let (aaa, bbb) = (0, 1);
        // BBB's missing day is a gap, not a carried-forward price.
        let t4 = p.date_to_idx["2024-01-04"];
        assert!(p.close[p.idx(t4, bbb)].is_nan());
        assert!(p.ret[p.idx(t4 + 1, bbb)].is_nan(), "no return across a missing bar");
        // Missing vwap falls back to close; dividend enters total return.
        assert_eq!(p.vwap[p.idx(0, bbb)], p.close[p.idx(0, bbb)]);
        assert!(p.has_dividends);
        let t5 = p.date_to_idx["2024-01-05"];
        assert!((p.ret[p.idx(t5, aaa)] - ((104.0 + 1.0) / 103.0 - 1.0)).abs() < 1e-12);
        // Membership mask follows the closure, date by date.
        assert!(!p.is_member(0, bbb) && !p.is_member(t4, bbb));
        assert!(p.is_member(t5, bbb));
        assert!(p.is_member(0, aaa));
    }

    #[test]
    fn source_fields_reach_the_panel() {
        let a = ToyAdapter;
        let desc = a.describe().unwrap();
        let req = ReadRequest { fields: vec!["open".into(), "high".into(), "low".into(), "close".into(), "volume".into(), "book".into()], ..Default::default() };
        let mut b = PanelBuilder::new();
        for batch in &read_collect(&a, &desc, &req).unwrap() {
            b.add_batch(batch).unwrap();
        }
        let p = b.finish("toy", "Toy", "u", "US", true, |_, _| true, 0).unwrap();
        assert!(p.available_fields().contains(&"book".to_string()));
        let book = p.field("book").unwrap();
        let t = p.date_to_idx["2024-01-04"];
        assert_eq!(book[p.idx(t, 0)], 2.0 * 103.0);
        assert!(book[p.idx(0, 0)].is_nan(), "not yet reported");
        assert!(book[p.idx(t, 1)].is_nan(), "BBB never reports");
        assert!(p.field("eps").is_none());
    }

    #[test]
    fn adapter_reads_only_requested_symbols_and_fields() {
        let a = ToyAdapter;
        let desc = a.describe().unwrap();
        let req = ReadRequest {
            symbols: Some(vec!["US:BBB".into()]),
            start: None,
            end: Some("2024-01-03".into()),
            fields: vec!["close".into(), "vwap".into()],
        };
        let batches = read_collect(&a, &desc, &req).unwrap();
        let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
        assert_eq!(rows, 2);
        let schema = batches[0].schema();
        let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(names, vec!["symbol", "ts", "close", "vwap"]);
        assert_eq!(batches[0].column(3).null_count(), 2, "absent vwap is null, not NaN or 0");

        let bad = ReadRequest { fields: vec!["open_interest".into()], ..Default::default() };
        assert!(read_collect(&a, &desc, &bad).is_err(), "unknown field is refused");
    }
}
