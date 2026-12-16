use crate::global::{
    GlobalCommandError, report_failed_environment, revert_environment_after_error,
};
use clap::Parser;
use pixi_config::{Config, ConfigCli};
use pixi_global::Project;
use pixi_global::{EnvironmentName, StateChanges};
use rattler_conda_types::PackageName;
use std::collections::HashMap;

/// Add application shortcuts for packages in a global environment.
#[derive(Parser, Debug)]
#[clap(arg_required_else_help = true, verbatim_doc_comment)]
pub struct AddArgs {
    /// The package name to add the shortcuts from.
    #[arg(num_args = 1.., value_name = "PACKAGE")]
    packages: Vec<PackageName>,

    /// The environment from which the shortcut should be added.
    #[clap(short, long)]
    environment: EnvironmentName,

    #[clap(flatten)]
    config: ConfigCli,
}

/// Remove application shortcuts.
#[derive(Parser, Debug)]
pub struct RemoveArgs {
    /// The shortcut that should be removed.
    #[arg(num_args = 1.., value_name = "SHORTCUT")]
    shortcuts: Vec<PackageName>,

    #[clap(flatten)]
    config: ConfigCli,
}

/// Manage application shortcuts of globally installed packages.
#[derive(Parser, Debug)]
#[clap(group(clap::ArgGroup::new("command")))]
pub enum SubCommand {
    #[clap(name = "add")]
    Add(AddArgs),
    #[clap(name = "remove")]
    Remove(RemoveArgs),
}

/// Add or remove shortcuts from your machine
pub async fn execute(args: SubCommand) -> Result<(), GlobalCommandError> {
    match args {
        SubCommand::Add(args) => add(args).await?,
        SubCommand::Remove(args) => remove(args).await?,
    }
    Ok(())
}

pub async fn add(args: AddArgs) -> Result<(), GlobalCommandError> {
    let config = Config::try_with_cli_config(&args.config)?;
    let project_original = Project::discover_or_create()
        .await?
        .with_cli_config(config.clone());

    async fn apply_changes(
        args: &AddArgs,
        project: &mut Project,
    ) -> Result<StateChanges, GlobalCommandError> {
        let env_name = &args.environment;
        let mut state_changes = StateChanges::new_with_env(env_name.clone());
        for name in &args.packages {
            project.manifest.add_shortcut(env_name, name)?;
        }
        state_changes |= project.sync_environment(env_name, None).await?;
        project.clear_progress();
        Ok(state_changes)
    }

    let mut project_modified = project_original.clone();
    match apply_changes(&args, &mut project_modified).await {
        Ok(state_changes) => {
            project_modified.manifest.save().await?;
            state_changes.report(&project_modified).await;
            Ok(())
        }
        Err(err) => {
            revert_environment_after_error(&args.environment, &project_original).await;
            Err(err)
        }
    }
}

pub async fn remove(args: RemoveArgs) -> Result<(), GlobalCommandError> {
    let config = Config::try_with_cli_config(&args.config)?;
    let project_original = Project::discover_or_create()
        .await?
        .with_cli_config(config.clone());

    async fn apply_changes(
        shortcuts: Vec<PackageName>,
        env_name: &EnvironmentName,
        project: &mut Project,
    ) -> Result<StateChanges, GlobalCommandError> {
        let mut state_changes = StateChanges::new_with_env(env_name.clone());

        for shortcut in shortcuts {
            project
                .manifest
                .remove_shortcut(&shortcut, env_name)
                .map_err(|err| GlobalCommandError::RemoveShortcut {
                    shortcut: shortcut.as_normalized().to_string(),
                    env: env_name.clone(),
                    source: Box::new(err.into()),
                })?;
        }

        state_changes |= project.sync_environment(env_name, None).await?;
        project.clear_progress();
        project.manifest.save().await?;
        Ok(state_changes)
    }

    let to_remove_shortcuts_map: HashMap<EnvironmentName, Vec<PackageName>> = project_original
        .environments()
        .iter()
        .filter_map(|(env_name, env)| {
            env.shortcuts.as_ref().map(|shortcuts| {
                let to_remove = shortcuts
                    .iter()
                    .filter(|shortcut| args.shortcuts.contains(shortcut))
                    .cloned()
                    .collect::<Vec<_>>();
                (!to_remove.is_empty()).then(|| (env_name.clone(), to_remove))
            })?
        })
        .collect();

    if to_remove_shortcuts_map.is_empty() {
        return Err(GlobalCommandError::NoShortcuts(
            args.shortcuts
                .iter()
                .map(|s| s.as_normalized().to_string())
                .collect(),
        ));
    }

    let mut all_changes = StateChanges::default();
    let mut last_updated_project = project_original;
    for (env_name, shortcuts) in to_remove_shortcuts_map {
        let mut project = last_updated_project.clone();
        match apply_changes(shortcuts, &env_name, &mut project)
            .await
            .map_err(|err| GlobalCommandError::RemoveShortcuts {
                env: env_name.clone(),
                source: Box::new(err),
            }) {
            Ok(state_changes) => {
                all_changes |= state_changes;
            }
            Err(err) => {
                revert_environment_after_error(&env_name, &last_updated_project).await;
                // The environments before this one are already changed and
                // saved, so they are still reported even though the command
                // fails.
                all_changes.report(&last_updated_project).await;
                report_failed_environment(&env_name);
                return Err(err);
            }
        }
        last_updated_project = project;
    }
    all_changes.report(&last_updated_project).await;
    Ok(())
}
