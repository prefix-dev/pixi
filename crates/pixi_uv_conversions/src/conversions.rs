use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use crate::GitUrlWithPrefix;
use crate::git_url::decode_windows_drive_letter;
use pep440_rs::VersionSpecifiers;
use pixi_config::{Config, PyPIProxyIndex};
use pixi_git::{git::GitReference as PixiGitReference, sha::GitSha as PixiGitSha};
use pixi_manifest::pypi::{
    ResolvedPypiExcludeNewer,
    pypi_options::{
        FindLinksUrlOrPath, IndexStrategy, NoBinary, NoBuild, NoBuildIsolation, PrereleaseMode,
        PypiExtraIndex, PypiOptions,
    },
};
use pixi_record::{
    CondaEnvironmentFingerprint, LockedGitUrl, LockedGitUrlError, PinnedGitCheckout, PinnedGitSpec,
    PixiRecord,
};
use pixi_spec::{ExcludeNewer, GitReference as PixiReference};
use std::{collections::HashSet, fmt::Write};
use uv_configuration::BuildOptions;
use uv_configuration::TrustedHost;
use uv_distribution_types::{
    ConfigSettingEntry, ConfigSettings, ExcludeNewerOverride, GitDirectorySourceDist, Index,
    IndexLocations, IndexNameError, IndexUrl, PYPI_URL, ProxyIndex, ProxyIndexConfigError,
    ProxyIndexUpstream,
};
use uv_normalize::{InvalidNameError, PackageName};
use uv_pep508::{VerbatimUrl, VerbatimUrlError};
use uv_python_interpreter::PythonEnvironment;
use uv_redacted::{SafeUrl, policy::Stripped};

use crate::{ConversionError, VersionError, WorkspaceAnchor};

/// `config_settings` key carrying the conda-environment fingerprint.
const CONDA_ENVIRONMENT_CONFIG_SETTING: &str = "pixi-conda-environment";

/// Cache-only key for pixi's implicit `MACOSX_DEPLOYMENT_TARGET`.
const MACOS_DEPLOYMENT_TARGET_CONFIG_SETTING: &str = "pixi-macos-deployment-target";

/// Builds the [`ConfigSettings`] used to scope the PyPI source-build cache to the
/// conda environment: a wheel built against one set of conda dependencies is not
/// reused in an environment that resolves different ones (issue #6226).
///
/// The result is `config_settings` (the settings handed to the PEP 517 backend)
/// with the conda-environment fingerprint layered on top, so the cache key always
/// reflects the real backend settings as well; should those stop being empty, the
/// scoping keeps working.
///
/// uv folds `config_settings` into the built-wheel cache key, so this is applied
/// globally. It must only be used as the build context's *cache* settings, never
/// handed to the build dispatch that invokes the PEP 517 backend, since strict
/// backends like meson-python reject unknown keys (issue #6271).
pub fn pypi_cache_config_settings(
    config_settings: &ConfigSettings,
    conda_records: &[PixiRecord],
) -> ConfigSettings {
    let fingerprint = CondaEnvironmentFingerprint::new(conda_records);
    let entry =
        ConfigSettingEntry::from_str(&format!("{CONDA_ENVIRONMENT_CONFIG_SETTING}={fingerprint}"))
            .expect("the fingerprint is always a valid `KEY=VALUE` config setting");
    let fingerprint_settings: ConfigSettings = std::iter::once(entry).collect();
    config_settings.clone().merge(fingerprint_settings)
}

/// Add pixi's implicit `MACOSX_DEPLOYMENT_TARGET` to uv's source-build cache
/// key. The variable affects wheel tags, but third-party sdists may not declare
/// it in `[tool.uv].cache-keys`.
pub fn pypi_cache_config_settings_with_macos_deployment_target(
    config_settings: &ConfigSettings,
    macos_deployment_target: Option<&str>,
) -> ConfigSettings {
    let Some(target) = macos_deployment_target else {
        return config_settings.clone();
    };

    let entry = ConfigSettingEntry::from_str(&format!(
        "{MACOS_DEPLOYMENT_TARGET_CONFIG_SETTING}={target}"
    ))
    .expect("the macOS deployment target is always a valid `KEY=VALUE` config setting");
    let target_settings: ConfigSettings = std::iter::once(entry).collect();
    config_settings.clone().merge(target_settings)
}

#[derive(thiserror::Error, Debug)]
pub enum ConvertFlatIndexLocationError {
    #[error("could not convert path to flat index location {1}")]
    VerbatimUrlError(#[source] VerbatimUrlError, PathBuf),
    #[error("base path is not absolute: {path}", path = .0.display())]
    NotAbsolute(PathBuf),
    #[error(transparent)]
    ProxyIndexConfig(#[from] ProxyIndexConfigError),
    #[error(
        "set `artifact-base-url` in the manifest or `upstream-artifact-base-url` in the proxy configuration for index '{0}'"
    )]
    MissingArtifactBase(String),
    #[error("conflicting `artifact-base-url` values for index '{0}'")]
    ConflictingArtifactBases(String),
    #[error(
        "mirror URL '{mirror}' overlaps with the upstream file prefix for proxied index '{index}'"
    )]
    ArtifactMirrorConflict { mirror: String, index: String },
}

/// Invalid runtime proxy declarations in Pixi's merged configuration.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ProxyIndexError {
    #[error("invalid proxy index name")]
    ProxyIndexName(#[from] IndexNameError),
    #[error("proxy index names must be nonempty and unique")]
    InvalidProxyNames,
    #[error("invalid proxy request policy: {0}")]
    Policy(#[from] serde_json::Error),
}

/// Convert PyPI options to build options
pub fn pypi_options_to_build_options(
    no_build: &NoBuild,
    no_binary: &NoBinary,
) -> Result<BuildOptions, InvalidNameError> {
    let uv_no_build = match no_build {
        NoBuild::None => uv_configuration::NoBuild::None,
        NoBuild::All => uv_configuration::NoBuild::All,
        NoBuild::Packages(vec) => uv_configuration::NoBuild::Packages(
            vec.iter()
                .map(|s| PackageName::from_str(s.as_ref()))
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };
    let uv_no_binary = match no_binary {
        NoBinary::None => uv_configuration::NoBinary::None,
        NoBinary::All => uv_configuration::NoBinary::All,
        NoBinary::Packages(vec) => uv_configuration::NoBinary::Packages(
            vec.iter()
                .map(|s| PackageName::from_str(s.as_ref()))
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };

    Ok(BuildOptions::new(uv_no_binary, uv_no_build))
}

/// A validated mirror and the matching index settings for uv.
#[derive(Clone, Debug)]
pub struct UvProxyIndex {
    upstream: url::Url,
    upstream_artifact_base_url: Option<url::Url>,
    mirror_prefixes: std::sync::Arc<[url::Url]>,
    mirror: ProxyIndex,
}

impl UvProxyIndex {
    /// Validate only selected routes, after the manifest and local config meet.
    fn artifact_base<'a>(
        &self,
        mut bases: impl Iterator<Item = &'a url::Url>,
    ) -> Result<Option<SafeUrl<Stripped>>, ConvertFlatIndexLocationError> {
        use ConvertFlatIndexLocationError as Error;
        let display = |url: &url::Url| {
            SafeUrl::from_url(url.clone())
                .with_policy(Stripped)
                .to_string()
        };

        // Only fall back to local configuration when no manifest entry supplies a prefix.
        let Some(base) = bases.next().or(self.upstream_artifact_base_url.as_ref()) else {
            if self.upstream.as_str().trim_end_matches('/') == PYPI_URL.as_str() {
                return Ok(None);
            }
            return Err(Error::MissingArtifactBase(display(&self.upstream)));
        };

        // Reject ambiguous rewrites and overlapping global HTTP mirrors.
        if bases.any(|other| other != base) {
            return Err(Error::ConflictingArtifactBases(display(&self.upstream)));
        }
        if let Some(mirror) = self
            .mirror_prefixes
            .iter()
            .find(|url| pixi_config::prefixes_overlap(url, base))
        {
            return Err(Error::ArtifactMirrorConflict {
                mirror: display(mirror),
                index: display(&self.upstream),
            });
        }
        Ok(Some(SafeUrl::from_url(base.clone()).with_policy(Stripped)))
    }
}

/// Let uv deserialize its request policies, including its HTTP header and status code validation.
fn to_uv_proxy_index(proxy: &PyPIProxyIndex) -> Result<ProxyIndex, ProxyIndexError> {
    let mut mirror = ProxyIndex::new(
        IndexUrl::from(VerbatimUrl::from_url(SafeUrl::from_url(proxy.url.clone()))),
        ProxyIndexUpstream::Url(IndexUrl::from(VerbatimUrl::from_url(SafeUrl::from_url(
            proxy.proxy_for.clone(),
        )))),
        SafeUrl::from_url(proxy.artifact_base_url.clone()).with_policy(Stripped),
    );
    mirror.name = proxy.name.as_deref().map(str::parse).transpose()?;

    // Keep uv defaults for omitted policies, including the distinction between absent and [].
    if let Some(auth) = proxy.authenticate {
        mirror.authenticate = serde_json::from_value(serde_json::to_value(auth)?)?;
    }
    if let Some(codes) = &proxy.ignore_error_codes {
        mirror.ignore_error_codes = Some(serde_json::from_value(serde_json::to_value(codes)?)?);
    }
    if let Some(cache) = &proxy.cache_control {
        mirror.cache_control = Some(serde_json::from_value(serde_json::to_value(cache)?)?);
    }
    Ok(mirror)
}

/// Parse request policies once per uv context.
pub fn to_uv_proxy_indexes(config: &Config) -> Result<Vec<UvProxyIndex>, ProxyIndexError> {
    let mut names = HashSet::new();
    let mut upstreams = HashSet::new();
    let mut proxies = Vec::new();

    if config.pypi_config.proxy_index.is_empty() {
        return Ok(proxies);
    }
    let mirror_prefixes: std::sync::Arc<[_]> = config.mirror_map().keys().cloned().collect();
    for proxy in &config.pypi_config.proxy_index {
        // Unnamed proxies do not participate in name-based credential lookup.
        if let Some(name) = &proxy.name
            && (name.is_empty() || !names.insert(name))
        {
            return Err(ProxyIndexError::InvalidProxyNames);
        }

        // uv uses the first proxy per upstream.
        let key = proxy.proxy_for.as_str().trim_end_matches('/');
        if !upstreams.insert(key) {
            continue;
        }

        proxies.push(UvProxyIndex {
            upstream: proxy.proxy_for.clone(),
            upstream_artifact_base_url: proxy.upstream_artifact_base_url.clone(),
            mirror_prefixes: mirror_prefixes.clone(),
            mirror: to_uv_proxy_index(proxy)?,
        });
    }
    Ok(proxies)
}

/// Apply runtime proxies only to indexes selected by the manifest or lock file.
fn index_locations<'a>(
    options: &PypiOptions,
    mut indexes: Vec<Index>,
    flat_indexes: Vec<Index>,
    proxies: &[UvProxyIndex],
    explicit_indexes: impl Iterator<Item = (&'a str, Option<&'a url::Url>)>,
) -> Result<IndexLocations, ConvertFlatIndexLocationError> {
    // A find-links-only environment has no implicit PyPI index.
    let no_index = indexes.is_empty() && !flat_indexes.is_empty();
    let implicit_pypi = !no_index && !indexes.iter().any(|index| index.default);
    let mut proxy_indexes = Vec::new();

    // A package pin must not add its registry to the general search path.
    if proxies.is_empty() {
        return Ok(IndexLocations::new(
            indexes,
            vec![],
            flat_indexes,
            no_index,
        )?);
    }
    let explicit: Vec<_> = explicit_indexes.collect();
    let primary = options.index_url.iter().map(|index| index.route());
    let extra = options
        .extra_index_urls
        .iter()
        .flatten()
        .map(|index| (index.url.as_str(), index.artifact_base_url.as_ref()));

    for proxy in proxies {
        let target = proxy.upstream.as_str().trim_end_matches('/');
        let implicit = implicit_pypi && target == PYPI_URL.as_str();

        // The original index owns the prefix used to restore canonical file URLs.
        let upstream = indexes
            .iter_mut()
            .find(|index| index.raw_url().as_str().trim_end_matches('/') == target);
        if upstream.is_none()
            && !implicit
            && !explicit
                .iter()
                .any(|(url, _)| url.trim_end_matches('/') == target)
        {
            continue;
        }

        // Restore file prefixes from the manifest even when indexes came from a lock.
        let bases = primary
            .clone()
            .chain(extra.clone())
            .chain(explicit.iter().copied())
            .filter(|(url, _)| url.trim_end_matches('/') == target)
            .filter_map(|(_, base)| base);
        let base = proxy.artifact_base(bases)?;

        // Let uv supply implicit PyPI unless a custom prefix needs an index to own it.
        if let Some(index) = upstream {
            index.artifact_base_url = base;
        } else if !implicit || base.is_some() {
            let url = IndexUrl::from(VerbatimUrl::from_url(SafeUrl::from_url(
                proxy.upstream.clone(),
            )));
            let mut index = if implicit {
                Index::from_index_url(url)
            } else {
                Index::from_extra_index_url(url)
            };
            index.explicit = !implicit;
            index.artifact_base_url = base;
            indexes.push(index);
        }
        proxy_indexes.push(proxy.mirror.clone());
    }

    Ok(IndexLocations::new(
        indexes,
        proxy_indexes,
        flat_indexes,
        no_index,
    )?)
}

/// Convert the subset of pypi-options to index locations
pub fn pypi_options_to_index_locations<'a>(
    options: &'a PypiOptions,
    base_path: &Path,
    proxies: &[UvProxyIndex],
    explicit_indexes: impl Iterator<Item = (&'a str, Option<&'a url::Url>)>,
) -> Result<IndexLocations, ConvertFlatIndexLocationError> {
    // Check if the base path is absolute
    // Otherwise uv might panic
    if !base_path.is_absolute() {
        return Err(ConvertFlatIndexLocationError::NotAbsolute(
            base_path.to_path_buf(),
        ));
    }

    // Convert the index to a `IndexUrl`
    let index = options
        .index_url
        .as_ref()
        .map(|index| index.url.clone())
        .map(SafeUrl::from_url)
        .map(VerbatimUrl::from_url)
        .map(IndexUrl::from)
        .map(Index::from_index_url)
        .into_iter();

    // Convert to list of extra indexes, carrying any per-index `exclude-newer`
    // override onto the uv `Index`.
    let extra_indexes = options.extra_index_urls.clone().into_iter().flatten().map(
        |PypiExtraIndex {
             url, exclude_newer, ..
         }| {
            let index_url = IndexUrl::from(VerbatimUrl::from_url(SafeUrl::from_url(url)));
            let mut index = Index::from_extra_index_url(index_url);
            index.exclude_newer = to_index_exclude_newer_override(exclude_newer);
            index
        },
    );

    let flat_indexes = if let Some(flat_indexes) = options.find_links.clone() {
        // Convert to list of flat indexes
        flat_indexes
            .into_iter()
            .map(|url| match url {
                FindLinksUrlOrPath::Path(relative) => VerbatimUrl::from_path(&relative, base_path)
                    .map_err(|e| ConvertFlatIndexLocationError::VerbatimUrlError(e, relative)),
                FindLinksUrlOrPath::Url(url) => {
                    Ok(VerbatimUrl::from_url(SafeUrl::from_url(url.clone())))
                }
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(IndexUrl::from)
            .map(Index::from_find_links)
            .collect()
    } else {
        vec![]
    };

    // Dependency overrides may pin a transitive package to its own index.
    let overrides = options
        .dependency_overrides
        .iter()
        .flat_map(|map| map.values())
        .filter_map(|spec| spec.registry_index().map(|index| index.route()));
    index_locations(
        options,
        index.chain(extra_indexes).collect(),
        flat_indexes,
        proxies,
        explicit_indexes.chain(overrides),
    )
}

/// Convert locked indexes to IndexLocations
///
/// The lock file only stores the URLs of the indexes, so the per-index
/// `exclude-newer` overrides and file prefixes come from the manifest.
pub fn locked_indexes_to_index_locations<'a>(
    indexes: Option<&rattler_lock::PypiIndexes>,
    options: &'a PypiOptions,
    base_path: &Path,
    proxies: &[UvProxyIndex],
    explicit_indexes: impl Iterator<Item = (&'a str, Option<&'a url::Url>)>,
) -> Result<IndexLocations, ConvertFlatIndexLocationError> {
    // Recover the selected upstreams for old locks only when routing is needed.
    let Some(indexes) = indexes else {
        if proxies.is_empty() {
            return Ok(IndexLocations::default());
        }
        return pypi_options_to_index_locations(options, base_path, proxies, explicit_indexes);
    };
    let extra_index_urls = options.extra_index_urls.as_deref().unwrap_or_default();

    // Check if the base path is absolute
    // Otherwise uv might panic
    if !base_path.is_absolute() {
        return Err(ConvertFlatIndexLocationError::NotAbsolute(
            base_path.to_path_buf(),
        ));
    }

    let index = indexes
        .indexes
        .first()
        .cloned()
        .map(SafeUrl::from_url)
        .map(VerbatimUrl::from_url)
        .map(IndexUrl::from)
        .map(Index::from_index_url)
        .into_iter();
    let extra_indexes = indexes.indexes.iter().skip(1).map(|url| {
        let index_url = IndexUrl::from(VerbatimUrl::from_url(SafeUrl::from_url(url.clone())));
        let mut index = Index::from_extra_index_url(index_url);
        index.exclude_newer = to_index_exclude_newer_override(
            extra_index_urls
                .iter()
                .find(|extra_index| &extra_index.url == url)
                .and_then(|extra_index| extra_index.exclude_newer),
        );
        index
    });
    let flat_indexes = indexes
        .find_links
        .iter()
        .map(|url| match url {
            rattler_lock::FindLinksUrlOrPath::Path(relative) => {
                VerbatimUrl::from_path(relative, base_path).map_err(|e| {
                    ConvertFlatIndexLocationError::VerbatimUrlError(e, relative.clone())
                })
            }
            rattler_lock::FindLinksUrlOrPath::Url(url) => {
                Ok(VerbatimUrl::from_url(SafeUrl::from_url(url.clone())))
            }
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(IndexUrl::from)
        .map(Index::from_find_links)
        .collect();

    index_locations(
        options,
        index.chain(extra_indexes).collect(),
        flat_indexes,
        proxies,
        explicit_indexes,
    )
}

#[derive(Clone)]
pub enum BuildIsolation {
    /// No build isolation
    Isolated,
    /// Build isolation with a shared environment
    Shared,
    /// Build isolation with a shared environment and a list of package names
    SharedPackage(Vec<PackageName>),
}

impl BuildIsolation {
    pub fn to_uv<'a>(&'a self, python_env: &'a PythonEnvironment) -> uv_types::BuildIsolation<'a> {
        match self {
            BuildIsolation::Isolated => uv_types::BuildIsolation::Isolated,
            BuildIsolation::Shared => uv_types::BuildIsolation::Shared(python_env),
            BuildIsolation::SharedPackage(packages) => {
                uv_types::BuildIsolation::SharedPackage(python_env, packages)
            }
        }
    }

    pub fn to_uv_with<'a, F: FnOnce() -> &'a PythonEnvironment>(
        &'a self,
        get_env: F,
    ) -> uv_types::BuildIsolation<'a> {
        match self {
            BuildIsolation::Isolated => uv_types::BuildIsolation::Isolated,
            BuildIsolation::Shared => uv_types::BuildIsolation::Shared(get_env()),
            BuildIsolation::SharedPackage(packages) => {
                uv_types::BuildIsolation::SharedPackage(get_env(), packages)
            }
        }
    }
}

impl TryFrom<NoBuildIsolation> for BuildIsolation {
    type Error = ConversionError;

    fn try_from(no_build: NoBuildIsolation) -> Result<Self, Self::Error> {
        Ok(match no_build {
            NoBuildIsolation::All => BuildIsolation::Shared,
            NoBuildIsolation::Packages(packages) if packages.is_empty() => BuildIsolation::Isolated,
            NoBuildIsolation::Packages(packages) => BuildIsolation::SharedPackage(
                packages
                    .into_iter()
                    .map(|pkg| to_uv_normalize(&pkg))
                    .collect::<Result<_, _>>()?,
            ),
        })
    }
}

/// Convert pixi `IndexStrategy` to `uv_types::IndexStrategy`
pub fn to_index_strategy(
    index_strategy: Option<&IndexStrategy>,
) -> uv_configuration::IndexStrategy {
    if let Some(index_strategy) = index_strategy {
        match index_strategy {
            IndexStrategy::FirstIndex => uv_configuration::IndexStrategy::FirstIndex,
            IndexStrategy::UnsafeFirstMatch => uv_configuration::IndexStrategy::UnsafeFirstMatch,
            IndexStrategy::UnsafeBestMatch => uv_configuration::IndexStrategy::UnsafeBestMatch,
        }
    } else {
        uv_configuration::IndexStrategy::default()
    }
}

/// Convert pixi `PrereleaseMode` to `uv_resolver::PrereleaseMode`
pub fn to_prerelease_mode(prerelease_mode: Option<&PrereleaseMode>) -> uv_resolver::PrereleaseMode {
    match prerelease_mode {
        Some(PrereleaseMode::Disallow) => uv_resolver::PrereleaseMode::Disallow,
        Some(PrereleaseMode::Allow) => uv_resolver::PrereleaseMode::Allow,
        Some(PrereleaseMode::IfNecessary) => uv_resolver::PrereleaseMode::IfNecessary,
        Some(PrereleaseMode::Explicit) => uv_resolver::PrereleaseMode::Explicit,
        Some(PrereleaseMode::IfNecessaryOrExplicit) | None => {
            uv_resolver::PrereleaseMode::IfNecessary
        }
    }
}

pub fn into_uv_git_reference(git_ref: PixiGitReference) -> uv_git_types::GitReference {
    match git_ref {
        PixiGitReference::Branch(branch) => uv_git_types::GitReference::Branch(branch),
        PixiGitReference::Tag(tag) => uv_git_types::GitReference::Tag(tag),
        PixiGitReference::ShortCommit(rev) | PixiGitReference::FullCommit(rev) => {
            uv_git_types::GitReference::BranchOrTagOrCommit(rev)
        }
        PixiGitReference::BranchOrTag(rev) => uv_git_types::GitReference::BranchOrTag(rev),
        PixiGitReference::BranchOrTagOrCommit(rev) => {
            uv_git_types::GitReference::BranchOrTagOrCommit(rev)
        }
        PixiGitReference::NamedRef(rev) => uv_git_types::GitReference::NamedRef(rev),
        PixiGitReference::DefaultBranch => uv_git_types::GitReference::DefaultBranch,
    }
}

pub fn into_uv_git_sha(git_sha: PixiGitSha) -> uv_git_types::GitOid {
    uv_git_types::GitOid::from_str(&git_sha.to_string())
        .expect("we expect it to be the same git sha")
}

pub fn into_pixi_reference(git_reference: uv_git_types::GitReference) -> PixiReference {
    match git_reference {
        uv_git_types::GitReference::Commit(commit) => PixiReference::Rev(commit.to_string()),
        uv_git_types::GitReference::Branch(branch) => PixiReference::Branch(branch.to_string()),
        uv_git_types::GitReference::Tag(tag) => PixiReference::Tag(tag.to_string()),
        uv_git_types::GitReference::BranchOrTag(rev) => PixiReference::Rev(rev.to_string()),
        uv_git_types::GitReference::BranchOrTagOrCommit(rev) => PixiReference::Rev(rev.to_string()),
        uv_git_types::GitReference::NamedRef(rev) => PixiReference::Rev(rev.to_string()),
        uv_git_types::GitReference::DefaultBranch => PixiReference::DefaultBranch,
    }
}

/// Convert a solved [`GitDirectorySourceDist`] into [`PinnedGitSpec`]
///
/// The `original_reference` parameter allows preserving the original git reference
/// from the manifest (e.g., `Branch("main")`). When uv resolves a git dependency,
/// it may normalize branch references to `DefaultBranch`, losing the original
/// branch information. If provided, this original reference will be used instead
/// of the one from uv's resolution.
///
/// If no original reference is provided, which happens for git deps that
/// aren't top-level workspace deps (e.g. transitive deps coming in through an
/// editable self-package's `requires_dist`, issue #5661), fall back to
/// whatever reference uv resolved. That keeps the lock file
/// `?branch=/?tag=/?rev=` in sync with what the manifest's PEP 508 string
/// actually says, so the satisfiability check matches without relying on the
/// no-ref fallback.
pub fn into_pinned_git_spec(
    dist: GitDirectorySourceDist,
    original_reference: Option<PixiReference>,
) -> PinnedGitSpec {
    // Necessary to convert between our gitsha and uv gitsha.
    let git_sha = PixiGitSha::from_str(
        &dist
            .git
            .precise()
            .expect("we expect it to be resolved")
            .to_string(),
    )
    .expect("we expect it to be a valid sha");

    let reference =
        original_reference.unwrap_or_else(|| into_pixi_reference(dist.git.reference().clone()));

    let pinned_checkout = PinnedGitCheckout::new(
        git_sha,
        dist.subdirectory
            .and_then(|sd| pixi_spec::Subdirectory::try_from(sd.to_path_buf()).ok())
            .unwrap_or_default(),
        reference,
    )
    // Record only an enabled LFS preference: disabled is uv's default and
    // recording it would churn lock files of projects that never use LFS.
    .with_lfs(dist.git.lfs().enabled().then_some(true));

    // `url()` is the original URL; `repository()` is the canonical
    // (lowercased + `.git`-stripped) form that would corrupt the lockfile
    // (prefix-dev/pixi#6185). `decode_windows_drive_letter` undoes uv's
    // percent-encoded drive letters so the lockfile shows `file:///D:/...`.
    let repository = dist.git.url().clone().into_unsafe_url();
    PinnedGitSpec::new(decode_windows_drive_letter(&repository), pinned_checkout)
}

/// An error that occurs when converting a [`LockedGitUrl`] into a uv git url.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ParsedGitUrlError {
    #[error(transparent)]
    LockedGitUrl(#[from] LockedGitUrlError),
    #[error(transparent)]
    GitUrl(#[from] uv_git_types::GitUrlParseError),
}

/// Convert a locked git url into a parsed git url
/// [`LockedGitUrl`] is always recorded in the lock file and looks like this:
/// <git+https://git.example.com/MyProject.git?tag=v1.0&subdirectory=pkg_dir#1c4b2c7864a60ea169e091901fcde63a8d6fbfdc>
///
/// [`uv_pypi_types::ParsedGitDirectoryUrl`] looks like this:
/// <git+https://git.example.com/MyProject.git@v1.0#subdirectory=pkg_dir>
///
/// So we need to convert the locked git url into a parsed git url.
/// which is used in the uv crate.
pub fn to_parsed_git_url(
    locked_git_url: &LockedGitUrl,
) -> Result<uv_pypi_types::ParsedGitDirectoryUrl, ParsedGitUrlError> {
    let git_source = PinnedGitCheckout::from_locked_url(locked_git_url)?;
    let parsed_git_url = uv_pypi_types::ParsedGitDirectoryUrl::from_source(
        uv_git_types::GitUrl::from_fields(
            {
                let mut url = locked_git_url.to_url();
                // Locked git url contains query parameters and fragments
                // so we need to clean it to a base repository URL
                url.set_fragment(None);
                url.set_query(None);

                let git_url = GitUrlWithPrefix::from(&url);
                git_url.to_display_safe_url()
            },
            into_uv_git_reference(git_source.reference.into()),
            Some(into_uv_git_sha(git_source.commit)),
            to_uv_git_lfs(git_source.lfs),
        )?,
        if git_source.subdirectory.is_empty() {
            None
        } else {
            Some(
                git_source
                    .subdirectory
                    .as_path()
                    .to_path_buf()
                    .into_boxed_path(),
            )
        },
    );

    Ok(parsed_git_url)
}

/// Converts a manifest LFS preference into the uv equivalent. uv only knows
/// on/off, so `None` (no opinion) maps to `Disabled`, uv's default.
pub fn to_uv_git_lfs(lfs: Option<bool>) -> uv_git_types::GitLfs {
    if lfs == Some(true) {
        uv_git_types::GitLfs::Enabled
    } else {
        uv_git_types::GitLfs::Disabled
    }
}

/// Converts from the open-source variant to the uv-specific variant,
/// these are incompatible types
pub fn to_uv_specifiers(
    specifiers: &VersionSpecifiers,
) -> Result<uv_pep440::VersionSpecifiers, uv_pep440::VersionSpecifiersParseError> {
    uv_pep440::VersionSpecifiers::from_str(specifiers.to_string().as_str())
}

pub fn to_requirements<'req>(
    requirements: impl Iterator<Item = &'req uv_distribution_types::Requirement>,
) -> Result<Vec<pep508_rs::Requirement>, crate::ConversionError> {
    to_requirements_relative_to(requirements, None)
}

fn write_git_requirement_source(
    output: &mut String,
    git: &uv_git_types::GitUrl,
) -> std::fmt::Result {
    // `url()`, not `repository()`, preserves the original URL spelling; see #6185.
    write!(output, " @ git+{}", git.url())?;
    if let Some(reference) = git.reference().as_str() {
        write!(output, "@{reference}")?;
    }
    Ok(())
}

/// Same as [`to_requirements`], but re-anchors the `given` on file-URL path/directory
/// requirements to the workspace root carried by `anchor`.
///
/// uv may emit a `given` relative to a nested package's `[tool.uv.sources]`
/// (e.g. `../pkg-b` inside `workspace/pkg-a`). The pixi lockfile resolves relative paths against
/// itself (== workspace root), so that `given` mislocates the dep after a round-trip
/// (#4573). Passing `Some(anchor)` re-anchors the `given` to the workspace root;
/// passing `None` keeps it as-is.
pub fn to_requirements_relative_to<'req>(
    requirements: impl Iterator<Item = &'req uv_distribution_types::Requirement>,
    anchor: Option<&WorkspaceAnchor<'_>>,
) -> Result<Vec<pep508_rs::Requirement>, crate::ConversionError> {
    let requirements: Result<Vec<pep508_rs::Requirement>, ConversionError> = requirements
        .map(|requirement| {
            let mut verbatim_url = None;
            // First we convert `uv_distribution_types::Requirement` into a string
            // The implementation is nearly identical to `requirement.to_string()`.
            // However, we ignore the uv specific index since
            // `pep508_rs::Requirement::from_str` isn't able to parse that

            let uv_distribution_types::Requirement {
                extras,
                name,
                source,
                marker,
                groups: _groups,
                scope: _scope,
                origin: _origin,
            } = requirement;

            let mut package_string = String::new();
            write!(&mut package_string, "{name}")?;
            if !extras.is_empty() {
                write!(
                    package_string,
                    "[{}]",
                    extras
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                )?;
            }
            match &source {
                uv_distribution_types::RequirementSource::Registry {
                    specifier, index, ..
                } => {
                    write!(package_string, "{specifier}")?;
                    if let Some(index) = index {
                        // This is the main difference to the `requirement.to_string()`
                        // We only log this value, but don't put it into the final string
                        tracing::info!("Ignore specified index '{}' of '{}'", index.url, name);
                    }
                }
                uv_distribution_types::RequirementSource::Url { url, .. } => {
                    write!(package_string, " @ {url}")?;
                }
                uv_distribution_types::RequirementSource::GitDirectory {
                    url: _,
                    git,
                    subdirectory,
                } => {
                    write_git_requirement_source(&mut package_string, git)?;
                    if let Some(subdirectory) = subdirectory {
                        writeln!(package_string, "#subdirectory={}", subdirectory.display())?;
                    }
                }
                uv_distribution_types::RequirementSource::GitPath {
                    url: _,
                    git,
                    install_path,
                    ext: _,
                } => {
                    write_git_requirement_source(&mut package_string, git)?;
                    write!(package_string, "#path={}", install_path.display())?;
                }
                uv_distribution_types::RequirementSource::Path { url, .. }
                | uv_distribution_types::RequirementSource::Directory { url, .. } => {
                    let given = anchor
                        .and_then(|a| a.relative_given_for_file_url(url))
                        .or_else(|| url.given().map(str::to_owned));
                    verbatim_url = given.map(|g| {
                        pep508_rs::VersionOrUrl::Url(
                            pep508_rs::VerbatimUrl::from_url(url.to_url().into_unsafe_url())
                                .with_given(g),
                        )
                    });
                    write!(package_string, " @ {url}")?;
                }
            };
            if let Some(marker) = marker.contents() {
                write!(package_string, " ; {marker}")?;
            }
            let raw_requirement = pep508_rs::Requirement::from_str(&package_string)
                .map_err(crate::Pep508Error::Pep508Error)
                .map_err(<ConversionError>::from)?;

            // We need to pass the VerbatimUrl through!
            Ok(pep508_rs::Requirement {
                name: raw_requirement.name,
                extras: raw_requirement.extras,
                version_or_url: verbatim_url.or(raw_requirement.version_or_url),
                marker: raw_requirement.marker,
                origin: raw_requirement.origin,
            })
        })
        .collect();

    requirements
}

/// Convert uv `Requirement<VerbatimParsedUrl>` to `pep508_rs::Requirement`.
///
/// Carries `verbatim.given()` over because `pep508_rs::VerbatimUrl`'s
/// `Display`/`Serialize` ignore it, so a string round-trip would drop the
/// original spelling and bake absolute paths into `pixi.lock` (#4680).
pub fn convert_uv_requirements_to_pep508<'req>(
    requires_dist: impl Iterator<Item = &'req uv_pep508::Requirement<uv_pypi_types::VerbatimParsedUrl>>,
) -> Result<Vec<pep508_rs::Requirement>, crate::ConversionError> {
    requires_dist
        .map(|r| {
            let requirement = r.to_string();
            let mut converted = pep508_rs::Requirement::from_str(&requirement)
                .map_err(crate::Pep508Error::Pep508Error)?;

            if let (
                Some(uv_pep508::VersionOrUrl::Url(uv_url)),
                Some(pep508_rs::VersionOrUrl::Url(pep_url)),
            ) = (&r.version_or_url, &mut converted.version_or_url)
                && let Some(given) = uv_url.verbatim.given()
            {
                *pep_url =
                    pep508_rs::VerbatimUrl::from_url(pep_url.raw().clone()).with_given(given);
            }

            Ok(converted)
        })
        .collect()
}

/// Converts `uv_normalize::PackageName` to `pep508_rs::PackageName`
pub fn to_normalize(
    normalise: &uv_normalize::PackageName,
) -> Result<pep508_rs::PackageName, crate::ConversionError> {
    Ok(pep508_rs::PackageName::from_str(normalise.as_str())
        .map_err(crate::NameError::PepNameError)?)
}

/// Converts `pe508::PackageName` to  `uv_normalize::PackageName`
pub fn to_uv_normalize(
    normalise: &pep508_rs::PackageName,
) -> Result<uv_normalize::PackageName, crate::ConversionError> {
    Ok(
        uv_normalize::PackageName::from_str(normalise.to_string().as_str())
            .map_err(crate::NameError::UvNameError)?,
    )
}

/// Converts `pep508_rs::ExtraName` to `uv_normalize::ExtraName`
pub fn to_uv_extra_name(
    extra_name: &pep508_rs::ExtraName,
) -> Result<uv_normalize::ExtraName, crate::ConversionError> {
    Ok(
        uv_normalize::ExtraName::from_str(extra_name.to_string().as_str())
            .map_err(crate::NameError::UvExtraNameError)?,
    )
}

/// Converts `uv_normalize::ExtraName` to `pep508_rs::ExtraName`
pub fn to_extra_name(
    extra_name: &uv_normalize::ExtraName,
) -> Result<pep508_rs::ExtraName, crate::ConversionError> {
    Ok(
        pep508_rs::ExtraName::from_str(extra_name.to_string().as_str())
            .map_err(crate::NameError::PepExtraNameError)?,
    )
}

/// Converts `pep440_rs::Version` to `uv_pep440::Version`
pub fn to_uv_version(
    version: &pep440_rs::Version,
) -> Result<uv_pep440::Version, crate::ConversionError> {
    Ok(
        uv_pep440::Version::from_str(version.to_string().as_str())
            .map_err(VersionError::UvError)?,
    )
}

/// Converts the locked [`rattler_lock::PackageHashes`] into the uv
/// [`uv_pypi_types::HashDigest`] representation.
pub fn to_uv_hash_digests(hash: &rattler_lock::PackageHashes) -> Vec<uv_pypi_types::HashDigest> {
    use uv_pypi_types::{Digest, HashDigest};

    let md5_digest =
        |md5: &rattler_digest::Md5Hash| HashDigest::Md5(Digest::from_bytes((*md5).into()));
    let sha256_digest = |sha256: &rattler_digest::Sha256Hash| {
        HashDigest::Sha256(Digest::from_bytes((*sha256).into()))
    };

    match hash {
        rattler_lock::PackageHashes::Md5(md5) => vec![md5_digest(md5)],
        rattler_lock::PackageHashes::Sha256(sha256) => vec![sha256_digest(sha256)],
        rattler_lock::PackageHashes::Md5Sha256(md5, sha256) => {
            vec![md5_digest(md5), sha256_digest(sha256)]
        }
    }
}

/// Converts `pep508_rs::MarkerTree` to `uv_pep508::MarkerTree`
pub fn to_uv_marker_tree(
    marker_tree: &pep508_rs::MarkerTree,
) -> Result<uv_pep508::MarkerTree, crate::ConversionError> {
    let serialized = marker_tree.try_to_string();
    if let Some(serialized) = serialized {
        Ok(uv_pep508::MarkerTree::from_str(serialized.as_str())
            .map_err(crate::Pep508Error::UvPep508)?)
    } else {
        Ok(uv_pep508::MarkerTree::default())
    }
}

/// Converts `uv_pep508::MarkerTree` to `pep508_rs::MarkerTree`
pub fn to_marker_environment(
    marker_env: &uv_pep508::MarkerEnvironment,
) -> Result<pep508_rs::MarkerEnvironment, crate::ConversionError> {
    let serde_str = serde_json::to_string(marker_env).expect("its valid");
    serde_json::from_str(&serde_str).map_err(crate::ConversionError::MarkerEnvironmentSerialization)
}

/// Converts `pep440_rs::VersionSpecifiers` to `uv_pep440::VersionSpecifiers`
pub fn to_uv_version_specifiers(
    version_specifier: &pep440_rs::VersionSpecifiers,
) -> Result<uv_pep440::VersionSpecifiers, crate::ConversionError> {
    Ok(
        uv_pep440::VersionSpecifiers::from_str(&version_specifier.to_string())
            .map_err(crate::VersionSpecifiersError::UvVersionError)?,
    )
}

/// Converts `uv_pep440::VersionSpecifiers` to `pep440_rs::VersionSpecifiers`
pub fn to_version_specifiers(
    version_specifier: &uv_pep440::VersionSpecifiers,
) -> Result<pep440_rs::VersionSpecifiers, crate::ConversionError> {
    Ok(
        pep440_rs::VersionSpecifiers::from_str(&version_specifier.to_string())
            .map_err(crate::VersionSpecifiersError::PepVersionError)?,
    )
}

/// Converts trusted_host `string` to `uv_configuration::TrustedHost`
pub fn to_uv_trusted_host(
    trusted_host: &str,
) -> Result<uv_configuration::TrustedHost, crate::ConversionError> {
    Ok(uv_configuration::TrustedHost::from_str(trusted_host)?)
}

/// Configure insecure hosts for TLS verification bypass
/// This function handles the logic for when tls_no_verify is enabled,
/// adding all index hosts to the insecure list as a workaround since UV doesn't have a global SSL disable option
pub fn configure_insecure_hosts_for_tls_bypass(
    base_insecure_hosts: Vec<TrustedHost>,
    tls_no_verify: bool,
    index_locations: &IndexLocations,
) -> Vec<TrustedHost> {
    let mut allow_insecure_hosts = base_insecure_hosts;
    let mut seen: HashSet<String> = allow_insecure_hosts
        .iter()
        .map(|host| host.to_string().to_ascii_lowercase())
        .collect();

    if tls_no_verify {
        // When tls_no_verify is enabled, add all index hosts to the insecure list
        // This is a workaround since UV doesn't have a global SSL disable option
        //
        // We use allowed_indexes() instead of known_indexes() because:
        // - allowed_indexes() returns only indexes that will actually be used for package resolution
        // - It deduplicates by name, excluding overridden/duplicate index definitions
        // - This matches uv's authentication behavior and ensures we only bypass TLS for actively used indexes
        let mut has_pypi_org_index = false;

        let mut push_host = |host: &str, allow_insecure_hosts: &mut Vec<TrustedHost>| {
            let key = host.to_ascii_lowercase();
            if seen.insert(key.clone()) {
                match to_uv_trusted_host(host) {
                    Ok(trusted_host) => allow_insecure_hosts.push(trusted_host),
                    Err(e) => tracing::warn!("Failed to add host {} as trusted: {}", host, e),
                }
            }
        };

        for index_url in index_locations.allowed_indexes() {
            if let Some(host) = index_url.url().host_str() {
                has_pypi_org_index |= host.eq_ignore_ascii_case("pypi.org");
                push_host(host, &mut allow_insecure_hosts);
            }
        }

        // A proxy can serve the Simple API and package files on different hosts.
        for route in index_locations.proxy_routes() {
            if let Some(host) = route.effective_url().host_str() {
                push_host(host, &mut allow_insecure_hosts);
            }
            if let Some(host) = route.artifact_base_url().host_str() {
                push_host(host, &mut allow_insecure_hosts);
            }
        }

        // Add hosts from find-links/flat indexes (if they are http/https)
        for flat_index in index_locations.flat_indexes() {
            if let Some(host) = flat_index.url().host_str() {
                push_host(host, &mut allow_insecure_hosts);
            }
        }

        // Add the default PyPI download host when using the main PyPI index.
        if has_pypi_org_index {
            push_host("files.pythonhosted.org", &mut allow_insecure_hosts);
        }

        tracing::warn!(
            "TLS verification is disabled for PyPI operations. This is insecure and should only be used for testing or internal networks."
        );
    }

    allow_insecure_hosts
}

fn to_exclude_newer_timestamp(
    exclude_newer: chrono::DateTime<chrono::Utc>,
) -> uv_resolver::ExcludeNewerValue {
    let timestamp = pixi_spec::to_saturating_jiff_timestamp(exclude_newer);
    jiff_uv::Timestamp::new(timestamp.as_second(), timestamp.subsec_nanosecond())
        .expect("both jiff versions support the same timestamp range")
        .into()
}

/// Converts a per-index `exclude-newer` override to uv's [`ExcludeNewerOverride`].
///
/// `None` means the index inherits the global cutoff, and a cutoff resolves any
/// relative duration to an absolute timestamp (mirroring the global/per-package
/// path).
///
/// A zero cutoff such as `0d` disables the cutoff for the index. As a cutoff of
/// now, it would still exclude every release without an upload time.
fn to_index_exclude_newer_override(
    exclude_newer: Option<ExcludeNewer>,
) -> Option<ExcludeNewerOverride> {
    match exclude_newer? {
        ExcludeNewer::Duration(duration) if duration.is_zero() => {
            Some(ExcludeNewerOverride::Disabled)
        }
        exclude_newer => Some(ExcludeNewerOverride::Enabled(Box::new(
            to_exclude_newer_timestamp(exclude_newer.cutoff()),
        ))),
    }
}

/// Converts a resolved PyPI exclude-newer configuration to `uv_resolver::ExcludeNewer`.
pub fn to_exclude_newer(exclude_newer: &ResolvedPypiExcludeNewer) -> uv_resolver::ExcludeNewer {
    let to_uv_name = |package: &pep508_rs::PackageName| {
        PackageName::from_str(package.as_ref())
            .expect("pep508 package name should be valid uv package name")
    };

    // Exempt packages have no cutoff at all, which takes precedence over a
    // deprecated per-package cutoff for the same package.
    let package_cutoffs = exclude_newer
        .package_cutoffs
        .iter()
        .filter(|(package, _)| !exclude_newer.exempt_packages.contains(*package))
        .map(|(package, cutoff)| {
            (
                to_uv_name(package),
                uv_resolver::ExcludeNewerOverride::Enabled(Box::new(to_exclude_newer_timestamp(
                    *cutoff,
                ))),
            )
        })
        .chain(exclude_newer.exempt_packages.iter().map(|package| {
            (
                to_uv_name(package),
                uv_resolver::ExcludeNewerOverride::Disabled,
            )
        }))
        .map(uv_resolver::ExcludeNewerPackageEntry::from)
        .collect();

    uv_resolver::ExcludeNewer {
        global: exclude_newer.cutoff.map(to_exclude_newer_timestamp),
        package: package_cutoffs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uv_distribution_types::{Index, IndexUrl};

    #[test]
    fn test_configure_insecure_hosts_for_tls_bypass_enabled() {
        // Create test index locations
        let index_url = IndexUrl::from(uv_pep508::VerbatimUrl::from_url(
            SafeUrl::parse("https://pypi.org/simple/").unwrap(),
        ));
        let extra_index_url = IndexUrl::from(uv_pep508::VerbatimUrl::from_url(
            SafeUrl::parse("https://test-index.example.com/simple/").unwrap(),
        ));

        let indexes = vec![
            Index::from_index_url(index_url),
            Index::from_extra_index_url(extra_index_url),
        ];
        let index_locations = IndexLocations::new(indexes, vec![], vec![], false).unwrap();

        // Test with tls_no_verify enabled
        let base_hosts = vec![];
        let result = configure_insecure_hosts_for_tls_bypass(
            base_hosts,
            true, // tls_no_verify = true
            &index_locations,
        );

        // Should have added both hosts
        assert_eq!(result.len(), 3);
        let host_names: Vec<String> = result.iter().map(|h| h.to_string()).collect();
        assert!(host_names.contains(&"pypi.org".to_string()));
        assert!(host_names.contains(&"test-index.example.com".to_string()));
        assert!(host_names.contains(&"files.pythonhosted.org".to_string()));
    }

    #[test]
    fn test_configure_insecure_hosts_for_tls_bypass_disabled() {
        // Create test index locations
        let index_url = IndexUrl::from(uv_pep508::VerbatimUrl::from_url(
            SafeUrl::parse("https://pypi.org/simple/").unwrap(),
        ));
        let indexes = vec![Index::from_index_url(index_url)];
        let index_locations = IndexLocations::new(indexes, vec![], vec![], false).unwrap();

        // Test with tls_no_verify disabled
        let base_hosts = vec![];
        let result = configure_insecure_hosts_for_tls_bypass(
            base_hosts,
            false, // tls_no_verify = false
            &index_locations,
        );

        // Should not have added any hosts
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_configure_insecure_hosts_for_tls_bypass_preserves_existing() {
        // Create test index locations
        let index_url = IndexUrl::from(uv_pep508::VerbatimUrl::from_url(
            SafeUrl::parse("https://pypi.org/simple/").unwrap(),
        ));
        let indexes = vec![Index::from_index_url(index_url)];
        let index_locations = IndexLocations::new(indexes, vec![], vec![], false).unwrap();

        // Start with existing trusted host
        let existing_host = to_uv_trusted_host("existing.example.com").unwrap();
        let base_hosts = vec![existing_host];

        let result = configure_insecure_hosts_for_tls_bypass(
            base_hosts,
            true, // tls_no_verify = true
            &index_locations,
        );

        // Should have preserved existing host and added new one
        assert_eq!(result.len(), 3);
        let host_names: Vec<String> = result.iter().map(|h| h.to_string()).collect();
        assert!(host_names.contains(&"existing.example.com".to_string()));
        assert!(host_names.contains(&"pypi.org".to_string()));
        assert!(host_names.contains(&"files.pythonhosted.org".to_string()));
    }

    #[test]
    fn test_configure_insecure_hosts_for_flat_index_hosts() {
        // Flat index hosted on a custom domain should be added when tls_no_verify is enabled
        let flat_index = Index::from_find_links(IndexUrl::from(uv_pep508::VerbatimUrl::from_url(
            SafeUrl::parse("https://packages.example.org/simple/").unwrap(),
        )));
        let index_locations = IndexLocations::new(vec![], vec![], vec![flat_index], true).unwrap();

        let result = configure_insecure_hosts_for_tls_bypass(vec![], true, &index_locations);

        let host_names: Vec<String> = result.iter().map(|h| h.to_string()).collect();
        assert!(host_names.contains(&"packages.example.org".to_string()));
    }

    /// #4680: relative paths must survive the uv -> pep508_rs conversion.
    #[test]
    fn relative_path_requirement_round_trip_keeps_given() {
        let tmp = tempfile::tempdir().unwrap();
        let project_root = tmp.path();
        fs_err::create_dir_all(project_root.join("my_subdir")).unwrap();

        let uv_req: uv_pep508::Requirement<uv_pypi_types::VerbatimParsedUrl> =
            uv_pep508::Requirement::parse("my-subdir @ ./my_subdir", project_root).unwrap();

        let Some(uv_pep508::VersionOrUrl::Url(url)) = &uv_req.version_or_url else {
            panic!("expected uv requirement to carry a Url");
        };
        assert_eq!(url.verbatim.given(), Some("./my_subdir"));

        let converted = convert_uv_requirements_to_pep508(std::iter::once(&uv_req))
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        match converted.version_or_url {
            Some(pep508_rs::VersionOrUrl::Url(url)) => {
                assert_eq!(url.given(), Some("./my_subdir"));
            }
            other => panic!("expected a VersionOrUrl::Url, got {other:?}"),
        }
    }

    /// Index-bearing registry sources must serialize without uv's
    /// `(index: <url>)` `Display` suffix; `pep508_rs` rejects it (#6049).
    #[test]
    fn to_requirements_strips_index_suffix_from_registry_source() {
        use std::sync::Arc;
        use uv_distribution_types::{
            IndexFormat, IndexMetadata, IndexUrl, Requirement as UvRequirement, RequirementSource,
        };
        use uv_pep508::MarkerTree;

        let uv_req = UvRequirement {
            name: uv_normalize::PackageName::from_str("isaaclab").unwrap(),
            extras: Box::new([]),
            groups: Box::new([]),
            scope: Default::default(),
            marker: MarkerTree::TRUE,
            source: RequirementSource::Registry {
                specifier: uv_pep440::VersionSpecifiers::empty(),
                index: Some(IndexMetadata {
                    url: IndexUrl::Url(Arc::new(uv_pep508::VerbatimUrl::from_url(
                        SafeUrl::parse("https://pypi.nvidia.com/simple/")
                            .unwrap()
                            .with_policy(uv_redacted::policy::Stripped),
                    ))),
                    format: IndexFormat::Simple,
                }),
                conflict: None,
            },
            origin: None,
        };
        assert!(uv_req.to_string().contains("(index:"));

        let converted = to_requirements(std::iter::once(&uv_req)).unwrap();
        assert_eq!(converted[0].to_string(), "isaaclab");
    }

    /// Regression test for <https://github.com/prefix-dev/pixi/issues/4573>:
    /// a requirement that bubbles up out of a nested package's `[tool.uv.sources]`
    /// (e.g. `../pkg-b` inside `workspace/pkg-a`) carries a `given` relative to that nested
    /// package, not the workspace. The lockfile resolves relative paths against itself, so the
    /// writer must re-anchor against the workspace root or the dep is mislocated on load.
    #[test]
    fn to_requirements_re_anchors_nested_tool_uv_sources_given() {
        use uv_distribution_types::{Requirement as UvRequirement, RequirementSource};
        use uv_pep508::MarkerTree;

        let tmp = tempfile::tempdir().unwrap();
        let workspace_root = tmp.path();
        let pkg_a = workspace_root.join("pkg-a");
        let pkg_b = workspace_root.join("pkg-b");
        fs_err::create_dir_all(&pkg_a).unwrap();
        fs_err::create_dir_all(&pkg_b).unwrap();

        // Mirror what uv produces when lowering pkg-a's [tool.uv.sources]:
        // url resolved against pkg-a (absolute), given still `../pkg-b`.
        let pkg_b_url = uv_pep508::VerbatimUrl::from_path("../pkg-b", &pkg_a)
            .unwrap()
            .with_given("../pkg-b");
        assert_eq!(pkg_b_url.given(), Some("../pkg-b"));

        let uv_req = UvRequirement {
            name: uv_normalize::PackageName::from_str("pkg-b").unwrap(),
            extras: Box::new([]),
            groups: Box::new([]),
            scope: Default::default(),
            marker: MarkerTree::TRUE,
            source: RequirementSource::Directory {
                install_path: pkg_b.clone().into_boxed_path(),
                editable: None,
                r#virtual: Some(false),
                url: pkg_b_url,
            },
            origin: None,
        };

        // Without `workspace_root`, the wrongly-anchored `given` is preserved.
        let preserved = to_requirements(std::iter::once(&uv_req)).unwrap();
        let Some(pep508_rs::VersionOrUrl::Url(url)) = &preserved[0].version_or_url else {
            panic!("expected URL requirement");
        };
        assert_eq!(url.given(), Some("../pkg-b"));

        // With `workspace_root`, the `given` is re-anchored to `./pkg-b`,
        // which the lockfile will resolve back to the same absolute path.
        let anchor = WorkspaceAnchor::new(workspace_root);
        let reanchored =
            to_requirements_relative_to(std::iter::once(&uv_req), Some(&anchor)).unwrap();
        let Some(pep508_rs::VersionOrUrl::Url(url)) = &reanchored[0].version_or_url else {
            panic!("expected URL requirement");
        };
        assert_eq!(url.given(), Some("./pkg-b"));
    }

    /// Absolute `given` (bare `/abs/path`, not `file://`) must survive re-anchoring
    /// for users who explicitly pin an absolute path.
    #[test]
    fn to_requirements_preserves_absolute_given() {
        use uv_distribution_types::{Requirement as UvRequirement, RequirementSource};
        use uv_pep508::MarkerTree;

        let tmp = tempfile::tempdir().unwrap();
        let workspace_root = tmp.path();
        let pkg_b = tmp.path().join("other").join("pkg-b");
        fs_err::create_dir_all(&pkg_b).unwrap();

        // Simulate a user writing `pkg-b = { path = "/abs/.../pkg-b" }`
        // uv stores an absolute bare path as the `given`, not a `file://` URL
        let pkg_b_url = uv_pep508::VerbatimUrl::from_absolute_path(&pkg_b)
            .unwrap()
            .with_given(pkg_b.to_str().unwrap());
        assert!(
            pkg_b_url
                .given()
                .is_some_and(|g| std::path::Path::new(g).is_absolute())
        );
        let abs_given = pkg_b_url.given().unwrap().to_owned();

        let uv_req = UvRequirement {
            name: uv_normalize::PackageName::from_str("pkg-b").unwrap(),
            extras: Box::new([]),
            groups: Box::new([]),
            scope: Default::default(),
            marker: MarkerTree::TRUE,
            source: RequirementSource::Directory {
                install_path: pkg_b.clone().into_boxed_path(),
                editable: None,
                r#virtual: Some(false),
                url: pkg_b_url,
            },
            origin: None,
        };

        let anchor = WorkspaceAnchor::new(workspace_root);
        let reanchored =
            to_requirements_relative_to(std::iter::once(&uv_req), Some(&anchor)).unwrap();
        let Some(pep508_rs::VersionOrUrl::Url(url)) = &reanchored[0].version_or_url else {
            panic!("expected URL requirement");
        };
        assert_eq!(url.given(), Some(abs_given.as_str()));
    }

    /// Re-anchoring is a no-op when the `given` already resolves against the workspace root.
    #[test]
    fn to_requirements_leaves_workspace_relative_given_alone() {
        use uv_distribution_types::{Requirement as UvRequirement, RequirementSource};
        use uv_pep508::MarkerTree;

        let tmp = tempfile::tempdir().unwrap();
        let workspace_root = tmp.path();
        let pkg_b = workspace_root.join("pkg-b");
        fs_err::create_dir_all(&pkg_b).unwrap();

        let pkg_b_url = uv_pep508::VerbatimUrl::from_path("./pkg-b", workspace_root)
            .unwrap()
            .with_given("./pkg-b");
        assert_eq!(pkg_b_url.given(), Some("./pkg-b"));

        let uv_req = UvRequirement {
            name: uv_normalize::PackageName::from_str("pkg-b").unwrap(),
            extras: Box::new([]),
            groups: Box::new([]),
            scope: Default::default(),
            marker: MarkerTree::TRUE,
            source: RequirementSource::Directory {
                install_path: pkg_b.clone().into_boxed_path(),
                editable: None,
                r#virtual: Some(false),
                url: pkg_b_url,
            },
            origin: None,
        };

        let anchor = WorkspaceAnchor::new(workspace_root);
        let reanchored =
            to_requirements_relative_to(std::iter::once(&uv_req), Some(&anchor)).unwrap();
        let Some(pep508_rs::VersionOrUrl::Url(url)) = &reanchored[0].version_or_url else {
            panic!("expected URL requirement");
        };
        assert_eq!(url.given(), Some("./pkg-b"));
    }

    /// #6185: lock file URL must keep original casing and `.git` suffix.
    #[test]
    fn into_pinned_git_spec_preserves_original_url() {
        use uv_distribution_types::GitDirectorySourceDist;
        use uv_git_types::{GitLfs, GitOid, GitReference as UvGitReference, GitUrl as UvGitUrl};
        use uv_normalize::PackageName;
        use uv_pep508::VerbatimUrl;

        let original = "https://github.com/VaasuDevanS/cowsay-python.git";
        let safe_url = SafeUrl::parse(original).unwrap();
        let commit = GitOid::from_str("dcf7236f0b5ece9ed56e91271486e560526049cf").unwrap();

        let git_url = UvGitUrl::from_commit(
            safe_url.clone(),
            UvGitReference::DefaultBranch,
            commit,
            GitLfs::Disabled,
        )
        .unwrap();

        let dist = GitDirectorySourceDist {
            name: PackageName::from_str("cowsay").unwrap(),
            git: Box::new(git_url),
            subdirectory: None,
            url: VerbatimUrl::from_url(safe_url),
        };

        let pinned = into_pinned_git_spec(dist, None);

        assert_eq!(pinned.git.as_str(), original);
    }

    /// #6271/#6226: the cache settings carry the conda-environment fingerprint on
    /// top of the given backend settings, so the cache key reflects both.
    #[test]
    fn pypi_cache_config_settings_layers_fingerprint_on_base() {
        use pixi_record::CondaEnvironmentFingerprint;

        let base: ConfigSettings =
            std::iter::once(ConfigSettingEntry::from_str("backend-key=backend-value").unwrap())
                .collect();
        let settings = pypi_cache_config_settings(&base, &[]);

        let rendered = settings.escape_for_python();
        // The fingerprint of the (here empty) conda environment is present...
        let expected = CondaEnvironmentFingerprint::new(&[]).to_string();
        assert!(rendered.contains(CONDA_ENVIRONMENT_CONFIG_SETTING));
        assert!(rendered.contains(&expected));
        // ...and the base backend settings are preserved.
        assert!(rendered.contains("backend-key"));
        assert!(rendered.contains("backend-value"));
    }

    #[test]
    fn pypi_cache_config_settings_with_macos_deployment_target_layers_on_base() {
        let base: ConfigSettings =
            std::iter::once(ConfigSettingEntry::from_str("backend-key=backend-value").unwrap())
                .collect();
        let settings = pypi_cache_config_settings_with_macos_deployment_target(&base, Some("12.0"));

        let rendered = settings.escape_for_python();
        assert!(rendered.contains(MACOS_DEPLOYMENT_TARGET_CONFIG_SETTING));
        assert!(rendered.contains("12.0"));
        assert!(rendered.contains("backend-key"));
        assert!(rendered.contains("backend-value"));

        let without_target = pypi_cache_config_settings_with_macos_deployment_target(&base, None);
        let rendered = without_target.escape_for_python();
        assert!(!rendered.contains(MACOS_DEPLOYMENT_TARGET_CONFIG_SETTING));
        assert!(rendered.contains("backend-key"));
        assert!(rendered.contains("backend-value"));
    }

    #[test]
    fn test_per_index_exclude_newer_is_applied() {
        let options = PypiOptions {
            extra_index_urls: Some(vec![
                PypiExtraIndex::from_url("https://inherit/simple".parse().unwrap()),
                PypiExtraIndex {
                    artifact_base_url: None,
                    url: "https://zero/simple".parse().unwrap(),
                    exclude_newer: Some(ExcludeNewer::from_str("0d").unwrap()),
                },
                PypiExtraIndex {
                    artifact_base_url: None,
                    url: "https://custom/simple".parse().unwrap(),
                    exclude_newer: Some(ExcludeNewer::from_str("2025-01-01").unwrap()),
                },
            ]),
            ..Default::default()
        };

        let base_path = std::env::temp_dir();
        let extra_index_urls = options.extra_index_urls.clone().unwrap();
        // The lock file only stores the URLs, so installing takes the overrides
        // from the manifest.
        let locked_indexes = rattler_lock::PypiIndexes {
            indexes: std::iter::once("https://pypi.org/simple".parse().unwrap())
                .chain(extra_index_urls.iter().map(|index| index.url.clone()))
                .collect(),
            find_links: Vec::new(),
        };

        for index_locations in [
            pypi_options_to_index_locations(&options, &base_path, &[], std::iter::empty()).unwrap(),
            locked_indexes_to_index_locations(
                Some(&locked_indexes),
                &options,
                &base_path,
                &[],
                std::iter::empty(),
            )
            .unwrap(),
        ] {
            let exclude_newer_for = |needle: &str| {
                index_locations
                    .indexes()
                    .find(|index| index.url().to_string().contains(needle))
                    .and_then(|index| index.exclude_newer.clone())
            };

            // No override -> inherits the global cutoff.
            assert_eq!(exclude_newer_for("inherit"), None);
            // A zero cutoff -> disabled for this index.
            assert_eq!(
                exclude_newer_for("zero"),
                Some(ExcludeNewerOverride::Disabled)
            );
            // A value -> enabled with the resolved cutoff for this index.
            assert!(matches!(
                exclude_newer_for("custom"),
                Some(ExcludeNewerOverride::Enabled(_))
            ));
        }
    }
}
