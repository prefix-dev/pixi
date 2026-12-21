use super::platform_selection::ResolvedPlatform;
use crate::environment::{PlatformData, RequiredPlatform};
use crate::lock_file::virtual_packages::UnmetVirtualPackages;
use crate::workspace::{Environment, HasWorkspaceRef, errors::spec_override_hints};
use fancy_display::FancyDisplay;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_manifest::platform::host::platform_override_is_foreign;
use pixi_manifest::{
    EnvironmentName, FeaturesExt, HasFeaturesIter, PixiPlatform, PixiPlatformName,
    platform::{
        candidate_subdirs, capability_satisfied_by, is_builtin_virtual_package, is_subdir_default,
    },
};
use rattler_conda_types::{GenericVirtualPackage, MatchSpec, Subdir};
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use thiserror::Error;

/// Why the platform the environment was installed for cannot run here.
#[derive(Debug)]
enum RunPlatformFailure {
    /// The machine can run the subdir, but does not meet these requirements the
    /// installed packages place on it.
    UnmetRequirements(UnmetVirtualPackages<MatchSpec>),
    /// The environment was installed for a subdir, which the machine cannot run.
    UnrunnableSubdir(Subdir),
    /// Detection or an explicit override could not be interpreted.
    Detection(crate::host::HostUndetected),
}

/// The platform the environment was installed for cannot run the installed
/// packages.
#[derive(Debug, Error)]
#[error("the installed environment '{environment}' cannot run on platform '{platform}'")]
pub struct RunPlatformUnsupportedError {
    environment: EnvironmentName,
    platform: PixiPlatformName,
    /// The subdir behind `platform`. Kept alongside the name because a
    /// `CONDA_OVERRIDE_*` suggestion is only useful on the platforms that honor it
    subdir: Subdir,
    failure: RunPlatformFailure,
}

impl Diagnostic for RunPlatformUnsupportedError {
    /// Generate a good help text for the `RunPlatformUnsupportedError`
    fn help(&self) -> Option<Box<dyn Display + '_>> {
        match &self.failure {
            RunPlatformFailure::Detection(error) => Some(Box::new(error)),
            RunPlatformFailure::UnrunnableSubdir(subdir) => Some(Box::new(format!(
                "It was installed for subdir '{subdir}', which this machine cannot run. \
                 Reinstall for this machine with 'pixi install'."
            ))),
            RunPlatformFailure::UnmetRequirements(unmet) => {
                let mut reasons = Vec::new();
                if !unmet.missing.is_empty() {
                    reasons.push(format!(
                        "The installed packages require virtual packages this platform does not \
                         provide: [{}].",
                        unmet.missing.iter().join(", ")
                    ));
                }
                if !unmet.excluded.is_empty() {
                    reasons.push(format!(
                        "This platform provides virtual packages at values the installed \
                         packages exclude: [{}].",
                        unmet.excluded.iter().join(", ")
                    ));
                }
                let base = format!(
                    "{} Reinstall for this machine with 'pixi install', or select a compatible \
                     platform with '--platform'.",
                    reasons.join(" ")
                );
                let overrides = spec_override_hints(&unmet.missing, self.subdir);
                // Mocking a value the platform provides would misdescribe it,
                // and mocking only the missing packages would not be enough.
                Some(Box::new(
                    if overrides.is_empty() || !unmet.excluded.is_empty() {
                        base
                    } else {
                        format!(
                            "{base}\nOr mock them via the environment, e.g.:\n  {}",
                            overrides.join("\n  ")
                        )
                    },
                ))
            }
        }
    }
}

/// How a base platform compares to the resolved/minimum platforms an
/// environment was installed for.
#[derive(Debug, PartialEq, Eq)]
enum RunPlatformVerdict {
    /// The base meets the resolution platform: it runs as intended.
    Compatible,
    /// The base meets only the minimum requirements, not the full resolution
    /// platform: it runs, but the environment was resolved for more. Carries
    /// the resolution platform's virtual packages the base fails to provide
    /// (empty when only the resolution subdir is out of reach).
    OnlyMinimum(Vec<GenericVirtualPackage>),
    /// The base is below the minimum: the installed packages cannot run, with
    /// the requirements it fails to meet.
    BelowMinimum(UnmetVirtualPackages<MatchSpec>),
    /// The environment was installed for a subdir the base cannot run at all.
    UnrunnableSubdir(Subdir),
}

/// Classify a base platform against the resolution platform and the
/// requirements an environment was installed with.
fn classify_run_platform(
    base_subdirs: &[Subdir],
    base_capabilities: &[GenericVirtualPackage],
    resolved: &PlatformData,
    minimum: &RequiredPlatform,
) -> RunPlatformVerdict {
    let unmet_resolved = resolved
        .virtual_packages()
        .iter()
        .filter(|required| is_builtin_virtual_package(required.name.as_normalized()))
        .filter(|required| !is_subdir_default(required, resolved.subdir()))
        .filter(|required| !capability_satisfied_by(required, base_capabilities))
        .cloned()
        .collect::<Vec<_>>();
    let unmet_minimum = minimum.unmet_requirements(base_capabilities);
    let meets_resolved = base_subdirs.contains(&resolved.subdir()) && unmet_resolved.is_empty();
    let meets_minimum = base_subdirs.contains(&minimum.subdir()) && unmet_minimum.is_empty();

    if meets_resolved && meets_minimum {
        RunPlatformVerdict::Compatible
    } else if meets_minimum {
        RunPlatformVerdict::OnlyMinimum(unmet_resolved)
    } else if base_subdirs.contains(&minimum.subdir()) {
        RunPlatformVerdict::BelowMinimum(unmet_minimum)
    } else {
        RunPlatformVerdict::UnrunnableSubdir(minimum.subdir())
    }
}

fn retain_known_platform_requirements(
    host: &crate::host::HostDetection,
    resolved: &mut PlatformData,
    minimum: &mut RequiredPlatform,
) {
    resolved
        .virtual_packages
        .retain(|package| !host.is_unknown(package.name.as_normalized()));
    minimum.retain_requirements(|spec| {
        spec.name
            .as_exact()
            .is_none_or(|name| !host.is_unknown(name.as_normalized()))
    });
}

/// The body of the "runs by accident" warning: which resolution requirement
/// the base fails, why the environment still runs, and the re-resolve risk.
/// `unresolvable_subdir` is the resolution subdir when the base cannot run it
/// at all; `unmet` are the resolution platform's virtual packages the base
/// fails to provide; `machine` are the base's capabilities, used to
/// distinguish a missing virtual package from one at a too-low version.
fn describe_resolution_gap(
    base: &PixiPlatformName,
    unresolvable_subdir: Option<Subdir>,
    unmet: &[GenericVirtualPackage],
    machine: &[GenericVirtualPackage],
) -> String {
    const RERESOLVE: &str = "the next re-resolve (e.g. 'pixi update' or a change to the manifest)";

    if let Some(subdir) = unresolvable_subdir {
        return format!(
            "was resolved for platform '{subdir}', which this machine cannot run. \
             The currently installed packages are compatible with '{base}', so the \
             environment still runs, but {RERESOLVE} may install packages that \
             only run on '{subdir}'."
        );
    }

    if unmet.is_empty() {
        // Unreachable in practice: `OnlyMinimum` implies a subdir or
        // virtual-package gap. Keep a generic message rather than panic.
        return format!(
            "was resolved for a platform requiring more than '{base}' provides; this machine \
             only meets the installed packages' minimum requirements."
        );
    }

    let requirements = unmet
        .iter()
        .map(describe_requirement)
        .collect::<Vec<_>>()
        .join(", ");
    let provided = unmet
        .iter()
        .map(
            |required| match machine.iter().find(|sys| sys.name == required.name) {
                Some(sys) => format!("only provides '{}'", describe_provided(sys)),
                None => format!("does not provide '{}'", required.name.as_normalized()),
            },
        )
        .collect::<Vec<_>>()
        .join(" and ");
    let pronoun = if unmet.len() == 1 { "it" } else { "them" };
    format!(
        "requires {requirements}, but this machine {provided}. The currently installed \
         packages don't actually need {pronoun}, so the environment still runs, but \
         {RERESOLVE} may install packages that do, which would no longer run on this \
         machine."
    )
}

/// A required virtual package, as the thing the user has to satisfy.
///
/// `__archspec` carries a constant version and names its microarchitecture in
/// the build string, so rendering it like the others produces the useless
/// "archspec >=0"; name the microarchitecture instead.
fn describe_requirement(required: &GenericVirtualPackage) -> String {
    let name = required.name.as_normalized().trim_start_matches('_');
    match archspec_microarchitecture_of(required) {
        Some(microarchitecture) => format!("{name} {microarchitecture}"),
        None => format!("{name} >={}", required.version),
    }
}

/// What the machine offers for a required virtual package, in the same terms.
fn describe_provided(provided: &GenericVirtualPackage) -> String {
    let name = provided.name.as_normalized();
    match archspec_microarchitecture_of(provided) {
        Some(microarchitecture) => format!("{name} {microarchitecture}"),
        None => format!("{name} {}", provided.version),
    }
}

/// The microarchitecture `package` names, if it is an `__archspec` that names
/// one at all.
fn archspec_microarchitecture_of(package: &GenericVirtualPackage) -> Option<&str> {
    (package.name.as_normalized() == "__archspec")
        .then(|| pixi_manifest::platform::archspec_microarchitecture(package.build_string.as_str()))
        .flatten()
}

/// Marker-file paths we've already emitted the "runs by accident" warning for
/// in this process, so a multi-task run warns at most once per environment.
static BY_ACCIDENT_WARNED: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Warn -- at most once per process and once ever per workspace -- that
/// `environment` runs only because its minimum requirements happen to be met,
/// not the platform it was resolved for. `gap` is the message body from
/// [`describe_resolution_gap`]. Mirrors the persisted one-time-message scheme
/// used by [`Environment::emit_emulation_warning`].
fn warn_runs_by_accident(environment: &Environment<'_>, gap: &str) {
    let marker = environment
        .workspace()
        .pixi_dir()
        .join(pixi_consts::consts::ONE_TIME_MESSAGES_DIR)
        .join(format!("runs-by-accident-{}", environment.name()));

    // Dedup within this process (and short-circuit the on-disk check below).
    let Ok(mut warned) = BY_ACCIDENT_WARNED.lock() else {
        return;
    };
    if !warned.insert(marker.clone()) {
        return;
    }
    drop(warned);

    // A previous run already warned for this workspace + environment.
    if marker.exists() {
        return;
    }

    tracing::warn!("Environment '{}' {gap}", environment.name().fancy_display());

    // Persist the marker so future runs stay quiet. Best-effort.
    if let Some(parent) = marker.parent() {
        let _ = fs_err::create_dir_all(parent).and_then(|()| fs_err::File::create(&marker));
    }
}

/// Verify that the platform we are about to run tasks on can actually run the
/// installed environment, using the resolved and minimum platforms recorded in
/// the environment's `conda-meta/pixi` marker.
///
/// Uses the authoritative explicit platform's capabilities, or the prepared host.
/// Call only when activating or executing, since minimum-only compatibility warns.
///
/// - base meets the resolution platform -> ok;
/// - base meets only the minimum -> ok, but warn which resolution requirement
///   the base misses (it runs here by accident);
/// - base is below the minimum -> error.
pub fn verify_resolved_platform(
    environment: &Environment<'_>,
    selection: &ResolvedPlatform<'_>,
) -> Result<(), RunPlatformUnsupportedError> {
    // An explicit platform override means the user vouches for the machine, so
    // host validation is skipped.
    if platform_override_is_foreign()
        || matches!(selection, ResolvedPlatform::HostBaseline(_))
        || !environment_has_dependencies(environment)
    {
        return Ok(());
    }

    if let ResolvedPlatform::LockFallback(platform) = selection {
        let host = environment.host();
        let capabilities = host.capabilities();
        let unmet = platform
            .manifest_virtual_package_records()
            .iter()
            .filter(|required| is_builtin_virtual_package(required.name.as_normalized()))
            .filter(|required| !is_subdir_default(required, platform.subdir()))
            .filter(|required| !capability_satisfied_by(required, &capabilities))
            .cloned()
            .collect::<Vec<_>>();
        let gap = describe_resolution_gap(
            &PixiPlatformName::from(host.subdir()),
            (!candidate_subdirs(host.subdir()).contains(&platform.subdir()))
                .then_some(platform.subdir()),
            &unmet,
            &capabilities,
        );
        warn_runs_by_accident(environment, &gap);
    }

    let (Some(mut resolved), Some(mut minimum)) = environment.installed_platforms() else {
        // No marker (older pixi or not installed) -- nothing to validate.
        return Ok(());
    };

    let (base_subdirs, base_capabilities, base_name, base_subdir) = match selection {
        ResolvedPlatform::Explicit(platform) => (
            vec![platform.subdir()],
            platform.solver_virtual_package_records(),
            platform.name().clone(),
            platform.subdir(),
        ),
        // Auto-detected machine: its real virtual packages, and the subdirs it
        // can run (current subdir plus architecture fallbacks).
        // Recorded detector names remain unchecked unless explicitly overridden.
        _ => {
            let host = environment.host_for_cached_run();
            host.platform()
                .map_err(|error| RunPlatformUnsupportedError {
                    environment: environment.name().clone(),
                    platform: PixiPlatformName::from(host.subdir()),
                    subdir: host.subdir(),
                    failure: RunPlatformFailure::Detection(error),
                })?;
            let current = host.subdir();
            let subdirs = candidate_subdirs(current);
            retain_known_platform_requirements(&host, &mut resolved, &mut minimum);
            let capabilities = host.capabilities().into_owned();
            (
                subdirs,
                Cow::Owned(capabilities),
                PixiPlatformName::from(current),
                current,
            )
        }
    };

    match classify_run_platform(&base_subdirs, &base_capabilities, &resolved, &minimum) {
        RunPlatformVerdict::Compatible => Ok(()),
        RunPlatformVerdict::OnlyMinimum(unmet) => {
            let unresolvable_subdir =
                (!base_subdirs.contains(&resolved.subdir())).then_some(resolved.subdir());
            let gap = describe_resolution_gap(
                &base_name,
                unresolvable_subdir,
                &unmet,
                &base_capabilities,
            );
            warn_runs_by_accident(environment, &gap);
            Ok(())
        }
        RunPlatformVerdict::BelowMinimum(unmet) => Err(RunPlatformUnsupportedError {
            environment: environment.name().clone(),
            platform: base_name,
            subdir: base_subdir,
            failure: RunPlatformFailure::UnmetRequirements(unmet),
        }),
        RunPlatformVerdict::UnrunnableSubdir(subdir) => Err(RunPlatformUnsupportedError {
            environment: environment.name().clone(),
            platform: base_name,
            subdir: base_subdir,
            failure: RunPlatformFailure::UnrunnableSubdir(subdir),
        }),
    }
}

/// Whether the current machine can run an environment by design (it
/// satisfies the platform the environment was resolved for) or by accident
/// (only the resolved packages' minimum requirements).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentRunnability {
    /// The environment has no dependencies, so it installs nothing that could
    /// require a virtual package the machine lacks.
    NoDependencies,
    /// The machine satisfies the platform the environment was resolved for.
    ByDesign,
    /// The machine only satisfies the resolved packages' minimum requirements.
    ByAccident,
    /// The machine cannot run the environment.
    Unsupported,
}

/// Whether `environment` declares any conda or PyPI dependency on any of its
/// platforms. An environment with no dependencies installs nothing, so no
/// package can require a virtual package the machine lacks.
pub(crate) fn environment_has_dependencies(environment: &Environment<'_>) -> bool {
    environment.features().any(|feature| {
        feature.targets.targets().any(|target| {
            target
                .dependencies
                .values()
                .any(|dependencies| !dependencies.is_empty())
                || target
                    .dev_dependencies
                    .as_ref()
                    .is_some_and(|dependencies| !dependencies.is_empty())
                || target
                    .pypi_dependencies
                    .as_ref()
                    .is_some_and(|dependencies| !dependencies.is_empty())
        })
    })
}

/// Whether `environment` declares anything to install for `platform` in
/// particular.
///
/// Dependencies for another platform do not belong in this prefix. For example,
/// `[target.win-64.dependencies]` does not require a linux-64 prefix.
pub fn environment_has_dependencies_for_platform(
    environment: &Environment<'_>,
    platform: &PixiPlatform,
) -> bool {
    !environment.combined_dependencies(Some(platform)).is_empty()
        || !environment
            .combined_dev_dependencies(Some(platform))
            .is_empty()
        || !environment.pypi_dependencies(Some(platform)).is_empty()
}

/// Classifies an already selected diagnostic platform without rescanning the lock.
pub fn classify_resolved_platform_runnability(
    environment: &Environment<'_>,
    selection: Option<&super::platform_selection::ResolvedPlatform<'_>>,
) -> EnvironmentRunnability {
    use super::platform_selection::ResolvedPlatform;
    match selection {
        Some(ResolvedPlatform::Explicit(_) | ResolvedPlatform::HostMatch(_)) => {
            EnvironmentRunnability::ByDesign
        }
        Some(ResolvedPlatform::HostBaseline(_)) => EnvironmentRunnability::NoDependencies,
        Some(ResolvedPlatform::LockFallback(_)) => {
            if environment_has_dependencies(environment) {
                EnvironmentRunnability::ByAccident
            } else {
                EnvironmentRunnability::NoDependencies
            }
        }
        Some(ResolvedPlatform::Installed(platform)) => {
            if platform_override_is_foreign() {
                return EnvironmentRunnability::ByDesign;
            }
            if !environment_has_dependencies(environment) {
                return EnvironmentRunnability::NoDependencies;
            }
            let host = environment.host_for_cached_run();
            if !candidate_subdirs(host.subdir()).contains(&platform.subdir()) {
                return EnvironmentRunnability::Unsupported;
            }
            let capabilities = host.capabilities();
            if let (Some(mut resolved), Some(mut minimum)) = environment.installed_platforms() {
                retain_known_platform_requirements(&host, &mut resolved, &mut minimum);
                return match classify_run_platform(
                    &candidate_subdirs(host.subdir()),
                    &capabilities,
                    &resolved,
                    &minimum,
                ) {
                    RunPlatformVerdict::Compatible => EnvironmentRunnability::ByDesign,
                    RunPlatformVerdict::OnlyMinimum(_) => EnvironmentRunnability::ByAccident,
                    RunPlatformVerdict::BelowMinimum(_)
                    | RunPlatformVerdict::UnrunnableSubdir(_) => {
                        EnvironmentRunnability::Unsupported
                    }
                };
            }
            let declarations_fit = platform
                .manifest_virtual_package_records()
                .iter()
                .filter(|required| is_builtin_virtual_package(required.name.as_normalized()))
                .filter(|required| !is_subdir_default(required, platform.subdir()))
                .filter(|required| !host.is_unknown(required.name.as_normalized()))
                .all(|required| capability_satisfied_by(required, &capabilities));
            if declarations_fit {
                EnvironmentRunnability::ByDesign
            } else {
                EnvironmentRunnability::Unsupported
            }
        }
        None => EnvironmentRunnability::Unsupported,
    }
}

impl Environment<'_> {
    /// Returns conda virtual-package records for solving, preserving detected host
    /// records and normalizing manifest declarations for the solver.
    pub fn virtual_packages(&self, platform: &PixiPlatform) -> Vec<GenericVirtualPackage> {
        platform.solver_virtual_package_records().into_owned()
    }
}

#[cfg(test)]
mod tests {

    use pixi_manifest::platform::solver_virtual_packages;
    use rattler_virtual_packages::VirtualPackage;

    use insta::assert_debug_snapshot;
    use itertools::Itertools;
    use rattler_conda_types::{GenericVirtualPackage, Subdir, package::BuildString};

    use super::*;

    use crate::workspace::{PlatformSelection, platform_selection::resolve_diagnostic_platform};
    use rattler_lock::LockFile;

    fn classify_selection(
        environment: &Environment<'_>,
        lock: Option<&LockFile>,
    ) -> EnvironmentRunnability {
        let selection = resolve_diagnostic_platform(environment, lock);
        classify_resolved_platform_runnability(environment, selection.as_ref())
    }

    #[test]
    fn installed_diagnostics_use_package_minimum_and_empty_environments_do_not_warn() {
        use crate::environment::{EnvironmentFile, LockedEnvironmentHash, write_environment_file};
        use crate::host::HostDetection;
        use crate::workspace::platform_selection::explicit_platform;

        temp_env::with_vars(
            [
                ("PIXI_OVERRIDE_PLATFORM", None),
                ("CONDA_OVERRIDE_CUDA", Some("")),
            ],
            || {
                for has_dependencies in [false, true] {
                    let directory = tempfile::tempdir().unwrap();
                    let manifest_path = directory.path().join("pixi.toml");
                    let dependencies = if has_dependencies {
                        "\n[dependencies]\nfoo = '*'\n"
                    } else {
                        ""
                    };
                    let mut workspace = crate::Workspace::from_str(
                    &manifest_path,
                    &format!(
                        "[workspace]\nname = 'installed-minimum'\nchannels = []\nplatforms = [{{ name = 'gpu', subdir = 'linux-64', cuda = '99' }}]\n{dependencies}"
                    ),
                ).unwrap();
                    workspace.host =
                        HostDetection::from_platform(PixiPlatform::from_subdir(Subdir::Linux64))
                            .into();
                    let environment = workspace.default_environment();
                    let platform =
                        explicit_platform(&environment, &"gpu".parse().unwrap()).unwrap();
                    for requires_cuda in [false, true] {
                        let requirements = if requires_cuda {
                            vec![
                                MatchSpec::from_str(
                                    "__cuda >=99",
                                    rattler_conda_types::ParseStrictness::Lenient,
                                )
                                .unwrap(),
                            ]
                        } else {
                            Vec::new()
                        };
                        write_environment_file(
                            &environment.dir(),
                            EnvironmentFile {
                                manifest_path: manifest_path.clone(),
                                environment_name: "default".to_string(),
                                pixi_version: "test".to_string(),
                                environment_lock_file_hash: LockedEnvironmentHash::invalid(),
                                resolved_platform: Some(PlatformData::from(platform)),
                                minimum_supported_platform: Some(RequiredPlatform::new(
                                    Subdir::Linux64,
                                    requirements,
                                    Vec::new(),
                                )),
                                detector_virtual_packages: Default::default(),
                                source_fingerprints: Default::default(),
                            },
                        )
                        .unwrap();
                        let selection = resolve_diagnostic_platform(&environment, None).unwrap();
                        assert!(matches!(selection, ResolvedPlatform::Installed(_)));
                        let expected = if !has_dependencies {
                            EnvironmentRunnability::NoDependencies
                        } else if requires_cuda {
                            EnvironmentRunnability::Unsupported
                        } else {
                            EnvironmentRunnability::ByAccident
                        };
                        assert_eq!(
                            classify_resolved_platform_runnability(&environment, Some(&selection)),
                            expected
                        );
                        assert_eq!(
                            verify_resolved_platform(&environment, &selection).is_ok(),
                            !has_dependencies || !requires_cuda
                        );
                        if !has_dependencies {
                            verify_resolved_platform(
                                &environment,
                                &ResolvedPlatform::LockFallback(platform),
                            )
                            .unwrap();
                            assert!(
                                !workspace
                                    .pixi_dir()
                                    .join(pixi_consts::consts::ONE_TIME_MESSAGES_DIR)
                                    .join("runs-by-accident-default")
                                    .exists()
                            );
                        }
                    }
                }
            },
        );
    }

    // Regression test on the virtual packages so there is not accidental changes
    #[test]
    fn test_get_minimal_virtual_packages() {
        let platforms = vec![
            Subdir::NoArch,
            Subdir::Linux64,
            Subdir::LinuxAarch64,
            Subdir::LinuxPpc64le,
            Subdir::Osx64,
            Subdir::OsxArm64,
            Subdir::Win64,
        ];

        for platform in platforms {
            let pp = pixi_manifest::PixiPlatform::from_subdir(platform);
            let packages = solver_virtual_packages(&pp)
                .into_iter()
                .map(GenericVirtualPackage::from)
                .collect_vec();
            insta::with_settings!({snapshot_suffix => platform.as_str()}, {
                assert_debug_snapshot!(packages);
            });
        }
    }

    #[test]
    fn cached_run_platform_uses_persisted_detector_provenance_and_overrides() {
        use crate::environment::{EnvironmentFile, LockedEnvironmentHash, write_environment_file};
        use crate::host::HostDetection;
        use pixi_manifest::platform::host::platform_from_detected;
        use rattler_conda_types::{PackageName, Version};

        let subdir = Subdir::current().unwrap_or(Subdir::NoArch);
        for name in ["__cuda", "__test_detector_capability"] {
            let package_name: PackageName = name.parse().unwrap();
            let variable = format!(
                "CONDA_OVERRIDE_{}",
                name.trim_start_matches("__").to_uppercase()
            );
            let directory = tempfile::tempdir().unwrap();
            let manifest_path = directory.path().join("pixi.toml");
            let mut workspace = crate::Workspace::from_str(
                &manifest_path,
                &format!(
                    "[workspace]\nname = 'cached-provenance'\nchannels = []\nplatforms = ['{subdir}']\n[dependencies]\nfoo = '*'\n"
                ),
            )
            .unwrap();
            workspace.host = HostDetection::from_platform(
                platform_from_detected(
                    subdir,
                    vec![GenericVirtualPackage {
                        name: package_name.clone(),
                        version: Version::major(1),
                        build_string: BuildString::new_unchecked("0"),
                    }],
                )
                .unwrap(),
            )
            .into();
            let environment = workspace.default_environment();
            for declared in [false, true] {
                for recorded in [false, true] {
                    write_environment_file(
                        &environment.dir(),
                        EnvironmentFile {
                            manifest_path: manifest_path.clone(),
                            environment_name: environment.name().to_string(),
                            pixi_version: "test".to_string(),
                            environment_lock_file_hash: LockedEnvironmentHash::invalid(),
                            resolved_platform: Some(PlatformData::new(
                                subdir,
                                if declared {
                                    vec![GenericVirtualPackage {
                                        name: package_name.clone(),
                                        version: Version::major(3),
                                        build_string: BuildString::new_unchecked("0"),
                                    }]
                                } else {
                                    Vec::new()
                                },
                            )),
                            minimum_supported_platform: Some(RequiredPlatform::new(
                                subdir,
                                vec![
                                    MatchSpec::from_str(
                                        &format!("{name} >=3"),
                                        rattler_conda_types::ParseStrictness::Lenient,
                                    )
                                    .unwrap(),
                                ],
                                Vec::new(),
                            )),
                            detector_virtual_packages: if recorded {
                                [(
                                    package_name.clone(),
                                    Some(crate::host::DetectedVersion {
                                        version: Version::major(3),
                                        build_string: "0".to_string(),
                                    }),
                                )]
                                .into()
                            } else {
                                Default::default()
                            },
                            source_fingerprints: Default::default(),
                        },
                    )
                    .unwrap();
                    for (value, compatible) in [
                        (None, recorded),
                        (Some(""), false),
                        (Some("3"), true),
                        (Some("3=bad=build"), false),
                    ] {
                        temp_env::with_vars(
                            [("PIXI_OVERRIDE_PLATFORM", None), (variable.as_str(), value)],
                            || {
                                let platform = PixiPlatform::from_subdir(subdir);
                                let result = verify_resolved_platform(
                                    &environment,
                                    &ResolvedPlatform::Installed(&platform),
                                );
                                assert_eq!(
                                    result.is_ok(),
                                    compatible,
                                    "{name}, declared={declared}, recorded={recorded}, override={value:?}: {result:?}"
                                );
                            },
                        );
                    }
                }
            }
        }
    }

    /// Lock-fallback classification: a machine matching no declared platform
    /// runs the environment "by accident" when the lock-resolved minimum is
    /// satisfied, and not at all when it isn't.
    #[test]
    fn classify_runnability_falls_back_to_lock_minimum() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let manifest = format!(
            r#"
            [workspace]
            name = "demo"
            channels = []
            platforms = [{{ name = "gpu", subdir = "{current}", cuda = "99" }}]

            [dependencies]
            foo = "*"
            "#
        );
        let workspace =
            crate::Workspace::from_str(std::path::Path::new("pixi.toml"), &manifest).unwrap();
        let environment = workspace.default_environment();

        let lock = |depends: &str| {
            let source = format!(
                r#"version: 7
platforms:
- name: gpu
  subdir: {current}
  virtual-packages:
  - __cuda=99
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      gpu:
      - conda: https://conda.anaconda.org/conda-forge/{current}/foo-1.0-h0.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/{current}/foo-1.0-h0.conda
{depends}"#
            );
            rattler_lock::LockFile::from_str_with_base_directory(&source, None).unwrap()
        };

        // No lock file: nothing to fall back on.
        assert_eq!(
            classify_selection(&environment, None),
            EnvironmentRunnability::Unsupported,
        );
        // The resolved package needs no virtual packages: runs by accident.
        assert_eq!(
            classify_selection(&environment, Some(&lock(""))),
            EnvironmentRunnability::ByAccident,
        );
        // The resolved package needs a `__cuda` no machine provides.
        assert_eq!(
            classify_selection(&environment, Some(&lock("  depends:\n  - __cuda >=9999\n")),),
            EnvironmentRunnability::Unsupported,
        );
        assert_eq!(
            classify_selection(
                &environment,
                Some(&lock("  depends:\n  - __test_detector_capability >=3\n")),
            ),
            EnvironmentRunnability::Unsupported,
        );
    }

    /// `install_platform`'s fallback (the fix for an unsatisfied-but-unused
    /// system requirement): when no declared platform matches the host, the
    /// environment still resolves to the minimum-compatible platform as long as
    /// the resolved packages need none of the unsatisfied virtual packages.
    #[test]
    fn minimum_compatible_platform_ignores_unused_requirement() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let manifest = format!(
            r#"
            [workspace]
            name = "demo"
            channels = []
            platforms = [{{ name = "gpu", subdir = "{current}", cuda = "99" }}]
            "#
        );
        let workspace =
            crate::Workspace::from_str(std::path::Path::new("pixi.toml"), &manifest).unwrap();
        let environment = workspace.default_environment();

        let lock = |depends: &str| {
            let source = format!(
                r#"version: 7
platforms:
- name: gpu
  subdir: {current}
  virtual-packages:
  - __cuda=99
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      gpu:
      - conda: https://conda.anaconda.org/conda-forge/{current}/foo-1.0-h0.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/{current}/foo-1.0-h0.conda
{depends}"#
            );
            rattler_lock::LockFile::from_str_with_base_directory(&source, None).unwrap()
        };

        // The resolved package needs no virtual packages: fall back to the gpu
        // platform's subdir even though the host lacks `__cuda=99`.
        let selection = environment
            .select_platform(&environment.host(), Some(&lock("")))
            .expect("falls back to the minimum-compatible platform");
        assert!(matches!(selection, PlatformSelection::LockedOnly { .. }));
        assert_eq!(selection.platform().subdir(), current);

        // The resolved package needs a `__cuda` no machine provides: no
        // fallback, and the unmet requirement is surfaced.
        let error = environment
            .select_platform(
                &environment.host(),
                Some(&lock("  depends:\n  - __cuda >=9999\n")),
            )
            .expect_err("an unsatisfiable resolved requirement has no fallback");
        assert_eq!(error.skipped_platforms[0].platform.as_str(), "gpu");
    }

    /// An environment that resolved no packages at all (its subdir is absent
    /// from the lock-minimum map) needs no virtual packages, so it runs even
    /// when the host can't satisfy the declared requirement -- the fix for
    /// tasks in empty environments under an unsatisfiable system requirement.
    #[test]
    fn minimum_compatible_platform_runs_empty_environment() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let manifest = format!(
            r#"
            [workspace]
            name = "demo"
            channels = []
            platforms = [{{ name = "gpu", subdir = "{current}", cuda = "99" }}]
            "#
        );
        let workspace =
            crate::Workspace::from_str(std::path::Path::new("pixi.toml"), &manifest).unwrap();
        let environment = workspace.default_environment();

        let empty_lock = rattler_lock::LockFile::from_str_with_base_directory(
            r#"version: 7
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages: {}
packages: []
"#,
            None,
        )
        .unwrap();

        let selection = environment
            .select_platform(&environment.host(), Some(&empty_lock))
            .expect("an empty environment runs regardless of the declared requirement");
        assert!(matches!(selection, PlatformSelection::LockedOnly { .. }));
        assert_eq!(selection.platform().subdir(), current);
    }

    /// A machine-compatible declared platform classifies as "by design"
    /// without consulting any lock file.
    #[test]
    fn classify_runnability_by_design_via_declared_platform() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let manifest = format!(
            r#"
            [workspace]
            name = "demo"
            channels = []
            platforms = ["{current}"]

            [dependencies]
            foo = "*"
            "#
        );
        let workspace =
            crate::Workspace::from_str(std::path::Path::new("pixi.toml"), &manifest).unwrap();
        assert_eq!(
            classify_selection(&workspace.default_environment(), None),
            EnvironmentRunnability::ByDesign,
        );
    }

    /// An environment without dependencies classifies as "no dependencies"
    /// even when its declared platform demands virtual packages this machine
    /// lacks: nothing it installs can require them.
    #[test]
    fn classify_runnability_no_dependencies() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let manifest = format!(
            r#"
            [workspace]
            name = "demo"
            channels = []
            platforms = [{{ name = "gpu", subdir = "{current}", cuda = "99" }}]
            "#
        );
        let workspace =
            crate::Workspace::from_str(std::path::Path::new("pixi.toml"), &manifest).unwrap();
        assert_eq!(
            classify_selection(&workspace.default_environment(), None),
            EnvironmentRunnability::NoDependencies,
        );
    }

    /// Develop dependencies bring their own transitive packages into the
    /// prefix, so an environment declaring only those still has dependencies.
    #[test]
    fn classify_runnability_counts_dev_dependencies() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let manifest = format!(
            r#"
            [workspace]
            name = "demo"
            channels = []
            platforms = [{{ name = "gpu", subdir = "{current}", cuda = "99" }}]
            preview = ["pixi-build"]

            [dev]
            mypkg = {{ path = "mypkg" }}
            "#
        );
        let workspace =
            crate::Workspace::from_str(std::path::Path::new("pixi.toml"), &manifest).unwrap();
        assert_eq!(
            classify_selection(&workspace.default_environment(), None),
            EnvironmentRunnability::Unsupported,
        );
    }

    #[test]
    fn declared_cuda_overrides_default() {
        let pp = pixi_manifest::PixiPlatform::new(
            pixi_manifest::PixiPlatformName::try_from("gpu").unwrap(),
            Subdir::Linux64,
            vec![GenericVirtualPackage {
                name: rattler_conda_types::PackageName::try_from("__cuda").unwrap(),
                version: rattler_conda_types::Version::from_str(
                    "12.0",
                    rattler_conda_types::ParseStrictness::Strict,
                )
                .unwrap(),
                build_string: BuildString::new_unchecked("0"),
            }],
        )
        .unwrap();
        let packages = solver_virtual_packages(&pp);
        let cuda = packages
            .iter()
            .find_map(|vp| match vp {
                VirtualPackage::Cuda(c) => Some(c.version.clone()),
                _ => None,
            })
            .expect("__cuda should be present");
        assert_eq!(cuda.to_string(), "12.0");

        // A platform with no declared cuda should not emit a __cuda VP.
        let bare = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);
        assert!(
            !solver_virtual_packages(&bare)
                .iter()
                .any(|vp| matches!(vp, VirtualPackage::Cuda(_))),
            "bare subdir platform should not declare __cuda"
        );
    }

    #[test]
    fn declared_libc_picks_family_and_version() {
        let pp = pixi_manifest::PixiPlatform::new(
            pixi_manifest::PixiPlatformName::try_from("musl-host").unwrap(),
            Subdir::LinuxAarch64,
            vec![GenericVirtualPackage {
                name: rattler_conda_types::PackageName::try_from("__musl").unwrap(),
                version: rattler_conda_types::Version::from_str(
                    "1.2.4",
                    rattler_conda_types::ParseStrictness::Strict,
                )
                .unwrap(),
                build_string: BuildString::new_unchecked("0"),
            }],
        )
        .unwrap();
        let libc = solver_virtual_packages(&pp)
            .into_iter()
            .find_map(|vp| match vp {
                VirtualPackage::LibC(l) => Some(l),
                _ => None,
            })
            .expect("LibC VP should be present");
        assert_eq!(libc.family, "musl");
        assert_eq!(libc.version.to_string(), "1.2.4");
    }

    fn gvp(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: rattler_conda_types::PackageName::try_from(name).unwrap(),
            version: rattler_conda_types::Version::from_str(
                version,
                rattler_conda_types::ParseStrictness::Strict,
            )
            .unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    fn platform_data(subdir: Subdir, vps: Vec<GenericVirtualPackage>) -> PlatformData {
        PlatformData::new(subdir, vps)
    }

    /// The requirement side: match specs as a resolved package's `depends`
    /// spells them, not concrete virtual packages.
    fn required_platform(subdir: Subdir, specs: &[&str]) -> RequiredPlatform {
        RequiredPlatform::new(
            subdir,
            specs
                .iter()
                .map(|raw| {
                    MatchSpec::from_str(raw, rattler_conda_types::ParseStrictness::Lenient).unwrap()
                })
                .collect(),
            Vec::new(),
        )
    }

    #[test]
    fn classify_compatible_when_base_meets_resolution() {
        // Base provides cuda 12.4; resolution needs 12.0 and minimum 12.0.
        let resolved = platform_data(Subdir::Linux64, vec![gvp("__cuda", "12.0")]);
        let minimum = required_platform(Subdir::Linux64, &["__cuda >=12.0"]);
        let verdict = classify_run_platform(
            &[Subdir::Linux64],
            &[gvp("__cuda", "12.4")],
            &resolved,
            &minimum,
        );
        assert_eq!(verdict, RunPlatformVerdict::Compatible);
    }

    #[test]
    fn classify_only_minimum_when_below_resolution_but_meets_minimum() {
        let resolved = platform_data(Subdir::Linux64, vec![gvp("__cuda", "12.8")]);
        let minimum = required_platform(Subdir::Linux64, &["__cuda >=12"]);
        let verdict = classify_run_platform(
            &[Subdir::Linux64],
            &[gvp("__cuda", "12.4")],
            &resolved,
            &minimum,
        );
        assert_eq!(
            verdict,
            RunPlatformVerdict::OnlyMinimum(vec![gvp("__cuda", "12.8")])
        );
    }

    #[test]
    fn classify_wrong_amdgpu_architecture_against_package_requirements() {
        let required_arch = gvp("__amdgpu_arch", "9.0.10");
        let resolved = platform_data(
            Subdir::Linux64,
            vec![gvp("__amdgpu", "0"), required_arch.clone()],
        );
        let base = [gvp("__amdgpu", "0"), gvp("__amdgpu_arch", "9.0.11")];
        let minimum = required_platform(Subdir::Linux64, &["__amdgpu", "__amdgpu_arch ==9.0.10"]);

        assert_eq!(
            classify_run_platform(&[Subdir::Linux64], &base, &resolved, &minimum),
            RunPlatformVerdict::BelowMinimum(UnmetVirtualPackages {
                missing: Vec::new(),
                excluded: required_platform(Subdir::Linux64, &["__amdgpu_arch ==9.0.10"])
                    .requirements()
                    .to_vec(),
            })
        );

        let minimum = required_platform(Subdir::Linux64, &["__amdgpu"]);
        assert_eq!(
            classify_run_platform(&[Subdir::Linux64], &base, &resolved, &minimum),
            RunPlatformVerdict::Compatible
        );
    }

    #[test]
    fn resolution_gap_names_missing_virtual_package() {
        let base = PixiPlatformName::from(Subdir::Linux64);
        let gap = describe_resolution_gap(&base, None, &[gvp("__cuda", "12")], &[]);
        insta::assert_snapshot!(gap, @"requires cuda >=12, but this machine does not provide '__cuda'. The currently installed packages don't actually need it, so the environment still runs, but the next re-resolve (e.g. 'pixi update' or a change to the manifest) may install packages that do, which would no longer run on this machine.");
    }

    #[test]
    fn resolution_gap_names_too_low_virtual_package() {
        let base = PixiPlatformName::from(Subdir::Linux64);
        let gap = describe_resolution_gap(
            &base,
            None,
            &[gvp("__glibc", "2.28")],
            &[gvp("__glibc", "2.17")],
        );
        insta::assert_snapshot!(gap, @"requires glibc >=2.28, but this machine only provides '__glibc 2.17'. The currently installed packages don't actually need it, so the environment still runs, but the next re-resolve (e.g. 'pixi update' or a change to the manifest) may install packages that do, which would no longer run on this machine.");
    }

    #[test]
    fn resolution_gap_joins_multiple_requirements() {
        let base = PixiPlatformName::from(Subdir::Linux64);
        let gap = describe_resolution_gap(
            &base,
            None,
            &[gvp("__cuda", "12"), gvp("__glibc", "2.28")],
            &[gvp("__glibc", "2.17")],
        );
        insta::assert_snapshot!(gap, @"requires cuda >=12, glibc >=2.28, but this machine does not provide '__cuda' and only provides '__glibc 2.17'. The currently installed packages don't actually need them, so the environment still runs, but the next re-resolve (e.g. 'pixi update' or a change to the manifest) may install packages that do, which would no longer run on this machine.");
    }

    #[test]
    fn resolution_gap_reports_unrunnable_subdir() {
        let base = PixiPlatformName::from(Subdir::Linux64);
        let gap = describe_resolution_gap(&base, Some(Subdir::LinuxAarch64), &[], &[]);
        insta::assert_snapshot!(gap, @"was resolved for platform 'linux-aarch64', which this machine cannot run. The currently installed packages are compatible with 'linux-64', so the environment still runs, but the next re-resolve (e.g. 'pixi update' or a change to the manifest) may install packages that only run on 'linux-aarch64'.");
    }

    #[test]
    fn classify_below_minimum_reports_unmet() {
        // Base glibc 2.12 is below the 2.17 floor the installed packages need.
        let resolved = platform_data(Subdir::Linux64, vec![gvp("__glibc", "2.28")]);
        let minimum = required_platform(Subdir::Linux64, &["__glibc >=2.17"]);
        let verdict = classify_run_platform(
            &[Subdir::Linux64],
            &[gvp("__glibc", "2.12")],
            &resolved,
            &minimum,
        );
        match verdict {
            RunPlatformVerdict::BelowMinimum(unmet) => {
                assert_eq!(
                    unmet
                        .excluded
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                    vec!["__glibc >=2.17"]
                );
            }
            other => panic!("expected BelowMinimum, got {other:?}"),
        }
    }

    #[test]
    fn classify_custom_capability_only_checks_package_floor() {
        let name = "__test_detector_capability";
        let resolved = platform_data(Subdir::Linux64, vec![gvp(name, "4")]);
        let minimum = required_platform(Subdir::Linux64, &["__test_detector_capability >=3"]);
        let requirements = minimum.requirements().to_vec();
        for (capabilities, unmet) in [
            (
                vec![],
                UnmetVirtualPackages {
                    missing: requirements.clone(),
                    excluded: Vec::new(),
                },
            ),
            (
                vec![gvp(name, "2")],
                UnmetVirtualPackages {
                    missing: Vec::new(),
                    excluded: requirements,
                },
            ),
        ] {
            assert_eq!(
                classify_run_platform(&[Subdir::Linux64], &capabilities, &resolved, &minimum),
                RunPlatformVerdict::BelowMinimum(unmet),
            );
        }
        for version in ["3", "4"] {
            assert_eq!(
                classify_run_platform(
                    &[Subdir::Linux64],
                    &[gvp(name, version)],
                    &resolved,
                    &minimum
                ),
                RunPlatformVerdict::Compatible,
            );
        }
    }

    fn missing(specs: &[MatchSpec]) -> UnmetVirtualPackages<MatchSpec> {
        UnmetVirtualPackages {
            missing: specs.to_vec(),
            excluded: Vec::new(),
        }
    }

    #[test]
    fn run_platform_refusal_for_an_excluded_value_omits_overrides() {
        let error = RunPlatformUnsupportedError {
            environment: EnvironmentName::Default,
            platform: PixiPlatformName::from(Subdir::Linux64),
            subdir: Subdir::Linux64,
            failure: RunPlatformFailure::UnmetRequirements(UnmetVirtualPackages {
                missing: required_platform(Subdir::Linux64, &["__glibc >=2.28"])
                    .requirements()
                    .to_vec(),
                excluded: required_platform(Subdir::Linux64, &["__cuda >=12"])
                    .requirements()
                    .to_vec(),
            }),
        };
        insta::assert_snapshot!(error.help().unwrap(), @"The installed packages require virtual packages this platform does not provide: [__glibc >=2.28]. This platform provides virtual packages at values the installed packages exclude: [__cuda >=12]. Reinstall for this machine with 'pixi install', or select a compatible platform with '--platform'.");
    }

    #[test]
    fn run_platform_refusal_suggests_overrides_from_the_requirements() {
        let spec = |raw: &str| {
            MatchSpec::from_str(raw, rattler_conda_types::ParseStrictness::Lenient).unwrap()
        };
        let error = RunPlatformUnsupportedError {
            environment: EnvironmentName::Default,
            platform: PixiPlatformName::from(Subdir::Linux64),
            subdir: Subdir::Linux64,
            failure: RunPlatformFailure::UnmetRequirements(missing(&[
                spec("__glibc >=2.28"),
                spec("__cuda >=12"),
                spec("__unix"),
            ])),
        };
        let help = error
            .help()
            .expect("a refusal always explains itself")
            .to_string();

        // The requirements themselves, as written.
        assert!(
            help.contains("[__glibc >=2.28, __cuda >=12, __unix]"),
            "{help}"
        );
        // The remedies that actually fix the environment come first.
        assert!(help.contains("pixi install"), "{help}");
        // A value drawn from each requirement that has an override.
        assert!(help.contains("CONDA_OVERRIDE_GLIBC=2.28"), "{help}");
        assert!(help.contains("CONDA_OVERRIDE_CUDA=12"), "{help}");
        // `__unix` has no override, so it is named but not suggested.
        assert!(!help.contains("CONDA_OVERRIDE_UNIX"), "{help}");
    }

    #[test]
    fn run_platform_refusal_omits_the_override_section_when_useless() {
        let error = RunPlatformUnsupportedError {
            environment: EnvironmentName::Default,
            platform: PixiPlatformName::from(Subdir::Linux64),
            subdir: Subdir::Linux64,
            failure: RunPlatformFailure::UnmetRequirements(missing(&[MatchSpec::from_str(
                "__unix",
                rattler_conda_types::ParseStrictness::Lenient,
            )
            .unwrap()])),
        };
        let help = error
            .help()
            .expect("a refusal always explains itself")
            .to_string();
        assert!(!help.contains("e.g."), "{help}");
        assert!(help.contains("pixi install"), "{help}");
    }

    #[test]
    fn run_platform_refusal_omits_overrides_the_host_platform_ignores() {
        // Requirements whose override this host ignores, per CEP 30.
        let ignored_here: &[(&str, &str)] = if cfg!(target_os = "windows") {
            &[
                ("__osx", "CONDA_OVERRIDE_OSX"),
                ("__linux", "CONDA_OVERRIDE_LINUX"),
            ]
        } else if cfg!(target_os = "macos") {
            &[
                ("__win", "CONDA_OVERRIDE_WIN"),
                ("__linux", "CONDA_OVERRIDE_LINUX"),
            ]
        } else {
            &[
                ("__win", "CONDA_OVERRIDE_WIN"),
                ("__osx", "CONDA_OVERRIDE_OSX"),
            ]
        };

        for (name, env_var) in ignored_here {
            let error = RunPlatformUnsupportedError {
                environment: EnvironmentName::Default,
                platform: PixiPlatformName::from(Subdir::current().unwrap_or(Subdir::NoArch)),
                subdir: Subdir::current().unwrap_or(Subdir::NoArch),
                failure: RunPlatformFailure::UnmetRequirements(missing(&[MatchSpec::from_str(
                    name,
                    rattler_conda_types::ParseStrictness::Lenient,
                )
                .unwrap()])),
            };
            let help = error
                .help()
                .expect("a refusal always explains itself")
                .to_string();
            assert!(
                !help.contains(env_var),
                "{env_var} does nothing on this host, so suggesting it is a dead end:\n{help}"
            );
        }
    }

    #[test]
    fn classify_reports_an_unrunnable_subdir_rather_than_its_requirements() {
        let resolved = platform_data(Subdir::Osx64, vec![]);
        let minimum = required_platform(Subdir::Osx64, &["__osx >=11.0"]);
        let verdict = classify_run_platform(
            &[Subdir::Linux64],
            &[gvp("__osx", "13.0")],
            &resolved,
            &minimum,
        );
        assert_eq!(verdict, RunPlatformVerdict::UnrunnableSubdir(Subdir::Osx64));
    }

    #[test]
    fn run_platform_refusal_for_a_subdir_mismatch_names_the_subdir() {
        let error = RunPlatformUnsupportedError {
            environment: EnvironmentName::Default,
            platform: PixiPlatformName::from(Subdir::Linux64),
            subdir: Subdir::Linux64,
            failure: RunPlatformFailure::UnrunnableSubdir(Subdir::Osx64),
        };
        let help = error
            .help()
            .expect("a refusal always explains itself")
            .to_string();
        assert!(help.contains("installed for subdir 'osx-64'"), "{help}");
        assert!(help.contains("pixi install"), "{help}");
        // No virtual package is named, and no remedy that cannot work.
        assert!(!help.contains("virtual packages"), "{help}");
        assert!(!help.contains("CONDA_OVERRIDE"), "{help}");
        assert!(!help.contains("--platform"), "{help}");
    }

    #[test]
    fn classify_compatible_via_candidate_subdir() {
        // An emulated subdir (osx-64 among an osx-arm64 host's candidates) with
        // satisfied virtual packages is compatible.
        let resolved = platform_data(Subdir::Osx64, vec![gvp("__osx", "11.0")]);
        let minimum = required_platform(Subdir::Osx64, &[]);
        let verdict = classify_run_platform(
            &[Subdir::OsxArm64, Subdir::Osx64],
            &[gvp("__osx", "13.0")],
            &resolved,
            &minimum,
        );
        assert_eq!(verdict, RunPlatformVerdict::Compatible);
    }
}
