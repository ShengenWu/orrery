//! Adapter processes, source metadata caches, and the panel cache.

use crate::disk_cache::{CacheStats, ReadCache};
use crate::panel::{MarketPanel, PanelBuilder};
use crate::registry::{Registry, SourceEntry, UniverseKind};
use anyhow::{Context, Result, anyhow, bail};
use arrow_array::RecordBatch;
use qb_adapter_sdk::client::AdapterProcess;
use qb_adapter_sdk::validate::{Issue, StreamValidator};
use qb_adapter_sdk::{InstrumentEntry, MembershipRow, ReadRequest, SourceDescription};
use qb_schema::{Coverage, InstrumentInfo, SourceInfo};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Issue rules that mean the adapter is broken (the read is rejected). Others are data-quality warnings.
const FATAL_RULES: [&str; 7] = ["column", "column_type", "symbol_format", "symbol_market", "order", "pushdown_symbol", "pushdown_range"];

struct SourceHandle {
    entry: SourceEntry,
    process: Mutex<Option<AdapterProcess>>,
    desc: Mutex<Option<SourceDescription>>,
    instruments: Mutex<Option<Arc<Vec<InstrumentEntry>>>>,
    memberships: Mutex<HashMap<String, Arc<Vec<MembershipRow>>>>,
    last_error: Mutex<Option<String>>,
}

impl SourceHandle {
    fn new(entry: SourceEntry) -> Self {
        Self {
            entry,
            process: Mutex::new(None),
            desc: Mutex::new(None),
            instruments: Mutex::new(None),
            memberships: Mutex::new(HashMap::new()),
            last_error: Mutex::new(None),
        }
    }

    /// Run `f` against the resident adapter process, starting it (or restarting it once after a crash).
    fn call<T>(&self, id: &str, f: impl Fn(&mut AdapterProcess) -> Result<T>) -> Result<T> {
        let mut guard = self.process.lock().unwrap();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let alive = guard.as_mut().map(|p| p.is_alive()).unwrap_or(false);
            if !alive {
                let (exe, lead) = self.entry.adapter_command().with_context(|| format!("source '{}'", id))?;
                tracing::info!("starting adapter for source '{}': {}", id, exe.display());
                *guard = Some(AdapterProcess::spawn(&exe, &lead, &self.entry.path, &self.entry.process_args())?);
            }
            let res = f(guard.as_mut().unwrap());
            match res {
                Ok(v) => {
                    *self.last_error.lock().unwrap() = None;
                    return Ok(v);
                }
                Err(e) => {
                    let dead = !guard.as_mut().map(|p| p.is_alive()).unwrap_or(false);
                    let msg = format!("{:#}", e);
                    // A protocol error leaves the pipe in an unknown state: drop the process either way.
                    let protocol_broken = dead || msg.contains("not a protocol message") || msg.contains("exited unexpectedly") || msg.contains("Broken pipe");
                    if protocol_broken {
                        *guard = None;
                    }
                    if protocol_broken && attempt < 2 {
                        tracing::warn!("adapter for '{}' failed ({}); restarting once", id, msg);
                        continue;
                    }
                    *self.last_error.lock().unwrap() = Some(msg.clone());
                    return Err(anyhow!("source '{}': {}", id, msg));
                }
            }
        }
    }
}

/// Key of a cached panel.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PanelKey {
    pub source_id: String,
    pub universe: String,
    pub start: Option<String>,
    pub end: Option<String>,
    pub extra_symbols: Vec<String>,
    pub fields: Vec<String>,
}

struct PanelCache {
    capacity_bytes: usize,
    used_bytes: usize,
    tick: u64,
    entries: HashMap<PanelKey, (Arc<MarketPanel>, u64)>,
}

impl PanelCache {
    fn get(&mut self, k: &PanelKey) -> Option<Arc<MarketPanel>> {
        self.tick += 1;
        let t = self.tick;
        self.entries.get_mut(k).map(|(p, used)| {
            *used = t;
            p.clone()
        })
    }

    fn put(&mut self, k: PanelKey, p: Arc<MarketPanel>) {
        let size = p.approx_bytes();
        while self.used_bytes + size > self.capacity_bytes && !self.entries.is_empty() {
            let oldest = self.entries.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()).unwrap();
            if let Some((old, _)) = self.entries.remove(&oldest) {
                self.used_bytes -= old.approx_bytes();
            }
        }
        self.tick += 1;
        self.used_bytes += size;
        self.entries.insert(k, (p, self.tick));
    }

    fn clear_source(&mut self, source_id: &str) {
        let keys: Vec<PanelKey> = self.entries.keys().filter(|k| k.source_id == source_id).cloned().collect();
        for k in keys {
            if let Some((p, _)) = self.entries.remove(&k) {
                self.used_bytes -= p.approx_bytes();
            }
        }
    }
}

/// Which instruments a panel covers.
#[derive(Debug, Clone)]
pub enum UniverseSel {
    /// A registered universe.
    Registered(String),
    /// An ad-hoc list of global ids (e.g. one symbol for a chart).
    Symbols(Vec<String>),
}

/// Entry point for all data access in the engine.
pub struct DataManager {
    registry_path: PathBuf,
    registry: RwLock<Registry>,
    handles: Mutex<HashMap<String, Arc<SourceHandle>>>,
    cache: Mutex<PanelCache>,
    reads: ReadCache,
}

impl DataManager {
    pub fn open(registry_path: &Path) -> Result<Self> {
        let registry = Registry::load(registry_path)?;
        let cap_mb: usize = std::env::var("QB_PANEL_CACHE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(4096);
        Ok(Self {
            registry_path: registry_path.to_path_buf(),
            registry: RwLock::new(registry),
            handles: Mutex::new(HashMap::new()),
            cache: Mutex::new(PanelCache { capacity_bytes: cap_mb << 20, used_bytes: 0, tick: 0, entries: HashMap::new() }),
            reads: ReadCache::open(),
        })
    }

    pub fn registry_path(&self) -> &Path {
        &self.registry_path
    }

    pub fn registry(&self) -> Registry {
        self.registry.read().unwrap().clone()
    }

    /// Replace the registry (after validating and saving it). Sources whose entry changed are restarted.
    pub fn update_registry(&self, f: impl FnOnce(&mut Registry) -> Result<()>) -> Result<Registry> {
        let mut reg = self.registry.write().unwrap();
        let mut next = reg.clone();
        f(&mut next)?;
        next.save(&self.registry_path)?;
        let mut handles = self.handles.lock().unwrap();
        let mut cache = self.cache.lock().unwrap();
        for (id, old) in &reg.sources {
            if next.sources.get(id) != Some(old) {
                handles.remove(id);
                cache.clear_source(id);
            }
        }
        // Universe definitions are part of panel keys by id: drop panels of changed universes.
        for (id, old) in &reg.universes {
            if next.universes.get(id) != Some(old) {
                let keys: Vec<PanelKey> = cache.entries.keys().filter(|k| &k.universe == id).cloned().collect();
                for k in keys {
                    if let Some((p, _)) = cache.entries.remove(&k) {
                        cache.used_bytes -= p.approx_bytes();
                    }
                }
            }
        }
        *reg = next.clone();
        Ok(next)
    }

    /// Re-read the registry file (after a hand edit).
    pub fn reload(&self) -> Result<()> {
        let fresh = Registry::load(&self.registry_path)?;
        self.update_registry(|r| {
            *r = fresh;
            Ok(())
        })
        .map(|_| ())
    }

    fn handle(&self, id: &str) -> Result<Arc<SourceHandle>> {
        let entry = self.registry.read().unwrap().source(id)?.clone();
        let mut handles = self.handles.lock().unwrap();
        Ok(handles.entry(id.to_string()).or_insert_with(|| Arc::new(SourceHandle::new(entry))).clone())
    }

    pub fn describe(&self, id: &str) -> Result<SourceDescription> {
        let h = self.handle(id)?;
        if let Some(d) = h.desc.lock().unwrap().clone() {
            return Ok(d);
        }
        let d = h.call(id, |p| p.describe())?;
        if d.market != h.entry.market || d.frequency != h.entry.frequency {
            bail!(
                "source '{}': adapter reports {} {} but the registry says {} {}",
                id,
                d.market,
                d.frequency,
                h.entry.market,
                h.entry.frequency
            );
        }
        *h.desc.lock().unwrap() = Some(d.clone());
        Ok(d)
    }

    pub fn instruments(&self, id: &str) -> Result<Arc<Vec<InstrumentEntry>>> {
        let h = self.handle(id)?;
        if let Some(v) = h.instruments.lock().unwrap().clone() {
            return Ok(v);
        }
        let mut list = h.call(id, |p| p.instruments())?;
        list.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        let arc = Arc::new(list);
        *h.instruments.lock().unwrap() = Some(arc.clone());
        Ok(arc)
    }

    pub fn membership(&self, id: &str, name: &str) -> Result<Arc<Vec<MembershipRow>>> {
        let h = self.handle(id)?;
        if let Some(v) = h.memberships.lock().unwrap().get(name).cloned() {
            return Ok(v);
        }
        let rows = Arc::new(h.call(id, |p| p.membership(name))?);
        h.memberships.lock().unwrap().insert(name.to_string(), rows.clone());
        Ok(rows)
    }

    /// Read bars through the adapter and check every batch. Fatal issues reject the read.
    pub fn read(&self, id: &str, req: &ReadRequest) -> Result<(Vec<RecordBatch>, Vec<Issue>)> {
        let desc = self.describe(id)?;
        let h = self.handle(id)?;
        let batches = h.call(id, |p| p.read(req))?;
        let mut v = StreamValidator::default();
        for b in &batches {
            v.check_batch(&desc, req, b);
        }
        let (fatal, warn): (Vec<Issue>, Vec<Issue>) = v.issues.into_iter().partition(|i| FATAL_RULES.contains(&i.rule.as_str()));
        if !fatal.is_empty() {
            let lines: Vec<String> = fatal.iter().take(5).map(|i| format!("  - {}", i)).collect();
            bail!(
                "source '{}': the adapter returned data that breaks the standard format ({} problem(s)); fix the adapter and run `qb source test {}`:\n{}",
                id,
                fatal.len(),
                id,
                lines.join("\n")
            );
        }
        if !warn.is_empty() {
            tracing::warn!("source '{}': {} data-quality warning(s), first: {}", id, warn.len(), warn[0]);
        }
        Ok((batches, warn))
    }

    /// `read`, through the on-disk cache. The key covers the source entry, the adapter binary, the
    /// instrument list (new data changes it) and the request, so a hit is the same bars the adapter
    /// would return now.
    fn read_cached(&self, id: &str, entry: &SourceEntry, req: &ReadRequest) -> Result<(Vec<RecordBatch>, usize)> {
        let key = (|| -> Result<String> {
            let entry_bytes = toml::to_string(entry)?.into_bytes();
            let (exe, lead) = entry.adapter_command()?;
            let exe_stamp = ReadCache::file_stamp(&exe);
            let lead_bytes = lead.join("\u{1f}").into_bytes();
            let mut inst = Vec::new();
            for e in self.instruments(id)?.iter() {
                inst.extend_from_slice(e.symbol.as_bytes());
                inst.push(0);
                inst.extend_from_slice(e.start.as_bytes());
                inst.extend_from_slice(e.end.as_bytes());
                inst.push(1);
            }
            let req_bytes = serde_json::to_vec(req)?;
            Ok(ReadCache::key(&[b"read-v1", id.as_bytes(), &entry_bytes, &exe_stamp, &lead_bytes, &inst, &req_bytes]))
        })();
        let key = match key {
            Ok(k) => Some(k),
            Err(e) => {
                tracing::warn!("source '{}': read cache disabled for this request: {:#}", id, e);
                None
            }
        };
        if let Some(k) = &key {
            if let Some(hit) = self.reads.get(k) {
                tracing::info!("source '{}': read from disk cache", id);
                return Ok(hit);
            }
        }
        let (batches, warnings) = self.read(id, req)?;
        if let Some(k) = &key {
            if let Err(e) = self.reads.put(k, &batches, warnings.len()) {
                tracing::warn!("source '{}': could not write read cache: {:#}", id, e);
            }
        }
        Ok((batches, warnings.len()))
    }

    /// The latest bars of one instrument from an intraday source, as chart candles (`time` = UTC epoch
    /// seconds of the bar open): 1m covers the last 30 days, 5m 120, 1h a year.
    pub fn intraday_candles(&self, source_id: &str, symbol: &str) -> Result<Vec<qb_schema::OhlcvBar>> {
        use arrow_array::Array;
        use arrow_array::cast::AsArray;
        use arrow_array::types::{Float64Type, TimestampMillisecondType};
        let entry = self.registry().source(source_id)?.clone();
        check_market(symbol, &entry.market)?;
        let span_days = match entry.frequency.as_str() {
            "1m" => 30,
            "5m" => 120,
            _ => 365,
        };
        let inst = self.instruments(source_id)?;
        let last = inst
            .iter()
            .find(|e| e.symbol == symbol)
            .ok_or_else(|| anyhow!("instrument '{}' has no data in source '{}'", symbol, source_id))?
            .end
            .clone();
        let end = chrono::NaiveDate::parse_from_str(&last, "%Y-%m-%d")?;
        let start = (end - chrono::Duration::days(span_days)).format("%Y-%m-%d").to_string();
        let fields = ["open", "high", "low", "close", "volume"].iter().map(|s| s.to_string()).collect();
        let req = ReadRequest { symbols: Some(vec![symbol.to_string()]), start: Some(start), end: Some(last), fields };
        let (batches, _) = self.read(source_id, &req)?;
        let mut out = Vec::new();
        for b in &batches {
            let ts = b.column_by_name("ts").ok_or_else(|| anyhow!("no ts column"))?.as_primitive::<TimestampMillisecondType>();
            let col = |n: &str| b.column_by_name(n).map(|c| c.as_primitive::<Float64Type>().clone());
            let (o, h, l, c, v) = (col("open"), col("high"), col("low"), col("close"), col("volume"));
            let (Some(o), Some(h), Some(l), Some(c)) = (o, h, l, c) else { bail!("intraday batch lacks OHLC") };
            for i in 0..b.num_rows() {
                if c.is_null(i) || !c.value(i).is_finite() {
                    continue;
                }
                out.push(qb_schema::OhlcvBar {
                    time: (ts.value(i) / 1000).to_string(),
                    open: o.value(i),
                    high: h.value(i),
                    low: l.value(i),
                    close: c.value(i),
                    volume: v.as_ref().filter(|v| !v.is_null(i)).map(|v| v.value(i)).unwrap_or(0.0),
                    dividend: 0.0,
                });
            }
        }
        out.sort_by(|a, b| a.time.parse::<i64>().unwrap_or(0).cmp(&b.time.parse::<i64>().unwrap_or(0)));
        Ok(out)
    }

    pub fn read_cache_stats(&self) -> CacheStats {
        self.reads.stats()
    }

    pub fn clear_read_cache(&self) -> Result<CacheStats> {
        self.reads.clear()
    }

    pub fn source_info(&self, id: &str, probe: bool) -> Result<SourceInfo> {
        let entry = self.registry.read().unwrap().source(id)?.clone();
        let mut info = SourceInfo {
            id: id.to_string(),
            name: entry.name.clone(),
            market: entry.market.clone(),
            frequency: entry.frequency.clone(),
            timezone: entry.timezone.clone(),
            currency: entry.currency.clone(),
            adjustment: entry.adjustment.clone(),
            path: entry.path.clone(),
            adapter: entry.adapter.clone(),
            fields: Vec::new(),
            natural_order: None,
            memberships: Vec::new(),
            coverage: None,
            error: None,
        };
        let h = self.handle(id)?;
        let cached_desc = h.desc.lock().unwrap().clone();
        let desc = match cached_desc {
            Some(d) => Some(d),
            None if probe => match self.describe(id) {
                Ok(d) => Some(d),
                Err(e) => {
                    info.error = Some(format!("{:#}", e));
                    None
                }
            },
            None => None,
        };
        if let Some(d) = desc {
            info.fields = d.fields.clone();
            info.natural_order = Some(serde_json::to_value(d.natural_order)?.as_str().unwrap_or_default().to_string());
            info.memberships = d.memberships.clone();
        }
        let cached_inst = h.instruments.lock().unwrap().clone();
        let inst = match cached_inst {
            Some(v) => Some(v),
            None if probe && info.error.is_none() => match self.instruments(id) {
                Ok(v) => Some(v),
                Err(e) => {
                    info.error = Some(format!("{:#}", e));
                    None
                }
            },
            None => None,
        };
        if let Some(list) = inst {
            let start = list.iter().map(|e| e.start.as_str()).min().unwrap_or_default().to_string();
            let end = list.iter().map(|e| e.end.as_str()).max().unwrap_or_default().to_string();
            info.coverage = Some(Coverage { symbols: list.len(), date_range: [start, end] });
        }
        if info.error.is_none() {
            info.error = h.last_error.lock().unwrap().clone();
        }
        Ok(info)
    }

    pub fn list_instruments(&self, source_id: &str, query: Option<&str>, limit: usize) -> Result<Vec<InstrumentInfo>> {
        let list = self.instruments(source_id)?;
        let q = query.map(|s| s.to_uppercase());
        let mut out = Vec::new();
        for e in list.iter() {
            if let Some(q) = &q {
                let code = e.symbol.split_once(':').map(|x| x.1).unwrap_or(&e.symbol).to_uppercase();
                let name = e.name.clone().unwrap_or_default().to_uppercase();
                if !(code.starts_with(q.as_str()) || e.symbol.to_uppercase() == *q || name.contains(q.as_str())) {
                    continue;
                }
            }
            out.push(InstrumentInfo {
                id: e.symbol.clone(),
                source_id: source_id.to_string(),
                start: e.start.clone(),
                end: e.end.clone(),
                name: e.name.clone(),
                kind: e.kind.clone(),
            });
        }
        // Exact code matches first, then shorter codes.
        if let Some(q) = &q {
            // Exact code, then codes starting with the query (shortest first), then name matches.
            out.sort_by_key(|i| {
                let code = i.id.split_once(':').map(|x| x.1).unwrap_or(&i.id).to_uppercase();
                (code != *q, !code.starts_with(q.as_str()), code.len(), code)
            });
        }
        out.truncate(limit);
        Ok(out)
    }

    /// Build (or fetch from cache) the daily panel for source x universe x [start, end].
    /// `extra_symbols` (e.g. the benchmark) are loaded but are never members of the universe.
    pub fn panel(&self, source_id: &str, universe: &UniverseSel, start: Option<&str>, end: Option<&str>, extra_symbols: &[String]) -> Result<Arc<MarketPanel>> {
        self.panel_with(source_id, universe, start, end, extra_symbols, &[])
    }

    /// `panel`, also reading source fields beyond bars (`fields` may list bar fields too; those are ignored).
    pub fn panel_with(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
    ) -> Result<Arc<MarketPanel>> {
        let mut source_fields: Vec<String> = fields.iter().filter(|f| !crate::panel::is_bar_field(f)).cloned().collect();
        source_fields.sort();
        source_fields.dedup();
        let reg = self.registry();
        let entry = reg.source(source_id)?.clone();
        if entry.frequency != "1d" {
            bail!(
                "source '{}' is {} data; factor evaluation and backtests currently run on daily (1d) sources only",
                source_id,
                entry.frequency
            );
        }
        let mut extras: Vec<String> = extra_symbols.to_vec();
        extras.sort();
        extras.dedup();
        let key = PanelKey {
            source_id: source_id.to_string(),
            universe: match universe {
                UniverseSel::Registered(id) => id.clone(),
                UniverseSel::Symbols(list) => format!("[{}]", list.join(",")),
            },
            start: start.map(str::to_string),
            end: end.map(str::to_string),
            extra_symbols: extras.clone(),
            fields: source_fields.clone(),
        };
        if let Some(p) = self.cache.lock().unwrap().get(&key) {
            return Ok(p);
        }
        let desc = self.describe(source_id)?;
        let t0 = std::time::Instant::now();

        // Which symbols to read, and who is a member when.
        let mut membership: Option<HashMap<String, Vec<(String, Option<String>)>>> = None;
        let mut members: Option<BTreeSet<String>> = None;
        let mut all_members = false;
        let (universe_id, read_symbols): (String, Option<Vec<String>>) = match universe {
            UniverseSel::Symbols(list) => {
                for s in list {
                    check_market(s, &entry.market)?;
                }
                members = Some(list.iter().cloned().collect());
                (key.universe.clone(), Some(list.clone()))
            }
            UniverseSel::Registered(uid) => {
                let u = reg.universe(uid)?.clone();
                if u.market != entry.market {
                    bail!("universe '{}' is in market {} but source '{}' is {}", uid, u.market, source_id, entry.market);
                }
                match u.kind {
                    UniverseKind::Static => {
                        members = Some(u.symbols.iter().cloned().collect());
                        (uid.clone(), Some(u.symbols.clone()))
                    }
                    UniverseKind::Membership => {
                        let msrc = u.source.clone().unwrap_or_else(|| source_id.to_string());
                        let name = u.membership.clone().unwrap_or_else(|| uid.clone());
                        let rows = self.membership(&msrc, &name)?;
                        let mut map: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
                        for r in rows.iter() {
                            let overlaps = end.map(|e| r.start.as_str() <= e).unwrap_or(true)
                                && start.map(|s| r.end.as_deref().map(|re| re >= s).unwrap_or(true)).unwrap_or(true);
                            if overlaps {
                                map.entry(r.symbol.clone()).or_default().push((r.start.clone(), r.end.clone()));
                            }
                        }
                        if map.is_empty() {
                            bail!("universe '{}' has no members in the requested window", uid);
                        }
                        let syms: Vec<String> = map.keys().cloned().collect();
                        membership = Some(map);
                        (uid.clone(), Some(syms))
                    }
                    UniverseKind::All => {
                        let src = u.source.clone().unwrap_or_else(|| source_id.to_string());
                        if src != source_id {
                            let list = self.instruments(&src)?;
                            let syms: Vec<String> = list
                                .iter()
                                .filter(|e| end.map(|x| e.start.as_str() <= x).unwrap_or(true) && start.map(|x| e.end.as_str() >= x).unwrap_or(true))
                                .map(|e| e.symbol.clone())
                                .collect();
                            members = Some(syms.iter().cloned().collect());
                            (uid.clone(), Some(syms))
                        } else {
                            all_members = true;
                            (uid.clone(), None)
                        }
                    }
                }
            }
        };
        let read_symbols = read_symbols.map(|mut v| {
            v.extend(extras.iter().cloned());
            v.sort();
            v.dedup();
            v
        });

        let mut fields: Vec<String> = ["open", "high", "low", "close", "volume"].iter().map(|s| s.to_string()).collect();
        for opt in ["vwap", "dividend"] {
            if desc.fields.iter().any(|f| f == opt) {
                fields.push(opt.to_string());
            }
        }
        let missing: Vec<&String> = source_fields.iter().filter(|f| !desc.fields.contains(f)).collect();
        if !missing.is_empty() {
            let declared: Vec<&String> = desc.fields.iter().filter(|f| !crate::panel::is_bar_field(f)).collect();
            bail!(
                "source '{}' has no field {} (source fields: {})",
                source_id,
                missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                if declared.is_empty() { "none".to_string() } else { declared.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ") }
            );
        }
        fields.extend(source_fields.iter().cloned());
        let req = ReadRequest { symbols: read_symbols, start: start.map(str::to_string), end: end.map(str::to_string), fields };
        let (batches, warning_count) = self.read_cached(source_id, &entry, &req)?;

        let mut builder = PanelBuilder::new();
        for b in &batches {
            builder.add_batch(b)?;
        }
        let extra_set: BTreeSet<String> = extras.iter().cloned().collect();
        let panel = builder.finish(
            source_id,
            &entry.name,
            &universe_id,
            &entry.market,
            entry.adjustment != "raw",
            |sym, date| {
                if all_members {
                    return true;
                }
                if let Some(m) = &membership {
                    return m.get(sym).map(|ranges| crate::panel::in_membership(ranges, date)).unwrap_or(false);
                }
                if let Some(m) = &members {
                    return m.contains(sym);
                }
                !extra_set.contains(sym)
            },
            warning_count,
        )?;
        if panel.n_symbols() == 0 || panel.n_dates() == 0 {
            bail!("source '{}' returned no bars for universe '{}' in {:?}..{:?}", source_id, universe_id, start, end);
        }
        tracing::info!(
            "built panel {}/{}: {} dates x {} symbols in {:.0} ms",
            source_id,
            universe_id,
            panel.n_dates(),
            panel.n_symbols(),
            t0.elapsed().as_secs_f64() * 1e3
        );
        let panel = Arc::new(panel);
        self.cache.lock().unwrap().put(key, panel.clone());
        Ok(panel)
    }
}

fn check_market(symbol: &str, market: &str) -> Result<()> {
    match symbol.split_once(':') {
        Some((m, c)) if m == market && !c.is_empty() => Ok(()),
        Some((m, _)) => bail!("instrument '{}' is in market {} but the source is {}", symbol, m, market),
        None => bail!("instrument id '{}' must be a global id like '{}:{}'", symbol, market, symbol),
    }
}

/// Result of checking a registered source end to end (`qb source test`, `validate_source`).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ValidationReport {
    pub source_id: String,
    pub ok: bool,
    pub description: Option<SourceDescription>,
    pub instruments: usize,
    pub samples: Vec<SampleRead>,
    /// Problems that make the source unusable (adapter fails, wrong format).
    pub errors: Vec<String>,
    /// Data-quality findings that do not block use (e.g. high < close on a few bars).
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SampleRead {
    pub what: String,
    pub rows: usize,
    pub millis: u64,
}

impl DataManager {
    /// Describe, list instruments, read samples by symbol and by date, and check them against the standard.
    pub fn validate_source(&self, id: &str, symbols: Option<&[String]>) -> ValidationReport {
        let mut r = ValidationReport {
            source_id: id.to_string(),
            ok: false,
            description: None,
            instruments: 0,
            samples: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        // Start from a fresh process and empty caches so the check reflects the adapter as built now.
        self.handles.lock().unwrap().remove(id);
        self.cache.lock().unwrap().clear_source(id);
        let desc = match self.describe(id) {
            Ok(d) => d,
            Err(e) => {
                r.errors.push(format!("describe: {:#}", e));
                return r;
            }
        };
        for i in qb_adapter_sdk::validate::validate_description(&desc) {
            r.errors.push(i.to_string());
        }
        r.description = Some(desc.clone());
        let list = match self.instruments(id) {
            Ok(l) => l,
            Err(e) => {
                r.errors.push(format!("instruments: {:#}", e));
                return r;
            }
        };
        r.instruments = list.len();
        if list.is_empty() {
            r.errors.push("instruments: the adapter lists no instruments".into());
            return r;
        }
        let picks: Vec<String> = match symbols {
            Some(s) if !s.is_empty() => s.to_vec(),
            _ => {
                let n = list.len();
                let mut idx = vec![0, n / 2, n - 1];
                idx.dedup();
                idx.into_iter().map(|i| list[i].symbol.clone()).collect()
            }
        };
        let mut reads: Vec<(String, ReadRequest)> = picks
            .iter()
            .map(|s| (format!("{} full history", s), ReadRequest { symbols: Some(vec![s.clone()]), ..Default::default() }))
            .collect();
        if let Some(last) = list.iter().map(|e| e.end.as_str()).max() {
            if let Ok(end) = chrono::NaiveDate::parse_from_str(last, "%Y-%m-%d") {
                let start = (end - chrono::Duration::days(7)).format("%Y-%m-%d").to_string();
                reads.push((
                    format!("all instruments {}..{}", start, last),
                    ReadRequest { symbols: None, start: Some(start), end: Some(last.to_string()), fields: Vec::new() },
                ));
            }
        }
        for (what, req) in reads {
            let t = std::time::Instant::now();
            match self.read(id, &req) {
                Ok((batches, warns)) => {
                    let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
                    if rows == 0 && req.symbols.is_some() {
                        r.errors.push(format!("{}: no bars returned", what));
                    }
                    r.samples.push(SampleRead { what: what.clone(), rows, millis: t.elapsed().as_millis() as u64 });
                    for w in warns.iter().take(5) {
                        r.warnings.push(format!("{}: {}", what, w));
                    }
                    if warns.len() > 5 {
                        r.warnings.push(format!("{}: … {} more data-quality warnings", what, warns.len() - 5));
                    }
                }
                Err(e) => r.errors.push(format!("{}: {:#}", what, e)),
            }
        }
        for m in &desc.memberships {
            if let Err(e) = self.membership(id, m) {
                r.errors.push(format!("membership '{}': {:#}", m, e));
            }
        }
        r.ok = r.errors.is_empty();
        r
    }
}
