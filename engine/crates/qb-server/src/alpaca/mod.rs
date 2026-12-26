mod client;
mod snapshot;

use self::{
    client::{Account, AlpacaClient, Asset, Credentials, Failure, Frequency, VendorBar},
    snapshot::{Coverage, Observation, Snapshot, check_bar, latest_coverage, managed_path},
};
use crate::{EngineState, research::RequestActor};
use axum::{Json, Router, extract::State, routing::get};
use chrono::{DateTime, Days, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::America::New_York;
use qb_data::registry::SourceEntry;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::BufRead,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};
use tokio::{sync::Notify, task::JoinHandle};
use zeroize::Zeroizing;

const SIP_DELAY: Duration = Duration::minutes(16);
const CALENDAR_RETRY: Duration = Duration::minutes(5);
const BATCH_SIZE: usize = 40;
const MAX_PAGES: usize = 2048;
const CONTROL_LIMIT: usize = 4096;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    #[default]
    Curated,
    WholeMarket,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    scope: Scope,
    #[serde(default)]
    account: Account,
    #[serde(default)]
    frequency: Frequency,
    since: NaiveDate,
}

#[derive(Deserialize, Serialize)]
struct CuratedList {
    name: String,
    description: String,
    symbols: Vec<String>,
}

static CURATED: LazyLock<Vec<CuratedList>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../data/alpaca-curated.json"))
        .expect("invalid curated lists")
});

impl Settings {
    fn entry(&self, path: &Path) -> SourceEntry {
        let settings =
            toml::Value::try_from(self).expect("managed source settings are serializable");
        SourceEntry {
            name: format!("Alpaca US {}", self.frequency.code()),
            market: "US".into(),
            frequency: self.frequency.code().into(),
            timezone: "America/New_York".into(),
            currency: "USD".into(),
            adjustment: "raw".into(),
            path: path.to_string_lossy().into_owned(),
            adapter: "standard".into(),
            kind: Default::default(),
            delay: None,
            ffill_max_age: None,
            field_aggregations: Default::default(),
            bars_per_year: Default::default(),
            adapter_args: BTreeMap::from([
                ("layout".into(), toml::Value::String("per_symbol".into())),
                ("orrery_alpaca_v1".into(), settings),
            ]),
        }
    }

    fn from_entry(root: &Path, id: &str, entry: &SourceEntry) -> Option<Self> {
        let path = managed_path(root, id, entry)?;
        let settings: Self = entry
            .adapter_args
            .get("orrery_alpaca_v1")?
            .clone()
            .try_into()
            .ok()?;
        (settings.entry(&path) == *entry).then_some(settings)
    }

    fn valid(&self, now: DateTime<Utc>) -> bool {
        let today = now.with_timezone(&New_York).date_naive();
        let earliest = match self.frequency {
            Frequency::Daily => NaiveDate::from_ymd_opt(2016, 1, 1).unwrap(),
            _ => today - Days::new(30),
        };
        (earliest..=today).contains(&self.since)
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum StateValue {
    NeedsCredentials,
    Pending,
    Running,
    Ready,
    Partial,
    Failed,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct SymbolFailure {
    symbol: String,
    error: Failure,
}

#[derive(Clone, Serialize)]
struct Status {
    source_id: String,
    settings: Settings,
    state: StateValue,
    last_success: Option<DateTime<Utc>>,
    next_run: Option<DateTime<Utc>>,
    error: Option<Failure>,
    failed: Vec<SymbolFailure>,
    successful_symbols: usize,
}

struct Job {
    status: Status,
    credentials: Option<Arc<Credentials>>,
    last_daily: Option<NaiveDate>,
    calendar: BTreeSet<NaiveDate>,
    pending: bool,
    running: bool,
    published: bool,
}

impl Job {
    fn new(id: String, settings: Settings) -> Self {
        Self {
            status: Status {
                source_id: id,
                settings,
                state: StateValue::NeedsCredentials,
                last_success: None,
                next_run: None,
                error: None,
                failed: Vec::new(),
                successful_symbols: 0,
            },
            credentials: None,
            last_daily: None,
            calendar: BTreeSet::new(),
            pending: false,
            running: false,
            published: false,
        }
    }
}

pub(crate) struct RefreshService {
    root: PathBuf,
    client: AlpacaClient,
    jobs: Mutex<BTreeMap<String, Job>>,
    wake: Notify,
}

impl RefreshService {
    pub(crate) fn new(
        state_dir: &Path,
        registry: &qb_data::registry::Registry,
    ) -> anyhow::Result<Self> {
        let root = state_dir.join("alpaca");
        Ok(Self::with_client(root, registry, AlpacaClient::new()?))
    }

    fn with_client(
        root: PathBuf,
        registry: &qb_data::registry::Registry,
        client: AlpacaClient,
    ) -> Self {
        let jobs = registry
            .sources
            .iter()
            .filter_map(|(id, entry)| {
                let settings = Settings::from_entry(&root, id, entry)?;
                let mut job = Job::new(id.clone(), settings);
                job.published = true;
                job.status.last_success = latest_coverage(Path::new(&entry.path))
                    .ok()
                    .flatten()
                    .map(|coverage| coverage.finished_at);
                Some((id.clone(), job))
            })
            .collect();
        Self {
            root,
            client,
            jobs: Mutex::new(jobs),
            wake: Notify::new(),
        }
    }

    fn connect(
        &self,
        id: &str,
        settings: Option<Settings>,
        credentials: Credentials,
        now: DateTime<Utc>,
    ) -> bool {
        if !valid_source(id) {
            return false;
        }
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(job) = jobs.get(id)
            && (job.running
                || settings
                    .as_ref()
                    .is_some_and(|settings| settings != &job.status.settings))
        {
            return false;
        }
        let job = match jobs.entry(id.into()) {
            std::collections::btree_map::Entry::Occupied(job) => job.into_mut(),
            std::collections::btree_map::Entry::Vacant(job) => {
                let Some(settings) = settings.filter(|settings| settings.valid(now)) else {
                    return false;
                };
                job.insert(Job::new(id.into(), settings))
            }
        };
        let startup = job.credentials.is_none();
        job.credentials = Some(Arc::new(credentials));
        if startup {
            job.pending = true;
            job.status.state = StateValue::Pending;
            job.status.next_run = Some(now);
        }
        self.wake.notify_one();
        true
    }

    fn disconnect(&self, id: &str) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(job) = jobs.get_mut(id) else {
            return false;
        };
        job.credentials = None;
        job.pending = false;
        job.status.state = StateValue::NeedsCredentials;
        job.status.next_run = None;
        true
    }

    fn queue(&self, id: &str, now: DateTime<Utc>) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(job) = jobs.get_mut(id) else {
            return false;
        };
        if job.credentials.is_none() || job.running {
            return false;
        }
        job.pending = true;
        job.status.state = StateValue::Pending;
        job.status.next_run = Some(now);
        self.wake.notify_one();
        true
    }

    fn take_due(&self, now: DateTime<Utc>) -> Option<Work> {
        let mut jobs = self.jobs.lock().unwrap();
        let job = jobs
            .values_mut()
            .filter(|job| {
                !job.running
                    && job.credentials.is_some()
                    && job.status.next_run.is_some_and(|next| next <= now)
            })
            .min_by_key(|job| job.status.next_run)?;
        let work = Work {
            id: job.status.source_id.clone(),
            settings: job.status.settings.clone(),
            credentials: job.credentials.as_ref().unwrap().clone(),
            last_daily: job.last_daily,
            fetch: job.pending || job.status.settings.frequency.minutes().is_some(),
            published: job.published,
            now,
        };
        job.pending = false;
        job.running = true;
        job.status.state = StateValue::Running;
        job.status.next_run = None;
        Some(work)
    }

    fn finish(&self, work: Work, result: Finished, now: DateTime<Utc>) {
        let retry_calendar =
            work.settings.frequency == Frequency::Daily && result.calendar.is_none();
        let mut jobs = self.jobs.lock().unwrap();
        let job = jobs.get_mut(&work.id).expect("refresh job exists");
        job.running = false;
        if let Some(calendar) = result.calendar {
            job.calendar = calendar;
        }
        if let Some(date) = result.daily_slot {
            job.last_daily = Some(date);
        }
        match result.outcome {
            Some(Ok(batch)) => {
                job.status.state = if batch.failed.is_empty() {
                    StateValue::Ready
                } else {
                    StateValue::Partial
                };
                if batch.successes > 0 {
                    job.status.last_success = Some(now);
                    job.published = true;
                }
                job.status.successful_symbols = batch.successes;
                job.status.failed = batch.failed;
                job.status.error = None;
            }
            Some(Err(batch)) => {
                job.status.state = StateValue::Failed;
                job.status.error = Some(batch.error);
                job.status.successful_symbols = 0;
                job.status.failed = batch.failed;
            }
            None if matches!(job.status.state, StateValue::Running) => {
                job.status.state = match (job.status.error, job.status.failed.is_empty()) {
                    (Some(_), _) => StateValue::Failed,
                    (None, false) => StateValue::Partial,
                    (None, true) => StateValue::Ready,
                };
            }
            None => {}
        }
        if job.credentials.is_none() {
            job.status.state = StateValue::NeedsCredentials;
            return;
        }
        if job.status.error == Some(Failure::Authentication) {
            job.credentials = None;
            return;
        }
        if retry_calendar {
            job.pending = work.fetch;
            job.status.next_run = Some(now + CALENDAR_RETRY);
            return;
        }
        job.status.next_run = Some(match job.status.settings.frequency.minutes() {
            Some(minutes) => now + Duration::minutes(minutes.max(5)),
            None => {
                next_daily(&job.calendar, job.last_daily, work.now).unwrap_or(now + CALENDAR_RETRY)
            }
        });
    }

    async fn tick(&self, st: &EngineState, now: DateTime<Utc>) -> bool {
        let Some(work) = self.take_due(now) else {
            return false;
        };
        let result = self.run(st, &work).await;
        self.finish(work, result, Utc::now());
        true
    }

    async fn run(&self, st: &EngineState, work: &Work) -> Finished {
        let today = work.now.with_timezone(&New_York).date_naive();
        let mut calendar = None;
        let due = if work.settings.frequency == Frequency::Daily {
            let dates = match self
                .client
                .calendar(
                    &work.credentials,
                    work.settings.account,
                    today,
                    today + Days::new(14),
                )
                .await
            {
                Ok(sessions) => sessions
                    .into_iter()
                    .map(|session| session.date)
                    .collect::<BTreeSet<_>>(),
                Err(error) => {
                    return Finished {
                        outcome: Some(Err(error.into())),
                        calendar,
                        daily_slot: None,
                    };
                }
            };
            let due = dates.contains(&today) && work.now >= close_slot(today);
            calendar = Some(dates);
            due
        } else {
            false
        };
        let daily_slot = due.then_some(today);
        let outcome = if work.fetch || (due && work.last_daily != Some(today)) {
            Some(self.download(st, work, due).await)
        } else {
            None
        };
        Finished {
            outcome,
            calendar,
            daily_slot,
        }
    }

    async fn download(
        &self,
        st: &EngineState,
        work: &Work,
        include_today: bool,
    ) -> Result<Batch, BatchError> {
        // The previous New York date can still overlap the SIP delay just after midnight.
        let delayed_end = work.now - SIP_DELAY;
        let end = match work.settings.frequency {
            Frequency::Daily if !include_today => {
                midnight(work.now.with_timezone(&New_York).date_naive()) - Duration::seconds(1)
            }
            Frequency::Daily => {
                close_slot(work.now.with_timezone(&New_York).date_naive()) - SIP_DELAY
            }
            _ => delayed_end,
        }
        .min(delayed_end);
        if end < midnight(work.settings.since) {
            return Ok(Batch::default());
        }
        let registry = st.data.registry();
        let existing = registry.sources.get(&work.id).cloned();
        let previous = match existing.as_ref() {
            Some(entry) => {
                if st
                    .data
                    .local_registry()
                    .is_some_and(|registry| registry.sources.contains_key(&work.id))
                    || Settings::from_entry(&self.root, &work.id, entry).as_ref()
                        != Some(&work.settings)
                {
                    return Err(Failure::SourceConflict.into());
                }
                Some(managed_path(&self.root, &work.id, entry).ok_or(Failure::SourceConflict)?)
            }
            None if work.published => return Err(Failure::SourceConflict.into()),
            None => None,
        };

        let assets = self
            .client
            .assets(&work.credentials, work.settings.account)
            .await?;
        let observed_at = Utc::now();
        let assets: BTreeMap<_, _> = assets
            .into_iter()
            .filter_map(|Asset { id, symbol }| {
                if !valid_symbol(&symbol) {
                    return None;
                }
                let id = id
                    .and_then(|id| uuid::Uuid::parse_str(&id).ok())
                    .filter(|id| !id.is_nil());
                Some((symbol, id))
            })
            .collect();
        let symbols: Vec<_> = match work.settings.scope {
            Scope::Curated => CURATED
                .iter()
                .flat_map(|list| list.symbols.iter().cloned())
                .collect(),
            Scope::WholeMarket => assets.keys().cloned().collect(),
        };
        if symbols.is_empty() {
            return Err(Failure::InvalidResponse.into());
        }
        let observations = symbols
            .iter()
            .filter_map(|symbol| {
                let id = assets.get(symbol).copied().flatten()?;
                Some(Observation {
                    source: work.id.clone(),
                    symbol: global_symbol(symbol),
                    alpaca_asset_id: id,
                    origin: "alpaca:/v2/assets",
                    observed_at,
                    known_at: observed_at,
                    valid_from: None,
                    valid_to: None,
                })
            })
            .collect::<Vec<_>>();
        let mut snapshot =
            Snapshot::new(&self.root, &work.id, previous).map_err(|_| Failure::Storage)?;
        let mut coverage = Coverage {
            source: work.id.clone(),
            scope: work.settings.scope,
            frequency: work.settings.frequency,
            feed: "sip",
            adjustment: "raw",
            asof: "-",
            origin: "alpaca:/v2/stocks/bars",
            observed_at,
            finished_at: observed_at,
            end,
            complete: false,
            requested: BTreeMap::new(),
            rows_returned: BTreeMap::new(),
            failed: Vec::new(),
        };

        let mut groups = BTreeMap::<DateTime<Utc>, Vec<String>>::new();
        for symbol in symbols {
            let start = snapshot
                .start(&symbol, &work.settings)
                .map_err(|_| Failure::Storage)?;
            if start <= end {
                coverage.requested.insert(global_symbol(&symbol), start);
                groups.entry(start).or_default().push(symbol);
            }
        }
        let sessions = if let Some((&first, _)) = groups.first_key_value()
            && work.settings.frequency.minutes().is_some()
        {
            self.client
                .calendar(
                    &work.credentials,
                    work.settings.account,
                    first.with_timezone(&New_York).date_naive(),
                    end.with_timezone(&New_York).date_naive(),
                )
                .await?
                .into_iter()
                .map(|session| {
                    let parse = |value| {
                        NaiveTime::parse_from_str(value, "%H:%M")
                            .map_err(|_| Failure::InvalidResponse)
                    };
                    let open = new_york(session.date, parse(&session.open)?);
                    let close = new_york(session.date, parse(&session.close)?);
                    if open >= close {
                        return Err(Failure::InvalidResponse);
                    }
                    Ok((session.date, open..close))
                })
                .collect::<Result<BTreeMap<_, _>, Failure>>()?
        } else {
            BTreeMap::new()
        };
        let chunk_size = if work.settings.frequency.minutes().is_some() {
            8
        } else {
            BATCH_SIZE
        };
        let mut batches = VecDeque::new();
        for (start, symbols) in groups {
            batches.extend(
                symbols
                    .chunks(chunk_size)
                    .map(|symbols| (start, symbols.to_vec())),
            );
        }
        let mut outcome = Batch::default();
        while let Some((start, symbols)) = batches.pop_front() {
            match self.fetch(work, &symbols, start, end).await {
                Ok(mut rows) => {
                    for symbol in symbols {
                        let mut bars = rows.remove(&symbol).unwrap_or_default();
                        if let Some(minutes) = work.settings.frequency.minutes() {
                            let duration = Duration::minutes(minutes);
                            bars.retain(|&open, _| {
                                let date = open.with_timezone(&New_York).date_naive();
                                sessions.get(&date).is_some_and(|session| {
                                    session.contains(&open)
                                        && open + duration <= session.end.min(end)
                                })
                            });
                        }
                        let count = bars.len();
                        let market_symbol = global_symbol(&symbol);
                        coverage.rows_returned.insert(market_symbol.clone(), count);
                        if bars.values().any(|bar| check_bar(bar).is_err()) {
                            outcome.failed.push(SymbolFailure {
                                symbol: market_symbol,
                                error: Failure::Symbol,
                            });
                        } else if snapshot
                            .merge(&symbol, work.settings.frequency, bars)
                            .map_err(|_| Failure::Storage)?
                        {
                            outcome.successes += 1;
                        } else {
                            outcome.failed.push(SymbolFailure {
                                symbol: market_symbol,
                                error: Failure::Empty,
                            });
                        }
                    }
                }
                Err(Failure::Symbol) if symbols.len() > 1 => {
                    let middle = symbols.len() / 2;
                    batches.push_front((start, symbols[middle..].to_vec()));
                    batches.push_front((start, symbols[..middle].to_vec()));
                }
                Err(error) if !error.global() => {
                    outcome
                        .failed
                        .extend(symbols.into_iter().map(|symbol| SymbolFailure {
                            symbol: global_symbol(&symbol),
                            error,
                        }));
                }
                Err(error) => {
                    return Err(BatchError {
                        error,
                        failed: outcome.failed,
                    });
                }
            }
        }
        outcome.failed.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        if outcome.successes == 0 {
            if outcome.failed.is_empty() {
                return Ok(outcome);
            }
            return Err(BatchError {
                error: Failure::AllSymbolsFailed,
                failed: outcome.failed,
            });
        }
        coverage.finished_at = Utc::now();
        coverage.complete = outcome.failed.is_empty();
        coverage.failed = outcome.failed.clone();
        snapshot
            .record(&observations, &coverage)
            .map_err(|_| Failure::Storage)?;
        if snapshot.changed {
            let entry = work.settings.entry(snapshot.path());
            st.data
                .update_registry(|registry| {
                    anyhow::ensure!(
                        registry.sources.get(&work.id) == existing.as_ref(),
                        "managed source changed"
                    );
                    registry.sources.insert(work.id.clone(), entry);
                    Ok(())
                })
                .map_err(|_| Failure::SourceConflict)?;
            snapshot.keep();
        }
        Ok(outcome)
    }

    async fn fetch(
        &self,
        work: &Work,
        symbols: &[String],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<BTreeMap<String, BTreeMap<DateTime<Utc>, VendorBar>>, Failure> {
        let query = symbols.join(",");
        let wanted: BTreeSet<_> = symbols.iter().map(String::as_str).collect();
        let mut rows = BTreeMap::<String, BTreeMap<_, _>>::new();
        let mut tokens = BTreeSet::new();
        let mut page = None;
        for _ in 0..MAX_PAGES {
            let response = self
                .client
                .bars(
                    &work.credentials,
                    &query,
                    work.settings.frequency,
                    start,
                    end,
                    page.as_deref(),
                )
                .await?;
            for (symbol, bars) in response.bars.unwrap_or_default() {
                if !wanted.contains(symbol.as_str()) {
                    return Err(Failure::InvalidResponse);
                }
                let rows = rows.entry(symbol).or_default();
                for bar in bars {
                    if (start..=end).contains(&bar.t) {
                        rows.insert(bar.t, bar);
                    }
                }
            }
            match response.next_page_token.filter(|token| !token.is_empty()) {
                Some(token)
                    if work.credentials.safe_page_token(&token) && tokens.insert(token.clone()) =>
                {
                    page = Some(token)
                }
                Some(_) => return Err(Failure::InvalidResponse),
                None => return Ok(rows),
            }
        }
        Err(Failure::InvalidResponse)
    }
}

struct Work {
    id: String,
    settings: Settings,
    credentials: Arc<Credentials>,
    last_daily: Option<NaiveDate>,
    fetch: bool,
    published: bool,
    now: DateTime<Utc>,
}

struct Finished {
    outcome: Option<Result<Batch, BatchError>>,
    calendar: Option<BTreeSet<NaiveDate>>,
    daily_slot: Option<NaiveDate>,
}

#[derive(Default)]
struct Batch {
    successes: usize,
    failed: Vec<SymbolFailure>,
}

struct BatchError {
    error: Failure,
    failed: Vec<SymbolFailure>,
}

impl From<Failure> for BatchError {
    fn from(error: Failure) -> Self {
        Self {
            error,
            failed: Vec::new(),
        }
    }
}

fn valid_source(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.len() <= 64
        && symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn valid_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.len() <= 24
        && symbol.as_bytes()[0].is_ascii_alphanumeric()
        && symbol
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

fn global_symbol(symbol: &str) -> String {
    format!("US:{symbol}")
}

fn new_york(date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    New_York
        .from_local_datetime(&date.and_time(time))
        .single()
        .unwrap()
        .with_timezone(&Utc)
}

fn midnight(date: NaiveDate) -> DateTime<Utc> {
    new_york(date, NaiveTime::MIN)
}

fn close_slot(date: NaiveDate) -> DateTime<Utc> {
    new_york(date, NaiveTime::from_hms_opt(16, 30, 0).unwrap())
}

fn next_daily(
    calendar: &BTreeSet<NaiveDate>,
    last: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    calendar
        .iter()
        .filter(|&&day| last.is_none_or(|last| day > last))
        .map(|&day| close_slot(day))
        .find(|&slot| slot > now)
}

pub(crate) fn router() -> Router<Arc<EngineState>> {
    Router::new()
        .route("/api/v1/alpaca/curated", get(|| async { Json(&*CURATED) }))
        .route("/api/v1/alpaca/status", get(status))
}

async fn status(State(st): State<Arc<EngineState>>, _: RequestActor) -> Json<Vec<Status>> {
    Json(
        st.alpaca
            .jobs
            .lock()
            .unwrap()
            .values()
            .map(|job| job.status.clone())
            .collect(),
    )
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Control<'a> {
    Connect {
        source_id: &'a str,
        key_id: &'a str,
        secret_key: &'a str,
        settings: Option<Settings>,
    },
    Disconnect {
        source_id: &'a str,
    },
    Refresh {
        source_id: &'a str,
    },
}

fn control(service: &RefreshService, bytes: &[u8], now: DateTime<Utc>) -> bool {
    match serde_json::from_slice::<Control<'_>>(bytes) {
        Ok(Control::Connect {
            source_id,
            key_id,
            secret_key,
            settings,
        }) => Credentials::new(key_id, secret_key).is_some_and(|keys| {
            !source_id.contains(key_id)
                && !source_id.contains(secret_key)
                && service.connect(source_id, settings, keys, now)
        }),
        Ok(Control::Disconnect { source_id }) => service.disconnect(source_id),
        Ok(Control::Refresh { source_id }) => service.queue(source_id, now),
        Err(_) => false,
    }
}

/// The parent passes control frames over its anonymous stdin pipe. Only a
/// fixed acknowledgement is written. The EOF watcher and control reader are
/// the same thread when this mode is enabled.
pub(crate) fn stdin_control(st: Arc<EngineState>) -> tokio::sync::oneshot::Receiver<()> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let st = Arc::downgrade(&st);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        if stdin_is_pipe(&stdin) {
            let mut reader = stdin.lock();
            loop {
                let mut frame = Zeroizing::new(Vec::with_capacity(CONTROL_LIMIT));
                let read = std::io::Read::take(&mut reader, CONTROL_LIMIT as u64)
                    .read_until(b'\n', &mut frame);
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(_) if frame.last() != Some(&b'\n') => break,
                    Ok(_) => {
                        let Some(state) = st.upgrade() else { break };
                        let ok = control(&state.alpaca, &frame, Utc::now());
                        let response = if ok {
                            r#"{"event":"alpaca_control","ok":true}"#
                        } else {
                            r#"{"event":"alpaca_control","ok":false}"#
                        };
                        use std::io::Write;
                        let mut stdout = std::io::stdout().lock();
                        if writeln!(stdout, "{response}")
                            .and_then(|_| stdout.flush())
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
        let _ = send.send(());
    });
    receive
}

#[cfg(unix)]
fn stdin_is_pipe(stdin: &std::io::Stdin) -> bool {
    use std::{
        fs::File,
        os::{fd::AsFd, unix::fs::FileTypeExt},
    };
    stdin
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .and_then(|file| file.metadata())
        .is_ok_and(|metadata| metadata.file_type().is_fifo())
}

#[cfg(not(unix))]
fn stdin_is_pipe(_: &std::io::Stdin) -> bool {
    false
}

pub(crate) fn start(st: Arc<EngineState>) -> JoinHandle<()> {
    let mut shutdown = st.subscribe_shutdown();
    tokio::spawn(async move {
        loop {
            if *shutdown.borrow() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                ran = st.alpaca.tick(&st, Utc::now()) => {
                    if !ran {
                        tokio::select! {
                            _ = shutdown.changed() => return,
                            _ = st.alpaca.wake.notified() => {},
                            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {},
                        }
                    }
                },
            }
        }
    })
}

#[cfg(test)]
mod tests;
