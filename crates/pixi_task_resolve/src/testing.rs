//! Manifests and platform resolvers for this crate's tests.

use std::path::PathBuf;

use miette::Diagnostic;
use pixi_manifest::{
    AssociateProvenance, FeaturesExt, HasWorkspaceManifest, ManifestProvenance, Manifests,
    PixiPlatform, WithProvenance, WorkspaceManifest,
};
use rattler_conda_types::Subdir;
use thiserror::Error;

use crate::{ManifestEnvironment, PlatformResolver, SearchEnvironments, Unresolved};

/// Parses a `pixi.toml` from `source`, panicking when it is invalid.
pub(crate) fn manifest(source: &str) -> WithProvenance<WorkspaceManifest> {
    let provenance = ManifestProvenance::from_path(PathBuf::from("pixi.toml"))
        .expect("pixi.toml is a manifest file name");
    Manifests::from_workspace_source(source.with_provenance(provenance))
        .expect("test manifest should parse")
        .value
        .workspace
}

/// The error of a [`FnResolver`].
#[derive(Debug, Error, Diagnostic)]
#[error("{0}")]
pub(crate) struct TestError(pub(crate) String);

/// A [`PlatformResolver`] that answers with a function.
pub(crate) struct FnResolver<F>(pub(crate) F);

impl<'p, F> PlatformResolver<'p> for FnResolver<F>
where
    F: FnMut(&ManifestEnvironment<'p>) -> Result<PixiPlatform, Unresolved<TestError>>,
{
    type Error = TestError;

    async fn resolve(
        &mut self,
        environment: &ManifestEnvironment<'p>,
    ) -> Result<PixiPlatform, Unresolved<TestError>> {
        (self.0)(environment)
    }
}

/// A [`PlatformResolver`] that resolves every environment for a fixed
/// platform when given, otherwise for the first workspace platform the
/// environment declares, or the platform of the machine running the tests
/// when it declares none.
pub(crate) struct DeclaredPlatform<'p>(Option<&'p PixiPlatform>);

impl<'p> PlatformResolver<'p> for DeclaredPlatform<'p> {
    type Error = TestError;

    async fn resolve(
        &mut self,
        environment: &ManifestEnvironment<'p>,
    ) -> Result<PixiPlatform, Unresolved<TestError>> {
        let platforms = environment.platforms();
        let declared = environment
            .workspace_manifest()
            .workspace
            .platforms
            .iter()
            .find(|platform| platforms.contains(platform.name()));
        Ok(self.0.or(declared).cloned().unwrap_or_else(|| {
            PixiPlatform::from_subdir(Subdir::current().unwrap_or(Subdir::NoArch))
        }))
    }
}

/// A search confined to `environment` when given, resolving platforms with
/// [`DeclaredPlatform`] and pinned to `platform` when given.
pub(crate) fn search_for_test<'p>(
    manifest: &'p WithProvenance<WorkspaceManifest>,
    environment: Option<ManifestEnvironment<'p>>,
    platform: Option<&'p PixiPlatform>,
) -> SearchEnvironments<'p, DeclaredPlatform<'p>> {
    SearchEnvironments::new(
        manifest,
        environment,
        platform.map(|platform| platform.name().clone()),
        DeclaredPlatform(platform),
    )
}
