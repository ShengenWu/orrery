//! Global data registry (`registry.toml`), shared by every research project on this machine.
//!
//! ```toml
//! [sources.alpaca_us_etf_daily]
//! name = "Alpaca 美股 ETF 日线"
//! market = "US"
//! frequency = "1d"
//! timezone = "America/New_York"
//! currency = "USD"
//! adjustment = "split"
//! path = "/data/alpaca/daily_clean"   # raw data, read in place
//! adapter = "/adapters/alpaca_csv"     # `standard`, an adapter executable, or its cargo project dir
//! # any other key is passed to the adapter as `--key value` (e.g. `layout = "long"` for `standard`)
//!
//! [universes.us_etf_38]
//! market = "US"
//! type = "static"                       # static | membership | all
//! symbols = ["US:SPY", "US:QQQ"]
//!
//! [markets.US]
//! primary_source = "alpaca_us_etf_daily"
//! ```

use anyhow::{Context, Result, anyhow, bail, ensure};
use qb_adapter_sdk::SourceKind;
use qb_schema::{ExecutionConfig, MarketInfo, UniverseInfo, default_benchmark};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub const MARKETS: [&str; 4] = ["US", "CN", "HK", "CRYPTO"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    pub sources: BTreeMap<String, SourceEntry>,
    #[serde(default)]
    pub universes: BTreeMap<String, UniverseEntry>,
    #[serde(default)]
    pub markets: BTreeMap<String, MarketEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SourceEntry {
    pub name: String,
    pub market: String,
    #[serde(default)]
    pub frequency: String,
    #[serde(default, skip_serializing_if = "SourceKind::is_bars")]
    pub kind: SourceKind,
    pub timezone: String,
    pub currency: String,
    pub adjustment: String,
    pub path: String,
    pub adapter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffill_max_age: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub field_aggregations: BTreeMap<String, FieldAgg>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bars_per_year: BTreeMap<qb_schema::Timeframe, f64>,
    /// Everything else is passed to the adapter as `--key value`.
    #[serde(flatten)]
    pub adapter_args: BTreeMap<String, toml::Value>,
}

const REDACTED: &str = "<redacted>";

fn secret_key(key: &str) -> bool {
    const WORDS: &[&str] = &[
        "token", "secret", "password", "passwd", "pwd", "passphrase",
        "credential", "credentials", "apikey",
    ];
    const KEY_PREFIXES: &[&str] = &[
        "api", "secret", "access", "private", "auth", "app", "client",
        "signing", "encryption", "master",
    ];
    let mut words = Vec::new();
    for part in key.split(['_', '-', '.', ' ']).filter(|part| !part.is_empty()) {
        let mut chars = part.char_indices().peekable();
        let mut start = 0;
        let mut previous = None::<char>;
        while let Some((index, current)) = chars.next() {
            if current.is_uppercase() && previous.is_some_and(|previous| {
                previous.is_lowercase() || previous.is_numeric()
                    || (previous.is_uppercase() && chars.peek().is_some_and(|(_, next)| next.is_lowercase()))
            }) {
                words.push(part[start..index].to_lowercase());
                start = index;
            }
            previous = Some(current);
        }
        words.push(part[start..].to_lowercase());
    }
    words == ["key"]
        || words.iter().any(|word| WORDS.contains(&word.as_str()))
        || words.windows(2).any(|pair| pair[1] == "key" && KEY_PREFIXES.contains(&pair[0].as_str()))
}

fn pointer_key(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn redact_arg(key: &str, value: &mut Value, pointer: &str, root: bool, keys: &mut Vec<String>) {
    if secret_key(key) {
        *value = Value::String(REDACTED.into());
        keys.push(if root && !key.starts_with('/') { key.into() } else { pointer.into() });
    } else {
        redact_children(value, pointer, keys);
    }
}

fn redact_children(value: &mut Value, pointer: &str, keys: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                let child = format!("{pointer}/{}", pointer_key(key));
                redact_arg(key, value, &child, false, keys);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                redact_children(item, &format!("{pointer}/{index}"), keys);
            }
        }
        _ => {}
    }
}

/// Redact adapter arguments only. Top-level names are literal and nested names use JSON Pointers.
pub fn redact_source_entry(entry: &SourceEntry) -> (Value, Vec<String>) {
    let mut snapshot = serde_json::to_value(entry).expect("SourceEntry serializes to JSON");
    let mut keys = Vec::new();
    for key in entry.adapter_args.keys() {
        if let Some(value) = snapshot.get_mut(key) {
            redact_arg(key, value, &format!("/{}", pointer_key(key)), true, &mut keys);
        }
    }
    keys.sort_unstable();
    (snapshot, keys)
}

/// Restore the listed secret values while preserving every other argument from the snapshot.
/// The caller supplies only the current entry for the frozen source ID.
pub fn restore_redacted_entry(
    snapshot: &Value, current: Option<&SourceEntry>, redacted_keys: &[String],
) -> Result<(SourceEntry, Vec<String>)> {
    let mut entry: SourceEntry = serde_json::from_value(snapshot.clone())
        .map_err(|_| anyhow!("invalid frozen source configuration"))?;
    if redacted_keys.is_empty() {
        return Ok((entry, Vec::new()));
    }
    let current = current.context("the frozen source needs credentials from the current registry")?;
    let mut args = serde_json::to_value(&entry.adapter_args)?;
    let current_args = serde_json::to_value(&current.adapter_args)?;
    // The evidence may have been created under an older key classification rule.
    let mut keys = redacted_keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    for key in &keys {
        let pointer = if key.starts_with('/') { key.clone() } else { format!("/{}", pointer_key(key)) };
        let slot = args.pointer_mut(&pointer).context("invalid redacted adapter argument")?;
        ensure!(slot.as_str() == Some(REDACTED), "invalid redacted adapter argument marker");
        let value = current_args.pointer(&pointer)
            .filter(|value| value.as_str() != Some(REDACTED))
            .with_context(|| format!("missing current credential for adapter argument '{key}'"))?;
        *slot = value.clone();
    }
    entry.adapter_args = serde_json::from_value(args).map_err(|_| anyhow!("invalid restored adapter arguments"))?;
    Ok((entry, keys))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldAgg {
    Last,
    First,
    Sum,
    Mean,
    Max,
    Min,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UniverseKind {
    Static,
    Membership,
    All,
}

impl UniverseKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            UniverseKind::Static => "static",
            UniverseKind::Membership => "membership",
            UniverseKind::All => "all",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UniverseEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub market: String,
    #[serde(rename = "type")]
    pub kind: UniverseKind,
    /// `static`: the fixed list of global ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<String>,
    /// `membership` / `all`: the source that defines membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `membership`: table name served by the source's adapter (defaults to the universe id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MarketEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_benchmark: Option<String>,
}

pub fn builtin_all_id(market: &str) -> String {
    format!("{}_all", market.to_lowercase())
}

fn market_label(market: &str) -> &str {
    match market {
        "US" => "美股",
        "CN" => "A 股",
        "HK" => "港股",
        "CRYPTO" => "加密货币",
        other => other,
    }
}

/// Where the registry lives: `$QB_REGISTRY`, else `~/Library/Application Support/quant-bench/registry.toml`.
pub fn default_registry_path() -> PathBuf {
    if let Ok(p) = std::env::var("QB_REGISTRY") {
        return PathBuf::from(p);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("quant-bench")
        .join("registry.toml")
}

pub(crate) fn normalize_absolute_path(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

pub fn same_registry_path(a: &Path, b: &Path) -> bool {
    match (normalize_absolute_path(a), normalize_absolute_path(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Resolve a local data or adapter path without inspecting or running the adapter.
fn resolve_workspace_path(workspace_root: &Path, raw: &str) -> Result<String> {
    ensure!(!raw.is_empty(), "a path is required");
    let path = if raw == "~" || raw.starts_with("~/") {
        let home = dirs::home_dir().context("cannot resolve '~' without a home directory")?;
        home.join(raw.strip_prefix("~/").unwrap_or("").trim_start_matches('/'))
    } else {
        workspace_root.join(raw)
    };
    normalize_absolute_path(&path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow!("resolved path is not valid UTF-8"))
}

fn builtin_all_universe(market: &str) -> UniverseEntry {
    UniverseEntry {
        name: Some(format!("{}全市场", market_label(market))),
        market: market.into(),
        kind: UniverseKind::All,
        symbols: Vec::new(),
        source: None,
        membership: None,
    }
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self> {
        let mut reg = Self::read_layer(path)?.unwrap_or_default();
        reg.add_builtin_universes();
        reg.validate()?;
        Ok(reg)
    }

    /// Read only declared entries. References between layers are checked against the effective view.
    pub(crate) fn read_layer(path: &Path) -> Result<Option<Self>> {
        Self::read_bytes(path)?.map(|raw| Self::parse_layer(path, &raw)).transpose()
    }

    pub(crate) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
        match fs::read(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            result => result.map(Some).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    fn parse_layer(path: &Path, bytes: &[u8]) -> Result<Self> {
        let raw = std::str::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", path.display()))?;
        toml::from_str(raw).map_err(|error: toml::de::Error| {
            let line = error.span().map(|span| raw.as_bytes()[..span.start].iter().copied().filter(|&byte| byte == b'\n').count() + 1);
            match line {
                Some(line) => anyhow!("failed to parse {} at line {line}", path.display()),
                None => anyhow!("failed to parse {}", path.display()),
            }
        })
    }

    pub(crate) fn load_local(workspace_root: &Path, path: &Path) -> Result<Option<(Self, Vec<u8>)>> {
        let Some(bytes) = Self::read_bytes(path)? else { return Ok(None) };
        let mut local = Self::parse_layer(path, &bytes)?;
        for (id, source) in &mut local.sources {
            source.resolve_workspace_paths(workspace_root)
                .with_context(|| format!("source '{id}': invalid workspace-local path"))?;
        }
        Ok(Some((local, bytes)))
    }

    /// Local declarations replace whole entries. Derive built-ins after resolving the effective sources.
    pub fn merge(global: &Self, local: &Self) -> Result<Self> {
        // Callers may pass a registry from load(), which already has derived universes.
        let declared = |id: &str, universe: &UniverseEntry| {
            !Self::is_builtin_universe(id, universe) || *universe != builtin_all_universe(&universe.market)
        };
        let mut global = global.clone();
        let mut local = local.clone();
        global.universes.retain(|id, universe| declared(id, universe));
        local.universes.retain(|id, universe| declared(id, universe));
        Self::merge_declared(&global, &local)
    }

    pub(crate) fn merge_declared(global: &Self, local: &Self) -> Result<Self> {
        global.validate_entries()?;
        local.validate_entries()?;
        let mut effective = global.clone();
        effective.sources.extend(local.sources.clone());
        effective.markets.extend(local.markets.clone());
        effective.universes.extend(local.universes.clone());
        effective.add_builtin_universes();
        effective.validate_references()?;
        Ok(effective)
    }

    /// Every market with a registered source gets a 全市场 universe (`us_all`, …) without registering it:
    /// all instruments of whichever source a request reads. Never written back to registry.toml.
    pub fn add_builtin_universes(&mut self) {
        let markets: std::collections::BTreeSet<String> = self.sources.values().map(|s| s.market.clone()).collect();
        for m in markets {
            self.universes.entry(builtin_all_id(&m)).or_insert_with(|| builtin_all_universe(&m));
        }
    }

    pub fn is_builtin_universe(id: &str, u: &UniverseEntry) -> bool {
        u.kind == UniverseKind::All && u.source.is_none() && id == builtin_all_id(&u.market)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let mut stored = self.clone();
        stored.universes.retain(|id, u| !Registry::is_builtin_universe(id, u));
        stored.write_layer(path)
    }

    pub(crate) fn write_layer(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let body = toml::to_string_pretty(self)?;
        let header = "# quant-bench data registry: shared by every research project on this machine.\n\
                      # Edit by hand or with `qb source register` / `qb universe register`. See docs/06-data-model.md.\n\n";
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, format!("{}{}", header, body))?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_entries()?;
        self.validate_references()
    }

    fn validate_entries(&self) -> Result<()> {
        for (id, s) in &self.sources {
            check_id(id)?;
            if !MARKETS.contains(&s.market.as_str()) {
                bail!("source '{}': market must be one of {:?}, got '{}'", id, MARKETS, s.market);
            }
            match s.kind {
                SourceKind::Bars => {
                    ensure!(["1d", "4h", "1h", "5m", "1m"].contains(&s.frequency.as_str()),
                        "source '{id}': frequency must be 1d / 4h / 1h / 5m / 1m, got '{}'", s.frequency);
                    ensure!(s.delay.is_none() && s.ffill_max_age.is_none(),
                        "source '{id}': delay and ffill_max_age require kind = 'events'");
                }
                SourceKind::Events => {
                    ensure!(matches!(s.frequency.as_str(), "events" | ""),
                        "source '{id}': event frequency must be 'events' or omitted");
                    s.delay_ms().with_context(|| format!("source '{id}'"))?;
                    if let Some(age) = &s.ffill_max_age {
                        qb_schema::Timeframe::D1.parse_window_bars(age, &s.market)
                            .map_err(|error| anyhow!("source '{id}': invalid ffill_max_age: {error}"))?;
                    }
                }
            }
            for (timeframe, value) in &s.bars_per_year {
                if !value.is_finite() || *value <= 0.0 {
                    bail!("source '{}': bars_per_year for {timeframe} must be finite and > 0, got {value}", id);
                }
            }
            if !["raw", "split", "total_return"].contains(&s.adjustment.as_str()) {
                bail!("source '{}': adjustment must be raw / split / total_return, got '{}'", id, s.adjustment);
            }
            if !Path::new(&s.path).is_absolute() {
                bail!("source '{}': path must be absolute, got '{}'", id, s.path);
            }
        }
        for (id, u) in &self.universes {
            check_id(id)?;
            if !MARKETS.contains(&u.market.as_str()) {
                bail!("universe '{}': market must be one of {:?}, got '{}'", id, MARKETS, u.market);
            }
            match u.kind {
                UniverseKind::Static => {
                    if u.symbols.is_empty() {
                        bail!("universe '{}': type 'static' needs a non-empty 'symbols' list", id);
                    }
                    for s in &u.symbols {
                        match s.split_once(':') {
                            Some((m, c)) if m == u.market && !c.is_empty() => {}
                            _ => bail!("universe '{}': symbol '{}' must be a global id '{}:CODE'", id, s, u.market),
                        }
                    }
                }
                UniverseKind::Membership => ensure!(u.source.is_some(), "universe '{id}': type 'membership' needs 'source'"),
                UniverseKind::All => {}
            }
        }
        for m in self.markets.keys() {
            if !MARKETS.contains(&m.as_str()) {
                bail!("[markets.{}]: unknown market", m);
            }
        }
        Ok(())
    }

    fn validate_references(&self) -> Result<()> {
        for (id, u) in &self.universes {
            if let Some(src) = u.source.as_deref().filter(|_| u.kind != UniverseKind::Static) {
                let s = self.sources.get(src).ok_or_else(|| anyhow!("universe '{}': source '{}' is not registered", id, src))?;
                if s.market != u.market {
                    bail!("universe '{}' is in market {} but source '{}' is {}", id, u.market, src, s.market);
                }
            }
        }
        for (m, e) in &self.markets {
            if let Some(p) = &e.primary_source {
                let source = self.sources.get(p)
                    .with_context(|| format!("[markets.{m}]: primary_source '{p}' is not registered"))?;
                ensure!(source.kind.is_bars(), "[markets.{m}]: primary_source '{p}' must be a bars source");
            }
        }
        Ok(())
    }

    pub fn source(&self, id: &str) -> Result<&SourceEntry> {
        self.sources.get(id).ok_or_else(|| {
            anyhow!(
                "data source '{}' is not registered (registered: {})",
                id,
                if self.sources.is_empty() { "none".to_string() } else { self.sources.keys().cloned().collect::<Vec<_>>().join(", ") }
            )
        })
    }

    pub fn universe(&self, id: &str) -> Result<&UniverseEntry> {
        self.universes.get(id).ok_or_else(|| {
            anyhow!(
                "universe '{}' is not registered (registered: {})",
                id,
                if self.universes.is_empty() { "none".to_string() } else { self.universes.keys().cloned().collect::<Vec<_>>().join(", ") }
            )
        })
    }

    /// The source to use for a market when a request does not name one.
    pub fn primary_source(&self, market: &str) -> Result<String> {
        if let Some(p) = self.markets.get(market).and_then(|m| m.primary_source.clone()) {
            return Ok(p);
        }
        let candidates: Vec<&String> = self.sources.iter().filter(|(_, s)| s.kind.is_bars() && s.market == market && s.frequency == "1d").map(|(id, _)| id).collect();
        match candidates.as_slice() {
            [only] => Ok((*only).clone()),
            [] => bail!("no daily data source is registered for market {}", market),
            many => bail!(
                "market {} has several daily sources ({}); name one with source_id or set [markets.{}] primary_source",
                market,
                many.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                market
            ),
        }
    }

    pub fn benchmark(&self, market: &str) -> String {
        self.markets
            .get(market)
            .and_then(|m| m.default_benchmark.clone())
            .unwrap_or_else(|| default_benchmark(market).to_string())
    }

    pub fn universe_info(&self, id: &str, u: &UniverseEntry) -> UniverseInfo {
        UniverseInfo {
            id: id.to_string(),
            name: u.name.clone().unwrap_or_else(|| id.to_string()),
            market: u.market.clone(),
            kind: u.kind.as_str().to_string(),
            source: u.source.clone(),
            membership: match u.kind {
                UniverseKind::Membership => Some(u.membership.clone().unwrap_or_else(|| id.to_string())),
                _ => None,
            },
            symbols: u.symbols.clone(),
        }
    }

    pub fn market_infos(&self) -> Vec<MarketInfo> {
        let mut markets: Vec<String> = self.sources.values().map(|s| s.market.clone()).collect();
        markets.extend(self.universes.values().map(|u| u.market.clone()));
        markets.extend(self.markets.keys().cloned());
        markets.sort();
        markets.dedup();
        markets
            .into_iter()
            .map(|m| MarketInfo {
                primary_source: self.primary_source(&m).ok(),
                default_benchmark: self.benchmark(&m),
                execution: ExecutionConfig::preset(&m),
                market: m,
            })
            .collect()
    }
}

fn check_id(id: &str) -> Result<()> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        bail!("id '{}' may only contain letters, digits, '_' and '-'", id);
    }
    Ok(())
}

impl SourceEntry {
    pub(crate) fn delay_ms(&self) -> Result<Option<i64>> {
        self.delay.as_deref().map(|delay| {
            let invalid = || anyhow!("invalid delay '{delay}': expected a positive integer with m, h, d or w");
            let millis = match delay.as_bytes().last() {
                Some(b'm') => 60_000,
                Some(b'h') => 3_600_000,
                Some(b'd') => 86_400_000,
                Some(b'w') => 604_800_000,
                _ => return Err(invalid()),
            };
            let digits = &delay[..delay.len() - 1];
            digits.parse::<i64>().ok()
                .filter(|&value| value > 0 && digits.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|value| value.checked_mul(millis))
                .ok_or_else(invalid)
        }).transpose()
    }

    fn resolve_workspace_paths(&mut self, workspace_root: &Path) -> Result<()> {
        self.path = resolve_workspace_path(workspace_root, &self.path)?;
        if self.adapter != "standard" {
            self.adapter = resolve_workspace_path(workspace_root, &self.adapter)?;
        }
        Ok(())
    }

    /// `--key value` pairs for the adapter process: the source's own metadata plus its extra keys.
    pub fn process_args(&self) -> Vec<(String, String)> {
        let mut out = vec![
            ("market".to_string(), self.market.clone()),
            ("frequency".to_string(), self.frequency.clone()),
            ("timezone".to_string(), self.timezone.clone()),
            ("currency".to_string(), self.currency.clone()),
            ("adjustment".to_string(), self.adjustment.clone()),
        ];
        for (k, v) in &self.adapter_args {
            let val = match v {
                toml::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            out.push((k.clone(), val));
        }
        out
    }

    /// Resolve the adapter into (executable, leading args).
    pub fn adapter_command(&self) -> Result<(PathBuf, Vec<String>)> {
        if self.adapter == "standard" {
            let exe = match std::env::var("QB_BIN") {
                Ok(p) => PathBuf::from(p),
                Err(_) => std::env::current_exe()?,
            };
            return Ok((exe, vec!["adapter-standard".to_string()]));
        }
        let p = PathBuf::from(&self.adapter);
        if let Some(exe) = self.cargo_adapter_executable()? {
            if !exe.exists() {
                bail!(
                    "adapter is not built yet: run `cargo build --release` in {} (expected {})",
                    p.display(),
                    exe.display()
                );
            }
            return Ok((exe, Vec::new()));
        }
        if !p.exists() {
            bail!("adapter executable not found: {}", p.display());
        }
        Ok((p, Vec::new()))
    }

    /// Derive the release binary path without invoking Cargo or requiring a built executable.
    pub(crate) fn cargo_adapter_executable(&self) -> Result<Option<PathBuf>> {
        let dir = Path::new(&self.adapter);
        if !dir.is_dir() {
            return Ok(None);
        }
        let manifest = fs::read_to_string(dir.join("Cargo.toml"))
            .with_context(|| format!("adapter '{}' is a directory without a readable Cargo.toml", dir.display()))?;
        let parsed: toml::Value = toml::from_str(&manifest)
            .map_err(|_| anyhow!("cannot parse {}/Cargo.toml", dir.display()))?;
        let name = parsed.get("package").and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
            .filter(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)))
            .ok_or_else(|| anyhow!("{}/Cargo.toml has no valid [package] name", dir.display()))?;
        Ok(Some(dir.join("target/release").join(name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qb-registry-test-{}-{}", std::process::id(), name));
        fs::create_dir_all(&dir).unwrap();
        dir.join("registry.toml")
    }

    const ONE_SOURCE: &str = r#"
[sources.test_us]
name = "Test US"
market = "US"
frequency = "1d"
timezone = "America/New_York"
currency = "USD"
adjustment = "total_return"
path = "/tmp/qb-test-data"
adapter = "builtin:parquet"

[universes.two]
market = "US"
type = "static"
symbols = ["US:AAA", "US:BBB"]
"#;

    #[test]
    fn workspace_paths_resolve_data_and_adapter_paths() {
        let registry = temp_path("workspace-paths");
        let root = registry.parent().unwrap().canonicalize().unwrap();
        fs::create_dir(root.join("data")).unwrap();
        let prices = root.join("data/prices.csv");
        fs::write(&prices, "").unwrap();
        for (raw, expected) in [
            ("./data/prices.csv", prices),
            ("../shared/p.parquet", root.parent().unwrap().join("shared/p.parquet")),
            ("~/qb-test/../qb-never-created", dirs::home_dir().unwrap().join("qb-never-created")),
        ] {
            assert_eq!(Path::new(&resolve_workspace_path(&root, raw).unwrap()), expected);
        }
        let mut registry: Registry = toml::from_str(ONE_SOURCE).unwrap();
        let source = registry.sources.get_mut("test_us").unwrap();
        source.path = "./data/prices.csv".into();
        source.adapter = "./adapters/old/../provider".into();
        source.resolve_workspace_paths(&root).unwrap();
        assert_eq!(Path::new(&source.path), root.join("data/prices.csv"));
        assert_eq!(Path::new(&source.adapter), root.join("adapters/provider"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merge_replaces_entire_entries_and_derives_builtins_from_effective_sources() {
        let mut global: Registry = toml::from_str(ONE_SOURCE).unwrap();
        let source = global.sources.get_mut("test_us").unwrap();
        source.adapter_args.insert("layout".into(), toml::Value::String("long".into()));
        source.bars_per_year.insert(qb_schema::Timeframe::D1, 252.0);
        global.markets.insert("HK".into(), MarketEntry {
            default_benchmark: Some("HK:2800".into()),
            ..MarketEntry::default()
        });
        global.add_builtin_universes();
        let mut local: Registry = toml::from_str(ONE_SOURCE).unwrap();
        let source = local.sources.get_mut("test_us").unwrap();
        source.market = "HK".into();
        source.adapter = "standard".into();
        local.universes.clear();
        local.markets.insert("HK".into(), MarketEntry {
            primary_source: Some("test_us".into()),
            ..MarketEntry::default()
        });

        let effective = Registry::merge(&global, &local).unwrap();
        assert_eq!(effective.sources["test_us"], local.sources["test_us"]);
        assert!(effective.sources["test_us"].adapter_args.is_empty());
        assert!(effective.sources["test_us"].bars_per_year.is_empty());
        assert_eq!(effective.markets["HK"], local.markets["HK"]);
        assert_eq!(effective.universes["two"], global.universes["two"]);
        assert!(effective.universes.contains_key("hk_all"));
        assert!(!effective.universes.contains_key("us_all"));
    }

    #[test]
    fn classifies_credential_keys_by_word() {
        for key in [
            "key", "KEY", "APIKey", "apiKey", "APIKEY", "API_TOKEN", "oauthToken",
            "clientSecret", "db_password", "ssh-passphrase", "user.passwd", "proxy pwd",
            "serviceCredentials", "login_credential", "service.access_key", "private-key",
            "auth.key", "app key", "clientKey", "signing_key", "encryptionKey", "MASTER_KEY",
        ] {
            assert!(secret_key(key), "{key}");
        }
        for key in [
            "primary_key", "sort_key", "keyword", "monkey", "key_column", "primaryKey",
            "SORT_KEY", "primary-key", "sort.key", "key column", "keyCount", "monkeyType",
            "tokenizer", "passwordless", "secretary", "client/key", "access_keyed",
        ] {
            assert!(!secret_key(key), "{key}");
        }
    }

    #[test]
    fn freeze_and_restore_only_the_listed_adapter_credentials() {
        let secret = "original-test-value";
        let replacement = "replacement-test-value";
        let mut source = serde_json::from_value::<SourceEntry>(serde_json::json!({
            "name": "key-price", "market": "US", "frequency": "1d", "timezone": "UTC",
            "currency": "USD", "adjustment": "raw", "path": "/data", "adapter": "standard",
            "field_aggregations": {"new_key_price":"last"},
            "api_key": secret, "API_TOKEN": secret, "db_password": secret, "clientSecret": secret,
            "ordinary": {"client/label~.Secret": secret, "retries": 3, "endpoints": [{"oauthToken": secret}]},
            "layout": "long",
        })).unwrap();
        let (snapshot, keys) = redact_source_entry(&source);
        assert_eq!(keys, [
            "/ordinary/client~1label~0.Secret", "/ordinary/endpoints/0/oauthToken",
            "API_TOKEN", "api_key", "clientSecret", "db_password",
        ]);
        assert!(!snapshot.to_string().contains(secret));
        assert_eq!(snapshot["field_aggregations"]["new_key_price"], "last");
        assert_eq!(snapshot["name"], "key-price");
        assert!(restore_redacted_entry(&snapshot, None, &keys).is_err());

        let mut current = serde_json::to_value(&source).unwrap();
        for key in ["API_TOKEN", "api_key", "db_password", "clientSecret"] {
            current[key] = serde_json::json!(replacement);
        }
        current["ordinary"]["client/label~.Secret"] = serde_json::json!(replacement);
        current["ordinary"]["endpoints"][0]["oauthToken"] = serde_json::json!(replacement);
        current["ordinary"]["retries"] = serde_json::json!(99);
        current["path"] = serde_json::json!("/different");
        current["layout"] = serde_json::json!("different");
        current["additional_key"] = serde_json::json!("outside frozen args");
        let current: SourceEntry = serde_json::from_value(current).unwrap();
        let (restored, report) = restore_redacted_entry(&snapshot, Some(&current), &keys).unwrap();
        assert_eq!(report, keys);
        assert_eq!(restored.path, "/data");
        assert_eq!(restored.adapter_args["layout"].as_str(), Some("long"));
        assert!(!restored.adapter_args.contains_key("additional_key"));
        assert_eq!(restored.adapter_args["ordinary"]["retries"].as_integer(), Some(3));
        assert_eq!(restored.adapter_args["ordinary"]["client/label~.Secret"].as_str(), Some(replacement));
        assert_eq!(restored.adapter_args["ordinary"]["endpoints"][0]["oauthToken"].as_str(), Some(replacement));
        for key in ["API_TOKEN", "api_key", "db_password", "clientSecret"] {
            assert_eq!(restored.adapter_args[key].as_str(), Some(replacement));
        }
        source.adapter_args.remove("api_key");
        assert!(restore_redacted_entry(&snapshot, Some(&source), &keys).is_err());
    }

    #[test]
    fn builtin_all_universe_is_added_and_never_saved() {
        let path = temp_path("builtin");
        fs::write(&path, ONE_SOURCE).unwrap();
        let reg = Registry::load(&path).unwrap();
        let all = reg.universe("us_all").expect("us_all is built in");
        assert_eq!(all.kind, UniverseKind::All);
        assert!(all.source.is_none());
        assert!(reg.universe("two").is_ok());

        reg.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("us_all"), "built-in universe written to registry.toml:\n{}", raw);
        assert!(raw.contains("[universes.two]"));
        // Reload still has it.
        assert!(Registry::load(&path).unwrap().universe("us_all").is_ok());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn registry_accepts_native_four_hour_sources() {
        let path = temp_path("native-four-hour");
        fs::write(&path, ONE_SOURCE.replace("frequency = \"1d\"", "frequency = \"4h\"")).unwrap();
        let registry = Registry::load(&path).unwrap();
        assert_eq!(registry.source("test_us").unwrap().frequency, "4h");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn event_entries_validate_delay_and_cannot_be_primary() {
        let mut registry: Registry = toml::from_str(ONE_SOURCE).unwrap();
        assert!(redact_source_entry(&registry.sources["test_us"]).0.get("kind").is_none());
        let entry = registry.sources.get_mut("test_us").unwrap();
        entry.delay = Some("1d".into());
        assert!(registry.validate().unwrap_err().to_string().contains("require kind"));
        let entry = registry.sources.get_mut("test_us").unwrap();
        entry.kind = SourceKind::Events;
        entry.frequency.clear();
        for (delay, millis) in [("30m", 1_800_000), ("4h", 14_400_000), ("1d", 86_400_000), ("2w", 1_209_600_000)] {
            entry.delay = Some(delay.into());
            assert_eq!(entry.delay_ms().unwrap(), Some(millis));
        }
        for delay in ["0d", "1", "-3h", "+1d", "1 d", "9223372036854775807w"] {
            entry.delay = Some(delay.into());
            assert!(entry.delay_ms().is_err(), "{delay}");
        }
        entry.delay = Some("0d".into());
        assert!(registry.validate().is_err());
        registry.sources.get_mut("test_us").unwrap().delay = Some("1d".into());
        registry.validate().unwrap();
        registry.markets.entry("US".into()).or_default().primary_source = Some("test_us".into());
        assert!(registry.validate().unwrap_err().to_string().contains("must be a bars source"));
    }

    #[test]
    fn validation_rejects_bad_entries() {
        let path = temp_path("invalid");
        for (bad, why) in [
            (ONE_SOURCE.replace("frequency = \"1d\"", "frequency = \"1w\""), "frequency must be 1d / 4h / 1h / 5m / 1m"),
            (ONE_SOURCE.replace("path = \"/tmp/qb-test-data\"", "path = \"relative/dir\""), "absolute"),
            (ONE_SOURCE.replace("\"US:AAA\"", "\"AAA\""), "global id"),
        ] {
            fs::write(&path, &bad).unwrap();
            let err = Registry::load(&path).err().map(|e| format!("{:#}", e)).unwrap_or_default();
            assert!(err.contains(why), "expected '{}' in error, got '{}'", why, err);
        }
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
