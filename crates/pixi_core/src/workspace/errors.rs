use crate::Workspace;
use crate::lock_file::virtual_packages::{UnmetVirtualPackages, spec_version};
use fancy_display::FancyDisplay;
use itertools::Itertools;
use miette::{Diagnostic, LabeledSpan};
use pixi_manifest::{
    EnvironmentName, PixiPlatformName, PlatformMatchDiagnosis, TaskName,
    platform::{format_virtual_package, is_default_build_string},
};
use rattler_conda_types::{GenericVirtualPackage, MatchSpec, Subdir, Version, VersionSpec};
use rattler_virtual_packages::amdgpu::AmdGpuArchInfo;
use rattler_virtual_packages::{AmdGpu, AmdGpuArch, EnvOverride};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use thiserror::Error;

/// A candidate rejected by its locked requirements.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SkippedPlatform {
    pub platform: PixiPlatformName,
    pub reason: String,
}

/// An error that occurs when data is requested for a platform that is not supported.
#[derive(Debug, Clone)]
pub struct UnsupportedPlatformError {
    /// Platforms supported by the environment
    pub environments_platforms: Vec<PixiPlatformName>,

    /// The environment that the platform is not supported for.
    pub environment: EnvironmentName,

    /// The platform that was requested
    pub platform: Subdir,

    /// Declared virtual packages from workspace platforms that match the
    /// host subdir but are not provided by this machine. Empty when the
    /// platform mismatch isn't caused by missing virtual packages -- for
    /// example, when the user explicitly asked for a platform the
    /// environment doesn't declare at all.
    ///
    /// These are capabilities a manifest declares, so they stay
    /// [`GenericVirtualPackage`]. What the *resolved packages* require lives in
    /// [`Self::unmet_requirements`], which is a different kind of thing.
    pub unsatisfied_requirements: UnmetVirtualPackages<GenericVirtualPackage>,

    /// Virtual-package requirements the resolved packages place on the machine
    /// that it does not meet, read from the lock file. Set only once the
    /// declared platforms have already been ruled out, so it explains why the
    /// lock-derived fallback failed too.
    ///
    /// Match specs rather than concrete virtual packages: a `depends` entry
    /// carries a version range and a build-string pattern, and reporting one as
    /// a value it never had misleads.
    pub unmet_requirements: UnmetVirtualPackages<MatchSpec>,

    /// Why each platform the environment declares does not run on this
    /// machine (unrunnable subdir or missing virtual packages). Empty when no
    /// breakdown is available (e.g. an explicit `--platform` the environment
    /// doesn't declare).
    pub platform_diagnostics: Vec<PlatformMatchDiagnosis>,

    pub skipped_platforms: Vec<SkippedPlatform>,
}

impl Error for UnsupportedPlatformError {}

impl Display for UnsupportedPlatformError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let lead = match &self.environment {
            EnvironmentName::Default => {
                format!("The workspace does not support '{}'", self.platform)
            }
            EnvironmentName::Named(name) => {
                format!(
                    "the environment '{name}' does not support '{}'",
                    self.platform
                )
            }
        };
        let breakdown: Vec<&PlatformMatchDiagnosis> = self
            .platform_diagnostics
            .iter()
            .filter(|d| !d.matches_host())
            .collect();

        // Nothing to elaborate: keep the terse legacy message.
        if breakdown.is_empty()
            && self.unsatisfied_requirements.is_empty()
            && self.unmet_requirements.is_empty()
            && self.skipped_platforms.is_empty()
        {
            return match &self.environment {
                EnvironmentName::Default => write!(
                    f,
                    "{lead}.\nAdd it with 'pixi workspace platform add {}'.",
                    self.platform,
                ),
                EnvironmentName::Named(_) => write!(f, "{lead}"),
            };
        }

        write!(f, "{lead} on this machine.")?;

        if breakdown.is_empty() && self.skipped_platforms.is_empty() {
            // No per-platform breakdown available; fall back to the aggregate line.
            write!(
                f,
                "\nno platform's virtual package declarations match this machine"
            )?;
        } else if !breakdown.is_empty() {
            write!(
                f,
                "\n\nplatform declarations that do not match this machine:"
            )?;
            for diagnosis in breakdown {
                write!(f, "\n  - {}", format_platform_diagnosis(diagnosis))?;
            }
        }

        if !self.unsatisfied_requirements.is_empty() {
            write!(
                f,
                "\n\nunmatched platform declarations: {}",
                format_declarations(self.unsatisfied_requirements.iter()),
            )?;
        }

        if !self.unmet_requirements.is_empty() {
            write!(
                f,
                "\n\nunmet locked requirements: {}",
                format_requirements(&self.unmet_requirements),
            )?;
        }

        if !self.skipped_platforms.is_empty() {
            write!(
                f,
                "\n\nplatforms skipped because their locked packages don't fit:"
            )?;
            for skipped in &self.skipped_platforms {
                write!(f, "\n  - {}: {}", skipped.platform, skipped.reason)?;
            }
        }

        // Adding the host platform to the workspace is the primary remedy for
        // the default environment; named environments get their platform list
        // from features, where the workspace-level hint may not apply.
        match &self.environment {
            EnvironmentName::Default if self.skipped_platforms.is_empty() => write!(
                f,
                "\n\nAdd it with 'pixi workspace platform add {}'.",
                self.platform,
            )?,
            _ => {}
        }
        Ok(())
    }
}

/// One line in the "declared platforms and why none runs here" list: the
/// platform's name (with its subdir when they differ) followed by the reason
/// it can't run -- an unrunnable subdir or the virtual packages this machine
/// doesn't provide.
fn format_platform_diagnosis(diagnosis: &PlatformMatchDiagnosis) -> String {
    let label = if diagnosis.name.as_str() == diagnosis.subdir.as_str() {
        diagnosis.name.as_str().to_string()
    } else {
        format!("{} (subdir {})", diagnosis.name.as_str(), diagnosis.subdir)
    };
    let reason = if !diagnosis.subdir_matches_host {
        format!(
            "requires subdir '{}', which this machine can't run",
            diagnosis.subdir
        )
    } else {
        format!(
            "unmatched virtual package declarations: {}",
            format_declarations(&diagnosis.unsatisfied_virtual_packages),
        )
    };
    format!("{label}: {reason}")
}

impl Diagnostic for UnsupportedPlatformError {
    fn code(&self) -> Option<Box<dyn Display + '_>> {
        Some(Box::new("unsupported-platform".to_string()))
    }

    fn help(&self) -> Option<Box<dyn Display + '_>> {
        // Mocking a value this machine provides would misdescribe it, and
        // mocking only the missing packages would not be enough.
        let mut base = if !self.unsatisfied_requirements.excluded.is_empty()
            || !self.unmet_requirements.excluded.is_empty()
        {
            AUTO_DETECT_HINT.to_string()
        } else {
            self.missing_help()
        };
        // `--platform` pins a target and skips host virtual-package
        // validation, so it's the escape hatch when the machine can't run any
        // declared platform.
        base.push_str(
            "\nOr install for a target this machine cannot run with \
             `pixi install --platform <platform>`.",
        );
        Some(Box::new(base))
    }

    fn labels(&self) -> Option<Box<dyn Iterator<Item = LabeledSpan> + '_>> {
        None
    }
}

impl UnsupportedPlatformError {
    /// Help when this machine only lacks virtual packages.
    fn missing_help(&self) -> String {
        // Both kinds can be mocked the same way, so the hints are pooled --
        // but each reads its own shape to find the name and version. An
        // override always reports the default build string, so it cannot
        // mock a requirement that declares another one.
        let (declared_builds, mockable): (Vec<_>, Vec<_>) = self
            .unsatisfied_requirements
            .missing
            .iter()
            .partition(|req| declared_build_string(req).is_some());
        let declared = mockable.into_iter().filter_map(|req| {
            conda_override_hint(req.name.as_normalized(), Some(&req.version), self.platform)
        });
        let required = self
            .unmet_requirements
            .missing
            .iter()
            .filter_map(|spec| spec_override_hint(spec, self.platform));
        let overrides: Vec<String> = declared.chain(required).unique().collect();

        let mut base = if overrides.is_empty() {
            format!(
                "supported platforms are {}",
                self.environments_platforms.iter().format(", ")
            )
        } else {
            format!(
                "Mock the missing virtual packages via the environment, e.g.:\n  {}",
                overrides.join("\n  ")
            )
        };
        if !declared_builds.is_empty() {
            base.push_str(&format!(
                "\nThis machine must provide {} with the declared build string; \
                 `CONDA_OVERRIDE_*` variables cannot mock a build string.",
                declared_builds
                    .iter()
                    .map(|req| req.name.as_normalized())
                    .unique()
                    .format(", ")
            ));
        }
        base
    }
}

/// Remedy when this machine provides a virtual package at an excluded value.
/// Mocking another value would misdescribe the machine.
pub(crate) const AUTO_DETECT_HINT: &str = "Declare a platform for this machine with \
    `pixi workspace platform add --auto-detect` so that the lock file is solved for it.";

fn format_declarations<'a>(
    declarations: impl IntoIterator<Item = &'a GenericVirtualPackage>,
) -> String {
    declarations
        .into_iter()
        .map(format_virtual_package)
        .join(", ")
}

/// The build string a declared virtual package requires, `None` when it is
/// the default (empty or `"0"`). A machine providing the package with another
/// build string does not satisfy it. `__archspec` keeps its microarchitecture
/// in the build string and is matched differently, so it never counts.
fn declared_build_string(req: &GenericVirtualPackage) -> Option<&str> {
    let build = req.build_string.as_str();
    (!is_default_build_string(build) && req.name.as_normalized() != "__archspec").then_some(build)
}

/// Render lock-derived requirements.
fn format_requirements(requirements: &UnmetVirtualPackages<MatchSpec>) -> String {
    requirements.iter().join(", ")
}

/// `CONDA_OVERRIDE_*` hint for an unmet requirement, `None` when the spec names
/// no single virtual package, that package has no override `target` honors,
/// the extracted version is excluded by the predicate, or a nondefault build is required.
pub(crate) fn spec_override_hint(spec: &MatchSpec, target: Subdir) -> Option<String> {
    let name = spec.name.as_exact()?.as_normalized();
    let version = match &spec.version {
        None | Some(VersionSpec::Any) => None,
        // Only suggest a bound accepted by the whole constraint.
        Some(constraint) => Some(
            spec_bounds(constraint)
                .into_iter()
                .find(|version| constraint.matches(version))?,
        ),
    };
    if spec.build.as_ref().is_some_and(|build| !build.matches("0")) {
        return None;
    }
    conda_override_hint(name, version, target)
}

/// The versions a constraint's bounds name, e.g. `14` and `15` for `>=14,<15`.
fn spec_bounds(constraint: &VersionSpec) -> Vec<&Version> {
    match constraint {
        VersionSpec::Group(_, specs) => specs.iter().flat_map(spec_bounds).collect(),
        VersionSpec::StrictRange(_, version) => vec![version],
        other => spec_version(other).into_iter().collect(),
    }
}

/// `CONDA_OVERRIDE_*` hints for a set of unmet requirements, deduplicated and
/// in the order the requirements appear.
pub(crate) fn spec_override_hints(specs: &[MatchSpec], target: Subdir) -> Vec<String> {
    specs
        .iter()
        .filter_map(|spec| spec_override_hint(spec, target))
        .unique()
        .collect()
}

/// Whether setting `CONDA_OVERRIDE_*` for `name` has any effect when the target
/// platform is `target` (as defined in CEP-30).
fn override_applies_to(name: &str, target: Subdir) -> bool {
    match name {
        "__glibc" | "__linux" => target.is_linux(),
        "__osx" => target.is_osx(),
        "__win" => target.is_windows(),
        _ => true,
    }
}

/// `CONDA_OVERRIDE_*` hint for a virtual package the machine does not provide:
/// the required version when known, zero for an unconstrained requirement.
///
/// `None` when there is no such variable (e.g. `__unix`), when `target` ignores
/// it, or when a known AMDGPU architecture cannot be represented as a numeric ISA.
pub(crate) fn conda_override_hint(
    name: &str,
    version: Option<&Version>,
    target: Subdir,
) -> Option<String> {
    let env_var = match name {
        "__glibc" => "CONDA_OVERRIDE_GLIBC",
        "__cuda" => "CONDA_OVERRIDE_CUDA",
        "__amdgpu" => AmdGpu::DEFAULT_ENV_NAME,
        "__amdgpu_arch" => AmdGpuArch::DEFAULT_ENV_NAME,
        "__osx" => "CONDA_OVERRIDE_OSX",
        "__linux" => "CONDA_OVERRIDE_LINUX",
        "__win" => "CONDA_OVERRIDE_WIN",
        "__archspec" => "CONDA_OVERRIDE_ARCHSPEC",
        _ => return None,
    };
    if !override_applies_to(name, target) {
        return None;
    }
    if name == "__amdgpu" {
        return Some(format!("{env_var}=0"));
    }
    if name == "__amdgpu_arch" {
        let mut example = version.map_or_else(|| "0".to_string(), ToString::to_string);
        // Conda versions can omit trailing zeros, but the override requires all
        // three ISA components. Let rattler reject nonnumeric or oversized ISAs.
        for _ in example.bytes().filter(|&b| b == b'.').count()..2 {
            example.push_str(".0");
        }
        let arch = example.parse::<AmdGpuArchInfo>().ok()?;
        // Architecture overrides alone are discarded on GPU-less hosts.
        return Some(format!("{}=0 {env_var}={arch}", AmdGpu::DEFAULT_ENV_NAME));
    }
    let example = match version {
        Some(version) => version.to_string(),
        None => "0".to_string(),
    };
    Some(format!("{env_var}={example}"))
}

/// Errors that can occur while resolving workspace build variants.
#[derive(Debug, Diagnostic, Error)]
pub enum VariantsError {
    #[error("failed to read variant file '{path}'")]
    #[diagnostic(code(workspace::variants::read_file))]
    ReadVariantFile {
        /// Absolute path to the variant file that failed to read.
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// An error that occurs when a task is requested which could not be found.
/// TODO: Make this error better.
///     - Include names that might have been meant instead
///     - If the tasks is only available for a certain platform, explain that.
#[derive(Debug, Clone, Diagnostic, Error)]
#[error("the task '{0}' could not be found", task_name.fancy_display())]
pub struct UnknownTask<'p> {
    /// The project that the platform is not supported for.
    pub project: &'p Workspace,

    /// The environment that the platform is not supported for.
    pub environment: EnvironmentName,

    /// The platform that was requested (if any)
    pub platform: Option<PixiPlatformName>,

    /// The name of the task
    pub task_name: TaskName,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rattler_conda_types::ParseStrictness;
    use rattler_conda_types::{PackageName, Version, package::BuildString};
    use std::str::FromStr;

    fn vp(name: &str, version: &str) -> GenericVirtualPackage {
        GenericVirtualPackage {
            name: PackageName::from_str(name).unwrap(),
            version: Version::from_str(version, ParseStrictness::Strict).unwrap(),
            build_string: BuildString::new_unchecked("0"),
        }
    }

    fn err(unsatisfied: Vec<GenericVirtualPackage>) -> UnsupportedPlatformError {
        UnsupportedPlatformError {
            environments_platforms: vec![],
            environment: EnvironmentName::Default,
            platform: Subdir::Linux64,
            unsatisfied_requirements: UnmetVirtualPackages {
                missing: unsatisfied,
                excluded: vec![],
            },
            unmet_requirements: Default::default(),
            platform_diagnostics: vec![],
            skipped_platforms: vec![],
        }
    }

    fn spec(raw: &str) -> MatchSpec {
        MatchSpec::from_str(raw, rattler_conda_types::ParseStrictness::Lenient).unwrap()
    }

    fn parse_amd_override_hint(hint: &str) -> (Option<AmdGpu>, Option<AmdGpuArch>) {
        let mut presence = None;
        let mut arch = None;
        for assignment in hint.split_whitespace() {
            let (name, value) = assignment.split_once('=').unwrap();
            match name {
                AmdGpu::DEFAULT_ENV_NAME => {
                    presence = AmdGpu::parse_version_opt(value).unwrap();
                }
                AmdGpuArch::DEFAULT_ENV_NAME => {
                    arch = AmdGpuArch::parse_version_opt(value).unwrap();
                }
                _ => panic!("unexpected override: {assignment}"),
            }
        }
        (presence, arch)
    }

    #[test]
    fn skipped_platforms_are_listed_without_add_platform_hint() {
        let mut error = err(vec![]);
        error.skipped_platforms = vec![SkippedPlatform {
            platform: PixiPlatformName::from_str("gpu").unwrap(),
            reason: "missing __cuda >=12.4".to_string(),
        }];
        insta::assert_snapshot!(error.to_string(), @r"
        The workspace does not support 'linux-64' on this machine.

        platforms skipped because their locked packages don't fit:
          - gpu: missing __cuda >=12.4
        ");
    }

    #[test]
    fn excluded_values_suggest_solving_for_this_machine() {
        let mut error = err(vec![]);
        error.unmet_requirements.excluded = vec![spec("__cuda >=12.8")];
        error.skipped_platforms = vec![SkippedPlatform {
            platform: PixiPlatformName::from_str("linux-64").unwrap(),
            reason: "reason".to_string(),
        }];
        insta::assert_snapshot!(
            format!("{error}\nhelp: {}", error.help().unwrap()),
            @r"
        The workspace does not support 'linux-64' on this machine.

        unmet locked requirements: __cuda >=12.8

        platforms skipped because their locked packages don't fit:
          - linux-64: reason
        help: Declare a platform for this machine with `pixi workspace platform add --auto-detect` so that the lock file is solved for it.
        Or install for a target this machine cannot run with `pixi install --platform <platform>`.
        "
        );
    }

    /// A declaration the machine provides at a lower value is not mocked, and
    /// mocking the missing ones alone would not be enough.
    #[test]
    fn excluded_declarations_replace_all_overrides() {
        let mut error = err(vec![vp("__glibc", "2.28")]);
        error.unsatisfied_requirements.excluded = vec![vp("__cuda", "12.8")];
        insta::assert_snapshot!(error.help().unwrap(), @r"
        Declare a platform for this machine with `pixi workspace platform add --auto-detect` so that the lock file is solved for it.
        Or install for a target this machine cannot run with `pixi install --platform <platform>`.
        ");
    }

    #[test]
    fn amdgpu_presence_hints_parse_as_present() {
        for version in [None, Some(Version::major(0)), Some(Version::major(11))] {
            let hint = conda_override_hint("__amdgpu", version.as_ref(), Subdir::Linux64).unwrap();
            let (presence, arch) = parse_amd_override_hint(&hint);
            assert!(presence.is_some());
            assert!(arch.is_none());
        }
    }

    #[test]
    fn amdgpu_arch_hints_preserve_exact_isa_and_enable_presence() {
        for raw in ["9", "9.0", "9.0.10", "11.0.0", "11.5.1", "0", "0.0.0"] {
            let requested = Version::from_str(raw, ParseStrictness::Strict).unwrap();
            for target in [Subdir::Linux64, Subdir::Win64] {
                let hint = conda_override_hint("__amdgpu_arch", Some(&requested), target).unwrap();
                let (presence, arch) = parse_amd_override_hint(&hint);
                assert!(presence.is_some(), "{raw}");
                assert_eq!(arch.unwrap().version, requested, "{raw}");
            }
        }
    }

    #[test]
    fn unusable_amdgpu_arch_versions_do_not_suggest_a_different_isa() {
        for raw in [
            "9.0.10a",
            "9.0.10.1",
            "4294967296.0.0",
            "1!9.0.10",
            "9.0.10+1",
        ] {
            let requested = Version::from_str(raw, ParseStrictness::Strict).unwrap();
            assert!(
                conda_override_hint("__amdgpu_arch", Some(&requested), Subdir::Linux64).is_none(),
                "{raw}"
            );
        }
    }

    #[test]
    fn exact_zero_requirement_hint_preserves_zero() {
        let requirement = spec("__cuda ==0");
        let hint = spec_override_hint(&requirement, Subdir::Linux64).unwrap();
        let value = hint.strip_prefix("CONDA_OVERRIDE_CUDA=").unwrap();
        let detected = rattler_virtual_packages::Cuda::parse_version_opt(value)
            .unwrap()
            .unwrap();
        assert!(requirement.version.unwrap().matches(&detected.version));
    }

    #[test]
    fn compound_requirement_hint_satisfies_whole_spec() {
        assert_eq!(
            spec_override_hint(&spec("__osx >=14,<15"), Subdir::OsxArm64).as_deref(),
            Some("CONDA_OVERRIDE_OSX=14")
        );
        assert_eq!(
            spec_override_hint(&spec("__cuda >=13,<14"), Subdir::Linux64).as_deref(),
            Some("CONDA_OVERRIDE_CUDA=13")
        );
        for raw in ["__cuda >12,<13", "__cuda >0", "__cuda <15", "__cuda !=14.*"] {
            assert!(spec_override_hint(&spec(raw), Subdir::Linux64).is_none());
        }
    }

    #[test]
    fn missing_cuda_reports_override_hint() {
        let e = err(vec![vp("__cuda", "11")]);
        let help = e.help().unwrap().to_string();
        assert!(help.contains("CONDA_OVERRIDE_CUDA=11"), "{help}");
        assert!(help.contains("pixi install --platform"), "{help}");
    }

    #[test]
    fn missing_multiple_vps_list_all_overrides() {
        let e = err(vec![vp("__cuda", "12.0"), vp("__glibc", "2.27")]);
        let help = e.help().unwrap().to_string();
        assert!(help.contains("CONDA_OVERRIDE_CUDA=12"), "{help}");
        assert!(help.contains("CONDA_OVERRIDE_GLIBC=2.27"), "{help}");
    }

    #[test]
    fn lock_derived_requirements_render_as_specs() {
        let mut e = err(vec![]);
        e.unmet_requirements.missing = vec![
            spec("__glibc >=2.28"),
            spec("__archspec 1.* ^(x86_64_v3|skylake)$"),
        ];
        let display = e.to_string();
        // The build-string pattern is shown as written, not flattened.
        assert!(display.contains("^(x86_64_v3|skylake)$"), "{display}");

        let help = e.help().unwrap().to_string();
        assert!(help.contains("CONDA_OVERRIDE_GLIBC=2.28"), "{help}");
    }

    #[test]
    fn declared_and_lock_derived_hints_coexist() {
        let mut e = err(vec![vp("__cuda", "12.0")]);
        e.unmet_requirements.missing = vec![spec("__glibc >=2.28")];
        let help = e.help().unwrap().to_string();
        assert!(help.contains("CONDA_OVERRIDE_CUDA=12"), "{help}");
        assert!(help.contains("CONDA_OVERRIDE_GLIBC=2.28"), "{help}");
    }

    fn diagnosis(
        name: &str,
        subdir: Subdir,
        subdir_matches_host: bool,
        unsatisfied: Vec<GenericVirtualPackage>,
    ) -> PlatformMatchDiagnosis {
        PlatformMatchDiagnosis {
            name: PixiPlatformName::try_from(name).unwrap(),
            subdir,
            subdir_matches_host,
            unsatisfied_virtual_packages: unsatisfied,
        }
    }

    #[test]
    fn breakdown_reports_unrunnable_subdir() {
        let mut e = err(vec![]);
        e.environment = EnvironmentName::Named("mac".into());
        e.platform_diagnostics = vec![diagnosis("osx-arm64", Subdir::OsxArm64, false, vec![])];
        let display = e.to_string();
        assert!(
            display
                .contains("osx-arm64: requires subdir 'osx-arm64', which this machine can't run"),
            "{display}"
        );
    }

    #[test]
    fn breakdown_skips_platforms_that_match_host() {
        // A platform that runs here (subdir ok, no unmet VPs) is filtered out of
        // the "why none runs here" list.
        let mut e = err(vec![]);
        e.environment = EnvironmentName::Named("gpu".into());
        e.platform_diagnostics = vec![
            diagnosis("linux-64", Subdir::Linux64, true, vec![]),
            diagnosis(
                "gpu-linux",
                Subdir::Linux64,
                true,
                vec![vp("__cuda", "12.0")],
            ),
        ];
        let display = e.to_string();
        assert!(!display.contains("linux-64:"), "{display}");
        assert!(
            display.contains("gpu-linux (subdir linux-64):"),
            "{display}"
        );
    }

    #[test]
    fn breakdown_keeps_platform_add_hint_for_default_environment() {
        let mut e = err(vec![]);
        e.platform_diagnostics = vec![diagnosis("win-64", Subdir::Win64, false, vec![])];
        let display = e.to_string();
        assert!(
            display.contains("Add it with 'pixi workspace platform add linux-64'."),
            "{display}"
        );

        e.environment = EnvironmentName::Named("gpu".into());
        let display = e.to_string();
        assert!(
            !display.contains("pixi workspace platform add"),
            "{display}"
        );
    }

    #[test]
    fn empty_unsatisfied_keeps_legacy_supported_platforms_help() {
        let mut e = err(vec![]);
        e.environments_platforms = vec![PixiPlatformName::try_from("linux-64").unwrap()];
        let display = e.to_string();
        assert!(
            display.contains("Add it with 'pixi workspace platform add linux-64'"),
            "{display}"
        );
        let help = e.help().unwrap().to_string();
        assert!(help.contains("supported platforms are linux-64"), "{help}");
        assert!(help.contains("pixi install --platform"), "{help}");
    }

    #[test]
    fn unknown_vp_name_skips_override_hint() {
        let e = err(vec![vp("__unix", "0")]);
        let help = e.help().unwrap().to_string();
        assert!(!help.contains("CONDA_OVERRIDE"), "{help}");
    }

    #[test]
    fn declared_build_string_prevents_override_hint() {
        let mut cuda = vp("__cuda", "12");
        cuda.build_string = BuildString::new_unchecked("hx");
        let mut e = err(vec![cuda.clone()]);
        e.platform_diagnostics = vec![diagnosis("gpu", Subdir::Linux64, true, vec![cuda])];
        e.unmet_requirements.missing = vec![spec("__cuda >=12 hx")];
        let help = e.help().unwrap().to_string();
        assert!(!help.contains("CONDA_OVERRIDE_CUDA"), "{help}");
        assert!(
            help.contains("must provide __cuda with the declared build string"),
            "{help}"
        );
    }
}
