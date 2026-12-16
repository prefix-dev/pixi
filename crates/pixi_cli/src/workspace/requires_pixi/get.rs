use pixi_core::Workspace;

pub async fn execute(workspace: Workspace) -> miette::Result<()> {
    crate::shared::stdout::println(
        workspace
            .workspace
            .value
            .workspace
            .requires_pixi
            .unwrap_or(rattler_conda_types::VersionSpec::Any),
    )?;
    Ok(())
}
