use std::{collections::HashMap, default::Default, path::PathBuf};

use clap::Parser;
use pixi_config::{ConfigCli, ConfigCliActivation, ConfigCliPrompt};
use pixi_manifest::PixiPlatform;
use rattler_lock::LockFile;
use rattler_shell::{
    activation::{ActivationVariables, PathModificationBehavior},
    shell::{Shell, ShellEnum},
};
use serde::Serialize;
use serde_json;

use pixi_core::{
    UpdateLockFileOptions, Workspace,
    activation::{ActivationError, CurrentEnvVarBehavior, get_activator},
    environment::{LockFileAndPrefixesError, get_update_lock_file_and_prefix},
    lock_file::{ReinstallPackages, UpdateMode},
    prompt,
    workspace::{
        Environment, EnvironmentFromNameError, HasWorkspaceRef, WorkspaceLocatorError,
        get_activated_environment_variables, virtual_packages::RunPlatformUnsupportedError,
    },
};

use crate::cli_config::{DeprecatedNoLockFileUpdateError, LockAndInstallConfig, WorkspaceConfig};
use crate::shared::stdout::StdoutError;

/// An error from `pixi shell-hook`.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum ShellHookCommandError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    LocateWorkspace(#[from] WorkspaceLocatorError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Environment(#[from] EnvironmentFromNameError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    DeprecatedNoLockFileUpdate(#[from] DeprecatedNoLockFileUpdateError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LockFileAndPrefixes(#[from] LockFileAndPrefixesError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    RunPlatformUnsupported(#[from] RunPlatformUnsupportedError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Activation(#[from] ActivationError),

    #[error("failed to activate environment '{environment}'")]
    Activate {
        environment: String,
        #[source]
        source: rattler_shell::activation::ActivationError,
    },

    #[error("failed to add the completion scripts to the activation script")]
    SourceCompletions(#[source] rattler_shell::shell::ShellError),

    #[error("failed to render the activation script")]
    RenderScript(#[source] rattler_shell::shell::ShellError),

    #[error("failed to serialize the activated environment as JSON")]
    SerializeJson(#[source] serde_json::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Stdout(#[from] StdoutError),
}

/// Print a pixi environment activation script.
///
/// You can source the script to activate the environment without needing pixi
/// itself.
#[derive(Parser, Debug)]
pub struct Args {
    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    /// Sets the shell, options: [`bash`,  `zsh`,  `xonsh`,  `cmd`,
    /// `powershell`,  `fish`,  `nushell`]
    #[arg(short, long)]
    shell: Option<ShellEnum>,

    #[clap(flatten)]
    pub project_config: WorkspaceConfig,

    #[clap(flatten)]
    pub lock_and_install_config: LockAndInstallConfig,

    #[clap(flatten)]
    config: ConfigCli,

    #[clap(flatten)]
    activation_config: ConfigCliActivation,

    /// The environment to activate in the script
    #[arg(long, short)]
    environment: Option<String>,

    /// Emit the environment variables set by running the activation as JSON
    #[clap(long, default_value = "false", conflicts_with = "shell")]
    json: bool,

    #[clap(flatten)]
    prompt_config: ConfigCliPrompt,
}

#[derive(Serialize)]
struct ShellEnv<'a> {
    environment_variables: &'a HashMap<String, String>,
    activation_scripts: Vec<PathBuf>,
}

/// Generates the activation script.
async fn generate_activation_script(
    shell: Option<ShellEnum>,
    environment: &Environment<'_>,
    project: &Workspace,
    platform: &PixiPlatform,
) -> Result<String, ShellHookCommandError> {
    // Get shell from the arguments or from the current process or use default if
    // all fails
    let shell = shell.unwrap_or_else(|| {
        ShellEnum::from_parent_process()
            .unwrap_or_else(|| ShellEnum::from_env().unwrap_or_default())
    });

    let activator = get_activator(environment, shell.clone(), platform)?;

    let path = std::env::var("PATH")
        .ok()
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>());

    // If we are in a conda environment, we need to deactivate it before activating
    // the host / build prefix
    let conda_prefix = std::env::var("CONDA_PREFIX").ok().map(|p| p.into());
    let current_env = std::env::vars().collect::<HashMap<_, _>>();

    let mut result = activator
        .activation(ActivationVariables {
            conda_prefix,
            path,
            path_modification_behavior: PathModificationBehavior::default(),
            current_env,
        })
        .map_err(|source| ShellHookCommandError::Activate {
            environment: environment.name().to_string(),
            source,
        })?;

    if project.config().shell.source_completion_scripts()
        && let Some(completions_dir) = shell.completion_script_location()
    {
        result
            .script
            .source_completions(&environment.dir().join(completions_dir))
            .map_err(ShellHookCommandError::SourceCompletions)?;
    }

    let script = result
        .script
        .contents()
        .map_err(ShellHookCommandError::RenderScript)?;
    let hook = prompt::shell_hook(&shell).unwrap_or_default().to_owned();

    if project.config().change_ps1() {
        let prompt_name = prompt::prompt_name(project.display_name(), environment.name());
        let shell_prompt = prompt::shell_prompt(&shell, prompt_name.as_str());
        Ok([script, hook, shell_prompt].join("\n"))
    } else {
        Ok([script, hook].join("\n"))
    }
}

/// Generates a JSON object describing the changes to the shell environment when
/// activating the provided pixi environment.
async fn generate_environment_json(
    environment: &Environment<'_>,
    platform: &PixiPlatform,
    lock_file: &LockFile,
    force_activate: bool,
    experimental_cache: bool,
) -> Result<String, ShellHookCommandError> {
    let environment_variables = get_activated_environment_variables(
        environment.workspace().env_vars(),
        environment,
        platform,
        CurrentEnvVarBehavior::Exclude,
        Some(lock_file),
        force_activate,
        experimental_cache,
    )
    .await?;

    let activation_scripts: Vec<PathBuf> = environment
        .activation_scripts(Some(platform))
        .into_iter()
        .map(|s| environment.workspace().root().join(s))
        .filter(|p| p.is_file())
        .collect();

    let shell_env = ShellEnv {
        environment_variables,
        activation_scripts,
    };

    serde_json::to_string(&shell_env).map_err(ShellHookCommandError::SerializeJson)
}

/// Prints the activation script to the stdout.
pub async fn execute(args: Args) -> miette::Result<()> {
    Box::pin(execute_inner(args))
        .await
        .map_err(miette::Report::new)
}

async fn execute_inner(args: Args) -> Result<(), ShellHookCommandError> {
    let config = args
        .activation_config
        .merge_config(args.prompt_config.merge_config(args.config.clone().into()));

    let workspace = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.project_config.workspace_locator_start())
        .with_cli_config(config)
        .locate()
        .await?;

    let environment = workspace.environment_from_name_or_env_var(args.environment)?;

    let (lock_file_data, _prefix, selection) = get_update_lock_file_and_prefix(
        &environment,
        Some(pixi_reporters::TopLevelProgress::from_global()),
        UpdateMode::QuickValidate,
        UpdateLockFileOptions {
            lock_file_usage: args.lock_and_install_config.lock_file_usage()?,
            no_install: args.lock_and_install_config.no_install(),
            max_concurrent_solves: workspace.config().max_concurrent_solves(),
            ..Default::default()
        },
        ReinstallPackages::default(),
        &pixi_core::environment::InstallFilter::default(),
    )
    .await?;
    pixi_core::workspace::virtual_packages::verify_resolved_platform(&environment, &selection)?;
    environment.emit_emulation_warning(selection.platform());

    let output = match args.json {
        true => {
            generate_environment_json(
                &environment,
                selection.platform(),
                lock_file_data.as_lock_file(),
                workspace.config().force_activate(),
                workspace.config().experimental_activation_cache_usage(),
            )
            .await?
        }
        // Skipping the activated environment caching for the script.
        // As it can still run scripts.
        false => {
            generate_activation_script(args.shell, &environment, &workspace, selection.platform())
                .await?
        }
    };

    // Print the output - either a JSON object or a shell script
    crate::shared::stdout::println(output)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use pixi_core::WorkspaceLocator;
    use rattler_conda_types::Subdir;
    #[cfg(target_family = "windows")]
    use rattler_shell::shell::CmdExe;
    #[cfg(not(target_family = "windows"))]
    use rattler_shell::shell::{Bash, Fish, Shell, Xonsh, Zsh};
    use rattler_shell::shell::{NuShell, PowerShell};

    use super::*;

    #[cfg(not(target_family = "windows"))]
    #[tokio::test]
    async fn test_shell_hook_unix() {
        let default_shell = rattler_shell::shell::ShellEnum::default();
        let path_var_name = default_shell.path_var(&Subdir::current().unwrap_or(Subdir::NoArch));
        let project = WorkspaceLocator::default().locate().await.unwrap();
        let environment = project.default_environment();
        let platform = pixi_manifest::platform::host::host_baseline();

        let script = generate_activation_script(
            Some(ShellEnum::Bash(Bash::default())),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("export {path_var_name}=")));
        assert!(script.contains("export CONDA_PREFIX="));

        let script = generate_activation_script(
            Some(ShellEnum::Zsh(Zsh)),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("export {path_var_name}=")));
        assert!(script.contains("export CONDA_PREFIX="));

        let script = generate_activation_script(
            Some(ShellEnum::Fish(Fish)),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("set -gx {path_var_name} ")));
        assert!(script.contains("set -gx CONDA_PREFIX "));

        let script = generate_activation_script(
            Some(ShellEnum::Xonsh(Xonsh)),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("${path_var_name} = ")));
        assert!(script.contains("$CONDA_PREFIX = "));

        // Powershell is universal so we go with that on UNIX too
        let script = generate_activation_script(
            Some(ShellEnum::PowerShell(PowerShell::default())),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("${{Env:{path_var_name}}}")));
        assert!(script.contains("${Env:CONDA_PREFIX}"));

        let script = generate_activation_script(
            Some(ShellEnum::NuShell(NuShell)),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("$env.{path_var_name} = ")));
        assert!(script.contains("$env.CONDA_PREFIX = "));
    }

    #[cfg(target_family = "windows")]
    #[tokio::test]
    async fn test_shell_hook_windows() {
        let default_shell = rattler_shell::shell::ShellEnum::default();
        let path_var_name = default_shell.path_var(&Subdir::current().unwrap_or(Subdir::NoArch));
        let project = WorkspaceLocator::default().locate().await.unwrap();
        let environment = project.default_environment();
        let platform = pixi_manifest::platform::host::host_baseline();

        let script = generate_activation_script(
            Some(ShellEnum::PowerShell(PowerShell::default())),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("${{Env:{path_var_name}}}")));
        assert!(script.contains("${Env:CONDA_PREFIX}"));

        let script = generate_activation_script(
            Some(ShellEnum::CmdExe(CmdExe)),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("@SET \"{path_var_name}=")));
        assert!(script.contains("@SET \"CONDA_PREFIX="));

        let script = generate_activation_script(
            Some(ShellEnum::NuShell(NuShell)),
            &environment,
            &project,
            &platform,
        )
        .await
        .unwrap();
        assert!(script.contains(&format!("$env.{path_var_name} = ")));
        assert!(script.contains("$env.CONDA_PREFIX = "));
    }
}
