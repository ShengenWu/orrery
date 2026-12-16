use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use qb_server::EngineState;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "qb", about = "quant-bench: Agent-native quantitative research engine CLI")]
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
        #[arg(long, default_value_t = 17321)]
        port: u16,
    },
    /// Start the MCP stdio server connected to a running engine daemon.
    Mcp {
        #[arg(long, default_value = "http://127.0.0.1:17321")]
        engine_url: String,
    },
    /// Export all core JSON Schemas to a directory (for Swift / Agent tooling).
    ExportSchemas {
        #[arg(long, default_value = "spec")]
        out: PathBuf,
    },
    /// Run a quick local smoke backtest directly against a workspace without starting a server.
    Backtest {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        spec: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "qb_server=info,qb_cli=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Serve { workspace, port } => {
            let ws_abs = fs::canonicalize(&workspace)
                .with_context(|| format!("workspace not found: {}", workspace.display()))?;
            let state = EngineState::load(&ws_abs)?;
            let info = state.workspace_info();
            tracing::info!(
                "Loaded workspace '{}' with {} dataset(s)",
                info.name,
                info.datasets.len()
            );

            let daemon_meta = ws_abs.join(&state.config.storage.state_dir).join("daemon.json");
            let _ = fs::write(
                &daemon_meta,
                serde_json::to_string_pretty(&serde_json::json!({
                    "port": port,
                    "url": format!("http://127.0.0.1:{}", port),
                    "workspace": ws_abs.display().to_string(),
                    "pid": std::process::id(),
                }))?,
            );

            let app = qb_server::build_router(state);
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let listener = tokio::net::TcpListener::bind(addr).await?;
            tracing::info!("quant-bench-engine listening on http://{}", addr);
            axum::serve(listener, app).await?;
        }
        Commands::Mcp { engine_url } => {
            qb_mcp::run_stdio_mcp(engine_url).await?;
        }
        Commands::ExportSchemas { out } => {
            fs::create_dir_all(&out)?;
            let schemas = qb_schema::export_all_schemas();
            for (name, val) in &schemas {
                let path = out.join(format!("{}.schema.json", name));
                fs::write(&path, serde_json::to_string_pretty(val)?)?;
            }
            println!("Exported {} JSON Schemas to {}", schemas.len(), out.display());
        }
        Commands::Backtest { workspace, spec } => {
            let ws_abs = fs::canonicalize(&workspace)?;
            let state = EngineState::load(&ws_abs)?;
            let raw = fs::read_to_string(&spec)?;
            let strategy: qb_schema::StrategySpec = serde_json::from_str(&raw)?;
            let t0 = std::time::Instant::now();
            let summary = state.execute_backtest(strategy)?;
            let elapsed = t0.elapsed();
            println!(
                "Run {} completed in {:.1}ms | Full CAGR: {:.2}% Sharpe: {:.2} MaxDD: {:.2}% | OOS CAGR: {:.2}% Sharpe: {:.2} (Bench OOS CAGR: {:.2}%)",
                summary.run_id,
                elapsed.as_secs_f64() * 1000.0,
                summary.metrics.full.cagr * 100.0,
                summary.metrics.full.sharpe,
                summary.metrics.full.max_dd * 100.0,
                summary.metrics.out_of_sample.cagr * 100.0,
                summary.metrics.out_of_sample.sharpe,
                summary.metrics.benchmark_oos.cagr * 100.0,
            );
        }
    }
    Ok(())
}
