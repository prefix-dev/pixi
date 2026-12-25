use std::{
    collections::HashSet,
    fmt::{Display, Formatter},
    path::PathBuf,
};

use itertools::Itertools;
use miette::Diagnostic;
use pep440_rs::VersionSpecifiers;
use pixi_command_dispatcher::{DevSourceMetadataError, SourceCheckoutError, SourceRecordError};
use pixi_manifest::{ExcludeNewerError, PixiPlatformName, pypi::pypi_options::PrereleaseMode};
use pixi_record::{
    LockFileResolver, ParseLockFileError, SourceMismatchError, UnresolvedPixiRecord,
};
use pixi_uv_conversions::AsPep508Error;
use rattler_conda_types::{MatchSpec, PackageName, ParseChannelError, ParseMatchSpecError};
use rattler_lock::{FindLinksUrlOrPath, PackageHashes, PypiIndexes};
use rattler_solve::TimestampExclusionReason;
use thiserror::Error;
use url::Url;
use uv_distribution_filename::ExtensionError;
use uv_pypi_types::ParsedUrlError;

use super::pypi_metadata;
use crate::{lock_file::package_identifier::ConversionError, workspace::errors::VariantsError};

#[derive(Debug, Error, Diagnostic)]
pub enum EnvironmentUnsat {
    #[error("the channels in the lock file do not match the environments channels")]
    ChannelsMismatch,

    #[error("channels were extended with additional lower-priority channels")]
    ChannelsExtended,

    #[error("platform(s) '{platforms}' present in the lock file but not in the environment", platforms = .0.iter().map(|p| p.as_str()).sorted().join(", ")
    )]
    AdditionalPlatformsInLockFile(HashSet<PixiPlatformName>),

    #[error(transparent)]
    PlatformDefinitionChanged(#[from] PlatformDefinitionChanged),

    #[error(transparent)]
    IndexesMismatch(#[from] IndexesMismatch),

    #[error(transparent)]
    InvalidChannel(#[from] ParseChannelError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ExcludeNewer(#[from] ExcludeNewerError),

    #[error(transparent)]
    InvalidDistExtensionInNoBuild(#[from] ExtensionError),

    #[error(
        "the lock file contains non-binary package: '{0}', but the pypi-option `no-build` is set"
    )]
    NoBuildWithNonBinaryPackages(String),

    #[error(
        "the lock file was solved with a different strategy ({locked_strategy}) than the one selected ({expected_strategy})",
        locked_strategy = fmt_solve_strategy(*.locked_strategy),
        expected_strategy = fmt_solve_strategy(*.expected_strategy),
    )]
    SolveStrategyMismatch {
        locked_strategy: rattler_solve::SolveStrategy,
        expected_strategy: rattler_solve::SolveStrategy,
    },

    #[error(
        "the lock file was solved with a different channel priority ({locked_priority}) than the one selected ({expected_priority})",
        locked_priority = fmt_channel_priority(*.locked_priority),
        expected_priority = fmt_channel_priority(*.expected_priority),
    )]
    ChannelPriorityMismatch {
        locked_priority: rattler_solve::ChannelPriority,
        expected_priority: rattler_solve::ChannelPriority,
    },

    #[error(
        "the lock file was solved with a different PyPI prerelease mode ({locked_mode}) than the one selected ({expected_mode})"
    )]
    PypiPrereleaseModeMismatch {
        locked_mode: PrereleaseMode,
        expected_mode: PrereleaseMode,
    },
    #[error(
        "the lock file was solved with system requirements incompatible with the tags on wheel ({wheel})"
    )]
    PypiWheelTagsMismatch { wheel: String },

    #[error(transparent)]
    ExcludeNewerMismatch(#[from] ExcludeNewerMismatch),
}

/// The workspace's definition of a platform diverged from what the lockfile
/// recorded for the same name. Triggered by `pixi workspace platform edit`
/// changing the subdir or virtual-package set of an already-locked entry --
/// the locked records were solved under the old assumptions and can no
/// longer be trusted.
#[derive(Debug, Error)]
pub struct PlatformDefinitionChanged {
    pub(super) name: PixiPlatformName,
    pub(super) expected_subdir: rattler_conda_types::Subdir,
    pub(super) found_subdir: rattler_conda_types::Subdir,
    pub(super) expected_virtual_packages: Vec<String>,
    pub(super) found_virtual_packages: Vec<String>,
}

impl Display for PlatformDefinitionChanged {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if self.expected_subdir != self.found_subdir {
            write!(
                f,
                "the workspace platform '{}' uses subdir '{}' but the lock-file was solved with subdir '{}'",
                self.name.as_str(),
                self.expected_subdir.as_str(),
                self.found_subdir.as_str(),
            )
        } else {
            write!(
                f,
                "the workspace platform '{}' declares virtual packages [{}] but the lock-file was solved with [{}]",
                self.name.as_str(),
                self.expected_virtual_packages.join(", "),
                self.found_virtual_packages.join(", "),
            )
        }
    }
}

fn fmt_channel_priority(priority: rattler_solve::ChannelPriority) -> &'static str {
    match priority {
        rattler_solve::ChannelPriority::Strict => "strict",
        rattler_solve::ChannelPriority::Flexible => "flexible",
        rattler_solve::ChannelPriority::Disabled => "disabled",
        rattler_solve::ChannelPriority::VersionFirst => "version-first",
    }
}

/// Labels each kind of index, so a URL moving between them still shows as a
/// difference.
fn fmt_indexes(indexes: &PypiIndexes) -> String {
    let urls = indexes.indexes.iter().map(Url::to_string).join(", ");
    let find_links = indexes
        .find_links
        .iter()
        .map(|link| match link {
            FindLinksUrlOrPath::Path(path) => path.display().to_string(),
            FindLinksUrlOrPath::Url(url) => url.to_string(),
        })
        .join(", ");
    let parts = [("indexes", urls), ("find-links", find_links)]
        .into_iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(label, list)| format!("{label} [{list}]"))
        .join(" and ");
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts
    }
}

fn fmt_solve_strategy(strategy: rattler_solve::SolveStrategy) -> &'static str {
    match strategy {
        rattler_solve::SolveStrategy::Highest => "highest",
        rattler_solve::SolveStrategy::LowestVersion => "lowest-version",
        rattler_solve::SolveStrategy::LowestVersionDirect => "lowest-version-direct",
    }
}

#[derive(Debug, Error)]
pub struct ExcludeNewerMismatch {
    package: String,
    /// Set when the package is locked in the build or host environment of a
    /// source package rather than in the environment itself.
    origin: Option<ExcludeNewerOrigin>,
    timestamp: jiff::Timestamp,
    exclude_newer: jiff::Timestamp,
}

/// The build or host environment of a source package in which a locked
/// package violates the exclude-newer cutoff.
#[derive(Debug)]
struct ExcludeNewerOrigin {
    env: BuildOrHostEnv,
    source_package: String,
}

impl Display for ExcludeNewerMismatch {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "the locked package '{}'", self.package)?;
        if let Some(origin) = &self.origin {
            write!(
                f,
                " in the {} environment of source package '{}'",
                origin.env, origin.source_package
            )?;
        }
        write!(
            f,
            " has timestamp {}, which is newer than the environment's exclude-newer cutoff {}",
            self.timestamp, self.exclude_newer
        )
    }
}

/// Verifies that no locked conda package is newer than the exclude-newer
/// cutoff that applies to it. Packages locked in the build and host
/// environments of source packages are solved with the same cutoff, so they
/// are checked as well.
///
/// Source packages themselves are skipped: pixi never records a timestamp for
/// them, so exclude-newer does not apply to source packages.
pub(super) fn verify_exclude_newer(
    exclude_newer: Option<&rattler_solve::ExcludeNewer>,
    locked_environment: &rattler_lock::Environment<'_>,
    resolver: &LockFileResolver,
) -> Result<(), ExcludeNewerMismatch> {
    let Some(exclude_newer) = exclude_newer else {
        return Ok(());
    };

    // Build and host environments are shared between source packages, so
    // remember which records were already checked.
    let mut visited = HashSet::new();
    for (_platform, packages) in locked_environment.packages_by_platform() {
        for package in packages {
            let Some(record) = resolver.get_for_package(package) else {
                // Pypi packages have no conda record.
                continue;
            };
            verify_exclude_newer_record(exclude_newer, &record, None, &mut visited)?;
        }
    }

    Ok(())
}

fn verify_exclude_newer_record(
    exclude_newer: &rattler_solve::ExcludeNewer,
    record: &UnresolvedPixiRecord,
    origin: Option<(BuildOrHostEnv, &PackageName)>,
    visited: &mut HashSet<UnresolvedPixiRecord>,
) -> Result<(), ExcludeNewerMismatch> {
    if !visited.insert(record.clone()) {
        return Ok(());
    }

    match record {
        UnresolvedPixiRecord::Binary(record) => {
            // Check the package the way the solver checks repodata records,
            // so exemptions on e.g. the build string or channel apply.
            if let Some(TimestampExclusionReason::NewerThanCutoff { cutoff }) =
                exclude_newer.exclusion_reason(record)
            {
                // Select the timestamp the same way the solver does: the index
                // timestamp if present, the build timestamp otherwise.
                let package = &record.package_record;
                let timestamp = package
                    .indexed_timestamp
                    .or(package.timestamp)
                    .expect("a record newer than the cutoff has a timestamp");
                return Err(ExcludeNewerMismatch {
                    package: package.name.as_source().to_string(),
                    origin: origin.map(|(env, source_package)| ExcludeNewerOrigin {
                        env,
                        source_package: source_package.as_source().to_string(),
                    }),
                    timestamp: timestamp.into(),
                    exclude_newer: cutoff,
                });
            }
        }
        UnresolvedPixiRecord::Source(source) => {
            for (env, packages) in [
                (BuildOrHostEnv::Build, &source.build_packages),
                (BuildOrHostEnv::Host, &source.host_packages),
            ] {
                for package in packages {
                    verify_exclude_newer_record(
                        exclude_newer,
                        package,
                        Some((env, source.name())),
                        visited,
                    )?;
                }
            }
        }
    }

    Ok(())
}

/// `Clone`, unlike [`PlatformUnsat`], so that every lazy build dispatch can
/// own a copy when the host records it needs are unusable.
#[derive(Debug, Clone, Error, Diagnostic)]
#[error("there was a duplicate entry for '{0}'")]
pub struct DuplicateEntry(pub String);

#[derive(Debug, Error)]
pub struct IndexesMismatch {
    pub(super) current: PypiIndexes,
    pub(super) previous: Option<PypiIndexes>,
}

impl Display for IndexesMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(previous) = &self.previous {
            write!(
                f,
                "the indexes used to solve the lock file do not match the environment's indexes (locked: {}; current: {})",
                fmt_indexes(previous),
                fmt_indexes(&self.current)
            )
        } else {
            write!(f, "the indexes used to solve the lock file are missing")
        }
    }
}

#[derive(Debug, Error)]
pub struct SourceTreeHashMismatch {
    pub computed: PackageHashes,
    pub locked: Option<PackageHashes>,
}

impl Display for SourceTreeHashMismatch {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let computed_hash = self
            .computed
            .sha256()
            .map(hex::encode)
            .or(self.computed.md5().map(hex::encode));
        let locked_hash = self.locked.as_ref().and_then(|hash| {
            hash.sha256()
                .map(hex::encode)
                .or(hash.md5().map(hex::encode))
        });

        match (computed_hash, locked_hash) {
            (None, None) => write!(f, "could not compute a source tree hash"),
            (Some(computed), None) => {
                write!(
                    f,
                    "the computed source tree hash is '{computed}', but the lock file does not contain a hash"
                )
            }
            (Some(computed), Some(locked)) => write!(
                f,
                "the computed source tree hash is '{computed}', but the lock file contains '{locked}'"
            ),
            (None, Some(locked)) => write!(
                f,
                "could not compute a source tree hash, but the lock file contains '{locked}'"
            ),
        }
    }
}

/// Describes what metadata changed for a local package.
#[derive(Debug, Error)]
pub enum LocalMetadataMismatch {
    #[error("dependencies changed - added: [{added}], removed: [{removed}]",
        added = format_requirements(added),
        removed = format_requirements(removed))]
    RequiresDist {
        added: Vec<pep508_rs::Requirement>,
        removed: Vec<pep508_rs::Requirement>,
    },
    #[error("version changed from {locked} to {current}")]
    Version {
        locked: pep440_rs::Version,
        current: pep440_rs::Version,
    },
    #[error("requires-python changed from {locked} to {current}",
        locked = format_requires_python(locked),
        current = format_requires_python(current))]
    RequiresPython {
        locked: Option<VersionSpecifiers>,
        current: Option<VersionSpecifiers>,
    },
}

/// Formats an optional requires-python constraint, where the absence of a
/// constraint means any Python version is allowed.
fn format_requires_python(specifiers: &Option<VersionSpecifiers>) -> String {
    match specifiers {
        Some(specifiers) => format!("'{specifiers}'"),
        None => "unrestricted".to_string(),
    }
}

/// Formats a list of requirements, showing only the first 3 names.
fn format_requirements(reqs: &[pep508_rs::Requirement]) -> String {
    format_names(reqs.iter().map(|r| &r.name))
}

fn format_names<T: Display>(names: impl ExactSizeIterator<Item = T>) -> String {
    const MAX_DISPLAY: usize = 3;
    let total = names.len();
    let formatted = names.take(MAX_DISPLAY).join(", ");
    if total > MAX_DISPLAY {
        format!("{}, ... and {} more", formatted, total - MAX_DISPLAY)
    } else {
        formatted
    }
}

impl From<pypi_metadata::MetadataMismatch> for LocalMetadataMismatch {
    fn from(mismatch: pypi_metadata::MetadataMismatch) -> Self {
        match mismatch {
            pypi_metadata::MetadataMismatch::RequiresDist(diff) => {
                LocalMetadataMismatch::RequiresDist {
                    added: diff.added,
                    removed: diff.removed,
                }
            }
            pypi_metadata::MetadataMismatch::Version { locked, current } => {
                LocalMetadataMismatch::Version { locked, current }
            }
            pypi_metadata::MetadataMismatch::RequiresPython { locked, current } => {
                LocalMetadataMismatch::RequiresPython { locked, current }
            }
        }
    }
}

/// Which sub-environment of a source build a satisfiability error
/// applies to. Used by `PlatformUnsat` variants that report mismatches
/// between a backend's declared build/host specs and a source record's
/// locked build/host packages.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BuildOrHostEnv {
    Build,
    Host,
}

impl Display for BuildOrHostEnv {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildOrHostEnv::Build => write!(f, "build"),
            BuildOrHostEnv::Host => write!(f, "host"),
        }
    }
}

/// Whether a [`PlatformUnsat::SourceRunDependenciesChanged`] mismatch
/// concerns the run-`depends` or the run-`constrains` of a built source
/// package.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SourceRunDepKind {
    /// Mismatch in the run-time `depends` list.
    RunDepends,
    /// Mismatch in the run-time `constrains` list.
    RunConstrains,
}

impl Display for SourceRunDepKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceRunDepKind::RunDepends => write!(f, "run-dependencies"),
            SourceRunDepKind::RunConstrains => write!(f, "run-constraints"),
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum PlatformUnsat {
    #[error("the requirement '{0}' could not be satisfied (required by '{1}')")]
    UnsatisfiableMatchSpec(Box<MatchSpec>, String),

    #[error("no package named '{0}' exists (required by '{1}')")]
    SourcePackageMissing(String, String),

    #[error("required source package '{0}' is locked as binary (required by '{1}')")]
    RequiredSourceIsBinary(String, String),

    #[error("package '{0}' is locked as source, but is only required as binary")]
    RequiredBinaryIsSource(String),

    #[error("the locked source package '{0}' does not match the requested source package, {1}")]
    SourcePackageMismatch(String, SourceMismatchError),

    #[error("failed to convert the requirement for '{0}'")]
    FailedToConvertRequirement(pep508_rs::PackageName, #[source] Box<ParsedUrlError>),

    #[error("the requirement '{0}' could not be satisfied (required by '{1}')")]
    UnsatisfiableRequirement(Box<uv_distribution_types::Requirement>, String),

    #[error("the conda package does not satisfy the pypi requirement '{0}' (required by '{1}')")]
    CondaUnsatisfiableRequirement(Box<uv_distribution_types::Requirement>, String),

    #[error(transparent)]
    DuplicateEntry(#[from] DuplicateEntry),

    #[error(
        "failed to recompute the build/host environments of a source record loaded from a pre-v7 lock file: {0}"
    )]
    LegacySourceEnvReify(String),

    #[error("the requirement '{0}' failed to parse")]
    FailedToParseMatchSpec(String, #[source] ParseMatchSpecError),

    #[error("there are more conda packages in the lock file than are used by the environment: {}", format_names(.0.iter().map(rattler_conda_types::PackageName::as_source))
    )]
    TooManyCondaPackages(Vec<PackageName>),

    #[error("missing purls")]
    MissingPurls,

    #[error("corrupted lock file entry for '{0}'")]
    CorruptedEntry(String, ParseLockFileError),

    #[error("there are more pypi packages in the lock file than are used by the environment: {}", format_names(.0.iter())
    )]
    TooManyPypiPackages(Vec<pep508_rs::PackageName>),

    #[error("there are PyPi dependencies but a python interpreter is missing from the lock file")]
    MissingPythonInterpreter,

    #[error(
        "a marker environment could not be derived from the python interpreter in the lock file"
    )]
    FailedToDetermineMarkerEnvironment(#[source] Box<dyn Diagnostic + Send + Sync>),

    #[error(
        "'{0}' requires python version {1} but the python interpreter in the lock file has version {2}"
    )]
    PythonVersionMismatch(
        pep508_rs::PackageName,
        VersionSpecifiers,
        Box<pep440_rs::Version>,
    ),

    #[error("when converting {0} into a pep508 requirement")]
    AsPep508Error(pep508_rs::PackageName, #[source] AsPep508Error),

    #[error("editable pypi dependency on conda resolved package '{0}' is not supported")]
    EditableDependencyOnCondaInstalledPackage(
        uv_normalize::PackageName,
        Box<uv_distribution_types::RequirementSource>,
    ),

    #[error("direct pypi url dependency to a conda installed package '{0}' is not supported")]
    DirectUrlDependencyOnCondaInstalledPackage(uv_normalize::PackageName),

    #[error("git archive dependency '{0}' is not supported")]
    UnsupportedGitArchiveDependency(uv_normalize::PackageName),

    #[error("git dependency on a conda installed package '{0}' is not supported")]
    GitDependencyOnCondaInstalledPackage(uv_normalize::PackageName),

    #[error("path dependency on a conda installed package '{0}' is not supported")]
    PathDependencyOnCondaInstalledPackage(uv_normalize::PackageName),

    #[error("directory dependency on a conda installed package '{0}' is not supported")]
    DirectoryDependencyOnCondaInstalledPackage(uv_normalize::PackageName),

    #[error(
        "the editable package '{0}' was expected to be a directory but is a url, which cannot be editable: '{1}'"
    )]
    EditablePackageIsUrl(uv_normalize::PackageName, String),

    #[error("the editable package path '{0}', lock does not equal spec path '{1}' == '{2}'")]
    EditablePackagePathMismatch(uv_normalize::PackageName, PathBuf, PathBuf),

    #[error("failed to determine pypi source tree hash for {0}")]
    FailedToDetermineSourceTreeHash(pep508_rs::PackageName, std::io::Error),

    #[error("source tree hash for {0} does not match the hash in the lock file")]
    SourceTreeHashMismatch(pep508_rs::PackageName, #[source] SourceTreeHashMismatch),

    #[error("metadata for local package '{0}' has changed: {1}")]
    LocalPackageMetadataMismatch(pep508_rs::PackageName, LocalMetadataMismatch),

    #[error("failed to read metadata for local package '{0}': {1}")]
    FailedToReadLocalMetadata(pep508_rs::PackageName, String),

    #[error("local package '{0}' has dynamic {1} metadata that requires re-resolution")]
    LocalPackageHasDynamicMetadata(pep508_rs::PackageName, &'static str),

    #[error("the path '{0}, cannot be canonicalized")]
    FailedToCanonicalizePath(PathBuf, #[source] std::io::Error),

    #[error("expect pypi package name '{expected}' but found '{found}'")]
    LockedPyPINamesMismatch { expected: String, found: String },

    #[error(
        "'{name}' with specifiers '{specifiers}' does not match the locked version '{version}' "
    )]
    LockedPyPIVersionsMismatch {
        name: String,
        specifiers: String,
        version: String,
    },

    #[error("the direct url should start with `direct+` or `git+` but found '{0}'")]
    LockedPyPIMalformedUrl(Url),

    #[error("the spec for '{0}' required a direct url but it was not locked as such")]
    LockedPyPIRequiresDirectUrl(String),

    #[error("'{name}' has mismatching url: '{spec_url} != {lock_url}'")]
    LockedPyPIDirectUrlMismatch {
        name: String,
        spec_url: String,
        lock_url: String,
    },

    #[error("'{name}' has mismatching git url: '{spec_url} != {lock_url}'")]
    LockedPyPIGitUrlMismatch {
        name: String,
        spec_url: String,
        lock_url: String,
    },

    #[error(
        "'{name}' has mismatching git subdirectory: '{spec_subdirectory} != {lock_subdirectory}'"
    )]
    LockedPyPIGitSubdirectoryMismatch {
        name: String,
        spec_subdirectory: String,
        lock_subdirectory: String,
    },

    #[error("'{name}' has mismatching git ref: '{expected_ref} != {found_ref}'")]
    LockedPyPIGitRefMismatch {
        name: String,
        expected_ref: String,
        found_ref: String,
    },

    #[error("'{name}' has mismatching git lfs preference: '{expected_lfs} != {found_lfs}'")]
    LockedPyPIGitLfsMismatch {
        name: String,
        expected_lfs: bool,
        found_lfs: bool,
    },

    #[error("'{0}' expected a git url but the lock file has: '{1}'")]
    LockedPyPIRequiresGitUrl(String, String),

    #[error("'{0}' expected a path but the lock file has a url")]
    LockedPyPIRequiresPath(String),

    #[error(
        "'{name}' absolute required path is {install_path} but currently locked at {locked_path}"
    )]
    LockedPyPIPathMismatch {
        name: String,
        install_path: String,
        locked_path: String,
    },

    #[error("'{name}' requires index {expected_index} but the lock file has {locked_index}")]
    LockedPyPIIndexMismatch {
        name: String,
        expected_index: String,
        locked_index: String,
    },

    #[error("failed to convert between pep508 and uv types: {0}")]
    UvTypesConversionError(#[from] ConversionError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    BackendDiscovery(#[from] pixi_build_discovery::DiscoveryError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Variants(#[from] VariantsError),

    #[error("'{name}' is locked as a conda package but only requested by pypi dependencies")]
    CondaPackageShouldBePypi { name: String },

    #[error("'{name}' is locked as a distribution but points to a local source directory")]
    DistributionShouldBeSource { name: pep508_rs::PackageName },

    #[error(transparent)]
    InvalidChannel(#[from] ParseChannelError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    SourceCheckout(#[from] SourceCheckoutError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    DevSourceMetadata(#[from] DevSourceMetadataError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    SourceRecord(SourceRecordError),

    #[error("source package '{package}' requires rebuild or re-evaluation; forcing a full re-lock")]
    SourceRecordRequiresRebuild { package: String },

    #[error(
        "no output of source package '{package}' from '{manifest_source}' matches the locked variants ({variants})"
    )]
    SourceVariantNotInBackend {
        package: String,
        manifest_source: String,
        variants: String,
    },

    #[error(
        "the {env}-environment of source package '{package}' no longer satisfies the backend-declared dependency '{spec}'; locked packages: {locked}"
    )]
    SourceBuildHostUnsat {
        package: String,
        env: BuildOrHostEnv,
        spec: String,
        locked: String,
    },

    #[error(
        "the {env}-environment of source package '{package}' contains a pypi-style dependency on '{name}' which is not allowed in build/host environments"
    )]
    SourceBuildHostDisallowsPypi {
        package: String,
        env: BuildOrHostEnv,
        name: String,
    },

    #[error(
        "the {env}-environment of source package '{package}' is missing a record satisfying the backend-declared source dependency '{name}' (requested from '{location}')"
    )]
    SourceBuildHostSourceMissing {
        package: String,
        env: BuildOrHostEnv,
        name: String,
        location: String,
    },

    #[error(
        "the resolved {kind} of source package '{package}' no longer match what the backend would re-derive from the manifest{added_msg}{removed_msg}",
        added_msg = if added.is_empty() { String::new() } else { format!("; added: {}", added.join(", ")) },
        removed_msg = if removed.is_empty() { String::new() } else { format!("; removed: {}", removed.join(", ")) },
    )]
    SourceRunDependenciesChanged {
        /// The source package whose `depends`/`constrains` drifted.
        package: String,
        /// Which side drifted: run-`depends` or run-`constrains`.
        kind: SourceRunDepKind,
        /// Specs the backend now declares that the locked record is missing.
        added: Vec<String>,
        /// Specs the locked record carries that the backend no longer declares.
        removed: Vec<String>,
    },

    #[error(
        "the declared run-exports ({bucket}) of source package '{package}' no longer match what the backend would re-derive from the manifest{added_msg}{removed_msg}",
        added_msg = if added.is_empty() { String::new() } else { format!("; added: {}", added.join(", ")) },
        removed_msg = if removed.is_empty() { String::new() } else { format!("; removed: {}", removed.join(", ")) },
    )]
    SourceRunExportsChanged {
        /// The source package whose declared run-exports drifted.
        package: String,
        /// The run-export bucket that drifted (e.g. `weak`, `strong`).
        bucket: &'static str,
        /// Specs the backend now declares that the locked record is missing.
        added: Vec<String>,
        /// Specs the locked record carries that the backend no longer declares.
        removed: Vec<String>,
    },

    #[error(
        "the resolved extra group '{group}' of source package '{package}' no longer matches what the backend would re-derive from the manifest{added_msg}{removed_msg}",
        added_msg = if added.is_empty() { String::new() } else { format!("; added: {}", added.join(", ")) },
        removed_msg = if removed.is_empty() { String::new() } else { format!("; removed: {}", removed.join(", ")) },
    )]
    SourceExtraDependenciesChanged {
        /// The source package whose extra group drifted.
        package: String,
        /// The extra group name.
        group: String,
        /// Specs the backend now declares that the locked group is missing.
        added: Vec<String>,
        /// Specs the locked group carries that the backend no longer declares.
        removed: Vec<String>,
    },

    #[error(
        "the build source of '{package}' is locked as {locked}, but its manifest now resolves to {resolved}"
    )]
    PackageBuildSourceChanged {
        /// The source package whose build source drifted.
        package: String,
        /// The build source recorded in the lock file.
        locked: String,
        /// The build source its manifest resolves to now.
        resolved: String,
    },

    #[error("the metadata of source package '{0}' changed: {1}")]
    SourcePackageMetadataChanged(String, String),

    #[error(
        "the identity of source package '{package}' changed (for example its inline package definition was edited, or the lock file was written by a different pixi version)"
    )]
    SourcePackageIdentityChanged { package: String },

    #[error("the source location '{0}' changed from '{1}' to '{2}'")]
    SourceBuildLocationChanged(String, String, String),

    #[error(
        "the source dependency '{dependency}' of package '{package}' changed from '{locked}' to '{current}'"
    )]
    SourceDependencyChanged {
        package: String,
        dependency: String,
        locked: String,
        current: String,
    },

    #[error(
        "locked source package '{package_name}' not found in current metadata for '{manifest_path}'. Was the package renamed?"
    )]
    SourcePackageNotFoundInMetadata {
        package_name: String,
        manifest_path: String,
    },

    #[error(
        "locked source package '{package}' does not match any of the outputs in the metadata of the package at '{manifest_path}', only the following outputs are available: {available}"
    )]
    NoMatchingSourcePackageInMetadata {
        package: String,
        manifest_path: String,
        available: String,
    },

    #[error(
        "the locked package '{package}' with version '{locked_version}' does not satisfy the constraint '{constraint}'"
    )]
    ConstraintViolated {
        package: String,
        locked_version: String,
        constraint: String,
    },

    #[error(
        "the locked python package '{package}' with version '{locked_version}' does not satisfy the pypi constraint '{constraint}'"
    )]
    PypiConstraintViolated {
        package: String,
        locked_version: String,
        constraint: String,
    },

    #[error(
        "source specifications are not supported in the `[constraints]` table, but a source constraint was found for '{0}'"
    )]
    SourceConstraintNotSupported(String),

    #[error("failed to build metadata for local package '{0}': {1}")]
    FailedToBuildLocalMetadata(pep508_rs::PackageName, String),
}

#[derive(Debug, Error, Diagnostic)]
pub enum SolveGroupUnsat {
    #[error("'{name}' is locked as a conda package but only requested by pypi dependencies")]
    CondaPackageShouldBePypi { name: String },
}

impl From<SourceRecordError> for Box<PlatformUnsat> {
    fn from(e: SourceRecordError) -> Self {
        match e {
            SourceRecordError::PackageNotProvided(ref e) => {
                Box::new(PlatformUnsat::SourcePackageNotFoundInMetadata {
                    package_name: e.name.as_source().to_string(),
                    manifest_path: e.pinned_source.to_string(),
                })
            }
            SourceRecordError::NoMatchingVariant {
                package,
                manifest_path,
                available,
            } => Box::new(PlatformUnsat::NoMatchingSourcePackageInMetadata {
                package,
                manifest_path,
                available,
            }),
            other => Box::new(PlatformUnsat::SourceRecord(other)),
        }
    }
}

impl PlatformUnsat {
    /// Returns true if this is a problem with pypi packages only. This means
    /// the conda packages are still considered valid.
    pub(crate) fn is_pypi_only(&self) -> bool {
        matches!(
            self,
            PlatformUnsat::UnsatisfiableRequirement(_, _)
                | PlatformUnsat::TooManyPypiPackages(_)
                | PlatformUnsat::AsPep508Error(_, _)
                | PlatformUnsat::PypiConstraintViolated { .. }
                | PlatformUnsat::FailedToDetermineSourceTreeHash(_, _)
                | PlatformUnsat::PythonVersionMismatch(_, _, _)
                | PlatformUnsat::SourceTreeHashMismatch(..)
                | PlatformUnsat::LocalPackageMetadataMismatch(_, _)
                | PlatformUnsat::FailedToReadLocalMetadata(_, _),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn too_many_conda_packages_caps_the_names() {
        let names = ["a", "b", "c", "d", "e"]
            .map(PackageName::new_unchecked)
            .to_vec();
        insta::assert_snapshot!(
            PlatformUnsat::TooManyCondaPackages(names),
            @"there are more conda packages in the lock file than are used by the environment: a, b, c, ... and 2 more"
        );
    }

    #[test]
    fn indexes_mismatch_labels_index_kinds() {
        let url = Url::parse("https://example.com/simple").unwrap();
        let mismatch = IndexesMismatch {
            previous: Some(PypiIndexes {
                indexes: vec![url.clone()],
                find_links: Vec::new(),
            }),
            current: PypiIndexes {
                indexes: Vec::new(),
                find_links: vec![
                    FindLinksUrlOrPath::Url(url),
                    FindLinksUrlOrPath::Path("./wheels".into()),
                ],
            },
        };
        insta::assert_snapshot!(
            mismatch,
            @"the indexes used to solve the lock file do not match the environment's indexes (locked: indexes [https://example.com/simple]; current: find-links [https://example.com/simple, ./wheels])"
        );

        let mismatch = IndexesMismatch {
            previous: Some(PypiIndexes::default()),
            current: PypiIndexes {
                indexes: vec![Url::parse("https://example.com/simple").unwrap()],
                find_links: Vec::new(),
            },
        };
        insta::assert_snapshot!(
            mismatch,
            @"the indexes used to solve the lock file do not match the environment's indexes (locked: none; current: indexes [https://example.com/simple])"
        );
    }

    #[test]
    fn requires_python_mismatch_prints_the_specifiers() {
        let mismatch = LocalMetadataMismatch::RequiresPython {
            locked: Some(VersionSpecifiers::from_str(">=3.8,<4").unwrap()),
            current: None,
        };

        insta::assert_snapshot!(
            mismatch,
            @"requires-python changed from '>=3.8, <4' to unrestricted"
        );
    }
}
