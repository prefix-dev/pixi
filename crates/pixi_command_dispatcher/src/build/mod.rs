//! Datastructures and functions used for building packages from source.

mod build_environment;
pub mod conversion;
pub mod dependencies;
pub mod pin_compatible;
pub(crate) mod prefix_changes;
mod work_dir_key;

use std::hash::{Hash, Hasher};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub use build_environment::BuildEnvironment;
pub use dependencies::{
    Dependencies, DependenciesError, DependencySource, KnownEnvironment, PixiRunExports,
    WithSource, convert_extra_dependencies,
};
use pixi_consts::consts::KNOWN_MANIFEST_FILES;
use pixi_record::{CanonicalSourceLocation, PinnedBuildSourceSpec, PinnedSourceSpec};
use serde::{Deserialize, Serialize};
use url::Url;
pub use work_dir_key::{SourceRecordOrCheckout, WorkDirKey};
use xxhash_rust::xxh3::Xxh3;

const KNOWN_SUFFIXES: [&str; 3] = [".git", ".tar.gz", ".zip"];

/// Stores the two possible locations for the source code,
/// in the case of an out-of-tree source build.
///
/// Something which looks like:
/// ```toml
/// [package.build]
/// source = { path = "some-path" }
/// ```
///
/// We want to prefer that location for our cache checks
#[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PinnedSourceCodeLocation {
    /// The location of the manifest and the possible source code
    manifest_source: PinnedSourceSpec,
    /// The location of the source code that should be queried and build
    build_source: Option<PinnedBuildSourceSpec>,
}

impl PinnedSourceCodeLocation {
    pub fn new(
        manifest_source: PinnedSourceSpec,
        build_source: Option<PinnedBuildSourceSpec>,
    ) -> Self {
        Self {
            manifest_source,
            build_source,
        }
    }

    /// Get the reference to the manifest source
    pub fn manifest_source(&self) -> &PinnedSourceSpec {
        &self.manifest_source
    }

    /// Get the pinned source spec to the actual source code
    /// This is the normally the path to the manifest_source
    /// but when set is the path to the build_source
    pub fn source_code(&self) -> &PinnedSourceSpec {
        self.build_source
            .as_ref()
            .map(PinnedBuildSourceSpec::pinned)
            .unwrap_or(&self.manifest_source)
    }

    /// Get the optional explicit build source override.
    pub fn build_source(&self) -> Option<&PinnedBuildSourceSpec> {
        self.build_source.as_ref()
    }

    pub fn as_source_and_alternative_root(&self) -> (&PinnedSourceSpec, Option<&PinnedSourceSpec>) {
        if let Some(build_source) = &self.build_source {
            (build_source.pinned(), Some(&self.manifest_source))
        } else {
            (&self.manifest_source, None)
        }
    }
}

impl std::fmt::Display for PinnedSourceCodeLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "(manifest-src: {}, build-src: {})",
            self.manifest_source(),
            self.build_source
                .as_ref()
                .map(|build| format!("{build}"))
                .unwrap_or("undefined".to_string())
        )
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CanonicalSourceCodeLocation {
    /// The location of the manifest and the possible source code
    manifest_source: CanonicalSourceLocation,
    /// The location of the source code that should be queried and build
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build_source: Option<CanonicalSourceLocation>,
}

impl CanonicalSourceCodeLocation {
    pub fn new(
        manifest_source: CanonicalSourceLocation,
        build_source: Option<CanonicalSourceLocation>,
    ) -> Self {
        Self {
            manifest_source,
            build_source,
        }
    }

    /// Get the reference to the manifest source
    ///
    /// The manifest source is the location where we can find either the
    /// manifest or recipe. It can be separate from the actual source code.
    pub fn manifest_source(&self) -> &CanonicalSourceLocation {
        &self.manifest_source
    }

    /// Returns the location of the source code.
    pub fn source_code(&self) -> &CanonicalSourceLocation {
        self.build_source.as_ref().unwrap_or(&self.manifest_source)
    }

    pub fn as_source_and_alternative_root(
        &self,
    ) -> (&CanonicalSourceLocation, Option<&CanonicalSourceLocation>) {
        (&self.manifest_source, self.build_source.as_ref())
    }

    /// Constructs a name for a cache directory for the given source checkout.
    ///
    /// This function uses heuristics to generate a name that is human-readable
    /// but still unique.
    pub fn cache_unique_key(&self) -> String {
        match self.manifest_source() {
            CanonicalSourceLocation::Url(url) => {
                let mut hasher = Xxh3::new();
                url.sha256.hash(&mut hasher);
                self.source_code().hash(&mut hasher);
                let unique_key = URL_SAFE_NO_PAD.encode(hasher.finish().to_ne_bytes());
                format!("{}-{unique_key}", pretty_url_name(&url.url))
            }
            CanonicalSourceLocation::Git(git) => {
                let name = pretty_url_name(git.repository.as_url());
                let mut hasher = Xxh3::new();
                git.hash(&mut hasher);
                self.source_code().hash(&mut hasher);
                let unique_key = URL_SAFE_NO_PAD.encode(hasher.finish().to_ne_bytes());
                format!("{name}-{unique_key}")
            }
            CanonicalSourceLocation::Path(path) => {
                let mut hasher = Xxh3::new();
                path.path.hash(&mut hasher);
                self.source_code().hash(&mut hasher);
                let unique_key = URL_SAFE_NO_PAD.encode(hasher.finish().to_ne_bytes());
                match display_name_for_source_path(&path.path) {
                    Some(name) => format!("{name}-{unique_key}"),
                    None => unique_key,
                }
            }
        }
    }
}

impl From<PinnedSourceCodeLocation> for CanonicalSourceCodeLocation {
    fn from(value: PinnedSourceCodeLocation) -> Self {
        Self {
            manifest_source: value.manifest_source.into(),
            build_source: value.build_source.map(|source| source.into_pinned().into()),
        }
    }
}

/// Pick a human-readable name for a path-like source location.
///
/// When the path ends in a well-known manifest filename (e.g. `package.xml`,
/// `pixi.toml`, `recipe.yaml`), the parent directory's name carries the
/// package identity and is used instead; otherwise the file name is used
/// as-is. Returns `None` only if neither is available.
pub(super) fn display_name_for_source_path(path: &typed_path::Utf8TypedPathBuf) -> Option<String> {
    let name = path.file_name()?;
    if KNOWN_MANIFEST_FILES.contains(&name)
        && let Some(parent) = path.parent()
        && let Some(parent_name) = parent.file_name()
    {
        return Some(parent_name.to_string());
    }
    Some(name.to_string())
}

/// Same as [`display_name_for_source_path`] but for `std::path::Path`.
pub(super) fn display_name_for_std_path(path: &std::path::Path) -> Option<String> {
    let name = path.file_name().and_then(|s| s.to_str())?;
    if KNOWN_MANIFEST_FILES.contains(&name)
        && let Some(parent_name) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
    {
        return Some(parent_name.to_string());
    }
    Some(name.to_string())
}

/// Try to deduce a name from a url.
fn pretty_url_name(url: &Url) -> String {
    if let Some(segments) = url.path_segments() {
        // Collect path segments, filtering out empty ones (e.g., from trailing slashes)
        let non_empty_segments: Vec<_> = segments.filter(|s| !s.is_empty()).collect();

        if let Some(last_segment) = non_empty_segments.last() {
            // Strip known suffixes
            for suffix in KNOWN_SUFFIXES {
                if let Some(segment) = last_segment.strip_suffix(suffix) {
                    return segment.to_string();
                }
            }
            return (*last_segment).to_string();
        }
    }

    if let Some(host) = url.host_str() {
        // If the URL has no path segments, we can use the host as a fallback
        host.to_string()
    } else {
        // Final fallback: use a hash of the URL to avoid invalid path characters
        let mut hasher = Xxh3::new();
        url.as_str().hash(&mut hasher);
        URL_SAFE_NO_PAD.encode(hasher.finish().to_ne_bytes())
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use super::*;

    #[test]
    fn test_source_checkout_cache_key() {
        let urls = [
            "https://example.com/package-1.0.0.tar.gz",
            "https://example.com/package-1.0.0.tar.gz#hash",
            "https://example.com/package-1.0.0.tar.gz?query=param",
            "git://git@github.com/user/repo.git",
            "git://git@github.com/user/repo.git#subdir=path",
            "https://www.google.com",
        ];
        insta::assert_debug_snapshot!(
            urls.into_iter()
                .map(|url| {
                    let parsed_url = Url::parse(url).unwrap();
                    (url, pretty_url_name(&parsed_url))
                })
                .collect::<IndexMap<_, _>>()
        );
    }

    #[test]
    fn display_name_substitutes_parent_for_manifest_paths() {
        use typed_path::Utf8TypedPathBuf;

        // Known manifest filenames: parent dir wins.
        assert_eq!(
            display_name_for_source_path(&Utf8TypedPathBuf::from("/ws/src/my_pkg/package.xml"))
                .as_deref(),
            Some("my_pkg"),
        );
        assert_eq!(
            display_name_for_source_path(&Utf8TypedPathBuf::from("/proj/pixi.toml")).as_deref(),
            Some("proj"),
        );
        assert_eq!(
            display_name_for_source_path(&Utf8TypedPathBuf::from("/proj/pyproject.toml"))
                .as_deref(),
            Some("proj"),
        );
        assert_eq!(
            display_name_for_source_path(&Utf8TypedPathBuf::from("/proj/recipe.yaml")).as_deref(),
            Some("proj"),
        );

        // Unknown filenames: file name wins.
        assert_eq!(
            display_name_for_source_path(&Utf8TypedPathBuf::from("/proj/data.txt")).as_deref(),
            Some("data.txt"),
        );
        // Directory checkout: dir name wins.
        assert_eq!(
            display_name_for_source_path(&Utf8TypedPathBuf::from("/proj/my_pkg")).as_deref(),
            Some("my_pkg"),
        );
    }

    #[test]
    fn display_name_for_std_path_matches_typed_variant() {
        use std::path::Path;

        assert_eq!(
            display_name_for_std_path(Path::new("/ws/src/my_pkg/package.xml")).as_deref(),
            Some("my_pkg"),
        );
        assert_eq!(
            display_name_for_std_path(Path::new("/proj/data.txt")).as_deref(),
            Some("data.txt"),
        );
    }
}
