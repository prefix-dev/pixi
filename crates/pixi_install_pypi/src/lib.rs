use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use conda_pypi_clobber::PypiCondaClobberRegistry;
use fancy_display::FancyDisplay;
use itertools::Itertools;
use miette::Diagnostic;
use pep440_rs::VersionSpecifiers;
use pixi_consts::consts;
use pixi_manifest::{
    EnvironmentName, PixiPlatform,
    pypi::ResolvedPypiExcludeNewer,
    pypi::pypi_options::{NoBinary, NoBuild, NoBuildIsolation},
};
use pixi_progress::await_in_progress;
use pixi_python_status::PythonStatus;
use pixi_record::PixiRecord;
use pixi_reporters::{UvReporter, UvReporterOptions};
use pixi_utils::prefix::{Prefix, PrefixError};
use pixi_uv_context::{RegistryClientBuildError, UvResolutionContext};
use pixi_uv_conversions::{
    BuildIsolation, ConversionError, ConvertFlatIndexLocationError,
    configure_insecure_hosts_for_tls_bypass, locked_indexes_to_index_locations,
    pypi_cache_config_settings, pypi_cache_config_settings_with_macos_deployment_target,
    pypi_options_to_build_options, to_exclude_newer, to_index_strategy,
};
use plan::{
    InstallPlanner, InstallPlannerError, InstallReason, NeedReinstall, PyPIInstallationPlan,
};
use pypi_modifiers::{
    Tags,
    pypi_tags::PyPITagError,
    pypi_tags::{get_pypi_tags, is_python_record, macos_deployment_target},
};
use rattler_lock::{PypiDistributionData, PypiIndexes, PypiPackageData, UrlOrPath};
use rayon::prelude::*;
use utils::elapsed;
use uv_client::{FlatIndexError, RegistryClient};
use uv_configuration::{BuildOptions, Constraints, IndexStrategy};
use uv_dispatch::BuildDispatch;
use uv_distribution::{BuiltWheelIndex, DistributionDatabase, RegistryWheelIndex};
use uv_distribution_types::{
    CachedDist, ConfigSettings, DependencyMetadata, Dist, ExtraBuildRequires, ExtraBuildVariables,
    IndexLocations, InstalledDist, Name, PackageConfigSettings, Resolution,
};
use uv_fs::LockedFileError;
use uv_install_wheel::LinkMode;
use uv_installer::{PrepareError, Preparer, SitePackages, UninstallError};
use uv_normalize::{InvalidNameError, PackageName};
use uv_python_interpreter::{Interpreter, InterpreterError, PythonEnvironment};
use uv_resolver::{ExcludeNewer, FlatIndex};
use uv_types::HashStrategy;

use crate::{
    conversions::ConvertToUvDistError,
    plan::{CachedWheels, RequiredDists},
};

/// Extra data available from the manifest, not the lock file
#[derive(Clone)]
pub struct ManifestData {
    pub editable: bool,
}

#[derive(Clone)]
pub struct LockedPypiRecord {
    pub data: PypiPackageData,
    pub locked_version: pep440_rs::Version,
}

#[derive(Clone, Debug)]
pub struct UnresolvedPypiRecord(PypiPackageData);

impl From<PypiPackageData> for UnresolvedPypiRecord {
    fn from(value: PypiPackageData) -> Self {
        UnresolvedPypiRecord(value)
    }
}

impl UnresolvedPypiRecord {
    pub fn as_package_data(&self) -> &PypiPackageData {
        &self.0
    }

    pub fn lock(&self, locked_version: pep440_rs::Version) -> LockedPypiRecord {
        let mut data = self.0.clone();

        if let Some(wheel) = data.as_wheel_mut() {
            wheel.version = locked_version.clone();
        }

        LockedPypiRecord {
            data,
            locked_version,
        }
    }
}

#[derive(Clone)]
pub struct InstallablePypiRecord {
    pub manifest_data: ManifestData,
    pub name: pep508_rs::PackageName,
    pub index_url: Option<url::Url>,
    pub hash: Option<rattler_lock::PackageHashes>,
    pub location: UrlOrPath,
    pub version: pep440_rs::Version,
    pub requires_python: Option<VersionSpecifiers>,
}

impl InstallablePypiRecord {
    pub fn new(
        wheel: &PypiDistributionData,
        manifest_data: ManifestData,
        version_override: pep440_rs::Version,
    ) -> Self {
        Self {
            manifest_data,
            name: wheel.name.clone(),
            location: wheel.location.inner().clone(),
            hash: wheel.hash.clone(),
            index_url: wheel.index_url.clone(),
            requires_python: wheel.requires_python.clone(),
            version: version_override,
        }
    }

    /// Create from a [`LockedPypiRecord`], which works for both wheel and
    /// source packages.
    pub fn from_locked(locked: &LockedPypiRecord, manifest_data: ManifestData) -> Self {
        let data = &locked.data;
        Self {
            manifest_data,
            name: data.name().clone(),
            location: data.location().inner().clone(),
            hash: data.as_wheel().and_then(|w| w.hash.clone()),
            index_url: data.as_wheel().and_then(|w| w.index_url.clone()),
            requires_python: data.requires_python().cloned(),
            version: locked.locked_version.clone(),
        }
    }
}

pub(crate) mod cache_scoped_build_context;
pub(crate) mod conda_pypi_clobber;
pub(crate) mod conversions;
pub(crate) mod hash_verification;
pub(crate) mod install_wheel;
pub(crate) mod plan;
pub(crate) mod utils;

use cache_scoped_build_context::CacheScopedBuildContext;
use hash_verification::LockedDistHashes;

/// Continue or skip a PyPI prefix update based on the interpreter state.
pub enum ContinuePyPIPrefixUpdate<'a> {
    /// Continue with the update using the provided interpreter metadata.
    Continue(&'a rattler::install::PythonInfo),
    /// Skip the update entirely.
    Skip,
}

/// Remove site-packages installed for an outdated interpreter so the next run
/// starts from a clean slate.
///
/// `layout` describes the old interpreter's install scheme — uv needs it to
/// resolve and validate the paths recorded in each wheel's `RECORD`. The
/// caller builds it from the old [`PythonInfo`] plus the env prefix.
async fn uninstall_outdated_site_packages(
    layout: &uv_install_wheel::Layout,
    site_packages: &Path,
) -> std::io::Result<()> {
    let mut dist_dirs = Vec::new();
    for entry in fs_err::read_dir(site_packages)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dist_dirs.push(entry.path());
        }
    }

    let installed = dist_dirs
        .into_par_iter()
        .flat_map(|path| {
            let installer_path = path.join("INSTALLER");
            match fs_err::metadata(&installer_path) {
                Ok(metadata) if metadata.len() as usize != consts::PIXI_UV_INSTALLER.len() => {
                    return None;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return None;
                }
                Ok(_) | Err(_) => {}
            }

            let Ok(Some(installed_dist)) = InstalledDist::try_from_path(&path) else {
                return None;
            };

            let Ok(installer) = crate::utils::read_installer(&installed_dist) else {
                tracing::warn!(
                    "could not get installer for {}: will not remove distribution",
                    installed_dist.name()
                );
                return None;
            };

            if installer.unwrap_or_default() == consts::PIXI_UV_INSTALLER {
                Some(installed_dist)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    for dist_info in installed {
        uv_installer::uninstall(&dist_info, layout)
            .await
            .expect("uninstallation of old site-packages failed");
    }

    Ok(())
}

/// Build a [`uv_install_wheel::Layout`] from a conda-side [`PythonInfo`] plus
/// the env prefix root. Used to drive uv's uninstall flow for an interpreter
/// that's about to be replaced (we cannot ask the interpreter itself).
fn layout_from_python_info(
    prefix: &Prefix,
    info: &rattler::install::PythonInfo,
) -> uv_install_wheel::Layout {
    let root = prefix.root();
    uv_install_wheel::Layout {
        sys_executable: root.join(&info.path),
        python_version: (info.short_version.0 as u8, info.short_version.1 as u8),
        os_name: std::env::consts::OS.to_string(),
        scheme: uv_pypi_types::Scheme {
            purelib: root.join(&info.site_packages_path),
            platlib: root.join(&info.site_packages_path),
            scripts: root.join(&info.bin_dir),
            data: root.to_path_buf(),
            include: root.join("include"),
        },
    }
}

/// React on interpreter changes before running the PyPI updater. This may
/// trigger cleanup of outdated site-packages or skip the update entirely.
pub async fn on_python_interpreter_change<'a>(
    status: &'a PythonStatus,
    prefix: &Prefix,
    pypi_records: &[InstallablePypiRecord],
) -> std::io::Result<ContinuePyPIPrefixUpdate<'a>> {
    match status {
        PythonStatus::Removed { old } => {
            let site_packages_path = prefix.root().join(&old.site_packages_path);
            if site_packages_path.exists() {
                let layout = layout_from_python_info(prefix, old);
                uninstall_outdated_site_packages(&layout, &site_packages_path).await?;
            }
            Ok(ContinuePyPIPrefixUpdate::Skip)
        }
        PythonStatus::Changed { old, new } => {
            if old.site_packages_path != new.site_packages_path {
                let site_packages_path = prefix.root().join(&old.site_packages_path);
                if site_packages_path.exists() {
                    let layout = layout_from_python_info(prefix, old);
                    uninstall_outdated_site_packages(&layout, &site_packages_path).await?;
                }
            }
            Ok(ContinuePyPIPrefixUpdate::Continue(new))
        }
        PythonStatus::Unchanged(info) | PythonStatus::Added { new: info } => {
            if pypi_records.is_empty() {
                let site_packages_path = prefix.root().join(&info.site_packages_path);
                if site_packages_path.exists() {
                    let layout = layout_from_python_info(prefix, info);
                    uninstall_outdated_site_packages(&layout, &site_packages_path).await?;
                }
                return Ok(ContinuePyPIPrefixUpdate::Skip);
            }
            Ok(ContinuePyPIPrefixUpdate::Continue(info))
        }
        PythonStatus::DoesNotExist => Ok(ContinuePyPIPrefixUpdate::Skip),
    }
}

/// An error that can occur while updating the PyPI packages of an environment.
#[derive(Debug, thiserror::Error, Diagnostic)]
pub enum PyPIUpdateError {
    #[error(transparent)]
    UninstallOutdated(std::io::Error),

    #[error(
        "could not resolve pypi dependencies because no python interpreter is added to the dependencies of the project.\nMake sure to add a python interpreter to the [dependencies] section of the {}, or run:\n\n\tpixi add python",
        consts::WORKSPACE_MANIFEST
    )]
    NoPythonInterpreter,

    #[error(transparent)]
    #[diagnostic(transparent)]
    Tags(#[from] PyPITagError),

    #[error(transparent)]
    IndexLocations(#[from] ConvertFlatIndexLocationError),

    #[error(transparent)]
    BuildOptions(#[from] InvalidNameError),

    #[error(transparent)]
    Interpreter(#[from] InterpreterError),

    #[error("error locking installation directory")]
    LockInstallationDirectory(#[source] LockedFileError),

    #[error("Failed to create required distributions")]
    RequiredDistributions(#[source] ConvertToUvDistError),

    #[error("error while determining PyPI installation plan")]
    InstallationPlan(#[source] Box<InstallPlannerError>),

    #[error(transparent)]
    RegistryClient(#[from] RegistryClientBuildError),

    #[error(transparent)]
    FlatIndex(#[from] FlatIndexError),

    #[error(transparent)]
    BuildIsolation(#[from] ConversionError),

    #[error("while removing duplicate metadata")]
    RemoveDuplicateMetadata(#[source] std::io::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    EnvironmentVariables(LazyEnvVarsError),

    #[error("Failed to prepare distributions")]
    PrepareDistributions(#[source] Box<PrepareError>),

    #[error(transparent)]
    RemoveDistribution(std::io::Error),

    #[error(transparent)]
    Uninstall(UninstallError),

    #[error("failed to determine the currently installed packages for {}", .0.display())]
    InstalledPackages(
        PathBuf,
        #[source]
        #[diagnostic_source]
        PrefixError,
    ),
}

/// Configuration for PyPI environment updates, grouping basic environment
/// settings
pub struct PyPIUpdateConfig<'a> {
    pub environment_name: &'a EnvironmentName,
    pub prefix: &'a Prefix,
    pub platform: &'a PixiPlatform,
    pub lock_file_dir: &'a Path,
}

/// Configuration for PyPI build options, grouping all build-related settings
pub struct PyPIBuildConfig<'a> {
    pub no_build_isolation: &'a NoBuildIsolation,
    pub no_build: &'a NoBuild,
    pub no_binary: &'a NoBinary,
    pub index_strategy: Option<&'a pixi_manifest::pypi::pypi_options::IndexStrategy>,
    /// Package-specific indexes from the solve group.
    pub pinned_indexes: Vec<&'a pixi_manifest::pypi::pypi_options::PypiIndex>,
    /// Solve-group indexes and per-index overrides missing from the lock file.
    pub group_options: &'a pixi_manifest::pypi::pypi_options::PypiOptions,
    pub exclude_newer: &'a ResolvedPypiExcludeNewer,
    pub skip_wheel_filename_check: Option<bool>,
    /// The link mode to use when installing packages.
    /// If `None`, uses the default for the platform (Clone on macOS, Hardlink on Linux).
    pub link_mode: Option<LinkMode>,
}

/// Picks a `LinkMode` honoring the configured restrictions, preferring the
/// platform default when it is allowed and otherwise falling through
/// `Clone` → `Hardlink` → `Symlink` → `Copy`.
pub fn derive_link_mode(
    allow_symbolic_links: Option<bool>,
    allow_hard_links: Option<bool>,
    allow_ref_links: Option<bool>,
) -> LinkMode {
    let is_allowed = |mode: LinkMode| match mode {
        LinkMode::Clone => allow_ref_links.unwrap_or(true),
        LinkMode::Hardlink => allow_hard_links.unwrap_or(true),
        LinkMode::Symlink => allow_symbolic_links.unwrap_or(true),
        LinkMode::Copy => true,
    };

    let default = LinkMode::default();
    if is_allowed(default) {
        return default;
    }
    [
        LinkMode::Clone,
        LinkMode::Hardlink,
        LinkMode::Symlink,
        LinkMode::Copy,
    ]
    .into_iter()
    .find(|&mode| is_allowed(mode))
    .unwrap_or(LinkMode::Copy)
}

/// Configuration for PyPI context, grouping uv and environment settings
pub struct PyPIContextConfig<'a> {
    pub uv_context: &'a UvResolutionContext,
    pub pypi_indexes: Option<&'a PypiIndexes>,
    pub environment_variables_lazy: Option<&'a dyn LazyEnvironmentVariables>,
}

/// A trait to lazily evaluate environment variables needed when building an
/// sdist.
pub trait LazyEnvironmentVariables {
    fn resolve(&self) -> LazyEnvVarsFuture<'_>;
}

type LazyEnvVarsFuture<'t> =
    Pin<Box<dyn Future<Output = Result<HashMap<String, String>, LazyEnvVarsError>> + 't>>;

/// The error a [`LazyEnvironmentVariables`] implementation returns.
pub type LazyEnvVarsError = Box<dyn Diagnostic + Send + Sync + 'static>;

/// Minimal config needed for installation planning.
/// Avoids expensive HTTP client and flat index network I/O
/// when nothing needs to be installed (no-op case).
struct UvInstallerPlannerConfig {
    tags: Tags,
    index_locations: IndexLocations,
    build_options: BuildOptions,
    /// Settings passed to the PEP 517 backend (kept clean of pixi internals).
    config_settings: ConfigSettings,
    /// Fingerprint-bearing settings used *only* as the build context's cache key,
    /// never handed to the backend. See [`pypi_cache_config_settings`] and
    /// [`CacheScopedBuildContext`].
    cache_config_settings: ConfigSettings,
    venv: PythonEnvironment,
}

/// Internal setup data for the uv installer
struct UvInstallerConfig {
    tags: Tags,
    index_locations: IndexLocations,
    build_options: BuildOptions,
    registry_client: Arc<RegistryClient>,
    flat_index: FlatIndex,
    /// Settings passed to the PEP 517 backend (kept clean of pixi internals).
    config_settings: ConfigSettings,
    /// Fingerprint-bearing settings used *only* as the build context's cache key,
    /// never handed to the backend. See [`pypi_cache_config_settings`] and
    /// [`CacheScopedBuildContext`].
    cache_config_settings: ConfigSettings,
    venv: PythonEnvironment,
    build_isolation: BuildIsolation,
    constraints: Constraints,
    index_strategy: IndexStrategy,
    dependency_metadata: DependencyMetadata,
    exclude_newer: ExcludeNewer,
    /// Verifies downloaded artifacts against the digests in the lock file.
    hash_strategy: HashStrategy,
    build_hash_strategy: HashStrategy,
}

/// High-level interface for PyPI environment updates that handles all
/// complexity internally This is full of lifetime, because internal uv
/// datastructs require it.
pub struct PyPIEnvironmentUpdater<'a> {
    config: PyPIUpdateConfig<'a>,
    build_config: PyPIBuildConfig<'a>,
    context_config: PyPIContextConfig<'a>,
    // Names that should never be marked as extraneous in PyPI planning
    ignored_extraneous: HashSet<PackageName>,
}

/// Struct holding (regular distributions, no-build-isolation distributions)
#[derive(Debug, Clone)]
pub struct SeparatedDistributions {
    pub regular_dists: Vec<(uv_distribution_types::Dist, InstallReason)>,
    pub no_build_isolation_dists: Vec<(uv_distribution_types::Dist, InstallReason)>,
}

impl<'a> PyPIEnvironmentUpdater<'a> {
    /// Create a new PyPI environment updater with the given configurations
    pub fn new(
        config: PyPIUpdateConfig<'a>,
        build_config: PyPIBuildConfig<'a>,
        context_config: PyPIContextConfig<'a>,
    ) -> Self {
        Self {
            config,
            build_config,
            context_config,
            ignored_extraneous: Default::default(),
        }
    }

    /// Configure package names that should never be treated as extraneous
    /// in the PyPI installation planning.
    #[allow(dead_code)]
    pub fn with_ignored_extraneous<I>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = PackageName>,
    {
        self.ignored_extraneous = names.into_iter().collect();
        self
    }

    /// Update PyPI packages in the environment, handling all setup, planning,
    /// and execution
    pub async fn update(
        &self,
        python_status: &PythonStatus,
        pixi_records: &[PixiRecord],
        pypi_records: &[InstallablePypiRecord],
    ) -> Result<(), PyPIUpdateError> {
        // Initialize UV flags from environment variables and pypi-options before any operations
        initialize_uv_flags(self.build_config.skip_wheel_filename_check);

        let python_info =
            match on_python_interpreter_change(python_status, self.config.prefix, pypi_records)
                .await
                .map_err(PyPIUpdateError::UninstallOutdated)?
            {
                ContinuePyPIPrefixUpdate::Continue(info) => info,
                ContinuePyPIPrefixUpdate::Skip => return Ok(()),
            };

        // Install and/or remove python packages
        await_in_progress(
            format!(
                "updating pypi packages in '{}'",
                self.config.environment_name.fancy_display()
            ),
            move |_| {
                let python_info = python_info;
                async move {
                    self.execute_update(pixi_records, pypi_records, python_info)
                        .await
                }
            },
        )
        .await
    }

    /// Execute the complete PyPI update workflow
    async fn execute_update(
        &self,
        pixi_records: &[PixiRecord],
        pypi_records: &[InstallablePypiRecord],
        python_info: &rattler::install::PythonInfo,
    ) -> Result<(), PyPIUpdateError> {
        // Cheap planning setup (no network I/O)
        let planner_config = self
            .setup_planner_config(pixi_records, pypi_records, &python_info.path)
            .await?;

        // Lock before any operations that read or modify site-packages
        let _lock = planner_config
            .venv
            .lock()
            .await
            .map_err(PyPIUpdateError::LockInstallationDirectory)?;

        // Convert the locked records into uv distributions once.
        // Both the install planner and the hash verification policy derive from them.
        let required_dists = RequiredDists::from_packages(
            pypi_records.iter(),
            self.config.lock_file_dir,
            &planner_config.index_locations,
        )
        .map_err(PyPIUpdateError::RequiredDistributions)?;
        let hash_strategy =
            LockedDistHashes::from_required_dists(&required_dists).into_verify_strategy();

        // Create installation plan
        let installation_plan = self
            .create_installation_plan(&required_dists, &hash_strategy, &planner_config)
            .await?;

        // Early exit if nothing to do — skip expensive network setup
        if installation_plan.is_noop() {
            tracing::info!("Nothing to do");
            return Ok(());
        }

        // Expensive setup only when there is real work
        let setup = self
            .upgrade_to_full_config(planner_config, hash_strategy)
            .await?;

        // Execute the installation plan
        self.execute_installation_plan(&installation_plan, &setup)
            .await
    }

    /// Cheap planning setup — no network I/O.
    async fn setup_planner_config(
        &self,
        pixi_records: &[PixiRecord],
        pypi_records: &[InstallablePypiRecord],
        python_interpreter_path: &Path,
    ) -> Result<UvInstallerPlannerConfig, PyPIUpdateError> {
        let python_record = pixi_records
            .iter()
            .find(|r| is_python_record(r))
            .cloned()
            .ok_or(PyPIUpdateError::NoPythonInterpreter)?;

        let tags = get_pypi_tags(self.config.platform, python_record.package_record())?;

        // Only activate pins present in the locked wheel records.
        let proxies = &self.context_config.uv_context.proxy_indexes;
        let mut locked = HashSet::new();
        if !proxies.is_empty() {
            locked.extend(
                pypi_records
                    .iter()
                    .filter_map(|record| record.index_url.as_ref())
                    .map(|url| url.as_str().trim_end_matches('/')),
            );
        }

        // Use the manifest for file prefixes, including pins from solve-group peers.
        let pins = self
            .build_config
            .pinned_indexes
            .iter()
            .filter(|index| locked.contains(index.url.as_str().trim_end_matches('/')))
            .map(|index| index.route());
        let index_locations = locked_indexes_to_index_locations(
            self.context_config.pypi_indexes,
            self.build_config.group_options,
            self.config.lock_file_dir,
            proxies,
            locked.iter().copied().map(|url| (url, None)).chain(pins),
        )?;

        // Warn once per plan; direct URLs and local dependencies do not need an index.
        if index_locations.proxy_routes().next().is_some()
            && pypi_records.iter().any(|record| {
                record.index_url.is_none()
                    && matches!(&record.location, UrlOrPath::Url(url) if !utils::is_direct_url(url.scheme()))
            })
        {
            tracing::warn!(
                "locked registry packages without index information will be downloaded directly without a PyPI proxy; run `pixi lock` to update the lock file"
            );
        }

        let build_options =
            pypi_options_to_build_options(self.build_config.no_build, self.build_config.no_binary)?;

        // The backend gets clean settings; the conda-environment fingerprint is
        // applied only to the build cache key via `CacheScopedBuildContext`, so
        // strict backends like meson-python aren't broken (#6271) while wheels
        // stay scoped per environment (#6226).
        let config_settings = ConfigSettings::default();
        let cache_config_settings = pypi_cache_config_settings(&config_settings, pixi_records);
        let deployment_target = macos_deployment_target(self.config.platform);
        let cache_config_settings = pypi_cache_config_settings_with_macos_deployment_target(
            &cache_config_settings,
            deployment_target.as_deref(),
        );

        // Setup the interpreter from the conda prefix
        let python_location = self.config.prefix.root().join(python_interpreter_path);
        let interpreter =
            Interpreter::query(&python_location, &self.context_config.uv_context.cache)?;

        tracing::debug!(
            "using python interpreter: {} from {}",
            interpreter.key(),
            interpreter.sys_prefix().display()
        );

        let venv = PythonEnvironment::from_interpreter(interpreter);

        Ok(UvInstallerPlannerConfig {
            tags,
            index_locations,
            build_options,
            config_settings,
            cache_config_settings,
            venv,
        })
    }

    /// Expensive setup — builds HTTP client, fetches flat indexes.
    /// Only called when the installation plan has real work to do.
    async fn upgrade_to_full_config(
        &self,
        planner_config: UvInstallerPlannerConfig,
        hash_strategy: HashStrategy,
    ) -> Result<UvInstallerConfig, PyPIUpdateError> {
        let index_strategy = to_index_strategy(self.build_config.index_strategy);

        let allow_insecure_hosts = configure_insecure_hosts_for_tls_bypass(
            self.context_config.uv_context.allow_insecure_host.clone(),
            self.context_config.uv_context.tls_no_verify,
            &planner_config.index_locations,
        );

        let registry_client = self.context_config.uv_context.build_registry_client(
            allow_insecure_hosts,
            &planner_config.index_locations,
            index_strategy,
            None,
            self.context_config.uv_context.connectivity,
        )?;

        // Resolve the flat indexes from `--find-links`.
        // The flat index only feeds the build dispatch, which resolves build dependencies.
        // Those are not locked, so they are deliberately not checked against locked digests.
        let flat_index = FlatIndex::load(
            &registry_client,
            &self.context_config.uv_context.cache,
            &planner_config.index_locations,
        )
        .await?;

        let build_isolation = self.build_config.no_build_isolation.clone().try_into()?;

        let exclude_newer = self.build_config.exclude_newer;

        Ok(UvInstallerConfig {
            tags: planner_config.tags,
            index_locations: planner_config.index_locations,
            build_options: planner_config.build_options,
            registry_client,
            flat_index,
            config_settings: planner_config.config_settings,
            cache_config_settings: planner_config.cache_config_settings,
            venv: planner_config.venv,
            build_isolation,
            constraints: Constraints::default(),
            index_strategy,
            dependency_metadata: DependencyMetadata::default(),
            exclude_newer: to_exclude_newer(exclude_newer),
            hash_strategy,
            build_hash_strategy: HashStrategy::default(),
        })
    }

    /// Create the installation plan by analyzing current state vs requirements
    async fn create_installation_plan(
        &self,
        required_dists: &RequiredDists,
        hash_strategy: &HashStrategy,
        planner_config: &UvInstallerPlannerConfig,
    ) -> Result<PyPIInstallationPlan, PyPIUpdateError> {
        // Find out what packages are already installed
        let site_packages = SitePackages::from_environment(&planner_config.venv)
            .expect("could not create site-packages");

        tracing::debug!(
            "Constructed site-packages with {} packages",
            site_packages.iter().count(),
        );

        let extra_build_requires = ExtraBuildRequires::default();
        let package_settings = PackageConfigSettings::default();
        let extra_build_variables = ExtraBuildVariables::default();

        // The cache lookup must use the fingerprinted settings, the same ones the
        // build dispatch exposes via `CacheScopedBuildContext`, or the
        // per-environment shard a wheel is built into would never be found again.
        let cache_config_settings = &planner_config.cache_config_settings;

        // This is used to find wheels that are available from the registry.
        // The hash strategy makes the index skip cached wheels that do not satisfy the lock.
        let registry_index = RegistryWheelIndex::new(
            &self.context_config.uv_context.cache,
            &planner_config.tags,
            &planner_config.index_locations,
            hash_strategy,
            cache_config_settings,
            &package_settings,
            &extra_build_requires,
            &extra_build_variables,
        );
        // These were added in 0.8.2, we might want to support these
        // if people ask for them
        let built_wheel_index = BuiltWheelIndex::new(
            &self.context_config.uv_context.cache,
            &planner_config.tags,
            hash_strategy,
            cache_config_settings,
            &package_settings,
            &extra_build_requires,
            &extra_build_variables,
        );

        // Partition into those that should be linked from the cache (`cached`), those
        // that need to be downloaded (`remote`)
        let installation_plan = InstallPlanner::new(
            self.context_config.uv_context.cache.clone(),
            self.config.lock_file_dir,
        )
        .with_ignored_extraneous(self.ignored_extraneous.clone())
        .plan(
            &site_packages,
            CachedWheels::new(registry_index, built_wheel_index, hash_strategy),
            required_dists,
            &planner_config.build_options,
        )
        .map_err(|err| PyPIUpdateError::InstallationPlan(Box::new(err)))?;

        // Show totals
        let total_to_install = installation_plan.cached.len() + installation_plan.remote.len();
        let total_required = required_dists.len();
        tracing::debug!(
            "{} of {} required packages are considered installed and up-to-date",
            total_required - total_to_install,
            total_required
        );

        Ok(installation_plan)
    }

    /// Separates distributions into those that require build isolation and
    /// those that don't
    fn separate_distributions_by_build_isolation(
        &self,
        dists: &[(uv_distribution_types::Dist, InstallReason)],
    ) -> SeparatedDistributions {
        let dists = dists.to_owned();
        match self.build_config.no_build_isolation {
            NoBuildIsolation::All => SeparatedDistributions {
                regular_dists: Vec::new(),
                no_build_isolation_dists: dists,
            },
            NoBuildIsolation::Packages(no_build_isolation_packages) => {
                let mut dist_map = dists
                    .into_iter()
                    .map(|(dist, reason)| (dist.name().to_string(), (dist, reason)))
                    .collect::<HashMap<_, _>>();
                let mut no_build_isolation_dists = Vec::new();
                for no_build_isolation in no_build_isolation_packages {
                    if let Some(dist) = dist_map.remove(&no_build_isolation.to_string()) {
                        no_build_isolation_dists.push(dist.clone());
                    }
                }

                let regular_dists = dist_map.into_values().collect();

                SeparatedDistributions {
                    regular_dists,
                    no_build_isolation_dists,
                }
            }
        }
    }

    /// Execute the installation plan - this is the main installation logic
    async fn execute_installation_plan(
        &self,
        installation_plan: &PyPIInstallationPlan,
        setup: &UvInstallerConfig,
    ) -> Result<(), PyPIUpdateError> {
        let start = std::time::Instant::now();
        let PyPIInstallationPlan {
            cached,
            remote,
            reinstalls,
            extraneous,
            duplicates,
        } = installation_plan;

        // Defensive guard — caller should have checked is_noop() already.
        if installation_plan.is_noop() {
            tracing::info!(
                "{}",
                format!("Nothing to do - finished in {}", elapsed(start.elapsed()))
            );
            return Ok(());
        }

        // Log installation details for debugging
        self.log_installation_details(cached, remote, reinstalls, extraneous, duplicates);

        // Separate distributions by build isolation requirements
        let SeparatedDistributions {
            regular_dists,
            no_build_isolation_dists,
        } = self.separate_distributions_by_build_isolation(remote);

        self.remove_duplicate_metadata(duplicates)
            .map_err(PyPIUpdateError::RemoveDuplicateMetadata)?;
        self.remove_packages(setup, extraneous, reinstalls).await?;

        // Install regular PyPI packages (with build isolation) as a batch
        let regular_dists = if regular_dists.is_empty() {
            Vec::new()
        } else {
            self.prepare_remote_distributions(&regular_dists, setup)
                .await?
        };

        // Install the resolved distributions
        let cached_dists = cached.iter().map(|(d, _)| d.clone());
        let dists_build_isolation = regular_dists
            .into_iter()
            .chain(cached_dists)
            .collect::<Vec<_>>();

        self.check_and_warn_about_conflicts(&dists_build_isolation, reinstalls, setup)
            .await?;

        self.install_distributions(dists_build_isolation, setup)
            .await?;

        // Install no-build-isolation PyPI packages one by one
        let mut prepared_no_build_isolation_dists =
            Vec::with_capacity(no_build_isolation_dists.len());
        for no_build_isolation_dist in no_build_isolation_dists {
            let no_build_isolation_dist = self
                .prepare_remote_distributions(&Vec::from([no_build_isolation_dist]), setup)
                .await?;

            prepared_no_build_isolation_dists.extend(no_build_isolation_dist.clone());

            self.install_distributions(no_build_isolation_dist, setup)
                .await?;
        }
        self.check_and_warn_about_conflicts(&prepared_no_build_isolation_dists, reinstalls, setup)
            .await?;

        tracing::info!("{}", format!("finished in {}", elapsed(start.elapsed())));

        Ok(())
    }

    /// Log any interesting installation details.
    fn log_installation_details(
        &self,
        cached: &[(CachedDist, InstallReason)],
        remote: &[(Dist, InstallReason)],
        reinstalls: &[(InstalledDist, NeedReinstall)],
        extraneous: &[InstalledDist],
        duplicates: &[InstalledDist],
    ) {
        // Installation and re-installation have needed a lot of debugging in the past
        // That's why we do a bit more extensive logging here
        let mut install_cached = vec![];
        let mut install_stale = vec![];
        let mut install_missing = vec![];

        // Filter out the re-installs, mostly these are less interesting than the actual
        // re-install reasons do show the installs
        for (dist, reason) in cached.iter() {
            match reason {
                InstallReason::InstallStaleCached => install_stale.push(dist.name().to_string()),
                InstallReason::InstallMissing => install_missing.push(dist.name().to_string()),
                InstallReason::InstallCached => install_cached.push(dist.name().to_string()),
                _ => {}
            }
        }

        fn name_and_version(dist: &Dist) -> String {
            format!(
                "{} {}",
                dist.name(),
                dist.version().map(|v| v.to_string()).unwrap_or_default()
            )
        }

        for (dist, reason) in remote.iter() {
            match reason {
                InstallReason::InstallStaleCached => install_stale.push(name_and_version(dist)),
                InstallReason::InstallMissing => install_missing.push(name_and_version(dist)),
                InstallReason::InstallCached => install_cached.push(name_and_version(dist)),
                _ => {}
            }
        }

        if !install_missing.is_empty() {
            tracing::info!(
                "*installing* from remote because no version is cached: {}",
                install_missing.iter().join(", ")
            );
        }
        if !install_stale.is_empty() {
            tracing::info!(
                "*installing* from remote because cached version is stale: {}",
                install_stale.iter().join(", ")
            );
        }
        if !install_cached.is_empty() {
            tracing::info!(
                "*installing* cached version because cache is up-to-date: {}",
                install_cached.iter().join(", ")
            );
        }

        if !reinstalls.is_empty() {
            tracing::info!(
                "*re-installing* following packages: {}",
                reinstalls
                    .iter()
                    .map(|(d, _)| format!("{} {}", d.name(), d.version()))
                    .join(", ")
            );
            // List all re-install reasons
            for (dist, reason) in reinstalls {
                // Only log the re-install reason if it is not an installer mismatch
                if !matches!(reason, NeedReinstall::InstallerMismatch { .. }) {
                    tracing::debug!(
                        "re-installing '{}' because: '{}'",
                        console::style(dist.name()).blue(),
                        reason
                    );
                }
            }
        }

        if !extraneous.is_empty() {
            // List all packages that will be removed
            tracing::debug!(
                "*removing* following packages: {}",
                extraneous
                    .iter()
                    .map(|d| format!("{} {}", d.name(), d.version()))
                    .join(", ")
            );
        }

        if !duplicates.is_empty() {
            // List all packages that will be removed
            tracing::debug!(
                "*removing .dist-info* following duplicate packages: {}",
                duplicates
                    .iter()
                    .map(|d| format!("{} {}", d.name(), d.version()))
                    .join(", ")
            );
        }
    }

    /// This method prepares any remote distributions i.e. download and
    /// potentially build them
    async fn prepare_remote_distributions(
        &self,
        remote: &[(Dist, InstallReason)],
        setup: &UvInstallerConfig,
    ) -> Result<Vec<CachedDist>, PyPIUpdateError> {
        let start = std::time::Instant::now();

        let options = UvReporterOptions::new()
            .with_length(remote.len() as u64)
            .with_starting_tasks(remote.iter().map(|(d, _)| format!("{}", d.name())))
            .with_top_level_message("Preparing distributions");

        let mut env_vars = if let Some(lazy_vars) = &self.context_config.environment_variables_lazy
        {
            lazy_vars
                .resolve()
                .await
                .map_err(PyPIUpdateError::EnvironmentVariables)?
        } else {
            HashMap::new()
        };

        // Ensure macOS sdists are built for pixi's resolved target, not the
        // host OS version. Preserve explicit config.
        if !env_vars.contains_key("MACOSX_DEPLOYMENT_TARGET")
            && let Some(target) = macos_deployment_target(self.config.platform)
        {
            env_vars.insert("MACOSX_DEPLOYMENT_TARGET".to_string(), target);
        }
        // Wrap the dispatch so the conda-environment fingerprint scopes the build
        // cache key without reaching the PEP 517 backend (see
        // `CacheScopedBuildContext`).
        let build_dispatch = CacheScopedBuildContext::new(
            self.create_build_dispatch(setup, &env_vars),
            setup.cache_config_settings.clone(),
        );

        let distribution_database = DistributionDatabase::new(
            setup.registry_client.as_ref(),
            &build_dispatch,
            self.context_config
                .uv_context
                .concurrency
                .downloads_semaphore
                .clone(),
        );

        // uv caches the proxy's own credentials when building the registry client.
        for url in setup
            .index_locations
            .indexes()
            .map(|index| index.url())
            .filter(|url| setup.index_locations.proxy_route_for(url).is_none())
        {
            match setup
                .registry_client
                .credentials_cache()
                .store_credentials_from_url(url.url())
            {
                Ok(success) => {
                    tracing::debug!("Stored credentials for {}: {}", url, success);
                }
                Err(err) => {
                    tracing::warn!("Failed to store credentials for {}: {}", url, err);
                }
            }
        }

        let preparer = Preparer::new(
            &self.context_config.uv_context.cache,
            &setup.tags,
            &setup.hash_strategy,
            &setup.build_options,
            distribution_database,
        )
        .with_reporter(UvReporter::new_arc(options));

        let resolution = Resolution::default();
        let remote_dists = preparer
            .prepare(
                remote.iter().map(|(d, _)| Arc::new(d.clone())).collect(),
                &self.context_config.uv_context.in_flight,
                &resolution,
            )
            .await
            .map_err(|err| PyPIUpdateError::PrepareDistributions(Box::new(err)))?;

        let s = if remote_dists.len() == 1 { "" } else { "s" };
        tracing::info!(
            "{}",
            format!(
                "Prepared {} in {}",
                format!("{} package{}", remote_dists.len(), s),
                elapsed(start.elapsed())
            )
        );

        Ok(remote_dists)
    }

    fn create_build_dispatch<'setup>(
        &'setup self,
        setup: &'setup UvInstallerConfig,
        env_vars: &HashMap<String, String>,
    ) -> BuildDispatch<'setup>
    where
        'a: 'setup,
    {
        BuildDispatch::new(
            &setup.registry_client,
            &self.context_config.uv_context.cache,
            &setup.constraints,
            setup.venv.interpreter(),
            &setup.index_locations,
            &setup.flat_index,
            &setup.dependency_metadata,
            self.context_config
                .uv_context
                .shared_state
                .fork()
                .into_inner(),
            setup.index_strategy,
            &setup.config_settings,
            &self.context_config.uv_context.package_config_settings,
            setup.build_isolation.to_uv(&setup.venv),
            &self.context_config.uv_context.extra_build_requires,
            &self.context_config.uv_context.extra_build_variables,
            self.build_config.link_mode.unwrap_or_default(),
            &setup.build_options,
            // Build dependencies are resolved on the fly and have no locked digest.
            // They are not subject to the lock file hash strategy.
            &setup.build_hash_strategy,
            setup.exclude_newer.clone(),
            self.context_config.uv_context.no_sources.clone(),
            uv_types::SourceTreeEditablePolicy::default(),
            self.context_config.uv_context.workspace_cache.clone(),
            self.context_config.uv_context.concurrency.clone(),
            self.context_config.uv_context.preview,
        )
        // Important: this passes any CONDA activation to the uv build process
        .with_build_extra_env_vars(env_vars)
    }

    /// Remove metadata for duplicate packages
    fn remove_duplicate_metadata(&self, duplicates: &[InstalledDist]) -> std::io::Result<()> {
        for duplicate in duplicates {
            tracing::debug!(
                "Removing metadata for duplicate package: {}",
                duplicate.name()
            );
            fs_err::remove_dir_all(duplicate.install_path())?;
        }
        Ok(())
    }

    /// Remove packages that are extraneous or need reinstallation
    /// removes both packages that are unused (extraneous) and those that need
    /// reinstallation (reinstalls)
    async fn remove_packages(
        &self,
        setup: &UvInstallerConfig,
        extraneous: &[InstalledDist],
        reinstalls: &[(InstalledDist, NeedReinstall)],
    ) -> Result<(), PyPIUpdateError> {
        if extraneous.is_empty() && reinstalls.is_empty() {
            return Ok(());
        }
        let start = std::time::Instant::now();
        let layout = setup.venv.interpreter().layout();
        for dist_info in extraneous.iter().chain(reinstalls.iter().map(|(d, _)| d)) {
            let summary = match uv_installer::uninstall(dist_info, &layout).await {
                Ok(sum) => sum,
                // Get error types from uv_installer
                Err(UninstallError::Uninstall(e))
                    if matches!(e, uv_install_wheel::Error::MissingRecord(_))
                        || matches!(e, uv_install_wheel::Error::MissingTopLevel(_)) =>
                {
                    // If the uninstallation failed, remove the directory manually and continue
                    tracing::debug!("Uninstall failed for {:?} with error: {}", dist_info, e);

                    // Sanity check to avoid calling remove all on a bad path.
                    if dist_info
                        .install_path()
                        .iter()
                        .any(|segment| Path::new(segment) == Path::new("site-packages"))
                    {
                        tokio::fs::remove_dir_all(dist_info.install_path())
                            .await
                            .map_err(PyPIUpdateError::RemoveDistribution)?;
                    }

                    continue;
                }
                Err(err) => {
                    return Err(PyPIUpdateError::Uninstall(err));
                }
            };
            tracing::debug!(
                "Uninstalled {} ({} file{}, {} director{})",
                dist_info.name(),
                summary.file_count,
                if summary.file_count == 1 { "" } else { "s" },
                summary.dir_count,
                if summary.dir_count == 1 { "y" } else { "ies" },
            );
        }

        let s = if extraneous.len() + reinstalls.len() == 1 {
            ""
        } else {
            "s"
        };
        tracing::debug!(
            "{}",
            format!(
                "Uninstalled {} in {}",
                format!("{} package{}", extraneous.len() + reinstalls.len(), s),
                elapsed(start.elapsed())
            )
        );

        Ok(())
    }

    /// Check and warn about conflicts between PyPI and Conda packages.
    /// clobbering may occur, so that a PyPI package will overwrite a conda
    /// package this method will notify the user about any potential
    /// conflicts.
    async fn check_and_warn_about_conflicts(
        &self,
        all_dists: &[CachedDist],
        reinstalls: &[(InstalledDist, NeedReinstall)],
        setup: &UvInstallerConfig,
    ) -> Result<(), PyPIUpdateError> {
        // Determine the currently installed conda packages.
        let installed_packages = self
            .config
            .prefix
            .find_installed_packages()
            .map_err(|err| {
                PyPIUpdateError::InstalledPackages(self.config.prefix.root().to_path_buf(), err)
            })?;

        let pypi_conda_clobber = PypiCondaClobberRegistry::with_conda_packages(&installed_packages);

        // Figure what wheels needed to be re-installed because of an installer mismatch
        // we want to handle these somewhat differently and warn the user about them
        let mut installer_mismatch = reinstalls
            .iter()
            .filter_map(|(d, reason)| {
                if matches!(reason, NeedReinstall::InstallerMismatch { .. }) {
                    Some(d.name().to_string())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        // Verify if pypi wheels will override existing conda packages and warn if they
        // are
        if let Some(clobber_report) =
            pypi_conda_clobber.clobber_on_installation(all_dists.to_vec(), &setup.venv)
        {
            tracing::warn!("{clobber_report}");

            // because we are removing conda packages
            // we filter the ones we already warn
            if !installer_mismatch.is_empty() {
                installer_mismatch.retain(|name| {
                    !clobber_report
                        .keys()
                        .any(|(_, conda_package)| conda_package == name)
                });
            }
        }

        if !installer_mismatch.is_empty() {
            // Notify the user if there are any packages that were re-installed because they
            // were installed by a different installer.
            let packages = installer_mismatch
                .iter()
                .map(|name| name.to_string())
                .join(", ");
            // BREAK(0.20.1): change this into a warning in a future release
            tracing::info!(
                "These pypi-packages were re-installed because they were previously installed by a different installer but are currently managed by pixi: {packages}"
            )
        }

        Ok(())
    }

    /// Actually install the distributions.
    async fn install_distributions(
        &self,
        all_dists: Vec<CachedDist>,
        setup: &UvInstallerConfig,
    ) -> Result<(), PyPIUpdateError> {
        if all_dists.is_empty() {
            return Ok(());
        }

        let options = UvReporterOptions::new()
            .with_length(all_dists.len() as u64)
            .with_starting_tasks(all_dists.iter().map(|d| format!("{}", d.name())))
            .with_top_level_message("Installing distributions");

        let start = std::time::Instant::now();

        Box::pin(
            uv_installer::Installer::new(&setup.venv, uv_preview::Preview::default())
                .with_link_mode(self.build_config.link_mode.unwrap_or_default())
                .with_installer_name(Some(consts::PIXI_UV_INSTALLER.to_string()))
                .with_reporter(UvReporter::new_arc(options))
                .install(all_dists.clone()),
        )
        .await
        .expect("should be able to install all distributions");

        let s = if all_dists.len() == 1 { "" } else { "s" };
        tracing::info!(
            "{}",
            format!(
                "Installed {} in {}",
                format!("{} package{}", all_dists.len(), s),
                elapsed(start.elapsed())
            )
        );

        Ok(())
    }
}

/// Initialize UV flags from environment variables and pypi-options.
///
/// This function reads UV-related environment variables and pypi-options
/// to initialize the global uv_flags state. Environment variables take
/// precedence over pypi-options.
/// It's safe to call multiple times as the global flag can only be initialized once.
pub fn initialize_uv_flags(skip_wheel_filename_check_option: Option<bool>) {
    let mut flags = uv_flags::EnvironmentFlags::empty();

    // Determine if we should skip wheel filename check
    // Environment variable takes precedence over pypi-option
    let should_skip = if let Ok(env_value) = std::env::var("UV_SKIP_WHEEL_FILENAME_CHECK") {
        // Environment variable is set - use it (takes precedence)
        matches!(
            env_value.to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    } else {
        // No environment variable - use pypi-option if set, otherwise false
        skip_wheel_filename_check_option.unwrap_or(false)
    };

    if should_skip {
        flags.insert(uv_flags::EnvironmentFlags::SKIP_WHEEL_FILENAME_CHECK);
    }

    // Initialize the global flags (ignore error if already initialized)
    let _ = uv_flags::init(flags);
}

#[cfg(test)]
mod tests {
    use miette::Diagnostic;
    use pixi_utils::prefix::PrefixError;

    use super::PyPIUpdateError;

    #[test]
    fn installed_packages_error_keeps_the_prefix_help() {
        let err = PyPIUpdateError::InstalledPackages("/prefix".into(), PrefixError::JoinError);
        let help = err
            .diagnostic_source()
            .and_then(|source| source.help())
            .map(|help| help.to_string());
        assert!(help.is_some_and(|help| help.contains("pixi clean")));
    }
}
