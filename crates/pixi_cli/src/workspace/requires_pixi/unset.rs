use pixi_api::workspace::save;
use pixi_core::Workspace;

use super::RequiresPixiError;

pub async fn execute(workspace: Workspace) -> Result<(), RequiresPixiError> {
    let mut workspace = workspace.modify()?;

    // Set the new workspace name
    workspace.manifest().set_requires_pixi(None)?;

    // Save workspace
    save(workspace).await?;

    // Report back to the user
    eprintln!(
        "{}Remove workspace requires-pixi.",
        console::style(console::Emoji("✔ ", "")).green()
    );

    Ok(())
}
