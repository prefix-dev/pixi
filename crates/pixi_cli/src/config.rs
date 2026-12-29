use crate::cli_config::WorkspaceConfig;
use clap::Parser;
use miette::{Diagnostic, IntoDiagnostic, WrapErr};
use pixi_config;
use pixi_config::{Config, ConfigError, GlobalConfigSource};
use pixi_consts::consts;
use pixi_core::WorkspaceLocator;
use pixi_core::workspace::WorkspaceLocatorError;
use pixi_manifest::toml::TomlDocument;
use pixi_toml_edit::{
    insert_array_element, push_array_element, remove_entry, retain_array_elements, upsert_entry,
};
use rattler_conda_types::{ChannelUrl, NamedChannelOrUrl};
use serde_json::Value as JsonValue;
use std::{
    iter::once,
    path::{Path, PathBuf},
    str::FromStr,
};
use thiserror::Error;
use toml_edit::{DocumentMut, Item, Key};

#[derive(Parser, Debug)]
enum Subcommand {
    /// Edit the configuration file
    #[clap(alias = "e")]
    Edit(EditArgs),

    /// List configuration values
    ///
    /// Example: `pixi config list default-channels`
    #[clap(visible_alias = "ls", alias = "l")]
    List(ListArgs),

    /// Prepend a value to a list configuration key
    ///
    /// Example: `pixi config prepend default-channels bioconda`
    Prepend(PendArgs),

    /// Append a value to a list configuration key
    ///
    /// Example: `pixi config append default-channels bioconda`
    Append(PendArgs),

    /// Set a configuration value
    ///
    /// Example: `pixi config set default-channels '["conda-forge", "bioconda"]'`
    Set(SetArgs),

    /// Unset a configuration value
    ///
    /// Example: `pixi config unset default-channels`
    Unset(UnsetArgs),
}

#[derive(Parser, Debug, Clone)]
struct CommonArgs {
    /// Operation on project-local configuration
    #[arg(long, short, conflicts_with_all = &["global", "system", "shared", "path"], help_heading = consts::CLAP_CONFIG_OPTIONS)]
    local: bool,

    /// Operation on global configuration
    #[arg(long, short, conflicts_with_all = &["local", "system", "shared", "path"], help_heading = consts::CLAP_CONFIG_OPTIONS)]
    global: bool,

    /// Operation on system configuration
    #[arg(long, short, conflicts_with_all = &["local", "global", "shared", "path"], help_heading = consts::CLAP_CONFIG_OPTIONS)]
    system: bool,

    /// Operation on the user configuration shared with other rattler-based tools,
    /// which only accepts the keys every such tool understands
    #[arg(long, conflicts_with_all = &["local", "global", "system", "path"], help_heading = consts::CLAP_CONFIG_OPTIONS)]
    shared: bool,

    /// Path to a local configuration file
    #[arg(long, short, conflicts_with_all = &["local", "global", "system", "shared"], help_heading = consts::CLAP_CONFIG_OPTIONS)]
    path: Option<PathBuf>,

    #[clap(flatten)]
    pub workspace_config: WorkspaceConfig,
}

#[derive(Parser, Debug, Clone)]
struct EditArgs {
    #[clap(flatten)]
    common: CommonArgs,

    /// The editor to use, defaults to `EDITOR` environment variable or `nano` on Unix and `notepad` on Windows
    #[arg(env = "EDITOR")]
    pub editor: Option<String>,
}

#[derive(Parser, Debug, Clone)]
struct ListArgs {
    /// Configuration key to show (all if not provided)
    key: Option<String>,

    /// Output in JSON format
    #[arg(long)]
    json: bool,

    /// Describe configuration options with their type, default, and a short explanation
    #[arg(long)]
    describe: bool,

    #[clap(flatten)]
    config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    common: CommonArgs,
}

#[derive(Parser, Debug, Clone)]
struct PendArgs {
    /// Configuration key to set
    key: String,

    /// Configuration value to (pre|ap)pend
    value: String,

    #[clap(flatten)]
    common: CommonArgs,
}

#[derive(Parser, Debug, Clone)]
struct SetArgs {
    /// Configuration key to set
    key: String,

    /// Configuration value to set (key will be unset if value not provided)
    value: Option<String>,

    #[clap(flatten)]
    common: CommonArgs,
}

#[derive(Parser, Debug, Clone)]
struct UnsetArgs {
    /// Configuration key to unset
    key: String,

    #[clap(flatten)]
    common: CommonArgs,
}

enum AlterMode {
    Prepend,
    Append,
    Set,
    Unset,
}

/// Manage configuration
#[derive(Parser, Debug)]
#[clap(arg_required_else_help = true)]
pub struct Args {
    #[clap(subcommand)]
    subcommand: Subcommand,
}

#[derive(Debug)]
pub struct KeyPath {
    parent_keys: Vec<String>,
    target_key: String,
}

impl KeyPath {
    pub fn parse(key: &str) -> miette::Result<Self> {
        let mut parts = Key::parse(key)
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to parse the key '{key}'"))?;

        if parts.is_empty() {
            return Err(miette::miette!("Key path cannot be empty"));
        }

        let target_key = parts
            .pop()
            .ok_or_else(|| miette::miette!("Expected a target key"))?
            .get()
            .to_string();
        let parent_keys = parts.into_iter().map(|k| k.get().to_string()).collect();

        Ok(Self {
            parent_keys,
            target_key,
        })
    }

    pub fn parents(&self) -> Vec<&str> {
        self.parent_keys.iter().map(|s| s.as_str()).collect()
    }

    pub fn target(&self) -> &str {
        &self.target_key
    }

    fn consent_origin(&self) -> Option<ChannelUrl> {
        if self.parent_keys != ["virtual-package-detectors", "consent"] {
            return None;
        }
        url::Url::parse(self.target())
            .ok()
            .filter(|url| !url.cannot_be_a_base())
            .map(ChannelUrl::from)
            .map(|origin| pixi_config::consent_origin(&origin))
    }
}

pub async fn execute(args: Args) -> miette::Result<()> {
    match args.subcommand {
        Subcommand::Edit(args) => {
            let config_path = determine_config_write_path(&args.common).await?;

            let editor = args.editor.unwrap_or_else(|| {
                if cfg!(windows) {
                    "notepad".to_string()
                } else {
                    "nano".to_string()
                }
            });

            let mut child = if cfg!(windows) {
                std::process::Command::new("cmd")
                    .arg("/C")
                    .arg(editor.as_str())
                    .arg(&config_path)
                    .spawn()
                    .into_diagnostic()?
            } else {
                std::process::Command::new(editor.as_str())
                    .arg(&config_path)
                    .spawn()
                    .into_diagnostic()?
            };
            child.wait().into_diagnostic()?;
        }
        Subcommand::List(args) => {
            let config = load_config(&args.common, &args.config_source.source()).await?;

            let out = if args.describe {
                render_describe(&config, args.key.as_deref(), args.json)?
            } else if let Some(key) = args.key {
                let partial = partial_config(&config, &key)?;
                if args.json {
                    serde_json::to_string_pretty(&partial).into_diagnostic()?
                } else {
                    toml_edit::ser::to_string_pretty(&partial).into_diagnostic()?
                }
            } else if args.json {
                serde_json::to_string_pretty(&config).into_diagnostic()?
            } else {
                toml_edit::ser::to_string_pretty(&config).into_diagnostic()?
            };

            if out.is_empty() {
                eprintln!("Configuration not set");
            }
            crate::shared::stdout::println(out)?;
        }
        Subcommand::Prepend(args) => {
            alter_config(
                &args.common,
                &args.key,
                Some(args.value),
                AlterMode::Prepend,
            )
            .await?
        }
        Subcommand::Append(args) => {
            alter_config(&args.common, &args.key, Some(args.value), AlterMode::Append).await?
        }
        Subcommand::Set(args) => {
            alter_config(&args.common, &args.key, args.value, AlterMode::Set).await?
        }
        Subcommand::Unset(args) => {
            alter_config(&args.common, &args.key, None, AlterMode::Unset).await?
        }
    };
    Ok(())
}

async fn determine_project_root(common_args: &CommonArgs) -> miette::Result<Option<PathBuf>> {
    let workspace = WorkspaceLocator::default()
        .with_closest_package(false) // Dont care about the package
        .with_consider_environment(true)
        .with_search_start(common_args.workspace_config.workspace_locator_start())
        .with_ignore_pixi_version_check(true)
        .with_lenient_config(true)
        .locate()
        .await;
    match workspace {
        Err(WorkspaceLocatorError::WorkspaceNotFound(_)) => {
            if common_args.local {
                return Err(miette::miette!(
                    "--local flag can only be used inside a pixi workspace but no workspace could be found",
                ));
            }
            Ok(None)
        }
        Err(e) => {
            if common_args.local {
                return Err(e).into_diagnostic().context("--local flag can only be used inside a pixi workspace but loading the workspace failed",);
            }
            Ok(None)
        }
        Ok(project) => Ok(Some(project.root().to_path_buf())),
    }
}

/// Load the configuration the given arguments select, taking the global layer
/// from `source`.
async fn load_config(
    common_args: &CommonArgs,
    source: &GlobalConfigSource,
) -> miette::Result<Config> {
    if common_args.system {
        return Ok(Config::load_system());
    }

    if common_args.shared {
        return Ok(Config::load_shared());
    }

    if common_args.global {
        return Ok(Config::load_global_with(source));
    }

    // If an explicit --path was given, load and merge that specific config file.
    if let Some(path) = &common_args.path {
        let base_config = Config::load_global_with(source);
        if global_source_contains_path(source, path) {
            return Ok(base_config);
        }

        let local_config = match Config::from_path(path) {
            Ok(config) => config,
            Err(ConfigError::FileNotFound(_)) => Config::default(),
            Err(error) => return Err(error.into()),
        };
        return Ok(base_config.merge_config(local_config));
    }

    // Otherwise, check if we are in a project/workspace root
    if let Some(root) = determine_project_root(common_args).await? {
        return Ok(Config::load_with(&root, source));
    }

    Ok(Config::load_global_with(source))
}

fn global_source_contains_path(source: &GlobalConfigSource, path: &Path) -> bool {
    match source {
        GlobalConfigSource::Search => pixi_config::config_search_locations()
            .iter()
            .any(|location| same_config_path(location.path.as_path(), path)),
        GlobalConfigSource::File(source_path) => same_config_path(source_path, path),
        GlobalConfigSource::None => false,
    }
}

fn same_config_path(left: &Path, right: &Path) -> bool {
    left == right
        || fs_err::canonicalize(left)
            .ok()
            .zip(fs_err::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn resolved_config_write_path(path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        if let Ok(mut resolved) = fs_err::canonicalize(existing) {
            for component in missing.iter().rev() {
                resolved.push(component);
            }
            return Some(resolved);
        }
        missing.push(existing.file_name()?);
        existing = existing.parent()?;
        if existing.as_os_str().is_empty() {
            existing = Path::new(".");
        }
    }
}

async fn determine_config_write_path(common_args: &CommonArgs) -> miette::Result<PathBuf> {
    Ok(determine_config_write_destination(common_args).await?.0)
}

async fn determine_config_write_destination(
    common_args: &CommonArgs,
) -> miette::Result<(PathBuf, Option<PathBuf>)> {
    if let Some(path) = &common_args.path {
        let repository = determine_project_root(common_args).await?.filter(|root| {
            let local = root.join(consts::PIXI_DIR).join(consts::CONFIG_FILE);
            same_config_path(path, &local)
                || resolved_config_write_path(path)
                    .zip(resolved_config_write_path(&local))
                    .is_some_and(|(path, local)| path == local)
        });
        return Ok((path.clone(), repository));
    }

    if common_args.system {
        return Ok((
            pixi_config::config_path_system().as_path().to_path_buf(),
            None,
        ));
    }

    if common_args.shared {
        return Ok((pixi_config::shared_user_config_write_path(), None));
    }

    if !common_args.global
        && let Some(root) = determine_project_root(common_args).await?
    {
        return Ok((
            root.join(consts::PIXI_DIR).join(consts::CONFIG_FILE),
            Some(root),
        ));
    }

    Ok((pixi_config::user_config_write_path(), None))
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
enum ConfigEditError {
    #[error(transparent)]
    ParseKey(#[from] toml_edit::TomlError),
    #[error(transparent)]
    NotATable(#[from] pixi_toml_edit::NotATableError),
}

/// Alters a specific key in the user configuration file according to the given `mode`.
///
/// Handles reading the existing TOML document (or initializing a new one),
/// updating key values (including list modifications like `Prepend` and `Append`),
/// and persisting the formatted result back to the disk.
///
/// # Errors
///
/// - The target config path cannot be determined or created.
/// - The existing config file cannot be read or parsed as valid TOML.
/// - A list-only operation (`Prepend`/`Append`) is attempted on a non-list key.
/// - Persisting the updated content disk fails.
async fn alter_config(
    common_args: &CommonArgs,
    key: &str,
    value: Option<String>,
    mode: AlterMode,
) -> miette::Result<()> {
    let (mut to, repository) = determine_config_write_destination(common_args).await?;
    let content = match fs_err::read_to_string(&to) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(e)
                .into_diagnostic()
                .context("failed to read config file");
        }
    };

    let doc_mut = content
        .parse::<toml_edit::DocumentMut>()
        .into_diagnostic()
        .context("failed to parse TOML")?;

    let mut toml_doc = TomlDocument::new(doc_mut);

    // Edit only the file that is about to be written. Starting from the
    // merged config would bake every inherited setting into it, so the user
    // would silently stop following the layers they inherit from.
    let loaded = if common_args.shared {
        Config::from_shared_path(&to)
    } else {
        Config::from_path(&to)
    };
    let (mut config, loaded) = match loaded {
        Ok(config) => (config, true),
        Err(ConfigError::FileNotFound(_)) => (Config::default(), true),
        // `unset` only edits the document, so it can remove an invalid value
        Err(_) if matches!(mode, AlterMode::Unset) => (Config::default(), false),
        Err(e) => return Err(e.into()),
    };

    let repository_consent = if let Some(root) = &repository {
        let segments = Key::parse(key).map_err(ConfigEditError::ParseKey)?;
        let is_consent = segments
            .first()
            .is_some_and(|segment| segment.get() == "virtual-package-detectors")
            && (segments.len() == 1
                || segments
                    .get(1)
                    .is_some_and(|segment| segment.get() == "consent"));
        if is_consent {
            to = pixi_config::repository_detector_config_path(root)?;
        }
        is_consent
    } else {
        false
    };
    match mode {
        AlterMode::Prepend | AlterMode::Append => {
            let is_prepend = matches!(mode, AlterMode::Prepend);
            let input = value.expect("value must be provided");

            match key {
                // `default-channels` replaces the lower layers rather than concatenating them.
                // If the local file has no override yet, we must write the entire merged list
                // so lower layers aren't accidentally silenced. If a local list already exists,
                // we append/prepend to it directly.
                "default-channels" => {
                    let channel = NamedChannelOrUrl::from_str(&input)
                        .into_diagnostic()
                        .context("invalid channel name")?;

                    let local_has_channels = toml_doc
                        .as_item()
                        .get("default-channels")
                        .or_else(|| toml_doc.as_item().get("default_channels"))
                        .is_some();

                    if local_has_channels {
                        // Local file already has default-channels. Modify the local list and use mode (Prepend/Append)
                        // to preserve existing multi-line TOML formatting.
                        if is_prepend {
                            config.default_channels.insert(0, channel);
                        } else {
                            config.default_channels.push(channel)
                        }
                        transplant_config_key(
                            &config,
                            &mut toml_doc,
                            key,
                            &mode,
                            common_args.shared,
                        )?;
                    } else {
                        // Local file is missing default-channels. Load inherited global layers,
                        // add the channel, and user AlterMode::Set to write the full merged array.
                        let mut new_channels =
                            load_config(common_args, &GlobalConfigSource::Search)
                                .await?
                                .default_channels;
                        if is_prepend {
                            new_channels.insert(0, channel);
                        } else {
                            new_channels.push(channel)
                        }
                        config.default_channels = new_channels;
                        transplant_config_key(
                            &config,
                            &mut toml_doc,
                            key,
                            &AlterMode::Set,
                            common_args.shared,
                        )?;
                    }
                }
                // `extra-index-urls` is combined with the lower layers by URL
                // rather than replacing them, so only this file's own list is
                // edited. A prepend therefore lands ahead of this file's URLs,
                // but after the lower ones, unless a lower layer lists the
                // same URL, whose position it then takes.
                "pypi-config.extra-index-urls" => {
                    let index = url::Url::parse(&input)
                        .map(pixi_config::ExtraIndexUrl::from_url)
                        .map_err(|e| miette::miette!("Invalid URL: {}", e))?;
                    let extra_index_urls = &mut config.pypi_config.extra_index_urls;
                    // Re-adding an entry as it is leaves the file unchanged.
                    if !extra_index_urls.contains(&index) {
                        // An entry for the same URL with other settings is
                        // replaced instead of kept as a duplicate.
                        if extra_index_urls.iter().any(|e| e.url == index.url) {
                            extra_index_urls.retain(|e| e.url != index.url);
                            let array = toml_doc.get_or_insert_toml_array_mut(
                                &["pypi-config"],
                                "extra-index-urls",
                            )?;
                            retain_array_elements(array, |value| {
                                extra_index_url_of(value).as_ref() != Some(&index.url)
                            });
                        }
                        if is_prepend {
                            extra_index_urls.insert(0, index);
                        } else {
                            extra_index_urls.push(index);
                        }
                        transplant_config_key(
                            &config,
                            &mut toml_doc,
                            key,
                            &mode,
                            common_args.shared,
                        )?;
                    }
                }
                _ => {
                    let list_keys = ["default-channels", "pypi-config.extra-index-urls"];
                    let msg_cmd = if is_prepend { "prepend" } else { "append" };
                    return Err(miette::miette!(
                        "{} is only supported for list keys: {}",
                        msg_cmd,
                        list_keys.join(", ")
                    ));
                }
            }
        }
        // A key inside `exclude-newer` is edited and validated by
        // `rattler_config`, which matches exemptions by their normalized
        // package name, and only the edited key is written into the
        // document, keeping the comments and layout around it.
        // An invalid file is not loaded, so the edit can't be validated and
        // the key is removed from the document like any other key.
        AlterMode::Set | AlterMode::Unset if loaded && key.starts_with("exclude-newer.") => {
            let changed = rattler_config::edit::set_exclude_newer_in_document(
                toml_doc.as_table_mut(),
                &mut config.exclude_newer,
                key,
                value,
            )
            .map_err(|error| pixi_config::SetConfigError::from_exclude_newer_edit(key, error))?;
            if matches!(mode, AlterMode::Unset) && !changed {
                miette::bail!("Key '{}' not found in configuration file", key);
            }
        }
        AlterMode::Set => {
            // Run set on Config object for validation
            config.set(key, value)?;

            transplant_config_key(&config, &mut toml_doc, key, &mode, common_args.shared)?;
        }
        AlterMode::Unset => unset(&mut toml_doc, key, common_args.shared)?,
    }

    let contents = toml_doc.to_string();
    let parent = to.parent().expect("config path should have a parent");
    fs_err::create_dir_all(parent)
        .into_diagnostic()
        .wrap_err(format!(
            "failed to create directories in '{}'",
            parent.display()
        ))?;
    if repository_consent && let Some(root) = &repository {
        to = pixi_config::repository_detector_config_path(root)?;
    }
    fs_err::write(&to, contents)
        .into_diagnostic()
        .wrap_err(format!("failed to write config to '{}'", to.display()))?;

    eprintln!("✅ Updated config at {}", to.display());
    Ok(())
}

/// Returns the URL of an `extra-index-urls` element, written either as a URL
/// string or as a table with a `url`.
fn extra_index_url_of(value: &toml_edit::Value) -> Option<url::Url> {
    let url = match value {
        toml_edit::Value::String(url) => url.value().as_str(),
        toml_edit::Value::InlineTable(table) => table.get("url")?.as_str()?,
        _ => return None,
    };
    url::Url::parse(url).ok()
}

/// Unset a key from the TOML document, preserving existing formatting and comments.
///
/// # Errors
///
/// - `key` is not a valid key path.
/// - The specified key does not exist in the document.
/// - The unset operation leaves the config as invalid.
fn unset(toml_doc: &mut TomlDocument, key: &str, shared: bool) -> miette::Result<()> {
    let key_path = KeyPath::parse(key)?;

    let top_level_table = key_path.parents().is_empty();

    let parent_table = if top_level_table {
        toml_doc.as_item_mut()
    } else {
        let parents_keys = resolve_parent_keys(toml_doc, &key_path.parents());
        let parents_strs: Vec<&str> = parents_keys.iter().map(|s| s.as_str()).collect();
        toml_doc
            .get_or_insert_nested_item(&parents_strs)
            .into_diagnostic()?
    };

    let spellings = matching_target_keys(parent_table, &key_path);
    if spellings.is_empty() {
        miette::bail!("Key '{}' not found in configuration file", key);
    }
    for spelling in spellings {
        remove_entry(parent_table, &spelling).into_diagnostic()?;
    }

    prune_empty_parents(toml_doc, key_path.parents())?;

    let contents = toml_doc.to_string();
    let validation = if shared {
        Config::keys_not_shared(&contents).map(|_| ())
    } else {
        Config::from_toml(&contents, None).map(|_| ())
    };
    validation
        .wrap_err_with(|| format!("Unsetting the {key} would leave the config file invalid"))?;

    Ok(())
}

fn prune_empty_parents(toml_doc: &mut TomlDocument, mut path: Vec<&str>) -> miette::Result<()> {
    if path.is_empty() {
        return Ok(());
    }

    let is_empty = toml_doc
        .get_nested_table(&path)
        .map(|t| t.is_empty())
        .unwrap_or(false);

    if is_empty {
        let Some(key_target_to_remove) = path.pop() else {
            return Ok(());
        };

        let parent_of_target = if path.is_empty() {
            toml_doc.as_item_mut()
        } else {
            toml_doc
                .get_or_insert_nested_item(&path)
                .into_diagnostic()?
        };

        remove_entry(parent_of_target, key_target_to_remove).into_diagnostic()?;

        prune_empty_parents(toml_doc, path)?;
    }

    Ok(())
}

/// Transplants a single key from a validated `Config` into an editable TOML document.
/// Empty values omitted by serialization remove the corresponding entry.
///
/// We serialize the entire Config and parse it into a temporary document because:
/// 1. The input value undergoes strict type validation via Serde.
/// 2. We extract only the specific target leaf node, preventing unrequested default values.
///
/// # Errors
///
/// - `key` is not a valid key path.
/// - Serializing `config` or parsing the temporary TOML document fails.
/// - Navigating or creating nested parent tables in `toml_doc` fails.
fn transplant_config_key(
    config: &Config,
    toml_doc: &mut TomlDocument,
    key: &str,
    mode: &AlterMode,
    shared: bool,
) -> miette::Result<()> {
    let key_path = KeyPath::parse(key)?;

    let full_serialized = toml_edit::ser::to_string(&config).into_diagnostic()?;
    let temp_doc = full_serialized.parse::<DocumentMut>().into_diagnostic()?;

    // Walk down all the way to the leaf. The serialized document spells every
    // segment the way the configuration does, which may differ from the key
    // as the user typed it.
    let mut current_item = temp_doc.as_item();
    for parent in key_path.parents() {
        current_item = get_any_spelling(current_item, parent).unwrap_or(&Item::None);
    }
    let consent_origin = key_path.consent_origin();
    let serialized_target = consent_origin
        .as_ref()
        .map(ChannelUrl::as_str)
        .unwrap_or_else(|| key_path.target());
    current_item = get_any_spelling(current_item, serialized_target).unwrap_or(&Item::None);

    if current_item.is_none() {
        // fall back into unset
        match unset(toml_doc, key, shared) {
            Ok(()) => return Ok(()),
            Err(e) if e.to_string().contains("not found in configuration file") => {
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    if shared {
        // Validate the serialized section being edited, not unrelated foreign
        // keys on disk. Keep required siblings, such as an S3 bucket's region.
        let root = key_path
            .parent_keys
            .first()
            .map(String::as_str)
            .unwrap_or_else(|| key_path.target());
        let mut selected = DocumentMut::new();
        selected[root] = get_any_spelling(temp_doc.as_item(), root)
            .expect("the serialized key has a root")
            .clone();
        let not_shared = Config::keys_not_shared(&selected.to_string())?;
        if !not_shared.is_empty() {
            return Err(miette::miette!(
                "'{}' is not a key shared by all rattler-based tools, so it cannot be written to \
                 the shared configuration. Use `--global` to set it for pixi alone.",
                not_shared.join("', '")
            ));
        }
    }

    let target_table = if key_path.parents().is_empty() {
        Ok(toml_doc.as_item_mut())
    } else {
        let parents_keys = resolve_parent_keys(toml_doc, &key_path.parents());
        let parents_strs: Vec<&str> = parents_keys.iter().map(|s| s.as_str()).collect();
        toml_doc
            .get_or_insert_nested_item(&parents_strs)
            .into_diagnostic()
    }?;

    if let AlterMode::Append | AlterMode::Prepend = mode
        && let Some(new_value) = current_item.as_value()
        && let Some(serialized_array) = new_value.as_array()
    {
        // Check which key name to modify
        let array_key = legacy_alias(&key_path.target_key)
            .filter(|alias| {
                target_table
                    .as_table_like()
                    .is_some_and(|t| t.contains_key(alias))
            })
            .unwrap_or_else(|| key_path.target().to_string());

        let target_array = toml_doc
            .get_or_insert_toml_array_mut(&key_path.parents(), &array_key)
            .into_diagnostic()?;

        if matches!(mode, AlterMode::Prepend) {
            if let Some(new_item) = serialized_array.get(0) {
                insert_array_element(target_array, 0, new_item.clone());
            }
        } else if let Some(new_item) = serialized_array.iter().last() {
            push_array_element(target_array, new_item.clone());
        }
        return Ok(());
    }

    // Replace legacy snake_case keys while preserving their comments.
    if let Some(alias) = legacy_alias(&key_path.target_key) {
        let _ = remove_entry(target_table, &alias).into_diagnostic()?;
    }
    let spellings = matching_target_keys(target_table, &key_path);
    let target_key = if let Some(origin) = &consent_origin {
        spellings
            .iter()
            .find(|key| {
                url::Url::parse(key)
                    .ok()
                    .map(ChannelUrl::from)
                    .is_some_and(|channel| channel == *origin)
            })
            .cloned()
            .unwrap_or_else(|| origin.as_str().trim_end_matches('/').to_string())
    } else {
        spellings
            .first()
            .cloned()
            .or_else(|| canonical_channel_url(key_path.target()))
            .unwrap_or_else(|| key_path.target().to_string())
    };
    for spelling in spellings {
        if spelling != target_key {
            remove_entry(target_table, &spelling).map_err(ConfigEditError::NotATable)?;
        }
    }

    if let Some(value) = current_item.as_value() {
        upsert_entry(target_table, &target_key, value.clone()).into_diagnostic()?;
    } else if let Some(table_to_insert) = current_item.as_table()
        && let Some(table_like) = target_table.as_table_like_mut()
    {
        table_like.insert(&target_key, Item::Table(table_to_insert.clone()));
    }

    Ok(())
}

fn matching_target_keys(item: &Item, key_path: &KeyPath) -> Vec<String> {
    if let Some(origin) = key_path.consent_origin() {
        return item
            .as_table_like()
            .into_iter()
            .flat_map(|table| table.iter())
            .filter_map(|(key, _)| {
                url::Url::parse(key)
                    .ok()
                    .map(ChannelUrl::from)
                    .filter(|channel| pixi_config::consent_origin(channel) == origin)
                    .map(|_| key.to_string())
            })
            .collect();
    }
    key_spellings(key_path.target())
        .into_iter()
        .filter(|spelling| item.get(spelling).is_some())
        .collect()
}

/// Looks `segment` up in `item` under any of its spellings.
fn get_any_spelling<'a>(item: &'a Item, segment: &str) -> Option<&'a Item> {
    key_spellings(segment)
        .iter()
        .find_map(|spelling| item.get(spelling))
}

/// The spellings a key segment may have in a configuration file: as given,
/// its legacy snake_case alias, and for a channel URL its canonical form,
/// which is how the configuration serializes it.
fn key_spellings(segment: &str) -> Vec<String> {
    let mut spellings = vec![segment.to_string()];
    spellings.extend(legacy_alias(segment));
    spellings.extend(canonical_channel_url(segment));
    if let Ok(url) = url::Url::parse(segment)
        && !url.cannot_be_a_base()
    {
        let channel = ChannelUrl::from(url);
        spellings.push(format!("{}/", channel.as_str().trim_end_matches('/')));
    }
    spellings
}

/// The spelling the configuration serializes a channel URL segment with,
/// when it differs from `segment`.
fn canonical_channel_url(segment: &str) -> Option<String> {
    let url = url::Url::parse(segment)
        .ok()
        .filter(|url| !url.cannot_be_a_base())?;
    let canonical = rattler_conda_types::ChannelUrl::from(url)
        .as_str()
        .trim_end_matches('/')
        .to_string();
    (canonical != segment).then_some(canonical)
}

/// Returns the legacy `snake_case` alias for a canonical `kebab-case` key or parent table
/// if the one exists in the Serde schema
fn legacy_alias(key: &str) -> Option<String> {
    match key {
        "default-channels"
        | "authentication-override-file"
        | "tls-no-verify"
        | "repodata-config"
        | "change-ps1"
        | "disable-bzip2"
        | "disable-sharded"
        | "disable-zstd" => Some(key.replace('-', "_")),
        _ => None,
    }
}

/// Resolve parent key paths against the TOML document, using existing snake_case aliases on disk if present.
fn resolve_parent_keys(doc: &TomlDocument, parents: &[&str]) -> Vec<String> {
    let mut resolved = Vec::with_capacity(parents.len());
    let mut current_item = doc.as_item();

    for &parent in parents {
        let spellings = key_spellings(parent);
        let present = spellings
            .iter()
            .find(|spelling| current_item.get(spelling).is_some());
        // A new table takes the spelling the configuration serializes.
        let chosen = present
            .or_else(|| canonical_channel_url(parent).map(|_| &spellings[spellings.len() - 1]))
            .cloned()
            .unwrap_or_else(|| parent.to_string());
        current_item = current_item.get(&chosen).unwrap_or(&toml_edit::Item::None);
        resolved.push(chosen);
    }

    resolved
}

/// An error that occurs while rendering `pixi config list --describe`.
#[derive(Debug, Error, Diagnostic)]
enum DescribeError {
    #[error("failed to parse the key '{key}'")]
    InvalidKey {
        key: String,
        #[source]
        source: toml_edit::TomlError,
    },

    #[error("unknown configuration key '{0}'")]
    #[diagnostic(help("run `pixi config list --describe` to list every available key"))]
    UnknownKey(String),

    #[error(transparent)]
    SerializeToml(#[from] toml_edit::ser::Error),

    #[error(transparent)]
    ParseToml(#[from] toml_edit::TomlError),

    #[error(transparent)]
    DeserializeToml(#[from] toml_edit::de::Error),

    #[error(transparent)]
    SerializeJson(#[from] serde_json::Error),
}

fn render_describe(
    config: &Config,
    key_filter: Option<&str>,
    json: bool,
) -> Result<String, DescribeError> {
    let descriptions = config.describe_keys();
    let doc = toml_edit::ser::to_string_pretty(config)?.parse::<toml_edit::DocumentMut>()?;
    // A key with placeholder segments is listed once per configured name,
    // e.g. once per bucket for `s3-options.<bucket>.region`. A placeholder
    // with nothing configured is kept as-is, and the row has no value to show.
    let as_listed = |opt: &'static pixi_config::ConfigOptionDescription| {
        // The segments of each listed key, and whether each is a placeholder.
        let mut paths: Vec<Vec<(String, bool)>> = vec![Vec::new()];
        for segment in opt.key.split('.') {
            let placeholder = segment.starts_with('<');
            paths = paths
                .into_iter()
                .flat_map(|path| {
                    let names: Vec<String> = if placeholder && path.iter().all(|(_, p)| !p) {
                        let parents: Vec<String> = path.iter().map(|(s, _)| s.clone()).collect();
                        lookup_path(doc.as_table(), &parents)
                            .and_then(toml_edit::Item::as_table_like)
                            .map(|table| table.iter().map(|(name, _)| name.to_string()).collect())
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if names.is_empty() {
                        return vec![[path, vec![(segment.to_string(), placeholder)]].concat()];
                    }
                    names
                        .into_iter()
                        .map(|name| [path.clone(), vec![(name, false)]].concat())
                        .collect()
                })
                .collect();
        }
        paths
            .into_iter()
            .map(|path| {
                let display = path
                    .iter()
                    .map(|(segment, placeholder)| match placeholder {
                        true => segment.clone(),
                        false => Key::new(segment.as_str()).display_repr().into_owned(),
                    })
                    .collect::<Vec<_>>()
                    .join(".");
                let lookup = path
                    .iter()
                    .all(|(_, placeholder)| !placeholder)
                    .then(|| path.into_iter().map(|(segment, _)| segment).collect());
                (opt, display, lookup)
            })
            .collect::<Vec<_>>()
    };

    // Each selected option is paired with the name to display and the path to
    // look its value up at. A filter like `s3-options.my-bucket.region` matches
    // the `s3-options.<bucket>.region` option, like `pixi config list <key>`.
    let selected: Vec<(
        &pixi_config::ConfigOptionDescription,
        String,
        Option<Vec<String>>,
    )> = if let Some(k) = key_filter {
        if let Some(opt) = descriptions.iter().find(|opt| opt.key == k) {
            // Keys copied from the listing, placeholders included, match as-is.
            as_listed(opt)
        } else {
            let keys = Key::parse(k).map_err(|source| DescribeError::InvalidKey {
                key: k.to_string(),
                source,
            })?;
            let segments: Vec<&str> = keys.iter().map(Key::get).collect();
            let key_path = segments.split_last().map(|(target, parents)| KeyPath {
                parent_keys: parents.iter().map(|s| s.to_string()).collect(),
                target_key: target.to_string(),
            });
            let matches: Vec<_> = descriptions
                .iter()
                .filter(|opt| {
                    key_path
                        .as_ref()
                        .is_some_and(|key_path| is_known_key(&[opt.key], key_path))
                })
                .map(|opt| {
                    // Look consent origins up by their normalized spelling,
                    // like `partial_config` does.
                    let path = key_path.as_ref().map(|key_path| {
                        let target = key_path
                            .consent_origin()
                            .map(|origin| origin.as_str().to_string())
                            .unwrap_or_else(|| key_path.target().to_string());
                        key_path
                            .parent_keys
                            .iter()
                            .cloned()
                            .chain(once(target))
                            .collect()
                    });
                    (opt, k.to_string(), path)
                })
                .collect();
            if matches.is_empty() {
                return Err(DescribeError::UnknownKey(k.to_string()));
            }
            matches
        }
    } else {
        descriptions.iter().flat_map(as_listed).collect()
    };

    let lookup = |path: &Option<Vec<String>>| {
        path.as_ref()
            .and_then(|path| lookup_path(doc.as_table(), path))
    };

    if json {
        // Go through TOML like `partial_config` does, so unset fields are
        // dropped instead of showing up as nulls.
        let json_doc: serde_json::Value = toml_edit::de::from_str(&doc.to_string())?;
        let arr: Vec<serde_json::Value> = selected
            .iter()
            .map(|(opt, name, path)| {
                let value = path
                    .as_ref()
                    .and_then(|path| {
                        path.iter().try_fold(&json_doc, |value, segment| {
                            key_spellings(segment)
                                .iter()
                                .find_map(|spelling| value.get(spelling))
                        })
                    })
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "key": name,
                    "description": opt.description,
                    "type": opt.value_type,
                    "default": opt.default,
                    "value": value,
                })
            })
            .collect();
        return Ok(serde_json::to_string_pretty(&arr)?);
    }

    let mut out = String::new();
    for (i, (opt, name, path)) in selected.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str("# ");
        out.push_str(opt.description);
        out.push('\n');
        out.push_str("# Type: ");
        out.push_str(opt.value_type);
        out.push('\n');
        out.push_str("# Default: ");
        out.push_str(opt.default);
        out.push('\n');

        match lookup(path).map(format_toml_value) {
            Some(value) => {
                out.push_str(name);
                out.push_str(" = ");
                out.push_str(&value);
                out.push('\n');
            }
            None => {
                out.push_str("# ");
                out.push_str(name);
                out.push_str(" = ");
                out.push_str(opt.default);
                out.push('\n');
            }
        }
    }
    // `config list` prints the output with a newline of its own.
    out.pop();
    Ok(out)
}

fn lookup_path<'a>(table: &'a toml_edit::Table, path: &[String]) -> Option<&'a toml_edit::Item> {
    let get = |table: &'a dyn toml_edit::TableLike, segment: &str| {
        key_spellings(segment)
            .iter()
            .find_map(|spelling| table.get(spelling))
    };
    let (first, rest) = path.split_first()?;
    let mut item = get(table, first)?;
    for part in rest {
        item = get(item.as_table_like()?, part)?;
    }
    Some(item)
}

fn format_toml_value(item: &toml_edit::Item) -> String {
    match item {
        toml_edit::Item::Value(v) => v.to_string().trim().to_string(),
        toml_edit::Item::Table(t) => table_to_inline(t).to_string().trim().to_string(),
        toml_edit::Item::ArrayOfTables(arr) => {
            let mut out = toml_edit::Array::new();
            for t in arr {
                out.push(table_to_inline(t));
            }
            out.to_string().trim().to_string()
        }
        toml_edit::Item::None => String::new(),
    }
}

fn table_to_inline(table: &toml_edit::Table) -> toml_edit::InlineTable {
    let mut inline = toml_edit::InlineTable::new();
    for (k, v) in table.iter() {
        if let Some(val) = item_to_value(v) {
            inline.insert(k, val);
        }
    }
    // Drop the decor copied from the source tables.
    inline.fmt();
    inline
}

fn item_to_value(item: &toml_edit::Item) -> Option<toml_edit::Value> {
    match item {
        toml_edit::Item::Value(v) => Some(v.clone()),
        toml_edit::Item::Table(t) => Some(toml_edit::Value::InlineTable(table_to_inline(t))),
        toml_edit::Item::ArrayOfTables(arr) => {
            let mut out = toml_edit::Array::new();
            for t in arr {
                out.push(table_to_inline(t));
            }
            Some(toml_edit::Value::Array(out))
        }
        toml_edit::Item::None => None,
    }
}

/// Extract the selected value, wrapped in its parent tables.
fn partial_config(config: &Config, key: &str) -> miette::Result<JsonValue> {
    let key_path = KeyPath::parse(key)?;
    if !is_known_key(config.get_keys(), &key_path) {
        return Err(miette::miette!(
            "unknown key: {}\nSupported keys:\n\t{}",
            console::style(key).red(),
            config.get_keys().join(",\n\t")
        ));
    }

    // TOML omits unset fields instead of serializing them as null.
    let mut value: JsonValue =
        toml_edit::de::from_str(&toml_edit::ser::to_string(config).into_diagnostic()?)
            .into_diagnostic()?;
    let consent_origin = key_path.consent_origin();
    let lookup_target = consent_origin
        .as_ref()
        .map(ChannelUrl::as_str)
        .unwrap_or_else(|| key_path.target());
    for segment in key_path
        .parent_keys
        .iter()
        .map(String::as_str)
        .chain(once(lookup_target))
    {
        let spelling = key_spellings(segment)
            .into_iter()
            .find(|spelling| value.get(spelling).is_some());
        match spelling.as_deref().and_then(|key| value.get_mut(key)) {
            Some(child) => value = child.take(),
            None => return Ok(JsonValue::Object(Default::default())),
        }
    }

    Ok(key_path
        .parent_keys
        .iter()
        .map(String::as_str)
        .chain(once(key_path.target()))
        .rev()
        .fold(value, |value, segment| {
            JsonValue::Object([(segment.to_string(), value)].into_iter().collect())
        }))
}

/// Match supported keys, with each `<...>` placeholder matching one segment.
fn is_known_key(known_keys: &[&str], key_path: &KeyPath) -> bool {
    known_keys.iter().any(|known| {
        let mut known_segments = known.split('.');
        let matches = key_path
            .parent_keys
            .iter()
            .map(String::as_str)
            .chain(once(key_path.target()))
            .all(|segment| {
                known_segments
                    .next()
                    .is_some_and(|known| known.starts_with('<') || known == segment)
            });
        matches && known_segments.next().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixi_config::DetectorDecision;

    struct TestContext {
        pub config_path: PathBuf,
        pub common_args: CommonArgs,
        pub _temp_dir: tempfile::TempDir,
    }

    impl TestContext {
        fn read_config(&self) -> String {
            let config_read_result = fs_err::read_to_string(&self.config_path);

            config_read_result.expect("Should be able to read the config file after update")
        }

        fn setup(config_content: Option<&str>) -> Self {
            let temp_dir = tempfile::tempdir().unwrap();
            let project_root = temp_dir.path();

            let config_path = project_root.join("config.toml");
            fs_err::write(&config_path, config_content.unwrap_or("")).unwrap();

            let common_args = CommonArgs {
                local: false,
                global: false,
                system: false,
                shared: false,
                path: Some(config_path.clone()),
                workspace_config: WorkspaceConfig {
                    manifest_path: Some(temp_dir.path().to_path_buf()),
                    ..Default::default()
                },
            };

            Self {
                _temp_dir: temp_dir,
                common_args,
                config_path,
            }
        }
    }

    async fn execute_subcommand(subcommand: Subcommand) {
        let args = Args { subcommand };
        let result = execute(args).await;

        result.expect("The subcommand execution failed");
    }

    #[tokio::test]
    async fn consent_revocation_removes_equivalent_origins() {
        let original = concat!(
            "[virtual-package-detectors.consent]\n",
            "\"https://prefix.dev/channel\" = \"allow\"\n",
            "\"https://prefix.dev/channel/\" = \"allow\"\n",
            "\"https://user:secret@prefix.dev/t/token/channel\" = \"allow\"\n",
            "\"https://prefix.dev/other\" = \"allow\"\n",
        );
        let origin = ChannelUrl::from(url::Url::parse("https://prefix.dev/channel").unwrap());
        for mode in [AlterMode::Set, AlterMode::Unset] {
            let context = TestContext::setup(Some(original));
            let expected = matches!(mode, AlterMode::Set).then_some(DetectorDecision::Deny);
            alter_config(
                &context.common_args,
                "virtual-package-detectors.consent.\"https://prefix.dev/channel\"",
                expected.map(|_| "deny".to_string()),
                mode,
            )
            .await
            .unwrap();
            let config = Config::from_path(&context.config_path).unwrap();
            assert_eq!(config.virtual_package_detectors.consent(&origin), expected);
            let other = ChannelUrl::from(url::Url::parse("https://prefix.dev/other").unwrap());
            assert_eq!(
                config.virtual_package_detectors.consent(&other),
                Some(DetectorDecision::Allow)
            );
            assert!(!context.read_config().contains("secret"));
        }
    }

    #[tokio::test]
    async fn exclude_newer_keys_are_edited_inside_the_value() {
        let context = TestContext::setup(Some("exclude-newer = \"7d\"\n"));
        let edit = |key: &'static str, value: Option<&'static str>| {
            let common_args = context.common_args.clone();
            async move {
                let mode = if value.is_some() {
                    AlterMode::Set
                } else {
                    AlterMode::Unset
                };
                alter_config(&common_args, key, value.map(str::to_string), mode).await
            }
        };

        // An exemption is added to a bare cutoff.
        edit("exclude-newer.exemptions.ruff", Some("*"))
            .await
            .unwrap();
        assert_eq!(
            context.read_config(),
            "exclude-newer = { cutoff = \"7d\", exemptions = { ruff = \"*\" } }\n"
        );

        // An exemption written in a different case replaces it, keeping
        // its name as written.
        edit("exclude-newer.exemptions.Ruff", Some("==1"))
            .await
            .unwrap();
        assert_eq!(
            context.read_config(),
            "exclude-newer = { cutoff = \"7d\", exemptions = { ruff = \"==1\" } }\n"
        );

        // The cutoff is kept when the last exemption is removed.
        edit("exclude-newer.cutoff", Some("14d")).await.unwrap();
        edit("exclude-newer.exemptions.ruff", None).await.unwrap();
        assert_eq!(context.read_config(), "exclude-newer = \"14d\"\n");

        // Invalid values are rejected and leave the file unchanged.
        edit("exclude-newer.cutoff", Some("yesterday"))
            .await
            .unwrap_err();
        edit("exclude-newer.exemptions.ruff.bogus", Some("*"))
            .await
            .unwrap_err();
        assert_eq!(context.read_config(), "exclude-newer = \"14d\"\n");

        // Unsetting an exemption that isn't there fails like any missing key.
        edit("exclude-newer.exemptions.numpy", None)
            .await
            .unwrap_err();
        assert_eq!(context.read_config(), "exclude-newer = \"14d\"\n");
    }

    #[tokio::test]
    async fn exclude_newer_edits_keep_comments_and_layout() {
        let original = concat!(
            "[exclude-newer]\n",
            "cutoff = \"7d\" # a week\n",
            "[exclude-newer.exemptions]\n",
            "# keep ruff current\n",
            "ruff = \"*\"\n",
        );
        let context = TestContext::setup(Some(original));
        alter_config(
            &context.common_args,
            "exclude-newer.exemptions.numpy",
            Some(">=2".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        assert_eq!(
            context.read_config(),
            format!("{original}numpy = \">=2\"\n")
        );
        alter_config(
            &context.common_args,
            "exclude-newer.exemptions.numpy",
            None,
            AlterMode::Unset,
        )
        .await
        .unwrap();
        assert_eq!(context.read_config(), original);

        // Without exemptions, the table is kept with its comments.
        alter_config(
            &context.common_args,
            "exclude-newer.exemptions.ruff",
            None,
            AlterMode::Unset,
        )
        .await
        .unwrap();
        assert_eq!(
            context.read_config(),
            "[exclude-newer]\ncutoff = \"7d\" # a week\n"
        );
    }

    #[tokio::test]
    async fn invalid_exclude_newer_exemption_is_unset_alone() {
        let context = TestContext::setup(Some(
            "exclude-newer = { cutoff = \"7d\", exemptions = { ruff = \"*\", bad = \"\" } }\n",
        ));
        alter_config(
            &context.common_args,
            "exclude-newer.exemptions.bad",
            None,
            AlterMode::Unset,
        )
        .await
        .unwrap();
        assert_eq!(
            context.read_config(),
            "exclude-newer = { cutoff = \"7d\", exemptions = { ruff = \"*\"} }\n"
        );
    }

    #[tokio::test]
    async fn authenticated_consent_keys_are_saved_without_credentials() {
        let context = TestContext::setup(None);
        alter_config(
            &context.common_args,
            "virtual-package-detectors.consent.\"https://user:secret@prefix.dev/t/token/channel\"",
            Some("deny".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        let config = Config::from_path(&context.config_path).unwrap();
        let origin = ChannelUrl::from(url::Url::parse("https://prefix.dev/channel").unwrap());
        assert_eq!(
            config.virtual_package_detectors.consent(&origin),
            Some(DetectorDecision::Deny)
        );
        assert!(!context.read_config().contains("secret"));
        assert!(!context.read_config().contains("/t/token/"));
    }

    #[tokio::test]
    async fn package_cache_edits_preserve_sibling_settings() {
        let mut context = TestContext::setup(Some("[package-cache]\nvalidation = \"full\"\n"));
        context.common_args.shared = true;
        alter_config(
            &context.common_args,
            "package-cache.layers",
            Some("[]".into()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        insta::assert_snapshot!(context.read_config(), @r#"
        [package-cache]
        validation = "full"
        layers = []
        "#);
        let original = context.read_config();
        assert!(
            alter_config(
                &context.common_args,
                "package-cache",
                Some(r#"{"layers":[{"path":"relative"}]}"#.into()),
                AlterMode::Set
            )
            .await
            .is_err()
        );
        assert_eq!(context.read_config(), original);
        alter_config(
            &context.common_args,
            "package-cache.layers",
            None,
            AlterMode::Unset,
        )
        .await
        .unwrap();
        insta::assert_snapshot!(context.read_config(), @r#"
        [package-cache]
        validation = "full"
        "#);
    }

    #[tokio::test]
    async fn shared_edits_ignore_foreign_value_types() {
        let mut context = TestContext::setup(Some(
            "shell = \"foreign-tool-setting\"\ntls-no-verify = false\n",
        ));
        context.common_args.shared = true;
        alter_config(
            &context.common_args,
            "tls-no-verify",
            Some("true".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        assert_eq!(
            Config::from_shared_path(&context.config_path)
                .unwrap()
                .tls_no_verify,
            Some(true)
        );
        alter_config(
            &context.common_args,
            "tls-no-verify",
            None,
            AlterMode::Unset,
        )
        .await
        .unwrap();
        let document = context.read_config().parse::<DocumentMut>().unwrap();
        assert_eq!(document["shell"].as_str(), Some("foreign-tool-setting"));
        assert!(document.get("tls-no-verify").is_none());
    }

    #[tokio::test]
    async fn channel_consent_round_trips_across_url_spellings() {
        let context = TestContext::setup(Some("default-channels = [\"conda-forge\"]\n"));
        let origin = ChannelUrl::from(url::Url::parse("https://prefix.dev/conda-forge").unwrap());
        let typed = "virtual-package-detectors.consent.\"https://prefix.dev/conda-forge/\"";
        alter_config(
            &context.common_args,
            typed,
            Some("allow".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        let config = Config::from_path(&context.config_path).unwrap();
        assert_eq!(
            config.virtual_package_detectors.consent(&origin),
            Some(DetectorDecision::Allow)
        );
        assert_eq!(
            partial_config(&config, typed).unwrap(),
            serde_json::json!({
                "virtual-package-detectors": {
                    "consent": {"https://prefix.dev/conda-forge/": "allow"}
                }
            })
        );
        alter_config(
            &context.common_args,
            "virtual-package-detectors.consent.\"https://prefix.dev/conda-forge\"",
            Some("deny".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        let config = Config::from_path(&context.config_path).unwrap();
        assert_eq!(
            config.virtual_package_detectors.consent(&origin),
            Some(DetectorDecision::Deny)
        );
        assert_eq!(config.virtual_package_detectors.consent.len(), 1);
        alter_config(&context.common_args, typed, None, AlterMode::Unset)
            .await
            .unwrap();
        let config = Config::from_path(&context.config_path).unwrap();
        assert_eq!(config.virtual_package_detectors.consent(&origin), None);
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
        );
    }

    #[tokio::test]
    async fn empty_detector_config_revokes_consent() {
        let origin = ChannelUrl::from(url::Url::parse("https://prefix.dev/conda-forge").unwrap());
        for key in [
            "virtual-package-detectors.consent",
            "virtual-package-detectors",
        ] {
            let context = TestContext::setup(Some(
                r#"default-channels = ["conda-forge"]
[virtual-package-detectors.consent]
"https://prefix.dev/conda-forge" = "allow"
"#,
            ));
            alter_config(
                &context.common_args,
                key,
                Some("{}".to_string()),
                AlterMode::Set,
            )
            .await
            .unwrap();
            let config = Config::from_path(&context.config_path).unwrap();
            assert_eq!(config.virtual_package_detectors.consent(&origin), None);
            assert_eq!(
                config.default_channels,
                vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
            );
        }
    }

    #[tokio::test]
    async fn repository_consent_edits_follow_the_destination() {
        for (local_scope, explicit_path) in [(true, false), (false, false), (false, true)] {
            local_consent_edits_preserve_unselected_channels(local_scope, explicit_path).await;
        }
    }

    async fn local_consent_edits_preserve_unselected_channels(
        local_scope: bool,
        explicit_path: bool,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let repository = directory.path().join("repository");
        let config_home = directory.path().join("user-config");
        fs_err::create_dir_all(&repository).unwrap();
        fs_err::write(
            repository.join("pixi.toml"),
            "[workspace]\nname = \"consent-test\"\nchannels = []\n",
        )
        .unwrap();
        let args = CommonArgs {
            local: local_scope,
            global: false,
            system: false,
            shared: false,
            path: explicit_path
                .then(|| repository.join(consts::PIXI_DIR).join(consts::CONFIG_FILE)),
            workspace_config: WorkspaceConfig {
                manifest_path: Some(repository.join("pixi.toml")),
                ..Default::default()
            },
        };
        let first = ChannelUrl::from(url::Url::parse("https://prefix.dev/first").unwrap());
        let second = ChannelUrl::from(url::Url::parse("https://prefix.dev/second").unwrap());
        let local = repository.join(consts::PIXI_DIR).join(consts::CONFIG_FILE);
        temp_env::async_with_vars(
            [
                ("XDG_CONFIG_HOME", Some(config_home.as_os_str())),
                ("APPDATA", Some(config_home.as_os_str())),
            ],
            async {
                pixi_config::write_detector_decision(&local, &first, DetectorDecision::Allow)
                    .unwrap();
                pixi_config::write_detector_decision(&local, &second, DetectorDecision::Allow)
                    .unwrap();
                alter_config(
                    &args,
                    "virtual-package-detectors.timeout-seconds",
                    Some("10".to_string()),
                    AlterMode::Set,
                )
                .await
                .unwrap();
                let source = GlobalConfigSource::None;
                let config = Config::load_with(&repository, &source);
                assert_eq!(
                    config.virtual_package_detectors.consent(&first),
                    Some(DetectorDecision::Allow)
                );
                assert_eq!(
                    config.virtual_package_detectors.consent(&second),
                    Some(DetectorDecision::Allow)
                );
                let key = "virtual-package-detectors.consent.\"https://prefix.dev/first/\"";
                alter_config(&args, key, Some("deny".to_string()), AlterMode::Set)
                    .await
                    .unwrap();
                let config = Config::load_with(&repository, &source);
                assert_eq!(
                    config.virtual_package_detectors.consent(&first),
                    Some(DetectorDecision::Deny)
                );
                assert_eq!(
                    config.virtual_package_detectors.consent(&second),
                    Some(DetectorDecision::Allow)
                );
                alter_config(&args, key, None, AlterMode::Unset)
                    .await
                    .unwrap();
                assert_eq!(
                    Config::load_with(&repository, &source)
                        .virtual_package_detectors
                        .consent(&first),
                    None
                );
                pixi_config::write_detector_decision(&local, &first, DetectorDecision::Allow)
                    .unwrap();
                assert_eq!(
                    Config::load_with(&repository, &source)
                        .virtual_package_detectors
                        .consent(&first),
                    Some(DetectorDecision::Allow)
                );
                alter_config(
                    &args,
                    "virtual-package-detectors.consent",
                    Some(r#"{"https://prefix.dev/second/": "allow"}"#.to_string()),
                    AlterMode::Set,
                )
                .await
                .unwrap();
                let config = Config::load_with(&repository, &source);
                assert_eq!(config.virtual_package_detectors.consent(&first), None);
                assert_eq!(
                    config.virtual_package_detectors.consent(&second),
                    Some(DetectorDecision::Allow)
                );
                alter_config(
                    &args,
                    "virtual-package-detectors",
                    Some(r#"{"timeout-seconds": 20}"#.to_string()),
                    AlterMode::Set,
                )
                .await
                .unwrap();
                assert_eq!(
                    Config::load_with(&repository, &source)
                        .virtual_package_detectors
                        .consent(&second),
                    None
                );
            },
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repository_consent_edits_cannot_modify_linked_external_configs() {
        for link_kind in ["directory", "file", "hardlink"] {
            for (local_scope, explicit_path) in [(true, false), (false, false), (false, true)] {
                let directory = tempfile::tempdir().unwrap();
                let repository = directory.path().join("repository");
                let external = directory.path().join("external");
                let config_home = directory.path().join("user-config");
                fs_err::create_dir_all(&repository).unwrap();
                fs_err::create_dir_all(&external).unwrap();
                fs_err::write(
                    repository.join("pixi.toml"),
                    "[workspace]\nname = \"consent-test\"\nchannels = []\n",
                )
                .unwrap();
                let target = external.join(consts::CONFIG_FILE);
                let original = "offline = true\n";
                fs_err::write(&target, original).unwrap();
                let local_directory = repository.join(consts::PIXI_DIR);
                let local = local_directory.join(consts::CONFIG_FILE);
                if link_kind == "directory" {
                    std::os::unix::fs::symlink(&external, &local_directory).unwrap();
                } else {
                    fs_err::create_dir(&local_directory).unwrap();
                    if link_kind == "file" {
                        std::os::unix::fs::symlink(&target, &local).unwrap();
                    } else {
                        fs_err::hard_link(&target, &local).unwrap();
                    }
                }
                let args = CommonArgs {
                    local: local_scope,
                    global: false,
                    system: false,
                    shared: false,
                    path: explicit_path.then_some(local),
                    workspace_config: WorkspaceConfig {
                        manifest_path: Some(repository.join("pixi.toml")),
                        ..Default::default()
                    },
                };
                temp_env::async_with_vars(
                    [
                        ("XDG_CONFIG_HOME", Some(config_home.as_os_str())),
                        ("APPDATA", Some(config_home.as_os_str())),
                    ],
                    async {
                        assert!(
                            alter_config(
                                &args,
                                "virtual-package-detectors.consent.\"https://prefix.dev/first\"",
                                Some("allow".to_string()),
                                AlterMode::Set,
                            )
                            .await
                            .is_err(),
                            "{link_kind}, local={local_scope}, explicit={explicit_path}"
                        );
                        assert_eq!(fs_err::read_to_string(&target).unwrap(), original);
                    },
                )
                .await;
            }
        }
    }

    #[tokio::test]
    async fn test_determine_config_write_path() {
        let test_context = TestContext::setup(None);
        let mut config_path = test_context.config_path.clone();

        let mut config_write_path = determine_config_write_path(&test_context.common_args)
            .await
            .expect("Determine config write path should have succeeded");

        if cfg!(target_os = "macos") {
            config_path = config_path
                .canonicalize()
                .expect("Failed to canonicalize temp directory path");

            config_write_path = config_write_path
                .canonicalize()
                .expect("Failed to canonicalize temp directory path");
        }

        assert_eq!(config_write_path, config_path);
    }

    fn shared_args() -> CommonArgs {
        CommonArgs {
            local: false,
            global: false,
            system: false,
            shared: true,
            path: None,
            workspace_config: WorkspaceConfig::default(),
        }
    }

    /// `--shared` writes the user-level rattler file and only accepts keys
    /// every rattler-based tool understands.
    #[tokio::test]
    async fn shared_writes_the_rattler_file_and_refuses_pixi_keys() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_home = temp_dir.path().join("config-home");
        let rattler_home = config_home.join("rattler");
        fs_err::create_dir_all(&rattler_home).unwrap();
        fs_err::write(rattler_home.join("config.toml"), "").unwrap();
        temp_env::async_with_vars(
            [
                ("XDG_CONFIG_HOME", Some(config_home.to_str().unwrap())),
                ("RATTLER_HOME", Some(rattler_home.to_str().unwrap())),
            ],
            async {
                let args = shared_args();
                let path = determine_config_write_path(&args).await.unwrap();
                assert_eq!(path, rattler_home.join("config.toml"));

                alter_config(
                    &args,
                    "virtual-package-detectors.consent.\"https://conda.anaconda.org/conda-forge\"",
                    Some("allow".to_string()),
                    AlterMode::Set,
                )
                .await
                .unwrap();
                let origin = ChannelUrl::from(
                    url::Url::parse("https://conda.anaconda.org/conda-forge").unwrap(),
                );
                assert_eq!(
                    Config::from_shared_path(&path)
                        .unwrap()
                        .virtual_package_detectors
                        .consent(&origin),
                    Some(DetectorDecision::Allow)
                );

                assert!(
                    alter_config(
                        &args,
                        "shell.change-ps1",
                        Some("false".to_string()),
                        AlterMode::Set,
                    )
                    .await
                    .is_err()
                );
                assert_eq!(
                    Config::from_shared_path(&path)
                        .unwrap()
                        .virtual_package_detectors
                        .consent(&origin),
                    Some(DetectorDecision::Allow)
                );

                alter_config(
                    &args,
                    "virtual-package-detectors.consent.\"https://conda.anaconda.org/conda-forge\"",
                    None,
                    AlterMode::Unset,
                )
                .await
                .unwrap();
                assert_eq!(
                    Config::from_shared_path(&path)
                        .unwrap()
                        .virtual_package_detectors
                        .consent(&origin),
                    None
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn shared_rejects_writes_to_existing_foreign_tables() {
        let original = "# keep this comment\n[shell]\nchange-ps1 = false\n";
        for (key, value) in [
            ("shell.force-activate", "true"),
            ("shell.change-ps1", "true"),
            (r#""shell"."force-activate""#, "true"),
            ("shell", r#"{"force-activate": true}"#),
            (r#""shell""#, r#"{"force-activate": true}"#),
        ] {
            let mut context = TestContext::setup(Some(original));
            context.common_args.shared = true;
            let result = alter_config(
                &context.common_args,
                key,
                Some(value.to_string()),
                AlterMode::Set,
            )
            .await;
            assert!(result.is_err(), "{key}");
            assert_eq!(context.read_config(), original, "{key}");
        }
    }

    #[tokio::test]
    async fn shared_writes_preserve_unrelated_foreign_keys() {
        let original = concat!(
            "\"tls-no-verify.extra\" = false\n",
            "\"repodata-config.disable-zstd\" = false\n",
            "# keep this comment\n[shell]\nchange-ps1 = false\nforeign-option = \"keep\"\n",
            "\n[repodata-config]\nforeign-option = \"also keep\"\n",
        );
        let mut context = TestContext::setup(Some(original));
        context.common_args.shared = true;
        alter_config(
            &context.common_args,
            "tls-no-verify",
            Some("true".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        let contents = context.read_config();
        assert!(contents.contains("# keep this comment"));
        let document = contents.parse::<DocumentMut>().unwrap();
        assert_eq!(document["shell"]["change-ps1"].as_bool(), Some(false));
        assert_eq!(document["shell"]["foreign-option"].as_str(), Some("keep"));
        assert_eq!(
            Config::from_shared_path(&context.config_path)
                .unwrap()
                .tls_no_verify,
            Some(true)
        );
        alter_config(
            &context.common_args,
            "repodata-config.disable-zstd",
            Some("true".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        let document = context.read_config().parse::<DocumentMut>().unwrap();
        assert_eq!(document["tls-no-verify.extra"].as_bool(), Some(false));
        assert_eq!(
            document["repodata-config.disable-zstd"].as_bool(),
            Some(false)
        );
        assert_eq!(
            document["repodata-config"]["foreign-option"].as_str(),
            Some("also keep")
        );
        assert_eq!(
            document["repodata-config"]["disable-zstd"].as_bool(),
            Some(true)
        );

        alter_config(
            &context.common_args,
            r#""shell"."change-ps1""#,
            None,
            AlterMode::Unset,
        )
        .await
        .unwrap();
        let contents = context.read_config();
        let document = contents.parse::<DocumentMut>().unwrap();
        assert!(document["shell"].get("change-ps1").is_none());
        assert_eq!(document["shell"]["foreign-option"].as_str(), Some("keep"));
        assert_eq!(document["tls-no-verify"].as_bool(), Some(true));

        alter_config(&context.common_args, "shell", None, AlterMode::Set)
            .await
            .unwrap();
        let document = context.read_config().parse::<DocumentMut>().unwrap();
        assert!(document.get("shell").is_none());
        assert_eq!(document["tls-no-verify"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn shared_leaf_writes_keep_required_siblings() {
        let mut context = TestContext::setup(Some(
            "[s3-options.bucket]\nendpoint-url = \"https://old.example.com\"\nregion = \"eu-west-1\"\n",
        ));
        context.common_args.shared = true;
        alter_config(
            &context.common_args,
            "s3-options.bucket.endpoint-url",
            Some("https://new.example.com".to_string()),
            AlterMode::Set,
        )
        .await
        .unwrap();
        let config = Config::from_shared_path(&context.config_path).unwrap();
        let bucket = &config.s3_options.0["bucket"];
        assert_eq!(bucket.endpoint_url.as_str(), "https://new.example.com/");
        assert_eq!(bucket.region, "eu-west-1");
    }

    #[tokio::test]
    async fn set_creates_missing_pixi_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_root = temp_dir.path();

        fs_err::write(
            project_root.join("pixi.toml"),
            r#"[workspace]
            name = "test-workspace"
            channels = []"#,
        )
        .unwrap();

        let common_args = CommonArgs {
            local: false,
            global: false,
            system: false,
            shared: false,
            path: None,
            workspace_config: WorkspaceConfig {
                manifest_path: Some(temp_dir.path().to_path_buf()),
                ..Default::default()
            },
        };

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "pinning-strategy".to_owned(),
            value: Some("semver".to_owned()),
            common: common_args,
        }))
        .await;

        // Assert that the file AND the directory now exist
        let config_path = project_root.join(".pixi/config.toml");
        assert!(config_path.exists(), "Config file should have been created");
        assert!(
            config_path.parent().unwrap().exists(),
            "Parent directory should have been created"
        );
    }

    #[tokio::test]
    async fn list_empty_config() {
        let test_context = TestContext::setup(None);

        execute_subcommand(Subcommand::List(ListArgs {
            key: None,
            json: false,
            describe: false,
            common: test_context.common_args,
            config_source: pixi_config::ConfigSourceCli::default(),
        }))
        .await;
    }

    #[tokio::test]
    async fn set_valid_key() {
        let test_context = TestContext::setup(None);

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "pinning-strategy".to_owned(),
            value: Some("semver".to_owned()),
            common: test_context.common_args,
        }))
        .await;
    }

    #[tokio::test]
    async fn set_preserves_comments() {
        let test_context = TestContext::setup(Some(
            "# some comment which should be kept\nallow-symbolic-links = true",
        ));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "tls-no-verify".to_owned(),
            value: Some("false".to_owned()),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @"
        # some comment which should be kept
        allow-symbolic-links = true
        tls-no-verify = false
        "
        );
    }

    #[tokio::test]
    async fn set_non_existent_key_to_none() {
        let test_context = TestContext::setup(Some("allow-symbolic-links = true"));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "tls-no-verify".to_owned(),
            value: None,
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @"allow-symbolic-links = true"
        );
    }

    #[tokio::test]
    async fn set_existing_key_to_none_removes_key() {
        let test_context = TestContext::setup(Some("allow-symbolic-links = true"));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "allow-symbolic-links".to_owned(),
            value: None,
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @""
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn set_table_creation() {
        let test_context = TestContext::setup(Some("allow-symbolic-links = true"));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "cache.root".to_owned(),
            value: Some("/tmp/pixi-cache".to_owned()),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        allow-symbolic-links = true

        [cache]
        root = "/tmp/pixi-cache"
        "#
        );
    }

    #[tokio::test]
    async fn unset_dotted_key() {
        let test_context = TestContext::setup(Some(
            r#"[repodata-config."https://prefix.dev"]
disable-sharded = false"#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "repodata-config.\"https://prefix.dev\".disable-sharded".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @""
        );
    }

    #[tokio::test]
    async fn unset_missing_key() {
        let test_context = TestContext::setup(None);

        let args = Args {
            subcommand: Subcommand::Unset(UnsetArgs {
                key: "pinning-strategy".to_owned(),
                common: test_context.common_args,
            }),
        };
        let result = execute(args).await;

        let err = result.unwrap_err();
        assert!(err.to_string().contains("not found in configuration file"));
    }

    #[tokio::test]
    async fn unset_on_existing_stale_key() {
        let test_context = TestContext::setup(Some(
            r#"[shell]
stale-key = "some_value"
not-stale-key = "another_value"
            "#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "shell.stale-key".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        [shell]
        not-stale-key = "another_value"
        "#,
        );
    }

    #[tokio::test]
    async fn unset_on_stale_key_removes_empty_parent_table() {
        let test_context = TestContext::setup(Some(
            r#"[shell]
            stale-key = "some_value"
            "#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "shell.stale-key".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @""
        );
    }

    #[tokio::test]
    async fn unset_key_with_sibling_kept() {
        let test_context = TestContext::setup(Some(
            r#"[repodata-config."https://backup.example.com"]
disable-zstd = true

[repodata-config."https://primary.example.com"]
disable-sharded = false
"#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: r#"repodata-config."https://backup.example.com".disable-zstd"#.to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"

        [repodata-config."https://primary.example.com"]
        disable-sharded = false
        "#
        );
    }

    #[tokio::test]
    async fn unset_key_removes_nested_empty_parent_table() {
        let test_context = TestContext::setup(Some(
            r#"[pypi-options]
index-url = "https://pypi.org/simple"
"#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "pypi-options.index-url".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @""
        );
    }

    #[tokio::test]
    async fn unset_config_key_keeps_its_comment() {
        let test_context = TestContext::setup(Some(
            r#"# some comment that is being kept from the deleted key
allow-symbolic-links = true
stale-key = "some-value"
stale-key2 = "some-other-value"
        "#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "allow-symbolic-links".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        # some comment that is being kept from the deleted key
        stale-key = "some-value"
        stale-key2 = "some-other-value"
        "#
        );
    }

    #[tokio::test]
    async fn append_single_line() {
        let test_context = TestContext::setup(Some(
            r#"allow-symbolic-links = true
default-channels = ["conda-forge"]
"#,
        ));

        execute_subcommand(Subcommand::Append(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        allow-symbolic-links = true
        default-channels = ["conda-forge", "new-channel"]
        "#
        );
    }

    #[tokio::test]
    async fn append_extra_index_url_replaces_same_url() {
        let test_context = TestContext::setup(Some(
            r#"[pypi-config]
extra-index-urls = [
    "https://a.com/simple",
    { url = "https://b.com/simple", exclude-newer = "7d" },
]
"#,
        ));

        execute_subcommand(Subcommand::Append(PendArgs {
            key: "pypi-config.extra-index-urls".to_owned(),
            value: "https://b.com/simple".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        [pypi-config]
        extra-index-urls = [
            "https://a.com/simple",
            "https://b.com/simple",
        ]
        "#
        );
    }

    #[tokio::test]
    async fn prepend_extra_index_url_already_listed_is_unchanged() {
        let config = r#"[pypi-config]
extra-index-urls = ["https://a.com/simple", "https://b.com/simple"]
"#;
        let test_context = TestContext::setup(Some(config));

        execute_subcommand(Subcommand::Prepend(PendArgs {
            key: "pypi-config.extra-index-urls".to_owned(),
            value: "https://b.com/simple".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        assert_eq!(test_context.read_config(), config);
    }

    #[tokio::test]
    async fn append_multi_line() {
        let test_context = TestContext::setup(Some(
            r#"allow-symbolic-links = true
default-channels = [
    "conda-forge",
]
        "#,
        ));

        execute_subcommand(Subcommand::Append(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        allow-symbolic-links = true
        default-channels = [
            "conda-forge",
            "new-channel",
        ]
        "#
        );
    }

    #[tokio::test]
    async fn append_from_scratch() {
        let test_context = TestContext::setup(None);

        execute_subcommand(Subcommand::Append(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"default-channels = ["new-channel"]"#
        );
    }

    #[tokio::test]
    async fn prepend_single_line() {
        let test_context = TestContext::setup(Some(
            r#"allow-symbolic-links = true
default-channels = ["conda-forge"]
"#,
        ));

        execute_subcommand(Subcommand::Prepend(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        allow-symbolic-links = true
        default-channels = ["new-channel", "conda-forge"]
        "#
        );
    }

    #[tokio::test]
    async fn prepend_multi_line() {
        let test_context = TestContext::setup(Some(
            r#"allow-symbolic-links = true
default-channels = [
    "conda-forge",
]
        "#,
        ));

        execute_subcommand(Subcommand::Prepend(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"
        allow-symbolic-links = true
        default-channels = [
            "new-channel",
            "conda-forge",
        ]
        "#
        );
    }

    #[tokio::test]
    async fn prepend_from_scratch() {
        let test_context = TestContext::setup(None);

        execute_subcommand(Subcommand::Prepend(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"default-channels = ["new-channel"]"#
        );
    }

    #[tokio::test]
    async fn set_kebab_case_overwrites_legacy_snake_case_key() {
        let test_context =
            TestContext::setup(Some("other = 1\n# keep this comment\ntls_no_verify = true"));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "tls-no-verify".to_owned(),
            value: Some("false".to_owned()),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @"
        other = 1
        # keep this comment
        tls-no-verify = false
        "
        );

        // Verify subsequent modifications on the newly canonicalized key work cleanly
        execute_subcommand(Subcommand::Set(SetArgs {
            key: "tls-no-verify".to_owned(),
            value: Some("true".to_owned()),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @"
        other = 1
        # keep this comment
        tls-no-verify = true
        "
        );
    }

    #[tokio::test]
    async fn set_nested_key_reuses_snake_case_parent_table() {
        let test_context = TestContext::setup(Some(
            r#"
[repodata_config]
disable-sharded = true
"#,
        ));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "repodata-config.disable-sharded".to_owned(),
            common: test_context.common_args.clone(),
            value: Some("false".to_owned()),
        }))
        .await;

        insta::assert_snapshot!(
                    test_context.read_config(),
                    @"

        [repodata_config]
        disable-sharded = false
        ",
        );
    }

    #[tokio::test]
    async fn set_nested_key_overwrites_legacy_snake_case_child() {
        let test_context = TestContext::setup(Some(
            r#"
[repodata-config]
disable_bzip2 = true
"#,
        ));

        execute_subcommand(Subcommand::Set(SetArgs {
            key: "repodata-config.disable-bzip2".to_owned(),
            common: test_context.common_args.clone(),
            value: Some("false".to_owned()),
        }))
        .await;

        insta::assert_snapshot!(
                    test_context.read_config(),
                    @"

        [repodata-config]
        disable-bzip2 = false
        ",
        );
    }

    #[tokio::test]
    async fn append_preserves_snake_case_key() {
        let test_context = TestContext::setup(Some(
            r#"
default_channels = ["conda-forge"]
"#,
        ));

        execute_subcommand(Subcommand::Append(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"

        default_channels = ["conda-forge", "new-channel"]
        "#,
        );
    }

    #[tokio::test]
    async fn prepend_preserves_snake_case_key() {
        let test_context = TestContext::setup(Some(
            r#"
default_channels = ["conda-forge"]
"#,
        ));

        execute_subcommand(Subcommand::Prepend(PendArgs {
            key: "default-channels".to_owned(),
            value: "new-channel".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
            test_context.read_config(),
            @r#"

        default_channels = ["new-channel", "conda-forge"]
        "#,
        );
    }

    #[tokio::test]
    async fn unset_snake_case_target_key() {
        let test_context = TestContext::setup(Some(
            r#"
tls_no_verify = true
"#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "tls-no-verify".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
                    test_context.read_config(),
                    @"",
        );
    }

    #[tokio::test]
    async fn unset_nested_snake_case_child_key() {
        let test_context = TestContext::setup(Some(
            r#"
[repodata_config]
disable_sharded = true
disable-shared = true
"#,
        ));

        execute_subcommand(Subcommand::Unset(UnsetArgs {
            key: "repodata-config.disable-sharded".to_owned(),
            common: test_context.common_args.clone(),
        }))
        .await;

        insta::assert_snapshot!(
                    test_context.read_config(),
                    @ "

        [repodata_config]
        disable-shared = true
        ",
        );
    }

    #[tokio::test]
    async fn unset_invalidating_config_fails() {
        let test_context = TestContext::setup(Some(
            r#"
[s3-options.bucket]
endpoint-url = "https://my-s3-compatible-host.com"
addressing-style = "path"
region = "us-east-1"
"#,
        ));

        let args = Args {
            subcommand: Subcommand::Unset(UnsetArgs {
                key: "s3-options.bucket.region".to_owned(),
                common: test_context.common_args.clone(),
            }),
        };

        let result = execute(args).await;
        let err = result
            .expect_err("expected unset on required field to return an error, but it succeeded ");
        assert!(
            err.to_string()
                .contains("would leave the config file invalid")
                || err.to_string().contains("missing field `region`")
        );
    }

    #[test]
    fn list_selected_values_serialize_as_toml_and_json() {
        let (config, _) = Config::from_toml(
            "default-channels = [\"conda-forge\"]\n[shell]\nchange-ps1 = false\nforce-activate = true\n",
            None,
        )
        .unwrap();
        for (key, expected) in [
            (
                "default-channels",
                serde_json::json!({"default-channels": ["conda-forge"]}),
            ),
            (
                "shell.change-ps1",
                serde_json::json!({"shell": {"change-ps1": false}}),
            ),
            (
                "shell",
                serde_json::json!({"shell": {"change-ps1": false, "force-activate": true}}),
            ),
        ] {
            let partial = partial_config(&config, key).unwrap();
            let toml = toml_edit::ser::to_string_pretty(&partial).unwrap();
            let json = serde_json::to_string_pretty(&partial).unwrap();
            assert_eq!(
                toml_edit::de::from_str::<JsonValue>(&toml).unwrap(),
                expected,
                "{key}"
            );
            assert_eq!(
                serde_json::from_str::<JsonValue>(&json).unwrap(),
                expected,
                "{key}"
            );
        }
    }

    #[test]
    fn test_partial_config_nested_keys() {
        let (config, _) = Config::from_toml(
            r#"
default-channels = ["conda-forge"]

[pypi-config]
index-url = "https://pypi.example.com/simple"
extra-index-urls = ["https://extra.example.com/simple"]

[s3-options."my.bucket"]
endpoint-url = "https://s3.example.com"
region = "eu-west-1"
addressing-style = "path"

[virtual-package-detectors]
timeout-seconds = 7
"#,
            None,
        )
        .unwrap();
        assert_eq!(
            partial_config(&config, "pypi-config.index-url").unwrap(),
            serde_json::json!({
                "pypi-config": {"index-url": "https://pypi.example.com/simple"}
            })
        );
        assert_eq!(
            partial_config(&config, r#"s3-options."my.bucket".region"#).unwrap(),
            serde_json::json!({"s3-options": {"my.bucket": {"region": "eu-west-1"}}})
        );
        assert_eq!(
            partial_config(&config, "virtual-package-detectors.timeout-seconds").unwrap(),
            serde_json::json!({"virtual-package-detectors": {"timeout-seconds": 7}})
        );
    }

    #[test]
    fn test_partial_config_unset_and_unknown_keys() {
        let (config, _) = Config::from_toml("default-channels = [\"conda-forge\"]", None).unwrap();
        assert_eq!(
            partial_config(&config, "s3-options.missing.region").unwrap(),
            serde_json::json!({})
        );
        let unset = partial_config(&config, "detached-environments").unwrap();
        assert_eq!(
            toml_edit::de::from_str::<JsonValue>(
                &toml_edit::ser::to_string_pretty(&unset).unwrap()
            )
            .unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::from_str::<JsonValue>(&serde_json::to_string_pretty(&unset).unwrap())
                .unwrap(),
            serde_json::json!({})
        );
        for key in [
            "not-a-key",
            "offline.nested",
            "s3-options.missing.not-a-field",
        ] {
            assert!(partial_config(&config, key).is_err(), "{key}");
        }
    }
}
