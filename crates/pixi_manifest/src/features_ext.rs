use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use miette::Diagnostic;
use pixi_spec::ResolvedExcludeNewer;
use pixi_spec_containers::DependencyMap;
use rattler_conda_types::{
    ChannelConfig, ChannelOrMultiChannel, ChannelUrl, MultiChannelError, NamedChannelOrUrl, Subdir,
};

use crate::{
    CondaConstraints, CondaDependencies, Feature, PixiPlatform, PixiPlatformName,
    PrioritizedChannel, PyPiConstraints, PyPiDependencies, SpecType,
    dependencies::CondaDevDependencies,
    exclude_newer::{ExcludeNewerError, resolve_exclude_newer, resolve_pypi_exclude_newer},
    has_features_iter::HasFeaturesIter,
    has_manifest_ref::HasWorkspaceManifest,
    platform_composition::{combined_platform_name, feature_supports_subdir},
    pypi::{ResolvedPypiExcludeNewer, pypi_options::PypiOptions},
    workspace::{ChannelPriority, SolveStrategy},
};

/// ChannelPriorityCombination error, thrown when multiple channel priorities
/// are set
#[derive(Debug, thiserror::Error, Diagnostic)]
#[error("Multiple channel priorities are not allowed in a single environment")]
pub struct ChannelPriorityCombinationError;

/// A trait that implement various methods for collections that combine
/// attributes of Features It is implemented by Environment, GroupedEnvironment
/// and SolveGroup. Remove some of the boilerplate of combining features and its
/// derived data from multiple sources.
///
/// The name of the lifetime parameter is named `'source` that the borrow comes
/// from the source of the data for most implementations this will be the pixi
/// project.
///
/// There is blanket implementation available for all types that implement
/// [`HasWorkspaceManifest`] and [`HasFeaturesIter`]
pub trait FeaturesExt<'source>: HasWorkspaceManifest<'source> + HasFeaturesIter<'source> {
    /// Returns the channels associated with this collection, preserving the
    /// effective metadata for the first winning entry of every unique channel.
    fn prioritized_channels(
        &self,
    ) -> IndexMap<&'source NamedChannelOrUrl, &'source PrioritizedChannel> {
        let channels = self.features().flat_map(|feature| match &feature.channels {
            Some(channels) => channels,
            None => &self.workspace_manifest().workspace.channels,
        });

        let mut prioritized = IndexMap::new();
        for channel in channels.into_iter().sorted_by(|a, b| {
            let a = a.priority.unwrap_or(0);
            let b = b.priority.unwrap_or(0);
            b.cmp(&a)
        }) {
            prioritized.entry(&channel.channel).or_insert(channel);
        }

        prioritized
    }

    /// Returns the channels associated with this collection.
    ///
    /// Users can specify custom channels on a per-feature basis. This method
    /// collects and deduplicates all the channels from all the features in
    /// the order they are defined in the manifest.
    ///
    /// If a feature does not specify any channel the default channels from the
    /// project metadata are used instead.
    fn channels(&self) -> IndexSet<&'source NamedChannelOrUrl> {
        self.prioritized_channels().into_keys().collect()
    }

    /// Returns the channels associated with this collection, resolved
    /// against the multichannels of the workspace: a channel name that
    /// refers to one of them resolves to that multichannel.
    fn resolved_channels(
        &self,
        channel_config: &ChannelConfig,
    ) -> Result<Vec<ChannelOrMultiChannel>, MultiChannelError> {
        let multichannels = &self.workspace_manifest().workspace.multichannels;
        self.channels()
            .into_iter()
            .cloned()
            .map(|channel| channel.into_channel_or_multi_channel(multichannels, channel_config))
            .collect()
    }

    /// Returns the urls of the channels associated with this collection, in
    /// order of preference. A multichannel contributes the urls of its
    /// channels, see [`Self::resolved_channels`].
    fn channel_urls(
        &self,
        channel_config: &ChannelConfig,
    ) -> Result<Vec<ChannelUrl>, MultiChannelError> {
        Ok(self
            .resolved_channels(channel_config)?
            .iter()
            .flat_map(ChannelOrMultiChannel::channels)
            .map(|channel| channel.base_url.clone())
            .collect())
    }

    /// Returns the channel priority, error on multiple, different values, return None if
    /// no value is set.
    ///
    /// When using multiple channel priorities over different features we should
    /// error as the user should decide what they want.
    fn channel_priority(&self) -> Result<Option<ChannelPriority>, ChannelPriorityCombinationError> {
        let mut channel_priority = None;
        for feature in self.features() {
            if let Some(priority) = feature.channel_priority {
                // If we already have a priority and it's different, error
                if channel_priority.is_some() && channel_priority != Some(priority) {
                    return Err(ChannelPriorityCombinationError);
                }
                channel_priority = Some(priority);
            }
        }
        Ok(channel_priority)
    }

    /// Returns the effective exclude-newer solver configuration with absolute cutoffs.
    fn exclude_newer_config_resolved(
        &self,
        channel_config: &ChannelConfig,
    ) -> Result<Option<ResolvedExcludeNewer>, ExcludeNewerError> {
        let workspace = &self.workspace_manifest().workspace;
        resolve_exclude_newer(
            &workspace.exclude_newer,
            self.prioritized_channels().into_values(),
            channel_config,
            &workspace.exclude_newer_package_overrides,
            self.workspace_manifest().loaded_at,
        )
    }

    /// Returns the effective PyPI exclude-newer solver configuration with absolute cutoffs.
    fn pypi_exclude_newer_config_resolved(&self) -> ResolvedPypiExcludeNewer {
        let workspace = &self.workspace_manifest().workspace;
        resolve_pypi_exclude_newer(
            &workspace.pypi_exclude_newer,
            workspace.exclude_newer.cutoff,
            &workspace.pypi_exclude_newer_package_overrides,
            self.workspace_manifest().loaded_at,
        )
    }

    /// Returns the strategy for solving packages.
    ///
    /// The chosen strategy is the first explicitly declared one in a feature
    /// as they are provided by the [`HasFeaturesIter::features`] iterator.
    ///
    /// If no feature declares a strategy, the default value of [`SolveStrategy`] is used.
    fn solve_strategy(&self) -> SolveStrategy {
        self.features()
            .flat_map(|feature| feature.solve_strategy)
            .next()
            .unwrap_or_default()
    }

    /// Returns the platforms that this collection is compatible with.
    ///
    /// On the subdir-only `[system-requirements]` path each subdir every
    /// feature supports resolves to the platform composed from the union of the
    /// virtual packages its features' referenced platforms declare (registered
    /// up front during parsing).
    ///
    /// Otherwise a workspace platform is supported when every selected feature
    /// supports it by name or bare subdir. The bare-subdir shorthand only
    /// widens: on subdirs where a feature pins a platform by exact name, only
    /// the exactly pinned platforms remain, so a feature constrained to
    /// `linux-64` does not drag a declared `linux-64-cuda` variant into the
    /// environment (prefix-dev/pixi#6493) while a sibling feature pinning
    /// that variant by name still selects it.
    fn platforms(&self) -> HashSet<PixiPlatformName> {
        let workspace = &self.workspace_manifest().workspace;
        if workspace.use_platform_composition {
            let features: Vec<&Feature> = self.features().collect();
            let subdirs: IndexSet<Subdir> = workspace
                .platforms
                .iter()
                .map(PixiPlatform::subdir)
                .collect();
            return subdirs
                .into_iter()
                .filter(|subdir| {
                    features.iter().all(|feature| {
                        feature_supports_subdir(feature, *subdir, &workspace.platforms)
                    })
                })
                .filter_map(|subdir| {
                    let name = combined_platform_name(&features, subdir, &workspace.platforms);
                    workspace
                        .platforms
                        .iter()
                        .find(|platform| platform.name().as_str() == name)
                        .map(|platform| platform.name().clone())
                })
                .collect();
        }
        let exact_names: HashSet<&PixiPlatformName> = self
            .features()
            .filter_map(|feature| feature.platforms.as_ref())
            .flatten()
            .collect();
        let exact_subdirs: HashSet<Subdir> = workspace
            .platforms
            .iter()
            .filter(|platform| exact_names.contains(platform.name()))
            .map(PixiPlatform::subdir)
            .collect();
        workspace
            .platforms
            .iter()
            .filter(|platform| {
                self.features()
                    .all(|feature| feature.supports_platform(Some(platform)))
            })
            .filter(|platform| {
                exact_names.contains(platform.name()) || !exact_subdirs.contains(&platform.subdir())
            })
            .map(|platform| platform.name().clone())
            .collect()
    }

    /// Whether `feature` contributes to `platform` in this collection. On the
    /// composition path a feature matches by subdir (so it applies to the
    /// composed platform); otherwise it matches by name or bare subdir.
    fn feature_supports_platform(
        &self,
        feature: &Feature,
        platform: Option<&PixiPlatform>,
    ) -> bool {
        let Some(platform) = platform else {
            return true;
        };
        let workspace = &self.workspace_manifest().workspace;
        if workspace.use_platform_composition {
            crate::platform_composition::feature_supports_platform(
                feature,
                platform,
                &workspace.platforms,
            )
        } else {
            feature.supports_platform(Some(platform))
        }
    }

    /// Returns true if any of the features has any reference to a pypi
    /// dependency.
    fn has_pypi_dependencies(&self) -> bool {
        self.features().any(|f| f.has_pypi_dependencies())
    }

    /// Returns the PyPi dependencies to install for this collection.
    ///
    /// The dependencies of all features are combined. This means that if two
    /// features define a requirement for the same package that both
    /// requirements are returned. The different requirements per package
    /// are sorted in the same order as the features they came from.
    fn pypi_dependencies<'a>(&'a self, platform: Option<&'a PixiPlatform>) -> PyPiDependencies {
        let deps: Vec<_> = self
            .features()
            .filter(|f| self.feature_supports_platform(f, platform))
            .filter_map(|f| f.pypi_dependencies(platform))
            .collect();
        DependencyMap::merge_all(deps.iter().map(|d| d.as_ref()))
    }

    /// Returns the dependencies to install for this collection.
    ///
    /// The dependencies of all features are combined. This means that if two
    /// features define a requirement for the same package that both
    /// requirements are returned. The different requirements per package
    /// are sorted in the same order as the features they came from.
    ///
    /// If the `platform` is `None` no platform specific dependencies are taken
    /// into consideration.
    fn dependencies<'a>(
        &'a self,
        kind: SpecType,
        platform: Option<&'a PixiPlatform>,
    ) -> CondaDependencies {
        let deps: Vec<_> = self
            .features()
            .filter(|f| self.feature_supports_platform(f, platform))
            .filter_map(|f| f.dependencies(kind, platform))
            .collect();
        DependencyMap::merge_all(deps.iter().map(|d| d.as_ref()))
    }

    /// Returns the combined dependencies to install for this collection.
    ///
    /// The `build` dependencies overwrite the `host` dependencies which
    /// overwrite the `run` dependencies.
    ///
    /// The dependencies of all features are combined. This means that if two
    /// features define a requirement for the same package that both
    /// requirements are returned. The different requirements per package
    /// are sorted in the same order as the features they came from.
    ///
    /// If the `platform` is `None` no platform specific dependencies are taken
    /// into consideration.
    fn combined_dependencies<'a>(
        &'a self,
        platform: Option<&'a PixiPlatform>,
    ) -> CondaDependencies {
        let deps: Vec<_> = self
            .features()
            .filter(|f| self.feature_supports_platform(f, platform))
            .filter_map(|f| f.combined_dependencies(platform))
            .collect();
        DependencyMap::merge_all(deps.iter().map(|d| d.as_ref()))
    }

    /// Returns the combined dev dependencies to install for this collection.
    ///
    /// Dev dependencies from all features in the group are collected and
    /// merged. If multiple features define the same dev dependency, the
    /// last one wins (later features override earlier ones).
    fn combined_dev_dependencies<'a>(
        &'a self,
        platform: Option<&'a PixiPlatform>,
    ) -> CondaDevDependencies {
        let deps: Vec<_> = self
            .features()
            .filter(|f| self.feature_supports_platform(f, platform))
            .filter_map(|f| f.dev_dependencies(platform))
            .collect();

        DependencyMap::merge_all(deps.iter().map(|d| d.as_ref()))
    }

    /// Returns the combined version constraints for this collection.
    ///
    /// Constraints from all features are combined. If multiple features define
    /// a constraint for the same package, all constraints are retained and the
    /// solver must satisfy all of them simultaneously.
    ///
    /// If the `platform` is `None`, no platform specific constraints are taken
    /// into consideration.
    ///
    /// Constraints injected at runtime through
    /// [`crate::WorkspaceManifest::extra_constraints`] are always included.
    fn combined_constraints<'a>(&'a self, platform: Option<&'a PixiPlatform>) -> CondaConstraints {
        let constraints: Vec<_> = self
            .features()
            .filter(|f| self.feature_supports_platform(f, platform))
            .filter_map(|f| f.constraints(platform))
            .collect();
        DependencyMap::merge_all(
            constraints
                .iter()
                .map(|d| d.as_ref())
                .chain(std::iter::once(
                    &self.workspace_manifest().extra_constraints,
                )),
        )
    }

    /// Intersects constraints across features and includes runtime constraints
    /// even in environments without the default feature.
    fn combined_pypi_constraints<'a>(
        &'a self,
        platform: Option<&'a PixiPlatform>,
    ) -> PyPiConstraints {
        let constraints: Vec<_> = self
            .features()
            .filter(|f| self.feature_supports_platform(f, platform))
            .filter_map(|f| f.pypi_constraints(platform))
            .collect();
        DependencyMap::merge_all(
            constraints
                .iter()
                .map(|d| d.as_ref())
                .chain(std::iter::once(
                    &self.workspace_manifest().extra_pypi_constraints,
                )),
        )
    }

    /// Returns the pypi options for this collection.
    ///
    /// The workspace-level pypi-options act as a base that always applies,
    /// regardless of which features the environment includes (notably it still
    /// applies when `no-default-feature = true`). Feature-level pypi-options
    /// are unioned together and then overlaid on top of the workspace base:
    /// single-assignment fields set by a feature override the workspace value,
    /// while list-valued and union-like fields are merged.
    ///
    /// Multiple features may set the same single-assignment value (e.g. the
    /// same `index-url`); conflicting feature-level values for the same
    /// single-assignment field should have been rejected at parse time.
    fn pypi_options(&self) -> PypiOptions {
        // The workspace-level pypi-options form the base that always applies.
        let base = self
            .workspace_manifest()
            .workspace
            .pypi_options
            .clone()
            .unwrap_or_default();

        // Union the feature-level pypi-options together. Equal single-value
        // fields are permitted; conflicts are caught at parse time, so the
        // `expect` is safe here.
        let feature_opts = self
            .features()
            .filter_map(|feature| feature.pypi_options())
            .fold(PypiOptions::default(), |acc, opts| {
                acc.union(opts)
                    .expect("merging of pypi-options should already have been checked")
            });

        // Overlay features on top of the workspace base: features win on
        // single-assignment fields, lists and union-like fields are merged.
        // Conflicting cutoffs of an extra index are caught at parse time.
        base.overlay(&feature_opts)
            .expect("merging of pypi-options should already have been checked")
    }
}

impl<'source, FeatureCollection> FeaturesExt<'source> for FeatureCollection where
    FeatureCollection: HasWorkspaceManifest<'source> + HasFeaturesIter<'source>
{
}
