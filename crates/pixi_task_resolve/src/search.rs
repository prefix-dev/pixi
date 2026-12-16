//! Finding the environment a task runs in.

use std::{collections::HashMap, future::Future, sync::Arc};

use miette::Diagnostic;
use pixi_manifest::{
    EnvironmentName, FeaturesExt, HasWorkspaceManifest, PixiPlatform, PixiPlatformName, Task,
    TaskName, WithProvenance, WorkspaceManifest,
};
use thiserror::Error;

use crate::{
    ManifestEnvironment, PlatformResolver, Unresolved,
    error::{AmbiguousTaskError, MissingTaskError},
};

/// Where the task being searched for was named: on the command line, or in
/// the `depends-on` of another task.
#[derive(Debug, Clone)]
pub enum FindTaskSource<'p> {
    /// The user named the task to run.
    CmdArgs,
    /// The `depends-on` of the named task, defined as given, named it.
    DependsOn(TaskName, &'p Task),
}

/// A task together with the environment it was found in.
pub type TaskAndEnvironment<'p> = (ManifestEnvironment<'p>, &'p Task);

/// Why an ambiguous task couldn't be disambiguated, e.g. a failed prompt.
pub type DisambiguationSource = Box<dyn std::error::Error + Send + Sync>;

/// Picks the environment to run an ambiguous task in. `Ok(None)` leaves the
/// task ambiguous.
pub trait TaskDisambiguation<'p> {
    /// The environment, and its definition of the task, to run `task` in.
    ///
    /// # Errors
    /// When choosing failed, e.g. a prompt that could not be shown; the
    /// search reports it as [`FindTaskError::Disambiguation`].
    fn disambiguate(
        &self,
        task: &AmbiguousTask<'p>,
    ) -> impl Future<Output = Result<Option<TaskAndEnvironment<'p>>, DisambiguationSource>>;
}

/// Never picks an environment, so an ambiguous task is an error.
#[derive(Default)]
pub struct NoDisambiguation;

/// Picks the environment with a caller-supplied function, such as a prompt.
pub struct DisambiguateFn<Fn>(Fn);

impl<'p> TaskDisambiguation<'p> for NoDisambiguation {
    async fn disambiguate(
        &self,
        _task: &AmbiguousTask<'p>,
    ) -> Result<Option<TaskAndEnvironment<'p>>, DisambiguationSource> {
        Ok(None)
    }
}

impl<
    'p,
    F: AsyncFn(&AmbiguousTask<'p>) -> Result<Option<TaskAndEnvironment<'p>>, DisambiguationSource>,
> TaskDisambiguation<'p> for DisambiguateFn<F>
{
    async fn disambiguate(
        &self,
        task: &AmbiguousTask<'p>,
    ) -> Result<Option<TaskAndEnvironment<'p>>, DisambiguationSource> {
        (self.0)(task).await
    }
}

/// How a resolver's failure for one environment is remembered: the reason,
/// shared because more than one search step may report it, and whether the
/// environment merely cannot run here.
struct Failure<E> {
    error: Arc<E>,
    not_runnable: bool,
}

/// Searches a workspace's environments for tasks.
///
/// Owns the rules for which environment a task name refers to: an explicit
/// environment (`--environment`) confines the search to it; otherwise the
/// default environment's task wins unless another environment that can make
/// it ambiguous defines a different task of that name, or the task names a
/// `default-environment`. A task several environments define is handed to the
/// [`TaskDisambiguation`]. It also owns the platform each environment was
/// resolved for, asking its [`PlatformResolver`] at most once per
/// environment; [`Self::into_resolver`] hands the resolver back to a caller
/// that kept more than the platform.
pub struct SearchEnvironments<
    'p,
    R: PlatformResolver<'p>,
    D: TaskDisambiguation<'p> = NoDisambiguation,
> {
    manifest: &'p WithProvenance<WorkspaceManifest>,
    /// The environment the caller asked for, if any.
    pub explicit_environment: Option<ManifestEnvironment<'p>>,
    /// The platform the caller pinned the search to, if any. Only used to
    /// explain why a task is not available.
    pub platform: Option<PixiPlatformName>,
    disambiguate: D,
    resolver: R,
    /// Each environment's platform, resolved at most once.
    resolutions: HashMap<EnvironmentName, Result<PixiPlatform, Failure<R::Error>>>,
}

/// A task that more than one environment defines, waiting for the
/// [`TaskDisambiguation`] to pick one.
pub struct AmbiguousTask<'p> {
    /// The task that was asked for.
    pub task_name: TaskName,
    /// The task whose `depends-on` named it, when it was not named on the
    /// command line.
    pub depended_on_by: Option<(TaskName, &'p Task)>,
    /// Every environment that defines it, with its definition there.
    pub environments: Vec<TaskAndEnvironment<'p>>,
}

impl<'p> From<AmbiguousTask<'p>> for AmbiguousTaskError {
    fn from(value: AmbiguousTask<'p>) -> Self {
        Self {
            task_name: value.task_name,
            environments: value
                .environments
                .into_iter()
                .map(|env| env.0.name().clone())
                .collect(),
        }
    }
}

/// Why a task search found no single environment. `E` is the
/// [`PlatformResolver`]'s error.
#[derive(Debug, Diagnostic, Error)]
pub enum FindTaskError<E: std::error::Error + Diagnostic + 'static> {
    /// No environment the search could use defines the task.
    #[error(transparent)]
    MissingTask(MissingTaskError),

    /// Several environments define the task and the [`TaskDisambiguation`]
    /// chose none.
    #[error(transparent)]
    AmbiguousTask(AmbiguousTaskError),

    /// The [`TaskDisambiguation`] failed.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Disambiguation(DisambiguationError),

    /// The [`PlatformResolver`] failed for an environment the search could
    /// not pass over: one it was confined to, or one whose failure was not
    /// [`Unresolved::NotRunnableHere`]. Shared, because the resolver's
    /// answer for an environment is kept and may be reported again.
    #[error(transparent)]
    #[diagnostic(transparent)]
    PlatformResolution(Arc<E>),
}

/// Choosing the environment to run an ambiguous task in failed.
#[derive(Debug, Diagnostic, Error)]
#[error("failed to choose the environment to run the task '{}' in", .ambiguous.task_name)]
#[diagnostic(forward(ambiguous))]
pub struct DisambiguationError {
    /// The task that is left ambiguous, whose help explains how to choose
    /// the environment instead.
    pub ambiguous: AmbiguousTaskError,
    /// Why choosing failed.
    #[source]
    pub source: DisambiguationSource,
}

impl<'p, R: PlatformResolver<'p>> SearchEnvironments<'p, R, NoDisambiguation> {
    /// A search over `manifest`'s environments, confined to
    /// `explicit_environment` when one is given, with `resolver` deciding each
    /// environment's platform. `platform` is the platform the caller pinned
    /// the search to, if any, and only explains why a task is unavailable.
    pub fn new(
        manifest: &'p WithProvenance<WorkspaceManifest>,
        explicit_environment: Option<ManifestEnvironment<'p>>,
        platform: Option<PixiPlatformName>,
        resolver: R,
    ) -> Self {
        Self {
            manifest,
            explicit_environment,
            platform,
            disambiguate: NoDisambiguation,
            resolver,
            resolutions: HashMap::new(),
        }
    }
}

/// Environments that define `name` for any of their declared platforms or
/// in a platform-independent target, regardless of whether they can run
/// where the task would.
pub(crate) fn environments_defining_task(
    manifest: &WithProvenance<WorkspaceManifest>,
    name: &TaskName,
) -> Vec<EnvironmentName> {
    ManifestEnvironment::all(manifest)
        .into_iter()
        .filter(|env| {
            let env_platform_names = env.platforms();
            let declared = env
                .workspace_manifest()
                .workspace
                .platforms
                .iter()
                .filter(|platform| env_platform_names.contains(platform.name()));
            std::iter::once(None)
                .chain(declared.map(Some))
                .any(|platform| env.task(name, platform).is_some())
        })
        .map(|env| env.name().clone())
        .collect()
}

impl<'p, R, D> SearchEnvironments<'p, R, D>
where
    R: PlatformResolver<'p>,
    R::Error: std::error::Error + Diagnostic + 'static,
    D: TaskDisambiguation<'p>,
{
    /// The same search, with `func` picking the environment of an ambiguous
    /// task.
    pub fn with_disambiguate_fn<
        G: AsyncFn(&AmbiguousTask<'p>) -> Result<Option<TaskAndEnvironment<'p>>, DisambiguationSource>,
    >(
        self,
        func: G,
    ) -> SearchEnvironments<'p, R, DisambiguateFn<G>> {
        SearchEnvironments {
            manifest: self.manifest,
            explicit_environment: self.explicit_environment,
            platform: self.platform,
            disambiguate: DisambiguateFn(func),
            resolver: self.resolver,
            resolutions: self.resolutions,
        }
    }

    /// The manifest the search reads.
    pub fn manifest(&self) -> &'p WithProvenance<WorkspaceManifest> {
        self.manifest
    }

    /// The platform `env` was resolved for, or `None` when it was not
    /// resolved or the resolver gave it none.
    pub fn search_platform_for(&self, env: &ManifestEnvironment<'p>) -> Option<&PixiPlatform> {
        self.resolutions.get(env.name())?.as_ref().ok()
    }

    /// The resolver, with whatever it kept about the environments it
    /// resolved.
    pub fn into_resolver(self) -> R {
        self.resolver
    }

    /// Resolves `env`'s platform unless it already was.
    pub(crate) async fn prepare_environment(
        &mut self,
        env: &ManifestEnvironment<'p>,
    ) -> Result<(), Arc<R::Error>> {
        if !self.resolutions.contains_key(env.name()) {
            let resolution = self.resolver.resolve(env).await.map_err(|unresolved| {
                let not_runnable = matches!(unresolved, Unresolved::NotRunnableHere(_));
                Failure {
                    error: Arc::new(unresolved.into_inner()),
                    not_runnable,
                }
            });
            self.resolutions.insert(env.name().clone(), resolution);
        }
        match &self.resolutions[env.name()] {
            Ok(_) => Ok(()),
            Err(failure) => Err(Arc::clone(&failure.error)),
        }
    }

    /// Like [`Self::prepare_environment`], but `Ok(false)` when `env` cannot
    /// run where the task would, so the caller can look for the task
    /// elsewhere. Other failures are errors: skipping them would silently run
    /// the task in a different environment.
    async fn prepare_if_runnable(
        &mut self,
        env: &ManifestEnvironment<'p>,
    ) -> Result<bool, FindTaskError<R::Error>> {
        match self.prepare_environment(env).await {
            Ok(()) => Ok(true),
            Err(error) => match &self.resolutions[env.name()] {
                Err(failure) if failure.not_runnable => Ok(false),
                _ => Err(FindTaskError::PlatformResolution(error)),
            },
        }
    }

    /// Whether `environment`, already resolved, may make a task ambiguous.
    fn can_disambiguate(&mut self, environment: &ManifestEnvironment<'p>) -> bool {
        matches!(self.resolutions.get(environment.name()), Some(Ok(_)))
            && self.resolver.can_disambiguate(environment)
    }

    /// Check definitions before probing: an absent task or a sibling that only
    /// inherits the default task cannot affect task disambiguation.
    fn has_task_candidate(
        &self,
        env: &ManifestEnvironment<'p>,
        name: &TaskName,
        inherited: Option<&Task>,
    ) -> bool {
        let is_candidate = |platform| {
            env.task(name, platform).is_some_and(|task| {
                inherited.is_none_or(|inherited| !std::ptr::eq(task, inherited))
            })
        };
        let platforms = env.platforms();
        std::iter::once(None)
            .chain(
                env.workspace_manifest()
                    .workspace
                    .platforms
                    .iter()
                    .filter(|platform| platforms.contains(platform.name()))
                    .map(Some),
            )
            .any(is_candidate)
    }

    /// Finds the task with the given name or returns an error that explains why
    /// the task could not be found.
    pub(crate) async fn find_task(
        &mut self,
        name: TaskName,
        source: FindTaskSource<'p>,
        task_specific_environment: Option<ManifestEnvironment<'p>>,
    ) -> Result<TaskAndEnvironment<'p>, FindTaskError<R::Error>> {
        // If no explicit environment was specified
        if self.explicit_environment.is_none() && task_specific_environment.is_none() {
            let default_env = ManifestEnvironment::default_of(self.manifest);
            let default_env_task = if self.has_task_candidate(&default_env, &name, None)
                && self.prepare_if_runnable(&default_env).await?
            {
                default_env.task(&name, self.search_platform_for(&default_env))
            } else {
                None
            };
            if let Some(default_env_task) = default_env_task {
                // If the task in the default environment declares a `default-environment`
                // and that environment exists and can run on this platform, prefer that
                // environment instead of returning the default environment.
                if let Some(default_env_name) = default_env_task.default_environment()
                    && let Some(env) = ManifestEnvironment::all(self.manifest)
                        .into_iter()
                        .find(|e| e.name() == default_env_name)
                    && self.has_task_candidate(&env, &name, None)
                    && self.prepare_if_runnable(&env).await?
                    && let Some(task_in_env) = env.task(&name, self.search_platform_for(&env))
                {
                    return Ok((env, task_in_env));
                }
                // If no other environment has the task name but a different task, return the
                // default environment
                let mut ambiguous = false;
                for env in ManifestEnvironment::all(self.manifest) {
                    if env.name().is_default()
                        || !self.has_task_candidate(&env, &name, Some(default_env_task))
                    {
                        continue;
                    }
                    // Lock-only fallbacks and incompatible siblings do not make a default task ambiguous.
                    if self.prepare_environment(&env).await.is_ok()
                        && self.can_disambiguate(&env)
                        && let Some(task) = env.task(&name, self.search_platform_for(&env))
                        && !std::ptr::eq(task, default_env_task)
                    {
                        ambiguous = true;
                        break;
                    }
                }
                if !ambiguous {
                    return Ok((default_env, default_env_task));
                }
            }
        }
        let required_environment =
            task_specific_environment.is_some() || self.explicit_environment.is_some();

        let environments = match (task_specific_environment, &self.explicit_environment) {
            (Some(task_specific_environment), _) => {
                // If a specific environment was specified in the dependency, only look for tasks in that
                // environment.
                vec![task_specific_environment]
            }
            (None, Some(explicit_environment)) => {
                // If an explicit environment was specified, only look for tasks in that
                // environment and the default environment.
                Vec::from([*explicit_environment])
            }
            _ => {
                // If no specific environment was specified, look for tasks in all environments.
                ManifestEnvironment::all(self.manifest)
            }
        };

        // Find all the task and environment combinations
        let mut tasks = Vec::new();
        let mut first_error = None;
        for env in environments.iter() {
            if !self.has_task_candidate(env, &name, None) {
                continue;
            }
            if let Err(error) = self.prepare_environment(env).await {
                if required_environment {
                    return Err(FindTaskError::PlatformResolution(error));
                }
                first_error.get_or_insert(error);
                continue;
            }
            if let Some(task) = env.task(&name, self.search_platform_for(env)) {
                tasks.push((*env, task));
            }
        }

        match tasks.len() {
            0 if let Some(error) = first_error => Err(FindTaskError::PlatformResolution(error)),
            0 => Err(FindTaskError::MissingTask(MissingTaskError {
                task_name: name,
            })),
            1 => {
                let (env, task) = tasks.remove(0);
                Ok((env, task))
            }
            _ => {
                let ambiguous_task = AmbiguousTask {
                    task_name: name,
                    depended_on_by: match source {
                        FindTaskSource::DependsOn(dep, task) => Some((dep, task)),
                        _ => None,
                    },
                    environments: tasks,
                };

                match self.disambiguate.disambiguate(&ambiguous_task).await {
                    Ok(Some(env)) => Ok(env),
                    Ok(None) => Err(FindTaskError::AmbiguousTask(ambiguous_task.into())),
                    Err(source) => Err(FindTaskError::Disambiguation(DisambiguationError {
                        ambiguous: ambiguous_task.into(),
                        source,
                    })),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FnResolver, TestError, manifest, search_for_test};

    /// Task lookup uses the caller's explicit per-environment selection even
    /// when that environment's task targets differ from the host.
    #[tokio::test]
    async fn test_find_task_in_foreign_platform_environment() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64", "linux-riscv64"]

            [feature.riscv]
            platforms = ["linux-riscv64"]

            [feature.riscv.target.linux-riscv64.tasks]
            flash = "echo flash"

            [environments]
            riscv = ["riscv"]
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None);
        let (env, _task) = search
            .find_task("flash".into(), FindTaskSource::CmdArgs, None)
            .await
            .expect("task in a foreign-platform environment should be found");
        assert_eq!(env.name().as_str(), "riscv");
    }

    #[tokio::test]
    async fn test_find_task_default_defined() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "win-64", "osx-64"]

            [tasks]
            test = "cargo test"
            [feature.test.dependencies]
            pytest = "*"
            [environments]
            test = ["test"]
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None);
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().0.name().is_default());
    }

    #[tokio::test]
    async fn test_find_task_dual_defined() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64", "linux-riscv64"]

            [tasks]
            test = "cargo test"

            [feature.test.tasks]
            test = "cargo test --all-features"

            [environments]
            test = ["test"]
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None);
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(matches!(result, Err(FindTaskError::AmbiguousTask(_))));
    }

    #[tokio::test]
    async fn test_find_task_explicit_defined() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64", "linux-riscv64"]

            [tasks]
            test = "pytest"
            [feature.test.tasks]
            test = "pytest -s"
            [feature.prod.tasks]
            run = "python start.py"

            [environments]
            default = ["test"]
            test = ["test"]
            prod = ["prod"]

            [system-requirements]
            macos = "10.6"
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None);
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(matches!(result, Err(FindTaskError::AmbiguousTask(_))));

        // With explicit environment
        let mut search = search_for_test(
            &project,
            Some(ManifestEnvironment::default_of(&project)),
            None,
        );
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(result.unwrap().0.name().is_default());
    }

    #[tokio::test]
    async fn test_failed_disambiguation_is_reported() {
        let manifest_str = r#"
            [workspace]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64"]

            [feature.a.tasks]
            hi = "echo a"
            [feature.b.tasks]
            hi = "echo b"

            [environments]
            a = ["a"]
            b = ["b"]
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None).with_disambiguate_fn(
            async |_: &AmbiguousTask| Err(std::io::Error::other("no answer").into()),
        );
        let result = search
            .find_task("hi".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(matches!(result, Err(FindTaskError::Disambiguation(_))));
    }

    /// A default environment that cannot run on this machine yields the task
    /// to another environment, but any other failure to resolve it is reported
    /// instead of silently running the task elsewhere.
    #[tokio::test]
    async fn test_default_environment_failure_is_only_skipped_when_unrunnable() {
        let manifest_str = r#"
            [workspace]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64"]

            [tasks]
            test = "echo default"
            [feature.other.tasks]
            test = "echo other"

            [environments]
            other = ["other"]
        "#;
        let project = manifest(manifest_str);
        for unrunnable in [true, false] {
            let mut search = SearchEnvironments::new(
                &project,
                None,
                None,
                FnResolver(|env: &ManifestEnvironment<'_>| {
                    if !env.name().is_default() {
                        return Ok(env.workspace_manifest().workspace.platforms[0].clone());
                    }
                    let error = TestError(format!("cannot resolve '{}'", env.name()));
                    Err(if unrunnable {
                        Unresolved::NotRunnableHere(error)
                    } else {
                        Unresolved::Failed(error)
                    })
                }),
            );
            let result = search
                .find_task("test".into(), FindTaskSource::CmdArgs, None)
                .await;
            if unrunnable {
                assert_eq!(result.unwrap().0.name().as_str(), "other");
            } else {
                assert!(matches!(
                    result.map(|(env, _)| env.name().clone()),
                    Err(FindTaskError::PlatformResolution(error))
                        if error.0 == "cannot resolve 'default'"
                ));
            }
        }
    }

    #[tokio::test]
    async fn test_find_non_default_feature_task() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64"]

            [tasks]

            [feature.test.tasks]
            test = "pytest -s"
            [feature.prod.tasks]
            run = "python start.py"

            [environments]
            default = ["test"]
            test = ["test"]
            prod = ["prod"]

            [system-requirements]
            macos = "10.6"
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None);
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(result.unwrap().0.name().is_default());

        // With explicit environment
        let mut search = search_for_test(
            &project,
            Some(
                ManifestEnvironment::named(&project, &EnvironmentName::Named("prod".into()))
                    .unwrap(),
            ),
            None,
        );
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(matches!(result, Err(FindTaskError::MissingTask(_))));
    }

    #[tokio::test]
    async fn test_find_ambiguous_task() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = ["foo"]
            platforms = ["linux-64", "osx-arm64", "win-64", "osx-64", "linux-riscv64"]

            [tasks]
            bla = "echo foo"

            [feature.other.tasks]
            bla = "echo foo"

            [environments]
            other = ["other"]
        "#;
        let project = manifest(manifest_str);
        let mut search = search_for_test(&project, None, None);
        let result = search
            .find_task("bla".into(), FindTaskSource::CmdArgs, None)
            .await;
        // Ambiguous task because it is the same name and code but it is defined in
        // different environments
        assert!(matches!(result, Err(FindTaskError::AmbiguousTask(_))));
    }

    #[tokio::test]
    async fn test_default_environment_preferred_when_multiple_envs() {
        let manifest_str = r#"
            [workspace]
            channels = []
            platforms = ["linux-64", "win-64", "osx-64", "osx-arm64", "linux-aarch64"]

            [tasks]
            test = "echo test"
            test2 = "echo test2"
            dep.depends-on = ["test3", "test6"]

            [feature.test.tasks]
            test3 = { cmd = "echo test3", default-environment = "three" }
            test4 = "echo test4"

            [feature.test2.tasks]
            test5 = "echo test5"
            test6 = { cmd = "echo test6", default-environment = "four" }

            [environments]
            one = []
            two = ["test"]
            three = ["test2", "test"]
            four = ["test2"]
            five = ["test", "test2"]
            six = { features = ["test"], no-default-feature = true }
            seven = { features = ["test2"], no-default-feature = true }
        "#;

        let project = manifest(manifest_str);

        // Build a SearchEnvironments that will prefer a candidate environment
        // whose task declares a `default-environment` matching the env name.
        let mut search = search_for_test(&project, None, None).with_disambiguate_fn(
            async |amb: &AmbiguousTask| {
                Ok(amb
                    .environments
                    .iter()
                    .find(|(env, task)| {
                        if let Some(default_env_name) = task.default_environment() {
                            default_env_name == env.name()
                        } else {
                            false
                        }
                    })
                    .cloned())
            },
        );

        // When resolving `test3` we expect the it to pick `three`.
        let result = search
            .find_task("test3".into(), FindTaskSource::CmdArgs, None)
            .await
            .expect("should pick default environment");
        assert_eq!(result.0.name().as_str(), "three");
    }

    #[tokio::test]
    async fn test_explicit_environment_overrides_task_default_environment() {
        let manifest_str = r#"
            [project]
            name = "foo"
            channels = []
            platforms = ["linux-64", "win-64", "osx-64", "osx-arm64", "linux-aarch64"]

            [feature.test.tasks]
            test3 = { cmd = "echo test3", default-environment = "three" }

            [feature.test2.tasks]
            test3 = "echo other"

            [environments]
            default = ["test"]
            two = ["test2"]
            three = ["test"]
        "#;

        let project = manifest(manifest_str);

        // If the user explicitly requests `two`, that should be preferred even
        // though the task has a `default-environment` set to `three`.
        let explicit_env =
            ManifestEnvironment::named(&project, &EnvironmentName::Named("two".into())).unwrap();
        let mut search = search_for_test(&project, Some(explicit_env), None);
        let result = search
            .find_task("test3".into(), FindTaskSource::CmdArgs, None)
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().0.name().as_str(), "two");
    }

    #[tokio::test]
    async fn test_top_level_task_default_environment_is_used() {
        let manifest_str = r#"
            [workspace]
            channels = []
            platforms = ["linux-64", "win-64", "osx-64", "osx-arm64", "linux-aarch64"]

            [tasks]
            test = { cmd = "echo test", default-environment = "test" }

            [feature.test.dependencies]

            [environments]
            test = ["test"]
        "#;

        let project = manifest(manifest_str);

        // Build a SearchEnvironments that will apply default behavior.
        let mut search = search_for_test(&project, None, None);

        // Resolve `test` task; since the task declares `default-environment = "test"`
        // we expect the resolved environment to be `test` rather than the default.
        let result = search
            .find_task("test".into(), FindTaskSource::CmdArgs, None)
            .await
            .expect("should resolve to an environment");
        assert_eq!(result.0.name().as_str(), "test");
    }
}
