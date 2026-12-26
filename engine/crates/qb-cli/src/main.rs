use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use qb_backtest::{BacktestOutput, RunContext, run_backtest};
use qb_data::{DataManager, MarketPanel, Registry, SourceEntry, UniverseEntry, UniverseKind, WorkspaceConfig, default_registry_path};
use qb_data::trust::{trust_new_workspace, trust_workspace, untrust_workspace_with_path, valid_sha256, workspace_status};
use qb_schema::{
    BacktestRunSummary, Direction, ExecutionConfig, FactorSource, FactorSpec, PortfolioConfig,
    RebalanceSchedule, RunWindow, SelectionRule, SignalWeight, StrategySpec, Timeframe, WeightingScheme,
};
use qb_server::EngineState;
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod classic;
mod hypothesis;

#[path = "scaffold.rs"]
mod strategy_scaffold;

#[derive(Parser)]
#[command(name = "qb", about = "Orrery: Agent-native quantitative research engine CLI", version = env!("QB_CLI_VERSION"))]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the local HTTP + WebSocket engine daemon for a workspace.
    Serve {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        /// Loopback port (defaults to 17321 with a fallback to a free port).
        #[arg(long)]
        port: Option<u16>,
        /// Create a minimal workspace if it has not been initialized yet.
        #[arg(long)]
        init_if_missing: bool,
        /// Shut down when the parent closes the engine's stdin.
        #[arg(long)]
        exit_on_stdin_eof: bool,
        /// Accept Alpaca control frames from a parent process over a stdin pipe.
        #[arg(long)]
        alpaca_stdin: bool,
    },
    /// Start the MCP stdio server connected to a running engine daemon.
    Mcp {
        #[arg(long, conflicts_with = "workspace")]
        engine_url: Option<String>,
        #[arg(long, conflicts_with = "engine_url")]
        workspace: Option<PathBuf>,
        /// Follow the active workspace or external engine selected in Orrery.
        #[arg(long, conflicts_with_all = ["workspace", "engine_url"])]
        follow_app: bool,
    },
    /// Export all core JSON Schemas to a directory (for Swift / Agent tooling).
    ExportSchemas {
        #[arg(long, default_value = "spec")]
        out: PathBuf,
    },
    /// Run a backtest using the workspace's running daemon when available.
    /// The spec file is a BacktestRequest: { strategy, universe_id?, source_id?, window, benchmark? }.
    Backtest {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Benchmark full, in-memory factor calculations and backtests against synthetic daily bars.
    Bench {
        #[arg(long, default_value_t = 5000)]
        symbols: usize,
        #[arg(long, default_value_t = 2500)]
        dates: usize,
        #[arg(long, default_value_t = 5)]
        runs: usize,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long, value_enum, default_value = "monthly_first")]
        rebalance: BenchRebalance,
    },
    /// Import a result computed elsewhere: daily target weights (replayed by the engine)
    /// or an equity / return series (metrics only).
    ImportRun(ImportRunArgs),
    /// Manage registered data sources (global registry).
    #[command(subcommand)]
    Source(SourceCmd),
    /// Manage registered universes (global registry).
    #[command(subcommand)]
    Universe(UniverseCmd),
    /// Inspect or change trust for a local workspace.
    #[command(subcommand)]
    Workspace(WorkspaceCmd),
    /// List research hypotheses or approve additional out-of-sample access.
    #[command(subcommand)]
    Hypothesis(hypothesis::HypothesisCmd),
    /// List, tag or archive research items.
    #[command(subcommand)]
    Labels(LabelsCmd),
    /// Work with factor expressions.
    #[command(subcommand)]
    Factor(FactorCmd),
    /// Manage categorical datasets for a workspace.
    Dataset {
        #[command(subcommand)]
        command: DatasetCommands,
    },
    /// Generate a subprocess strategy from an official template.
    Strategy {
        #[command(subcommand)]
        command: StrategyCommands,
    },
}

#[derive(Subcommand)]
enum LabelsCmd {
    /// List labels for factors and runs.
    List {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        include_archived: bool,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
    /// Replace tags or change the archive status of a factor or run.
    Set {
        kind: String,
        id: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Clear all tags on the target.
        #[arg(long, conflicts_with = "tags")]
        clear_tags: bool,
        #[arg(long, conflicts_with = "unarchive")]
        archive: bool,
        #[arg(long)]
        unarchive: bool,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
}

#[derive(Subcommand)]
enum FactorCmd {
    /// Browse, try, and adopt built-in formulas.
    #[command(subcommand)]
    Classic(classic::ClassicCmd),
    /// Validate the DSL expression and optionally check a registered source's fields.
    Validate {
        #[arg(allow_negative_numbers = true)]
        expression: String,
        #[arg(long)]
        source: Option<String>,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// Review and authorize the current workspace registry.
    Trust {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        expect_sha256: Option<String>,
    },
    /// Revoke the workspace's trust record.
    Untrust {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
    /// Show workspace trust and the local custom adapter commands.
    Status {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DatasetCommands {
    /// Register categorical labels from a Parquet or Arrow IPC stream file.
    Register {
        #[arg(long)]
        id: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "cli")]
        source: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
}

#[derive(Subcommand)]
enum StrategyCommands {
    /// Generate strategy.py, strategy.toml and README.md.
    Scaffold {
        #[arg(long, value_enum, default_value = "python")]
        lang: StrategyLanguage,
        #[arg(long, value_enum, default_value = "pairs")]
        template: StrategyTemplate,
        #[arg(long)]
        name: String,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum StrategyLanguage {
    Python,
}

#[derive(Clone, Copy, ValueEnum)]
enum StrategyTemplate {
    Pairs,
    #[value(alias = "rolling_ml")]
    RollingMl,
    Mvo,
}

impl StrategyTemplate {
    fn name(self) -> &'static str {
        match self {
            Self::Pairs => "pairs",
            Self::RollingMl => "rolling-ml",
            Self::Mvo => "mvo",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "snake_case")]
enum BenchRebalance {
    Daily,
    WeeklyMon,
    MonthlyFirst,
}

#[derive(Subcommand)]
enum SourceCmd {
    /// Inspect security segments and gaps, or select a specific segment for candles.
    Segments {
        id: String,
        #[arg(long)] symbol: Option<String>,
        #[arg(long)] segment_id: Option<String>,
        #[arg(long)] snapshot: Option<String>,
    },
    /// List registered sources with fields, coverage and errors (starts their adapters).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Check a registered source end to end: describe, instruments, sample reads, format rules.
    Test {
        id: String,
        /// Comma-separated global ids to sample (default: first, middle and last instrument).
        #[arg(long)]
        symbols: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Register (or replace) a source. Raw data is read in place; nothing is copied.
    Register {
        id: String,
        #[arg(long)]
        name: String,
        /// US / CN / HK / CRYPTO
        #[arg(long)]
        market: String,
        /// 1w / 1d / 4h / 1h / 15m / 5m / 1m
        #[arg(long, default_value = "1d")]
        frequency: String,
        #[arg(long)]
        timezone: String,
        #[arg(long)]
        currency: String,
        /// raw / split / total_return
        #[arg(long)]
        adjustment: String,
        /// Raw data directory or a single standard CSV/Parquet file.
        #[arg(long)]
        path: PathBuf,
        /// `standard`, an adapter executable, or an adapter cargo project directory.
        #[arg(long)]
        adapter: String,
        /// Extra adapter arguments `key=value` (e.g. `layout=long` for the standard adapter). Repeatable.
        #[arg(long = "arg")]
        args: Vec<String>,
        /// Make this the market's primary source.
        #[arg(long)]
        primary: bool,
        /// Keep the registration even if the sample check fails.
        #[arg(long)]
        force: bool,
    },
    /// Remove a source from the registry (raw data is untouched).
    Remove { id: String },
    /// Create a cargo project for a custom Rust adapter.
    Scaffold {
        dir: PathBuf,
        /// Package name (default: the directory name).
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum UniverseCmd {
    /// List registered universes.
    List,
    /// Register (or replace) a universe.
    Register {
        id: String,
        #[arg(long)]
        market: String,
        /// static / membership / all
        #[arg(long = "type")]
        kind: String,
        #[arg(long)]
        name: Option<String>,
        /// For `static`: comma-separated global ids.
        #[arg(long)]
        symbols: Option<String>,
        /// For `membership` / `all`: the source that defines membership.
        #[arg(long)]
        source: Option<String>,
        /// For `membership`: table name served by the source's adapter (default: the universe id).
        #[arg(long)]
        membership: Option<String>,
    },
    /// Remove a universe from the registry.
    Remove { id: String },
}

fn main() -> Result<()> {
    // The built-in `standard` adapter runs as `qb adapter-standard serve|test …` (a separate process, like any adapter).
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("adapter-standard") {
        qb_adapter_sdk::run_with_args(&argv[2..], qb_adapter_standard::StandardAdapter::new);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "qb_server=info,qb_cli=info,qb_data=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Serve { workspace, port, init_if_missing, exit_on_stdin_eof, alpaca_stdin } => {
            serve(workspace, port, init_if_missing, exit_on_stdin_eof, alpaca_stdin)
        }
        Commands::Workspace(command) => workspace_cmd(command),
        Commands::Hypothesis(command) => tokio::runtime::Runtime::new()?.block_on(hypothesis::run(command)),
        Commands::Labels(command) => tokio::runtime::Runtime::new()?.block_on(labels_cmd(command)),
        Commands::Factor(FactorCmd::Classic(command)) => {
            tokio::runtime::Runtime::new()?.block_on(classic::run(command))
        }
        Commands::Factor(FactorCmd::Validate { expression, source, workspace }) => {
            tokio::runtime::Runtime::new()?.block_on(validate_factor(expression, source, &workspace))
        }
        Commands::Mcp { engine_url, workspace, follow_app } => tokio::runtime::Runtime::new()?.block_on(async {
            if follow_app {
                qb_mcp::run_stdio_mcp_following_app(|workspace| async move {
                    resolve_workspace_engine(&workspace).await
                }).await
            } else if let Some(workspace) = &workspace {
                qb_mcp::run_stdio_mcp_with_resolver(|| resolve_workspace_engine(workspace)).await
            } else {
                qb_mcp::run_stdio_mcp(engine_url.unwrap_or_else(|| format!("http://127.0.0.1:{DEFAULT_PORT}"))).await
            }
        }),
        Commands::ExportSchemas { out } => {
            fs::create_dir_all(&out)?;
            let schemas = qb_schema::export_all_schemas();
            for (name, val) in &schemas {
                let path = out.join(format!("{}.schema.json", name));
                fs::write(&path, serde_json::to_string_pretty(val)?)?;
            }
            println!("Exported {} JSON Schemas to {}", schemas.len(), out.display());
            Ok(())
        }
        Commands::Backtest { workspace, spec, json } => {
            let ws_abs = fs::canonicalize(&workspace)?;
            let raw = fs::read_to_string(&spec)?;
            let req = parse_backtest_request(&raw, &spec)?;
            let t0 = std::time::Instant::now();
            let summary = tokio::runtime::Runtime::new()?.block_on(async {
                if let Some(daemon) = LocalDaemon::for_workspace(&ws_abs).await? {
                    daemon.post("/api/v1/runs", serde_json::to_value(req)?).await
                } else {
                    EngineState::load(&ws_abs)?.execute_backtest(req)
                }
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
                return Ok(());
            }
            println!(
                "Run {} on {}/{} completed in {:.1}ms | Full CAGR: {:.2}% Sharpe: {:.2} MaxDD: {:.2}% | OOS CAGR: {:.2}% Sharpe: {:.2} (Bench OOS CAGR: {:.2}%)",
                summary.run_id,
                summary.universe_id,
                summary.source_id,
                t0.elapsed().as_secs_f64() * 1000.0,
                summary.metrics.full.cagr * 100.0,
                summary.metrics.full.sharpe,
                summary.metrics.full.max_dd * 100.0,
                summary.metrics.out_of_sample.cagr * 100.0,
                summary.metrics.out_of_sample.sharpe,
                summary.metrics.benchmark_oos.cagr * 100.0,
            );
            Ok(())
        }
        Commands::Bench { symbols, dates, runs, seed, rebalance } => {
            bench(symbols, dates, runs, seed, rebalance)
        }
        Commands::ImportRun(args) => import_run(args),
        Commands::Source(cmd) => source_cmd(cmd),
        Commands::Universe(cmd) => universe_cmd(cmd),
        Commands::Dataset {
            command: DatasetCommands::Register { id, file, source, name, workspace },
        } => {
            let config = WorkspaceConfig::load(&workspace)?;
            let datasets = config.state_dir_path(&workspace).join("datasets");
            let data = DataManager::open_for_workspace(&default_registry_path(), &workspace, datasets)?;
            let (info, warnings) = qb_data::dataset::register_from_file_with_warnings(&data, &id, name, source, &file)?;
            print_registry_warnings(&warnings);
            notify_daemon(&workspace);
            println!("{}", serde_json::to_string_pretty(&info)?);
            Ok(())
        }
        Commands::Strategy {
            command: StrategyCommands::Scaffold { lang: StrategyLanguage::Python, template, name, out, force },
        } => {
            let dir = strategy_scaffold::generate(&name, template.name(), out.as_deref(), force)?;
            println!("Generated Python strategy in {}", dir.display());
            Ok(())
        }
    }
}

fn parse_backtest_request(raw: &str, path: &Path) -> Result<qb_schema::BacktestRequest> {
    let invalid_json = || {
        format!("{} is not a BacktestRequest {{ strategy, universe_id?, source_id?, window }}", path.display())
    };
    qb_server::validate_raw_strategy(&serde_json::from_str(raw).with_context(invalid_json)?)?;
    serde_json::from_str(raw).with_context(invalid_json)
}

const BENCH_FORMULAS: [(&str, &str); 3] = [
    ("mean", "close / ts_mean(close, 20) - 1"),
    ("volatility_rank", "cs_rank(ts_std(ret, 20))"),
    (
        "range_rank",
        "(close - ts_min(low, 60)) / (ts_max(high, 60) - ts_min(low, 60) + 1e-6) + cs_rank((close - ts_min(low, 60)) / (ts_max(high, 60) - ts_min(low, 60) + 1e-6))",
    ),
];
const BENCHMARK_SYMBOL: &str = "US:SPY";

fn bench(
    symbols: usize,
    dates: usize,
    runs: usize,
    seed: u64,
    rebalance: BenchRebalance,
) -> Result<()> {
    // Include two eligible securities, the benchmark column, and enough dates for
    // a 60-bar lookback followed by a monthly decision and a next-day fill.
    if symbols < 3 || dates < 84 || runs == 0 {
        bail!("bench requires at least 3 symbols, 84 dates and 1 run");
    }
    let panel = Arc::new(bench_panel(symbols, dates, seed)?);
    let split = dates * 7 / 10;
    let context = RunContext {
        window: RunWindow {
            in_sample: [panel.bar_label(0), panel.bar_label(split - 1)],
            out_of_sample: [panel.bar_label(split), panel.bar_label(dates - 1)],
        },
        benchmark: BENCHMARK_SYMBOL.into(),
        execution: ExecutionConfig::preset("US"),
        cost_sensitivity_bps: vec![0.0, 5.0, 10.0, 20.0],
    };
    let schedule = match rebalance {
        BenchRebalance::Daily => RebalanceSchedule::Daily,
        BenchRebalance::WeeklyMon => RebalanceSchedule::WeeklyMon,
        BenchRebalance::MonthlyFirst => RebalanceSchedule::MonthlyFirst,
    };
    println!(
        "symbols={symbols} dates={dates} runs={runs} seed={seed} rebalance={} build={} range={}..{} oos={} benchmark={BENCHMARK_SYMBOL}",
        rebalance.to_possible_value().unwrap().get_name(),
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        context.window.start(),
        context.window.end(),
        context.window.out_of_sample[0],
    );
    println!(
        "strategy=long_only_top50_equal cap=0.05 leverage=false fill=next_open lag=1 baseline_cost_bps=7 cost_grid_bps=0,5,10,20 close_nan={} members={}",
        panel.close.iter().filter(|v| v.is_nan()).count(),
        panel.member.iter().filter(|&&m| m).count(),
    );

    let mut cases = Vec::new();
    for (id, expression) in BENCH_FORMULAS {
        let factor = FactorSpec {
            id: id.into(),
            name: id.into(),
            version: "1.0.0".into(),
            category: "benchmark".into(),
            source: FactorSource::Dsl {
                expression: expression.into(),
            },
            tags: vec![],
            description: String::new(),
            created_by: "qb bench".into(),
            requires: vec![],
            scope: None,
            coverage: None,
            parent_factor_id: None,
        };
        let strategy = StrategySpec {
            subprocess: None,
            spec_version: None,
            timeframe: None,
            id: id.into(),
            name: id.into(),
            parent_run_id: None,
            change_note: String::new(),
            signals: vec![SignalWeight {
                factor_id: id.into(),
                weight: 1.0,
            }],
            portfolio: PortfolioConfig {
                overlay: vec![],
                scale: vec![],
                exit: vec![],
                direction: Some(Direction::LongOnly),
                selection: Some(SelectionRule::TopN { n: 50 }),
                filters: vec![],
                weighting: Some(WeightingScheme::Equal),
                rebalance: Some(schedule.clone()),
                rebalance_config: None,
                max_position_weight: 0.05,
                allow_leverage: Some(false),
                select: None,
                sizing: None,
                budget: None,
            },
            execution_overrides: Default::default(),
            created_by: "qb bench".into(),
        };
        println!("formula={id} expression={expression}");
        let mut timings = Vec::with_capacity(runs);
        let mut expected = None;
        for run in 1..=runs {
            let start = Instant::now();
            let matrix = qb_factor::compute_factor(&panel, &factor, Path::new("."))?;
            let factor_time = start.elapsed();
            let matrices = [(id.to_owned(), matrix)].into();
            let output = run_backtest(&panel, &matrices, &strategy, &context, id, 0)?;
            let total = start.elapsed();
            let (factor_ms, backtest_ms, total_ms) = (
                factor_time.as_secs_f64() * 1000.0,
                (total - factor_time).as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0,
            );
            let output_check = bench_output_check(&output, dates)?;
            if expected.get_or_insert(output_check.clone()) != &output_check {
                bail!("{id} produced inconsistent output on run {run}");
            }
            println!(
                "run={run} factor_ms={factor_ms:.3} backtest_ms={backtest_ms:.3} total_ms={total_ms:.3} {output_check}"
            );
            timings.push((factor_ms, backtest_ms, total_ms));
        }
        bench_medians("median", id, &timings);
        cases.push((factor, strategy, expected.unwrap()));
    }

    let cache = qb_data::sources::FactorCache::from_env();
    let panel = cache.snapshot(panel);
    for (factor, strategy, expected) in cases {
        let id = factor.id.as_str();
        let lookup = || qb_factor::compute_factor_cached(&cache, &panel, &factor, Path::new("."));
        let primed = lookup()?;
        if !Arc::ptr_eq(&primed, &lookup()?) {
            println!("factor_cache_hits=unavailable formula={id} (entry did not fit in the configured cache)");
            continue;
        }
        let mut timings = Vec::with_capacity(runs);
        for run in 1..=runs {
            let start = Instant::now();
            let matrix = lookup()?;
            let factor_time = start.elapsed();
            let matrices = [(id.to_owned(), matrix.as_slice())].into();
            let output = run_backtest(&panel, &matrices, &strategy, &context, id, 0)?;
            let total = start.elapsed();
            let (factor_ms, backtest_ms, total_ms) = (
                factor_time.as_secs_f64() * 1000.0,
                (total - factor_time).as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0,
            );
            if !Arc::ptr_eq(&primed, &matrix) || bench_output_check(&output, dates)? != expected {
                bail!("{id} cache-hit run {run} did not reuse the original matrix and reproduce the cold output");
            }
            println!("cache_hit formula={id} run={run} factor_ms={factor_ms:.3} backtest_ms={backtest_ms:.3} total_ms={total_ms:.3} {expected}");
            timings.push((factor_ms, backtest_ms, total_ms));
        }
        bench_medians("cache_median", id, &timings);
    }
    Ok(())
}

fn bench_medians(label: &str, id: &str, timings: &[(f64, f64, f64)]) {
    println!(
        "{label} formula={id} factor_ms={:.3} backtest_ms={:.3} total_ms={:.3}",
        median_ms(timings.iter().map(|x| x.0).collect()),
        median_ms(timings.iter().map(|x| x.1).collect()),
        median_ms(timings.iter().map(|x| x.2).collect()),
    );
}

fn bench_output_check(output: &BacktestOutput, dates: usize) -> Result<String> {
    if output.trades.is_empty()
        || output.equity_curve.len() != dates
        || output.summary.cost_sensitivity.len() != 4
    {
        bail!(
            "expected a full {dates}-bar equity curve, four cost scenarios, and at least one trade"
        );
    }
    let end = output.equity_curve.last().unwrap();
    let (finite, sum) = output
        .composite_signal
        .iter()
        .filter(|v| v.is_finite())
        .fold((0, 0.0), |(count, sum), &v| (count + 1, sum + v));
    if finite == 0 || !sum.is_finite() || !end.equity.is_finite() {
        bail!("invalid benchmark output");
    }
    Ok(format!(
        "finite_signals={finite} signal_sum={sum:.9} equity_bars={dates} trades={} end_equity={:.12} benchmark_equity={:.12}",
        output.trades.len(),
        end.equity,
        end.benchmark_equity,
    ))
}

fn median_ms(mut values: Vec<f64>) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    let middle = values.len() / 2;
    (values[(values.len() - 1) / 2] + values[middle]) / 2.0
}

fn bench_panel(symbol_count: usize, date_count: usize, seed: u64) -> Result<MarketPanel> {
    let total = symbol_count
        .checked_mul(date_count)
        .context("bench dimensions overflow")?;
    let bars: Vec<i64> = (16_072..)
        .filter(|day| (day + 3) % 7 < 5)
        .take(date_count)
        .map(|day| day * 86_400_000)
        .collect();
    let symbols: Vec<_> = std::iter::once(BENCHMARK_SYMBOL.to_owned())
        .chain((1..symbol_count).map(|s| format!("US:QB{s:06}")))
        .collect();
    let mut panel = MarketPanel {
        source_id: "bench".into(),
        source_name: "Synthetic US daily bars".into(),
        universe_id: "bench".into(),
        market: "US".into(),
        price_adjusted: true,
        has_dividends: false,
        has_vwap: false,
        vwap_filled: Vec::new(),
        quality_warnings: 0,
        segments: Default::default(),
            split_adjustments: Vec::new(),
        bar_to_idx: bars
            .iter()
            .enumerate()
            .map(|(i, &bar)| (bar, i))
            .collect(),
        symbol_to_idx: symbols
            .iter()
            .enumerate()
            .map(|(i, s)| (s.clone(), i))
            .collect(),
        bar_ends: bars.iter().map(|&bar| qb_data::sessions::native_bar_end("US", Timeframe::D1, bar)).collect(),
        bars,
        timeframe: Timeframe::D1,
        bars_per_year_override: None,
        timezone: "UTC".into(),
        symbols,
        member: vec![false; total],
        open: vec![f64::NAN; total],
        high: vec![f64::NAN; total],
        low: vec![f64::NAN; total],
        close: vec![f64::NAN; total],
        volume: vec![f64::NAN; total],
        vwap: vec![f64::NAN; total],
        dividend: vec![0.0; total],
        ret: vec![f64::NAN; total],
        open_to_next_open_ret: vec![f64::NAN; total],
        close_to_next_close_ret: vec![f64::NAN; total],
        adv20: vec![f64::NAN; total],
        extra: BTreeMap::new(),
        categorical: BTreeMap::new(),
    };

    // SplitMix64 keeps the panel reproducible across builds without a dependency.
    let mut state = seed;
    let mut uniform = || {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = state;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((x ^ (x >> 31)) >> 11) as f64 * (1.0 / (1_u64 << 53) as f64)
    };
    let mut last_close: Vec<_> = (0..symbol_count)
        .map(|_| 20.0 + 160.0 * uniform())
        .collect();
    let listings: Vec<_> = (0..symbol_count)
        .map(|s| if s > 2 && s % 47 == 0 { 5 + s % 29 } else { 0 })
        .collect();
    let mut adv = vec![(0.0, 0_usize); symbol_count];
    for t in 0..date_count {
        let market = 0.0003 + (uniform() - 0.5) * 0.025;
        for s in 0..symbol_count {
            let i = t * symbol_count + s;
            let suspended = uniform() < 0.001 && s > 2;
            let listed = t >= listings[s];
            panel.member[i] = s != 0 && listed && (s <= 2 || (t + s * 17) % 307 < 285);
            let overnight = if s == 0 {
                market * 0.4
            } else {
                market * 0.4 + (uniform() - 0.5) * 0.018
            };
            let intraday = if s == 0 {
                market * 0.6
            } else {
                market * 0.6 + (uniform() - 0.5) * 0.042
            };
            let open = last_close[s] * (1.0 + overnight);
            let close = open * (1.0 + intraday);
            last_close[s] = close;
            let (sum, count) = &mut adv[s];
            if t >= 20 {
                let old = i - 20 * symbol_count;
                if panel.close[old].is_finite() {
                    *sum -= panel.close[old] * panel.volume[old];
                    *count -= 1;
                }
            }
            if listed && !suspended {
                let volume = (120_000.0 + uniform() * 3_000_000.0).round();
                panel.open[i] = open;
                panel.close[i] = close;
                panel.high[i] = open.max(close) * (1.0 + uniform() * 0.015);
                panel.low[i] = open.min(close) * (1.0 - uniform() * 0.015);
                panel.volume[i] = volume;
                *sum += close * volume;
                *count += 1;
                if t > 0 {
                    let prev = i - symbol_count;
                    if panel.close[prev].is_finite() {
                        panel.ret[i] = close / panel.close[prev] - 1.0;
                        panel.close_to_next_close_ret[prev] = panel.ret[i];
                        panel.open_to_next_open_ret[prev] = open / panel.open[prev] - 1.0;
                    }
                }
            }
            if t >= 19 && *count >= 10 {
                panel.adv20[i] = *sum / *count as f64;
            }
        }
    }
    Ok(panel)
}

const DEFAULT_PORT: u16 = 17321;

async fn bind_engine(port: Option<u16>, default_port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let address = |port| SocketAddr::from(([127, 0, 0, 1], port));
    match tokio::net::TcpListener::bind(address(port.unwrap_or(default_port))).await {
        Err(err) if port.is_none() && err.kind() == ErrorKind::AddrInUse => {
            tokio::net::TcpListener::bind(address(0)).await
        }
        result => result,
    }
}

fn serve(workspace: PathBuf, port: Option<u16>, init_if_missing: bool, exit_on_stdin_eof: bool, alpaca_stdin: bool) -> Result<()> {
    if init_if_missing && WorkspaceConfig::init_if_missing(&workspace)? {
        trust_new_workspace(&workspace, &default_registry_path())?;
    }
    let ws_abs = fs::canonicalize(&workspace).with_context(|| format!("workspace not found: {}", workspace.display()))?;
    let state = EngineState::load(&ws_abs)?;
    let info = state.workspace_info();
    tracing::info!(
        target: "qb_cli",
        "Loaded workspace '{}': {} source(s), {} universe(s) from {}",
        info.name,
        info.sources.len(),
        info.universes.len(),
        info.registry_path
    );
    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async {
        let listener = bind_engine(port, DEFAULT_PORT).await?;
        let addr = listener.local_addr()?;
        let shutdown = shutdown_signal()?;
        let daemon_meta = state.config.state_dir_path(&ws_abs).join("daemon.json");
        let daemon_file = DaemonFile::publish(daemon_meta, &ws_abs, addr.port())?;
        {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{}", serde_json::json!({"event": "listening", "port": addr.port()}))?;
            stdout.flush()?;
        }
        let app = qb_server::build_router(state.clone());
        tracing::info!(target: "qb_cli", "quant-bench-engine listening on http://{}", addr);
        let scheduler = state.start_alpaca_scheduler();
        let mut eof = if alpaca_stdin {
            Some(state.start_alpaca_stdin_control())
        } else {
            exit_on_stdin_eof.then(stdin_eof)
        };
        let shutdown = async {
            tokio::select! {
                _ = shutdown => {},
                _ = async {
                    match eof.as_mut().filter(|_| exit_on_stdin_eof) {
                        Some(eof) => { let _ = eof.await; }
                        None => std::future::pending().await,
                    }
                } => {},
            }
            state.request_shutdown();
        };
        let result = serve_until_shutdown(listener, app, shutdown).await;
        state.request_shutdown();
        scheduler.abort();
        // Keep the workspace lock through daemon metadata cleanup, including after a timeout.
        drop(daemon_file);
        result
    });
    drop(state);
    rt.shutdown_timeout(Duration::from_millis(200));
    result
}

fn stdin_eof() -> tokio::sync::oneshot::Receiver<()> {
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0; 1024];
        while matches!(stdin.read(&mut buffer), Ok(n) if n > 0) {}
        let _ = send.send(());
    });
    receive
}

async fn serve_until_shutdown(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let (signal, wait) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = wait.await;
    }).into_future();
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => return Ok(result?),
        _ = shutdown => { let _ = signal.send(()); }
    }
    match tokio::time::timeout(Duration::from_secs(5), &mut server).await {
        Ok(result) => result?,
        Err(_) => tracing::warn!(target: "qb_cli", "engine shutdown exceeded the 5-second drain deadline"),
    }
    Ok(())
}

#[cfg(unix)]
fn shutdown_signal() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> Result<impl Future<Output = ()>> {
    Ok(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "could not listen for Ctrl-C");
        }
    })
}

struct DaemonFile(PathBuf);

impl DaemonFile {
    fn publish(path: PathBuf, workspace: &Path, port: u16) -> Result<Self> {
        let pid = std::process::id();
        let metadata = serde_json::to_vec_pretty(&serde_json::json!({
            "port": port,
            "url": format!("http://127.0.0.1:{port}"),
            "workspace": workspace.display().to_string(),
            "pid": pid,
            "version": concat!("qb ", env!("QB_CLI_VERSION")),
        }))?;
        let temporary = path.with_file_name(format!(".daemon-{pid}.json.tmp"));
        let mut file = fs::File::create_new(&temporary)?;
        let result = file.write_all(&metadata);
        drop(file);
        let result = result.and_then(|()| fs::rename(&temporary, &path));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.with_context(|| format!("could not publish {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for DaemonFile {
    fn drop(&mut self) {
        let pid = read_daemon_metadata(&self.0).ok().flatten()
            .and_then(|record| record.get("pid")?.as_u64());
        if pid == Some(u64::from(std::process::id()))
            && let Err(error) = fs::remove_file(&self.0)
        {
            tracing::warn!(%error, path = %self.0.display(), "could not remove daemon metadata");
        }
    }
}

fn read_daemon_metadata(path: &Path) -> Result<Option<serde_json::Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

struct LocalDaemon {
    client: reqwest::Client,
    base: String,
}

async fn resolve_workspace_engine(workspace: &Path) -> Result<String> {
    Ok(LocalDaemon::require_for_workspace(workspace).await?.base)
}

impl LocalDaemon {
    async fn require_for_workspace(workspace: &Path) -> Result<Self> {
        let absolute = fs::canonicalize(workspace)
            .with_context(|| format!("workspace not found: {}; open it in Orrery to start the engine", workspace.display()))?;
        Self::for_workspace(&absolute).await?
            .ok_or_else(|| anyhow!("no running engine for {}; open it in Orrery or run qb serve", absolute.display()))
    }

    async fn for_workspace(workspace: &Path) -> Result<Option<Self>> {
        const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

        let config = WorkspaceConfig::load(workspace)?;
        let metadata = config.state_dir_path(workspace).join("daemon.json");
        let port = read_daemon_metadata(&metadata)?
            .and_then(|record| record.get("port")?.as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .filter(|&port| port != 0);
        let Some(port) = port else {
            return Ok(None);
        };
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(PROBE_TIMEOUT)
            .build()?;
        let probe = client.get(format!("{base}/api/v1/workspace")).timeout(PROBE_TIMEOUT);
        let response = match probe.send().await {
            Ok(response) => response,
            Err(_) => return Ok(None),
        };
        if !response.status().is_success() {
            return Ok(None);
        }
        let Ok(info) = response.json::<serde_json::Value>().await else {
            return Ok(None);
        };
        let Some(root) = info.get("root_dir").and_then(serde_json::Value::as_str) else {
            return Ok(None);
        };
        if !fs::canonicalize(root).is_ok_and(|root| root == workspace) {
            return Ok(None);
        }
        Ok(Some(Self { client, base }))
    }

    fn url(&self, path: &str) -> Result<reqwest::Url> {
        Ok(reqwest::Url::parse(&format!("{}{path}", self.base))?)
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        Self::check_status(self.client.get(self.url(path)?).send().await?).await
    }

    async fn post_json(&self, url: reqwest::Url, body: &serde_json::Value) -> Result<reqwest::Response> {
        Self::check_status(self.client.post(url).json(body).send().await?).await
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> Result<BacktestRunSummary> {
        eprintln!("Forwarding to Orrery engine at {}", self.base);
        Ok(self.post_json(self.url(path)?, &body).await?.json().await?)
    }

    async fn check_status(response: reqwest::Response) -> Result<reqwest::Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.context(format!("HTTP {status} from the local daemon"))?;
        let error = serde_json::from_str::<serde_json::Value>(&body).ok()
            .and_then(|value| value.get("error")?.as_str().map(str::to_owned))
            .unwrap_or(body);
        bail!("HTTP {status} from the local daemon: {error}");
    }
}

async fn labels_cmd(command: LabelsCmd) -> Result<()> {
    use serde_json::json;

    const LABELS: &str = "/api/v1/labels";
    let response = match command {
        LabelsCmd::List { kind, tag, include_archived, workspace } => {
            let daemon = LocalDaemon::require_for_workspace(&workspace).await?;
            let url = daemon.url(LABELS)?;
            let query: Vec<_> = [("kind", kind), ("tag", tag)]
                .into_iter().filter_map(|(key, value)| value.map(|value| (key, value))).collect();
            LocalDaemon::check_status(daemon.client.get(url).query(&query)
                .query(&[("include_archived", include_archived)]).send().await?).await?
        }
        LabelsCmd::Set { kind, id, tags, clear_tags, archive, unarchive, workspace } => {
            anyhow::ensure!(
                [&kind, &id].into_iter().all(|part| !matches!(part.as_str(), "" | "." | "..")),
                "labels set requires a valid kind and id"
            );
            let daemon = LocalDaemon::require_for_workspace(&workspace).await?;
            let mut url = daemon.url(LABELS)?;
            url.path_segments_mut().map_err(|_| anyhow!("invalid engine URL"))?.extend([kind, id]);
            let mut body = json!({});
            if clear_tags {
                body["tags"] = json!([]);
            } else if !tags.is_empty() {
                body["tags"] = json!(tags);
            }
            if archive || unarchive {
                body["archived"] = json!(archive);
            }
            LocalDaemon::check_status(daemon.client.patch(url).json(&body).send().await?).await?
        }
    };
    print_json_response(response).await
}

async fn validate_factor(expression: String, source: Option<String>, workspace: &Path) -> Result<()> {
    let daemon = LocalDaemon::require_for_workspace(workspace).await?;
    let body = serde_json::json!({ "expression": expression, "source_id": source });
    let response = daemon.post_json(daemon.url("/api/v1/factors/validate")?, &body).await?;
    let result: serde_json::Value = response.json().await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    if result["ok"] == serde_json::Value::Bool(false) {
        std::process::exit(1);
    }
    Ok(())
}

async fn print_json_response(response: reqwest::Response) -> Result<()> {
    let body: serde_json::Value = response.json().await?;
    println!("{}", serde_json::to_string_pretty(&body)?);
    Ok(())
}

/// Return whether the reload was confirmed once a daemon's workspace identity is verified.
fn notify_running_engine_reload(workspace: &Path) -> Option<bool> {
    let runtime = tokio::runtime::Runtime::new().ok()?;
    let result = runtime.block_on(async {
        let daemon = LocalDaemon::for_workspace(workspace).await.ok().flatten()?;
        let confirmed = daemon.client.post(format!("{}/api/v1/registry/reload", daemon.base))
            .timeout(Duration::from_secs(5)).send().await
            .is_ok_and(|response| response.status().is_success());
        Some(confirmed)
    });
    if result == Some(true) {
        eprintln!("(the running engine reloaded the registry)");
    }
    result
}

fn registry_daemon_addr(root: &Path) -> Option<SocketAddr> {
    let metadata = read_daemon_metadata(&root.join(".quant-bench/daemon.json")).ok()??;
    let port = u16::try_from(metadata.get("port")?.as_u64()?).ok()?;
    (port != 0).then(|| SocketAddr::from(([127, 0, 0, 1], port)))
}

fn notify_daemon(root: &Path) {
    const NO_ENGINE: &str = "没有发现运行中的引擎，App 下次刷新时会读到改动";
    if let Ok(workspace) = fs::canonicalize(root) && workspace.join("quant-bench.toml").is_file() {
        if notify_running_engine_reload(&workspace).is_none() {
            eprintln!("{NO_ENGINE}");
        }
        return;
    }
    let Some(addr) = registry_daemon_addr(root) else {
        eprintln!("{NO_ENGINE}");
        return;
    };
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(300)) else {
        return;
    };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = s.write_all(b"POST /api/v1/registry/reload HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    if buf.starts_with("HTTP/1.1 200") {
        eprintln!("(the running engine reloaded the registry)");
    }
}

fn print_workspace_trust(workspace: &Path, info: &qb_schema::WorkspaceTrustInfo) -> Result<()> {
    println!("Workspace: {}", workspace.display());
    println!("Trust: {}", if info.trusted { "trusted" } else { "untrusted" });
    if let Some(reason) = info.reason {
        println!("Reason: {}", serde_json::to_value(reason)?.as_str().unwrap());
    }
    println!("registry.toml SHA-256: {}", info.registry_sha256.as_deref().unwrap_or("none"));
    for adapter in &info.custom_adapters {
        println!("Source: {}", adapter.source_id);
        println!("  Adapter: {}", adapter.adapter_path);
        println!("  Data: {}", adapter.data_path);
        println!("  argv: {}", serde_json::to_string(&adapter.argv)?);
    }
    Ok(())
}

fn workspace_cmd(command: WorkspaceCmd) -> Result<()> {
    let registry = default_registry_path();
    match command {
        WorkspaceCmd::Trust { workspace, yes, expect_sha256 } => {
            let (workspace, info) = workspace_status(&workspace, &registry)?;
            print_workspace_trust(&workspace, &info)?;
            let displayed = info.registry_sha256.as_deref();
            if let Some(expected) = expect_sha256.as_deref() {
                let expected = if expected.eq_ignore_ascii_case("none") {
                    None
                } else {
                    anyhow::ensure!(valid_sha256(expected), "--expect-sha256 requires 64 lowercase hexadecimal digits or 'none'");
                    Some(expected)
                };
                anyhow::ensure!(displayed == expected,
                    "registry.toml changed: expected SHA-256 {}, found {}; review the commands again",
                    expected.unwrap_or("none"), displayed.unwrap_or("none"));
            }
            if !yes {
                let stdin = std::io::stdin();
                anyhow::ensure!(stdin.is_terminal(), "workspace trust requires a terminal confirmation or --yes");
                print!("Trust this workspace? [y/N] ");
                std::io::stdout().flush()?;
                let mut answer = String::new();
                stdin.read_line(&mut answer)?;
                anyhow::ensure!(["y", "yes"].iter().any(|yes| answer.trim().eq_ignore_ascii_case(yes)), "workspace trust declined");
            }
            trust_workspace(&workspace, &registry, displayed)?;
            println!("Trusted {}", workspace.display());
            let _ = notify_running_engine_reload(&workspace);
        }
        WorkspaceCmd::Untrust { workspace } => {
            let (canonical, revoked) = untrust_workspace_with_path(&workspace)?;
            if revoked {
                println!("Revoked trust for {}", canonical.display());
                if notify_running_engine_reload(&canonical) == Some(false) {
                    eprintln!("正在运行的引擎没有确认撤销，请在 App 中重载或重启引擎");
                }
            } else {
                println!("Workspace is already untrusted: {}", canonical.display());
            }
        }
        WorkspaceCmd::Status { workspace, json } => {
            let (workspace, info) = workspace_status(&workspace, &registry)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                print_workspace_trust(&workspace, &info)?;
            }
        }
    }
    Ok(())
}

fn dividend_adjustment_warning(desc: &qb_adapter_sdk::SourceDescription) -> Option<&'static str> {
    (desc.adjustment == "total_return" && desc.fields.iter().any(|field| field == "dividend"))
        .then_some("total_return 价格已含分红，dividend 列将由引擎置为 0 以避免重复计算")
}

fn print_report(r: &qb_data::sources::ValidationReport) {
    if let Some(d) = &r.description {
        println!(
            "{}: {} {} {} {} adjustment={} order={:?} fields=[{}]{}",
            r.source_id,
            d.market,
            d.frequency,
            d.timezone,
            d.currency,
            d.adjustment,
            d.natural_order,
            d.fields.join(", "),
            if d.memberships.is_empty() { String::new() } else { format!(" memberships=[{}]", d.memberships.join(", ")) }
        );
    }
    println!("instruments: {}", r.instruments);
    for s in &r.samples {
        println!("read {}: {} rows in {} ms", s.what, s.rows, s.millis);
    }
    for w in &r.warnings {
        println!("  WARN  {}", w);
    }
    for e in &r.errors {
        println!("  ERROR {}", e);
    }
    println!("{}", if r.ok { "RESULT: PASS" } else { "RESULT: FAIL" });
}

fn open_registry_for_write(registry_path: &Path) -> Result<DataManager> {
    let workspace = Path::new(".");
    if workspace.join("quant-bench.toml").is_file() {
        let config = WorkspaceConfig::load(workspace)?;
        let datasets = config.state_dir_path(workspace).join("datasets");
        DataManager::open_for_workspace(registry_path, workspace, datasets)
    } else {
        DataManager::open(registry_path)
    }
}

fn print_registry_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

fn source_cmd(cmd: SourceCmd) -> Result<()> {
    let reg_path = default_registry_path();
    match cmd {
        SourceCmd::Segments { id, symbol, segment_id, snapshot } => {
            let dm = DataManager::open(&reg_path)?;
            let mut index = (*dm.segment_index(&id)?).clone();
            if snapshot.is_some_and(|s|s!=index.snapshot){bail!("snapshot_mismatch");}
            if let Some(symbol) = symbol {
                index.items.retain(|_, item| item.aliases.iter().any(|a|a.symbol==symbol));
                index.conflicts.retain(|s,_|s==&symbol);
                index.observations.retain(|s,_|s==&symbol);
                index.gaps.retain(|gap| gap["symbol"] == symbol);
            }
            if let Some(key)=segment_id {
                let (column,item)=index.items.iter().find(|(_,s)|s.segment_id==key).context("unknown_segment")?;
                let source=dm.source_entry(&id)?;
                let bars=if matches!(source.frequency.as_str(),"1m"|"5m"|"1h"){
                    let mut bars=Vec::new();
                    for a in &item.aliases {bars.extend(dm.intraday_range(&id,&a.symbol,a.start,a.end)?);}
                    bars
                }else{
                    dm.panel(&id,&qb_data::UniverseSel::Symbols(vec![item.display_symbol.clone()]),None,None,&[])?.symbol_candles(column)?
                };
                println!("{}",serde_json::json!({"source":id,"segment_id":key,"snapshot":index.snapshot,
                    "adjustment_risk":source.adjustment!="raw" && !index.segment_adjusted && item.adjustment_risk,"candles":bars}));
            }else{
                println!("{}", serde_json::to_string_pretty(&index)?);
            }
            Ok(())
        }
        SourceCmd::List { json } => {
            let dm = DataManager::open(&reg_path)?;
            let reg = dm.registry();
            let infos: Vec<_> = reg.sources.keys().map(|id| dm.source_info(id, true)).collect::<Result<_>>()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&infos)?);
                return Ok(());
            }
            println!("registry: {}", reg_path.display());
            if infos.is_empty() {
                println!("no sources registered (see `qb source register --help`)");
            }
            for i in infos {
                let cov = i.coverage.as_ref().map(|c| format!("{} instruments {}..{}", c.symbols, c.date_range[0], c.date_range[1])).unwrap_or_else(|| "-".into());
                println!("{:<24} {:<7} {:<3} {:<13} {}  [{}]", i.id, i.market, i.frequency, i.adjustment, cov, i.fields.join(","));
                println!("{:<24} {} ← {}", "", i.path, i.adapter);
                if let Some(e) = i.error {
                    println!("{:<24} ERROR {}", "", e);
                }
            }
            Ok(())
        }
        SourceCmd::Test { id, symbols, json } => {
            let dm = open_registry_for_write(&reg_path)?;
            let syms: Option<Vec<String>> = symbols.map(|s| s.split(',').map(|x| x.trim().to_string()).collect());
            let mut r = dm.validate_source(&id, syms.as_deref())?;
            if let Some(warning) = r.description.as_ref().and_then(dividend_adjustment_warning) {
                r.warnings.push(warning.into());
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print_report(&r);
            }
            if !r.ok {
                std::process::exit(1);
            }
            Ok(())
        }
        SourceCmd::Register { id, name, market, frequency, timezone, currency, adjustment, path, adapter, args, primary, force } => {
            // Absolute, but symlinks kept as written (the registry should survive a re-pointed link).
            if !path.exists() {
                bail!("data path not found: {}", path.display());
            }
            let path = std::path::absolute(&path)?;
            let adapter = if adapter == "standard" {
                adapter
            } else {
                if !Path::new(&adapter).exists() {
                    bail!("adapter not found: {}", adapter);
                }
                std::path::absolute(&adapter)?.display().to_string()
            };
            let mut adapter_args = BTreeMap::new();
            for a in args {
                let (k, v) = a.split_once('=').ok_or_else(|| anyhow!("--arg expects key=value, got '{}'", a))?;
                adapter_args.insert(k.to_string(), toml::Value::String(v.to_string()));
            }
            let entry = SourceEntry { name, market: market.clone(), frequency, timezone, currency, adjustment, path: path.display().to_string(), adapter,
                kind: Default::default(),
                delay: None,
                ffill_max_age: None, field_aggregations: Default::default(), bars_per_year: Default::default(), adapter_args };
            let dm = open_registry_for_write(&reg_path)?;
            let registration = dm.register_source_entry_from_cli(&id, &entry, primary, force)?;
            print_registry_warnings(&registration.warnings);
            print_report(&registration.report);
            if registration.skipped {
                bail!("登记跳过：同 ID 已被并发修改");
            }
            if !registration.report.ok && !force {
                bail!("sample check failed; '{}' was not registered (fix the problems above, or pass --force)", id);
            }
            println!("registered '{}' in {}", id, reg_path.display());
            notify_daemon(Path::new("."));
            Ok(())
        }
        SourceCmd::Remove { id } => {
            let dm = open_registry_for_write(&reg_path)?;
            let local = dm.is_source_shadowed(&id);
            let (_, warnings) = dm.update_registry_with_warnings(|r| {
                if !r.sources.contains_key(&id) && local {
                    bail!("source '{id}' is defined in read-only workspace-local registry.toml and has no global registration");
                }
                r.sources.remove(&id).ok_or_else(|| anyhow!("source '{}' is not registered", id))?;
                for m in r.markets.values_mut() {
                    if m.primary_source.as_deref() == Some(id.as_str()) {
                        m.primary_source = None;
                    }
                }
                Ok(())
            })?;
            print_registry_warnings(&warnings);
            println!("removed '{}' (raw data untouched)", id);
            notify_daemon(Path::new("."));
            Ok(())
        }
        SourceCmd::Scaffold { dir, name } => scaffold(&dir, name),
    }
}

fn universe_cmd(cmd: UniverseCmd) -> Result<()> {
    let reg_path = default_registry_path();
    match cmd {
        UniverseCmd::List => {
            let reg = Registry::load(&reg_path)?;
            for (id, u) in &reg.universes {
                let what = match u.kind {
                    UniverseKind::Static => format!("{} symbols", u.symbols.len()),
                    UniverseKind::Membership => format!("membership '{}' from {}", u.membership.clone().unwrap_or_else(|| id.clone()), u.source.clone().unwrap_or_default()),
                    UniverseKind::All => format!("all instruments of {}", u.source.clone().unwrap_or_default()),
                };
                println!("{:<20} {:<7} {:<11} {}", id, u.market, u.kind.as_str(), what);
            }
            Ok(())
        }
        UniverseCmd::Register { id, market, kind, name, symbols, source, membership } => {
            let kind = match kind.as_str() {
                "static" => UniverseKind::Static,
                "membership" => UniverseKind::Membership,
                "all" => UniverseKind::All,
                other => bail!("--type must be static / membership / all, got '{}'", other),
            };
            let symbols: Vec<String> = symbols.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
            let entry = UniverseEntry { name, market, kind, symbols, source, membership };
            let dm = open_registry_for_write(&reg_path)?;
            let (_, warnings) = dm.update_registry_with_warnings(|r| {
                r.universes.insert(id.clone(), entry);
                Ok(())
            })?;
            print_registry_warnings(&warnings);
            println!("registered universe '{}' in {}", id, reg_path.display());
            notify_daemon(Path::new("."));
            Ok(())
        }
        UniverseCmd::Remove { id } => {
            let dm = open_registry_for_write(&reg_path)?;
            let local = dm.is_universe_shadowed(&id);
            let (_, warnings) = dm.update_registry_with_warnings(|r| {
                if !r.universes.contains_key(&id) && local {
                    bail!("universe '{id}' is defined in read-only workspace-local registry.toml and has no global registration");
                }
                r.universes.remove(&id).ok_or_else(|| anyhow!("universe '{}' is not registered", id))?;
                Ok(())
            })?;
            print_registry_warnings(&warnings);
            println!("removed universe '{}'", id);
            notify_daemon(Path::new("."));
            Ok(())
        }
    }
}

const SCAFFOLD_MAIN: &str = include_str!("scaffold_main.rs.tmpl");
const GUIDE_WRITE_ADAPTER: &str = include_str!("../../../../docs/guides/write-adapter.md");
const GUIDE_DATA_FORMAT: &str = include_str!("../../../../docs/guides/data-format.md");

fn scaffold(dir: &Path, name: Option<String>) -> Result<()> {
    if dir.exists() && fs::read_dir(dir)?.next().is_some() {
        bail!("{} already exists and is not empty", dir.display());
    }
    let name = name.unwrap_or_else(|| dir.file_name().and_then(|s| s.to_str()).unwrap_or("qb_adapter").to_string());
    let pkg: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../qb-adapter-sdk");
    let sdk = fs::canonicalize(&sdk).unwrap_or(sdk);
    fs::create_dir_all(dir.join("src"))?;
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nqb-adapter-sdk = {{ path = \"{sdk}\" }}\nanyhow = \"1\"\nchrono = \"0.4\"\ncsv = \"1\"\n\n[profile.release]\nopt-level = 3\n",
            pkg = pkg,
            sdk = sdk.display()
        ),
    )?;
    fs::write(dir.join("src/main.rs"), SCAFFOLD_MAIN)?;
    fs::write(dir.join("ADAPTER_GUIDE.md"), format!("{}\n\n---\n\n{}", GUIDE_WRITE_ADAPTER, GUIDE_DATA_FORMAT))?;
    fs::write(dir.join(".gitignore"), "/target\n")?;
    println!("created adapter project '{}' in {}", pkg, dir.display());
    println!("next: edit src/main.rs, then `cargo run --release -- test --path <raw data>` (see ADAPTER_GUIDE.md)");
    Ok(())
}

#[derive(clap::Args, Debug)]
struct ImportRunArgs {
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    /// Full ImportRunRequest as JSON (the flags below are ignored when given).
    #[arg(long)]
    spec: Option<PathBuf>,
    /// Run name shown in the app.
    #[arg(long)]
    name: Option<String>,
    /// CSV: `date` + one column per instrument, the target weight decided at that day's close.
    #[arg(long, conflicts_with = "equity")]
    weights: Option<PathBuf>,
    /// Multiply weights by this; `equal` = 1 / number of instrument columns (per-instrument 0/1 positions).
    #[arg(long)]
    scale: Option<String>,
    /// Weight columns to leave out, comma separated.
    #[arg(long, value_delimiter = ',')]
    exclude: Vec<String>,
    /// CSV: `date` + an equity column (or daily returns with --returns).
    #[arg(long)]
    equity: Option<PathBuf>,
    #[arg(long)]
    column: Option<String>,
    #[arg(long)]
    returns: bool,
    /// In-sample window START,END
    #[arg(long = "is", value_delimiter = ',')]
    in_sample: Vec<String>,
    /// Out-of-sample window START,END
    #[arg(long = "oos", value_delimiter = ',')]
    out_of_sample: Vec<String>,
    #[arg(long)]
    universe: Option<String>,
    #[arg(long)]
    source: Option<String>,
    #[arg(long)]
    benchmark: Option<String>,
    #[arg(long, default_value = "")]
    note: String,
    /// Research folder or report the result belongs to.
    #[arg(long)]
    report: Option<PathBuf>,
    #[arg(long)]
    json: bool,
}

fn import_run(a: ImportRunArgs) -> Result<()> {
    let ws_abs = fs::canonicalize(&a.workspace)?;
    let mut req: qb_schema::ImportRunRequest = if let Some(spec) = &a.spec {
        let raw = fs::read_to_string(spec)?;
        serde_json::from_str(&raw).with_context(|| format!("{} is not an ImportRunRequest", spec.display()))?
    } else {
        let name = a.name.clone().ok_or_else(|| anyhow::anyhow!("--name is required (or use --spec)"))?;
        if a.in_sample.len() != 2 || (!a.out_of_sample.is_empty() && a.out_of_sample.len() != 2) {
            anyhow::bail!("--is START,END is required (and optional --oos must be START,END)");
        }
        let oos_window = if a.out_of_sample.len() == 2 {
            [a.out_of_sample[0].clone(), a.out_of_sample[1].clone()]
        } else {
            [String::new(), String::new()]
        };
        let weights = a.weights.as_ref().map(|p| qb_schema::ImportWeights {
            path: p.display().to_string(),
            scale: a.scale.as_ref().map(|s| match s.parse::<f64>() {
                Ok(f) => qb_schema::WeightScale::Factor(f),
                Err(_) => qb_schema::WeightScale::Named(s.clone()),
            }),
            exclude: a.exclude.clone(),
        });
        let equity = match &a.equity {
            Some(p) => Some(qb_schema::ImportEquity {
                path: p.display().to_string(),
                column: a.column.clone().ok_or_else(|| anyhow::anyhow!("--equity needs --column"))?,
                values: if a.returns { qb_schema::EquityValues::Returns } else { qb_schema::EquityValues::Equity },
            }),
            None => None,
        };
        qb_schema::ImportRunRequest {
            name,
            strategy_id: None,
            change_note: a.note.clone(),
            parent_run_id: None,
            created_by: "import:cli".into(),
            report: a.report.as_ref().map(|p| p.display().to_string()),
            universe_id: a.universe.clone(),
            source_id: a.source.clone(),
            window: qb_schema::RunWindow {
                in_sample: [a.in_sample[0].clone(), a.in_sample[1].clone()],
                out_of_sample: oos_window,
            },
            benchmark: a.benchmark.clone(),
            weights,
            equity,
            execution_overrides: Default::default(),
            cost_sensitivity_bps: vec![0.0, 5.0, 10.0, 20.0],
        }
    };
    let s = tokio::runtime::Runtime::new()?.block_on(async {
        let daemon = LocalDaemon::for_workspace(&ws_abs).await?;
        if daemon.is_some() || a.spec.is_none() {
            for path in [
                req.weights.as_mut().map(|weights| &mut weights.path),
                req.equity.as_mut().map(|equity| &mut equity.path),
                req.report.as_mut(),
            ].into_iter().flatten() {
                if Path::new(path).is_relative() {
                    *path = std::path::absolute(&*path)?.display().to_string();
                }
            }
        }
        if let Some(daemon) = daemon {
            daemon.post("/api/v1/runs/import", serde_json::to_value(req)?).await
        } else {
            EngineState::load(&ws_abs)?.import_run(req)
        }
    })?;
    if a.json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(());
    }
    println!(
        "Imported {} as {} ({}, {}/{}) | Full CAGR {:.2}% Sharpe {:.2} MaxDD {:.2}% | OOS CAGR {:.2}% (bench {:.2}%) | {} trades",
        s.strategy_name,
        s.run_id,
        match s.origin.as_ref().map(|o| o.kind) {
            Some(qb_schema::RunOriginKind::Weights) => "weights replayed",
            _ => "equity only",
        },
        if s.universe_id.is_empty() { "-" } else { &s.universe_id },
        s.source_id,
        s.metrics.full.cagr * 100.0,
        s.metrics.full.sharpe,
        s.metrics.full.max_dd * 100.0,
        s.metrics.out_of_sample.cagr * 100.0,
        s.metrics.benchmark_oos.cagr * 100.0,
        s.metrics.full.trade_count,
    );
    for w in &s.snooping_guard.compliance_warnings {
        println!("  note: {}", w);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{StatusCode, header};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn version_flag_exits_successfully() {
        let version = Cli::try_parse_from(["qb", "--version"]).err().unwrap();
        assert_eq!(version.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(version.exit_code(), 0);
        let output = version.to_string();
        assert_eq!(output.trim_end(), format!("qb {}", env!("QB_CLI_VERSION")));
        let semver = env!("CARGO_PKG_VERSION");
        assert!(output.starts_with(&format!("qb {semver}")));
        if let Some((_, suffix)) = output.trim_end().split_once(" (") {
            let sha = suffix.strip_suffix(')').unwrap();
            assert!((8..=40).contains(&sha.len()));
            assert!(sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
        } else {
            assert_eq!(output.trim_end(), format!("qb {semver}"));
        }
    }

    #[test]
    fn backtest_rejects_launch_keys_before_typed_parsing() {
        let valid = json!({
            "strategy": {
                "spec_version": 2, "id": "example", "name": "Example", "portfolio": {},
                "subprocess": { "strategy_id": "local" }
            },
            "window": { "in_sample": ["2024-01-02", "2024-01-05"] }
        });
        let path = Path::new("request.json");
        assert!(parse_backtest_request(&valid.to_string(), path).is_ok());
        for pointer in ["/strategy", "/strategy/subprocess"] {
            let mut request = valid.clone();
            request.pointer_mut(pointer).unwrap()["command"] = json!(["./strategy.py"]);
            let error = parse_backtest_request(&request.to_string(), path).unwrap_err();
            assert_eq!(error.to_string(), qb_server::validate_raw_strategy(&request).unwrap_err().to_string());
            assert!(error.to_string().contains("launch key 'command'"));
        }
    }

    #[test]
    fn total_return_dividend_is_reported_as_a_warning() {
        let mut desc: qb_adapter_sdk::SourceDescription = serde_json::from_value(json!({
            "market": "US", "frequency": "1d", "timezone": "UTC", "currency": "USD",
            "adjustment": "total_return", "fields": ["close", "dividend"], "natural_order": "by_symbol"
        })).unwrap();
        assert_eq!(dividend_adjustment_warning(&desc), Some("total_return 价格已含分红，dividend 列将由引擎置为 0 以避免重复计算"));
        desc.adjustment = "split".into();
        assert_eq!(dividend_adjustment_warning(&desc), None);
        desc.adjustment = "total_return".into();
        desc.fields.pop();
        assert_eq!(dividend_adjustment_warning(&desc), None);
    }

    struct TestWorkspace(PathBuf);

    impl TestWorkspace {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "qb-cli-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            let path = fs::canonicalize(path).unwrap();
            fs::write(
                path.join("quant-bench.toml"),
                "[workspace]\nname = 'Test'\n[storage]\nstate_dir = 'custom-state'\n",
            ).unwrap();
            fs::create_dir(path.join("custom-state")).unwrap();
            Self(path)
        }

        fn metadata(&self) -> PathBuf {
            self.0.join("custom-state/daemon.json")
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn only_implicit_port_selection_falls_back() {
        let default = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = default.local_addr().unwrap().port();
        assert_eq!(bind_engine(Some(port), port).await.unwrap_err().kind(), ErrorKind::AddrInUse);
        for selected in [None, Some(0)] {
            let bound = bind_engine(selected, port).await.unwrap().local_addr().unwrap();
            assert!(bound.ip().is_loopback());
            assert_ne!(bound.port(), 0);
            assert_ne!(bound.port(), port);
        }
    }

    #[test]
    fn mcp_workspace_and_explicit_engine_url_conflict() {
        assert!(Cli::try_parse_from(["qb", "mcp", "--workspace", ".", "--engine-url", "http://127.0.0.1"]).is_err());
    }

    #[test]
    fn missing_daemon_has_no_default_reload_address() {
        let ws = TestWorkspace::new();
        assert_eq!(registry_daemon_addr(&ws.0), None);
        assert_eq!(notify_running_engine_reload(&ws.0), None);
    }

    #[test]
    fn daemon_file_version_matches_cli_output() {
        let ws = TestWorkspace::new();
        let path = ws.metadata();
        let _guard = DaemonFile::publish(path.clone(), &ws.0, 12345).unwrap();
        let metadata = read_daemon_metadata(&path).unwrap().unwrap();
        let version = Cli::try_parse_from(["qb", "--version"]).err().unwrap().to_string();
        assert_eq!(metadata["version"], version.trim_end());
    }

    #[test]
    fn daemon_file_guard_removes_only_its_pid() {
        let ws = TestWorkspace::new();
        let path = ws.metadata();
        let guard = DaemonFile::publish(path.clone(), &ws.0, 12345).unwrap();
        let metadata = read_daemon_metadata(&path).unwrap().unwrap();
        assert_eq!(metadata["pid"], std::process::id());
        assert_eq!(metadata["port"], 12345);
        drop(guard);
        assert!(!path.exists());

        let guard = DaemonFile::publish(path.clone(), &ws.0, 12345).unwrap();
        let foreign = br#"{"pid":0,"port":12346}"#;
        fs::write(&path, foreign).unwrap();
        drop(guard);
        assert_eq!(fs::read(&path).unwrap(), foreign);
    }

    #[tokio::test]
    async fn workspace_probe_falls_back_on_unsuitable_responses() {
        let ws = TestWorkspace::new();
        let valid = json!({"root_dir": ws.0}).to_string();
        for (status, body) in [
            (StatusCode::NOT_FOUND, valid.as_str()),
            (StatusCode::INTERNAL_SERVER_ERROR, valid.as_str()),
            (StatusCode::TEMPORARY_REDIRECT, valid.as_str()),
            (StatusCode::OK, "invalid json"),
            (StatusCode::OK, "{}"),
        ] {
            let response_body = body.to_owned();
            let redirect_body = valid.clone();
            let app = Router::new()
                .route("/api/v1/workspace", get(move || async move {
                    (status, [(header::LOCATION, "/target")], response_body)
                }))
                .route("/target", get(move || async move { redirect_body }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            fs::write(ws.metadata(), json!({"port": port}).to_string()).unwrap();

            let result = LocalDaemon::for_workspace(&ws.0).await;
            assert!(matches!(result, Ok(None)), "expected fallback after HTTP {status}: {body}");
            server.abort();
        }
    }

    #[tokio::test]
    async fn forwarding_checks_workspace_and_preserves_daemon_errors_and_redirects() {
        let ws = TestWorkspace::new();
        assert!(LocalDaemon::for_workspace(&ws.0).await.unwrap().is_none());
        fs::write(ws.metadata(), b"invalid json").unwrap();
        assert!(LocalDaemon::for_workspace(&ws.0).await.unwrap().is_none());

        let root = ws.0.join(".");
        let redirects = Arc::new(AtomicUsize::new(0));
        let redirected = redirects.clone();
        let app = Router::new()
            .route("/api/v1/workspace", get(move || async move { Json(json!({"root_dir": root})) }))
            .route("/api/v1/runs", post(|| async {
                tokio::time::sleep(Duration::from_millis(600)).await;
                (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"error":"daemon error"})))
            }))
            .route("/api/v1/runs/import", post(|| async {
                (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/target")])
            }))
            .route("/target", post(move || async move {
                redirected.fetch_add(1, Ordering::Relaxed);
                StatusCode::INTERNAL_SERVER_ERROR
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let other = TestWorkspace::new();
        let metadata = json!({"port": port, "url": "https://untrusted.invalid"});
        for workspace in [&ws, &other] {
            fs::write(workspace.metadata(), serde_json::to_vec(&metadata).unwrap()).unwrap();
        }

        assert!(LocalDaemon::for_workspace(&other.0).await.unwrap().is_none());
        let daemon = LocalDaemon::for_workspace(&ws.0).await.unwrap().unwrap();
        let error = daemon.post("/api/v1/runs", json!({})).await.unwrap_err().to_string();
        assert!(error.contains("422") && error.contains("daemon error"), "{error}");
        let error = daemon.post("/api/v1/runs/import", json!({})).await.unwrap_err().to_string();
        assert!(error.contains("307"), "{error}");
        assert_eq!(redirects.load(Ordering::Relaxed), 0);
        server.abort();
    }
}
