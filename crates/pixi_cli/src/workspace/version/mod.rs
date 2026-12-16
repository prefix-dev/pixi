pub mod bump;
pub mod get;
pub mod set;

use clap::Parser;
use pixi_api::workspace::SaveManifestError;
use pixi_manifest::{InvalidVersionError, LoadManifestsError};
use rattler_conda_types::{VersionBumpError, VersionBumpType};

use crate::{cli_config::WorkspaceConfig, shared::stdout::StdoutError};

/// An error from a `pixi workspace version` subcommand.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum VersionError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Load(#[from] LoadManifestsError),

    #[error("no version found in the manifest")]
    NoVersion,

    #[error("failed to bump the version")]
    Bump(#[source] VersionBumpError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    InvalidVersion(#[from] InvalidVersionError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Save(#[from] SaveManifestError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Stdout(#[from] StdoutError),
}

/// Commands to manage workspace version.
#[derive(Parser, Debug)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub workspace_config: WorkspaceConfig,

    /// The subcommand to execute
    #[clap(subcommand)]
    pub command: Command,
}

#[derive(Parser, Debug)]
pub enum Command {
    /// Get the workspace version.
    Get(get::Args),
    /// Set the workspace version.
    Set(set::Args),
    /// Bump the workspace version to MAJOR.
    Major,
    /// Bump the workspace version to MINOR.
    Minor,
    /// Bump the workspace version to PATCH.
    Patch,
}

pub async fn execute(args: Args) -> miette::Result<()> {
    let workspace = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.workspace_config.workspace_locator_start())
        .locate()
        .await?;

    let result = match args.command {
        Command::Get(args) => get::execute(workspace, args).await,
        Command::Set(args) => set::execute(workspace, args).await,
        Command::Major => bump::execute(workspace, VersionBumpType::Major).await,
        Command::Minor => bump::execute(workspace, VersionBumpType::Minor).await,
        Command::Patch => bump::execute(workspace, VersionBumpType::Patch).await,
    };
    result.map_err(miette::Report::new)
}
