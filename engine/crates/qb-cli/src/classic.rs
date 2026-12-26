use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand};
use qb_schema::FactorEvalRequest;

use super::{LocalDaemon, print_json_response};

const PATH: &str = "/api/v1/classic-factors";

#[derive(Subcommand)]
pub(super) enum ClassicCmd {
    /// List formulas in one or all libraries.
    List {
        #[arg(long)]
        library: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
    /// Read one formula and its citation.
    Show {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        source: Option<String>,
    },
    /// Evaluate a formula and record a research trial.
    Try {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        universe: Option<String>,
        #[arg(long, num_args = 2, value_names = ["START", "END"])]
        window: Option<Vec<String>>,
        #[arg(long)]
        hypothesis_id: Option<String>,
        #[arg(long, default_value_t = 5)]
        forward_days: usize,
        #[arg(long, default_value_t = 5)]
        quantiles: usize,
    },
    /// Save a formula and its provenance in the workspace.
    Adopt {
        #[command(flatten)]
        target: Target,
    },
}

#[derive(Args)]
pub(super) struct Target {
    library: String,
    id: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
}

impl Target {
    async fn connect(&self, action: Option<&str>) -> Result<(LocalDaemon, reqwest::Url)> {
        let daemon = LocalDaemon::require_for_workspace(&self.workspace).await?;
        let mut url = daemon.url(PATH)?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("invalid engine URL"))?;
            segments.extend([&self.library, &self.id]);
            if let Some(action) = action {
                segments.push(action);
            }
        }
        Ok((daemon, url))
    }
}

pub(super) async fn run(command: ClassicCmd) -> Result<()> {
    let response = match command {
        ClassicCmd::List {
            library,
            source,
            workspace,
        } => {
            let daemon = LocalDaemon::require_for_workspace(&workspace).await?;
            let mut request = daemon.client.get(daemon.url(PATH)?);
            if let Some(library) = library {
                request = request.query(&[("library", library)]);
            }
            if let Some(source) = source {
                request = request.query(&[("source_id", source)]);
            }
            LocalDaemon::check_status(request.send().await?).await?
        }
        ClassicCmd::Show { target, source } => {
            let (daemon, url) = target.connect(None).await?;
            let mut request = daemon.client.get(url);
            if let Some(source) = source {
                request = request.query(&[("source_id", source)]);
            }
            LocalDaemon::check_status(request.send().await?).await?
        }
        ClassicCmd::Try {
            target,
            source,
            universe,
            window,
            hypothesis_id,
            forward_days,
            quantiles,
        } => {
            let (daemon, url) = target.connect(Some("try")).await?;
            let request = FactorEvalRequest {
                source_id: source,
                universe_id: universe,
                window: window.map(|window| window.try_into().expect("clap requires two dates")),
                hypothesis_id,
                forward_days,
                quantiles,
                ..Default::default()
            };
            daemon
                .post_json(url, &serde_json::to_value(request)?)
                .await?
        }
        ClassicCmd::Adopt { target } => {
            let (daemon, url) = target.connect(Some("adopt")).await?;
            daemon.post_json(url, &serde_json::json!({})).await?
        }
    };
    print_json_response(response).await
}
