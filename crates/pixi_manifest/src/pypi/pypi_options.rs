use std::path::PathBuf;

use indexmap::IndexMap;
use indexmap::IndexSet;
use pep508_rs::PackageName;
pub use pixi_pypi_spec::PypiIndex;
use pixi_pypi_spec::{PixiPypiSpec, PypiPackageName};
use pixi_spec::ExcludeNewer;
use serde::{Serialize, Serializer, ser::SerializeSeq};
use thiserror::Error;
use url::Url;

/// The strategy to use when considering pre-release versions during dependency
/// resolution.
#[derive(
    Default,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    strum::Display,
    strum::EnumString,
    strum::VariantNames,
)]
#[strum(serialize_all = "kebab-case")]
#[serde(rename_all = "kebab-case")]
pub enum PrereleaseMode {
    /// Don't allow pre-releases
    Disallow,
    /// Allow all pre-releases
    Allow,
    /// Prefer stable versions, falling back to pre-releases when necessary
    IfNecessary,
    /// Prefer stable versions; allow pre-releases only for explicitly opted-in packages
    Explicit,
    /// Alias for IfNecessary (default), following uv's pre-release policy
    #[default]
    IfNecessaryOrExplicit,
}

// taken from: https://docs.astral.sh/uv/reference/settings/#index-strategy
/// The strategy to use when resolving against multiple index URLs.
/// By default, uv will stop at the first index on which a given package is
/// available, and limit resolutions to those present on that first index
/// (first-match). This prevents "dependency confusion" attacks, whereby an
/// attack can upload a malicious package under the same name to a secondary.
#[derive(
    Default,
    Debug,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    strum::Display,
    strum::EnumString,
    strum::VariantNames,
)]
#[strum(serialize_all = "kebab-case")]
#[serde(rename_all = "kebab-case")]
pub enum IndexStrategy {
    #[default]
    /// Only use results from the first index that returns a match for a given
    /// package name
    FirstIndex,
    /// Search for every package name across all indexes, exhausting the
    /// versions from the first index before moving on to the next
    UnsafeFirstMatch,
    /// Search for every package name across all indexes, preferring the "best"
    /// version found. If a package version is in multiple indexes, only look at
    /// the entry for the first index
    UnsafeBestMatch,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum FindLinksUrlOrPath {
    /// Can be a path to a directory or a file containing the flat index
    Path(PathBuf),

    /// Can be a URL to a flat index
    Url(Url),
}

/// Don't build sdist for all or certain packages
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, strum::Display)]
#[strum(serialize_all = "kebab-case")]
#[serde(rename_all = "kebab-case")]
pub enum NoBuild {
    /// Build any sdist we come across
    #[default]
    None,
    /// Don't build any sdist
    All,
    /// Don't build sdist for specific packages
    // Todo: would be nice to check if these are actually used at some point
    Packages(IndexSet<pep508_rs::PackageName>),
}

impl NoBuild {
    /// Merges two `NoBuild` together, according to the following rules
    /// - If either is `All`, the result is `All`
    /// - If either is `None`, the result is the other
    /// - If both are `Packages`, the result is the union of the two
    pub fn union(&self, other: &NoBuild) -> NoBuild {
        match (self, other) {
            (NoBuild::All, _) | (_, NoBuild::All) => NoBuild::All,
            (NoBuild::None, _) => other.clone(),
            (_, NoBuild::None) => self.clone(),
            (NoBuild::Packages(packages), NoBuild::Packages(other_packages)) => {
                let mut packages = packages.clone();
                packages.extend(other_packages.iter().cloned());
                NoBuild::Packages(packages)
            }
        }
    }
}

/// Don't install pre-built wheels for all or certain packages
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, strum::Display)]
#[strum(serialize_all = "kebab-case")]
#[serde(rename_all = "kebab-case")]
pub enum NoBinary {
    /// Use pre-built wheels for all package
    #[default]
    None,
    /// Build all package from source
    All,
    /// Build specific packages from source
    Packages(IndexSet<pep508_rs::PackageName>),
}

impl NoBinary {
    /// Merges two `NoBinary` together, according to the following rules
    /// - If either is `All`, the result is `All`
    /// - If either is `None`, the result is the other
    /// - If both are `Packages`, the result is the union of the two
    pub fn union(&self, other: &NoBinary) -> NoBinary {
        match (self, other) {
            (NoBinary::All, _) | (_, NoBinary::All) => NoBinary::All,
            (NoBinary::None, _) => other.clone(),
            (_, NoBinary::None) => self.clone(),
            (NoBinary::Packages(packages), NoBinary::Packages(other_packages)) => {
                let mut packages = packages.clone();
                packages.extend(other_packages.iter().cloned());
                NoBinary::Packages(packages)
            }
        }
    }
}

/// An extra index with an optional upstream file prefix and resolution cutoff.
/// Without either setting, serialize the index as a bare URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PypiExtraIndex {
    /// Canonical prefix for files served by the upstream index.
    pub artifact_base_url: Option<Url>,
    /// The extra index URL.
    pub url: Url,
    /// Overrides the workspace-level `exclude-newer` cutoff for packages served
    /// from this index only. `None` inherits the global cutoff, and a zero
    /// duration such as `0d` lifts the cutoff for this index.
    pub exclude_newer: Option<ExcludeNewer>,
}

impl PypiExtraIndex {
    /// Creates an extra index from a URL without a per-index `exclude-newer`
    /// override (i.e. inheriting the global cutoff).
    pub fn from_url(url: Url) -> Self {
        Self {
            url,
            artifact_base_url: None,
            exclude_newer: None,
        }
    }
}

impl Serialize for PypiExtraIndex {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.exclude_newer.is_none() && self.artifact_base_url.is_none() {
            return self.url.serialize(serializer);
        }

        // Both overrides are optional and can be combined.
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("url", &self.url)?;
        if let Some(base) = &self.artifact_base_url {
            map.serialize_entry("artifact-base-url", base)?;
        }
        if let Some(cutoff) = &self.exclude_newer {
            map.serialize_entry("exclude-newer", cutoff)?;
        }
        map.end()
    }
}

/// Specific options for a PyPI registries
#[derive(Debug, Clone, PartialEq, Serialize, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub struct PypiOptions {
    /// The index URL to use as the primary pypi index
    pub index_url: Option<PypiIndex>,
    /// Any extra indexes to use, that will be searched after the primary index
    pub extra_index_urls: Option<Vec<PypiExtraIndex>>,
    /// Flat indexes also called `--find-links` in pip
    /// These are flat listings of distributions
    pub find_links: Option<Vec<FindLinksUrlOrPath>>,
    /// Disable isolated builds
    pub no_build_isolation: NoBuildIsolation,
    /// The strategy to use when resolving against multiple index URLs.
    pub index_strategy: Option<IndexStrategy>,
    /// The strategy for handling pre-release versions during dependency
    /// resolution.
    pub prerelease_mode: Option<PrereleaseMode>,
    /// Don't build sdist for all or certain packages
    pub no_build: Option<NoBuild>,
    /// Dependency overrides
    pub dependency_overrides: Option<IndexMap<PypiPackageName, PixiPypiSpec>>,
    /// Don't use pre-built wheels all or certain packages
    pub no_binary: Option<NoBinary>,
    /// Skip wheel filename validation
    pub skip_wheel_filename_check: Option<bool>,
}

use crate::pypi::merge::{
    MergeUnion, merge_list_dedup, merge_map_override_left, merge_single_option,
};

impl PypiOptions {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        index: Option<Url>,
        extra_indexes: Option<Vec<PypiExtraIndex>>,
        flat_indexes: Option<Vec<FindLinksUrlOrPath>>,
        no_build_isolation: NoBuildIsolation,
        index_strategy: Option<IndexStrategy>,
        prerelease_mode: Option<PrereleaseMode>,
        no_build: Option<NoBuild>,
        dependency_overrides: Option<IndexMap<PypiPackageName, PixiPypiSpec>>,
        no_binary: Option<NoBinary>,
        skip_wheel_filename_check: Option<bool>,
    ) -> Self {
        Self {
            index_url: index.map(Into::into),
            extra_index_urls: extra_indexes,
            find_links: flat_indexes,
            no_build_isolation,
            index_strategy,
            prerelease_mode,
            no_build,
            dependency_overrides,
            no_binary,
            skip_wheel_filename_check,
        }
    }

    /// Return an iterator over all [`Url`] entries.
    /// In order of:
    /// - `find_links`
    /// - `extra_index_urls`
    /// - `index_url`
    pub fn urls(&self) -> impl Iterator<Item = &'_ Url> + '_ {
        let find_links = self
            .find_links
            .iter()
            .flatten()
            .filter_map(|index| match index {
                FindLinksUrlOrPath::Path(_) => None,
                FindLinksUrlOrPath::Url(url) => Some(url),
            });

        let extra_indexes = self
            .extra_index_urls
            .iter()
            .flatten()
            .map(|index| &index.url);
        find_links
            .chain(extra_indexes)
            .chain(self.index_url.iter().map(|index| &index.url))
    }

    /// Merges two `PypiOptions` together, according to the following rules
    /// - There can only be one primary index
    /// - Extra indexes are merged and deduplicated, in the order they are
    ///   provided
    /// - Flat indexes are merged and deduplicated, in the order they are
    ///   provided
    pub fn union(&self, other: &PypiOptions) -> Result<PypiOptions, PypiOptionsMergeError> {
        // Single-assignment fields with conflict detection
        let index = merge_single_option(&self.index_url, &other.index_url, |a, b| {
            PypiOptionsMergeError::MultiplePrimaryIndexes {
                first: a.url.to_string(),
                second: b.url.to_string(),
            }
        })?;

        let index_strategy =
            merge_single_option(&self.index_strategy, &other.index_strategy, |a, b| {
                PypiOptionsMergeError::MultipleIndexStrategies {
                    first: a.to_string(),
                    second: b.to_string(),
                }
            })?;

        let prerelease_mode =
            merge_single_option(&self.prerelease_mode, &other.prerelease_mode, |a, b| {
                PypiOptionsMergeError::MultiplePrereleaseModes {
                    first: a.to_string(),
                    second: b.to_string(),
                }
            })?;

        let skip_wheel_filename_check = merge_single_option(
            &self.skip_wheel_filename_check,
            &other.skip_wheel_filename_check,
            |a, b| PypiOptionsMergeError::MultipleSkipWheelFilenameCheck {
                first: *a,
                second: *b,
            },
        )?;

        // Ordered lists, deduplicated
        let extra_indexes = merge_extra_indexes(&self.extra_index_urls, &other.extra_index_urls)?;
        let flat_indexes = merge_list_dedup(&self.find_links, &other.find_links);

        // Union-like fields
        let no_build_isolation = self.no_build_isolation.union(&other.no_build_isolation);
        let no_build = self.no_build.union(&other.no_build);
        let no_binary = self.no_binary.union(&other.no_binary);

        // Maps with left (self) overriding right (other)
        let dependency_overrides =
            merge_map_override_left(&self.dependency_overrides, &other.dependency_overrides);

        Ok(PypiOptions {
            index_url: index,
            extra_index_urls: extra_indexes,
            find_links: flat_indexes,
            no_build_isolation,
            index_strategy,
            prerelease_mode,
            no_build,
            dependency_overrides,
            no_binary,
            skip_wheel_filename_check,
        })
    }

    /// Overlay `other` on top of `self`. Used when applying feature-level pypi
    /// options on top of a workspace-level base.
    ///
    /// - Single-assignment fields: `other` wins when it is set, otherwise `self`.
    /// - List fields: concatenated and de-duplicated.
    /// - Union-like fields (`no_build`, `no_binary`, `no_build_isolation`):
    ///   union of both sides.
    /// - `dependency_overrides`: `other` keys override `self` keys.
    ///
    /// Unlike [`Self::union`], this doesn't error on conflicting single-value
    /// fields; `other` simply overrides `self`. It only errors on an extra
    /// index that is listed with different cutoffs.
    pub fn overlay(&self, other: &PypiOptions) -> Result<PypiOptions, PypiOptionsMergeError> {
        Ok(PypiOptions {
            index_url: other.index_url.clone().or_else(|| self.index_url.clone()),
            index_strategy: other
                .index_strategy
                .clone()
                .or_else(|| self.index_strategy.clone()),
            prerelease_mode: other.prerelease_mode.or(self.prerelease_mode),
            skip_wheel_filename_check: other
                .skip_wheel_filename_check
                .or(self.skip_wheel_filename_check),
            extra_index_urls: merge_extra_indexes(&self.extra_index_urls, &other.extra_index_urls)?,
            find_links: merge_list_dedup(&self.find_links, &other.find_links),
            no_build_isolation: self.no_build_isolation.union(&other.no_build_isolation),
            no_build: self.no_build.union(&other.no_build),
            no_binary: self.no_binary.union(&other.no_binary),
            dependency_overrides: merge_map_override_left(
                &other.dependency_overrides,
                &self.dependency_overrides,
            ),
        })
    }
}

// Implement the generic `MergeUnion` trait for our union-able types so they can be
// composed uniformly (including for Option<T> via its MergeUnion impl).
impl MergeUnion for NoBuild {
    fn union(&self, other: &Self) -> Self {
        NoBuild::union(self, other)
    }
}

impl MergeUnion for NoBinary {
    fn union(&self, other: &Self) -> Self {
        NoBinary::union(self, other)
    }
}

impl MergeUnion for NoBuildIsolation {
    fn union(&self, other: &Self) -> Self {
        NoBuildIsolation::union(self, other)
    }
}

#[cfg(feature = "rattler_lock")]
impl From<PypiOptions> for rattler_lock::PypiIndexes {
    fn from(value: PypiOptions) -> Self {
        let primary_index = value
            .index_url
            .map(|index| index.url)
            .unwrap_or(pixi_consts::consts::DEFAULT_PYPI_INDEX_URL.clone());
        Self {
            indexes: std::iter::once(primary_index)
                .chain(
                    value
                        .extra_index_urls
                        .into_iter()
                        .flatten()
                        .map(|index| index.url),
                )
                .collect(),
            find_links: value
                .find_links
                .into_iter()
                .flatten()
                .map(Into::into)
                .collect(),
        }
    }
}

#[cfg(feature = "rattler_lock")]
impl From<FindLinksUrlOrPath> for rattler_lock::FindLinksUrlOrPath {
    fn from(value: FindLinksUrlOrPath) -> Self {
        match value {
            FindLinksUrlOrPath::Path(path) => rattler_lock::FindLinksUrlOrPath::Path(path),
            FindLinksUrlOrPath::Url(url) => rattler_lock::FindLinksUrlOrPath::Url(url),
        }
    }
}

#[cfg(feature = "rattler_lock")]
impl From<rattler_lock::FindLinksUrlOrPath> for FindLinksUrlOrPath {
    fn from(value: rattler_lock::FindLinksUrlOrPath) -> Self {
        match value {
            rattler_lock::FindLinksUrlOrPath::Path(path) => FindLinksUrlOrPath::Path(path),
            rattler_lock::FindLinksUrlOrPath::Url(url) => FindLinksUrlOrPath::Url(url),
        }
    }
}

#[cfg(feature = "rattler_lock")]
impl From<&PypiOptions> for rattler_lock::PypiIndexes {
    fn from(value: &PypiOptions) -> Self {
        rattler_lock::PypiIndexes::from(value.clone())
    }
}

#[cfg(feature = "rattler_lock")]
impl From<PrereleaseMode> for rattler_lock::PypiPrereleaseMode {
    fn from(value: PrereleaseMode) -> Self {
        match value {
            PrereleaseMode::Disallow => rattler_lock::PypiPrereleaseMode::Disallow,
            PrereleaseMode::Allow => rattler_lock::PypiPrereleaseMode::Allow,
            PrereleaseMode::IfNecessary => rattler_lock::PypiPrereleaseMode::IfNecessary,
            PrereleaseMode::Explicit => rattler_lock::PypiPrereleaseMode::Explicit,
            PrereleaseMode::IfNecessaryOrExplicit => {
                rattler_lock::PypiPrereleaseMode::IfNecessaryOrExplicit
            }
        }
    }
}

#[cfg(feature = "rattler_lock")]
impl From<rattler_lock::PypiPrereleaseMode> for PrereleaseMode {
    fn from(value: rattler_lock::PypiPrereleaseMode) -> Self {
        match value {
            rattler_lock::PypiPrereleaseMode::Disallow => PrereleaseMode::Disallow,
            rattler_lock::PypiPrereleaseMode::Allow => PrereleaseMode::Allow,
            rattler_lock::PypiPrereleaseMode::IfNecessary => PrereleaseMode::IfNecessary,
            rattler_lock::PypiPrereleaseMode::Explicit => PrereleaseMode::Explicit,
            rattler_lock::PypiPrereleaseMode::IfNecessaryOrExplicit => {
                PrereleaseMode::IfNecessaryOrExplicit
            }
        }
    }
}

/// Merges two lists of extra indexes, deduplicated by URL in the order they
/// are provided. The same URL with different cutoffs is ambiguous, so it is an
/// error.
fn merge_extra_indexes(
    a: &Option<Vec<PypiExtraIndex>>,
    b: &Option<Vec<PypiExtraIndex>>,
) -> Result<Option<Vec<PypiExtraIndex>>, PypiOptionsMergeError> {
    if a.is_none() && b.is_none() {
        return Ok(None);
    }
    let mut merged: Vec<PypiExtraIndex> = Vec::new();
    for index in a.iter().chain(b).flatten() {
        match merged.iter().find(|existing| existing.url == index.url) {
            Some(existing) if existing.exclude_newer != index.exclude_newer => {
                return Err(PypiOptionsMergeError::ConflictingExtraIndexCutoffs {
                    url: index.url.to_string(),
                });
            }
            Some(existing) if existing.artifact_base_url != index.artifact_base_url => {
                return Err(PypiOptionsMergeError::ConflictingArtifactBases);
            }
            Some(_) => {}
            None => merged.push(index.clone()),
        }
    }
    Ok(Some(merged))
}

#[derive(Error, Debug)]
pub enum PypiOptionsMergeError {
    #[error("conflicting `artifact-base-url` settings for the same extra index")]
    ConflictingArtifactBases,
    #[error(
        "multiple primary pypi indexes are not supported, found both {first} and {second} across multiple pypi options"
    )]
    MultiplePrimaryIndexes { first: String, second: String },
    #[error(
        "multiple index strategies are not supported, found both {first} and {second} across multiple pypi options"
    )]
    MultipleIndexStrategies { first: String, second: String },
    #[error(
        "multiple prerelease modes are not supported, found both {first} and {second} across multiple pypi options"
    )]
    MultiplePrereleaseModes { first: String, second: String },
    #[error(
        "multiple skip-wheel-filename-check values are not supported, found both {first} and {second} across multiple pypi options"
    )]
    MultipleSkipWheelFilenameCheck { first: bool, second: bool },
    #[error("extra index {url} is listed with different exclude-newer cutoffs")]
    ConflictingExtraIndexCutoffs { url: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoBuildIsolation {
    /// Don't use build isolation for any package.
    All,

    /// Do not use build isolation for a specific set of package.
    Packages(IndexSet<pep508_rs::PackageName>),
}

impl Serialize for NoBuildIsolation {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            NoBuildIsolation::All => serializer.serialize_bool(true),
            NoBuildIsolation::Packages(packages) => {
                let mut seq = serializer.serialize_seq(Some(packages.len()))?;
                for package in packages {
                    seq.serialize_element(package)?;
                }
                seq.end()
            }
        }
    }
}

impl Default for NoBuildIsolation {
    fn default() -> Self {
        NoBuildIsolation::none()
    }
}

impl NoBuildIsolation {
    /// Create a new `NoBuildIsolation` where all packages are build isolated.
    pub fn none() -> Self {
        NoBuildIsolation::Packages(IndexSet::new())
    }

    /// Returns the union of two `NoBuildIsolation` values.
    pub fn union(&self, other: &NoBuildIsolation) -> NoBuildIsolation {
        match (self, other) {
            (NoBuildIsolation::All, _) | (_, NoBuildIsolation::All) => NoBuildIsolation::All,
            (NoBuildIsolation::Packages(a), NoBuildIsolation::Packages(b)) => {
                let mut packages = a.clone();
                packages.extend(b.iter().cloned());
                NoBuildIsolation::Packages(packages)
            }
        }
    }

    /// Returns true if the given package is in the set of packages that should
    /// *not* use build isolation.
    pub fn contains(&self, package: &pep508_rs::PackageName) -> bool {
        match self {
            NoBuildIsolation::All => true,
            NoBuildIsolation::Packages(packages) => packages.contains(package),
        }
    }
}

impl FromIterator<pep508_rs::PackageName> for NoBuildIsolation {
    fn from_iter<T: IntoIterator<Item = PackageName>>(iter: T) -> Self {
        NoBuildIsolation::Packages(iter.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use url::Url;

    use super::{PypiOptions, *};
    use crate::pypi::pypi_options::IndexStrategy;

    #[test]
    fn test_merge_pypi_options() {
        // Create the first set of options
        let opts = PypiOptions {
            index_url: Some(Url::parse("https://example.com/pypi").unwrap().into()),
            extra_index_urls: Some(vec![PypiExtraIndex::from_url(
                Url::parse("https://example.com/extra").unwrap(),
            )]),
            find_links: Some(vec![
                FindLinksUrlOrPath::Path("/path/to/flat/index".into()),
                FindLinksUrlOrPath::Url(Url::parse("https://flat.index").unwrap()),
            ]),
            no_build_isolation: NoBuildIsolation::from_iter([
                "foo".parse().unwrap(),
                "bar".parse().unwrap(),
            ]),
            index_strategy: None,
            prerelease_mode: None,
            no_build: None,
            dependency_overrides: Some(IndexMap::from_iter([
                (
                    "pkg1".parse().unwrap(),
                    PixiPypiSpec::new(pixi_pypi_spec::PixiPypiSource::Registry {
                        version: "==1.0.0".parse().unwrap(),
                        index: None,
                    }),
                ),
                (
                    "pkg2".parse().unwrap(),
                    PixiPypiSpec::new(pixi_pypi_spec::PixiPypiSource::Registry {
                        version: "==2.0.0".parse().unwrap(),
                        index: None,
                    }),
                ),
            ])),
            no_binary: Default::default(),
            skip_wheel_filename_check: Some(true),
        };

        // Create the second set of options
        let opts2 = PypiOptions {
            index_url: None,
            extra_index_urls: Some(vec![PypiExtraIndex::from_url(
                Url::parse("https://example.com/extra2").unwrap(),
            )]),
            find_links: Some(vec![
                FindLinksUrlOrPath::Path("/path/to/flat/index2".into()),
                FindLinksUrlOrPath::Url(Url::parse("https://flat.index2").unwrap()),
            ]),
            no_build_isolation: NoBuildIsolation::from_iter(["foo".parse().unwrap()]),
            index_strategy: None,
            prerelease_mode: None,
            no_build: Some(NoBuild::All),
            dependency_overrides: Some(IndexMap::from_iter([
                (
                    "pkg1".parse().unwrap(),
                    PixiPypiSpec::new(pixi_pypi_spec::PixiPypiSource::Registry {
                        version: "==1.2.0".parse().unwrap(),
                        index: None,
                    }),
                ),
                (
                    "pkg3".parse().unwrap(),
                    PixiPypiSpec::new(pixi_pypi_spec::PixiPypiSource::Registry {
                        version: "==3.2.0".parse().unwrap(),
                        index: None,
                    }),
                ),
            ])),

            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Merge the two options
        // This should succeed and values should be merged
        let merged_opts = opts.union(&opts2).unwrap();
        insta::assert_yaml_snapshot!(merged_opts);
    }

    #[test]
    fn test_no_build_union() {
        let pkg1 = pep508_rs::PackageName::new("pkg1".to_string()).unwrap();
        let pkg2 = pep508_rs::PackageName::new("pkg1".to_string()).unwrap();
        let pkg3 = pep508_rs::PackageName::new("pkg1".to_string()).unwrap();

        // Case 1: One is `All`, result should be `All`
        assert_eq!(NoBuild::All.union(&NoBuild::None), NoBuild::All);
        assert_eq!(NoBuild::None.union(&NoBuild::All), NoBuild::All);
        assert_eq!(
            NoBuild::All.union(&NoBuild::Packages(IndexSet::from_iter([pkg1.clone()]))),
            NoBuild::All
        );

        // Case 2: One is `None`, result should be the other
        assert_eq!(NoBuild::None.union(&NoBuild::None), NoBuild::None);
        assert_eq!(
            NoBuild::None.union(&NoBuild::Packages(IndexSet::from_iter([pkg1.clone()]))),
            NoBuild::Packages(IndexSet::from_iter([pkg1.clone()]))
        );
        assert_eq!(
            NoBuild::Packages(IndexSet::from_iter([pkg1.clone()])).union(&NoBuild::None),
            NoBuild::Packages(IndexSet::from_iter([pkg1.clone()]))
        );

        // Case 3: Both are `Packages`, result should be the union of the two
        assert_eq!(
            NoBuild::Packages(IndexSet::from_iter([pkg1.clone(), pkg2.clone()])).union(
                &NoBuild::Packages(IndexSet::from_iter([pkg2.clone(), pkg3.clone()]))
            ),
            NoBuild::Packages(IndexSet::from_iter([
                pkg1.clone(),
                pkg2.clone(),
                pkg3.clone()
            ]))
        );
    }

    #[test]
    fn test_no_binary_union() {
        let pkg1 = pep508_rs::PackageName::new("pkg1".to_string()).unwrap();
        let pkg2 = pep508_rs::PackageName::new("pkg1".to_string()).unwrap();
        let pkg3 = pep508_rs::PackageName::new("pkg1".to_string()).unwrap();

        // Case 1: One is `All`, result should be `All`
        assert_eq!(NoBinary::All.union(&NoBinary::None), NoBinary::All);
        assert_eq!(NoBinary::None.union(&NoBinary::All), NoBinary::All);
        assert_eq!(
            NoBinary::All.union(&NoBinary::Packages(IndexSet::from_iter([pkg1.clone()]))),
            NoBinary::All
        );

        // Case 2: One is `None`, result should be the other
        assert_eq!(NoBinary::None.union(&NoBinary::None), NoBinary::None);
        assert_eq!(
            NoBinary::None.union(&NoBinary::Packages(IndexSet::from_iter([pkg1.clone()]))),
            NoBinary::Packages(IndexSet::from_iter([pkg1.clone()]))
        );
        assert_eq!(
            NoBinary::Packages(IndexSet::from_iter([pkg1.clone()])).union(&NoBinary::None),
            NoBinary::Packages(IndexSet::from_iter([pkg1.clone()]))
        );

        // Case 3: Both are `Packages`, result should be the union of the two
        assert_eq!(
            NoBinary::Packages(IndexSet::from_iter([pkg1.clone(), pkg2.clone()])).union(
                &NoBinary::Packages(IndexSet::from_iter([pkg2.clone(), pkg3.clone()]))
            ),
            NoBinary::Packages(IndexSet::from_iter([
                pkg1.clone(),
                pkg2.clone(),
                pkg3.clone()
            ]))
        );
    }

    #[test]
    fn test_extra_indexes_deduplicated_by_url() {
        let plain = PypiExtraIndex::from_url(Url::parse("https://internal/simple").unwrap());
        let zero = PypiExtraIndex {
            exclude_newer: Some(ExcludeNewer::from_str("0d").unwrap()),
            ..plain.clone()
        };
        let options = |index: &PypiExtraIndex| PypiOptions {
            extra_index_urls: Some(vec![index.clone()]),
            ..Default::default()
        };

        let merged = options(&zero).union(&options(&zero)).unwrap();
        assert_eq!(merged.extra_index_urls, Some(vec![zero.clone()]));

        assert!(matches!(
            options(&plain).union(&options(&zero)),
            Err(PypiOptionsMergeError::ConflictingExtraIndexCutoffs { .. })
        ));
        assert!(matches!(
            options(&plain).overlay(&options(&zero)),
            Err(PypiOptionsMergeError::ConflictingExtraIndexCutoffs { .. })
        ));
    }

    #[test]
    fn test_error_on_multiple_primary_indexes() {
        // Create the first set of options
        let opts = PypiOptions {
            index_url: Some(Url::parse("https://example.com/pypi").unwrap().into()),
            extra_index_urls: None,
            find_links: None,
            no_build_isolation: NoBuildIsolation::default(),
            index_strategy: None,
            prerelease_mode: None,
            no_build: Default::default(),
            dependency_overrides: None,
            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Create the second set of options
        let opts2 = PypiOptions {
            index_url: Some(Url::parse("https://example.com/pypi2").unwrap().into()),
            extra_index_urls: None,
            find_links: None,
            no_build_isolation: NoBuildIsolation::default(),
            index_strategy: None,
            prerelease_mode: None,
            no_build: Default::default(),
            dependency_overrides: None,
            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Merge the two options
        // This should error because there are two primary indexes
        let merged_opts = opts.union(&opts2);
        insta::assert_snapshot!(merged_opts.err().unwrap());
    }

    #[test]
    fn test_error_on_multiple_index_strategies() {
        // Create the first set of options
        let opts = PypiOptions {
            index_url: None,
            extra_index_urls: None,
            find_links: None,
            no_build_isolation: NoBuildIsolation::default(),
            index_strategy: Some(IndexStrategy::FirstIndex),
            prerelease_mode: None,
            no_build: Default::default(),
            dependency_overrides: None,
            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Create the second set of options
        let opts2 = PypiOptions {
            index_url: None,
            extra_index_urls: None,
            find_links: None,
            no_build_isolation: NoBuildIsolation::default(),
            index_strategy: Some(IndexStrategy::UnsafeBestMatch),
            prerelease_mode: None,
            no_build: Default::default(),
            dependency_overrides: None,
            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Merge the two options
        // This should error because there are two index strategies
        let merged_opts = opts.union(&opts2);
        insta::assert_snapshot!(merged_opts.err().unwrap());
    }

    #[test]
    fn test_error_on_multiple_prerelease_modes() {
        // Create the first set of options
        let opts = PypiOptions {
            index_url: None,
            extra_index_urls: None,
            find_links: None,
            no_build_isolation: NoBuildIsolation::default(),
            index_strategy: None,
            prerelease_mode: Some(PrereleaseMode::Allow),
            no_build: Default::default(),
            dependency_overrides: None,
            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Create the second set of options
        let opts2 = PypiOptions {
            index_url: None,
            extra_index_urls: None,
            find_links: None,
            no_build_isolation: NoBuildIsolation::default(),
            index_strategy: None,
            prerelease_mode: Some(PrereleaseMode::Disallow),
            no_build: Default::default(),
            dependency_overrides: None,
            no_binary: Default::default(),
            skip_wheel_filename_check: None,
        };

        // Merge the two options
        // This should error because there are two prerelease modes
        let merged_opts = opts.union(&opts2);
        insta::assert_snapshot!(merged_opts.err().unwrap());
    }
}
