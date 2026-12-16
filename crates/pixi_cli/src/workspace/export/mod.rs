pub mod conda_environment;
pub mod conda_explicit_spec;

use std::path::PathBuf;

use clap::Parser;
use pixi_core::workspace::{EnvironmentFromNameError, errors::UnsupportedPlatformError};
use pixi_manifest::EnvironmentName;
use pixi_spec::SpecConversionError;
use rattler_conda_types::{ParseMatchSpecError, Subdir};
use rattler_lock::{ConversionError, ParseCondaLockError};

/// An error from exporting a workspace environment.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ExportError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Environment(#[from] EnvironmentFromNameError),

    #[error("workspace does not define a platform with subdir '{0}'")]
    UnknownSubdir(Subdir),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UnsupportedPlatform(Box<UnsupportedPlatformError>),

    #[error("no lock file found at '{}'", .0.display())]
    #[diagnostic(help("Run `pixi lock` (or another command that updates the lock file) first."))]
    NoLockFile(PathBuf),

    #[error("failed to read the lock file at '{}'", .path.display())]
    ReadLockFile {
        path: PathBuf,
        #[source]
        source: Box<ParseCondaLockError>,
    },

    #[error("environment '{0}' not found in the lock file")]
    #[diagnostic(help("Run `pixi lock` (or another command that updates the lock file) first."))]
    EnvironmentNotLocked(EnvironmentName),

    #[error("platform '{platform}' not found in the lock file for environment '{environment}'")]
    #[diagnostic(help("Run `pixi lock` to update the lock file for this platform."))]
    PlatformNotLocked {
        platform: String,
        environment: String,
    },

    #[error("failed to convert the dependency '{name}' to a conda match spec")]
    DependencySpec {
        name: String,
        #[source]
        source: SpecConversionError,
    },

    #[error("failed to build a match spec for the locked package '{spec}'")]
    LockedMatchSpec {
        spec: String,
        #[source]
        source: ParseMatchSpecError,
    },

    #[error("failed to convert the locked conda packages to repodata records")]
    RepodataRecords(#[source] ConversionError),

    #[error("package '{name}' does not contain {kind} hash")]
    MissingHash { name: String, kind: &'static str },

    #[error("conda source packages are not supported in a conda explicit spec")]
    #[diagnostic(help(
        "Specify `--ignore-source-errors` to create a spec file containing only the binary conda dependencies from the lock file."
    ))]
    SourcePackage,

    #[error("PyPI packages are not supported in a conda explicit spec")]
    #[diagnostic(help(
        "Specify `--ignore-pypi-errors` to create a spec file containing only the conda dependencies from the lock file."
    ))]
    PypiPackage,

    #[error("failed to write the environment file '{}'", .path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Commands to export workspaces to other formats
#[derive(Parser, Debug)]
pub struct Args {
    #[clap(subcommand)]
    pub command: Command,
}

#[derive(Parser, Debug)]
pub enum Command {
    /// Export workspace environment to a conda explicit specification file
    #[clap(visible_alias = "ces")]
    CondaExplicitSpec(conda_explicit_spec::Args),
    /// Export workspace environment to a conda environment.yaml file
    CondaEnvironment(conda_environment::Args),
}

pub async fn execute(args: Args) -> miette::Result<()> {
    match args.command {
        Command::CondaExplicitSpec(args) => conda_explicit_spec::execute(args).await?,
        Command::CondaEnvironment(args) => conda_environment::execute(args).await?,
    };
    Ok(())
}
