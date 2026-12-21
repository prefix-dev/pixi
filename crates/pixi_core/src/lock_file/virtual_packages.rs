use crate::host::{HostDetection, HostUndetected};
use crate::workspace::errors::spec_override_hint;
use fancy_display::FancyDisplay;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_manifest::{
    EnvironmentName, PixiPlatform, PixiPlatformName,
    platform::{format_virtual_package, solver_virtual_packages},
};
use pypi_modifiers::pypi_tags::{PyPITagError, get_tags_from_machine, is_python_record};
use rattler_conda_types::ParseMatchSpecError;
use rattler_conda_types::ParseStrictness::Lenient;
use rattler_conda_types::{GenericVirtualPackage, MatchSpec, Subdir, Version, VersionSpec};
use rattler_lock::{CondaPackageData, ConversionError, LockFile, PypiPackageData};
use std::collections::HashMap;
use std::str::FromStr;
use thiserror::Error;
use uv_distribution_filename::WheelFilename;

/// Remedy when this machine provides an excluded value. These errors only
/// carry help where Pixi reuses an installed platform, so reinstalling may
/// select another declared platform before anything needs declaring.
const REINSTALL_OR_AUTO_DETECT_HINT: &str = "Reinstall with 'pixi install' to select a \
    declared platform that fits this machine. If none fits, declare one with \
    `pixi workspace platform add --auto-detect` so that the lock file is solved for it.";

/// Remedy when this machine lacks a virtual package, see
/// [`REINSTALL_OR_AUTO_DETECT_HINT`].
const REINSTALL_HINT: &str =
    "Reinstall with 'pixi install' to select a declared platform that fits this machine";

/// The machine does not meet a virtual package that a locked package depends
/// on: it lacks it, or provides an excluded value.
#[derive(Debug, Error, Diagnostic)]
#[error("{msg}")]
pub struct VirtualPackageNotFoundError {
    msg: String,
    #[help]
    help: String,
}

impl VirtualPackageNotFoundError {
    /// `target` is the subdir the environment is being validated for.
    pub fn new(
        required_package: &MatchSpec,
        system_virtual_packages: &[GenericVirtualPackage],
        target: Subdir,
    ) -> Self {
        match provided_by(system_virtual_packages, required_package) {
            Some(provided) => Self {
                msg: format!(
                    "this machine provides '{}', which the locked requirement '{required_package}' excludes",
                    format_virtual_package(provided),
                ),
                help: REINSTALL_OR_AUTO_DETECT_HINT.to_string(),
            },
            None => Self {
                msg: format!("this machine does not provide '{required_package}'"),
                help: match spec_override_hint(required_package, target) {
                    Some(hint) => {
                        format!("{REINSTALL_HINT}, or mock it via the environment, e.g. `{hint}`.")
                    }
                    None => format!("{REINSTALL_HINT}."),
                },
            },
        }
    }
}

/// The machine provides a virtual package at a value that a locked package's
/// `constrains` excludes.
#[derive(Debug, Error, Diagnostic)]
#[error("this machine provides '{provided}', which the locked constraint '{constraint}' excludes")]
#[diagnostic(help("{}", REINSTALL_OR_AUTO_DETECT_HINT))]
pub struct VirtualPackageConstraintError {
    constraint: String,
    provided: String,
}

impl VirtualPackageConstraintError {
    pub fn new(constraint: &MatchSpec, provided: &GenericVirtualPackage) -> Self {
        Self {
            constraint: constraint.to_string(),
            provided: format_virtual_package(provided),
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
#[error("failed to validate that this machine meets the requirements of the environment")]
pub enum MachineValidationError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    VirtualPackageNotFound(#[from] VirtualPackageNotFoundError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    VirtualPackageConstraint(#[from] VirtualPackageConstraintError),

    #[error("couldn't get the virtual packages of this machine")]
    VirtualPackageDetectionError(#[from] HostUndetected),

    #[error(transparent)]
    RepodataConversionError(#[from] ConversionError),

    #[error("couldn't parse dependencies")]
    DependencyParsingError(#[from] ParseMatchSpecError),

    #[error("can't find environment '{0}'")]
    EnvironmentNotFound(String),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PyPITagError(#[from] PyPITagError),

    #[error("wheel '{0}' doesn't match the tags this machine supports: {1}")]
    WheelTagsMismatch(String, String),

    #[error("no python record found in the lock file for platform: {0}")]
    #[diagnostic(help = "add 'python' to the conda dependencies")]
    NoPythonRecordFound(PixiPlatformName),
}

/// What the resolved packages require from the host.
#[derive(Clone, Debug, Default)]
pub struct VirtualPackageRequirements {
    /// The host must provide a matching virtual package.
    pub depends: Vec<MatchSpec>,
    /// Applies only when the host provides the virtual package.
    pub constrains: Vec<MatchSpec>,
}

impl VirtualPackageRequirements {
    /// The requirements that `system` does not satisfy.
    pub(crate) fn unmet(
        &self,
        system: &[GenericVirtualPackage],
    ) -> UnmetVirtualPackages<MatchSpec> {
        let mut unmet =
            UnmetVirtualPackages::partition(unmet_requirements(&self.depends, system), |spec| {
                provided_by(system, spec).is_some()
            });
        // A constraint only binds a virtual package the machine provides.
        unmet
            .excluded
            .extend(unmet_constrains(&self.constrains, system));
        unmet
    }
}

/// Virtual packages a machine fails to meet, split by whether it provides them.
/// The split decides the remedy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmetVirtualPackages<T> {
    /// The machine does not provide the virtual package, e.g. a CI runner
    /// without a GPU: a `CONDA_OVERRIDE_*` variable can mock it.
    pub missing: Vec<T>,
    /// The machine provides the virtual package at an excluded value. Mocking
    /// another value would misdescribe the machine, so the remedy is to solve
    /// for it instead.
    pub excluded: Vec<T>,
}

impl<T> Default for UnmetVirtualPackages<T> {
    fn default() -> Self {
        Self {
            missing: Vec::new(),
            excluded: Vec::new(),
        }
    }
}

impl<T> UnmetVirtualPackages<T> {
    /// Splits `unmet` by whether the machine `provides` each one.
    pub(crate) fn partition(
        unmet: impl IntoIterator<Item = T>,
        provides: impl Fn(&T) -> bool,
    ) -> Self {
        let (excluded, missing) = unmet.into_iter().partition(|item| provides(item));
        Self { missing, excluded }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.excluded.is_empty()
    }

    /// The missing ones, then the excluded ones.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.missing.iter().chain(&self.excluded)
    }
}

/// Get the required virtual packages from dependency strings.
pub(crate) fn get_required_virtual_packages_from_depends(
    depends: &[&str],
) -> Result<Vec<MatchSpec>, MachineValidationError> {
    depends
        .iter()
        .filter(|dep| dep.starts_with("__"))
        .map(|dep| MatchSpec::from_str(dep, Lenient))
        .dedup()
        .collect::<Result<Vec<MatchSpec>, _>>()
        .map_err(MachineValidationError::DependencyParsingError)
}

/// The requirements in `specs` that `system` does not satisfy, in order.
pub(crate) fn unmet_requirements(
    specs: &[MatchSpec],
    system: &[GenericVirtualPackage],
) -> Vec<MatchSpec> {
    specs
        .iter()
        .filter(|spec| is_checked_virtual_package(spec))
        .filter(|spec| !system.iter().any(|provided| spec_matches(spec, provided)))
        .cloned()
        .collect()
}

/// Constraints only bind virtual packages present on the host.
pub(crate) fn unmet_constrains(
    specs: &[MatchSpec],
    system: &[GenericVirtualPackage],
) -> Vec<MatchSpec> {
    specs
        .iter()
        .filter(|spec| is_checked_virtual_package(spec))
        .filter(|spec| {
            system
                .iter()
                .any(|provided| spec.name.matches(&provided.name) && !spec_matches(spec, provided))
        })
        .cloned()
        .collect()
}

/// The virtual package `system` provides under the name `spec` matches, at any
/// value.
pub(crate) fn provided_by<'a>(
    system: &'a [GenericVirtualPackage],
    spec: &MatchSpec,
) -> Option<&'a GenericVirtualPackage> {
    system
        .iter()
        .find(|provided| spec.name.matches(&provided.name))
}

fn is_checked_virtual_package(spec: &MatchSpec) -> bool {
    // Archspec build strings describe CPU baselines, not exact host matches.
    spec.name.as_exact().is_some_and(|name| {
        name.as_normalized().starts_with("__") && name.as_normalized() != "__archspec"
    })
}

fn spec_matches(spec: &MatchSpec, provided: &GenericVirtualPackage) -> bool {
    spec.name.matches(&provided.name)
        && spec
            .version
            .as_ref()
            .is_none_or(|version| version.matches(&provided.version))
        && spec
            .build
            .as_ref()
            .is_none_or(|required| required.matches(provided.build_string.as_str()))
}

fn package_constrains(package: &CondaPackageData) -> &[String] {
    match package {
        CondaPackageData::Binary(data) => &data.package_record.constrains,
        CondaPackageData::Source(data) => data.constrains(),
    }
}

/// The version literal a virtual-package match spec mentions, ignoring its
/// operator. Specs with no version (a bare `__cuda`) yield `None`.
pub(crate) fn spec_version(spec: &VersionSpec) -> Option<&Version> {
    match spec {
        VersionSpec::Range(_, version) | VersionSpec::Exact(_, version) => Some(version),
        _ => None,
    }
}

/// Compute the virtual-package requirements for each subdir the environment was
/// resolved for: exactly the specs that some resolved dependency requires.
pub(crate) fn compute_required_virtual_package_specs(
    lock_file: &LockFile,
    environment_name: &EnvironmentName,
    declared_platforms: &[&PixiPlatform],
) -> HashMap<Subdir, VirtualPackageRequirements> {
    let Some(environment) = lock_file.environment(environment_name.as_str()) else {
        return HashMap::new();
    };

    let mut specs_by_subdir: HashMap<Subdir, (Vec<&str>, Vec<&str>)> = HashMap::new();

    for platform in declared_platforms {
        let lock_platform = super::resolve_lock_platform_for(environment.lock_file(), platform);
        let Some(conda_packages) = lock_platform.and_then(|p| environment.conda_packages(p)) else {
            continue;
        };
        let (depends, constrains) = specs_by_subdir.entry(platform.subdir()).or_default();
        for package in conda_packages {
            depends.extend(package.depends().iter().map(String::as_str));
            constrains.extend(package_constrains(package).iter().map(String::as_str));
        }
    }

    specs_by_subdir
        .into_iter()
        .map(|(subdir, (depends, constrains))| {
            (
                subdir,
                VirtualPackageRequirements {
                    depends: required_virtual_package_specs(&depends),
                    constrains: required_virtual_package_specs(&constrains),
                },
            )
        })
        .collect()
}

/// The virtual-package requirements some dependency in `depends` places on the
/// machine: the specs themselves, deduplicated and sorted so the recorded set is
/// stable.
///
/// The specs are kept verbatim rather than folded into one concrete virtual
/// package per name.
pub fn required_virtual_package_specs(depends: &[&str]) -> Vec<MatchSpec> {
    let Ok(specs) = get_required_virtual_packages_from_depends(depends) else {
        return Vec::new();
    };

    specs
        .into_iter()
        // A spec with a non-exact name matches nothing we can check.
        .filter(|spec| spec.name.as_exact().is_some())
        .map(|spec| (spec.to_string(), spec))
        .sorted_by(|(a, _), (b, _)| a.cmp(b))
        .dedup_by(|(a, _), (b, _)| a == b)
        .map(|(_, spec)| spec)
        .collect()
}

/// Get the wheel filenames from the lock file pypi package data
fn get_wheels_from_pypi_package_data(pypi_packages: Vec<PypiPackageData>) -> Vec<WheelFilename> {
    pypi_packages
        .into_iter()
        .map(|package| package.location().clone())
        .flat_map(|location| {
            if let Some(file_name) = location.file_name() {
                WheelFilename::from_str(file_name).ok()
            } else {
                tracing::debug!("No file name found for location: {:?}", location);
                None
            }
        })
        .collect_vec()
}

/// How host validation treats virtual packages whose value on this machine is
/// unknown, see [`HostDetection::is_unknown`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnknownNames {
    /// As absent: a new install needs every value it depends on.
    Absent,
    /// Not checked: an installed environment keeps running.
    Unchecked,
}

/// Validate that current machine has all the required virtual packages for the given environment
pub(crate) fn validate_system_meets_environment_requirements(
    lock_file: &LockFile,
    platform: &PixiPlatform,
    environment_name: &EnvironmentName,
    host: &HostDetection,
    unknown: UnknownNames,
) -> Result<bool, MachineValidationError> {
    // Early out if there are no packages in the lock file
    if lock_file.is_empty() {
        tracing::debug!("No packages in the lock file, skipping virtual package validation");
        return Ok(true);
    }

    // Get the environment from the lock file
    let environment = lock_file.environment(environment_name.as_str()).ok_or(
        MachineValidationError::EnvironmentNotFound(environment_name.as_str().to_string()),
    )?;

    // Retrieve all conda packages for the specified platform (both binary and source).
    let lock_platform = super::resolve_lock_platform_for(environment.lock_file(), platform);
    let conda_packages: Vec<&CondaPackageData> = lock_platform
        .and_then(|p| environment.conda_packages(p))
        .into_iter()
        .flatten()
        .collect();
    if conda_packages.is_empty() && !lock_platform.is_some_and(|p| environment.has_pypi_packages(p))
    {
        return Ok(true);
    }

    // Get depends from all packages (binary and source, including partial)
    let all_depends: Vec<&str> = conda_packages
        .iter()
        .flat_map(|data| data.depends())
        .map(|s| s.as_str())
        .collect_vec();
    let all_constrains: Vec<&str> = conda_packages
        .iter()
        .flat_map(|data| package_constrains(data))
        .map(String::as_str)
        .collect();

    // Get the virtual packages required by the conda records
    let known = |spec: &MatchSpec| {
        unknown == UnknownNames::Absent
            || spec
                .name
                .as_exact()
                .is_none_or(|name| !host.is_unknown(name.as_normalized()))
    };
    let required_virtual_packages = get_required_virtual_packages_from_depends(&all_depends)?
        .into_iter()
        .filter(known)
        .collect_vec();
    let constrained_virtual_packages = get_required_virtual_packages_from_depends(&all_constrains)?
        .into_iter()
        .filter(known)
        .collect_vec();

    // Find the python package record (needed for wheel tag validation below).
    // This works for binary and full source packages; partial source records
    // don't have a PackageRecord and are skipped.
    let python_record = conda_packages
        .iter()
        .filter_map(|data| data.record())
        .find(|record| is_python_record(record));

    tracing::debug!(
        "Required virtual packages of environment '{}': {}",
        environment_name.fancy_display(),
        required_virtual_packages
            .iter()
            .map(|spec| spec.to_string())
            .join(", "),
    );

    let host_platform = host.platform()?;
    let system_capabilities = host.capabilities();

    tracing::debug!(
        "Generic system virtual packages for env: '{}' : [{}]",
        environment_name.fancy_display(),
        system_capabilities
            .iter()
            .map(ToString::to_string)
            .join(", ")
    );

    // Check if all the required virtual conda packages match the system virtual packages.
    if let Some(unmet) = unmet_requirements(&required_virtual_packages, &system_capabilities)
        .into_iter()
        .next()
    {
        return Err(VirtualPackageNotFoundError::new(
            &unmet,
            &system_capabilities,
            platform.subdir(),
        )
        .into());
    }
    // A violated constraint always names a virtual package the machine provides.
    if let Some(constraint) = unmet_constrains(&constrained_virtual_packages, &system_capabilities)
        .into_iter()
        .next()
        && let Some(provided) = provided_by(&system_capabilities, &constraint)
    {
        return Err(VirtualPackageConstraintError::new(&constraint, provided).into());
    }

    // Check if the wheel tags match the system virtual packages if there are any
    if lock_platform.is_some_and(|p| environment.has_pypi_packages(p))
        && let Some(pypi_packages) = lock_platform.and_then(|p| environment.pypi_packages(p))
    {
        let python_record = python_record
            .ok_or_else(|| MachineValidationError::NoPythonRecordFound(platform.name().clone()))?;

        // Check if all the wheel tags match the system virtual packages
        let pypi_packages = pypi_packages.cloned().collect_vec();

        let wheels = get_wheels_from_pypi_package_data(pypi_packages);

        let wheel_platform = if unknown == UnknownNames::Unchecked {
            host.platform_for_cached_wheels()?
        } else {
            std::borrow::Cow::Borrowed(host_platform)
        };
        let system_virtual_packages = solver_virtual_packages(&wheel_platform);
        let uv_system_tags =
            get_tags_from_machine(&system_virtual_packages, platform, python_record)?;

        // Check if all the wheel tags match the system virtual packages
        for wheel in wheels {
            if !wheel.is_compatible(&uv_system_tags) {
                return Err(MachineValidationError::WheelTagsMismatch(
                    wheel.to_string(),
                    uv_system_tags.to_string(),
                ));
            }
            tracing::debug!("Wheel: {} matches the system", wheel);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod test {
    use super::*;
    use insta::assert_snapshot;
    use pixi_manifest::platform::host::platform_from_detected;
    use pixi_test_utils::format_diagnostic;
    use rattler_conda_types::package::DistArchiveIdentifier;
    use rattler_conda_types::{
        PackageName, PackageRecord, ParseStrictness, Subdir, package::BuildString,
    };
    use rattler_lock::{
        CondaBinaryData, CondaSourceData, PartialSourceMetadata, PlatformData, PlatformName,
        SourceMetadata, UrlOrPath,
    };
    use rattler_virtual_packages::{Override, VirtualPackage, VirtualPackageOverrides};
    use std::path::Path;
    use url::Url;

    fn host_from_overrides(overrides: VirtualPackageOverrides) -> HostDetection {
        let packages = VirtualPackage::detect(&overrides, None)
            .unwrap()
            .into_iter()
            .map(GenericVirtualPackage::from)
            .collect();
        HostDetection::from_platform(
            platform_from_detected(
                Subdir::current().expect("pixi runs on a known conda platform"),
                packages,
            )
            .unwrap(),
        )
    }

    #[test]
    fn test_get_minimal_virtual_packages() {
        let root_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lock_file_path =
            root_dir.join("../../tests/data/lock_files/cuda_virtual_dependency.lock");
        let lock_file = LockFile::from_path(&lock_file_path).unwrap();
        let platform = Subdir::Linux64;
        let env = lock_file.default_environment().unwrap();
        let lock_platform = lock_file.platform(&platform.to_string()).unwrap();
        let conda_packages = env
            .conda_packages(lock_platform)
            .unwrap()
            .collect::<Vec<_>>();

        let all_depends: Vec<&str> = conda_packages
            .iter()
            .flat_map(|data| data.depends())
            .map(|s| s.as_str())
            .collect();

        let virtual_matchspecs = get_required_virtual_packages_from_depends(&all_depends).unwrap();

        assert!(
            virtual_matchspecs
                .iter()
                .contains(&MatchSpec::from_str("__cuda >=12", Lenient).unwrap())
        );
    }

    #[test]
    fn test_spec_version() {
        assert_eq!(
            spec_version(&VersionSpec::from_str(">=12", Lenient).unwrap()),
            Some(&Version::from_str("12", ParseStrictness::Strict).unwrap()),
        );
        assert_eq!(
            spec_version(&VersionSpec::from_str("==12.0", Lenient).unwrap()),
            Some(&Version::from_str("12.0", ParseStrictness::Strict).unwrap()),
        );
        assert_eq!(spec_version(&VersionSpec::Any), None);
    }

    #[test]
    fn test_compute_required_virtual_package_specs() {
        let root_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lock_file_path =
            root_dir.join("../../tests/data/lock_files/cuda_virtual_dependency.lock");
        let lock_file = LockFile::from_path(&lock_file_path).unwrap();
        let declared = PixiPlatform::from_subdir(Subdir::Linux64);

        let required = compute_required_virtual_package_specs(
            &lock_file,
            &EnvironmentName::default(),
            &[&declared],
        );

        let specs = required
            .get(&Subdir::Linux64)
            .expect("linux-64 requirements");
        // Only depended-on virtual packages are present; subdir defaults are
        // not padded in (`__archspec` is a linux-64 default but never appears
        // in `depends`).
        assert_eq!(
            specs.depends.iter().map(ToString::to_string).collect_vec(),
            vec!["__cuda >=12"]
        );
    }

    #[test]
    fn test_required_specs_keep_a_versionless_spec_unconstrained() {
        let lock_source = r#"version: 7
platforms:
- name: linux-64
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/foo-1.0-h0.conda
packages:
- conda: https://conda.anaconda.org/conda-forge/linux-64/foo-1.0-h0.conda
  depends:
  - __cuda
"#;
        let lock_file = LockFile::from_str_with_base_directory(lock_source, None).unwrap();
        let declared = PixiPlatform::from_subdir(Subdir::Linux64);

        let required = compute_required_virtual_package_specs(
            &lock_file,
            &EnvironmentName::default(),
            &[&declared],
        );

        let specs = required
            .get(&Subdir::Linux64)
            .expect("linux-64 requirements");
        assert_eq!(
            specs.depends.iter().map(ToString::to_string).collect_vec(),
            vec!["__cuda"]
        );
        assert!(specs.depends[0].version.is_none());
    }

    #[test]
    fn test_required_specs_keep_every_distinct_constraint() {
        let depends = [
            "__glibc >=2.17",
            "__glibc >=2.28",
            "__archspec 1.* ^(x86_64_v3|skylake)$",
            // A duplicate of the first: recorded once.
            "__glibc >=2.17",
            // Not a virtual package: ignored entirely.
            "python >=3.12",
        ];
        let specs = required_virtual_package_specs(&depends);

        assert_eq!(
            specs.iter().map(ToString::to_string).collect_vec(),
            vec![
                "__archspec 1.*[build=\"^(x86_64_v3|skylake)$\"]",
                "__glibc >=2.17",
                "__glibc >=2.28",
            ]
        );
        // The build-string pattern survives as a pattern, not as a literal.
        assert!(matches!(
            specs[0].build,
            Some(rattler_conda_types::StringMatcher::Regex(_))
        ));
    }

    #[test]
    fn unmet_requirements_matches_the_spec_not_just_its_version() {
        let spec = |raw: &str| {
            MatchSpec::from_str(raw, rattler_conda_types::ParseStrictness::Lenient).unwrap()
        };
        let cuda = |v: &str| {
            vec![GenericVirtualPackage {
                name: rattler_conda_types::PackageName::try_from("__cuda").unwrap(),
                version: rattler_conda_types::Version::from_str(
                    v,
                    rattler_conda_types::ParseStrictness::Strict,
                )
                .unwrap(),
                build_string: BuildString::new_unchecked("0"),
            }]
        };

        // A lower bound behaves as before: any newer machine satisfies it.
        assert!(unmet_requirements(&[spec("__cuda >=12")], &cuda("12.4")).is_empty());
        assert_eq!(
            unmet_requirements(&[spec("__cuda >=12")], &cuda("11")).len(),
            1
        );

        // An exact pin is honored as a pin. The old `>=`-only comparison called
        // this satisfied.
        assert_eq!(
            unmet_requirements(&[spec("__cuda ==12")], &cuda("12.4")).len(),
            1
        );

        // A bare requirement only asks for presence.
        assert!(unmet_requirements(&[spec("__cuda")], &cuda("11")).is_empty());
        assert_eq!(unmet_requirements(&[spec("__cuda")], &[]).len(), 1);
    }

    #[test]
    fn unmet_requirements_checks_amdgpu_presence_and_exact_architecture() {
        let specs = required_virtual_package_specs(&["__amdgpu", "__amdgpu_arch ==9.0.10"]);
        let gpu = GenericVirtualPackage {
            name: PackageName::try_from("__amdgpu").unwrap(),
            version: Version::major(0),
            build_string: BuildString::new_unchecked("0"),
        };
        let arch = |version: &str| GenericVirtualPackage {
            name: PackageName::try_from("__amdgpu_arch").unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        };

        assert_eq!(unmet_requirements(&specs, &[]), specs);
        assert_eq!(
            unmet_requirements(&specs, std::slice::from_ref(&gpu)),
            required_virtual_package_specs(&["__amdgpu_arch ==9.0.10"])
        );
        assert_eq!(
            unmet_requirements(&specs, &[arch("9.0.10")]),
            required_virtual_package_specs(&["__amdgpu"])
        );
        assert!(unmet_requirements(&specs, &[gpu.clone(), arch("9.0.10")]).is_empty());
        for version in ["10.0.10", "9.1.10", "9.0.11"] {
            assert_eq!(
                unmet_requirements(&specs, &[gpu.clone(), arch(version)]),
                required_virtual_package_specs(&["__amdgpu_arch ==9.0.10"])
            );
        }
    }

    #[test]
    fn unmet_requirements_preserves_broader_amdgpu_package_specs() {
        let system = [
            GenericVirtualPackage {
                name: PackageName::try_from("__amdgpu").unwrap(),
                version: Version::major(0),
                build_string: BuildString::new_unchecked("0"),
            },
            GenericVirtualPackage {
                name: PackageName::try_from("__amdgpu_arch").unwrap(),
                version: Version::from_str("9.4.2", ParseStrictness::Strict).unwrap(),
                build_string: BuildString::new_unchecked("0"),
            },
        ];
        for raw in ["__amdgpu", "__amdgpu_arch", "__amdgpu_arch >=9.0.10,<10"] {
            let specs = required_virtual_package_specs(&[raw]);
            assert!(unmet_requirements(&specs, &system).is_empty(), "{raw}");
        }
        let specs = required_virtual_package_specs(&["__amdgpu_arch >=9.0.10,<9.4"]);
        assert_eq!(unmet_requirements(&specs, &system), specs);
    }

    #[test]
    fn unmet_requirements_preserves_archspec_compatibility() {
        let spec = |raw: &str| {
            MatchSpec::from_str(raw, rattler_conda_types::ParseStrictness::Lenient).unwrap()
        };
        let host = |microarchitecture: &str| {
            vec![GenericVirtualPackage {
                name: rattler_conda_types::PackageName::try_from("__archspec").unwrap(),
                version: rattler_conda_types::Version::major(1),
                build_string: BuildString::new_unchecked(microarchitecture),
            }]
        };

        // A specific host satisfies a baseline requirement...
        assert!(unmet_requirements(&[spec("__archspec 1 x86_64")], &host("zen5")).is_empty());
        // ...including through the CEP-29 regex spelling conda-forge's microarch
        // metapackages use, whose enumeration cannot know future CPUs.
        assert!(
            unmet_requirements(
                &[spec("__archspec 1.* ^(x86_64_v3|skylake)$")],
                &host("zen5")
            )
            .is_empty()
        );
        // A host that reports no microarchitecture at all is not a reason to
        // refuse either.
        assert!(unmet_requirements(&[spec("__archspec 1 x86_64")], &host("0")).is_empty());
        // Other virtual packages still have their build strings compared.
        let cuda = vec![GenericVirtualPackage {
            name: rattler_conda_types::PackageName::try_from("__cuda").unwrap(),
            version: rattler_conda_types::Version::major(12),
            build_string: BuildString::new_unchecked("real"),
        }];
        assert_eq!(
            unmet_requirements(&[spec("__cuda 12 other")], &cuda).len(),
            1
        );
    }

    #[test]
    fn custom_lock_requirements_use_detected_versions_and_builds() {
        let lock = lock_requiring("__test_detector_capability >=3,<4 detected");
        let platform = PixiPlatform::from_subdir(Subdir::Linux64);
        for (provided, compatible) in [
            (None, false),
            (Some(("2.9", "detected")), false),
            (Some(("3", "")), false),
            (Some(("3", "0")), false),
            (Some(("3", "other")), false),
            (Some(("3", "detected")), true),
            (Some(("3.5", "detected")), true),
            (Some(("4", "detected")), false),
        ] {
            let capabilities = provided
                .map(|(version, build)| GenericVirtualPackage {
                    name: "__test_detector_capability".parse().unwrap(),
                    version: version.parse().unwrap(),
                    build_string: BuildString::new_unchecked(build),
                })
                .into_iter()
                .collect();
            let host = HostDetection::from_platform(
                platform_from_detected(Subdir::Linux64, capabilities).unwrap(),
            );
            let result = validate_system_meets_environment_requirements(
                &lock,
                &platform,
                &EnvironmentName::default(),
                &host,
                UnknownNames::Absent,
            );
            if compatible {
                assert!(result.is_ok(), "{provided:?}: {result:?}");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(MachineValidationError::VirtualPackageNotFound(_))
                    ),
                    "{provided:?}: {result:?}",
                );
            }
        }
    }

    #[test]
    fn default_build_lock_requirements_match_builtin_and_custom_capabilities() {
        let platform = PixiPlatform::from_subdir(Subdir::Linux64);
        for name in ["__cuda", "__test_detector_capability"] {
            let lock = lock_requiring(&format!("{name} >=3,<4 0"));
            for (provided, compatible) in [
                (None, false),
                (Some(("2.9", "0")), false),
                (Some(("3", "0")), true),
                (Some(("3.5", "0")), true),
                (Some(("4", "0")), false),
                (Some(("3", "other")), false),
            ] {
                let capabilities = provided
                    .map(|(version, build)| GenericVirtualPackage {
                        name: name.parse().unwrap(),
                        version: version.parse().unwrap(),
                        build_string: BuildString::new_unchecked(build),
                    })
                    .into_iter()
                    .collect();
                let host = HostDetection::from_platform(
                    platform_from_detected(Subdir::Linux64, capabilities).unwrap(),
                );
                let result = validate_system_meets_environment_requirements(
                    &lock,
                    &platform,
                    &EnvironmentName::default(),
                    &host,
                    UnknownNames::Absent,
                );
                if compatible {
                    assert!(result.is_ok(), "{name} {provided:?}: {result:?}");
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(MachineValidationError::VirtualPackageNotFound(_))
                        ),
                        "{name} {provided:?}: {result:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn installed_prefixes_check_builtins_and_retain_unknown_custom_names() {
        let platform = PixiPlatform::from_subdir(Subdir::Linux64);
        let host = HostDetection::from_platform(
            platform_from_detected(Subdir::Linux64, Vec::new()).unwrap(),
        );
        for name in ["__cuda", "__glibc", "__test_detector_capability"] {
            let lock = lock_requiring(&format!("{name} >=3"));
            let result = validate_system_meets_environment_requirements(
                &lock,
                &platform,
                &EnvironmentName::default(),
                &host,
                UnknownNames::Unchecked,
            );
            if name == "__test_detector_capability" {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert!(
                    matches!(
                        result,
                        Err(MachineValidationError::VirtualPackageNotFound(_))
                    ),
                    "{name}: {result:?}"
                );
            }
            let names = std::collections::BTreeMap::from([(name.parse().unwrap(), None)]);
            let variable = format!(
                "CONDA_OVERRIDE_{}",
                name.trim_start_matches("__").to_uppercase()
            );
            temp_env::with_var(variable, None::<&str>, || {
                let cached = host.for_cached_run(&names, []);
                assert!(
                    validate_system_meets_environment_requirements(
                        &lock,
                        &platform,
                        &EnvironmentName::default(),
                        &cached,
                        UnknownNames::Unchecked,
                    )
                    .is_ok(),
                    "{name}"
                );
                assert!(
                    validate_system_meets_environment_requirements(
                        &lock,
                        &platform,
                        &EnvironmentName::default(),
                        &cached,
                        UnknownNames::Absent,
                    )
                    .is_err(),
                    "a new install must validate {name}"
                );
            });
        }
    }

    #[test]
    fn test_validate_virtual_packages() {
        let root_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lock_file_path =
            root_dir.join("../../tests/data/lock_files/cuda_virtual_dependency.lock");
        let lock_file = LockFile::from_path(&lock_file_path).unwrap();
        let platform = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);

        // Override the virtual package to a version that is not available on the system
        let mut overrides = VirtualPackageOverrides::default();
        overrides.cuda = Some(Override::String("12.0".to_string()));

        let result = validate_system_meets_environment_requirements(
            &lock_file,
            &platform,
            &EnvironmentName::default(),
            &host_from_overrides(overrides),
            UnknownNames::Absent,
        );
        assert!(result.is_ok(), "{result:?}");

        // Override the virtual package to a version that is not available on the system
        let mut overrides = VirtualPackageOverrides::default();
        overrides.cuda = Some(Override::String("11.0".to_string()));

        let result = validate_system_meets_environment_requirements(
            &lock_file,
            &platform,
            &EnvironmentName::default(),
            &host_from_overrides(overrides),
            UnknownNames::Absent,
        );
        assert!(result.is_err());
    }

    #[test]
    fn wheel_only_locks_require_a_python_record() {
        let lock = LockFile::from_str_with_base_directory(
            r#"version: 7
platforms:
- name: linux-64
environments:
  default:
    channels: []
    packages:
      linux-64:
      - pypi: https://example.com/foo-1.0-py3-none-any.whl
packages:
- pypi: https://example.com/foo-1.0-py3-none-any.whl
  name: foo
  version: '1.0'
"#,
            None,
        )
        .unwrap();
        let host = HostDetection::from_platform(
            platform_from_detected(Subdir::Linux64, Vec::new()).unwrap(),
        );
        let result = validate_system_meets_environment_requirements(
            &lock,
            &PixiPlatform::from_subdir(Subdir::Linux64),
            &EnvironmentName::default(),
            &host,
            UnknownNames::Absent,
        );
        assert!(matches!(
            result,
            Err(MachineValidationError::NoPythonRecordFound(_))
        ));
    }

    #[test]
    fn constraints_from_binary_full_and_partial_sources_bind_only_present_packages() {
        let mut record = PackageRecord::new(
            PackageName::new_unchecked("cuda-version"),
            Version::major(12),
            "0".parse().unwrap(),
        );
        record.subdir = "linux-64".to_owned();
        record.constrains = vec!["__cuda >=12".to_owned(), "python >=3".to_owned()];
        let source = |metadata| {
            CondaPackageData::Source(Box::new(CondaSourceData {
                location: UrlOrPath::Url(Url::parse("https://example.com/cuda-version").unwrap()),
                package_build_source: None,
                variants: Default::default(),
                identifier_hash: None,
                sources: Default::default(),
                source_data: Default::default(),
                metadata,
            }))
        };
        let packages = [
            CondaPackageData::Binary(Box::new(CondaBinaryData {
                package_record: record.clone(),
                location: UrlOrPath::Url(
                    Url::parse("https://example.com/cuda-version-12-0.conda").unwrap(),
                ),
                file_name: DistArchiveIdentifier::try_from_filename("cuda-version-12-0.conda")
                    .unwrap(),
                channel: None,
            })),
            source(SourceMetadata::Full(Box::new(record.clone()))),
            source(SourceMetadata::Partial(Box::new(PartialSourceMetadata {
                name: record.name,
                depends: Vec::new(),
                constrains: record.constrains,
                extra_depends: Default::default(),
                flags: Vec::new(),
                license: None,
                purls: None,
                run_exports: None,
            }))),
        ];
        let platform = PixiPlatform::from_subdir(Subdir::Linux64);
        for package in packages {
            let lock = lock_containing(package);
            let required = compute_required_virtual_package_specs(
                &lock,
                &EnvironmentName::default(),
                &[&platform],
            );
            let required = &required[&Subdir::Linux64];
            assert!(required.depends.is_empty());
            assert_eq!(
                required.constrains,
                required_virtual_package_specs(&["__cuda >=12"]),
            );
            for (version, compatible) in [(None, true), (Some("11.8"), false), (Some("12.4"), true)]
            {
                let capabilities = version
                    .map(|version| GenericVirtualPackage {
                        name: "__cuda".parse().unwrap(),
                        version: version.parse().unwrap(),
                        build_string: "0".parse().unwrap(),
                    })
                    .into_iter()
                    .collect();
                let host = HostDetection::from_platform(
                    platform_from_detected(Subdir::Linux64, capabilities).unwrap(),
                );
                for unknown in [UnknownNames::Absent, UnknownNames::Unchecked] {
                    let result = validate_system_meets_environment_requirements(
                        &lock,
                        &platform,
                        &EnvironmentName::default(),
                        &host,
                        unknown,
                    );
                    assert_eq!(
                        result.is_ok(),
                        compatible,
                        "{version:?} {unknown:?}: {result:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn violated_constraint_suggests_solving_for_this_machine() {
        let constraint = MatchSpec::from_str("__cuda >=12.8", ParseStrictness::Strict).unwrap();
        let cuda = GenericVirtualPackage {
            name: "__cuda".parse().unwrap(),
            version: "11.6".parse().unwrap(),
            build_string: BuildString::new_unchecked("0"),
        };
        let error = VirtualPackageConstraintError::new(&constraint, &cuda);
        assert_snapshot!(format_diagnostic(&error), @r"
          × this machine provides '__cuda=11.6', which the locked constraint '__cuda >=12.8' excludes
          help: Reinstall with 'pixi install' to select a declared platform that fits this machine. If none fits, declare one with `pixi workspace platform add --auto-detect` so that the lock file is solved
                for it.
        ");
    }

    #[test]
    fn constraints_match_builds_and_versions_but_exclude_archspec() {
        let specs = required_virtual_package_specs(&[
            "__cuda >=12 real",
            "__archspec 1.* ^(x86_64_v3|skylake)$",
        ]);
        let mut host = vec![
            GenericVirtualPackage {
                name: "__cuda".parse().unwrap(),
                version: Version::major(12),
                build_string: "other".parse().unwrap(),
            },
            GenericVirtualPackage {
                name: "__archspec".parse().unwrap(),
                version: Version::major(1),
                build_string: "zen5".parse().unwrap(),
            },
        ];
        assert!(unmet_constrains(&specs, &[]).is_empty());
        assert_eq!(
            unmet_constrains(&specs, &host),
            required_virtual_package_specs(&["__cuda >=12 real"]),
        );
        host[0].build_string = "real".parse().unwrap();
        assert!(unmet_constrains(&specs, &host).is_empty());
    }

    /// Build a single-package linux-64 lock file whose lone conda package
    /// carries `depends`, used to drive the required-virtual-package check.
    fn lock_requiring(depends: &str) -> LockFile {
        let mut record = PackageRecord::new(
            PackageName::new_unchecked("needs-libc"),
            Version::from_str("1.0", ParseStrictness::Strict).unwrap(),
            "0".parse().unwrap(),
        );
        record.subdir = "linux-64".to_string();
        record.depends = vec![depends.to_string()];
        let package = CondaPackageData::Binary(Box::new(CondaBinaryData {
            package_record: record,
            location: UrlOrPath::Url(
                Url::parse("https://example.com/needs-libc-1.0-0.conda").unwrap(),
            ),
            file_name: DistArchiveIdentifier::try_from_filename("needs-libc-1.0-0.conda").unwrap(),
            channel: None,
        }));
        lock_containing(package)
    }

    fn lock_containing(package: CondaPackageData) -> LockFile {
        let mut builder = LockFile::builder()
            .with_platforms(vec![PlatformData {
                name: PlatformName::try_from("linux-64").unwrap(),
                subdir: Subdir::Linux64,
                virtual_packages: vec![],
            }])
            .unwrap();
        builder.set_channels("default", Vec::<rattler_lock::Channel>::new());
        builder.set_options("default", rattler_lock::SolveOptions::default());
        builder
            .add_conda_package("default", "linux-64", package)
            .unwrap();
        builder.finish()
    }

    /// `__musl`/`__eglibc` are verified at run-time like `__glibc`, not silently
    /// skipped. Forcing the libc slot to glibc means the host never reports
    /// `__musl`, so a musl-requiring environment must fail verification
    /// regardless of the test machine.
    #[test]
    fn musl_requirement_is_verified_not_skipped() {
        let lock_file = lock_requiring("__musl >=1.2");
        let platform = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);
        let mut overrides = VirtualPackageOverrides::default();
        overrides.libc = Some(Override::String("2.28".to_string()));

        let result = validate_system_meets_environment_requirements(
            &lock_file,
            &platform,
            &EnvironmentName::default(),
            &host_from_overrides(overrides),
            UnknownNames::Absent,
        );
        assert!(
            matches!(
                result,
                Err(MachineValidationError::VirtualPackageNotFound(_))
            ),
            "{result:?}"
        );
    }

    #[test]
    fn cached_wheel_tags_retain_detector_values_without_skipping_abi_or_architecture() {
        use crate::host::DetectedVersion;
        use std::collections::BTreeMap;

        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/data/lock_files/pypi-numpy.lock");
        let source = fs_err::read_to_string(path).unwrap();
        let lock = LockFile::from_str_with_base_directory(&source, None).unwrap();
        let platform = PixiPlatform::from_subdir(Subdir::Linux64);
        let provenance = BTreeMap::from([(
            "__glibc".parse().unwrap(),
            Some(DetectedVersion {
                version: "2.17".parse().unwrap(),
                build_string: "0".to_string(),
            }),
        )]);
        for builtin_version in [None, Some("2.10")] {
            let packages = builtin_version
                .map(|version| GenericVirtualPackage {
                    name: "__glibc".parse().unwrap(),
                    version: version.parse().unwrap(),
                    build_string: BuildString::new_unchecked("0"),
                })
                .into_iter()
                .collect();
            let host = HostDetection::from_platform(
                platform_from_detected(Subdir::Linux64, packages).unwrap(),
            );
            for (value, compatible) in [
                (None, true),
                (Some(""), false),
                (Some("2.10"), false),
                (Some("2.17"), true),
            ] {
                temp_env::with_var("CONDA_OVERRIDE_GLIBC", value, || {
                    let cached = host.for_cached_run(&provenance, []);
                    let result = validate_system_meets_environment_requirements(
                        &lock,
                        &platform,
                        &EnvironmentName::default(),
                        &cached,
                        UnknownNames::Unchecked,
                    );
                    assert_eq!(result.is_ok(), compatible, "{value:?}: {result:?}");
                });
            }
            temp_env::with_var("CONDA_OVERRIDE_GLIBC", None::<&str>, || {
                let cached = host.for_cached_run(&provenance, []);
                assert!(
                    validate_system_meets_environment_requirements(
                        &lock,
                        &platform,
                        &EnvironmentName::default(),
                        &cached,
                        UnknownNames::Absent,
                    )
                    .is_err(),
                    "new installs must use actual values"
                );
                assert!(
                    validate_system_meets_environment_requirements(
                        &lock,
                        &platform,
                        &EnvironmentName::default(),
                        &host,
                        UnknownNames::Unchecked,
                    )
                    .is_err(),
                    "old metadata must not invent detector values"
                );
                for (old, new) in [
                    (
                        "cp313-cp313-manylinux_2_17_x86_64",
                        "cp312-cp312-manylinux_2_17_x86_64",
                    ),
                    (
                        "manylinux_2_17_x86_64.manylinux2014_x86_64",
                        "manylinux_2_17_aarch64.manylinux2014_aarch64",
                    ),
                ] {
                    let incompatible =
                        LockFile::from_str_with_base_directory(&source.replace(old, new), None)
                            .unwrap();
                    let result = validate_system_meets_environment_requirements(
                        &incompatible,
                        &platform,
                        &EnvironmentName::default(),
                        &cached,
                        UnknownNames::Unchecked,
                    );
                    assert!(
                        matches!(result, Err(MachineValidationError::WheelTagsMismatch(_, _))),
                        "{new}: {result:?}"
                    );
                }
            });
        }
    }

    #[test]
    fn test_validate_wheel_tags() {
        let root_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lock_file_path = root_dir.join("../../tests/data/lock_files/pypi-numpy.lock");
        let lock_file = LockFile::from_path(&lock_file_path).unwrap();
        let platform = pixi_manifest::PixiPlatform::from_subdir(
            Subdir::current().expect("pixi runs on a known conda platform"),
        );

        // To high version for the wheel, which is fine as we assume backwards compatibility
        let mut overrides = VirtualPackageOverrides::default();
        overrides.osx = Some(Override::String("15.1".to_string()));
        overrides.libc = Some(Override::String("2.9999".to_string()));

        let result = validate_system_meets_environment_requirements(
            &lock_file,
            &platform,
            &EnvironmentName::default(),
            &host_from_overrides(overrides),
            UnknownNames::Absent,
        );
        assert!(result.is_ok(), "{result:?}");

        // To low version for the wheel
        let mut overrides = VirtualPackageOverrides::default();
        overrides.osx = Some(Override::String("13.0".to_string()));
        overrides.libc = Some(Override::String("2.10".to_string()));

        let result = validate_system_meets_environment_requirements(
            &lock_file,
            &platform,
            &EnvironmentName::default(),
            &host_from_overrides(overrides),
            UnknownNames::Absent,
        );
        if Subdir::current()
            .expect("pixi runs on a known conda platform")
            .is_unix()
        {
            assert!(
                matches!(result, Err(MachineValidationError::WheelTagsMismatch(_, _))),
                "{result:?}"
            );
        } else {
            // It's hard to make the wheels fail on windows
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[test]
    fn test_virtual_package_not_found_error() {
        // Create a test MatchSpec for glibc
        let spec = MatchSpec::from_str("__glibc >= 2.28", ParseStrictness::Strict).unwrap();

        // Define some available virtual packages
        let libc = GenericVirtualPackage {
            name: "__glibc".parse().unwrap(),
            version: "2.17".parse().unwrap(),
            build_string: BuildString::new_unchecked("0"),
        };
        let cuda = GenericVirtualPackage {
            name: "__cuda".parse().unwrap(),
            version: "11.8".parse().unwrap(),
            build_string: BuildString::new_unchecked("0"),
        };
        let osx = GenericVirtualPackage {
            name: "__osx".parse().unwrap(),
            version: "10.14".parse().unwrap(),
            build_string: BuildString::new_unchecked("0"),
        };
        let system_virtual_packages = vec![libc, cuda, osx];

        let error1 =
            VirtualPackageNotFoundError::new(&spec, &system_virtual_packages, Subdir::Linux64);

        // Create a test MatchSpec for unix which doesn't have an override
        let spec = MatchSpec::from_str("__unix >= 1.2.3", ParseStrictness::Strict).unwrap();
        let error2 =
            VirtualPackageNotFoundError::new(&spec, &system_virtual_packages, Subdir::Linux64);

        assert_snapshot!(format!(
            "Provided at an excluded version:\n{}\nMissing, without an override:\n{}",
            format_diagnostic(&error1),
            format_diagnostic(&error2)
        ));
    }
    #[test]
    fn test_virtual_package_not_found_error_with_overrides() {
        // Each override is checked on a target that honors it.
        let overrides = vec![
            (
                "__glibc >= 2.17",
                Subdir::Linux64,
                "`CONDA_OVERRIDE_GLIBC=2.17`",
            ),
            (
                "__cuda >= 12.0",
                Subdir::Linux64,
                "`CONDA_OVERRIDE_CUDA=12.0`",
            ),
            (
                "__osx >= 10.15",
                Subdir::Osx64,
                "`CONDA_OVERRIDE_OSX=10.15`",
            ),
        ];

        let system_virtual_packages: Vec<GenericVirtualPackage> = vec![];

        for (spec, target, msg) in overrides {
            let error = VirtualPackageNotFoundError::new(
                &MatchSpec::from_str(spec, ParseStrictness::Strict).unwrap(),
                &system_virtual_packages,
                target,
            );
            assert!(error.help.contains(msg), "{}", error.help);
        }

        // The same `__osx` requirement on a linux target suggests nothing:
        // CEP 30 has `CONDA_OVERRIDE_OSX` ignored unless the target is `osx-*`.
        let error = VirtualPackageNotFoundError::new(
            &MatchSpec::from_str("__osx >= 10.15", ParseStrictness::Strict).unwrap(),
            &system_virtual_packages,
            Subdir::Linux64,
        );
        assert!(!error.help.contains("CONDA_OVERRIDE"), "{}", error.help);
    }

    #[test]
    fn test_archspec_skip() {
        let root_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let lock_file_path = root_dir.join("../../tests/data/lock_files/archspec.lock");
        let lock_file = LockFile::from_path(&lock_file_path).unwrap();
        let platform = pixi_manifest::PixiPlatform::from_subdir(Subdir::Linux64);

        let mut overrides = VirtualPackageOverrides::default();
        overrides.libc = Some(Override::String("2.17".to_string()));

        // validate that the archspec is skipped
        validate_system_meets_environment_requirements(
            &lock_file,
            &platform,
            &EnvironmentName::default(),
            &host_from_overrides(overrides),
            UnknownNames::Absent,
        )
        .unwrap();
    }

    #[test]
    fn missing_unix_requirement_is_rejected() {
        let required = [MatchSpec::from_str("__unix", Lenient).unwrap()];
        assert_eq!(unmet_requirements(&required, &[]), required);
    }
}
