mod activation;
mod audit;
mod build_system;
pub(crate) mod channel;
mod dependencies;
mod discovery;
mod environment;
mod environments;
mod error;
mod exclude_newer;
mod exclude_newer_edit;
mod feature;
mod features_ext;
mod has_features_iter;
mod has_manifest_ref;
mod manifests;
mod package;
mod package_dependency_spec;
pub mod platform;
mod platform_composition;
mod preview;
pub mod pypi;
pub mod pyproject;
mod s3;
pub mod script;
mod solve_group;
mod spec_type;
mod system_requirements;
mod target;
pub mod task;
pub mod toml;
pub mod utils;
mod warning;
mod workspace;
pub use activation::Activation;
pub use audit::{
    AuditEcosystem, AuditIgnoreList, AuditIgnoreRule, AuditPolicy, AuditSeverity,
    InvalidAuditIgnoreRule,
};
pub use build_system::BuildBackend;
pub use build_system::PackageBuild;
pub use channel::PrioritizedChannel;
pub use dependencies::{CondaConstraints, CondaDependencies, PyPiConstraints, PyPiDependencies};
pub use discovery::{
    DiscoveryStart, ExplicitManifestError, InvalidRequiresPixiError, LoadManifestsError, Manifests,
    PixiVersionMismatchError, WorkspaceDiscoverer, WorkspaceDiscoveryError,
};
pub use environment::{Environment, EnvironmentName, NewEnvironment, ParseEnvironmentNameError};
pub use error::{DependencyError, GenericError, TomlError, UnknownFeature};
pub use exclude_newer::{
    ConfiguredExcludeNewerError, ExcludeNewerConfig, ExcludeNewerError, ExcludeNewerExemption,
    ExcludeNewerTableMigration, PypiExcludeNewerConfig, format_cutoff, format_exclude_newer,
    resolve_exclude_newer, resolve_pypi_exclude_newer, stale_exemptions,
};
pub use exclude_newer_edit::{
    ExcludeNewerEditError, ParseExemptionError, entry_as_written, parse_conda_exemption,
    parse_pypi_exemption,
};
pub use feature::{Feature, FeatureName};
pub use features_ext::{ChannelPriorityCombinationError, FeaturesExt};
pub use has_features_iter::HasFeaturesIter;
pub use has_manifest_ref::HasWorkspaceManifest;
use itertools::Itertools;
pub use manifests::{
    ActivationEditError, ActivationLocation, ActivationScriptsChange, AddDependencyError,
    AssociateProvenance, AuditIgnoreEditError, AuditIgnoreOutcome, EnvironmentEditError,
    FeatureNotFoundError, InvalidVersionError, ManifestKind, ManifestProvenance, ManifestSource,
    MissingTargetError, PackageManifest, PlatformAddOutcome, PlatformEditError, ProvenanceError,
    RemoveChannelsError, RemoveDependencyError, SetRequiresPixiError, TaskEditError,
    WithProvenance, WorkspaceManifest, WorkspaceManifestMut, format_platform_definition,
};
use miette::Diagnostic;
pub use package::Package;
pub use package_dependency_spec::{PackageConstraintSpec, PackageDependencySpec};
pub use platform::{
    PixiPlatform, PixiPlatformError, PixiPlatformName, PixiPlatformNameError, PlatformEdit,
    PlatformGlob, PlatformGlobError, PlatformMove, candidate_subdirs,
};
pub use preview::{KnownPreviewFlag, Preview};
pub use s3::S3Options;
pub use spec_type::SpecType;
pub use system_requirements::{
    GLIBC_FAMILY, LibCFamilyAndVersion, LibCSystemRequirement, MUSL_FAMILY, SystemRequirements,
};
pub use target::{
    InlineContentHash, InlinePackageManifest, PackageRunExports, PackageTarget, TargetSelector,
    Targets, WorkspaceTarget,
};
pub use task::{Task, TaskName};
use thiserror::Error;
pub use warning::{Warning, WarningWithSource, WithWarnings};
pub use workspace::{
    BuildVariantSource, ChannelPriority, CondaPypiMap, CondaPypiMapEntry, CondaPypiMapSpec,
    CondaPypiMappingMode, PlatformMatchDiagnosis, SolveStrategy, Workspace,
};

pub use crate::{
    environments::Environments,
    solve_group::{SolveGroup, SolveGroups},
};

/// Errors that can occur when getting a feature.
#[derive(Debug, Clone, Error, Diagnostic)]
pub enum GetFeatureError {
    #[error("{} does not exist", .0.user_facing())]
    FeatureDoesNotExist(FeatureName),
}

/// Behavior for handling duplicate dependencies in the public API.
///
/// This enum is used by `WorkspaceManifestMut` and other public APIs that modify
/// both the in-memory manifest and the TOML document. It does not include `Append`
/// to prevent the document and manifest from getting out of sync.
#[derive(Debug, Copy, Clone)]
pub enum DependencyOverwriteBehavior {
    /// Overwrite anything that is already present.
    Overwrite,

    /// Overwrite only if the dependency is explicitly defined (e.g. it has some
    /// constraints).
    OverwriteIfExplicit,

    /// Ignore any duplicate
    IgnoreDuplicate,

    /// Error on duplicate
    Error,
}

/// Outcome of adding a conda dependency to the manifest.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum AddDependencyOutcome {
    /// At least one of the requested target tables was modified.
    Added,

    /// Nothing was modified; every requested target already declares the
    /// dependency and the overwrite behavior kept it.
    AlreadyExists,

    /// Nothing was modified; the entry inherits from
    /// `[workspace.dependencies]` via `{ workspace = true }` and the new spec
    /// carried no explicit constraint that would justify replacing the marker.
    InheritsWorkspace,
}

/// Outcome of adding a single channel to the manifest.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum AddChannelOutcome {
    /// The channel was not listed yet.
    Added,

    /// The channel was listed and moved to the front.
    Moved,

    /// The channel was listed and its metadata changed.
    Updated,

    /// The channel was listed, moved to the front and its metadata changed.
    MovedAndUpdated,

    /// The channel was already listed as requested.
    Unchanged,
}

/// Internal behavior for handling duplicate dependencies.
///
/// This enum is used internally by `WorkspaceTarget` and `PackageTarget` for
/// in-memory operations. It includes `Append` which is used for feature merging
/// (e.g., when resolving PyPI optional dependencies that inherit from each other).
#[derive(Debug, Copy, Clone)]
pub(crate) enum InternalDependencyBehavior {
    /// Overwrite any existing spec with the new one.
    Overwrite,

    /// Append the new dependency spec to any existing specs.
    /// This allows multiple specs for the same package.
    Append,
}

impl From<DependencyOverwriteBehavior> for InternalDependencyBehavior {
    fn from(behavior: DependencyOverwriteBehavior) -> Self {
        // All public behaviors map to Overwrite for internal operations
        match behavior {
            DependencyOverwriteBehavior::Overwrite
            | DependencyOverwriteBehavior::OverwriteIfExplicit
            | DependencyOverwriteBehavior::IgnoreDuplicate
            | DependencyOverwriteBehavior::Error => InternalDependencyBehavior::Overwrite,
        }
    }
}

#[derive(Copy, Clone)]
pub enum PypiDependencyLocation {
    /// [pypi-dependencies] in pixi.toml or [tool.pixi.pypi-dependencies] in
    /// pyproject.toml
    PixiPypiDependencies,
    /// [project.dependencies] in pyproject.toml
    Dependencies,
    /// [project.optional-dependencies] table in pyproject.toml
    OptionalDependencies,
    /// [dependency-groups] in pyproject.toml
    DependencyGroups,
}

use console::StyledObject;
use fancy_display::FancyDisplay;
pub use manifests::{ManifestDocument, ManifestDocumentError, ManifestRenderError};
use pixi_consts::consts;

/// Converts a slice of `PixiPlatformName`s to a non-empty `Vec` of
/// `Option<PixiPlatformName>`. An empty input yields `vec![None]` so callers
/// always iterate at least once (the `None` arm meaning "no target selector"
/// i.e. the default target).
pub(crate) fn to_options(platforms: &[PixiPlatformName]) -> Vec<Option<PixiPlatformName>> {
    if platforms.is_empty() {
        vec![None]
    } else {
        platforms.iter().cloned().map(Some).collect_vec()
    }
}

/// Converts a slice of [`TargetSelector`]s to a non-empty `Vec` of
/// `Option<TargetSelector>`. An empty input yields `vec![None]` so callers
/// always iterate at least once (the `None` arm meaning "no target selector"
/// i.e. the default target).
pub(crate) fn to_target_options(targets: &[TargetSelector]) -> Vec<Option<TargetSelector>> {
    if targets.is_empty() {
        vec![None]
    } else {
        targets.iter().cloned().map(Some).collect_vec()
    }
}

impl FancyDisplay for EnvironmentName {
    fn fancy_display(&self) -> StyledObject<&str> {
        consts::ENVIRONMENT_STYLE.apply_to(self.as_str())
    }
}

impl FancyDisplay for &EnvironmentName {
    fn fancy_display(&self) -> StyledObject<&str> {
        consts::ENVIRONMENT_STYLE.apply_to(self.as_str())
    }
}

impl FancyDisplay for TaskName {
    fn fancy_display(&self) -> StyledObject<&str> {
        consts::TASK_STYLE.apply_to(self.as_str())
    }
}

impl FancyDisplay for FeatureName {
    fn fancy_display(&self) -> StyledObject<&str> {
        consts::FEATURE_STYLE.apply_to(self.as_str())
    }
}
