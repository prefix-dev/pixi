use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    hash::{Hash, Hasher},
    sync::{Arc, Once},
};

use indexmap::IndexMap;
use itertools::Either;
use pixi_consts::consts;
use pixi_manifest::{
    self as manifest, EnvironmentName, Feature, FeatureName, FeaturesExt, HasFeaturesIter,
    HasWorkspaceManifest, PixiPlatform, PixiPlatformName, Task, TaskName, WorkspaceManifest,
};
use rattler_conda_types::{ChannelConfig, GenericVirtualPackage, Subdir};
use rattler_lock::LockFile;

use super::errors::SkippedPlatform;
use crate::lock_file::virtual_packages::{
    UnknownNames, UnmetVirtualPackages, compute_required_virtual_package_specs,
    validate_system_meets_environment_requirements,
};

use super::{
    SolveGroup,
    errors::{UnknownTask, UnsupportedPlatformError},
};
use crate::{Workspace, host::HostDetection, workspace::HasWorkspaceRef};
use pixi_manifest::platform::VirtualPackageRecords;

/// Describes a single environment from a project manifest. This is used to
/// describe environments that can be installed and activated.
///
/// This struct is a higher level representation of a [`manifest::Environment`].
/// The `manifest::Environment` describes the data stored in the manifest file,
/// while this struct provides methods to easily interact with an environment
/// without having to deal with the structure of the project model.
///
/// This type does not provide manipulation methods. To modify the data model
/// you should directly interact with the manifest instead.
///
/// The lifetime `'p` refers to the lifetime of the project that this
/// environment belongs to.
#[derive(Clone)]
pub struct Environment<'p> {
    /// The project this environment belongs to.
    pub(super) workspace: &'p Workspace,

    /// The environment that this environment is based on.
    pub(super) environment: &'p manifest::Environment,
}

/// Whether declarations or only locked requirements fit the host.
#[derive(Debug)]
pub enum PlatformSelection<'p> {
    Declared {
        platform: &'p PixiPlatform,
        skipped: Vec<SkippedPlatform>,
    },
    LockedOnly {
        platform: &'p PixiPlatform,
        skipped: Vec<SkippedPlatform>,
    },
}

impl<'p> PlatformSelection<'p> {
    pub fn platform(&self) -> &'p PixiPlatform {
        match self {
            Self::Declared { platform, .. } | Self::LockedOnly { platform, .. } => platform,
        }
    }
}

impl Debug for Environment<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Environment")
            .field("project", &self.workspace.display_name())
            .field("environment", &self.environment.name)
            .finish()
    }
}

impl PartialEq for Environment<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.workspace, other.workspace)
            && std::ptr::eq(self.environment, other.environment)
    }
}

impl Eq for Environment<'_> {}

impl<'p> Environment<'p> {
    /// Return new instance of Environment
    pub(crate) fn new(project: &'p Workspace, environment: &'p manifest::Environment) -> Self {
        Self {
            workspace: project,
            environment,
        }
    }

    /// Returns true if this environment is the default environment.
    pub fn is_default(&self) -> bool {
        self.environment.name == EnvironmentName::Default
    }

    /// Returns true if the environment has no_default_feature set to true
    pub fn no_default_feature(&self) -> bool {
        self.environment.no_default_feature
    }

    /// Returns the name of this environment.
    pub fn name(&self) -> &'p EnvironmentName {
        &self.environment.name
    }

    /// A shared snapshot of host capabilities that remains valid across refreshes.
    pub fn host(&self) -> Arc<HostDetection> {
        self.workspace
            .environment_hosts()
            .get(self.name())
            .and_then(|host| host.get())
            .unwrap_or_else(|| self.workspace.host.clone())
    }

    /// Host values for reusing this prefix without rerunning its detectors.
    pub(crate) fn host_for_cached_run(&self) -> Arc<HostDetection> {
        let host = self.host();
        let Ok(Some(file)) = crate::environment::read_environment_file(&self.dir()) else {
            return host;
        };
        let cached = host.for_cached_run(
            &file.detector_virtual_packages,
            file.resolved_platform
                .iter()
                .flat_map(|platform| platform.virtual_packages())
                .map(|package| &package.name)
                .chain(
                    file.minimum_supported_platform
                        .iter()
                        .flat_map(|platform| {
                            platform.requirements().iter().chain(platform.constrains())
                        })
                        .filter_map(|spec| spec.name.as_exact()),
                ),
        );
        match cached {
            std::borrow::Cow::Borrowed(_) => host,
            std::borrow::Cow::Owned(host) => Arc::new(host),
        }
    }

    /// Returns the solve group to which this environment belongs, or `None` if
    /// no solve group was specified.
    pub fn solve_group(&self) -> Option<SolveGroup<'p>> {
        self.environment
            .solve_group
            .map(|solve_group_idx| SolveGroup {
                workspace: self.workspace,
                solve_group: &self.workspace.workspace.value.solve_groups[solve_group_idx],
            })
    }

    /// Returns the directory where this environment is stored.
    pub fn dir(&self) -> std::path::PathBuf {
        self.workspace
            .environments_dir()
            .join(self.environment.name.as_str())
    }

    /// What this environment's `conda-meta/pixi` marker file records
    pub fn installed_platforms(
        &self,
    ) -> (
        Option<crate::environment::PlatformData>,
        Option<crate::environment::RequiredPlatform>,
    ) {
        match crate::environment::read_environment_file(&self.dir()) {
            Ok(Some(file)) => (file.resolved_platform, file.minimum_supported_platform),
            _ => (None, None),
        }
    }

    /// The name of the workspace platform this environment was last installed
    /// for, provided its recorded name and definition are still declared.
    /// Legacy markers without a name must match exactly one declaration.
    pub fn installed_resolved_platform_name(&self) -> Option<PixiPlatformName> {
        self.installed_resolved_platform()
            .map(|platform| platform.name().clone())
    }

    /// The declared platform [`Self::installed_resolved_platform_name`] refers
    /// to, returned by reference to avoid a second name-based lookup.
    pub fn installed_resolved_platform(&self) -> Option<&'p PixiPlatform> {
        let (resolved, _) = self.installed_platforms();
        let resolved = resolved?;
        let mut matches = self
            .workspace_manifest()
            .workspace
            .platforms
            .iter()
            .filter(|platform| {
                let records = match platform.records() {
                    VirtualPackageRecords::Manifest(records)
                    | VirtualPackageRecords::Detected(records) => records,
                };
                resolved
                    .name
                    .as_ref()
                    .is_none_or(|name| platform.name() == name)
                    && platform.subdir() == resolved.subdir()
                    && virtual_packages_match(records, resolved.virtual_packages())
            });
        let platform = matches.next()?;
        matches.next().is_none().then_some(platform)
    }

    /// We store a hash of the lock file and all activation env variables in a
    /// file in the cache. The current name is
    /// `activation_environment-name.json`.
    pub fn activation_cache_name(&self) -> String {
        format!("activation_{}.json", self.name())
    }

    /// Returns the activation cache file path.
    pub fn activation_cache_file_path(&self) -> std::path::PathBuf {
        self.workspace
            .activation_env_cache_folder()
            .join(self.activation_cache_name())
    }

    /// Preselects a platform from built-in declarations without a lock file.
    pub fn best_declared_platform(&self) -> Option<&'p PixiPlatform> {
        self.select_platform(&self.host(), None)
            .ok()
            .map(|selection| selection.platform())
    }

    /// Tries declaration matches first, then remaining runnable platforms.
    pub fn select_platform(
        &self,
        host: &HostDetection,
        lock_file: Option<&LockFile>,
    ) -> Result<PlatformSelection<'p>, Box<UnsupportedPlatformError>> {
        let workspace = &self.workspace_manifest().workspace;
        let env_platforms = self.platforms();
        let capabilities = host.capabilities();
        let declared = workspace
            .possible_pixi_platforms(host.subdir(), &capabilities)
            .into_iter()
            .filter(|platform| env_platforms.contains(platform.name()))
            .collect::<Vec<_>>();
        let lock_file = lock_file.filter(|lock_file| {
            !pixi_manifest::platform::host::platform_override_is_foreign()
                && lock_file.environment(self.name().as_str()).is_some()
        });
        let Some(lock_file) = lock_file else {
            return declared
                .first()
                .map(|platform| PlatformSelection::Declared {
                    platform,
                    skipped: Vec::new(),
                })
                .ok_or_else(|| Box::new(self.unsupported_platform_error_with_host(host)));
        };
        let subdirs = pixi_manifest::platform::candidate_subdirs(host.subdir());
        let remaining = subdirs.iter().flat_map(|subdir| {
            workspace.platforms.iter().filter(|platform| {
                platform.subdir() == *subdir
                    && env_platforms.contains(platform.name())
                    && !declared
                        .iter()
                        .any(|candidate| candidate.name() == platform.name())
            })
        });
        let candidates = declared
            .iter()
            .copied()
            .map(|platform| (platform, true))
            .chain(remaining.map(|platform| (platform, false)));
        let mut skipped = Vec::new();
        for (platform, matches_declaration) in candidates {
            if super::virtual_packages::environment_has_dependencies_for_platform(self, platform)
                && !crate::lock_file::resolve_lock_platform_for(lock_file, platform).is_some_and(
                    |p| {
                        lock_file
                            .environment(self.name().as_str())
                            .is_some_and(|environment| environment.packages(p).is_some())
                    },
                )
            {
                skipped.push(SkippedPlatform {
                    platform: platform.name().clone(),
                    reason: "the lock file has no entry for this platform".to_string(),
                });
                continue;
            }
            if let Err(error) = validate_system_meets_environment_requirements(
                lock_file,
                platform,
                self.name(),
                host,
                UnknownNames::Absent,
            ) {
                if matches_declaration {
                    tracing::info!(
                        "skipping platform '{}' for environment '{}': {}",
                        platform.name(),
                        self.name(),
                        error,
                    );
                }
                skipped.push(SkippedPlatform {
                    platform: platform.name().clone(),
                    reason: error.to_string(),
                });
                continue;
            }
            return Ok(if matches_declaration {
                PlatformSelection::Declared { platform, skipped }
            } else {
                PlatformSelection::LockedOnly { platform, skipped }
            });
        }
        let mut error = self.unsupported_platform_error_with_host(host);
        if let Some(first) = skipped.first()
            && let Some(platform) = workspace.platform_by_name(&first.platform)
            && let Some(requirements) =
                compute_required_virtual_package_specs(lock_file, self.name(), &[platform])
                    .remove(&platform.subdir())
        {
            error.unmet_requirements = requirements.unmet(&capabilities);
        }
        error.skipped_platforms = skipped;
        Err(Box::new(error))
    }

    /// Explains which declared platforms cannot run on the host.
    pub fn unsupported_platform_error(&self) -> UnsupportedPlatformError {
        self.unsupported_platform_error_with_host(&self.host())
    }

    fn unsupported_platform_error_with_host(
        &self,
        host: &HostDetection,
    ) -> UnsupportedPlatformError {
        let current = host.subdir();
        let system_virtual_packages = host.capabilities();
        let env_platforms = self.platforms();
        let workspace = &self.workspace_manifest().workspace;
        let unsatisfied_requirements = UnmetVirtualPackages::partition(
            workspace.unsatisfied_platform_requirements(
                current,
                &system_virtual_packages,
                &env_platforms,
            ),
            |declared| {
                system_virtual_packages
                    .iter()
                    .any(|provided| provided.name == declared.name)
            },
        );
        let platform_diagnostics =
            workspace.platform_match_diagnostics(current, &system_virtual_packages, &env_platforms);
        UnsupportedPlatformError {
            environments_platforms: env_platforms.into_iter().collect(),
            environment: self.name().clone(),
            platform: current,
            unsatisfied_requirements,
            // Filled in by the caller that has a lock file to derive them from;
            // this diagnosis only knows the declared platforms.
            unmet_requirements: Default::default(),
            platform_diagnostics,
            skipped_platforms: Vec::new(),
        }
    }

    /// Emits a one-time warning if this environment requires platform emulation
    /// (e.g. Rosetta on Apple Silicon Macs).
    ///
    /// This should only be called when the environment is actually being
    /// installed or activated -- not during lock file solving, which is
    /// cross-platform and does not use emulation.
    pub fn emit_emulation_warning(&self, platform: &PixiPlatform) {
        if std::env::var(consts::PIXI_OVERRIDE_PLATFORM).is_ok() {
            return;
        }

        let current = self.host().subdir();
        let best = platform.subdir();
        if current == best {
            return;
        }

        static WARN_ONCE: Once = Once::new();

        if current.is_osx() && best == Subdir::Osx64 {
            WARN_ONCE.call_once(|| {
                let warn_folder = self.workspace.pixi_dir().join(consts::ONE_TIME_MESSAGES_DIR);
                let emulation_warn = warn_folder.join("macos-emulation-warn");
                if !emulation_warn.exists() {
                    tracing::warn!(
                        "osx-arm64 (Apple Silicon) is not supported by the current environment, falling back to osx-64 (emulated with Rosetta)"
                    );
                    fs_err::create_dir_all(warn_folder)
                        .and_then(|_| fs_err::File::create(emulation_warn))
                        .ok();
                }
            });
        } else if current.is_windows() && best == Subdir::Win64 {
            WARN_ONCE.call_once(|| {
                let warn_folder = self.workspace.pixi_dir().join(consts::ONE_TIME_MESSAGES_DIR);
                let emulation_warn = warn_folder.join("windows-emulation-warn");
                if !emulation_warn.exists() {
                    tracing::warn!(
                        "win-arm64 is not supported by the current environment, falling back to win-64 (emulation)"
                    );
                    fs_err::create_dir_all(warn_folder)
                        .and_then(|_| fs_err::File::create(emulation_warn))
                        .ok();
                }
            });
        } else if current == Subdir::Win64 && best == Subdir::Win32 {
            WARN_ONCE.call_once(|| {
                let warn_folder = self.workspace.pixi_dir().join(consts::ONE_TIME_MESSAGES_DIR);
                let emulation_warn = warn_folder.join("windows-32-emulation-warn");
                if !emulation_warn.exists() {
                    tracing::warn!(
                        "win-64 is not supported by the current environment, falling back to win-32 (emulation)"
                    );
                    fs_err::create_dir_all(warn_folder)
                        .and_then(|_| fs_err::File::create(emulation_warn))
                        .ok();
                }
            });
        }
    }

    /// Returns the tasks defined for this environment.
    ///
    /// Tasks are defined on a per-target per-feature per-environment basis.
    ///
    /// If a `platform` is specified but this environment doesn't support the
    /// specified platform, an [`UnsupportedPlatformError`] error is
    /// returned.
    pub fn tasks(
        &self,
        platform: Option<&PixiPlatform>,
    ) -> Result<IndexMap<&'p TaskName, &'p Task>, Box<UnsupportedPlatformError>> {
        self.validate_platform_support(platform)?;
        let result = self
            .features()
            .flat_map(|feature| feature.targets.resolve(platform))
            .rev() // Reverse to get the most specific targets last.
            .flat_map(|target| target.tasks.iter())
            .collect();
        Ok(result)
    }

    /// Tasks available for `platform`, excluding hidden tasks (prefixed with
    /// `_`). Empty when the environment doesn't support `platform`.
    pub fn visible_tasks(
        &self,
        platform: Option<&PixiPlatform>,
    ) -> impl Iterator<Item = (&'p TaskName, &'p Task)> {
        self.tasks(platform)
            .into_iter()
            .flatten()
            .filter(|(name, _)| !name.as_str().starts_with('_'))
    }

    /// Names of the tasks [`Self::visible_tasks`] returns.
    pub fn get_filtered_tasks(&self, platform: &PixiPlatform) -> HashSet<TaskName> {
        self.visible_tasks(Some(platform))
            .map(|(name, _)| name.clone())
            .collect()
    }
    /// Returns the task with the given `name` and for the specified `platform`
    /// or an `UnknownTask` which explains why the task was not available.
    pub fn task(
        &self,
        name: &TaskName,
        platform: Option<&PixiPlatform>,
    ) -> Result<&'p Task, UnknownTask<'_>> {
        match self.tasks(platform).map(|tasks| tasks.get(name).copied()) {
            Err(_) | Ok(None) => Err(UnknownTask {
                project: self.workspace,
                environment: self.name().clone(),
                platform: platform.map(|p| p.name().clone()),
                task_name: name.clone(),
            }),
            Ok(Some(task)) => Ok(task),
        }
    }

    /// Returns a map of all the features and their tasks for this environment.
    ///
    /// Resolves for the authoritative operational platform, or only the
    /// platform-independent targets when no platform was selected.
    pub fn feature_tasks(
        &self,
        platform: Option<&PixiPlatform>,
    ) -> HashMap<&'p FeatureName, HashMap<&'p TaskName, &'p Task>> {
        self.features()
            .map(|feature| {
                (
                    &feature.name,
                    feature
                        .targets
                        .resolve(platform)
                        .flat_map(|target| target.tasks.iter())
                        .collect::<HashMap<_, _>>(),
                )
            })
            .collect()
    }

    /// Returns the activation scripts that should be run when activating this
    /// environment.
    ///
    /// The activation scripts of all features are combined in the order they
    /// are defined for the environment.
    pub fn activation_scripts(&self, platform: Option<&PixiPlatform>) -> Vec<String> {
        self.features()
            .filter_map(|f| f.activation_scripts(platform))
            .flatten()
            .cloned()
            .collect()
    }

    /// Returns the environment variables that should be set when activating
    /// this environment.
    ///
    /// The environment variables of all features are combined in the order they
    /// are defined for the environment.
    pub fn activation_env(&self, platform: Option<&PixiPlatform>) -> IndexMap<String, String> {
        self.features()
            .map(|f| f.activation_env(platform))
            .fold(IndexMap::new(), |mut acc, env| {
                for (k, v) in env {
                    acc.entry(k).or_insert(v);
                }
                acc
            })
    }

    /// Validates that the given platform is supported by this environment.
    fn validate_platform_support(
        &self,
        platform: Option<&PixiPlatform>,
    ) -> Result<(), Box<UnsupportedPlatformError>> {
        if let Some(platform) = platform
            && !self.platforms().contains(platform.name())
            && !(platform.name() == &PixiPlatformName::from(self.host().subdir())
                && !super::virtual_packages::environment_has_dependencies(self))
        {
            return Err(Box::new(UnsupportedPlatformError {
                environments_platforms: self.platforms().into_iter().collect(),
                environment: self.name().clone(),
                platform: platform.subdir(),
                unsatisfied_requirements: Default::default(),
                unmet_requirements: Default::default(),
                platform_diagnostics: Vec::new(),
                skipped_platforms: Vec::new(),
            }));
        }

        Ok(())
    }

    /// Returns the channel configuration for this grouped environment
    pub fn channel_config(&self) -> ChannelConfig {
        self.workspace().channel_config()
    }
}

/// Whether two virtual-package lists hold the same entries, order-independent.
fn virtual_packages_match(a: &[GenericVirtualPackage], b: &[GenericVirtualPackage]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut a: Vec<&GenericVirtualPackage> = a.iter().collect();
    let mut b: Vec<&GenericVirtualPackage> = b.iter().collect();
    a.sort();
    b.sort();
    a == b
}

impl<'p> HasWorkspaceRef<'p> for Environment<'p> {
    fn workspace(&self) -> &'p Workspace {
        self.workspace
    }
}

impl<'p> HasWorkspaceManifest<'p> for Environment<'p> {
    fn workspace_manifest(&self) -> &'p WorkspaceManifest {
        self.workspace().workspace_manifest()
    }
}

impl<'p> HasFeaturesIter<'p> for Environment<'p> {
    /// Returns references to the features that make up this environment.
    fn features(&self) -> impl DoubleEndedIterator<Item = &'p Feature> + 'p {
        let manifest = self.workspace_manifest();
        let environment_features = self.environment.features.iter().map(|feature_name| {
            manifest
                .feature(feature_name)
                .expect("feature usage should have been validated upfront")
        });

        if self.environment.no_default_feature {
            Either::Right(environment_features)
        } else {
            Either::Left(environment_features.chain([self.workspace_manifest().default_feature()]))
        }
    }
}

impl Hash for Environment<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.environment.name.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, path::Path};

    use pixi_manifest::platform::host::host_subdir;

    use indexmap::indexmap;
    use insta::assert_snapshot;
    use itertools::Itertools;
    use pixi_manifest::CondaDependencies;
    use pixi_test_utils::uploaded_record;
    use rattler_conda_types::{NamedChannelOrUrl, PackageName};

    use super::*;

    #[test]
    fn test_default_channels() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = ["foo", "bar"]
        platforms = []
        "#,
        )
        .unwrap();

        let channels = manifest
            .default_environment()
            .channels()
            .into_iter()
            .map(|c| c.as_str())
            .collect_vec();
        assert_eq!(channels, vec!["foo", "bar"]);
    }

    #[test]
    fn test_default_platforms() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = []
        platforms = ["linux-64", "osx-64"]
        "#,
        )
        .unwrap();

        let channels = manifest.default_environment().platforms();
        assert_eq!(
            channels,
            HashSet::from_iter([
                pixi_manifest::PixiPlatformName::from(Subdir::Linux64),
                pixi_manifest::PixiPlatformName::from(Subdir::Osx64),
            ])
        );
    }

    /// Regression for aqlaboratory/openfold-3#283: a `[system-requirements]`
    /// feature whose platforms migrate to synthetic names (`linux-64-cuda-13-0`)
    /// and a sibling feature pinning the bare `linux-64` must still resolve to
    /// the shared subdir. Matching the two sets by name yields an empty set and
    /// a bogus "does not support 'linux-64'" error.
    #[test]
    fn test_mixed_system_requirements_and_plain_platform_features_share_subdir() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "repro"
        channels = []
        platforms = ["linux-64", "linux-aarch64"]

        [environments]
        cuda = { features = ["cuda", "extra"] }

        [feature.cuda]
        platforms = ["linux-64"]
        [feature.cuda.system-requirements]
        cuda = "13.0"

        [feature.extra]
        platforms = ["linux-64"]
        "#,
        )
        .unwrap();

        let env = manifest.environment("cuda").unwrap();

        // Resolve declared names to subdirs; both features restrict the
        // environment to linux-64, so that is the only subdir it must support.
        let subdirs: HashSet<Subdir> = env
            .platforms()
            .iter()
            .filter_map(|name| manifest.workspace.value.workspace.platform_by_name(name))
            .map(|platform| platform.subdir())
            .collect();

        assert_eq!(subdirs, HashSet::from_iter([Subdir::Linux64]));
    }

    /// Two features each declaring `[system-requirements]` on the same subdir
    /// must compose into a single `linux-64` platform carrying the union of
    /// their virtual packages (`__cuda` and `__glibc`), not collapse to an
    /// empty platform set.
    #[test]
    fn test_system_requirements_compose_across_features_on_same_subdir() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "repro"
        channels = []
        platforms = ["linux-64"]

        [environments]
        combo = { features = ["cudafeat", "libcfeat"] }

        [feature.cudafeat]
        platforms = ["linux-64"]
        [feature.cudafeat.system-requirements]
        cuda = "13.0"

        [feature.libcfeat]
        platforms = ["linux-64"]
        [feature.libcfeat.system-requirements]
        libc = "2.28"
        "#,
        )
        .unwrap();

        let env = manifest.environment("combo").unwrap();

        let linux64: Vec<_> = env
            .platforms()
            .iter()
            .filter_map(|name| manifest.workspace.value.workspace.platform_by_name(name))
            .filter(|platform| platform.subdir() == Subdir::Linux64)
            .collect();

        assert_eq!(
            linux64.len(),
            1,
            "expected one composed linux-64 platform, got {linux64:?}"
        );
        let manifest_records = linux64[0].manifest_virtual_package_records();
        let virtual_packages: HashSet<&str> = manifest_records
            .iter()
            .map(|package| package.name.as_normalized())
            .collect();
        assert!(
            virtual_packages.contains("__cuda") && virtual_packages.contains("__glibc"),
            "composed platform must carry both requirements, got {virtual_packages:?}"
        );
    }

    /// Regression for prefix-dev/pixi#6493: a workspace declaring both a bare
    /// subdir platform and a platform with custom virtual packages for the same subdir
    /// (`linux-64` plus `linux-64-cuda`) must not assign the cuda variant to
    /// an environment whose feature pins the bare `linux-64`. The bare-subdir
    /// shorthand in `PixiPlatform::matches_reference` otherwise drags every
    /// same-subdir variant into the environment, producing spurious cuda
    /// entries in the lock file for cpu-only environments.
    #[test]
    fn test_bare_subdir_feature_excludes_platform_with_custom_virtual_packages() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "repro"
        channels = []
        platforms = [
            "linux-64",
            { name = "linux-64-cuda", subdir = "linux-64", cuda = "12" },
        ]

        [environments]
        cpu = { features = ["cpu"] }
        cuda = { features = ["cuda"] }

        [feature.cpu]
        platforms = ["linux-64"]

        [feature.cuda]
        platforms = ["linux-64-cuda"]
        "#,
        )
        .unwrap();

        let cpu = manifest.environment("cpu").unwrap();
        assert_eq!(
            cpu.platforms(),
            HashSet::from_iter([pixi_manifest::PixiPlatformName::from(Subdir::Linux64)]),
            "cpu environment pinned to bare `linux-64` must not gain the cuda variant"
        );

        let cuda = manifest.environment("cuda").unwrap();
        assert_eq!(
            cuda.platforms(),
            HashSet::from_iter([
                pixi_manifest::PixiPlatformName::try_from("linux-64-cuda").unwrap()
            ]),
            "cuda environment must resolve to exactly the named variant"
        );
    }

    #[test]
    fn test_default_tasks() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = []
        platforms = ["linux-64"]

        [dependencies]
        foo = "*"

        [tasks]
        foo = "echo default"

        [target.linux-64.tasks]
        foo = "echo linux"
        "#,
        )
        .unwrap();

        let task = manifest
            .default_environment()
            .task(&"foo".into(), None)
            .unwrap()
            .as_single_command(&pixi_manifest::task::TaskRenderContext::default())
            .unwrap()
            .unwrap();

        assert_eq!(task, "echo default");

        let linux64 = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);
        let task_osx = manifest
            .default_environment()
            .task(&"foo".into(), Some(&linux64))
            .unwrap()
            .as_single_command(&pixi_manifest::task::TaskRenderContext {
                platform: Some(&linux64),
                ..pixi_manifest::task::TaskRenderContext::default()
            })
            .unwrap()
            .unwrap();

        assert_eq!(task_osx, "echo linux");

        let osx64 = pixi_manifest::PixiPlatform::from_subdir(Subdir::Osx64);
        assert!(manifest.default_environment().tasks(Some(&osx64)).is_err())
    }
    #[test]
    fn test_filtered_tasks() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = []
        platforms = ["linux-64", "osx-arm64", "osx-64", "win-64"]

        [tasks]
        foo = "echo foo"
        _bar = "echo bar"
        "#,
        )
        .unwrap();

        let task = {
            let environment = manifest.default_environment();
            environment.get_filtered_tasks(environment.best_declared_platform().unwrap())
        };

        assert_eq!(task.len(), 1);
        assert!(task.contains(&"foo".into()));
    }

    fn format_dependencies(dependencies: CondaDependencies) -> String {
        dependencies
            .into_specs()
            .map(|(name, spec)| format!("{} = {}", name.as_source(), spec.to_toml_value()))
            .join("\n")
    }

    #[test]
    fn test_dependencies() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = []
        platforms = ["linux-64", "osx-64"]

        [dependencies]
        foo = "*"

        [build-dependencies]
        foo = "<4.0"

        [target.osx-64.dependencies]
        foo = "<5.0"

        [feature.foo.dependencies]
        foo = ">=1.0"

        [feature.bar.dependencies]
        bar = ">=1.0"
        foo = "<2.0"

        [environments]
        foobar = ["foo", "bar"]
        "#,
        )
        .unwrap();

        let deps = manifest
            .environment("foobar")
            .unwrap()
            .combined_dependencies(None);
        assert_snapshot!(format_dependencies(deps));
    }

    #[test]
    fn test_activation() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
            [project]
            name = "foobar"
            channels = []
            platforms = ["linux-64", "osx-64"]

            [activation]
            scripts = ["default.bat"]

            [target.linux-64.activation]
            scripts = ["linux.bat"]

            [feature.foo.activation]
            scripts = ["foo.bat"]

            [environments]
            foo = ["foo"]
            "#,
        )
        .unwrap();

        let foo_env = manifest.environment("foo").unwrap();
        assert_eq!(
            foo_env.activation_scripts(None),
            vec!["foo.bat".to_string(), "default.bat".to_string()]
        );
        let linux64 = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);
        assert_eq!(
            foo_env.activation_scripts(Some(&linux64)),
            vec!["foo.bat".to_string(), "linux.bat".to_string()]
        );
    }

    #[test]
    fn test_activation_env() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
            [project]
            name = "foobar"
            channels = []
            platforms = ["linux-64", "osx-64"]

            [activation.env]
            DEFAULT_VAR = "1"

            [target.linux-64.activation.env]
            LINUX_VAR = "1"

            [feature.foo.activation.env]
            FOO_VAR = "1"

            [environments]
            foo = ["foo"]
            "#,
        )
        .unwrap();

        let default_env = manifest.default_environment();
        let foo_env = manifest.environment("foo").unwrap();
        assert_eq!(
            foo_env.activation_env(None),
            indexmap! {
                "FOO_VAR".to_string() => "1".to_string(),
                "DEFAULT_VAR".to_string() => "1".to_string(),
            }
        );
        let linux64 = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);
        assert_eq!(
            default_env.activation_env(Some(&linux64)),
            indexmap! {
                "LINUX_VAR".to_string() => "1".to_string(),
                "DEFAULT_VAR".to_string() => "1".to_string(),
            }
        );
    }

    #[test]
    fn test_activation_env_feature_precedence() {
        // First-listed feature should win when multiple features define the same key,
        // matching task resolution precedence (see issue #5926).
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
            [project]
            name = "foobar"
            channels = []
            platforms = ["linux-64"]

            [activation.env]
            SHARED_VAR = "default"

            [feature.test1.activation.env]
            SHARED_VAR = "test1"
            TEST1_VAR = "1"

            [feature.test2.activation.env]
            SHARED_VAR = "test2"
            TEST2_VAR = "2"

            [environments]
            myenv = ["test1", "test2"]
            "#,
        )
        .unwrap();

        let env = manifest.environment("myenv").unwrap();
        let activation = env.activation_env(None);
        // test1 is listed first, so its value must win over test2 and default
        assert_eq!(
            activation.get("SHARED_VAR").map(String::as_str),
            Some("test1")
        );
        assert_eq!(activation.get("TEST1_VAR").map(String::as_str), Some("1"));
        assert_eq!(activation.get("TEST2_VAR").map(String::as_str), Some("2"));
    }

    #[test]
    fn test_channel_feature_priority() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = ["a", "b"]
        platforms = ["linux-64", "osx-64"]

        [feature.foo]
        channels = ["c", "d"]

        [feature.bar]
        channels = ["e", "f"]

        [feature.barfoo]
        channels = ["a", "f"]

        [environments]
        foo = ["foo"]
        foobar = ["foo", "bar"]
        barfoo = {features = ["barfoo"], no-default-feature=true}
        "#,
        )
        .unwrap();

        // All channels are added in order of the features and default is last
        let foobar_channels = manifest.environment("foobar").unwrap().channels();
        assert_eq!(
            foobar_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["c", "d", "e", "f", "a", "b"]
        );

        let foo_channels = manifest.environment("foo").unwrap().channels();
        assert_eq!(
            foo_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["c", "d", "a", "b"]
        );

        // The default feature is not included in the channels, so only the feature
        // channels are included.
        let barfoo_channels = manifest.environment("barfoo").unwrap().channels();
        assert_eq!(
            barfoo_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["a", "f"]
        )
    }

    #[test]
    fn test_channel_feature_priority_with_redefinition() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "test"
        channels = ["d", "a", "b"]
        platforms = ["linux-64"]

        [environments]
        foo = ["foo"]

        [feature.foo]
        channels = ["a", "c", "b"]

        "#,
        )
        .unwrap();

        let foobar_channels = manifest.environment("default").unwrap().channels();
        assert_eq!(
            foobar_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["d", "a", "b"]
        );

        // Check if the feature channels are sorted correctly,
        // and that the remaining channels from the default feature are appended.
        let foo_channels = manifest.environment("foo").unwrap().channels();
        assert_eq!(
            foo_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["a", "c", "b", "d"]
        );
    }

    #[test]
    fn test_channel_priorities() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["linux-64", "osx-64"]

        [feature.foo]
        channels = [{channel = "nvidia", priority = 1}, "pytorch"]

        [feature.bar]
        channels = [{ channel = "bar", priority = -10 }, "barry"]

        [environments]
        foo = ["foo"]
        bar = ["bar"]
        foobar = ["foo", "bar"]
        "#,
        )
        .unwrap();

        let foobar_channels = manifest.environment("foobar").unwrap().channels();
        assert_eq!(
            foobar_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["nvidia", "pytorch", "barry", "conda-forge", "bar"]
        );
        let foo_channels = manifest.environment("foo").unwrap().channels();
        assert_eq!(
            foo_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["nvidia", "pytorch", "conda-forge"]
        );

        let bar_channels = manifest.environment("bar").unwrap().channels();
        assert_eq!(
            bar_channels
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["barry", "conda-forge", "bar"]
        );
    }

    #[test]
    fn test_multichannel_channels() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "foobar"
        channels = ["conda-forge", "r"]
        platforms = ["linux-64"]

        [workspace.multichannels]
        defaults = ["https://repo.anaconda.com/pkgs/main", "https://repo.anaconda.com/pkgs/r"]

        [feature.anaconda]
        channels = [{ channel = "defaults", priority = 1 }]

        [environments]
        anaconda = ["anaconda"]
        "#,
        )
        .unwrap();

        let environment = manifest.environment("anaconda").unwrap();
        let channel_config = manifest.channel_config();
        // The multichannel takes the place of its name, with its priority,
        // while `r` is not a multichannel and resolves like any channel name.
        assert_eq!(
            environment
                .channel_urls(&channel_config)
                .unwrap()
                .iter()
                .map(|url| url.to_string())
                .collect_vec(),
            vec![
                "https://repo.anaconda.com/pkgs/main/",
                "https://repo.anaconda.com/pkgs/r/",
                "https://conda.anaconda.org/conda-forge/",
                "https://conda.anaconda.org/r/",
            ]
        );
        assert_eq!(
            environment
                .resolved_channels(&channel_config)
                .unwrap()
                .iter()
                .map(|channel| channel.multi_channel_name())
                .collect_vec(),
            vec![Some("defaults"), None, None]
        );
    }

    #[test]
    fn test_channel_specific_exclude_newer_across_multiple_features() {
        let workspace = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "test"
        channels = ["conda-forge"]
        platforms = ["linux-64"]
        exclude-newer = "2015-12-02T02:07:43Z"

        [feature.foo]
        channels = [
            { channel = "bioconda", exclude-newer = "2016-12-02T02:07:43Z" },
            { channel = "pytorch", exclude-newer = "2017-12-02T02:07:43Z" },
        ]

        [feature.bar]
        channels = [
            { channel = "nvidia", exclude-newer = "2018-12-02T02:07:43Z" },
            { channel = "dglteam", exclude-newer = "2019-12-02T02:07:43Z" },
        ]

        [environments]
        combined = ["foo", "bar"]
        "#,
        )
        .unwrap();

        let channel_config = rattler_conda_types::ChannelConfig::default_with_root_dir(
            std::env::current_dir().unwrap(),
        );
        let env = workspace.environment("combined").unwrap();
        let config: rattler_solve::ExcludeNewer = env
            .exclude_newer_config_resolved(&channel_config)
            .unwrap()
            .unwrap()
            .into();
        let package = PackageName::new_unchecked("polars");

        let bioconda = NamedChannelOrUrl::Name("bioconda".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let pytorch = NamedChannelOrUrl::Name("pytorch".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let nvidia = NamedChannelOrUrl::Name("nvidia".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let dglteam = NamedChannelOrUrl::Name("dglteam".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let conda_forge = NamedChannelOrUrl::Name("conda-forge".to_string())
            .into_base_url(&channel_config)
            .unwrap();

        assert_eq!(
            config.cutoff_for_package(&package, Some(bioconda.as_str())),
            "2016-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(pytorch.as_str())),
            "2017-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(nvidia.as_str())),
            "2018-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(dglteam.as_str())),
            "2019-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(conda_forge.as_str())),
            "2015-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
    }

    #[test]
    fn test_channel_specific_exclude_newer_prefers_first_feature_channel_definition() {
        let workspace = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "test"
        channels = ["conda-forge"]
        platforms = ["linux-64"]
        exclude-newer = "2015-12-02T02:07:43Z"

        [feature.foo]
        channels = [
            { channel = "shared", exclude-newer = "2016-12-02T02:07:43Z" },
            { channel = "bioconda", exclude-newer = "2017-12-02T02:07:43Z" },
        ]

        [feature.bar]
        channels = [
            { channel = "shared", exclude-newer = "2018-12-02T02:07:43Z" },
            { channel = "nvidia", exclude-newer = "2019-12-02T02:07:43Z" },
        ]

        [environments]
        combined = ["foo", "bar"]
        "#,
        )
        .unwrap();

        let channel_config = rattler_conda_types::ChannelConfig::default_with_root_dir(
            std::env::current_dir().unwrap(),
        );
        let env = workspace.environment("combined").unwrap();
        let config: rattler_solve::ExcludeNewer = env
            .exclude_newer_config_resolved(&channel_config)
            .unwrap()
            .unwrap()
            .into();
        let package = PackageName::new_unchecked("polars");

        let shared = NamedChannelOrUrl::Name("shared".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let bioconda = NamedChannelOrUrl::Name("bioconda".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let nvidia = NamedChannelOrUrl::Name("nvidia".to_string())
            .into_base_url(&channel_config)
            .unwrap();

        assert_eq!(
            env.channels()
                .into_iter()
                .map(|c| c.to_string())
                .collect_vec(),
            vec!["shared", "bioconda", "nvidia", "conda-forge"]
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(shared.as_str())),
            "2016-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(bioconda.as_str())),
            "2017-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
        assert_eq!(
            config.cutoff_for_package(&package, Some(nvidia.as_str())),
            "2019-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap()
        );
    }

    #[test]
    fn test_exclude_newer_exemptions_win_over_channel_and_workspace_cutoffs() {
        let workspace = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "test"
        channels = [{ channel = "my-private-forge", exclude-newer = "2016-12-02T02:07:43Z" }, "conda-forge"]
        platforms = ["linux-64"]

        [workspace.exclude-newer]
        cutoff = "2015-12-02T02:07:43Z"
        exemptions = { polars = "1.43.1", openssl = { version = "*", channel = "conda-forge" } }

        [dependencies]
        polars = "*"
        openssl = "*"
        "#,
        )
        .unwrap();

        let channel_config = ChannelConfig::default_with_root_dir(std::env::current_dir().unwrap());
        let env = workspace.environment("default").unwrap();
        let config: rattler_solve::ExcludeNewer = env
            .exclude_newer_config_resolved(&channel_config)
            .unwrap()
            .unwrap()
            .into();

        let my_private_forge = NamedChannelOrUrl::Name("my-private-forge".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let conda_forge = NamedChannelOrUrl::Name("conda-forge".to_string())
            .into_base_url(&channel_config)
            .unwrap();

        // The exempt release is allowed from any channel, other releases are
        // not.
        assert!(!config.is_excluded(&uploaded_record("polars", "1.43.1", Some(&conda_forge))));
        assert!(!config.is_excluded(&uploaded_record(
            "polars",
            "1.43.1",
            Some(&my_private_forge)
        )));
        assert!(config.is_excluded(&uploaded_record("polars", "1.43.2", Some(&conda_forge))));
        assert!(config.is_excluded(&uploaded_record(
            "polars",
            "1.43.2",
            Some(&my_private_forge)
        )));

        // An exemption with a channel only applies to records from that
        // channel.
        assert!(!config.is_excluded(&uploaded_record("openssl", "3.5.1", Some(&conda_forge))));
        assert!(config.is_excluded(&uploaded_record(
            "openssl",
            "3.5.1",
            Some(&my_private_forge)
        )));
    }

    #[test]
    fn test_exclude_newer_package_channel_workspace_precedence() {
        let workspace = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "test"
        channels = [{ channel = "my-private-forge", exclude-newer = "2016-12-02T02:07:43Z" }, "conda-forge"]
        platforms = ["linux-64"]
        exclude-newer = "2015-12-02T02:07:43Z"

        [dependencies]
        polars = "*"
        numpy = "*"

        [exclude-newer]
        polars = "2017-12-02T02:07:43Z"
        openssl = "2018-12-02T02:07:43Z"
        "#,
        )
        .unwrap();

        let channel_config = ChannelConfig::default_with_root_dir(std::env::current_dir().unwrap());
        let env = workspace.environment("default").unwrap();
        let config: rattler_solve::ExcludeNewer = env
            .exclude_newer_config_resolved(&channel_config)
            .unwrap()
            .unwrap()
            .into();
        let polars = PackageName::new_unchecked("polars");
        let numpy = PackageName::new_unchecked("numpy");
        let openssl = PackageName::new_unchecked("openssl");
        let workspace_cutoff = "2015-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap();
        let channel_cutoff = "2016-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap();
        let dependency_cutoff = "2017-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap();
        let constraint_cutoff = "2018-12-02T02:07:43Z".parse::<jiff::Timestamp>().unwrap();

        let my_private_forge = NamedChannelOrUrl::Name("my-private-forge".to_string())
            .into_base_url(&channel_config)
            .unwrap();
        let conda_forge = NamedChannelOrUrl::Name("conda-forge".to_string())
            .into_base_url(&channel_config)
            .unwrap();

        let polars_cutoff = config.cutoff_for_package(&polars, Some(my_private_forge.as_str()));
        assert_eq!(polars_cutoff, dependency_cutoff);

        let openssl_cutoff = config.cutoff_for_package(&openssl, Some(my_private_forge.as_str()));
        assert_eq!(openssl_cutoff, constraint_cutoff);

        let private_numpy_cutoff =
            config.cutoff_for_package(&numpy, Some(my_private_forge.as_str()));
        assert_eq!(private_numpy_cutoff, channel_cutoff);

        let forge_numpy_cutoff = config.cutoff_for_package(&numpy, Some(conda_forge.as_str()));
        assert_eq!(forge_numpy_cutoff, workspace_cutoff);
    }

    #[test]
    fn test_pypi_options_per_environment() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["linux-64", "osx-64"]

        [feature.foo]
        pypi-options = { index-url = "https://mypypi.org/simple", extra-index-urls = ["https://1.com"] }

        [feature.bar]
        pypi-options = { extra-index-urls = ["https://2.com"] }

        [environments]
        foo = ["foo"]
        bar = ["bar"]
        foobar = ["foo", "bar"]
        "#,
        )
        .unwrap();

        let foo_opts = manifest.environment("foo").unwrap().pypi_options();
        assert_eq!(
            foo_opts.index_url.unwrap().to_string(),
            "https://mypypi.org/simple"
        );
        assert_eq!(
            foo_opts
                .extra_index_urls
                .unwrap()
                .iter()
                .map(|i| i.url.to_string())
                .collect_vec(),
            vec!["https://1.com/"]
        );

        let bar_opts = manifest.environment("bar").unwrap().pypi_options();
        assert_eq!(
            bar_opts
                .extra_index_urls
                .unwrap()
                .iter()
                .map(|i| i.url.to_string())
                .collect_vec(),
            vec!["https://2.com/"]
        );

        let foo_bar_opts = manifest.environment("foobar").unwrap().pypi_options();

        assert_eq!(
            foo_bar_opts.index_url.unwrap().to_string(),
            "https://mypypi.org/simple"
        );

        assert_eq!(
            foo_bar_opts
                .extra_index_urls
                .unwrap()
                .iter()
                .map(|i| i.url.to_string())
                .collect_vec(),
            vec!["https://1.com/", "https://2.com/"]
        )
    }

    #[test]
    fn test_pypi_options_workspace_and_default_feature() {
        let contents = r##"
            [workspace]
            name = "foobar"
            channels = ["conda-forge"]
            platforms = ["osx-64", "linux-64", "win-64"]

            [workspace.pypi-options]
            extra-index-urls = ["https://pypi.org/simple2"]

            [feature.foo.pypi-options]
            extra-index-urls = ["https://pypi.org/simple"]

            [environments]
            foo = ["foo"]
            bar = { features = ["foo"], no-default-feature = true }
            "##;

        let manifest = Workspace::from_str(Path::new("pixi.toml"), contents).unwrap();
        // The default environment only sees the workspace-level pypi-options.
        assert_eq!(
            manifest
                .default_environment()
                .pypi_options()
                .extra_index_urls
                .unwrap()
                .len(),
            1
        );
        let foo_opts = manifest.environment("foo").unwrap().pypi_options();
        let bar_opts = manifest.environment("bar").unwrap().pypi_options();
        // Both `foo` and `bar` see the workspace-level extra-index-url merged
        // with the one from feature `foo`. `bar` uses `no-default-feature` but
        // the workspace-level options still apply as the always-on base.
        assert_eq!(foo_opts.extra_index_urls.unwrap().len(), 2);
        assert_eq!(bar_opts.extra_index_urls.unwrap().len(), 2);
    }

    #[test]
    fn test_pypi_options_workspace_index_url_no_default_feature() {
        // Regression test for https://github.com/prefix-dev/pixi/issues/4086:
        // a workspace-level `index-url` should still apply to environments that
        // set `no-default-feature = true`.
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [workspace.pypi-options]
        index-url = "https://private.example.com/simple/"

        [feature.build]

        [environments]
        build = { features = ["build"], no-default-feature = true }
        "#,
        )
        .unwrap();

        let build_opts = manifest.environment("build").unwrap().pypi_options();
        assert_eq!(
            build_opts.index_url.unwrap().to_string(),
            "https://private.example.com/simple/"
        );
    }

    #[test]
    fn test_pypi_options_feature_overrides_workspace_index_url() {
        // A feature-level `index-url` should override the workspace value.
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [workspace.pypi-options]
        index-url = "https://workspace.example.com/simple/"

        [feature.custom.pypi-options]
        index-url = "https://feature.example.com/simple/"

        [environments]
        custom = ["custom"]
        "#,
        )
        .unwrap();

        let opts = manifest.environment("custom").unwrap().pypi_options();
        assert_eq!(
            opts.index_url.unwrap().to_string(),
            "https://feature.example.com/simple/"
        );
    }

    #[test]
    fn test_pypi_options_two_features_same_index_url_ok() {
        // Two features in the same environment may set the same `index-url`.
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [feature.a.pypi-options]
        index-url = "https://shared.example.com/simple/"

        [feature.b.pypi-options]
        index-url = "https://shared.example.com/simple/"

        [environments]
        ab = ["a", "b"]
        "#,
        )
        .unwrap();

        let opts = manifest.environment("ab").unwrap().pypi_options();
        assert_eq!(
            opts.index_url.unwrap().to_string(),
            "https://shared.example.com/simple/"
        );
    }

    #[test]
    fn test_pypi_options_two_features_conflicting_index_url_errors() {
        // Two features in the same environment with different `index-url`s
        // is a parse-time error.
        let err = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [workspace]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["linux-64"]

        [feature.a.pypi-options]
        index-url = "https://a.example.com/simple/"

        [feature.b.pypi-options]
        index-url = "https://b.example.com/simple/"

        [environments]
        ab = ["a", "b"]
        "#,
        )
        .unwrap_err();
        assert_snapshot!(
            err,
            @"multiple primary pypi indexes are not supported, found both https://a.example.com/simple/ and https://b.example.com/simple/ across multiple pypi options"
        );
    }

    #[test]
    fn test_validate_platform() {
        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["osx-64", "linux-64", "win-64"]
        "#,
        )
        .unwrap();
        let env = manifest.default_environment();
        // This should also work on OsxArm64
        let osx64 = pixi_manifest::PixiPlatform::from_subdir(Subdir::Osx64);
        assert!(env.validate_platform_support(Some(&osx64)).is_ok());

        let manifest = Workspace::from_str(
            Path::new("pixi.toml"),
            r#"
        [project]
        name = "foobar"
        channels = ["conda-forge"]
        platforms = ["emscripten-wasm32"]
        "#,
        )
        .unwrap();
        let env = manifest.default_environment();
        let emscripten = pixi_manifest::PixiPlatform::from_subdir(Subdir::EmscriptenWasm32);
        assert!(env.validate_platform_support(Some(&emscripten)).is_ok());
    }

    #[test]
    fn test_best_platform_win32_on_win64() {
        let temp_dir = tempfile::tempdir().unwrap();
        // Simulate a win-64 current platform via PIXI_OVERRIDE_PLATFORM. The
        // host is detected when the workspace is built, so the override has
        // to be in place before that.
        let best = temp_env::with_var(consts::PIXI_OVERRIDE_PLATFORM, Some("win-64"), || {
            let manifest = Workspace::from_str(
                &temp_dir.path().join("pixi.toml"),
                r#"
        [project]
        name = "foobar"
        channels = []
        platforms = ["win-32"]
        "#,
            )
            .unwrap();
            let env = manifest.default_environment();
            env.best_declared_platform().map(|p| p.subdir())
        });
        assert_eq!(best, Some(Subdir::Win32));
    }

    #[test]
    pub fn test_solve_strategy() {
        let contents = r#"
        [project]
        name = "foo"
        platforms = []
        channels = []
        solve-strategy = "lowest-direct"

        [feature.lowest]
        solve-strategy = "lowest"

        [feature.highest]
        solve-strategy = "highest"
        
        [feature.no_strategy]

        [environments]
        lowest = ["lowest"]
        highest = ["highest"]
        combined-declared = ["lowest", "highest"]
        combined-undeclared-first = ["no_strategy", "lowest"]
        combined-undeclared-last = ["lowest", "no_strategy"]
        undeclared-default = ["no_strategy"]
        undeclared-no-default = { features = ["no_strategy"], no-default-feature = true }
        "#;

        let temp_dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::from_str(&temp_dir.path().join("pixi.toml"), contents).unwrap();

        assert_eq!(
            workspace.default_environment().solve_strategy(),
            pixi_manifest::SolveStrategy::LowestDirect
        );

        assert_eq!(
            workspace.environment("lowest").unwrap().solve_strategy(),
            pixi_manifest::SolveStrategy::Lowest
        );

        assert_eq!(
            workspace.environment("highest").unwrap().solve_strategy(),
            pixi_manifest::SolveStrategy::Highest
        );

        assert_eq!(
            workspace
                .environment("combined-declared")
                .unwrap()
                .solve_strategy(),
            pixi_manifest::SolveStrategy::Lowest
        );

        assert_eq!(
            workspace
                .environment("combined-undeclared-first")
                .unwrap()
                .solve_strategy(),
            pixi_manifest::SolveStrategy::Lowest
        );

        assert_eq!(
            workspace
                .environment("combined-undeclared-last")
                .unwrap()
                .solve_strategy(),
            pixi_manifest::SolveStrategy::Lowest
        );

        assert_eq!(
            workspace
                .environment("undeclared-default")
                .unwrap()
                .solve_strategy(),
            pixi_manifest::SolveStrategy::LowestDirect
        );

        assert_eq!(
            workspace
                .environment("undeclared-no-default")
                .unwrap()
                .solve_strategy(),
            pixi_manifest::SolveStrategy::Highest
        );
    }

    /// Test that combining channel priorities from multiple features
    /// results in a ChannelPriorityCombinationError if the priorities conflict.
    #[test]
    fn test_channel_priority_compatibility() {
        use crate::workspace::grouped_environment::GroupedEnvironment;

        // First part - priorities are compatible
        {
            let contents = r#"
            [project]
            name = "test"
            platforms = ["linux-64"]
            channels = ["conda-forge"]
            channel-priority = "disabled"

            [feature.feat1]
            channel-priority = "disabled"  # Is ok as it's the same as the default

            [environments]
            test = ["feat1"]
            "#;

            let workspace = Workspace::from_str(Path::new("pixi.toml"), contents).unwrap();
            let env = workspace.environment("test").unwrap();
            let grouped_env = GroupedEnvironment::from(env);

            // This should not return an error because both features have the same channel-priority
            let result = grouped_env.channel_priority();
            assert!(
                result.is_ok(),
                "Channel priorities were expected to be compatible"
            );
        }
        // Second part, priorities conflict
        {
            let contents = r#"
            [project]
            name = "test"
            platforms = ["linux-64"]
            channels = ["conda-forge"]
            channel-priority = "disabled"

            [feature.feat1]
            channel-priority = "strict"  # Conflicts with the default

            [environments]
            test = ["feat1"]
            "#;

            let workspace = Workspace::from_str(Path::new("pixi.toml"), contents).unwrap();
            let env = workspace.environment("test").unwrap();
            let grouped_env = GroupedEnvironment::from(env);

            // This should return an error because the features have conflicting channel-priorities
            let result = grouped_env.channel_priority();
            assert!(
                result.is_err(),
                "Channel priorities were expected to be incompatible"
            );
        }
        // Third part, there is a default priority, but the feature doesn't have a priority set.
        {
            let contents = r#"
            [project]
            name = "test"
            platforms = ["linux-64"]
            channels = ["conda-forge"]
            channel-priority = "disabled"

            # Adding a dependency, just so the feature has at least some data
            [feature.feat1.dependencies]
            python = ">=3.13"

            [environments]
            test = ["feat1"]
            "#;

            let workspace = Workspace::from_str(Path::new("pixi.toml"), contents).unwrap();
            let env = workspace.environment("test").unwrap();
            let grouped_env = GroupedEnvironment::from(env);

            // This should not return an error because the default feature sets the priority
            let result = grouped_env.channel_priority();
            assert_eq!(
                result.unwrap(),
                Some(pixi_manifest::ChannelPriority::Disabled),
                "Channel priorities were expected to be compatible"
            );
        }
    }

    #[test]
    fn test_best_declared_platform_override_env_var() {
        let temp_dir = tempfile::tempdir().unwrap();
        let contents = r#"
        [project]
        name = "test"
        channels = []
        platforms = []
        "#;
        let workspace = Workspace::from_str(&temp_dir.path().join("pixi.toml"), contents).unwrap();

        temp_env::with_var(
            consts::PIXI_OVERRIDE_PLATFORM,
            Some("linux-aarch64"),
            || {
                let env = workspace.default_environment();
                // No declared platforms → None even with a valid override.
                assert!(env.best_declared_platform().is_none());
                // The host_platform helper honours the override.
                assert_eq!(host_subdir(), Subdir::LinuxAarch64,);
            },
        );
    }

    #[test]
    fn test_best_declared_platform_override_invalid_value() {
        let temp_dir = tempfile::tempdir().unwrap();
        let contents = r#"
        [project]
        name = "test"
        channels = []
        platforms = []
        "#;
        let workspace = Workspace::from_str(&temp_dir.path().join("pixi.toml"), contents).unwrap();

        temp_env::with_var(
            consts::PIXI_OVERRIDE_PLATFORM,
            Some("not-a-platform"),
            || {
                let env = workspace.default_environment();
                // No declared platforms → None regardless of the (invalid) override.
                assert!(env.best_declared_platform().is_none());
                // The host_platform helper still falls back to Subdir::current()
                // on invalid values.
                assert_eq!(host_subdir(), Subdir::current().unwrap_or(Subdir::NoArch),);
            },
        );
    }
}
