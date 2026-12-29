//! Adapter processes, source metadata caches, and the panel cache.

use crate::dataset::{self, PinnedDatasets};
use rayon::prelude::*;
use crate::disk_cache::{CacheStats, ReadCache};
use crate::events;
use crate::hash::panel_snapshot_hash;
use crate::panel::{MarketPanel, PanelBuilder, bar_window_bound, bar_window_bounds};
use crate::registry::{Registry, SourceEntry, UniverseEntry, UniverseKind, restore_redacted_entry, same_registry_path};
use crate::resample::{IncompleteBar, NativeFrequency, discard_incomplete_bar, input_window_start, resample};
use crate::sessions::Exchange;
use crate::trust::{ExecutionOrigin, canonical_workspace_path, ensure_adapter_execution_allowed, workspace_trust_info};
use anyhow::{Context, Result, anyhow, bail, ensure};
use arrow_array::RecordBatch;
use qb_adapter_sdk::client::{AdapterProcess, AdapterProcessControl, CredentialInitError, CredentialRedactor, PreparedDescriptionProbe};
use qb_adapter_sdk::validate::{Issue, StreamValidator, validate_description};
use qb_adapter_sdk::{InstrumentEntry, MembershipRow, ReadRequest, SourceDescription, SourceKind};
use qb_schema::{
    Coverage, DatasetInfo, DatasetSnapshot, FactorSource, InstrumentInfo, MembershipRange, MembershipSource, PanelSnapshotHash,
    SourceInfo, SourceStatus, Timeframe, UniverseSnapshot, WorkspaceTrustInfo, WorkspaceTrustReason, sha256_hex,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// Issue rules that mean the adapter is broken (the read is rejected). Others are data-quality warnings.
const FATAL_RULES: [&str; 7] = ["column", "column_type", "symbol_format", "symbol_market", "order", "pushdown_symbol", "pushdown_range"];

pub const DEFAULT_INTRADAY_CHUNK_TRADING_DAYS: usize = 20;
pub const DEFAULT_INTRADAY_CHUNK_MAX_BYTES: usize = 512 * 1024 * 1024;

/// Share across all panel builds in one request so that suppression logs once.
#[derive(Default)]
pub struct DividendWarning {
    emitted: bool,
}

pub const TOTAL_RETURN_DIVIDEND_WARNING: &str = "total_return 价格已含分红，dividend 列已置零以避免重复计算";

pub fn suppresses_dividends(adjustment: &str) -> bool {
    adjustment == "total_return"
}

/// Load a builder with the source's dividend policy before resampling or deriving returns.
pub fn builder_for_source(
    source_id: &str,
    entry: &SourceEntry,
    timeframe: Timeframe,
    warning: &mut DividendWarning,
    load: impl FnOnce(&mut PanelBuilder) -> Result<()>,
) -> Result<(PanelBuilder, usize)> {
    let mut builder = PanelBuilder::for_timeframe(timeframe);
    load(&mut builder)?;
    let suppressed = if suppresses_dividends(&entry.adjustment) {
        builder.suppress_dividends()
    } else {
        0
    };
    if suppressed != 0 && !warning.emitted {
        tracing::warn!(source_id, "{TOTAL_RETURN_DIVIDEND_WARNING}");
        warning.emitted = true;
    }
    Ok((builder, suppressed))
}

struct SourceHandle {
    entry: SourceEntry,
    execution: AdapterExecution,
    redactor: CredentialRedactor,
    credential_init_failed: AtomicBool,
    process: Mutex<Option<AdapterProcess>>,
    desc: Mutex<Option<SourceDescription>>,
    instruments: Mutex<Option<Arc<Vec<InstrumentEntry>>>>,
    segment_index: Mutex<Option<(Arc<()>, Arc<crate::segments::Index>)>>,
    memberships: Mutex<HashMap<String, Arc<Vec<MembershipRow>>>>,
    last_error: Mutex<Option<String>>,
}

/// Process control independent of the worker protocol and its I/O locks.
pub trait RevocableProcess: Send + Sync {
    fn terminate(&self) -> std::io::Result<bool>;
    fn try_reap(&self) -> std::io::Result<bool>;
}

impl RevocableProcess for AdapterProcessControl {
    fn terminate(&self) -> std::io::Result<bool> {
        AdapterProcessControl::terminate(self)
    }

    fn try_reap(&self) -> std::io::Result<bool> {
        AdapterProcessControl::try_reap(self)
    }
}

/// Shared by strategies, installed and frozen sources, and registry candidates undergoing probes.
#[derive(Default)]
struct WorkspaceExecution {
    observation: u64,
    generation: u64,
    // Some(None) is a trusted workspace without a local registry.
    digest: Option<Option<String>>,
    processes: Vec<Weak<dyn RevocableProcess>>,
}

impl WorkspaceExecution {
    fn spawn<T, C: RevocableProcess + 'static>(
        &mut self, spawn: impl FnOnce() -> Result<(T, Arc<C>)>,
    ) -> Result<T> {
        self.processes.retain(|control| control.strong_count() > 0);
        let (process, control) = spawn()?;
        self.processes.push(Arc::downgrade(&control) as Weak<dyn RevocableProcess>);
        Ok(process)
    }
}

#[derive(Clone)]
pub struct WorkspaceGrant {
    workspace: Arc<Mutex<WorkspaceExecution>>,
    generation: u64,
}

impl WorkspaceGrant {
    pub fn is_active(&self) -> bool {
        self.generation == self.workspace.lock().unwrap().generation
    }

    /// Register an auxiliary process under the same generation as its parent operation.
    /// The closure may only launch the process and must leave protocol I/O to the caller.
    pub fn spawn_trusted_process<T, C: RevocableProcess + 'static>(
        &self, label: &str, spawn: impl FnOnce() -> Result<(T, Arc<C>)>,
    ) -> Result<T> {
        let mut state = self.workspace.lock().unwrap();
        if self.generation != state.generation || state.digest.is_none() {
            drop(state);
            bail!(untrusted_process(label));
        }
        state.spawn(spawn)
    }
}

fn untrusted_process(label: &str) -> SourceDisabledError {
    SourceDisabledError {
        source_id: label.into(),
        status: SourceStatus::Unavailable,
        detail: format!("workspace is untrusted; cannot launch '{label}'; review and run qb workspace trust"),
    }
}

fn stop_revoked_processes(processes: Vec<Weak<dyn RevocableProcess>>) {
    let mut processes: Vec<_> = processes.into_iter().filter_map(|control| control.upgrade()).collect();
    for control in &processes {
        if let Err(error) = control.terminate() {
            tracing::warn!(%error, "could not signal a revoked workspace process");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        processes.retain(|control| !matches!(control.try_reap(), Ok(true)));
        if processes.is_empty() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            tracing::warn!(count = processes.len(), "timed out waiting for revoked workspace processes to exit");
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

#[derive(Clone)]
struct AdapterExecution {
    origin: ExecutionOrigin,
    grant: Option<WorkspaceGrant>,
}

impl AdapterExecution {
    const GLOBAL: Self = Self { origin: ExecutionOrigin::Global, grant: None };

    fn authorize(&self, id: &str, entry: &SourceEntry) -> Result<()> {
        let trusted = entry.adapter != "standard" && self.grant.as_ref().is_some_and(WorkspaceGrant::is_active);
        ensure_adapter_execution_allowed(id, entry, self.origin, trusted)
    }

    fn revocable_grant(&self, entry: &SourceEntry) -> Option<&WorkspaceGrant> {
        self.grant.as_ref().filter(|_| {
            entry.adapter != "standard" && matches!(self.origin, ExecutionOrigin::Local { .. } | ExecutionOrigin::Frozen)
        })
    }

    fn spawn_revocable<T>(
        &self, id: &str, entry: &SourceEntry, grant: &WorkspaceGrant,
        spawn: impl FnOnce() -> Result<(T, Arc<AdapterProcessControl>)>,
    ) -> Result<T> {
        let mut workspace = grant.workspace.lock().unwrap();
        if workspace.generation != grant.generation {
            drop(workspace);
            self.authorize(id, entry)?;
            unreachable!("a revoked generation cannot become active again");
        }
        workspace.spawn(spawn)
    }
}

impl SourceHandle {
    fn new(entry: SourceEntry, execution: AdapterExecution) -> Self {
        let redactor = CredentialRedactor::new(&entry.process_parameters().1);
        Self {
            entry,
            execution,
            redactor,
            credential_init_failed: AtomicBool::new(false),
            process: Mutex::new(None),
            desc: Mutex::new(None),
            instruments: Mutex::new(None),
            segment_index: Mutex::new(None),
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
            if let Err(error) = self.execution.authorize(id, &self.entry) {
                *guard = None;
                return Err(error);
            }
            let alive = guard.as_mut().map(|p| p.is_alive()).unwrap_or(false);
            if !alive {
                let (exe, lead) = self.entry.adapter_command().with_context(|| format!("source '{}'", id))?;
                tracing::info!("starting adapter for source '{}': {}", id, exe.display());
                let (args, init) = self.entry.process_parameters();
                let mut process = if let Some(grant) = self.execution.revocable_grant(&self.entry) {
                    self.execution.spawn_revocable(id, &self.entry, grant, || {
                        AdapterProcess::spawn_revocable_with_credentials(&exe, &lead, &self.entry.path, &args, init)
                    })?
                } else {
                    self.execution.authorize(id, &self.entry)?;
                    AdapterProcess::spawn_with_credentials(&exe, &lead, &self.entry.path, &args, init)?
                };
                let initialized = process.initialize(adapter_probe_timeout());
                self.execution.authorize(id, &self.entry)?;
                self.credential_init_failed.store(initialized.is_err(), Ordering::Relaxed);
                initialized.map_err(|error| credential_init_status(id, error))?;
                *guard = Some(process);
            }
            let res = f(guard.as_mut().unwrap());
            if let Err(error) = self.execution.authorize(id, &self.entry) {
                *guard = None;
                return Err(error);
            }
            match res {
                Ok(v) => {
                    *self.last_error.lock().unwrap() = None;
                    drop(guard);
                    return Ok(v);
                }
                Err(e) => {
                    let msg = format!("{:#}", e);
                    // A protocol error leaves the pipe in an unknown state: drop the process either way.
                    let protocol_broken = msg.contains("not a protocol message") || msg.contains("exited unexpectedly")
                        || msg.contains("Broken pipe") || !guard.as_mut().map(|p| p.is_alive()).unwrap_or(false);
                    if protocol_broken {
                        *guard = None;
                    }
                    if protocol_broken && attempt < 2 {
                        tracing::warn!("adapter for '{}' failed ({}); restarting once", id, msg);
                        continue;
                    }
                    *self.last_error.lock().unwrap() = Some(msg.clone());
                    drop(guard);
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
    pub timeframe: Timeframe,
    pub universe: String,
    pub start: Option<String>,
    pub end: Option<String>,
    pub extra_symbols: Vec<String>,
    pub fields: Vec<String>,
    pub datasets: Vec<(String, String)>,
    pub event_sources: Vec<(String, String)>,
}

/// A request's event field routing. The handles retain the grant used during resolution.
#[derive(Clone, Default)]
pub struct ResolvedEvents {
    sources: BTreeMap<String, (Arc<SourceHandle>, String)>,
    fields: BTreeMap<String, ResolvedEventField>,
}

#[derive(Clone)]
struct ResolvedEventField {
    source: String,
    base: String,
    categorical: bool,
    count: bool,
}

impl ResolvedEvents {
    pub fn contains_field(&self, field: &str) -> bool {
        self.fields.contains_key(field)
    }

    pub fn is_categorical(&self, field: &str) -> bool {
        self.fields.get(field).is_some_and(|field| field.categorical && !field.count)
    }

    /// Version the event inputs pinned by field resolution without streaming events.
    pub fn versions(&self) -> Option<Vec<(&str, String)>> {
        self.sources.iter().map(|(id, (handle, _))| {
            let source = SourceVersion::read(id, handle).ok()?.digest(id);
            let local = ArtifactVersion::read(Path::new(&handle.entry.path)).ok();
            let bytes = serde_json::to_vec(&(source, local)).ok()?;
            Some((id.as_str(), sha256_hex(&bytes)))
        }).collect()
    }

    fn project(&self, fields: &[String]) -> BTreeMap<&str, events::Projection> {
        let mut projected = BTreeMap::<_, events::Projection>::new();
        for field in fields.iter().filter_map(|name| self.fields.get(name)) {
            let source = projected.entry(field.source.as_str()).or_default();
            let column = source.entry(field.base.clone()).or_insert(events::Field {
                categorical: field.categorical, value: false, count: false,
            });
            column.count |= field.count;
            column.value |= !field.count;
        }
        projected
    }

    fn check_sources<'a>(&self, layers: &RegistryLayers, ids: impl IntoIterator<Item = &'a str>) -> Result<()> {
        for id in ids {
            let (handle, _) = &self.sources[id];
            layers.check_source(id)?;
            ensure!(layers.effective.source(id)? == &handle.entry, "event source '{id}' changed during the read");
            handle.execution.authorize(id, &handle.entry)?;
        }
        Ok(())
    }
}

// Register while still holding the cache lock. Wait and compute only after
// releasing it (and any registry guard). Generation Arcs stay alive in callers.
#[derive(Clone)]
enum SharedError {
    Disabled(SourceDisabledError),
    Panel(PanelLoadError),
    Registration(crate::registry::RegistrationLookupError),
    Window(crate::panel::InvalidWindow),
    Message(String),
}

impl SharedError {
    fn from_error(error: &anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<SourceDisabledError>() {
            Self::Disabled(error.clone())
        } else if let Some(error) = error.downcast_ref::<PanelLoadError>() {
            Self::Panel(error.clone())
        } else if let Some(error) = error.downcast_ref::<crate::registry::RegistrationLookupError>() {
            Self::Registration(error.clone())
        } else if let Some(error) = error.downcast_ref::<crate::panel::InvalidWindow>() {
            Self::Window(error.clone())
        } else {
            Self::Message(format!("{error:#}"))
        }
    }

    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Disabled(error) => error.into(),
            Self::Panel(error) => error.into(),
            Self::Registration(error) => error.into(),
            Self::Window(error) => error.into(),
            Self::Message(message) => anyhow::Error::msg(message),
        }
    }
}

struct Flight<T> {
    result: Mutex<Option<Result<Arc<T>, SharedError>>>,
    ready: Condvar,
}

struct Leader<T, F: FnOnce()> {
    flight: Arc<Flight<T>>,
    retire: Option<F>,
}

impl<T, F: FnOnce()> Leader<T, F> {
    fn publish(&mut self, result: Result<Arc<T>, SharedError>) {
        if let Some(retire) = self.retire.take() {
            let mut slot = self.flight.result.lock().unwrap();
            *slot = Some(result);
            // Retire before a woken waiter can retry. Joiners never acquire
            // this result lock until they have released the cache lock.
            retire();
            drop(slot);
            self.flight.ready.notify_all();
        }
    }

    fn run(mut self, compute: impl FnOnce() -> Result<Arc<T>>) -> Result<Arc<T>> {
        let result = compute();
        self.publish(result.as_ref().map(Arc::clone).map_err(SharedError::from_error));
        result
    }
}

impl<T, F: FnOnce()> Drop for Leader<T, F> {
    fn drop(&mut self) {
        if self.retire.is_some() {
            self.publish(Err(SharedError::Message("cache computation aborted".into())));
        }
    }
}

type Flights<K, T> = HashMap<K, Arc<Flight<T>>>;

impl<T> Flight<T> {
    fn join<K: Eq + std::hash::Hash, F: FnOnce()>(
        flights: &mut Flights<K, T>, key: K, retire: F,
    ) -> Result<Leader<T, F>, Arc<Self>> {
        use std::collections::hash_map::Entry;
        match flights.entry(key) {
            Entry::Occupied(entry) => Err(entry.get().clone()),
            Entry::Vacant(entry) => {
                let flight = Arc::new(Self { result: Mutex::new(None), ready: Condvar::new() });
                entry.insert(flight.clone());
                Ok(Leader { flight, retire: Some(retire) })
            }
        }
    }

    fn wait(&self) -> Result<Arc<T>> {
        let result = self.ready.wait_while(self.result.lock().unwrap(), |r| r.is_none()).unwrap();
        result.as_ref().unwrap().clone().map_err(SharedError::into_error)
    }
}

struct PanelCache {
    flights: Flights<(usize, PanelKey), CachedPanel>,
    capacity_bytes: usize,
    used_bytes: usize,
    tick: u64,
    entries: HashMap<PanelKey, (Arc<CachedPanel>, u64)>,
}

impl PanelCache {
    fn clear(&mut self) {
        self.entries.clear();
        self.used_bytes = 0;
    }

    fn get(&mut self, k: &PanelKey) -> Option<Arc<CachedPanel>> {
        self.tick += 1;
        let t = self.tick;
        self.entries.get_mut(k).map(|(p, used)| {
            *used = t;
            p.clone()
        })
    }

    fn put(&mut self, k: PanelKey, p: Arc<CachedPanel>) {
        let size = p.approx_bytes();
        if let Some((old, _)) = self.entries.remove(&k) {
            self.used_bytes -= old.approx_bytes();
        }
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
        let keys: Vec<PanelKey> = self.entries.keys().filter(|k| {
            k.source_id == source_id || k.event_sources.iter().any(|(id, _)| id == source_id)
        }).cloned().collect();
        for k in keys {
            if let Some((p, _)) = self.entries.remove(&k) {
                self.used_bytes -= p.approx_bytes();
            }
        }
    }
}

struct CachedPanel {
    panel: Arc<MarketPanel>,
    hash: OnceLock<PanelSnapshotHash>,
    universe: Option<UniverseSnapshot>,
    datasets: Vec<DatasetSnapshot>,
    event_sources: BTreeMap<String, SourceEntry>,
    incomplete: Vec<IncompleteBar>,
    split_events: Vec<i64>,
}

impl CachedPanel {
    fn approx_bytes(&self) -> usize {
        self.panel.approx_bytes()
            + self.incomplete.capacity() * std::mem::size_of::<IncompleteBar>()
            + self.split_events.capacity() * std::mem::size_of::<i64>()
    }
}

/// An immutable panel and the cache generation in which it was acquired.
#[derive(Clone)]
pub struct FactorPanel {
    cached: Arc<CachedPanel>,
    generation: Arc<()>,
}

impl Deref for FactorPanel {
    type Target = MarketPanel;

    fn deref(&self) -> &MarketPanel {
        &self.cached.panel
    }
}

impl FactorPanel {
    pub fn snapshot_hash(&self) -> &PanelSnapshotHash {
        self.cached.hash.get_or_init(|| panel_snapshot_hash(self))
    }

    /// Count native split observations in a UTC window, excluding warmup bars.
    pub fn raw_split_count(&self, window: std::ops::Range<i64>) -> usize {
        let events = &self.cached.split_events;
        events.partition_point(|&bar| bar < window.end)
            .saturating_sub(events.partition_point(|&bar| bar < window.start))
    }

    pub fn universe_snapshot(&self) -> Option<&UniverseSnapshot> {
        self.cached.universe.as_ref()
    }

    pub fn dataset_snapshots(&self) -> &[DatasetSnapshot] {
        &self.cached.datasets
    }

    pub fn event_sources(&self) -> &BTreeMap<String, SourceEntry> {
        &self.cached.event_sources
    }

    /// Ends of a resampled bar that must be discarded when it terminates the read.
    /// Indexed on the panel's shared timeline, after merging all symbols.
    pub fn incomplete_bar_ends(&self, index: usize, has_later_bar: bool) -> Option<(i64, i64)> {
        let incomplete = &self.cached.incomplete;
        let bar = &incomplete[incomplete.binary_search_by_key(&index, |entry| entry.index).ok()?];
        discard_incomplete_bar(bar.observed_end, bar.nominal_end, has_later_bar)
            .then_some((bar.observed_end, bar.nominal_end))
    }

}

// A weak reference identifies the actual immutable build without pinning its matrices
// or letting an allocator reuse its identity while a factor entry still exists.
#[derive(Clone)]
struct PanelBuild(Weak<MarketPanel>);

impl PartialEq for PanelBuild {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PanelBuild {}

impl Hash for PanelBuild {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_ptr().hash(state);
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize)]
pub struct ArtifactVersion {
    absolute: PathBuf,
    target: PathBuf,
    modified: SystemTime,
    len: u64,
}

impl ArtifactVersion {
    pub fn read(path: &Path) -> std::io::Result<Self> {
        let absolute = std::path::absolute(path)?;
        let target = absolute.canonicalize()?;
        let metadata = target.metadata()?;
        Ok(Self { absolute, target, modified: metadata.modified()?, len: metadata.len() })
    }
}

/// Source parts shared by the legacy disk key and the persistent evaluation key.
/// The entry can contain credentials, so expose only a digest outside this module.
struct SourceVersion {
    entry: Vec<u8>,
    executable: Vec<u8>,
    leading_args: Vec<u8>,
    instruments: Vec<u8>,
    categorical_fields: Vec<u8>,
}

impl SourceVersion {
    fn read(id: &str, handle: &SourceHandle) -> Result<Self> {
        let entry = toml::to_string(&handle.entry)?.into_bytes();
        let (exe, lead) = handle.entry.adapter_command()?;
        let executable = ReadCache::file_stamp(&exe);
        let leading_args = lead.join("\u{1f}").into_bytes();
        let mut instruments = Vec::new();
        for row in handle.instruments(id)?.iter() {
            instruments.extend_from_slice(row.symbol.as_bytes());
            instruments.push(0);
            instruments.extend_from_slice(row.start.as_bytes());
            instruments.extend_from_slice(row.end.as_bytes());
            if !row.identity_evidence.is_empty() {
                instruments.extend_from_slice(&serde_json::to_vec(&row.identity_evidence)?);
            }
            instruments.push(1);
        }
        let categorical_fields = serde_json::to_vec(&handle.describe(id)?.categorical_fields)?;
        Ok(Self { entry, executable, leading_args, instruments, categorical_fields })
    }

    fn read_key(&self, id: &str, request: &ReadRequest) -> Result<String> {
        let request = serde_json::to_vec(request)?;
        Ok(ReadCache::key(&[
            b"read-v2", id.as_bytes(), &self.entry, &self.executable,
            &self.leading_args, &self.instruments, &request, &self.categorical_fields,
        ]))
    }

    fn digest(&self, id: &str) -> String {
        let mut hash = qb_schema::Sha256::new();
        for part in [
            id.as_bytes(), &self.entry, &self.executable, &self.leading_args,
            &self.instruments, &self.categorical_fields,
        ] {
            hash.update(&(part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        hash.finalize_hex()
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FactorKey {
    source_id: String,
    universe_id: String,
    timeframe: Timeframe,
    start: Option<String>,
    end: Option<String>,
    dimensions: (usize, usize),
    symbols: u64,
    build: PanelBuild,
    coarse_builds: Vec<(Timeframe, PanelBuild)>,
    // Hash the serialized FactorSource as part of the key and compare the bytes on collisions.
    source: Vec<u8>,
    artifact: Option<ArtifactVersion>,
}

impl FactorKey {
    fn new(
        panel: &FactorPanel,
        coarse: &[(Timeframe, &FactorPanel)],
        source: &FactorSource,
        artifact: Option<ArtifactVersion>,
    ) -> Result<Self> {
        let mut symbols = DefaultHasher::new();
        panel.symbols.hash(&mut symbols);
        let mut coarse_builds: Vec<_> = coarse.iter().map(|(timeframe, panel)| {
            (*timeframe, PanelBuild(Arc::downgrade(&panel.cached.panel)))
        }).collect();
        coarse_builds.sort_by_key(|(timeframe, _)| *timeframe);
        Ok(Self {
            source_id: panel.source_id.clone(),
            universe_id: panel.universe_id.clone(),
            timeframe: panel.timeframe,
            start: panel.bars.first().map(|_| panel.bar_label(0)),
            end: panel.n_dates().checked_sub(1).map(|t| panel.bar_label(t)),
            dimensions: (panel.n_dates(), panel.n_symbols()),
            symbols: symbols.finish(),
            build: PanelBuild(Arc::downgrade(&panel.cached.panel)),
            coarse_builds,
            source: serde_json::to_vec(source)?,
            artifact,
        })
    }
}

struct FactorEntry {
    matrix: Arc<Vec<f64>>,
    bytes: usize,
    used: u64,
}

struct FactorCacheState {
    revision:u64,
    flights: Flights<(Vec<usize>, FactorKey), Vec<f64>>,
    generation: Arc<()>,
    tick: u64,
    bytes: usize,
    entries: HashMap<FactorKey, FactorEntry>,
}

impl FactorCacheState {
    fn get(&mut self, key: &FactorKey) -> Option<Arc<Vec<f64>>> {
        let entry = self.entries.get_mut(key)?;
        self.tick += 1;
        entry.used = self.tick;
        Some(entry.matrix.clone())
    }
}

/// Byte-limited LRU for factor matrices, independent of the panel and disk read caches.
pub struct FactorCache {
    capacity_bytes: usize,
    state: Mutex<FactorCacheState>,
}

impl FactorCache {
    pub fn from_env() -> Self {
        let megabytes: usize = std::env::var("QB_FACTOR_CACHE_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024);
        Self::new(megabytes.saturating_mul(1 << 20))
    }

    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            capacity_bytes,
            state: Mutex::new(FactorCacheState {
                revision:0,
                flights: HashMap::new(),
                generation: Arc::new(()),
                tick: 0,
                bytes: 0,
                entries: HashMap::new(),
            }),
        }
    }

    /// Bind an in-memory panel to this cache, for callers that build their own panels.
    pub fn snapshot(&self, panel: Arc<MarketPanel>) -> FactorPanel {
        FactorPanel {
            cached: Arc::new(CachedPanel { panel, hash: OnceLock::new(), universe: None, datasets: Vec::new(), event_sources: BTreeMap::new(), incomplete: Vec::new(), split_events: Vec::new() }),
            generation: self.generation(),
        }
    }

    /// Monotonic within one cache lifetime, for auditing publication counts.
    pub fn revision(&self)->u64 {self.state.lock().unwrap().revision}

    pub fn generation(&self) -> Arc<()> {
        self.state.lock().unwrap().generation.clone()
    }

    fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.revision=state.revision.wrapping_add(1);
        state.generation = Arc::new(());
        state.entries.clear();
        state.bytes = 0;
        state.tick = 0;
    }

    pub fn get_or_compute(
        &self,
        panel: &FactorPanel,
        source: &FactorSource,
        artifact_path: Option<&Path>,
        compute: impl FnOnce() -> Result<Vec<f64>>,
    ) -> Result<Arc<Vec<f64>>> {
        self.get_or_compute_with_coarse(panel, &[], source, artifact_path, compute)
    }

    pub fn get_or_compute_with_coarse(
        &self,
        panel: &FactorPanel,
        coarse: &[(Timeframe, &FactorPanel)],
        source: &FactorSource,
        artifact_path: Option<&Path>,
        compute: impl FnOnce() -> Result<Vec<f64>>,
    ) -> Result<Arc<Vec<f64>>> {
        let artifact = match artifact_path.map(ArtifactVersion::read).transpose() {
            Ok(version) => version,
            // Let the normal factor reader report any errors for unstatable artifacts.
            Err(_) => return Ok(Arc::new(compute()?)),
        };
        let key = FactorKey::new(panel, coarse, source, artifact)?;
        let current = |generation: &Arc<()>| {
            Arc::ptr_eq(&panel.generation, generation)
                && coarse.iter().all(|(_, p)| Arc::ptr_eq(&p.generation, generation))
        };
        let generations = std::iter::once(panel).chain(coarse.iter().map(|(_, p)| *p))
            .map(|p| Arc::as_ptr(&p.generation) as usize).collect();
        let id = (generations, key.clone());
        let flight = {
            let mut state = self.state.lock().unwrap();
            if current(&state.generation) && let Some(matrix) = state.get(&key) {
                return Ok(matrix);
            }
            Flight::join(&mut state.flights, id.clone(), || {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).flights.remove(&id);
            })
        };
        let leader = match flight {
            Ok(leader) => leader,
            Err(flight) => return flight.wait(),
        };
        leader.run(|| {
            let matrix = Arc::new(compute()?);
            let bytes = matrix.capacity() * size_of::<f64>();
            if bytes == 0 || bytes > self.capacity_bytes {
                return Ok(matrix);
            }
            if let Some(path) = artifact_path {
                if ArtifactVersion::read(path).ok() != key.artifact {
                    return Ok(matrix);
                }
            }
            let mut state = self.state.lock().unwrap();
            if !current(&state.generation) {
                return Ok(matrix);
            }
            if let Some(existing) = state.get(&key) {
                return Ok(existing);
            }
            let mut released = 0;
            state.entries.retain(|key, entry| {
                let live = key.build.0.strong_count() != 0
                    && key.coarse_builds.iter().all(|(_, build)| build.0.strong_count() != 0);
                if !live {
                    released += entry.bytes;
                }
                live
            });
            state.bytes -= released;
            while state.bytes > self.capacity_bytes - bytes {
                let oldest = state.entries.iter().min_by_key(|(_, entry)| entry.used).unwrap().0.clone();
                state.bytes -= state.entries.remove(&oldest).unwrap().bytes;
            }
            state.tick += 1;
            let used = state.tick;
            state.entries.insert(key, FactorEntry { matrix: matrix.clone(), bytes, used });
            state.bytes += bytes;
            Ok(matrix)
        })
    }
}

/// Which instruments a panel covers.
#[derive(Debug, Clone)]
pub enum UniverseSel {
    /// A registered universe.
    Registered(String),
    /// An ad-hoc list of global ids (e.g. one symbol for a chart).
    Symbols(Vec<String>),
    /// Frozen member intervals or symbols from evidence, with the original universe routing.
    Frozen {
        snapshot: Arc<UniverseSnapshot>,
        auxiliary_symbols: Arc<BTreeMap<Timeframe, Vec<String>>>,
    },
}

/// Entry point for all data access in the engine.
pub struct DataManager {
    registry_path: PathBuf,
    workspace_root: Option<PathBuf>,
    local_registry_path: Option<PathBuf>,
    workspace_execution: Arc<Mutex<WorkspaceExecution>>,
    reload_lock: Mutex<()>,
    datasets_dir: Option<PathBuf>,
    registry: RwLock<RegistryLayers>,
    handles: Mutex<HashMap<String, Arc<SourceHandle>>>,
    read_publish: RwLock<()>,
    // ReadCache uses the same temporary filename for concurrent writes of one key.
    read_put: Mutex<()>,
    cache: Mutex<PanelCache>,
    factors: FactorCache,
    reads: ReadCache,
    fresh_reads: bool,
    legacy_segments: bool,
    frozen_segments: Option<(String,crate::segments::Index)>,
    intraday_chunk_trading_days: AtomicUsize,
    intraday_chunk_max_bytes: AtomicUsize,
    #[cfg(test)]
    read_io_hook: Option<Box<dyn Fn(ReadIo) + Send + Sync>>,
}

#[derive(Clone, Default)]
struct RegistryLayers {
    generation: u64,
    global: Registry,
    local: Option<Registry>,
    trust: Option<WorkspaceTrustInfo>,
    grant: Option<WorkspaceGrant>,
    frozen_execution: BTreeMap<String, AdapterExecution>,
    effective: Registry,
    dataset_fields: Arc<DatasetFields>,
    health: BTreeMap<String, SourceHealth>,
}

impl RegistryLayers {
    fn new(global: Registry, local: Option<Registry>) -> Result<Self> {
        let empty = Registry::default();
        let effective = Registry::merge_declared(&global, local.as_ref().unwrap_or(&empty))?;
        let health = pending_event_health(&effective);
        Ok(Self { global, local, effective, health, ..Self::default() })
    }

    fn source_is_local(&self, id: &str) -> bool {
        self.local.as_ref().is_some_and(|local| local.sources.contains_key(id))
    }

    fn execution(&self, id: &str) -> AdapterExecution {
        if let Some(execution) = self.frozen_execution.get(id) {
            execution.clone()
        } else if self.source_is_local(id) {
            AdapterExecution {
                origin: ExecutionOrigin::Local { shadowed: self.global.sources.contains_key(id) },
                grant: self.grant.clone(),
            }
        } else {
            AdapterExecution::GLOBAL
        }
    }

    fn frozen_execution(&self, id: &str, entry: &SourceEntry) -> AdapterExecution {
        if self.trust.is_none() || self.global.sources.get(id) == Some(entry) {
            AdapterExecution::GLOBAL
        } else {
            AdapterExecution { origin: ExecutionOrigin::Frozen, grant: self.grant.clone() }
        }
    }

    fn check_source(&self, id: &str) -> Result<()> {
        let entry = self.effective.source(id)?;
        self.execution(id).authorize(id, entry)?;
        if let Some(health) = self.health.get(id) {
            health.check(id)?;
        }
        Ok(())
    }

    fn check_panel_sources(&self, id: &str, entry: &SourceEntry, universe: Option<&str>) -> Result<()> {
        self.check_source(id)?;
        ensure!(self.effective.source(id)? == entry, "source '{id}' changed during the read");
        if let Some(universe) = universe {
            let universe = self.effective.universe(universe)?;
            if let Some(dependency) = universe.source.as_deref().filter(|_| universe.kind != UniverseKind::Static) {
                self.check_source(dependency)?;
            }
        }
        for frozen_id in self.frozen_execution.keys().filter(|frozen_id| frozen_id.as_str() != id) {
            self.check_source(frozen_id)?;
        }
        Ok(())
    }

    fn same_source(&self, other: &Self, id: &str) -> bool {
        self.effective.sources.get(id) == other.effective.sources.get(id)
            && self.source_is_local(id) == other.source_is_local(id)
            && (!self.source_is_local(id) || self.effective.sources[id].adapter == "standard"
                || (self.global.sources.contains_key(id) == other.global.sources.contains_key(id)
                    && match (&self.grant, &other.grant) {
                        (Some(left), Some(right)) => left.generation == right.generation && Arc::ptr_eq(&left.workspace, &right.workspace),
                        (None, None) => true,
                        _ => false,
                    }))
    }

    /// A reload whose authorized custom probe was interrupted cannot retry it with a new grant.
    fn check_reload_grant(&self) -> Result<()> {
        if self.grant.as_ref().is_some_and(|grant| !grant.is_active())
            && let Some((id, entry)) = self.local.iter().flat_map(|local| &local.sources)
                .find(|(_, entry)| entry.adapter != "standard")
        {
            self.execution(id).authorize(id, entry)?;
        }
        Ok(())
    }
}

type DatasetFields = BTreeMap<String, BTreeSet<String>>;

#[derive(Clone, Default)]
struct SourceHealth {
    status: SourceStatus,
    detail: Option<String>,
    conflicting_fields: Vec<String>,
    description: Option<Arc<SourceDescription>>,
    retry: Option<Arc<OnceLock<SourceHealth>>>,
}

impl SourceHealth {
    fn pending() -> Self {
        Self { retry: Some(Arc::new(OnceLock::new())), ..Self::default() }
    }
    fn untrusted(error: SourceDisabledError) -> Self {
        Self { status: SourceStatus::Unavailable, detail: Some(error.detail), ..Self::default() }
    }

    fn unavailable(id: &str, error: anyhow::Error, retryable: bool) -> Self {
        let reason = format!("{error:#}").split_whitespace().collect::<Vec<_>>().join(" ");
        Self {
            status: SourceStatus::Unavailable,
            detail: Some(format!("无法探测数据源「{id}」（{reason}），请检查适配器路径或配置后重载注册表。")),
            retry: retryable.then(|| Arc::new(OnceLock::new())),
            ..Self::default()
        }
    }

    fn probe(id: &str, entry: &SourceEntry, execution: &AdapterExecution, fields: &DatasetFields, first_probe: bool) -> Self {
        let description = match probe_description(id, entry, execution) {
            Ok(description) => description,
            Err(error) => return match error.downcast::<SourceDisabledError>() {
                Ok(disabled) => Self::untrusted(disabled),
                Err(error) => Self::unavailable(id, error, first_probe),
            },
        };
        Self::from_description(id, description, matches!(execution.origin, ExecutionOrigin::Local { .. }), fields)
    }

    fn from_description(id: &str, description: SourceDescription, local: bool, fields: &DatasetFields) -> Self {
        let description = Arc::new(description);
        let conflicting: BTreeMap<_, _> = events::declared_fields(&description)
            .filter_map(|field| fields.get(&field).map(|owners| (field, owners)))
            .collect();
        if conflicting.is_empty() {
            return Self { description: Some(description), ..Self::default() };
        }
        let origin = if local { "工作区本地 registry.toml" } else { "全局注册表" };
        let conflicts = conflicting.iter().map(|(field, owners)| {
            format!("{field}（Dataset {}）", owners.iter().cloned().collect::<Vec<_>>().join("、"))
        }).collect::<Vec<_>>().join("、");
        Self {
            status: SourceStatus::Conflict,
            detail: Some(format!(
                "{origin}中的数据源「{id}」存在字段冲突：{conflicts}，请重命名或移除该源，或在本工作区移除对应 Dataset。"
            )),
            conflicting_fields: conflicting.into_keys().collect(),
            description: Some(description),
            retry: None,
        }
    }

    fn check(&self, id: &str) -> Result<()> {
        if let Some(detail) = &self.detail {
            bail!(SourceDisabledError { source_id: id.into(), status: self.status, detail: detail.clone() });
        }
        Ok(())
    }
}

fn pending_event_health(registry: &Registry) -> BTreeMap<String, SourceHealth> {
    registry.sources.iter().filter(|(_, entry)| entry.kind == SourceKind::Events)
        .map(|(id, _)| (id.clone(), SourceHealth::pending())).collect()
}

#[derive(Debug, Clone)]
pub enum PanelLoadError {
    TimeframeRequired { source_id: String, frequency: String },
    FinerTimeframe { source_id: String, timeframe: Timeframe, frequency: String },
    EmptyUniverse { universe_id: String },
    NoBars { source_id: String, universe_id: String, start: Option<String>, end: Option<String> },
    MissingField { source_id: String, field: String, numeric: String, categorical: String },
}

impl std::fmt::Display for PanelLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimeframeRequired { source_id, frequency } =>
                write!(f, "source '{source_id}' is {frequency} data: explicitly specify timeframe as 4h, 1d, or 1w"),
            Self::FinerTimeframe { source_id, timeframe, frequency } =>
                write!(f, "requested timeframe {timeframe} is finer than source '{source_id}' frequency {frequency}"),
            Self::EmptyUniverse { universe_id } =>
                write!(f, "universe '{universe_id}' has no members in the requested window"),
            Self::NoBars { source_id, universe_id, start, end } =>
                write!(f, "source '{source_id}' returned no bars for universe '{universe_id}' in {start:?}..{end:?}"),
            Self::MissingField { source_id, field, numeric, categorical } =>
                write!(f, "source '{source_id}' has no field {field} (numeric fields: {numeric}; categorical fields: {categorical})"),
        }
    }
}

impl std::error::Error for PanelLoadError {}

#[derive(Debug, Clone)]
pub struct SourceDisabledError {
    pub source_id: String,
    pub status: SourceStatus,
    pub detail: String,
}

impl std::fmt::Display for SourceDisabledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for SourceDisabledError {}

fn adapter_probe_timeout() -> Duration {
    Duration::from_millis(std::env::var("QB_ADAPTER_PROBE_TIMEOUT_MS").ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&millis| millis > 0)
        .unwrap_or(5_000))
}

fn credential_init_status(id: &str, error: anyhow::Error) -> anyhow::Error {
    if error.is::<CredentialInitError>() {
        SourceDisabledError {
            source_id: id.into(),
            status: SourceStatus::Unavailable,
            detail: error.to_string(),
        }.into()
    } else {
        error
    }
}

fn probe_description(id: &str, entry: &SourceEntry, execution: &AdapterExecution) -> Result<SourceDescription> {
    execution.authorize(id, entry)?;
    let (exe, args) = entry.adapter_command().with_context(|| format!("source '{id}'"))?;
    let (extra, init) = entry.process_parameters();
    let redactor = CredentialRedactor::new(&init);
    let prepared = PreparedDescriptionProbe::new(&exe, &args, &entry.path, &extra)?.with_credentials(init);
    let mut probe = if let Some(grant) = execution.revocable_grant(entry) {
        execution.spawn_revocable(id, entry, grant, || prepared.spawn())?
    } else {
        prepared.spawn()?.0
    };
    let result = probe.describe(adapter_probe_timeout());
    execution.authorize(id, entry)?;
    let description = result.map_err(|error| credential_init_status(id, error))?;
    validate_declared_description(id, entry, &description)
        .map_err(|error| anyhow!("{}", redactor.clean(error.to_string().as_bytes())))?;
    Ok(description)
}

fn describe_sources<T: Send, U: Send>(
    sources: impl Iterator<Item = (String, T)>,
    describe: impl Fn(&str, T) -> U + Sync,
) -> BTreeMap<String, U> {
    std::thread::scope(|scope| {
        sources.map(|(id, input)| {
            let describe = &describe;
            scope.spawn(move || (describe(&id, input), id))
        }).collect::<Vec<_>>().into_iter().map(|task| {
            let (description, id) = task.join().unwrap();
            (id, description)
        }).collect()
    })
}

const REGISTRY_ATTEMPTS: usize = 3;

fn same_declared_registry(left: &Registry, right: &Registry) -> bool {
    left.sources == right.sources && left.universes == right.universes && left.markets == right.markets
}

pub struct SourceRegistration {
    pub report: ValidationReport,
    pub warnings: Vec<String>,
    pub skipped: bool,
}

struct PendingSourceRegistration<'a> {
    id: &'a str,
    entry: &'a SourceEntry,
    primary: bool,
    force: bool,
    execution: AdapterExecution,
    report: Option<ValidationReport>,
    skipped: bool,
}

impl PendingSourceRegistration<'_> {
    fn sample(&mut self, candidate: &RegistryLayers) {
        self.sample_with_health(candidate.health.get(self.id).filter(|_| !candidate.source_is_local(self.id)));
    }

    fn sample_with_health(&mut self, health: Option<&SourceHealth>) {
        if self.report.is_some() {
            return;
        }
        let handle = health.map_or(Ok(()), |health| health.check(self.id))
            .map(|()| Arc::new(SourceHandle::new(self.entry.clone(), self.execution.clone())));
        self.report = Some(validation_report(self.id, handle, None));
    }

    fn skip(&mut self) {
        let report = self.report.get_or_insert_with(|| ValidationReport::new(self.id));
        report.ok = false;
        report.errors.push("登记跳过：同 ID 已被并发修改".into());
        self.skipped = true;
    }
}

fn reject_source_conflict(id: &str, fields: &DatasetFields, health: Option<&SourceHealth>) -> Result<()> {
    if let Some(health) = health.filter(|health| health.status == SourceStatus::Conflict) {
        let field = &health.conflicting_fields[0];
        let dataset = fields[field].iter().next().unwrap();
        bail!("dataset field '{field}' from dataset '{dataset}' is already declared by source '{id}'");
    }
    Ok(())
}

fn apply_registry_changes<T: Clone + PartialEq>(
    kind: &str,
    base: &BTreeMap<String, T>,
    requested: &BTreeMap<String, T>,
    current: &mut BTreeMap<String, T>,
) -> Result<()> {
    for id in base.keys().chain(requested.keys().filter(|id| !base.contains_key(*id))) {
        let old = base.get(id);
        let new = requested.get(id);
        if old == new {
            continue;
        }
        ensure!(
            current.get(id) == old,
            "{kind} '{id}' changed concurrently while updating the registry; retry the operation"
        );
        match new {
            Some(value) => { current.insert(id.clone(), value.clone()); }
            None => { current.remove(id); }
        }
    }
    Ok(())
}

fn shadowed_changes<T: PartialEq>(
    kind: &str,
    old: &BTreeMap<String, T>,
    next: &BTreeMap<String, T>,
    local: &BTreeMap<String, T>,
) -> impl Iterator<Item = String> {
    local.keys().filter(|id| old.get(*id) != next.get(*id)).map(move |id| {
        format!("{kind} '{id}' is shadowed by workspace-local registry.toml; this global change does not take effect in the current workspace")
    })
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadIo {
    Put,
    Clear,
}

impl DataManager {
    pub fn open(registry_path: &Path) -> Result<Self> {
        let global = Registry::read_layer(registry_path)?.unwrap_or_default();
        let layers = RegistryLayers::new(global, None)?;
        Ok(Self::with_registry(layers, registry_path.to_path_buf(), false))
    }

    /// Open both files together so either layer may refer to sources in the other.
    pub fn open_for_workspace(registry_path: &Path, workspace_root: &Path, datasets_dir: PathBuf) -> Result<Self> {
        let mut data = Self::with_registry(RegistryLayers::default(), registry_path.to_path_buf(), false);
        data.datasets_dir = Some(datasets_dir);
        data.with_local_registry(workspace_root)
    }

    pub fn with_local_registry(mut self, workspace_root: &Path) -> Result<Self> {
        let root = canonical_workspace_path(workspace_root)?;
        self.local_registry_path = Some(root.join("registry.toml"));
        self.workspace_root = Some(root);
        self.reload()?;
        Ok(self)
    }

    /// A request-local adapter and panel cache, initialized entirely from frozen definitions.
    pub fn uses_legacy_segments(&self) -> bool { self.legacy_segments }

    pub fn freeze_segments(&mut self,id:&str,index:crate::segments::Index)->Result<()> {
        ensure!(self.fresh_reads,"segment bindings require a frozen source");
        self.frozen_segments=Some((id.into(),index));
        Ok(())
    }

    pub fn use_legacy_segments(&mut self) {
        self.legacy_segments = true;
    }

    pub fn from_snapshot(
        &self, source_id: &str, source: SourceEntry, universe_id: &str, universe: UniverseEntry,
        auxiliary: Option<(String, SourceEntry)>,
    ) -> Result<Self> {
        self.from_snapshot_with_events(source_id, source, universe_id, universe, auxiliary, BTreeMap::new())
    }

    pub fn from_snapshot_with_events(
        &self, source_id: &str, source: SourceEntry, universe_id: &str, universe: UniverseEntry,
        auxiliary: Option<(String, SourceEntry)>, event_sources: BTreeMap<String, SourceEntry>,
    ) -> Result<Self> {
        let current = self.registry.read().unwrap();
        let mut sources = BTreeMap::from([(source_id.to_owned(), source)]);
        if let Some((id, entry)) = auxiliary {
            ensure!(id != source_id && universe.source.as_deref() == Some(id.as_str()), "invalid frozen Universe source");
            sources.insert(id, entry);
        }
        for (id, entry) in event_sources {
            ensure!(id != source_id && entry.kind == SourceKind::Events, "invalid frozen event source '{id}'");
            if let Some(other) = sources.insert(id.clone(), entry.clone()) {
                ensure!(other == entry, "inconsistent frozen source '{id}'");
            }
        }
        let mut frozen_execution = BTreeMap::new();
        for (id, entry) in &sources {
            let execution = current.frozen_execution(id, entry);
            execution.authorize(id, entry)?;
            frozen_execution.insert(id.clone(), execution);
        }
        let registry = Registry {
            sources,
            universes: [(universe_id.to_owned(), universe)].into(),
            ..Registry::default()
        };
        let layers = RegistryLayers {
            health: pending_event_health(&registry), effective: registry, frozen_execution, ..RegistryLayers::default()
        };
        let mut data = Self::with_registry(layers, PathBuf::new(), true);
        data.datasets_dir = self.datasets_dir.clone();
        data.set_intraday_chunk_trading_days(self.intraday_chunk_trading_days());
        data.set_intraday_chunk_max_bytes(self.intraday_chunk_max_bytes());
        Ok(data)
    }

    /// Restore credentials for a frozen entry, allowing an exact global match even when locally shadowed.
    pub fn restore_frozen_source(
        &self, id: &str, snapshot: &serde_json::Value, keys: &[String],
    ) -> Result<(SourceEntry, Vec<String>)> {
        let layers = self.registry.read().unwrap();
        if !keys.is_empty()
            && layers.trust.is_some()
            && !layers.grant.as_ref().is_some_and(|grant| grant.is_active())
            && let Some(global) = layers.global.sources.get(id)
            && let Ok(restored) = restore_redacted_entry(snapshot, Some(global), keys)
            && &restored.0 == global
        {
            return Ok(restored);
        }
        let restored = restore_redacted_entry(snapshot, layers.effective.sources.get(id), keys);
        if restored.is_err() && let Ok(entry) = serde_json::from_value::<SourceEntry>(snapshot.clone()) {
            layers.frozen_execution(id, &entry).authorize(id, &entry)?;
        }
        restored
    }

    fn with_registry(registry: RegistryLayers, registry_path: PathBuf, fresh_reads: bool) -> Self {
        let cap_mb: usize = std::env::var("QB_PANEL_CACHE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(4096);
        Self {
            registry_path,
            workspace_root: None,
            local_registry_path: None,
            workspace_execution: Arc::new(Mutex::new(WorkspaceExecution::default())),
            reload_lock: Mutex::new(()),
            datasets_dir: None,
            registry: RwLock::new(registry),
            handles: Mutex::new(HashMap::new()),
            read_publish: RwLock::new(()),
            read_put: Mutex::new(()),
            cache: Mutex::new(PanelCache { flights: HashMap::new(), capacity_bytes: cap_mb << 20, used_bytes: 0, tick: 0, entries: HashMap::new() }),
            factors: FactorCache::from_env(),
            reads: ReadCache::open(),
            fresh_reads,
            legacy_segments: false, frozen_segments:None,
            intraday_chunk_trading_days: AtomicUsize::new(DEFAULT_INTRADAY_CHUNK_TRADING_DAYS),
            intraday_chunk_max_bytes: AtomicUsize::new(DEFAULT_INTRADAY_CHUNK_MAX_BYTES),
            #[cfg(test)]
            read_io_hook: None,
        }
    }

    pub fn with_datasets_dir(mut self, dir: PathBuf) -> Result<Self> {
        self.datasets_dir = Some(dir);
        self.reload()?;
        Ok(self)
    }

    pub(crate) fn datasets_dir(&self) -> Option<&Path> {
        self.datasets_dir.as_deref()
    }

    pub fn pin_datasets(&self, fields: &[&String], frozen: &[DatasetSnapshot]) -> Result<PinnedDatasets> {
        dataset::pin(self.datasets_dir(), fields, frozen)
    }

    pub fn list_datasets(&self) -> Result<Vec<DatasetInfo>> {
        match self.datasets_dir() {
            Some(dir) => dataset::list(dir),
            None => Ok(Vec::new()),
        }
    }

    pub fn get_dataset(&self, id: &str) -> Result<Option<DatasetInfo>> {
        dataset::get(self.datasets_dir(), id)
    }

    pub fn dataset_field_owner(&self, field: &str) -> Option<DatasetInfo> {
        match self.list_datasets() {
            Ok(datasets) => datasets.into_iter().find(|info| info.fields.iter().any(|name| name == field)),
            Err(error) => {
                tracing::warn!(field, %error, "could not look up dataset field owner");
                None
            }
        }
    }

    pub fn dataset_field_names(&self) -> Result<BTreeSet<String>> {
        Ok(self.list_datasets()?.into_iter().flat_map(|info| info.fields).collect())
    }

    pub fn is_known_categorical_field(&self, source_id: &str, field: &str) -> Result<bool> {
        let desc = self.describe(source_id)?;
        if desc.categorical_fields.iter().any(|name| name == field) {
            return Ok(true);
        }
        if desc.fields.iter().any(|name| name == field) || crate::panel::is_bar_field(field) {
            return Ok(false);
        }
        if self.dataset_field_names()?.contains(field) {
            return Ok(true);
        }
        let field = field.to_owned();
        Ok(self.resolve_event_fields(source_id, [&field])?.is_categorical(&field))
    }

    /// Resolve only names left over after the caller has considered the Dataset catalog.
    pub fn resolve_event_fields<'a>(
        &self, source_id: &str, fields: impl IntoIterator<Item = &'a String>,
    ) -> Result<ResolvedEvents> {
        let mut resolved = ResolvedEvents::default();
        let mut unknown: BTreeSet<_> = fields.into_iter().filter(|field| !crate::panel::is_bar_field(field)).collect();
        if unknown.is_empty() {
            return Ok(resolved);
        }
        let candidates: Vec<_> = self.registry.read().unwrap().effective.sources.iter()
            .filter(|(_, entry)| entry.kind == SourceKind::Events)
            .map(|(id, _)| (id.clone(), ())).collect();
        if candidates.is_empty() {
            return Ok(resolved);
        }
        let primary = self.describe(source_id)?;
        unknown.retain(|field| !primary.fields.contains(field) && !primary.categorical_fields.contains(field));
        if unknown.is_empty() {
            return Ok(resolved);
        }
        let descriptions = describe_sources(candidates.into_iter(), |id, ()| {
            let active = self.require_active_source(id);
            let layers = self.registry.read().unwrap();
            let entry = layers.effective.source(id)?;
            ensure!(entry.kind == SourceKind::Events, "source '{id}' changed while resolving event fields");
            layers.execution(id).authorize(id, entry)?;
            let health = layers.health.get(id).context("event source must be probed before resolution")?;
            let desc = health.description.clone().ok_or_else(|| {
                active.err().unwrap_or_else(|| anyhow!("source '{id}' changed while resolving event fields"))
            })?;
            anyhow::Ok((desc, self.active_handle(id, &layers)))
        });
        let mut owners = BTreeMap::new();
        for (id, result) in descriptions {
            let Ok((desc, handle)) = result else { continue };
            let matching: Vec<_> = unknown.iter().filter_map(|field| {
                events::column(&desc, field).map(|column| (*field, column))
            }).collect();
            for (field, _) in &matching {
                if let Some(other) = owners.insert(field.as_str(), id.clone()) {
                    bail!("event field '{field}' is declared by sources '{other}' and '{id}'");
                }
            }
            if matching.is_empty() || desc.market != primary.market {
                continue;
            }
            let handle = handle?;
            let sha = sha256_hex(&serde_json::to_vec(&handle.entry)?);
            for (field, (base, categorical, count)) in matching {
                resolved.fields.insert(field.clone(), ResolvedEventField {
                    source: id.clone(), base: base.to_owned(), categorical, count,
                });
            }
            resolved.sources.insert(id, (handle, sha));
        }
        Ok(resolved)
    }

    pub fn registry_path(&self) -> &Path {
        &self.registry_path
    }

    pub fn registry(&self) -> Registry {
        self.registry.read().unwrap().effective.clone()
    }

    pub fn global_registry(&self) -> Registry {
        self.registry.read().unwrap().global.clone()
    }

    pub fn local_registry(&self) -> Option<Registry> {
        self.registry.read().unwrap().local.clone()
    }

    pub fn is_source_shadowed(&self, id: &str) -> bool {
        self.registry.read().unwrap().source_is_local(id)
    }

    pub fn is_universe_shadowed(&self, id: &str) -> bool {
        self.registry.read().unwrap().local.as_ref().is_some_and(|local| local.universes.contains_key(id))
    }

    pub fn is_market_shadowed(&self, id: &str) -> bool {
        self.registry.read().unwrap().local.as_ref().is_some_and(|local| local.markets.contains_key(id))
    }

    pub fn local_registry_path(&self) -> Option<&Path> {
        self.local_registry_path.as_deref().filter(|path| !same_registry_path(path, &self.registry_path))
    }

    pub fn is_workspace_trusted(&self) -> bool {
        self.registry.read().unwrap().grant.as_ref().is_some_and(|grant| grant.is_active())
    }

    /// Launch and register a process atomically with respect to trust revocation.
    /// The caller must retain the control and perform protocol I/O after this returns.
    pub fn spawn_trusted_process<T, C: RevocableProcess + 'static>(
        &self, label: &str, spawn: impl FnOnce() -> Result<(T, Arc<C>)>,
    ) -> Result<(T, WorkspaceGrant)> {
        let mut state = self.workspace_execution.lock().unwrap();
        if state.digest.is_none() {
            drop(state);
            bail!(untrusted_process(label));
        }
        let process = state.spawn(spawn)?;
        let grant = WorkspaceGrant { workspace: self.workspace_execution.clone(), generation: state.generation };
        drop(state);
        Ok((process, grant))
    }

    pub fn require_trusted_workspace(&self) -> Result<()> {
        ensure!(self.is_workspace_trusted(), "workspace is untrusted; review and run qb workspace trust");
        Ok(())
    }

    pub fn workspace_trust_info(&self) -> Option<WorkspaceTrustInfo> {
        let layers = self.registry.read().unwrap();
        let mut info = layers.trust.clone()?;
        if layers.grant.as_ref().is_some_and(|grant| !grant.is_active()) {
            info.trusted = false;
            info.reason = Some(WorkspaceTrustReason::RegistryChanged);
        }
        Some(info)
    }

    pub fn source_entry(&self, id: &str) -> Result<SourceEntry> {
        Ok(self.registry.read().unwrap().effective.source(id)?.clone())
    }

    pub fn factor_cache(&self) -> &FactorCache {
        &self.factors
    }

    /// Replace the registry (after validating and saving it). Sources whose entry changed are restarted.
    pub fn update_registry(&self, f: impl FnOnce(&mut Registry) -> Result<()>) -> Result<Registry> {
        self.update_registry_with_warnings(f).map(|(registry, _)| registry)
    }

    pub fn update_registry_with_warnings(
        &self, f: impl FnOnce(&mut Registry) -> Result<()>,
    ) -> Result<(Registry, Vec<String>)> {
        let base = self.read_global_registry()?;
        let mut requested = base.clone();
        f(&mut requested)?;
        self.update_registry_from(&base, &requested, None)
    }

    fn update_registry_from(
        &self,
        base: &Registry,
        requested: &Registry,
        mut registration: Option<&mut PendingSourceRegistration<'_>>,
    ) -> Result<(Registry, Vec<String>)> {
        for _ in 0..REGISTRY_ATTEMPTS {
            let snapshot = self.registry.read().unwrap().clone();
            let disk_bytes = registration.as_ref().map(|_| self.read_registry_bytes()).transpose()?;
            let disk = self.read_global_registry()?;
            if let Some(source) = registration.as_deref_mut()
                && disk.sources.get(source.id) != base.sources.get(source.id)
            {
                source.skip();
                return Ok((snapshot.effective, Vec::new()));
            }
            let candidate = (|| -> Result<RegistryLayers> {
                let mut global = disk.clone();
                apply_registry_changes("source", &base.sources, &requested.sources, &mut global.sources)?;
                apply_registry_changes("universe", &base.universes, &requested.universes, &mut global.universes)?;
                apply_registry_changes("market", &base.markets, &requested.markets, &mut global.markets)?;
                if let Some(source) = registration.as_deref().filter(|source| source.primary) {
                    global.markets.entry(source.entry.market.clone()).or_default().primary_source = Some(source.id.into());
                }
                let mut next = RegistryLayers::new(global, snapshot.local.clone())?;
                next.trust = snapshot.trust.clone();
                next.grant = snapshot.grant.clone();
                self.probe_registry(&mut next, Some(&snapshot), registration.as_deref())?;
                let namespace = self.event_namespace_for_update(&mut next, &snapshot, registration.as_deref())?;
                for id in next.effective.sources.keys() {
                    let is_registration = registration.as_deref().is_some_and(|source| source.id == id);
                    if next.source_is_local(id) || (!is_registration && requested.sources.get(id) == base.sources.get(id)) {
                        continue;
                    }
                    let health = next.health.get(id).or_else(|| snapshot.health.get(id).filter(|_| {
                        next.dataset_fields == snapshot.dataset_fields && next.same_source(&snapshot, id)
                    }));
                    reject_source_conflict(id, &next.dataset_fields, health)?;
                }
                if let Some(source) = registration.as_deref_mut().filter(|source| !source.force) {
                    source.sample(&next);
                    // The sample may have described a newer adapter than the health probe.
                    if !next.source_is_local(source.id)
                        && let Some(description) = source.report.as_ref().and_then(|report| report.description.clone())
                    {
                        check_event_namespace(source.id, &description, &namespace)?;
                        let health = SourceHealth::from_description(source.id, description, false, &next.dataset_fields);
                        reject_source_conflict(source.id, &next.dataset_fields, Some(&health))?;
                        if next.health.contains_key(source.id) {
                            next.health.insert(source.id.into(), health);
                        }
                    }
                }
                Ok(next)
            })();
            // Serialize the actual file writes of independent CLI and server managers.
            // Health checks and sampling finish before either lock is taken.
            let file_lock = self.lock_registry_file()?;
            let mut layers = self.registry.write().unwrap();
            if layers.generation != snapshot.generation {
                continue;
            }
            let current_disk = self.read_global_registry()?;
            if let Some(source) = registration.as_deref_mut()
                && current_disk.sources.get(source.id) != base.sources.get(source.id)
            {
                source.skip();
                return Ok((snapshot.effective, Vec::new()));
            }
            if !same_declared_registry(&disk, &current_disk)
                || matches!(disk_bytes, Some(bytes) if bytes != self.read_registry_bytes()?)
            {
                continue;
            }
            let next = candidate?;
            let warnings: Vec<_> = match &layers.local {
                Some(local) => shadowed_changes("source", &disk.sources, &next.global.sources, &local.sources)
                    .chain(shadowed_changes("universe", &disk.universes, &next.global.universes, &local.universes))
                    .chain(shadowed_changes("market", &disk.markets, &next.global.markets, &local.markets))
                    .collect(),
                None => Vec::new(),
            };
            if registration.as_deref().is_some_and(|source| {
                !source.force && source.report.as_ref().is_some_and(|report| !report.ok)
            }) {
                return Ok((layers.effective.clone(), warnings));
            }
            if let Some(source) = registration.as_deref() {
                source.execution.authorize(source.id, source.entry)?;
            }
            next.global.write_layer(&self.registry_path)?;
            let forced_health = registration.as_deref().filter(|source| source.force && !next.source_is_local(source.id))
                .and_then(|source| next.health.get(source.id)).cloned();
            let retired = self.install_registry(&mut layers, next, false);
            let effective = layers.effective.clone();
            drop(layers);
            drop(file_lock);
            drop(retired);
            for warning in &warnings {
                tracing::warn!("{warning}");
            }
            if let Some(source) = registration.as_deref_mut().filter(|source| source.force) {
                source.sample_with_health(forced_health.as_ref());
            }
            return Ok((effective, warnings));
        }
        bail!("registry changed during all {REGISTRY_ATTEMPTS} update attempts; retry the operation")
    }

    pub fn register_source_entry(
        &self, id: &str, entry: &SourceEntry, primary: bool, force: bool,
    ) -> Result<SourceRegistration> {
        let base = self.read_global_registry()?;
        let execution = {
            let layers = self.registry.read().unwrap();
            if layers.trust.is_none() || base.sources.get(id) == Some(entry) {
                AdapterExecution::GLOBAL
            } else {
                AdapterExecution { origin: ExecutionOrigin::ProposedGlobal, grant: layers.grant.clone() }
            }
        };
        execution.authorize(id, entry)?;
        if self.workspace_root.is_some() && entry.adapter != "standard" && !self.is_workspace_trusted() {
            // An unchanged global entry may be sampled without republishing the registry.
            let report = validation_report(id, Ok(Arc::new(SourceHandle::new(entry.clone(), execution))), None);
            return Ok(SourceRegistration { report, warnings: Vec::new(), skipped: false });
        }
        self.register_global_source(&base, id, entry, primary, force, execution)
    }

    /// An explicit local CLI command may add custom entries to the user's global registry.
    pub fn register_source_entry_from_cli(
        &self, id: &str, entry: &SourceEntry, primary: bool, force: bool,
    ) -> Result<SourceRegistration> {
        self.register_global_source(&self.read_global_registry()?, id, entry, primary, force, AdapterExecution::GLOBAL)
    }

    fn register_global_source(
        &self, base: &Registry, id: &str, entry: &SourceEntry, primary: bool, force: bool, execution: AdapterExecution,
    ) -> Result<SourceRegistration> {
        let mut requested = base.clone();
        requested.sources.insert(id.into(), entry.clone());
        let mut registration = PendingSourceRegistration { id, entry, primary, force, execution, report: None, skipped: false };
        let (_, warnings) = self.update_registry_from(base, &requested, Some(&mut registration))?;
        let report = registration.report.expect("registration completed with a sample or a concurrent change");
        Ok(SourceRegistration { report, warnings, skipped: registration.skipped })
    }

    fn read_registry_bytes(&self) -> Result<Option<Vec<u8>>> {
        match std::fs::read(&self.registry_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            result => result.map(Some).with_context(|| format!("failed to read {}", self.registry_path.display())),
        }
    }

    fn read_global_registry(&self) -> Result<Registry> {
        Ok(Registry::read_layer(&self.registry_path)?.unwrap_or_default())
    }

    fn lock_registry_file(&self) -> Result<File> {
        let path = self.registry_path.with_extension("toml.lock");
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        file.lock()?;
        Ok(file)
    }

    fn read_workspace_layer(&self) -> Result<(Option<Registry>, Option<WorkspaceTrustInfo>)> {
        let Some(root) = self.workspace_root.as_deref() else { return Ok((None, None)) };
        let local = self.local_registry_path().map(|path| Registry::load_local(root, path)).transpose()?.flatten();
        // Hash the exact bytes that produced the parsed local entries.
        let trust = workspace_trust_info(root, local.as_ref())?;
        Ok((local.map(|(registry, _)| registry), Some(trust)))
    }

    /// Publish the trust observation before probing or waiting for another reload.
    fn observe_workspace(&self) -> Result<(Option<Registry>, Option<WorkspaceTrustInfo>, Option<WorkspaceGrant>)> {
        loop {
            let observation = self.workspace_execution.lock().unwrap().observation;
            let layer = self.read_workspace_layer();
            let digest = layer.as_ref().ok().and_then(|(_, trust)| trust.as_ref())
                .filter(|trust| trust.trusted).map(|trust| trust.registry_sha256.clone());
            let mut state = self.workspace_execution.lock().unwrap();
            if observation != state.observation {
                // A read of the trust store that overlapped a newer observation can never publish a grant.
                continue;
            }
            state.observation += 1;
            let revoked = if state.digest != digest {
                let previous = state.generation;
                state.generation += 1;
                let was_trusted = state.digest.is_some();
                state.digest = digest;
                was_trusted.then(|| (previous, std::mem::take(&mut state.processes)))
            } else {
                None
            };
            let grant = state.digest.as_ref().map(|_| WorkspaceGrant {
                workspace: self.workspace_execution.clone(),
                generation: state.generation,
            });
            drop(state);
            if let Some((generation, processes)) = revoked {
                // No registry, reload, or protocol lock is held while sending signals and reaping.
                stop_revoked_processes(processes);
                self.handles.lock().unwrap().retain(|_, handle| {
                    !handle.execution.revocable_grant(&handle.entry).is_some_and(|grant| grant.generation == generation)
                });
                self.cache.lock().unwrap().clear();
                self.factors.clear();
            }
            return layer.map(|(local, trust)| (local, trust, grant));
        }
    }

    /// Keep the last valid declarations on error, revoking execution if their trust no longer holds.
    pub fn reload(&self) -> Result<()> {
        for _ in 0..REGISTRY_ATTEMPTS {
            let (local, trust, grant) = self.observe_workspace()?;
            let reload = self.reload_lock.lock().unwrap();
            let generation = self.registry.read().unwrap().generation;
            let mut next = RegistryLayers::new(self.read_global_registry()?, local)?;
            next.grant = grant;
            next.trust = trust;
            next.check_reload_grant()?;
            self.probe_registry(&mut next, None, None)?;
            // Observing a changed digest can signal both resident and candidate processes.
            drop(reload);
            let observed = self.observe_workspace();
            next.check_reload_grant()?;
            let (_, disk_trust, _) = observed?;
            if next.trust != disk_trust || !same_declared_registry(&next.global, &self.read_global_registry()?) {
                continue;
            }
            let reload = self.reload_lock.lock().unwrap();
            let mut layers = self.registry.write().unwrap();
            next.check_reload_grant()?;
            if layers.generation == generation {
                let retired = self.install_registry(&mut layers, next, true);
                drop(layers);
                drop(reload);
                drop(retired);
                return Ok(());
            }
        }
        bail!("registry changed during all {REGISTRY_ATTEMPTS} reload attempts; retry the operation")
    }

    fn probe_registry(
        &self, next: &mut RegistryLayers, previous: Option<&RegistryLayers>, registration: Option<&PendingSourceRegistration<'_>>,
    ) -> Result<()> {
        next.dataset_fields = Arc::new(self.dataset_fields_by_owner()?);
        let health = describe_sources(
            next.effective.sources.iter().filter(|(id, _)| {
                previous.is_none_or(|old| old.dataset_fields != next.dataset_fields || !next.same_source(old, id))
            }).filter_map(|(id, entry)| {
                let execution = registration.filter(|source| source.id == id && !next.source_is_local(id))
                    .map_or_else(|| next.execution(id), |source| source.execution.clone());
                let disabled = execution.authorize(id, entry).err().map(|error| {
                    SourceHealth::untrusted(error.downcast().expect("adapter execution gate returns SourceDisabledError"))
                });
                (disabled.is_some() || entry.kind == SourceKind::Events || !next.dataset_fields.is_empty())
                    .then_some((id.clone(), (entry, execution, disabled)))
            }),
            |id, (entry, execution, disabled)| -> Result<SourceHealth> {
                if let Some(disabled) = disabled {
                    return Ok(disabled);
                }
                if entry.kind == SourceKind::Events {
                    return Ok(SourceHealth::pending());
                }
                let health = SourceHealth::probe(id, entry, &execution, &next.dataset_fields, true);
                execution.authorize(id, entry)?;
                Ok(health)
            },
        );
        next.health = health.into_iter().map(|(id, health)| Ok((id, health?))).collect::<Result<_>>()?;
        Ok(())
    }

    fn event_namespace_for_update(
        &self, next: &mut RegistryLayers, previous: &RegistryLayers, registration: Option<&PendingSourceRegistration<'_>>,
    ) -> Result<BTreeMap<String, Arc<SourceDescription>>> {
        let changed: BTreeSet<_> = next.effective.sources.keys().filter(|id| {
            !next.same_source(previous, id) || registration.is_some_and(|source| source.id == *id && !next.source_is_local(id))
        }).cloned().collect();
        if changed.is_empty() || next.effective.sources.values().all(|entry| entry.kind.is_bars()) {
            return Ok(BTreeMap::new());
        }
        let event_changed = changed.iter().any(|id| next.effective.sources[id].kind == SourceKind::Events);
        let same_datasets = next.dataset_fields == previous.dataset_fields;
        let health = describe_sources(next.effective.sources.iter().filter(|(id, entry)| {
            event_changed || changed.contains(*id) || entry.kind == SourceKind::Events
        }).map(|(id, entry)| {
            let execution = registration.filter(|source| source.id == id && !next.source_is_local(id))
                .map_or_else(|| next.execution(id), |source| source.execution.clone());
            let cached = next.health.get(id).or_else(|| {
                (same_datasets && next.same_source(previous, id)).then(|| previous.health.get(id)).flatten()
            }).filter(|health| health.retry.is_none()).cloned();
            (id.clone(), (entry, execution, cached))
        }), |id, (entry, execution, cached)| -> Result<SourceHealth> {
            if let Err(error) = execution.authorize(id, entry) {
                return Ok(SourceHealth::untrusted(error.downcast()?));
            }
            let health = cached.unwrap_or_else(|| SourceHealth::probe(id, entry, &execution, &next.dataset_fields, false));
            execution.authorize(id, entry)?;
            Ok(health)
        });
        let mut namespace = BTreeMap::new();
        for (id, health) in health {
            let health = health?;
            if let Some(desc) = &health.description {
                namespace.insert(id.clone(), desc.clone());
            }
            // Preserve existing Bars health and retry behavior when no Dataset probe was required.
            if next.effective.sources[&id].kind == SourceKind::Events || next.health.contains_key(&id) {
                next.health.insert(id, health);
            }
        }
        for id in changed {
            if let Some(desc) = namespace.get(&id) {
                check_event_namespace(&id, desc, &namespace)?;
            }
        }
        Ok(namespace)
    }

    fn dataset_fields_by_owner(&self) -> Result<DatasetFields> {
        let mut fields = DatasetFields::new();
        for dataset in self.list_datasets()? {
            for field in dataset.fields {
                fields.entry(field).or_default().insert(dataset.id.clone());
            }
        }
        Ok(fields)
    }

    fn install_registry(&self, layers: &mut RegistryLayers, mut next: RegistryLayers, reload: bool) -> Vec<Arc<SourceHandle>> {
        let same_datasets = layers.dataset_fields == next.dataset_fields;
        if !reload && same_datasets {
            for (id, health) in std::mem::take(&mut layers.health) {
                if next.same_source(layers, &id) {
                    next.health.entry(id).or_insert(health);
                }
            }
        }
        let mut retired = Vec::new();
        if !self.fresh_reads && !self.registry_path.as_os_str().is_empty(){
            for (id,entry) in &layers.effective.sources {
                if next.effective.sources.contains_key(id){continue}
                let dir=self.catalog_dir(id,entry);
                if dir.join("current").is_file(){
                    // Archive files remain immutable. A later registration gets
                    // a distinct identity domain even at the very same path.
                    let stamp=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
                    let token=qb_schema::sha256_hex(format!("{id}/{stamp}").as_bytes());
                    if let Err(err)=std::fs::write(dir.join("incarnation"),token){
                        tracing::warn!("cannot retire segment identity domain for {id}: {err}");
                    }
                }
            }
        }
        if reload || !same_datasets || layers.effective.sources != next.effective.sources || layers.effective.universes != next.effective.universes {
            let mut handles = self.handles.lock().unwrap();
            let mut cache = self.cache.lock().unwrap();
            handles.retain(|id, handle| {
                let keep = !reload && same_datasets && next.same_source(layers, id);
                if !keep {
                    retired.push(handle.clone());
                }
                keep
            });
            // A changed source can supply the membership for another source's panel.
            cache.clear();
            self.factors.clear();
        }
        next.generation = layers.generation + 1;
        *layers = next;
        retired
    }

    fn active_handle(&self, id: &str, layers: &RegistryLayers) -> Result<Arc<SourceHandle>> {
        let entry = layers.effective.source(id)?;
        layers.check_source(id)?;
        let health = layers.health.get(id);
        let mut handles = self.handles.lock().unwrap();
        Ok(handles.entry(id.into()).or_insert_with(|| {
            let mut handle = SourceHandle::new(entry.clone(), layers.execution(id));
            if let Some(description) = health.and_then(|health| health.description.as_deref()) {
                *handle.desc.get_mut().unwrap() = Some(description.clone());
            }
            Arc::new(handle)
        }).clone())
    }

    fn handle(&self, id: &str) -> Result<Arc<SourceHandle>> {
        self.require_active_source(id)?;
        self.active_handle(id, &self.registry.read().unwrap())
    }

    /// Check source health without fetching any market data.
    pub fn require_active_source(&self, id: &str) -> Result<()> {
        self.check_source_health(id, false)
    }

    fn check_source_health(&self, id: &str, allow_missing: bool) -> Result<()> {
        loop {
            let (retry, entry, execution) = {
                let layers = self.registry.read().unwrap();
                if allow_missing && !layers.effective.sources.contains_key(id) {
                    return Ok(());
                }
                let entry = layers.effective.source(id)?;
                let Some(retry) = layers.health.get(id).and_then(|health| health.retry.as_ref()) else {
                    return layers.check_source(id);
                };
                (retry.clone(), entry.clone(), layers.execution(id))
            };
            execution.authorize(id, &entry)?;
            let probed = retry.get_or_init(|| match self.dataset_fields_by_owner() {
                Ok(fields) => SourceHealth::probe(id, &entry, &execution, &fields, false),
                Err(error) => SourceHealth::unavailable(id, error.context("读取 Dataset 字段失败"), false),
            });
            execution.authorize(id, &entry)?;
            let mut layers = self.registry.write().unwrap();
            if layers.health.get(id).and_then(|health| health.retry.as_ref()).is_some_and(|current| Arc::ptr_eq(current, &retry)) {
                layers.health.insert(id.into(), probed.clone());
                return layers.check_source(id);
            }
        }
    }

    /// Frozen entries are authorized separately. Preserve other current source health failures.
    pub fn require_active_source_if_registered(&self, id: &str) -> Result<()> {
        let layers = self.registry.read().unwrap();
        if let Ok(entry) = layers.effective.source(id)
            && layers.execution(id).authorize(id, entry).is_err()
        {
            return Ok(());
        }
        drop(layers);
        self.check_source_health(id, true)
    }

    pub fn require_active_panel_sources(&self, id: &str, universe: Option<&str>) -> Result<()> {
        self.require_bars_source(id)?;
        self.require_active_source(id)?;
        if let Some(universe) = universe {
            let dependency = {
                let layers = self.registry.read().unwrap();
                let entry = layers.effective.universe(universe)?;
                (entry.kind != UniverseKind::Static).then(|| entry.source.clone()).flatten()
            };
            if let Some(dependency) = dependency.filter(|dependency| dependency != id) {
                self.require_active_source(&dependency)?;
            }
        }
        Ok(())
    }

    pub fn require_bars_source(&self, id: &str) -> Result<()> {
        ensure!(self.registry.read().unwrap().effective.source(id)?.kind.is_bars(),
            "event source '{id}' cannot be used as the primary bars source");
        Ok(())
    }

    pub fn require_active_event_sources(&self, events: &ResolvedEvents) -> Result<()> {
        events.check_sources(&self.registry.read().unwrap(), events.sources.keys().map(String::as_str))
    }

    /// Dataset registration checks declarations even for disabled sources without using their retry.
    pub(crate) fn dataset_registration_descriptions(&self) -> BTreeMap<String, Result<Arc<SourceDescription>>> {
        let sources = {
            let layers = self.registry.read().unwrap();
            let handles = self.handles.lock().unwrap();
            layers.effective.sources.iter().map(|(id, entry)| {
                let description = layers.health.get(id).and_then(|health| health.description.clone());
                (id.clone(), (entry.clone(), layers.execution(id), description, handles.get(id).cloned()))
            }).collect::<Vec<_>>()
        };
        describe_sources(sources.into_iter(), |id, (entry, execution, cached, handle)| {
            execution.authorize(id, &entry)?;
            if entry.kind == SourceKind::Events && cached.is_none() {
                let active = self.require_active_source(id);
                let layers = self.registry.read().unwrap();
                let current = layers.effective.source(id)?;
                ensure!(current == &entry, "event source '{id}' changed while checking declarations");
                layers.execution(id).authorize(id, current)?;
                execution.authorize(id, &entry)?;
                return layers.health.get(id).and_then(|health| health.description.clone())
                    .ok_or_else(|| active.err().unwrap_or_else(|| anyhow!("event source '{id}' has no description")));
            }
            let cached = cached.or_else(|| handle.and_then(|handle| handle.desc.lock().unwrap().clone().map(Arc::new)));
            execution.authorize(id, &entry)?;
            cached.map_or_else(|| probe_description(id, &entry, &execution).map(Arc::new), Ok)
        })
    }

    pub fn describe(&self, id: &str) -> Result<SourceDescription> {
        self.handle(id)?.describe(id)
    }

    pub fn instruments(&self, id: &str) -> Result<Arc<Vec<InstrumentEntry>>> {
        self.handle(id)?.instruments(id)
    }

    fn catalog_dir(&self,id:&str,entry:&SourceEntry)->PathBuf{
        let namespace=qb_schema::sha256_hex(&serde_json::to_vec(&(id,&entry.market,&entry.path,&entry.adapter)).unwrap());
        self.registry_path.with_extension("segments").join(namespace)
    }

    /// Source-level catalog, built through the same authorization and generation as bars.
    pub fn segment_index(&self, id: &str) -> Result<Arc<crate::segments::Index>> {
        use crate::segments::{Index, date};
        let h = self.handle(id)?;
        h.execution.authorize(id, &h.entry)?;
        ensure!(h.entry.market == "US", "frequency_unavailable");
        let interval=match NativeFrequency::parse(&h.entry.frequency)? {
            NativeFrequency::D1 | NativeFrequency::W1=>None, NativeFrequency::H4=>Some(14400000), NativeFrequency::Intraday(ms)=>Some(ms)
        };
        let generation = self.factors.generation();
        let mut saved = h.segment_index.lock().unwrap();
        if let Some((version, idx)) = saved.as_ref() && Arc::ptr_eq(version, &generation) {
            return Ok(idx.clone());
        }
        let threshold = h.entry.adapter_args.get("gap_threshold_sessions")
            .map(|v| v.as_integer().and_then(|n| usize::try_from(n).ok())
                .context("gap_threshold_sessions must be a nonnegative integer"))
            .transpose()?.unwrap_or(63);
        let entries = h.instruments(id)?;
        let directory=self.catalog_dir(id,&h.entry);
        let frozen=self.frozen_segments.as_ref().filter(|(source,_)|source==id).map(|(_,idx)|idx);
        let incarnation=if self.fresh_reads || self.registry_path.as_os_str().is_empty(){frozen.and_then(|i|i.incarnation.clone())}else{
            match std::fs::read_to_string(directory.join("incarnation")){
                Ok(token)=>{ensure!(token.len()==64 && token.bytes().all(|b|b.is_ascii_hexdigit()),"invalid catalog incarnation");Some(token)}
                Err(e) if e.kind()==std::io::ErrorKind::NotFound=>None,
                Err(e)=>return Err(e.into()),
            }
        };
        let domain=incarnation.as_ref().map_or_else(||id.to_owned(),|token|format!("{id}/{token}"));
        let request = ReadRequest { symbols: None, fields: vec!["close".into()], start: None, end: None };
        // The catalog is already cached by generation. A disk read keyed only
        // by range metadata would conceal same-day bar corrections after reload.
        let (batches, _) = h.read(id,&request)?;
        let mut coverage = BTreeSet::new();
        let mut slots=BTreeMap::<chrono::NaiveDate,BTreeSet<i64>>::new();
        let mut prices=qb_schema::Sha256::new();
        let cutoff=frozen.filter(|i|!i.dependencies.is_empty()).and_then(|i|i.coverage.last().copied());
        // Each close belongs to the first observation at or after that close.
        // Key by instant so two observations on opposite sides of a half-day
        // close can retain different price anchors.
        let mut anchors=BTreeMap::<String,BTreeMap<i64,(i64,f64)>>::new();
        for entry in entries.iter(){
            for v in &entry.identity_evidence{
                if let Some(t)=v["observed_at"].as_str().and_then(|s|chrono::DateTime::parse_from_rfc3339(s).ok())
                    && !v["alpaca_asset_id"].is_null(){
                    anchors.entry(entry.symbol.clone()).or_default().insert(t.timestamp_millis(),(i64::MIN,0.));
                }
            }
        }
        let mut dependencies=BTreeMap::<String,qb_schema::Sha256>::new();
        let mut dates = BTreeMap::<String, Vec<_>>::new();
        for batch in batches {
            let mut daily = PanelBuilder::for_timeframe(if interval.is_some(){Timeframe::H4}else if h.entry.frequency=="1w"{Timeframe::W1}else{Timeframe::D1});
            daily.add_batch(&batch)?;
            for (symbol, rows) in daily.rows {
                prices.update(symbol.as_bytes());
                let mut observed=anchors.get_mut(&symbol);
                let digest=dependencies.entry(symbol.clone()).or_insert_with(qb_schema::Sha256::new);
                let days = dates.entry(symbol).or_default();
                for (ms,row) in rows {
                    if row.close.is_finite() && row.close > 0.0 {
                        let d=date(ms);
                        if cutoff.is_some_and(|end|d>end){continue}
                        if let Some(step)=interval {
                            let r=crate::sessions::Exchange::Us.sessions(d).next().unwrap();
                            if !crate::segments::session(d)||ms>=crate::segments::us_close(d)||!r.contains(&ms)||(ms-r.start)%step!=0 {continue}
                            slots.entry(d).or_default().insert(ms);
                        }else if h.entry.frequency!="1w"{coverage.insert(d);}
                        if let Some(slot)=observed.as_deref_mut().and_then(|m|m.range_mut(crate::segments::us_close(d)..).next().map(|(_,slot)|slot)) && ms>slot.0 {
                            *slot=(ms,row.close);
                        }
                        digest.update(&ms.to_le_bytes());
                        digest.update(&row.close.to_bits().to_le_bytes());
                        prices.update(&ms.to_le_bytes());
                        prices.update(&row.close.to_bits().to_le_bytes());
                        days.push(d);
                    }
                }
            }
        }
        if let Some(step)=interval {
            for (day,bars) in slots {
                let r=crate::sessions::Exchange::Us.sessions(day).next().unwrap();
                if (r.start..crate::segments::us_close(day)).step_by(step as usize).all(|ms|bars.contains(&ms)){coverage.insert(day);}
            }
        }
        let mut idx = Index { threshold, coverage:coverage.clone(),
            segment_adjusted:h.entry.adapter_args.get("segment_adjusted").and_then(|v|v.as_bool()).unwrap_or(false),
            ..Default::default() };
        let mut hashes = vec![domain.clone(),prices.finalize_hex(),qb_schema::sha256_hex(&serde_json::to_vec(&(id,&h.entry.market,&h.entry.frequency,&h.entry.adjustment,idx.segment_adjusted,threshold))?)];
        // One symbol's segments never depend on another's until aliases are resolved below.
        let quoted: Vec<_> = entries.iter().filter_map(|entry| Some((entry, dates.remove(&entry.symbol)?))).collect();
        let catalogs = quoted.into_par_iter().map(|(entry, days)| {
            Ok((entry, Index::catalog(id, &entry.symbol, &coverage, &days.into_iter().collect(),
                &entry.identity_evidence, threshold)?))
        }).collect::<Result<Vec<_>>>()?;
        for (entry, mut one) in catalogs {
            if let Some(m)=anchors.get(&entry.symbol){
                for d in one.items.values_mut().filter_map(|s|s.dispute.as_mut()){
                    d.price=m.values().find(|&&(ms,_)|ms!=i64::MIN && date(ms)==d.price_day).map(|x|x.1);
                }
            }
            if incarnation.is_some(){one.rekey(&domain);}
            let mut digest=dependencies.remove(&entry.symbol).unwrap();
            digest.update(hashes[2].as_bytes());
            digest.update(domain.as_bytes());
            digest.update(one.snapshot.as_bytes());
            idx.dependencies.insert(entry.symbol.clone(),digest.finalize_hex());
            hashes.push(one.snapshot);
            idx.conflicts.extend(one.conflicts);
            idx.observations.extend(one.observations);
            idx.items.extend(one.items);
            idx.gaps.extend(one.gaps);
        }
        idx.apply_renames(id,&entries, None)?;
        idx.snapshot = qb_schema::sha256_hex(&serde_json::to_vec(&(hashes, coverage))?);
        idx.incarnation=incarnation.clone();
        idx.input_digest=idx.snapshot.clone();
        idx.snapshot=qb_schema::sha256_hex(&serde_json::to_vec(&(crate::segments::SEGMENTATION_VERSION,&idx.input_digest))?);
        if let Some(saved)=frozen {
            ensure!(idx.threshold==saved.threshold && idx.incarnation==saved.incarnation,"replay_unavailable");
            if saved.dependencies.is_empty(){
                ensure!(idx.input_digest==saved.input_digest,"replay_unavailable");
            }else{
                ensure!(idx.coverage==saved.coverage && saved.dependencies.iter().all(|(s,d)|
                    idx.dependencies.get(s)==Some(d)),"replay_unavailable");
            }
            // Restore only authenticated one-to-one keys after recomputing the
            // source clock, quote digest, evidence, and aliases from fresh reads.
            idx.reconcile(saved);
            ensure!(saved.items.iter().all(|(key,s)|idx.items.get(key).is_some_and(|actual|
                actual.segment_id==s.segment_id && actual.start==s.start && actual.end==s.end && serde_json::to_value(actual).ok()==serde_json::to_value(s).ok())),"replay_unavailable");
            // Retain the historical namespace only after verifying its dependencies.
            // The panel hash independently authenticates OHLCV, members and extras.
            idx.snapshot.clone_from(&saved.snapshot);
            idx.input_digest.clone_from(&saved.input_digest);
        }
        ensure!(Arc::ptr_eq(&generation, &self.factors.generation()), "snapshot_mismatch");
        if !self.registry_path.as_os_str().is_empty() && !self.fresh_reads {
            std::fs::create_dir_all(&directory)?;
            let pointer = directory.join(incarnation.as_ref().map_or_else(||"current".into(),|token|format!("current-{token}")));
            if let Ok(prior) = std::fs::read_to_string(&pointer)
                && prior.len()==64 && prior.bytes().all(|b|b.is_ascii_hexdigit()) {
                let previous: Index = serde_json::from_slice(&std::fs::read(directory.join(prior))?)?;
                idx.reconcile(&previous);
            }
            let body = serde_json::to_vec(&idx)?;
            let digest = qb_schema::sha256_hex(&body);
            static NONCE:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
            let nonce=NONCE.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
            let temp = directory.join(format!(".{}-{nonce}-{digest}",std::process::id()));
            std::fs::write(&temp,body)?;
            std::fs::rename(&temp,directory.join(&digest))?;
            std::fs::write(&temp,&digest)?;
            ensure!(Arc::ptr_eq(&generation, &self.factors.generation()), "snapshot_mismatch");
            std::fs::rename(&temp,pointer)?;
        }
        let idx = Arc::new(idx);
        *saved = Some((generation, idx.clone()));
        Ok(idx)
    }

    /// Fingerprint the source using the same metadata as the on-disk read cache.
    pub fn source_version(&self, id: &str) -> Option<String> {
        if self.fresh_reads {
            return None;
        }
        let handle = self.handle(id).ok()?;
        SourceVersion::read(id, &handle).ok().map(|version| version.digest(id))
    }

    pub fn membership(&self, id: &str, name: &str) -> Result<Arc<Vec<MembershipRow>>> {
        self.handle(id)?.membership(id, name)
    }

    /// Read through the adapter and check every batch. Fatal issues reject the read.
    pub fn read(&self, id: &str, req: &ReadRequest) -> Result<(Vec<RecordBatch>, Vec<Issue>)> {
        self.handle(id)?.read(id, req)
    }
}

impl SourceHandle {
    fn describe(&self, id: &str) -> Result<SourceDescription> {
        self.execution.authorize(id, &self.entry)?;
        if let Some(d) = self.desc.lock().unwrap().clone() {
            return Ok(d);
        }
        let d = self.call(id, |p| p.describe())?;
        validate_declared_description(id, &self.entry, &d)
            .map_err(|error| anyhow!("{}", self.redactor.clean(error.to_string().as_bytes())))?;
        *self.desc.lock().unwrap() = Some(d.clone());
        Ok(d)
    }

    fn instruments(&self, id: &str) -> Result<Arc<Vec<InstrumentEntry>>> {
        self.execution.authorize(id, &self.entry)?;
        if let Some(v) = self.instruments.lock().unwrap().clone() {
            return Ok(v);
        }
        let mut list = self.call(id, |p| p.instruments())?;
        list.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        let arc = Arc::new(list);
        *self.instruments.lock().unwrap() = Some(arc.clone());
        Ok(arc)
    }

    fn membership(&self, id: &str, name: &str) -> Result<Arc<Vec<MembershipRow>>> {
        self.execution.authorize(id, &self.entry)?;
        if let Some(v) = self.memberships.lock().unwrap().get(name).cloned() {
            return Ok(v);
        }
        let rows = Arc::new(self.call(id, |p| p.membership(name))?);
        self.memberships.lock().unwrap().insert(name.to_string(), rows.clone());
        Ok(rows)
    }

    fn read(&self, id: &str, req: &ReadRequest) -> Result<(Vec<RecordBatch>, Vec<Issue>)> {
        let desc = self.describe(id)?;
        let batches = self.call(id, |p| p.read(req))?;
        if desc.kind == SourceKind::Events {
            events::validate_batches(&batches, &desc, req, self.entry.delay_ms()?)
                .map_err(|error| anyhow!("source '{id}': invalid event stream: {}",
                    self.redactor.clean(format!("{error:#}").as_bytes())))?;
            return Ok((batches, Vec::new()));
        }
        let mut v = StreamValidator::default();
        for b in &batches {
            v.check_batch(&desc, req, b);
        }
        let (fatal, warn): (Vec<Issue>, Vec<Issue>) = v.issues.into_iter()
            .map(|mut issue| {
                for value in [&mut issue.symbol, &mut issue.ts, &mut issue.column].into_iter().flatten() {
                    *value = self.redactor.clean(value.as_bytes());
                }
                issue.expected = self.redactor.clean(issue.expected.as_bytes());
                issue.actual = self.redactor.clean(issue.actual.as_bytes());
                issue
            })
            .partition(|i| FATAL_RULES.contains(&i.rule.as_str()));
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
}

fn validate_declared_description(id: &str, entry: &SourceEntry, desc: &SourceDescription) -> Result<()> {
    ensure!(entry.kind == desc.kind,
        "source '{id}': adapter kind {:?} does not match registry kind {:?}", desc.kind, entry.kind);
    ensure!(
        desc.market == entry.market && (entry.kind == SourceKind::Events || desc.frequency == entry.frequency),
        "source '{id}': adapter reports {} {} but the registry says {} {}",
        desc.market, desc.frequency, entry.market, entry.frequency,
    );
    if let Some(issue) = validate_description(desc).into_iter().find(|issue| {
        desc.kind == SourceKind::Events || issue.rule == "categorical_field"
    }) {
        bail!("source '{id}': invalid adapter description: {issue}");
    }
    Ok(())
}

fn check_event_namespace(id: &str, desc: &SourceDescription, others: &BTreeMap<String, Arc<SourceDescription>>) -> Result<()> {
    let names: BTreeSet<_> = events::declared_fields(desc).collect();
    for (other_id, other) in others {
        if id != other_id && (!desc.kind.is_bars() || !other.kind.is_bars())
            && let Some(field) = events::declared_fields(other).find(|field| names.contains(field))
        {
            bail!("event field '{field}' is declared by sources '{id}' and '{other_id}'");
        }
    }
    Ok(())
}

impl DataManager {
    pub fn source_frequency(&self, source_id: &str) -> Result<String> {
        Ok(self.registry.read().unwrap().effective.source(source_id)?.frequency.clone())
    }

    pub fn intraday_chunk_trading_days(&self) -> usize {
        self.intraday_chunk_trading_days.load(Ordering::Relaxed)
    }

    pub fn set_intraday_chunk_trading_days(&self, days: usize) {
        self.intraday_chunk_trading_days.store(days.max(1), Ordering::Relaxed);
    }

    pub fn intraday_chunk_max_bytes(&self) -> usize {
        self.intraday_chunk_max_bytes.load(Ordering::Relaxed)
    }

    pub fn set_intraday_chunk_max_bytes(&self, bytes: usize) {
        self.intraday_chunk_max_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Read one inclusive date range directly through the adapter, bypassing the disk read cache.
    /// Returns raw values without applying the source's dividend policy.
    pub fn read_raw_chunk(
        &self,
        source_id: &str,
        symbols: Option<Vec<String>>,
        start: Option<String>,
        end: Option<String>,
        fields: Vec<String>,
    ) -> Result<(Vec<RecordBatch>, usize)> {
        self.require_bars_source(source_id)?;
        let handle = self.handle(source_id)?;
        ensure!(handle.entry.kind.is_bars(), "event source '{source_id}' cannot be used as the primary bars source");
        let req = ReadRequest { symbols, start, end, fields };
        let (batches, warnings) = handle.read(source_id, &req)?;
        Ok((batches, warnings.len()))
    }

    /// Read and consume each caller-supplied range before issuing the next adapter request.
    pub fn for_each_raw_chunk(
        &self,
        source_id: &str,
        symbols: Option<Vec<String>>,
        fields: Vec<String>,
        ranges: impl IntoIterator<Item = (Option<String>, Option<String>)>,
        mut consume: impl FnMut(Vec<RecordBatch>, usize) -> Result<()>,
    ) -> Result<()> {
        for (start, end) in ranges {
            let (batches, warnings) = self.read_raw_chunk(source_id, symbols.clone(), start, end, fields.clone())?;
            consume(batches, warnings)?;
        }
        Ok(())
    }

    /// Load the timestamp range for a raw intraday panel, retaining columns for temporarily absent symbols.
    pub fn add_raw_chunk_to_panel(
        builder: &mut PanelBuilder,
        batches: Vec<RecordBatch>,
        symbols: &[String],
        start_ms: i64,
        end_ms: i64,
    ) -> Result<()> {
        for symbol in symbols {
            builder.rows.entry(symbol.clone()).or_default();
        }
        for batch in batches {
            builder.add_batch_in_range(&batch, Some(start_ms), Some(end_ms))?;
        }
        Ok(())
    }

    /// `read`, through the on-disk cache. The key covers the source entry, the adapter binary, the
    /// instrument list (new data changes it), the request and the categorical field declarations.
    fn read_cached(&self, id: &str, handle: &SourceHandle, req: &ReadRequest, generation: &Arc<()>) -> Result<(Vec<RecordBatch>, usize)> {
        let entry = &handle.entry;
        let execution = &handle.execution;
        self.registry.read().unwrap().check_panel_sources(id, entry, None)?;
        execution.authorize(id, entry)?;
        if self.fresh_reads {
            let (batches, warnings) = handle.read(id, req)?;
            return Ok((batches, warnings.len()));
        }
        let key = SourceVersion::read(id, handle).and_then(|version| version.read_key(id, req)).map(|key|{
            if !self.legacy_segments && let Some((g,idx))=handle.segment_index.lock().unwrap().as_ref()
                && Arc::ptr_eq(g,generation) {
                return ReadCache::key(&[b"segment-read-v1",key.as_bytes(),idx.snapshot.as_bytes()]);
            }
            key
        });
        let key = match key {
            Ok(k) => Some(k),
            Err(e) => {
                tracing::warn!("source '{}': read cache disabled for this request: {:#}", id, e);
                None
            }
        };
        if let Some(k) = &key {
            let layers = self.registry.read().unwrap();
            layers.check_panel_sources(id, entry, None)?;
            execution.authorize(id, entry)?;
            if let Some(hit) = self.reads.get(k) {
                execution.authorize(id, entry)?;
                tracing::info!("source '{}': read from disk cache", id);
                return Ok(hit);
            }
        }
        self.registry.read().unwrap().check_panel_sources(id, entry, None)?;
        let (batches, warnings) = handle.read(id, req)?;
        if let Some(k) = &key {
            let layers = self.registry.read().unwrap();
            layers.check_panel_sources(id, entry, None)?;
            execution.authorize(id, entry)?;
            if let Err(e) = self.publish_read(k, &batches, warnings.len(), generation) {
                tracing::warn!("source '{}': could not write read cache: {:#}", id, e);
            }
        }
        execution.authorize(id, entry)?;
        Ok((batches, warnings.len()))
    }

    fn publish_read(
        &self,
        key: &str,
        batches: &[RecordBatch],
        warnings: usize,
        generation: &Arc<()>,
    ) -> Result<()> {
        let _put = self.read_put.lock().unwrap();
        let _publish = self.read_publish.read().unwrap();
        if Arc::ptr_eq(generation, &self.factors.generation()) {
            #[cfg(test)]
            if let Some(hook) = &self.read_io_hook {
                hook(ReadIo::Put);
            }
            self.reads.put(key, batches, warnings)?;
        }
        Ok(())
    }

    /// The latest bars of one instrument from an intraday source, as chart candles (`time` = UTC epoch
    /// seconds of the bar open): 1m covers the last 30 days, 5m 120, 1h a year.
    pub fn intraday_candles(&self, source_id: &str, symbol: &str) -> Result<Vec<qb_schema::OhlcvBar>> {
        let handle = self.handle(source_id)?;
        let entry = &handle.entry;
        check_market(symbol, &entry.market)?;
        let span_days = match entry.frequency.as_str() {
            "1m" => 30,
            "5m" => 120,
            _ => 365,
        };
        let inst = handle.instruments(source_id)?;
        let last = inst
            .iter()
            .find(|e| e.symbol == symbol)
            .ok_or_else(|| anyhow!("instrument '{}' has no data in source '{}'", symbol, source_id))?
            .end
            .clone();
        let end = chrono::NaiveDate::parse_from_str(&last, "%Y-%m-%d")?;
        self.intraday_range(source_id,symbol,end-chrono::Duration::days(span_days),end)
    }

    pub fn intraday_range(&self,source_id:&str,symbol:&str,first:chrono::NaiveDate,end:chrono::NaiveDate)->Result<Vec<qb_schema::OhlcvBar>>{
        use arrow_array::Array;
        use arrow_array::cast::AsArray;
        use arrow_array::types::{Float64Type, TimestampMillisecondType};
        let handle=self.handle(source_id)?;
        check_market(symbol,&handle.entry.market)?;
        let start=first.to_string();
        let last=end.to_string();
        let fields = ["open", "high", "low", "close", "volume"].iter().map(|s| s.to_string()).collect();
        let req = ReadRequest { symbols: Some(vec![symbol.to_string()]), start: Some(start), end: Some(last), fields };
        let (batches, _) = handle.read(source_id, &req)?;
        let mut out = Vec::new();
        for b in &batches {
            let ts = b.column_by_name("ts").ok_or_else(|| anyhow!("no ts column"))?.as_primitive::<TimestampMillisecondType>();
            let col = |n: &str| b.column_by_name(n).map(|c| c.as_primitive::<Float64Type>().clone());
            let (o, h, l, c, v) = (col("open"), col("high"), col("low"), col("close"), col("volume"));
            let (Some(o), Some(h), Some(l), Some(c)) = (o, h, l, c) else { bail!("intraday batch lacks OHLC") };
            for i in 0..b.num_rows() {
                if ts.is_null(i) || !(first..=end).contains(&crate::segments::date(ts.value(i))) || c.is_null(i) || !c.value(i).is_finite() {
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
        let _publish = self.read_publish.write().unwrap();
        {
            // Lock order: read_publish -> cache -> factors.
            let mut cache = self.cache.lock().unwrap();
            cache.clear();
            self.factors.clear();
        }
        #[cfg(test)]
        if let Some(hook) = &self.read_io_hook {
            hook(ReadIo::Clear);
        }
        self.reads.clear()
    }

    pub fn source_info(&self, id: &str, probe: bool) -> Result<SourceInfo> {
        if probe && self.source_entry(id)?.kind == SourceKind::Events {
            // Build the usual SourceInfo below, including the failure status if the probe failed.
            self.require_active_source(id).or_else(|error| {
                if error.is::<SourceDisabledError>() { Ok(()) } else { Err(error) }
            })?;
        }
        let (entry, health, handle) = {
            let layers = self.registry.read().unwrap();
            let entry = layers.effective.source(id)?.clone();
            let health = match layers.execution(id).authorize(id, &entry) {
                Ok(_) => layers.health.get(id).cloned().unwrap_or_default(),
                Err(error) => SourceHealth::untrusted(error.downcast::<SourceDisabledError>()?),
            };
            let handle = if !health.status.is_active() {
                None
            } else if probe {
                Some(self.active_handle(id, &layers)?)
            } else {
                self.handles.lock().unwrap().get(id).cloned()
            };
            (entry, health, handle)
        };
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
            categorical_fields: Vec::new(),
            natural_order: None,
            memberships: Vec::new(),
            coverage: None,
            error: None,
            status: health.status,
            status_detail: health.detail,
            conflicting_fields: health.conflicting_fields,
        };
        let Some(h) = handle else { return Ok(info) };
        let cached_desc = h.desc.lock().unwrap().clone();
        let desc = match cached_desc {
            Some(d) => Some(d),
            None if probe => match h.describe(id) {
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
            info.categorical_fields = d.categorical_fields.clone();
            info.natural_order = Some(serde_json::to_value(d.natural_order)?.as_str().unwrap_or_default().to_string());
            info.memberships = d.memberships.clone();
        }
        let cached_inst = h.instruments.lock().unwrap().clone();
        let inst = match cached_inst {
            Some(v) => Some(v),
            None if probe && info.error.is_none() => match h.instruments(id) {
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
        if h.credential_init_failed.load(Ordering::Relaxed) {
            info.status = SourceStatus::Unavailable;
            info.status_detail = Some(CredentialInitError.to_string());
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
                lot_size: e.lot_size,
                tick_size: e.tick_size,
                multiplier: e.multiplier,
                margin_rate: e.margin_rate,
                shortable: e.shortable,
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

    /// Build (or fetch from cache) a native panel for source x universe x [start, end].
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
        Ok(self.factor_panel(source_id, universe, start, end, extra_symbols, fields)?.cached.panel.clone())
    }

    /// Load a panel while retaining its generation for factor-cache lookups.
    pub fn factor_panel(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
    ) -> Result<FactorPanel> {
        self.factor_panel_at(source_id, universe, start, end, extra_symbols, fields, None)
    }

    /// Load or resample to the requested panel timeframe, keeping its factor-cache generation.
    pub fn factor_panel_at(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
        timeframe: Option<Timeframe>,
    ) -> Result<FactorPanel> {
        self.factor_panel_at_with_dividend_warning(
            source_id, universe, start, end, extra_symbols, fields, timeframe,
            &mut DividendWarning::default(),
        )
    }

    /// Build a panel from the explicit definitions supplied to `from_snapshot`.
    /// The request-local adapter uses fresh data for every panel build.
    pub fn factor_panel_from_snapshot(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: &str,
        end: &str,
        extra_symbols: &[String],
        fields: &[String],
        timeframe: Timeframe,
        warning: &mut DividendWarning,
    ) -> Result<FactorPanel> {
        ensure!(matches!(universe, UniverseSel::Frozen { .. }), "snapshot panels require frozen membership");
        self.factor_panel_at_with_dividend_warning(
            source_id, universe, Some(start), Some(end), extra_symbols, fields, Some(timeframe), warning,
        )
    }

    /// Load a panel as part of a request that may build multiple panels.
    pub fn factor_panel_at_with_dividend_warning(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
        timeframe: Option<Timeframe>,
        warning: &mut DividendWarning,
    ) -> Result<FactorPanel> {
        self.factor_panel_with_datasets(source_id, universe, start, end, extra_symbols, fields, timeframe, warning, None)
    }

    /// Build a panel against the same pinned inputs as the other panels in this run.
    pub fn factor_panel_with_datasets(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
        timeframe: Option<Timeframe>,
        warning: &mut DividendWarning,
        pinned: Option<&PinnedDatasets>,
    ) -> Result<FactorPanel> {
        self.factor_panel_with_inputs(source_id, universe, start, end, extra_symbols, fields, timeframe, warning, pinned, None)
    }

    /// Check only in-memory metadata. Probing an adapter here could block behind
    /// a running build. The worker also checks the actual footprint before admission.
    pub fn plan_panel_warm(
        &self, source_id: String, universe: String, start: Option<String>,
        end: Option<String>, timeframe: Option<Timeframe>,
    ) -> Result<Option<PanelKey>> {
        let layers = self.registry.read().unwrap();
        let reg = &layers.effective;
        let source = reg.source(&source_id)?;
        let pool = reg.universe(&universe)?;
        let native = NativeFrequency::parse(&source.frequency)?.timeframe();
        let timeframe = timeframe.or(native).context("explicit timeframe required")?;
        ensure!(!native.is_some_and(|n| n > timeframe), "timeframe finer than source");
        let key = PanelKey {
            source_id, universe, timeframe, start, end, extra_symbols: vec![],
            fields: vec![], datasets: vec![], event_sources: vec![],
        };
        let cache = self.cache.lock().unwrap();
        if cache.entries.contains_key(&key) {
            return Ok(None);
        }
        // Estimate the base columns in MarketPanel::approx_bytes. For unbounded
        // history or dynamic universes prefer observed dimensions, falling back
        // to ten trading years and 1000 instruments on a cold start.
        let sample = cache.entries.iter().find(|(k, _)|
            k.universe == key.universe && k.source_id == key.source_id && k.timeframe == timeframe
        ).map(|(_, (p, _))| &p.panel);
        let symbols = if pool.kind == UniverseKind::Static {
            pool.symbols.len()
        } else {
            sample.map_or(1000, |p| p.n_symbols())
        };
        let bars = match (&key.start, &key.end) {
            (Some(start), Some(end)) => {
                let range = bar_window_bounds(start, end)?;
                let days = ((range.end - range.start) as usize).div_ceil(86_400_000);
                match timeframe {
                    Timeframe::H4 => days * 6,
                    Timeframe::D1 => days,
                    Timeframe::W1 => days.div_ceil(7),
                }
            }
            _ => sample.map_or(match timeframe {
                Timeframe::H4 => 15120, Timeframe::D1 => 2520, Timeframe::W1 => 520,
            }, |p| p.n_dates()),
        };
        let approx_bytes = bars.saturating_mul(symbols.saturating_mul(89).saturating_add(32))
            .saturating_add(symbols.saturating_mul(48));
        if approx_bytes > cache.capacity_bytes / 2 {
            tracing::debug!(approx_bytes, "skipping panel warm above half the cache budget");
            return Ok(None);
        }
        Ok(Some(key))
    }

    pub fn warm_panel(&self, key: PanelKey) -> Result<()> {
        self.load_panel(
            &key.source_id, &UniverseSel::Registered(key.universe), key.start.as_deref(),
            key.end.as_deref(), &[], &[], Some(key.timeframe), &mut DividendWarning::default(),
            None, None, true,
        )?;
        Ok(())
    }

    /// Use the event routing resolved before the run's Dataset and OOS checks.
    pub fn factor_panel_with_inputs(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
        timeframe: Option<Timeframe>,
        warning: &mut DividendWarning,
        pinned: Option<&PinnedDatasets>,
        resolved: Option<&ResolvedEvents>,
    ) -> Result<FactorPanel> {
        self.load_panel(source_id, universe, start, end, extra_symbols, fields, timeframe, warning, pinned, resolved, false)
    }

    fn load_panel(
        &self,
        source_id: &str,
        universe: &UniverseSel,
        start: Option<&str>,
        end: Option<&str>,
        extra_symbols: &[String],
        fields: &[String],
        timeframe: Option<Timeframe>,
        warning: &mut DividendWarning,
        pinned: Option<&PinnedDatasets>,
        resolved: Option<&ResolvedEvents>,
        warming: bool,
    ) -> Result<FactorPanel> {
        let registered_universe = match universe {
            UniverseSel::Registered(id) => Some(id.as_str()),
            _ => None,
        };
        self.require_active_panel_sources(source_id, registered_universe)?;
        ensure!(
            self.fresh_reads == matches!(universe, UniverseSel::Frozen { .. }),
            "frozen universe selection requires a snapshot data manager",
        );
        // Validate a linked clock even on a warm panel hit.
        if !self.legacy_segments && let Some(clock) = self.source_entry(source_id)?.adapter_args
            .get("segment_daily_source").and_then(|v|v.as_str()) {
            self.require_active_source(clock)?;
        }
        let mut source_fields: Vec<String> = fields.iter().filter(|f| !crate::panel::is_bar_field(f)).cloned().collect();
        source_fields.sort();
        source_fields.dedup();
        let mut extras = Vec::new();
        for symbol in extra_symbols {
            if symbol.starts_with("seg_") {
                let idx=self.segment_index(source_id)?;
                let seg=idx.items.values().find(|s|s.segment_id==*symbol).context("unknown_segment")?;
                extras.extend(seg.aliases.iter().map(|a|a.symbol.clone()));
            } else { extras.push(symbol.clone()); }
        }
        extras.sort();
        extras.dedup();
        let (reg, handle, dependency, generation, mut key, native, needs_resample) = {
            let layers = self.registry.read().unwrap();
            let reg = &layers.effective;
            let entry = reg.source(source_id)?;
            ensure!(entry.kind.is_bars(), "event source '{source_id}' cannot be used as the primary bars source");
            let native = NativeFrequency::parse(&entry.frequency)?;
            let native_timeframe = native.timeframe();
            let timeframe = timeframe.or(native_timeframe).ok_or_else(|| PanelLoadError::TimeframeRequired {
                source_id: source_id.into(), frequency: entry.frequency.clone(),
            })?;
            if native_timeframe.is_some_and(|native| native > timeframe) {
                bail!(PanelLoadError::FinerTimeframe { source_id: source_id.into(), timeframe, frequency: entry.frequency.clone() });
            }
            let needs_resample = Some(timeframe) != native_timeframe;
            if needs_resample {
                Exchange::from_market(&entry.market)?;
            }
            let key = PanelKey {
                source_id: source_id.to_string(),
                timeframe,
                universe: match universe {
                    UniverseSel::Registered(id) => id.clone(),
                    UniverseSel::Frozen { snapshot, .. } => snapshot.id.clone(),
                    UniverseSel::Symbols(list) => format!("[{}]", list.join(",")),
                },
                start: start.map(str::to_string),
                end: end.map(str::to_string),
                extra_symbols: extras.clone(),
                fields: source_fields.clone(),
                datasets: Vec::new(),
                event_sources: Vec::new(),
            };
            let generation = self.factors.generation();
            let handle = self.active_handle(source_id, &layers)?;
            let dependency = if let Some(id) = registered_universe {
                let universe = reg.universe(id)?;
                universe.source.as_deref().filter(|id| *id != source_id && universe.kind != UniverseKind::Static)
                    .map(|id| self.active_handle(id, &layers).map(|handle| (id.to_owned(), handle))).transpose()?
            } else {
                None
            };
            (reg.clone(), handle, dependency, generation, key, native, needs_resample)
        };
        let entry = &handle.entry;
        let check_grants = || -> Result<()> {
            handle.execution.authorize(source_id, entry)?;
            if let Some((id, dependency)) = &dependency {
                dependency.execution.authorize(id, &dependency.entry)?;
            }
            Ok(())
        };
        // Resolve requested fields and pin their Parquet files before checking the cache.
        // Describing an adapter and taking the catalog lock can both block.
        let mut desc = None;
        let mut datasets = Vec::new();
        if let Some(dir) = self.datasets_dir().filter(|_| !source_fields.is_empty()) {
            let description = handle.describe(source_id)?;
            let unknown: Vec<_> = source_fields.iter()
                .filter(|field| !description.fields.contains(field) && !description.categorical_fields.contains(field))
                .collect();
            datasets = match pinned {
                Some(pinned) => pinned.project(&unknown)?,
                None => dataset::resolve(dir, &unknown)?,
            };
            key.datasets = datasets.iter().map(|dataset| (dataset.info.id.clone(), dataset.info.sha256.clone())).collect();
            source_fields.retain(|field| !datasets.iter().any(|dataset| dataset.fields.contains(field)));
            desc = Some(description);
        }
        let resolved = match resolved {
            Some(resolved) => resolved,
            None => &self.resolve_event_fields(source_id, &source_fields)?,
        };
        let event_projections = resolved.project(&source_fields);
        source_fields.retain(|field| !resolved.contains_field(field));
        key.event_sources = event_projections.keys().map(|&id| (id.to_owned(), resolved.sources[id].1.clone())).collect();
        // Bound the longest possible absence by the entire roster, never by
        // the requested window. Short sources cannot exceed 63 missing sessions.
        let indexed = !self.legacy_segments && entry.market=="US" &&
            (matches!(entry.frequency.as_str(),"1w"|"15m") ||
             extra_symbols.iter().any(|s|s.starts_with("seg_")) || entry.adapter_args.contains_key("gap_threshold_sessions") ||
             self.frozen_segments.as_ref().is_some_and(|(id,_)|id==source_id) ||
             handle.instruments(source_id).is_ok_and(|rows|{
                 let first=rows.iter().filter_map(|r|r.start.parse::<chrono::NaiveDate>().ok()).min();
                 let last=rows.iter().filter_map(|r|r.end.parse::<chrono::NaiveDate>().ok()).max();
                 first.zip(last).is_some_and(|(a,b)|rows.iter().any(|r|{
                     // A provider may attest positive regular-session closes.
                     // Each pair bounds the gap even if every other day is absent.
                     let mut anchors=Vec::new();
                     for fact in &r.identity_evidence {
                         if fact["event"]!="observed_sessions" || fact["source"]!=source_id || fact["symbol"]!=r.symbol {return true}
                         let Some(days)=fact["days"].as_array() else{return true};
                         for day in days {
                             let Some(d)=day.as_str().and_then(|s|s.parse::<chrono::NaiveDate>().ok()) else{return true};
                             if a<=d && d<=b && crate::segments::session(d){anchors.push(d);}
                         }
                     }
                     anchors.sort_unstable();
                     let mut next=a;
                     for anchor in anchors.into_iter().chain(b.succ_opt()){
                         if next.iter_days().take_while(|d|*d<anchor).filter(|d|crate::segments::session(*d)).nth(63).is_some(){return true}
                         next=anchor.succ_opt().unwrap_or(anchor);
                     }
                     false
                 }))
             }));
        let catalog=indexed.then(||self.segment_index(source_id)).transpose()?;
        if let Some(idx)=&catalog {
            ensure!(Arc::ptr_eq(&generation,&self.factors.generation()),"snapshot_mismatch");
            key.event_sources.push(("__segment_snapshot".into(),idx.snapshot.clone()));
        }
        let check_events = |layers: &RegistryLayers| resolved.check_sources(layers, event_projections.keys().copied());
        let id = (Arc::as_ptr(&generation) as usize, key.clone());
        let flight = {
            let layers = self.registry.read().unwrap();
            layers.check_panel_sources(source_id, entry, registered_universe)?;
            check_grants()?;
            check_events(&layers)?;
            let mut cache = self.cache.lock().unwrap();
            if Arc::ptr_eq(&generation, &self.factors.generation()) {
                if let Some(cached) = cache.get(&key) {
                    return Ok(FactorPanel { cached, generation });
                }
            }
            Flight::join(&mut cache.flights, id.clone(), || {
                self.cache.lock().unwrap_or_else(|e| e.into_inner()).flights.remove(&id);
            })
        };
        let cached = match flight {
            Err(flight) => flight.wait()?,
            Ok(leader) => leader.run(|| {
                let (start_ms, end_exclusive) = match (start, end) {
                    (Some(start), Some(end)) => {
                        let range = bar_window_bounds(start, end)?;
                        (Some(range.start), Some(range.end))
                    }
                    (start, end) => (
                        start.map(|start| bar_window_bound(start, false)).transpose()?,
                        end.map(|end| bar_window_bound(end, true)).transpose()?,
                    ),
                };
                // The read protocol takes inclusive date bounds. Use the UTC dates that
                // overlap the requested instants and enforce the exact window in the builder.
                let date = |millis| chrono::DateTime::from_timestamp_millis(millis).unwrap().date_naive().to_string();
                let input_start = if needs_resample {
                    start_ms.map(|start| input_window_start(start, key.timeframe)).transpose()?
                } else {
                    start_ms
                };
                let start_date = input_start.map(date);
                let end_date = end_exclusive.map(|end| date(end - 1));
                let desc = match desc {
                    Some(desc) => desc,
                    None => handle.describe(source_id)?,
                };
                let t0 = std::time::Instant::now();

                // Which symbols to read, and who is a member when.
                let universe_id = &key.universe;
                let mut membership = None;
                let mut membership_source = None;
                let mut universe_kind = UniverseKind::Static;
                let mut universe_name = None;
                let overlaps = |start: &str, end: Option<&str>| {
                    end_date.as_deref().is_none_or(|bound| start <= bound)
                        && start_date.as_deref().is_none_or(|bound| end.is_none_or(|end| end >= bound))
                };
                let read_symbols = match universe {
                    UniverseSel::Symbols(list) => {
                        for symbol in list {
                            check_market(symbol, &entry.market)?;
                        }
                        Some(list.clone())
                    }
                    UniverseSel::Registered(_) | UniverseSel::Frozen { .. } => {
                        let u = reg.universe(universe_id)?;
                        ensure!(
                            u.market == entry.market,
                            "universe '{}' is in market {} but source '{}' is {}",
                            universe_id, u.market, source_id, entry.market,
                        );
                        universe_kind = u.kind;
                        universe_name = u.name.clone();
                        let member_source = u.source.as_deref().unwrap_or(source_id);
                        let member_handle = dependency.as_ref().map_or(&handle, |(_, dependency)| dependency);
                        match (u.kind, universe) {
                            (UniverseKind::Membership, _) => {
                                let name = u.membership.as_deref().unwrap_or(universe_id);
                                let mut ranges = if let UniverseSel::Frozen { snapshot, .. } = universe {
                                    membership_source = snapshot.membership_source.clone();
                                    snapshot.membership_ranges.as_deref().context("missing frozen membership ranges")?
                                        .iter().filter(|row| overlaps(&row.start, row.end.as_deref())).cloned().collect()
                                } else {
                                    membership_source = Some(MembershipSource { source_id: member_source.into(), name: name.into() });
                                    member_handle.membership(member_source, name)?.iter()
                                        .filter(|row| overlaps(&row.start, row.end.as_deref()))
                                        .map(|row| MembershipRange { symbol: row.symbol.clone(), start: row.start.clone(), end: row.end.clone() })
                                        .collect::<Vec<_>>()
                                };
                                ensure!(!ranges.is_empty(), PanelLoadError::EmptyUniverse { universe_id: universe_id.clone() });
                                ranges.sort_unstable();
                                ranges.dedup();
                                let symbols = ranges.iter().map(|row| row.symbol.clone()).collect();
                                membership = Some(ranges);
                                Some(symbols)
                            }
                            (UniverseKind::All, _) if member_source == source_id => None,
                            (_, UniverseSel::Frozen { snapshot, auxiliary_symbols }) => {
                                Some(auxiliary_symbols.get(&key.timeframe).unwrap_or(&snapshot.symbols).clone())
                            }
                            (UniverseKind::Static, _) => Some(u.symbols.clone()),
                            (UniverseKind::All, _) => Some(member_handle.instruments(member_source)?.iter()
                                .filter(|row| overlaps(&row.start, Some(&row.end)))
                                .map(|row| row.symbol.clone()).collect()),
                        }
                    }
                };
                let members: Option<BTreeSet<_>> = read_symbols.as_ref().map(|symbols| symbols.iter().cloned().collect());
                let membership_by_symbol = membership.as_ref().map(|ranges| {
                    let mut by_symbol: HashMap<&str, Vec<(&str, Option<&str>)>> = HashMap::new();
                    for row in ranges {
                        by_symbol.entry(&row.symbol).or_default().push((&row.start, row.end.as_deref()));
                    }
                    by_symbol
                });
                let read_symbols = read_symbols.map(|mut v| {
                    v.extend(extras.iter().cloned());
                    if let Some(index)=&catalog {
                        let selected:BTreeSet<_>=v.iter().cloned().collect();
                        for seg in index.items.values().filter(|seg|seg.aliases.iter().any(|a|selected.contains(&a.symbol))){
                            v.extend(seg.aliases.iter().map(|a|a.symbol.clone()));
                        }
                    }
                    v.sort();
                    v.dedup();
                    v
                });

                let mut fields: Vec<String> = ["open", "high", "low", "close", "volume"].iter().map(|s| s.to_string()).collect();
                for opt in ["vwap", "dividend", "amount", "split_ratio"] {
                    let read_by_default = matches!(opt, "vwap" | "dividend") || needs_resample;
                    if read_by_default && desc.fields.iter().any(|f| f == opt) && !source_fields.iter().any(|f| f == opt) {
                        fields.push(opt.to_string());
                    }
                }
                let missing: Vec<&String> = source_fields.iter()
                    .filter(|f| !desc.fields.contains(f) && !desc.categorical_fields.contains(f))
                    .collect();
                if let [field] = missing.as_slice() {
                    bail!(PanelLoadError::MissingField {
                        source_id: source_id.into(), field: (*field).clone(),
                        numeric: desc.fields.join(", "), categorical: desc.categorical_fields.join(", "),
                    });
                }
                if !missing.is_empty() {
                    bail!(
                        "source '{}' has no field {} (numeric fields: {}; categorical fields: {})",
                        source_id,
                        missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                        desc.fields.join(", "),
                        desc.categorical_fields.join(", ")
                    );
                }
                fields.extend(source_fields.iter().cloned());
                let track_splits = entry.adjustment == "raw" && desc.fields.iter().any(|field| field == "split_ratio");
                let split_only_for_warning = track_splits && !fields.iter().any(|field| field == "split_ratio");
                if split_only_for_warning {
                    fields.push("split_ratio".into());
                }
                let req = ReadRequest { symbols: read_symbols, start: start_date, end: end_date, fields };
                check_grants()?;
                let (batches, warning_count) = self.read_cached(source_id, &handle, &req, &generation)?;

                // Fine intraday sources share the H4 Arrow layout, preserving the original UTC millis.
                let (mut builder, dividend_warnings) = builder_for_source(
                    source_id, &entry, native.timeframe().unwrap_or(Timeframe::H4), warning, |builder| {
                        for b in &batches {
                            builder.add_batch_in_range(b, input_start, end_exclusive)?;
                        }
                        Ok(())
                    },
                )?;
                let mut segments = crate::segments::Index::default();
                if !self.legacy_segments && entry.market == "US" && matches!(entry.frequency.as_str(),"1d"|"1w") && !builder.rows.is_empty() {
                    for rows in builder.rows.values_mut() {
                        for (_, row) in rows {
                            if row.close <= 0.0 {row.close = f64::NAN;}
                        }
                    }
                    if let Some(idx)=&catalog {
                        for (symbol,days) in &idx.conflicts {
                            ensure!(!builder.rows.get(symbol).is_some_and(|rows|rows.iter().any(|(ms,_)|days.contains(&crate::segments::date(*ms)))),"identity_conflict {symbol}");
                        }
                        segments.threshold=idx.threshold;
                        segments.snapshot=idx.snapshot.clone();
                        segments.input_digest=idx.input_digest.clone();
                        segments.incarnation=idx.incarnation.clone();
                        segments.segment_adjusted=idx.segment_adjusted;
                        let mut ids=BTreeSet::new();
                        for (key,seg) in &idx.items {
                            if seg.aliases.iter().any(|a|builder.rows.get(&a.symbol).is_some_and(|rows|
                                rows.iter().any(|(ms,_)| (a.start..=a.end).contains(&crate::segments::date(*ms))))) {
                                ids.insert(seg.segment_id.as_str());
                                segments.items.insert(key.clone(),seg.clone());
                            }
                        }
                        segments.gaps=idx.gaps.iter().filter(|g|["left_id","right_id"].iter().any(|k|g[*k].as_str().is_some_and(|id|ids.contains(id)))).cloned().collect();
                        {
                            builder.coverage_bars.extend(idx.coverage.iter().map(|d|d.and_hms_opt(0,0,0).unwrap().and_utc().timestamp_millis())
                                .filter(|ms|input_start.is_none_or(|a|*ms>=a)&&end_exclusive.is_none_or(|b|*ms<b)));
                        }
                        segments.bind_dependencies(idx);
                        builder.partition_segments(&segments,end_exclusive)?;
                    }
                }
                if !self.legacy_segments && entry.market=="US" && !matches!(entry.frequency.as_str(),"1d"|"1w")
                    && (indexed || entry.adapter_args.contains_key("segment_daily_source")) {
                    let daily=entry.adapter_args.get("segment_daily_source").and_then(|v|v.as_str()).unwrap_or(source_id);
                    if entry.adapter_args.contains_key("segment_daily_source"){
                        ensure!(daily!=source_id && self.source_entry(daily)?.frequency=="1d","invalid daily reference");
                    }
                    let reference=self.segment_index(daily)?;
                    if daily!=source_id {
                        let linked=self.source_entry(daily)?;
                        ensure!(linked.market==entry.market && linked.currency==entry.currency,"segment_clock_mismatch");
                        for (symbol,rows) in &builder.rows {
                            for (ms,row) in rows {
                                let day=crate::segments::date(*ms);
                                if !row.close.is_finite() || !crate::segments::session(day) ||
                                    !(crate::sessions::Exchange::Us.sessions(day).next().unwrap().start..crate::segments::us_close(day)).contains(ms) {continue}
                                ensure!(reference.coverage.contains(&day) && reference.items.values().filter(|seg|
                                    seg.aliases.iter().any(|a|a.symbol==*symbol && a.start<=day && day<=a.end)).count()==1
                                    && !reference.conflicts.get(symbol).is_some_and(|days|days.contains(&day)),
                                    "segment_clock_mismatch {symbol} {day}");
                            }
                        }
                    }
                    for &day in &reference.coverage {
                        let close=crate::segments::us_close(day);
                        if !crate::segments::session(day) || end_exclusive.is_some_and(|end|close>end) {continue}
                        let open=crate::sessions::Exchange::Us.sessions(day).next().unwrap().start;
                        for bar in (open..close).step_by(14_400_000) {
                            if input_start.is_none_or(|start|bar>=start){builder.coverage_bars.insert(bar);}
                        }
                    }
                    builder.quarantine_publications(&reference,match native {
                        NativeFrequency::Intraday(ms)=>ms, _=>14_400_000,
                    });
                    let mut keep=BTreeSet::new();
                    for (key, original) in &reference.items {
                        let mut seg=original.clone();
                        // A publication during the session leaves completed bars on the old side.
                        if let Some(d)=&seg.dispute && let Some(at)=d.known_ms
                            && let Some(alias)=seg.aliases.last_mut()
                            && builder.rows.get(&alias.symbol).is_some_and(|rows|rows.iter().any(|(ms,r)|
                                crate::segments::date(*ms)==d.day && *ms<at && r.close.is_finite())) {
                            seg.end=d.day;
                            alias.end=d.day;
                        }
                        if seg.dispute.is_none() && let Some(exit)=seg.exit.as_mut()
                            && let Some(at)=exit.known_ms
                            && let Some(alias)=seg.aliases.last_mut()
                            && builder.rows.get(&alias.symbol).is_some_and(|rows|rows.iter().any(|(ms,r)|
                                crate::segments::date(*ms)==exit.day && *ms<at && r.close.is_finite())) {
                            seg.end=exit.day;
                            alias.end=exit.day;
                            exit.stale=0;
                        }
                        if seg.aliases.iter().any(|a|builder.rows.get(&a.symbol).is_some_and(|rows|rows.iter().any(|(ms,r)|{
                            let d=crate::segments::date(*ms);
                            a.start<=d && d<=a.end && r.close.is_finite() && r.close>0.0
                        }))) {
                            keep.insert(seg.segment_id.clone());
                            segments.items.insert(key.clone(),seg.clone());
                        }
                    }
                    segments.gaps=reference.gaps.iter().filter(|gap|["left_id","right_id"].iter().any(|k|gap[*k].as_str().is_some_and(|id|keep.contains(id)))).cloned().collect();
                    segments.bind_dependencies(&reference);
                    segments.snapshot=reference.snapshot.clone();
                    segments.input_digest=reference.input_digest.clone();
                    segments.incarnation=reference.incarnation.clone();
                    segments.threshold=reference.threshold;
                    segments.segment_adjusted=entry.adapter_args.get("segment_adjusted").and_then(|v|v.as_bool()).unwrap_or(false);
                    builder.partition_segments(&segments,end_exclusive)?;
                }
                let observations = if track_splits { builder.split_events() } else { Vec::new() };
                let mut incomplete = Vec::new();
                let resample_warnings = if needs_resample {
                    resample(
                        &mut builder, &entry.market, native, key.timeframe, start_ms,
                        &entry.field_aggregations, &mut incomplete,
                    )?
                } else {
                    0
                };
                let mut panel = builder.finish(
                    source_id,
                    &entry.name,
                    universe_id,
                    &entry.market,
                    entry.adjustment != "raw",
                    |sym, date| {
                        let segment = segments.items.get(sym);
                        let sym = segment.and_then(|item|item.aliases.iter().find(|a|
                            a.start.to_string().as_str()<=date && date<=a.end.to_string().as_str()))
                            .map_or(sym,|a|a.symbol.as_str());
                        if segment.is_some_and(|item| date < item.start.to_string().as_str() || date > item.end.to_string().as_str()) {
                            return false;
                        }
                        if let Some(map) = &membership_by_symbol {
                            if let Some(seg)=segment && seg.aliases.len()>1 {
                                return seg.aliases.iter().any(|a|map.get(a.symbol.as_str()).is_some_and(|ranges|ranges.iter().any(|(start,end)|
                                    *start<=date && *start>=a.start.to_string().as_str() && *start<=a.end.to_string().as_str()
                                        && end.is_none_or(|e|date<=e))));
                            }
                            return map.get(sym).is_some_and(|ranges| {
                                ranges.iter().any(|(start, end)| {
                                    let newly_admitted = segment.is_none_or(|seg| {
                                        !matches!(seg.reason.as_str(), "gap_gt_threshold" | "security_change" | "boundary_unknown")
                                            || *start >= seg.start.to_string().as_str()
                                    });
                                    newly_admitted && *start <= date && end.is_none_or(|end| date <= end)
                                })
                            });
                        }
                        members.as_ref().is_none_or(|members| members.contains(sym))
                    },
                    warning_count + dividend_warnings + resample_warnings,
                )?;
                if !segments.items.is_empty() && panel.timeframe!=Timeframe::W1 {
                    for (&bar,end) in panel.bars.iter().zip(&mut panel.bar_ends){
                        let day=crate::segments::date(bar);
                        let close=crate::segments::us_close(day);
                        if bar<close {*end=(*end).min(close);}
                    }
                }
                if panel.timeframe==Timeframe::H4 && !segments.items.is_empty() {
                    for (member,price) in panel.member.iter_mut().zip(&panel.close) {
                        *member &= price.is_finite();
                    }
                }
                panel.segments = segments;
                // Preserve the native finite-event count used by frozen executions.
                let split_events = observations.iter().filter(|e| e.2.is_finite()).map(|e| e.0).collect();
                for (bar, s, ratio) in observations {
                    if let Some(t) = panel.bars.partition_point(|&start| start <= bar).checked_sub(1)
                        && (bar == panel.bars[t] || (needs_resample && bar < panel.bar_ends[t]))
                    {
                        panel.split_adjustments.push((t, s, ratio));
                    }
                }
                if split_only_for_warning {
                    panel.extra.remove("split_ratio");
                }
                panel.timezone = entry.timezone.clone();
                panel.bars_per_year_override = entry.bars_per_year.get(&key.timeframe).copied();
                if panel.n_symbols() == 0 || panel.n_dates() == 0 {
                    bail!(PanelLoadError::NoBars {
                        source_id: source_id.into(), universe_id: universe_id.clone(),
                        start: start.map(str::to_owned), end: end.map(str::to_owned),
                    });
                }
                for dataset in datasets {
                    dataset.add_to_panel(&mut panel)?;
                }
                let mut event_sources = BTreeMap::new();
                for (&id, fields) in &event_projections {
                    let (handle, _) = &resolved.sources[id];
                    resolved.check_sources(&self.registry.read().unwrap(), [id])?;
                    (|| -> Result<()> {
                        let window = events::Window::new(&panel, &handle.entry)?;
                        let req = window.request(&panel, fields)?;
                        let batches = handle.call(id, |process| process.read(&req))?;
                        events::align_events(&mut panel, &handle.entry, &window, fields, &batches)
                    })().with_context(|| format!("event source '{id}'"))?;
                    event_sources.insert(id.to_owned(), handle.entry.clone());
                }
                tracing::info!(
                    "built panel {}/{}: {} dates x {} symbols in {:.0} ms",
                    source_id,
                    universe_id,
                    panel.n_dates(),
                    panel.n_symbols(),
                    t0.elapsed().as_secs_f64() * 1e3
                );
                let symbols = members.map_or_else(|| panel.symbols.clone(), |members| members.into_iter().collect());
                let universe = UniverseSnapshot {
                    id: universe_id.clone(),
                    kind: universe_kind.as_str().into(),
                    market: entry.market.clone(),
                    name: universe_name,
                    membership_sha256: Some(membership_sha256(&symbols, membership.as_deref())?),
                    symbols,
                    membership_ranges: membership,
                    membership_source,
                };
                let dataset_versions = key.datasets.iter().map(|(id, sha256)| {
                    DatasetSnapshot { id: id.clone(), sha256: sha256.clone() }
                }).collect();
                let mut cached = Arc::new(CachedPanel {
                    panel: Arc::new(panel), hash: OnceLock::new(), universe: Some(universe), datasets: dataset_versions, event_sources, incomplete, split_events,
                });
                let layers = self.registry.read().unwrap();
                layers.check_panel_sources(source_id, entry, registered_universe)?;
                check_grants()?;
                check_events(&layers)?;
                let mut cache = self.cache.lock().unwrap();
                if Arc::ptr_eq(&generation, &self.factors.generation()) {
                    if let Some(existing) = cache.get(&key) {
                        cached = existing;
                    } else {
                        if warming && cached.approx_bytes() > cache.capacity_bytes / 2 {
                            tracing::debug!("skipping oversized warm panel admission");
                        } else {
                            cache.put(key, cached.clone());
                        }
                    }
                }
                Ok(cached)
            })?,
        };
        Ok(FactorPanel { cached, generation })
    }
}

pub fn membership_sha256(symbols: &[String], ranges: Option<&[MembershipRange]>) -> Result<String> {
    let mut value = match ranges {
        Some(ranges) => serde_json::to_value(ranges)?,
        None => serde_json::to_value(symbols)?,
    };
    value.sort_all_objects();
    Ok(sha256_hex(&serde_json::to_vec(&value)?))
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

impl ValidationReport {
    fn new(id: &str) -> Self {
        Self {
            source_id: id.into(),
            ok: false,
            description: None,
            instruments: 0,
            samples: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SampleRead {
    pub what: String,
    pub rows: usize,
    pub millis: u64,
}

impl DataManager {
    /// Describe, list instruments, read samples by symbol and by date, and check them against the standard.
    pub fn validate_source(&self, id: &str, symbols: Option<&[String]>) -> Result<ValidationReport> {
        // Start from a fresh process and empty caches so the check reflects the adapter as built now.
        self.require_active_source(id).map_err(|error| {
            if error.downcast_ref::<SourceDisabledError>().is_some_and(|error| error.status == SourceStatus::Conflict)
                && self.source_entry(id).is_ok_and(|entry| entry.kind == SourceKind::Events)
            {
                anyhow!("{error:#}")
            } else {
                error
            }
        })?;
        let handle = {
            let layers = self.registry.read().unwrap();
            let entry = layers.effective.source(id)?;
            layers.check_source(id)?;
            let handle = Arc::new(SourceHandle::new(entry.clone(), layers.execution(id)));
            let retired = self.handles.lock().unwrap().insert(id.into(), handle.clone());
            drop(layers);
            drop(retired);
            handle
        };
        self.cache.lock().unwrap().clear_source(id);
        let report = validate_source_handle(id, Ok(handle.clone()), symbols);
        handle.execution.authorize(id, &handle.entry)?;
        self.require_active_source(id)?;
        let report = report?;
        if let Some(description) = &report.description
            && self.registry.read().unwrap().effective.sources.values().any(|entry| entry.kind == SourceKind::Events)
        {
            let namespace = self.dataset_registration_descriptions().into_iter()
                .filter_map(|(id, result)| result.ok().map(|desc| (id, desc))).collect();
            check_event_namespace(id, description, &namespace)?;
            let health = SourceHealth::from_description(id, description.clone(), false, &self.dataset_fields_by_owner()?);
            if description.kind == SourceKind::Events && health.status == SourceStatus::Conflict {
                bail!("{}", health.detail.unwrap());
            }
        }
        Ok(report)
    }

    /// Sample a specific entry with a private handle, leaving the effective source and its caches alone.
    #[cfg(test)]
    fn validate_source_entry(&self, id: &str, entry: &SourceEntry, symbols: Option<&[String]>) -> ValidationReport {
        validation_report(id, Ok(Arc::new(SourceHandle::new(entry.clone(), AdapterExecution::GLOBAL))), symbols)
    }
}

fn validation_report(id: &str, handle: Result<Arc<SourceHandle>>, symbols: Option<&[String]>) -> ValidationReport {
    validate_source_handle(id, handle, symbols).unwrap_or_else(|error| {
        let mut report = ValidationReport::new(id);
        report.errors.push(error.to_string());
        report
    })
}

fn push_validation_error(report: &mut ValidationReport, check: &str, error: anyhow::Error) -> Result<()> {
    if error.is::<SourceDisabledError>() {
        return Err(error);
    }
    report.errors.push(format!("{check}: {error:#}"));
    Ok(())
}

fn validate_source_handle(id: &str, handle: Result<Arc<SourceHandle>>, symbols: Option<&[String]>) -> Result<ValidationReport> {
    let mut r = ValidationReport::new(id);
    let (handle, desc) = match handle.and_then(|handle| handle.describe(id).map(|desc| (handle, desc))) {
        Ok(described) => described,
        Err(e) => {
            push_validation_error(&mut r, "describe", e)?;
            return Ok(r);
        }
    };
    for i in validate_description(&desc) {
        r.errors.push(handle.redactor.clean(i.to_string().as_bytes()));
    }
    r.description = Some(desc.clone());
    let list = match handle.instruments(id) {
        Ok(l) => l,
        Err(e) => {
            push_validation_error(&mut r, "instruments", e)?;
            return Ok(r);
        }
    };
    r.instruments = list.len();
    if list.is_empty() {
        r.errors.push("instruments: the adapter lists no instruments".into());
        return Ok(r);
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
    let fields: Vec<String> = desc.fields.iter().chain(&desc.categorical_fields).cloned().collect();
    let mut reads: Vec<(String, ReadRequest)> = picks
        .iter()
        .map(|s| (format!("{} full history", s), ReadRequest { symbols: Some(vec![s.clone()]), fields: fields.clone(), ..Default::default() }))
        .collect();
    if let Some(last) = list.iter().map(|e| e.end.as_str()).max() {
        if let Ok(end) = chrono::NaiveDate::parse_from_str(last, "%Y-%m-%d") {
            let start = (end - chrono::Duration::days(7)).format("%Y-%m-%d").to_string();
            reads.push((
                format!("all instruments {}..{}", start, last),
                ReadRequest { symbols: None, start: Some(start), end: Some(last.to_string()), fields },
            ));
        }
    }
    for (what, req) in reads {
        let what = handle.redactor.clean(what.as_bytes());
        let t = std::time::Instant::now();
        match handle.read(id, &req) {
            Ok((batches, warns)) => {
                let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
                if rows == 0 && req.symbols.is_some() {
                    let kind = if desc.kind.is_bars() { "bars" } else { "events" };
                    r.errors.push(format!("{what}: no {kind} returned"));
                }
                r.samples.push(SampleRead { what: what.clone(), rows, millis: t.elapsed().as_millis() as u64 });
                for w in warns.iter().take(5) {
                    r.warnings.push(format!("{}: {}", what, w));
                }
                if warns.len() > 5 {
                    r.warnings.push(format!("{}: … {} more data-quality warnings", what, warns.len() - 5));
                }
            }
            Err(e) => push_validation_error(&mut r, &what, e)?,
        }
    }
    for m in &desc.memberships {
        if let Err(e) = handle.membership(id, m) {
            let name = handle.redactor.clean(m.as_bytes());
            push_validation_error(&mut r, &format!("membership '{name}'"), e)?;
        }
    }
    r.ok = r.errors.is_empty();
    Ok(r)
}

#[cfg(test)]
mod factor_cache_tests {
    use super::*;
    use crate::registry::UniverseEntry;
    use std::fs;
    use std::sync::mpsc::channel;

    #[test]
    fn source_version_preserves_the_read_v2_key() {
        let id = "legacy";
        let exe = std::env::current_exe().unwrap();
        let entry: SourceEntry = serde_json::from_value(serde_json::json!({
            "name": "Legacy read cache", "market": "US", "frequency": "1d", "timezone": "UTC",
            "currency": "USD", "adjustment": "split", "path": "/unused", "adapter": exe,
            "test_arg": ["one", "two"], "bars_per_year": {"1d": 250.0}
        })).unwrap();
        let handle = SourceHandle::new(entry.clone(), AdapterExecution {
            origin: ExecutionOrigin::Global, grant: None,
        });
        *handle.instruments.lock().unwrap() = Some(Arc::new(serde_json::from_value(serde_json::json!([
            {"symbol": "US:A", "start": "2024-01-01", "end": "2024-06-30"},
            {"symbol": "US:B", "start": "2024-02-01", "end": "2024-12-31"}
        ])).unwrap()));
        *handle.desc.lock().unwrap() = Some(serde_json::from_value(serde_json::json!({
            "market": "US", "frequency": "1d", "timezone": "UTC", "currency": "USD", "adjustment": "split",
            "natural_order": "by_symbol", "fields": ["close"], "categorical_fields": ["sector", "exchange"]
        })).unwrap());
        let req = ReadRequest {
            symbols: Some(vec!["US:A".into()]), start: Some("2024-02-01".into()),
            end: None, fields: vec!["close".into(), "sector".into()],
        };
        let old_key = ReadCache::key(&[
            b"read-v2", b"legacy", toml::to_string(&entry).unwrap().as_bytes(),
            &ReadCache::file_stamp(&exe), b"",
            b"US:A\x002024-01-012024-06-30\x01US:B\x002024-02-012024-12-31\x01",
            &serde_json::to_vec(&req).unwrap(), br#"["sector","exchange"]"#,
        ]);
        assert_eq!(SourceVersion::read(id, &handle).unwrap().read_key(id, &req).unwrap(), old_key);
    }

    fn dsl(expression: &str) -> FactorSource {
        FactorSource::Dsl {
            expression: expression.into(),
        }
    }

    fn matrix(v: f64) -> Result<Vec<f64>> {
        Ok(vec![v])
    }

    fn panel(universe_id: &str, date: &str, symbols: &[&str], v: f64) -> Arc<MarketPanel> {
        let n = symbols.len();
        let mut p = MarketPanel::from_prices(
            vec![date.into()],
            symbols.iter().map(|s| (*s).into()).collect(),
            vec![v; n],
            vec![v; n],
            vec![0.0; n],
            vec![true; n],
        );
        p.universe_id = universe_id.into();
        Arc::new(p)
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Outcome { Success, Error, Panic, Clear }

    fn concurrent_factor(outcome: Outcome) {
        use std::time::{Duration, Instant};
        let timeout = Duration::from_secs(10);
        let cache = Arc::new(FactorCache::new(1024));
        let base = cache.snapshot(panel("u", "2024-01-02", &["US:A"], 1.0));
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = channel();
        let (release, gate) = channel();
        let gate = Arc::new(Mutex::new(gate));
        let mut workers = Vec::new();
        for index in 0..8 {
            let (worker_cache, p, calls, tx) = (cache.clone(), base.clone(), calls.clone(), tx.clone());
            let gate = gate.clone();
            workers.push(std::thread::spawn(move || {
                let result = worker_cache.get_or_compute(&p, &dsl("close"), None, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if index == 0 {
                        gate.lock().unwrap().recv_timeout(timeout).unwrap();
                    }
                    match outcome {
                        Outcome::Error => bail!("shared error"),
                        Outcome::Panic => panic!("leader panic"),
                        _ => matrix(1.0),
                    }
                });
                tx.send(result.map_err(|e| e.to_string())).unwrap();
            }));
            // The table owns one Arc and every participant owns one more.
            let deadline = Instant::now() + timeout;
            while !cache.state.lock().unwrap().flights.values()
                .any(|flight| Arc::strong_count(flight) == index + 2)
            {
                assert!(Instant::now() < deadline, "participant {index} did not join");
                std::thread::yield_now();
            }
        }
        if outcome == Outcome::Clear {
            cache.clear();
            let fresh = cache.snapshot(base.cached.panel.clone());
            assert_eq!(cache.get_or_compute(&fresh, &dsl("close"), None, || matrix(2.0)).unwrap()[0], 2.0);
            cache.clear();
        }
        release.send(()).unwrap();
        let mut first = None;
        for _ in 0..if outcome == Outcome::Panic { 7 } else { 8 } {
            let result = rx.recv_timeout(timeout).expect("waiter was not woken");
            match outcome {
                Outcome::Error => assert_eq!(result.unwrap_err(), "shared error"),
                Outcome::Panic => assert_eq!(result.unwrap_err(), "cache computation aborted"),
                _ => {
                    let value = result.unwrap();
                    assert_eq!(value[0], 1.0);
                    assert!(Arc::ptr_eq(first.get_or_insert(value.clone()), &value));
                }
            }
        }
        for (index, worker) in workers.into_iter().enumerate() {
            assert_eq!(worker.join().is_err(), index == 0 && outcome == Outcome::Panic);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cache.state.lock().unwrap().flights.is_empty());
        if outcome != Outcome::Success {
            assert!(cache.state.lock().unwrap().entries.is_empty());
            assert_eq!(cache.get_or_compute(&base, &dsl("close"), None, || matrix(3.0)).unwrap()[0], 3.0);
        }
    }

    #[test]
    fn flight_preserves_disabled_error_for_waiters() {
        use std::time::Duration;
        let mut flights = HashMap::new();
        let leader = Flight::<usize>::join(&mut flights, 1, || {}).ok().unwrap();
        let flight = flights.get(&1).unwrap().clone();
        let (tx, rx) = channel();
        let mut workers = Vec::new();
        for _ in 0..8 {
            let flight = flight.clone();
            let tx = tx.clone();
            workers.push(std::thread::spawn(move || {
                tx.send(flight.wait().unwrap_err()).unwrap();
            }));
        }
        let error = leader.run(|| Err(SourceDisabledError {
            source_id: "example".into(), status: SourceStatus::Conflict, detail: "disabled".into(),
        }.into())).unwrap_err();
        for error in std::iter::once(error).chain((0..8).map(|_| rx.recv_timeout(Duration::from_secs(10)).unwrap())) {
            let disabled = error.downcast_ref::<SourceDisabledError>().expect("typed disabled error");
            assert_eq!(disabled.source_id, "example");
            assert_eq!(disabled.status, SourceStatus::Conflict);
            assert_eq!(disabled.detail, "disabled");
        }
        for worker in workers { worker.join().unwrap(); }
    }

    #[test]
    fn flight_shares_one_compute() { concurrent_factor(Outcome::Success); }

    #[test]
    fn flight_shares_error_then_retries() { concurrent_factor(Outcome::Error); }

    #[test]
    fn flight_isolates_generations() { concurrent_factor(Outcome::Clear); }

    #[test]
    fn flight_panic_wakes_waiters() { concurrent_factor(Outcome::Panic); }

    #[test]
    fn factor_cache_reuses_arc_and_evicts_least_recently_used() {
        let cache = FactorCache::new(2 * size_of::<f64>());
        let p = cache.snapshot(panel("u", "2024-01-02", &["US:A"], 1.0));
        let a = dsl("close");
        let b = dsl("high");
        let c = dsl("low");
        let first = cache.get_or_compute(&p, &a, None, || matrix(1.0)).unwrap();
        let second = cache.get_or_compute(&p, &b, None, || matrix(2.0)).unwrap();
        let hit = cache
            .get_or_compute(&p, &a, None, || panic!("hit recomputed"))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        cache.get_or_compute(&p, &c, None, || matrix(3.0)).unwrap();
        let hit = cache
            .get_or_compute(&p, &a, None, || panic!("MRU was evicted"))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        let reloaded = cache.get_or_compute(&p, &b, None, || matrix(4.0)).unwrap();
        assert!(!Arc::ptr_eq(&second, &reloaded));
        assert_eq!(reloaded.as_slice(), &[4.0]);
        assert_eq!(cache.state.lock().unwrap().bytes, 2 * size_of::<f64>());
    }

    #[test]
    fn factor_cache_reuses_sorted_coarse_builds_and_misses_when_one_is_rebuilt() {
        let cache = FactorCache::new(1024);
        let snapshot = |timeframe, close| {
            let base = panel("u", "2024-01-05", &["US:A"], close);
            let mut p = (*base).clone();
            p.timeframe = timeframe;
            cache.snapshot(Arc::new(p))
        };
        let main = snapshot(Timeframe::H4, 1.0);
        let daily = snapshot(Timeframe::D1, 2.0);
        let weekly = snapshot(Timeframe::W1, 3.0);
        let source = dsl("tf('1d', close) + tf('1w', close)");
        let first = cache
            .get_or_compute_with_coarse(
                &main,
                &[(Timeframe::D1, &daily), (Timeframe::W1, &weekly)],
                &source,
                None,
                || matrix(5.0),
            )
            .unwrap();
        let hit = cache
            .get_or_compute_with_coarse(
                &main,
                &[(Timeframe::W1, &weekly), (Timeframe::D1, &daily)],
                &source,
                None,
                || panic!("same coarse panel builds recomputed the factor"),
            )
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));

        let weekly_rebuilt = snapshot(Timeframe::W1, 30.0);
        let rebuilt = cache
            .get_or_compute_with_coarse(
                &main,
                &[(Timeframe::D1, &daily), (Timeframe::W1, &weekly_rebuilt)],
                &source,
                None,
                || matrix(32.0),
            )
            .unwrap();
        assert_eq!(rebuilt.as_slice(), &[32.0]);
        assert!(!Arc::ptr_eq(&first, &rebuilt));
    }

    #[test]
    fn factor_cache_skips_disabled_and_oversized_allocations() {
        for budget in [0, size_of::<f64>()] {
            let cache = FactorCache::new(budget);
            let p = cache.snapshot(panel("u", "2024-01-02", &["US:A"], 1.0));
            let a = dsl("close");
            let first = cache
                .get_or_compute(&p, &a, None, || {
                    let mut v = Vec::with_capacity(2);
                    v.push(1.0);
                    Ok(v)
                })
                .unwrap();
            let second = cache.get_or_compute(&p, &a, None, || matrix(2.0)).unwrap();
            assert_eq!(second.as_slice(), &[2.0]);
            assert!(!Arc::ptr_eq(&first, &second));
        }
    }

    #[test]
    fn factor_cache_isolates_order_build_window_extra_symbols_and_ad_hoc_universe() {
        let cache = FactorCache::new(1024);
        let source = dsl("close");
        let base = cache.snapshot(panel("u", "2024-01-02", &["US:A", "US:B"], 1.0));
        let variants = [
            ("u", "2024-01-02", vec!["US:A", "US:B"], 2.0),
            ("u", "2024-01-02", vec!["US:B", "US:A"], 3.0),
            ("u", "2024-01-03", vec!["US:A", "US:B"], 4.0),
            ("u", "2024-01-02", vec!["US:A", "US:B", "US:SPY"], 5.0),
            ("[US:A]", "2024-01-02", vec!["US:A"], 6.0),
        ];
        let fill = |p: &FactorPanel| {
            cache
                .get_or_compute(p, &source, None, || Ok(p.close.clone()))
                .unwrap()
        };
        let first = fill(&base);
        let base_key = FactorKey::new(&base, &[], &source, None).unwrap();
        for (i, (universe, date, symbols, v)) in variants.into_iter().enumerate() {
            let p = cache.snapshot(panel(universe, date, &symbols, v));
            let mut key = FactorKey::new(&p, &[], &source, None).unwrap();
            assert_ne!(&base_key.build.0.as_ptr(), &key.build.0.as_ptr());
            if i > 0 {
                key.build = base_key.build.clone();
                assert!(
                    key != base_key,
                    "panel metadata failed to isolate variant {i}"
                );
            }
            let observed = fill(&p);
            assert_eq!(observed.as_slice(), vec![v; symbols.len()]);
            assert!(!Arc::ptr_eq(&first, &observed));
        }
        assert!(Arc::ptr_eq(&first, &fill(&base)));
    }

    #[test]
    fn data_manager_invalidates_factors_and_rejects_in_flight_publication() {
        let dir =
            std::env::temp_dir().join(format!("qb-factor-invalidation-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut dm = DataManager::open(&dir.join("registry.toml")).unwrap();
        dm.reads = ReadCache::at(dir.join("reads"), 1024);
        dm.factors = FactorCache::new(1024);

        let prices = panel("u", "2024-01-02", &["US:A"], 1.0);
        let factor = dsl("close");
        let mut snapshot = dm.factor_cache().snapshot(prices.clone());
        for action in 0..4 {
            let old = dm
                .factors
                .get_or_compute(&snapshot, &factor, None, || matrix(1.0))
                .unwrap();
            match action {
                0 => {
                    dm.clear_read_cache().unwrap();
                }
                1 => {
                    dm.update_registry(|reg| {
                        reg.universes.insert(
                            "u".into(),
                            UniverseEntry {
                                name: None,
                                market: "US".into(),
                                kind: UniverseKind::Static,
                                symbols: vec!["US:A".into()],
                                source: None,
                                membership: None,
                            },
                        );
                        Ok(())
                    })
                    .unwrap();
                }
                2 => {
                    dm.update_registry(|reg| {
                        reg.sources.insert(
                            "test".into(),
                            SourceEntry {
                                name: "fixture".into(),
                                market: "US".into(),
                                frequency: "1d".into(),
                                timezone: "UTC".into(),
                                currency: "USD".into(),
                                adjustment: "split".into(),
                                path: dir.display().to_string(),
                                adapter: "standard".into(),
                                kind: Default::default(),
                                delay: None,
                                ffill_max_age: None,
                                field_aggregations: Default::default(),
                                bars_per_year: Default::default(),
                                adapter_args: Default::default(),
                            },
                        );
                        Ok(())
                    })
                    .unwrap();
                }
                _ => dm.reload().unwrap(),
            }
            assert!(dm.factors.state.lock().unwrap().entries.is_empty());
            snapshot = dm.factors.snapshot(prices.clone());
            let fresh = dm
                .factors
                .get_or_compute(&snapshot, &factor, None, || matrix(1.0))
                .unwrap();
            assert!(!Arc::ptr_eq(&old, &fresh));
        }

        let factor = dsl("close + 1");
        let (started_tx, started_rx) = channel();
        let (resume_tx, resume_rx) = channel();
        std::thread::scope(|scope| {
            let old = scope.spawn(|| {
                dm.factors
                    .get_or_compute(&snapshot, &factor, None, move || {
                        started_tx.send(()).unwrap();
                        resume_rx.recv().unwrap();
                        matrix(9.0)
                    })
                    .unwrap()
            });
            started_rx.recv().unwrap();
            dm.clear_read_cache().unwrap();
            let current = dm.factors.snapshot(prices);
            let fresh = dm
                .factors
                .get_or_compute(&current, &factor, None, || matrix(2.0))
                .unwrap();
            resume_tx.send(()).unwrap();
            assert_eq!(old.join().unwrap().as_slice(), &[9.0]);
            let reused = dm
                .factors
                .get_or_compute(&current, &factor, None, || panic!("fresh entry replaced"))
                .unwrap();
            assert!(Arc::ptr_eq(&fresh, &reused));
            let stale = dm
                .factors
                .get_or_compute(&snapshot, &factor, None, || matrix(4.0))
                .unwrap();
            assert_eq!(stale.as_slice(), &[4.0]);
        });
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn factor_cache_drops_dead_panel_entries_before_evicting_live_lru() {
        let cache = FactorCache::new(3 * size_of::<f64>());
        let live = cache.snapshot(panel("live", "2024-01-02", &["US:A"], 1.0));
        let dead = cache.snapshot(panel("dead", "2024-01-02", &["US:A"], 2.0));
        let close = dsl("close");
        let retained = cache
            .get_or_compute(&live, &close, None, || matrix(1.0))
            .unwrap();
        cache
            .get_or_compute(&dead, &close, None, || matrix(2.0))
            .unwrap();
        cache
            .get_or_compute(&dead, &dsl("high"), None, || matrix(3.0))
            .unwrap();
        drop(dead);

        let new = cache.snapshot(panel("new", "2024-01-02", &["US:A"], 4.0));
        cache
            .get_or_compute(&new, &close, None, || matrix(4.0))
            .unwrap();
        let hit = cache
            .get_or_compute(&live, &close, None, || panic!("live LRU was evicted"))
            .unwrap();
        assert!(Arc::ptr_eq(&retained, &hit));
        let state = cache.state.lock().unwrap();
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.bytes, 2 * size_of::<f64>());
        assert!(
            state
                .entries
                .keys()
                .all(|key| key.build.0.strong_count() != 0)
        );
    }

    fn read_cache_fixture(name: &str) -> (PathBuf, DataManager) {
        let dir = std::env::temp_dir().join(format!("qb-sources-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut dm = DataManager::open(&dir.join("registry.toml")).unwrap();
        dm.reads = ReadCache::at(dir.join("reads"), 1 << 20);
        dm.cache.get_mut().unwrap().capacity_bytes = 1 << 20;
        dm.update_registry(|registry| {
            registry.sources.insert("test".into(), layer_source(&dir));
            Ok(())
        }).unwrap();
        (dir, dm)
    }

    fn cache_fixture_panel(dm: &DataManager) -> Arc<MarketPanel> {
        let result = panel("u", "2024-01-02", &["US:A"], 1.0);
        dm.cache.lock().unwrap().put(
            PanelKey {
                source_id: "test".into(),
                timeframe: Timeframe::D1,
                universe: "[US:A]".into(),
                start: None,
                end: None,
                extra_symbols: vec![],
                fields: vec![],
                datasets: vec![],
                event_sources: vec![],
            },
            Arc::new(CachedPanel { panel: result.clone(), hash: OnceLock::new(), universe: None, datasets: Vec::new(), event_sources: BTreeMap::new(), incomplete: Vec::new(), split_events: Vec::new() }),
        );
        result
    }

    fn layer_source(path: &Path) -> SourceEntry {
        SourceEntry {
            name: "test".into(),
            market: "US".into(),
            frequency: "1d".into(),
            timezone: "UTC".into(),
            currency: "USD".into(),
            adjustment: "raw".into(),
            path: path.to_str().unwrap().into(),
            adapter: "standard".into(),
            kind: Default::default(),
            delay: None,
            ffill_max_age: None,
            field_aggregations: Default::default(),
            bars_per_year: Default::default(),
            adapter_args: Default::default(),
        }
    }

    fn layer_universe(source: &str) -> UniverseEntry {
        UniverseEntry {
            name: None,
            market: "US".into(),
            kind: UniverseKind::All,
            symbols: vec![],
            source: Some(source.into()),
            membership: None,
        }
    }

    #[cfg(unix)]
    mod reload_tests {
        use super::*;
        use crate::trust::trust_workspace;
        use std::io::{self, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        use std::thread;

        const DEADLINE: Duration = Duration::from_secs(5);

        // The child acknowledges a real describe request before blocking. A second
        // pair of gates lets the test attempt delayed writes after revocation.
        const ADAPTER: &str = r#"#!/bin/sh
    dir=$3
    IFS= read -r request || exit 1
    case "$request" in *'"op":"describe"'*) ;; *) exit 1 ;; esac
    field=current
    if [ -p "$dir/continue" ]; then
        ( IFS= read -r _ < "$dir/late-child" && : > "$dir/child-delayed" ) &
        printf '%s %s\n' "$$" "$!" > "$dir/ready.tmp"
        mv "$dir/ready.tmp" "$dir/ready"
        IFS= read -r field < "$dir/continue" || exit 1
    fi
    printf '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"raw","fields":["close","%s"],"natural_order":"by_time"}}\n' "$field"
    if [ -p "$dir/late-leader" ]; then
        IFS= read -r _ < "$dir/late-leader" && : > "$dir/leader-delayed"
    fi
    "#;

        struct ProbeGate {
            dir: PathBuf,
            proceed: File,
            late_leader: File,
            late_child: File,
        }

        impl ProbeGate {
            fn new(dir: PathBuf) -> Self {
                fs::create_dir(&dir).unwrap();
                let gate = |name: &str| {
                    let path = dir.join(name);
                    assert!(
                        Command::new("mkfifo")
                            .arg(&path)
                            .status()
                            .unwrap()
                            .success()
                    );
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(path)
                        .unwrap()
                };
                Self {
                    proceed: gate("continue"),
                    late_leader: gate("late-leader"),
                    late_child: gate("late-child"),
                    dir,
                }
            }

            fn ready(&self) -> [u32; 2] {
                let path = self.dir.join("ready");
                let raw = wait_for("describe readiness", || fs::read_to_string(&path).ok());
                fs::remove_file(path).unwrap();
                let (leader, child) = raw.trim().split_once(' ').unwrap();
                let leader: u32 = leader.parse().unwrap();
                let child: u32 = child.parse().unwrap();
                assert_eq!(process_group(leader), Some(leader));
                assert_eq!(process_group(child), Some(leader));
                [leader, child]
            }

            fn respond(&mut self, field: &str) {
                writeln!(self.proceed, "{field}").unwrap();
            }

            fn check_delayed_writes(&mut self) {
                writeln!(self.late_leader, "write").unwrap();
                writeln!(self.late_child, "write").unwrap();
                assert!(!self.dir.join("leader-delayed").exists());
                assert!(!self.dir.join("child-delayed").exists());
            }
        }

        fn wait_for<T>(message: &str, mut ready: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + DEADLINE;
            loop {
                if let Some(value) = ready() {
                    return value;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {message}");
                thread::yield_now();
            }
        }

        fn process_group(pid: u32) -> Option<u32> {
            let output = Command::new("/bin/ps")
                .args(["-o", "pgid=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            if output.status.success() {
                Some(
                    std::str::from_utf8(output.stdout.trim_ascii())
                        .unwrap()
                        .parse()
                        .unwrap(),
                )
            } else {
                assert!(output.stdout.is_empty(), "{output:?}");
                None
            }
        }

        fn wait_for_exit([leader, child]: [u32; 2]) {
            wait_for("leader and child PIDs to disappear", || {
                (process_group(leader).is_none() && process_group(child).is_none()).then_some(())
            });
        }

        fn isolated_workspace(test: &str) -> Option<PathBuf> {
            const ROOT: &str = "QB_RELOAD_LOCK_TEST_ROOT";
            static NEXT_WORKSPACE: AtomicUsize = AtomicUsize::new(0);
            if let Some(root) = std::env::var_os(ROOT) {
                return Some(PathBuf::from(root));
            }
            let nonce = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let serial = NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("qb-reload-{}-{nonce}-{serial}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let workspace = root.join("workspace");
            fs::create_dir(&workspace).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{}::{test}", module_path!().split_once("::").unwrap().1),
                    "--nocapture",
                ])
                .env(ROOT, &workspace)
                .env("QB_TRUSTED_WORKSPACES", root.join("trust.json"))
                .env("QB_ADAPTER_PROBE_TIMEOUT_MS", "10000")
                .status()
                .unwrap();
            fs::remove_dir_all(root).unwrap();
            assert!(status.success(), "{test}");
            None
        }

        fn adapter(root: &Path) -> PathBuf {
            let path = root.join("adapter");
            fs::write(&path, ADAPTER).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }

        fn bind_trust(root: &Path, global: &Path) {
            let digest = sha256_hex(&fs::read(root.join("registry.toml")).unwrap());
            trust_workspace(root, global, Some(&digest)).unwrap();
        }

        fn seed_dataset(root: &Path) {
            let seed = root.join("datasets/fixture");
            fs::create_dir_all(&seed).unwrap();
            let metadata = DatasetInfo {
                id: "fixture".into(),
                name: None,
                fields: vec!["fixture_label".into()],
                sha256: "0".repeat(64),
                source: "test".into(),
                row_count: 1,
                created_at: "2024-01-01T00:00:00Z".into(),
                updated_at: "2024-01-01T00:00:00Z".into(),
            };
            fs::write(
                seed.join("dataset.toml"),
                toml::to_string(&metadata).unwrap(),
            )
            .unwrap();
        }

        struct ReloadLockControl {
            manager: Arc<DataManager>,
            process: Arc<AdapterProcessControl>,
            terminated: AtomicUsize,
            reaped: AtomicUsize,
        }

        impl RevocableProcess for ReloadLockControl {
            fn terminate(&self) -> io::Result<bool> {
                assert!(
                    self.manager.reload_lock.try_lock().is_ok(),
                    "reload lock held during terminate"
                );
                let signalled = self.process.terminate()?;
                assert!(signalled, "expected to signal an active group");
                self.terminated.fetch_add(1, Ordering::Relaxed);
                Ok(signalled)
            }

            fn try_reap(&self) -> io::Result<bool> {
                assert!(
                    self.manager.reload_lock.try_lock().is_ok(),
                    "reload lock held during try_reap"
                );
                self.reaped.fetch_add(1, Ordering::Relaxed);
                self.process.try_reap()
            }
        }

        #[test]
        fn revoke_after_blocked_describe_with_reload_lock_released() {
            let Some(workspace) =
                isolated_workspace("revoke_after_blocked_describe_with_reload_lock_released")
            else {
                return;
            };
            let root = workspace.as_path();
            let mut candidate = ProbeGate::new(root.join("candidate"));
            let mut companion = ProbeGate::new(root.join("companion"));
            let exe = adapter(root);
            let global = root.join("global.toml");
            let local = root.join("registry.toml");
            let mut source = layer_source(&candidate.dir);
            source.adapter = exe.display().to_string();
            let mut declared = Registry {
                sources: [("test".into(), source)].into(),
                ..Registry::default()
            };
            declared.write_layer(&local).unwrap();
            bind_trust(root, &global);
            let manager = Arc::new(
                DataManager::open_for_workspace(&global, root, root.join("datasets")).unwrap(),
            );
            let installed = manager.source_entry("test").unwrap();
            let generation = manager.registry.read().unwrap().generation;
            seed_dataset(root);

            // The reload probe closes its group when describe returns. Keep a
            // second real probe blocked so the same observation has a live
            // group to signal and reap through the instrumented control.
            let prepared =
                PreparedDescriptionProbe::new(&exe, &[], companion.dir.to_str().unwrap(), &[]).unwrap();
            let ((mut probe, control), grant) = manager
                .spawn_trusted_process("companion", || {
                    let (probe, process) = prepared.spawn()?;
                    let control = Arc::new(ReloadLockControl {
                        manager: manager.clone(),
                        process,
                        terminated: AtomicUsize::new(0),
                        reaped: AtomicUsize::new(0),
                    });
                    Ok(((probe, control.clone()), control))
                })
                .unwrap();

            thread::scope(|scope| {
                let blocked = scope.spawn(move || probe.describe(DEADLINE + DEADLINE));
                let companion_group = companion.ready();
                let reload = scope.spawn(|| manager.reload());
                let candidate_group = candidate.ready();
                assert!(!reload.is_finished() && !blocked.is_finished());
                assert!(matches!(
                    manager.reload_lock.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                let start = Instant::now();
                let fresh = declared.sources.get_mut("test").unwrap();
                fresh.name = "edited while describe was blocked".into();
                let fresh_path = root.join("fresh");
                fs::create_dir(&fresh_path).unwrap();
                fresh.path = fresh_path.display().to_string();
                declared.write_layer(&local).unwrap();
                candidate.respond("stale");

                let error = reload
                    .join()
                    .unwrap()
                    .unwrap_err()
                    .downcast::<SourceDisabledError>()
                    .unwrap();
                let rejected = start.elapsed();
                assert_eq!(error.source_id, "test");
                assert_eq!(error.status, SourceStatus::Unavailable);
                assert!(error.detail.contains("untrusted"), "{error}");
                assert!(blocked.join().unwrap().is_err());
                wait_for_exit(candidate_group);
                wait_for_exit(companion_group);
                eprintln!(
                    "digest revocation: SourceDisabledError after {rejected:?}, groups {candidate_group:?} and {companion_group:?} gone after {:?}",
                    start.elapsed()
                );
                candidate.check_delayed_writes();
                companion.check_delayed_writes();
            });

            let terminations = control.terminated.load(Ordering::Relaxed);
            let reap_checks = control.reaped.load(Ordering::Relaxed);
            assert_eq!(terminations, 1);
            assert!(reap_checks >= 1);
            eprintln!(
                "reload lock available in {terminations} terminate and {reap_checks} try_reap callbacks"
            );
            assert!(!grant.is_active());
            let layers = manager.registry.read().unwrap();
            assert_eq!(layers.generation, generation);
            assert!(!layers.health.contains_key("test"));
            drop(layers);
            assert_eq!(manager.source_entry("test").unwrap(), installed);

            bind_trust(root, &global);
            manager.reload().unwrap();
            assert_eq!(
                manager.source_entry("test").unwrap(),
                declared.sources["test"]
            );
            assert_eq!(
                manager.describe("test").unwrap().fields,
                ["close", "current"]
            );
            assert!(manager.is_workspace_trusted());
            let disk = Registry::load_local(root, &local).unwrap().unwrap().0;
            assert!(same_declared_registry(
                &manager.local_registry().unwrap(),
                &disk
            ));
        }

        #[test]
        fn reload_retries_changed_digest_up_to_attempt_limit() {
            let Some(workspace) =
                isolated_workspace("reload_retries_changed_digest_up_to_attempt_limit")
            else {
                return;
            };
            let root = workspace.as_path();
            let mut gate = ProbeGate::new(root.join("prices"));
            let global = root.join("global.toml");
            let local = root.join("registry.toml");
            let mut source = layer_source(&gate.dir);
            source.adapter = adapter(root).display().to_string();
            Registry {
                sources: [("test".into(), source)].into(),
                ..Registry::default()
            }
            .write_layer(&global)
            .unwrap();
            // A global probe remains authorized as the local digest changes.
            // Give each on-disk candidate a distinct name and probe result.
            let mut declared = Registry {
                universes: [("pool".into(), layer_universe("test"))].into(),
                ..Registry::default()
            };
            declared.universes.get_mut("pool").unwrap().name = Some("installed".into());
            declared.write_layer(&local).unwrap();
            bind_trust(root, &global);
            let manager =
                DataManager::open_for_workspace(&global, root, root.join("datasets")).unwrap();
            seed_dataset(root);
            let installed_name = || {
                manager.local_registry().unwrap().universes["pool"]
                    .name
                    .clone()
                    .unwrap()
            };

            for exhaust in [false, true] {
                let name = installed_name();
                let generation = manager.registry.read().unwrap().generation;
                let start = Instant::now();
                let mut groups = Vec::new();
                let result = thread::scope(|scope| {
                    let reload = scope.spawn(|| manager.reload());
                    for attempt in 1..=REGISTRY_ATTEMPTS {
                        groups.push(gate.ready());
                        assert!(!reload.is_finished());
                        assert_eq!(
                            installed_name(),
                            name,
                            "published unfinished attempt {attempt}"
                        );
                        assert_eq!(manager.registry.read().unwrap().generation, generation);
                        if exhaust || attempt < REGISTRY_ATTEMPTS {
                            declared.universes.get_mut("pool").unwrap().name =
                                Some(format!("digest-{exhaust}-{attempt}"));
                            declared.write_layer(&local).unwrap();
                            bind_trust(root, &global);
                        }
                        let label = if exhaust { "discarded" } else { "accepted" };
                        gate.respond(&format!("{label}_{attempt}"));
                    }
                    reload.join().unwrap()
                });
                eprintln!(
                    "digest retry: {REGISTRY_ATTEMPTS} probes in {:?}, exhausted={exhaust}",
                    start.elapsed()
                );
                assert!(
                    !gate.dir.join("ready").exists(),
                    "unexpected additional probe"
                );
                for group in groups {
                    wait_for_exit(group);
                }
                let expected =
                    format!("registry changed during all {REGISTRY_ATTEMPTS} reload attempts");
                if exhaust {
                    assert!(result.unwrap_err().to_string().contains(&expected));
                    assert_eq!(installed_name(), name);
                } else {
                    result.unwrap();
                    let disk = Registry::load_local(root, &local).unwrap().unwrap().0;
                    assert!(same_declared_registry(
                        &manager.local_registry().unwrap(),
                        &disk
                    ));
                }
                let layers = manager.registry.read().unwrap();
                assert_eq!(layers.generation, generation + u64::from(!exhaust));
                assert_eq!(
                    layers.health["test"].description.as_ref().unwrap().fields,
                    ["close".to_string(), format!("accepted_{REGISTRY_ATTEMPTS}")]
                );
            }
        }
    }

    #[test]
    fn workspace_registry_cross_layer_references_survive_writes_and_failed_reloads() {
        let (root, _) = read_cache_fixture("layer-reload");
        let root = root.canonicalize().unwrap();
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let global_path = root.join("global.toml");
        let local_path = workspace.join("registry.toml");
        let mut remote = layer_source(&root);
        remote.market = "HK".into();
        let mut global = Registry {
            sources: [("remote".into(), remote)].into(),
            universes: [("local_pool".into(), layer_universe("local"))].into(),
            ..Registry::default()
        };
        global.markets.entry("US".into()).or_default().primary_source = Some("local".into());
        global.write_layer(&global_path).unwrap();
        assert!(DataManager::open(&global_path).is_err());
        assert!(global.save(&global_path).is_err());
        let mut local = Registry {
            sources: [("local".into(), layer_source(Path::new("./data/prices.csv")))].into(),
            universes: [("remote_pool".into(), UniverseEntry { market: "HK".into(), ..layer_universe("remote") })].into(),
            ..Registry::default()
        };
        local.markets.entry("HK".into()).or_default().primary_source = Some("remote".into());
        let write_local = |local: &Registry| fs::write(&local_path, toml::to_string_pretty(local).unwrap()).unwrap();
        write_local(&local);
        let manager = DataManager::open_for_workspace(&global_path, &workspace, workspace.join("datasets")).unwrap();
        let effective = manager.registry();
        assert_eq!(effective.primary_source("US").unwrap(), "local");
        assert_eq!(effective.primary_source("HK").unwrap(), "remote");
        assert_eq!(effective.universes["local_pool"].source.as_deref(), Some("local"));
        assert_eq!(effective.universes["remote_pool"].source.as_deref(), Some("remote"));
        assert_eq!(Path::new(&effective.sources["local"].path), workspace.join("data/prices.csv"));

        let original_local = fs::read(&local_path).unwrap();
        manager.update_registry(|next| {
            next.sources.get_mut("remote").unwrap().name = "new global name".into();
            Ok(())
        }).unwrap();
        let saved_global = fs::read(&global_path).unwrap();
        let declared_global = Registry::read_layer(&global_path).unwrap().unwrap();
        assert_eq!(declared_global.sources.len(), 1);
        assert_eq!(declared_global.universes.len(), 1);
        assert!(!declared_global.markets.contains_key("HK"));
        assert_eq!(fs::read(&local_path).unwrap(), original_local);
        assert!(manager.update_registry(|next| {
            next.sources.remove("remote");
            Ok(())
        }).unwrap_err().to_string().contains("not registered"));
        assert_eq!(fs::read(&global_path).unwrap(), saved_global);

        local.sources.get_mut("local").unwrap().path = "../shared/p.parquet".into();
        write_local(&local);
        manager.reload().unwrap();
        assert_eq!(Path::new(&manager.source_entry("local").unwrap().path), root.join("shared/p.parquet"));
        for adapter in ["./evil.sh", "builtin:parquet"] {
            local.sources.get_mut("local").unwrap().adapter = adapter.into();
            write_local(&local);
            manager.reload().unwrap();
            assert_eq!(manager.source_entry("local").unwrap().adapter,
                workspace.join(adapter.trim_start_matches("./")).display().to_string());
            let info = manager.source_info("local", true).unwrap();
            assert_eq!(info.status, SourceStatus::Unavailable);
            assert!(info.status_detail.unwrap().contains("untrusted"));
            assert!(manager.registry.read().unwrap().health["local"].retry.is_none());
            for _ in 0..2 {
                assert!(manager.describe("local").unwrap_err().is::<SourceDisabledError>());
            }
        }
        fs::remove_file(&local_path).unwrap();
        assert!(manager.reload().unwrap_err().to_string().contains("not registered"));
        assert!(manager.local_registry().is_some());
        assert_eq!(fs::read(&global_path).unwrap(), saved_global);

        global.universes.clear();
        global.markets.clear();
        global.save(&global_path).unwrap();
        let edited_global = fs::read(&global_path).unwrap();
        manager.reload().unwrap();
        assert!(manager.local_registry().is_none());
        assert!(manager.source_entry("local").is_err());
        local.sources.get_mut("local").unwrap().adapter = "standard".into();
        write_local(&local);
        manager.reload().unwrap();
        assert!(manager.source_entry("local").is_ok());
        assert_eq!(fs::read(&global_path).unwrap(), edited_global);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_registry_same_file_stays_global() {
        let (root, _) = read_cache_fixture("layer-same-file");
        let mut source = layer_source(&root);
        source.adapter = "./trusted-global-adapter".into();
        let registry = Registry { sources: [("global".into(), source)].into(), ..Registry::default() };
        let path = root.join("registry.toml");
        registry.save(&path).unwrap();
        let manager = DataManager::open(&path).unwrap().with_local_registry(&root.join(".")).unwrap();
        assert!(manager.local_registry_path().is_none());
        #[cfg(unix)]
        {
            let alias = root.join("global-link.toml");
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            let same = DataManager::open_for_workspace(&alias, &root, root.join("datasets")).unwrap();
            assert!(same.local_registry_path().is_none());
            assert_eq!(same.source_entry("global").unwrap().adapter, "./trusted-global-adapter");
        }
        manager.update_registry(|registry| {
            registry.sources.get_mut("global").unwrap().name = "written".into();
            Ok(())
        }).unwrap();
        assert_eq!(Registry::load(&path).unwrap().sources["global"].name, "written");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn active_source_json_is_byte_compatible_with_the_legacy_shape() {
        let legacy = concat!(
            r#"{"id":"demo","name":"Demo","market":"US","frequency":"1d","timezone":"UTC","currency":"USD","#,
            r#""adjustment":"raw","path":"/fixture","adapter":"standard","fields":[],"natural_order":null,"#,
            r#""memberships":[],"coverage":null,"error":null}"#,
        );
        let source = serde_json::from_str::<SourceInfo>(legacy).unwrap();
        assert!(source.status.is_active());
        assert_eq!(source.status_detail, None);
        assert!(source.conflicting_fields.is_empty());
        assert_eq!(serde_json::to_string(&source).unwrap(), legacy);
    }

    #[test]
    fn source_registration_only_publishes_a_failed_sample_when_forced() {
        let (root, manager) = read_cache_fixture("registration-sampling");
        let old = manager.source_entry("test").unwrap();
        manager.update_registry(|next| {
            next.sources.insert("primary".into(), old.clone());
            next.markets.entry("US".into()).or_default().primary_source = Some("primary".into());
            Ok(())
        }).unwrap();
        let alternate = SourceEntry {
            adapter: root.join("missing-adapter").display().to_string(),
            ..old.clone()
        };
        let before = format!("# preserve this annotation\n\n{}", fs::read_to_string(manager.registry_path()).unwrap());
        fs::write(manager.registry_path(), &before).unwrap();
        let registration = manager.register_source_entry("test", &alternate, true, false).unwrap();
        assert!(!registration.report.ok && !registration.skipped);
        assert_eq!(manager.source_entry("test").unwrap(), old);
        assert_eq!(fs::read_to_string(manager.registry_path()).unwrap(), before);

        let forced = manager.register_source_entry("test", &alternate, true, true).unwrap();
        assert!(!forced.report.ok && !forced.skipped);
        let persisted = Registry::load(manager.registry_path()).unwrap();
        assert_eq!(persisted.sources["test"], alternate);
        assert_eq!(persisted.sources["primary"], old);
        assert_eq!(persisted.markets["US"].primary_source.as_deref(), Some("test"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_registry_shadowed_writes_preserve_handles_and_panel_cache() {
        let (root, _) = read_cache_fixture("layer-shadow");
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let global_path = root.join("global.toml");
        let local_path = workspace.join("registry.toml");
        let manager = DataManager::open(&global_path).unwrap().with_local_registry(&workspace).unwrap();
        assert_eq!(manager.local_registry_path(), Some(workspace.canonicalize().unwrap().join("registry.toml").as_path()));
        assert!(manager.local_registry().is_none());
        let mut local = Registry {
            sources: [("test".into(), layer_source(Path::new("local-bars")))].into(),
            universes: [("pool".into(), layer_universe("test"))].into(),
            ..Registry::default()
        };
        local.markets.entry("US".into()).or_default().primary_source = Some("test".into());
        let local_text = toml::to_string_pretty(&local).unwrap();
        fs::write(&local_path, &local_text).unwrap();
        manager.reload().unwrap();
        let handle = manager.handle("test").unwrap();
        let cached = cache_fixture_panel(&manager);
        let generation = manager.factors.generation();
        let (_, warnings) = manager.update_registry_with_warnings(|global| {
            global.sources.insert("test".into(), layer_source(&root));
            global.universes.insert("pool".into(), UniverseEntry {
                name: Some("global pool".into()),
                ..layer_universe("test")
            });
            global.markets.entry("US".into()).or_default().default_benchmark = Some("US:SPY".into());
            Ok(())
        }).unwrap();
        assert_eq!(warnings.len(), 3);
        for (warning, expected) in warnings.iter().zip(["source 'test'", "universe 'pool'", "market 'US'"]) {
            assert!(warning.starts_with(expected) && warning.contains("shadowed"), "{warning}");
        }
        assert!(manager.is_source_shadowed("test") && manager.is_universe_shadowed("pool") && manager.is_market_shadowed("US"));
        let mut invalid = manager.global_registry().sources["test"].clone();
        invalid.adapter = root.join("no-adapter").display().to_string();
        assert!(!manager.validate_source_entry("test", &invalid, None).ok);
        assert!(Arc::ptr_eq(&handle, &manager.handle("test").unwrap()));
        assert!(Arc::ptr_eq(&generation, &manager.factors.generation()));
        assert!(Arc::ptr_eq(&cached, &manager.cache.lock().unwrap().entries.values().next().unwrap().0.panel));
        assert!(manager.source_entry("test").unwrap().path.ends_with("/workspace/local-bars"));
        assert_eq!(Registry::load(&global_path).unwrap().universes["pool"].name.as_deref(), Some("global pool"));
        assert_eq!(fs::read_to_string(&local_path).unwrap(), local_text);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn total_return_suppresses_source_dividends_before_resampling_and_deriving_returns() {
        use arrow_array::{Date32Array, Float64Array, StringArray};
        use arrow_ipc::writer::StreamWriter;
        use std::os::unix::fs::PermissionsExt;

        let (dir, dm) = read_cache_fixture("dividend-adjustments");
        let bars = dir.join("bars");
        fs::create_dir(&bars).unwrap();
        let adapter = bars.join("fixture-adapter");
        fs::write(&adapter, r#"#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'"op":"describe"'*)
            printf '%s\n' '{"ok":true,"result":{"market":"US","frequency":"1d","timezone":"UTC","currency":"USD","adjustment":"raw","fields":["open","high","low","close","volume","dividend"],"natural_order":"by_time"}}'
            ;;
        *'"op":"instruments"'*)
            printf '%s\n' '{"ok":true,"result":[{"symbol":"US:A","start":"2024-01-02","end":"2024-01-12"}]}'
            ;;
        *'"op":"read"'*)
            printf '%s\n' '{"ok":true,"stream":true}'
            cat "$3/bars.arrow"
            ;;
    esac
done
"#).unwrap();
        fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
        let fields = ["open", "high", "low", "close", "volume", "dividend"].map(str::to_owned);
        let schema = qb_adapter_sdk::bar_schema(true, &fields);
        let prices = Arc::new(Float64Array::from(vec![100.0, 99.0, 99.0, 100.0, 100.0]));
        let batch = RecordBatch::try_new(schema.clone(), vec![
            Arc::new(StringArray::from(vec!["US:A"; 5])),
            Arc::new(Date32Array::from(vec![19_724, 19_725, 19_727, 19_730, 19_734])),
            prices.clone(), prices.clone(), prices.clone(), prices,
            Arc::new(Float64Array::from(vec![10.0; 5])),
            Arc::new(Float64Array::from(vec![0.0, 2.0, 0.0, 1.0, 0.0])),
        ]).unwrap();
        let mut writer = StreamWriter::try_new(fs::File::create(bars.join("bars.arrow")).unwrap(), &schema).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
        dm.update_registry(|reg| {
            let mut source = reg.sources["test"].clone();
            source.path = bars.display().to_string();
            source.adapter = adapter.display().to_string();
            for adjustment in ["raw", "split", "total_return"] {
                source.adjustment = adjustment.into();
                reg.sources.insert(adjustment.into(), source.clone());
            }
            Ok(())
        }).unwrap();

        let universe = UniverseSel::Symbols(vec!["US:A".into()]);
        for timeframe in [Timeframe::D1, Timeframe::W1] {
            let load = |adjustment| {
                dm.factor_panel_at(adjustment, &universe, None, None, &[], &[], Some(timeframe)).unwrap()
            };
            let total = load("total_return");
            assert!(total.dividend.iter().all(|&d| d == 0.0));
            assert!(!total.has_dividends);
            let (open, next_open, close, next_close) = match timeframe {
                Timeframe::D1 => (100.0, 99.0, 100.0, 99.0),
                Timeframe::W1 => (100.0, 100.0, 99.0, 100.0),
                _ => unreachable!(),
            };
            assert_eq!(total.ret[1], next_close / close - 1.0);
            assert_eq!(total.open_to_next_open_ret[0], next_open / open - 1.0);
            assert_eq!(total.close_to_next_close_ret[0], next_close / close - 1.0);

            let dividend = if timeframe == Timeframe::D1 { 2.0 } else { 1.0 };
            for adjustment in ["raw", "split"] {
                let panel = load(adjustment);
                assert!(panel.has_dividends);
                assert_eq!(panel.dividend[1], dividend);
                assert_eq!(panel.price_adjusted, adjustment == "split");
                assert_eq!(total.quality_warnings, panel.quality_warnings + 1);
                assert_eq!(panel.ret[1], (next_close + dividend) / close - 1.0);
                assert_eq!(panel.open_to_next_open_ret[0], (next_open + dividend) / open - 1.0);
                assert_eq!(panel.close_to_next_close_ret[0], (next_close + dividend) / close - 1.0);
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    fn hit_fixture_panel(dm: &DataManager) -> Arc<MarketPanel> {
        dm.panel(
            "test",
            &UniverseSel::Symbols(vec!["US:A".into()]),
            None,
            None,
            &[],
        )
        .unwrap()
    }

    fn cached_bars() -> Vec<RecordBatch> {
        use arrow_array::{Date32Array, Float64Array, StringArray};
        vec![
            RecordBatch::try_new(
                qb_adapter_sdk::bar_schema(true, &["close".to_string()]),
                vec![
                    Arc::new(StringArray::from(vec!["US:A"])),
                    Arc::new(Date32Array::from(vec![19_724])),
                    Arc::new(Float64Array::from(vec![1.25])),
                ],
            )
            .unwrap(),
        ]
    }

    #[test]
    fn snapshot_hash_is_shared_by_same_panel_key() {
        let (dir, dm) = read_cache_fixture("snapshot");
        let _panel = cache_fixture_panel(&dm);
        let acquire = || dm.factor_panel("test", &UniverseSel::Symbols(vec!["US:A".into()]), None, None, &[], &[]).unwrap();
        let first = acquire();
        let second = acquire();
        assert!(first.cached.hash.get().is_none());
        assert!(Arc::ptr_eq(&first.cached, &second.cached));
        let hash = first.snapshot_hash();
        assert!(std::ptr::eq(hash, second.snapshot_hash()));
        assert!(std::ptr::eq(hash, first.snapshot_hash()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sparse_end_metadata_survives_hits_replacement_and_eviction_accounting() {
        let (dir, dm) = read_cache_fixture("resampled-tail-cache");
        let panel = cache_fixture_panel(&dm);
        let mut cache = dm.cache.lock().unwrap();
        let key = cache.entries.keys().next().unwrap().clone();
        let resident = |incomplete| Arc::new(CachedPanel {
            panel: panel.clone(),
            hash: OnceLock::new(),
            universe: None,
            datasets: Vec::new(),
            event_sources: BTreeMap::new(),
            incomplete,
            split_events: Vec::new(),
        });
        let short = resident(vec![IncompleteBar { index: 0, observed_end: 50, nominal_end: 60 }]);
        let size = short.approx_bytes();
        assert!(size > panel.approx_bytes());
        cache.capacity_bytes = size;
        cache.put(key.clone(), short.clone());
        assert_eq!(cache.used_bytes, size);
        let hit = cache.get(&key).unwrap();
        assert!(Arc::ptr_eq(&short, &hit));
        let query = FactorPanel { cached: hit, generation: dm.factors.generation() };
        assert_eq!(query.incomplete_bar_ends(0, false), Some((50, 60)));
        assert_eq!(query.incomplete_bar_ends(0, true), None);
        cache.put(key.clone(), resident(Vec::new()));
        assert_eq!(cache.used_bytes, panel.approx_bytes());
        cache.put(key.clone(), short.clone());
        let mut other = key.clone();
        other.source_id = "other".into();
        cache.put(other.clone(), short);
        assert!(!cache.entries.contains_key(&key));
        assert_eq!(cache.used_bytes, size);
        cache.clear_source(&other.source_id);
        assert_eq!(cache.used_bytes, 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn daily_panel_cache_hit_is_isolated_by_timeframe() {
        let (dir, dm) = read_cache_fixture("timeframe");
        let daily = cache_fixture_panel(&dm);
        let mut intraday = (*daily).clone();
        intraday.timeframe = Timeframe::H4;
        {
            let mut cache = dm.cache.lock().unwrap();
            let mut key = cache.entries.keys().next().unwrap().clone();
            key.timeframe = Timeframe::H4;
            cache.put(key, Arc::new(CachedPanel { panel: Arc::new(intraday), hash: OnceLock::new(), universe: None, datasets: Vec::new(), event_sources: BTreeMap::new(), incomplete: Vec::new(), split_events: Vec::new() }));
            assert_eq!(cache.entries.len(), 2);
        }
        assert!(Arc::ptr_eq(&daily, &hit_fixture_panel(&dm)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn panel_cache_hits_while_read_cache_is_writing() {
        use std::time::Duration;
        let (dir, mut dm) = read_cache_fixture("write");
        let expected = cache_fixture_panel(&dm);
        let checkpoint = Duration::from_secs(5);
        let (entered_tx, entered_rx) = channel();
        let (resume_tx, resume_rx) = channel();
        let resume_rx = Mutex::new(resume_rx);
        dm.read_io_hook = Some(Box::new(move |io| {
            if io == ReadIo::Put {
                entered_tx.send(()).unwrap();
                resume_rx.lock().unwrap().recv_timeout(checkpoint).unwrap();
            }
        }));
        std::thread::scope(|scope| {
            let generation = dm.factors.generation();
            let dm = &dm;
            let write =
                scope.spawn(move || dm.publish_read("write", &cached_bars(), 2, &generation));
            entered_rx.recv_timeout(checkpoint).unwrap();

            let (hit_tx, hit_rx) = channel();
            scope.spawn(move || hit_tx.send(hit_fixture_panel(dm)).unwrap());
            let hit = hit_rx.recv_timeout(checkpoint);
            resume_tx.send(()).unwrap();
            assert!(Arc::ptr_eq(
                &hit.expect("panel cache hit waited for disk"),
                &expected
            ));
            write.join().unwrap().unwrap();
        });
        assert_eq!(dm.reads.get("write").unwrap(), (cached_bars(), 2));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clearing_disk_allows_panel_hits_and_rejects_old_read_publication() {
        use std::time::Duration;
        let (dir, mut dm) = read_cache_fixture("clear");
        cache_fixture_panel(&dm);
        let stale = dm.factors.generation();
        dm.reads.put("before", &cached_bars(), 1).unwrap();
        let checkpoint = Duration::from_secs(5);
        let (entered_tx, entered_rx) = channel();
        let (resume_tx, resume_rx) = channel();
        let resume_rx = Mutex::new(resume_rx);
        dm.read_io_hook = Some(Box::new(move |io| {
            if io == ReadIo::Clear {
                entered_tx.send(()).unwrap();
                resume_rx.lock().unwrap().recv_timeout(checkpoint).unwrap();
            }
        }));
        std::thread::scope(|scope| {
            let clear = scope.spawn(|| dm.clear_read_cache());
            entered_rx.recv_timeout(checkpoint).unwrap();
            assert!(!Arc::ptr_eq(&dm.factors.generation(), &stale));
            assert!(dm.read_publish.try_read().is_err());
            assert_eq!(dm.read_cache_stats().files, 1);

            let (attempt_tx, attempt_rx) = channel();
            let (put_tx, put_rx) = channel();
            let dm = &dm;
            scope.spawn(move || {
                attempt_tx.send(()).unwrap();
                dm.publish_read("old", &cached_bars(), 1, &stale).unwrap();
                put_tx.send(()).unwrap();
            });
            attempt_rx.recv_timeout(checkpoint).unwrap();

            let (hit_tx, hit_rx) = channel();
            scope.spawn(move || {
                let fresh = cache_fixture_panel(dm);
                hit_tx
                    .send(Arc::ptr_eq(&fresh, &hit_fixture_panel(dm)))
                    .unwrap();
            });
            let hit = hit_rx.recv_timeout(checkpoint);
            resume_tx.send(()).unwrap();
            assert!(hit.expect("panel cache hit waited for disk"));
            assert_eq!(clear.join().unwrap().unwrap().files, 0);
            put_rx.recv_timeout(checkpoint).unwrap();
            assert_eq!(dm.read_cache_stats().files, 0);
            assert!(dm.reads.get("old").is_none());
        });
        dm.publish_read("fresh", &cached_bars(), 1, &dm.factors.generation())
            .unwrap();
        assert_eq!(dm.reads.get("fresh").unwrap(), (cached_bars(), 1));
        fs::remove_dir_all(dir).unwrap();
    }
}
