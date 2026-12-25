use std::{
    collections::{BTreeSet as Set, HashMap, HashSet},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    sync::{LazyLock, Mutex, OnceLock},
};

use clap::{ArgAction, Parser};
use itertools::Itertools;
use pixi_consts::consts;
use rattler_conda_types::{
    ChannelConfig, ChannelUrl, NamedChannelOrUrl, Subdir, Version, VersionBumpType, VersionSpec,
    version_spec::{EqualityOperator, LogicalOperator, RangeOperator},
};
use rattler_config::config::{CommonConfig, ConfigBase, exclude_newer::ExcludeNewerCutoff};
pub use rattler_config::locations::{
    ConfigLayer, ConfigLocation, ConfigPath, SystemConfigError, SystemConfigPath,
    shared_system_config_path, shared_user_config_paths,
};

mod detector_decisions;
pub use detector_decisions::{
    DetectorConfigError, consent_origin, repository_detector_config_path, write_detector_decision,
    write_repository_detector_decision,
};
use rattler_networking::s3_middleware;
use rattler_repodata_gateway::{
    Gateway, GatewayBuilder, SourceConfig,
    fetch::{CacheAction, CacheFreshness},
};
use reqwest::{NoProxy, Proxy};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use url::Url;

const EXPERIMENTAL: &str = "experimental";
const VIRTUAL_PACKAGE_DETECTORS: &str = "virtual-package-detectors";

/// User-facing metadata for a single configuration key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigOptionDescription {
    pub key: &'static str,
    pub description: &'static str,
    pub value_type: &'static str,
    pub default: &'static str,
}

/// One entry per key in [`Config::get_keys`]. The `describe_keys_matches_get_keys`
/// test fails when a key is added there without a description here.
static CONFIG_OPTION_DESCRIPTIONS: &[ConfigOptionDescription] = &[
    ConfigOptionDescription {
        key: "authentication-override-file",
        description: "Path to the file containing the authentication token.",
        value_type: "path",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "build",
        description: "Build settings for `rattler-build`, which reads them from the shared `rattler` configuration. Pixi itself does not use them. See `build.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "build.package-format",
        description: "Package format and compression level `rattler-build` writes, e.g. `\"conda:max\"`. Pixi itself does not use it; `pixi publish` takes `--package-format` instead.",
        value_type: "`conda` or `tar-bz2`, optionally followed by `:` and a compression level",
        default: "\"conda\"",
    },
    ConfigOptionDescription {
        key: "cache",
        description: "Per-cache-directory overrides. See `cache.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "cache.build-tool-environments",
        description: "Cache directory for build-tool environments. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.conda-packages",
        description: "Cache directory for the conda package store (`pkgs`). Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.detached-environments",
        description: "Root directory for detached environments. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.exec-environments",
        description: "Cache directory for environments created by `pixi exec`. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.netfs-redirect",
        description: "How node-local caches are redirected when the resolved cache root sits on a network filesystem.",
        value_type: "one of `auto`, `always`, `never`",
        default: "\"auto\"",
    },
    ConfigOptionDescription {
        key: "cache.pypi-mapping",
        description: "Cache directory for the conda → PyPI name-mapping. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.pypi-wheels",
        description: "Cache directory for the uv wheel cache. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.repodata",
        description: "Cache directory for repodata. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "cache.root",
        description: "Root directory used to derive every per-kind cache subdirectory. Overrides the `PIXI_CACHE_DIR` / `RATTLER_CACHE_DIR` / XDG lookup.",
        value_type: "path",
        default: "(system default)",
    },
    ConfigOptionDescription {
        key: "cache.virtual-package-detectors",
        description: "Cache directory for virtual package detector environments and their cached reports. Inherits from `cache.root` when unset.",
        value_type: "path",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "concurrency",
        description: "Concurrency limits. See `concurrency.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(defaults)",
    },
    ConfigOptionDescription {
        key: "concurrency.downloads",
        description: "Maximum number of concurrent downloads.",
        value_type: "integer",
        default: "50",
    },
    ConfigOptionDescription {
        key: "concurrency.solves",
        description: "Maximum number of concurrent solves.",
        value_type: "integer",
        default: "(available parallelism)",
    },
    ConfigOptionDescription {
        key: "default-channels",
        description: "Fallback channels for commands that don't take channels from a workspace, such as `pixi init`, `pixi exec`, `pixi global install` and `pixi search` outside a workspace.",
        value_type: "array of channel names or URLs",
        default: "[\"conda-forge\"]",
    },
    ConfigOptionDescription {
        key: "detached-environments",
        description: "Where to store environments. `true` keeps them in the cache directory, `false` keeps them in `.pixi/`, or set an absolute path.",
        value_type: "bool or absolute path",
        default: "false",
    },
    ConfigOptionDescription {
        key: "exclude-newer",
        description: "The `exclude-newer` that `pixi init` and `pixi global` write into new manifests and that `pixi exec` solves with. It never applies to an existing workspace. A cutoff, or a table with `cutoff` and `exemptions`.",
        value_type: "cutoff or table",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "exclude-newer.cutoff",
        description: "Packages uploaded after this cutoff are excluded.",
        value_type: "duration (e.g. `\"7d\"`), date or RFC 3339 timestamp",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "exclude-newer.exemptions",
        description: "Packages whose releases are not excluded by the cutoff, keyed by package name.",
        value_type: "map of package name → version spec or table",
        default: "{}",
    },
    ConfigOptionDescription {
        key: "exclude-newer.exemptions.<package>",
        description: "The releases of `<package>` that are exempt from the cutoff: a version spec such as `\"*\"`, or a table of match spec fields.",
        value_type: "version spec or table",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "exclude-newer.exemptions.<package>.<field>",
        description: "A match spec field that selects the exempt releases of `<package>`, e.g. `version`, or a `cutoff` of its own.",
        value_type: "string",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "experimental",
        description: "Opt-in experimental features. See `experimental.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "experimental.conda-script",
        description: "Allow running `conda-script` files without passing `--experimental` on every invocation. The format follows a draft proposal and may still change.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "experimental.use-environment-activation-cache",
        description: "Cache activated environment variables between commands.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "index-config",
        description: "Options for the channels `pixi publish` indexes, with per-channel overrides keyed by channel URL or path. See `index-config.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "index-config.base-url",
        description: "`info.base_url` value written to generated repodata.",
        value_type: "string",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "index-config.write-shards",
        description: "Whether to write `repodata_shards.msgpack.zst` and shard files when indexing a channel.",
        value_type: "bool",
        default: "true",
    },
    ConfigOptionDescription {
        key: "index-config.write-zst",
        description: "Whether to write `repodata.json.zst` when indexing a channel.",
        value_type: "bool",
        default: "true",
    },
    ConfigOptionDescription {
        key: "mirrors",
        description: "Mirror redirects, mapping a channel URL to a list of mirror URLs.",
        value_type: "map of URL → array of URLs",
        default: "{}",
    },
    ConfigOptionDescription {
        key: "offline",
        description: "Don't access the network and only use locally cached data. Operations that need data that is not cached will fail.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "package-cache",
        description: "Conda package cache layers and validation. Accepts a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "package-cache.layers",
        description: "Ordered cache layers checked before Pixi's own package cache. An empty list clears inherited layers.",
        value_type: "array of tables",
        default: "(inherited)",
    },
    ConfigOptionDescription {
        key: "package-cache.validation",
        description: "How to validate cached packages unless a layer overrides this setting.",
        value_type: "one of `skip`, `fast`, `full`",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "pinning-strategy",
        description: "Version pinning strategy used by `pixi add`.",
        value_type: "one of `semver`, `no-pin`, `exact-version`, `latest-up`, `major`, `minor`",
        default: "\"semver\"",
    },
    ConfigOptionDescription {
        key: "proxy-config",
        description: "HTTP/HTTPS proxy configuration. See `proxy-config.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "proxy-config.http",
        description: "Proxy URL used for HTTP requests.",
        value_type: "URL",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "proxy-config.https",
        description: "Proxy URL used for HTTPS requests.",
        value_type: "URL",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "proxy-config.non-proxy-hosts",
        description: "Hosts that should bypass the configured proxy.",
        value_type: "array of strings",
        default: "[]",
    },
    ConfigOptionDescription {
        key: "pypi-config",
        description: "PyPI registry configuration. See `pypi-config.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "pypi-config.allow-insecure-host",
        description: "PyPI hosts for which TLS verification is skipped.",
        value_type: "array of strings",
        default: "[]",
    },
    ConfigOptionDescription {
        key: "pypi-config.extra-index-urls",
        description: "Additional PyPI index URLs queried after the primary one.",
        value_type: "array of URLs",
        default: "[]",
    },
    ConfigOptionDescription {
        key: "pypi-config.index-url",
        description: "Primary PyPI index URL.",
        value_type: "URL",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "pypi-config.keyring-provider",
        description: "Keyring provider used to fetch PyPI credentials.",
        value_type: "one of `disabled`, `subprocess`",
        default: "\"disabled\"",
    },
    ConfigOptionDescription {
        key: "repodata-config",
        description: "Repodata fetch configuration. See `repodata-config.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "repodata-config.disable-bzip2",
        description: "Skip downloading the bzip2-compressed repodata variant.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "repodata-config.disable-sharded",
        description: "Skip downloading sharded repodata.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "repodata-config.disable-zstd",
        description: "Skip downloading the zstd-compressed repodata variant.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "run-post-link-scripts",
        description: "Whether package post-link scripts are executed. `insecure` runs them (they can execute arbitrary code).",
        value_type: "one of `false`, `insecure`",
        default: "\"false\"",
    },
    ConfigOptionDescription {
        key: "allow-symbolic-links",
        description: "Allow symbolic links during package installation.",
        value_type: "bool",
        default: "(platform default)",
    },
    ConfigOptionDescription {
        key: "allow-hard-links",
        description: "Allow hard links during package installation.",
        value_type: "bool",
        default: "(platform default)",
    },
    ConfigOptionDescription {
        key: "allow-ref-links",
        description: "Allow ref links (copy-on-write) during package installation.",
        value_type: "bool",
        default: "(platform default)",
    },
    ConfigOptionDescription {
        key: "s3-options",
        description: "Per-bucket S3 configuration. See `s3-options.<bucket>.*` keys; can also be set as a JSON object.",
        value_type: "map of bucket name → table",
        default: "{}",
    },
    ConfigOptionDescription {
        key: "s3-options.<bucket>",
        description: "Configuration for the S3 bucket `<bucket>`. Can be set as a JSON object covering all three subkeys.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "s3-options.<bucket>.addressing-style",
        description: "How to address the S3 bucket `<bucket>`: as a virtual host or through the path.",
        value_type: "one of `virtual-host`, `path`",
        default: "\"virtual-host\"",
    },
    ConfigOptionDescription {
        key: "s3-options.<bucket>.endpoint-url",
        description: "Endpoint URL for the S3 bucket `<bucket>`.",
        value_type: "URL",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "s3-options.<bucket>.region",
        description: "Region for the S3 bucket `<bucket>`.",
        value_type: "string",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "shell",
        description: "Shell integration settings. See `shell.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "shell.change-ps1",
        description: "Add the `(pixi)` prefix to the shell prompt when an environment is active.",
        value_type: "bool",
        default: "true",
    },
    ConfigOptionDescription {
        key: "shell.force-activate",
        description: "Force re-activation of the environment on every command, bypassing the activation cache.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "shell.source-completion-scripts",
        description: "Source the environment's autocompletion scripts when entering `pixi shell`.",
        value_type: "bool",
        default: "true",
    },
    ConfigOptionDescription {
        key: "tls-no-verify",
        description: "Disable TLS certificate verification for all network connections. Use only for testing or trusted internal networks.",
        value_type: "bool",
        default: "false",
    },
    ConfigOptionDescription {
        key: "tls-root-certs",
        description: "Which TLS root certificate store to use. `SSL_CERT_FILE` / `SSL_CERT_DIR` take precedence when set.",
        value_type: "one of `webpki`, `system`",
        default: "\"webpki\" (\"system\" on native-tls builds, such as the conda-forge package)",
    },
    ConfigOptionDescription {
        key: "tool-platform",
        description: "Platform used when installing build backends and other tools. Useful when you want tooling for a different platform than the current one.",
        value_type: "platform",
        default: "(current platform)",
    },
    ConfigOptionDescription {
        key: "virtual-package-detectors",
        description: "Settings for the virtual package detectors that channels register. See `virtual-package-detectors.*` keys; can also be set as a JSON object.",
        value_type: "table",
        default: "(empty)",
    },
    ConfigOptionDescription {
        key: "virtual-package-detectors.consent",
        description: "Saved decisions on whether a channel's detectors may run, keyed by the channel's base URL. Across configuration layers, `deny` wins over `allow`.",
        value_type: "map of channel URL → `allow` or `deny`",
        default: "{}",
    },
    ConfigOptionDescription {
        key: "virtual-package-detectors.consent.<origin>",
        description: "Whether the detectors registered by the channel `<origin>` may be installed and run. When unset, Pixi asks before running them.",
        value_type: "one of `allow`, `deny`",
        default: "(unset)",
    },
    ConfigOptionDescription {
        key: "virtual-package-detectors.timeout-seconds",
        description: "How long a detector, and separately its activation, may run. At most 300.",
        value_type: "integer (seconds)",
        default: "30",
    },
];

/// Controls which root certificates to use for TLS connections.
///
/// Note: This setting only has an effect when pixi is built with the `rustls` feature.
/// When built with `native-tls`, system certificates are always used regardless of this setting.
///
/// `SSL_CERT_FILE` / `SSL_CERT_DIR` (when set and valid) always take precedence over this setting.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum TlsRootCerts {
    /// Use bundled Mozilla root certificates (portable, works everywhere).
    #[serde(rename = "webpki")]
    Webpki,
    /// Use the system's native certificate store (includes corporate CAs).
    #[default]
    #[serde(rename = "system")]
    System,
    /// Deprecated spelling of [`Self::System`].
    ///
    /// Configs that still set `tls-root-certs = "native"` deserialize into this
    /// variant so we can emit a runtime warning pointing users at the new
    /// spelling. Behaves identically to `System` at use sites.
    #[deprecated(note = "use `tls-root-certs = \"system\"`")]
    #[serde(rename = "native")]
    LegacyNative,
    /// Use both webpki and native certificates.
    ///
    /// Deprecated: uv 0.11 no longer supports merging the two trust stores via
    /// its public API, so pixi can no longer plumb this through for uv's
    /// reqwest clients. This variant now falls through to `System` at
    /// runtime and emits a warning. Use `webpki` or `system` explicitly,
    /// or set `SSL_CERT_FILE` / `SSL_CERT_DIR`.
    #[deprecated(
        note = "merging webpki + native roots is no longer supported: use `system`, `webpki`, or set SSL_CERT_FILE/DIR"
    )]
    #[serde(rename = "all")]
    All,
}

impl FromStr for TlsRootCerts {
    type Err = serde::de::value::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::deserialize(s.into_deserializer())
    }
}

impl std::fmt::Display for TlsRootCerts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TlsRootCerts::Webpki => write!(f, "webpki"),
            TlsRootCerts::System => write!(f, "system"),
            #[allow(deprecated)]
            TlsRootCerts::LegacyNative => write!(f, "native"),
            #[allow(deprecated)]
            TlsRootCerts::All => write!(f, "all"),
        }
    }
}

pub fn default_channel_config() -> ChannelConfig {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    ChannelConfig::default_with_root_dir(cwd)
}

/// Determines the default author based on the default git author. Both the name
/// and the email address of the author are returned.
pub fn get_default_author() -> Option<(String, String)> {
    let rv = Command::new("git")
        .arg("config")
        .arg("--get-regexp")
        .arg("^user.(name|email)$")
        .stdout(Stdio::piped())
        .output()
        .ok()?;

    let mut name = None;
    let mut email = None;

    for line in std::str::from_utf8(&rv.stdout).ok()?.lines() {
        match line.split_once(' ') {
            Some(("user.email", value)) => {
                email = Some(value.to_string());
            }
            Some(("user.name", value)) => {
                name = Some(value.to_string());
            }
            _ => {}
        }
    }

    Some((name?, email.unwrap_or_else(|| "".into())))
}

// detect proxy env vars like curl: https://curl.se/docs/manpage.html
static ENV_HTTP_PROXY: LazyLock<Option<String>> = LazyLock::new(|| {
    ["http_proxy", "all_proxy", "ALL_PROXY"]
        .iter()
        .find_map(|&k| std::env::var(k).ok().filter(|v| !v.is_empty()))
});
static ENV_HTTPS_PROXY: LazyLock<Option<String>> = LazyLock::new(|| {
    ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
        .iter()
        .find_map(|&k| std::env::var(k).ok().filter(|v| !v.is_empty()))
});
static ENV_NO_PROXY: LazyLock<Option<String>> = LazyLock::new(|| {
    ["no_proxy", "NO_PROXY"]
        .iter()
        .find_map(|&k| std::env::var(k).ok().filter(|v| !v.is_empty()))
});
static USE_PROXY_FROM_ENV: LazyLock<bool> =
    LazyLock::new(|| (*ENV_HTTPS_PROXY).is_some() || (*ENV_HTTP_PROXY).is_some());

static NETFS_REDIRECT_WARNED: LazyLock<Mutex<HashSet<CacheKind>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Lazily-loaded global (system + user) cache config.
///
/// Used by [`get_cache_dir`] to resolve the cache *root* for callers that
/// don't have a [`Config`] handy. Per-kind cache directories that should
/// honor workspace-level `[cache.*]` overrides must be resolved through
/// [`Config::cache_dir_for`] instead.
static GLOBAL_CACHE_CONFIG: LazyLock<CacheConfig> = LazyLock::new(|| Config::load_global().cache);

/// Merges the config files at `locations`, lowest precedence first, skipping
/// missing ones and untrusted system-wide ones. A file that fails to load is
/// an error, or, if `lenient`, is logged and skipped.
fn merge_locations(locations: Vec<ConfigLocation>, lenient: bool) -> Result<Config, ConfigError> {
    let mut config = Config::default();
    for location in locations {
        match Config::from_location(&location) {
            Ok(c) => config = config.merge_config(c),
            Err(ConfigError::FileNotFound(_)) => (),
            // Anyone who can plant an untrusted file must not be able to stop
            // pixi from running for everybody else.
            Err(e @ ConfigError::Untrusted(_)) => log_skipped(e),
            Err(e) if lenient => log_skipped(e),
            Err(e) => return Err(e),
        }
    }
    Ok(config)
}

/// Logs a config file that failed to load and is skipped.
fn log_skipped(error: ConfigError) {
    let chain = std::iter::successors(Some(&error as &dyn std::error::Error), |e| e.source())
        .format(": ")
        .to_string();
    // TOML parse errors end with a newline.
    let chain = chain.trim_end();
    match miette::Diagnostic::help(&error) {
        Some(help) => tracing::error!("{chain}\n  help: {help}"),
        None => tracing::error!("{chain}"),
    }
}

/// Layers env-derived CLI defaults on top, so process-env changes still apply.
fn with_env_defaults(file_layers: Config) -> Config {
    let mut default_cli = ConfigCli::default();
    default_cli.update_from(std::env::args().take(0));
    file_layers.merge_config(default_cli.into())
}

/// The path of the project-local config file of `project_root`.
fn local_config_path(project_root: &Path) -> PathBuf {
    project_root
        .join(consts::PIXI_DIR)
        .join(consts::CONFIG_FILE)
}

/// Describes where the system + user-level config layer comes from. Built from
/// [`ConfigSourceCli`] (which mirrors `--no-config` / `--config-file`) and
/// passed into [`Config::load_global_with`] and [`Config::load_with`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GlobalConfigSource {
    /// Search the system and user-level paths (the default).
    #[default]
    Search,
    /// Skip every system and user-level config file.
    None,
    /// Load only this file as the global layer.
    File(PathBuf),
}

/// CLI flags that select where the global (system + user-level) config layer is
/// read from. Flattened into each subcommand's `Args` so `--no-config` /
/// `--config-file` are available per command.
#[derive(Parser, Debug, Default, Clone)]
pub struct ConfigSourceCli {
    /// Don't read system or user-level configuration files. Project-local
    /// `<project>/.pixi/config.toml` is still loaded.
    #[arg(
        long,
        env = "PIXI_NO_CONFIG",
        value_parser = clap::builder::BoolishValueParser::new(),
        default_value_t = false,
        conflicts_with = "config_file",
        help_heading = consts::CLAP_CONFIG_OPTIONS
    )]
    pub no_config: bool,

    /// Load configuration from this file instead of searching system and
    /// user-level paths. Project-local `<project>/.pixi/config.toml` is still
    /// merged on top.
    #[arg(
        long,
        value_name = "PATH",
        env = "PIXI_CONFIG_FILE",
        conflicts_with = "no_config",
        help_heading = consts::CLAP_CONFIG_OPTIONS
    )]
    pub config_file: Option<PathBuf>,
}

impl ConfigSourceCli {
    /// Translate the flags into a [`GlobalConfigSource`].
    pub fn source(&self) -> GlobalConfigSource {
        if self.no_config {
            GlobalConfigSource::None
        } else if let Some(path) = &self.config_file {
            GlobalConfigSource::File(path.clone())
        } else {
            GlobalConfigSource::Search
        }
    }
}

/// Get pixi home directory, default to `$HOME/.pixi`
///
/// It may be overridden by the `PIXI_HOME` environment variable.
///
/// # Returns
///
/// The pixi home directory
pub fn pixi_home() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PIXI_HOME") {
        Some(PathBuf::from(path))
    } else {
        dirs::home_dir().map(|path| path.join(consts::PIXI_DIR))
    }
}

// TODO(tim): I think we should move this to another crate, dont know if global
// config is really correct
/// Returns the default cache directory.
/// Most important is the `PIXI_CACHE_DIR` environment variable.
/// - If that is not set, the `RATTLER_CACHE_DIR` environment variable is used.
/// - If that is not set, `XDG_CACHE_HOME/pixi` is used when the directory
///   exists.
/// - If that is not set, the default cache directory of
///   [`rattler::default_cache_dir`] is used.
pub fn get_cache_dir() -> Result<PathBuf, CacheDirError> {
    resolve_cache_root(&GLOBAL_CACHE_CONFIG).map(|(path, _)| path)
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum CacheDirError {
    #[error("could not determine default cache directory")]
    NoDefault,
    #[error("`{key}` must be an absolute path, got: {}", path.display())]
    NotAbsolute { key: &'static str, path: PathBuf },
}

/// A path in the config that cannot be used as configured.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ConfigPathError {
    #[error("could not resolve home directory for '~' in `{key}` = {}", path.display())]
    HomeDirNotFound { key: &'static str, path: PathBuf },
    #[error("`{key}` must be an absolute path, got: {}", path.display())]
    NotAbsolute { key: &'static str, path: PathBuf },
}

/// How the cache directory was resolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CacheDirSource {
    /// User explicitly pinned via `PIXI_CACHE_DIR`, `RATTLER_CACHE_DIR`, or
    /// `[cache.root]`.
    UserPinned,
    /// XDG default / rattler default.
    Default,
}

/// Returns `true` when `path` (or its first existing ancestor) lives on a
/// network-backed filesystem.
pub fn is_network_filesystem(path: &Path) -> bool {
    if std::env::var_os("PIXI_DISABLE_NETFS_REDIRECT").is_some() {
        return false;
    }
    if std::env::var_os("PIXI_FORCE_NETFS_REDIRECT").is_some() {
        return true;
    }
    detect_network_filesystem(path).unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn detect_network_filesystem(path: &Path) -> Option<bool> {
    use nix::sys::statfs::{
        AUTOFS_SUPER_MAGIC, FUSE_SUPER_MAGIC, FsType, NFS_SUPER_MAGIC, SMB_SUPER_MAGIC,
    };
    // Magics not re-exported by `nix` are defined inline below.
    // CIFS: fs/smb/client/cifsfs.h
    let cifs_magic = FsType(0xff53_4d42_u32 as _);
    // BeeGFS (a.k.a. fhgfs): client_module/source/common/Common.h
    let beegfs_magic = FsType(0x1983_0326_u32 as _);
    // Lustre: include/uapi/linux/lustre/lustre_user.h (LL_SUPER_MAGIC)
    let lustre_magic = FsType(0x0bd0_0bd0_u32 as _);
    // GPFS / IBM Spectrum Scale ("GPFS" in ASCII)
    let gpfs_magic = FsType(0x4750_4653_u32 as _);
    // CephFS: include/linux/magic.h (CEPH_SUPER_MAGIC)
    let ceph_magic = FsType(0x00c3_6400_u32 as _);
    let fs = statfs_nearest_existing(path)?.filesystem_type();
    Some(
        fs == NFS_SUPER_MAGIC
            || fs == SMB_SUPER_MAGIC
            || fs == cifs_magic
            || fs == FUSE_SUPER_MAGIC
            || fs == AUTOFS_SUPER_MAGIC
            || fs == beegfs_magic
            || fs == lustre_magic
            || fs == gpfs_magic
            || fs == ceph_magic,
    )
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn detect_network_filesystem(path: &Path) -> Option<bool> {
    let stat = statfs_nearest_existing(path)?;
    Some(matches!(
        stat.filesystem_type_name(),
        "nfs" | "smbfs" | "webdav" | "afpfs" | "macfuse" | "osxfuse"
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
fn detect_network_filesystem(_path: &Path) -> Option<bool> {
    None
}

#[cfg(unix)]
fn statfs_nearest_existing(path: &Path) -> Option<nix::sys::statfs::Statfs> {
    // Walk upward until we find an ancestor that actually exists
    let mut current = Some(path);
    while let Some(p) = current {
        if p.exists() {
            return nix::sys::statfs::statfs(p).ok();
        }
        current = p.parent();
    }
    None
}

/// Returns a directory suitable for node-local scratch caching on HPC nodes.
///
/// Prefers scheduler-provided tmp dirs (`SLURM_TMPDIR`, `PBS_JOBFS`,
/// `SCRATCH`)
pub fn node_local_scratch_dir() -> PathBuf {
    for var in ["SLURM_TMPDIR", "PBS_JOBFS", "SCRATCH", "TMPDIR"] {
        if let Some(dir) = std::env::var_os(var) {
            let path = PathBuf::from(dir);
            if !detect_network_filesystem(&path).unwrap_or(false) {
                return path;
            }
        }
    }
    std::env::temp_dir()
}

/// Identifies a specific pixi cache directory.
///
///
/// [`CacheKind::prefers_shared`] encodes this preference and is consulted by
/// the auto-redirect logic when the resolved cache root is on a network
/// filesystem. It can be configured using `[cache.<kind>]` in
/// `config.toml`.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum CacheKind {
    /// Conda package cache (`pkgs`).
    CondaPackages,
    /// Sharded / classic repodata cache.
    Repodata,
    /// uv wheel cache.
    PypiWheels,
    /// conda → PyPI name-mapping cache.
    PypiMapping,
    /// Cached `pixi exec` environments.
    ExecEnvironments,
    /// Cached build-tool environments.
    BuildToolEnvironments,
    /// Detached environments root (when `detached-environments = true`).
    DetachedEnvironments,
    /// Environments and results of channel-registered virtual package
    /// detectors.
    VirtualPackageDetectors,
}

impl CacheKind {
    /// The directory name (relative to the cache root) used for this kind.
    pub fn subdir(self) -> &'static str {
        match self {
            CacheKind::CondaPackages => consts::CONDA_PACKAGE_CACHE_DIR,
            CacheKind::Repodata => consts::CONDA_REPODATA_CACHE_DIR,
            CacheKind::PypiWheels => consts::PYPI_CACHE_DIR,
            CacheKind::PypiMapping => consts::CONDA_PYPI_MAPPING_CACHE_DIR,
            CacheKind::ExecEnvironments => consts::CACHED_ENVS_DIR,
            CacheKind::BuildToolEnvironments => consts::CACHED_BUILD_TOOL_ENVS_DIR,
            CacheKind::DetachedEnvironments => consts::ENVIRONMENTS_DIR,
            CacheKind::VirtualPackageDetectors => consts::VIRTUAL_PACKAGE_DETECTORS_CACHE_DIR,
        }
    }

    /// The `[cache.<key>]` TOML field name used to override this kind's path.
    ///
    /// This is distinct from [`Self::subdir`]: the on-disk directory name does
    /// not always match the config key (e.g. the mapping cache lives in
    /// `conda-pypi-mapping` but is configured via `cache.pypi-mapping`).
    pub fn config_key(self) -> &'static str {
        match self {
            CacheKind::CondaPackages => "conda-packages",
            CacheKind::Repodata => "repodata",
            CacheKind::PypiWheels => "pypi-wheels",
            CacheKind::PypiMapping => "pypi-mapping",
            CacheKind::ExecEnvironments => "exec-environments",
            CacheKind::BuildToolEnvironments => "build-tool-environments",
            CacheKind::DetachedEnvironments => "detached-environments",
            CacheKind::VirtualPackageDetectors => "virtual-package-detectors",
        }
    }

    /// Whether this cache benefits from being shared across users on a single
    /// (potentially networked) filesystem.
    ///
    pub fn prefers_shared(self) -> bool {
        matches!(self, CacheKind::CondaPackages | CacheKind::PypiWheels)
    }
}

/// Per-cache TOML configuration. Lives under `[cache]` in `config.toml`.
///
/// All path fields are absolute. Setting one bypasses the auto-redirect logic
/// for that kind and uses the configured path verbatim.
#[derive(Default, Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct CacheConfig {
    /// Override for the cache root. Equivalent to setting `PIXI_CACHE_DIR`,
    /// but persisted in `config.toml`. Per-kind fields below override this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conda_packages: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repodata: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pypi_wheels: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pypi_mapping: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_environments: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_tool_environments: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_environments: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_package_detectors: Option<PathBuf>,

    /// How to handle a cache that lives on a network filesystem.
    #[serde(default, skip_serializing_if = "NetfsRedirect::is_default")]
    pub netfs_redirect: NetfsRedirect,
}

impl CacheConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Per-kind path override, if configured.
    pub fn path_for(&self, kind: CacheKind) -> Option<&Path> {
        let p = match kind {
            CacheKind::CondaPackages => &self.conda_packages,
            CacheKind::Repodata => &self.repodata,
            CacheKind::PypiWheels => &self.pypi_wheels,
            CacheKind::PypiMapping => &self.pypi_mapping,
            CacheKind::ExecEnvironments => &self.exec_environments,
            CacheKind::BuildToolEnvironments => &self.build_tool_environments,
            CacheKind::DetachedEnvironments => &self.detached_environments,
            CacheKind::VirtualPackageDetectors => &self.virtual_package_detectors,
        };
        p.as_deref()
    }

    /// Merge `other` on top of `self`, with `other` taking priority.
    pub fn merge(self, other: Self) -> Self {
        Self {
            root: other.root.or(self.root),
            conda_packages: other.conda_packages.or(self.conda_packages),
            repodata: other.repodata.or(self.repodata),
            pypi_wheels: other.pypi_wheels.or(self.pypi_wheels),
            pypi_mapping: other.pypi_mapping.or(self.pypi_mapping),
            exec_environments: other.exec_environments.or(self.exec_environments),
            build_tool_environments: other
                .build_tool_environments
                .or(self.build_tool_environments),
            detached_environments: other.detached_environments.or(self.detached_environments),
            virtual_package_detectors: other
                .virtual_package_detectors
                .or(self.virtual_package_detectors),
            netfs_redirect: if other.netfs_redirect == NetfsRedirect::default() {
                self.netfs_redirect
            } else {
                other.netfs_redirect
            },
        }
    }

    /// Iterate over every set `(field-name, path)` pair. Used by
    /// [`Self::expand_paths`] and [`Self::validate`].
    fn iter_paths_mut(&mut self) -> impl Iterator<Item = (&'static str, &mut PathBuf)> {
        [
            ("cache.root", &mut self.root),
            ("cache.conda-packages", &mut self.conda_packages),
            ("cache.repodata", &mut self.repodata),
            ("cache.pypi-wheels", &mut self.pypi_wheels),
            ("cache.pypi-mapping", &mut self.pypi_mapping),
            ("cache.exec-environments", &mut self.exec_environments),
            (
                "cache.build-tool-environments",
                &mut self.build_tool_environments,
            ),
            (
                "cache.detached-environments",
                &mut self.detached_environments,
            ),
            (
                "cache.virtual-package-detectors",
                &mut self.virtual_package_detectors,
            ),
        ]
        .into_iter()
        .filter_map(|(name, opt)| opt.as_mut().map(|p| (name, p)))
    }

    /// Expand a leading `~` to the user's home directory in every set path.
    ///
    /// Mirrors the existing behavior of the top-level `detached-environments`
    /// field. Called automatically by [`Config::from_toml`].
    pub fn expand_paths(&mut self) -> Result<(), ConfigPathError> {
        for (name, path) in self.iter_paths_mut() {
            if !path.to_string_lossy().starts_with('~') {
                continue;
            }
            let home_dir = dirs::home_dir().ok_or_else(|| ConfigPathError::HomeDirNotFound {
                key: name,
                path: path.clone(),
            })?;
            // Safe unwrap: we just checked the path starts with '~'.
            *path = home_dir.join(path.strip_prefix("~").unwrap());
        }
        Ok(())
    }

    /// Ensure every set path is absolute. `~` should already be expanded by
    /// [`Self::expand_paths`] before calling this.
    pub fn validate(&self) -> Result<(), ConfigPathError> {
        // iter_paths_mut takes &mut, so reuse the field list locally rather
        // than cloning. Keep this in sync with `iter_paths_mut`.
        let entries: [(&str, Option<&PathBuf>); 9] = [
            ("cache.root", self.root.as_ref()),
            ("cache.conda-packages", self.conda_packages.as_ref()),
            ("cache.repodata", self.repodata.as_ref()),
            ("cache.pypi-wheels", self.pypi_wheels.as_ref()),
            ("cache.pypi-mapping", self.pypi_mapping.as_ref()),
            ("cache.exec-environments", self.exec_environments.as_ref()),
            (
                "cache.build-tool-environments",
                self.build_tool_environments.as_ref(),
            ),
            (
                "cache.detached-environments",
                self.detached_environments.as_ref(),
            ),
            (
                "cache.virtual-package-detectors",
                self.virtual_package_detectors.as_ref(),
            ),
        ];
        for (name, path) in entries.into_iter().filter_map(|(n, p)| p.map(|p| (n, p))) {
            if !path.is_absolute() {
                return Err(ConfigPathError::NotAbsolute {
                    key: name,
                    path: path.clone(),
                });
            }
        }
        Ok(())
    }
}

/// Policy for cache redirection when the cache root sits on a network
/// filesystem.
#[derive(Default, Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NetfsRedirect {
    /// Redirect kinds that don't [`CacheKind::prefers_shared`] to node-local
    /// scratch. Default.
    #[default]
    Auto,
    /// Always redirect every kind to node-local scratch when on netfs.
    Always,
    /// Never redirect. Equivalent to `PIXI_DISABLE_NETFS_REDIRECT=1`.
    Never,
}

impl NetfsRedirect {
    fn is_default(&self) -> bool {
        *self == Self::Auto
    }
}

impl FromStr for NetfsRedirect {
    type Err = serde::de::value::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::deserialize(s.into_deserializer())
    }
}

/// Per-kind cache path env var name. Setting one is equivalent to
/// `[cache.<kind>]` in `config.toml` and takes precedence over it.
fn env_var_for(kind: CacheKind) -> &'static str {
    match kind {
        CacheKind::CondaPackages => "PIXI_CACHE_CONDA_PACKAGES_DIR",
        CacheKind::Repodata => "PIXI_CACHE_REPODATA_DIR",
        CacheKind::PypiWheels => "PIXI_CACHE_PYPI_WHEELS_DIR",
        CacheKind::PypiMapping => "PIXI_CACHE_PYPI_MAPPING_DIR",
        CacheKind::ExecEnvironments => "PIXI_CACHE_EXEC_ENVIRONMENTS_DIR",
        CacheKind::BuildToolEnvironments => "PIXI_CACHE_BUILD_TOOL_ENVIRONMENTS_DIR",
        CacheKind::DetachedEnvironments => "PIXI_CACHE_DETACHED_ENVIRONMENTS_DIR",
        CacheKind::VirtualPackageDetectors => "PIXI_CACHE_VIRTUAL_PACKAGE_DETECTORS_DIR",
    }
}

/// Read a selected override without requiring the directory to exist.
fn cache_env_path(key: &'static str) -> Result<Option<PathBuf>, CacheDirError> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                Ok(path)
            } else {
                Err(CacheDirError::NotAbsolute { key, path })
            }
        })
        .transpose()
}

/// Read the netfs-redirect policy from the environment. An unset or
/// unrecognized value yields `None`, deferring to the TOML config.
fn env_netfs_redirect() -> Option<NetfsRedirect> {
    let raw = std::env::var("PIXI_CACHE_NETFS_REDIRECT").ok()?;
    match raw.parse() {
        Ok(mode) => Some(mode),
        Err(_) => {
            tracing::warn!(
                "ignoring PIXI_CACHE_NETFS_REDIRECT={raw}: expected one of \
                 `auto`, `always`, `never`"
            );
            None
        }
    }
}

fn resolve_cache_kind_dir(
    cache_cfg: &CacheConfig,
    kind: CacheKind,
) -> Result<PathBuf, CacheDirError> {
    // Env vars override TOML for per-kind paths. Setting one bypasses the
    // redirect logic for that kind, mirroring the TOML field's semantics.
    if let Some(p) = cache_env_path(env_var_for(kind))? {
        return Ok(p);
    }
    if let Some(p) = cache_cfg.path_for(kind) {
        return Ok(p.to_path_buf());
    }

    let (base, source) = resolve_cache_root(cache_cfg)?;
    let pinned = matches!(source, CacheDirSource::UserPinned);

    let redirect_mode = env_netfs_redirect().unwrap_or(cache_cfg.netfs_redirect);
    let should_redirect = match redirect_mode {
        NetfsRedirect::Never => false,
        NetfsRedirect::Always => is_network_filesystem(&base) && !pinned,
        NetfsRedirect::Auto => !pinned && !kind.prefers_shared() && is_network_filesystem(&base),
    };

    if !should_redirect {
        return Ok(base.join(kind.subdir()));
    }

    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "pixi".to_string());
    let redirected = node_local_scratch_dir()
        .join(format!("pixi-cache-{user}"))
        .join(kind.subdir());

    let original = base.join(kind.subdir());
    let mut warned = NETFS_REDIRECT_WARNED.lock().unwrap();
    if warned.insert(kind) {
        tracing::warn!(
            "cache for {:?} at {} is on a network/parallel filesystem \
             (NFS/SMB/FUSE/BeeGFS/Lustre/GPFS/CephFS), \
             redirected to {} for this run. Set [cache.{}] in config.toml or \
             PIXI_CACHE_DIR to override, or [cache.netfs-redirect] = \"never\" \
             to keep the original path.",
            kind,
            original.display(),
            redirected.display(),
            kind.config_key(),
        );
    }
    Ok(redirected)
}

/// Resolve the cache root, consulting (in order): `PIXI_CACHE_DIR`,
/// `RATTLER_CACHE_DIR`, `[cache.root]` in config, XDG, rattler default.
fn resolve_cache_root(cache_cfg: &CacheConfig) -> Result<(PathBuf, CacheDirSource), CacheDirError> {
    for key in ["PIXI_CACHE_DIR", "RATTLER_CACHE_DIR"] {
        if let Some(dir) = cache_env_path(key)? {
            return Ok((dir, CacheDirSource::UserPinned));
        }
    }
    if let Some(root) = &cache_cfg.root {
        return Ok((root.clone(), CacheDirSource::UserPinned));
    }
    if let Some(xdg) = dirs::cache_dir()
        .map(|d| d.join(consts::PIXI_DIR))
        .and_then(|d| d.exists().then_some(d))
    {
        return Ok((xdg, CacheDirSource::Default));
    }
    rattler::default_cache_dir()
        .ok()
        .filter(|p| p.is_absolute())
        .map(|p| (p, CacheDirSource::Default))
        .ok_or(CacheDirError::NoDefault)
}

#[derive(Parser, Debug, Default, Clone)]
pub struct ConfigCli {
    /// Path to the file containing the authentication token.
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub auth_file: Option<PathBuf>,

    /// Max concurrent network requests, default is `50`
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub concurrent_downloads: Option<usize>,

    /// Max concurrent solves, default is the number of CPUs
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub concurrent_solves: Option<usize>,

    /// Set pinning strategy
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS, value_enum)]
    pub pinning_strategy: Option<PinningStrategy>,

    /// Specifies whether to use the keyring to look up credentials for PyPI.
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub pypi_keyring_provider: Option<KeyringProvider>,

    /// Run post-link scripts (insecure)
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub run_post_link_scripts: bool,

    /// Disallow symbolic links during package installation
    #[arg(long, env = "PIXI_NO_SYMBOLIC_LINKS", help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub no_symbolic_links: bool,

    /// Disallow hard links during package installation
    #[arg(long, env = "PIXI_NO_HARD_LINKS", help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub no_hard_links: bool,

    /// Disallow ref links (copy-on-write) during package installation
    #[arg(long, env = "PIXI_NO_REF_LINKS", help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub no_ref_links: bool,

    /// Run without network access, using only cached data. Commands fail if
    /// data is missing from the cache. Pass `--offline=false` to override an
    /// `offline` setting from the configuration.
    #[arg(
        long,
        env = "PIXI_OFFLINE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new(),
        help_heading = consts::CLAP_CONFIG_OPTIONS
    )]
    pub offline: Option<bool>,

    #[clap(flatten)]
    pub tls: ConfigCliTls,

    /// Use environment activation cache (experimental)
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub use_environment_activation_cache: bool,
}

/// TLS options for commands that make HTTPS requests. Flattened into
/// [`ConfigCli`] and into commands that only need these network settings.
#[derive(Parser, Debug, Default, Clone)]
pub struct ConfigCliTls {
    /// Do not verify the TLS certificate of the server.
    #[arg(long, action = ArgAction::SetTrue, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub tls_no_verify: bool,

    /// Which TLS root certificates to use: 'webpki' (bundled Mozilla roots) or 'system' (system store).
    #[arg(long, env = "PIXI_TLS_ROOT_CERTS", help_heading = consts::CLAP_CONFIG_OPTIONS)]
    pub tls_root_certs: Option<TlsRootCerts>,
}

impl From<ConfigCliTls> for Config {
    fn from(cli: ConfigCliTls) -> Self {
        warn_deprecated_tls_root_certs(cli.tls_root_certs, None);
        Self {
            tls_no_verify: cli.tls_no_verify.then_some(true),
            tls_root_certs: cli.tls_root_certs,
            ..Default::default()
        }
    }
}

#[derive(Parser, Debug, Clone, Default)]
pub struct ConfigCliPrompt {
    /// Do not change the PS1 variable when starting a prompt.
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    change_ps1: Option<bool>,
}

impl From<ConfigCliPrompt> for Config {
    fn from(cli: ConfigCliPrompt) -> Self {
        Self {
            shell: ShellConfig {
                change_ps1: cli.change_ps1,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

impl ConfigCliPrompt {
    pub fn merge_config(self, config: Config) -> Config {
        let mut config = config;
        config.shell.change_ps1 = self.change_ps1.or(config.shell.change_ps1);
        config
    }
}

// `RepodataConfig` and `RepodataChannelConfig` now live in
// `rattler_config`. The upstream `RepodataConfig` already includes the
// tolerant `Deserialize` impl that pixi used to maintain locally —
// unknown/deprecated keys (e.g. `disable-jlap`) are silently consumed
// and surface as `serde_ignored` warnings.
pub use rattler_config::config::index::{IndexChannelConfig, IndexConfig};
pub use rattler_config::config::package_cache::PackageCacheConfig;
pub use rattler_config::config::repodata_config::{RepodataChannelConfig, RepodataConfig};

#[derive(Parser, Debug, Default, Clone)]
pub struct ConfigCliActivation {
    /// Do not use the environment activation cache. (default: true except in
    /// experimental mode)
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    force_activate: bool,

    /// Do not source the autocompletion scripts from the environment.
    #[arg(long, help_heading = consts::CLAP_CONFIG_OPTIONS)]
    no_completions: bool,
}

impl ConfigCliActivation {
    pub fn merge_config(self, config: Config) -> Config {
        let mut config = config;
        config.shell.force_activate = Some(self.force_activate);
        if self.no_completions {
            config.shell.source_completion_scripts = Some(false);
        }
        config
    }
}

// Convert a `RepodataChannelConfig` into rattler's `SourceConfig`.
// Used to be a `From` impl, but both types are now foreign — orphan
// rule means we need a free function. Call sites use it explicitly.
fn repodata_channel_to_source(
    value: RepodataChannelConfig,
    cache_action: CacheAction,
    missing_shards_are_empty: bool,
) -> SourceConfig {
    SourceConfig {
        zstd_enabled: !value.disable_zstd.unwrap_or(false),
        bz2_enabled: !value.disable_bzip2.unwrap_or(false),
        sharded_enabled: !value.disable_sharded.unwrap_or(false),
        cache_action,
        cache_freshness: CacheFreshness::default(),
        missing_shards_are_empty,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum KeyringProvider {
    Disabled,
    Subprocess,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct PyPIConfig {
    /// The default index URL for PyPI packages.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_url: Option<Url>,
    /// A list of extra index URLs for PyPI packages
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_index_urls: Vec<ExtraIndexUrl>,
    /// Whether to use the `keyring` executable to look up credentials.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyring_provider: Option<KeyringProvider>,
    /// Allow insecure connections to a host
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_insecure_host: Vec<String>,
}

/// An entry of `pypi-config.extra-index-urls`.
///
/// Supports a bare URL string or a table with a URL and an `exclude-newer`
/// cutoff that applies only to that index, e.g.:
///
/// ```toml
/// extra-index-urls = ["https://pypi.org/simple2", { url = "https://example.com/simple", exclude-newer = "7d" }]
/// ```
///
/// Serializes as a bare URL string when no cutoff is set, or as an inline
/// table otherwise, the same way the manifest's `PypiExtraIndex` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraIndexUrl {
    /// The extra index URL.
    pub url: Url,
    /// The `exclude-newer` cutoff for packages served from this index only.
    pub exclude_newer: Option<ExcludeNewerCutoff>,
}

impl ExtraIndexUrl {
    /// Creates an extra index URL without an `exclude-newer` cutoff.
    pub fn from_url(url: Url) -> Self {
        Self {
            url,
            exclude_newer: None,
        }
    }
}

impl Serialize for ExtraIndexUrl {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.exclude_newer {
            None => self.url.serialize(serializer),
            Some(exclude_newer) => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("url", &self.url)?;
                map.serialize_entry("exclude-newer", exclude_newer)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for ExtraIndexUrl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Table {
            url: Url,
            #[serde(default)]
            exclude_newer: Option<ExcludeNewerCutoff>,
        }

        struct ExtraIndexUrlVisitor;

        impl<'de> serde::de::Visitor<'de> for ExtraIndexUrlVisitor {
            type Value = ExtraIndexUrl;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a URL or a table with a `url` and an optional `exclude-newer`")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Url::parse(value)
                    .map(ExtraIndexUrl::from_url)
                    .map_err(|err| E::custom(format!("invalid URL `{value}`: {err}")))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let Table { url, exclude_newer } =
                    Table::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(ExtraIndexUrl { url, exclude_newer })
            }
        }

        deserializer.deserialize_any(ExtraIndexUrlVisitor)
    }
}

/// Returns the `extra-index-urls` of the configuration as TOML, as it would
/// be written in a manifest, e.g. `["https://pypi.org/simple2", { url = "...", exclude-newer = "7d" }]`,
/// or `None` if there are none.
pub fn extra_index_urls_to_toml(extra_index_urls: &[ExtraIndexUrl]) -> Option<String> {
    if extra_index_urls.is_empty() {
        return None;
    }
    Some(
        toml::Value::try_from(extra_index_urls)
            .expect("extra-index-urls are always valid TOML")
            .to_string(),
    )
}

// `S3Options` and the `S3OptionsMap` newtype now live in `rattler_config`.
// Re-exported so external crates that referenced `pixi_config::S3Options`
// keep compiling.
pub use rattler_config::config::s3::{S3AddressingStyle, S3Options, S3OptionsMap};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum DetachedEnvironments {
    Boolean(bool),
    Path(PathBuf),
}

impl DetachedEnvironments {
    pub fn is_false(&self) -> bool {
        matches!(self, DetachedEnvironments::Boolean(false))
    }

    // Get the path to the detached-environments directory. None means the default
    // directory.
    //
    // `cache` is the resolved cache config to consult when the default
    // directory has to be derived (i.e. when detached-environments is just
    // enabled via a boolean), so workspace-level `[cache.detached-environments]`
    // overrides are honored. Callers should use
    // [`Config::detached_environments_dir`] rather than calling this directly.
    #[expect(
        clippy::disallowed_types,
        reason = "typed together with the config refactor, see #6707"
    )]
    fn path(&self, cache: &CacheConfig) -> miette::Result<Option<PathBuf>> {
        let resolved_self = self.resolve_path()?;
        match resolved_self {
            DetachedEnvironments::Path(p) => Ok(Some(p.clone())),
            DetachedEnvironments::Boolean(b) if b => Ok(Some(resolve_cache_kind_dir(
                cache,
                CacheKind::DetachedEnvironments,
            )?)),
            _ => Ok(None),
        }
    }

    /// If `self` is the `DetachedEnvironments::Path` variant, expands `~`
    /// to the absolute path to the home directory, otherwise clone the boolean
    /// variant.
    pub fn resolve_path(&self) -> Result<Self, ConfigPathError> {
        match self {
            DetachedEnvironments::Boolean(_) => Ok(self.clone()),
            DetachedEnvironments::Path(p) => {
                let mut path = p.clone();
                // If the path starts with ~, expand it to the home directory
                if path.to_string_lossy().starts_with("~") {
                    let home_dir =
                        dirs::home_dir().ok_or_else(|| ConfigPathError::HomeDirNotFound {
                            key: "detached-environments",
                            path: path.clone(),
                        })?;
                    // Safe unwrap as we checked if it starts with ~
                    path = home_dir.join(path.strip_prefix("~").unwrap());
                }
                Ok(DetachedEnvironments::Path(path))
            }
        }
    }

    pub fn validate(&self) -> Result<(), ConfigPathError> {
        // Resolve the path variant (if present) prior to validating it.
        let resolved_self = self.resolve_path()?;

        match resolved_self {
            DetachedEnvironments::Boolean(_) => {}
            DetachedEnvironments::Path(path) => {
                if !path.is_absolute() {
                    return Err(ConfigPathError::NotAbsolute {
                        key: "detached-environments",
                        path,
                    });
                }
            }
        }
        Ok(())
    }
}

impl Default for DetachedEnvironments {
    fn default() -> Self {
        DetachedEnvironments::Boolean(false)
    }
}

#[derive(Default, Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct ExperimentalConfig {
    /// The option to opt into the environment activation cache feature.
    /// This is an experimental feature and may be removed in the future or made
    /// default.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_environment_activation_cache: Option<bool>,

    /// The option to opt into running `conda-script` files without passing
    /// `--experimental` on every invocation. The format follows a draft
    /// proposal and may still change.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conda_script: Option<bool>,
}

impl ExperimentalConfig {
    pub fn merge(self, other: Self) -> Self {
        Self {
            use_environment_activation_cache: other
                .use_environment_activation_cache
                .or(self.use_environment_activation_cache),
            conda_script: other.conda_script.or(self.conda_script),
        }
    }
    pub fn use_environment_activation_cache(&self) -> bool {
        self.use_environment_activation_cache.unwrap_or(false)
    }

    pub fn conda_script(&self) -> bool {
        self.conda_script.unwrap_or(false)
    }

    pub fn is_default(&self) -> bool {
        self.use_environment_activation_cache.is_none() && self.conda_script.is_none()
    }
}

// `ConcurrencyConfig` and its default helpers now live in `rattler_config`.
// Re-exported so external code keeps compiling against `pixi_config::…`.
pub use rattler_config::config::concurrency::{
    ConcurrencyConfig, default_max_concurrent_downloads, default_max_concurrent_solves,
};

impl PyPIConfig {
    /// Merge the given PyPIConfig into the current one.
    ///
    /// Extra index URLs are merged by URL: an entry in `other` replaces the
    /// entry with the same URL in `self` and keeps its position.
    pub fn merge(self, other: Self) -> Self {
        let mut extra_index_urls = self.extra_index_urls;
        for extra_index_url in other.extra_index_urls {
            match extra_index_urls
                .iter_mut()
                .find(|existing| existing.url == extra_index_url.url)
            {
                Some(existing) => *existing = extra_index_url,
                None => extra_index_urls.push(extra_index_url),
            }
        }

        Self {
            index_url: other.index_url.or(self.index_url),
            extra_index_urls,
            keyring_provider: other.keyring_provider.or(self.keyring_provider),
            allow_insecure_host: self
                .allow_insecure_host
                .into_iter()
                .chain(other.allow_insecure_host)
                .collect(),
        }
    }

    pub fn with_keyring(mut self, keyring_provider: KeyringProvider) -> Self {
        self.keyring_provider = Some(keyring_provider);
        self
    }

    /// Whether to use the `keyring` executable to look up credentials.
    /// Defaults to false.
    pub fn use_keyring(&self) -> KeyringProvider {
        self.keyring_provider
            .clone()
            .unwrap_or(KeyringProvider::Disabled)
    }

    fn is_default(&self) -> bool {
        self.index_url.is_none()
            && self.extra_index_urls.is_empty()
            && self.keyring_provider.is_none()
    }
}

pub use rattler_config::config::exclude_newer::{ExcludeNewerConfig, InvalidExcludeNewerError};

/// Returns the `exclude-newer` of the configuration as TOML, as it would be
/// written in a manifest, e.g. `"7d"` or
/// `{ cutoff = "7d", exemptions = { ruff = "*" } }`.
pub fn exclude_newer_to_toml(exclude_newer: &ExcludeNewerConfig) -> String {
    toml::Value::try_from(exclude_newer)
        .expect("an exclude-newer configuration is always valid TOML")
        .to_string()
}

/// The strategy for that will be used for pinning a version of a package.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, Copy, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum PinningStrategy {
    /// Default semver strategy e.g. `1.2.3` becomes `>=1.2.3, <2` but `0.1.0`
    /// becomes `>=0.1.0, <0.2`
    #[default]
    Semver,
    /// Pin the latest minor e.g. `1.2.3` becomes `>=1.2.3, <1.3`
    Minor,
    /// Pin the latest major e.g. `1.2.3` becomes `>=1.2.3, <2`
    Major,
    /// Pin to the latest version or higher. e.g. `1.2.3` becomes `>=1.2.3`
    LatestUp,
    /// Pin the version chosen by the solver. e.g. `1.2.3` becomes `==1.2.3`
    // Adding "Version" to the name for future extendability.
    ExactVersion,
    /// No pinning, keep the requirement empty. e.g. `1.2.3` becomes `*`
    // Calling it no-pin to make it simple to type, as other option was pin-unconstrained.
    NoPin,
}
impl FromStr for PinningStrategy {
    type Err = serde::de::value::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::deserialize(s.into_deserializer())
    }
}

impl PinningStrategy {
    /// Given a set of versions, determines the best version constraint to use
    /// that captures all of them based on the strategy.
    pub fn determine_version_constraint<'a>(
        self,
        versions: impl IntoIterator<Item = &'a Version> + Clone,
    ) -> Option<VersionSpec> {
        let (min_version, max_version) = versions.clone().into_iter().minmax().into_option()?;
        let lower_bound = min_version.clone();
        let num_segments = max_version.segment_count();

        let constraint = match self {
            Self::ExactVersion => VersionSpec::Group(
                LogicalOperator::Or,
                versions
                    .into_iter()
                    .dedup()
                    .map(|v| VersionSpec::Exact(EqualityOperator::Equals, v.clone()))
                    .collect(),
            ),
            Self::Major => {
                let upper_bound = max_version
                    .clone()
                    .pop_segments(num_segments.saturating_sub(1))
                    .unwrap_or(max_version.to_owned())
                    .bump(VersionBumpType::Major)
                    .ok()?;
                VersionSpec::Group(
                    LogicalOperator::And,
                    vec![
                        VersionSpec::Range(RangeOperator::GreaterEquals, lower_bound),
                        VersionSpec::Range(RangeOperator::Less, upper_bound),
                    ],
                )
            }
            Self::Minor => {
                let upper_bound = max_version
                    .clone()
                    .pop_segments(num_segments.saturating_sub(2))
                    .unwrap_or(max_version.to_owned())
                    .bump(VersionBumpType::Minor)
                    .ok()?;
                VersionSpec::Group(
                    LogicalOperator::And,
                    vec![
                        VersionSpec::Range(RangeOperator::GreaterEquals, lower_bound),
                        VersionSpec::Range(RangeOperator::Less, upper_bound),
                    ],
                )
            }
            Self::LatestUp => VersionSpec::Range(RangeOperator::GreaterEquals, lower_bound),
            Self::NoPin => VersionSpec::Any,
            Self::Semver => {
                // Pin the first left most non-zero segment for the upperbound
                let mut left_most_non_zero_offset = None;
                for (index, segment) in max_version.segments().enumerate() {
                    if !segment.is_zero() {
                        left_most_non_zero_offset = Some(index);
                        break;
                    }
                }
                let upper_bound = max_version
                    .with_segments(
                        0..=left_most_non_zero_offset.unwrap_or(max_version.segment_count()),
                    )
                    .unwrap_or(max_version.clone())
                    .bump(VersionBumpType::Last)
                    .ok()?;
                VersionSpec::Group(
                    LogicalOperator::And,
                    vec![
                        VersionSpec::Range(RangeOperator::GreaterEquals, lower_bound),
                        VersionSpec::Range(RangeOperator::Less, upper_bound),
                    ],
                )
            }
        };
        Some(constraint)
    }
}

// `RunPostLinkScripts` now lives in `rattler_config`. Re-exported so
// `pixi_config::RunPostLinkScripts` remains a valid path for external
// crates (pixi_core, pixi_global).
pub use rattler_config::config::run_post_link_scripts::RunPostLinkScripts;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    #[serde(default)]
    #[serde(alias = "default_channels")] // BREAK: remove to stop supporting snake_case alias
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub default_channels: Vec<NamedChannelOrUrl>,

    /// Path to the file containing the authentication token.
    #[serde(default)]
    #[serde(alias = "authentication_override_file")] // BREAK: remove to stop supporting snake_case alias
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication_override_file: Option<PathBuf>,

    /// If set to true, pixi will not verify the TLS certificate of the server.
    #[serde(default)]
    #[serde(alias = "tls_no_verify")] // BREAK: remove to stop supporting snake_case alias
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_no_verify: Option<bool>,

    /// Which TLS root certificates to use for HTTPS connections.
    // TODO(rattler-config): promote — TLS root cert selection is a
    // generic HTTPS knob, not pixi-specific. rattler_config now ships a
    // `TlsRootCerts` enum (config::tls) we could re-export.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_root_certs: Option<TlsRootCerts>,

    /// If set to true, pixi will not access the network and only use locally
    /// cached data. Operations that require data that is not cached will fail.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,

    #[serde(default)]
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub mirrors: HashMap<Url, Vec<Url>>,

    /// Dependency Pinning strategy used for dependency modification through
    /// automated logic like `pixi add`
    // TODO(rattler-config): promote — useful for any tool that
    // adds/updates conda deps. rattler_config does not model this yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinning_strategy: Option<PinningStrategy>,

    /// The `exclude-newer` configuration that `pixi init` writes into new
    /// workspaces, `pixi global` into a new global manifest, and that
    /// `pixi exec` solves with. It never applies to an existing workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_newer: Option<ExcludeNewerConfig>,

    #[serde(skip)]
    #[serde(alias = "loaded_from")] // BREAK: remove to stop supporting snake_case alias
    pub loaded_from: Vec<PathBuf>,

    #[serde(skip, default = "default_channel_config")]
    pub channel_config: ChannelConfig,

    /// Configuration for repodata fetching.
    #[serde(alias = "repodata_config")] // BREAK: remove to stop supporting snake_case alias
    #[serde(default, skip_serializing_if = "RepodataConfig::is_empty")]
    pub repodata_config: RepodataConfig,

    /// Ordered cache layers and their validation policy.
    #[serde(default, skip_serializing_if = "PackageCacheConfig::is_default")]
    pub package_cache: PackageCacheConfig,

    /// Options for the channels `pixi publish` indexes, with per-channel
    /// overrides keyed by channel URL or path.
    #[serde(default, skip_serializing_if = "IndexConfig::is_empty")]
    pub index_config: IndexConfig,

    /// Configuration for PyPI packages.
    #[serde(default)]
    #[serde(skip_serializing_if = "PyPIConfig::is_default")]
    pub pypi_config: PyPIConfig,

    /// Configuration for S3.
    #[serde(default)]
    #[serde(skip_serializing_if = "S3OptionsMap::is_empty")]
    pub s3_options: S3OptionsMap,

    /// The option to specify the directory where detached environments are
    /// stored. When using 'true', it defaults to the cache directory.
    /// When using a path, it uses the specified path.
    /// When using 'false', it disables detached environments, meaning it moves
    /// it back to the .pixi folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detached_environments: Option<DetachedEnvironments>,

    /// Shell-specific configuration
    #[serde(default)]
    #[serde(skip_serializing_if = "ShellConfig::is_default")]
    pub shell: ShellConfig,

    /// Experimental features that can be enabled.
    #[serde(default)]
    #[serde(skip_serializing_if = "ExperimentalConfig::is_default")]
    pub experimental: ExperimentalConfig,

    /// Consent decisions and the timeout for channel-registered virtual
    /// package detectors. Shared with every rattler-based tool.
    #[serde(default)]
    #[serde(skip_serializing_if = "VirtualPackageDetectorsConfig::is_default")]
    pub virtual_package_detectors: VirtualPackageDetectorsConfig,

    /// Concurrency configuration for pixi
    #[serde(default)]
    #[serde(skip_serializing_if = "ConcurrencyConfig::is_default")]
    pub concurrency: ConcurrencyConfig,

    /// Run the post link scripts
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_post_link_scripts: Option<RunPostLinkScripts>,

    /// If set to false, symbolic links will not be used during package installation.
    // TODO(rattler-config): promote — package-install link strategy is
    // not pixi-specific. rattler_config now ships `LinkConfig`
    // (config::link_config) grouping these three flags.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_symbolic_links: Option<bool>,

    /// If set to false, hard links will not be used during package installation.
    // TODO(rattler-config): promote — see `LinkConfig` above.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_hard_links: Option<bool>,

    /// If set to false, ref links (copy-on-write) will not be used during package installation.
    // TODO(rattler-config): promote — see `LinkConfig` above.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ref_links: Option<bool>,

    /// Https/Http proxy configuration for pixi
    #[serde(default)]
    #[serde(skip_serializing_if = "ProxyConfig::is_default")]
    pub proxy_config: ProxyConfig,

    /// Build configuration for pixi and rattler-build
    #[serde(default)]
    #[serde(skip_serializing_if = "BuildConfig::is_default")]
    pub build: BuildConfig,

    /// The platform to use when installing tools.
    ///
    /// When running on certain platforms, you might want to install build
    /// backends and other tools for a different platform than the current one.
    /// Using this field, you can specify the platform that is used to install
    /// these types of tools.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_platform: Option<Subdir>,

    /// Per-cache directory configuration. Lets users redirect specific
    /// caches (conda packages, repodata, pypi mapping, etc.) to different
    /// locations — useful on HPC where the package cache should live on a
    /// shared filesystem but transient caches should stay node-local.
    #[serde(default)]
    #[serde(skip_serializing_if = "CacheConfig::is_default")]
    pub cache: CacheConfig,

    //////////////////////
    // Deprecated fields //
    //////////////////////
    #[serde(default)]
    #[serde(alias = "change_ps1")] // BREAK: remove to stop supporting snake_case alias
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_ps1: Option<bool>,

    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_activate: Option<bool>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_channels: Vec::new(),
            authentication_override_file: None,
            tls_no_verify: None,
            tls_root_certs: None,
            offline: None,
            mirrors: HashMap::new(),
            loaded_from: Vec::new(),
            channel_config: default_channel_config(),
            repodata_config: RepodataConfig::default(),
            package_cache: PackageCacheConfig::default(),
            index_config: IndexConfig::default(),
            pypi_config: PyPIConfig::default(),
            s3_options: S3OptionsMap::default(),
            detached_environments: None,
            pinning_strategy: None,
            exclude_newer: None,
            shell: ShellConfig::default(),
            experimental: ExperimentalConfig::default(),
            virtual_package_detectors: VirtualPackageDetectorsConfig::default(),
            concurrency: ConcurrencyConfig::default(),
            run_post_link_scripts: None,
            allow_symbolic_links: None,
            allow_hard_links: None,
            allow_ref_links: None,
            proxy_config: ProxyConfig::default(),
            build: BuildConfig::default(),
            tool_platform: None,
            cache: CacheConfig::default(),

            // Deprecated fields
            change_ps1: None,
            force_activate: None,
        }
    }
}

/// Pixi's tool-specific extension of [`rattler_config::config::ConfigBase`],
/// which lets shared configuration files be parsed as `ConfigBase<Config>`.
impl rattler_config::config::Config for Config {
    fn merge_config(self, other: &Self) -> Result<Self, rattler_config::config::MergeError> {
        Ok(Config::merge_config(self, other.clone()))
    }

    fn validate(&self) -> Result<(), rattler_config::config::ValidationError> {
        Config::validate(self)
            .map_err(|e| rattler_config::config::ValidationError::Invalid(e.to_string()))
    }

    fn keys(&self) -> Vec<String> {
        self.get_keys().iter().map(|s| (*s).to_string()).collect()
    }
}

/// Folds the keys shared by all rattler-based tools into pixi's own layering.
///
/// Keys pixi does not model are dropped silently: a shared file serves every
/// rattler-based tool, so a key meant for another one of them is not a
/// mistake.
impl From<CommonConfig> for Config {
    fn from(common: CommonConfig) -> Self {
        Self {
            default_channels: common.default_channels.unwrap_or_default(),
            authentication_override_file: common.authentication_override_file,
            tls_no_verify: common.tls_no_verify,
            tls_root_certs: common.tls_root_certs.map(|certs| match certs {
                rattler_config::config::tls::TlsRootCerts::Webpki => TlsRootCerts::Webpki,
                rattler_config::config::tls::TlsRootCerts::System => TlsRootCerts::System,
            }),
            mirrors: common.mirrors.into_iter().collect(),
            repodata_config: common.repodata_config,
            package_cache: common.package_cache,
            index_config: common.index_config,
            s3_options: common.s3_options,
            concurrency: common.concurrency,
            proxy_config: common.proxy_config,
            build: common.build,
            run_post_link_scripts: common.run_post_link_scripts,
            allow_symbolic_links: common.allow_symbolic_links,
            allow_hard_links: common.allow_hard_links,
            allow_ref_links: common.allow_ref_links,
            exclude_newer: common.exclude_newer,
            virtual_package_detectors: normalize_detector_consent(common.virtual_package_detectors),
            ..Default::default()
        }
    }
}

/// Warn about a proxy configuration that will not take effect: non-proxy
/// hosts without a proxy to apply them to, or a proxy that the environment
/// overrides.
fn warn_about_proxy_config(config: &Config) {
    if config.proxy_config.https.is_none() && config.proxy_config.http.is_none() {
        if !config.proxy_config.non_proxy_hosts.is_empty() {
            tracing::warn!(
                "proxy-config.non-proxy-hosts is not empty but will be ignored, as no https or http config is set."
            )
        }
    } else if *USE_PROXY_FROM_ENV {
        let config_no_proxy =
            Some(config.proxy_config.non_proxy_hosts.iter().join(",")).filter(|v| !v.is_empty());
        if (*ENV_HTTPS_PROXY).as_deref() != config.proxy_config.https.as_ref().map(Url::as_str)
            || (*ENV_HTTP_PROXY).as_deref() != config.proxy_config.http.as_ref().map(Url::as_str)
            || *ENV_NO_PROXY != config_no_proxy
        {
            tracing::info!("proxy configs are overridden by proxy environment vars.")
        }
    }
}

/// Emit a deprecation warning when a config layer (file, CLI flag, or env var)
/// sets `tls-root-certs` to one of the deprecated spellings.
///
/// `source` is included in the message so users can find where the bad value
/// came from. Pass `None` for non-file sources (CLI / env).
fn warn_deprecated_tls_root_certs(value: Option<TlsRootCerts>, source: Option<&str>) {
    #[allow(deprecated)]
    let (old, advice): (&str, String) = match value {
        Some(TlsRootCerts::LegacyNative) => (
            "tls-root-certs = \"native\"",
            format!(
                "rename to '{}'",
                console::style("tls-root-certs = \"system\"").green()
            ),
        ),
        Some(TlsRootCerts::All) => (
            "tls-root-certs = \"all\"",
            format!(
                "merging webpki and system roots is no longer supported. \
                 Pick one of '{}' or '{}', or set {} / {}. \
                 The value falls back to 'system' for now.",
                console::style("webpki").green(),
                console::style("system").green(),
                console::style("SSL_CERT_FILE").green(),
                console::style("SSL_CERT_DIR").green(),
            ),
        ),
        _ => return,
    };
    let msg = format!("'{}' is deprecated: {advice}", console::style(old).red(),);
    match source {
        Some(src) => tracing::warn!("In '{}': {msg}", console::style(src).bold()),
        None => tracing::warn!("{msg}"),
    }
}

impl From<ConfigCli> for Config {
    fn from(cli: ConfigCli) -> Self {
        Self {
            offline: cli.offline,
            authentication_override_file: cli.auth_file,
            pypi_config: cli
                .pypi_keyring_provider
                .map(|val| PyPIConfig::default().with_keyring(val))
                .unwrap_or_default(),
            detached_environments: None,
            concurrency: ConcurrencyConfig {
                solves: cli
                    .concurrent_solves
                    .unwrap_or(ConcurrencyConfig::default().solves),
                downloads: cli
                    .concurrent_downloads
                    .unwrap_or(ConcurrencyConfig::default().downloads),
            },
            tool_platform: None,
            run_post_link_scripts: if cli.run_post_link_scripts {
                Some(RunPostLinkScripts::Insecure)
            } else {
                None
            },
            experimental: ExperimentalConfig {
                use_environment_activation_cache: if cli.use_environment_activation_cache {
                    Some(true)
                } else {
                    None
                },
                conda_script: None,
            },
            pinning_strategy: cli.pinning_strategy,
            allow_symbolic_links: cli.no_symbolic_links.then_some(false),
            allow_hard_links: cli.no_hard_links.then_some(false),
            allow_ref_links: cli.no_ref_links.then_some(false),
            ..Config::from(cli.tls)
        }
    }
}

impl From<Config> for rattler_repodata_gateway::ChannelConfig {
    fn from(config: Config) -> Self {
        rattler_repodata_gateway::ChannelConfig::from(&config)
    }
}

impl From<&Config> for rattler_repodata_gateway::ChannelConfig {
    fn from(config: &Config) -> Self {
        // In offline mode repodata may only come from the local cache,
        // regardless of whether it is stale. A shard the cache never held
        // then means "no local candidates", not a broken channel, so the
        // solver can report the missing package against the offline
        // restriction.
        let offline = config.offline();
        let cache_action = if offline {
            CacheAction::ForceCacheOnly
        } else {
            CacheAction::default()
        };

        let repodata_config = &config.repodata_config;
        let default =
            repodata_channel_to_source(repodata_config.default.clone(), cache_action, offline);

        let per_channel = repodata_config
            .per_channel
            .iter()
            .map(|(url, config)| {
                (
                    url.clone(),
                    repodata_channel_to_source(
                        config.merge(repodata_config.default.clone()),
                        cache_action,
                        offline,
                    ),
                )
            })
            .collect();

        rattler_repodata_gateway::ChannelConfig {
            default,
            per_channel,
        }
    }
}

#[derive(Clone, Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct ShellConfig {
    /// The option to disable the environment activation cache
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_activate: Option<bool>,

    /// Whether to source completion scripts from the environment or not.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    source_completion_scripts: Option<bool>,

    /// If set to true, pixi will set the PS1 environment variable to a custom
    /// value.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_ps1: Option<bool>,
}

impl ShellConfig {
    pub fn merge(self, other: Self) -> Self {
        Self {
            force_activate: other.force_activate.or(self.force_activate),
            source_completion_scripts: other
                .source_completion_scripts
                .or(self.source_completion_scripts),
            change_ps1: other.change_ps1.or(self.change_ps1),
        }
    }

    pub fn is_default(&self) -> bool {
        self.force_activate.is_none()
            && self.source_completion_scripts.is_none()
            && self.change_ps1.is_none()
    }

    pub fn source_completion_scripts(&self) -> bool {
        self.source_completion_scripts.unwrap_or(true)
    }
}

// `ProxyConfig` now lives in `rattler_config`. Re-exported for
// back-compat. Note: rattler's `Default::default()` reads `HTTP_PROXY`
// / `HTTPS_PROXY` / `NO_PROXY` env vars into the struct, whereas
// pixi's old `Default` was empty. The local `ENV_*_PROXY` / `USE_PROXY_FROM_ENV`
// statics below are kept because `get_proxies()` and the load-time
// warning still consult env vars directly to decide whether to defer
// to reqwest's own env-var handling. We end up reading the env twice
// per process (once cached in rattler, once cached here) — acceptable.
pub use rattler_config::config::proxy::ProxyConfig;
pub use rattler_config::config::virtual_package_detectors::{
    DetectorDecision, VirtualPackageDetectorsConfig,
};

/// Merges detector configuration so that `other` wins for the timeout, while a
/// `deny` for a channel wins over an `allow` from any other layer. A
/// repository configuration can therefore authorize detectors, but never
/// override a user's explicit refusal.
fn merge_virtual_package_detectors(
    mut base: VirtualPackageDetectorsConfig,
    other: &VirtualPackageDetectorsConfig,
) -> VirtualPackageDetectorsConfig {
    base = normalize_detector_consent(base);
    base.timeout_seconds = other.timeout_seconds.or(base.timeout_seconds);
    for (origin, decision) in &other.consent {
        let entry = base
            .consent
            .entry(consent_origin(origin))
            .or_insert(*decision);
        if *decision == DetectorDecision::Deny {
            *entry = DetectorDecision::Deny;
        }
    }
    base
}

fn normalize_detector_consent(
    mut config: VirtualPackageDetectorsConfig,
) -> VirtualPackageDetectorsConfig {
    config.consent = config.consent.into_iter().fold(
        indexmap::IndexMap::new(),
        |mut consent, (origin, decision)| {
            let entry = consent.entry(consent_origin(&origin)).or_insert(decision);
            if decision == DetectorDecision::Deny {
                *entry = DetectorDecision::Deny;
            }
            consent
        },
    );
    config
}

// `BuildConfig` and `PackageFormatAndCompression` now live in
// `rattler_config`. Re-exported so external paths keep compiling.
pub use rattler_config::config::build::{BuildConfig, PackageFormatAndCompression};

#[derive(thiserror::Error, miette::Diagnostic, Debug)]
pub enum ConfigError {
    #[error("no file was found at {0}")]
    FileNotFound(PathBuf),
    #[error("failed to read config file")]
    ReadError(#[source] std::io::Error),
    #[error("ignoring system-wide config file")]
    #[diagnostic(help("only an administrator may create or modify a system-wide config file"))]
    Untrusted(#[source] SystemConfigError),
    #[error("failed to parse config file '{}'", .1.display())]
    #[diagnostic(help("{FIX_CONFIG_HELP}"))]
    ParseError(#[source] ParseConfigError, PathBuf),
    #[error("invalid config file '{}'", .1.display())]
    #[diagnostic(help("{FIX_CONFIG_HELP}"))]
    ValidationError(#[source] ConfigValidationError, PathBuf),
}

const FIX_CONFIG_HELP: &str = "fix the file with `pixi config edit`, or remove the invalid key with `pixi config unset <key>`";

#[derive(thiserror::Error, miette::Diagnostic, Debug)]
pub enum ConfigValidationError {
    #[error(transparent)]
    Path(#[from] ConfigPathError),
    #[error(transparent)]
    SharedConfig(#[from] rattler_config::config::ValidationError),
}

#[derive(thiserror::Error, miette::Diagnostic, Debug)]
pub enum ParseConfigError {
    #[error(transparent)]
    Toml(#[from] toml_edit::de::Error),
    #[error(transparent)]
    SharedToml(#[from] toml::de::Error),
    #[error(transparent)]
    Path(#[from] ConfigPathError),
}

#[derive(thiserror::Error, miette::Diagnostic, Debug)]
pub enum SetConfigError {
    #[error("Unknown key: {}\nSupported keys:\n\t{supported_keys}", console::style(key).red())]
    UnknownKey { key: String, supported_keys: String },
    #[error("invalid value for `{key}`")]
    InvalidValue {
        key: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("`{key}` requires a value")]
    MissingValue { key: String },
    #[error("The `{key}` field is deprecated. Please use the `shell.{key}` field instead.")]
    Deprecated { key: String },
    #[error(transparent)]
    Path(#[from] ConfigPathError),
    #[error("{0}")]
    DetectorConsent(String),
}

fn invalid_value<E: std::error::Error + Send + Sync + 'static>(
    key: &str,
) -> impl FnOnce(E) -> SetConfigError + '_ {
    move |source| SetConfigError::InvalidValue {
        key: key.to_string(),
        source: Box::new(source),
    }
}

impl SetConfigError {
    /// The error of `rattler_config` editing the key `key` inside
    /// `exclude-newer`. An invalid value keeps only its source, as
    /// `rattler_config` repeats the source in its own message.
    pub fn from_exclude_newer_edit(
        key: &str,
        error: rattler_config::edit::ConfigEditError,
    ) -> Self {
        let source = match error {
            rattler_config::edit::ConfigEditError::InvalidValue { source, .. } => source,
            error => Box::new(error),
        };
        SetConfigError::InvalidValue {
            key: key.to_string(),
            source,
        }
    }
}

fn parse_opt<T: FromStr>(value: Option<String>, key: &str) -> Result<Option<T>, SetConfigError>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    value
        .map(|v| v.parse())
        .transpose()
        .map_err(invalid_value(key))
}

#[derive(thiserror::Error, miette::Diagnostic, Debug)]
pub enum SaveConfigError {
    #[error(transparent)]
    Serialize(#[from] toml_edit::ser::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Config {
    /// Constructs a new config that is optimized to be used in tests.
    ///
    /// This instance is optimized to provide the fastest experience for tests.
    pub fn for_tests() -> Self {
        let mut config = Config::default();
        // Use prefix.dev as the default channel alias
        config.channel_config.channel_alias = Url::parse("https://prefix.dev").unwrap().into();

        // Use conda-forge as the default channel
        config.default_channels = vec![NamedChannelOrUrl::Name("conda-forge".into())];

        // Enable sharded repodata by default.
        config.repodata_config.default.disable_sharded = Some(false);

        // HACK: Use win-64 as the default tool platform if currently running on
        // win-arm64. This is a workaround for the fact that we don't have a
        // good win-arm64 toolchain yet.
        if Subdir::current().expect("pixi runs on a known conda platform") == Subdir::WinArm64 {
            config.tool_platform = Some(Subdir::Win64);
        }

        config
    }

    /// Parse the given toml string and return a Config instance.
    ///
    /// # Returns
    ///
    /// The parsed config, and the unused keys
    ///
    /// # Errors
    ///
    /// Parsing errors
    #[inline]
    pub fn from_toml(
        toml: &str,
        source_path: Option<&Path>,
    ) -> Result<(Config, Set<String>), ParseConfigError> {
        let de = toml_edit::de::Deserializer::from_str(toml)?;

        // Deserialize the config and collect unused keys
        let mut unused_keys = Set::new();
        let mut config: Config = serde_ignored::deserialize(de, |path| {
            unused_keys.insert(path.to_string());
        })?;
        config.virtual_package_detectors =
            normalize_detector_consent(config.virtual_package_detectors);

        fn create_deprecation_warning(old: &str, new: &str, source_path: Option<&Path>) {
            let msg = format!(
                "Please replace '{}' with '{}', the field is deprecated and will be removed in a future release.",
                console::style(old).red(),
                console::style(new).green()
            );
            match source_path {
                Some(path) => {
                    tracing::warn!("In '{}': {}", console::style(path.display()).bold(), msg,)
                }
                None => tracing::warn!("{}", msg),
            }
        }

        if config.change_ps1.is_some() {
            create_deprecation_warning("change-ps1", "shell.change-ps1", source_path);
            config.shell.change_ps1 = config.change_ps1;
        }

        if config.force_activate.is_some() {
            create_deprecation_warning("force-activate", "shell.force-activate", source_path);
            config.shell.force_activate = config.force_activate;
        }

        warn_deprecated_tls_root_certs(
            config.tls_root_certs,
            source_path.map(|p| p.display().to_string()).as_deref(),
        );

        // Expand `~` in every [cache] path, matching how the top-level
        // `detached-environments` field is handled. Validation that the
        // expanded paths are absolute happens in `Config::validate`.
        config.cache.expand_paths()?;

        Ok((config, unused_keys))
    }

    /// Load the config from the given path.
    ///
    /// # Returns
    ///
    /// The loaded config
    ///
    /// # Errors
    ///
    /// I/O errors or parsing errors
    pub fn from_path(path: &Path) -> Result<Config, ConfigError> {
        Self::from_location(&ConfigLocation {
            path: ConfigPath::User(path.to_path_buf()),
            layer: ConfigLayer::Tool,
        })
    }

    /// Load the configuration file at `location`, parsed according to its
    /// layer.
    ///
    /// # Errors
    ///
    /// I/O errors, parsing errors, or [`ConfigError::Untrusted`] for a
    /// system-wide file that other users than administrators can modify
    fn from_location(location: &ConfigLocation) -> Result<Config, ConfigError> {
        let path = location.path.as_path();
        tracing::debug!("Loading config from {}", path.display());
        let content = match &location.path {
            ConfigPath::User(user) => fs_err::read_to_string(user),
            ConfigPath::System(system) => match system.read_trusted() {
                Ok(content) => Ok(content),
                Err(SystemConfigError::Io(error)) => Err(error),
                Err(error @ SystemConfigError::Untrusted { .. }) => {
                    return Err(ConfigError::Untrusted(error));
                }
            },
        };
        let content = content.map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                ConfigError::FileNotFound(path.to_path_buf())
            }
            _ => ConfigError::ReadError(error),
        })?;
        match location.layer {
            ConfigLayer::Shared => Self::parse_shared(&content, path),
            ConfigLayer::Tool => Self::parse_tool(&content, path),
        }
    }

    fn parse_tool(s: &str, path: &Path) -> Result<Config, ConfigError> {
        let (mut config, unused_keys) = Config::from_toml(s, Some(path))
            .map_err(|e| ConfigError::ParseError(e, path.to_path_buf()))?;

        if !unused_keys.is_empty() {
            tracing::warn!(
                "Ignoring '{}' in {}",
                console::style(
                    unused_keys
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
                .yellow(),
                path.display()
            );
        }

        config.loaded_from.push(path.to_path_buf());
        tracing::debug!("Loaded config from: {}", path.display());

        config
            .validate()
            .map_err(|e| ConfigError::ValidationError(e, path.to_path_buf()))?;

        warn_about_proxy_config(&config);

        Ok(config)
    }

    /// Load a shared configuration file, one that every rattler-based tool
    /// reads (see [`rattler_config::locations::ConfigLayer::Shared`]).
    ///
    /// Only the keys shared by all rattler-based tools are honored. Anything
    /// else is ignored with a warning, even a key pixi would accept in its
    /// own files, so that a shared file means the same thing to every tool.
    ///
    /// # Returns
    ///
    /// The common keys of the shared file, folded into a [`Config`]
    ///
    /// # Errors
    ///
    /// I/O errors or parsing errors
    pub fn from_shared_path(path: &Path) -> Result<Config, ConfigError> {
        Self::from_location(&ConfigLocation {
            path: ConfigPath::User(path.to_path_buf()),
            layer: ConfigLayer::Shared,
        })
    }

    fn parse_shared(s: &str, path: &Path) -> Result<Config, ConfigError> {
        let (base, unused_keys) = ConfigBase::<Config>::from_toml_str_shared(s)
            .map_err(|e| ConfigError::ParseError(e.into(), path.to_path_buf()))?;

        // `rattler_config` folds the deprecated `tls-root-certs` spellings
        // into `system`, so read back what was actually written to keep
        // warning about them.
        if let Ok(document) = s.parse::<toml_edit::DocumentMut>()
            && let Some(spelling) = document
                .get("tls-root-certs")
                .and_then(|item| item.as_str())
            && let Ok(certs) = TlsRootCerts::from_str(spelling)
        {
            warn_deprecated_tls_root_certs(Some(certs), Some(&path.display().to_string()));
        }

        if !unused_keys.is_empty() {
            tracing::warn!(
                "Ignoring '{}' in {}: not a key of the shared configuration",
                console::style(
                    unused_keys
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
                .yellow(),
                path.display()
            );
        }

        let mut config = Config::from(base.common);
        config.loaded_from.push(path.to_path_buf());
        tracing::debug!("Loaded shared config from: {}", path.display());

        config
            .validate()
            .map_err(|e| ConfigError::ValidationError(e, path.to_path_buf()))?;

        warn_about_proxy_config(&config);

        Ok(config)
    }

    /// Try to load the system config file from the system path.
    ///
    /// # Returns
    ///
    /// The loaded system config
    ///
    /// # Errors
    ///
    /// I/O errors or parsing errors
    pub fn try_load_system() -> Result<Config, ConfigError> {
        Self::from_location(&ConfigLocation {
            path: ConfigPath::System(config_path_system()),
            layer: ConfigLayer::Tool,
        })
    }

    /// Load the system-wide config layer: the shared file with the pixi file
    /// merged on top, see [`system_config_locations`]. Files that fail to
    /// load are logged and skipped.
    ///
    /// # Returns
    ///
    /// The loaded system config
    pub fn load_system() -> Config {
        merge_locations(system_config_locations(), true).unwrap_or_default()
    }

    /// Validate the config file.
    pub fn validate(&self) -> Result<(), ConfigValidationError> {
        // Validate the detached environments directory is set correctly
        if let Some(detached_environments) = self.detached_environments.as_ref() {
            detached_environments.validate()?
        }

        // Validate that all configured [cache] paths are absolute.
        self.cache.validate()?;
        rattler_config::config::Config::validate(&self.package_cache)?;
        rattler_config::config::Config::validate(&self.virtual_package_detectors)?;

        Ok(())
    }

    /// Load the global (system + user-level) config layer using the given
    /// source.
    ///
    /// - [`GlobalConfigSource::None`]: return [`Config::default`].
    /// - [`GlobalConfigSource::File`]: load only that file.
    /// - [`GlobalConfigSource::Search`]: merge every location reported by
    ///   [`config_search_locations`], lowest precedence first. Shared files
    ///   may only contain the keys shared by all rattler-based tools, see
    ///   [`Config::from_shared_path`]. This case is cached process-wide
    ///   because the underlying files are env-independent.
    ///
    /// The project-local `<project>/.pixi/config.toml` layer that
    /// [`Config::try_load_with`] adds on top is unaffected.
    ///
    /// # Errors
    ///
    /// Any config file that exists but fails to load.
    pub fn try_load_global_with(source: &GlobalConfigSource) -> Result<Config, ConfigError> {
        // Cache only the default search-the-disk layers; non-default sources
        // (--no-config / --config-file) are per-invocation and can vary.
        static SEARCH_LAYERS: OnceLock<Config> = OnceLock::new();

        let file_layers = match source {
            GlobalConfigSource::None => Config::default(),
            GlobalConfigSource::File(path) => Config::from_path(path)?,
            GlobalConfigSource::Search => match SEARCH_LAYERS.get() {
                Some(config) => config.clone(),
                None => {
                    let config = merge_locations(config_search_locations(), false)?;
                    SEARCH_LAYERS.get_or_init(|| config).clone()
                }
            },
        };
        Ok(with_env_defaults(file_layers))
    }

    /// Like [`Config::try_load_global_with`], but files that fail to load are
    /// logged and skipped, so `pixi config` can still repair them.
    pub fn load_global_with(source: &GlobalConfigSource) -> Config {
        let file_layers = match source {
            GlobalConfigSource::None => Config::default(),
            GlobalConfigSource::File(path) => Config::from_path(path).unwrap_or_else(|e| {
                log_skipped(e);
                Config::default()
            }),
            GlobalConfigSource::Search => {
                merge_locations(config_search_locations(), true).unwrap_or_default()
            }
        };
        with_env_defaults(file_layers)
    }

    /// Load the global config layer using the default search behavior.
    pub fn try_load_global() -> Result<Config, ConfigError> {
        Self::try_load_global_with(&GlobalConfigSource::Search)
    }

    /// Like [`Config::try_load_global`], but files that fail to load are
    /// logged and skipped.
    pub fn load_global() -> Config {
        Self::load_global_with(&GlobalConfigSource::Search)
    }

    /// Load the global config and layer the given cli config on top of it.
    pub fn try_with_cli_config(cli: &ConfigCli) -> Result<Config, ConfigError> {
        Ok(Self::try_load_global()?.merge_config(cli.clone().into()))
    }

    /// Loads global configuration and merges `<project>/.pixi/config.toml` on top.
    ///
    /// # Errors
    ///
    /// Any config file that exists but fails to load.
    pub fn try_load_with(
        project_root: &Path,
        source: &GlobalConfigSource,
    ) -> Result<Config, ConfigError> {
        let config = Self::try_load_global_with(source)?;
        match Self::from_path(&local_config_path(project_root)) {
            Ok(local) => Ok(config.merge_config(local)),
            Err(ConfigError::FileNotFound(_)) => Ok(config),
            Err(e) => Err(e),
        }
    }

    /// Like [`Config::try_load_with`], but files that fail to load are logged
    /// and skipped.
    pub fn load_with(project_root: &Path, source: &GlobalConfigSource) -> Config {
        let config = Self::load_global_with(source);
        match Self::from_path(&local_config_path(project_root)) {
            Ok(local) => config.merge_config(local),
            Err(ConfigError::FileNotFound(_)) => config,
            Err(e) => {
                log_skipped(e);
                config
            }
        }
    }

    /// Load the config from the given path (project root) using the default
    /// global search.
    pub fn try_load(project_root: &Path) -> Result<Config, ConfigError> {
        Self::try_load_with(project_root, &GlobalConfigSource::Search)
    }

    // Get all possible keys of the configuration
    pub fn get_keys(&self) -> &[&str] {
        &[
            "authentication-override-file",
            "build",
            "build.package-format",
            "cache",
            "cache.build-tool-environments",
            "cache.conda-packages",
            "cache.detached-environments",
            "cache.virtual-package-detectors",
            "cache.exec-environments",
            "cache.netfs-redirect",
            "cache.pypi-mapping",
            "cache.pypi-wheels",
            "cache.repodata",
            "cache.root",
            "concurrency",
            "concurrency.downloads",
            "concurrency.solves",
            "default-channels",
            "detached-environments",
            "exclude-newer",
            "exclude-newer.cutoff",
            "exclude-newer.exemptions",
            "exclude-newer.exemptions.<package>",
            "exclude-newer.exemptions.<package>.<field>",
            "experimental",
            "experimental.conda-script",
            "experimental.use-environment-activation-cache",
            "index-config",
            "index-config.base-url",
            "index-config.write-shards",
            "index-config.write-zst",
            "mirrors",
            "offline",
            "package-cache",
            "package-cache.layers",
            "package-cache.validation",
            "pinning-strategy",
            "proxy-config",
            "proxy-config.http",
            "proxy-config.https",
            "proxy-config.non-proxy-hosts",
            "pypi-config",
            "pypi-config.allow-insecure-host",
            "pypi-config.extra-index-urls",
            "pypi-config.index-url",
            "pypi-config.keyring-provider",
            "repodata-config",
            "repodata-config.disable-bzip2",
            "repodata-config.disable-sharded",
            "repodata-config.disable-zstd",
            "run-post-link-scripts",
            "allow-symbolic-links",
            "allow-hard-links",
            "allow-ref-links",
            "s3-options",
            "s3-options.<bucket>",
            "s3-options.<bucket>.endpoint-url",
            "s3-options.<bucket>.addressing-style",
            "s3-options.<bucket>.region",
            "shell",
            "shell.change-ps1",
            "shell.force-activate",
            "shell.source-completion-scripts",
            "tls-no-verify",
            "tls-root-certs",
            "tool-platform",
            "virtual-package-detectors",
            "virtual-package-detectors.timeout-seconds",
            "virtual-package-detectors.consent",
            "virtual-package-detectors.consent.<origin>",
        ]
    }

    /// Metadata for every configuration key, parallel to [`Self::get_keys`].
    pub fn describe_keys(&self) -> &'static [ConfigOptionDescription] {
        CONFIG_OPTION_DESCRIPTIONS
    }

    /// Merge the `other` config into `self`.
    /// The `other` config will have higher priority
    #[must_use]
    pub fn merge_config(mut self, mut other: Config) -> Self {
        // Brought in for the trait methods on rattler_config types
        // (e.g. ConcurrencyConfig::merge_config).
        use rattler_config::config::Config as _;

        self.mirrors.extend(other.mirrors);
        other.loaded_from.extend(self.loaded_from);

        Self {
            default_channels: if other.default_channels.is_empty() {
                self.default_channels
            } else {
                other.default_channels
            },
            tls_no_verify: other.tls_no_verify.or(self.tls_no_verify),
            tls_root_certs: other.tls_root_certs.or(self.tls_root_certs),
            offline: other.offline.or(self.offline),
            authentication_override_file: other
                .authentication_override_file
                .or(self.authentication_override_file),
            // Extended self.mirrors with other.mirrors
            mirrors: self.mirrors,
            loaded_from: other.loaded_from,
            channel_config: if other.channel_config == default_channel_config() {
                self.channel_config
            } else {
                other.channel_config
            },
            repodata_config: self
                .repodata_config
                .merge_config(&other.repodata_config)
                .expect("RepodataConfig::merge_config is infallible"),
            package_cache: self
                .package_cache
                .merge_config(&other.package_cache)
                .expect("PackageCacheConfig::merge_config is infallible"),
            index_config: self
                .index_config
                .merge_config(&other.index_config)
                .expect("IndexConfig::merge_config is infallible"),
            pypi_config: self.pypi_config.merge(other.pypi_config),
            s3_options: S3OptionsMap(
                self.s3_options
                    .0
                    .into_iter()
                    .chain(other.s3_options.0)
                    .collect(),
            ),
            detached_environments: other.detached_environments.or(self.detached_environments),
            pinning_strategy: other.pinning_strategy.or(self.pinning_strategy),
            exclude_newer: other.exclude_newer.or(self.exclude_newer),
            shell: self.shell.merge(other.shell),
            experimental: self.experimental.merge(other.experimental),
            virtual_package_detectors: merge_virtual_package_detectors(
                self.virtual_package_detectors,
                &other.virtual_package_detectors,
            ),
            // Make other take precedence over self to allow for setting the value through the CLI
            concurrency: self
                .concurrency
                .merge_config(&other.concurrency)
                .expect("ConcurrencyConfig::merge_config is infallible"),
            run_post_link_scripts: other.run_post_link_scripts.or(self.run_post_link_scripts),
            allow_symbolic_links: other.allow_symbolic_links.or(self.allow_symbolic_links),
            allow_hard_links: other.allow_hard_links.or(self.allow_hard_links),
            allow_ref_links: other.allow_ref_links.or(self.allow_ref_links),

            proxy_config: self
                .proxy_config
                .merge_config(&other.proxy_config)
                .expect("ProxyConfig::merge_config is infallible"),
            build: self
                .build
                .merge_config(&other.build)
                .expect("BuildConfig::merge_config is infallible"),
            tool_platform: self.tool_platform.or(other.tool_platform),
            cache: self.cache.merge(other.cache),

            // Deprecated fields that we can ignore as we handle them inside `shell.` field
            change_ps1: None,
            force_activate: None,
        }
    }

    /// Retrieve the value for the default_channels field (defaults to the
    /// ["conda-forge"]).
    pub fn default_channels(&self) -> Vec<NamedChannelOrUrl> {
        if self.default_channels.is_empty() {
            consts::DEFAULT_CHANNELS.clone()
        } else {
            self.default_channels.clone()
        }
    }

    /// Retrieve the value for the tls_no_verify field (defaults to false).
    pub fn tls_no_verify(&self) -> bool {
        self.tls_no_verify.unwrap_or(false)
    }

    /// Whether pixi runs in offline mode (defaults to false).
    ///
    /// In offline mode pixi does not access the network and only uses locally
    /// cached data.
    pub fn offline(&self) -> bool {
        self.offline.unwrap_or(false)
    }

    /// The user-set `tls-root-certs` value, if any.
    ///
    /// Returns `None` when the field was not set in any config layer. The
    /// backend-aware fallback lives in `pixi_utils::reqwest::default_tls_root_certs`,
    /// since the choice depends on whether pixi is built against `native-tls`
    /// or `rustls` and this crate is feature-agnostic.
    pub fn tls_root_certs(&self) -> Option<TlsRootCerts> {
        self.tls_root_certs
    }

    /// Retrieve the value for the change_ps1 field (defaults to true).
    pub fn change_ps1(&self) -> bool {
        self.shell.change_ps1.unwrap_or(true)
    }

    /// Retrieve the value for the auth_file field.
    pub fn authentication_override_file(&self) -> Option<&PathBuf> {
        self.authentication_override_file.as_ref()
    }

    /// Returns the global channel configuration.
    ///
    /// This roots the channel configuration to the current directory. When
    /// working with a project though the channel configuration should be rooted
    /// in the project directory.
    pub fn global_channel_config(&self) -> &ChannelConfig {
        &self.channel_config
    }

    pub fn repodata_config(&self) -> &RepodataConfig {
        &self.repodata_config
    }

    pub fn pypi_config(&self) -> &PyPIConfig {
        &self.pypi_config
    }

    pub fn mirror_map(&self) -> &std::collections::HashMap<Url, Vec<Url>> {
        &self.mirrors
    }

    /// Retrieve the value for the target_environments_directory field.
    pub fn detached_environments(&self) -> DetachedEnvironments {
        self.detached_environments.clone().unwrap_or_default()
    }

    /// Resolve the detached-environments directory for this config, honoring
    /// this config's `[cache]` settings when the directory has to be derived.
    /// Returns `None` when detached-environments is disabled.
    #[expect(
        clippy::disallowed_types,
        reason = "typed together with the config refactor, see #6707"
    )]
    pub fn detached_environments_dir(&self) -> miette::Result<Option<PathBuf>> {
        self.detached_environments().path(&self.cache)
    }

    pub fn force_activate(&self) -> bool {
        self.shell.force_activate.unwrap_or(false)
    }

    pub fn experimental_activation_cache_usage(&self) -> bool {
        self.experimental.use_environment_activation_cache()
    }

    /// Whether `conda-script` files may run without `--experimental`.
    pub fn experimental_conda_script(&self) -> bool {
        self.experimental.conda_script()
    }

    /// Retrieve the value for the max_concurrent_solves field.
    pub fn max_concurrent_solves(&self) -> usize {
        self.concurrency.solves
    }

    /// Retrieve the value for the network_requests field.
    pub fn max_concurrent_downloads(&self) -> usize {
        self.concurrency.downloads
    }

    /// The platform to use to install tools.
    pub fn tool_platform(&self) -> Subdir {
        self.tool_platform
            .unwrap_or_else(|| Subdir::current().expect("pixi runs on a known conda platform"))
    }

    pub fn get_proxies(&self) -> reqwest::Result<Vec<Proxy>> {
        if (self.proxy_config.https.is_none() && self.proxy_config.http.is_none())
            || *USE_PROXY_FROM_ENV
        {
            return Ok(vec![]);
        }

        let config_no_proxy =
            Some(self.proxy_config.non_proxy_hosts.iter().join(",")).filter(|v| !v.is_empty());

        let mut result: Vec<Proxy> = Vec::new();
        let config_no_proxy: Option<NoProxy> =
            config_no_proxy.as_deref().and_then(NoProxy::from_string);

        if self.proxy_config.https == self.proxy_config.http {
            result.push(
                Proxy::all(
                    self.proxy_config
                        .https
                        .as_ref()
                        .expect("must be some")
                        .as_str(),
                )?
                .no_proxy(config_no_proxy),
            );
        } else {
            if let Some(url) = &self.proxy_config.http {
                result.push(Proxy::http(url.as_str())?.no_proxy(config_no_proxy.clone()));
            }
            if let Some(url) = &self.proxy_config.https {
                result.push(Proxy::https(url.as_str())?.no_proxy(config_no_proxy));
            }
        }

        Ok(result)
    }

    /// Modify this config with the given key and value
    ///
    /// # Note
    ///
    /// It is required to call `save()` to persist the changes.
    pub fn set(&mut self, key: &str, value: Option<String>) -> Result<(), SetConfigError> {
        let supported_keys = self.get_keys().join(",\n\t");
        let err = SetConfigError::UnknownKey {
            key: key.to_string(),
            supported_keys,
        };
        let missing = SetConfigError::MissingValue {
            key: key.to_string(),
        };

        match key {
            "default-channels" => {
                self.default_channels = value
                    .map(|v| serde_json::de::from_str(&v))
                    .transpose()
                    .map_err(invalid_value(key))?
                    .unwrap_or_default();
            }
            "authentication-override-file" => {
                self.authentication_override_file = value.map(PathBuf::from);
            }
            "tls-no-verify" => {
                self.tls_no_verify = parse_opt(value, key)?;
            }
            "offline" => {
                self.offline = parse_opt(value, key)?;
            }
            "tls-root-certs" => {
                self.tls_root_certs = value
                    .map(|v| TlsRootCerts::from_str(v.as_str()))
                    .transpose()
                    .map_err(invalid_value(key))?;
            }
            "mirrors" => {
                self.mirrors = value
                    .map(|v| serde_json::de::from_str(&v))
                    .transpose()
                    .map_err(invalid_value(key))?
                    .unwrap_or_default();
            }
            "detached-environments" => {
                self.detached_environments = value
                    .map(|v| {
                        Ok::<_, SetConfigError>(match v.as_str() {
                            "true" => DetachedEnvironments::Boolean(true),
                            "false" => DetachedEnvironments::Boolean(false),
                            _ => DetachedEnvironments::Path(PathBuf::from(v)).resolve_path()?,
                        })
                    })
                    .transpose()?;
                if let Some(detached) = &self.detached_environments {
                    detached.validate()?;
                }
            }
            key if key == "exclude-newer" || key.starts_with("exclude-newer.") => {
                // `rattler_config` owns the key: it validates the value and
                // edits the keys inside it, e.g. `exclude-newer.exemptions.ruff`.
                // A table is given as JSON like the other complex values,
                // anything else is a cutoff such as `7d`.
                rattler_config::edit::set_exclude_newer(&mut self.exclude_newer, key, value)
                    .map_err(|source| match source {
                        rattler_config::edit::ConfigEditError::UnknownKey { .. } => err,
                        source => SetConfigError::from_exclude_newer_edit(key, source),
                    })?;
            }
            "pinning-strategy" => {
                self.pinning_strategy = value
                    .map(|v| PinningStrategy::from_str(v.as_str()))
                    .transpose()
                    .map_err(invalid_value(key))?
            }
            "change-ps1" | "force-activate" => {
                return Err(SetConfigError::Deprecated {
                    key: key.to_string(),
                });
            }
            "build" => {
                self.build = value
                    .map(|v| serde_json::de::from_str(&v))
                    .transpose()
                    .map_err(invalid_value(key))?
                    .unwrap_or_default();
            }
            "build.package-format" => {
                self.build.package_format = value
                    .map(|v| serde_json::from_value(serde_json::Value::String(v)))
                    .transpose()
                    .map_err(invalid_value(key))?;
            }
            "tool-platform" => {
                self.tool_platform = value
                    .as_deref()
                    .map(Subdir::from_str)
                    .transpose()
                    .map_err(invalid_value(key))?;
            }
            key if key.starts_with("index-config") => {
                if key == "index-config" {
                    self.index_config = value
                        .map(|v| serde_json::de::from_str(&v))
                        .transpose()
                        .map_err(invalid_value(key))?
                        .unwrap_or_default();
                    return Ok(());
                } else if !key.starts_with("index-config.") {
                    return Err(err);
                }

                let subkey = key.strip_prefix("index-config.").unwrap();
                match subkey {
                    "write-zst" => {
                        self.index_config.default.write_zst = parse_opt(value, key)?;
                    }
                    "write-shards" => {
                        self.index_config.default.write_shards = parse_opt(value, key)?;
                    }
                    "base-url" => {
                        self.index_config.default.base_url = value;
                    }
                    // The remaining keys are lists or per-channel tables; set
                    // them through the whole `index-config` table instead.
                    _ => return Err(err),
                }
            }
            "package-cache" | "package-cache.layers" | "package-cache.validation" => {
                let mut section = self.package_cache.clone();
                match key {
                    "package-cache.layers" => {
                        section.layers = value
                            .map(|s| serde_json::from_str(&s))
                            .transpose()
                            .map_err(invalid_value(key))?;
                    }
                    "package-cache.validation" => {
                        section.validation = value
                            .map(|s| serde_json::from_value(s.into()))
                            .transpose()
                            .map_err(invalid_value(key))?;
                    }
                    _ => {
                        section = value
                            .map(|s| serde_json::from_str(&s))
                            .transpose()
                            .map_err(invalid_value(key))?
                            .unwrap_or_default();
                    }
                }
                rattler_config::config::Config::validate(&section).map_err(invalid_value(key))?;
                self.package_cache = section;
            }
            key if key.starts_with("repodata-config") => {
                if key == "repodata-config" {
                    self.repodata_config = value
                        .map(|v| serde_json::de::from_str(&v))
                        .transpose()
                        .map_err(invalid_value(key))?
                        .unwrap_or_default();
                    return Ok(());
                } else if !key.starts_with("repodata-config.") {
                    return Err(err);
                }

                let subkey = key.strip_prefix("repodata-config.").unwrap();
                match subkey {
                    "disable-bzip2" => {
                        self.repodata_config.default.disable_bzip2 = parse_opt(value, key)?;
                    }
                    "disable-zstd" => {
                        self.repodata_config.default.disable_zstd = parse_opt(value, key)?;
                    }
                    "disable-sharded" => {
                        self.repodata_config.default.disable_sharded = parse_opt(value, key)?;
                    }
                    _ => return Err(err),
                }
            }
            key if key.starts_with("pypi-config") => {
                if key == "pypi-config" {
                    if let Some(value) = value {
                        self.pypi_config =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        self.pypi_config = PyPIConfig::default();
                    }
                    return Ok(());
                } else if !key.starts_with("pypi-config.") {
                    return Err(err);
                }

                let subkey = key.strip_prefix("pypi-config.").unwrap();
                match subkey {
                    "index-url" => {
                        self.pypi_config.index_url = value
                            .map(|v| Url::parse(&v))
                            .transpose()
                            .map_err(invalid_value(key))?;
                    }
                    "extra-index-urls" => {
                        self.pypi_config.extra_index_urls = value
                            .map(|v| serde_json::de::from_str(&v))
                            .transpose()
                            .map_err(invalid_value(key))?
                            .unwrap_or_default();
                    }
                    "keyring-provider" => {
                        self.pypi_config.keyring_provider = value
                            .map(|v| {
                                KeyringProvider::deserialize(v.into_deserializer())
                                    .map_err(invalid_value::<serde::de::value::Error>(key))
                            })
                            .transpose()?;
                    }
                    "allow-insecure-host" => {
                        self.pypi_config.allow_insecure_host = value
                            .map(|v| serde_json::de::from_str(&v))
                            .transpose()
                            .map_err(invalid_value(key))?
                            .unwrap_or_default();
                    }
                    _ => return Err(err),
                }
            }
            key if key.starts_with("s3-options") => {
                if key == "s3-options" {
                    if let Some(value) = value {
                        self.s3_options =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        return Err(missing);
                    }
                    return Ok(());
                }
                let Some(subkey) = key.strip_prefix("s3-options.") else {
                    return Err(err);
                };
                if let Some((bucket, rest)) = subkey.split_once('.') {
                    if let Some(bucket_config) = self.s3_options.0.get_mut(bucket) {
                        match rest {
                            "endpoint-url" => {
                                if let Some(value) = value {
                                    bucket_config.endpoint_url =
                                        Url::parse(&value).map_err(invalid_value(key))?;
                                } else {
                                    return Err(missing);
                                }
                            }
                            "region" => {
                                if let Some(value) = value {
                                    bucket_config.region = value;
                                } else {
                                    return Err(missing);
                                }
                            }
                            "addressing-style" => {
                                if let Some(value) = value {
                                    bucket_config.addressing_style =
                                        S3AddressingStyle::deserialize(value.into_deserializer())
                                            .map_err(invalid_value::<serde::de::value::Error>(
                                                key,
                                            ))?;
                                } else {
                                    return Err(missing);
                                }
                            }
                            _ => return Err(err),
                        }
                    }
                } else {
                    let value = value.ok_or(missing)?;
                    let s3_options: S3Options =
                        serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    self.s3_options.0.insert(subkey.to_string(), s3_options);
                }
            }
            key if key.starts_with(VIRTUAL_PACKAGE_DETECTORS) => {
                self.set_virtual_package_detectors(key, value)?;
            }
            key if key.starts_with(EXPERIMENTAL) => {
                if key == EXPERIMENTAL {
                    if let Some(value) = value {
                        self.experimental =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        self.experimental = ExperimentalConfig::default();
                    }
                    return Ok(());
                } else if !key.starts_with(format!("{EXPERIMENTAL}.").as_str()) {
                    return Err(err);
                }

                let subkey = key
                    .strip_prefix(format!("{EXPERIMENTAL}.").as_str())
                    .unwrap();
                match subkey {
                    "use-environment-activation-cache" => {
                        self.experimental.use_environment_activation_cache = parse_opt(value, key)?;
                    }
                    "conda-script" => {
                        self.experimental.conda_script = parse_opt(value, key)?;
                    }
                    _ => return Err(err),
                }
            }
            key if key.starts_with("concurrency") => {
                if key == "concurrency" {
                    if let Some(value) = value {
                        self.concurrency =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        self.concurrency = ConcurrencyConfig::default();
                    }
                    return Ok(());
                } else if !key.starts_with("concurrency.") {
                    return Err(err);
                }
                let subkey = key.strip_prefix("concurrency.").unwrap();
                match subkey {
                    "solves" => {
                        if let Some(value) = value {
                            self.concurrency.solves = value.parse().map_err(invalid_value(key))?;
                        } else {
                            return Err(missing);
                        }
                    }
                    "downloads" => {
                        if let Some(value) = value {
                            self.concurrency.downloads =
                                value.parse().map_err(invalid_value(key))?;
                        } else {
                            return Err(missing);
                        }
                    }
                    _ => return Err(err),
                }
            }
            key if key.starts_with("shell") => {
                if key == "shell" {
                    if let Some(value) = value {
                        self.shell =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        self.shell = ShellConfig::default();
                    }
                    return Ok(());
                } else if !key.starts_with("shell.") {
                    return Err(err);
                }
                let subkey = key.strip_prefix("shell.").unwrap();
                match subkey {
                    "force-activate" => {
                        self.shell.force_activate = parse_opt(value, key)?;
                    }
                    "source-completion-scripts" => {
                        self.shell.source_completion_scripts = parse_opt(value, key)?;
                    }
                    "change-ps1" => {
                        self.shell.change_ps1 = parse_opt(value, key)?;
                    }
                    _ => return Err(err),
                }
            }
            key if key.starts_with("run-post-link-scripts") => {
                if let Some(value) = value {
                    self.run_post_link_scripts = Some(value.parse().map_err(invalid_value(key))?);
                }
                return Ok(());
            }
            "allow-symbolic-links" => {
                self.allow_symbolic_links = parse_opt(value, key)?;
            }
            "allow-hard-links" => {
                self.allow_hard_links = parse_opt(value, key)?;
            }
            "allow-ref-links" => {
                self.allow_ref_links = parse_opt(value, key)?;
            }
            key if key.starts_with("proxy-config") => {
                if key == "proxy-config" {
                    if let Some(value) = value {
                        self.proxy_config =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        self.proxy_config = ProxyConfig::default();
                    }
                    return Ok(());
                } else if !key.starts_with("proxy-config.") {
                    return Err(err);
                }

                let subkey = key.strip_prefix("proxy-config.").unwrap();
                match subkey {
                    "https" => {
                        self.proxy_config.https = value
                            .map(|v| Url::parse(&v))
                            .transpose()
                            .map_err(invalid_value(key))?;
                    }
                    "http" => {
                        self.proxy_config.http = value
                            .map(|v| Url::parse(&v))
                            .transpose()
                            .map_err(invalid_value(key))?;
                    }
                    "non-proxy-hosts" => {
                        self.proxy_config.non_proxy_hosts = value
                            .map(|v| serde_json::de::from_str(&v))
                            .transpose()
                            .map_err(invalid_value(key))?
                            .unwrap_or_default();
                    }
                    _ => return Err(err),
                }
            }
            key if key.starts_with("cache") => {
                if key == "cache" {
                    if let Some(value) = value {
                        self.cache =
                            serde_json::de::from_str(&value).map_err(invalid_value(key))?;
                    } else {
                        self.cache = CacheConfig::default();
                    }
                    self.cache.expand_paths()?;
                    self.cache.validate()?;
                    return Ok(());
                } else if !key.starts_with("cache.") {
                    return Err(err);
                }
                let subkey = key.strip_prefix("cache.").unwrap();
                match subkey {
                    "root" => self.cache.root = value.map(PathBuf::from),
                    "conda-packages" => self.cache.conda_packages = value.map(PathBuf::from),
                    "repodata" => self.cache.repodata = value.map(PathBuf::from),
                    "pypi-wheels" => self.cache.pypi_wheels = value.map(PathBuf::from),
                    "pypi-mapping" => self.cache.pypi_mapping = value.map(PathBuf::from),
                    "exec-environments" => self.cache.exec_environments = value.map(PathBuf::from),
                    "build-tool-environments" => {
                        self.cache.build_tool_environments = value.map(PathBuf::from)
                    }
                    "detached-environments" => {
                        self.cache.detached_environments = value.map(PathBuf::from)
                    }
                    "virtual-package-detectors" => {
                        self.cache.virtual_package_detectors = value.map(PathBuf::from)
                    }
                    "netfs-redirect" => {
                        self.cache.netfs_redirect = value
                            .map(|v| NetfsRedirect::from_str(&v))
                            .transpose()
                            .map_err(invalid_value(key))?
                            .unwrap_or_default();
                    }
                    _ => return Err(err),
                }
                self.cache.expand_paths()?;
                self.cache.validate()?;
            }
            _ => return Err(err),
        }

        Ok(())
    }

    /// Sets a key below `virtual-package-detectors`.
    ///
    /// The consent table is keyed by registration channel URL. An origin
    /// containing dots must be a quoted segment, as in
    /// `virtual-package-detectors.consent."https://conda.anaconda.org/conda-forge"`.
    fn set_virtual_package_detectors(
        &mut self,
        key: &str,
        value: Option<String>,
    ) -> Result<(), SetConfigError> {
        let err = SetConfigError::UnknownKey {
            key: key.to_string(),
            supported_keys: self.get_keys().join(",\n\t"),
        };
        if key == VIRTUAL_PACKAGE_DETECTORS {
            let detectors = match value {
                Some(value) => serde_json::de::from_str(&value).map_err(invalid_value(key))?,
                None => VirtualPackageDetectorsConfig::default(),
            };
            rattler_config::config::Config::validate(&detectors).map_err(invalid_value(key))?;
            self.virtual_package_detectors = normalize_detector_consent(detectors);
            return Ok(());
        }
        let Some(subkey) = key.strip_prefix("virtual-package-detectors.") else {
            return Err(err);
        };
        if subkey == "timeout-seconds" {
            let previous = self.virtual_package_detectors.timeout_seconds;
            self.virtual_package_detectors.timeout_seconds = value
                .map(|v| v.parse::<u64>())
                .transpose()
                .map_err(invalid_value(key))?;
            if let Err(error) =
                rattler_config::config::Config::validate(&self.virtual_package_detectors)
            {
                self.virtual_package_detectors.timeout_seconds = previous;
                return Err(invalid_value(key)(error));
            }
            return Ok(());
        }
        if subkey == "consent" {
            self.virtual_package_detectors.consent = match value {
                Some(value) => serde_json::de::from_str(&value).map_err(invalid_value(key))?,
                None => Default::default(),
            };
            self.virtual_package_detectors =
                normalize_detector_consent(std::mem::take(&mut self.virtual_package_detectors));
            return Ok(());
        }
        let Some(consent_key) = subkey.strip_prefix("consent.") else {
            return Err(err);
        };
        let segments = toml_edit::Key::parse(consent_key).map_err(invalid_value(key))?;
        let origin = segments
            .first()
            .map(|segment| segment.get())
            .and_then(|origin| Url::parse(origin).ok())
            .filter(|url| !url.cannot_be_a_base())
            .map(ChannelUrl::from)
            .map(|origin| consent_origin(&origin))
            .ok_or_else(|| {
                SetConfigError::DetectorConsent(
                    "the consent origin must be a channel URL, quoted when it contains dots: \
                     virtual-package-detectors.consent.\"https://conda.anaconda.org/conda-forge\""
                        .to_string(),
                )
            })?;
        if segments.len() != 1 {
            return Err(SetConfigError::DetectorConsent(format!(
                "consent is channel-wide: use virtual-package-detectors.consent.\"{}\" \
                 with a scalar \"allow\" or \"deny\", not a per-detector key",
                origin.as_str().trim_end_matches('/')
            )));
        }
        match value {
            Some(value) => {
                let decision = match value.as_str() {
                    "allow" => DetectorDecision::Allow,
                    "deny" => DetectorDecision::Deny,
                    other => {
                        return Err(SetConfigError::DetectorConsent(format!(
                            "a channel consent decision is \"allow\" or \"deny\", got {other:?}"
                        )));
                    }
                };
                self.virtual_package_detectors.set_consent(origin, decision);
            }
            None => {
                self.virtual_package_detectors.consent.shift_remove(&origin);
            }
        }
        rattler_config::config::Config::validate(&self.virtual_package_detectors)
            .map_err(invalid_value(key))?;
        Ok(())
    }

    /// The keys of a shared configuration file's contents that not every
    /// rattler-based tool understands, and that a shared file must not carry.
    pub fn keys_not_shared(toml: &str) -> Result<Vec<String>, ParseConfigError> {
        let (_, unused) = ConfigBase::<Config>::from_toml_str_shared(toml)?;
        Ok(unused.into_iter().collect())
    }

    /// The configuration shared with other rattler-based tools alone: the
    /// shared system file with the shared user files on top.
    pub fn load_shared() -> Config {
        let mut shared = vec![ConfigPath::System(shared_system_config_path())];
        shared.extend(user_paths(shared_user_config_paths()));
        merge_locations(layer_locations(shared, Vec::new()), true).unwrap_or_default()
    }

    /// Save the config to the given path.
    pub fn save(&self, to: &Path) -> Result<(), SaveConfigError> {
        let contents = toml_edit::ser::to_string_pretty(&self)?;
        tracing::debug!("Saving config to: {}", to.display());

        let parent = to.parent().expect("config path should have a parent");
        fs_err::create_dir_all(parent)?;
        Ok(fs_err::write(to, contents)?)
    }

    /// Resolve the cache directory for `kind`, applying this config's
    /// `[cache]` settings on top of the env-var / default resolution.
    pub fn cache_dir_for(&self, kind: CacheKind) -> Result<PathBuf, CacheDirError> {
        resolve_cache_kind_dir(&self.cache, kind)
    }

    /// Constructs a [`GatewayBuilder`] with preconfigured settings.
    pub fn gateway(&self) -> Result<GatewayBuilder, CacheDirError> {
        let repodata_cache = self.cache_dir_for(CacheKind::Repodata)?;
        let package_cache = rattler::package_cache::PackageCache::from_package_cache_config(
            &self.package_cache,
            repodata_cache.join(pixi_consts::consts::CONDA_PACKAGE_CACHE_DIR),
        );
        Ok(Gateway::builder()
            .with_cache_dir(repodata_cache)
            .with_package_cache(package_cache)
            .with_channel_config(self.into())
            .with_max_concurrent_requests(self.max_concurrent_downloads()))
    }

    pub fn compute_s3_config(&self) -> HashMap<String, s3_middleware::S3Config> {
        self.s3_options
            .0
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    s3_middleware::S3Config::Custom {
                        endpoint_url: v.endpoint_url.clone(),
                        region: v.region.clone(),
                        addressing_style: match v.addressing_style {
                            S3AddressingStyle::Path => s3_middleware::S3AddressingStyle::Path,
                            S3AddressingStyle::VirtualHost => {
                                s3_middleware::S3AddressingStyle::VirtualHost
                            }
                        },
                        credentials_provider: None,
                    },
                )
            })
            .collect()
    }

    /// Retrieve the value for the run_post_link_scripts field or default to
    /// false.
    pub fn run_post_link_scripts(&self) -> RunPostLinkScripts {
        self.run_post_link_scripts.clone().unwrap_or_default()
    }
}

/// Returns the path to the system-level pixi config file.
pub fn config_path_system() -> SystemConfigPath {
    // TODO: the base_path for Windows is currently hardcoded, it should be
    // determined via the system API to support general volume label
    #[cfg(target_os = "windows")]
    let base_path = PathBuf::from("C:\\ProgramData");
    #[cfg(not(target_os = "windows"))]
    let base_path = PathBuf::from("/etc");

    SystemConfigPath::new(base_path.join(consts::CONFIG_DIR).join(consts::CONFIG_FILE))
}

/// Returns the path(s) to the global pixi config file.
pub fn config_path_global() -> Vec<PathBuf> {
    vec![
        // On macos, add the XDG_CONFIG_HOME directory as well, although it's not a standard and
        // not set by default.
        #[cfg(target_os = "macos")]
        std::env::var("XDG_CONFIG_HOME").ok().map(|d| {
            PathBuf::from(d)
                .join(consts::CONFIG_DIR)
                .join(consts::CONFIG_FILE)
        }),
        dirs::config_dir().map(|d| d.join(consts::CONFIG_DIR).join(consts::CONFIG_FILE)),
        pixi_home().map(|d| d.join(consts::CONFIG_FILE)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Pixi's own user configuration file to write: the highest-priority existing
/// candidate from [`config_path_global`], otherwise the last candidate.
pub fn user_config_write_path() -> PathBuf {
    user_config_write_path_from(config_path_global(), ConfigLayer::Tool)
        .expect("there is always a candidate for the user configuration file")
}

/// The shared user configuration file to write: the highest-priority existing
/// candidate from [`shared_user_config_paths`], otherwise the first candidate.
pub fn shared_user_config_write_path() -> PathBuf {
    user_config_write_path_from(shared_user_config_paths(), ConfigLayer::Shared)
        .expect("the user configuration directory is known")
}

fn user_config_write_path_from(
    mut candidates: Vec<PathBuf>,
    layer: ConfigLayer,
) -> Option<PathBuf> {
    let last = candidates.len().checked_sub(1)?;
    let fallback = match layer {
        ConfigLayer::Shared => 0,
        ConfigLayer::Tool => last,
    };
    let selected = candidates
        .iter()
        .rposition(|path| path.exists())
        .unwrap_or(fallback);
    Some(candidates.swap_remove(selected))
}

/// Every configuration file pixi reads by default, from lowest to highest
/// precedence: the shared system file, the pixi system file, the shared
/// user files, and the pixi user files.
///
/// The pixi paths come from [`config_path_system`] and [`config_path_global`]
/// rather than from [`rattler_config::locations`], so that a rebranded build
/// (`PIXI_CONFIG_DIR`, `PIXI_DIR`) keeps reading and writing the same files.
pub fn config_search_locations() -> Vec<ConfigLocation> {
    let mut locations = system_config_locations();
    locations.extend(layer_locations(
        user_paths(shared_user_config_paths()),
        user_paths(config_path_global()),
    ));
    locations
}

/// The system-wide configuration files: the shared file
/// (`/etc/rattler/config.toml`) with the pixi file
/// ([`config_path_system`]) on top.
pub fn system_config_locations() -> Vec<ConfigLocation> {
    layer_locations(
        vec![ConfigPath::System(shared_system_config_path())],
        vec![ConfigPath::System(config_path_system())],
    )
}

fn user_paths(paths: Vec<PathBuf>) -> Vec<ConfigPath> {
    paths.into_iter().map(ConfigPath::User).collect()
}

/// Pair up the shared and pixi files of one level, shared first so that the
/// pixi file wins. A path in both is only visited as a pixi file, which
/// accepts a superset of the shared keys.
fn layer_locations(shared: Vec<ConfigPath>, tool: Vec<ConfigPath>) -> Vec<ConfigLocation> {
    let shared: Vec<ConfigPath> = shared
        .into_iter()
        .filter(|path| !tool.contains(path))
        .collect();

    shared
        .into_iter()
        .map(|path| ConfigLocation {
            path,
            layer: ConfigLayer::Shared,
        })
        .chain(tool.into_iter().map(|path| ConfigLocation {
            path,
            layer: ConfigLayer::Tool,
        }))
        .collect()
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use rstest::rstest;

    use super::*;

    #[test]
    fn test_config_parse() {
        // Calls get_cache_dir() via detached_environments_dir(); serialize
        // against other tests that mutate the process env.
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let toml = format!(
            r#"default-channels = ["conda-forge"]
tls-no-verify = true
tls-root-certs = "native"
detached-environments = "{}"
pinning-strategy = "no-pin"
concurrency.solves = 5
UNUSED = "unused"
        "#,
            env!("CARGO_MANIFEST_DIR").replace('\\', "\\\\").as_str()
        );
        let (config, unused) = Config::from_toml(toml.as_str(), None).unwrap();
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
        );
        assert_eq!(config.tls_no_verify, Some(true));
        #[allow(deprecated)]
        let expected_legacy = TlsRootCerts::LegacyNative;
        assert_eq!(config.tls_root_certs, Some(expected_legacy));
        assert_eq!(
            config.detached_environments_dir().unwrap(),
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")))
        );
        assert_eq!(config.max_concurrent_solves(), 5);
        assert!(unused.contains("UNUSED"));

        let toml = r"detached-environments = true";
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(
            config.detached_environments_dir().unwrap().unwrap(),
            get_cache_dir()
                .unwrap()
                .join(consts::ENVIRONMENTS_DIR)
                .as_path()
        );
    }

    #[rstest]
    #[case("semver", PinningStrategy::Semver)]
    #[case("major", PinningStrategy::Major)]
    #[case("minor", PinningStrategy::Minor)]
    #[case("exact-version", PinningStrategy::ExactVersion)]
    #[case("latest-up", PinningStrategy::LatestUp)]
    #[case("no-pin", PinningStrategy::NoPin)]
    fn test_config_parse_pinning_strategy(#[case] input: &str, #[case] expected: PinningStrategy) {
        let toml = format!("pinning-strategy = \"{input}\"");
        let (config, _) = Config::from_toml(&toml, None).unwrap();
        assert_eq!(config.pinning_strategy, Some(expected));
    }

    #[test]
    fn test_config_parse_exclude_newer() {
        let (config, unused) = Config::from_toml(r#"exclude-newer = "7d""#, None).unwrap();
        assert!(unused.is_empty());
        assert_eq!(
            exclude_newer_to_toml(&config.exclude_newer.unwrap()),
            r#""7d""#
        );

        let toml = r#"
            [exclude-newer]
            cutoff = "7d"
            exemptions = { ruff = "*" }
        "#;
        let (config, unused) = Config::from_toml(toml, None).unwrap();
        assert!(unused.is_empty());
        assert_eq!(
            exclude_newer_to_toml(&config.exclude_newer.unwrap()),
            r#"{ cutoff = "7d", exemptions = { ruff = "*" } }"#
        );
    }

    #[test]
    fn test_extra_index_urls_to_toml() {
        assert_eq!(extra_index_urls_to_toml(&[]), None);

        let extra_index_urls = vec![
            ExtraIndexUrl::from_url(Url::parse("https://pypi.org/simple2").unwrap()),
            ExtraIndexUrl {
                url: Url::parse("https://example.com/simple").unwrap(),
                exclude_newer: Some("7d".parse().unwrap()),
            },
        ];
        let toml_str = extra_index_urls_to_toml(&extra_index_urls).unwrap();
        // Key order inside the inline table is not meaningful in TOML, and
        // depends on whether `toml`'s `preserve_order` feature happens to be
        // enabled elsewhere in the dependency graph, so compare the parsed
        // value rather than the literal string.
        let expected: toml::Table = r#"v = ["https://pypi.org/simple2", { url = "https://example.com/simple", exclude-newer = "7d" }]"#
            .parse()
            .unwrap();
        let actual: toml::Table = format!("v = {toml_str}").parse().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_extra_index_url_unknown_key_is_reported() {
        let toml = r#"
            [pypi-config]
            extra-index-urls = [{ url = "https://example.com/simple", exclude_newer = "7d" }]
        "#;
        let (config, unused) = Config::from_toml(toml, None).unwrap();
        assert_eq!(config.pypi_config().extra_index_urls[0].exclude_newer, None);
        assert!(
            unused.contains("pypi-config.extra-index-urls.0.exclude_newer"),
            "{unused:?}"
        );
    }

    #[test]
    fn test_set_exclude_newer() {
        let mut config = Config::default();
        config.set("exclude-newer", Some("7d".to_string())).unwrap();
        assert_eq!(
            config.exclude_newer,
            Some(ExcludeNewerConfig::from_cutoff("7d".parse().unwrap()))
        );

        config
            .set(
                "exclude-newer",
                Some(r#"{"cutoff": "7d", "exemptions": {"ruff": "*"}}"#.to_string()),
            )
            .unwrap();
        assert_eq!(
            exclude_newer_to_toml(config.exclude_newer.as_ref().unwrap()),
            r#"{ cutoff = "7d", exemptions = { ruff = "*" } }"#
        );

        config
            .set(
                "exclude-newer.exemptions.Ruff.version",
                Some("==1".to_string()),
            )
            .unwrap();
        assert_eq!(
            exclude_newer_to_toml(config.exclude_newer.as_ref().unwrap()),
            r#"{ cutoff = "7d", exemptions = { Ruff = "==1" } }"#
        );

        for (key, value) in [
            ("exclude-newer", "yesterday"),
            ("exclude-newer", r#"{"cutoff": "7d", "bogus": 1}"#),
            ("exclude-newer.exemptions.ruff", ">>>"),
        ] {
            assert!(
                matches!(
                    config.set(key, Some(value.to_string())),
                    Err(SetConfigError::InvalidValue { .. } | SetConfigError::UnknownKey { .. })
                ),
                "{key} = {value}"
            );
        }
        // `rattler_config` rejects unknown keys inside `exclude-newer`.
        assert!(matches!(
            config.set("exclude-newer.bogus", Some("*".to_string())),
            Err(SetConfigError::InvalidValue { .. })
        ));

        config.set("exclude-newer", None).unwrap();
        assert_eq!(config.exclude_newer, None);
    }

    /// Assert that usage of `~` in `detached_environments` is correctly expanded
    /// to the absolute path to the home directory.
    #[test]
    fn test_detached_environments_resolve_home_dir() {
        let home_dir = dirs::home_dir().expect("Failed to resolve home directory");
        let toml = r#"detached-environments = "~/my/envs""#;

        let expected_detached_envs_path = home_dir.join("my/envs");

        let (config, _) = Config::from_toml(toml, None).unwrap();
        let actual_detached_envs_path = config.detached_environments_dir().unwrap().unwrap();

        assert_eq!(actual_detached_envs_path, expected_detached_envs_path);
    }

    /// Assert that an absolute path in `detached_environments` is preserved.
    #[test]
    fn test_detached_environments_abs_path() {
        let toml = r#"detached-environments = "/home/me/envs""#;

        let (config, _) = Config::from_toml(toml, None).unwrap();
        let actual_detached_envs_path = config.detached_environments_dir().unwrap().unwrap();
        let expected_detached_envs_path = PathBuf::from("/home/me/envs");
        assert_eq!(actual_detached_envs_path, expected_detached_envs_path);
    }

    /// Assert that en error is thrown if a relative path is used in `detached_environments`.
    #[test]
    fn test_detached_environments_relative_path() {
        let toml = r#"detached-environments = "./relative_path/""#;

        let (config, _) = Config::from_toml(toml, None).unwrap();
        let result = config.validate();
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert_eq!(
            error_message,
            "`detached-environments` must be an absolute path, got: ./relative_path/"
        );
    }

    /// `set` must reject a relative path, otherwise `pixi config set` writes a
    /// file that fails validation on every later load.
    #[test]
    fn test_set_detached_environments_relative_path() {
        let mut config = Config::default();
        let err = config
            .set("detached-environments", Some("rel/x".to_string()))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "`detached-environments` must be an absolute path, got: rel/x"
        );
    }

    /// Assert that a boolean in `detached_environments` is preserved.
    #[test]
    fn test_detached_environments_bool() {
        let toml = r#"detached-environments = true"#;

        let (config, _) = Config::from_toml(toml, None).unwrap();

        assert_eq!(
            config.detached_environments(),
            DetachedEnvironments::Boolean(true)
        );
    }

    #[test]
    fn test_config_from_cli() {
        // Test with all CLI options enabled
        let cli = ConfigCli {
            tls: ConfigCliTls {
                tls_no_verify: true,
                tls_root_certs: Some(TlsRootCerts::System),
            },
            offline: Some(true),
            auth_file: None,
            pypi_keyring_provider: Some(KeyringProvider::Subprocess),
            concurrent_solves: Some(8),
            concurrent_downloads: Some(100),
            run_post_link_scripts: true,
            no_symbolic_links: false,
            no_hard_links: false,
            no_ref_links: false,
            use_environment_activation_cache: true,
            pinning_strategy: Some(PinningStrategy::Semver),
        };
        let config = Config::from(cli);
        assert_eq!(config.tls_no_verify, Some(true));
        assert_eq!(config.tls_root_certs, Some(TlsRootCerts::System));
        assert_eq!(config.offline, Some(true));
        assert_eq!(
            config.pypi_config().keyring_provider,
            Some(KeyringProvider::Subprocess)
        );
        assert_eq!(config.concurrency.solves, 8);
        assert_eq!(config.concurrency.downloads, 100);
        assert_eq!(
            config.run_post_link_scripts,
            Some(RunPostLinkScripts::Insecure)
        );
        assert_eq!(
            config.experimental.use_environment_activation_cache,
            Some(true)
        );
        assert_eq!(config.pinning_strategy, Some(PinningStrategy::Semver));

        let cli = ConfigCli {
            tls: ConfigCliTls::default(),
            offline: None,
            auth_file: Some(PathBuf::from("path.json")),
            pypi_keyring_provider: None,
            concurrent_solves: None,
            concurrent_downloads: None,
            run_post_link_scripts: false,
            no_symbolic_links: false,
            no_hard_links: false,
            no_ref_links: false,
            use_environment_activation_cache: false,
            pinning_strategy: None,
        };

        let config = Config::from(cli);
        assert_eq!(config.tls_no_verify, None);
        assert_eq!(config.tls_root_certs, None);
        assert_eq!(config.offline, None);
        assert_eq!(
            config.authentication_override_file,
            Some(PathBuf::from("path.json"))
        );
        assert_eq!(config.run_post_link_scripts, None);
        assert_eq!(config.experimental.use_environment_activation_cache, None);
        assert_eq!(config.pinning_strategy, None);
    }

    #[test]
    fn test_offline_config() {
        // Parsed from a config file.
        let (config, _) = Config::from_toml("offline = true", None).unwrap();
        assert_eq!(config.offline, Some(true));
        assert!(config.offline());

        // Defaults to false.
        let config = Config::default();
        assert_eq!(config.offline, None);
        assert!(!config.offline());

        // Once enabled in a lower layer, a higher layer that does not mention
        // it keeps it enabled.
        let merged = Config {
            offline: Some(true),
            ..Default::default()
        }
        .merge_config(Config::default());
        assert_eq!(merged.offline, Some(true));

        // An explicit `--offline=false` from a higher layer (CLI/env)
        // overrides `offline = true` from a config file.
        let merged = Config {
            offline: Some(true),
            ..Default::default()
        }
        .merge_config(Config::from(ConfigCli {
            offline: Some(false),
            ..Default::default()
        }));
        assert_eq!(merged.offline, Some(false));
        assert!(!merged.offline());

        // `pixi config set offline true` roundtrip.
        let mut config = Config::default();
        config.set("offline", Some("true".to_string())).unwrap();
        assert_eq!(config.offline, Some(true));
        config.set("offline", None).unwrap();
        assert_eq!(config.offline, None);
    }

    /// The `--offline` flag is tri-state: absent, `--offline` (true), and
    /// `--offline=false`, with boolish (`1`/`0`/`yes`/`no`) values accepted
    /// from the `PIXI_OFFLINE` environment variable.
    #[test]
    fn test_offline_flag_parsing() {
        #[derive(Parser)]
        struct TestArgs {
            #[clap(flatten)]
            config: ConfigCli,
        }

        temp_env::with_var("PIXI_OFFLINE", None::<&str>, || {
            let parse = |argv: &[&str]| TestArgs::try_parse_from(argv).map(|a| a.config.offline);
            assert_eq!(parse(&["test"]).unwrap(), None);
            assert_eq!(parse(&["test", "--offline"]).unwrap(), Some(true));
            assert_eq!(parse(&["test", "--offline=true"]).unwrap(), Some(true));
            assert_eq!(parse(&["test", "--offline=false"]).unwrap(), Some(false));
        });

        // Boolish env values work, including `1`/`0`.
        for (value, expected) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            temp_env::with_var("PIXI_OFFLINE", Some(value), || {
                let args = TestArgs::try_parse_from(["test"]).unwrap();
                assert_eq!(args.config.offline, Some(expected), "PIXI_OFFLINE={value}");
            });
        }
    }

    /// `PIXI_OFFLINE` reaches `Config::load_global*` through the env-derived
    /// CLI defaults layer, so even commands without a `ConfigCli` (e.g.
    /// `pixi upload`) honor it.
    #[test]
    fn test_offline_env_var_layering() {
        temp_env::with_var("PIXI_OFFLINE", Some("true"), || {
            let config = Config::load_global_with(&GlobalConfigSource::None);
            assert!(config.offline());
        });
        temp_env::with_var("PIXI_OFFLINE", Some("1"), || {
            let config = Config::load_global_with(&GlobalConfigSource::None);
            assert!(config.offline());
        });
        temp_env::with_var("PIXI_OFFLINE", None::<&str>, || {
            let config = Config::load_global_with(&GlobalConfigSource::None);
            assert!(!config.offline());
        });
    }

    #[test]
    fn test_offline_forces_repodata_cache_only() {
        let toml = r#"
            offline = true

            [repodata-config."https://prefix.dev"]
            disable-sharded = true
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        let channel_config = rattler_repodata_gateway::ChannelConfig::from(&config);
        assert_eq!(
            channel_config.default.cache_action,
            CacheAction::ForceCacheOnly
        );
        assert!(
            channel_config
                .per_channel
                .values()
                .all(|source| source.cache_action == CacheAction::ForceCacheOnly)
        );

        // Without offline mode the default cache action is used.
        let (config, _) = Config::from_toml("", None).unwrap();
        let channel_config = rattler_repodata_gateway::ChannelConfig::from(&config);
        assert_eq!(
            channel_config.default.cache_action,
            CacheAction::CacheOrFetch
        );
    }

    #[test]
    fn test_pypi_config_parse() {
        let toml = r#"
            [pypi-config]
            index-url = "https://pypi.org/simple"
            extra-index-urls = ["https://pypi.org/simple2", { url = "https://pypi.org/simple3", exclude-newer = "7d" }, { url = "https://pypi.org/simple4" }]
            keyring-provider = "subprocess"
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(
            config.pypi_config().index_url,
            Some(Url::parse("https://pypi.org/simple").unwrap())
        );
        assert_eq!(
            config.pypi_config().extra_index_urls,
            vec![
                ExtraIndexUrl::from_url(Url::parse("https://pypi.org/simple2").unwrap()),
                ExtraIndexUrl {
                    url: Url::parse("https://pypi.org/simple3").unwrap(),
                    exclude_newer: Some("7d".parse().unwrap()),
                },
                ExtraIndexUrl::from_url(Url::parse("https://pypi.org/simple4").unwrap()),
            ]
        );
        assert_eq!(
            config.pypi_config().keyring_provider,
            Some(KeyringProvider::Subprocess)
        );
    }

    #[test]
    fn test_pypi_config_allow_insecure_host() {
        let toml = r#"
            [pypi-config]
            index-url = "https://pypi.org/simple"
            extra-index-urls = ["https://pypi.org/simple2"]
            keyring-provider = "subprocess"
            allow-insecure-host = ["https://localhost:1234", "*"]
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(
            config.pypi_config().allow_insecure_host,
            vec!["https://localhost:1234", "*",]
        );
    }

    #[test]
    fn test_s3_options_parse() {
        let toml = r#"
            [s3-options.bucket1]
            endpoint-url = "https://my-s3-host"
            region = "us-east-1"
            addressing-style = "path"
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        let s3_options = config.s3_options.0;
        assert_eq!(
            s3_options["bucket1"].endpoint_url,
            Url::parse("https://my-s3-host").unwrap()
        );
        assert_eq!(s3_options["bucket1"].region, "us-east-1");
        assert_eq!(
            s3_options["bucket1"].addressing_style,
            S3AddressingStyle::Path
        );
    }

    #[test]
    fn test_s3_options_invalid_config() {
        for region in ["", "region = 42", "region = true"] {
            let toml = format!(
                r#"
                [s3-options.bucket1]
                endpoint-url = "https://my-s3-host"
                {region}
                "#
            );
            assert!(matches!(
                Config::from_toml(&toml, None),
                Err(ParseConfigError::Toml(_))
            ));
        }

        let (config, _) = Config::from_toml(
            r#"
            [s3-options.bucket1]
            endpoint-url = "https://my-s3-host"
            region = "us-east-1"
            "#,
            None,
        )
        .unwrap();
        let bucket = &config.s3_options.0["bucket1"];
        assert_eq!(bucket.region, "us-east-1");
        assert_eq!(bucket.addressing_style, S3AddressingStyle::VirtualHost);
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        // This depends on the system so it's hard to test.
        assert!(config.concurrency.solves > 0);
        assert_eq!(config.concurrency.downloads, 50);
    }

    #[test]
    fn test_virtual_package_detectors_keys() {
        let mut config = Config::default();
        let origin =
            ChannelUrl::from(Url::parse("https://conda.anaconda.org/conda-forge").unwrap());
        let key = "virtual-package-detectors.consent.\"https://conda.anaconda.org/conda-forge/\"";
        config.set(key, Some("allow".to_string())).unwrap();
        assert_eq!(
            config.virtual_package_detectors.consent(&origin),
            Some(DetectorDecision::Allow)
        );
        config.set(key, Some("deny".to_string())).unwrap();
        assert_eq!(
            config.virtual_package_detectors.consent(&origin),
            Some(DetectorDecision::Deny)
        );
        assert!(config.set(key, Some("maybe".to_string())).is_err());
        assert!(config.set(
            "virtual-package-detectors.consent.\"https://conda.anaconda.org/conda-forge\".mpi-detect",
            Some("allow".to_string()),
        ).is_err());
        config.set(key, None).unwrap();
        assert_eq!(config.virtual_package_detectors.consent(&origin), None);
        assert!(
            config
                .set(
                    "virtual-package-detectors.consent.conda-forge",
                    Some("allow".to_string()),
                )
                .is_err()
        );
        config
            .set(
                "virtual-package-detectors.timeout-seconds",
                Some("60".to_string()),
            )
            .unwrap();
        assert_eq!(config.virtual_package_detectors.timeout_seconds, Some(60));
        assert!(
            config
                .set(
                    "virtual-package-detectors.timeout-seconds",
                    Some("900".to_string())
                )
                .is_err()
        );
        config.set(
            "virtual-package-detectors",
            Some(r#"{"timeout-seconds": 30, "consent": {"https://conda.anaconda.org/conda-forge": "deny"}}"#.to_string()),
        ).unwrap();
        let toml = toml_edit::ser::to_string_pretty(&config).unwrap();
        let (parsed, _) = Config::from_toml(&toml, None).unwrap();
        assert_eq!(
            parsed.virtual_package_detectors.consent(&origin),
            Some(DetectorDecision::Deny)
        );
        assert_eq!(parsed.virtual_package_detectors.timeout_seconds, Some(30));
        for seconds in [0, 301] {
            assert!(
                config
                    .set(
                        "virtual-package-detectors",
                        Some(format!(r#"{{"timeout-seconds": {seconds}}}"#)),
                    )
                    .is_err()
            );
            assert_eq!(config.virtual_package_detectors.timeout_seconds, Some(30));
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("config.toml");
            fs_err::write(
                &path,
                format!("[virtual-package-detectors]\ntimeout-seconds = {seconds}\n"),
            )
            .unwrap();
            assert!(matches!(
                Config::from_path(&path),
                Err(ConfigError::ValidationError(_, _))
            ));
            assert!(matches!(
                Config::from_shared_path(&path),
                Err(ConfigError::ValidationError(_, _))
            ));
        }
    }

    #[test]
    fn test_virtual_package_detectors_are_shared_keys() {
        let shared = r#"
            [virtual-package-detectors]
            timeout-seconds = 60

            [virtual-package-detectors.consent]
            "https://conda.anaconda.org/conda-forge" = "allow"
        "#;
        assert!(Config::keys_not_shared(shared).unwrap().is_empty());
        let not_shared = Config::keys_not_shared("[shell]\nchange-ps1 = false\n").unwrap();
        assert_eq!(not_shared, ["shell"]);
    }

    #[test]
    fn authenticated_detector_denials_survive_loading_and_merging() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        fs_err::write(
            &path,
            "[virtual-package-detectors.consent]\n\
             \"https://user:secret@prefix.dev/t/token/channel\" = \"deny\"\n",
        )
        .unwrap();
        let (repository, _) = Config::from_toml(
            "[virtual-package-detectors.consent]\n\"https://prefix.dev/channel\" = \"allow\"\n",
            None,
        )
        .unwrap();
        let origin = ChannelUrl::from(Url::parse("https://prefix.dev/channel").unwrap());
        for user in [
            Config::from_path(&path).unwrap(),
            Config::from_shared_path(&path).unwrap(),
        ] {
            assert_eq!(
                user.merge_config(repository.clone())
                    .virtual_package_detectors
                    .consent(&origin),
                Some(DetectorDecision::Deny)
            );
        }
    }

    #[test]
    fn test_virtual_package_detectors_deny_wins_across_layers() {
        let origin = |url: &str| ChannelUrl::from(Url::parse(url).unwrap());
        let config = |decisions: &[(&str, DetectorDecision)]| {
            let mut detectors = VirtualPackageDetectorsConfig::default();
            for (url, decision) in decisions {
                detectors.set_consent(origin(url), *decision);
            }
            Config {
                virtual_package_detectors: detectors,
                ..Config::default()
            }
        };
        let user = config(&[
            ("https://denied.example/channel", DetectorDecision::Deny),
            ("https://allowed.example/channel", DetectorDecision::Allow),
        ]);
        let repository = config(&[
            ("https://denied.example/channel", DetectorDecision::Allow),
            ("https://allowed.example/channel", DetectorDecision::Deny),
            ("https://new.example/channel", DetectorDecision::Allow),
        ]);
        let merged = user.merge_config(repository).virtual_package_detectors;
        assert_eq!(
            merged.consent(&origin("https://denied.example/channel")),
            Some(DetectorDecision::Deny)
        );
        assert_eq!(
            merged.consent(&origin("https://allowed.example/channel")),
            Some(DetectorDecision::Deny)
        );
        assert_eq!(
            merged.consent(&origin("https://new.example/channel")),
            Some(DetectorDecision::Allow)
        );
    }

    #[test]
    fn test_config_merge_priority() {
        // If I set every config key, ensure that `other wins`
        let mut config = Config::default();
        let mut virtual_package_detectors = VirtualPackageDetectorsConfig {
            timeout_seconds: Some(45),
            ..Default::default()
        };
        virtual_package_detectors.set_consent(
            ChannelUrl::from(Url::parse("https://conda.anaconda.org/conda-forge").unwrap()),
            DetectorDecision::Allow,
        );
        let other = Config {
            default_channels: vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()],
            channel_config: ChannelConfig::default_with_root_dir(PathBuf::from("/root/dir")),
            tls_no_verify: Some(true),
            tls_root_certs: Some(TlsRootCerts::System),
            offline: Some(true),
            virtual_package_detectors,
            detached_environments: Some(DetachedEnvironments::Path(PathBuf::from("/path/to/envs"))),
            concurrency: ConcurrencyConfig {
                solves: 5,
                ..ConcurrencyConfig::default()
            },
            authentication_override_file: Some(PathBuf::default()),
            mirrors: HashMap::from([(
                Url::parse("https://conda.anaconda.org/conda-forge").unwrap(),
                Vec::default(),
            )]),
            pinning_strategy: Some(PinningStrategy::NoPin),
            exclude_newer: Some(ExcludeNewerConfig::from_cutoff("7d".parse().unwrap())),
            experimental: ExperimentalConfig {
                use_environment_activation_cache: Some(true),
                conda_script: None,
            },
            loaded_from: Vec::from([PathBuf::from_str("test").unwrap()]),
            shell: ShellConfig {
                force_activate: Some(true),
                source_completion_scripts: None,
                change_ps1: Some(false),
            },
            pypi_config: PyPIConfig {
                allow_insecure_host: Vec::from(["test".to_string()]),
                extra_index_urls: Vec::from([ExtraIndexUrl::from_url(
                    Url::parse("https://conda.anaconda.org/conda-forge").unwrap(),
                )]),
                index_url: Some(Url::parse("https://conda.anaconda.org/conda-forge").unwrap()),
                keyring_provider: Some(KeyringProvider::Subprocess),
            },
            s3_options: S3OptionsMap(IndexMap::from([(
                "bucket1".into(),
                S3Options {
                    endpoint_url: Url::parse("https://my-s3-host").unwrap(),
                    region: "us-east-1".to_string(),
                    addressing_style: S3AddressingStyle::VirtualHost,
                },
            )])),
            package_cache: PackageCacheConfig {
                layers: Some(Vec::new()),
                ..Default::default()
            },
            repodata_config: RepodataConfig {
                default: RepodataChannelConfig {
                    disable_bzip2: Some(true),
                    disable_sharded: Some(true),
                    disable_zstd: Some(true),
                },
                per_channel: HashMap::from([(
                    Url::parse("https://conda.anaconda.org/conda-forge").unwrap(),
                    RepodataChannelConfig::default(),
                )]),
            },
            index_config: IndexConfig {
                default: IndexChannelConfig {
                    write_zst: Some(false),
                    write_shards: Some(false),
                    ..IndexChannelConfig::default()
                },
                per_channel: HashMap::from([(
                    "s3://bucket/staging".to_string(),
                    IndexChannelConfig::default(),
                )]),
            },
            run_post_link_scripts: Some(RunPostLinkScripts::Insecure),
            allow_symbolic_links: Some(true),
            allow_hard_links: Some(true),
            allow_ref_links: Some(false),
            proxy_config: ProxyConfig::default(),
            build: BuildConfig::default(),
            tool_platform: None,
            cache: CacheConfig {
                root: Some(PathBuf::from("/some/cache/root")),
                conda_packages: Some(PathBuf::from("/shared/pkgs")),
                pypi_mapping: Some(PathBuf::from("/local/mapping")),
                netfs_redirect: NetfsRedirect::Always,
                ..CacheConfig::default()
            },
            // Deprecated keys
            change_ps1: None,
            force_activate: None,
        };
        let original_other = other.clone();
        config = config.merge_config(other);
        assert_eq!(config, original_other);
    }
    #[test]
    fn test_from_shared_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(
            &path,
            r#"
            default-channels = ["conda-forge"]
            tls-no-verify = true
            pinning-strategy = "no-pin"

            [shell]
            force-activate = true
            "#,
        )
        .unwrap();

        let config = Config::from_shared_path(&path).unwrap();

        // Common keys are honored.
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
        );
        assert_eq!(config.tls_no_verify, Some(true));
        // Pixi-only keys are ignored in shared files, even though pixi
        // understands them in its own files.
        assert_eq!(config.pinning_strategy, None);
        assert_eq!(config.shell, ShellConfig::default());
        assert_eq!(config.loaded_from, vec![path]);
    }

    #[test]
    fn test_from_shared_path_keeps_index_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(
            &path,
            r#"
            [index-config]
            write-zst = false

            [index-config."s3://bucket/staging"]
            write-shards = false
            "#,
        )
        .unwrap();

        let config = Config::from_shared_path(&path).unwrap();

        // The default applies everywhere, the per-channel entry only to the
        // channel it names.
        let staging = config.index_config.resolve("s3://bucket/staging");
        assert_eq!(staging.write_zst, Some(false));
        assert_eq!(staging.write_shards, Some(false));

        let other = config.index_config.resolve("s3://bucket/stable");
        assert_eq!(other.write_zst, Some(false));
        assert_eq!(other.write_shards, None);
    }

    #[test]
    fn test_index_config_merges_across_layers() {
        let shared = Config {
            index_config: IndexConfig {
                default: IndexChannelConfig {
                    write_zst: Some(false),
                    write_shards: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let pixi = Config {
            index_config: IndexConfig {
                default: IndexChannelConfig {
                    write_shards: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };

        let merged = shared.merge_config(pixi).index_config.resolve("s3://any");
        // The pixi layer wins where it sets a key, the shared one survives
        // where it does not.
        assert_eq!(merged.write_shards, Some(true));
        assert_eq!(merged.write_zst, Some(false));
    }

    #[test]
    fn test_extra_index_urls_merge_by_url() {
        let (system, _) = Config::from_toml(
            r#"
            [pypi-config]
            extra-index-urls = ["https://a.com/simple", "https://b.com/simple"]
            "#,
            None,
        )
        .unwrap();
        let (user, _) = Config::from_toml(
            r#"
            [pypi-config]
            extra-index-urls = [{ url = "https://a.com/simple", exclude-newer = "7d" }, "https://c.com/simple"]
            "#,
            None,
        )
        .unwrap();

        let merged = system.merge_config(user);
        let actual: toml::Table = format!(
            "v = {}",
            extra_index_urls_to_toml(&merged.pypi_config().extra_index_urls).unwrap()
        )
        .parse()
        .unwrap();
        let expected: toml::Table = r#"v = [{ url = "https://a.com/simple", exclude-newer = "7d" }, "https://b.com/simple", "https://c.com/simple"]"#
            .parse()
            .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_from_shared_path_keeps_deprecated_tls_root_certs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(&path, "tls-root-certs = \"native\"\n").unwrap();

        // The deprecated spelling still resolves to the system store, which
        // is what the warning tells the user to write instead.
        let config = Config::from_shared_path(&path).unwrap();
        assert_eq!(config.tls_root_certs, Some(TlsRootCerts::System));
    }

    #[test]
    fn test_from_shared_path_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.toml");

        assert!(matches!(
            Config::from_shared_path(&path),
            Err(ConfigError::FileNotFound(_))
        ));
    }

    #[test]
    fn test_shared_config_loses_against_pixi_config() {
        let dir = tempfile::tempdir().unwrap();

        let shared_path = dir.path().join("shared.toml");
        fs_err::write(
            &shared_path,
            r#"
            default-channels = ["shared-channel"]
            tls-no-verify = true
            "#,
        )
        .unwrap();

        let pixi_path = dir.path().join("pixi.toml");
        fs_err::write(&pixi_path, "default-channels = [\"pixi-channel\"]\n").unwrap();

        let shared = Config::from_shared_path(&shared_path).unwrap();
        let pixi = Config::from_path(&pixi_path).unwrap();
        let config = shared.merge_config(pixi);

        // The pixi file wins where both set a key.
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("pixi-channel").unwrap()]
        );
        // Keys only the shared file sets survive.
        assert_eq!(config.tls_no_verify, Some(true));
        assert_eq!(config.loaded_from, vec![pixi_path, shared_path]);
    }

    #[test]
    fn test_config_search_locations_order() {
        let locations = config_search_locations();

        // Pixi keeps computing its own paths, so a rebranded build reads the
        // files it writes.
        let pixi_paths: Vec<_> = locations
            .iter()
            .filter(|location| location.layer == ConfigLayer::Tool)
            .map(|location| location.path.clone())
            .collect();
        let expected: Vec<_> = std::iter::once(ConfigPath::System(config_path_system()))
            .chain(user_paths(config_path_global()))
            .collect();
        assert_eq!(pixi_paths, expected);

        // The system files come first, and within each level the shared file
        // comes before the pixi one.
        let layers: Vec<_> = locations.iter().map(|location| location.layer).collect();
        assert_eq!(layers[0], ConfigLayer::Shared);
        assert_eq!(layers[1], ConfigLayer::Tool);
        assert_eq!(
            locations[0].path,
            ConfigPath::System(shared_system_config_path())
        );
        assert_eq!(locations[1].path, ConfigPath::System(config_path_system()));

        let user_layers = &layers[2..];
        let first_pixi = user_layers
            .iter()
            .position(|layer| *layer == ConfigLayer::Tool)
            .expect("there is at least one user-level pixi path");
        assert!(
            user_layers[first_pixi..]
                .iter()
                .all(|layer| *layer == ConfigLayer::Tool),
            "no shared file may sit above a user-level pixi file"
        );
    }

    #[rstest]
    fn test_user_config_write_path_matches_load_precedence(
        #[values(ConfigLayer::Shared, ConfigLayer::Tool)] layer: ConfigLayer,
        #[values(
            [true, true, true],
            [true, true, false],
            [true, false, false],
            [false, true, true],
            [false, true, false],
            [false, false, true]
        )]
        existing: [bool; 3],
    ) {
        let directory = tempfile::tempdir().unwrap();
        let candidates: Vec<_> = ["xdg.toml", "user.toml", "home.toml"]
            .map(|name| directory.path().join(name))
            .into();
        for (path, exists) in candidates.iter().zip(existing) {
            if exists {
                fs_err::write(path, "tls-no-verify = true\n").unwrap();
            }
        }
        let selected = user_config_write_path_from(candidates.clone(), layer).unwrap();
        let expected = existing.iter().rposition(|exists| *exists).unwrap();
        assert_eq!(selected, candidates[expected]);
        fs_err::write(&selected, "tls-no-verify = false\n").unwrap();

        let locations = match layer {
            ConfigLayer::Shared => layer_locations(user_paths(candidates), Vec::new()),
            ConfigLayer::Tool => layer_locations(Vec::new(), user_paths(candidates)),
        };
        let mut config = Config::default();
        for location in locations {
            match Config::from_location(&location) {
                Ok(loaded) => config = config.merge_config(loaded),
                Err(ConfigError::FileNotFound(_)) => {}
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(config.tls_no_verify, Some(false));
    }

    #[rstest]
    #[case(ConfigLayer::Shared, 0)]
    #[case(ConfigLayer::Tool, 2)]
    fn test_user_config_write_path_fallback(#[case] layer: ConfigLayer, #[case] fallback: usize) {
        let directory = tempfile::tempdir().unwrap();
        let candidates: Vec<_> = ["xdg.toml", "user.toml", "home.toml"]
            .map(|name| directory.path().join(name))
            .into();
        assert_eq!(
            user_config_write_path_from(candidates.clone(), layer),
            Some(candidates[fallback].clone())
        );
        assert_eq!(user_config_write_path_from(Vec::new(), layer), None);
    }

    #[test]
    fn test_config_merge_multiple() {
        let mut config = Config::default();
        let other = Config {
            default_channels: vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()],
            channel_config: ChannelConfig::default_with_root_dir(PathBuf::from("/root/dir")),
            tls_no_verify: Some(true),
            detached_environments: Some(DetachedEnvironments::Path(PathBuf::from("/path/to/envs"))),
            concurrency: ConcurrencyConfig {
                solves: 5,
                ..ConcurrencyConfig::default()
            },
            s3_options: S3OptionsMap(IndexMap::from([
                (
                    "bucket1".into(),
                    S3Options {
                        endpoint_url: Url::parse("https://my-s3-host").unwrap(),
                        region: "us-east-1".to_string(),
                        addressing_style: S3AddressingStyle::VirtualHost,
                    },
                ),
                (
                    "bucket2".into(),
                    S3Options {
                        endpoint_url: Url::parse("https://my-s3-host").unwrap(),
                        region: "us-east-1".to_string(),
                        addressing_style: S3AddressingStyle::VirtualHost,
                    },
                ),
            ])),
            ..Default::default()
        };
        config = config.merge_config(other);
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
        );
        assert_eq!(config.tls_no_verify, Some(true));
        assert_eq!(
            config.detached_environments_dir().unwrap(),
            Some(PathBuf::from("/path/to/envs"))
        );
        assert!(config.s3_options.0.contains_key("bucket1"));

        let other2 = Config {
            default_channels: vec![NamedChannelOrUrl::from_str("channel").unwrap()],
            channel_config: ChannelConfig::default_with_root_dir(PathBuf::from("/root/dir2")),
            tls_no_verify: Some(false),
            detached_environments: Some(DetachedEnvironments::Path(PathBuf::from(
                "/path/to/envs2",
            ))),
            s3_options: S3OptionsMap(IndexMap::from([(
                "bucket2".into(),
                S3Options {
                    endpoint_url: Url::parse("https://my-new-s3-host").unwrap(),
                    region: "us-east-1".to_string(),
                    addressing_style: S3AddressingStyle::VirtualHost,
                },
            )])),
            ..Default::default()
        };

        config = config.merge_config(other2);
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("channel").unwrap()]
        );
        assert_eq!(config.tls_no_verify, Some(false));
        assert_eq!(
            config.detached_environments_dir().unwrap(),
            Some(PathBuf::from("/path/to/envs2"))
        );
        assert_eq!(config.max_concurrent_solves(), 5);
        assert!(config.s3_options.0.contains_key("bucket1"));
        assert!(config.s3_options.0.contains_key("bucket2"));
        assert!(
            config.s3_options.0["bucket2"]
                .endpoint_url
                .to_string()
                .contains("my-new-s3-host")
        );

        let d = Path::new(&env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("config");

        let config_1 = Config::from_path(&d.join("config_1.toml")).unwrap();
        let config_2 = Config::from_path(&d.join("config_2.toml")).unwrap();
        let config_2 = Config {
            channel_config: ChannelConfig::default_with_root_dir(PathBuf::from("/root/dir")),
            detached_environments: Some(DetachedEnvironments::Boolean(true)),
            ..config_2
        };

        let merged = config_1.merge_config(config_2);
        assert!(merged.s3_options.0.contains_key("bucket1"));
        assert_eq!(
            merged.default_channels,
            ["conda-forge", "bioconda", "defaults"]
                .map(|channel| NamedChannelOrUrl::from_str(channel).unwrap())
        );
        assert_eq!(merged.tls_no_verify, Some(false));
        assert_eq!(merged.shell.change_ps1, Some(true));
        assert_eq!(
            merged.mirrors[&Url::parse("https://conda.anaconda.org/conda-forge").unwrap()],
            vec![Url::parse("whatever://config_2").unwrap()]
        );
        assert_eq!(
            merged.loaded_from,
            vec![d.join("config_2.toml"), d.join("config_1.toml")]
        );
    }

    #[test]
    fn test_parse_kebab_and_snake_case() {
        let toml = r#"
            default_channels = ["conda-forge"]
            change_ps1 = true
            tls_no_verify = false
            authentication_override_file = "/path/to/your/override.json"
            [mirrors]
            "https://conda.anaconda.org/conda-forge" = [
                "https://prefix.dev/conda-forge"
            ]
            [repodata_config]
            disable_bzip2 = true
            disable_zstd = true
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
        );
        assert_eq!(config.tls_no_verify, Some(false));
        assert_eq!(
            config.authentication_override_file,
            Some(PathBuf::from("/path/to/your/override.json"))
        );
        assert_eq!(config.change_ps1, Some(true));
        assert_eq!(
            config
                .mirrors
                .get(&Url::parse("https://conda.anaconda.org/conda-forge").unwrap()),
            Some(&vec![Url::parse("https://prefix.dev/conda-forge").unwrap()])
        );
        let repodata_config = config.repodata_config;
        assert_eq!(repodata_config.default.disable_bzip2, Some(true));
        assert_eq!(repodata_config.default.disable_zstd, Some(true));
        assert_eq!(repodata_config.default.disable_sharded, None);
        // See if the toml parses in kebab-case
        let toml = r#"
            default-channels = ["conda-forge"]
            change-ps1 = true
            tls-no-verify = false
            authentication-override-file = "/path/to/your/override.json"
            [mirrors]
            "https://conda.anaconda.org/conda-forge" = [
                "https://prefix.dev/conda-forge"
            ]
            [repodata-config]
            disable-jlap = true
            disable-bzip2 = true
            disable-zstd = true
            disable-sharded = true
        "#;
        Config::from_toml(toml, None).unwrap();
    }

    #[test]
    fn test_alter_config() {
        // Calls get_cache_dir() / cache_dir_for(), which read PIXI_CACHE_DIR;
        // serialize against other tests that mutate the process env.
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let mut config = Config::default();
        config
            .set("default-channels", Some(r#"["conda-forge"]"#.to_string()))
            .unwrap();
        assert_eq!(
            config.default_channels,
            vec![NamedChannelOrUrl::from_str("conda-forge").unwrap()]
        );

        config
            .set("tls-no-verify", Some("true".to_string()))
            .unwrap();
        assert_eq!(config.tls_no_verify, Some(true));

        config
            .set(
                "authentication-override-file",
                Some("/path/to/your/override.json".to_string()),
            )
            .unwrap();
        assert_eq!(
            config.authentication_override_file,
            Some(PathBuf::from("/path/to/your/override.json"))
        );

        config
            .set("detached-environments", Some("true".to_string()))
            .unwrap();
        assert_eq!(
            config.detached_environments_dir().unwrap().unwrap(),
            get_cache_dir()
                .unwrap()
                .join(consts::ENVIRONMENTS_DIR)
                .as_path()
        );

        // Must be absolute on every platform; `/path/to/envs` is not on Windows.
        let envs_dir = std::env::temp_dir().join("envs");
        config
            .set(
                "detached-environments",
                Some(envs_dir.to_string_lossy().into_owned()),
            )
            .unwrap();
        assert_eq!(config.detached_environments_dir().unwrap(), Some(envs_dir));

        config
            .set("mirrors", Some(r#"{"https://conda.anaconda.org/conda-forge": ["https://prefix.dev/conda-forge"]}"#.to_string()))
            .unwrap();
        assert_eq!(
            config
                .mirrors
                .get(&Url::parse("https://conda.anaconda.org/conda-forge").unwrap()),
            Some(&vec![Url::parse("https://prefix.dev/conda-forge").unwrap()])
        );

        config
            .set(
                "pypi-config.index-url",
                Some("https://pypi.org/simple".to_string()),
            )
            .unwrap();
        assert_eq!(
            config.pypi_config().index_url,
            Some(Url::parse("https://pypi.org/simple").unwrap())
        );

        config
            .set(
                "pypi-config.extra-index-urls",
                Some(r#"["https://pypi.org/simple2"]"#.to_string()),
            )
            .unwrap();
        assert!(config.pypi_config().extra_index_urls.len() == 1);

        config
            .set(
                "pypi-config.keyring-provider",
                Some("subprocess".to_string()),
            )
            .unwrap();
        assert_eq!(
            config.pypi_config().keyring_provider,
            Some(KeyringProvider::Subprocess)
        );

        let deprecated = config.set("change-ps1", None);
        assert!(deprecated.is_err());
        assert!(deprecated.unwrap_err().to_string().contains("deprecated"));

        config.set("shell.change-ps1", None).unwrap();
        assert_eq!(config.change_ps1, None);

        config
            .set("concurrency.solves", Some("10".to_string()))
            .unwrap();
        assert_eq!(config.max_concurrent_solves(), 10);
        config
            .set("concurrency.solves", Some("1".to_string()))
            .unwrap();

        config
            .set("concurrency.downloads", Some("10".to_string()))
            .unwrap();
        assert_eq!(config.max_concurrent_downloads(), 10);
        config
            .set("concurrency.downloads", Some("1".to_string()))
            .unwrap();

        assert_eq!(config.max_concurrent_downloads(), 1);

        config.set("s3-options.my-bucket", Some(r#"{"endpoint-url": "http://localhost:9000", "addressing-style": "path", "region": "auto"}"#.to_string())).unwrap();
        let s3_options = config.s3_options.0.get("my-bucket").unwrap();
        assert!(
            s3_options
                .endpoint_url
                .to_string()
                .contains("http://localhost:9000")
        );
        assert_eq!(s3_options.addressing_style, S3AddressingStyle::Path);
        assert_eq!(s3_options.region, "auto");

        // Test tool-platform
        config
            .set("tool-platform", Some("linux-64".to_string()))
            .unwrap();
        assert_eq!(config.tool_platform, Some(Subdir::Linux64));

        // Test run-post-link-scripts
        config
            .set("run-post-link-scripts", Some("insecure".to_string()))
            .unwrap();
        assert_eq!(
            config.run_post_link_scripts,
            Some(RunPostLinkScripts::Insecure)
        );

        // Test shell.force-activate
        config
            .set("shell.force-activate", Some("true".to_string()))
            .unwrap();
        assert_eq!(config.shell.force_activate, Some(true));

        // Test shell.source-completion-scripts
        config
            .set("shell.source-completion-scripts", Some("false".to_string()))
            .unwrap();
        assert_eq!(config.shell.source_completion_scripts, Some(false));

        // Test experimental.use-environment-activation-cache
        config
            .set(
                "experimental.use-environment-activation-cache",
                Some("true".to_string()),
            )
            .unwrap();
        assert_eq!(
            config.experimental.use_environment_activation_cache,
            Some(true)
        );

        // Test experimental.conda-script
        config
            .set("experimental.conda-script", Some("true".to_string()))
            .unwrap();
        assert_eq!(config.experimental.conda_script, Some(true));
        assert!(config.experimental_conda_script());

        // Test more repodata-config options
        // disable-jlap has been removed — setting it should error
        assert!(
            config
                .set("repodata-config.disable-jlap", Some("true".to_string()))
                .is_err()
        );

        config
            .set("repodata-config.disable-bzip2", Some("true".to_string()))
            .unwrap();
        let repodata_config = config.repodata_config();
        assert_eq!(repodata_config.default.disable_bzip2, Some(true));

        config
            .set("repodata-config.disable-zstd", Some("false".to_string()))
            .unwrap();
        let repodata_config = config.repodata_config();
        assert_eq!(repodata_config.default.disable_zstd, Some(false));

        config
            .set("repodata-config.disable-sharded", Some("true".to_string()))
            .unwrap();
        let repodata_config = config.repodata_config();
        assert_eq!(repodata_config.default.disable_sharded, Some(true));

        // Test pypi-config.allow-insecure-host
        config
            .set(
                "pypi-config.allow-insecure-host",
                Some(r#"["pypi.example.com"]"#.to_string()),
            )
            .unwrap();
        assert_eq!(config.pypi_config().allow_insecure_host.len(), 1);

        // Test proxy-config
        config
            .set(
                "proxy-config.http",
                Some("http://proxy.example.com:8080".to_string()),
            )
            .unwrap();
        assert_eq!(
            config.proxy_config.http,
            Some(Url::parse("http://proxy.example.com:8080").unwrap())
        );

        config
            .set(
                "proxy-config.https",
                Some("https://proxy.example.com:8080".to_string()),
            )
            .unwrap();
        assert_eq!(
            config.proxy_config.https,
            Some(Url::parse("https://proxy.example.com:8080").unwrap())
        );

        config
            .set(
                "proxy-config.non-proxy-hosts",
                Some(r#"["localhost", "127.0.0.1"]"#.to_string()),
            )
            .unwrap();
        assert_eq!(config.proxy_config.non_proxy_hosts.len(), 2);

        // Test s3-options with individual keys
        config
            .set(
                "s3-options.test-bucket.endpoint-url",
                Some("http://localhost:9000".to_string()),
            )
            .unwrap();
        config
            .set(
                "s3-options.test-bucket.region",
                Some("us-east-1".to_string()),
            )
            .unwrap();
        config
            .set(
                "s3-options.test-bucket.addressing-style",
                Some("virtual-host".to_string()),
            )
            .unwrap();

        config
            .set("build.package-format", Some("tar-bz2:1".to_string()))
            .unwrap();
        assert_eq!(
            config.build.package_format,
            Some(PackageFormatAndCompression::from_str("tar-bz2:1").unwrap())
        );
        config
            .set(
                "build",
                Some(r#"{"package-format": "conda:max"}"#.to_string()),
            )
            .unwrap();
        assert_eq!(
            config.build.package_format,
            Some(PackageFormatAndCompression::from_str("conda:max").unwrap())
        );
        assert!(
            config
                .set("build.package-format", Some("zip".to_string()))
                .is_err()
        );

        // Test concurrency configuration
        config
            .set("concurrency.solves", Some("5".to_string()))
            .unwrap();
        assert_eq!(config.concurrency.solves, 5);

        config
            .set("concurrency.downloads", Some("25".to_string()))
            .unwrap();
        assert_eq!(config.concurrency.downloads, 25);

        // Test max-concurrent-solves (legacy accessor)
        assert_eq!(config.max_concurrent_solves(), 5);
        assert_eq!(config.max_concurrent_downloads(), 25);

        // Test concurrency full update (issue #6666)
        config.pypi_config.index_url = Some(Url::parse("https://my-index.test").unwrap());
        config
            .set(
                "concurrency",
                Some(r#"{"solves": 10, "downloads": 50}"#.to_string()),
            )
            .unwrap();
        assert_eq!(config.concurrency.solves, 10);
        assert_eq!(config.concurrency.downloads, 50);
        assert_eq!(
            config.pypi_config.index_url,
            Some(Url::parse("https://my-index.test").unwrap())
        );

        config.set("concurrency", None).unwrap();
        assert_eq!(
            config.concurrency.solves,
            ConcurrencyConfig::default().solves
        );
        assert_eq!(
            config.concurrency.downloads,
            ConcurrencyConfig::default().downloads
        );
        assert_eq!(
            config.pypi_config.index_url,
            Some(Url::parse("https://my-index.test").unwrap())
        );

        // Test tls-no-verify
        config
            .set("tls-no-verify", Some("true".to_string()))
            .unwrap();
        assert_eq!(config.tls_no_verify, Some(true));

        // Test tls-root-certs
        config
            .set("tls-root-certs", Some("system".to_string()))
            .unwrap();
        assert_eq!(config.tls_root_certs, Some(TlsRootCerts::System));

        // The deprecated `native` spelling still deserializes.
        config
            .set("tls-root-certs", Some("native".to_string()))
            .unwrap();
        #[allow(deprecated)]
        let expected_legacy = TlsRootCerts::LegacyNative;
        assert_eq!(config.tls_root_certs, Some(expected_legacy));

        // Test mirrors
        config
            .set(
                "mirrors",
                Some(r#"{"https://conda.anaconda.org/conda-forge": ["https://prefix.dev/conda-forge"]}"#.to_string()),
            )
            .unwrap();
        assert_eq!(config.mirrors.len(), 1);

        // Test detached-environments
        config
            .set(
                "detached-environments",
                Some(std::env::temp_dir().to_string_lossy().into_owned()),
            )
            .unwrap();
        assert!(matches!(
            config.detached_environments,
            Some(DetachedEnvironments::Path(_))
        ));

        // Test pinning-strategy
        config
            .set("pinning-strategy", Some("semver".to_string()))
            .unwrap();
        assert_eq!(config.pinning_strategy, Some(PinningStrategy::Semver));

        config.set("unknown-key", None).unwrap_err();
    }

    #[test]
    fn test_set_errors_name_the_key() {
        let mut config = Config::default();

        let err = config.set("offline", Some("maybe".into())).unwrap_err();
        assert_eq!(err.to_string(), "invalid value for `offline`");
        assert_eq!(
            std::error::Error::source(&err).unwrap().to_string(),
            "provided string was not `true` or `false`"
        );

        for key in ["s3-options", "s3-options.bucket", "concurrency.solves"] {
            let err = config.set(key, None).unwrap_err();
            assert_eq!(err.to_string(), format!("`{key}` requires a value"));
        }
    }

    #[rstest]
    #[case("pinning-strategy", None, None)]
    #[case("pinning-strategy", Some("semver".to_string()), Some(PinningStrategy::Semver))]
    #[case("pinning-strategy", Some("no-pin".to_string()), Some(PinningStrategy::NoPin))]
    #[case("pinning-strategy", Some("exact-version".to_string()), Some(PinningStrategy::ExactVersion))]
    #[case("pinning-strategy", Some("latest-up".to_string()), Some(PinningStrategy::LatestUp))]
    #[case("pinning-strategy", Some("major".to_string()), Some(PinningStrategy::Major))]
    #[case("pinning-strategy", Some("minor".to_string()), Some(PinningStrategy::Minor))]
    fn test_set_pinning_strategy(
        #[case] key: &str,
        #[case] value: Option<String>,
        #[case] expected: Option<PinningStrategy>,
    ) {
        let mut config = Config::default();
        config.set(key, value).unwrap();
        assert_eq!(config.pinning_strategy, expected);
    }

    #[test]
    fn test_version_constraints() {
        let versions = vec![
            vec!["1.2.3"],
            vec!["0.0.0"],
            vec!["1!1"],
            vec!["1!0.0.0"],
            vec!["1.2.3a1"],
            vec!["1.2.3a1", "1.2.3"],
            vec!["1.2.3", "1.2.3a1", "1.2.3b1", "1.2.3rc1", "2", "10000"],
            vec!["1.2.0", "1.3.0"],
            vec!["0.2.0", "0.3.0"],
            vec!["0.2.0", "1.3.0"],
            vec!["1.2"],
            vec!["1.2", "2"],
            vec!["1.2", "1!2.0"],
            vec!["24.2"],
        ];

        // We could use `strum` for this, but it requires another dependency
        let strategies = vec![
            PinningStrategy::Semver,
            PinningStrategy::Major,
            PinningStrategy::Minor,
            PinningStrategy::ExactVersion,
            PinningStrategy::LatestUp,
            PinningStrategy::NoPin,
        ];

        let results = strategies
            .into_iter()
            .map(|strategy| {
                let constraints: Vec<String> = versions
                    .iter()
                    .map(|v| {
                        let constraint = strategy
                            .determine_version_constraint(
                                v.clone()
                                    .into_iter()
                                    .map(|v| v.parse().unwrap())
                                    .collect::<Vec<Version>>()
                                    .as_slice(),
                            )
                            .unwrap()
                            .to_string();
                        format!("{} from {}", constraint, v.join(", "))
                    })
                    .collect();
                format!(
                    "### Strategy: '{:?}'\n{}\n",
                    strategy,
                    constraints.join("\n")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(results);
    }

    #[test]
    fn test_repodata_config() {
        let toml = r#"
            [repodata-config]
            disable-bzip2 = true
            disable-zstd = true
            disable-sharded = true

            [repodata-config."https://prefix.dev/conda-forge"]
            disable-bzip2 = false
            disable-zstd = false
            disable-sharded = false

            [repodata-config."https://conda.anaconda.org/conda-forge"]
            disable-bzip2 = false
            disable-zstd = false
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        let repodata_config = config.repodata_config();
        assert_eq!(repodata_config.default.disable_bzip2, Some(true));
        assert_eq!(repodata_config.default.disable_zstd, Some(true));
        assert_eq!(repodata_config.default.disable_sharded, Some(true));

        let per_channel = repodata_config.clone().per_channel;
        assert_eq!(per_channel.len(), 2);

        let prefix_config = per_channel
            .get(&Url::from_str("https://prefix.dev/conda-forge").unwrap())
            .unwrap();
        assert_eq!(prefix_config.disable_bzip2, Some(false));
        assert_eq!(prefix_config.disable_zstd, Some(false));
        assert_eq!(prefix_config.disable_sharded, Some(false));

        let anaconda_config = per_channel
            .get(&Url::from_str("https://conda.anaconda.org/conda-forge").unwrap())
            .unwrap();
        assert_eq!(anaconda_config.disable_bzip2, Some(false));
        assert_eq!(anaconda_config.disable_zstd, Some(false));
        assert_eq!(anaconda_config.disable_sharded, None);
    }

    #[test]
    fn test_proxy_config_parse() {
        let toml = r#"
            [proxy-config]
            https = "http://proxy-for-https"
            http = "http://proxy-for-http"
            non-proxy-hosts = [ "a.com" ]
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(
            config.proxy_config.https,
            Some(Url::parse("http://proxy-for-https").unwrap())
        );
        assert_eq!(
            config.proxy_config.http,
            Some(Url::parse("http://proxy-for-http").unwrap())
        );
        assert_eq!(config.proxy_config.non_proxy_hosts.len(), 1);
        assert_eq!(config.proxy_config.non_proxy_hosts[0], "a.com");
    }

    use std::str::FromStr;

    use super::PackageFormatAndCompression;

    // We exercise the `FromStr` parse path and compare via the canonical
    // `archive:level` string emitted by the type's `Serialize` impl.
    fn parsed_as(input: &str) -> String {
        let p = PackageFormatAndCompression::from_str(input).unwrap();
        serde_json::to_string(&p).unwrap()
    }

    #[test]
    fn test_parse_packaging() {
        assert_eq!(parsed_as("tar-bz2"), "\"tarbz2:default\"");
        assert_eq!(parsed_as("conda"), "\"conda:default\"");
        assert_eq!(parsed_as("tar-bz2:1"), "\"tarbz2:1\"");
        assert_eq!(parsed_as(".tar.bz2:max"), "\"tarbz2:max\"");
        assert_eq!(parsed_as("tarbz2:5"), "\"tarbz2:5\"");
        assert_eq!(parsed_as("conda:1"), "\"conda:1\"");
        assert_eq!(parsed_as("conda:max"), "\"conda:max\"");
        assert_eq!(parsed_as("conda:-5"), "\"conda:-5\"");
        assert_eq!(parsed_as("conda:fast"), "\"conda:min\"");
    }

    // Serialize env-var-sensitive tests so they don't race against each other.
    // Parallel cargo-test threads share the process environment, and
    // cache_dir_for / is_network_filesystem read several env vars.
    static NETFS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ScopedEnv {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl ScopedEnv {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: tests take NETFS_ENV_LOCK before touching the process env,
            // so no other thread is reading/writing env simultaneously.
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }

        fn unset(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: see `set` above.
            unsafe { std::env::remove_var(key) };
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            // SAFETY: see `ScopedEnv::set`.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn netfs_force_redirect_env_wins() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");
        assert!(is_network_filesystem(&PathBuf::from("/tmp")));
    }

    #[test]
    fn netfs_disable_beats_force() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _disable = ScopedEnv::set("PIXI_DISABLE_NETFS_REDIRECT", "1");
        assert!(!is_network_filesystem(&PathBuf::from("/tmp")));
    }

    #[test]
    fn netfs_local_tempdir_is_not_network() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::unset("PIXI_FORCE_NETFS_REDIRECT");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");
        // CI runners and local dev both have /tmp (or macOS equivalent) on
        // local disk. If this ever fails the test runner is itself on NFS.
        assert!(!is_network_filesystem(&std::env::temp_dir()));
    }

    #[test]
    fn cache_dir_for_honors_user_pinned_cache_dir() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        // Even with force-redirect set, an explicit user pin must win.
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let root = std::env::temp_dir().join("pinned");
        let _pin = ScopedEnv::set("PIXI_CACHE_DIR", &root);
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");

        let got = Config::default()
            .cache_dir_for(CacheKind::PypiMapping)
            .unwrap();
        assert_eq!(got, root.join("conda-pypi-mapping"));
    }

    #[test]
    fn cache_dir_for_redirects_local_kinds_when_network_detected() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");

        let got = Config::default()
            .cache_dir_for(CacheKind::PypiMapping)
            .unwrap();

        assert!(got.ends_with("conda-pypi-mapping"));
        assert!(got.starts_with(node_local_scratch_dir()));
    }

    #[test]
    fn cache_dir_for_keeps_shared_kinds_on_netfs() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");

        // The conda package cache benefits from being on a shared filesystem;
        // it should not be redirected to node-local scratch even when the
        // root looks like netfs.
        let got = Config::default()
            .cache_dir_for(CacheKind::CondaPackages)
            .unwrap();
        assert!(got.ends_with(consts::CONDA_PACKAGE_CACHE_DIR));
        assert!(!got.starts_with(node_local_scratch_dir()));
    }

    #[test]
    fn cache_dir_for_passes_through_when_local() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::unset("PIXI_FORCE_NETFS_REDIRECT");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");

        let got = Config::default()
            .cache_dir_for(CacheKind::PypiMapping)
            .unwrap();
        let expected = get_cache_dir().unwrap().join("conda-pypi-mapping");
        assert_eq!(got, expected);
    }

    #[test]
    fn cache_kind_config_key_matches_toml_field() {
        // Regression for #6281: the netfs-redirect warning suggests
        // `[cache.<config_key>]`, which must be a key the parser actually
        // accepts. Round-trip each kind's config_key through TOML and assert
        // it populates that kind's per-kind path.
        let kinds = [
            CacheKind::CondaPackages,
            CacheKind::Repodata,
            CacheKind::PypiWheels,
            CacheKind::PypiMapping,
            CacheKind::ExecEnvironments,
            CacheKind::BuildToolEnvironments,
            CacheKind::DetachedEnvironments,
            CacheKind::VirtualPackageDetectors,
        ];
        for kind in kinds {
            let toml = format!("{} = \"/abs/path\"\n", kind.config_key());
            let cache: CacheConfig = toml_edit::de::from_str(&toml)
                .unwrap_or_else(|e| panic!("'{}' did not parse: {e}", kind.config_key()));
            assert_eq!(
                cache.path_for(kind),
                Some(Path::new("/abs/path")),
                "config_key '{}' did not populate the path for {:?}",
                kind.config_key(),
                kind,
            );
        }
    }

    #[test]
    fn cache_dir_for_per_kind_path_override_wins() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        // Even when redirection is forced and a config-level root is set,
        // the per-kind [cache.pypi-mapping] path should override.
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");

        let config = Config {
            cache: CacheConfig {
                root: Some(PathBuf::from("/some/configured/root")),
                pypi_mapping: Some(PathBuf::from("/explicit/per/kind/path")),
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        let got = config.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert_eq!(got, PathBuf::from("/explicit/per/kind/path"));
    }

    #[test]
    fn cache_dir_for_workspace_pypi_mapping_override_wins() {
        // Regression test for #6281: a workspace-level `[cache.pypi-mapping]`
        // override (merged on top of the global config) must be honored when
        // resolving the conda-pypi mapping cache path. Previously the mapping
        // client resolved through a global-only path and silently ignored the
        // workspace override, so the netfs redirect kept firing.
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        // Force the redirect so that, without the override, the path would be
        // rewritten to node-local scratch and the warning would fire.
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");

        // The global (system + user) layer has no per-kind override.
        let global = Config::default();
        // The workspace `.pixi/config.toml` sets the mapping cache path.
        let workspace = Config {
            cache: CacheConfig {
                pypi_mapping: Some(PathBuf::from("/workspace/conda-pypi-mapping")),
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        // `merge_config` mirrors how the workspace config is layered onto the
        // global config; this merged `Config` is what the mapping client now
        // consults.
        let merged = global.merge_config(workspace);

        let got = merged.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert_eq!(got, PathBuf::from("/workspace/conda-pypi-mapping"));
        // And crucially the path is *not* redirected to node-local scratch.
        assert!(!got.starts_with(node_local_scratch_dir()));
    }

    #[test]
    fn cache_dir_for_config_root_acts_like_user_pin() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");

        // [cache.root] in config should behave like a user pin: no redirect
        // even with FORCE_NETFS_REDIRECT, because the user explicitly chose
        // this location.
        let config = Config {
            cache: CacheConfig {
                root: Some(PathBuf::from("/configured/root")),
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        let got = config.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert_eq!(got, PathBuf::from("/configured/root/conda-pypi-mapping"));
    }

    #[test]
    fn cache_dir_for_netfs_redirect_never_disables_redirect() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");

        let config = Config {
            cache: CacheConfig {
                netfs_redirect: NetfsRedirect::Never,
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        let got = config.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert!(!got.starts_with(node_local_scratch_dir()));
    }

    #[test]
    fn cache_config_parses_from_toml() {
        let toml = r#"
            [cache]
            root = "/shared/hpc"
            conda-packages = "/shared/hpc/pkgs"
            pypi-mapping = "/local/scratch/mapping"
            netfs-redirect = "never"
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(config.cache.root, Some(PathBuf::from("/shared/hpc")));
        assert_eq!(
            config.cache.conda_packages,
            Some(PathBuf::from("/shared/hpc/pkgs"))
        );
        assert_eq!(
            config.cache.pypi_mapping,
            Some(PathBuf::from("/local/scratch/mapping"))
        );
        assert_eq!(config.cache.netfs_redirect, NetfsRedirect::Never);
    }

    #[test]
    fn cache_config_expands_tilde_in_paths() {
        let home_dir = dirs::home_dir().expect("home dir resolves on test host");
        let toml = r#"
            [cache]
            root = "~/.cache/pixi"
            pypi-mapping = "~/scratch/mapping"
        "#;
        let (config, _) = Config::from_toml(toml, None).unwrap();
        assert_eq!(config.cache.root, Some(home_dir.join(".cache/pixi")));
        assert_eq!(
            config.cache.pypi_mapping,
            Some(home_dir.join("scratch/mapping"))
        );
    }

    #[test]
    fn cache_config_rejects_relative_paths_on_validate() {
        let cfg = CacheConfig {
            pypi_mapping: Some(PathBuf::from("not-absolute")),
            ..CacheConfig::default()
        };
        let err = cfg.validate().unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("cache.pypi-mapping"),
            "error should name the offending field, got: {msg}"
        );
        assert!(
            msg.contains("must be an absolute path"),
            "error should explain the requirement, got: {msg}"
        );
    }

    #[test]
    fn cache_config_validate_passes_when_unset() {
        // An empty CacheConfig is valid (no paths to check).
        CacheConfig::default().validate().unwrap();
    }

    #[test]
    fn cache_dir_for_per_kind_env_overrides_toml() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        // Even with a TOML per-kind path AND force-redirect set, the env var
        // wins and bypasses redirect.
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");
        let mapping = std::env::temp_dir().join("env-mapping");
        let _env = ScopedEnv::set("PIXI_CACHE_PYPI_MAPPING_DIR", &mapping);

        let config = Config {
            cache: CacheConfig {
                pypi_mapping: Some(std::env::temp_dir().join("toml-mapping")),
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        let got = config.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert_eq!(got, mapping);
    }

    #[test]
    fn cache_dir_for_per_kind_env_only_affects_named_kind() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::unset("PIXI_FORCE_NETFS_REDIRECT");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");
        let root = std::env::temp_dir().join("pinned");
        let repodata = std::env::temp_dir().join("env-repodata");
        let _cache = ScopedEnv::set("PIXI_CACHE_DIR", &root);
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _env = ScopedEnv::set("PIXI_CACHE_REPODATA_DIR", &repodata);

        // Repodata uses the env-var path verbatim.
        let got_repo = Config::default()
            .cache_dir_for(CacheKind::Repodata)
            .unwrap();
        assert_eq!(got_repo, repodata);

        // Other kinds keep their default subdir under the pinned root.
        let got_wheels = Config::default()
            .cache_dir_for(CacheKind::PypiWheels)
            .unwrap();
        assert_eq!(got_wheels, root.join(consts::PYPI_CACHE_DIR));
    }

    #[test]
    fn cache_dir_for_netfs_redirect_env_overrides_toml() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        // TOML says `always`, env says `never` — env wins, so no redirect.
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");
        let _redirect = ScopedEnv::set("PIXI_CACHE_NETFS_REDIRECT", "never");

        let config = Config {
            cache: CacheConfig {
                netfs_redirect: NetfsRedirect::Always,
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        let got = config.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert!(!got.starts_with(node_local_scratch_dir()));
    }

    #[test]
    fn cache_dir_for_netfs_redirect_env_invalid_falls_back_to_toml() {
        let _guard = NETFS_ENV_LOCK.lock().unwrap();
        let _force = ScopedEnv::set("PIXI_FORCE_NETFS_REDIRECT", "1");
        let _cache = ScopedEnv::unset("PIXI_CACHE_DIR");
        let _rattler = ScopedEnv::unset("RATTLER_CACHE_DIR");
        let _disable = ScopedEnv::unset("PIXI_DISABLE_NETFS_REDIRECT");
        let _redirect = ScopedEnv::set("PIXI_CACHE_NETFS_REDIRECT", "garbage");

        let config = Config {
            cache: CacheConfig {
                netfs_redirect: NetfsRedirect::Never,
                ..CacheConfig::default()
            },
            ..Config::default()
        };

        // Bad env value → ignored, TOML `never` still applies.
        let got = config.cache_dir_for(CacheKind::PypiMapping).unwrap();
        assert!(!got.starts_with(node_local_scratch_dir()));
    }

    #[test]
    fn config_validate_surfaces_cache_errors() {
        // Config::validate must propagate CacheConfig::validate failures so
        // bad cache paths are caught at load time, not at first cache use.
        let config = Config {
            cache: CacheConfig {
                conda_packages: Some(PathBuf::from("relative/dir")),
                ..CacheConfig::default()
            },
            ..Config::default()
        };
        let err = config.validate().unwrap_err();
        assert!(format!("{err}").contains("cache.conda-packages"));
    }

    #[test]
    fn describe_keys_matches_get_keys() {
        let config = Config::default();
        let keys: Set<&str> = config.get_keys().iter().copied().collect();
        let described: Set<&str> = config.describe_keys().iter().map(|opt| opt.key).collect();
        let missing: Vec<&str> = keys.difference(&described).copied().collect();
        let extra: Vec<&str> = described.difference(&keys).copied().collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "describe_keys() out of sync with get_keys(); missing: {missing:?}, extra: {extra:?}"
        );
    }

    #[test]
    fn describe_keys_have_non_empty_metadata() {
        for opt in Config::default().describe_keys() {
            assert!(
                !opt.description.is_empty(),
                "{} has no description",
                opt.key
            );
            assert!(!opt.value_type.is_empty(), "{} has no value_type", opt.key);
            assert!(!opt.default.is_empty(), "{} has no default", opt.key);
        }
    }
}
