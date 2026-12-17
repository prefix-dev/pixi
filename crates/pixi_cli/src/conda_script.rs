use std::{collections::HashMap, ffi::OsString};

use deno_task_shell::KillSignal;
use miette::{NamedSource, SourceSpan};
use pixi_api::workspace::run_future_forwarding_signals;
use pixi_core::{
    Workspace,
    activation::ActivationError,
    environment::{SanityCheckError, sanity_check_workspace},
    lock_file::{
        ReinstallPackages, UpdateLockFileError, UpdateLockFileOptions, UpdateMode,
        UpdatePrefixError,
    },
    workspace::{
        platform_selection::{PrefixPolicy, ResolvedPlatform},
        virtual_packages::RunPlatformUnsupportedError,
    },
};
use pixi_manifest::script::conda::{CondaScriptManifest, Entrypoint};
use pixi_manifest::{PlatformEditError, WithWarnings};
use pixi_script_shell::{
    ShellContext, ShellExecutionError, ShellParseError, ShellParseErrorKind, execute_sequence,
    parse_sequence,
};
use pixi_task::get_task_env;
use rattler_conda_types::Subdir;
use tracing::Level;

use crate::{
    cli_config::DeprecatedNoLockFileUpdateError, run::Args,
    shared::install_platform::resolve_install_platform,
};

/// A conda-script was run without opting in to the experimental format.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("'{source_name}' contains a conda-script block")]
#[diagnostic(help(
    "conda-script support is experimental; opt in with `pixi config set experimental.conda-script true --global`, or add `--experimental` to this run"
))]
pub(crate) struct CondaScriptNotEnabledError {
    source_name: String,
}

/// The entrypoint of a conda-script could not be parsed.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{kind}")]
pub(crate) struct EntrypointParseError {
    kind: ShellParseErrorKind,
    #[label("{kind}")]
    span: SourceSpan,
    #[source_code]
    command: NamedSource<String>,
}

/// Running a conda-script failed.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum CondaScriptRunError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    SanityCheck(#[from] SanityCheckError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Platform(#[from] PlatformEditError),

    #[error("the entrypoint has no command for platform '{0}'")]
    #[diagnostic(help(
        "add a matching key to the `entrypoint` table, for example `unix`, `win` or the exact platform"
    ))]
    NoEntrypointCommand(Subdir),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ParseEntrypoint(#[from] EntrypointParseError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    DeprecatedNoLockFileUpdate(#[from] DeprecatedNoLockFileUpdateError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UpdateLockFile(Box<UpdateLockFileError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UpdatePrefix(Box<UpdatePrefixError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    RunPlatformUnsupported(Box<RunPlatformUnsupportedError>),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Activation(Box<ActivationError>),

    #[error(transparent)]
    CreateCacheDir(std::io::Error),

    #[error("the script path must contain only valid UTF-8 characters")]
    NonUtf8ScriptPath,

    #[error("the cache path must contain only valid UTF-8 characters")]
    NonUtf8CachePath,

    #[error("failed to determine the current directory")]
    CurrentDir(#[source] std::io::Error),

    #[cfg(unix)]
    #[error("failed to listen for interrupt signals")]
    InterruptHandler(#[source] std::io::Error),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Execute(#[from] ShellExecutionError),
}

impl From<UpdateLockFileError> for CondaScriptRunError {
    fn from(error: UpdateLockFileError) -> Self {
        Self::UpdateLockFile(Box::new(error))
    }
}

impl From<UpdatePrefixError> for CondaScriptRunError {
    fn from(error: UpdatePrefixError) -> Self {
        Self::UpdatePrefix(Box::new(error))
    }
}

impl From<RunPlatformUnsupportedError> for CondaScriptRunError {
    fn from(error: RunPlatformUnsupportedError) -> Self {
        Self::RunPlatformUnsupported(Box::new(error))
    }
}

impl From<ActivationError> for CondaScriptRunError {
    fn from(error: ActivationError) -> Self {
        Self::Activation(Box::new(error))
    }
}

/// Whether the contents carry a conda-script block, well-formed or not.
///
/// Stdin uses this to report unsupported conda-script blocks instead of a
/// missing PEP 723 block.
pub(crate) fn looks_like_conda_script(contents: &[u8]) -> bool {
    !matches!(
        CondaScriptManifest::from_source("conda-script-probe", contents),
        Ok(None)
    )
}

pub(crate) fn ensure_enabled(
    experimental: bool,
    config: &pixi_config::Config,
    source: &str,
) -> Result<(), CondaScriptNotEnabledError> {
    if !experimental && !config.experimental_conda_script() {
        return Err(CondaScriptNotEnabledError {
            source_name: source.to_owned(),
        });
    }
    if !experimental {
        eprintln!(
            "warning: Running {source} through `experimental.conda-script`, a draft format that may still change",
        );
    }
    Ok(())
}

/// Solves and installs the environment of a `conda-script` file, then runs
/// its entrypoint through the mini-shell, returning its exit code so callers
/// can clean up downloaded files before exiting.
pub(crate) async fn execute_run(
    workspace: WithWarnings<Workspace>,
    entrypoint: Entrypoint,
    args: Args,
) -> Result<i32, CondaScriptRunError> {
    let WithWarnings {
        value: workspace,
        warnings,
    } = workspace;
    for warning in warnings {
        tracing::warn!("{warning}");
    }
    let script_path = workspace.workspace.provenance.path.clone();
    sanity_check_workspace(&workspace).await?;

    let environment = workspace.default_environment();
    let allow_installs = args.lock_and_install_config.allow_installs();
    let user_platform = resolve_install_platform(&workspace, args.platform.as_ref())?;

    let parse_entrypoint = |subdir| -> Result<_, CondaScriptRunError> {
        let Some(command) = entrypoint.select(subdir) else {
            return Err(CondaScriptRunError::NoEntrypointCommand(subdir));
        };
        let sequence = parse_sequence(command).map_err(|ShellParseError { kind, span }| {
            EntrypointParseError {
                kind,
                span,
                command: NamedSource::new("entrypoint", command.to_owned()),
            }
        })?;
        Ok((command, sequence))
    };
    let parsed_entrypoint = matches!(entrypoint, Entrypoint::Uniform(_))
        .then(|| parse_entrypoint(Subdir::NoArch))
        .transpose()?;

    let progress = pixi_reporters::TopLevelProgress::from_global();
    let mut lock_file = workspace
        .resolve_lock_file(
            Some(progress.clone()),
            UpdateLockFileOptions {
                lock_file_usage: args.lock_and_install_config.lock_file_usage()?,
                no_install: args.lock_and_install_config.no_install(),
                max_concurrent_solves: workspace.config().max_concurrent_solves(),
                ..Default::default()
            },
        )
        .await?
        .0;
    lock_file.set_explicit_target_platform(user_platform);
    let selection = lock_file
        .resolve_platform(
            &environment,
            if allow_installs {
                PrefixPolicy::Replace
            } else {
                PrefixPolicy::Reuse
            },
            UpdateMode::QuickValidate,
        )
        .await?;

    let (command, sequence) = match parsed_entrypoint {
        Some(parsed) => parsed,
        None => parse_entrypoint(selection.platform().subdir())?,
    };

    let print_command = |command: &str| {
        if tracing::enabled!(Level::WARN) {
            let file_name = script_path
                .file_name()
                .expect("an absolute script path always has a file name")
                .to_string_lossy();
            pixi_progress::println!(
                "{}{}{}{}{}",
                console::Emoji("✨ ", ""),
                console::style("Pixi script (").bold(),
                console::style(file_name).green().bold(),
                console::style("): ").bold(),
                command,
            );
        }
    };

    // A dry run stops after solving: nothing gets installed or executed.
    if args.dry_run {
        progress.on_clear();
        lock_file.command_dispatcher.clear_filesystem_caches().await;
        pixi_progress::println!(
            "{}{}\n\n",
            console::Emoji("🌵 ", ""),
            console::style("Dry-run mode enabled - no tasks will be executed.")
                .yellow()
                .bold()
        );
        print_command(command);
        return Ok(0);
    }

    if allow_installs && !matches!(selection, ResolvedPlatform::HostBaseline(_)) {
        lock_file
            .prefix(
                &environment,
                &selection,
                UpdateMode::QuickValidate,
                &ReinstallPackages::default(),
                &pixi_core::environment::InstallFilter::default(),
            )
            .await?;
    }
    pixi_core::workspace::virtual_packages::verify_resolved_platform(&environment, &selection)?;
    environment.emit_emulation_warning(selection.platform());
    progress.on_clear();
    lock_file.command_dispatcher.clear_filesystem_caches().await;

    let command_env = get_task_env(
        &environment,
        selection.platform(),
        args.clean_env,
        Some(lock_file.as_lock_file()),
        workspace.config().force_activate(),
        workspace.config().experimental_activation_cache_usage(),
    )
    .await?;

    print_command(command);

    let cache_dir = workspace.pixi_dir().join("cache");
    fs_err::create_dir_all(&cache_dir).map_err(CondaScriptRunError::CreateCacheDir)?;
    let script = script_path
        .into_os_string()
        .into_string()
        .map_err(|_| CondaScriptRunError::NonUtf8ScriptPath)?;
    let cache = cache_dir
        .into_os_string()
        .into_string()
        .map_err(|_| CondaScriptRunError::NonUtf8CachePath)?;

    // Signals pixi receives reach the entrypoint's processes, and the guard
    // terminates them when pixi stops for any other reason.
    let kill_signal = KillSignal::default();
    let _drop_guard = kill_signal.clone().drop_guard();
    let context = ShellContext {
        variables: HashMap::from([("SCRIPT".to_owned(), script), ("CACHE".to_owned(), cache)]),
        env: command_env
            .into_iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect(),
        cwd: std::env::current_dir().map_err(CondaScriptRunError::CurrentDir)?,
        kill_signal: kill_signal.clone(),
    };
    // Interactive SIGINT reaches the child directly. Keep Pixi alive long
    // enough to remove a downloaded script before propagating its exit.
    #[cfg(unix)]
    let _interrupt = workspace
        .persistent_lock_file_path()
        .is_none()
        .then(|| tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()))
        .transpose()
        .map_err(CondaScriptRunError::InterruptHandler)?;
    let code = run_future_forwarding_signals(
        kill_signal,
        execute_sequence(&sequence, &args.task, &context),
    )
    .await?;
    Ok(code)
}
