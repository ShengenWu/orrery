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
            write_listing(io::stdout().lock(), &hypotheses, json)?;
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

fn write_listing(mut output: impl Write, hypotheses: &[Hypothesis], json: bool) -> Result<()> {
    if json {
        writeln!(output, "{}", serde_json::to_string_pretty(hypotheses)?)?;
        return Ok(());
    }

    writeln!(output, "ID\tSTATUS\tOOS USED/BUDGET\tTITLE")?;
    for hypothesis in hypotheses {
        let status = serde_json::to_value(hypothesis.status)?;
        let title = hypothesis
            .title
            .replace('\t', r"\t")
            .replace('\n', r"\n")
            .replace('\r', r"\r");
        writeln!(
            output,
            "{}\t{}\t{}/{}\t{}",
            hypothesis.id,
            status
                .as_str()
                .expect("serialized HypothesisStatus is a string"),
            hypothesis.oos_used,
            hypothesis.oos_budget,
            title,
        )?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use qb_schema::HypothesisStatus;

    #[test]
    fn listing_escapes_title_controls_only_in_the_table() {
        let hypotheses = [Hypothesis {
            id: "h1".into(),
            status: HypothesisStatus::Draft,
            title: "Momentum\tvs reversal\nwith\rcontrols".into(),
            statement: "Study".into(),
            family: "momentum".into(),
            created_at: "2024-01-01T00:00:00Z".into(),
            created_by: "user".into(),
            oos_used: 0,
            oos_budget: 1,
        }];
        let mut table = Vec::new();
        write_listing(&mut table, &hypotheses, false).unwrap();
        assert_eq!(
            String::from_utf8(table).unwrap(),
            "ID\tSTATUS\tOOS USED/BUDGET\tTITLE\nh1\tdraft\t0/1\tMomentum\\tvs reversal\\nwith\\rcontrols\n"
        );

        let mut output = Vec::new();
        write_listing(&mut output, &hypotheses, true).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
            serde_json::to_value(hypotheses).unwrap()
        );
    }
}
