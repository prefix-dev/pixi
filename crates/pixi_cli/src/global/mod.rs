use std::path::PathBuf;

use clap::Parser;
use pixi_api::global::{EnvironmentName, InstallError, ListError, UninstallError, UpdateError};
pub(crate) use pixi_api::global::{eventual_environment_channels, revert_environment_after_error};
use pixi_config::ConfigError;
#[cfg(unix)]
use pixi_global::completions::CompletionsError;
use pixi_global::report::EnvReport;
use pixi_global::{
    ExposedName,
    common::GlobalDirError,
    project::{
        DiscoverProjectError, EnvironmentInSyncError, ExposeError, InstallEnvironmentError,
        ManifestDirError, ManifestError, ParseEnvironmentNameError, RemoveEnvironmentError,
        ShortcutsError, SyncEnvironmentError,
    },
};

use crate::{
    has_specs::SpecsError,
    shared::{stdout::StdoutError, tree::TreeError},
    workspace::exclude_newer::ExcludeNewerError,
};
use global_specs::GlobalSpecsConversionError;

mod add;
mod edit;
mod exclude_newer;
mod expose;
mod global_specs;
pub mod install;
mod list;
mod remove;
mod shortcut;
mod sync;
mod tree;
mod uninstall;
mod update;
mod upgrade;
mod upgrade_all;

#[derive(Debug, Parser)]
pub enum Command {
    #[clap(visible_alias = "a")]
    Add(add::Args),
    Edit(edit::Args),
    ExcludeNewer(exclude_newer::Args),
    #[clap(visible_alias = "i")]
    Install(install::Args),
    Uninstall(uninstall::Args),
    #[clap(visible_alias = "rm")]
    Remove(remove::Args),
    #[clap(visible_alias = "ls")]
    List(list::Args),
    #[clap(visible_alias = "s")]
    Sync(sync::Args),
    #[clap(visible_alias = "e")]
    #[command(subcommand)]
    Expose(expose::SubCommand),
    #[command(subcommand)]
    Shortcut(shortcut::SubCommand),
    Update(update::Args),
    #[command(hide = true)]
    Upgrade(upgrade::Args),
    #[clap(alias = "ua")]
    #[command(hide = true)]
    UpgradeAll(upgrade_all::Args),
    #[clap(visible_alias = "t")]
    Tree(tree::Args),
}

/// Manage globally installed tools and their environments.
///
/// Install packages on the user level.
/// Into to the `$PIXI_HOME` directory, which defaults to `~/.pixi`.
#[derive(Debug, Parser)]
pub struct Args {
    #[command(subcommand)]
    pub command: Command,
}

/// An error from a `pixi global` subcommand.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum GlobalCommandError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Discover(#[from] DiscoverProjectError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ManifestDir(#[from] ManifestDirError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    GlobalDir(#[from] GlobalDirError),

    #[cfg(unix)]
    #[error(transparent)]
    #[diagnostic(transparent)]
    Completions(#[from] CompletionsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    SyncEnvironment(Box<SyncEnvironmentError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Expose(#[from] ExposeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Shortcuts(#[from] ShortcutsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    RemoveEnvironment(Box<RemoveEnvironmentError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    EnvironmentInSync(#[from] EnvironmentInSyncError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    InstallEnvironment(#[from] InstallEnvironmentError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Install(Box<InstallError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Uninstall(#[from] UninstallError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Update(Box<UpdateError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    List(#[from] ListError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    EnvironmentName(#[from] ParseEnvironmentNameError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    GlobalSpecs(#[from] GlobalSpecsConversionError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Specs(#[from] SpecsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ExcludeNewer(Box<ExcludeNewerError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Tree(#[from] TreeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Stdout(#[from] StdoutError),

    #[error("environment '{0}' doesn't exist")]
    #[diagnostic(help("You can create a new environment with `pixi global install`."))]
    EnvironmentNotFound(EnvironmentName),

    #[error("`--environment` is required")]
    #[diagnostic(help("Try `pixi global uninstall {0}` if you want to delete whole environments"))]
    MissingEnvironment(String),

    #[error("can't add exposed mappings with `--expose` for more than one environment")]
    ExposeForSeveralEnvironments,

    #[error("can't add packages with `--with` for more than one environment")]
    WithForSeveralEnvironments,

    #[error(
        "no shortcuts found with name(s): {}",
        .0.iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(", ")
    )]
    NoShortcuts(Vec<String>),

    #[error("couldn't add packages to environment '{env}'")]
    AddPackages {
        env: EnvironmentName,
        #[source]
        #[diagnostic_source]
        source: Box<GlobalCommandError>,
    },

    #[error("couldn't remove packages from environment '{env}'")]
    RemovePackages {
        env: EnvironmentName,
        #[source]
        #[diagnostic_source]
        source: Box<GlobalCommandError>,
    },

    #[error("couldn't remove exposed name '{name}'")]
    RemoveExposedName {
        name: ExposedName,
        #[source]
        #[diagnostic_source]
        source: Box<GlobalCommandError>,
    },

    #[error("couldn't remove shortcut '{shortcut}' from environment '{env}'")]
    RemoveShortcut {
        shortcut: String,
        env: EnvironmentName,
        #[source]
        #[diagnostic_source]
        source: Box<GlobalCommandError>,
    },

    #[error("couldn't remove shortcuts from environment '{env}'")]
    RemoveShortcuts {
        env: EnvironmentName,
        #[source]
        #[diagnostic_source]
        source: Box<GlobalCommandError>,
    },

    #[error("couldn't update the exclude-newer configuration")]
    UpdateExcludeNewer(
        #[source]
        #[diagnostic_source]
        Box<GlobalCommandError>,
    ),

    #[error("couldn't {action} {count} environment{}", if matches!(.count, 1) { "" } else { "s" })]
    FailedEnvironments {
        action: EnvironmentAction,
        count: usize,
    },

    #[error("the global manifest '{}' has no parent directory", .0.display())]
    NoManifestDir(PathBuf),

    #[error("failed to create the directory of the global manifest")]
    CreateManifestDir(#[source] std::io::Error),

    #[error("failed to run the editor '{editor}'")]
    Editor {
        editor: String,
        #[source]
        source: std::io::Error,
    },

    #[error("`pixi global upgrade` has been removed")]
    #[diagnostic(help(
        "It will be re-added in future releases. You can call `pixi global update` for most use cases"
    ))]
    UpgradeRemoved,

    #[error("`pixi global upgrade-all` has been removed")]
    #[diagnostic(help("You can call `pixi global update` for most use cases"))]
    UpgradeAllRemoved,
}

// Lets the wrapping variants name a boxed error as their diagnostic source.
impl std::borrow::Borrow<dyn miette::Diagnostic> for Box<GlobalCommandError> {
    fn borrow(&self) -> &(dyn miette::Diagnostic + 'static) {
        self.as_ref()
    }
}

/// Maps global command enum variants to their function handlers.
pub async fn execute(cmd: Args) -> miette::Result<()> {
    let result = match cmd.command {
        Command::Add(args) => add::execute(args).await,
        Command::Edit(args) => edit::execute(args).await,
        Command::ExcludeNewer(args) => exclude_newer::execute(args).await,
        Command::Install(args) => install::execute(args).await,
        Command::Uninstall(args) => uninstall::execute(args).await,
        Command::Remove(args) => remove::execute(args).await,
        Command::List(args) => list::execute(args).await,
        Command::Sync(args) => sync::execute(args).await,
        Command::Expose(subcommand) => expose::execute(subcommand).await,
        Command::Shortcut(subcommand) => shortcut::execute(subcommand).await,
        Command::Update(args) => update::execute(args).await,
        Command::Upgrade(args) => upgrade::execute(args).await,
        Command::UpgradeAll(args) => upgrade_all::execute(args).await,
        Command::Tree(args) => tree::execute(args).await,
    };
    result.map_err(miette::Report::new)
}

/// The operation that failed for one or more environments; determines the verb
/// used in the resulting error messages.
#[derive(Debug, Clone, Copy)]
pub(crate) enum EnvironmentAction {
    Sync,
    Install,
    Uninstall,
    Update,
}

impl std::fmt::Display for EnvironmentAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let verb = match self {
            EnvironmentAction::Sync => "sync",
            EnvironmentAction::Install => "install",
            EnvironmentAction::Uninstall => "uninstall",
            EnvironmentAction::Update => "update",
        };
        write!(f, "{verb}")
    }
}

/// Mark an environment as failed in place, so it keeps its position among the
/// environments around it. Only the header line: the reason lands at the end of
/// the run, with the other failures.
fn report_failed_environment(env_name: &EnvironmentName) {
    pixi_global::report::print(&EnvReport::failed(env_name.as_str()));
}

/// Print why each environment failed, then return a single error counting them.
/// Collecting the reasons at the end of the run keeps them readable together,
/// each attributed to its environment. Returns `Ok(())` if there are no errors.
fn report_failed_environments(
    action: EnvironmentAction,
    errors: Vec<(EnvironmentName, GlobalCommandError)>,
) -> Result<(), GlobalCommandError> {
    if errors.is_empty() {
        return Ok(());
    }

    let count = errors.len();
    pixi_global::report::print_failure_heading(&action.to_string(), count);
    for (env_name, err) in errors {
        // Rendered like the command's own error, with its cause chain.
        let err = miette::Report::new(err);
        pixi_global::report::print(&EnvReport::reason(env_name.as_str(), format!("{err:?}")));
    }

    Err(GlobalCommandError::FailedEnvironments { action, count })
}

impl From<SyncEnvironmentError> for GlobalCommandError {
    fn from(err: SyncEnvironmentError) -> Self {
        Self::SyncEnvironment(Box::new(err))
    }
}

impl From<RemoveEnvironmentError> for GlobalCommandError {
    fn from(err: RemoveEnvironmentError) -> Self {
        Self::RemoveEnvironment(Box::new(err))
    }
}

impl From<InstallError> for GlobalCommandError {
    fn from(err: InstallError) -> Self {
        Self::Install(Box::new(err))
    }
}

impl From<ExcludeNewerError> for GlobalCommandError {
    fn from(err: ExcludeNewerError) -> Self {
        Self::ExcludeNewer(Box::new(err))
    }
}

impl From<UpdateError> for GlobalCommandError {
    fn from(err: UpdateError) -> Self {
        Self::Update(Box::new(err))
    }
}
