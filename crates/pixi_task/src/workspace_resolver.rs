//! The platform resolver `pixi run` uses: the machine it runs on decides.

use std::collections::HashMap;

use pixi_core::{
    Workspace,
    lock_file::UpdatePrefixError,
    workspace::{
        Environment,
        platform_selection::{PlatformResolutionError, ResolvedPlatform},
        virtual_packages::{EnvironmentRunnability, classify_resolved_platform_runnability},
    },
};
use pixi_manifest::{EnvironmentName, PixiPlatform};
use pixi_task_resolve::{ManifestEnvironment, PlatformResolver, Unresolved};

/// Resolves each environment's platform for the machine `pixi run` runs on.
///
/// The selection itself is the caller's function, typically
/// `LockFileDerivedData::resolve_platform`, which weighs an explicit
/// `--platform`, an installed prefix, the host's virtual packages and the
/// lock file. This type adapts its answer to task resolution:
///
/// - an environment whose platform is unsupported here, or whose system
///   requirements this machine does not meet, is
///   [`Unresolved::NotRunnableHere`], so a task search moves on to other
///   environments; every other failure ends the search;
/// - an environment only makes a task ambiguous when it was selected
///   explicitly or for this host, or when its installed prefix runs here by
///   design or installs nothing. An environment that only happens to resolve
///   (a lock-file fallback, an installed prefix that needs emulation) does
///   not turn every task it shares with the default environment into a
///   question.
///
/// It keeps every [`ResolvedPlatform`] it produced, which the caller reads
/// back with [`Self::into_platforms`] to install and activate exactly the
/// platform the tasks were resolved for.
pub struct WorkspacePlatformResolver<'p, F> {
    workspace: &'p Workspace,
    select: F,
    resolved: HashMap<EnvironmentName, ResolvedPlatform<'p>>,
    installed_ambiguity: HashMap<EnvironmentName, bool>,
}

impl<'p, F> WorkspacePlatformResolver<'p, F>
where
    F: AsyncFn(&Environment<'p>) -> Result<ResolvedPlatform<'p>, UpdatePrefixError>,
{
    /// A resolver for `workspace`'s environments that selects each one's
    /// platform with `select`.
    pub fn new(workspace: &'p Workspace, select: F) -> Self {
        Self {
            workspace,
            select,
            resolved: HashMap::new(),
            installed_ambiguity: HashMap::new(),
        }
    }

    /// The platform selected for every environment that resolved.
    pub fn into_platforms(self) -> HashMap<EnvironmentName, ResolvedPlatform<'p>> {
        self.resolved
    }

    /// `workspace`'s view of an environment of its own manifest.
    fn environment(&self, environment: &ManifestEnvironment<'p>) -> Environment<'p> {
        self.workspace
            .environment(environment.name())
            .expect("task resolution only names environments of the workspace's manifest")
    }
}

impl<'p, F> PlatformResolver<'p> for WorkspacePlatformResolver<'p, F>
where
    F: AsyncFn(&Environment<'p>) -> Result<ResolvedPlatform<'p>, UpdatePrefixError>,
{
    type Error = UpdatePrefixError;

    async fn resolve(
        &mut self,
        environment: &ManifestEnvironment<'p>,
    ) -> Result<PixiPlatform, Unresolved<UpdatePrefixError>> {
        let workspace_environment = self.environment(environment);
        match (self.select)(&workspace_environment).await {
            Ok(selected) => {
                let platform = selected.platform().clone();
                self.resolved.insert(environment.name().clone(), selected);
                Ok(platform)
            }
            Err(
                error @ UpdatePrefixError::PlatformResolution(
                    PlatformResolutionError::UnsupportedPlatform(_)
                    | PlatformResolutionError::RequirementsUnmet(_),
                ),
            ) => Err(Unresolved::NotRunnableHere(error)),
            Err(error) => Err(Unresolved::Failed(error)),
        }
    }

    fn can_disambiguate(&mut self, environment: &ManifestEnvironment<'p>) -> bool {
        let selection = self.resolved.get(environment.name());
        match selection {
            Some(
                ResolvedPlatform::Explicit(_)
                | ResolvedPlatform::HostMatch(_)
                | ResolvedPlatform::HostBaseline(_),
            ) => true,
            Some(ResolvedPlatform::Installed(_)) => {
                if let Some(&ambiguity) = self.installed_ambiguity.get(environment.name()) {
                    return ambiguity;
                }
                let ambiguity = matches!(
                    classify_resolved_platform_runnability(
                        &self.environment(environment),
                        selection
                    ),
                    EnvironmentRunnability::ByDesign | EnvironmentRunnability::NoDependencies
                );
                self.installed_ambiguity
                    .insert(environment.name().clone(), ambiguity);
                ambiguity
            }
            _ => false,
        }
    }
}
