//! Runs resolved Pixi task steps with `deno_task_shell`.
//!
//! Resolving a task (choosing its environment, following `depends-on`,
//! rendering argument templates and platform-specific definitions) needs the
//! workspace manifest. Running it does not: a [`TaskStep`] is the outcome of
//! that resolution for one task, and this crate runs it the way `pixi run`
//! does, so anything holding a resolved step and an activated environment
//! runs tasks exactly like Pixi without depending on Pixi's workspace model.
//!
//! Steps are serializable, so the machine that resolves a task and the one
//! that runs it can differ. Activation stays with the caller: a step names
//! the environment it runs in and whether it asks for a clean environment,
//! and [`TaskStep::execute`] takes the activated variables as given.

use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
};

use deno_task_shell::{
    KillSignal, ShellCommand, ShellPipeWriter, ShellState, parser::SequentialList, pipe,
};
use miette::Diagnostic;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// One resolved task, ready to run in an activated environment.
///
/// The script is final: argument templates and the task's `env` are already
/// rendered into it, and the extra command-line arguments are appended,
/// quoted. Running a step therefore never consults the manifest again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct TaskStep {
    /// The task's name, or `None` for a command that is not a named task.
    pub name: Option<String>,
    /// The environment the step runs in, by name.
    pub environment: String,
    /// The script `deno_task_shell` runs.
    pub script: String,
    /// The task's `cwd` as authored: relative to the workspace root, or
    /// absolute. `None` runs in the workspace root.
    pub cwd: Option<PathBuf>,
    /// Whether the task asks for an environment without the caller's
    /// variables, as the task's `clean-env` says. The caller's activation
    /// applies it.
    pub clean_env: bool,
}

/// A step's script is not one `deno_task_shell` can parse.
#[derive(Debug, Error, Diagnostic)]
#[error("failed to parse shell script. Task: '{script}'")]
pub struct ParseScriptError {
    /// The script as it was given.
    pub script: String,
    #[source]
    pub source: anyhow::Error,
}

/// A step's working directory does not exist.
#[derive(Debug, Error, Diagnostic)]
#[error("invalid working directory '{path}'")]
pub struct InvalidWorkingDirectory {
    /// The `cwd` as the task authored it.
    pub path: String,
}

/// Why a step could not be started. A step that ran and failed is not an
/// error; its exit code says so.
#[derive(Debug, Error, Diagnostic)]
pub enum StepError {
    #[error(transparent)]
    InvalidWorkingDirectory(#[from] InvalidWorkingDirectory),

    #[error(transparent)]
    ParseScript(#[from] ParseScriptError),
}

/// What a step wrote, when its output is captured.
#[derive(Default, Debug)]
pub struct RunOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl TaskStep {
    /// Parses the step's script.
    ///
    /// # Errors
    /// Returns [`ParseScriptError`] when `deno_task_shell` cannot parse it.
    pub fn parse(&self) -> Result<SequentialList, ParseScriptError> {
        parse_script(&self.script)
    }

    /// The directory the step runs in, for a workspace rooted at
    /// `workspace_root`.
    ///
    /// # Errors
    /// Returns [`InvalidWorkingDirectory`] when a relative `cwd` names no
    /// directory under the root.
    pub fn working_directory(
        &self,
        workspace_root: &Path,
    ) -> Result<PathBuf, InvalidWorkingDirectory> {
        working_directory(workspace_root, self.cwd.as_deref())
    }

    /// Runs the step in `env`, the activated environment, forwarding
    /// `kill_signal` to every command it starts, and returns its exit code.
    ///
    /// `deno_task_shell` runs on the current thread, so this must be polled
    /// inside a [`tokio::task::LocalSet`].
    ///
    /// # Errors
    /// Returns [`StepError`] when the working directory does not exist or the
    /// script cannot be parsed; nothing ran then.
    pub async fn execute(
        &self,
        workspace_root: &Path,
        env: HashMap<OsString, OsString>,
        custom_commands: HashMap<String, Rc<dyn ShellCommand>>,
        kill_signal: KillSignal,
    ) -> Result<i32, StepError> {
        let script = self.parse()?;
        let cwd = self.working_directory(workspace_root)?;
        Ok(deno_task_shell::execute(script, env, cwd, custom_commands, kill_signal).await)
    }

    /// Runs the step in `env` with `input` as its standard input, and
    /// captures what it writes.
    ///
    /// # Errors
    /// As [`TaskStep::execute`].
    pub async fn execute_with_pipes(
        &self,
        workspace_root: &Path,
        env: HashMap<OsString, OsString>,
        input: Option<&[u8]>,
    ) -> Result<RunOutput, StepError> {
        let script = self.parse()?;
        let cwd = self.working_directory(workspace_root)?;
        let (stdin, mut stdin_writer) = pipe();
        if let Some(input) = input {
            stdin_writer
                .write_all(input)
                .expect("should be able to write to stdin");
        }
        // Without a writer the script sees the end of its input.
        drop(stdin_writer);
        let (stdout, stdout_handle) = output_writer_and_handle();
        let (stderr, stderr_handle) = output_writer_and_handle();
        let state = ShellState::new(env, cwd, Default::default(), Default::default());
        let exit_code =
            deno_task_shell::execute_with_pipes(script, state, stdin, stdout, stderr).await;
        Ok(RunOutput {
            exit_code,
            stdout: stdout_handle.await.expect("should be able to get stdout"),
            stderr: stderr_handle.await.expect("should be able to get stderr"),
        })
    }
}

/// Parses `script` the way a step's script is parsed.
///
/// # Errors
/// Returns [`ParseScriptError`] when `deno_task_shell` cannot parse it.
pub fn parse_script(script: &str) -> Result<SequentialList, ParseScriptError> {
    deno_task_shell::parser::parse(script.trim()).map_err(|source| ParseScriptError {
        script: script.to_string(),
        source: source.into(),
    })
}

/// The directory a task with the authored `cwd` runs in: an absolute `cwd`
/// as is, a relative one under `workspace_root`, and the root itself without
/// one.
///
/// # Errors
/// Returns [`InvalidWorkingDirectory`] when a relative `cwd` names no
/// directory under the root.
pub fn working_directory(
    workspace_root: &Path,
    cwd: Option<&Path>,
) -> Result<PathBuf, InvalidWorkingDirectory> {
    Ok(match cwd {
        Some(cwd) if cwd.is_absolute() => cwd.to_path_buf(),
        Some(cwd) => {
            let directory = workspace_root.join(cwd);
            if !directory.is_dir() {
                return Err(InvalidWorkingDirectory {
                    path: cwd.to_string_lossy().to_string(),
                });
            }
            directory
        }
        None => workspace_root.to_path_buf(),
    })
}

fn output_writer_and_handle() -> (ShellPipeWriter, tokio::task::JoinHandle<String>) {
    let (reader, writer) = pipe();
    let handle = reader.pipe_to_string_handle();
    (writer, handle)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::PathBuf};

    use insta::assert_snapshot;

    use super::TaskStep;

    fn step(script: &str, cwd: Option<&str>) -> TaskStep {
        TaskStep {
            name: Some("train".to_string()),
            environment: "cuda".to_string(),
            script: script.to_string(),
            cwd: cwd.map(PathBuf::from),
            clean_env: true,
        }
    }

    /// The serialized form is what travels from the machine that resolves a
    /// task to the one that runs it.
    #[test]
    fn a_step_serializes_with_kebab_case_keys_and_reads_back() {
        let step = step(
            "export \"MODEL=small\";\npython train.py '--epochs' '3'",
            Some("models"),
        );
        let json = serde_json::to_string(&step).unwrap();
        assert_snapshot!(json, @r#"{"name":"train","environment":"cuda","script":"export \"MODEL=small\";\npython train.py '--epochs' '3'","cwd":"models","clean-env":true}"#);
        assert_eq!(serde_json::from_str::<TaskStep>(&json).unwrap(), step);
    }

    #[tokio::test]
    async fn a_step_runs_in_its_cwd_under_the_workspace_root() {
        let root = tempfile::tempdir().unwrap();
        fs_err::create_dir(root.path().join("models")).unwrap();
        fs_err::write(root.path().join("models").join("weights"), "w").unwrap();
        let output = step("cat weights", Some("models"))
            .execute_with_pipes(root.path(), HashMap::new(), None)
            .await
            .unwrap();
        assert_eq!((output.exit_code, output.stdout.as_str()), (0, "w"));
    }

    #[tokio::test]
    async fn a_missing_cwd_is_refused_before_anything_runs() {
        let root = tempfile::tempdir().unwrap();
        let error = step("echo started > started", Some("missing"))
            .execute_with_pipes(root.path(), HashMap::new(), None)
            .await
            .unwrap_err();
        assert_snapshot!(error, @"invalid working directory 'missing'");
        assert!(!root.path().join("started").exists());
    }
}
