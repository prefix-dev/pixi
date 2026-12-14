use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    str::FromStr,
};

use itertools::Itertools;
use miette::Diagnostic;
use minijinja::{Environment, context, value::Serde};
use pixi_config::{Config, ConfigError, S3OptionsMap, get_default_author, pixi_home};
use pixi_consts::consts;
use pixi_core::{
    Workspace,
    workspace::{AddSpecsError, WorkspaceMut},
};
use pixi_manifest::{
    CondaPypiMap, CondaPypiMapEntry, CondaPypiMapSpec, CondaPypiMappingMode, ExcludeNewerConfig,
    ExcludeNewerEditError, FeatureName, LoadManifestsError, TomlError,
    pyproject::{PyProjectManifest, PyProjectReadError},
};
use pixi_utils::conda_environment_file::{CondaEnvFile, CondaEnvFileError};
use rattler_conda_types::{MultiChannels, NamedChannelOrUrl, Subdir};
use same_file::is_same_file;
use thiserror::Error;
use tokio::fs::OpenOptions;
use url::Url;
use uv_normalize::PackageName;

use crate::interface::{Interface, InterfaceError};

mod options;
mod template;

pub use options::{GitAttributes, InitOptions, ManifestFormat};

/// An error that can occur while initializing a workspace.
#[derive(Debug, Error, Diagnostic)]
pub enum InitError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("failed to resolve '{}'", .path.display())]
    Canonicalize {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "initialization without a name in the parent directory of your PIXI_HOME is not allowed"
    )]
    #[diagnostic(help("{help}"))]
    InPixiHomeParent { help: String },

    #[error("'{0}' already exists")]
    ManifestExists(&'static str),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Interface(#[from] InterfaceError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaEnvFile(#[from] CondaEnvFileError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LoadManifests(#[from] LoadManifestsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    AddSpecs(#[from] AddSpecsError),

    #[error("failed to save '{}'", .path.display())]
    SaveManifest {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(transparent)]
    #[diagnostic(transparent)]
    PyProjectRead(#[from] PyProjectReadError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] TomlError),

    #[error("failed to extend '{}'", .path.display())]
    ExtendPyproject {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to create directory '{}'", .path.display())]
    CreateDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to create '{}'", .path.display())]
    CreateFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(transparent)]
    #[diagnostic(transparent)]
    ConfiguredExcludeNewer(#[from] Box<ConfiguredExcludeNewerError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Channels(#[from] pixi_manifest::ResolveChannelsError),
}

enum InitStrategy {
    FromEnvFile {
        env_file: PathBuf,
        manifest_path: PathBuf,
    },
    ExtendPyproject {
        manifest_path: PathBuf,
    },
    NewPyproject {
        manifest_path: PathBuf,
    },
    NewPixi {
        manifest_path: PathBuf,
    },
    NewMojo {
        manifest_path: PathBuf,
    },
}

pub struct RenderContext {
    pub default_name: String,
    pub version: String,
    pub author: Option<(String, String)>,
    pub platforms: Vec<String>,
    pub channels: Vec<NamedChannelOrUrl>,
    pub index_url: Option<Url>,
    pub extra_index_urls: Vec<Url>,
    pub s3_options: S3OptionsMap,
    pub multichannels: MultiChannels,
    pub conda_pypi_mapping: Option<CondaPypiMap>,
}

fn build_render_context(dir: &Path, options: &InitOptions, config: &Config) -> RenderContext {
    RenderContext {
        default_name: get_name_from_dir(dir).unwrap_or_else(|| String::from("new_workspace")),
        version: "0.1.0".to_string(),
        author: get_default_author(),
        platforms: resolve_platforms(options),
        channels: resolve_channels_from_options(options, config),
        index_url: config.pypi_config.index_url.clone(),
        extra_index_urls: config.pypi_config.extra_index_urls.clone(),
        s3_options: config.s3_options.clone(),
        multichannels: portable_multichannels(config),
        conda_pypi_mapping: options.conda_pypi_mapping.clone(),
    }
}

pub async fn init<I: Interface>(
    interface: &I,
    options: InitOptions,
) -> Result<Workspace, InitError> {
    fs_err::create_dir_all(&options.path)?;
    let dir = dunce::canonicalize(&options.path).map_err(|source| InitError::Canonicalize {
        path: options.path.clone(),
        source,
    })?;
    validate_init_directory(&dir, interface).await?;

    let config = Config::try_load(&dir)?;
    // Parsed before anything is written, so an invalid configuration doesn't
    // leave a half-created workspace behind.
    let exclude_newer = configured_exclude_newer(&config).map_err(Box::new)?;
    let render_ctx = build_render_context(&dir, &options, &config);
    // Channels that don't resolve against the multichannels of the
    // configuration would not resolve in the new workspace either.
    pixi_manifest::resolve_channels(
        render_ctx.channels.iter().cloned(),
        &render_ctx.multichannels,
        config.global_channel_config(),
    )?;

    let strategy = calculate_strategy(&options, &dir, interface).await?;

    let (workspace, created) = match strategy {
        InitStrategy::FromEnvFile {
            env_file,
            manifest_path,
        } => (
            init_from_env_file(interface, manifest_path, &env_file, &config, render_ctx).await?,
            true,
        ),
        InitStrategy::ExtendPyproject { manifest_path } => {
            extend_pyproject(interface, manifest_path, render_ctx).await?
        }
        InitStrategy::NewPyproject { manifest_path } => (
            create_new_pyproject(interface, manifest_path, render_ctx).await?,
            true,
        ),
        InitStrategy::NewPixi { manifest_path } | InitStrategy::NewMojo { manifest_path } => (
            init_standard_manifest(interface, manifest_path, render_ctx).await?,
            true,
        ),
    };

    // Only a workspace that `pixi init` created gets the `exclude-newer` of
    // the configuration, an existing one keeps its own.
    let workspace = match exclude_newer {
        Some((value, exclude_newer)) if created => {
            write_configured_exclude_newer(workspace, &value, exclude_newer)
                .await
                .map_err(Box::new)?
        }
        _ => workspace,
    };

    create_scm_files(&options, &dir);

    Ok(workspace)
}

/// An error that occurs while writing the `exclude-newer` of the
/// configuration into a new workspace.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ConfiguredExcludeNewerError {
    #[error("invalid `exclude-newer` in the pixi configuration")]
    Invalid(#[source] pixi_manifest::ConfiguredExcludeNewerError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LoadWorkspace(#[from] LoadManifestsError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Edit(#[from] ExcludeNewerEditError),

    #[error("failed to save the manifest")]
    Save(#[source] std::io::Error),
}

/// Returns the `exclude-newer` of the configuration as written, and converted
/// into the `exclude-newer` of a manifest, if it is set.
fn configured_exclude_newer(
    config: &Config,
) -> Result<Option<(String, ExcludeNewerConfig)>, ConfiguredExcludeNewerError> {
    config
        .exclude_newer
        .as_ref()
        .map(|configured| {
            let value = pixi_config::exclude_newer_to_toml(configured);
            let parsed = ExcludeNewerConfig::try_from(configured)
                .map_err(ConfiguredExcludeNewerError::Invalid)?;
            Ok((value, parsed))
        })
        .transpose()
}

/// Writes the `exclude-newer` of the configuration, `value` as written and
/// `exclude_newer` as converted, into the `exclude-newer` of a new workspace.
async fn write_configured_exclude_newer(
    workspace: Workspace,
    value: &str,
    exclude_newer: ExcludeNewerConfig,
) -> Result<Workspace, ConfiguredExcludeNewerError> {
    let mut workspace = workspace.modify()?;
    workspace
        .manifest()
        .set_exclude_newer(value, exclude_newer)?;
    workspace
        .save()
        .await
        .map_err(ConfiguredExcludeNewerError::Save)
}

async fn calculate_strategy<I: Interface>(
    options: &InitOptions,
    dir: &Path,
    interface: &I,
) -> Result<InitStrategy, InitError> {
    let pixi_manifest_path = dir.join(consts::WORKSPACE_MANIFEST);
    let pyproject_manifest_path = dir.join(consts::PYPROJECT_MANIFEST);
    let mojoproject_manifest_path = dir.join(consts::MOJOPROJECT_MANIFEST);

    if let Some(env_file_path) = options.env_file.as_ref() {
        if pixi_manifest_path.is_file() {
            return Err(InitError::ManifestExists(consts::WORKSPACE_MANIFEST));
        }
        return Ok(InitStrategy::FromEnvFile {
            env_file: env_file_path.clone(),
            manifest_path: pixi_manifest_path,
        });
    }

    let pyproject = should_use_pyproject(options, dir, interface).await?;

    if pyproject && pyproject_manifest_path.is_file() {
        Ok(InitStrategy::ExtendPyproject {
            manifest_path: pyproject_manifest_path,
        })
    } else if pyproject {
        Ok(InitStrategy::NewPyproject {
            manifest_path: pyproject_manifest_path,
        })
    } else if options.format == Some(ManifestFormat::Mojoproject) {
        if mojoproject_manifest_path.is_file() {
            return Err(InitError::ManifestExists(consts::MOJOPROJECT_MANIFEST));
        }
        Ok(InitStrategy::NewMojo {
            manifest_path: mojoproject_manifest_path,
        })
    } else {
        if pixi_manifest_path.is_file() {
            return Err(InitError::ManifestExists(consts::WORKSPACE_MANIFEST));
        }
        Ok(InitStrategy::NewPixi {
            manifest_path: pixi_manifest_path,
        })
    }
}

async fn validate_init_directory<I: Interface>(
    init_dir: &Path,
    interface: &I,
) -> Result<(), InitError> {
    if is_init_dir_equal_to_pixi_home_parent(init_dir) {
        let help = if interface.is_cli().await {
            format!(
                "Please follow the getting started guide at https://pixi.sh/v{}/init_getting_started/ or run the following command to create a new workspace in a subdirectory:\n\n  pixi init my_workspace\n",
                consts::PIXI_VERSION,
            )
        } else {
            "You have to select a subdirectory to create a new workspace".to_string()
        };
        return Err(InitError::InPixiHomeParent { help });
    }

    Ok(())
}

fn is_init_dir_equal_to_pixi_home_parent(init_dir: &Path) -> bool {
    pixi_home()
        .as_ref()
        .and_then(|home_dir| home_dir.parent())
        .and_then(|parent| is_same_file(parent, init_dir).ok())
        .unwrap_or(false)
}

fn resolve_platforms(options: &InitOptions) -> Vec<String> {
    if options.platforms.is_empty() {
        vec![Subdir::current().unwrap_or(Subdir::NoArch).to_string()]
    } else {
        // Dedup so a repeated `--platform` (or one matching the current
        // platform) doesn't write a manifest the parser then rejects.
        options.platforms.iter().cloned().unique().collect()
    }
}

fn resolve_channels_from_options(options: &InitOptions, config: &Config) -> Vec<NamedChannelOrUrl> {
    if let Some(channels) = options.channels.as_ref() {
        channels.clone()
    } else {
        config.default_channels().to_vec()
    }
}

async fn should_use_pyproject<I: Interface>(
    options: &InitOptions,
    dir: &Path,
    interface: &I,
) -> Result<bool, InitError> {
    let pixi_manifest_path = dir.join(consts::WORKSPACE_MANIFEST);
    let pyproject_manifest_path = dir.join(consts::PYPROJECT_MANIFEST);

    // Dialog with user to create a 'pyproject.toml' or 'pixi.toml' manifest
    // If nothing is defined but there is a `pyproject.toml` file, ask the user.
    if !pixi_manifest_path.is_file()
        && options.format.is_none()
        && pyproject_manifest_path.is_file()
    {
        Ok(interface
            .confirm(&format!(
                "A '{}' file already exists. Do you want to extend it with the '{}' configuration?",
                console::style(consts::PYPROJECT_MANIFEST).bold(),
                console::style("[tool.pixi]").bold().green()
            ))
            .await?)
    } else {
        Ok(options.format == Some(ManifestFormat::Pyproject))
    }
}

async fn init_from_env_file<I: Interface>(
    interface: &I,
    manifest_path: PathBuf,
    env_file_path: &Path,
    config: &Config,
    render_ctx: RenderContext,
) -> Result<Workspace, InitError> {
    let env_file = CondaEnvFile::from_path(env_file_path)?;
    let name = env_file
        .name()
        .unwrap_or(render_ctx.default_name.as_str())
        .to_string();

    let env_vars = env_file.variables();
    // TODO: Improve this:
    //  - Use .condarc as channel config
    let (conda_deps, pypi_deps, channels) = env_file.to_manifest(config)?;
    pixi_manifest::resolve_channels(
        channels.iter().cloned(),
        &render_ctx.multichannels,
        config.global_channel_config(),
    )?;

    let env = Environment::new();
    let rendered_workspace_template = render_workspace(
        &env,
        name,
        render_ctx.version.as_ref(),
        render_ctx.author.as_ref(),
        channels,
        render_ctx.platforms.as_ref(),
        render_ctx.index_url.as_ref(),
        render_ctx.extra_index_urls.as_ref(),
        config.s3_options.clone(),
        &render_ctx.multichannels,
        Some(&env_vars),
        render_ctx.conda_pypi_mapping.as_ref(),
    );
    let mut workspace =
        WorkspaceMut::from_template(manifest_path.clone(), rendered_workspace_template)?;
    workspace.add_specs(conda_deps, pypi_deps, &[], &FeatureName::default())?;
    let workspace = workspace
        .save()
        .await
        .map_err(|source| InitError::SaveManifest {
            path: manifest_path,
            source,
        })?;

    interface
        .success(&format!(
            "Created {}",
            // Canonicalize the path to make it more readable, but if it fails just use the path as
            // is.
            workspace.workspace.provenance.path.display()
        ))
        .await;

    Ok(workspace)
}

async fn extend_pyproject<I: Interface>(
    interface: &I,
    manifest_path: PathBuf,
    render_ctx: RenderContext,
) -> Result<(Workspace, bool), InitError> {
    // Inject a tool.pixi.workspace section into an existing pyproject.toml file if
    // there is one without '[tool.pixi.workspace]'
    let pyproject: PyProjectManifest = PyProjectManifest::from_path(&manifest_path)?;

    // Early exit if 'pyproject.toml' already contains a '[tool.pixi.workspace]' table
    if pyproject.has_pixi_table() {
        interface.info("Nothing to do here: 'pyproject.toml' already contains a '[tool.pixi.workspace]' section.").await;
        let workspace = Workspace::from_path(&manifest_path)?;
        return Ok((workspace, false));
    }

    let (name, pixi_name) = match pyproject.name() {
        Some(name) => (name.to_string(), false),
        None => (get_pypi_safe_name(&render_ctx.default_name), true),
    };
    let dir = manifest_path.parent().unwrap();
    let environments = pyproject.environments_from_groups(dir)?;

    let env = Environment::new();
    let pypi_mapping = render_ctx
        .conda_pypi_mapping
        .as_ref()
        .map(render_conda_pypi_mapping)
        .unwrap_or_default();
    let rv = env
        .render_named_str(
            consts::PYPROJECT_MANIFEST,
            template::PYROJECT_TEMPLATE_EXISTING,
            context! {
                name => &name,
                pixi_name,
                channels => render_channels(&render_ctx.channels),
                platforms => render_ctx.platforms,
                environments => Serde(&environments),
                pypi_mapping,
                index_url => Serde(render_ctx.index_url.as_ref()),
                extra_index_urls => Serde(render_ctx.extra_index_urls),
                multichannels => relevant_multichannels(&render_ctx.multichannels, &render_ctx.channels),
                s3 => Serde(relevant_s3_options(render_ctx.s3_options, &render_ctx.channels, &render_ctx.multichannels)),
            },
        )
        .expect("should be able to render the template");
    fs::OpenOptions::new()
        .append(true)
        .open(&manifest_path)
        .and_then(|mut p| p.write_all(rv.as_bytes()))
        .map_err(|source| InitError::ExtendPyproject {
            path: manifest_path.clone(),
            source,
        })?;

    // Inform about the addition of the package itself as an editable dependency of
    // the workspace
    interface
        .success(&format!(
            "Added package '{name}' as an editable dependency."
        ))
        .await;
    // Inform about the addition of environments from optional dependencies
    // or dependency groups (if any)
    if !environments.is_empty() {
        let envs: Vec<&str> = environments.keys().map(AsRef::as_ref).collect();
        interface
            .success(&format!(
                "Added environment{} '{}' from optional dependencies or dependency groups.",
                if envs.len() > 1 { "s" } else { "" },
                envs.join("', '")
            ))
            .await;
    }

    Ok((Workspace::from_path(&manifest_path)?, true))
}

fn get_pypi_safe_name(name: &str) -> String {
    // PyPI package names must not start or end with '-', '_', or '.'
    // so strip those boundary characters before normalizing.
    let trimmed = name.trim_matches(|c: char| matches!(c, '_' | '-' | '.'));
    if trimmed.is_empty() {
        "workspace".to_string()
    } else {
        trimmed.to_string()
    }
}
async fn create_new_pyproject<I: Interface>(
    interface: &I,
    manifest_path: PathBuf,
    render_ctx: RenderContext,
) -> Result<Workspace, InitError> {
    let pypi_safe_name = get_pypi_safe_name(&render_ctx.default_name);

    // Normalize separators to '-' as PyPI dist-info convention requires.
    let pypi_package_name = PackageName::from_str(&pypi_safe_name)
        .map(|name| name.as_dist_info_name().to_string())
        .unwrap_or_else(|_| pypi_safe_name.clone());

    let env = Environment::new();
    let pypi_mapping = render_ctx
        .conda_pypi_mapping
        .as_ref()
        .map(render_conda_pypi_mapping)
        .unwrap_or_default();
    let rv = env
        .render_named_str(
            consts::PYPROJECT_MANIFEST,
            template::NEW_PYROJECT_TEMPLATE,
            context! {
                name => pypi_safe_name,
                pypi_package_name => &pypi_package_name,
                version => render_ctx.version,
                author => render_ctx.author,
                channels => render_channels(&render_ctx.channels),
                platforms=> render_ctx.platforms,
                pypi_mapping,
                index_url => Serde(render_ctx.index_url.as_ref()),
                extra_index_urls => Serde(&render_ctx.extra_index_urls),
                multichannels => relevant_multichannels(&render_ctx.multichannels, &render_ctx.channels),
                s3 => Serde(relevant_s3_options(render_ctx.s3_options, &render_ctx.channels, &render_ctx.multichannels)),
            },
        )
        .expect("should be able to render the template");
    save_manifest_file(interface, &manifest_path, rv).await?;

    let dir = manifest_path.parent().unwrap();
    let src_dir = dir.join("src").join(pypi_package_name);
    tokio::fs::create_dir_all(&src_dir)
        .await
        .map_err(|source| InitError::CreateDirectory {
            path: src_dir.clone(),
            source,
        })?;

    let init_file = src_dir.join("__init__.py");
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&init_file)
        .await
    {
        Ok(_) => (),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            // If the file already exists, do nothing
        }
        Err(e) => {
            return Err(InitError::CreateFile {
                path: init_file,
                source: e,
            });
        }
    };

    Ok(Workspace::from_path(&manifest_path)?)
}

async fn init_standard_manifest<I: Interface>(
    interface: &I,
    manifest_path: PathBuf,
    render_ctx: RenderContext,
) -> Result<Workspace, InitError> {
    // Create a 'pixi.toml' manifest
    let env = Environment::new();
    let rv = render_workspace(
        &env,
        render_ctx.default_name,
        &render_ctx.version,
        render_ctx.author.as_ref(),
        render_ctx.channels,
        &render_ctx.platforms,
        render_ctx.index_url.as_ref(),
        &render_ctx.extra_index_urls,
        render_ctx.s3_options,
        &render_ctx.multichannels,
        None,
        render_ctx.conda_pypi_mapping.as_ref(),
    );
    save_manifest_file(interface, &manifest_path, rv).await?;
    Ok(Workspace::from_path(&manifest_path)?)
}

#[allow(clippy::too_many_arguments)]
fn render_workspace(
    env: &Environment<'_>,
    name: String,
    version: &str,
    author: Option<&(String, String)>,
    channels: Vec<NamedChannelOrUrl>,
    platforms: &Vec<String>,
    index_url: Option<&Url>,
    extra_index_urls: &Vec<Url>,
    s3_options: S3OptionsMap,
    multichannels: &MultiChannels,
    env_vars: Option<&HashMap<String, String>>,
    pypi_mapping: Option<&CondaPypiMap>,
) -> String {
    let ctx = context! {
        name,
        version,
        author,
        channels => render_channels(&channels),
        platforms,
        index_url => Serde(index_url),
        extra_index_urls => Serde(extra_index_urls),
        multichannels => relevant_multichannels(multichannels, &channels),
        s3 => Serde(relevant_s3_options(s3_options, &channels, multichannels)),
        env_vars => {if let Some(env_vars) = env_vars {
            env_vars.iter().map(|(k, v)| format!("{k} = \"{v}\"")).collect::<Vec<String>>().join(", ")
        } else {String::new()}},
        pypi_mapping => pypi_mapping.map(render_conda_pypi_mapping).unwrap_or_default(),
    };

    env.render_named_str(
        consts::WORKSPACE_MANIFEST,
        template::WORKSPACE_TEMPLATE,
        ctx,
    )
    .expect("should be able to render the template")
}

fn render_conda_pypi_mapping(mapping: &CondaPypiMap) -> String {
    match mapping {
        CondaPypiMap::Disabled => "false".to_string(),
        CondaPypiMap::Map(map) => {
            let entries = map
                .iter()
                .sorted_by_key(|(channel, _)| channel.to_string())
                .map(|(channel, entry)| {
                    format!(
                        "{} = {}",
                        quote_toml_string(&channel.to_string()),
                        render_conda_pypi_map_entry(entry)
                    )
                })
                .join(", ");
            format!("{{ {entries} }}")
        }
    }
}

fn render_conda_pypi_map_entry(entry: &CondaPypiMapEntry) -> String {
    match entry {
        CondaPypiMapEntry::Disabled => "false".to_string(),
        CondaPypiMapEntry::Map(spec) => render_conda_pypi_map_spec(spec),
    }
}

fn render_conda_pypi_map_spec(spec: &CondaPypiMapSpec) -> String {
    if let CondaPypiMapSpec {
        location: Some(location),
        mapping: None,
        mapping_mode: CondaPypiMappingMode::Overlay,
        same_name_heuristic: None,
    } = spec
    {
        return quote_toml_string(location);
    }

    let mut fields = Vec::new();
    if let Some(location) = &spec.location {
        fields.push(format!("location = {}", quote_toml_string(location)));
    }
    if let Some(mapping) = &spec.mapping {
        fields.push(format!("mapping = {}", render_inline_pypi_mapping(mapping)));
    }
    if spec.mapping_mode != CondaPypiMappingMode::Overlay || fields.is_empty() {
        fields.push(format!(
            "mapping-mode = {}",
            quote_toml_string(&spec.mapping_mode.to_string())
        ));
    }
    if let Some(same_name_heuristic) = spec.same_name_heuristic {
        fields.push(format!("same-name-heuristic = {same_name_heuristic}"));
    }

    format!("{{ {} }}", fields.join(", "))
}

fn render_inline_pypi_mapping(mapping: &HashMap<String, Vec<String>>) -> String {
    let entries = mapping
        .iter()
        .sorted_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(conda_name, pypi_names)| {
            let value = match pypi_names.as_slice() {
                [] => "false".to_string(),
                [name] => quote_toml_string(name),
                names => format!(
                    "[{}]",
                    names.iter().map(|name| quote_toml_string(name)).join(", ")
                ),
            };
            format!("{} = {value}", quote_toml_string(conda_name))
        })
        .join(", ");
    format!("{{ {entries} }}")
}

fn quote_toml_string(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            ch if ch.is_control() => quoted.push_str(&format!("\\u{:04X}", ch as u32)),
            ch => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// The multichannels of `config` with their local channels as absolute
/// urls, so they resolve to the same directories from the new workspace as
/// from where the configuration was read.
fn portable_multichannels(config: &Config) -> MultiChannels {
    config
        .multichannels
        .iter()
        .map(|(name, members)| {
            let members = members
                .iter()
                .map(|member| match member {
                    NamedChannelOrUrl::Path(_) => member
                        .clone()
                        .into_base_url(config.global_channel_config())
                        .map_or_else(|_| member.clone(), |url| NamedChannelOrUrl::Url(url.into())),
                    _ => member.clone(),
                })
                .collect();
            (name.to_string(), members)
        })
        .collect()
}

/// Renders `channels` as a TOML array of strings.
fn render_channels(channels: &[NamedChannelOrUrl]) -> String {
    format!(
        "[{}]",
        channels
            .iter()
            .map(|channel| quote_toml_string(channel.as_str()))
            .join(", ")
    )
}

/// Renders the definitions of the multichannels that `channels` refer to by
/// name as TOML lines, in the order of `channels`, so the manifest resolves
/// them the same way the configuration does.
fn relevant_multichannels(
    multichannels: &MultiChannels,
    channels: &[NamedChannelOrUrl],
) -> Vec<String> {
    channels
        .iter()
        .filter_map(|channel| match channel {
            NamedChannelOrUrl::Name(name) => Some(name.as_str()),
            _ => None,
        })
        .unique()
        .filter_map(|name| {
            let members = multichannels.get(name)?;
            let members = members
                .iter()
                .map(|member| quote_toml_string(member.as_str()))
                .join(", ");
            let is_bare_key = name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            let key = if is_bare_key {
                name.to_string()
            } else {
                quote_toml_string(name)
            };
            Some(format!("{key} = [{members}]"))
        })
        .collect()
}

fn relevant_s3_options(
    s3_options: S3OptionsMap,
    channels: &[NamedChannelOrUrl],
    multichannels: &MultiChannels,
) -> HashMap<String, pixi_config::S3Options> {
    // only take s3 options in manifest if they are used in the default
    // channels, directly or through a multichannel
    let s3_buckets = channels
        .iter()
        .flat_map(|channel| match channel {
            NamedChannelOrUrl::Name(name) if let Some(members) = multichannels.get(name) => {
                members.to_vec()
            }
            _ => vec![channel.clone()],
        })
        .filter_map(|channel| match channel {
            NamedChannelOrUrl::Name(_) => None,
            NamedChannelOrUrl::Path(_) => None,
            NamedChannelOrUrl::Url(url) => {
                if url.scheme() == "s3" {
                    url.host().map(|host| host.to_string())
                } else {
                    None
                }
            }
        })
        .collect::<Vec<_>>();

    s3_options
        .0
        .into_iter()
        .filter(|(key, _)| s3_buckets.contains(key))
        .collect()
}

/// Save the rendered template to a file, and print a message to the user.
async fn save_manifest_file<I: Interface>(
    interface: &I,
    path: &Path,
    content: String,
) -> Result<(), InitError> {
    fs_err::write(path, content)?;
    interface
        .success(&format!(
            "Created {}",
            // Canonicalize the path to make it more readable, but if it fails just use the path as is.
            dunce::canonicalize(path)
                .unwrap_or(path.to_path_buf())
                .display()
        ))
        .await;
    Ok(())
}

fn get_name_from_dir(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

// When the specific template is not in the file or the file does not exist.
// Make the file and append the template to the file.
fn create_or_append_file(path: &Path, template: &str) -> std::io::Result<()> {
    let file = fs_err::read_to_string(path).unwrap_or_default();

    if !file.contains(template) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)?;

        if !file.is_empty() && !file.ends_with('\n') {
            f.write_all(b"\n")?;
        }
        f.write_all(template.as_bytes())?;
    }
    Ok(())
}

fn create_scm_files(options: &InitOptions, dir: &Path) {
    let gitignore_path = dir.join(".gitignore");
    let gitattributes_path = dir.join(".gitattributes");
    // create a .gitignore if one is missing
    if let Err(e) =
        create_or_append_file(&gitignore_path, template::GITIGNORE_TEMPLATE.trim_start())
    {
        tracing::warn!(
            "Warning, couldn't update '{}' because of: {}",
            gitignore_path.to_string_lossy(),
            e
        );
    }

    let git_attributes = options.scm.as_ref().unwrap_or(&GitAttributes::Github);

    // create a .gitattributes if one is missing
    if let Err(e) = create_or_append_file(&gitattributes_path, git_attributes.template()) {
        tracing::warn!(
            "Warning, couldn't update '{}' because of: {}",
            gitattributes_path.to_string_lossy(),
            e
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, path::Path};

    use pixi_manifest::toml::{FromTomlStr, TomlWorkspace};
    use rstest::rstest;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn test_create_or_append_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test_file.txt");
        let template = "Test Template";

        fn read_file_content(path: &Path) -> String {
            let mut file = fs_err::File::open(path).unwrap();
            let mut content = String::new();
            file.read_to_string(&mut content).unwrap();
            content
        }

        // Scenario 1: File does not exist.
        create_or_append_file(&file_path, template).unwrap();
        assert_eq!(read_file_content(&file_path), template);

        // Scenario 2: File exists but doesn't contain the template.
        create_or_append_file(&file_path, "New Content").unwrap();
        assert!(read_file_content(&file_path).contains(template));
        assert!(read_file_content(&file_path).contains("\nNew Content"));

        // Scenario 3: File exists and already contains the template.
        let original_content = read_file_content(&file_path);
        create_or_append_file(&file_path, template).unwrap();
        assert_eq!(read_file_content(&file_path), original_content);

        // Scenario 4: Path is a folder not a file, give an error.
        assert!(create_or_append_file(dir.path(), template).is_err());

        // Scenario 5: File does not end with newline.
        let file_path2 = dir.path().join("test_file2.txt");
        fs_err::write(&file_path2, "data/").unwrap();
        create_or_append_file(&file_path2, "Template Content").unwrap();
        assert_eq!(read_file_content(&file_path2), "data/\nTemplate Content");

        // Scenario 6: File already ends with a newline, no extra blank line is added.
        let file_path3 = dir.path().join("test_file3.txt");
        fs_err::write(&file_path3, "data/\n").unwrap();
        create_or_append_file(&file_path3, "Template Content").unwrap();
        assert_eq!(read_file_content(&file_path3), "data/\nTemplate Content");

        dir.close().unwrap();
    }

    fn assert_conda_pypi_map_render_roundtrips(mapping: CondaPypiMap) {
        let rendered = render_conda_pypi_mapping(&mapping);
        let input = format!(
            r#"
            channels = []
            platforms = []
            conda-pypi-map = {rendered}
            "#
        );
        let parsed = TomlWorkspace::from_toml_str(&input)
            .unwrap()
            .conda_pypi_map
            .unwrap();
        assert_eq!(parsed, mapping);
    }

    #[test]
    fn test_render_workspace_copies_used_multichannels() {
        let multichannels = MultiChannels::from_iter([
            (
                "defaults".to_string(),
                vec![
                    NamedChannelOrUrl::from_str("https://repo.anaconda.com/pkgs/main").unwrap(),
                    NamedChannelOrUrl::from_str("https://repo.anaconda.com/pkgs/r").unwrap(),
                ],
            ),
            (
                "unused".to_string(),
                vec![NamedChannelOrUrl::from_str("https://example.com/unused").unwrap()],
            ),
        ]);
        let rendered = render_workspace(
            &Environment::new(),
            "ws".to_string(),
            "0.1.0",
            None,
            vec![
                NamedChannelOrUrl::from_str("conda-forge").unwrap(),
                NamedChannelOrUrl::from_str("defaults").unwrap(),
            ],
            &vec!["linux-64".to_string()],
            None,
            &vec![],
            S3OptionsMap::default(),
            &multichannels,
            None,
            None,
        );
        insta::assert_snapshot!(rendered, @r#"
        [workspace]
        channels = ["conda-forge", "defaults"]
        name = "ws"
        platforms = ['linux-64']
        version = "0.1.0"

        [workspace.multichannels]
        defaults = ["https://repo.anaconda.com/pkgs/main", "https://repo.anaconda.com/pkgs/r"]

        [tasks]

        [dependencies]
        "#);

        // The rendered manifest resolves `defaults` to the copied definition.
        let dir = tempdir().unwrap();
        let manifest_path = dir.path().join(consts::WORKSPACE_MANIFEST);
        fs_err::write(&manifest_path, &rendered).unwrap();
        let workspace = Workspace::from_path(&manifest_path).unwrap();
        let channels = pixi_manifest::FeaturesExt::resolved_channels(
            &workspace.default_environment(),
            &workspace.channel_config(),
        )
        .unwrap();
        assert_eq!(
            channels
                .iter()
                .map(|channel| channel.multi_channel_name())
                .collect_vec(),
            vec![None, Some("defaults")]
        );
    }

    #[test]
    fn test_render_conda_pypi_map_disabled_roundtrips() {
        assert_conda_pypi_map_render_roundtrips(CondaPypiMap::Disabled);
    }

    #[test]
    fn test_render_conda_pypi_map_full_table_roundtrips() {
        let mut inline_mapping = HashMap::new();
        inline_mapping.insert("not-on-pypi".to_string(), vec![]);
        inline_mapping.insert("pytorch".to_string(), vec!["torch".to_string()]);
        inline_mapping.insert(
            "multi".to_string(),
            vec!["first".to_string(), "second".to_string()],
        );

        let mut map = HashMap::new();
        map.insert(
            NamedChannelOrUrl::from_str("conda-forge").unwrap(),
            CondaPypiMapEntry::Map(CondaPypiMapSpec {
                location: Some("mapping \\\"quoted\\\" dir/map.json".to_string()),
                mapping: Some(inline_mapping),
                mapping_mode: CondaPypiMappingMode::Replace,
                same_name_heuristic: Some(false),
            }),
        );
        map.insert(
            NamedChannelOrUrl::from_str("https://example.com/channel").unwrap(),
            CondaPypiMapEntry::Disabled,
        );

        assert_conda_pypi_map_render_roundtrips(CondaPypiMap::Map(map));
    }

    struct MockInterface {
        pub confirm_response: bool,
    }

    impl Interface for MockInterface {
        async fn is_cli(&self) -> bool {
            false
        }
        async fn confirm(&self, _msg: &str) -> Result<bool, InterfaceError> {
            Ok(self.confirm_response)
        }
        async fn select(
            &self,
            _msg: &str,
            _options: &[String],
        ) -> Result<Option<usize>, InterfaceError> {
            Ok(None)
        }
        async fn error(&self, _msg: &str) {}
        async fn info(&self, _msg: &str) {}
        async fn success(&self, _msg: &str) {}
        async fn warning(&self, _msg: &str) {}
    }

    #[derive(Default)]
    struct TestConfig {
        pub format: Option<ManifestFormat>,
        pub pre_existing_pixi: bool,
        pub pre_existing_pyproject: bool,
        pub pre_existing_mojo: bool,
        pub with_env_file: bool,
        pub confirm_response: bool,
        pub pyproject_already_extended: bool,
    }

    struct TestOutcome {
        pub result: Result<Workspace, InitError>,
        pub project_path: std::path::PathBuf,
        pub pixi_exists: bool,
        pub pyproject_exists: bool,
        pub mojo_exists: bool,
        pub _tmp_dir: tempfile::TempDir,
    }

    // Create TestOutcome function
    async fn run_init_scenario(config: TestConfig) -> TestOutcome {
        let tmp_dir = tempfile::tempdir().unwrap();
        let project_path = tmp_dir.path().to_path_buf();

        if config.pre_existing_pyproject {
            let pyproject_path = project_path.join(consts::PYPROJECT_MANIFEST);
            let content = if config.pyproject_already_extended {
                "[workspace]\nname = \"existing_pixi\"\nchannels = []\nplatforms = []\n\n[tool.pixi.workspace]\nchannels = []"
            } else {
                "[workspace]\nname = \"existing_pixi\"\nchannels = []\nplatforms = []"
            };
            fs_err::write(&pyproject_path, content).unwrap();
        }

        if config.pre_existing_pixi {
            let pixi_path = project_path.join(consts::WORKSPACE_MANIFEST);
            fs_err::write(
                &pixi_path,
                "[workspace]\nname = \"existing_pixi\"\nchannels = []\nplatforms = []",
            )
            .unwrap();
        }

        if config.pre_existing_mojo {
            let mojo_path = project_path.join(consts::MOJOPROJECT_MANIFEST);
            fs_err::write(
                &mojo_path,
                "[workspace]\nname = \"existing_pixi\"\nchannels = []\nplatforms = []",
            )
            .unwrap();
        }

        let mut env_file = None;
        if config.with_env_file {
            let env_path = project_path.join("environment.yml");
            fs_err::write(
                &env_path,
                "name: env\nchannels: [conda-forge]\ndependencies: [python]",
            )
            .unwrap();
            env_file = Some(env_path);
        }

        let options = InitOptions {
            path: project_path.clone(),
            env_file,
            format: config.format,
            channels: None,
            platforms: vec![],
            scm: None,
            conda_pypi_mapping: None,
        };

        let interface = MockInterface {
            confirm_response: config.confirm_response,
        };
        let result = init(&interface, options).await;

        let pixi_exists = project_path.join(consts::WORKSPACE_MANIFEST).is_file();
        let pyproject_exists = project_path.join(consts::PYPROJECT_MANIFEST).is_file();
        let mojo_exists = project_path.join(consts::MOJOPROJECT_MANIFEST).is_file();

        TestOutcome {
            result,
            project_path,
            pixi_exists,
            pyproject_exists,
            mojo_exists,
            _tmp_dir: tmp_dir,
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_init_with_env_file_fail_if_pixi_exists(
        #[values(
            None,
            Some(ManifestFormat::Pixi),
            Some(ManifestFormat::Pyproject),
            Some(ManifestFormat::Mojoproject)
        )]
        format: Option<ManifestFormat>,
        #[values(true, false)] pre_existing_pyproject: bool,
        #[values(true, false)] pre_existing_mojo: bool,
        #[values(true, false)] confirm_response: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format,
            with_env_file: true,
            pre_existing_pixi: true,
            pre_existing_pyproject,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        let error = outcome.result.unwrap_err();
        assert!(
            matches!(error, InitError::ManifestExists(name) if name == consts::WORKSPACE_MANIFEST),
            "The command failed, but for the wrong reason: {error:?}"
        )
    }

    #[rstest]
    #[tokio::test]

    async fn test_init_with_env_file_succeeds(
        #[values(
            None,
            Some(ManifestFormat::Pixi),
            Some(ManifestFormat::Pyproject),
            Some(ManifestFormat::Mojoproject)
        )]
        format: Option<ManifestFormat>,
        #[values(true, false)] pre_existing_pyproject: bool,
        #[values(true, false)] pre_existing_mojo: bool,
        #[values(true, false)] confirm_response: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format,
            with_env_file: true,
            pre_existing_pixi: false,
            pre_existing_pyproject,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert!(outcome.pixi_exists);
    }

    #[rstest]
    #[tokio::test]

    async fn test_prompt_for_extending_pyproject_confirm_yes_not_extended(
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: None,
            with_env_file: false,
            pre_existing_pixi: false,
            pre_existing_pyproject: true,
            pre_existing_mojo,
            confirm_response: true,
            pyproject_already_extended: false,
        })
        .await;

        // let workspace = outcome.result.unwrap();
        assert!(outcome.result.is_ok());
        assert!(outcome.pyproject_exists);

        // check that the relevant table was added to pyproject file
        let pyproject_path = outcome.project_path.join(consts::PYPROJECT_MANIFEST);
        let content = fs_err::read_to_string(pyproject_path).unwrap();
        assert!(
            content.contains("[tool.pixi.workspace]"),
            "Pyproject.toml should include [tool.pixi.workspace] after extending"
        )
    }

    #[rstest]
    #[tokio::test]

    async fn test_prompt_for_extending_pyproject_confirm_no(
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: None,
            with_env_file: false,
            pre_existing_pixi: false,
            pre_existing_pyproject: true,
            pre_existing_mojo,
            confirm_response: false,
            pyproject_already_extended: false,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert!(outcome.pyproject_exists);
        assert!(outcome.pixi_exists);

        let pyproject_path = outcome.project_path.join(consts::PYPROJECT_MANIFEST);
        let content = fs_err::read_to_string(pyproject_path).unwrap();
        assert!(
            !content.contains("[tool.pixi.workspace]"),
            "Pyproject.toml shouldn't include [tool.pixi.workspace] as extending didn't take place"
        )
    }

    #[rstest]
    #[tokio::test]

    async fn test_prompt_for_extending_pyproject_confirm_yes_already_extended(
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: None,
            with_env_file: false,
            pre_existing_pixi: false,
            pre_existing_pyproject: true,
            pre_existing_mojo,
            confirm_response: true,
            pyproject_already_extended: true,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert!(outcome.pyproject_exists);

        let pyproject_path = outcome.project_path.join(consts::PYPROJECT_MANIFEST);
        let content = fs_err::read_to_string(pyproject_path).unwrap();

        let pixi_table_count = content.matches("[tool.pixi.workspace]").count();

        assert_eq!(
            pixi_table_count, 1,
            "The [tool.pixi.workspace] table was duplicated! Early exit failed."
        );
    }

    #[rstest]
    #[tokio::test]
    async fn test_new_pyproject_format(
        #[values(true, false)] pre_existing_mojo: bool,
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_pixi: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: Some(ManifestFormat::Pyproject),
            with_env_file: false,
            pre_existing_pixi,
            pre_existing_pyproject: false,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert!(outcome.pyproject_exists);
        assert_eq!(outcome.pixi_exists, pre_existing_pixi);

        let pyproject_path = outcome.project_path.join(consts::PYPROJECT_MANIFEST);
        let content = fs_err::read_to_string(pyproject_path).unwrap();
        assert!(
            content.contains("[tool.pixi.workspace]"),
            "Pyproject.toml should include [tool.pixi.workspace]"
        )
    }

    #[rstest]
    #[tokio::test]
    async fn test_mojo_format_fails_if_mojo_exists(
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_pixi: bool,
        #[values(true, false)] pre_existing_pyproject: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: Some(ManifestFormat::Mojoproject),
            with_env_file: false,
            pre_existing_pixi,
            pre_existing_pyproject,
            pre_existing_mojo: true,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        let error = outcome.result.unwrap_err();
        assert!(
            matches!(error, InitError::ManifestExists(name) if name == consts::MOJOPROJECT_MANIFEST),
            "The command failed, but for the wrong reason: {error:?}"
        )
    }

    #[rstest]
    #[tokio::test]
    async fn test_mojo_format_succeeds(
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_pixi: bool,
        #[values(true, false)] pre_existing_pyproject: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: Some(ManifestFormat::Mojoproject),
            with_env_file: false,
            pre_existing_pixi,
            pre_existing_pyproject,
            pre_existing_mojo: false,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.pyproject_exists, pre_existing_pyproject);
        assert_eq!(outcome.pixi_exists, pre_existing_pixi);
        assert!(outcome.mojo_exists);
    }

    #[rstest]
    #[tokio::test]
    async fn test_pixi_format_succeeds(
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_pyproject: bool,
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: Some(ManifestFormat::Pixi),
            with_env_file: false,
            pre_existing_pixi: false,
            pre_existing_pyproject,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert_eq!(outcome.pyproject_exists, pre_existing_pyproject);
        assert_eq!(outcome.mojo_exists, pre_existing_mojo);
        assert!(outcome.pixi_exists);
    }

    #[rstest]
    #[tokio::test]
    async fn test_pixi_format_fails_if_pixi_exists(
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_pyproject: bool,
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: Some(ManifestFormat::Pixi),
            with_env_file: false,
            pre_existing_pixi: true,
            pre_existing_pyproject,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        let error = outcome.result.unwrap_err();
        assert!(
            matches!(error, InitError::ManifestExists(name) if name == consts::WORKSPACE_MANIFEST),
            "The command failed, but for the wrong reason: {error:?}"
        )
    }

    #[rstest]
    #[tokio::test]
    async fn test_init_default_fails_if_pixi_exists(
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: None,
            with_env_file: false,
            pre_existing_pixi: true,
            pre_existing_pyproject: false,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        let error = outcome.result.unwrap_err();
        assert!(
            matches!(error, InitError::ManifestExists(name) if name == consts::WORKSPACE_MANIFEST),
            "The command failed, but for the wrong reason: {error:?}"
        )
    }

    #[rstest]
    #[tokio::test]
    async fn test_default_format_succeeds(
        #[values(true, false)] confirm_response: bool,
        #[values(true, false)] pre_existing_mojo: bool,
    ) {
        let outcome = run_init_scenario(TestConfig {
            format: None,
            with_env_file: false,
            pre_existing_pixi: false,
            pre_existing_pyproject: false,
            pre_existing_mojo,
            confirm_response,
            pyproject_already_extended: false,
        })
        .await;

        assert!(outcome.result.is_ok());
        assert!(!outcome.pyproject_exists);
        assert_eq!(outcome.mojo_exists, pre_existing_mojo);
        assert!(outcome.pixi_exists);
    }

    /// Writes `exclude-newer` into the configuration of `dir`.
    fn write_config_exclude_newer(dir: &Path, exclude_newer: &str) {
        fs_err::create_dir_all(dir.join(consts::PIXI_DIR)).unwrap();
        fs_err::write(
            dir.join(consts::PIXI_DIR).join(consts::CONFIG_FILE),
            format!("exclude-newer = {exclude_newer}\n"),
        )
        .unwrap();
    }

    fn init_options(path: &Path, format: ManifestFormat) -> InitOptions {
        InitOptions {
            path: path.to_path_buf(),
            env_file: None,
            format: Some(format),
            channels: None,
            platforms: vec![],
            scm: None,
            conda_pypi_mapping: None,
        }
    }

    /// `pixi init` keeps the `exclude-newer` of an existing pyproject
    /// workspace.
    #[tokio::test]
    async fn test_init_keeps_exclude_newer_of_existing_pyproject_workspace() {
        let tmp_dir = tempfile::tempdir().unwrap();
        write_config_exclude_newer(tmp_dir.path(), r#""7d""#);
        let pyproject = tmp_dir.path().join(consts::PYPROJECT_MANIFEST);
        let content = "[project]\nname = \"existing\"\nversion = \"0.1.0\"\n\n\
            [tool.pixi.workspace]\nchannels = []\nplatforms = []\nexclude-newer = \"30d\"\n";
        fs_err::write(&pyproject, content).unwrap();

        let interface = MockInterface {
            confirm_response: true,
        };
        init(
            &interface,
            init_options(tmp_dir.path(), ManifestFormat::Pyproject),
        )
        .await
        .unwrap();

        assert_eq!(fs_err::read_to_string(&pyproject).unwrap(), content);
    }

    /// `pixi init` copies the S3 options of the configuration into every kind
    /// of manifest it writes, as TOML that the manifest parser accepts.
    #[tokio::test]
    async fn test_init_copies_s3_options_of_config() {
        let s3_section = |manifest: &Path| {
            fs_err::read_to_string(manifest)
                .unwrap()
                .split("\n\n")
                .find(|section| section.contains("s3-options"))
                .unwrap()
                .trim()
                .to_string()
        };
        let init_with_s3_config =
            |format: ManifestFormat, existing_pyproject: bool, addressing_style: &'static str| async move {
                let tmp_dir = tempfile::tempdir().unwrap();
                fs_err::create_dir_all(tmp_dir.path().join(consts::PIXI_DIR)).unwrap();
                fs_err::write(
                    tmp_dir
                        .path()
                        .join(consts::PIXI_DIR)
                        .join(consts::CONFIG_FILE),
                    format!(
                        r#"default-channels = ["s3://private-bucket/packages"]

[s3-options.private-bucket]
endpoint-url = "https://s3.example.com"
region = "us-east-1"
addressing-style = "{addressing_style}"
"#
                    ),
                )
                .unwrap();
                if existing_pyproject {
                    fs_err::write(
                        tmp_dir.path().join(consts::PYPROJECT_MANIFEST),
                        "[project]\nname = \"existing\"\nversion = \"0.1.0\"\n",
                    )
                    .unwrap();
                }
                let workspace = init(
                    &MockInterface {
                        confirm_response: true,
                    },
                    init_options(tmp_dir.path(), format),
                )
                .await
                .unwrap();
                s3_section(&workspace.workspace.provenance.path)
            };

        insta::assert_snapshot!(init_with_s3_config(ManifestFormat::Pixi, false, "path").await, @r#"
        [workspace.s3-options.private-bucket]
        endpoint-url = "https://s3.example.com/"
        region = "us-east-1"
        force-path-style = true
        "#);
        insta::assert_snapshot!(init_with_s3_config(ManifestFormat::Pixi, false, "virtual-host").await, @r#"
        [workspace.s3-options.private-bucket]
        endpoint-url = "https://s3.example.com/"
        region = "us-east-1"
        force-path-style = false
        "#);
        insta::assert_snapshot!(init_with_s3_config(ManifestFormat::Pyproject, false, "path").await, @r#"
        [tool.pixi.workspace.s3-options.private-bucket]
        endpoint-url = "https://s3.example.com/"
        region = "us-east-1"
        force-path-style = true
        "#);
        insta::assert_snapshot!(init_with_s3_config(ManifestFormat::Pyproject, true, "path").await, @r#"
        [tool.pixi.workspace.s3-options.private-bucket]
        endpoint-url = "https://s3.example.com/"
        region = "us-east-1"
        force-path-style = true
        "#);
    }

    #[tokio::test]
    async fn test_init_fails_on_config_with_invalid_exclude_newer() {
        let tmp_dir = tempfile::tempdir().unwrap();
        write_config_exclude_newer(tmp_dir.path(), r#""garbage""#);

        let interface = MockInterface {
            confirm_response: true,
        };
        let error = init(
            &interface,
            init_options(tmp_dir.path(), ManifestFormat::Pixi),
        )
        .await
        .unwrap_err();

        // A configuration file that doesn't parse is a hard error, and
        // nothing is written.
        assert!(matches!(error, InitError::Config(_)), "{error:?}");
        assert!(!tmp_dir.path().join(consts::WORKSPACE_MANIFEST).exists());
    }
}
