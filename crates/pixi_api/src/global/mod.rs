//! This module contains everything which is related to pixi global.

pub(crate) mod install;
pub use install::{InstallError, InstallOptions};

pub(crate) mod list;
pub use list::{
    GlobalChannel, GlobalDependency, GlobalEnvironment, GlobalExposedMapping, ListError,
};

pub(crate) mod uninstall;
pub use uninstall::UninstallError;

pub(crate) mod update;
pub use update::{EnvironmentUpdates, PackageUpdate, UpdateError, UpdateResult};

pub(crate) mod utils;
pub use utils::{eventual_environment_channels, revert_environment_after_error};

// Reexport for pixi_api consumers
pub use pixi_global::{
    EnvironmentName, Mapping, Project, StateChange, StateChanges,
    common::{EnvironmentUpdate, InstallChange},
    project::GlobalSpec,
};
