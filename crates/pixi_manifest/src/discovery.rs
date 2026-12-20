//! This module provides the [`WorkspaceDiscoverer`] struct which can be used to
//! discover the workspace manifest in a directory tree.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use miette::{Diagnostic, NamedSource, SourceSpan};
use pixi_consts::consts;
use rattler_conda_types::{ParseStrictness, Version, VersionSpec};
use thiserror::Error;
use toml_span::Deserialize;

use crate::{
    AssociateProvenance, ManifestKind, ManifestProvenance, ManifestSource, PackageManifest,
    ProvenanceError, TomlError, WithProvenance, WithWarnings, WorkspaceManifest,
    pyproject::PyProjectManifest,
    toml::{ExternalWorkspaceProperties, PackageDefaults, TomlManifest},
    utils::WithSourceCode,
    warning::WarningWithSource,
};

/// A helper struct to discover the workspace manifest in a directory tree from
/// a given path. The discoverer will walk up the directory tree until it finds
/// a workspace.
///
/// It can also collect the first package that was found on the way to the
/// workspace. See [`WorkspaceDiscoverer::with_closest_package`] for more
/// information.
pub struct WorkspaceDiscoverer {
    /// The current path
    start: DiscoveryStart,

    /// Also discover the package closest to the current directory.
    discover_package: bool,

    /// Skip the early `requires-pixi` version check.
    ignore_pixi_version_check: bool,
}

/// A workspace discovered by calling [`WorkspaceDiscoverer::discover`].
#[derive(Debug)]
pub struct Manifests {
    /// The discovered workspace manifest
    pub workspace: WithProvenance<WorkspaceManifest>,

    /// If requested, contains the package manifest for the closest package in
    /// the workspace. `None` if there is no package manifest on the path to the
    /// workspace.
    /// If not requested this might still contain the package manifest stored in
    /// the same manifest as the workspace.
    pub package: Option<WithProvenance<PackageManifest>>,
}

/// An error that may occur when loading a discovered workspace directly from a
/// file.
#[derive(Debug, Error, Diagnostic)]
pub enum LoadManifestsError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] Box<WithSourceCode<TomlError, NamedSource<Arc<str>>>>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ProvenanceError(#[from] ProvenanceError),
}

impl Manifests {
    /// Constructs a new instance from a specific workspace manifest.
    pub fn from_workspace_manifest_path(
        workspace_manifest_path: PathBuf,
    ) -> Result<WithWarnings<Self, WarningWithSource>, LoadManifestsError> {
        let provenance = ManifestProvenance::from_path(workspace_manifest_path)?;
        let contents = provenance.read()?;
        Self::from_workspace_source(contents.into_inner().with_provenance(provenance))
    }

    /// Constructs a new instance from a specific workspace manifest that in
    /// memory.
    pub fn from_workspace_source<S: AsRef<str>>(
        WithProvenance {
            value: source,
            provenance,
        }: WithProvenance<S>,
    ) -> Result<WithWarnings<Self, WarningWithSource>, LoadManifestsError> {
        let build_source_code = || {
            NamedSource::new(
                provenance.path.to_string_lossy(),
                Arc::from(source.as_ref()),
            )
            .with_language(provenance.kind.language())
        };

        // Parse the TOML from the manifest.
        let mut toml = match toml_span::parse(source.as_ref()) {
            Ok(toml) => toml,
            Err(e) => {
                return Err(Box::new(WithSourceCode {
                    error: TomlError::from(e),
                    source: build_source_code(),
                })
                .into());
            }
        };

        // Parse the manifest as a workspace based on the type of manifest.
        let manifest_dir = provenance.path.parent().expect("a file must have a parent");
        let parsed_manifests = match provenance.kind {
            ManifestKind::Pixi | ManifestKind::MojoProject => TomlManifest::deserialize(&mut toml)
                .map_err(TomlError::from)
                .and_then(|manifest| {
                    manifest.into_workspace_manifest(
                        ExternalWorkspaceProperties::default(),
                        PackageDefaults::default(),
                        manifest_dir,
                    )
                }),
            ManifestKind::Pyproject => PyProjectManifest::deserialize(&mut toml)
                .map_err(TomlError::from)
                .and_then(|manifest| manifest.into_workspace_manifest(manifest_dir)),
            ManifestKind::Pep723 | ManifestKind::CondaScript => {
                unreachable!("scripts are loaded through the script manifest adapter")
            }
        };

        // Handle any errors that occurred during parsing.
        let (workspace_manifest, package_manifest, warnings) = match parsed_manifests {
            Ok(parsed_manifests) => parsed_manifests,
            Err(toml_error) => {
                return Err(Box::new(WithSourceCode {
                    error: toml_error,
                    source: build_source_code(),
                })
                .into());
            }
        };

        // Associate the warnings with the source code.
        let warnings = if warnings.is_empty() {
            vec![]
        } else {
            let source = build_source_code();
            warnings
                .into_iter()
                .map(|warning| WithSourceCode {
                    error: warning,
                    source: source.clone(),
                })
                .collect()
        };

        Ok(WithWarnings::from(Self {
            package: package_manifest
                .map(|package_manifest| WithProvenance::new(package_manifest, provenance.clone())),
            workspace: WithProvenance {
                provenance,
                value: workspace_manifest,
            },
        })
        .with_warnings(warnings))
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum ExplicitManifestError {
    #[error("could not find '{}'", .0.display())]
    MissingManifest(PathBuf),

    #[error(transparent)]
    InvalidManifest(ProvenanceError),
}

#[derive(Debug, Error, Diagnostic)]
pub enum WorkspaceDiscoveryError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Toml(#[from] Box<WithSourceCode<TomlError, NamedSource<Arc<str>>>>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ExplicitManifestError(#[from] ExplicitManifestError),

    #[error("cannot canonicalize path '{1}' while searching for a manifest.")]
    Canonicalize(#[source] std::io::Error, PathBuf),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PixiVersionMismatch(#[from] Box<PixiVersionMismatchError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    InvalidRequiresPixi(#[from] Box<InvalidRequiresPixiError>),
}

#[derive(Debug, Error, Diagnostic)]
#[error(
    "this project requires pixi '{requires_pixi}', but you have pixi {}",
    consts::PIXI_VERSION
)]
#[diagnostic(help(
    "install a version of pixi that satisfies '{requires_pixi}' with `pixi self-update --version <version>` (a plain `pixi self-update` installs the latest version, which may not satisfy this requirement)"
))]
pub struct PixiVersionMismatchError {
    pub requires_pixi: VersionSpec,
    #[source_code]
    pub source_code: NamedSource<Arc<str>>,
    #[label("this version requirement is not satisfied")]
    pub span: SourceSpan,
}

#[derive(Debug, Error, Diagnostic)]
#[error("invalid version specifier in 'requires-pixi'")]
pub struct InvalidRequiresPixiError {
    #[source_code]
    pub source_code: NamedSource<Arc<str>>,
    #[label("could not parse this as a version specifier")]
    pub span: SourceSpan,
    #[source]
    pub parse_error: rattler_conda_types::version_spec::ParseVersionSpecError,
}

/// Result of the early `requires-pixi` check.
pub(crate) enum RequiresPixiCheck {
    /// Field is absent or the current pixi version satisfies the constraint.
    Satisfied,
    /// The current pixi version does not satisfy the constraint.
    Mismatch {
        requires_pixi: VersionSpec,
        span: SourceSpan,
    },
    /// The `requires-pixi` value could not be parsed as a version specifier.
    Invalid {
        span: SourceSpan,
        parse_error: rattler_conda_types::version_spec::ParseVersionSpecError,
    },
}

/// Extract and check the `requires-pixi` field from a parsed TOML tree before
/// full deserialization.
pub(crate) fn check_requires_pixi_early(
    toml: &toml_span::Value<'_>,
    kind: ManifestKind,
) -> RequiresPixiCheck {
    let pointer = match kind {
        ManifestKind::Pixi | ManifestKind::MojoProject => "/workspace/requires-pixi",
        ManifestKind::Pyproject | ManifestKind::Pep723 | ManifestKind::CondaScript => {
            "/tool/pixi/workspace/requires-pixi"
        }
    };
    let Some(value) = toml.pointer(pointer) else {
        return RequiresPixiCheck::Satisfied;
    };
    let Some(spec_str) = value.as_str() else {
        // Non-string values (e.g. integers, bools) will be caught as schema
        // errors during full deserialization -- skip the version check here.
        return RequiresPixiCheck::Satisfied;
    };
    let span = SourceSpan::new(value.span.start.into(), value.span.end - value.span.start);
    let spec = match VersionSpec::from_str(spec_str, ParseStrictness::Strict) {
        Ok(spec) => spec,
        Err(e) => {
            return RequiresPixiCheck::Invalid {
                span,
                parse_error: e,
            };
        }
    };
    let current = match parse_pixi_version(consts::PIXI_VERSION) {
        Ok(v) => v,
        // If our own version can't be parsed, skip the check.
        Err(_) => return RequiresPixiCheck::Satisfied,
    };
    if spec.matches(&current) {
        RequiresPixiCheck::Satisfied
    } else {
        RequiresPixiCheck::Mismatch {
            requires_pixi: spec,
            span,
        }
    }
}

/// Nightly builds report their `git describe` version, such as
/// `0.87.0-17-gffc846d5`, which only parses leniently.
fn parse_pixi_version(
    pixi_version: &str,
) -> Result<Version, rattler_conda_types::ParseVersionError> {
    Version::from_str(pixi_version, ParseStrictness::Lenient)
}

#[allow(clippy::large_enum_variant)]
enum EitherManifest {
    Pixi(TomlManifest),
    Pyproject(PyProjectManifest),
}

/// Defines where the search for the workspace should start.
#[derive(Debug, Clone)]
pub enum DiscoveryStart {
    /// Start the search from the given directory.
    ///
    /// This will search for a workspace manifest in the given directory and its
    /// parent directories.
    SearchRoot(PathBuf),

    /// Use the manifest file at the given path. Only search for a workspace if
    /// the specified manifest is not a workspace.
    ///
    /// This differs from specifying the parent directory of the manifest file
    /// in that it is also possible to specify a manifest that is not the
    /// default preferred format (e.g. `pyproject.toml`).
    ExplicitManifest(PathBuf),
}

impl DiscoveryStart {
    /// Returns the path of the directory or file to start the search from.
    pub fn root(&self) -> &Path {
        match self {
            DiscoveryStart::SearchRoot(root) => root.as_path(),
            DiscoveryStart::ExplicitManifest(manifest) => manifest.as_path(),
        }
    }
}

impl WorkspaceDiscoverer {
    /// Required sections. At least one of them must be present.
    pub const REQUIRED_SECTIONS: [&'static str; 3] = ["workspace", "project", "package"];

    /// Constructs a new instance from the current path.
    pub fn new(start: DiscoveryStart) -> Self {
        Self {
            start,
            discover_package: false,
            ignore_pixi_version_check: false,
        }
    }

    /// Also discover the package closest to the current directory.
    ///
    /// If set to `true`, the discoverer will also try to find the closest
    /// package manifest on the way to the workspace. Or if the workspace
    /// manifest also contains a package manifest it will be used as the closest
    /// package manifest.
    pub fn with_closest_package(self, discover_package: bool) -> Self {
        Self {
            discover_package,
            ..self
        }
    }

    /// If set to `true`, skips the early `requires-pixi` version check that
    /// runs before full manifest deserialization.
    pub fn with_ignore_pixi_version_check(self, ignore: bool) -> Self {
        Self {
            ignore_pixi_version_check: ignore,
            ..self
        }
    }

    /// Discover the workspace manifest in the directory tree.
    pub fn discover(
        self,
    ) -> Result<Option<WithWarnings<Manifests, WarningWithSource>>, WorkspaceDiscoveryError> {
        #[derive(Clone)]
        enum SearchPath {
            Explicit(PathBuf),
            Directory(PathBuf),
        }

        // Walk up the directory tree until we find a workspace manifest.
        let mut warnings = Vec::new();
        let mut closest_package_manifest = None;
        let mut next_search_path = match &self.start {
            DiscoveryStart::SearchRoot(root) => Some(SearchPath::Directory(
                dunce::canonicalize(root)
                    .map_err(|e| WorkspaceDiscoveryError::Canonicalize(e, root.clone()))?,
            )),
            DiscoveryStart::ExplicitManifest(manifest_path) => Some(SearchPath::Explicit(
                dunce::canonicalize(manifest_path)
                    .map_err(|e| WorkspaceDiscoveryError::Canonicalize(e, manifest_path.clone()))?,
            )),
        };
        while let Some(search_path) = next_search_path {
            let (next, provenance) = match search_path {
                SearchPath::Explicit(ref explicit) => {
                    if !explicit.exists() {
                        return Err(
                            ExplicitManifestError::MissingManifest(explicit.to_path_buf()).into(),
                        );
                    }
                    if explicit.is_file() {
                        let provenance = ManifestProvenance::from_path(explicit.clone())
                            .map_err(ExplicitManifestError::InvalidManifest)?;
                        let next_dir = explicit
                            .parent()
                            .expect("the manifest itself must have a parent directory")
                            .parent();
                        (next_dir.map(ToOwned::to_owned), Some(provenance))
                    } else {
                        let provenance = Self::provenance_from_dir(explicit).ok_or(
                            ExplicitManifestError::InvalidManifest(
                                ProvenanceError::UnrecognizedManifestFormat,
                            ),
                        )?;
                        tracing::trace!(
                            "Found manifest in directory: {:?}, continuing further.",
                            provenance.path
                        );
                        (explicit.parent().map(ToOwned::to_owned), Some(provenance))
                    }
                }
                SearchPath::Directory(ref manifest_dir_path) => {
                    // Check if a pixi.toml file exists in the current directory.
                    let provenance = Self::provenance_from_dir(manifest_dir_path);
                    if provenance.is_some() {
                        tracing::trace!(
                            "Found manifest in directory: {:?}, continuing further.",
                            manifest_dir_path
                        );
                    }
                    (
                        manifest_dir_path.parent().map(ToOwned::to_owned),
                        provenance,
                    )
                }
            };

            next_search_path = next.map(SearchPath::Directory);

            let Some(provenance) = provenance else {
                // If there is no manifest for the current search path, continue searching.
                continue;
            };

            // Read the contents of the manifest file.
            let contents = provenance.read()?.map(Arc::<str>::from);

            // Cheap check to see if the manifest contains a pixi section and if so has the
            // required sections.
            if let ManifestSource::PyProjectToml(source) = &contents {
                if (source.contains("[tool.pixi")
                    || matches!(search_path.clone(), SearchPath::Explicit(_)))
                    && !Self::REQUIRED_SECTIONS.iter().any(|section| {
                        source.contains(&format!("[tool.pixi.{section}]"))
                            || source.contains(&format!("{section}."))
                    })
                {
                    return Err(WorkspaceDiscoveryError::Toml(Box::new(WithSourceCode {
                        error: TomlError::NoPixiTable(
                            ManifestKind::Pyproject,
                            Some(format!(
                                "Any of the following sections is required:\n{}",
                                Self::REQUIRED_SECTIONS
                                    .map(|s| format!("* tool.pixi.{s}"))
                                    .join("\n")
                            )),
                        ),
                        source: contents.into_named(provenance.absolute_path().to_string_lossy()),
                    })));
                }
            } else if let ManifestSource::PixiToml(source) = &contents {
                // check if at least one of the required sections is present
                if !Self::REQUIRED_SECTIONS.iter().any(|section| {
                    source
                        .lines()
                        .any(|line| line.trim_start().starts_with(&format!("[{section}")))
                }) {
                    return Err(WorkspaceDiscoveryError::Toml(Box::new(WithSourceCode {
                        error: TomlError::NoPixiTable(
                            ManifestKind::Pixi,
                            Some(format!(
                                "Any of the following sections is required:\n{}",
                                Self::REQUIRED_SECTIONS.map(|s| format!("* {s}")).join("\n")
                            )),
                        ),
                        source: contents.into_named(provenance.absolute_path().to_string_lossy()),
                    })));
                }
            }

            let source = contents.into_named(provenance.absolute_path().to_string_lossy());

            // Parse the TOML from the manifest
            let mut toml = match toml_span::parse(source.inner()) {
                Ok(toml) => toml,
                Err(e) => {
                    return Err(Box::new(WithSourceCode {
                        error: TomlError::from(e),
                        source,
                    })
                    .into());
                }
            };

            // Before full deserialization, check requires-pixi so that version
            // mismatches are reported instead of confusing parse errors from
            // fields that only exist in newer manifest formats.
            if !self.ignore_pixi_version_check {
                match check_requires_pixi_early(&toml, provenance.kind) {
                    RequiresPixiCheck::Satisfied => {}
                    RequiresPixiCheck::Mismatch {
                        requires_pixi,
                        span,
                    } => {
                        return Err(Box::new(PixiVersionMismatchError {
                            requires_pixi,
                            source_code: source,
                            span,
                        })
                        .into());
                    }
                    RequiresPixiCheck::Invalid { span, parse_error } => {
                        return Err(Box::new(InvalidRequiresPixiError {
                            source_code: source,
                            span,
                            parse_error,
                        })
                        .into());
                    }
                }
            }

            // Parse the workspace manifest.
            let manifest_dir = provenance.path.parent().expect("a file must have a parent");
            let parsed_manifest = match provenance.kind {
                ManifestKind::Pixi | ManifestKind::MojoProject => {
                    if closest_package_manifest.is_some() && toml.pointer("/workspace").is_none() {
                        // The manifest does not contain a workspace section, and we don't care
                        // about the package section.
                        continue;
                    }

                    // Parse as a pixi.toml manifest
                    let manifest = match TomlManifest::deserialize(&mut toml) {
                        Ok(manifest) => manifest,
                        Err(err) => {
                            return Err(Box::new(WithSourceCode {
                                error: TomlError::from(err),
                                source,
                            })
                            .into());
                        }
                    };

                    if manifest.has_workspace() {
                        // Parse the manifest as a workspace manifest if it contains a workspace
                        manifest.into_workspace_manifest(
                            ExternalWorkspaceProperties::default(),
                            PackageDefaults::default(),
                            manifest_dir,
                        )
                    } else {
                        if self.discover_package {
                            // Otherwise store the manifest for later to parse as the closest
                            // package manifest.
                            closest_package_manifest = closest_package_manifest.or(Some((
                                EitherManifest::Pixi(manifest),
                                source,
                                provenance,
                            )));
                        }
                        continue;
                    }
                }
                ManifestKind::Pyproject => {
                    if closest_package_manifest.is_some() && toml.pointer("/tool/pixi").is_none() {
                        // The manifest does not contain a pixi section, and we don't care
                        // about the package section.
                        continue;
                    }

                    // Parse as a pyproject.toml manifest
                    let manifest = match PyProjectManifest::deserialize(&mut toml) {
                        Ok(manifest) => manifest,
                        Err(err) => {
                            return Err(Box::new(WithSourceCode {
                                error: TomlError::from(err),
                                source,
                            })
                            .into());
                        }
                    };

                    if manifest.has_pixi_workspace() {
                        // Parse the manifest as a workspace manifest if it
                        // contains a workspace
                        manifest.into_workspace_manifest(manifest_dir)
                    } else {
                        if self.discover_package {
                            // Otherwise store the manifest for later to parse as the closest
                            // package manifest.
                            closest_package_manifest = closest_package_manifest.or(Some((
                                EitherManifest::Pyproject(manifest),
                                source,
                                provenance,
                            )));
                        }
                        continue;
                    }
                }
                ManifestKind::Pep723 | ManifestKind::CondaScript => {
                    unreachable!("workspace discovery does not infer arbitrary scripts")
                }
            };

            let (workspace_manifest, package_manifest, workspace_warnings) = match parsed_manifest {
                Ok(parsed_manifest) => parsed_manifest,
                Err(error) => return Err(Box::new(WithSourceCode { error, source }).into()),
            };

            // Add the errors from the workspace manifest to the list of warnings.
            warnings.extend(
                workspace_warnings
                    .into_iter()
                    .map(|warning| WithSourceCode {
                        error: warning,
                        source: source.clone(),
                    }),
            );
            // Incorporate the workspace information into the package manifest.
            let closest_package_manifest = match closest_package_manifest {
                None => {
                    // If no package manifest is found on the way to the workspace manifest, we can
                    // use the package defined in the same manifest as the workspace itself.
                    package_manifest.map(|package_manifest| {
                        WithProvenance::new(package_manifest, provenance.clone())
                    })
                }
                Some((package_manifest, source, provenance)) => {
                    // Convert a found manifest into a package manifest using the workspace
                    // manifest.
                    let manifest_dir = provenance.path.parent().expect("a file must have a parent");
                    let package_manifest = match package_manifest {
                        EitherManifest::Pixi(manifest) => manifest.into_package_manifest(
                            workspace_manifest.workspace_package_properties(),
                            PackageDefaults::default(),
                            &workspace_manifest,
                            manifest_dir,
                        ),
                        EitherManifest::Pyproject(manifest) => {
                            manifest.into_package_manifest(&workspace_manifest, manifest_dir)
                        }
                    };

                    match package_manifest {
                        Ok((package_manifest, package_warnings)) => {
                            warnings.extend(package_warnings.into_iter().map(|warning| {
                                WithSourceCode {
                                    error: warning,
                                    source: source.clone(),
                                }
                            }));
                            Some(WithProvenance::new(package_manifest, provenance))
                        }
                        Err(error) => {
                            return Err(Box::new(WithSourceCode { error, source }).into());
                        }
                    }
                }
            };

            return Ok(Some(
                WithWarnings::from(Manifests {
                    workspace: WithProvenance::new(workspace_manifest, provenance),
                    package: closest_package_manifest,
                })
                .with_warnings(warnings),
            ));
        }

        Ok(None)
    }

    /// Discover the workspace manifest in a directory.
    fn provenance_from_dir(dir: &Path) -> Option<ManifestProvenance> {
        let pixi_toml_path = dir.join(consts::WORKSPACE_MANIFEST);
        let pyproject_toml_path = dir.join(consts::PYPROJECT_MANIFEST);
        let mojoproject_toml_path = dir.join(consts::MOJOPROJECT_MANIFEST);
        if pixi_toml_path.is_file() {
            Some(ManifestProvenance::new(pixi_toml_path, ManifestKind::Pixi))
        } else if pyproject_toml_path.is_file() {
            Some(ManifestProvenance::new(
                pyproject_toml_path,
                ManifestKind::Pyproject,
            ))
        } else if mojoproject_toml_path.is_file() {
            Some(ManifestProvenance::new(
                mojoproject_toml_path,
                ManifestKind::Pixi,
            ))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod test {
    use std::{fmt::Write, path::Path};

    use pixi_test_utils::format_diagnostic;
    use rstest::*;

    use super::*;

    #[rstest]
    #[case::release("0.87.0", ">=0.87.0", true)]
    #[case::release_too_old("0.87.0", ">=999", false)]
    #[case::nightly_newer_than_base("0.87.0-17-gffc846d5", ">0.87.0", true)]
    #[case::nightly_too_old("0.87.0-17-gffc846d5", ">=999", false)]
    fn test_pixi_version_matches_requires_pixi(
        #[case] pixi_version: &str,
        #[case] requires_pixi: &str,
        #[case] matches: bool,
    ) {
        let spec = VersionSpec::from_str(requires_pixi, ParseStrictness::Strict).unwrap();
        assert_eq!(
            spec.matches(&parse_pixi_version(pixi_version).unwrap()),
            matches
        );
    }

    #[rstest]
    #[case::root("")]
    #[case::empty("empty")]
    #[case::package_a("package_a")]
    #[case::package_b("package_a/package_b")]
    #[case::nested_workspace("nested-workspace")]
    #[case::nested_pyproject_workspace("nested-pyproject-workspace")]
    #[case::nested_pixi_project_in_nested_pyproject_workspace(
        "nested-pyproject-workspace/nested-pixi-project"
    )]
    #[case::nested_pyproject_in_nested_pyproject_workspace(
        "nested-pyproject-workspace/nested-pyproject"
    )]
    #[case::nested_non_pixi_pyproject_in_nested_pyproject_workspace(
        "nested-pyproject-workspace/nested-non-pixi-pyproject"
    )]
    #[case::non_pixi_build("non-pixi-build")]
    #[case::non_pixi_build_project("non-pixi-build/project")]
    #[case::tier_resolution_mixed("3tier-resolution-mixed")]
    #[case::tier_resolution_mixed_package("3tier-resolution-mixed/package-with-pyproject")]
    #[case::tier_resolution_pyproject("3tier-resolution-pyproject")]
    #[case::tier_resolution_separate("3tier-resolution-separate")]
    #[case::tier_resolution_separate_package("3tier-resolution-separate/package-dir")]
    #[case::tier_resolution_error("3tier-resolution-error")]
    #[case::invalid_inherit("invalid_inherit")]
    #[case::inherit_readme("inherit_readme/nested")]
    #[case::requires_newer_pixi("requires-newer-pixi")]
    #[case::requires_newer_pixi_malformed("requires-newer-pixi-malformed")]
    #[case::requires_newer_pixi_pyproject("requires-newer-pixi-pyproject")]
    #[case::requires_newer_pixi_malformed_pyproject("requires-newer-pixi-malformed-pyproject")]
    fn test_workspace_discoverer(#[case] subdir: &str) {
        let test_data_root = dunce::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/workspace-discovery"),
        )
        .unwrap();

        let snapshot =
            match WorkspaceDiscoverer::new(DiscoveryStart::SearchRoot(test_data_root.join(subdir)))
                .with_closest_package(true)
                .discover()
            {
                Ok(None) => "Not found!".to_owned(),
                Ok(Some(WithWarnings {
                    value: discovered, ..
                })) => {
                    let rel_path =
                        pathdiff::diff_paths(&discovered.workspace.provenance.path, test_data_root)
                            .unwrap_or(discovered.workspace.provenance.path);
                    let mut snapshot = String::new();
                    writeln!(
                        &mut snapshot,
                        "Discovered workspace at: {}\n- Name: {}",
                        rel_path.display().to_string().replace("\\", "/"),
                        discovered
                            .workspace
                            .value
                            .workspace
                            .name
                            .as_deref()
                            .unwrap_or("??")
                    )
                    .unwrap();

                    if let Some(package) = &discovered.package {
                        writeln!(
                            &mut snapshot,
                            "Package: {} @ {}",
                            package.clone().value.package.name.unwrap_or("None".into()),
                            package
                                .value
                                .package
                                .version
                                .as_ref()
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "None".to_string()),
                        )
                        .unwrap();
                    }

                    snapshot
                }
                Err(e) => format_diagnostic(&e),
            };

        insta::with_settings!({
            snapshot_suffix => subdir.replace("/", "_"),
        }, {
            insta::assert_snapshot!(snapshot);
        });
    }

    #[rstest]
    #[case::root("")]
    #[case::pixi("pixi.toml")]
    #[case::empty("empty")]
    #[case::package_specific("package_a/pixi.toml")]
    #[case::missing_table_pixi_manifest("missing-tables/pixi.toml")]
    #[case::missing_table_pyproject_manifest("missing-tables-pyproject/pyproject.toml")]
    #[case::split_package("split_package/good/package")]
    #[case::implicit_tables_pyproject("implicit-tables-pyproject/pyproject.toml")]
    fn test_explicit_workspace_discoverer(#[case] subdir: &str) {
        let test_data_root = dunce::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/workspace-discovery"),
        )
        .unwrap();

        let snapshot = match WorkspaceDiscoverer::new(DiscoveryStart::ExplicitManifest(
            test_data_root.join(subdir),
        ))
        .with_closest_package(true)
        .discover()
        {
            Ok(None) => "Not found!".to_owned(),
            Ok(Some(WithWarnings {
                value: discovered, ..
            })) => {
                let rel_path =
                    pathdiff::diff_paths(&discovered.workspace.provenance.path, test_data_root)
                        .unwrap_or(discovered.workspace.provenance.path);

                let mut snapshot = String::new();
                writeln!(
                    &mut snapshot,
                    "Discovered workspace at: {}\n- Name: {}",
                    rel_path.display().to_string().replace("\\", "/"),
                    discovered
                        .workspace
                        .value
                        .workspace
                        .name
                        .as_deref()
                        .unwrap_or("??")
                )
                .unwrap();

                if let Some(package) = &discovered.package {
                    writeln!(
                        &mut snapshot,
                        "Package: {} @ {}",
                        package.clone().value.package.name.unwrap_or("None".into()),
                        package
                            .value
                            .package
                            .version
                            .as_ref()
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "None".to_string()),
                    )
                    .unwrap();
                }

                snapshot
            }
            Err(e) => format_diagnostic(&e),
        };

        insta::with_settings!({
            snapshot_suffix => subdir.replace("/", "_"),
        }, {
            insta::assert_snapshot!(snapshot);
        });
    }

    #[test]
    fn test_non_existing_discovery() {
        // Split from the previous rstests, to avoid insta snapshot path conflicts in
        // the error.
        let test_data_root = dunce::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/workspace-discovery"),
        )
        .unwrap();

        let err = WorkspaceDiscoverer::new(DiscoveryStart::SearchRoot(
            test_data_root.join("non-existing"),
        ))
        .with_closest_package(true)
        .discover()
        .expect_err("Expected an error");

        assert!(matches!(err, WorkspaceDiscoveryError::Canonicalize(_, _)));
    }

    #[test]
    fn test_missing_tables_pyproject_discovery() {
        let test_data_root = dunce::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/workspace-discovery"),
        )
        .unwrap();

        let err = WorkspaceDiscoverer::new(DiscoveryStart::SearchRoot(
            test_data_root.join("missing-tables-pyproject"),
        ))
        .discover()
        .expect_err("Expected an error");

        assert!(matches!(err, WorkspaceDiscoveryError::Toml(_)));
        assert!(
            err.to_string()
                .contains("Missing table in manifest pyproject.toml")
        )
    }

    /// Smoke-test the `polyglot-particles` example: workspace deps must
    /// resolve into the host/build/run/backend tables across separate
    /// member manifests, with the relative `particle_core` path re-anchored
    /// from the workspace root (`polyglot-particles/particle_core`) to each
    /// consuming member's directory (`../particle_core`).
    #[test]
    fn test_polyglot_particles_example_inheritance() {
        let example_root = dunce::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../examples/pixi-build/polyglot-particles"),
        )
        .unwrap();

        for member in [
            "particle_core",
            "particle_cpp",
            "particle_cpp_py",
            "particle_view",
        ] {
            let discovered =
                WorkspaceDiscoverer::new(DiscoveryStart::SearchRoot(example_root.join(member)))
                    .with_closest_package(true)
                    .discover()
                    .unwrap_or_else(|e| panic!("discover {member}: {e:#}"))
                    .expect("workspace");

            let pkg = discovered
                .value
                .package
                .as_ref()
                .unwrap_or_else(|| panic!("{member} has no package"));

            // Backend version came from the workspace pool.
            let backend = &pkg.value.build.backend;
            assert_eq!(backend.name.as_source(), "pixi-build-cmake");
            assert_eq!(
                backend.spec.as_version_spec().unwrap().to_string(),
                "*",
                "{member} backend version",
            );
        }
    }
}
