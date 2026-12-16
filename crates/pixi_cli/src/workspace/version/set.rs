use clap::Parser;
use pixi_api::workspace::save;
use pixi_core::Workspace;

use super::VersionError;

#[derive(Parser, Debug, Default)]
pub struct Args {
    /// The new workspace version
    #[clap(required = true, num_args = 1)]
    pub version: String,
}

pub async fn execute(workspace: Workspace, args: Args) -> Result<(), VersionError> {
    let mut workspace = workspace.modify()?;

    // Set the version
    workspace.manifest().set_version(&args.version)?;

    // Save the manifest on disk
    save(workspace).await?;

    // Report back to the user
    eprintln!(
        "{}Updated workspace version to '{}'.",
        console::style(console::Emoji("✔ ", "")).green(),
        args.version
    );

    Ok(())
}
