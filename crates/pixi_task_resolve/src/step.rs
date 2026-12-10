//! Turning resolved tasks into the [`TaskStep`]s that run them.
//!
//! This module owns the script a task runs: its command with argument
//! templates rendered, its `env` table as `export` statements in front, and
//! any extra command-line arguments quoted after it. Everything that renders
//! a task script, `pixi run` included, goes through [`render_script`], so a
//! step produced here runs exactly like the task does under `pixi run`.

use std::path::Path;

use itertools::Itertools;
use pixi_manifest::{
    Task,
    task::{TaskRenderContext, TemplateStringError},
};
use pixi_task_runner::TaskStep;

use crate::{TaskGraph, TaskNode};

/// Renders `task` into the script `deno_task_shell` runs, or `None` when the
/// task runs no command, like an alias.
///
/// Templates in the command and in the task's `env` values are rendered with
/// `context`. The `env` table becomes `export "KEY=VALUE";` statements ahead
/// of the command, with double quotes in values escaped; `deno_task_shell`,
/// not an OS shell, interprets them, so `$VAR` expansion follows its rules.
/// The extra arguments in `context.args` (free-form arguments, or those after
/// `--`) follow the command, each single-quoted so the shell passes it on
/// verbatim.
///
/// Multi-line commands are kept as written: `deno_task_shell` treats an
/// unquoted newline as a command separator, like `;`, and no `set -e` is
/// added, so a failing line does not stop the ones after it unless the task
/// asks for that itself.
///
/// # Errors
/// When a template in the command or the `env` table does not render.
pub fn render_script(
    task: &Task,
    context: &TaskRenderContext<'_>,
) -> Result<Option<String>, TemplateStringError> {
    let Some(command) = task.as_single_command(context)? else {
        return Ok(None);
    };
    let export = render_env_exports(task, context)?;

    let extra = context.args.map_or(&[][..], |args| args.extra_args());
    let cli_args = if extra.is_empty() {
        String::new()
    } else {
        format!(
            " {}",
            join_args_with_single_quotes(extra.iter().map(String::as_str))
        )
    };

    // Skip the exports when there are none, to avoid a leading blank line.
    Ok(Some(if export.is_empty() {
        format!("{command}{cli_args}")
    } else {
        format!("{export}\n{command}{cli_args}")
    }))
}

/// The task's `env` table as `export` statements, one per line.
fn render_env_exports(
    task: &Task,
    context: &TaskRenderContext<'_>,
) -> Result<String, TemplateStringError> {
    let mut export = String::new();
    if let Some(env) = task.env() {
        for (key, value) in env {
            let rendered = value.render(context)?;
            // Escape double quotes so the export statement remains valid shell.
            let escaped = rendered.replace('"', "\\\"");
            tracing::debug!("Setting environment variable: {}=\"{}\"", key, escaped);
            export.push_str(&format!("export \"{key}={escaped}\";\n"));
        }
    }
    Ok(export)
}

/// Joins command-line arguments into one shell command string, each argument
/// single-quoted so the shell takes it literally.
///
/// Single quotes keep backslashes as they are, which double quotes would not:
/// `deno_task_shell` does not unescape `\\` inside double quotes the way
/// POSIX shells do. A single quote inside an argument ends the quoted
/// section, adds a double-quoted single quote, and starts a new one, so
/// `it's` becomes `'it'"'"'s'`.
pub(crate) fn join_args_with_single_quotes<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    args.into_iter()
        .map(|arg| format!("'{}'", arg.replace('\'', r#"'"'"'"#)))
        .join(" ")
}

impl TaskNode<'_> {
    /// The context the node's templates render with: its platform,
    /// environment and arguments, the manifest at `manifest_path`, and
    /// `init_cwd`, the directory the run was started from, for
    /// `{{ init_cwd }}`.
    pub fn render_context<'a>(
        &'a self,
        manifest_path: &'a Path,
        init_cwd: Option<&'a Path>,
    ) -> TaskRenderContext<'a> {
        TaskRenderContext {
            platform: self.platform.as_ref(),
            environment_name: self.run_environment.name(),
            manifest_path: Some(manifest_path),
            args: self.args.as_ref(),
            init_cwd,
        }
    }
}

impl TaskGraph<'_> {
    /// The steps that run the graph, in the order they must run: every task
    /// after the tasks it depends on. Tasks that run no command, like
    /// aliases, have no step.
    ///
    /// `init_cwd` is the directory the run was started from, which
    /// `{{ init_cwd }}` templates render to. A step's working directory stays
    /// as the task declares it, relative to the workspace root; the machine
    /// that runs it decides where that root is.
    ///
    /// # Errors
    /// When a task's templates do not render.
    pub fn steps(&self, init_cwd: Option<&Path>) -> Result<Vec<TaskStep>, TemplateStringError> {
        let manifest_path = self.manifest().provenance.path.as_path();
        let mut steps = Vec::new();
        for id in self.topological_order() {
            let node = &self[id];
            let context = node.render_context(manifest_path, init_cwd);
            if let Some(script) = render_script(&node.task, &context)? {
                steps.push(TaskStep {
                    name: node.name.as_ref().map(|name| name.as_str().to_string()),
                    environment: node.run_environment.name().as_str().to_string(),
                    script,
                    cwd: node.task.working_directory().map(Into::into),
                    clean_env: node.task.clean_env(),
                });
            }
        }
        Ok(steps)
    }
}

#[cfg(test)]
mod tests {
    use pixi_manifest::{
        EnvironmentName, TaskName,
        task::{ArgValues, TaskRenderContext, TypedArg},
    };

    use super::render_env_exports;
    use crate::{ManifestEnvironment, testing::manifest};

    const WORKSPACE: &str = r#"
        [workspace]
        name = "foo"
        channels = []
        platforms = ["linux-64"]
        "#;

    /// Renders the `env` exports of the task `test` declared by `tasks`.
    fn exports(tasks: &str, args: Option<&ArgValues>) -> String {
        let manifest = manifest(&format!("{WORKSPACE}\n{tasks}"));
        let task = ManifestEnvironment::default_of(&manifest)
            .task(&TaskName::from("test"), None)
            .unwrap();
        let context = TaskRenderContext {
            environment_name: &EnvironmentName::Default,
            args,
            ..Default::default()
        };
        render_env_exports(task, &context).unwrap()
    }

    #[test]
    fn test_export_specific_task_env() {
        let export = exports(
            r#"
            [tasks]
            test = {cmd = "test", cwd = "tests", env = {FOO = "bar", BAR = "$FOO"}}
            "#,
            None,
        );
        assert_eq!(export, "export \"FOO=bar\";\nexport \"BAR=$FOO\";\n");
    }

    #[test]
    fn test_export_specific_task_env_with_template() {
        let tasks = r#"
            [tasks]
            test = {cmd = "test", env = {BACKEND = "{{ backend }}"}, args = [{arg = "backend", default = "Numba"}]}
            "#;
        let args = ArgValues::TypedArgs {
            args: vec![TypedArg {
                name: "backend".into(),
                value: "CuPy".into(),
            }],
            extra: vec![],
        };
        assert_eq!(exports(tasks, Some(&args)), "export \"BACKEND=CuPy\";\n");
    }

    #[test]
    fn test_export_env_escapes_double_quotes() {
        let export = exports(
            r#"
            [tasks]
            test = {cmd = "test", env = {JSON = '{"key": "value"}'}}
            "#,
            None,
        );
        assert_eq!(export, "export \"JSON={\\\"key\\\": \\\"value\\\"}\";\n");
    }
}
