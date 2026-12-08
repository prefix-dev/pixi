//! The graph of tasks one `pixi run` resolves to.
//!
//! [`TaskGraph::from_cmd_args`] turns a command line into a graph: the task
//! it names, or the command itself when it names no task, and every task
//! reachable through `depends-on`, each with its environment, the platform
//! its definition was read for, and its arguments merged from the command
//! line or the depending task. A task named twice with the same arguments
//! and environment is one node. Nothing here runs a task or touches the
//! machine; the graph's lifetime is the manifest's.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    env,
    fmt::{self, Display},
    ops::Index,
};

use itertools::Itertools;
use miette::Diagnostic;
use pixi_manifest::{
    EnvironmentName, PixiPlatform, Task, TaskName, WithProvenance, WorkspaceManifest,
    task::{
        ArgValues, CmdArgs, Custom, TaskArg, TemplateStringError, TypedArg, TypedDependency,
        TypedDependencyArg,
    },
};
use thiserror::Error;

use crate::{
    DisambiguationError, ManifestEnvironment, PlatformResolver, TaskDisambiguation,
    error::{
        AmbiguousTaskError, InvalidArgValueError, MissingArgError, MissingTaskError,
        UnrunnableTaskError,
    },
    search::{FindTaskError, FindTaskSource, SearchEnvironments, environments_defining_task},
    step::join_args_with_single_quotes,
};

/// Controls whether to prefer resolving commands as executables over Pixi tasks
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PreferExecutable {
    /// Try to resolve as a Pixi task first, fall back to executable if no task found
    #[default]
    TaskFirst,
    /// Always treat as an executable, skip task resolution
    Always,
}

/// A task ID is a unique identifier for a [`TaskNode`] in a [`TaskGraph`].
///
/// To get a task from a [`TaskGraph`], you can use the [`TaskId`] as an index.
#[derive(Debug, Clone, Copy, Eq, PartialOrd, PartialEq, Ord, Hash)]
pub struct TaskId(usize);

/// One edge of a [`TaskGraph`]: the task a node depends on, with the
/// arguments and environment its `depends-on` entry gave.
#[derive(Debug, Clone, Eq, PartialEq, PartialOrd, Ord)]
pub struct GraphDependency(
    TaskId,
    Option<Vec<TypedDependencyArg>>,
    Option<EnvironmentName>,
);

impl GraphDependency {
    /// The node depended on.
    pub fn task_id(&self) -> TaskId {
        self.0
    }
}

/// A node in the [`TaskGraph`].
#[derive(Debug)]
pub struct TaskNode<'p> {
    /// The name of the task or `None` if the task is a custom task.
    pub name: Option<TaskName>,

    /// The environment to run the task in
    pub run_environment: ManifestEnvironment<'p>,

    /// The platform the [`PlatformResolver`] resolved `run_environment` for,
    /// which the task's definition and templates were read for.
    pub platform: Option<PixiPlatform>,

    /// A reference to a project task, or a owned custom task.
    pub task: Cow<'p, Task>,

    /// Additional arguments to pass to the command. These arguments are passed
    /// verbatim, e.g. they will not be interpreted by deno.
    pub args: Option<ArgValues>,

    /// The id's of the task that this task depends on.
    pub dependencies: Vec<GraphDependency>,
}

impl fmt::Display for TaskNode<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "task: {}",
            self.name.clone().unwrap_or("CUSTOM COMMAND".into())
        )?;
        write!(f, ", environment: {}", self.run_environment.name())?;
        write!(
            f,
            ", additional arguments: `{}`",
            self.format_additional_args()
        )?;
        write!(
            f,
            ", depends-on: `{}`",
            self.dependencies
                .iter()
                .map(|id| format!("{:?}", id.task_id()))
                .collect::<Vec<String>>()
                .join(", ")
        )
    }
}

impl TaskNode<'_> {
    /// Returns the full command that should be executed for this task. This
    /// includes any additional arguments that should be passed to the
    /// command.
    ///
    /// This function returns `None` if the task does not define a command to
    /// execute. This is the case for alias only commands.
    #[cfg(test)]
    pub(crate) fn full_command(
        &self,
        context: &pixi_manifest::task::TaskRenderContext,
    ) -> Result<Option<String>, pixi_manifest::task::TemplateStringError> {
        let mut cmd = self.task.as_single_command(context)?;

        let extra = self.extra_passthrough_args();
        if !extra.is_empty() {
            // Pass each additional argument verbatim by wrapping it in single quotes
            let formatted_args = format!(" {}", self.format_additional_args());
            cmd = match cmd {
                Some(Cow::Borrowed(s)) => Some(Cow::Owned(format!("{s}{formatted_args}"))),
                Some(Cow::Owned(mut s)) => {
                    s.push_str(&formatted_args);
                    Some(Cow::Owned(s))
                }
                None => None,
            };
        }

        Ok(cmd.map(|c| c.into_owned()))
    }

    /// Returns the extra passthrough args (free-form or after `--`)
    fn extra_passthrough_args(&self) -> &[String] {
        self.args.as_ref().map_or(&[], ArgValues::extra_args)
    }

    /// Format the additional arguments passed to this command
    fn format_additional_args(&self) -> Box<dyn Display + '_> {
        let extra = self.extra_passthrough_args();
        if !extra.is_empty() {
            Box::new(
                extra
                    .iter()
                    .format_with(" ", |arg, f| f(&format_args!("'{arg}'"))),
            )
        } else {
            Box::new("".to_string())
        }
    }
}

/// The tasks one command line resolves to and the dependencies between them.
///
/// Nodes are indexed by [`TaskId`]; the root, the task or command the user
/// named, is the first. Every node's environment was resolved by the
/// [`PlatformResolver`] of the search that built the graph, and every
/// dependency points at a node of the same graph.
#[derive(Debug)]
pub struct TaskGraph<'p> {
    /// The manifest the graph's tasks come from.
    manifest: &'p WithProvenance<WorkspaceManifest>,

    /// The tasks in the graph
    nodes: Vec<TaskNode<'p>>,
}
impl fmt::Display for TaskGraph<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "TaskGraph: number of nodes: {}, nodes: {}",
            self.nodes.len(),
            self.nodes.iter().format("\n")
        )
    }
}

impl<'p> Index<TaskId> for TaskGraph<'p> {
    type Output = TaskNode<'p>;

    fn index(&self, index: TaskId) -> &Self::Output {
        &self.nodes[index.0]
    }
}

impl<'p> TaskGraph<'p> {
    /// The manifest the graph's tasks come from.
    pub fn manifest(&self) -> &'p WithProvenance<WorkspaceManifest> {
        self.manifest
    }

    /// Constructs a new [`TaskGraph`] from a list of command line arguments.
    ///
    /// When `prefer_executable` is [`PreferExecutable::Always`], the first
    /// argument will not be resolved as a Pixi task even if a task with that
    /// name exists. Instead, the arguments are treated as a custom command to
    /// execute within the environment, allowing running executables that
    /// collide with task names.
    pub async fn from_cmd_args<R, D>(
        search_envs: &mut SearchEnvironments<'p, R, D>,
        args: Vec<String>,
        skip_deps: bool,
        prefer_executable: PreferExecutable,
        templated: bool,
    ) -> Result<Self, TaskGraphError<R::Error>>
    where
        R: PlatformResolver<'p>,
        R::Error: std::error::Error + Diagnostic + 'static,
        D: TaskDisambiguation<'p>,
    {
        let manifest = search_envs.manifest();
        // Split 'args' into arguments if it's a single string, supporting commands
        // like: `"test 1 == 0 || echo failed"` or `"echo foo && echo bar"` or
        // `"echo 'Hello World'"` This prevents shell interpretation of pixi run
        // inputs. Use as-is if 'task' already contains multiple elements.
        let (mut args, verbatim) = if args.len() == 1 {
            (
                shlex::split(args[0].as_str()).ok_or(TaskGraphError::InvalidTask)?,
                false,
            )
        } else {
            (args, true)
        };

        if prefer_executable == PreferExecutable::TaskFirst
            && let Some(name) = args.first()
        {
            let task_name = TaskName::from(name.clone());
            match search_envs
                .find_task(task_name.clone(), FindTaskSource::CmdArgs, None)
                .await
            {
                Err(FindTaskError::MissingTask(_)) => {
                    // The name may still be a task elsewhere (another env or
                    // platform); a shell fallback would say "command not found".
                    let environments = environments_defining_task(manifest, &task_name);
                    if !environments.is_empty() {
                        return Err(TaskGraphError::UnrunnableTask(UnrunnableTaskError {
                            task_name,
                            environments,
                            explicit_environment: search_envs
                                .explicit_environment
                                .as_ref()
                                .map(|env| env.name().clone()),
                            platform: search_envs.platform.clone(),
                        }));
                    }
                }
                Err(FindTaskError::AmbiguousTask(err)) => {
                    return Err(TaskGraphError::AmbiguousTask(err));
                }
                Err(FindTaskError::Disambiguation(err)) => {
                    return Err(TaskGraphError::Disambiguation(err));
                }
                Err(FindTaskError::PlatformResolution(err)) => {
                    return Err(TaskGraphError::PlatformResolution(err));
                }
                Ok((task_env, task)) => {
                    // If an explicit environment was specified and the task is from the default
                    // environment use the specified environment instead.
                    let run_env = match search_envs.explicit_environment {
                        Some(explicit_env) if task_env.is_default() => explicit_env,
                        _ => task_env,
                    };
                    search_envs
                        .prepare_environment(&run_env)
                        .await
                        .map_err(TaskGraphError::PlatformResolution)?;
                    let platform = search_envs.search_platform_for(&run_env).cloned();

                    let task_name = args.remove(0);

                    let arg_values = if let Some(task_arguments) = task.args() {
                        // Extract any arguments after `--`. For tasks with typed args, `--`
                        // can appear anywhere after the task name (e.g. after providing all
                        // typed arg values). Everything before `--` is treated as typed args;
                        // everything after is forwarded verbatim to the underlying command.
                        let extra_args = if let Some(pos) = args.iter().position(|a| a == "--") {
                            let extra = args[pos + 1..].to_vec();
                            args.truncate(pos);
                            extra
                        } else {
                            vec![]
                        };

                        // Check if we don't have more arguments than the task expects
                        if args.len() > task_arguments.len() {
                            return Err(TaskGraphError::TooManyArguments(task_name.to_string()));
                        }

                        // TODO: support named arguments from the CLI
                        let typed_dep_args = args
                            .iter()
                            .map(|a| TypedDependencyArg::Positional(a.to_string()))
                            .collect();

                        let merged = Self::merge_args(
                            &TaskName::from(task_name.clone()),
                            Some(&task_arguments.to_vec()),
                            Some(&typed_dep_args),
                        )?;

                        // Combine with any extra args passed after `--`
                        Some(match merged {
                            ArgValues::TypedArgs { args: typed, .. } => ArgValues::TypedArgs {
                                args: typed,
                                extra: extra_args,
                            },
                            ArgValues::FreeFormArgs(mut free) => {
                                free.extend(extra_args);
                                ArgValues::FreeFormArgs(free)
                            }
                        })
                    } else {
                        // Task has no typed args — strip the `--` separator only if it is
                        // the first argument after the task name. A `--` that appears later
                        // is passed through verbatim (it may be meaningful to the underlying
                        // command, e.g. `git log -- somefile`).
                        let free_args = if args.first().map(|s| s.as_str()) == Some("--") {
                            args[1..].to_vec()
                        } else {
                            args.clone()
                        };
                        Some(ArgValues::FreeFormArgs(free_args))
                    };

                    if skip_deps {
                        return Ok(Self {
                            manifest,
                            nodes: vec![TaskNode {
                                name: Some(task_name.into()),
                                task: Cow::Borrowed(task),
                                run_environment: run_env,
                                platform,
                                args: arg_values,
                                dependencies: vec![],
                            }],
                        });
                    }

                    return Self::from_root(
                        manifest,
                        search_envs,
                        TaskNode {
                            name: Some(task_name.into()),
                            task: Cow::Borrowed(task),
                            run_environment: run_env,
                            platform,
                            args: arg_values,
                            dependencies: vec![],
                        },
                        Some(
                            args.iter()
                                .map(|a| TypedDependencyArg::Positional(a.clone()))
                                .collect(),
                        ),
                    )
                    .await;
                }
            }
        }

        // When no task is found, just execute the command verbatim.
        let run_environment = search_envs
            .explicit_environment
            .unwrap_or_else(|| ManifestEnvironment::default_of(manifest));
        search_envs
            .prepare_environment(&run_environment)
            .await
            .map_err(TaskGraphError::PlatformResolution)?;
        let platform = search_envs.search_platform_for(&run_environment).cloned();

        // For CLI arguments, we want to construct a proper shell command.
        // When we have multiple arguments from CLI, they've already been parsed by the shell
        // and clap, so we reconstruct them into a single shell command to avoid double-quoting.
        let (cmd, additional_args) = if verbatim {
            // Multiple CLI arguments: reconstruct as a single shell command
            // We use single quotes to preserve backslashes literally, avoiding the
            // escaping mismatch between shlex's POSIX double-quote escaping and
            // deno_task_shell's non-POSIX parsing (see issue #5054).
            let command_string = join_args_with_single_quotes(args.iter().map(|s| s.as_str()));
            (CmdArgs::Single(command_string.into()), vec![])
        } else {
            // Single argument that was shell-parsed: use as multiple args
            (
                CmdArgs::Multiple(args.into_iter().map(|arg| arg.into()).collect()),
                vec![],
            )
        };

        Self::from_root(
            manifest,
            search_envs,
            TaskNode {
                name: None,
                task: Cow::Owned(
                    Custom {
                        cmd,
                        cwd: env::current_dir().ok(),
                        templated,
                    }
                    .into(),
                ),
                run_environment,
                platform,
                args: Some(ArgValues::FreeFormArgs(additional_args)),
                dependencies: vec![],
            },
            None,
        )
        .await
    }

    /// Constructs a new instance of a [`TaskGraph`] from a root task.
    async fn from_root<R, D>(
        manifest: &'p WithProvenance<WorkspaceManifest>,
        search_environments: &mut SearchEnvironments<'p, R, D>,
        root: TaskNode<'p>,
        root_args: Option<Vec<TypedDependencyArg>>,
    ) -> Result<Self, TaskGraphError<R::Error>>
    where
        R: PlatformResolver<'p>,
        R::Error: std::error::Error + Diagnostic + 'static,
        D: TaskDisambiguation<'p>,
    {
        let mut task_name_with_args_to_node: HashMap<TypedDependency, TaskId> =
            HashMap::from_iter(root.name.clone().into_iter().map(|name| {
                (
                    TypedDependency {
                        task_name: name,
                        args: root_args.clone(),
                        environment: None,
                    },
                    TaskId(0),
                )
            }));
        let mut nodes = vec![root];

        // Iterate over all the nodes in the graph and add them to the graph.
        let mut next_node_to_visit = 0;
        while next_node_to_visit < nodes.len() {
            let node = &nodes[next_node_to_visit];
            let dependencies = Vec::from_iter(node.task.depends_on().iter().cloned());

            // Collect all dependency data before modifying nodes
            let mut deps_to_process: Vec<(TypedDependency, ManifestEnvironment<'p>, &Task)> =
                Vec::new();

            // Iterate over all the dependencies of the node and add them to the graph.
            let mut node_dependencies = Vec::with_capacity(dependencies.len());
            for dependency in dependencies {
                let context = pixi_manifest::task::TaskRenderContext {
                    platform: node.platform.as_ref(),
                    environment_name: node.run_environment.name(),
                    manifest_path: None,
                    args: node.args.as_ref(),
                    init_cwd: None,
                };
                let dependency = TypedDependency::from_dependency(&dependency, &context)?;
                // Check if we visited this node before already.
                if let Some(&task_id) = task_name_with_args_to_node.get(&dependency) {
                    node_dependencies.push(GraphDependency(
                        task_id,
                        dependency.args.clone(),
                        dependency.environment.clone(),
                    ));
                    continue;
                }

                // Clone what we need before modifying nodes
                let node_name = node
                    .name
                    .clone()
                    .expect("only named tasks can have dependencies");
                let task_ref = match &node.task {
                    Cow::Borrowed(task) => task,
                    Cow::Owned(_) => unreachable!("only named tasks can have dependencies"),
                };

                let task_specific_environment =
                    dependency.environment.as_ref().map(|environment| {
                        ManifestEnvironment::named(manifest, environment)
                            .expect("task environments are validated when the manifest is parsed")
                    });

                let (task_env, task_dependency) = match search_environments
                    .find_task(
                        dependency.task_name.clone(),
                        FindTaskSource::DependsOn(node_name, task_ref),
                        task_specific_environment,
                    )
                    .await
                {
                    Err(FindTaskError::MissingTask(err)) => {
                        return Err(TaskGraphError::MissingTask(err));
                    }
                    Err(FindTaskError::AmbiguousTask(err)) => {
                        return Err(TaskGraphError::AmbiguousTask(err));
                    }
                    Err(FindTaskError::Disambiguation(err)) => {
                        return Err(TaskGraphError::Disambiguation(err));
                    }
                    Err(FindTaskError::PlatformResolution(err)) => {
                        return Err(TaskGraphError::PlatformResolution(err));
                    }
                    Ok(result) => result,
                };

                // Store the dependency data for processing later
                deps_to_process.push((dependency, task_env, task_dependency));
            }

            // Process all dependencies after collecting them
            for (dependency, task_env, task_dependency) in deps_to_process {
                // Add the node to the graph
                let task_id = TaskId(nodes.len());
                nodes.push(TaskNode {
                    name: Some(dependency.task_name.clone()),
                    task: Cow::Borrowed(task_dependency),
                    platform: search_environments.search_platform_for(&task_env).cloned(),
                    run_environment: task_env,
                    args: Some(Self::merge_args(
                        &dependency.task_name,
                        task_dependency.args().map(|args| args.to_vec()).as_ref(),
                        dependency.args.as_ref(),
                    )?),
                    dependencies: Vec::new(),
                });

                // Store the task id in the map to be able to look up the name later
                task_name_with_args_to_node.insert(dependency.clone(), task_id);

                // Add the dependency to the node
                node_dependencies.push(GraphDependency(
                    task_id,
                    dependency.args.clone(),
                    dependency.environment.clone(),
                ));
            }

            nodes[next_node_to_visit].dependencies = node_dependencies;
            next_node_to_visit += 1;
        }

        Ok(Self { manifest, nodes })
    }

    fn merge_args<E: std::error::Error + Diagnostic + 'static>(
        task_name: &TaskName,
        task_arguments: Option<&Vec<TaskArg>>,
        dep_args: Option<&Vec<TypedDependencyArg>>,
    ) -> Result<ArgValues, TaskGraphError<E>> {
        let task_arguments = match task_arguments {
            Some(args) => args,
            None => &Vec::new(),
        };

        let task_arg_names: Vec<String> = task_arguments
            .iter()
            .map(|arg| arg.name.as_str().to_owned())
            .collect();

        let dep_args = match dep_args {
            Some(args) => args,
            None => &Vec::new(),
        };

        // If the task has no typed arguments defined, treat all args as free-form
        // This ensures consistency between direct execution and dependency execution
        if task_arguments.is_empty() {
            let free_form_args: Vec<String> = dep_args
                .iter()
                .map(|arg| match arg {
                    TypedDependencyArg::Positional(v) => v.clone(),
                    TypedDependencyArg::Named(name, value) => format!("{name}={value}"),
                })
                .collect();
            return Ok(ArgValues::FreeFormArgs(free_form_args));
        }

        let mut named_args = Vec::new();
        let mut seen_named = false;

        // build up vec of named args whilst validating that all named args are valid for this task,
        // and that all positional args precede any named args
        for arg in dep_args {
            match arg {
                TypedDependencyArg::Named(name, value) => {
                    if !task_arg_names.contains(name) {
                        return Err(TaskGraphError::UnknownArgument(
                            name.to_string(),
                            task_name.to_string(),
                        ));
                    }
                    seen_named = true;
                    named_args.push((name.to_string(), value.to_string()));
                }
                TypedDependencyArg::Positional(value) => {
                    if seen_named {
                        return Err(TaskGraphError::PositionalAfterNamedArgument(
                            value.to_string(),
                            task_name.to_string(),
                        ));
                    }
                }
            }
        }

        let mut typed_args = Vec::with_capacity(task_arguments.len());

        for (i, arg) in task_arguments.iter().enumerate() {
            let arg_name = arg.name.as_str();
            let arg_value = if let Some((_n, v)) = named_args.iter().find(|(n, _v)| n == arg_name) {
                // a matching named arg was specified
                v.to_string()
            } else if i < dep_args.len() {
                // check for a positional arg, or a default value, or error
                match &dep_args[i] {
                    TypedDependencyArg::Positional(v) => v.clone(),
                    _ => {
                        if let Some(default) = &arg.default {
                            default.clone()
                        } else {
                            return Err(MissingArgError {
                                arg: arg_name.to_string(),
                                task: task_name.to_string(),
                                choices: arg.choices.as_ref().map(|c| c.join(", ")),
                            }
                            .into());
                        }
                    }
                }
            } else if let Some(default) = &arg.default {
                default.clone()
            } else {
                return Err(MissingArgError {
                    arg: arg_name.to_owned(),
                    task: task_name.to_string(),
                    choices: arg.choices.as_ref().map(|c| c.join(", ")),
                }
                .into());
            };

            if !arg.is_valid_value(&arg_value) {
                return Err(InvalidArgValueError {
                    arg: arg_name.to_owned(),
                    task: task_name.to_string(),
                    value: arg_value,
                    choices: arg
                        .choices
                        .as_ref()
                        .map(|c| c.join(", "))
                        .unwrap_or_default(),
                }
                .into());
            }

            typed_args.push(TypedArg {
                name: arg_name.to_owned(),
                value: arg_value,
            });
        }

        Ok(ArgValues::TypedArgs {
            args: typed_args,
            extra: vec![],
        })
    }

    /// Returns the topological order of the tasks in the graph.
    ///
    /// The topological order is the order in which the tasks should be executed
    /// to ensure that all dependencies of a task are executed before the
    /// task itself.
    pub fn topological_order(&self) -> Vec<TaskId> {
        let mut visited = HashSet::new();
        let mut order = Vec::new();

        for i in 0..self.nodes.len() {
            visit(TaskId(i), &self.nodes, &mut visited, &mut order);
        }

        return order;

        fn visit(
            id: TaskId,
            nodes: &[TaskNode<'_>],
            visited: &mut HashSet<TaskId>,
            order: &mut Vec<TaskId>,
        ) {
            if !visited.insert(id) {
                return;
            }

            for dependency in nodes[id.0].dependencies.iter() {
                visit(dependency.task_id(), nodes, visited, order);
            }

            order.push(id);
        }
    }
}

/// Why a task graph could not be built. `E` is the [`PlatformResolver`]'s
/// error.
#[derive(Debug, Error, Diagnostic)]
pub enum TaskGraphError<E: std::error::Error + Diagnostic + 'static> {
    #[error(transparent)]
    MissingTask(#[from] MissingTaskError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UnrunnableTask(#[from] UnrunnableTaskError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    AmbiguousTask(AmbiguousTaskError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Disambiguation(DisambiguationError),

    /// The [`PlatformResolver`] failed for an environment the graph needs;
    /// see [`FindTaskError::PlatformResolution`].
    #[error(transparent)]
    #[diagnostic(transparent)]
    PlatformResolution(std::sync::Arc<E>),

    /// A command line given as one string does not split into words, e.g.
    /// because of an unclosed quote.
    #[error("could not split task, assuming non valid task")]
    InvalidTask,

    #[error("task '{0}' received more arguments than expected")]
    #[diagnostic(help("use `--` to separate task arguments from extra passthrough arguments"))]
    TooManyArguments(String),

    #[error(transparent)]
    MissingArgument(#[from] MissingArgError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    TemplateStringError(#[from] TemplateStringError),

    #[error("named argument '{0}' does not exist for task {1}")]
    UnknownArgument(String, String),

    #[error("Positional argument '{0}' found after named argument for task {1}")]
    PositionalAfterNamedArgument(String, String),

    #[error(transparent)]
    InvalidArgValue(#[from] InvalidArgValueError),
}

#[cfg(test)]
mod test {
    use assert_matches::assert_matches;
    use pixi_manifest::EnvironmentName;
    use rattler_conda_types::Subdir;

    use crate::{
        ManifestEnvironment, PreferExecutable, TaskGraph,
        step::join_args_with_single_quotes,
        testing::{TestError, manifest, search_for_test},
    };

    type TaskGraphError = crate::TaskGraphError<TestError>;

    struct TaskGraphTest<'a> {
        workspace_str: &'a str,
        run_args: Vec<&'a str>,
        platform: Option<pixi_manifest::PixiPlatform>,
        platform_name: Option<String>,
        environment_name: Option<EnvironmentName>,
        skip_deps: bool,
        prefer_executable: PreferExecutable,
        templated: bool,
    }

    impl<'a> TaskGraphTest<'a> {
        fn new(workspace_str: &'a str, run_args: &[&'a str]) -> Self {
            Self {
                workspace_str,
                run_args: run_args.to_vec(),
                platform: None,
                platform_name: None,
                environment_name: None,
                skip_deps: false,
                prefer_executable: PreferExecutable::TaskFirst,
                templated: false,
            }
        }

        fn platform(mut self, platform: Subdir) -> Self {
            self.platform = Some(pixi_manifest::PixiPlatform::from_subdir(platform));
            self
        }

        /// Pin the search to a declared workspace platform by name, like
        /// `pixi run --platform <name>` does.
        fn named_platform(mut self, name: &str) -> Self {
            self.platform_name = Some(name.to_string());
            self
        }

        fn environment(mut self, name: &str) -> Self {
            self.environment_name = Some(EnvironmentName::Named(name.to_string()));
            self
        }

        fn skip_deps(mut self) -> Self {
            self.skip_deps = true;
            self
        }

        #[expect(unused)]
        fn prefer_executable(mut self) -> Self {
            self.prefer_executable = PreferExecutable::Always;
            self
        }

        #[expect(unused)]
        fn templated(mut self) -> Self {
            self.templated = true;
            self
        }

        async fn build_graph(&self) -> Result<Vec<String>, TaskGraphError> {
            let project = manifest(self.workspace_str);
            let environment = self
                .environment_name
                .as_ref()
                .map(|name| ManifestEnvironment::named(&project, name).unwrap());
            let named_platform = self.platform_name.as_deref().map(|name| {
                let name = pixi_manifest::PixiPlatformName::try_from(name).unwrap();
                project
                    .value
                    .workspace
                    .platform_by_name(&name)
                    .expect("test workspace must declare the named platform")
            });
            let mut search_envs = search_for_test(
                &project,
                environment,
                named_platform.or(self.platform.as_ref()),
            );

            let graph = TaskGraph::from_cmd_args(
                &mut search_envs,
                self.run_args.iter().map(|arg| arg.to_string()).collect(),
                self.skip_deps,
                self.prefer_executable,
                self.templated,
            )
            .await?;

            let commands = graph
                .topological_order()
                .into_iter()
                .map(|task_id| &graph[task_id])
                .filter_map(|task| {
                    let context = pixi_manifest::task::TaskRenderContext {
                        platform: search_envs.search_platform_for(&task.run_environment),
                        environment_name: task.run_environment.name(),
                        manifest_path: Some(&project.provenance.path),
                        args: task.args.as_ref(),
                        init_cwd: None,
                    };
                    task.full_command(&context).ok().flatten()
                })
                .collect();
            drop(search_envs);

            Ok(commands)
        }

        async fn commands_in_order(&self) -> Vec<String> {
            self.build_graph().await.unwrap()
        }

        async fn expect_error(&self) -> TaskGraphError {
            self.build_graph().await.unwrap_err()
        }
    }

    /// A name that matches a task defined in *another* environment must not
    /// fall through to "execute as a shell command" (which reports a
    /// confusing "command not found") -- it errors, pointing at the
    /// environments that define the task.
    #[tokio::test]
    async fn test_task_in_other_environment_is_not_treated_as_executable() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [feature.test.tasks]
        test = "pytest"

        [feature.prod.tasks]
        run = "python start.py"

        [environments]
        test = ["test"]
        prod = ["prod"]
    "#;
        let err = TaskGraphTest::new(workspace_str, &["test"])
            .environment("prod")
            .expect_error()
            .await;
        assert_matches!(err, TaskGraphError::UnrunnableTask(err) => {
            assert_eq!(err.task_name.as_str(), "test");
            assert_eq!(
                err.environments.iter().map(|e| e.as_str()).collect::<Vec<_>>(),
                vec!["test"]
            );
        });
    }

    /// The platform axis of the same guard: a task defined only for another
    /// *platform* must also surface as an `UnrunnableTask` carrying the pinned
    /// platform, rather than falling through to a shell command.
    #[tokio::test]
    async fn test_task_on_other_platform_reports_pinned_platform() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64"]

        [target.osx-64.tasks]
        mac-only = "echo mac"
    "#;
        let err = TaskGraphTest::new(workspace_str, &["mac-only"])
            .platform(Subdir::Linux64)
            .expect_error()
            .await;
        assert_matches!(err, TaskGraphError::UnrunnableTask(err) => {
            assert_eq!(err.task_name.as_str(), "mac-only");
            assert_eq!(err.platform.as_ref().map(|p| p.as_str()), Some("linux-64"));
            assert_eq!(
                err.environments.iter().map(|e| e.as_str()).collect::<Vec<_>>(),
                vec!["default"]
            );
        });
    }

    #[tokio::test]
    async fn test_ordered_commands() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [tasks]
        root = "echo root"
        task1 = { cmd = "echo task1", depends-on = ["root"] }
        task2 = { cmd = "echo task2", depends-on = ["root"] }
        top = { cmd = "echo top", depends-on = ["task1", "task2"] }
    "#;
        let run_args = &["top", "--test"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(
            commands,
            vec!["echo root", "echo task1", "echo task2", "echo top '--test'"]
        );
    }

    #[tokio::test]
    async fn test_cycle_ordered_commands() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [tasks]
        root = { cmd = "echo root", depends-on = ["task1"] }
        task1 = { cmd = "echo task1", depends-on = ["root"] }
        task2 = { cmd = "echo task2", depends-on = ["root"] }
        top = { cmd = "echo top", depends-on = ["task1", "task2"] }
    "#;
        let run_args = &["top"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(
            commands,
            vec!["echo root", "echo task1", "echo task2", "echo top"]
        );
    }

    #[tokio::test]
    async fn test_platform_ordered_commands() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [tasks]
        root = "echo root"
        task1 = { cmd = "echo task1", depends-on = ["root"] }
        task2 = { cmd = "echo task2", depends-on = ["root"] }
        top = { cmd = "echo top", depends-on = ["task1", "task2"] }

        [target.linux-64.tasks]
        root = { cmd = "echo linux", depends-on = ["task1"] }
    "#;
        let run_args = &["top"];

        // Linux should give hello linux
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .platform(Subdir::Linux64)
            .commands_in_order()
            .await;
        assert_eq!(
            commands,
            vec!["echo linux", "echo task1", "echo task2", "echo top"]
        );

        // On other platforms we should get echo root
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .platform(Subdir::OsxArm64)
            .commands_in_order()
            .await;
        assert_eq!(
            commands,
            vec!["echo root", "echo task1", "echo task2", "echo top"]
        );
    }

    #[tokio::test]
    async fn test_custom_command() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64", "linux-riscv64"]
    "#;
        let run_args = &["echo bla"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo bla"]);
    }

    #[tokio::test]
    async fn test_multi_env() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = ["conda-forge"]
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [feature.build.tasks]
        build = "echo build"

        [environments]
        build = ["build"]
    "#;
        let run_args = &["build"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo build"]);
    }

    #[tokio::test]
    async fn test_multi_env_default() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [tasks]
        start = "hello world"

        [feature.build.tasks]
        build = "echo build"

        [environments]
        build = ["build"]
    "#;
        let run_args = &["start"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["hello world"]);
    }

    #[tokio::test]
    async fn test_cross_env_task_dependency() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [tasks]
        train = "python train.py"
        test = "python test.py"
        start = { depends-on = ["train", "test"] }

        [feature.cuda.tasks]
        train = "python train.py --cuda"
        test = "python test.py --cuda"

        [environments]
        cuda = ["cuda"]

    "#;
        let run_args = &["start"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .environment("cuda")
            .commands_in_order()
            .await;
        assert_eq!(
            commands,
            vec!["python train.py --cuda", "python test.py --cuda"]
        );
    }

    #[tokio::test]
    async fn test_multi_env_defaults() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64"]

        [tasks]
        foo = "echo foo"
        foobar = { cmd = "echo bar", depends-on = ["foo"] }

        [feature.build.tasks]
        build = "echo build"

        [environments]
        build = ["build"]
    "#;
        let run_args = &["foobar"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo foo", "echo bar"]);
    }

    #[tokio::test]
    async fn test_multi_env_defaults_ambiguity() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64", "linux-riscv64"]

        [tasks]
        foo = "echo foo"
        foobar = { cmd = "echo bar", depends-on = ["foo"] }

        [feature.build.tasks]
        build = "echo build"
        foo = "echo foo abmiguity"

        [environments]
        build = ["build"]
    "#;
        let run_args = &["foobar"];

        // As foo is really ambiguous it should error
        let error = TaskGraphTest::new(workspace_str, run_args)
            .expect_error()
            .await;
        assert_matches!(error, TaskGraphError::AmbiguousTask(_));
    }

    #[tokio::test]
    async fn test_skip_deps() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64", "linux-riscv64"]

        [tasks]
        foo = "echo foo"
        bar = { cmd = "echo bar", depends-on = ["foo"] }
    "#;
        let run_args = &["bar"];
        let with_skip = TaskGraphTest::new(workspace_str, run_args)
            .skip_deps()
            .commands_in_order()
            .await;
        assert_eq!(with_skip, vec!["echo bar"]);

        let without_skip = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(without_skip, vec!["echo foo", "echo bar"]);
    }

    /// Regression test for https://github.com/prefix-dev/pixi/issues/5054
    ///
    /// Verifies that backslashes in CLI arguments are preserved correctly.
    #[test]
    fn test_backslash_escaping_issue_5054() {
        // Backslashes should be preserved using single quotes
        let args = ["echo", r"test\ntest"];
        let result = join_args_with_single_quotes(args.iter().copied());
        assert_eq!(result, r#"'echo' 'test\ntest'"#);

        // JSON with escaped quotes should use single quotes
        let json_args = ["python", "-c", "print(1)", r#"{"a": "b\"c"}"#];
        let json_result = join_args_with_single_quotes(json_args.iter().copied());
        assert_eq!(json_result, r#"'python' '-c' 'print(1)' '{"a": "b\"c"}'"#);

        // Single quotes in arguments: 'it'"'"'s' (end quote, quoted quote, start quote)
        let quote_args = ["echo", "it's"];
        let quote_result = join_args_with_single_quotes(quote_args.iter().copied());
        assert_eq!(quote_result, r#"'echo' 'it'"'"'s'"#);
    }

    /// Regression test for https://github.com/prefix-dev/pixi/issues/5478
    ///
    /// Verifies that `pixi run echo '{{ hello }}'` does not fail when
    /// templating is disabled (the default for CLI commands).
    #[tokio::test]
    async fn test_custom_command_with_braces_no_template() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64", "linux-riscv64"]
        "#;

        let project = manifest(workspace_str);

        let mut search_envs = search_for_test(&project, None, None);

        // Without --templated, {{ hello }} should pass through as-is.
        // Multiple args simulate how the shell + clap deliver them:
        //   pixi run echo '{{ hello }}'
        // becomes args = ["echo", "{{ hello }}"]
        let graph = TaskGraph::from_cmd_args(
            &mut search_envs,
            vec!["echo".to_string(), "{{ hello }}".to_string()],
            false,
            PreferExecutable::TaskFirst,
            false,
        )
        .await
        .expect("should not fail with braces when templating is disabled");

        let order = graph.topological_order();
        assert_eq!(order.len(), 1);
        let task = &graph[order[0]];
        let context = pixi_manifest::task::TaskRenderContext {
            platform: search_envs.search_platform_for(&task.run_environment),
            environment_name: task.run_environment.name(),
            manifest_path: Some(&project.provenance.path),
            args: task.args.as_ref(),
            init_cwd: None,
        };
        let cmd = task
            .task
            .as_single_command(&context)
            .expect("should not fail")
            .expect("should have a command");
        assert!(cmd.contains("{{ hello }}"));
    }

    /// Verifies that `pixi run --templated echo '{{ pixi.platform }}'`
    /// renders template variables.
    #[tokio::test]
    async fn test_custom_command_with_templated_flag() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64", "linux-riscv64"]
        "#;

        let project = manifest(workspace_str);

        let mut search_envs = search_for_test(&project, None, None);

        // With --templated, {{ pixi.platform }} should be rendered.
        // Multiple args simulate how the shell + clap deliver them:
        //   pixi run --templated echo '{{ pixi.platform }}'
        // becomes args = ["echo", "{{ pixi.platform }}"]
        let graph = TaskGraph::from_cmd_args(
            &mut search_envs,
            vec!["echo".to_string(), "{{ pixi.platform }}".to_string()],
            false,
            PreferExecutable::TaskFirst,
            true,
        )
        .await
        .expect("should succeed with valid template variable");

        let order = graph.topological_order();
        let task = &graph[order[0]];
        let context = pixi_manifest::task::TaskRenderContext {
            platform: search_envs.search_platform_for(&task.run_environment),
            environment_name: task.run_environment.name(),
            manifest_path: Some(&project.provenance.path),
            args: task.args.as_ref(),
            init_cwd: None,
        };
        let cmd = task
            .task
            .as_single_command(&context)
            .expect("should render successfully")
            .expect("should have a command");
        // The platform should be resolved, not the raw template
        assert!(!cmd.contains("{{"));
    }

    #[tokio::test]
    async fn test_choices_valid_value() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build", "debug"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo debug"]);
    }

    #[tokio::test]
    async fn test_choices_invalid_value() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build", "profile"];
        let error = TaskGraphTest::new(workspace_str, run_args)
            .expect_error()
            .await;
        assert_matches!(error, TaskGraphError::InvalidArgValue(err) => {
            assert_eq!(err.arg, "target");
            assert_eq!(err.task, "build");
            assert_eq!(err.value, "profile");
            assert_eq!(err.choices, "debug, release");
        });
    }

    #[tokio::test]
    async fn test_choices_missing_value() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build"];
        let error = TaskGraphTest::new(workspace_str, run_args)
            .expect_error()
            .await;
        assert_matches!(error, TaskGraphError::MissingArgument(err) => {
            assert_eq!(err.arg, "target");
            assert_eq!(err.task, "build");
            assert_eq!(err.choices, Some("debug, release".to_string()));
        });
    }

    #[tokio::test]
    async fn test_choices_with_valid_default() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]
        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", default = "debug", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo debug"]);
    }

    #[tokio::test]
    async fn test_prefer_executable_always() {
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks]
        foo = "echo from-task"
        "#;

        let project = manifest(workspace_str);

        let mut search_envs = search_for_test(&project, None, None);

        let graph = TaskGraph::from_cmd_args(
            &mut search_envs,
            vec!["foo".to_string()],
            false,
            PreferExecutable::Always,
            false,
        )
        .await
        .expect("graph should be created");

        // When PreferExecutable::Always is used, we should not resolve the command
        // as a task, even if a task with that name exists.
        let order = graph.topological_order();
        assert_eq!(order.len(), 1);
        let task = &graph[order[0]];
        assert!(task.name.is_none());
    }

    #[tokio::test]
    async fn test_double_dash_separator_with_typed_args() {
        // pixi run build release -- --verbose
        // "release" fills the typed arg; "--verbose" is forwarded to the command.
        // `--` can appear anywhere after the task name for tasks with typed args.
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build", "release", "--", "--verbose"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo release '--verbose'"]);
    }

    #[tokio::test]
    async fn test_double_dash_with_defaults_only() {
        // pixi run build -- --verbose
        // No typed arg value provided; default "debug" is used; "--verbose" is appended
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", default = "debug", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build", "--", "--verbose"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo debug '--verbose'"]);
    }

    #[tokio::test]
    async fn test_double_dash_with_free_form_args() {
        // Task has NO typed args. `--` only acts as a separator when it is the
        // first arg after the task name. Here "arg1" comes first, so `--` is
        // passed through verbatim to the underlying command.
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.mytask]
        cmd = "echo"
    "#;
        let run_args = &["mytask", "arg1", "--", "arg2"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo 'arg1' '--' 'arg2'"]);
    }

    #[tokio::test]
    async fn test_double_dash_first_with_free_form_args() {
        // Task has NO typed args. `--` is the first arg after the task name, so
        // it is consumed by pixi and the remaining args are forwarded.
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.mytask]
        cmd = "echo"
    "#;
        let run_args = &["mytask", "--", "arg1", "arg2"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo 'arg1' 'arg2'"]);
    }

    #[tokio::test]
    async fn test_double_dash_custom_command_preserved() {
        // Custom commands (no pixi task found) pass `--` through verbatim.
        // e.g. `pixi run git log -- somefile`
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]
    "#;
        let run_args = &["git", "log", "--", "somefile"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["'git' 'log' '--' 'somefile'"]);
    }

    #[tokio::test]
    async fn test_double_dash_no_extra_args() {
        // Trailing "--" with nothing after it, and `--` is the first arg after
        // the task name, so it is consumed. Task uses its default value.
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.build]
        cmd = "echo {{ target }}"
        args = [{ arg = "target", default = "debug", choices = ["debug", "release"] }]
    "#;
        let run_args = &["build", "--"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo debug"]);
    }

    #[tokio::test]
    async fn test_double_dash_prefix_not_separator() {
        // `--verbose` is NOT the `--` separator — only the exact token `--`
        // (with a space after it) is recognised. A flag like `--verbose` as the
        // first arg is forwarded to the underlying command unchanged.
        let workspace_str = r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = ["linux-64"]

        [tasks.mytask]
        cmd = "echo"
    "#;
        let run_args = &["mytask", "--verbose"];
        let commands = TaskGraphTest::new(workspace_str, run_args)
            .commands_in_order()
            .await;
        assert_eq!(commands, vec!["echo '--verbose'"]);
    }

    /// `{{ pixi.platform }}` renders the platform the search was pinned to
    /// (https://github.com/prefix-dev/pixi/issues/6773).
    #[tokio::test]
    async fn test_platform_template_renders_pinned_custom_platform() {
        let current = Subdir::current().unwrap_or(Subdir::NoArch);
        let workspace_str = format!(
            r#"
        [workspace]
        name = "pixi"
        channels = []
        platforms = [
            {{ name = "generic", subdir = "{current}" }},
            {{ name = "local", subdir = "{current}", cuda = "12" }},
        ]

        [tasks]
        which-platform = "echo {{{{ pixi.platform }}}}"
        "#
        );

        // Pinned to `local`, like `pixi run --platform local`.
        let commands = TaskGraphTest::new(&workspace_str, &["which-platform"])
            .named_platform("local")
            .build_graph()
            .await
            .unwrap();
        assert_eq!(commands, vec!["echo local"]);

        // Unpinned: the host's best declared platform is `generic` (declared
        // first, no extra virtual packages), so that is what renders.
        let commands = TaskGraphTest::new(&workspace_str, &["which-platform"])
            .build_graph()
            .await
            .unwrap();
        assert_eq!(commands, vec!["echo generic"]);
    }
}
