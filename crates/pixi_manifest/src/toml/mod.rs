mod build_backend;
mod build_target;
mod channel;
mod conda_pypi_map;
mod document;
mod environment;
mod exclude_newer;
mod feature;
mod lenient_version;
mod manifest;
mod package;
mod package_target;
pub(crate) mod platform;
mod preview;
mod pypi_options;
pub mod pyproject;
mod run_exports;
mod s3_options;
mod system_requirements;
mod target;
mod task;
mod workspace;

use std::{borrow::Cow, ops::Range};

fn legacy_audit_table(span: toml_span::Span, replacement: &str) -> toml_span::DeserError {
    toml_span::Error {
        kind: toml_span::ErrorKind::Custom(format!("the legacy [tool.pixi-audit] table is not supported; configure audit policy in [{replacement}]").into()),
        span,
        line_info: None,
    }.into()
}

pub use build_backend::{BackendSpec, TomlPackageBuild};
pub use channel::TomlPrioritizedChannel;
pub use document::TomlDocument;
pub use environment::{TomlEnvironment, TomlEnvironmentList};
pub use exclude_newer::{
    InvalidExemptionSpec, TomlExcludeNewer, TomlPypiExcludeNewer, validate_exemption_spec,
};
pub use feature::TomlFeature;
use itertools::Itertools;
pub use manifest::ExternalWorkspaceProperties;
pub use manifest::TomlManifest;
use miette::LabeledSpan;
pub use package::{PackageDefaults, PackageError, TomlPackage, WorkspacePackageProperties};
pub use platform::{InlineVirtualPackage, TomlPlatform, inline_virtual_package_specs};
pub use preview::{KnownOrUnknownPreviewFlag, TomlPreview};
pub use pyproject::PyProjectToml;
pub use run_exports::TomlRunExports;
pub use target::TomlTarget;
use toml_span::{DeserError, Span};
pub use workspace::TomlWorkspace;

use rattler_conda_types::Subdir;

use crate::PixiPlatform;
use crate::{FeatureName, TargetSelector, TomlError, error::GenericError, utils::PixiSpanned};

pub trait FromTomlStr {
    fn from_toml_str(source: &str) -> Result<Self, TomlError>
    where
        Self: Sized;
}

impl<T: for<'de> toml_span::Deserialize<'de>> FromTomlStr for T {
    fn from_toml_str(source: &str) -> Result<Self, TomlError> {
        toml_span::parse(source)
            .map_err(DeserError::from)
            .and_then(|mut v| toml_span::Deserialize::deserialize(&mut v))
            .map_err(TomlError::from)
    }
}

/// Rejects wildcard platform globs in package target selectors. Package
/// targets resolve by subdir through the build-types protocol, which has no
/// wildcard concept, so globs are only allowed on workspace and feature
/// targets.
pub(crate) fn reject_glob_in_package_target(
    selector: &PixiSpanned<TargetSelector>,
) -> Result<(), TomlError> {
    if !selector.value.is_glob() {
        return Ok(());
    }
    let mut error = GenericError::new(format!(
        "the wildcard target selector '{}' is not supported in package targets",
        selector.value
    ))
    .with_help("Use a concrete platform name, such as `linux-64`, instead of a wildcard.");
    if let Some(span) = &selector.span {
        error = error
            .with_opt_span(Some(span.clone()))
            .with_span_label("wildcard target selector specified here");
    }
    Err(error.into())
}

/// An enum that contains a span to a `platforms =` section. Either from a
/// feature or a workspace.
enum PlatformSpan {
    Feature(FeatureName, Span),
    Workspace(Span),
}

fn create_unsupported_selector_warning(
    platform_span: PlatformSpan,
    selector: &PixiSpanned<TargetSelector>,
    matching_platforms: &[&PixiPlatform],
) -> GenericError {
    let (feature_or_workspace, span) = match platform_span {
        PlatformSpan::Feature(name, span) => (Cow::Owned(name.user_facing().to_string()), span),
        PlatformSpan::Workspace(span) => (Cow::Borrowed("workspace"), span),
    };

    // Build the suggestion list:
    //   1. workspace platforms whose name resolves under the selector (these are already declared,
    //      so they are the cheapest fix), and
    //   2. for family selectors (`unix`, `linux`, `win`, `osx`) the conda subdirs the family
    //      covers, so the user also sees not-yet-defined options they could add.
    let mut suggestions: Vec<String> = matching_platforms
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    if matches!(
        &selector.value,
        TargetSelector::Linux | TargetSelector::Unix | TargetSelector::Win | TargetSelector::MacOs
    ) {
        for subdir in Subdir::all()
            .filter(|p| selector.value.matches(&PixiPlatform::from_subdir(*p)))
            .map(|p| p.to_string())
        {
            if !suggestions.contains(&subdir) {
                suggestions.push(subdir);
            }
        }
    }
    if suggestions.is_empty() && !selector.value.is_glob() {
        suggestions.push(selector.value.to_string());
    }

    // A glob can't be passed to `platform add`, so point at declaring a
    // platform whose name matches the pattern instead of suggesting the
    // pattern itself as a platform name.
    let help = if selector.value.is_glob() {
        format!(
            "Declare a platform whose name matches '{}', using `pixi workspace platform add <name>`",
            selector.value
        )
    } else {
        match suggestions.as_slice() {
            [single] => format!(
                "Add '{single}' to the supported platforms, using `pixi workspace platform add {single}`",
            ),
            many => format!(
                "Add one of {0} to the supported platforms, using `pixi workspace platform add {1}`",
                many.iter()
                    .format_with(", ", |p, f| f(&format_args!("'{p}'"))),
                many[0],
            ),
        }
    };

    GenericError::new(format!(
        "The target selector '{}' does not match any of the platforms supported by the {}",
        selector.value, feature_or_workspace,
    ))
    .with_opt_span(selector.span.clone())
    .with_span_label("target selector specified here")
    .with_label(LabeledSpan::new_with_span(
        Some(format!(
            "the platforms supported by the {feature_or_workspace} are defined here"
        )),
        Range::<usize>::from(span),
    ))
    .with_help(help)
}
