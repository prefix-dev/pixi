use pixi_api::workspace::save;
use pixi_core::Workspace;
use rattler_conda_types::VersionBumpType;

use super::VersionError;

pub async fn execute(workspace: Workspace, bump_type: VersionBumpType) -> Result<(), VersionError> {
    let mut workspace = workspace.modify()?;

    // get version and exit with error if not found
    let current_version = workspace
        .workspace()
        .workspace
        .value
        .workspace
        .version
        .as_ref()
        .ok_or(VersionError::NoVersion)?
        .clone();

    // bump version
    let new_version = current_version
        .bump(bump_type)
        .map_err(VersionError::Bump)?;

    // Set the version
    workspace.manifest().set_version(&new_version.to_string())?;

    // Save the manifest on disk
    save(workspace).await?;

    // Report back to the user
    eprintln!(
        "{}Updated workspace version from '{}' to '{}'.",
        console::style(console::Emoji("✔ ", "")).green(),
        current_version,
        new_version,
    );

    Ok(())
}
