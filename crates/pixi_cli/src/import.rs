use std::path::PathBuf;
use std::str::FromStr;

use clap::{Parser, ValueEnum, ValueHint};
use indexmap::IndexSet;
use pixi_api::workspace::platforms::resolve_platforms;
use pixi_config::ConfigCli;
use pixi_core::{
    environment::{SanityCheckError, sanity_check_workspace},
    workspace::{AddSpecsError, WorkspaceLocatorError},
};
use pixi_manifest::{
    EnvironmentEditError, EnvironmentName, FeatureName, HasFeaturesIter, HasWorkspaceManifest,
    LoadManifestsError, NewEnvironment, ParseEnvironmentNameError, PixiPlatformName,
    PlatformEditError, PrioritizedChannel, TomlError,
};
use pixi_utils::conda_environment_file::{CondaEnvFile, CondaEnvFileError};
use pixi_uv_conversions::{ConversionError, convert_uv_requirements_to_pep508};

use tracing::warn;
use uv_requirements_txt::{RequirementsTxt, RequirementsTxtFileError};

use miette::Diagnostic;
use thiserror::Error;

use crate::cli_config::WorkspaceConfig;

#[derive(Parser, Debug, Clone, PartialEq, ValueEnum)]
pub enum ImportFileFormat {
    // TODO: implement conda-lock, conda-txt
    CondaEnv,
    PypiTxt,
}

/// Import a file into an environment in an existing workspace
///
/// If `--format` isn't provided, `import` will try each format in turn
#[derive(Parser, Debug, Default, Clone)]
#[clap(arg_required_else_help = true, verbatim_doc_comment)]
pub struct Args {
    #[clap(flatten)]
    pub workspace_config: WorkspaceConfig,

    /// File to import into the workspace.
    #[arg(id = "FILE")]
    pub file: PathBuf,

    /// Which format to interpret the file as.
    #[arg(long, ignore_case = true)]
    pub format: Option<ImportFileFormat>,

    /// The platforms for the imported environment. Accepts a workspace
    /// platform name; a bare conda subdir (e.g. `linux-64`) is also
    /// accepted. Names that aren't yet declared get auto-added as subdir
    /// platforms.
    #[arg(long = "platform", short, value_name = "PLATFORM")]
    pub platforms: Vec<PixiPlatformName>,

    /// A name for the created environment. Without `--feature` the imported
    /// content is written inline on the environment.
    #[clap(long, short, value_name = "NEW_ENVIRONMENT", value_hint = ValueHint::Other)]
    pub environment: Option<String>,

    /// A name for the created feature. The feature is added to the
    /// environment of the same name unless `--environment` is given.
    #[clap(long, short, value_name = "NEW_FEATURE", value_hint = ValueHint::Other)]
    pub feature: Option<FeatureName>,

    #[clap(flatten)]
    pub config: ConfigCli,

    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,
}

/// An error from `pixi import`.
#[derive(Debug, Error, Diagnostic)]
pub(crate) enum ImportCommandError {
    #[error("none of the import formats could read '{0}'")]
    #[diagnostic(help("pass `--format` to see the error for a specific format"))]
    NoFormatMatched(String),

    #[error(transparent)]
    #[diagnostic(transparent)]
    MissingEnvironmentName(#[from] MissingEnvironmentName),

    #[error(transparent)]
    #[diagnostic(transparent)]
    EnvironmentName(#[from] ParseEnvironmentNameError),

    #[error("unnamed requirements are not supported")]
    UnnamedRequirement,

    #[error(transparent)]
    ConvertRequirements(#[from] ConversionError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LocateWorkspace(#[from] WorkspaceLocatorError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    SanityCheck(#[from] SanityCheckError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LoadManifests(#[from] LoadManifestsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaEnvFile(#[from] CondaEnvFileError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    EnvironmentEdit(#[from] EnvironmentEditError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Platform(#[from] PlatformEditError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),

    #[error(transparent)]
    RequirementsTxt(#[from] RequirementsTxtFileError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    AddSpecs(#[from] AddSpecsError),

    #[error("failed to save the workspace manifest")]
    Save(#[source] std::io::Error),
}

pub async fn execute(args: Args) -> miette::Result<()> {
    Box::pin(execute_inner(args))
        .await
        .map_err(miette::Report::new)
}

async fn execute_inner(args: Args) -> Result<(), ImportCommandError> {
    if let Some(format) = &args.format {
        import(args.clone(), format).await
    } else if let Ok(result) = import(args.clone(), &ImportFileFormat::CondaEnv).await {
        Ok(result)
    } else if let Ok(result) = import(args.clone(), &ImportFileFormat::PypiTxt).await {
        Ok(result)
    } else {
        Err(ImportCommandError::NoFormatMatched(
            args.file.display().to_string(),
        ))
    }
}

#[derive(Debug, Error, Diagnostic)]
#[error("missing environment name")]
#[diagnostic(help(
    "pass `--feature` or `--environment`, or set `name:` in the input file for the conda-env format"
))]
pub(crate) struct MissingEnvironmentName;

fn get_feature_and_environment(
    feature_arg: &Option<FeatureName>,
    environment_arg: &Option<String>,
    fallback: impl Fn() -> Result<String, MissingEnvironmentName>,
) -> Result<(FeatureName, EnvironmentName), ImportCommandError> {
    let environment_string = match (environment_arg, feature_arg) {
        (Some(e), _) => e.clone(),
        (_, Some(f)) => f.as_str().to_string(),
        _ => fallback()?,
    };
    let environment_name = EnvironmentName::from_str(&environment_string)?;

    // Without an explicit feature the imported content is written inline on
    // the environment; a named feature keeps the feature + environment pair.
    let feature_name = match feature_arg {
        Some(feature) => feature.clone(),
        None => FeatureName::environment(&environment_name),
    };

    Ok((feature_name, environment_name))
}

fn convert_uv_requirements_txt_to_pep508(
    reqs_txt: uv_requirements_txt::RequirementsTxt,
) -> Result<Vec<pep508_rs::Requirement>, ImportCommandError> {
    let uv_requirements: Vec<uv_pep508::Requirement<uv_pypi_types::VerbatimParsedUrl>> = reqs_txt
        .requirements
        .into_iter()
        .map(|r| match r.requirement {
            uv_requirements_txt::RequirementsTxtRequirement::Named(req) => Ok(req),
            uv_requirements_txt::RequirementsTxtRequirement::Unnamed(_) => {
                Err(ImportCommandError::UnnamedRequirement)
            }
        })
        .collect::<Result<_, _>>()?;
    if !reqs_txt.constraints.is_empty() {
        warn!(
            "Constraints detected in input file, but these are currently unsupported. Continuing without applying constraints..."
        )
    }

    let requirements = convert_uv_requirements_to_pep508(uv_requirements.iter())?;

    Ok(requirements)
}

async fn import(args: Args, format: &ImportFileFormat) -> Result<(), ImportCommandError> {
    let source = args.config_source.source();
    let (input_file, platforms, workspace_config) =
        (args.file, args.platforms, args.workspace_config);

    let workspace = crate::workspace_locator()
        .with_global_config_source(source)
        .with_search_start(workspace_config.workspace_locator_start())
        .with_cli_config(args.config)
        .locate()
        .await?;

    sanity_check_workspace(&workspace).await?;

    let mut workspace = workspace.modify()?;

    // TODO: add dry_run logic to import

    enum ProcessedInput {
        CondaEnv(CondaEnvFile),
        PypiTxt,
    }

    let (processed_input, feature_name, environment_name) = match format {
        ImportFileFormat::CondaEnv => {
            let env_file = CondaEnvFile::from_path(&input_file)?;
            let fallback = || {
                env_file
                    .name()
                    .map(|s| s.to_string())
                    .ok_or(MissingEnvironmentName)
            };
            let (feature_name, environment_name) =
                get_feature_and_environment(&args.feature, &args.environment, fallback)?;

            (
                ProcessedInput::CondaEnv(env_file),
                feature_name,
                environment_name,
            )
        }
        ImportFileFormat::PypiTxt => {
            let (feature_name, environment_name) =
                get_feature_and_environment(&args.feature, &args.environment, || {
                    Err(MissingEnvironmentName)
                })?;
            (ProcessedInput::PypiTxt, feature_name, environment_name)
        }
    };

    // An imported file describes a complete environment, so an environment
    // created for inline content must not include the workspace's default
    // feature. It is created up front because the manifest edits below would
    // otherwise create it with the default feature included.
    if feature_name.is_environment()
        && workspace
            .workspace()
            .environment(&environment_name)
            .is_none()
    {
        workspace.manifest().add_environment(
            NewEnvironment::new(environment_name.as_str()).with_no_default_feature(true),
        )?;
    }

    // Resolve the platform names. Import doesn't have a target workspace
    // yet (or at least, doesn't read its platforms here), so each name has
    // to parse as a conda subdir. The user can rename the resulting
    // entries afterwards via `workspace platform edit`.
    let pixi_platforms = resolve_platforms(&IndexSet::default(), &platforms)?;
    let platform_names: Vec<pixi_manifest::PixiPlatformName> =
        pixi_platforms.iter().map(|p| p.name().clone()).collect();
    if !pixi_platforms.is_empty() {
        workspace
            .manifest()
            .add_platforms(pixi_platforms.iter(), &feature_name)?;
    }

    let (conda_deps, pypi_deps) = match processed_input {
        ProcessedInput::CondaEnv(env_file) => {
            // TODO: handle `variables` section
            // let env_vars = file.variables();

            let destination = workspace.workspace();
            let (conda_deps, pypi_deps, channels) = env_file.to_manifest(
                destination.config().default_channels(),
                &destination.workspace_manifest().workspace.multichannels,
                &destination.channel_config(),
            )?;
            workspace.manifest().add_channels(
                channels.iter().map(|c| PrioritizedChannel::from(c.clone())),
                &feature_name,
                false,
            )?;

            (conda_deps, pypi_deps)
        }
        ProcessedInput::PypiTxt => {
            let reqs_txt =
                RequirementsTxt::parse(input_file.as_path(), workspace.workspace().root()).await?;
            let pypi_deps = convert_uv_requirements_txt_to_pep508(reqs_txt)?;

            (vec![], pypi_deps)
        }
    };

    let targets = workspace.target_selectors_for_platforms(&platform_names);
    workspace.add_specs(conda_deps, pypi_deps, &targets, &feature_name)?;

    // Inline content is wired to its environment by the manifest edits above;
    // only a named feature needs to be registered on the environment.
    if !feature_name.is_environment() {
        match workspace.workspace().environment(&environment_name) {
            None => {
                // add environment if it does not already exist
                workspace.manifest().add_environment(
                    NewEnvironment::new(environment_name.as_str())
                        .with_features(vec![feature_name.to_string()])
                        .with_no_default_feature(true),
                )?;
            }
            Some(env) => {
                // otherwise, add feature to environment if it is not already there
                if !env.features().any(|f| f.name == feature_name) {
                    let features = env
                        .features()
                        .map(|f| f.name.clone())
                        .chain(std::iter::once(feature_name.clone()))
                        .collect();

                    workspace
                        .manifest()
                        .update_environment_features(&environment_name, features)?;
                }
            }
        }
    }

    let workspace = workspace.save().await.map_err(ImportCommandError::Save)?;

    eprintln!(
        "{}Imported to {}",
        console::style(console::Emoji("✔ ", "")).green(),
        // Canonicalize the path to make it more readable, but if it fails just use the path as
        // is.
        workspace.workspace.provenance.path.display()
    );

    Ok(())
}
