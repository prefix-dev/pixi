//! A workspace environment as the manifest declares it.

use std::{
    fmt,
    hash::{Hash, Hasher},
    path::Path,
};

use indexmap::IndexMap;
use itertools::Either;
use pixi_manifest::{
    Environment, EnvironmentName, Feature, HasFeaturesIter, HasWorkspaceManifest, PixiPlatform,
    Task, TaskName, WithProvenance, WorkspaceManifest,
};

/// One environment of a workspace, read from its manifest alone.
///
/// This is everything task resolution needs to know about an environment:
/// its name, the features that make it up, and through them its tasks and
/// declared platforms (the latter via [`pixi_manifest::FeaturesExt`]). It
/// never looks at the machine it runs on: which platform the environment
/// resolves to here is a [`crate::PlatformResolver`]'s answer, not this
/// type's.
///
/// Two values are equal when they name the same environment of the same
/// manifest.
#[derive(Clone, Copy)]
pub struct ManifestEnvironment<'p> {
    manifest: &'p WithProvenance<WorkspaceManifest>,
    environment: &'p Environment,
}

impl<'p> ManifestEnvironment<'p> {
    /// Every environment of the workspace, in manifest order.
    pub fn all(manifest: &'p WithProvenance<WorkspaceManifest>) -> Vec<Self> {
        manifest
            .value
            .environments
            .iter()
            .map(|environment| Self {
                manifest,
                environment,
            })
            .collect()
    }

    /// The environment a task without an explicit environment runs in: the
    /// one named `default` when the manifest defines it, otherwise the
    /// implicit one made of the default feature alone.
    pub fn default_of(manifest: &'p WithProvenance<WorkspaceManifest>) -> Self {
        Self {
            manifest,
            environment: manifest.value.default_environment(),
        }
    }

    /// The environment of the given name, or `None` when the manifest has no
    /// such environment.
    pub fn named(
        manifest: &'p WithProvenance<WorkspaceManifest>,
        name: &EnvironmentName,
    ) -> Option<Self> {
        manifest.value.environment(name).map(|environment| Self {
            manifest,
            environment,
        })
    }

    /// The environment's name.
    pub fn name(&self) -> &'p EnvironmentName {
        &self.environment.name
    }

    /// Whether this is the environment [`Self::default_of`] returns.
    pub fn is_default(&self) -> bool {
        self.environment.name == EnvironmentName::Default
    }

    /// The path of the manifest that declares the environment.
    pub fn manifest_path(&self) -> &'p Path {
        &self.manifest.provenance.path
    }

    /// The tasks this environment defines for `platform`, keyed by name.
    ///
    /// Tasks come from the environment's features, a more specific target
    /// overriding a less specific one. With `None` only the
    /// platform-independent targets count. The platform is taken as given:
    /// whether the environment can run on it is the resolver's decision.
    pub fn tasks(&self, platform: Option<&PixiPlatform>) -> IndexMap<&'p TaskName, &'p Task> {
        self.features()
            .flat_map(|feature| feature.targets.resolve(platform))
            .rev() // Reverse to get the most specific targets last.
            .flat_map(|target| target.tasks.iter())
            .collect()
    }

    /// The task of the given name for `platform`, as [`Self::tasks`] defines
    /// it.
    pub fn task(&self, name: &TaskName, platform: Option<&PixiPlatform>) -> Option<&'p Task> {
        self.tasks(platform).get(name).copied()
    }
}

impl<'p> HasWorkspaceManifest<'p> for ManifestEnvironment<'p> {
    fn workspace_manifest(&self) -> &'p WorkspaceManifest {
        &self.manifest.value
    }
}

impl<'p> HasFeaturesIter<'p> for ManifestEnvironment<'p> {
    /// The environment's own features in declaration order, then the default
    /// feature unless the environment opts out of it.
    fn features(&self) -> impl DoubleEndedIterator<Item = &'p Feature> + 'p {
        let manifest = &self.manifest.value;
        let own = self.environment.features.iter().map(|name| {
            manifest
                .feature(name)
                .expect("feature usage should have been validated upfront")
        });
        if self.environment.no_default_feature {
            Either::Right(own)
        } else {
            Either::Left(own.chain([manifest.default_feature()]))
        }
    }
}

impl PartialEq for ManifestEnvironment<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.manifest, other.manifest)
            && self.environment.name == other.environment.name
    }
}

impl Eq for ManifestEnvironment<'_> {}

impl Hash for ManifestEnvironment<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.environment.name.hash(state);
    }
}

impl fmt::Debug for ManifestEnvironment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManifestEnvironment")
            .field("name", self.name())
            .finish()
    }
}
