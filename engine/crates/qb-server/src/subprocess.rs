//! Workspace-local strategy discovery, validation and execution.

use crate::{ApiError, EngineState, blocking};
use anyhow::{Context, Result, anyhow, bail, ensure};
use arrow_array::{
    ArrayRef, BooleanArray, Date32Array, Float64Array, RecordBatch, StringArray,
    TimestampMillisecondArray,
};
use arrow_schema::SchemaRef;
use axum::{Json, extract::State, http::StatusCode};
use qb_backtest::orders::{OrderKind, OrderSpec, TimeInForce};
use qb_backtest::{
    BacktestOutput, StrategyBar, StrategyCallback, StrategyCallbackFailure, StrategyDecision,
};
use qb_data::{DataManager, MarketPanel, RevocableProcess, SourceDisabledError, WorkspaceGrant};
use qb_schema::{
    AccountingMode, EquityPoint, LocalStrategyInfo, Sha256, SubprocessSnapshot, SubprocessSpec,
    Timeframe, TradeRecord, sha256_hex,
};
use qb_strategy_host::{
    BarHeader, End, Handshake, HostConfig, HostError, IN_UNIVERSE_COLUMN, IN_UNIVERSE_COLUMN_FEATURE,
    PROTOCOL_VERSION, PendingStrategyHost, PortfolioSnapshot, PositionSnapshot, StepDecision,
    StrategyCapability, StrategyHost, StrategyOrder, StrategyOrderKind, StrategyProcessControl,
    StrategyTimeInForce, bar_slice_schema, hash_packages, validate_params,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env, fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const MISSING_MEMBERSHIP_WARNING: &str = "Strategy SDK is too old to provide the in_universe mask in historical windows. Selecting symbols without the mask risks universe membership look-ahead bias.";

const CONFIG_FILE: &str = "strategy.toml";
const MAX_DIRECTORY_BYTES: u64 = 64 * 1024 * 1024;
const STDERR_LIMIT: usize = 1024 * 1024;
const RETAIN_FAILURES: usize = 20;

#[derive(Debug)]
pub(super) struct Untrusted;

impl std::fmt::Display for Untrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workspace is untrusted; review and run qb workspace trust")
    }
}

impl std::error::Error for Untrusted {}

pub(super) fn require_trust(data: &DataManager) -> Result<()> {
    data.require_trusted_workspace()
        .map_err(|_| Untrusted.into())
}

#[derive(Debug)]
struct TrustRevoked;

impl std::fmt::Display for TrustRevoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workspace trust was revoked (untrusted); review and run qb workspace trust")
    }
}

impl std::error::Error for TrustRevoked {}

fn check_grant(grant: &WorkspaceGrant) -> Result<()> {
    ensure!(grant.is_active(), TrustRevoked);
    Ok(())
}

struct StrategyControl(Arc<StrategyProcessControl>);

impl RevocableProcess for StrategyControl {
    fn terminate(&self) -> io::Result<bool> {
        self.0.terminate()
    }

    fn try_reap(&self) -> io::Result<bool> {
        self.0.try_reap()
    }
}

struct RegisteredStrategy {
    pending: PendingStrategyHost,
    control: Arc<StrategyControl>,
}

impl RegisteredStrategy {
    fn spawn(config: HostConfig) -> Result<(Self, Arc<StrategyControl>)> {
        let (pending, process) = StrategyHost::spawn_with_control(config)?;
        let control = Arc::new(StrategyControl(process));
        Ok((
            Self {
                pending,
                control: control.clone(),
            },
            control,
        ))
    }
}

/// Request-local subprocess state for publication.
pub(super) struct RunAuthorization {
    grant: WorkspaceGrant,
    stderr: String,
    include_membership: bool,
}

impl RunAuthorization {
    pub(super) fn membership_warning(&self) -> Option<&'static str> {
        (!self.include_membership).then_some(MISSING_MEMBERSHIP_WARNING)
    }

    pub(super) fn check(
        &self,
        st: &EngineState,
        output: &BacktestOutput,
        persist: bool,
    ) -> Result<()> {
        check_grant(&self.grant).map_err(|error| {
            runtime_failure(
                st,
                &output.summary.run_id,
                persist,
                error,
                &output.equity_curve,
                &output.trades,
                &self.stderr,
            )
        })
    }
}

pub(super) fn reject_launch_keys(value: &Value) -> Result<()> {
    reject_keys(value, Some(&["strategy", "subprocess", "params"]))
}

fn reject_keys(value: &Value, except: Option<&[&str]>) -> Result<()> {
    if except.is_some_and(<[_]>::is_empty) {
        return Ok(());
    }
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                ensure!(
                    !matches!(
                        key.as_str(),
                        "command" | "argv" | "path" | "cmd" | "args" | "exe"
                    ),
                    "launch key '{key}' is forbidden in backtest requests; use strategy.subprocess.strategy_id"
                );
                let next = except
                    .and_then(|path| path.split_first())
                    .and_then(|(first, rest)| (*first == key).then_some(rest));
                reject_keys(field, next)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                reject_keys(item, None)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrategyConfig {
    lookback_bars: usize,
    #[serde(default)]
    fields: Vec<String>,
    #[serde(default)]
    factors: Vec<String>,
    #[serde(default)]
    params: BTreeMap<String, Value>,
    command: Option<Vec<String>>,
    name: Option<String>,
    description: Option<String>,
    // Metadata emitted by the M7.2a scaffold templates.
    id: Option<String>,
    lang: Option<String>,
    template: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    identity: (u64, u64),
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            identity: identity(meta),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

#[derive(Clone, PartialEq, Eq)]
struct Directory {
    root: PathBuf,
    identity: (u64, u64),
    files: BTreeMap<String, FileStamp>,
}

fn check_directory(path: &Path) -> Result<fs::Metadata> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && path.canonicalize()? == path,
        "strategy directory must be a real directory without symlinks"
    );
    Ok(metadata)
}

impl Directory {
    fn inspect(workspace: &Path, id: &str) -> Result<Self> {
        let parent = workspace.join("strategies");
        check_directory(&parent).context("cannot open workspace strategies directory")?;
        let root = parent.join(id);
        let identity =
            identity(&check_directory(&root).context("cannot open local strategy directory")?);
        let mut files = BTreeMap::new();
        let mut total = 0u64;
        let mut pending = vec![(root.clone(), false)];
        while let Some((dir, ignored)) = pending.pop() {
            check_directory(&dir)?;
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                let metadata = path.symlink_metadata()?;
                ensure!(
                    metadata.is_dir() || metadata.is_file(),
                    "strategy contains a symlink or non-regular entry"
                );
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("strategy filenames must be UTF-8")?;
                let ignored = ignored
                    || name.starts_with('.')
                    || name == "__pycache__"
                    || name.ends_with(".pyc");
                if metadata.is_dir() {
                    pending.push((path, ignored));
                } else if !ignored {
                    total = total.saturating_add(metadata.len());
                    ensure!(
                        total <= MAX_DIRECTORY_BYTES,
                        "strategy directory exceeds 64 MiB"
                    );
                    let relative = path.strip_prefix(&root)?.to_str().unwrap().to_owned();
                    files.insert(relative, FileStamp::of(&metadata));
                }
            }
        }
        let directory = Self {
            root,
            identity,
            files,
        };
        directory.check_root()?;
        Ok(directory)
    }

    fn check_root(&self) -> Result<()> {
        ensure!(
            identity(&check_directory(&self.root)?) == self.identity,
            "strategy directory changed during validation"
        );
        Ok(())
    }

    fn open(&self, relative: &str, stamp: &FileStamp) -> Result<fs::File> {
        self.check_root()?;
        let path = self.root.join(relative);
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && FileStamp::of(&meta) == *stamp && path.canonicalize()? == path,
            "strategy file changed during validation"
        );
        let file = fs::File::open(&path)?;
        ensure!(
            FileStamp::of(&file.metadata()?) == *stamp,
            "strategy file changed while opening"
        );
        Ok(file)
    }

    fn read(&self, relative: &str, mut consume: impl FnMut(&[u8])) -> Result<()> {
        let stamp = self
            .files
            .get(relative)
            .context("strategy file is missing")?;
        let mut file = self.open(relative, stamp)?;
        let mut remaining = file.by_ref().take(stamp.len);
        let mut buffer = [0u8; 64 * 1024];
        while remaining.limit() > 0 {
            let n = remaining.read(&mut buffer)?;
            ensure!(n > 0, "strategy file shrank while reading");
            consume(&buffer[..n]);
        }
        ensure!(
            file.read(&mut buffer[..1])? == 0 && FileStamp::of(&file.metadata()?) == *stamp,
            "strategy file changed while reading"
        );
        Ok(())
    }

    fn entrypoint(&self, raw: &str, executable: bool) -> Result<PathBuf> {
        let path = Path::new(raw);
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .context("strategy entrypoint must stay inside its directory")?
        } else {
            path
        };
        ensure!(
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
            "strategy entrypoint must stay inside its directory"
        );
        let relative: PathBuf = relative.components().collect::<PathBuf>();
        let relative = relative
            .strip_prefix(".")
            .unwrap_or(&relative)
            .to_str()
            .context("invalid strategy entrypoint")?;
        let stamp = self
            .files
            .get(relative)
            .context("strategy entrypoint must be a regular file inside its directory")?;
        let file = self.open(relative, stamp)?;
        ensure!(
            !executable || file.metadata()?.permissions().mode() & 0o111 != 0,
            "local strategy entrypoint must be executable"
        );
        Ok(self.root.join(relative))
    }

    fn hashes(&self) -> Result<(String, Vec<u8>)> {
        let mut hash = Sha256::new();
        for (relative, stamp) in &self.files {
            if relative == CONFIG_FILE {
                continue;
            }
            hash.update(&(relative.len() as u64).to_be_bytes());
            hash.update(relative.as_bytes());
            hash.update(&stamp.len.to_be_bytes());
            self.read(relative, |bytes| hash.update(bytes))?;
        }
        let mut config = Vec::new();
        self.read(CONFIG_FILE, |bytes| config.extend_from_slice(bytes))?;
        Ok((hash.finalize_hex(), config))
    }
}

#[derive(Clone)]
pub(super) struct LocalStrategy {
    directory: Directory,
    config: StrategyConfig,
    command: Vec<String>,
    python: Option<String>,
    snapshot: SubprocessSnapshot,
    timeout: Duration,
}

pub(super) fn validate_spec(spec: &SubprocessSpec) -> Result<()> {
    ensure!(
        valid_id(&spec.strategy_id),
        "strategy_id must match ^[a-z0-9_-]{{1,64}}$"
    );
    ensure!(
        spec.timeout_ms.is_none_or(|ms| (1..=600_000).contains(&ms)),
        "timeout_ms must be in 1..=600000"
    );
    validate_params(&spec.params)
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

impl LocalStrategy {
    pub(super) fn load(
        workspace: &Path,
        spec: &SubprocessSpec,
        check_hashes: impl FnOnce(&str, &str) -> Result<()>,
    ) -> Result<Self> {
        validate_spec(spec)?;
        let directory = Directory::inspect(workspace, &spec.strategy_id)?;
        let (code_hash, raw) = directory.hashes()?;
        let config_hash = sha256_hex(&raw);
        check_hashes(&code_hash, &config_hash)?;
        let mut config: StrategyConfig = toml::from_str(
            std::str::from_utf8(&raw).map_err(|_| anyhow!("strategy.toml must be UTF-8"))?,
        )
        .map_err(|_| anyhow!("invalid strategy.toml fields or types"))?;
        ensure!(
            config.id.as_ref().is_none_or(|id| id == &spec.strategy_id)
                && config.lang.as_deref().is_none_or(|lang| lang == "python")
                && config
                    .template
                    .as_deref()
                    .is_none_or(|template| matches!(template, "pairs" | "rolling-ml" | "mvo")),
            "invalid scaffold metadata in strategy.toml"
        );
        let mut columns = BTreeSet::from(["symbol", "ts"]);
        for column in config.fields.iter().chain(&config.factors) {
            ensure!(
                column != IN_UNIVERSE_COLUMN,
                "strategy field or factor '{IN_UNIVERSE_COLUMN}' is reserved for the membership mask; rename it"
            );
            ensure!(
                !column.is_empty() && columns.insert(column.as_str()),
                "invalid or duplicate strategy field or factor"
            );
        }
        let mut params = std::mem::take(&mut config.params);
        params.extend(spec.params.clone());
        validate_params(&params)?;
        let (command, python) = validated_command(&directory, config.command.take())?;
        Ok(Self {
            directory,
            config,
            command,
            python,
            snapshot: SubprocessSnapshot {
                strategy_id: spec.strategy_id.clone(),
                code_hash,
                config_hash,
                code_version: None,
                deps_hash: String::new(),
                deps: Vec::new(),
                params,
            },
            timeout: Duration::from_millis(spec.timeout_ms.unwrap_or(30_000)),
        })
    }

    pub(super) fn fields(&self) -> &[String] {
        &self.config.fields
    }
    pub(super) fn factors(&self) -> &[String] {
        &self.config.factors
    }
    pub(super) fn lookback(&self) -> usize {
        self.config.lookback_bars
    }
    pub(super) fn config_hash(&self) -> &str {
        &self.snapshot.config_hash
    }

    fn host_config(&self, command: Vec<String>) -> HostConfig {
        let mut config = HostConfig::new(command);
        config.working_dir = Some(self.directory.root.clone());
        config.env_clear = true;
        config.env = env::vars_os()
            .filter_map(|(key, value)| {
                let key = key.into_string().ok()?;
                (key.starts_with("QB_")
                    || matches!(key.as_str(), "PATH" | "HOME" | "LANG" | "TMPDIR"))
                .then(|| value.into_string().ok().map(|value| (key, value)))
                .flatten()
            })
            .collect();
        config.env.insert("PYTHONHASHSEED".into(), "0".into());
        config.handshake_timeout = self.timeout;
        config.step_timeout = self.timeout;
        config.stderr_capacity = STDERR_LIMIT;
        config
    }
}

/// A Python interpreter must execute a file validated inside the strategy directory.
fn validated_command(
    directory: &Directory,
    command: Option<Vec<String>>,
) -> Result<(Vec<String>, Option<String>)> {
    let configured = env::var("QB_PYTHON").ok().filter(|value| !value.is_empty());
    let mut command = command.unwrap_or_else(|| {
        vec![
            configured.clone().unwrap_or_else(|| "python3".into()),
            "strategy.py".into(),
        ]
    });
    let program = command
        .first()
        .filter(|program| !program.is_empty())
        .context("strategy command is empty")?
        .clone();
    ensure!(
        command.iter().all(|arg| !arg.contains('\0')),
        "strategy command contains an invalid argument"
    );
    let python = if matches!(program.as_str(), "python" | "python3")
        || configured.as_ref() == Some(&program)
    {
        let mut args = command.iter().enumerate().skip(1);
        let script = loop {
            match args.next() {
                Some((_, flag))
                    if matches!(
                        flag.as_str(),
                        "-u" | "-B" | "-O" | "-OO" | "-s" | "-S" | "-q"
                    ) => {}
                Some((_, flag)) if flag == "--" => break args.next().map(|(i, _)| i),
                Some((index, arg)) if !arg.starts_with('-') => break Some(index),
                _ => break None,
            }
        }
        .context("strategy Python command must name a local script")?;
        command[script] = directory
            .entrypoint(&command[script], false)?
            .to_str()
            .context("invalid script path")?
            .to_owned();
        Some(program)
    } else {
        let path = directory.entrypoint(&program, true).map_err(|_| {
            anyhow!(
                "strategy command requires a whitelisted Python interpreter or a local executable"
            )
        })?;
        command[0] = path.to_str().context("invalid executable path")?.to_owned();
        python_shebang(directory, &path)?
    };
    Ok((command, python))
}

fn python_shebang(directory: &Directory, path: &Path) -> Result<Option<String>> {
    let relative = path.strip_prefix(&directory.root)?.to_str().unwrap();
    let mut file = directory.open(relative, &directory.files[relative])?;
    let mut prefix = [0; 256];
    let n = file.read(&mut prefix)?;
    let Some(line) = prefix[..n]
        .split(|&byte| byte == b'\n')
        .next()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|line| line.strip_prefix("#!"))
    else {
        return Ok(None);
    };
    let mut tokens = line.split_ascii_whitespace();
    let Some(program) = tokens.next() else {
        return Ok(None);
    };
    let interpreter = if matches!(program, "/usr/bin/env" | "/bin/env") {
        tokens.next().unwrap_or_default()
    } else {
        program
    };
    let name = Path::new(interpreter)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let python = name.strip_prefix("python").is_some_and(|version| {
        version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    });
    Ok(python.then(|| interpreter.to_owned()))
}

pub(super) async fn list(
    State(st): State<Arc<EngineState>>,
) -> Result<Json<Vec<LocalStrategyInfo>>, ApiError> {
    Ok(Json(
        blocking(&st, |st| discover(&st.workspace_root)).await?,
    ))
}

fn discover(workspace: &Path) -> Result<Vec<LocalStrategyInfo>> {
    let root = workspace.join("strategies");
    match check_directory(&root) {
        Ok(_) => {}
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    }
    let mut strategies = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Some(id) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|name| !name.starts_with('.'))
        else {
            continue;
        };
        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_symlink() {
            continue;
        }
        let mut info = LocalStrategyInfo {
            id: id.clone(),
            name: None,
            description: None,
            valid: false,
            error: None,
        };
        let spec = SubprocessSpec {
            strategy_id: id,
            params: BTreeMap::new(),
            timeout_ms: None,
        };
        match LocalStrategy::load(workspace, &spec, |_, _| Ok(())) {
            Ok(strategy) => {
                info.name = strategy.config.name;
                info.description = strategy.config.description;
                info.valid = true;
            }
            Err(error) => info.error = Some(error.to_string()),
        }
        strategies.push(info);
    }
    strategies.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    Ok(strategies)
}

struct Worker<'a> {
    host: StrategyHost,
    grant: &'a WorkspaceGrant,
    panel: &'a MarketPanel,
    schema: SchemaRef,
    symbols: Vec<usize>,
    columns: Vec<Column<'a>>,
}

enum Column<'a> {
    Numeric(&'a [f64]),
    Categorical(&'a qb_data::panel::CategoricalColumn),
    Membership,
}

impl Worker<'_> {
    fn batches(&self, [start, end]: [usize; 2]) -> Result<Vec<RecordBatch>> {
        (start..=end)
            .step_by(64)
            .map(|first| {
                let bars = first..=end.min(first + 63);
                let rows = || {
                    bars.clone()
                        .flat_map(|t| self.symbols.iter().map(move |&s| self.panel.idx(t, s)))
                };
                let row_bars = rows().map(|idx| self.panel.bars[idx / self.panel.n_symbols()]);
                let times: ArrayRef = match self.panel.timeframe {
                    Timeframe::D1 | Timeframe::W1 => Arc::new(Date32Array::from_iter_values(
                        row_bars.map(|bar| bar.div_euclid(86_400_000) as i32),
                    )),
                    Timeframe::H4 => Arc::new(
                        TimestampMillisecondArray::from_iter_values(row_bars).with_timezone("UTC"),
                    ),
                };
                let mut arrays: Vec<ArrayRef> = vec![
                    Arc::new(StringArray::from_iter_values(
                        rows().map(|idx| &self.panel.symbols[idx % self.panel.n_symbols()]),
                    )),
                    times,
                ];
                for column in &self.columns {
                    let array: ArrayRef = match column {
                        Column::Numeric(values) => Arc::new(
                            rows()
                                .map(|idx| values[idx].is_finite().then_some(values[idx]))
                                .collect::<Float64Array>(),
                        ),
                        Column::Membership => Arc::new(BooleanArray::from(
                            rows().map(|idx| self.panel.member[idx]).collect::<Vec<_>>(),
                        )),
                        Column::Categorical(values) => {
                            Arc::new(rows().map(|idx| values.get(idx)).collect::<StringArray>())
                        }
                    };
                    arrays.push(array);
                }
                Ok(RecordBatch::try_new(self.schema.clone(), arrays)?)
            })
            .collect()
    }

    fn order(&self, order: StrategyOrder) -> OrderSpec {
        OrderSpec {
            id: order.id,
            symbol_idx: self.panel.symbol_to_idx[&order.symbol],
            side: order.side,
            quantity: order.quantity,
            reduce_only: false,
            kind: match order.kind {
                StrategyOrderKind::Market => OrderKind::Market,
                StrategyOrderKind::Limit { limit_price } => OrderKind::Limit { limit_price },
                StrategyOrderKind::Stop { stop_price } => OrderKind::Stop { stop_price },
            },
            tif: match order.tif {
                StrategyTimeInForce::NextBar => TimeInForce::NextBar,
                StrategyTimeInForce::Gtc => TimeInForce::Gtc,
            },
            oco_group: order.oco_group,
            reason: "subprocess".into(),
            attached_stop: None,
            on_full_close: None,
        }
    }
}

impl StrategyCallback for Worker<'_> {
    fn decide(&mut self, bar: StrategyBar) -> Result<StrategyDecision> {
        check_grant(self.grant)?;
        let batches = self.batches(bar.bar_range)?;
        let header = BarHeader {
            bar_index: bar.bar_index,
            bar_range: bar.bar_range,
            stream: true,
            positions: bar
                .positions
                .into_iter()
                .map(|(symbol, position)| {
                    (
                        symbol,
                        PositionSnapshot {
                            symbol: None,
                            quantity: position.quantity,
                            weight: position.weight,
                            avg_price: position.avg_price,
                            side: if position.weight < 0.0 { -1 } else { 1 },
                            bars_held: position.bars_held,
                            unrealized_return: position.unrealized_return,
                        },
                    )
                })
                .collect(),
            portfolio: PortfolioSnapshot {
                bar_label: self.panel.bar_label(bar.bar_index),
                nav: bar.nav,
                cash: bar.cash,
                drawdown: bar.drawdown,
                gross: bar.gross,
                net: bar.net,
            },
            membership_added: bar.membership_added,
            membership_removed: bar.membership_removed,
            state: BTreeMap::new(),
        };
        let decision = self.host.step(&header, &self.schema, &batches)?;
        check_grant(self.grant)?;
        Ok(match decision {
            StepDecision::TargetWeights {
                weights,
                reasons,
                next_wakeup_bars,
            } => StrategyDecision::TargetWeights {
                weights,
                reasons,
                next_wakeup_bars,
            },
            StepDecision::Orders {
                orders,
                next_wakeup_bars,
            } => StrategyDecision::Orders {
                orders: orders.into_iter().map(|order| self.order(order)).collect(),
                next_wakeup_bars,
            },
        })
    }
}

const PYTHON_VERSION_WORKER: &str = r#"
import json, sys
sys.stdin.buffer.readline()
print(json.dumps(dict(type="handshake_ack", protocol_version=1, capability="target_weights",
                      declared_params=[], code_version=None,
                      packages=["python==" + ".".join(map(str, sys.version_info[:3]))])), flush=True)
sys.stdin.buffer.readline()
print('{"type":"end_ack"}', flush=True)
"#;

impl LocalStrategy {
    fn python_version(&self, grant: &WorkspaceGrant, python: &str) -> Result<Vec<String>> {
        let config = self.host_config(vec![
            python.into(),
            "-I".into(),
            "-S".into(),
            "-c".into(),
            PYTHON_VERSION_WORKER.into(),
        ]);
        let RegisteredStrategy {
            pending,
            control: _control,
        } = grant.spawn_trusted_process(&self.snapshot.strategy_id, || {
            RegisteredStrategy::spawn(config)
        })?;
        check_grant(grant)?;
        let mut host = pending.start()?;
        let hello = Handshake {
            protocol_version: PROTOCOL_VERSION,
            timeframe: Timeframe::D1,
            symbols: Vec::new(),
            fields: Vec::new(),
            categorical_fields: Vec::new(),
            factors: Vec::new(),
            lookback_bars: 0,
            params: BTreeMap::new(),
            seed: Some(0),
        };
        let ack = host.handshake(&hello)?;
        check_grant(grant)?;
        host.end(&End {
            final_bar_index: None,
            reason: "complete".into(),
        })?;
        check_grant(grant)?;
        Ok(ack.packages)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run(
        mut self,
        st: &EngineState,
        panel: &MarketPanel,
        factors: &HashMap<String, &[f64]>,
        filters: &[&[f64]],
        strategy: &qb_backtest::ResolvedStrategy,
        ctx: &qb_backtest::RunContext,
        instruments: &HashMap<String, qb_schema::InstrumentInfo>,
        run_id: &str,
        oos_count: u64,
        persist: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
        replay: Option<&super::evidence::ReplayPlan>,
    ) -> Result<(BacktestOutput, SubprocessSnapshot, RunAuthorization)> {
        let (_, end) = qb_backtest::window_range(panel, &ctx.window)?;
        let mut categorical = Vec::new();
        let mut columns = Vec::new();
        for field in self.fields() {
            if let Some(values) = panel.field(field) {
                columns.push(Column::Numeric(values));
            } else if let Some(values) = panel.categorical_field(field) {
                categorical.push(field.clone());
                columns.push(Column::Categorical(values));
            } else {
                bail!("strategy field '{field}' is unavailable in the panel");
            }
        }
        for factor in self.factors() {
            columns.push(Column::Numeric(factors[factor]));
        }
        ensure!(panel.n_symbols() > 0, "strategy panel has no symbols");
        let mut members = vec![false; panel.n_symbols()];
        for row in panel.member.chunks_exact(panel.n_symbols()) {
            for (member, &present) in members.iter_mut().zip(row) {
                *member |= present;
            }
        }
        let mut symbols: Vec<_> = (0..panel.n_symbols()).filter(|&s| members[s]).collect();
        symbols.sort_unstable_by_key(|&s| &panel.symbols[s]);
        let hello = Handshake {
            protocol_version: PROTOCOL_VERSION,
            timeframe: panel.timeframe,
            symbols: symbols.iter().map(|&s| panel.symbols[s].clone()).collect(),
            fields: self.fields().to_vec(),
            categorical_fields: categorical,
            factors: self.factors().to_vec(),
            lookback_bars: self.lookback(),
            params: self.snapshot.params.clone(),
            seed: Some(0),
        };
        // Recheck the entire directory just before the trust-gated launch.
        ensure!(
            Directory::inspect(&st.workspace_root, &self.snapshot.strategy_id)? == self.directory,
            "strategy directory changed during preparation"
        );
        ensure!(!is_cancelled(), qb_backtest::BacktestCancelled);
        let config = self.host_config(self.command.clone());
        let fail = |error, equity: &[EquityPoint], trades: &[TradeRecord], stderr: &str| {
            runtime_failure(st, run_id, persist, error, equity, trades, stderr)
        };
        let (
            RegisteredStrategy {
                pending,
                control: _control,
            },
            grant,
        ) = st
            .data
            .spawn_trusted_process(&self.snapshot.strategy_id, || {
                RegisteredStrategy::spawn(config)
            })
            .map_err(|error| {
                if error.is::<SourceDisabledError>() {
                    error
                } else {
                    fail(error, &[], &[], "")
                }
            })?;
        let fail = |error, equity, trades, stderr| {
            fail(
                check_grant(&grant).err().unwrap_or(error),
                equity,
                trades,
                stderr,
            )
        };
        let mut host = pending
            .start()
            .map_err(|error| fail(error.into(), &[], &[], ""))?;
        let negotiation = (|| -> Result<bool> {
            check_grant(&grant)?;
            let ack = host.handshake(&hello)?;
            check_grant(&grant)?;
            ensure!(
                ack.capability != StrategyCapability::Orders
                    || strategy.execution().accounting == Some(AccountingMode::Shares),
                OrdersRequireShares
            );
            let mut packages = ack.packages;
            if let Some(python) = &self.python
                && !packages.iter().any(|package| {
                    package
                        .strip_prefix("python==")
                        .is_some_and(|version| !version.is_empty())
                })
            {
                packages.extend(self.python_version(&grant, python)?);
            }
            ensure!(
                packages
                    .iter()
                    .all(|package| !package.contains(['\n', '\r', '\0'])),
                "invalid strategy dependency list"
            );
            (self.snapshot.deps, self.snapshot.deps_hash) = hash_packages(&packages);
            self.snapshot.code_version = ack.code_version;
            check_grant(&grant)?;
            Ok(ack
                .features
                .iter()
                .any(|feature| feature == IN_UNIVERSE_COLUMN_FEATURE))
        })();
        let include_membership = match negotiation {
            Ok(include_membership) => include_membership,
            Err(error) => return Err(fail(error, &[], &[], &host.stop_with_stderr())),
        };
        if let Some(replay) = replay
            && let Err(error) = replay.check_strategy_snapshot(&self.snapshot)
        {
            let tail = host.stop_with_stderr();
            return Err(if grant.is_active() {
                error
            } else {
                fail(error, &[], &[], &tail)
            });
        }
        let schema = bar_slice_schema(
            panel.timeframe,
            &hello.fields,
            &hello.categorical_fields,
            &hello.factors,
            include_membership,
        );
        if include_membership {
            columns.push(Column::Membership);
        }
        let mut worker = Worker {
            host,
            grant: &grant,
            panel,
            schema,
            symbols,
            columns,
        };
        let simulation = qb_backtest::run_resolved_strategy_with_callback(
            panel,
            filters,
            strategy,
            ctx,
            instruments,
            run_id,
            oos_count,
            is_cancelled,
            self.lookback(),
            &mut worker,
        );
        let mut out = match simulation {
            Ok(out) => out,
            Err(error) => {
                let tail = worker.host.stop_with_stderr();
                return Err(match error.downcast::<StrategyCallbackFailure>() {
                    Ok(failure) => fail(failure.error, &failure.equity, &failure.trades, &tail),
                    Err(error)
                        if error.is::<qb_backtest::BacktestCancelled>() && grant.is_active() =>
                    {
                        error
                    }
                    Err(error) => fail(error, &[], &[], &tail),
                });
            }
        };
        let (result, stderr) = worker.host.end_with_stderr(&End {
            final_bar_index: Some(end),
            reason: "complete".into(),
        });
        result.map_err(|error| fail(error.into(), &out.equity_curve, &out.trades, &stderr))?;
        out.summary
            .spec
            .subprocess
            .as_mut()
            .expect("subprocess run")
            .params = self.snapshot.params.clone();
        let authorization = RunAuthorization {
            grant,
            stderr,
            include_membership,
        };
        authorization.check(st, &out, persist)?;
        Ok((out, self.snapshot, authorization))
    }
}

#[derive(Debug)]
struct OrdersRequireShares;

impl std::fmt::Display for OrdersRequireShares {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("subprocess orders require execution.accounting=shares")
    }
}

impl std::error::Error for OrdersRequireShares {}

#[derive(Debug)]
pub(super) struct RunFailure {
    status: StatusCode,
    body: Value,
}

impl RunFailure {
    pub(super) fn response(&self) -> ApiError {
        (self.status, Json(self.body.clone()))
    }
}

impl std::fmt::Display for RunFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            self.body["error"]
                .as_str()
                .unwrap_or("subprocess run failed"),
        )
    }
}

impl std::error::Error for RunFailure {}

fn runtime_failure(
    st: &EngineState,
    run_id: &str,
    persist: bool,
    error: anyhow::Error,
    equity: &[EquityPoint],
    trades: &[TradeRecord],
    tail: &str,
) -> anyhow::Error {
    let (status, tail) = match error.downcast_ref::<HostError>() {
        Some(HostError::Timeout { stderr_tail, .. }) => {
            (StatusCode::GATEWAY_TIMEOUT, stderr_tail.as_str())
        }
        Some(HostError::Crashed { stderr_tail, .. }) => {
            (StatusCode::INTERNAL_SERVER_ERROR, stderr_tail.as_str())
        }
        Some(HostError::Io(_)) => (StatusCode::INTERNAL_SERVER_ERROR, tail),
        Some(
            HostError::Protocol { stderr_tail, .. } | HostError::WorkerError { stderr_tail, .. },
        ) => (StatusCode::UNPROCESSABLE_ENTITY, stderr_tail.as_str()),
        None if error.is::<OrdersRequireShares>() => (StatusCode::BAD_REQUEST, tail),
        None if error.is::<TrustRevoked>() => (StatusCode::CONFLICT, tail),
        None => (StatusCode::UNPROCESSABLE_ENTITY, tail),
    };
    let start = tail.ceil_char_boundary(tail.len().saturating_sub(STDERR_LIMIT));
    let tail = &tail[start..];
    let detail = json!({
        "error": error.to_string(),
        "completed_bars": equity.len(),
        "last_bar": equity.last().map(|point| &point.date),
        "last_equity": equity.last().map(|point| point.equity),
    });
    let mut body = detail.clone();
    body["stderr_tail"] = json!(tail);
    body["failed_dir"] = Value::Null;
    if persist {
        let root = st
            .config
            .state_dir_path(&st.workspace_root)
            .join("runs")
            .join("failed");
        match write_failure(&root, run_id, equity, trades, tail, &detail) {
            Ok(dir) => body["failed_dir"] = json!(dir),
            Err(error) => {
                tracing::error!(%run_id, %error, "could not save failed strategy run");
                body["error"] = json!(format!(
                    "{}; could not save partial results",
                    detail["error"].as_str().unwrap()
                ));
                return RunFailure {
                    status: if status == StatusCode::CONFLICT {
                        status
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    },
                    body,
                }
                .into();
            }
        }
    }
    RunFailure { status, body }.into()
}

fn write_failure(
    root: &Path,
    run_id: &str,
    equity: &[EquityPoint],
    trades: &[TradeRecord],
    tail: &str,
    detail: &Value,
) -> Result<PathBuf> {
    static PUBLICATION: Mutex<()> = Mutex::new(());
    let _guard = PUBLICATION.lock().unwrap();
    fs::create_dir_all(root)?;
    let staging = root.join(format!(".{run_id}"));
    let dir = root.join(run_id);
    fs::create_dir(&staging)?;
    let written = (|| {
        qb_store::write_run_columns(&staging, equity, trades)?;
        fs::write(staging.join("stderr.log"), tail)?;
        fs::write(
            staging.join("error.json"),
            serde_json::to_vec_pretty(detail)?,
        )?;
        fs::rename(&staging, &dir)?;
        Ok::<_, anyhow::Error>(())
    })();
    if written.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    written?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.file_name().to_string_lossy().starts_with("run_") {
            let meta = entry.metadata()?;
            entries.push((meta.modified().or_else(|_| meta.created())?, entry.path()));
        }
    }
    entries.sort_unstable();
    let excess = entries.len().saturating_sub(RETAIN_FAILURES);
    for (_, path) in entries.into_iter().take(excess) {
        fs::remove_dir_all(path)?;
    }
    Ok(dir)
}
