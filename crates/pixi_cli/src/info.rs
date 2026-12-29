use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::Entry},
    fmt::Display,
    path::PathBuf,
    sync::Arc,
};

use chrono::{DateTime, Local};
use clap::Parser;
use fancy_display::FancyDisplay;
use itertools::Itertools;
use pixi_config::{CacheDirError, ConfigCliTls, DetectorDecision, consent_origin};
use pixi_consts::consts;
use pixi_core::environment::{PlatformData, RequiredPlatform};
use pixi_core::host::{
    DenyAll, DetectedValue, DetectionSource, HostDetectError, HostDetection, HostDetector,
    HostProbeError, SkipReason, WantedNames, consent_key_argument,
};
use pixi_core::workspace::{
    errors::SkippedPlatform,
    grouped_environment::GroupedEnvironment,
    platform_selection::{DiagnosticSelector, PlatformSelectionSource},
};
use pixi_global::{BinDir, EnvRoot, common::GlobalDirError, project::ManifestDirError};
use pixi_manifest::platform::subdir_default_virtual_packages;
use pixi_manifest::toml::inline_virtual_package_specs;
use pixi_manifest::{EnvironmentName, FeatureName, PixiPlatformName};
use pixi_manifest::{FeaturesExt, HasFeaturesIter, HasWorkspaceManifest};
use pixi_progress::await_in_progress;
use pixi_task::TaskName;
use pixi_utils::{
    reqwest::{EffectiveTlsRootCerts, effective_tls_root_certs, tls_backend},
    tls::Certificates,
};
use rattler_conda_types::GenericVirtualPackage;
use rattler_conda_types::ParseChannelError;
use rattler_networking::authentication_storage::{self, backends::file::FileStorageError};
use rattler_virtual_package_detectors::merge_results;
use serde::Serialize;
use serde_with::{DisplayFromStr, serde_as};
use tokio::task::spawn_blocking;

use crate::cli_config::WorkspaceConfig;

static WIDTH: usize = 19;

/// Get information about the pixi installation and current workspace.
#[derive(Parser, Debug)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub tls: ConfigCliTls,

    /// Show cache and environment size
    #[arg(long)]
    extended: bool,

    /// Whether to show the output as JSON or not
    #[arg(long)]
    json: bool,

    #[clap(flatten)]
    pub project_config: WorkspaceConfig,
}

#[derive(Serialize)]
pub struct WorkspaceInfo {
    name: String,
    manifest_path: PathBuf,
    last_updated: Option<String>,
    pixi_folder_size: Option<String>,
    version: Option<String>,
    tls_root_certs: EffectiveTlsRootCerts,
}

#[derive(Serialize)]
pub struct PlatformInfo {
    name: PixiPlatformName,
    subdir: String,
    /// Friendly `key=value` form, used for both text and `--json`.
    virtual_packages: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    constrains: Vec<String>,
}

/// Render `declared` in the friendly `key=value` form, optionally filtering
/// `baseline` (the subdir defaults).
fn friendly_virtual_packages(
    declared: &[GenericVirtualPackage],
    baseline: Option<&[GenericVirtualPackage]>,
) -> Vec<String> {
    inline_virtual_package_specs(declared, baseline)
        .into_iter()
        .map(|spec| spec.rendered)
        .collect()
}

impl From<&pixi_manifest::PixiPlatform> for PlatformInfo {
    fn from(platform: &pixi_manifest::PixiPlatform) -> Self {
        Self {
            name: platform.name().clone(),
            subdir: platform.subdir().to_string(),
            // Declared platform: filter the subdir defaults, like `platform list`.
            virtual_packages: friendly_virtual_packages(
                platform.manifest_virtual_package_records().as_ref(),
                Some(&subdir_default_virtual_packages(platform.subdir())),
            ),
            constrains: Vec::new(),
        }
    }
}

impl From<&PlatformData> for PlatformInfo {
    fn from(data: &PlatformData) -> Self {
        Self {
            name: data.subdir().into(),
            subdir: data.subdir().to_string(),
            virtual_packages: friendly_virtual_packages(data.virtual_packages(), None),
            constrains: Vec::new(),
        }
    }
}

/// Built from a marker-file [`RequiredPlatform`]. Its entries are match specs
/// rather than concrete virtual packages, so they are shown as written -- a
/// requirement is a constraint, and there is no friendly manifest key for one.
impl From<&RequiredPlatform> for PlatformInfo {
    fn from(data: &RequiredPlatform) -> Self {
        Self {
            name: data.subdir().into(),
            subdir: data.subdir().to_string(),
            virtual_packages: data.requirement_strings(),
            constrains: data.constrain_strings(),
        }
    }
}

/// Human-readable representation of a platform entry in the `pixi info`
/// output, with optional virtual packages and conditional constraints.
fn format_platform(info: &PlatformInfo) -> String {
    match (info.virtual_packages.is_empty(), info.constrains.is_empty()) {
        (true, true) => info.name.to_string(),
        (false, true) => format!("{} ({})", info.name, info.virtual_packages.join(", ")),
        (true, false) => format!("{} (constrains: {})", info.name, info.constrains.join(", ")),
        (false, false) => format!(
            "{} ({}; constrains: {})",
            info.name,
            info.virtual_packages.join(", "),
            info.constrains.join(", ")
        ),
    }
}

/// The platform diagnostics selected for an environment, and how.
struct SelectedPlatform {
    platform: PlatformInfo,
    source: PlatformSelectionSource,
}

/// Serializes as `selected_platform` and `selected_platform_source`, both null
/// when no platform was selected.
struct SelectedPlatformFields(Option<SelectedPlatform>);

impl Serialize for SelectedPlatformFields {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields = serializer.serialize_struct("SelectedPlatformFields", 2)?;
        fields.serialize_field(
            "selected_platform",
            &self.0.as_ref().map(|selected| &selected.platform),
        )?;
        fields.serialize_field(
            "selected_platform_source",
            &self.0.as_ref().map(|selected| selected.source),
        )?;
        fields.end()
    }
}

#[derive(Serialize)]
pub struct EnvironmentInfo {
    name: EnvironmentName,
    features: Vec<FeatureName>,
    solve_group: Option<String>,
    environment_size: Option<String>,
    dependencies: Vec<String>,
    pypi_dependencies: Vec<String>,
    platforms: Vec<PlatformInfo>,
    #[serde(flatten)]
    selected_platform: SelectedPlatformFields,
    skipped_platforms: Vec<SkippedPlatform>,
    resolved_platform: Option<PlatformInfo>,
    minimum_supported_platform: Option<PlatformInfo>,
    tasks: Vec<TaskName>,
    channels: Vec<String>,
    prefix: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_package_detection_error: Option<String>,
}

impl Display for EnvironmentInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bold = console::Style::new().bold();
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Environment"),
            self.name.fancy_display().bold()
        )?;
        if let Some(error) = &self.virtual_package_detection_error {
            writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Detection error"), error)?;
        }
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Features"),
            self.features
                .iter()
                .map(|feature| feature.fancy_display())
                .format(", ")
        )?;
        if let Some(solve_group) = &self.solve_group {
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Solve group"),
                consts::SOLVE_GROUP_STYLE.apply_to(solve_group)
            )?;
        }
        if let Some(size) = &self.environment_size {
            writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Environment size"), size)?;
        }
        if !self.channels.is_empty() {
            let channels_list = self.channels.iter().format(", ");
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Channels"),
                channels_list
            )?;
        }
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Dependency count"),
            self.dependencies.len()
        )?;
        if !self.dependencies.is_empty() {
            let dependencies_list = self.dependencies.iter().map(|d| d.to_string()).format(", ");
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Dependencies"),
                dependencies_list
            )?;
        }

        if !self.pypi_dependencies.is_empty() {
            let dependencies_list = self
                .pypi_dependencies
                .iter()
                .map(|d| d.to_string())
                .format(", ");
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("PyPI Dependencies"),
                dependencies_list
            )?;
        }

        if !self.platforms.is_empty() {
            let platform_list = self.platforms.iter().map(format_platform).format(", ");
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Target platforms"),
                platform_list
            )?;
        }

        if let Some(selected) = &self.selected_platform.0 {
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Selected platform"),
                format_platform(&selected.platform)
            )?;
            let source = match selected.source {
                PlatformSelectionSource::Explicit => "explicit",
                PlatformSelectionSource::Installed => "installed",
                PlatformSelectionSource::HostMatch => "host match",
                PlatformSelectionSource::LockFallback => "lock fallback",
                PlatformSelectionSource::HostBaseline => "host baseline",
            };
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Selection source"),
                source
            )?;
        }
        for skipped in &self.skipped_platforms {
            writeln!(
                f,
                "{:>WIDTH$}: {} ({})",
                bold.apply_to("Skipped platform"),
                skipped.platform,
                skipped.reason
            )?;
        }

        if let Some(resolved) = &self.resolved_platform {
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Resolved platform"),
                format_platform(resolved)
            )?;
        }
        // Always shown so users know where to look for the minimum platform;
        // it's only computed once the environment has been installed.
        let minimum = self.minimum_supported_platform.as_ref().map_or_else(
            || {
                console::style("available after `pixi install`")
                    .dim()
                    .to_string()
            },
            format_platform,
        );
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Minimum platform"),
            minimum
        )?;

        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Prefix location"),
            self.prefix.display()
        )?;

        if !self.tasks.is_empty() {
            let tasks_list = self
                .tasks
                .iter()
                .filter_map(|t| {
                    if !t.as_str().starts_with('_') {
                        Some(t.fancy_display())
                    } else {
                        None
                    }
                })
                .format(", ");
            writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Tasks"), tasks_list)?;
        }
        Ok(())
    }
}

/// Information about `pixi global`
#[derive(Serialize)]
struct GlobalInfo {
    bin_dir: PathBuf,
    env_dir: PathBuf,
    manifest: PathBuf,
    tls_root_certs: EffectiveTlsRootCerts,
}
impl Display for GlobalInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bold = console::Style::new().bold();
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Bin dir"),
            self.bin_dir.to_string_lossy()
        )?;
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Environment dir"),
            self.env_dir.to_string_lossy()
        )?;
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Manifest dir"),
            self.manifest.to_string_lossy()
        )?;
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("TLS root certs"),
            self.tls_root_certs
        )?;
        Ok(())
    }
}

/// One virtual package detector the channels register, and what became of
/// it on this machine.
#[derive(Serialize)]
pub struct DetectorInfo {
    /// The registering channel's base URL without credentials.
    origin: String,
    /// The detector package.
    detector: String,
    /// `ran`, `cached`, `failed` or `skipped`.
    state: String,
    /// Why it failed or was skipped.
    detail: Option<String>,
    /// What it reported, as `__name=version=build` or `__name absent`.
    virtual_packages: Vec<String>,
}

impl DetectorInfo {
    /// The detectors of `host` in the order they were reported: those that
    /// ran, then those that failed, then those that were skipped.
    fn from_host(host: &HostDetection, config: &pixi_config::Config) -> Vec<Self> {
        let mut ran: Vec<Self> = Vec::new();
        for result in host.detector_results() {
            let DetectionSource::Detector {
                origin,
                detector,
                from_cache,
                ..
            } = &result.source
            else {
                continue;
            };
            let reported = match &result.value {
                DetectedValue::Absent => format!("{} absent", result.name.as_normalized()),
                DetectedValue::Present(_) => result
                    .virtual_package()
                    .map(|package| package.to_string())
                    .unwrap_or_default(),
            };
            let origin = consent_origin(origin);
            let origin = origin.as_str();
            let detector = detector.as_source();
            match ran
                .iter_mut()
                .find(|info| info.origin == origin && info.detector == detector)
            {
                Some(info) => info.virtual_packages.push(reported),
                None => ran.push(Self {
                    origin: origin.to_string(),
                    detector: detector.to_string(),
                    state: if *from_cache { "cached" } else { "ran" }.to_string(),
                    detail: None,
                    virtual_packages: vec![reported],
                }),
            }
        }
        let failed = host.detector_failures().iter().map(|failure| {
            let detail = match &failure.stderr {
                Some(stderr) if !stderr.trim().is_empty() => {
                    format!("{}\n{}", failure.message, stderr.trim_end())
                }
                _ => failure.message.clone(),
            };
            Self {
                origin: failure.origin.to_string(),
                detector: failure.detector.as_source().to_string(),
                state: "failed".to_string(),
                detail: Some(detail),
                virtual_packages: Vec::new(),
            }
        });
        let skipped = host.skipped_detectors().iter().map(|skipped| {
            let origin = consent_origin(&skipped.origin);
            let detail = match &skipped.reason {
                SkipReason::TargetIsNotHost { override_variables } => {
                    format!(
                        "the target platform is not this machine's; set {} to supply its virtual packages",
                        override_variables.join(", ")
                    )
                }
                SkipReason::NoWantedName => {
                    "none of its virtual packages is needed, or all are overridden".to_string()
                }
                SkipReason::ConsentDenied => match config
                    .virtual_package_detectors
                    .consent(&origin)
                {
                    Some(DetectorDecision::Deny) => "denied in the configuration".to_string(),
                    _ => format!(
                        "no decision yet. Trust this channel with `pixi config set --shared \
                         {} allow`, or use `--local` for this repository",
                        consent_key_argument(&origin),
                    ),
                },
            };
            Self {
                origin: origin.to_string(),
                detector: skipped.detector.as_source().to_string(),
                state: "skipped".to_string(),
                detail: Some(detail),
                virtual_packages: Vec::new(),
            }
        });
        ran.into_iter().chain(failed).chain(skipped).collect()
    }
}

impl Display for DetectorInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.origin, self.detector, self.state)?;
        if !self.virtual_packages.is_empty() {
            write!(f, ", {}", self.virtual_packages.join(", "))?;
        }
        if let Some(detail) = &self.detail {
            write!(f, " ({detail})")?;
        }
        Ok(())
    }
}

#[serde_as]
#[derive(Serialize)]
pub struct Info {
    platform: String,
    #[serde_as(as = "Vec<DisplayFromStr>")]
    virtual_packages: Vec<GenericVirtualPackage>,
    virtual_package_detectors: Vec<DetectorInfo>,
    /// Why the host could not be detected with its detectors, if it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_package_detection_error: Option<String>,
    version: String,
    tls_backend: String,
    cache_dir: Option<PathBuf>,
    cache_size: Option<String>,
    auth_dir: PathBuf,
    global_info: Option<GlobalInfo>,
    project_info: Option<WorkspaceInfo>,
    environments_info: Vec<EnvironmentInfo>,
    config_locations: Vec<PathBuf>,
}
impl Display for Info {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bold = console::Style::new().bold();
        let cache_dir = match &self.cache_dir {
            Some(path) => path.to_string_lossy().to_string(),
            None => "None".to_string(),
        };

        writeln!(f, "{}", bold.apply_to("System\n------------").cyan())?;
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Pixi version"),
            console::style(&self.version).green()
        )?;
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("TLS backend"),
            self.tls_backend
        )?;
        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Platform"),
            self.platform
        )?;

        for (i, p) in self.virtual_packages.iter().enumerate() {
            if i == 0 {
                writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Virtual packages"), p)?;
            } else {
                writeln!(f, "{:>WIDTH$}: {}", "", p)?;
            }
        }
        for (i, detector) in self.virtual_package_detectors.iter().enumerate() {
            if i == 0 {
                writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Detectors"), detector)?;
            } else {
                writeln!(f, "{:>WIDTH$}: {}", "", detector)?;
            }
        }
        if let Some(error) = &self.virtual_package_detection_error {
            writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Detection error"), error)?;
        }

        writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Cache dir"), cache_dir)?;
        if let Some(cache_size) = &self.cache_size {
            writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Cache size"), cache_size)?;
        }

        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Auth storage"),
            self.auth_dir.to_string_lossy()
        )?;

        let config_locations = self
            .config_locations
            .iter()
            .map(|p| p.to_string_lossy())
            .join(" ");

        writeln!(
            f,
            "{:>WIDTH$}: {}",
            bold.apply_to("Config locations"),
            if config_locations.is_empty() {
                "No config files found"
            } else {
                &config_locations
            }
        )?;

        // Pixi global information
        if let Some(gi) = self.global_info.as_ref() {
            writeln!(f, "\n{}", bold.apply_to("Global\n------------").cyan())?;
            write!(f, "{gi}")?;
        }

        // Workspace information
        if let Some(pi) = self.project_info.as_ref() {
            writeln!(f, "\n{}", bold.apply_to("Workspace\n------------").cyan())?;
            writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Name"), pi.name)?;
            if let Some(version) = pi.version.clone() {
                writeln!(f, "{:>WIDTH$}: {}", bold.apply_to("Version"), version)?;
            }
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("Manifest file"),
                pi.manifest_path.to_string_lossy()
            )?;

            if let Some(update_time) = &pi.last_updated {
                writeln!(
                    f,
                    "{:>WIDTH$}: {}",
                    bold.apply_to("Last updated"),
                    update_time
                )?;
            }
            writeln!(
                f,
                "{:>WIDTH$}: {}",
                bold.apply_to("TLS root certs"),
                pi.tls_root_certs
            )?;
        }

        if !self.environments_info.is_empty() {
            writeln!(
                f,
                "\n{}",
                bold.apply_to("Environments\n------------").cyan()
            )?;
            for e in &self.environments_info {
                writeln!(f, "{e}")?;
            }
        }

        Ok(())
    }
}

/// An error from `pixi info`.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum InfoCommandError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    CacheDir(#[from] CacheDirError),

    #[error("failed to compute the directory sizes")]
    DirectorySizes(#[source] tokio::task::JoinError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    GlobalDir(#[from] GlobalDirError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    GlobalManifestDir(#[from] ManifestDirError),

    #[error(transparent)]
    AuthenticationStorage(#[from] FileStorageError),

    #[error("failed to serialize the info as JSON")]
    SerializeJson(#[source] serde_json::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Stdout(#[from] crate::shared::stdout::StdoutError),
}

/// Detecting the host for `pixi info` failed; reported inside the info.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
enum DetectHostError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Probe(#[from] HostProbeError),

    #[error(transparent)]
    Channel(#[from] ParseChannelError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Detect(#[from] HostDetectError),
}

/// Returns the size of a directory
fn dir_size(path: impl Into<PathBuf>) -> std::io::Result<String> {
    fn dir_size(mut dir: fs_err::ReadDir) -> std::io::Result<u64> {
        dir.try_fold(0, |acc, file| {
            let file = file?;
            let size = match file.metadata()? {
                data if data.is_dir() => dir_size(fs_err::read_dir(file.path())?)?,
                data => data.len(),
            };
            Ok(acc + size)
        })
    }

    let size = dir_size(fs_err::read_dir(path.into())?)?;
    Ok(format!("{} MiB", size / 1024 / 1024))
}

/// Returns last update time of file, formatted: DD-MM-YYYY H:M:S
fn last_updated(path: impl Into<PathBuf>) -> std::io::Result<String> {
    let time = fs_err::metadata(path.into())?.modified()?;
    let formatted_time = DateTime::<Local>::from(time)
        .format("%d-%m-%Y %H:%M:%S")
        .to_string();

    Ok(formatted_time)
}

/// Detects the host with every detector the configuration allows: those of
/// the workspace's channels, or of the configured default channels outside a
/// workspace. Undecided detectors are skipped without asking.
async fn detect_host(
    workspace: Option<&pixi_core::Workspace>,
    config: &pixi_config::Config,
) -> Result<HostDetection, DetectHostError> {
    let detected = match workspace {
        Some(workspace) => workspace.detect_host_with_all_detectors().await?,
        None => {
            let channel_config = config.global_channel_config();
            let channels = config
                .default_channels()
                .into_iter()
                .map(|channel| channel.into_base_url(channel_config))
                .collect::<Result<Vec<_>, _>>()?;
            HostDetector::new(config.clone(), Arc::new(DenyAll), None)?
                .detect(&channels, WantedNames::All)
                .await?
        }
    };
    Ok(detected)
}

pub async fn execute(args: Args) -> miette::Result<()> {
    Box::pin(execute_inner(args))
        .await
        .map_err(miette::Report::new)
}

async fn execute_inner(args: Args) -> Result<(), InfoCommandError> {
    let source = args.config_source.source();
    let tls_config = pixi_config::Config::from(args.tls);
    let workspace = crate::workspace_locator()
        .with_global_config_source(source.clone())
        .with_search_start(args.project_config.workspace_locator_start())
        .with_cli_config(tls_config.clone())
        .with_detector_consent(Arc::new(DenyAll))
        .locate()
        .await
        .ok();
    let tls_env_sources = Certificates::env_sources();

    let (pixi_folder_size, cache_size) = if args.extended {
        let env_dir = workspace.as_ref().map(|p| p.pixi_dir());
        let cache_dir = pixi_config::get_cache_dir()?;
        await_in_progress("fetching directory sizes", |_| {
            spawn_blocking(move || {
                let env_size = env_dir.and_then(|env| dir_size(env).ok());
                let cache_size = dir_size(cache_dir).ok();
                (env_size, cache_size)
            })
        })
        .await
        .map_err(InfoCommandError::DirectorySizes)?
    } else {
        (None, None)
    };

    let project_info = workspace.clone().map(|p| WorkspaceInfo {
        name: p.display_name().to_string(),
        manifest_path: p.workspace.provenance.path.clone(),
        last_updated: last_updated(p.lock_file_path()).ok(),
        pixi_folder_size,
        version: p
            .workspace
            .value
            .workspace
            .version
            .clone()
            .map(|v| v.to_string()),
        tls_root_certs: effective_tls_root_certs(
            p.config().tls_root_certs(),
            tls_env_sources.clone(),
        ),
    });

    let config = workspace
        .as_ref()
        .map(|p| p.config().clone())
        .unwrap_or_else(|| {
            pixi_config::Config::load_global_with(&source).merge_config(tls_config.clone())
        });

    let (host, mut virtual_package_detection_error) =
        match detect_host(workspace.as_ref(), &config).await {
            Ok(host) => (host, None),
            Err(error) => (
                HostDetection::builtin(),
                Some(format!("{:?}", miette::Report::new(error))),
            ),
        };
    let virtual_packages = match host.platform() {
        Ok(platform) => merge_results(
            platform.solver_virtual_package_records().into_owned(),
            host.detector_results(),
        ),
        Err(error) => {
            virtual_package_detection_error.get_or_insert_with(|| error.to_string());
            Vec::new()
        }
    };
    let virtual_package_detectors = DetectorInfo::from_host(&host, &config);

    let default_channels = workspace.as_ref().and_then(|ws| {
        GroupedEnvironment::from(ws.default_environment())
            .channel_urls(&ws.channel_config())
            .ok()
    });
    let mut environments_info = Vec::new();
    if let Some(ws) = &workspace {
        let mut selector = DiagnosticSelector::new(ws);
        let mut detected_scopes = HashMap::new();
        for env in ws.environments() {
            let channels = GroupedEnvironment::from(env.clone()).channel_urls(&ws.channel_config());
            let (environment_host, mut detection_error) = if env.name() == &EnvironmentName::Default
                || channels
                    .as_ref()
                    .is_ok_and(|channels| Some(channels) == default_channels.as_ref())
            {
                (
                    Cow::Borrowed(&host),
                    virtual_package_detection_error.clone(),
                )
            } else {
                match channels {
                    Ok(channels) => {
                        let (host, error) = match detected_scopes.entry(channels) {
                            Entry::Occupied(entry) => entry.into_mut(),
                            Entry::Vacant(entry) => {
                                let detected = ws
                                    .detect_host_with_all_detectors_for_channels(entry.key())
                                    .await;
                                entry.insert(match detected {
                                    Ok(host) => (host, None),
                                    Err(error) => (
                                        HostDetection::builtin(),
                                        Some(format!("{:?}", miette::Report::new(error))),
                                    ),
                                })
                            }
                        };
                        (Cow::Borrowed(&*host), error.clone())
                    }
                    Err(error) => (
                        Cow::Owned(HostDetection::builtin()),
                        Some(error.to_string()),
                    ),
                }
            };
            if let Err(error) = environment_host.platform() {
                detection_error.get_or_insert_with(|| error.to_string());
            }
            let (selected, skipped_platforms) =
                selector.select_with_host(&env, &environment_host).await;
            let best = selected.as_ref().map(|selection| selection.platform());
            let tasks = env
                .tasks(best)
                .ok()
                .map(|t| t.into_keys().cloned().collect())
                .unwrap_or_default();
            let environment_size = args.extended.then(|| dir_size(env.dir()).ok()).flatten();
            let (resolved_platform, minimum_supported_platform) = env.installed_platforms();

            environments_info.push(EnvironmentInfo {
                name: env.name().clone(),
                features: env
                    .features()
                    .map(|feature| feature.name.clone())
                    .filter(|name| !name.is_environment())
                    .collect(),
                solve_group: env
                    .solve_group()
                    .map(|solve_group| solve_group.name().to_string()),
                environment_size,
                dependencies: env
                    .combined_dependencies(best)
                    .names()
                    .map(|p| p.as_source().to_string())
                    .collect(),
                pypi_dependencies: env
                    .pypi_dependencies(best)
                    .into_iter()
                    .map(|(name, _p)| name.as_source().to_string())
                    .collect(),
                platforms: env
                    .platforms()
                    .iter()
                    .filter_map(|name| {
                        env.workspace_manifest()
                            .workspace
                            .platform_by_name(name)
                            .map(PlatformInfo::from)
                    })
                    .collect(),
                selected_platform: SelectedPlatformFields(selected.as_ref().map(|selection| {
                    SelectedPlatform {
                        platform: PlatformInfo::from(selection.platform()),
                        source: selection.source(),
                    }
                })),
                skipped_platforms,
                resolved_platform: resolved_platform.as_ref().map(PlatformInfo::from),
                minimum_supported_platform: minimum_supported_platform
                    .as_ref()
                    .map(PlatformInfo::from),
                channels: env.channels().into_iter().map(|c| c.to_string()).collect(),
                prefix: env.dir(),
                tasks,
                virtual_package_detection_error: detection_error,
            });
        }
        if let Some(error) = selector.lock_error() {
            tracing::warn!("{}", error.warning());
        }
    }

    // `pixi global` always reads the default config locations: it ignores a
    // workspace's `.pixi/config.toml` as well as `--config-file` and
    // `--no-config`. Load that config quietly, problems in it are reported by
    // the commands that use it.
    let global_config =
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            pixi_config::Config::load_global()
        })
        .merge_config(tls_config);
    let global_info = Some(GlobalInfo {
        bin_dir: BinDir::from_env().await?.path().to_path_buf(),
        env_dir: EnvRoot::from_env().await?.path().to_path_buf(),
        manifest: pixi_global::Project::manifest_dir()?.join(consts::GLOBAL_MANIFEST_DEFAULT_NAME),
        tls_root_certs: effective_tls_root_certs(global_config.tls_root_certs(), tls_env_sources),
    });

    let auth_file: PathBuf = if let Ok(auth_file) = std::env::var("RATTLER_AUTH_FILE") {
        auth_file.into()
    } else if let Some(auth_file) = config.authentication_override_file() {
        auth_file.to_owned()
    } else {
        authentication_storage::backends::file::FileStorage::new()?.path
    };

    let info = Info {
        platform: host.subdir().to_string(),
        virtual_packages,
        virtual_package_detectors,
        virtual_package_detection_error,
        version: consts::PIXI_VERSION.to_string(),
        tls_backend: tls_backend().to_string(),
        cache_dir: Some(pixi_config::get_cache_dir()?),
        cache_size,
        auth_dir: auth_file,
        project_info,
        environments_info,
        global_info,
        config_locations: config.loaded_from.clone(),
    };

    if args.json {
        crate::shared::stdout::println(
            serde_json::to_string_pretty(&info).map_err(InfoCommandError::SerializeJson)?,
        )?;
    } else {
        crate::shared::stdout::println(info)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_platform_selection_output() {
        let platform = |name: &str, virtual_packages: Vec<String>| PlatformInfo {
            name: PixiPlatformName::try_from(name).unwrap(),
            subdir: "linux-64".to_string(),
            virtual_packages,
            constrains: Vec::new(),
        };
        let minimum: RequiredPlatform = serde_json::from_value(serde_json::json!({
            "subdir": "linux-64",
            "requirements": ["__glibc >=2.17"],
            "constrains": ["__cuda >=12"]
        }))
        .unwrap();
        let info = EnvironmentInfo {
            name: EnvironmentName::Default,
            features: vec![FeatureName::Default],
            solve_group: None,
            environment_size: None,
            dependencies: Vec::new(),
            pypi_dependencies: Vec::new(),
            platforms: vec![
                platform("cuda", vec!["cuda=12.0".to_string()]),
                platform("cpu", Vec::new()),
            ],
            selected_platform: SelectedPlatformFields(Some(SelectedPlatform {
                platform: platform("cpu", Vec::new()),
                source: PlatformSelectionSource::LockFallback,
            })),
            skipped_platforms: vec![SkippedPlatform {
                platform: PixiPlatformName::try_from("cuda").unwrap(),
                reason: "requires __cuda >=12.4, but the host provides __cuda=12.2=0".to_string(),
            }],
            resolved_platform: Some(platform("linux-64", Vec::new())),
            minimum_supported_platform: Some(PlatformInfo::from(&minimum)),
            tasks: Vec::new(),
            channels: Vec::new(),
            prefix: PathBuf::from("prefix"),
            virtual_package_detection_error: None,
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["selected_platform"]["name"], "cpu");
        assert_eq!(json["selected_platform_source"], "lock_fallback");
        assert_eq!(json["resolved_platform"]["name"], "linux-64");
        assert_eq!(
            json["minimum_supported_platform"]["virtual_packages"],
            serde_json::json!(["__glibc >=2.17"])
        );

        let rendered = info.to_string();
        let rendered = console::strip_ansi_codes(&rendered);
        insta::assert_snapshot!(rendered.lines().map(str::trim_start).join("\n"), @"
        Environment: default
        Features: default
        Dependency count: 0
        Target platforms: cuda (cuda=12.0), cpu
        Selected platform: cpu
        Selection source: lock fallback
        Skipped platform: cuda (requires __cuda >=12.4, but the host provides __cuda=12.2=0)
        Resolved platform: linux-64
        Minimum platform: linux-64 (__glibc >=2.17; constrains: __cuda >=12)
        Prefix location: prefix
        ");
    }
}
