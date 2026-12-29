use rattler_conda_types::ParseStrictness;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use clap::Parser;
use itertools::Itertools;
use pixi_api::{WorkspaceContext, workspace::PlatformError};
use pixi_core::environment::LockFileUsage;
use pixi_core::host::{HostProbeError, HostUndetected};
use pixi_core::workspace::{EnvironmentFromNameError, grouped_environment::GroupedEnvironment};
use pixi_manifest::{
    EnvironmentName, FeatureName, FeaturesExt, HasWorkspaceManifest, PixiPlatform,
    PixiPlatformName, PixiPlatformNameError, PlatformEdit, PlatformMove, PrioritizedChannel,
    platform::{
        candidate_subdirs, capability_satisfied_by, host::machine_virtual_packages,
        is_builtin_virtual_package, subdir_default_virtual_packages,
    },
};
use rattler_conda_types::{
    GenericVirtualPackage, PackageName, ParseSubdirError, Subdir, Version,
    package::BuildString,
    virtual_package_detector::{InvalidVirtualPackageNameError, VirtualPackageName},
};

use crate::{
    cli_config::{ScriptWorkspaceConfig, script_lock_file_usage},
    cli_interface::{CliInterface, cli_workspace_context},
    shared::stdout::{self, StdoutError},
};

/// An error from a `pixi workspace platform` subcommand.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum PlatformCommandError {
    #[error("`pixi workspace platform --script` does not support {0}")]
    #[diagnostic(help("A PEP 723 script has one implicit default run environment."))]
    ScriptOptions(String),

    #[error("{flag}: {message}")]
    VirtualPackageFlag { flag: &'static str, message: String },

    #[error("--archspec requires a non-empty microarchitecture string")]
    EmptyArchspec,

    /// A virtual package value that `pixi_manifest` rejected, with its message.
    #[error("{0}")]
    VirtualPackage(String),

    #[error("'{name}' is not a valid virtual package name")]
    VirtualPackageName {
        name: String,
        #[source]
        source: InvalidVirtualPackageNameError,
    },

    #[error("virtual package '{0}' was specified more than once on the command line")]
    DuplicateVirtualPackage(String),

    #[error("invalid platform name '{name}'")]
    PlatformName {
        name: String,
        #[source]
        source: PixiPlatformNameError,
    },

    #[error("'{name}' is already defined as a platform in this workspace")]
    #[diagnostic(help(
        "use `pixi workspace platform edit {name}` to modify it, or `<name>=<subdir>` to define a platform"
    ))]
    PlatformAlreadyDefined { name: String },

    #[error(
        "generated platform name '{name}' collides with an existing platform that has a different definition"
    )]
    #[diagnostic(help("pass an explicit name with `<name>={subdir}` to add both platforms"))]
    SynthesizedNameCollision {
        name: PixiPlatformName,
        subdir: Subdir,
    },

    #[error(transparent)]
    Subdir(#[from] ParseSubdirError),

    #[error("invalid value for --remove-virtual-package")]
    RemoveVirtualPackage(#[source] InvalidVirtualPackageNameError),

    #[error("`--auto-detect` accepts at most one platform name; got {0}")]
    AutoDetectNames(usize),

    #[error(
        "`--auto-detect` detects this machine's subdir; pass a bare `<name>`, not `<name>=<subdir>`"
    )]
    AutoDetectSubdir,

    #[error("at least one platform argument is required")]
    NoPlatform,

    #[error(
        "virtual-package flags or `__name[=version]` positionals require exactly one platform argument; got {0}"
    )]
    VirtualPackagesPlatformCount(usize),

    #[error("platform '{0}' was specified more than once on the command line")]
    DuplicatePlatform(PixiPlatformName),

    #[error("workspace does not define a platform named '{0}'")]
    UnknownPlatform(PixiPlatformName),

    #[error(
        "nothing to do: pass at least one of --subdir, a virtual-package flag ({flags}), a `__name=version` positional, --remove-virtual-package, or --clear-virtual-packages"
    )]
    NothingToEdit { flags: String },

    #[error(transparent)]
    #[diagnostic(transparent)]
    Environment(#[from] EnvironmentFromNameError),

    #[error(transparent)]
    Platform(#[from] pixi_manifest::platform::PixiPlatformError),

    #[error(transparent)]
    HostUndetected(#[from] HostUndetected),

    #[error(transparent)]
    #[diagnostic(transparent)]
    HostProbe(#[from] HostProbeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Workspace(Box<PlatformError>),

    #[error("failed to serialize the platforms as JSON")]
    Json(#[source] serde_json::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Stdout(#[from] StdoutError),
}

impl From<PlatformError> for PlatformCommandError {
    fn from(error: PlatformError) -> Self {
        Self::Workspace(Box::new(error))
    }
}

/// Commands to manage workspace platforms.
#[derive(Parser, Debug)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub workspace_config: ScriptWorkspaceConfig,

    #[clap(subcommand)]
    pub command: Command,
}

/// Built-in virtual-package flags shared by `add` and `edit`.
#[derive(Parser, Debug, Default, Clone)]
pub struct VirtualPackageArgs {
    /// Declare a `__cuda` virtual package at the given version, e.g. `12.0`.
    /// Valid on any subdir.
    #[clap(long, value_name = "VERSION[=BUILD]")]
    pub cuda: Option<String>,

    /// Declare a `__cuda_arch` virtual package (GPU compute capability) at the
    /// given version, e.g. `8.6`. Requires `--cuda` (or an existing `__cuda`),
    /// matching the conda CEP coupling. Serialized as `cuda = { driver, arch }`.
    #[clap(long, value_name = "VERSION[=BUILD]")]
    pub cuda_arch: Option<String>,

    /// Declare a `__amdgpu` virtual package, stating that an AMD GPU is
    /// present. Valid on any subdir. Serialized as `amdgpu = true`.
    #[clap(long)]
    pub amdgpu: bool,

    /// Declare a `__amdgpu_arch` virtual package from an AMDGPU target name,
    /// e.g. `gfx90a`. Also declares `__amdgpu`. Serialized as
    /// `amdgpu = "<target>"`.
    #[clap(long, value_name = "TARGET")]
    pub amdgpu_arch: Option<String>,

    /// Declare a `__archspec` virtual package with the given microarchitecture
    /// string, e.g. `x86_64_v3`. Valid on any subdir.
    #[clap(long, value_name = "ARCH")]
    pub archspec: Option<String>,

    /// Declare a `__glibc` virtual package at the given version, e.g. `2.28`.
    /// Only valid on linux subdirs.
    #[clap(long, value_name = "VERSION[=BUILD]")]
    pub glibc: Option<String>,

    /// Declare a `__linux` virtual package at the given kernel version,
    /// e.g. `5.10`. Only valid on linux subdirs.
    #[clap(long, value_name = "VERSION[=BUILD]")]
    pub linux: Option<String>,

    /// Declare a `__osx` virtual package at the given macOS version,
    /// e.g. `14.0`. Only valid on osx subdirs.
    #[clap(long, visible_alias = "osx", value_name = "VERSION[=BUILD]")]
    pub macos: Option<String>,

    /// Declare a `__win` virtual package at the given Windows version,
    /// e.g. `10`. Only valid on win subdirs.
    #[clap(long, value_name = "VERSION[=BUILD]")]
    pub windows: Option<String>,
}

impl VirtualPackageArgs {
    /// Whether any of the flags were supplied by the user.
    pub fn is_empty(&self) -> bool {
        self.cuda.is_none()
            && self.cuda_arch.is_none()
            && !self.amdgpu
            && self.amdgpu_arch.is_none()
            && self.archspec.is_none()
            && self.glibc.is_none()
            && self.linux.is_none()
            && self.macos.is_none()
            && self.windows.is_none()
    }

    /// Translate built-in flags and raw `__name[=version[=build_string]]`
    /// positionals into virtual packages.
    pub fn into_specs(
        self,
        custom_specs: &[String],
    ) -> Result<Vec<GenericVirtualPackage>, PlatformCommandError> {
        let mut specs = Vec::new();
        let mut seen_names = HashSet::new();

        if let Some(value) = self.cuda {
            push_unique(
                &mut specs,
                &mut seen_names,
                parse_virtual_package_flag("--cuda", "__cuda", &value)?,
            )?;
        }
        if let Some(value) = self.cuda_arch {
            // The CEP coupling (`__cuda_arch` requires `__cuda`) is enforced by
            // the platform model once the full virtual-package set is known --
            // here we only collect the spec, since `edit` may add `--cuda-arch`
            // to a platform that already declares `__cuda`.
            push_unique(
                &mut specs,
                &mut seen_names,
                parse_virtual_package_flag("--cuda-arch", "__cuda_arch", &value)?,
            )?;
        }
        if self.amdgpu || self.amdgpu_arch.is_some() {
            // `__amdgpu` is presence-only, and an architecture implies the
            // GPU it belongs to, so `--amdgpu-arch` declares both.
            push_unique(
                &mut specs,
                &mut seen_names,
                GenericVirtualPackage {
                    name: virtual_package_name("__amdgpu"),
                    version: zero_version(),
                    build_string: BuildString::new_unchecked("0"),
                },
            )?;
        }
        if let Some(value) = self.amdgpu_arch {
            let version = pixi_manifest::platform::amdgpu_arch_from_target_name(&value).map_err(
                |message| PlatformCommandError::VirtualPackageFlag {
                    flag: "--amdgpu-arch",
                    message,
                },
            )?;
            push_unique(
                &mut specs,
                &mut seen_names,
                GenericVirtualPackage {
                    name: virtual_package_name("__amdgpu_arch"),
                    version,
                    build_string: BuildString::new_unchecked("0"),
                },
            )?;
        }
        if let Some(value) = self.archspec {
            if value.is_empty() {
                return Err(PlatformCommandError::EmptyArchspec);
            }
            let build_string = pixi_manifest::platform::parse_archspec_build_string(&value)
                .map_err(PlatformCommandError::VirtualPackage)?;
            push_unique(
                &mut specs,
                &mut seen_names,
                GenericVirtualPackage {
                    name: virtual_package_name("__archspec"),
                    version: zero_version(),
                    build_string,
                },
            )?;
        }
        if let Some(value) = self.glibc {
            push_unique(
                &mut specs,
                &mut seen_names,
                parse_virtual_package_flag("--glibc", "__glibc", &value)?,
            )?;
        }
        if let Some(value) = self.linux {
            push_unique(
                &mut specs,
                &mut seen_names,
                parse_virtual_package_flag("--linux", "__linux", &value)?,
            )?;
        }
        if let Some(value) = self.macos {
            push_unique(
                &mut specs,
                &mut seen_names,
                parse_virtual_package_flag("--macos", "__osx", &value)?,
            )?;
        }
        if let Some(value) = self.windows {
            push_unique(
                &mut specs,
                &mut seen_names,
                parse_virtual_package_flag("--windows", "__win", &value)?,
            )?;
        }

        for spec in custom_specs {
            let gvp = parse_raw_virtual_package(spec)?;
            let name = gvp.name.as_normalized().to_string();
            if !seen_names.insert(name.clone()) {
                return Err(PlatformCommandError::DuplicateVirtualPackage(name));
            }
            specs.push(gvp);
        }

        Ok(specs)
    }
}

fn push_unique(
    specs: &mut Vec<GenericVirtualPackage>,
    seen: &mut HashSet<String>,
    package: GenericVirtualPackage,
) -> Result<(), PlatformCommandError> {
    let normalized = package.name.as_normalized().to_string();
    if !seen.insert(normalized.clone()) {
        return Err(PlatformCommandError::DuplicateVirtualPackage(normalized));
    }
    specs.push(package);
    Ok(())
}

fn virtual_package_name(name: &str) -> PackageName {
    PackageName::try_from(name).expect("static virtual package name should be valid")
}

fn zero_version() -> Version {
    Version::from_str("0", ParseStrictness::Strict).expect("'0' is a valid Version")
}

/// Parse a version-style flag the way the manifest parses the matching key.
fn parse_virtual_package_flag(
    flag: &'static str,
    conda_name: &str,
    value: &str,
) -> Result<GenericVirtualPackage, PlatformCommandError> {
    pixi_manifest::platform::parse_versioned_virtual_package(
        virtual_package_name(conda_name),
        value,
    )
    .map_err(|message| PlatformCommandError::VirtualPackageFlag { flag, message })
}

fn parse_raw_virtual_package(spec: &str) -> Result<GenericVirtualPackage, PlatformCommandError> {
    let (name, value) = spec.split_once('=').unwrap_or((spec, "0"));
    let name = VirtualPackageName::try_from(name)
        .map_err(|source| PlatformCommandError::VirtualPackageName {
            name: name.to_string(),
            source,
        })?
        .into_package_name();
    pixi_manifest::platform::parse_versioned_virtual_package(name, value)
        .map_err(PlatformCommandError::VirtualPackage)
}

/// Parse a positional add argument. Accepts either a bare subdir
/// (`linux-64`) or `<name>=<subdir>` (`gpu-linux=linux-64`).
fn parse_add_positional(
    input: &str,
) -> Result<(Option<PixiPlatformName>, Subdir), PlatformCommandError> {
    if let Some((name, subdir)) = input.split_once('=') {
        Ok((Some(parse_platform_name(name)?), Subdir::from_str(subdir)?))
    } else {
        let subdir = Subdir::from_str(input)?;
        Ok((None, subdir))
    }
}

fn parse_platform_name(name: &str) -> Result<PixiPlatformName, PlatformCommandError> {
    PixiPlatformName::try_from(name).map_err(|source| PlatformCommandError::PlatformName {
        name: name.to_string(),
        source,
    })
}

#[derive(Parser, Debug, Default)]
pub struct AddArgs {
    /// Platforms to add, optionally followed by raw virtual-package specs.
    ///
    /// A bare `<name>` references a declared platform, falling back to a conda subdir (`linux-64`).
    /// `<name>=<subdir>` (`gpu-linux=linux-64`) defines or replaces a platform.
    /// Entries beginning with `__` declare virtual packages as `__name[=version[=build_string]]`;
    /// these can be combined with a bare conda subdir (`linux-64`, which auto-names the platform)
    /// or `<name>=<subdir>` (`gpu-linux=linux-64`), but not a bare declared platform name.
    ///
    /// With `--auto-detect`, give at most a single bare `<name>` to name the
    /// detected platform. Virtual-package specs override detected values.
    ///
    /// When any virtual package is set, exactly one platform may be given.
    #[clap(
        num_args=0..,
        value_name = "PLATFORM|NAME=PLATFORM|__NAME[=VERSION[=BUILD]]",
    )]
    pub platform: Vec<String>,

    /// Detect this machine's platform (subdir and virtual packages) instead of
    /// naming a subdir. Optionally pass a single `<name>` to name it; any
    /// virtual-package flags override the detected values. The detected
    /// platform is placed at the top of the list.
    #[clap(long, visible_alias = "auto-detected", visible_alias = "current")]
    pub auto_detect: bool,

    #[clap(flatten)]
    pub virtual_packages: VirtualPackageArgs,

    /// Don't update the environment, only add changed packages to the
    /// lock file.
    #[clap(long, env = "PIXI_NO_INSTALL")]
    pub no_install: bool,

    /// The name of the feature to add the platform to.
    #[clap(long, short)]
    pub feature: Option<FeatureName>,

    /// The environment to add the platform to. The platform is written to
    /// the platforms defined inline on the environment.
    #[clap(long, short, conflicts_with = "feature")]
    pub environment: Option<EnvironmentName>,
}

#[derive(Parser, Debug)]
pub struct EditArgs {
    /// Name of the platform to edit.
    pub name: PixiPlatformName,

    /// Raw virtual-package specs (`__name[=version[=build_string]]`) to
    /// declare or update on this platform. Use the friendly flags
    /// (`--cuda`, `--archspec`, ...) for virtual packages that have one;
    /// this trailing positional list is the escape hatch for everything
    /// else, mirroring the `__name = "..."` raw keys accepted in pixi.toml.
    #[clap(value_name = "__NAME[=VERSION[=BUILD]]")]
    pub raw_virtual_packages: Vec<String>,

    /// Set a new conda subdir for this platform.
    #[clap(long, value_name = "SUBDIR")]
    pub subdir: Option<Subdir>,

    #[clap(flatten)]
    pub virtual_packages: VirtualPackageArgs,

    /// Remove a virtual package by canonical `__name`. Can be repeated.
    #[clap(long = "remove-virtual-package", value_name = "__NAME", num_args = 1)]
    pub remove_virtual_packages: Vec<String>,

    /// Clear all virtual packages before applying any add/upsert operations.
    #[clap(long)]
    pub clear_virtual_packages: bool,

    /// Don't update the environment, only refresh the lock-file.
    #[clap(long, env = "PIXI_NO_INSTALL")]
    pub no_install: bool,
}

/// Reorder a workspace platform. Exactly one of `--before`, `--after`,
/// `--to-top`, `--to-bottom` is required. Order is selection priority: the
/// first declared platform the current machine can run is the one used.
#[derive(Parser, Debug)]
#[clap(group = clap::ArgGroup::new("anchor").required(true).multiple(false))]
pub struct MoveArgs {
    /// Name of the platform to move.
    pub name: PixiPlatformName,

    /// Move it directly before this platform.
    #[clap(long, value_name = "PLATFORM", group = "anchor")]
    pub before: Option<PixiPlatformName>,

    /// Move it directly after this platform.
    #[clap(long, value_name = "PLATFORM", group = "anchor")]
    pub after: Option<PixiPlatformName>,

    /// Move it to the top of the list (highest selection priority).
    #[clap(long, group = "anchor")]
    pub to_top: bool,

    /// Move it to the bottom of the list (lowest selection priority).
    #[clap(long, group = "anchor")]
    pub to_bottom: bool,

    /// Don't update the environment, only refresh the lock-file.
    #[clap(long, env = "PIXI_NO_INSTALL")]
    pub no_install: bool,
}

#[derive(Parser, Debug, Default)]
pub struct RemoveArgs {
    /// The platform name(s) to remove.
    #[clap(required = true, num_args=1.., value_name = "PLATFORM")]
    pub platforms: Vec<PixiPlatformName>,

    /// Don't update the environment, only remove the platform(s) from the
    /// lock file.
    #[clap(long, env = "PIXI_NO_INSTALL")]
    pub no_install: bool,

    /// The name of the feature to remove the platform from.
    #[clap(long, short)]
    pub feature: Option<FeatureName>,

    /// The environment to remove the platform from. The platform is removed
    /// from the platforms defined inline on the environment.
    #[clap(long, short, conflicts_with = "feature")]
    pub environment: Option<EnvironmentName>,
}

#[derive(Parser, Debug, Default)]
pub struct ListArgs {
    /// Emit machine-readable JSON instead of the human view.
    #[clap(long)]
    pub json: bool,

    /// Output the workspace platform names in machine readable format (space
    /// delimited). This output is used for autocomplete.
    #[arg(long, hide(true), conflicts_with = "json")]
    pub machine_readable: bool,
}

#[derive(Parser, Debug)]
pub enum Command {
    /// Adds a platform(s) to the workspace file and updates the lock file.
    #[clap(visible_alias = "a")]
    Add(AddArgs),
    /// Edit an existing workspace platform's subdir and/or virtual packages.
    #[clap(visible_alias = "e")]
    Edit(EditArgs),
    /// Reorder a workspace platform, changing its selection priority.
    #[clap(visible_alias = "mv")]
    Move(MoveArgs),
    /// List every workspace platform with full detail, preceded by the
    /// auto-detected host as a separate entry.
    #[clap(visible_alias = "ls")]
    List(ListArgs),
    /// Remove platform(s) from the workspace file and updates the lock file.
    #[clap(visible_alias = "rm")]
    Remove(RemoveArgs),
}

impl Args {
    fn validate_script_options(&self) -> Result<(), PlatformCommandError> {
        if self.workspace_config.script.is_none() {
            return Ok(());
        }

        let (feature, environment) = match &self.command {
            Command::Add(args) => (&args.feature, &args.environment),
            Command::Remove(args) => (&args.feature, &args.environment),
            Command::Edit(_) | Command::Move(_) | Command::List(_) => return Ok(()),
        };

        let mut unsupported = Vec::new();
        if feature.is_some() {
            unsupported.push("--feature");
        }
        if environment.is_some() {
            unsupported.push("--environment");
        }

        if unsupported.is_empty() {
            Ok(())
        } else {
            Err(PlatformCommandError::ScriptOptions(unsupported.join(", ")))
        }
    }
}

pub async fn execute(args: Args) -> miette::Result<()> {
    args.validate_script_options()?;

    let workspace = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.workspace_config.workspace_locator_start())
        .locate()
        .await?;

    let lock_file_usage = script_lock_file_usage(
        LockFileUsage::Update,
        args.workspace_config.script.is_some(),
        workspace.lock_file_path().is_file(),
    )?;
    let workspace_ctx = cli_workspace_context(workspace.clone());

    // Keep mutation state off the enclosing CLI dispatch futures.
    let result = match args.command {
        Command::Add(args) => Box::pin(execute_add(&workspace_ctx, args, lock_file_usage)).await,
        Command::Edit(args) => Box::pin(execute_edit(&workspace_ctx, args, lock_file_usage)).await,
        Command::Move(args) => Box::pin(execute_move(&workspace_ctx, args, lock_file_usage)).await,
        Command::List(args) => execute_list(&workspace_ctx, args).await,
        Command::Remove(args) => {
            Box::pin(execute_remove(
                &workspace,
                &workspace_ctx,
                args,
                lock_file_usage,
            ))
            .await
        }
    };
    result.map_err(miette::Report::new)
}

async fn execute_add(
    workspace_ctx: &WorkspaceContext<CliInterface>,
    args: AddArgs,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformCommandError> {
    let (custom_specs, platform_entries): (Vec<String>, Vec<String>) = args
        .platform
        .into_iter()
        .partition(|input| input.starts_with("__"));

    // `--auto-detect` detects this machine instead of naming a subdir; any
    // virtual-package flags then override the detected values.
    if args.auto_detect {
        if platform_entries.len() > 1 {
            return Err(PlatformCommandError::AutoDetectNames(
                platform_entries.len(),
            ));
        }
        let explicit_name = match platform_entries.first() {
            None => None,
            Some(entry) if entry.contains('=') => {
                return Err(PlatformCommandError::AutoDetectSubdir);
            }
            Some(name) => Some(parse_platform_name(name)?),
        };
        return execute_add_auto_detected(
            workspace_ctx,
            explicit_name,
            args.virtual_packages,
            &custom_specs,
            args.no_install,
            crate::cli_config::feature_from_flags(args.environment.as_ref(), args.feature.as_ref()),
            lock_file_usage,
        )
        .await;
    }

    if platform_entries.is_empty() {
        return Err(PlatformCommandError::NoPlatform);
    }

    let virtual_packages_present = !args.virtual_packages.is_empty() || !custom_specs.is_empty();

    if virtual_packages_present && platform_entries.len() != 1 {
        return Err(PlatformCommandError::VirtualPackagesPlatformCount(
            platform_entries.len(),
        ));
    }

    let mut virtual_packages = Some(args.virtual_packages);
    let existing_platforms = &workspace_ctx
        .workspace()
        .workspace_manifest()
        .workspace
        .platforms;
    let platforms = platform_entries
        .iter()
        .map(|raw| {
            if !raw.contains('=')
                && let Some(platform) = existing_platforms
                    .iter()
                    .find(|platform| platform.name().as_str() == raw)
            {
                if !virtual_packages_present {
                    return Ok(platform.clone());
                }
                if Subdir::from_str(raw).is_err() {
                    return Err(PlatformCommandError::PlatformAlreadyDefined { name: raw.clone() });
                }
            }
            let (name, subdir) = parse_add_positional(raw)?;
            let specs = if virtual_packages_present {
                virtual_packages
                    .take()
                    .expect("virtual packages require exactly one platform")
                    .into_specs(&custom_specs)?
            } else {
                Vec::new()
            };
            let explicit_name = name.is_some();
            let candidate = PixiPlatform::from_detection(name, subdir, specs)?;
            if !explicit_name
                && existing_platforms.iter().any(|platform| {
                    platform.name() == candidate.name() && !platform.has_same_definition(&candidate)
                })
            {
                return Err(PlatformCommandError::SynthesizedNameCollision {
                    name: candidate.name().clone(),
                    subdir,
                });
            }
            Ok(candidate)
        })
        .collect::<Result<Vec<_>, PlatformCommandError>>()?;

    // Reject duplicate platform positionals so `add linux-64 linux-64` fails
    // loudly instead of silently collapsing, mirroring the virtual-package
    // dedup above.
    let mut seen_platforms = HashSet::new();
    for platform in &platforms {
        let name = platform.name();
        if !seen_platforms.insert(name) {
            return Err(PlatformCommandError::DuplicatePlatform(name.clone()));
        }
    }

    workspace_ctx
        .add_platforms(
            platforms,
            args.no_install,
            crate::cli_config::feature_from_flags(args.environment.as_ref(), args.feature.as_ref()),
            lock_file_usage,
        )
        .await?;
    Ok(())
}

/// Detect this machine, apply any virtual-package overrides on top, and hand the
/// resulting platform to the workspace context for content-dedup, front
/// placement, and reporting.
async fn execute_add_auto_detected(
    workspace_ctx: &WorkspaceContext<CliInterface>,
    explicit_name: Option<PixiPlatformName>,
    virtual_packages: VirtualPackageArgs,
    custom_specs: &[String],
    no_install: bool,
    feature: FeatureName,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformCommandError> {
    let workspace = workspace_ctx.workspace();
    let channels = match &feature {
        FeatureName::Default => GroupedEnvironment::from(workspace.default_environment())
            .channel_urls(&workspace.channel_config())
            .map_err(HostProbeError::Channel)?,
        FeatureName::Environment(name) => {
            let environment = workspace
                .environment(name)
                .ok_or_else(|| EnvironmentFromNameError::Unknown(name.clone()))?;
            GroupedEnvironment::from(environment)
                .channel_urls(&workspace.channel_config())
                .map_err(HostProbeError::Channel)?
        }
        FeatureName::Named(_) => {
            let manifest = workspace.workspace_manifest();
            let named = PrioritizedChannel::sort_channels_by_priority(
                manifest
                    .feature(&feature)
                    .and_then(|feature| feature.channels.as_ref())
                    .unwrap_or(&manifest.workspace.channels),
            )
            .unique()
            .cloned();
            pixi_manifest::resolve_channels(
                named,
                &manifest.workspace.multichannels,
                &workspace.channel_config(),
            )
            .map_err(HostProbeError::Channel)?
            .iter()
            .flat_map(|channel| channel.channels())
            .map(|c| c.base_url.clone())
            .collect()
        }
    };
    let host = workspace
        .detect_host_with_all_detectors_for_channels(&channels)
        .await?;
    let subdir = host.subdir();
    let detected = host.platform()?.clone();
    let overrides = virtual_packages.into_specs(custom_specs)?;
    let merged = merge_virtual_packages(detected.customised_virtual_packages(), overrides);
    let explicit = explicit_name.is_some();
    let candidate = PixiPlatform::from_detection(explicit_name, subdir, merged)?;
    workspace_ctx
        .add_auto_detected_platform(candidate, explicit, no_install, feature, lock_file_usage)
        .await?;
    Ok(())
}

/// Merge user-supplied virtual packages over detected ones: a user spec
/// replaces a detected package of the same name, the rest are kept.
fn merge_virtual_packages(
    detected: Vec<GenericVirtualPackage>,
    overrides: Vec<GenericVirtualPackage>,
) -> Vec<GenericVirtualPackage> {
    let overridden: HashSet<_> = overrides.iter().map(|p| p.name.clone()).collect();
    let mut merged: Vec<GenericVirtualPackage> = detected
        .into_iter()
        .filter(|d| !overridden.contains(&d.name))
        .collect();
    merged.extend(overrides);
    merged
}

async fn execute_edit(
    workspace_ctx: &WorkspaceContext<CliInterface>,
    args: EditArgs,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformCommandError> {
    let insert_or_update_virtual_packages = args
        .virtual_packages
        .into_specs(&args.raw_virtual_packages)?;

    let remove_virtual_packages: Vec<PackageName> = args
        .remove_virtual_packages
        .iter()
        .map(|key| {
            VirtualPackageName::try_from(key.as_str())
                .map(VirtualPackageName::into_package_name)
                .map_err(PlatformCommandError::RemoveVirtualPackage)
        })
        .collect::<Result<_, _>>()?;

    let edit = PlatformEdit {
        set_subdir: args.subdir,
        clear_virtual_packages: args.clear_virtual_packages,
        insert_or_update_virtual_packages,
        remove_virtual_packages,
    };

    if edit.is_noop() {
        let command = <VirtualPackageArgs as clap::Args>::augment_args(clap::Command::new("edit"));
        let flags = command
            .get_arguments()
            .filter_map(clap::Arg::get_long)
            .format_with(", ", |flag, f| f(&format_args!("--{flag}")))
            .to_string();
        return Err(PlatformCommandError::NothingToEdit { flags });
    }

    workspace_ctx
        .edit_platform(args.name, edit, args.no_install, lock_file_usage)
        .await?;
    Ok(())
}

async fn execute_move(
    workspace_ctx: &WorkspaceContext<CliInterface>,
    args: MoveArgs,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformCommandError> {
    let target = match (args.to_top, args.to_bottom, args.before, args.after) {
        (true, _, _, _) => PlatformMove::ToTop,
        (_, true, _, _) => PlatformMove::ToBottom,
        (_, _, Some(before), _) => PlatformMove::Before(before),
        (_, _, _, Some(after)) => PlatformMove::After(after),
        _ => unreachable!("clap's required, exclusive 'anchor' group guarantees one is set"),
    };

    workspace_ctx
        .move_platform(args.name, target, args.no_install, lock_file_usage)
        .await?;
    Ok(())
}

/// Print every workspace platform in full detail, preceded by the
/// auto-detected host as a separate (synthetic) entry. The host comes first
/// so users see what their machine reports before the manifest's declared
/// view. Workspace platforms are emitted in declaration order, separated
/// from the host entry by a dim `---` line in the human view.
async fn execute_list(
    workspace_ctx: &WorkspaceContext<CliInterface>,
    args: ListArgs,
) -> Result<(), PlatformCommandError> {
    let workspace = workspace_ctx.workspace();
    let workspace_platforms: Vec<PixiPlatform> = workspace
        .workspace_manifest()
        .workspace
        .platforms
        .iter()
        .cloned()
        .collect();

    if args.machine_readable {
        let names = workspace_platforms
            .iter()
            .map(|p| p.name().as_str())
            .collect::<Vec<_>>()
            .join(" ");
        return Ok(stdout::println(names)?);
    }

    let host = workspace.detect_host_with_all_detectors().await?;
    let machine = HostMachine::from_host(&host);

    if args.json {
        let mut platforms: Vec<serde_json::Value> =
            Vec::with_capacity(workspace_platforms.len() + 1);
        platforms.push(autodetected_to_json(&machine));
        // Reuse the complete host detection, and probe each other subdir once.
        let mut probed: HashMap<Subdir, Vec<GenericVirtualPackage>> = HashMap::new();
        let cache_dir = pixi_config::get_cache_dir().ok();
        for p in &workspace_platforms {
            let detected: &[GenericVirtualPackage] = if p.subdir() == machine.subdir {
                &machine.detected
            } else {
                probed
                    .entry(p.subdir())
                    .or_insert_with(|| machine_virtual_packages(p.subdir(), cache_dir.as_deref()))
            };
            let users = environments_and_features_using(workspace, p);
            platforms.push(show_to_json(p, &users, detected));
        }

        let value = serde_json::json!({
            "current_subdir": machine.subdir.as_str(),
            "platforms": platforms,
        });
        let json = serde_json::to_string_pretty(&value).map_err(PlatformCommandError::Json)?;
        return Ok(stdout::println(json)?);
    }

    let mut output = format_autodetected_host(&machine);
    if !workspace_platforms.is_empty() {
        output.push_str(&format!(
            "\n{}\n",
            console::style("Platforms:").bold().bright()
        ));
    }
    output.push_str(&format_workspace_platform_rows(workspace, &machine));
    Ok(stdout::print(&output)?)
}

/// Renders the rows under the `Platforms:` header: every workspace platform
/// in declaration order, each followed by its usage lines.
fn format_workspace_platform_rows(
    workspace: &pixi_core::Workspace,
    machine: &HostMachine<'_>,
) -> String {
    let reachability = MachineReachability::compute(workspace, machine);
    let multiple_environments = workspace.environments().len() > 1;
    workspace
        .workspace_manifest()
        .workspace
        .platforms
        .iter()
        .map(|p| {
            let users = environments_and_features_using(workspace, p);
            format_workspace_platform_row(p, machine, &users, &reachability, multiple_environments)
        })
        .collect()
}

async fn execute_remove(
    workspace: &pixi_core::Workspace,
    workspace_ctx: &WorkspaceContext<CliInterface>,
    args: RemoveArgs,
    lock_file_usage: LockFileUsage,
) -> Result<(), PlatformCommandError> {
    let workspace_platforms = workspace.workspace_manifest().workspace.platforms.clone();
    let platforms = args
        .platforms
        .iter()
        .map(|name| {
            workspace_platforms
                .iter()
                .find(|p| p.name() == name)
                .cloned()
                .ok_or_else(|| PlatformCommandError::UnknownPlatform(name.clone()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    workspace_ctx
        .remove_platforms(
            platforms,
            args.no_install,
            crate::cli_config::feature_from_flags(args.environment.as_ref(), args.feature.as_ref()),
            lock_file_usage,
        )
        .await?;
    Ok(())
}

/// Pretty-print rattler's host detection as a "diagnostic" header rather
/// than another `<name>:` row.
fn format_autodetected_host(machine: &HostMachine<'_>) -> String {
    format!(
        "Your current machine was detected as:\n    {}\n",
        inline_entry_body(machine.subdir, &machine.detected)
    )
}

/// Walk all environments + features in the workspace and collect the names of
/// those that reference `platform` by name. Used by the `list` output so the
/// user can see what would break if they remove the entry. Platforms declared
/// inline on an environment live on its synthesized feature; those are
/// reported as inline environment declarations, not as features.
fn environments_and_features_using(
    workspace: &pixi_core::Workspace,
    platform: &PixiPlatform,
) -> PlatformUsers {
    let mut features = Vec::new();
    let mut inline_environments = Vec::new();
    let mut environments = Vec::new();
    let manifest = workspace.workspace_manifest();
    let name = platform.name();

    for (feature_name, feature) in manifest.all_features() {
        if let Some(platforms) = &feature.platforms
            && platforms.contains(name)
        {
            if let Some(environment_name) = feature_name.environment_name() {
                inline_environments.push(environment_name.to_string());
            } else {
                features.push(feature_name.to_string());
            }
        }
    }

    for env in workspace.environments() {
        if env.platforms().contains(name) {
            environments.push(env.name().to_string());
        }
    }

    PlatformUsers {
        features,
        inline_environments,
        environments,
    }
}

struct PlatformUsers {
    features: Vec<String>,
    /// Environments that declare the platform inline (on their synthesized
    /// feature) rather than through a `[feature.<name>]` table.
    inline_environments: Vec<String>,
    environments: Vec<String>,
}

/// Snapshot of the local machine used to color platform rows in `list`:
/// the subdir we target, which subdirs we can run packages from (that one plus
/// arch fallbacks) and which virtual packages rattler detected on the host.
struct HostMachine<'a> {
    subdir: Subdir,
    candidate_subdirs: Vec<Subdir>,
    detected: Cow<'a, [GenericVirtualPackage]>,
}

impl<'a> HostMachine<'a> {
    fn from_host(host: &'a pixi_core::host::HostDetection) -> Self {
        let subdir = host.subdir();
        let candidate_subdirs = candidate_subdirs(subdir);
        let detected = host.capabilities();
        HostMachine {
            subdir,
            candidate_subdirs,
            detected,
        }
    }

    /// `true` when a platform with this subdir can actually run on the
    /// current host -- includes architecture fallbacks (`Win64` → `Win32`,
    /// `Osx*` → `Osx64`).
    fn covers_subdir(&self, subdir: Subdir) -> bool {
        self.candidate_subdirs.contains(&subdir)
    }

    /// Whether this declaration permits the host in preselection.
    /// Custom names are checked only through locked requirements.
    fn satisfies(&self, declared: &GenericVirtualPackage) -> bool {
        !is_builtin_virtual_package(declared.name.as_normalized())
            || capability_satisfied_by(declared, &self.detected)
    }

    /// Does the current machine support running this platform? Combines
    /// the subdir check with the per-VP satisfaction check on user-customized
    /// built-in virtual packages. Subdir defaults are pixi's baseline, not host
    /// requirements. Used to color the row and its env/feature references.
    fn supports(&self, platform: &PixiPlatform) -> bool {
        let subdir = platform.subdir();
        if !self.covers_subdir(subdir) {
            return false;
        }
        pixi_manifest::toml::inline_virtual_package_specs(
            platform.manifest_virtual_package_records().as_ref(),
            Some(&subdir_default_virtual_packages(subdir)),
        )
        .iter()
        .all(|spec| spec.packages.iter().all(|p| self.satisfies(p)))
    }
}

/// Names of environments and features that have no platform supported by
/// the current machine. Used to dim those names in the `Used in ...`
/// continuation lines so they stand out as "won't run here".
struct MachineReachability {
    unreachable_environments: HashSet<String>,
    unreachable_features: HashSet<String>,
}

impl MachineReachability {
    fn compute(workspace: &pixi_core::Workspace, machine: &HostMachine<'_>) -> Self {
        let manifest = workspace.workspace_manifest();
        let supported: HashSet<&str> = manifest
            .workspace
            .platforms
            .iter()
            .filter(|p| machine.supports(p))
            .map(|p| p.name().as_str())
            .collect();

        let unreachable_environments: HashSet<String> = workspace
            .environments()
            .iter()
            .filter(|env| {
                !env.platforms()
                    .iter()
                    .any(|name| supported.contains(name.as_str()))
            })
            .map(|env| env.name().to_string())
            .collect();

        let unreachable_features: HashSet<String> = manifest
            .user_features()
            .filter_map(|(name, feat)| {
                // Only features that pin a `platforms = [...]` list can be
                // "unreachable"; an implicit-platforms feature inherits
                // the workspace's set and is reachable iff any workspace
                // platform is reachable.
                let platforms = feat.platforms.as_ref()?;
                let reachable = platforms.iter().any(|n| supported.contains(n.as_str()));
                (!reachable).then(|| name.to_string())
            })
            .collect();

        MachineReachability {
            unreachable_environments,
            unreachable_features,
        }
    }
}

/// One row in the `Platforms:` block. Supported platforms are bold; blocking
/// subdir / virtual packages are dimmed. Followed by indented usage lines:
/// `Used in environments:` (only when the workspace has more than one
/// environment), `Used in features    :`, and `Declared inline in
/// environments:`, each emitted only when the manifest references the
/// platform, with unreachable names dimmed.
fn format_workspace_platform_row(
    platform: &PixiPlatform,
    machine: &HostMachine<'_>,
    users: &PlatformUsers,
    reachability: &MachineReachability,
    multiple_environments: bool,
) -> String {
    let subdir = platform.subdir();
    let subdir_ok = machine.covers_subdir(subdir);

    let mut parts: Vec<String> = Vec::new();
    let subdir_text = format!("platform={}", subdir.as_str());
    parts.push(if subdir_ok {
        subdir_text
    } else {
        console::style(subdir_text).dim().to_string()
    });

    let mut all_vps_ok = true;
    for spec in pixi_manifest::toml::inline_virtual_package_specs(
        platform.manifest_virtual_package_records().as_ref(),
        Some(&subdir_default_virtual_packages(subdir)),
    ) {
        let satisfied = spec.packages.iter().all(|p| machine.satisfies(p));
        if !satisfied {
            all_vps_ok = false;
        }
        parts.push(if satisfied {
            spec.rendered
        } else {
            console::style(spec.rendered).dim().to_string()
        });
    }

    let supported = subdir_ok && all_vps_ok;
    let name_styled = if supported {
        console::style(platform.name().as_str()).bold().bright()
    } else {
        // Unstyled but kept as the rest of the row's prefix; without this
        // the unsupported names blend in with the body keys.
        console::style(platform.name().as_str())
    };
    let suffix = if supported {
        " (supported by current machine)"
    } else {
        ""
    };
    let mut row = format!("{name_styled}: {body}{suffix}\n", body = parts.join(", "),);
    // Indented usage lines. The labels are padded so the two colons line
    // up when both are emitted; either is omitted if nothing references
    // the platform from that side. Names of environments/features that
    // have no reachable platform on this machine are dimmed so users can
    // see at a glance which references they can act on locally.
    if multiple_environments && !users.environments.is_empty() {
        row.push_str(&format!(
            "    Used in environments: {}\n",
            format_user_names(&users.environments, &reachability.unreachable_environments),
        ));
    }
    if !users.features.is_empty() {
        row.push_str(&format!(
            "    Used in features    : {}\n",
            format_user_names(&users.features, &reachability.unreachable_features),
        ));
    }
    if !users.inline_environments.is_empty() {
        row.push_str(&format!(
            "    Declared inline in environments: {}\n",
            format_user_names(
                &users.inline_environments,
                &reachability.unreachable_environments
            ),
        ));
    }
    row
}

/// Join `names` as a comma-separated list, dimming any entry that's in
/// `unreachable`.
fn format_user_names(names: &[String], unreachable: &HashSet<String>) -> String {
    names
        .iter()
        .map(|name| {
            if unreachable.contains(name) {
                console::style(name).dim().to_string()
            } else {
                name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Plain (no styling) `platform=...[, key=value, ...]` body used by the
/// host-detection header. The header is informational, so the body is
/// emitted verbatim without the match-aware dimming the workspace rows
/// use.
fn inline_entry_body(subdir: Subdir, declared: &[GenericVirtualPackage]) -> String {
    let mut parts = vec![format!("platform={}", subdir.as_str())];
    parts.extend(render_friendly(
        declared,
        Some(&subdir_default_virtual_packages(subdir)),
    ));
    parts.join(", ")
}

/// Render `declared` virtual packages in the friendly `key=value` form used
/// consistently across `pixi info` and `pixi workspace platform` text and
/// JSON output. When `baseline` (the subdir defaults) is given, entries
/// matching it are filtered out.
fn render_friendly(
    declared: &[GenericVirtualPackage],
    baseline: Option<&[GenericVirtualPackage]>,
) -> Vec<String> {
    pixi_manifest::toml::inline_virtual_package_specs(declared, baseline)
        .into_iter()
        .map(|spec| spec.rendered)
        .collect()
}

/// `detected` is what this machine reports for the row's subdir, so a consumer
/// can diff it against the row's declared packages. Sparse for a subdir this
/// machine cannot speak about, which is the honest answer.
fn show_to_json(
    platform: &PixiPlatform,
    users: &PlatformUsers,
    detected: &[GenericVirtualPackage],
) -> serde_json::Value {
    let detected: Vec<String> = render_friendly(detected, None);
    serde_json::json!({
        "name": platform.name().as_str(),
        "subdir": platform.subdir().as_str(),
        "virtual_packages": render_friendly(
            platform.manifest_virtual_package_records().as_ref(),
            Some(&subdir_default_virtual_packages(platform.subdir())),
        ),
        "detected_virtual_packages": detected,
        "features": users.features,
        "declared_inline_in_environments": users.inline_environments,
        "environments": users.environments,
    })
}

/// JSON counterpart to [`format_autodetected_host`]. Carries the same data
/// shape as a real platform entry plus an `is_autodetected: true` marker so
/// downstream tooling can tell synthetic rows apart from declared ones.
fn autodetected_to_json(machine: &HostMachine<'_>) -> serde_json::Value {
    let detected: Vec<String> = render_friendly(&machine.detected, None);
    serde_json::json!({
        "name": "current",
        "subdir": machine.subdir.as_str(),
        "virtual_packages": Vec::<String>::new(),
        "detected_virtual_packages": detected,
        "features": Vec::<String>::new(),
        "declared_inline_in_environments": Vec::<String>::new(),
        "environments": Vec::<String>::new(),
        "is_current": true,
        "is_autodetected": true,
    })
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;
    use pixi_core::Workspace;
    use pixi_manifest::platform::PixiPlatformError;

    use super::*;

    /// A workspace where a real feature and an inline environment both
    /// declare the sole workspace platform.
    fn inline_declaration_workspace() -> Workspace {
        Workspace::from_str(
            std::path::Path::new("pixi.toml"),
            r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]

            [feature.cuda]
            platforms = ["linux-64"]

            [environments]
            gpu = ["cuda"]

            [environments.dev]
            platforms = ["linux-64"]

            [environments.dev.dependencies]
            git = "*"
            "#,
        )
        .unwrap()
    }

    /// A host that runs linux-64 with no customised virtual packages.
    fn linux_machine() -> HostMachine<'static> {
        HostMachine {
            subdir: Subdir::Linux64,
            candidate_subdirs: vec![Subdir::Linux64],
            detected: Cow::Borrowed(&[]),
        }
    }

    #[test]
    fn list_reports_inline_environment_declarations_separately() {
        let workspace = inline_declaration_workspace();
        let rows = format_workspace_platform_rows(&workspace, &linux_machine());
        insta::assert_snapshot!(rows, @r"
        linux-64: platform=linux-64 (supported by current machine)
            Used in environments: default, gpu, dev
            Used in features    : cuda
            Declared inline in environments: dev
        ");
    }

    #[test]
    fn list_json_reports_inline_environment_declarations_separately() {
        let workspace = inline_declaration_workspace();
        let platform = (&workspace)
            .workspace_manifest()
            .workspace
            .platforms
            .iter()
            .next()
            .expect("manifest declares one platform");
        let users = environments_and_features_using(&workspace, platform);
        let json = show_to_json(platform, &users, &[]);
        assert_eq!(json["features"], serde_json::json!(["cuda"]));
        assert_eq!(
            json["declared_inline_in_environments"],
            serde_json::json!(["dev"])
        );
        assert_eq!(
            json["environments"],
            serde_json::json!(["default", "gpu", "dev"])
        );
    }

    #[tokio::test]
    async fn rejects_adding_glibc_on_windows() {
        let workspace = Workspace::from_str(
            std::path::Path::new("pixi.toml"),
            r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#,
        )
        .unwrap();

        let ctx = cli_workspace_context(workspace);

        let err = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["win-custom=win-64".into()],
                virtual_packages: VirtualPackageArgs {
                    glibc: Some("2.28".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                PlatformCommandError::Platform(PixiPlatformError::VirtualPackageSubdirMismatch { ref vp, subdir: Subdir::Win64 }) if vp.as_normalized() == "__glibc",
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_adding_macos_on_linux() {
        let workspace = Workspace::from_str(
            std::path::Path::new("pixi.toml"),
            r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#,
        )
        .unwrap();

        let ctx = cli_workspace_context(workspace);

        let err = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-custom=linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    macos: Some("14".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                PlatformCommandError::Platform(PixiPlatformError::VirtualPackageSubdirMismatch { ref vp, subdir: Subdir::Linux64 }) if vp.as_normalized() == "__osx"
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_edit_macos_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pixi.toml");
        let toml = r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#;
        fs_err::write(&manifest_path, toml).unwrap();
        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        let err = execute_edit(
            &ctx,
            EditArgs {
                name: PixiPlatformName::try_from("linux-64").unwrap(),
                clear_virtual_packages: false,
                virtual_packages: VirtualPackageArgs {
                    macos: Some("14".into()),
                    ..Default::default()
                },
                raw_virtual_packages: vec![],
                subdir: None,
                remove_virtual_packages: vec![],
                no_install: true,
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("virtual package '__osx' cannot be used with subdir 'linux-64'"),
            "{err}"
        );
    }

    #[test]
    fn into_specs_accepts_glibc_on_linux() {
        let args = VirtualPackageArgs {
            glibc: Some("2.28".into()),
            ..Default::default()
        };
        let specs = args.into_specs(&[]).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name.as_normalized(), "__glibc");
        assert_eq!(specs[0].version.to_string(), "2.28");
    }

    #[test]
    fn into_specs_cuda_and_cuda_arch_produce_both_packages() {
        let args = VirtualPackageArgs {
            cuda: Some("12.0".into()),
            cuda_arch: Some("8.6".into()),
            ..Default::default()
        };
        let specs = args.into_specs(&[]).unwrap();
        let by_name: std::collections::HashMap<_, _> = specs
            .iter()
            .map(|s| (s.name.as_normalized(), s.version.to_string()))
            .collect();
        assert_eq!(by_name.get("__cuda").map(String::as_str), Some("12.0"));
        assert_eq!(by_name.get("__cuda_arch").map(String::as_str), Some("8.6"));
    }

    /// `__amdgpu` carries no value, so `--amdgpu-arch` alone declares it too.
    #[test]
    fn into_specs_amdgpu_arch_implies_amdgpu() {
        let args = VirtualPackageArgs {
            amdgpu_arch: Some("gfx90a".into()),
            ..Default::default()
        };
        let specs = args.into_specs(&[]).unwrap();
        let by_name: std::collections::HashMap<_, _> = specs
            .iter()
            .map(|s| (s.name.as_normalized(), s.version.to_string()))
            .collect();
        assert_eq!(by_name.get("__amdgpu").map(String::as_str), Some("0"));
        assert_eq!(
            by_name.get("__amdgpu_arch").map(String::as_str),
            Some("9.0.10")
        );

        let invalid = VirtualPackageArgs {
            amdgpu_arch: Some("9.0.10".into()),
            ..Default::default()
        };
        assert!(matches!(
            invalid.into_specs(&[]),
            Err(PlatformCommandError::VirtualPackageFlag {
                flag: "--amdgpu-arch",
                ..
            })
        ));
    }

    #[test]
    fn into_specs_accepts_build_strings_like_the_manifest() {
        let args = VirtualPackageArgs {
            cuda: Some("12.0=h1".into()),
            glibc: Some("2.28".into()),
            ..Default::default()
        };
        let specs = args.into_specs(&[]).unwrap();
        let rendered: Vec<String> = specs
            .iter()
            .map(pixi_manifest::platform::format_virtual_package)
            .collect();
        assert_eq!(rendered, ["__cuda=12.0=h1", "__glibc=2.28"]);

        let args = VirtualPackageArgs {
            cuda: Some("=h1".into()),
            ..Default::default()
        };
        let err = args.into_specs(&[]).unwrap_err();
        assert!(
            matches!(
                &err,
                PlatformCommandError::VirtualPackageFlag { flag: "--cuda", message }
                    if message.contains("'=h1' is not a valid version and build string")
            ),
            "{err:?}"
        );
    }

    #[test]
    fn parse_raw_virtual_package_rejects_invalid_build_strings() {
        for spec in ["__foo=1=special=build", "__foo=1=a-b", "__foo=1="] {
            let error = parse_raw_virtual_package(spec).unwrap_err();
            assert!(
                matches!(&error, PlatformCommandError::VirtualPackage(message) if message.contains("build string")),
                "{spec}: {error:?}"
            );
        }
    }

    #[test]
    fn parse_raw_virtual_package_defaults_omitted_version() {
        let package = parse_raw_virtual_package("__site_service").unwrap();
        assert_eq!(package.name.as_normalized(), "__site_service");
        assert_eq!(package.version.to_string(), "0");
        assert_eq!(package.build_string, "0");
    }

    #[test]
    fn parse_raw_virtual_package_rejects_names_the_manifest_rejects() {
        for spec in [
            "cud=1",
            "site_service=1",
            "__=1",
            "__a..b=1",
            "__a__b=1",
            "__-x=1",
            "___x=1",
        ] {
            assert!(
                matches!(
                    parse_raw_virtual_package(spec),
                    Err(PlatformCommandError::VirtualPackageName { .. })
                ),
                "{spec} must be rejected"
            );
        }
    }

    #[test]
    fn into_specs_rejects_unknown_archspec() {
        let args = VirtualPackageArgs {
            archspec: Some("x86-64-v3".into()),
            ..Default::default()
        };
        let error = args.into_specs(&[]).unwrap_err();
        assert!(
            matches!(&error, PlatformCommandError::VirtualPackage(message) if message.contains("did you mean 'x86_64_v3'")),
            "{error:?}"
        );
        let error = parse_raw_virtual_package("__archspec=0=x86_64_v3=oops").unwrap_err();
        assert!(
            matches!(&error, PlatformCommandError::VirtualPackage(message) if message.contains("not a known archspec")),
            "{error:?}"
        );
    }

    #[test]
    fn into_specs_rejects_custom_positional_duplicate_of_builtin_flag() {
        let args = VirtualPackageArgs {
            cuda: Some("12.0".into()),
            ..Default::default()
        };
        let error = args.into_specs(&["__cuda=11.0".to_string()]).unwrap_err();
        assert!(
            matches!(&error, PlatformCommandError::DuplicateVirtualPackage(name) if name == "__cuda"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn add_unnamed_subdir_with_vp() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pixi.toml");
        let toml = r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#;
        fs_err::write(&manifest_path, toml).unwrap();
        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        let result = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into(), "__cuda=14".into()],
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await;
        assert!(
            result.is_ok(),
            "creating unnamed platform with a virtual package should be accepted unexpected error: {result:?}"
        );
        let result_toml = fs_err::read_to_string(&manifest_path).unwrap();
        assert_snapshot!(result_toml, @r#"

        [workspace]
        name = "platform-test"
        channels = []
        platforms = ["linux-64", { subdir = "linux-64", cuda = "14" }]
        "#);
    }

    #[tokio::test]
    async fn add_unnamed_subdir_with_vp_collapses_to_default() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pixi.toml");
        let toml = r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["osx-64"]
            "#;
        fs_err::write(&manifest_path, toml).unwrap();
        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        let result = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    glibc: Some("2.28".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await;
        assert!(
            result.is_ok(),
            "creating unnamed platform with a virtual package should be accepted unexpected error: {result:?}"
        );
        let result_toml = fs_err::read_to_string(&manifest_path).unwrap();
        assert_snapshot!(result_toml, @r#"

        [workspace]
        name = "platform-test"
        channels = []
        platforms = ["osx-64", "linux-64"]
        "#);
    }

    #[tokio::test]
    async fn add_subdir_with_vp_named_as_subdir_rejected() {
        let workspace = Workspace::from_str(
            std::path::Path::new("pixi.toml"),
            r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#,
        )
        .unwrap();

        let ctx = cli_workspace_context(workspace);

        let err = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64=linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    glibc: Some("2.28".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                PlatformCommandError::Platform(PixiPlatformError::IsSubdirPlatform),
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn adding_rejected_existing_named_platform() {
        let workspace = Workspace::from_str(
            std::path::Path::new("pixi.toml"),
            r#"
                [workspace]
                name = "platform-test"
                channels = []
                platforms = [ {name = "my-gpu", subdir = "linux-64", cuda = "12"} ]
                "#,
        )
        .unwrap();

        let ctx = cli_workspace_context(workspace);

        let err = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["my-gpu".into()],
                virtual_packages: VirtualPackageArgs {
                    cuda: Some("14".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                PlatformCommandError::PlatformAlreadyDefined{ ref name} if name == "my-gpu"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn add_unnamed_subdir_vp_collision_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pixi.toml");
        let initial_toml = r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#;
        fs_err::write(&manifest_path, initial_toml).unwrap();

        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        // First call synthesizes `linux-64-cuda-12-1` (CUDA version 12.1).
        execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    cuda: Some("12.1".into()),
                    ..Default::default()
                },
                no_install: true,
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap();

        let after_first = fs_err::read_to_string(&manifest_path).unwrap();

        // Reload workspace so the manifest reflects the first add, then run
        // the second call (`__cuda=12=1`), which synthesizes the same name
        // but represents version 12, build 1.
        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        let err = execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into(), "__cuda=12=1".into()],
                no_install: true,
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string().contains("linux-64-cuda-12-1"),
            "expected collision error to mention synthesized name, got: {err}"
        );

        assert!(
            matches!(
                err,
                PlatformCommandError::SynthesizedNameCollision{ ref name, subdir: Subdir::Linux64} if name.as_str() == "linux-64-cuda-12-1"),
            "{err:?}"
        );

        let after_second = fs_err::read_to_string(&manifest_path).unwrap();
        assert_eq!(after_second, after_first);
    }

    #[tokio::test]
    async fn add_unnamed_subdir_same_vp_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pixi.toml");
        let initial_toml = r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#;
        fs_err::write(&manifest_path, initial_toml).unwrap();

        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    cuda: Some("12.1".into()),
                    ..Default::default()
                },
                no_install: true,
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap();

        let after_first = fs_err::read_to_string(&manifest_path).unwrap();
        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    cuda: Some("12.1".into()),
                    ..Default::default()
                },
                no_install: true,
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap();
        let after_second = fs_err::read_to_string(&manifest_path).unwrap();
        assert_eq!(after_second, after_first);
    }

    #[tokio::test]
    async fn add_explicit_name_matching_synthesized_name_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("pixi.toml");
        let initial_toml = r#"
            [workspace]
            name = "platform-test"
            channels = []
            platforms = ["linux-64"]
            "#;
        fs_err::write(&manifest_path, initial_toml).unwrap();

        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64".into()],
                virtual_packages: VirtualPackageArgs {
                    cuda: Some("12.1".into()),
                    ..Default::default()
                },
                no_install: true,
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap();

        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let ctx = cli_workspace_context(workspace);

        execute_add(
            &ctx,
            AddArgs {
                platform: vec!["linux-64-cuda-12-1=linux-64".into(), "__cuda=12=1".into()],
                no_install: true,
                ..Default::default()
            },
            LockFileUsage::Frozen,
        )
        .await
        .unwrap();
        let after_second = fs_err::read_to_string(&manifest_path).unwrap();
        assert_snapshot!(after_second, @r#"

        [workspace]
        name = "platform-test"
        channels = []
        platforms = ["linux-64", { subdir = "linux-64", __cuda = "12=1" }]
        "#);
    }
}
