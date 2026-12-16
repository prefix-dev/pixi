use clap::Parser;
use pixi_core::Workspace;

use super::VersionError;
use crate::shared::stdout;

#[derive(Parser, Debug, Default)]
pub struct Args {}

pub async fn execute(workspace: Workspace, _args: Args) -> Result<(), VersionError> {
    // Print the version if it exists
    if let Some(version) = workspace.workspace.value.workspace.version {
        stdout::println(version)?;
    }
    Ok(())
}
