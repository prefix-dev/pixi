use std::borrow::Borrow;

use crate::global::revert_environment_after_error;
use indexmap::IndexMap;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_global::common::{InstallChange, check_all_exposed};
#[cfg(unix)]
use pixi_global::completions::CompletionsError;
use pixi_global::project::{
    EnvironmentInSyncError, ExposeError, ExposedType, InstallEnvironmentError, ManifestError,
    RemoveEnvironmentError, ShortcutsError,
};
use pixi_global::{EnvironmentName, Project};
use pixi_global::{StateChange, StateChanges};
use pixi_utils::prefix::Executable;
use rattler_conda_types::PackageName;
use serde::Serialize;

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum UpdateError {
    #[error("couldn't update environment '{environment}'")]
    Environment {
        environment: EnvironmentName,
        #[source]
        #[diagnostic_source]
        source: Box<InstallUpdateError>,
    },

    #[error(transparent)]
    #[diagnostic(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    RemoveEnvironment(#[from] Box<RemoveEnvironmentError>),

    #[cfg(unix)]
    #[error(transparent)]
    #[diagnostic(transparent)]
    Completions(#[from] CompletionsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Expose(#[from] ExposeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Shortcuts(#[from] ShortcutsError),
}

/// An error from installing the updated packages of a single environment.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum InstallUpdateError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    InSync(#[from] EnvironmentInSyncError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    InstallEnvironment(#[from] InstallEnvironmentError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Expose(#[from] ExposeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Manifest(#[from] ManifestError),
}

impl Borrow<dyn Diagnostic> for Box<InstallUpdateError> {
    fn borrow(&self) -> &(dyn Diagnostic + 'static) {
        self.as_ref()
    }
}

pub struct UpdateResult {
    /// Environments that were removed because they are no longer in the
    /// manifest. Empty if environments were named.
    pub pruned: StateChanges,
    /// The outcome of each updated environment, in the requested order. A
    /// failed environment has already been reverted.
    pub environments: Vec<(EnvironmentName, Result<StateChanges, UpdateError>)>,
}

impl UpdateResult {
    pub fn into_upgraded_packages(
        self,
    ) -> Vec<(EnvironmentName, Result<Vec<PackageUpdate>, UpdateError>)> {
        self.environments
            .into_iter()
            .map(|(env_name, outcome)| {
                let packages = outcome.map(|state_changes| {
                    let mut packages: Vec<PackageUpdate> = state_changes
                        .changes()
                        .remove(&env_name)
                        .into_iter()
                        .flatten()
                        .filter_map(|change| match change {
                            StateChange::UpdatedEnvironment(update) => Some(update),
                            _ => None,
                        })
                        .flat_map(|update| {
                            update
                                .changes()
                                .iter()
                                .filter_map(|(name, change)| match change {
                                    InstallChange::Upgraded(old, new)
                                        if update.current_packages().contains(name) =>
                                    {
                                        Some(PackageUpdate {
                                            name: name.as_normalized().to_string(),
                                            installed: old.to_string(),
                                            latest: new.to_string(),
                                        })
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    packages.sort_by(|a, b| a.name.cmp(&b.name));
                    packages
                });
                (env_name, packages)
            })
            .collect()
    }
}

/// A direct dependency for which a newer version is available.
#[derive(Debug, Clone, Serialize)]
pub struct PackageUpdate {
    pub name: String,
    pub installed: String,
    pub latest: String,
}

/// The available updates of an environment.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentUpdates {
    pub name: EnvironmentName,
    pub packages: Vec<PackageUpdate>,
}

/// Result of the parallel install phase for a single environment.
struct EnvInstallResult {
    env_name: EnvironmentName,
    expose_type: ExposedType,
    environment_update: pixi_global::common::EnvironmentUpdate,
}

/// Phase 1: Check sync, determine expose type, and update the environment.
async fn install_and_determine_expose_type(
    project: &Project,
    env_name: &EnvironmentName,
) -> Result<EnvInstallResult, InstallUpdateError> {
    let in_sync = project.environment_in_sync(env_name).await?;

    let pre_update_bins: Option<IndexMap<PackageName, Vec<Executable>>> = if in_sync {
        Some(project.executables_of_direct_dependencies(env_name).await?)
    } else {
        None
    };

    let environment_update = project.install_environment(env_name).await?;

    let env_binaries = match pre_update_bins {
        Some(bins) => bins,
        None => project.executables_of_direct_dependencies(env_name).await?,
    };

    let exposed = &project
        .environment(env_name)
        .ok_or_else(|| ManifestError::EnvironmentNotFound(env_name.clone()))?
        .exposed;

    let expose_type = if check_all_exposed(&env_binaries, exposed) {
        ExposedType::All
    } else {
        ExposedType::Nothing
    };

    Ok(EnvInstallResult {
        env_name: env_name.clone(),
        expose_type,
        environment_update,
    })
}

/// Phase 2 (sequential): Update manifest, sync shortcuts, expose executables and sync completions.
async fn apply_manifest_changes(
    project: &mut Project,
    result: EnvInstallResult,
) -> Result<StateChanges, UpdateError> {
    let mut state_changes = StateChanges::default();

    state_changes.insert_change(
        &result.env_name,
        StateChange::UpdatedEnvironment(result.environment_update),
    );

    project
        .sync_exposed_names(&result.env_name, result.expose_type)
        .await?;

    state_changes |= project.sync_shortcuts(&result.env_name).await?;

    state_changes |= project
        .expose_executables_from_environment(&result.env_name)
        .await?;

    state_changes |= project.sync_completions(&result.env_name).await?;

    Ok(state_changes)
}

/// Update global environments to the latest compatible package versions.
///
/// If no environments are specified, all global environments are updated.
/// Additionally, installed environments that are no longer listed in the global
/// manifest are removed.
pub async fn update_environments(
    project: &mut Project,
    environments: Option<Vec<EnvironmentName>>,
) -> Result<UpdateResult, UpdateError> {
    let mut pruned = StateChanges::default();
    let env_names: Vec<EnvironmentName> = match environments {
        Some(env_names) => {
            let mut seen = indexmap::IndexSet::new();
            for name in env_names {
                seen.insert(name);
            }
            seen.into_iter().collect()
        }
        None => {
            pruned = project.prune_old_environments().await.map_err(Box::new)?;
            #[cfg(unix)]
            {
                let completions_dir = pixi_global::completions::CompletionsDir::from_env().await?;
                completions_dir.prune_old_completions()?;
            }
            project.environments().keys().cloned().collect()
        }
    };

    // Install all environments in parallel, sharing one dispatcher.
    let project_ref = &*project;
    let install_results: Vec<Result<EnvInstallResult, UpdateError>> =
        futures::future::join_all(env_names.iter().map(|env_name| async move {
            install_and_determine_expose_type(project_ref, env_name)
                .await
                .map_err(|source| UpdateError::Environment {
                    environment: env_name.clone(),
                    source: Box::new(source),
                })
        }))
        .await;

    project.clear_progress();
    let mut environments = Vec::new();
    for (env_name, result) in env_names.into_iter().zip(install_results) {
        let outcome = match result {
            Ok(env_result) => apply_manifest_changes(project, env_result).await,
            Err(err) => Err(err),
        };
        if outcome.is_err() {
            revert_environment_after_error(&env_name, project).await;
        }
        environments.push((env_name, outcome));
    }

    project.manifest.save().await?;
    Ok(UpdateResult {
        pruned,
        environments,
    })
}

/// Checks global environments for direct dependencies with newer versions,
/// without changing them. Defaults to all environments. Only environments
/// with updates are returned; environments that can't be checked are skipped
/// with a warning.
pub async fn check_environment_updates(
    project: &Project,
    environments: Option<Vec<EnvironmentName>>,
) -> Vec<EnvironmentUpdates> {
    let env_names =
        environments.unwrap_or_else(|| project.environments().keys().cloned().collect());

    futures::future::join_all(env_names.into_iter().map(|env_name| async move {
        match project.outdated_packages(&env_name).await {
            Ok(packages) => Some(EnvironmentUpdates {
                name: env_name,
                packages: packages
                    .into_iter()
                    .map(|(name, installed, latest)| PackageUpdate {
                        name: name.as_normalized().to_string(),
                        installed: installed.to_string(),
                        latest: latest.to_string(),
                    })
                    .collect(),
            }),
            Err(err) => {
                tracing::warn!(
                    "couldn't check environment '{env_name}' for updates: {}",
                    std::iter::successors(Some(&err as &dyn std::error::Error), |e| e.source())
                        .format(": ")
                );
                None
            }
        }
    }))
    .await
    .into_iter()
    .flatten()
    .filter(|environment| !environment.packages.is_empty())
    .collect()
}
