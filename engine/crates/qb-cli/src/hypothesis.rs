use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use clap::Subcommand;
use qb_data::WorkspaceConfig;
use qb_schema::{Hypothesis, OosGrant, OosGrantRequest};
use qb_store::Store;

use super::LocalDaemon;

const HYPOTHESES_PATH: &str = "/api/v1/hypotheses";

#[derive(Subcommand)]
pub(super) enum HypothesisCmd {
    /// List hypotheses, including archived ones.
    List {
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Approve additional out-of-sample access for a hypothesis.
    GrantOos {
        #[arg(value_name = "HYPOTHESIS_ID")]
        id: String,
        #[arg(long)]
        reason: String,
        #[arg(long, default_value_t = 1)]
        delta: u64,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

pub(super) async fn run(command: HypothesisCmd) -> Result<()> {
    match command {
        HypothesisCmd::List { workspace, json } => {
            let hypotheses = Research::open(&workspace).await?.list().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hypotheses)?);
            } else {
                println!("ID\tSTATUS\tOOS USED/BUDGET\tTITLE");
                for hypothesis in hypotheses {
                    let status = serde_json::to_value(hypothesis.status)?;
                    println!(
                        "{}\t{}\t{}/{}\t{}",
                        hypothesis.id,
                        status
                            .as_str()
                            .expect("serialized HypothesisStatus is a string"),
                        hypothesis.oos_used,
                        hypothesis.oos_budget,
                        hypothesis.title,
                    );
                }
            }
        }
        HypothesisCmd::GrantOos {
            id,
            reason,
            delta,
            workspace,
            yes,
        } => {
            ensure!(delta > 0, "OOS grant delta must be positive");
            ensure!(
                !reason.trim().is_empty(),
                "OOS grant reason must be nonempty"
            );

            let research = Research::open(&workspace).await?;
            let hypothesis = research
                .list()
                .await?
                .into_iter()
                .find(|item| item.id == id)
                .ok_or_else(|| anyhow!("hypothesis '{id}' does not exist"))?;
            let current = hypothesis.oos_budget;
            let next = current
                .checked_add(delta)
                .and_then(|budget| i64::try_from(budget).ok())
                .ok_or_else(|| anyhow!("OOS grant would exceed SQLite's integer range"))?;
            println!("{} ({id})\n额度 {current} → {next}", hypothesis.title);
            if !yes {
                let stdin = io::stdin();
                ensure!(
                    stdin.is_terminal(),
                    "OOS grant requires a terminal confirmation or --yes"
                );
                print!("Approve additional out-of-sample access? [y/N] ");
                io::stdout().flush()?;
                let mut answer = String::new();
                stdin.read_line(&mut answer)?;
                ensure!(
                    ["y", "yes"]
                        .iter()
                        .any(|yes| answer.trim().eq_ignore_ascii_case(yes)),
                    "OOS grant declined",
                );
            }

            let request = OosGrantRequest {
                delta,
                reason,
                granted_by: Some("cli".into()),
            };
            let grant = research.grant(&id, request).await?;
            println!(
                "{} 的样本外额度已批准至 {}",
                grant.hypothesis_id, grant.new_budget
            );
        }
    }
    Ok(())
}

enum Research {
    Engine(LocalDaemon),
    Offline(Store),
}

impl Research {
    async fn open(workspace: &Path) -> Result<Self> {
        let workspace = fs::canonicalize(workspace)
            .with_context(|| format!("workspace not found: {}", workspace.display()))?;
        if let Some(daemon) = LocalDaemon::for_workspace(&workspace).await? {
            return Ok(Self::Engine(daemon));
        }
        let config = WorkspaceConfig::load(&workspace)?;
        Ok(Self::Offline(Store::open(
            &config.state_dir_path(&workspace),
        )?))
    }

    async fn list(&self) -> Result<Vec<Hypothesis>> {
        match self {
            Self::Engine(daemon) => Ok(daemon.get(HYPOTHESES_PATH).await?.json().await?),
            Self::Offline(store) => store.list_hypotheses(None, None),
        }
    }

    async fn grant(&self, id: &str, request: OosGrantRequest) -> Result<OosGrant> {
        match self {
            Self::Engine(daemon) => {
                // The URL parser discards dot segments even when added via path_segments_mut.
                ensure!(
                    !matches!(id, "." | ".."),
                    "hypothesis ID '{id}' is a URL dot segment"
                );
                let mut url = daemon.url(HYPOTHESES_PATH)?;
                url.path_segments_mut()
                    .map_err(|_| anyhow!("invalid engine URL"))?
                    .extend([id, "oos-grants"]);
                let response = daemon
                    .post_json(url, &serde_json::to_value(request)?)
                    .await?;
                Ok(response.json().await?)
            }
            Self::Offline(store) => store.grant_oos_budget(id, request),
        }
    }
}
