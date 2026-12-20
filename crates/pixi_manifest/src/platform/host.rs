//! What this machine looks like as a [`PixiPlatform`].
//!
//! Two questions about the local machine that must not be confused:
//!
//! * *the platform we target* -- [`host_subdir`], which honors
//!   `PIXI_OVERRIDE_PLATFORM`. Everything that selects, solves, or installs an
//!   environment goes through it.
//! * *the machine we execute on* -- [`Subdir::current`], which is right only
//!   where pixi is about to run or build something locally (source builds
//!   cannot cross-compile, and the build backends run on the real host).
//!
//! Two platform constructors sit on top of the subdir: [`host_baseline`]
//! describes it the way pixi assumes it, [`detect_host`] describes the machine
//! the way it is. Both apply `CONDA_OVERRIDE_*`.

use std::fmt::Write;
use std::path::Path;

use rattler_conda_types::{GenericVirtualPackage, Subdir, Version, package::BuildString};
use rattler_virtual_packages::{
    AmdGpu, AmdGpuArch, Archspec, Cuda, CudaArch, DetectVirtualPackageError, EnvOverride, LibC,
    Linux, Osx, Override, VirtualPackageOverrides, VirtualPackages, Windows,
};
use xxhash_rust::xxh3::xxh3_128;

use super::{
    PixiPlatform, PixiPlatformError, PixiPlatformName, PixiPlatformNameError,
    VirtualPackageRecords, candidate_subdirs, check_gpu_arch_coupling,
};

/// A host platform could not be determined.
#[derive(Debug, thiserror::Error)]
pub enum HostDetectionError {
    #[error("failed to detect the virtual packages of this machine")]
    Detect(#[from] DetectVirtualPackageError),

    #[error(transparent)]
    Platform(#[from] PixiPlatformError),
}

/// The subdir pixi treats as this machine's, honoring `PIXI_OVERRIDE_PLATFORM`.
///
/// This is *the platform we target*. Use it everywhere pixi selects, solves,
/// or installs an environment. Reach for [`Subdir::current`] only where pixi
/// is about to run or build something on this machine for real.
///
/// Only `PIXI_OVERRIDE_PLATFORM` is read here, so an invalid `CONDA_OVERRIDE_*`
/// goes unwarned until the virtual packages are built.
pub fn host_subdir() -> Subdir {
    std::env::var(pixi_consts::consts::PIXI_OVERRIDE_PLATFORM)
        .ok()
        .and_then(|value| match value.parse::<Subdir>() {
            Ok(platform) => Some(platform),
            Err(_) => {
                tracing::warn!("Invalid value for PIXI_OVERRIDE_PLATFORM='{value}', ignoring.");
                None
            }
        })
        .or_else(Subdir::current)
        .expect("pixi runs on a known conda platform")
}

/// Whether `PIXI_OVERRIDE_PLATFORM` targets a subdir other than this
/// machine's. An unset, invalid, or native value is no foreign target.
pub fn platform_override_is_foreign() -> bool {
    host_subdir() != Subdir::current().expect("pixi runs on a known conda platform")
}

/// What a `CONDA_OVERRIDE_*` variable says about the virtual package it
/// governs.
#[derive(Clone)]
enum VersionOverride {
    /// Unset, unusable, or a package no variable governs: leave the detected
    /// package as it is.
    Untouched,

    /// Set empty: this machine does not have the package at all.
    Disabled,

    /// Set to a version: use it, and add the package if nothing detected it.
    Pinned(Version),
}

impl VersionOverride {
    /// The version this override introduces, if it introduces one.
    fn pinned(&self) -> Option<Version> {
        match self {
            VersionOverride::Pinned(version) => Some(version.clone()),
            VersionOverride::Untouched | VersionOverride::Disabled => None,
        }
    }
}

/// Read the `CONDA_OVERRIDE_*` variable that governs `T`.
///
/// The variable name and the parsing rules both hang off the type, so `T` is
/// what selects the slot. `to_version` is a parameter only because the version
/// field is not part of the trait: `Windows` carries an optional one where the
/// rest carry a plain [`Version`].
///
/// An unusable value warns rather than being dropped on the floor: pixi applies
/// these itself, so nothing else would tell the user their override was
/// ignored.
fn version_override<T: EnvOverride>(to_version: impl Fn(T) -> Version) -> VersionOverride {
    if std::env::var_os(T::DEFAULT_ENV_NAME).is_none() {
        return VersionOverride::Untouched;
    }
    match T::detect_with_fallback(&Override::DefaultEnvVar, || Ok(None)) {
        Ok(Some(value)) => VersionOverride::Pinned(to_version(value)),
        Ok(None) => VersionOverride::Disabled,
        Err(error) => {
            tracing::warn!("Ignoring {}: {error}", T::DEFAULT_ENV_NAME);
            VersionOverride::Untouched
        }
    }
}

/// Whether `subdir` can carry the OS-specific virtual package `name` at all.
/// Mirrors the per-platform gating in rattler's `detect_for_platform`; every
/// other slot (`__cuda`, `__archspec`, ...) is valid on any subdir.
fn carried_by_subdir(name: &str, subdir: Subdir) -> bool {
    match name {
        "__osx" => subdir.is_osx(),
        "__win" => subdir.is_windows(),
        "__linux" | "__glibc" | "__musl" | "__eglibc" => subdir.is_linux(),
        _ => true,
    }
}

/// Apply `CONDA_OVERRIDE_*` to `packages`, with rattler's semantics: unset
/// keeps the detected version, a value replaces it (adding the package if
/// nothing detected it), and an empty value removes the package entirely.
///
/// Unlike detecting with [`VirtualPackageOverrides::from_env`], this validates
/// per slot and warns rather than failing on a single unparsable value.
///
/// `subdir` is the platform being described, and an override only introduces a
/// package that subdir can carry: `CONDA_OVERRIDE_OSX` does not put `__osx` on
/// a win-64 target, the same way rattler's `detect_for_platform` filters.
pub fn apply_conda_overrides(packages: &mut Vec<GenericVirtualPackage>, subdir: Subdir) {
    // Read each variable once, so a bad value is reported once rather than
    // per pass below.
    let cuda = version_override::<Cuda>(|cuda| cuda.version);
    let linux = version_override::<Linux>(|linux| linux.version);
    let osx = version_override::<Osx>(|osx| osx.version);
    let cuda_arch = version_override::<CudaArch>(|arch| arch.version);
    // `__amdgpu` is presence-only, so a set override always pins version 0.
    let amdgpu = version_override::<AmdGpu>(|AmdGpu| Version::major(0));
    let amdgpu_arch = version_override::<AmdGpuArch>(|arch| arch.version);
    // `Windows::parse_version` always fills the version in, so the fallback
    // only covers the unreachable `None` arm of rattler's optional field.
    let win = version_override::<Windows>(|win| win.version.unwrap_or_else(|| Version::major(0)));

    packages.retain_mut(|package| {
        let outcome = match package.name.as_normalized() {
            "__cuda" => cuda.clone(),
            "__cuda_arch" => cuda_arch.clone(),
            "__amdgpu" => amdgpu.clone(),
            "__amdgpu_arch" => amdgpu_arch.clone(),
            "__linux" => linux.clone(),
            "__osx" => osx.clone(),
            "__win" => win.clone(),
            // The libc family is handled by `apply_glibc_override` below, since
            // the single glibc env var must not rewrite `__musl`/`__eglibc`.
            _ => VersionOverride::Untouched,
        };
        match outcome {
            VersionOverride::Pinned(version) => {
                package.version = version;
                true
            }
            VersionOverride::Disabled => false,
            VersionOverride::Untouched => true,
        }
    });

    // Overrides can introduce packages the machine lacks (`CONDA_OVERRIDE_CUDA`
    // without a GPU), matching rattler; the `Ok(None)` fallback adds only set vars.
    // `carried_by_subdir` keeps an override from inventing an OS package the
    // target can't have, the way rattler gates the same slots on the platform.
    let mut add_missing = |name: &str, version: Option<Version>| {
        let Some(version) = version else { return };
        if !carried_by_subdir(name, subdir) {
            return;
        }
        if packages.iter().any(|p| p.name.as_normalized() == name) {
            return;
        }
        packages.push(GenericVirtualPackage {
            name: name.parse().expect("static virtual package name is valid"),
            version,
            build_string: BuildString::new_unchecked("0"),
        });
    };

    add_missing("__cuda", cuda.pinned());
    add_missing("__cuda_arch", cuda_arch.pinned());
    add_missing("__amdgpu", amdgpu.pinned());
    add_missing("__amdgpu_arch", amdgpu_arch.pinned());
    add_missing("__osx", osx.pinned());
    add_missing("__linux", linux.pinned());
    add_missing("__win", win.pinned());

    // CEP couples each GPU architecture to its device: `__cuda_arch` is
    // meaningless without a driver and `__amdgpu_arch` without an AMD GPU, and
    // rattler drops them the same way in `VirtualPackages::detect`.
    for (device, arch) in [("__cuda", "__cuda_arch"), ("__amdgpu", "__amdgpu_arch")] {
        if !packages.iter().any(|p| p.name.as_normalized() == device) {
            packages.retain(|p| p.name.as_normalized() != arch);
        }
    }

    // AMD GPU architectures are meaningful only when AMD GPU presence is
    // available, matching rattler's detection and override behavior.
    if !packages
        .iter()
        .any(|p| p.name.as_normalized() == "__amdgpu")
    {
        packages.retain(|p| p.name.as_normalized() != "__amdgpu_arch");
    }

    apply_glibc_override(packages, subdir);
    apply_archspec_override(packages);
}

/// Apply `CONDA_OVERRIDE_ARCHSPEC` to `packages`: unset leaves the detected
/// `__archspec` untouched, an empty value removes it, and a microarchitecture
/// name (or `0` for "unknown") replaces or inserts it.
///
/// Unknown names are rejected by [`Archspec::parse_version`] and ignored with a
/// warning.
fn apply_archspec_override(packages: &mut Vec<GenericVirtualPackage>) {
    if std::env::var_os(Archspec::DEFAULT_ENV_NAME).is_none() {
        return;
    }
    let overridden = match Archspec::detect_with_fallback(&Override::DefaultEnvVar, || Ok(None)) {
        Ok(overridden) => overridden,
        Err(error) => {
            tracing::warn!("Ignoring {}: {error}", Archspec::DEFAULT_ENV_NAME);
            return;
        }
    };

    // Set empty: no `__archspec` at all.
    let Some(overridden) = overridden else {
        packages.retain(|p| p.name.as_normalized() != "__archspec");
        return;
    };
    // CEP 30 reserves version 0 for a build string that echoes the subdir
    // architecture. So replace version as well as build string.
    let overridden = GenericVirtualPackage::from(overridden);
    match packages
        .iter_mut()
        .find(|p| p.name.as_normalized() == "__archspec")
    {
        Some(existing) => *existing = overridden,
        None => packages.push(overridden),
    }
}

/// Apply `CONDA_OVERRIDE_GLIBC` (rattler's only libc slot) to `packages`. The
/// glibc env var governs glibc alone: unset leaves libc packages untouched, an
/// empty value removes `__glibc`, and a concrete version pins
/// `__glibc=<version>=0` and drops `__musl`/`__eglibc` (one libc family
/// applies).
fn apply_glibc_override(packages: &mut Vec<GenericVirtualPackage>, subdir: Subdir) {
    // Read the variable rattler would and reuse its empty-vs-version parsing.
    let Ok(value) = std::env::var(LibC::DEFAULT_ENV_NAME) else {
        return;
    };
    if !carried_by_subdir("__glibc", subdir) {
        return;
    }
    match LibC::parse_version_opt(&value) {
        // `CONDA_OVERRIDE_GLIBC=""`: drop `__glibc`, leave `__musl`/`__eglibc`.
        Ok(None) => packages.retain(|p| p.name.as_normalized() != "__glibc"),
        // `CONDA_OVERRIDE_GLIBC=<version>`: glibc becomes the active libc.
        Ok(Some(libc)) => {
            packages.retain(|p| !matches!(p.name.as_normalized(), "__musl" | "__eglibc"));
            if let Some(glibc) = packages
                .iter_mut()
                .find(|p| p.name.as_normalized() == "__glibc")
            {
                glibc.version = libc.version;
                glibc.build_string = BuildString::new_unchecked("0");
            } else {
                packages.push(GenericVirtualPackage {
                    name: "__glibc"
                        .parse()
                        .expect("static virtual package name is valid"),
                    version: libc.version,
                    build_string: BuildString::new_unchecked("0"),
                });
            }
        }
        // Unusable value: leave the detected packages untouched, but say so.
        Err(error) => {
            tracing::warn!("Ignoring {}: {error}", LibC::DEFAULT_ENV_NAME);
        }
    }
}

/// What pixi assumes about the subdir we target, as a platform.
///
/// This is the stand-in for callers that need *a* platform when no declared one
/// matches; callers that need the machine itself want [`detect_host`].
pub fn host_baseline() -> PixiPlatform {
    subdir_baseline(host_subdir())
}

/// `subdir`'s defaults with `CONDA_OVERRIDE_*` on top.
///
/// Without an override that is the plain subdir platform. An override gives it
/// custom virtual packages, because a subdir-named entry has to carry exactly
/// the subdir defaults.
fn subdir_baseline(subdir: Subdir) -> PixiPlatform {
    let mut virtual_packages = PixiPlatform::from_subdir(subdir)
        .solver_virtual_package_records()
        .into_owned();
    apply_conda_overrides(&mut virtual_packages, subdir);
    platform_from_detected(subdir, virtual_packages)
        .unwrap_or_else(|_| PixiPlatform::from_subdir(subdir))
}

/// This machine as a platform targeting `subdir`.
///
/// For a subdir this machine runs, that is what rattler detects with
/// `CONDA_OVERRIDE_*` on top. Detection runs *for the subdir* rather than for
/// [`Subdir::current`], so a `PIXI_OVERRIDE_PLATFORM` target is not labelled
/// with the real machine's architecture.
///
/// For any other subdir there is nothing to detect - a Linux box cannot report
/// a macOS version - so the answer is that subdir's baseline, the assumption
/// [`host_baseline`] makes for the subdir we target. The near-empty set
/// detection returns instead would leave every declared platform unsatisfied
/// and make `PIXI_OVERRIDE_PLATFORM` useless for anything but a bare subdir.
pub fn detect_host(
    subdir: Subdir,
    cache_dir: Option<&Path>,
) -> Result<PixiPlatform, HostDetectionError> {
    if !machine_runs(subdir) {
        return Ok(subdir_baseline(subdir));
    }
    Ok(platform_from_detected(
        subdir,
        probe_machine(subdir, cache_dir)?,
    )?)
}

/// Whether this machine can run packages from `subdir`.
///
/// It is the same [`candidate_subdirs`] test that decides which declared
/// platforms this host may select, so a reading taken here describes a machine
/// that really executes those packages: `osx-64` on Apple Silicon reports the
/// true macOS version, while `linux-aarch64` on an x86 box reports nothing,
/// rather than lending it this machine's glibc and kernel.
fn machine_runs(subdir: Subdir) -> bool {
    candidate_subdirs(Subdir::current().expect("pixi runs on a known conda platform"))
        .contains(&subdir)
}

/// The raw virtual packages rattler reports for `subdir`, with
/// `CONDA_OVERRIDE_*` applied. Sparse for a subdir this machine cannot run,
/// which is why [`detect_host`] falls back to the baseline there and
/// [`machine_virtual_packages`] answers with nothing at all.
pub fn probe_machine(
    subdir: Subdir,
    cache_dir: Option<&Path>,
) -> Result<Vec<GenericVirtualPackage>, DetectVirtualPackageError> {
    let mut detected =
        VirtualPackages::detect_for_platform(subdir, &detection_overrides(subdir), cache_dir)?
            .into_generic_virtual_packages()
            .collect::<Vec<_>>();
    apply_conda_overrides(&mut detected, subdir);
    Ok(detected)
}

/// The rattler overrides detection itself runs with.
///
/// Pass valid GPU overrides before detection so rattler need not wake a device
/// to discover a value we already know. Leave invalid values for
/// [`apply_conda_overrides`] to warn about instead of failing the whole probe.
fn detection_overrides(subdir: Subdir) -> VirtualPackageOverrides {
    fn validated<T: EnvOverride>() -> Option<Override> {
        let value = std::env::var(T::DEFAULT_ENV_NAME).ok()?;
        T::parse_version_opt(&value).ok()?;
        Some(Override::String(value))
    }

    fn arch_override<T: EnvOverride>(device: Option<&Override>) -> Option<Override> {
        if matches!(device, Some(Override::String(value)) if value.is_empty()) {
            // An architecture cannot survive a disabled device.
            Some(Override::String(String::new()))
        } else {
            validated::<T>()
        }
    }

    let mut overrides = VirtualPackageOverrides::default();
    overrides.cuda = validated::<Cuda>();
    overrides.cuda_arch = arch_override::<CudaArch>(overrides.cuda.as_ref());
    overrides.amdgpu = validated::<AmdGpu>();
    overrides.amdgpu_arch = arch_override::<AmdGpuArch>(overrides.amdgpu.as_ref());
    // Rattler otherwise reads CONDA_OVERRIDE_ARCHSPEC itself for cross-subdir
    // targets and aborts on a bad value.
    if Some(subdir) != Subdir::current() {
        overrides.archspec = Some(Override::String(
            Archspec::from_platform(subdir).map_or_else(
                || String::from("0"),
                |archspec| archspec.as_str().to_string(),
            ),
        ));
    }
    overrides
}

/// Assemble the complete detected records into a host capability platform.
///
/// Records are stored verbatim, without merging subdir defaults or applying
/// manifest shorthand normalization. Missing packages stay absent.
///
/// A complete solver baseline can use the subdir name. Other sets receive a
/// derived name, including sets that differ only by a missing default.
pub fn platform_from_detected(
    subdir: Subdir,
    detected: Vec<GenericVirtualPackage>,
) -> Result<PixiPlatform, PixiPlatformError> {
    check_gpu_arch_coupling(&detected)?;
    let baseline = PixiPlatform::from_subdir(subdir);
    if same_set(&detected, &baseline.solver_virtual_package_records()) {
        return Ok(PixiPlatform {
            name: subdir.into(),
            subdir,
            virtual_packages: VirtualPackageRecords::Detected(detected),
        });
    }

    let synthesized = crate::toml::platform::synthesize_name_string(subdir, &detected);
    let synthesized = if synthesized == subdir.as_str() {
        let mut records: Vec<&GenericVirtualPackage> = detected.iter().collect();
        records.sort();
        let mut definition = String::new();
        for record in records {
            writeln!(definition, "{record}").expect("writing to a String cannot fail");
        }
        format!("{subdir}-host-{:032x}", xxh3_128(definition.as_bytes()))
    } else {
        synthesized
    };
    let name = match PixiPlatformName::try_from(synthesized.as_str()) {
        Ok(name) => name,
        // Detected facts are not bounded by a manifest identifier's length.
        Err(PixiPlatformNameError::TooLong { .. }) => PixiPlatformName::try_from(
            format!("{subdir}-host-{:032x}", xxh3_128(synthesized.as_bytes())).as_str(),
        )?,
        Err(error) => return Err(error.into()),
    };
    Ok(PixiPlatform {
        name,
        subdir,
        virtual_packages: VirtualPackageRecords::Detected(detected),
    })
}

/// Whether two virtual-package lists hold the same entries, order aside.
fn same_set(left: &[GenericVirtualPackage], right: &[GenericVirtualPackage]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left: Vec<&GenericVirtualPackage> = left.iter().collect();
    let mut right: Vec<&GenericVirtualPackage> = right.iter().collect();
    left.sort();
    right.sort();
    left == right
}

/// What this machine reports about `subdir`, for display only.
///
/// Unlike [`detect_host`] this never substitutes pixi's assumptions:
/// asked about a subdir this machine cannot run it answers with nothing at all,
/// because a field that says "detected" must not show numbers nothing
/// detected. Detection failures warn once and also produce an empty list.
pub fn machine_virtual_packages(
    subdir: Subdir,
    cache_dir: Option<&Path>,
) -> Vec<GenericVirtualPackage> {
    static DISPLAY_WARNING: std::sync::Once = std::sync::Once::new();

    // Detection for a foreign subdir does not fail, it *invents*: rattler
    // answers `__win` on a Linux box, and `detection_overrides` supplies the
    // architecture itself. Neither is something this machine reported.
    if !machine_runs(subdir) {
        return Vec::new();
    }
    probe_machine(subdir, cache_dir).unwrap_or_else(|error| {
        DISPLAY_WARNING.call_once(|| {
            tracing::warn!("Could not detect the virtual packages of this machine: {error}");
        });
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use rattler_conda_types::ParseStrictness;

    use rattler_conda_types::PackageName;

    use super::*;
    use crate::platform::{MAX_PLATFORM_NAME_BYTES, subdir_default_virtual_packages};

    /// A virtual package in the shape rattler hands back from detection: a
    /// `"0"` build string on everything that carries a version.
    fn detected(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from(name).unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    fn detected_archspec(microarchitecture: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::try_from("__archspec").unwrap(),
            version: Version::major(1),
            build_string: BuildString::new_unchecked(microarchitecture),
        }
    }

    fn declared(platform: &PixiPlatform, name: &str) -> Option<String> {
        platform
            .solver_virtual_package_records()
            .iter()
            .find(|gvp| gvp.name.as_normalized() == name)
            .map(|gvp| gvp.version.to_string())
    }

    #[test]
    fn disabled_gpu_skips_both_device_and_arch_probes() {
        temp_env::with_vars(
            [
                ("CONDA_OVERRIDE_CUDA", Some("")),
                ("CONDA_OVERRIDE_CUDA_ARCH", None),
                ("CONDA_OVERRIDE_AMDGPU", Some("")),
                ("CONDA_OVERRIDE_AMDGPU_ARCH", Some("11.5.0")),
            ],
            || {
                let overrides = detection_overrides(Subdir::Linux64);
                for slot in [
                    overrides.cuda,
                    overrides.cuda_arch,
                    overrides.amdgpu,
                    overrides.amdgpu_arch,
                ] {
                    assert_eq!(slot, Some(Override::String(String::new())));
                }
            },
        );
    }

    #[test]
    fn invalid_gpu_override_does_not_discard_valid_slots() {
        temp_env::with_vars(
            [
                ("CONDA_OVERRIDE_CUDA", Some("invalid!")),
                ("CONDA_OVERRIDE_CUDA_ARCH", Some("8.6")),
            ],
            || {
                let overrides = detection_overrides(Subdir::Linux64);
                assert_eq!(overrides.cuda, None);
                assert_eq!(overrides.cuda_arch, Some(Override::String("8.6".into())));
            },
        );
    }

    /// `CONDA_OVERRIDE_*` must be able to *introduce* a virtual package the
    /// machine doesn't provide (e.g. cuda on a GPU-less box), not just
    /// override detected ones.
    #[test]
    fn override_adds_undetected_virtual_package() {
        let packages = temp_env::with_var("CONDA_OVERRIDE_CUDA", Some("12.0"), || {
            let mut packages = Vec::new();
            apply_conda_overrides(&mut packages, Subdir::Linux64);
            packages
        });

        let cuda = packages
            .iter()
            .find(|p| p.name.as_normalized() == "__cuda")
            .expect("__cuda should be added from the override");
        assert_eq!(
            cuda.version,
            Version::from_str("12.0", ParseStrictness::Strict).unwrap()
        );
    }

    #[test]
    fn amdgpu_overrides_add_coupled_presence_and_architecture() {
        let packages = temp_env::with_var("CONDA_OVERRIDE_AMDGPU", Some("0"), || {
            temp_env::with_var("CONDA_OVERRIDE_AMDGPU_ARCH", Some("9.0.10"), || {
                let mut packages = Vec::new();
                apply_conda_overrides(&mut packages, Subdir::Linux64);
                packages
            })
        });

        assert!(has_package(&packages, "__amdgpu"));
        let arch = packages
            .iter()
            .find(|package| package.name.as_normalized() == "__amdgpu_arch")
            .expect("AMDGPU architecture override should add __amdgpu_arch");
        assert_eq!(
            arch.version,
            Version::from_str("9.0.10", ParseStrictness::Strict).unwrap()
        );
    }

    #[test]
    fn empty_amdgpu_override_removes_presence_and_architecture() {
        let packages = temp_env::with_var("CONDA_OVERRIDE_AMDGPU", Some(""), || {
            temp_env::with_var("CONDA_OVERRIDE_AMDGPU_ARCH", Some("9.0.10"), || {
                let mut packages = vec![detected("__amdgpu", "0")];
                apply_conda_overrides(&mut packages, Subdir::Linux64);
                packages
            })
        });

        assert!(!has_package(&packages, "__amdgpu"));
        assert!(!has_package(&packages, "__amdgpu_arch"));
    }

    fn libc_package(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: name.parse().unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    fn has_package(packages: &[GenericVirtualPackage], name: &str) -> bool {
        packages.iter().any(|p| p.name.as_normalized() == name)
    }

    /// An empty `CONDA_OVERRIDE_GLIBC` drops `__glibc` but must leave a
    /// non-glibc libc family (here `__musl`) untouched -- the glibc slot only
    /// governs glibc.
    #[test]
    fn empty_glibc_override_drops_glibc_but_keeps_musl() {
        let packages = temp_env::with_var("CONDA_OVERRIDE_GLIBC", Some(""), || {
            let mut packages = vec![
                libc_package("__glibc", "2.28"),
                libc_package("__musl", "1.2"),
            ];
            apply_conda_overrides(&mut packages, Subdir::Linux64);
            packages
        });

        assert!(!has_package(&packages, "__glibc"));
        assert!(has_package(&packages, "__musl"));
    }

    /// A `CONDA_OVERRIDE_GLIBC` version makes glibc the active libc: it pins
    /// `__glibc=<version>=0` and displaces any detected `__musl`/`__eglibc`.
    #[test]
    fn glibc_version_override_displaces_other_libc_families() {
        let packages = temp_env::with_var("CONDA_OVERRIDE_GLIBC", Some("2.40"), || {
            let mut packages = vec![
                libc_package("__musl", "1.2"),
                libc_package("__eglibc", "2.30"),
            ];
            apply_conda_overrides(&mut packages, Subdir::Linux64);
            packages
        });

        assert!(!has_package(&packages, "__musl"));
        assert!(!has_package(&packages, "__eglibc"));
        let glibc = packages
            .iter()
            .find(|p| p.name.as_normalized() == "__glibc")
            .expect("a glibc version override should add __glibc");
        assert_eq!(
            glibc.version,
            Version::from_str("2.40", ParseStrictness::Strict).unwrap()
        );
        assert_eq!(glibc.build_string, "0");
    }

    /// A machine more capable than the subdir baseline keeps its own records.
    #[test]
    fn host_platform_keeps_detected_values_over_defaults() {
        let platform = platform_from_detected(
            Subdir::Linux64,
            vec![
                detected("__unix", "0"),
                detected("__linux", "7.1.8"),
                detected("__glibc", "2.42"),
                detected_archspec("zen2"),
            ],
        )
        .unwrap();

        assert_eq!(declared(&platform, "__linux").as_deref(), Some("7.1.8"));
        assert_eq!(declared(&platform, "__glibc").as_deref(), Some("2.42"));
        assert_eq!(declared(&platform, "__unix").as_deref(), Some("0"));
        assert!(!platform.is_subdir_platform());
    }

    /// Detection can report *less* than pixi assumes. The machine wins there
    /// too, so the environment is solved for the machine it will run on
    /// rather than for a baseline it does not meet.
    #[test]
    fn host_platform_narrows_below_the_defaults() {
        let platform = platform_from_detected(
            Subdir::Linux64,
            vec![detected("__unix", "0"), detected("__glibc", "2.17")],
        )
        .unwrap();

        assert_eq!(declared(&platform, "__glibc").as_deref(), Some("2.17"));
    }

    /// A musl host reports `__musl` and must not also acquire the `__glibc`
    /// default: one libc family applies.
    #[test]
    fn host_platform_keeps_musl_without_glibc() {
        let platform = platform_from_detected(
            Subdir::Linux64,
            vec![detected("__unix", "0"), detected("__musl", "1.2.4")],
        )
        .unwrap();

        assert_eq!(declared(&platform, "__musl").as_deref(), Some("1.2.4"));
        assert_eq!(declared(&platform, "__glibc"), None);
    }

    /// An empty `CONDA_OVERRIDE_*` says the machine does not have that package
    /// at all. The subdir default must not be put back in its place.
    #[test]
    fn host_platform_keeps_a_disabled_package_out() {
        let platform = platform_from_detected(
            Subdir::Linux64,
            vec![
                detected("__unix", "0"),
                detected("__linux", "7.1.8"),
                detected_archspec("zen2"),
            ],
        )
        .unwrap();

        assert_eq!(declared(&platform, "__glibc"), None);
        assert_eq!(declared(&platform, "__linux").as_deref(), Some("7.1.8"));
    }

    #[test]
    fn a_long_detected_platform_preserves_its_capabilities() {
        let long_name = format!("__{}", "a".repeat(MAX_PLATFORM_NAME_BYTES + 40));
        let packages = vec![
            detected("__unix", "0"),
            detected("__linux", "7.1.8"),
            detected("__glibc", "2.42"),
            detected_archspec("zen2"),
            detected(&long_name, "1"),
        ];
        let platform = platform_from_detected(Subdir::Linux64, packages.clone()).unwrap();
        assert!(platform.name().as_str().len() <= MAX_PLATFORM_NAME_BYTES);
        assert!(
            platform
                .solver_virtual_package_records()
                .iter()
                .any(|package| {
                    package.name.as_normalized() == long_name
                        && package.version == Version::major(1)
                })
        );
        let mut reordered = packages;
        reordered.reverse();
        let reordered = platform_from_detected(Subdir::Linux64, reordered).unwrap();
        assert_eq!(platform.name(), reordered.name());
    }

    #[test]
    fn baseline_keeps_an_empty_glibc_override_absent() {
        let platform = temp_env::with_var("CONDA_OVERRIDE_GLIBC", Some(""), || {
            subdir_baseline(Subdir::Linux64)
        });
        assert!(!has_package(
            &platform.solver_virtual_package_records(),
            "__glibc"
        ));
        assert!(!platform.is_subdir_platform());
    }

    #[test]
    fn host_platform_preserves_absence_only_baselines() {
        let baseline = PixiPlatform::from_subdir(Subdir::Linux64);
        for defaults in [
            baseline.manifest_virtual_package_records().into_owned(),
            baseline.solver_virtual_package_records().into_owned(),
        ] {
            for removed in &defaults {
                let packages: Vec<_> = defaults
                    .iter()
                    .filter(|package| package.name != removed.name)
                    .cloned()
                    .collect();
                let platform = platform_from_detected(Subdir::Linux64, packages.clone()).unwrap();
                assert_eq!(
                    platform.solver_virtual_package_records().as_ref(),
                    packages.as_slice()
                );
                assert!(!super::super::capability_satisfied_by(
                    removed,
                    &platform.solver_virtual_package_records()
                ));
                assert!(!platform.is_subdir_platform());
                assert!(!platform.has_same_definition(&baseline));
                assert!(
                    super::super::solver_virtual_packages(&platform)
                        .into_iter()
                        .map(GenericVirtualPackage::from)
                        .all(|package| package.name != removed.name)
                );

                let mut reordered = packages;
                reordered.reverse();
                let reordered = platform_from_detected(Subdir::Linux64, reordered).unwrap();
                assert_eq!(platform.name(), reordered.name());
                assert!(platform.has_same_definition(&reordered));
            }
        }
        let empty = platform_from_detected(Subdir::Linux64, Vec::new()).unwrap();
        assert!(empty.solver_virtual_package_records().is_empty());
    }

    #[test]
    fn host_platform_preserves_complete_standardized_detector_records() {
        for (name, version, build_string) in [
            ("__unix", "3", "unix_build"),
            ("__linux", "6.8", "linux_build"),
            ("__glibc", "2.39", "glibc_build"),
            ("__musl", "1.2.5", "musl_build"),
            ("__eglibc", "2.19", "eglibc_build"),
            ("__win", "11", "win_build"),
            ("__osx", "15", "osx_build"),
            ("__cuda", "12.4", "cuda_build"),
            ("__cuda_arch", "8.9", "cuda_arch_build"),
            ("__amdgpu", "0", "amdgpu_build"),
            ("__amdgpu_arch", "9.0.10", "amdgpu_arch_build"),
            ("__site", "2", ""),
        ] {
            let mut packages = vec![GenericVirtualPackage {
                build_string: BuildString::new_unchecked(build_string),
                ..detected(name, version)
            }];
            match name {
                "__cuda_arch" => packages.push(detected("__cuda", "12.4")),
                "__amdgpu_arch" => packages.push(detected("__amdgpu", "0")),
                _ => {}
            }
            let platform = platform_from_detected(Subdir::Linux64, packages.clone()).unwrap();
            assert_eq!(
                platform.solver_virtual_package_records().as_ref(),
                packages.as_slice()
            );
        }
    }

    #[test]
    fn host_platform_preserves_detector_archspec_versions_and_builds() {
        for version in [0, 1, 7] {
            for build in ["zen2", "detector_build", ""] {
                let packages = vec![GenericVirtualPackage {
                    name: "__archspec".parse().unwrap(),
                    version: Version::major(version),
                    build_string: BuildString::new_unchecked(build),
                }];
                let platform = platform_from_detected(Subdir::Linux64, packages.clone()).unwrap();
                assert_eq!(
                    platform.solver_virtual_package_records().as_ref(),
                    packages.as_slice()
                );
            }
        }
    }

    /// A machine that reports exactly the subdir baseline is the subdir
    /// platform -- detection should not manufacture a platform whose
    /// customisations are all defaults.
    #[test]
    fn host_platform_matching_the_defaults_collapses_to_the_subdir() {
        let defaults: Vec<_> = subdir_default_virtual_packages(Subdir::Linux64)
            .into_iter()
            .map(|gvp| {
                // Restate them the way rattler would hand them over.
                if gvp.name.as_normalized() == "__archspec" {
                    detected_archspec(gvp.build_string.as_str())
                } else if gvp.build_string.is_empty() {
                    GenericVirtualPackage {
                        build_string: BuildString::new_unchecked("0"),
                        ..gvp
                    }
                } else {
                    gvp
                }
            })
            .collect();

        let platform = platform_from_detected(Subdir::Linux64, defaults.clone()).unwrap();
        assert!(platform.is_subdir_platform(), "got {platform:?}");
        assert_eq!(
            platform.solver_virtual_package_records().as_ref(),
            defaults.as_slice()
        );
        assert!(platform.has_same_definition(&PixiPlatform::from_subdir(Subdir::Linux64)));
        assert!(platform.customised_virtual_packages().is_empty());
    }

    /// Detector spelling is rendered in manifest spelling, so a detected
    /// microarchitecture takes the friendly `archspec` slot.
    #[test]
    fn detected_records_customise_in_manifest_spelling() {
        let platform = platform_from_detected(
            Subdir::Linux64,
            vec![
                detected("__unix", "0"),
                detected("__linux", "4.18"),
                detected("__glibc", "2.39"),
                detected_archspec("zen2"),
            ],
        )
        .unwrap();
        let mut customised = platform.customised_virtual_packages();
        customised.sort();
        assert_eq!(
            customised,
            [
                GenericVirtualPackage {
                    name: "__archspec".parse().unwrap(),
                    version: Version::major(0),
                    build_string: BuildString::new_unchecked("zen2"),
                },
                GenericVirtualPackage {
                    name: "__glibc".parse().unwrap(),
                    version: "2.39".parse().unwrap(),
                    build_string: BuildString::new_unchecked("0"),
                },
            ]
        );
    }
}
