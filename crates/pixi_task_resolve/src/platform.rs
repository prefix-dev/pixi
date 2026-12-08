//! Which platform an environment's tasks are resolved for: the caller's
//! decision.

use std::future::Future;

use pixi_manifest::PixiPlatform;

use crate::ManifestEnvironment;

/// Decides which platform each environment's tasks are resolved for.
///
/// A task's definition can depend on the platform (`[target.<platform>.tasks]`),
/// and whether an environment can run at all depends on where it runs. Task
/// resolution reads only the manifest, so it asks the caller for both: `pixi
/// run` answers from the machine it runs on (an installed prefix, the host's
/// virtual packages, the lock file), and a caller resolving tasks for another
/// machine answers with that machine's platform.
///
/// [`crate::SearchEnvironments`] asks at most once per environment and keeps
/// the answer, so an implementation may do expensive work here.
pub trait PlatformResolver<'p> {
    /// Why an environment has no platform.
    type Error;

    /// The platform `environment`'s tasks are resolved for.
    ///
    /// # Errors
    /// [`Unresolved::NotRunnableHere`] when the environment cannot run where
    /// the tasks will run, which lets a task search pass over it;
    /// [`Unresolved::Failed`] for any other failure, which ends the search.
    fn resolve(
        &mut self,
        environment: &ManifestEnvironment<'p>,
    ) -> impl Future<Output = Result<PixiPlatform, Unresolved<Self::Error>>>;

    /// Whether `environment`, which [`Self::resolve`] already resolved, can
    /// make a task ambiguous: whether a task that it also defines should make
    /// the search ask the user to choose rather than quietly keep the default
    /// environment's task.
    ///
    /// The default answers `true`. `pixi run` answers `false` for an
    /// environment that only happens to run here, so that it does not turn
    /// every task into a question.
    fn can_disambiguate(&mut self, environment: &ManifestEnvironment<'p>) -> bool {
        let _ = environment;
        true
    }
}

/// Why a [`PlatformResolver`] gave an environment no platform.
#[derive(Debug)]
pub enum Unresolved<E> {
    /// The environment cannot run where the tasks will run. A search for a
    /// task in any environment skips it; one confined to it reports `E`.
    NotRunnableHere(E),
    /// Resolving failed for another reason, reported as `E`.
    Failed(E),
}

impl<E> Unresolved<E> {
    /// The reason, whichever kind of failure this is.
    pub fn into_inner(self) -> E {
        match self {
            Self::NotRunnableHere(error) | Self::Failed(error) => error,
        }
    }
}
