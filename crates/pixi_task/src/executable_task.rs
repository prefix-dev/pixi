use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    fmt::{Display, Formatter},
    path::PathBuf,
};

use fs_err::tokio as tokio_fs;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_consts::consts;
use pixi_core::{
    Workspace,
    activation::{ActivationError, CurrentEnvVarBehavior},
    workspace::get_activated_environment_variables,
    workspace::{Environment, HasWorkspaceRef},
};
use pixi_manifest::{
    PixiPlatform, Task, TaskName,
    task::{ArgValues, TemplateStringError},
};
use pixi_progress::await_in_progress;
use pixi_task_runner::{InvalidWorkingDirectory, ParseScriptError, RunOutput, StepError, TaskStep};
use pixi_utils::atomic_write::atomic_write;
use rattler_lock::LockFile;
use thiserror::Error;

use crate::task_hash::{InputHashesError, NameHash, TaskCache, TaskHash};
use pixi_task_resolve::{TaskGraph, TaskId, render_script};

#[derive(Debug, Error, Diagnostic)]
#[error("The task failed to parse")]
pub enum FailedToParseShellScript {
    #[error(transparent)]
    ParseError(#[from] ParseScriptError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ArgumentReplacement(#[from] TemplateStringError),
}

#[derive(Debug, Error, Diagnostic)]
pub enum TaskExecutionError {
    #[error(transparent)]
    InvalidWorkingDirectory(#[from] InvalidWorkingDirectory),

    #[error(transparent)]
    FailedToParseShellScript(#[from] FailedToParseShellScript),
}

impl From<StepError> for TaskExecutionError {
    fn from(error: StepError) -> Self {
        match error {
            StepError::InvalidWorkingDirectory(error) => error.into(),
            StepError::ParseScript(error) => FailedToParseShellScript::from(error).into(),
        }
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum CacheUpdateError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    TaskHashError(#[from] InputHashesError),

    #[error("failed to serialize cache")]
    Serialization(#[from] serde_json::Error),
}

fn format_globs(globs: &[String]) -> String {
    globs.iter().map(|g| format!("`{g}`")).join(", ")
}

#[derive(Debug, Error, Diagnostic)]
pub enum MissingTaskFilesError {
    #[error("no files matched the input globs for task '{task}': {}", format_globs(.globs))]
    Inputs { task: String, globs: Vec<String> },

    #[error("no files matched the output globs for task '{task}': {}", format_globs(.globs))]
    Outputs { task: String, globs: Vec<String> },

    #[error(
        "no files matched the input globs ({}) or output globs ({}) for task '{task}'",
        format_globs(.inputs),
        format_globs(.outputs),
    )]
    InputsAndOutputs {
        task: String,
        inputs: Vec<String>,
        outputs: Vec<String>,
    },
}

pub enum CanSkip {
    Yes,
    No(Option<TaskHash>),
}

/// A task that contains enough information to be able to execute it. The
/// lifetime `'p` refers to the lifetime of the project that contains the
/// tasks.
#[derive(Clone, Debug)]
pub struct ExecutableTask<'p, 's> {
    pub workspace: &'p Workspace,
    pub name: Option<TaskName>,
    pub task: Cow<'p, Task>,
    pub run_environment: Environment<'p>,
    pub args: ArgValues,
    pub init_cwd: Option<PathBuf>,
    /// The platform selected for this task's environment.
    pub platform: &'s PixiPlatform,
}

impl<'p, 's> ExecutableTask<'p, 's> {
    /// Constructs a new executable task from a node of a task graph resolved
    /// from `workspace`'s manifest.
    pub fn from_task_graph(
        workspace: &'p Workspace,
        task_graph: &TaskGraph<'p>,
        task_id: TaskId,
        init_cwd: Option<PathBuf>,
        platform: &'s PixiPlatform,
    ) -> Self {
        let node = &task_graph[task_id];

        Self {
            workspace,
            name: node.name.clone(),
            task: node.task.clone(),
            run_environment: workspace
                .environment(node.run_environment.name())
                .expect("the task graph was resolved from this workspace's manifest"),
            args: node.args.clone().unwrap_or_default(),
            init_cwd,
            platform,
        }
    }

    /// Returns the name of the task or `None` if this is an anonymous task.
    pub fn name(&self) -> Option<&str> {
        self.name.as_ref().map(|name| name.as_str())
    }

    /// Returns the task description from the project.
    pub fn task(&self) -> &Task {
        self.task.as_ref()
    }

    /// Returns the project in which this task is defined.
    pub fn project(&self) -> &'p Workspace {
        self.workspace
    }

    pub fn args(&self) -> &ArgValues {
        &self.args
    }

    /// Creates a properly populated `TaskRenderContext` for this task.
    ///
    /// This includes the platform, environment name, manifest path, and arguments.
    pub fn render_context(&self) -> pixi_manifest::task::TaskRenderContext<'_> {
        pixi_manifest::task::TaskRenderContext {
            platform: Some(self.platform),
            environment_name: self.run_environment.name(),
            manifest_path: Some(&self.workspace.workspace.provenance.path),
            args: Some(&self.args),
            init_cwd: self.init_cwd.as_deref(),
        }
    }

    /// Returns the task as the script `deno_task_shell` runs, as
    /// [`render_script`] renders it.
    fn as_script(&self) -> Result<Option<String>, FailedToParseShellScript> {
        render_script(&self.task, &self.render_context())
            .map_err(FailedToParseShellScript::ArgumentReplacement)
    }

    /// Returns the task resolved into a step that runs without the
    /// workspace, or `None` if the task does not run a command, like an alias.
    pub fn to_step(&self) -> Result<Option<TaskStep>, FailedToParseShellScript> {
        Ok(self.as_script()?.map(|script| TaskStep {
            name: self.name.as_ref().map(|name| name.as_str().to_string()),
            environment: self.run_environment.name().as_str().to_string(),
            script,
            cwd: self.task.working_directory().map(Into::into),
            clean_env: self.task.clean_env(),
        }))
    }

    /// Returns the working directory for this task.
    pub fn working_directory(&self) -> Result<PathBuf, InvalidWorkingDirectory> {
        pixi_task_runner::working_directory(self.workspace.root(), self.task.working_directory())
    }

    /// Returns the full command that should be executed for this task. This
    /// includes any additional arguments that should be passed to the
    /// command.
    ///
    /// This function returns `None` if the task does not define a command to
    /// execute. This is the case for alias only commands.
    pub fn full_command(&self) -> Result<Option<String>, TemplateStringError> {
        let context = self.render_context();
        let original_cmd = self
            .task
            .as_single_command(&context)?
            .map(|c| c.into_owned());

        if let Some(mut cmd) = original_cmd {
            let extra = self.args.extra_args();
            if !extra.is_empty() {
                cmd.push(' ');
                cmd.push_str(&extra.join(" "));
            }
            Ok(Some(cmd))
        } else {
            Ok(None)
        }
    }

    /// Returns an object that implements [`Display`] which outputs the command
    /// of the wrapped task.
    pub fn display_command(&self) -> impl Display + '_ {
        ExecutableTaskConsoleDisplay { task: self }
    }

    /// Executes the task and capture its output.
    pub async fn execute_with_pipes(
        &self,
        command_env: &HashMap<OsString, OsString>,
        input: Option<&[u8]>,
    ) -> Result<RunOutput, TaskExecutionError> {
        let Some(step) = self.to_step()? else {
            return Ok(RunOutput::default());
        };
        Ok(step
            .execute_with_pipes(self.workspace.root(), command_env.clone(), input)
            .await?)
    }

    /// Compute the post-run task hash by updating inputs and outputs.
    /// This does not emit any warnings; it only reflects the current filesystem state.
    pub async fn compute_post_run_hash(
        &self,
        lock_file: &LockFile,
        previous_hash: Option<TaskHash>,
    ) -> Result<Option<TaskHash>, InputHashesError> {
        // Start from provided hash if available, otherwise from current task state.
        // If neither is available, create a minimal hash so we can report warnings
        // and make a consistent caching decision.
        let mut hash = if let Some(hash) = previous_hash {
            hash
        } else if let Some(hash) = TaskHash::from_task(self, lock_file).await? {
            hash
        } else {
            TaskHash {
                command: self.full_command().ok().flatten(),
                inputs: None,
                outputs: None,
                environment: pixi_core::environment::EnvironmentHash::from_environment(
                    &self.run_environment,
                    &std::collections::HashMap::new(),
                    lock_file,
                    self.platform,
                ),
            }
        };

        // Update inputs/outputs based on the current filesystem
        hash.update_output(self).await?;
        hash.update_input(self).await?;
        Ok(Some(hash))
    }

    fn missing_globs(&self, post_hash: &TaskHash) -> (Vec<String>, Vec<String>) {
        let Some(exe) = self.task().as_execute() else {
            return (Vec::new(), Vec::new());
        };
        let render = |patterns: Option<&pixi_manifest::task::GlobPatterns>, present: bool| {
            if present {
                return Vec::new();
            }
            patterns
                .map(|p| {
                    p.render(&self.render_context())
                        .unwrap_or_default()
                        .into_iter()
                        .map(|g| g.inner().to_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        (
            render(exe.inputs.as_ref(), post_hash.inputs.is_some()),
            render(exe.outputs.as_ref(), post_hash.outputs.is_some()),
        )
    }

    /// Emit warnings for missing input/output globs given a computed hash.
    pub fn warn_on_missing_globs(&self, post_hash: &TaskHash) {
        let (inputs, outputs) = self.missing_globs(post_hash);

        if !outputs.is_empty() {
            tracing::warn!(
                "No files matched the output globs for task '{}'",
                self.name().unwrap_or_default()
            );
            tracing::warn!("Output globs: {}", format_globs(&outputs));
        }

        if !inputs.is_empty() {
            tracing::warn!(
                "No files matched the input globs for task '{}'",
                self.name().unwrap_or_default()
            );
            tracing::warn!("Input globs: {}", format_globs(&inputs));
        }
    }

    /// Return an error if any configured input or output globs matched no files.
    pub fn check_missing_globs(&self, post_hash: &TaskHash) -> Result<(), MissingTaskFilesError> {
        let (inputs, outputs) = self.missing_globs(post_hash);
        let task = self.name().unwrap_or_default().to_string();
        match (inputs.is_empty(), outputs.is_empty()) {
            (true, true) => Ok(()),
            (false, true) => Err(MissingTaskFilesError::Inputs {
                task,
                globs: inputs,
            }),
            (true, false) => Err(MissingTaskFilesError::Outputs {
                task,
                globs: outputs,
            }),
            (false, false) => Err(MissingTaskFilesError::InputsAndOutputs {
                task,
                inputs,
                outputs,
            }),
        }
    }

    /// We store the hashes of the inputs and the outputs of the task in a file
    /// in the cache. The current name is something like
    /// `run_environment-task_name.json`.
    pub(crate) fn cache_name(&self, args_cache: Option<NameHash>) -> String {
        format!(
            "{}-{}-{}.json",
            self.run_environment.name(),
            self.name().unwrap_or("default"),
            args_cache
                .map(|hash| hash.to_string())
                .unwrap_or("".to_string())
        )
    }

    /// Checks if the task can be skipped. If the task can be skipped, it
    /// returns `CanSkip::Yes`. If the task cannot be skipped, it returns
    /// `CanSkip::No` and includes the hash of the task that caused the task
    /// to not be skipped - we can use this later to update the cache file
    /// quickly.
    pub async fn can_skip(&self, lock_file: &LockFile) -> Result<CanSkip, std::io::Error> {
        tracing::info!("Checking if task can be skipped");
        let args_hash = TaskHash::task_args_hash(self).unwrap_or_default();
        let cache_name = self.cache_name(args_hash);
        let cache_file = self.project().task_cache_folder().join(cache_name);
        let cache = match tokio_fs::read_to_string(&cache_file).await {
            Ok(cache) => cache,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CanSkip::No(None));
            }
            Err(err) => return Err(err),
        };
        let cache: TaskCache = match serde_json::from_str(&cache) {
            Ok(cache) => cache,
            Err(err) => {
                // A truncated or corrupt cache is a miss, not a hard failure.
                // Disk-full writes have left zero-byte files that then
                // blocked every later `pixi run` with a generic JSON EOF.
                tracing::warn!(
                    path = %cache_file.display(),
                    error = %err,
                    "ignoring corrupt task-cache entry"
                );
                // Leave the rejected entry in place until a successful run
                // replaces it. Removing it here could unlink a valid entry
                // concurrently written after this process read the bad bytes.
                return Ok(CanSkip::No(None));
            }
        };
        let hash = TaskHash::from_task(self, lock_file).await;
        if let Ok(Some(hash)) = hash {
            if hash.computation_hash() != cache.hash {
                return Ok(CanSkip::No(Some(hash)));
            } else {
                return Ok(CanSkip::Yes);
            }
        }
        Ok(CanSkip::No(None))
    }

    /// Saves the cache of the task using the provided post-run hash.
    /// If the task has no inputs or outputs (hash is None), it will not save the cache.
    pub async fn save_cache(
        &self,
        post_run_hash: Option<TaskHash>,
    ) -> Result<(), CacheUpdateError> {
        let execute = if let Some(task) = self.task().as_execute() {
            task
        } else {
            // Don't save cache for non-execute tasks
            return Ok(());
        };

        let task_cache_folder = self.project().task_cache_folder();
        let args_cache = TaskHash::task_args_hash(self)?;
        let cache_file = task_cache_folder.join(self.cache_name(args_cache));

        // Use the post-run hash provided by the caller
        let new_hash = match post_run_hash {
            Some(hash) => hash,
            None => return Ok(()),
        };

        // If any configured globs (inputs or outputs) did not match, do not create a cache entry
        let outputs_unmatched = execute.outputs.is_some() && new_hash.outputs.is_none();
        let inputs_unmatched = execute.inputs.is_some() && new_hash.inputs.is_none();
        if outputs_unmatched || inputs_unmatched {
            return Ok(());
        }

        tokio::fs::create_dir_all(&task_cache_folder).await?;
        let cache = TaskCache {
            hash: new_hash.computation_hash(),
        };
        Ok(atomic_write(&cache_file, serde_json::to_string(&cache)?).await?)
    }
}

/// A helper object that implements [`Display`] to display (with ascii color)
/// the command of the task.
struct ExecutableTaskConsoleDisplay<'p, 's, 't> {
    task: &'t ExecutableTask<'p, 's>,
}

impl Display for ExecutableTaskConsoleDisplay<'_, '_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let context = self.task.render_context();
        match self.task.task.as_single_command(&context) {
            Ok(command) => {
                write!(
                    f,
                    "{}",
                    consts::TASK_STYLE
                        .apply_to(command.as_deref().unwrap_or("<alias>"))
                        .bold()
                )?;
                let extra = self.task.args.extra_args();
                if !extra.is_empty() {
                    write!(
                        f,
                        " {}",
                        consts::TASK_STYLE.apply_to(extra.iter().format(" "))
                    )?;
                }
                Ok(())
            }
            Err(err) => {
                write!(
                    f,
                    "{}",
                    consts::TASK_ERROR_STYLE.apply_to(err.get_source()).bold()
                )
            }
        }
    }
}
/// Determine the environment variables to use when executing a command. The
/// method combines the activation environment with the system environment
/// variables.
///
/// `platform` selects which `[target.*]` activation applies.
pub async fn get_task_env(
    environment: &Environment<'_>,
    platform: &PixiPlatform,
    clean_env: bool,
    lock_file: Option<&LockFile>,
    force_activate: bool,
    experimental_cache: bool,
) -> Result<HashMap<String, String>, ActivationError> {
    // Get environment variables from the activation
    let env_var_behavior = if clean_env {
        CurrentEnvVarBehavior::Clean
    } else {
        CurrentEnvVarBehavior::Include
    };
    let mut activation_env = await_in_progress("activating environment", |_| {
        get_activated_environment_variables(
            environment.workspace().env_vars(),
            environment,
            platform,
            env_var_behavior,
            lock_file,
            force_activate,
            experimental_cache,
        )
    })
    .await?
    .clone();

    // Add the current working directory to the environment
    if let Ok(init_cwd) = std::env::current_dir() {
        activation_env.insert(
            "INIT_CWD".to_string(),
            init_cwd.to_string_lossy().to_string(),
        );
    } else {
        tracing::warn!("Failed to get the current working directory for INIT_CWD.");
    }

    // Concatenate with the system environment variables
    Ok(activation_env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_hash::ComputationHash;
    use pixi_manifest::task::ArgValues;
    use std::path::Path;

    #[test]
    fn empty_task_cache_json_is_a_parse_error() {
        let err = serde_json::from_str::<TaskCache>("").expect_err("empty cache must not parse");
        assert!(
            err.to_string().to_ascii_lowercase().contains("eof") || err.is_eof(),
            "expected an EOF-class parse error, got {err}"
        );
    }

    #[test]
    fn valid_task_cache_json_roundtrips() {
        let cache = TaskCache {
            hash: ComputationHash::from("abc123".to_string()),
        };
        let encoded = serde_json::to_string(&cache).expect("encode");
        let decoded: TaskCache = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded.hash, cache.hash);
    }

    #[tokio::test]
    async fn can_skip_treats_empty_cache_file_as_miss_without_unlinking_it() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = workspace_at(tmp.path(), "repro = { cmd = \"echo task-ran\" }");
        let task = task_from_snippet(&workspace, "repro");
        let args_hash = TaskHash::task_args_hash(&task).unwrap_or_default();
        let cache_file = workspace
            .task_cache_folder()
            .join(task.cache_name(args_hash));
        tokio::fs::create_dir_all(cache_file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&cache_file, "").await.unwrap();

        let result = task.can_skip(&LockFile::default()).await.unwrap();
        assert!(
            matches!(result, CanSkip::No(None)),
            "empty cache must be a miss"
        );
        assert!(
            cache_file.exists(),
            "leave the rejected entry for a successful run to replace atomically"
        );
    }

    #[tokio::test]
    async fn can_skip_treats_missing_cache_file_as_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = workspace_at(tmp.path(), "repro = { cmd = \"echo task-ran\" }");
        let task = task_from_snippet(&workspace, "repro");

        let result = task.can_skip(&LockFile::default()).await.unwrap();

        assert!(matches!(result, CanSkip::No(None)));
    }

    #[tokio::test]
    async fn save_cache_atomically_overwrites_existing_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = workspace_at(
            tmp.path(),
            "repro = { cmd = \"echo task-ran\", outputs = [\"output.txt\"] }",
        );
        let output = tmp.path().join("output.txt");
        tokio_fs::write(&output, "first").await.unwrap();
        let task = task_from_snippet(&workspace, "repro");
        let lock_file = LockFile::default();

        let first_hash = TaskHash::from_task(&task, &lock_file)
            .await
            .unwrap()
            .unwrap();
        task.save_cache(Some(first_hash)).await.unwrap();
        let cache_file = workspace
            .task_cache_folder()
            .join(task.cache_name(TaskHash::task_args_hash(&task).unwrap_or_default()));
        let first_cache: TaskCache =
            serde_json::from_str(&tokio_fs::read_to_string(&cache_file).await.unwrap()).unwrap();

        tokio_fs::write(&output, "second-version").await.unwrap();
        let second_hash = TaskHash::from_task(&task, &lock_file)
            .await
            .unwrap()
            .unwrap();
        let expected_hash = second_hash.computation_hash();
        task.save_cache(Some(second_hash)).await.unwrap();

        let second_cache: TaskCache =
            serde_json::from_str(&tokio_fs::read_to_string(&cache_file).await.unwrap()).unwrap();
        assert_ne!(first_cache.hash, second_cache.hash);
        assert_eq!(second_cache.hash, expected_hash);
        assert!(matches!(
            task.can_skip(&lock_file).await.unwrap(),
            CanSkip::Yes
        ));

        let mut entries = tokio_fs::read_dir(workspace.task_cache_folder())
            .await
            .unwrap();
        assert_eq!(
            entries.next_entry().await.unwrap().unwrap().path(),
            cache_file
        );
        assert!(entries.next_entry().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn check_missing_globs_reports_unmatched_inputs_and_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = workspace_at(
            tmp.path(),
            r#"
missing_in = { cmd = "echo hi", inputs = ["in.txt"] }
missing_out = { cmd = "echo hi", outputs = ["out.txt"] }
missing_both = { cmd = "echo hi", inputs = ["in.txt"], outputs = ["out.txt"] }
negated = { cmd = "echo hi", inputs = ["*.txt", "!ok.txt"] }
templated = { cmd = "echo hi", args = ["name"], inputs = ["{{ name }}.txt"] }
empty_globs = { cmd = "echo hi", inputs = [], outputs = [] }
present = { cmd = "echo hi", inputs = ["ok.txt"], outputs = ["ok.txt"] }
"#,
        );
        tokio_fs::write(tmp.path().join("ok.txt"), "ok")
            .await
            .unwrap();
        let lock_file = LockFile::default();

        for (name, expected) in [
            (
                "missing_in",
                "no files matched the input globs for task 'missing_in': `in.txt`",
            ),
            (
                "missing_out",
                "no files matched the output globs for task 'missing_out': `out.txt`",
            ),
            (
                "missing_both",
                "no files matched the input globs (`in.txt`) or output globs (`out.txt`) for task 'missing_both'",
            ),
            (
                "negated",
                "no files matched the input globs for task 'negated': `*.txt`, `!ok.txt`",
            ),
        ] {
            let task = task_from_snippet(&workspace, name);
            let hash = task
                .compute_post_run_hash(&lock_file, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                task.check_missing_globs(&hash).unwrap_err().to_string(),
                expected
            );
        }

        let mut templated = task_from_snippet(&workspace, "templated");
        templated.args = ArgValues::TypedArgs {
            args: vec![pixi_manifest::task::TypedArg {
                name: "name".to_string(),
                value: "missing".to_string(),
            }],
            extra: vec![],
        };
        let hash = templated
            .compute_post_run_hash(&lock_file, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            templated
                .check_missing_globs(&hash)
                .unwrap_err()
                .to_string(),
            "no files matched the input globs for task 'templated': `missing.txt`"
        );

        for name in ["empty_globs", "present"] {
            let task = task_from_snippet(&workspace, name);
            let hash = task
                .compute_post_run_hash(&lock_file, None)
                .await
                .unwrap()
                .unwrap();
            assert!(task.check_missing_globs(&hash).is_ok(), "{name}");
        }
    }

    const PROJECT_BOILERPLATE: &str = r#"
        [project]
        name = "foo"
        version = "0.1.0"
        channels = []
        # Required to run tests
        platforms = ["linux-64", "osx-64", "win-64", "osx-arm64", "linux-ppc64le", "linux-aarch64"]
        "#;

    #[test]
    fn test_as_script() {
        let file_contents = r#"
            [tasks]
            test = {cmd = "test", cwd = "tests", env = {FOO = "bar"}}
            "#;

        let workspace = Workspace::from_str(
            Path::new("pixi.toml"),
            &format!("{PROJECT_BOILERPLATE}\n{file_contents}"),
        )
        .unwrap();

        let task = workspace
            .default_environment()
            .task(&TaskName::from("test"), None)
            .unwrap();

        let executable_task = ExecutableTask {
            workspace: &workspace,
            name: Some("test".into()),
            task: Cow::Borrowed(task),
            run_environment: workspace.default_environment(),
            args: ArgValues::default(),
            init_cwd: None,
            platform: workspace
                .default_environment()
                .best_declared_platform()
                .unwrap(),
        };

        let script = executable_task.as_script().unwrap().unwrap();
        assert_eq!(script, "export \"FOO=bar\";\n\ntest");
    }

    /// Builds an [`ExecutableTask`] from a `[tasks]` snippet for use in tests.
    fn task_from_snippet<'w>(workspace: &'w Workspace, name: &str) -> ExecutableTask<'w, 'w> {
        let task = workspace
            .default_environment()
            .task(&TaskName::from(name), None)
            .unwrap();
        ExecutableTask {
            workspace,
            name: Some(name.into()),
            task: Cow::Borrowed(task),
            run_environment: workspace.default_environment(),
            args: ArgValues::default(),
            init_cwd: None,
            platform: workspace
                .default_environment()
                .best_declared_platform()
                .unwrap(),
        }
    }

    fn workspace_at(root: &Path, task_definition: &str) -> Workspace {
        let manifest = root.join("pixi.toml");
        let file_contents = format!("{PROJECT_BOILERPLATE}\n[tasks]\n{task_definition}\n");
        fs_err::write(&manifest, &file_contents).unwrap();
        Workspace::from_str(&manifest, &file_contents).unwrap()
    }

    #[tokio::test]
    async fn extra_args_preserve_quotes() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = workspace_at(tmp.path(), r#"say = "echo""#);
        let arguments = [
            "O'Reilly",
            r#"He said "it's fine""#,
            r"C:\Users\O'Reilly\file.txt",
            "a'; echo another command; echo 'b",
            "",
        ];
        let extra: Vec<String> = arguments.iter().map(|arg| (*arg).to_owned()).collect();
        for args in [
            ArgValues::FreeFormArgs(extra.clone()),
            ArgValues::TypedArgs {
                args: vec![],
                extra,
            },
        ] {
            let mut task = task_from_snippet(&workspace, "say");
            task.args = args;
            let output = task
                .execute_with_pipes(&HashMap::new(), None)
                .await
                .unwrap();
            assert_eq!(output.exit_code, 0);
            assert_eq!(output.stdout, format!("{}\n", arguments.join(" ")));
            assert_eq!(output.stderr, "");
        }
    }

    fn workspace_with(file_contents: &str) -> Workspace {
        Workspace::from_str(
            Path::new("pixi.toml"),
            &format!("{PROJECT_BOILERPLATE}\n{file_contents}"),
        )
        .unwrap()
    }

    /// Returns the script produced for a task whose body is `task_body`.
    ///
    /// `task_body` is the raw TOML value assigned to `test` under `[tasks]`,
    /// for example `r#""echo hello""#` for a plain string or a triple-quoted
    /// block for a multi-line task.
    fn script_for(task_body: &str) -> String {
        let workspace = workspace_with(&format!("[tasks]\ntest = {task_body}\n"));
        task_from_snippet(&workspace, "test")
            .as_script()
            .unwrap()
            .unwrap()
    }

    /// Parses `script` with `deno_task_shell` and returns how many top-level
    /// items it produced, panicking if parsing fails.
    fn parsed_item_count(script: &str) -> usize {
        deno_task_shell::parser::parse(script.trim())
            .expect("script must be parseable by deno_task_shell")
            .items
            .len()
    }

    /// Runs `script` through `deno_task_shell` and returns its exit code.
    async fn run_script(script: &str) -> i32 {
        let list = deno_task_shell::parser::parse(script.trim()).unwrap();
        deno_task_shell::execute(
            list,
            std::collections::HashMap::new(),
            std::env::current_dir().unwrap(),
            std::collections::HashMap::new(),
            Default::default(),
        )
        .await
    }

    #[test]
    fn test_as_script_single_line_passthrough() {
        let script = script_for(r#""echo hello""#);
        assert_eq!(script, "echo hello");
        assert_eq!(parsed_item_count(&script), 1);
    }

    #[test]
    fn test_as_script_multiline_passthrough() {
        let script = script_for(
            r#""""
echo hello
echo world
""""#,
        );
        assert_eq!(script, "echo hello\necho world");
        assert_eq!(parsed_item_count(&script), 2);
    }

    #[test]
    fn test_as_script_preserves_newlines_inside_quoted_arg() {
        // Newlines inside a double-quoted argument (e.g. a `python -c` block)
        // must stay part of the argument, not become command separators.
        let script = script_for(
            r#""""
python -c "import sys
print('hi')"
echo after
""""#,
        );
        assert_eq!(script, "python -c \"import sys\nprint('hi')\"\necho after");
        assert_eq!(parsed_item_count(&script), 2);
    }

    #[test]
    fn test_as_script_handles_comments_and_trailing_operators() {
        let script = script_for(
            r#""""
echo hello &&
echo world
echo piped |
cat
# comment

echo last
""""#,
        );
        assert_eq!(
            script,
            "echo hello &&\necho world\necho piped |\ncat\n# comment\n\necho last"
        );
        // `echo hello && echo world`, `echo piped | cat`, and `echo last`.
        // Comments are ignored by deno_task_shell's parser.
        assert_eq!(parsed_item_count(&script), 3);
    }

    #[test]
    fn test_as_script_backslash_line_continuation() {
        // Use TOML's literal multi-line string (`'''...'''`) so the backslash
        // survives TOML parsing and actually reaches the shell. Inside a
        // basic multi-line string (`"""..."""`) TOML itself would treat a
        // trailing backslash as a line continuation and drop it.
        let script = script_for(
            r#"'''
echo hello \
world
'''"#,
        );
        assert_eq!(script, "echo hello \\\nworld");
        // The two physical lines fuse into a single command.
        assert_eq!(parsed_item_count(&script), 1);
    }

    #[tokio::test]
    async fn test_multiline_continues_after_failure_by_default() {
        // Newlines are equivalent to `;` in `deno_task_shell`, so `false`
        // does not abort the script; `exit 0` wins.
        let script = script_for(
            r#""""
false
exit 0
""""#,
        );
        assert_eq!(run_script(&script).await, 0);
    }

    #[tokio::test]
    async fn test_multiline_user_set_e_enables_fail_fast() {
        // With `set -e` at the top of the body, `false` aborts before
        // `exit 0` can override the exit code.
        let script = script_for(
            r#""""
set -e
false
exit 0
""""#,
        );
        assert_ne!(run_script(&script).await, 0);
    }

    #[tokio::test]
    async fn test_get_task_env() {
        let file_contents = r#"
            [tasks]
            test = {cmd = "test", cwd = "tests", env = {FOO = "bar"}}
            "#;
        let workspace = Workspace::from_str(
            Path::new("pixi.toml"),
            &format!("{PROJECT_BOILERPLATE}\n{file_contents}"),
        )
        .unwrap();

        let environment = workspace.default_environment();
        let env = get_task_env(
            &environment,
            environment.best_declared_platform().unwrap(),
            false,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            env.get("INIT_CWD").unwrap(),
            &std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string()
        );
    }
}
