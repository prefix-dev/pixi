mod error;

use clap::Parser;
use indexmap::IndexMap;
use pixi_api::workspace::{DependencyOptions, RemoveError};
use pixi_config::ConfigCli;
use pixi_core::{DependencyType, WorkspaceLocatorError, environment::LockFileUsage};
use pixi_manifest::HasWorkspaceManifest;

use crate::has_specs::{HasSpecs, SpecsError};
use crate::{
    cli_config::{
        CondaScriptPlatformError, DependencyConfig, DeprecatedNoLockFileUpdateError,
        LockFileUpdateConfig, NoInstallConfig, ScriptWorkspaceConfig,
    },
    cli_interface::cli_workspace_context,
};

use error::DependencyRemovalError;

/// An error from `pixi remove`.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum RemoveCommandError {
    #[error("`pixi remove --script` does not support {0}")]
    #[diagnostic(help("A script has one implicit default run environment."))]
    ScriptOptions(String),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaScriptPlatform(#[from] CondaScriptPlatformError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Locate(#[from] WorkspaceLocatorError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Specs(#[from] SpecsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    DeprecatedNoLockFileUpdate(#[from] DeprecatedNoLockFileUpdateError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    NotFound(#[from] DependencyRemovalError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Remove(Box<RemoveError>),
}

impl From<RemoveError> for RemoveCommandError {
    fn from(error: RemoveError) -> Self {
        Self::Remove(Box::new(error))
    }
}

/// Remove dependencies from a workspace.
///
///  If the workspace manifest is a `pyproject.toml`, removing a pypi dependency
/// with the `--pypi` flag will remove it from either
///
/// - the native pyproject `project.dependencies` array or, if a feature is
///   specified, the native `project.optional-dependencies` table
///
/// - pixi `pypi-dependencies` tables of the default feature or, if a feature is
///   specified, a named feature
#[derive(Debug, Default, Parser)]
#[clap(arg_required_else_help = true)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub workspace_config: ScriptWorkspaceConfig,

    #[clap(flatten)]
    pub dependency_config: DependencyConfig,

    #[clap(flatten)]
    pub no_install_config: NoInstallConfig,
    #[clap(flatten)]
    pub lock_file_update_config: LockFileUpdateConfig,

    #[clap(flatten)]
    pub config: ConfigCli,
}

impl Args {
    fn validate_script_options(&self) -> Result<(), RemoveCommandError> {
        if self.workspace_config.script.is_none() {
            return Ok(());
        }

        let mut unsupported = Vec::new();
        if !self.dependency_config.feature.is_default() {
            unsupported.push("--feature");
        }
        if self.dependency_config.environment.is_some() {
            unsupported.push("--environment");
        }
        if self.dependency_config.host {
            unsupported.push("--host");
        }
        if self.dependency_config.build {
            unsupported.push("--build");
        }

        if unsupported.is_empty() {
            Ok(())
        } else {
            Err(RemoveCommandError::ScriptOptions(unsupported.join(", ")))
        }
    }
}

pub async fn execute(args: Args) -> miette::Result<()> {
    Box::pin(remove(args)).await.map_err(miette::Report::new)
}

async fn remove(args: Args) -> Result<(), RemoveCommandError> {
    args.validate_script_options()?;
    args.dependency_config.warn_deprecated_subdir();

    let workspace = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.workspace_config.workspace_locator_start())
        .with_cli_config(args.config.clone())
        .locate()
        .await?;

    if workspace.is_conda_script() && !args.dependency_config.platforms.is_empty() {
        return Err(CondaScriptPlatformError.into());
    }

    let dependency_options = DependencyOptions {
        feature: args.dependency_config.feature_name(),
        platforms: args.dependency_config.platforms.clone(),
        no_install: args.no_install_config.no_install,
        lock_file_usage: remove_lock_file_usage(
            args.lock_file_update_config.lock_file_usage()?,
            args.workspace_config.script.is_some(),
            workspace.lock_file_path().is_file(),
        ),
    };

    let workspace_ctx = cli_workspace_context(workspace.clone());

    let dependency_type = args.dependency_config.dependency_type();
    let feature = args.dependency_config.feature_name();
    let platforms = args.dependency_config.platforms.clone();

    let result = match dependency_type {
        DependencyType::CondaDependency(spec_type) => {
            let specs = args.dependency_config.specs()?;
            let names: Vec<String> = specs
                .keys()
                .map(|n| n.as_normalized().to_string())
                .collect();
            (
                workspace_ctx
                    .remove_conda_deps(specs, spec_type, dependency_options)
                    .await,
                names,
            )
        }
        DependencyType::PypiDependency => {
            let pypi_deps = args.dependency_config.pypi_deps(&workspace)?;
            let names: Vec<String> = pypi_deps
                .keys()
                .map(|n| n.as_source().to_string())
                .collect();
            let pypi_deps: IndexMap<_, _> = pypi_deps
                .into_iter()
                .map(|(name, req)| (name, (req, None, None)))
                .collect();
            (
                workspace_ctx
                    .remove_pypi_deps(pypi_deps, dependency_options)
                    .await,
                names,
            )
        }
    };

    match result {
        (Ok(()), _) => {
            args.dependency_config
                .display_success("Removed", Default::default());
            Ok(())
        }
        (Err(RemoveError::NotFound { name: missing }), typed_names) => {
            // Show the spelling the user typed, not the manifest's normalized form.
            let name = typed_names
                .iter()
                .find(|n| n.eq_ignore_ascii_case(&missing))
                .cloned()
                .unwrap_or(missing);
            Err(DependencyRemovalError::new(
                name,
                (&workspace).workspace_manifest(),
                dependency_type,
                &feature,
                &platforms,
            )
            .into())
        }
        (Err(other), _) => Err(other.into()),
    }
}

fn remove_lock_file_usage(
    requested: LockFileUsage,
    is_script: bool,
    lock_file_exists: bool,
) -> LockFileUsage {
    if is_script && !lock_file_exists && requested == LockFileUsage::Update {
        LockFileUsage::DryRun
    } else {
        requested
    }
}
