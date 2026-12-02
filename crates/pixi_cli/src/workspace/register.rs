use std::path::PathBuf;

use crate::{cli_config::WorkspaceConfig, shared::stdout};
use clap::Parser;
use pixi_core::workspace::WorkspaceRegistry;

/// Serializing the registered workspaces for `pixi workspace register list` failed.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum RegisterListError {
    #[error("failed to serialize the registered workspaces as JSON")]
    Json(#[source] serde_json::Error),

    #[error("failed to serialize the registered workspaces as TOML")]
    Toml(#[source] toml_edit::ser::Error),
}

/// Commands to manage the registry of workspaces. Default command will add a new workspace
#[derive(Parser, Debug, Clone)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub workspace_config: WorkspaceConfig,

    /// The subcommand to execute
    #[clap(subcommand)]
    pub command: Option<Command>,

    /// Name of the workspace to register. Defaults to the name of the current workspace.
    #[arg(long, short)]
    pub name: Option<String>,

    /// Path to register. Defaults to the path to the current workspace.
    #[arg(long, short)]
    pub path: Option<PathBuf>,

    /// Overwrite the workspace entry if the name of the workspace already exists in the registry.
    #[arg(long, short)]
    pub force: bool,
}

#[derive(Parser, Debug, Default, Clone)]
pub struct RemoveArgs {
    /// Name of the workspace to unregister.
    #[clap(required = true)]
    pub name: String,
}

#[derive(Parser, Debug, Default, Clone)]
pub struct ListArgs {
    /// Output in JSON format
    #[arg(long)]
    json: bool,
}

#[derive(Parser, Debug, Default, Clone)]
pub struct PruneArgs {}

#[derive(Parser, Debug, Clone)]
pub enum Command {
    /// List the registered workspaces.
    #[clap(visible_alias = "ls")]
    List(ListArgs),
    /// Remove a workspace from registry.
    #[clap(visible_alias = "rm")]
    Remove(RemoveArgs),
    /// Prune disassociated workspaces from registry.
    #[clap(visible_alias = "pr")]
    Prune(PruneArgs),
}

pub async fn execute(args: Args) -> miette::Result<()> {
    match args.command {
        Some(Command::List(args)) => {
            let workspace_registry = WorkspaceRegistry::load()?;
            let workspaces = workspace_registry.named_workspaces_map();
            let out = if args.json {
                serde_json::to_string_pretty(&workspaces).map_err(RegisterListError::Json)?
            } else {
                toml_edit::ser::to_string_pretty(&workspaces).map_err(RegisterListError::Toml)?
            };
            stdout::println(out)?;
        }
        Some(Command::Remove(remove_args)) => {
            let mut workspace_registry = WorkspaceRegistry::load()?;
            workspace_registry
                .remove_workspace(&remove_args.name)
                .await?;

            eprintln!(
                "{} Workspace '{}' has been removed from the registry successfully.",
                console::style(console::Emoji("✔ ", "")).green(),
                remove_args.name
            );
        }
        Some(Command::Prune(_)) => {
            let mut workspace_registry = WorkspaceRegistry::load()?;
            let removed_workspaces = workspace_registry.prune().await?;
            for name in removed_workspaces {
                eprintln!("{} {}", console::style("removed workspace").green(), name);
            }
            eprintln!(
                "{} Workspace registry pruned",
                console::style(console::Emoji("✔ ", "")).green(),
            );
        }
        None => {
            let workspace = crate::workspace_locator()
                .with_global_config_source(args.config_source.source())
                .with_closest_package(false)
                .with_search_start(args.workspace_config.workspace_locator_start())
                .locate()
                .await?;

            let target_name = args
                .name
                .unwrap_or_else(|| workspace.display_name().to_string());
            let target_path = args.path.unwrap_or_else(|| workspace.root().to_path_buf());

            let mut workspace_registry = WorkspaceRegistry::load()?;
            if workspace_registry.contains_workspace(&target_name) && !args.force {
                eprintln!(
                    "{} {}",
                    console::style(console::Emoji("❌ ", "")).yellow(),
                    console::style("Workspace already exists. Use the `--force` flag to overwrite a named workspace.").bold()
                );
            } else {
                workspace_registry
                    .add_workspace(target_name, target_path)
                    .await?;
                eprintln!(
                    "{} {}",
                    console::style(console::Emoji("✔ ", "")).green(),
                    console::style("Workspace registered successfully.").bold()
                );
            }
        }
    };
    Ok(())
}
