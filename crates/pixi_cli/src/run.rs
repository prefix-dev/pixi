use std::{
    collections::{HashMap, HashSet},
    io::Read,
    process::ExitCode,
};

use clap::Parser;
use fancy_display::FancyDisplay;
use indicatif::ProgressDrawTarget;
use itertools::Itertools;
use pixi_api::workspace::{RunError, RunOptions, RunOutcome};
use pixi_config::{ConfigCli, ConfigCliActivation, ConfigError};
use pixi_core::host::{
    HostProbeError, cli_detector_consent, probe_conda_script, probe_pep723_script,
};

use pixi_core::{
    Workspace,
    environment::PlatformNotInEnvironmentError,
    workspace::{
        Environment, EnvironmentFromNameError, ScriptWorkspaceError, WorkspaceLocatorError,
        platform_selection::{DiagnosticSelector, ResolvedPlatform, explicit_platform},
    },
};
use pixi_manifest::{
    FeaturesExt, HasWorkspaceManifest, PixiPlatformName, PlatformEditError, TaskName, WithWarnings,
    platform::candidate_subdirs,
    script::conda::{CondaScriptError, CondaScriptManifest},
};
use pixi_progress::global_multi_progress;
use rattler_conda_types::Subdir;

use crate::cli_config::{
    DeprecatedNoLockFileUpdateError, LockAndInstallConfig, ScriptWorkspaceConfig,
    TransientScriptLockFileError, validate_transient_script_lock_file_usage,
};
use crate::cli_interface::cli_workspace_context;
use crate::conda_script::{CondaScriptNotEnabledError, CondaScriptRunError};
use crate::process_exit;
use crate::run_script::{
    RemoteScriptManifest, RunScriptError, RunScriptInput, STDIN_SCRIPT_COMMAND,
    prepare_remote_script, prepare_stdin_script, transient_script_cache_key,
};
use crate::shared::install_platform::resolve_install_platform;

/// An error from `pixi run`.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum RunCommandError {
    #[error("`pixi run --script` does not support {0}")]
    #[diagnostic(help(
        "A PEP 723 script has one implicit default run environment and no Pixi task graph."
    ))]
    ScriptOptions(String),

    #[error(transparent)]
    #[diagnostic(transparent)]
    DeprecatedNoLockFileUpdate(#[from] DeprecatedNoLockFileUpdateError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    TransientScriptLockFile(#[from] TransientScriptLockFileError),

    #[error("failed to determine the current directory")]
    CurrentDir(#[source] std::io::Error),

    #[error("failed to resolve the absolute path of '{path}'")]
    AbsoluteScriptPath {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to read the script from stdin")]
    ReadStdin(#[source] std::io::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    RunScript(#[from] RunScriptError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaScript(#[from] CondaScriptError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaScriptNotEnabled(#[from] CondaScriptNotEnabledError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CondaScriptRun(#[from] CondaScriptRunError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    HostProbe(#[from] HostProbeError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ScriptWorkspace(#[from] ScriptWorkspaceError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LocateWorkspace(#[from] WorkspaceLocatorError),

    #[error("the script path must contain only valid UTF-8 characters")]
    NonUtf8ScriptPath,

    #[error(transparent)]
    #[diagnostic(transparent)]
    Environment(#[from] EnvironmentFromNameError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Platform(#[from] PlatformEditError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PlatformNotInEnvironment(#[from] PlatformNotInEnvironmentError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Run(#[from] RunError),
}

/// Run a task in an environment.
///
/// This command is used to run tasks in the pixi environment.
/// It will activate the environment and run the task in the environment.
/// It is using the deno_task_shell to run the task.
///
/// `pixi run` will also update the lock file and install the environment if it
/// is required.
#[derive(Parser, Debug, Default)]
#[clap(trailing_var_arg = true, disable_help_flag = true)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    /// The pixi task or a task shell command you want to run in the workspace's
    /// environment, which can be an executable in the environment's PATH.
    pub task: Vec<String>,

    /// Execute the command as an executable without resolving Pixi tasks.
    ///
    /// Useful when a task name and an executable have the same name.
    #[arg(long = "executable", short = 'x')]
    pub executable: bool,

    /// Enable experimental `--script` features; currently the `conda-script`
    /// block.
    ///
    /// The flag has no effect for PEP 723 scripts, so a shebang line can
    /// pass it unconditionally. Setting `experimental.conda-script` in the
    /// configuration opts in without the flag, with a warning on every run.
    #[arg(long, requires = "script")]
    pub experimental: bool,

    #[clap(flatten)]
    pub workspace_config: ScriptWorkspaceConfig,

    #[clap(flatten)]
    pub lock_and_install_config: LockAndInstallConfig,

    #[clap(flatten)]
    pub config: ConfigCli,

    #[clap(flatten)]
    pub activation_config: ConfigCliActivation,

    /// The environment to run the task in.
    #[arg(long, short)]
    pub environment: Option<String>,

    /// Install and run in the environment for the given platform; a warning is
    /// printed when it doesn't run on this machine. Accepts a workspace
    /// platform name; a bare conda subdir (e.g. `linux-64`) is also accepted.
    #[arg(long, short)]
    pub platform: Option<PixiPlatformName>,

    /// Use a clean environment to run the task
    ///
    /// Using this flag will ignore your current shell environment and use bare
    /// minimum environment to activate the pixi environment in.
    #[arg(long)]
    pub clean_env: bool,

    /// Don't run the dependencies of the task ('depends-on' field in the task
    /// definition)
    #[arg(long)]
    pub skip_deps: bool,

    /// Enable template rendering for the command arguments.
    ///
    /// By default, arguments passed to `pixi run` on the command line are not
    /// processed by the template engine. Use this flag to enable rendering
    /// of template variables like `{{ pixi.platform }}`.
    #[arg(long)]
    pub templated: bool,

    /// Run the task in dry-run mode (only print the command that would run)
    #[clap(short = 'n', long)]
    pub dry_run: bool,

    /// Fail if a task's `inputs` or `outputs` globs match no files
    #[arg(long, env = "PIXI_FAIL_ON_MISSING_FILES")]
    pub fail_on_missing_files: bool,

    #[clap(long, action = clap::ArgAction::HelpLong)]
    pub help: Option<bool>,

    #[clap(short, action = clap::ArgAction::HelpShort)]
    pub h: Option<bool>,
}

impl Args {
    fn validate_script_options(&self) -> Result<(), RunCommandError> {
        if self.workspace_config.script.is_none() {
            return Ok(());
        }

        let mut unsupported = Vec::new();
        if self.environment.is_some() {
            unsupported.push("--environment");
        }
        if self.skip_deps {
            unsupported.push("--skip-deps");
        }

        if unsupported.is_empty() {
            Ok(())
        } else {
            Err(RunCommandError::ScriptOptions(unsupported.join(", ")))
        }
    }
}

/// CLI entry point for `pixi run`
/// When running the sigints are ignored and child can react to them. As it
/// pleases.
pub async fn execute(args: Args) -> miette::Result<ExitCode> {
    Box::pin(execute_inner(args))
        .await
        .map_err(miette::Report::new)
}

async fn execute_inner(mut args: Args) -> Result<ExitCode, RunCommandError> {
    args.validate_script_options()?;

    // Following statements don't spawn any progress bar, so set
    // progress draw target to hidden. Otherwise output may be
    // incorrect.
    let not_hidden = !global_multi_progress().is_hidden();
    global_multi_progress().set_draw_target(ProgressDrawTarget::hidden());

    let cli_config = args
        .activation_config
        .clone()
        .merge_config(args.config.clone().into());

    let is_script = args.workspace_config.script.is_some();
    let script_input = args
        .workspace_config
        .script
        .as_deref()
        .map(RunScriptInput::classify);
    let requested_lock_file_usage = args.lock_and_install_config.lock_file_usage()?;
    let global_config_source = args.config_source.source();
    let mut _remote_script_directory = None;
    let mut stdin_script_command = None;
    let workspace = match script_input {
        Some(RunScriptInput::Remote(url)) => {
            validate_transient_script_lock_file_usage(requested_lock_file_usage)?;
            let root = std::env::current_dir().map_err(RunCommandError::CurrentDir)?;
            let config = pixi_config::Config::try_load_with(&root, &global_config_source)?
                .merge_config(cli_config);
            let prepared = prepare_remote_script(url, &config, &root, args.experimental).await?;
            let cache_key =
                transient_script_cache_key(b"remote", prepared.original_url.as_str().as_bytes());
            let manifest = match prepared.manifest {
                RemoteScriptManifest::Pep723(manifest) => manifest,
                RemoteScriptManifest::CondaScript(manifest) => {
                    let entrypoint = manifest.metadata().entrypoint.clone();
                    let host =
                        probe_conda_script(&manifest, &root, &config, cli_detector_consent(None))
                            .await?;
                    let workspace = Workspace::from_transient_conda_script(
                        manifest,
                        config,
                        root,
                        &prepared.cache_name,
                        &cache_key,
                        host,
                    )?;
                    if not_hidden {
                        global_multi_progress()
                            .set_draw_target(ProgressDrawTarget::stderr_with_hz(20));
                    }
                    let code =
                        crate::conda_script::execute_run(workspace, entrypoint, args).await?;
                    drop(prepared.directory);
                    return Ok(process_exit::exit_code_from_code(code));
                }
            };
            let script_path = manifest.path().to_owned();
            let host =
                probe_pep723_script(&manifest, &root, &config, cli_detector_consent(None)).await?;
            let WithWarnings {
                value: workspace,
                warnings,
            } = Workspace::from_transient_script(
                manifest,
                config,
                root,
                script_path,
                &prepared.cache_name,
                &cache_key,
                host,
            )?;
            for warning in warnings {
                tracing::warn!("{warning}");
            }
            _remote_script_directory = Some(prepared.directory);
            workspace
        }
        Some(RunScriptInput::Stdin) => {
            validate_transient_script_lock_file_usage(requested_lock_file_usage)?;
            let root = std::env::current_dir().map_err(RunCommandError::CurrentDir)?;
            let config = pixi_config::Config::try_load_with(&root, &global_config_source)?
                .merge_config(cli_config);
            let mut contents = Vec::new();
            std::io::stdin()
                .read_to_end(&mut contents)
                .map_err(RunCommandError::ReadStdin)?;
            let prepared = prepare_stdin_script(contents, &root)?;
            let cache_key =
                transient_script_cache_key(b"stdin", prepared.manifest.metadata().as_bytes());
            let host = probe_pep723_script(
                &prepared.manifest,
                &root,
                &config,
                cli_detector_consent(None),
            )
            .await?;
            let WithWarnings {
                value: workspace,
                warnings,
            } = Workspace::from_transient_script(
                prepared.manifest,
                config,
                root,
                "<stdin>".into(),
                "stdin",
                &cache_key,
                host,
            )?;
            for warning in warnings {
                tracing::warn!("{warning}");
            }
            stdin_script_command = Some(prepared.command);
            workspace
        }
        Some(RunScriptInput::Local(path)) => {
            let root = std::path::absolute(&path)
                .map_err(|source| RunCommandError::AbsoluteScriptPath {
                    path: path.display().to_string(),
                    source,
                })?
                .parent()
                .expect("an absolute script path always has a parent")
                .to_owned();
            let config = pixi_config::Config::try_load_with(&root, &global_config_source)?
                .merge_config(cli_config.clone());
            // The configuration option opts in for every run, so the flag is
            // only needed when it is unset.
            let opted_in = args.experimental || config.experimental_conda_script();
            // A conda-script block takes this file off the PEP 723 path; a
            // file with both kinds of block is rejected by the detection.
            if let Some(manifest) = CondaScriptManifest::detect_with_fallback(&path, opted_in)? {
                crate::conda_script::ensure_enabled(
                    args.experimental,
                    &config,
                    &path.display().to_string(),
                )?;
                if not_hidden {
                    global_multi_progress().set_draw_target(ProgressDrawTarget::stderr_with_hz(20));
                }
                let entrypoint = manifest.metadata().entrypoint.clone();
                let host =
                    probe_conda_script(&manifest, &root, &config, cli_detector_consent(None))
                        .await?;
                let workspace = Workspace::from_conda_script(manifest, config, host)?;
                let code = crate::conda_script::execute_run(workspace, entrypoint, args).await?;
                return Ok(process_exit::exit_code_from_code(code));
            }
            crate::workspace_locator()
                .with_global_config_source(global_config_source)
                .with_search_start(pixi_core::workspace::DiscoveryStart::Script(path))
                .with_cli_config(cli_config)
                .locate()
                .await?
        }
        None => {
            crate::workspace_locator()
                .with_global_config_source(global_config_source)
                .with_search_start(args.workspace_config.workspace_locator_start())
                .with_cli_config(cli_config)
                .locate()
                .await?
        }
    };

    let stdin_display_args = if stdin_script_command.is_some() {
        Some(args.task.clone())
    } else {
        None
    };
    if stdin_script_command.is_some() {
        args.task.insert(0, STDIN_SCRIPT_COMMAND.to_owned());
        args.executable = true;
    } else if is_script {
        let script_path = workspace.workspace.provenance.path.clone();
        let script_path = script_path
            .into_os_string()
            .into_string()
            .map_err(|_| RunCommandError::NonUtf8ScriptPath)?;

        args.task.insert(0, script_path);
        args.task.insert(0, "python".to_owned());
        args.executable = true;
    }

    // Extract the passed in environment name.
    let environment = if is_script {
        workspace.default_environment()
    } else {
        workspace.environment_from_name_or_env_var(args.environment.clone())?
    };

    // Find the environment to run the task in, if any were specified.
    let explicit_environment =
        if is_script || (args.environment.is_none() && environment.is_default()) {
            None
        } else {
            Some(environment.clone())
        };
    let platform = resolve_install_platform(&workspace, args.platform.as_ref())?;

    // Print all available tasks if no task is provided
    if args.task.is_empty() {
        diagnostic_tasks(&workspace, explicit_environment, platform.as_ref()).await?;
        return Ok(ExitCode::SUCCESS);
    }

    // We expect progress bar to be used afterwards, so set draw
    // target to the original one.
    if not_hidden {
        global_multi_progress().set_draw_target(ProgressDrawTarget::stderr_with_hz(20));
    }

    let options = RunOptions {
        task: args.task,
        environment: explicit_environment.as_ref().map(|env| env.name().clone()),
        platform,
        executable: args.executable,
        clean_env: args.clean_env,
        skip_deps: args.skip_deps,
        templated: args.templated,
        dry_run: args.dry_run,
        fail_on_missing_files: args.fail_on_missing_files,
        lock_file_usage: requested_lock_file_usage,
        no_install: args.lock_and_install_config.no_install(),
        custom_commands: stdin_script_command
            .map(|command| {
                HashMap::from([(STDIN_SCRIPT_COMMAND.to_owned(), command.shell_command())])
            })
            .unwrap_or_default(),
        display_command: stdin_display_args.map(|forwarded_args| {
            if forwarded_args.is_empty() {
                "python -c <stdin>".to_owned()
            } else {
                format!("python -c <stdin> {}", forwarded_args.iter().format(" "))
            }
        }),
    };
    let context = cli_workspace_context(workspace.clone());
    let outcome = context.run(options).await?;

    if outcome.exit_code == 127 {
        command_not_found(&workspace, &outcome);
    }
    Ok(process_exit::exit_code_from_code(outcome.exit_code))
}

async fn diagnostic_tasks<'p>(
    workspace: &'p Workspace,
    explicit_environment: Option<Environment<'p>>,
    platform: Option<&PixiPlatformName>,
) -> Result<(), PlatformNotInEnvironmentError> {
    let environments = match explicit_environment {
        Some(environment) => vec![environment],
        // Only an explicitly requested environment must list the platform.
        None => workspace
            .environments()
            .into_iter()
            .filter(|environment| {
                platform.is_none_or(|name| environment.platforms().contains(name))
            })
            .collect(),
    };
    let selections: Vec<_> = match platform {
        Some(name) => environments
            .iter()
            .map(|environment| {
                explicit_platform(environment, name)
                    .map(|platform| Some(ResolvedPlatform::Explicit(platform)))
            })
            .collect::<Result<_, _>>()?,
        None => {
            let mut selector = DiagnosticSelector::new(workspace);
            let selections = selector.select_all(&environments).await;
            if let Some(error) = selector.lock_error() {
                tracing::warn!("{}", error.warning());
            }
            selections
        }
    };
    print_available_tasks(
        environments
            .iter()
            .zip(&selections)
            .flat_map(|(environment, selection)| {
                environment
                    .visible_tasks(selection.as_ref().map(ResolvedPlatform::platform))
                    .map(|(name, _)| name.clone())
            })
            .collect(),
    );
    if selections.iter().all(Option::is_none) {
        let subdir = Subdir::current().unwrap_or(Subdir::NoArch);
        // Adding the platform only helps when none is declared for this
        // machine. A declared one was skipped for its locked requirements.
        let runnable_subdirs = candidate_subdirs(subdir);
        let declared_for_host = environments.iter().any(|environment| {
            let names = environment.platforms();
            workspace
                .workspace_manifest()
                .workspace
                .platforms
                .iter()
                .any(|platform| {
                    names.contains(platform.name()) && runnable_subdirs.contains(&platform.subdir())
                })
        });
        if declared_for_host {
            pixi_progress::println!(
                "\nHelp: No declared platform fits this machine ({subdir}). Run `pixi info` to see why each platform was skipped."
            );
        } else {
            pixi_progress::println!(
                "\nHelp: This platform ({subdir}) is not supported. Please run the following command to add this platform to the workspace:\n\n\tpixi workspace platform add {subdir}"
            );
        }
    }
    Ok(())
}

/// Suggestions use only environments already selected by the operational run.
fn command_not_found(workspace: &Workspace, outcome: &RunOutcome<'_>) {
    print_available_tasks(
        outcome
            .platforms
            .iter()
            .flat_map(|(name, selection)| {
                workspace
                    .environment(name)
                    .into_iter()
                    .flat_map(|environment| environment.get_filtered_tasks(selection.platform()))
            })
            .collect(),
    );
}

fn print_available_tasks(available_tasks: HashSet<TaskName>) {
    if !available_tasks.is_empty() {
        pixi_progress::println!(
            "\nAvailable tasks:\n{}",
            available_tasks
                .into_iter()
                .sorted()
                .format_with("\n", |name, f| {
                    f(&format_args!("\t{}", name.fancy_display().bold()))
                })
        );
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::Args;

    #[test]
    fn experimental_requires_a_script() {
        assert!(Args::try_parse_from(["run", "--experimental", "--script", "main.c"]).is_ok());
        assert!(Args::try_parse_from(["run", "--experimental", "task"]).is_err());
    }
}
