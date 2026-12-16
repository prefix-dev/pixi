use clap::Parser;
use pixi_api::workspace::save;
use pixi_core::Workspace;

use super::RequiresPixiError;

#[derive(Parser, Debug)]
pub struct Args {
    /// The required pixi version
    #[clap(required = true, num_args = 1)]
    pub version: String,
}

pub async fn execute(workspace: Workspace, args: Args) -> Result<(), RequiresPixiError> {
    let mut workspace = workspace.modify()?;

    // Set the new workspace name
    workspace
        .manifest()
        .set_requires_pixi(Some(args.version.as_str()))?;

    // Save workspace
    let workspace = save(workspace).await?;

    // Report back to the user
    eprintln!(
        "{}Updated workspace requires-pixi to '{}'.",
        console::style(console::Emoji("✔ ", "")).green(),
        workspace
            .workspace
            .value
            .workspace
            .requires_pixi
            .expect("should be set a valid version spec")
    );

    Ok(())
}
