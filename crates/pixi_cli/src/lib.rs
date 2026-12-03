//! # Pixi CLI
//!
//! This module implements the CLI interface of Pixi.
//!
//! ## Structure
//!
//! - The [`Command`] enum defines the top-level commands available.
//! - The [`execute_command`] function matches on [`Command`] and calls the corresponding logic.
#![deny(clippy::dbg_macro, clippy::unwrap_used)]
// This crate is an edge of the error handling, where errors become `miette::Report`s.
#![allow(clippy::disallowed_types, clippy::disallowed_macros)]

use clap::builder::styling::{AnsiColor, Color, Style};
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, ValueEnum};
use indicatif::ProgressDrawTarget;
use miette::IntoDiagnostic;
use pixi_config::{UntrustedCodeExecOrigin, UntrustedCodeExecOverride};
use pixi_consts::consts;
use pixi_core::environment::LockFileUsage;
use pixi_progress::global_multi_progress;

use std::{env, io::IsTerminal, process::ExitCode};
use tracing::level_filters::LevelFilter;

pub mod add;
pub mod build;
pub mod clean;
pub mod cli_config;
pub mod cli_interface;
pub mod command_info;
pub mod completion;
mod conda_script;
pub mod config;
pub mod constraint_args;
pub mod exec;
pub mod global;
pub mod has_specs;
pub mod import;
pub mod info;
pub mod init;
pub mod install;
pub mod install_ping;
pub mod list;
pub mod lock;
pub(crate) mod match_spec_or_path;
pub mod offline;
mod process_exit;
pub mod publish;
pub mod reinstall;
pub mod remove;
pub mod run;
mod run_script;
pub mod search;
pub mod self_update;
mod shared;
pub(crate) use shared::workspace_locator::workspace_locator;
pub mod shell;
pub mod shell_hook;
pub mod task;
pub mod tree;
pub mod update;
pub mod upgrade;
pub mod upload;
pub mod workspace;

#[derive(Parser, Debug)]
#[command(
    name = "pixi",
    version(consts::PIXI_VERSION),
    about = format!("
Pixi [version {}] - Developer Workflow and Environment Management for Multi-Platform, Language-Agnostic Workspaces.

Pixi is a versatile developer workflow tool designed to streamline the management of your workspace's dependencies, tasks, and environments.
Built on top of the Conda ecosystem, Pixi offers seamless integration with the PyPI ecosystem.

Basic Usage:
    Initialize pixi for a workspace:
    $ pixi init
    $ pixi add python numpy pytest

    Run a task:
    $ pixi task add test 'pytest -s'
    $ pixi run test

Found a Bug or Have a Feature Request?
Open an issue at: https://github.com/prefix-dev/pixi/issues

Need Help?
Ask a question on the Prefix Discord server: https://discord.gg/kKV8ZxyzY4

For more information, see the documentation at: https://pixi.sh
", consts::PIXI_VERSION),
)]
#[clap(arg_required_else_help = true, styles=get_styles(), disable_help_flag = true, allow_external_subcommands = true)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    #[clap(flatten)]
    global_options: GlobalOptions,

    /// List all installed commands (built-in and extensions)
    #[clap(long = "list", help_heading = consts::CLAP_GLOBAL_OPTIONS)]
    list: bool,
}

#[derive(Debug, Parser)]
pub struct GlobalOptions {
    /// Display help information
    #[clap(
        long,
        short,
        global = true,
        action = clap::ArgAction::Help,
        help_heading = consts::CLAP_GLOBAL_OPTIONS
    )]
    help: Option<bool>,

    /// Increase logging verbosity (-v for warnings, -vv for info, -vvv for debug, -vvvv for trace)
    #[clap(short, long, action = clap::ArgAction::Count, global = true, help_heading = consts::CLAP_GLOBAL_OPTIONS)]
    verbose: u8,

    /// Decrease logging verbosity (quiet mode)
    #[clap(short, long, action = clap::ArgAction::Count, global = true, help_heading = consts::CLAP_GLOBAL_OPTIONS)]
    quiet: u8,

    /// Whether the log needs to be colored.
    #[clap(long, default_value = "auto", global = true, env = "PIXI_COLOR", help_heading = consts::CLAP_GLOBAL_OPTIONS)]
    color: ColorOutput,

    /// Hide all progress bars, always turned on if stderr is not a terminal.
    #[clap(long, default_value = "false", global = true, env = "PIXI_NO_PROGRESS", help_heading = consts::CLAP_GLOBAL_OPTIONS)]
    no_progress: bool,

    /// Disable untrusted code execution: pixi only runs code from packages
    /// listed in `security.trusted-packages` and refuses to install
    /// environments, build source packages, or run tasks and activation
    /// scripts. Pass `--no-untrusted-code-exec=false` to override
    /// `untrusted-code-exec = false` from the configuration.
    #[clap(
        long,
        env = "PIXI_NO_UNTRUSTED_CODE_EXEC",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true,
        help_heading = consts::CLAP_GLOBAL_OPTIONS
    )]
    no_untrusted_code_exec: Option<bool>,
}

impl Args {
    /// Whether to show progress bars or not, based on the terminal and the user's preference.
    fn no_progress(&self) -> bool {
        if !std::io::stderr().is_terminal() {
            true
        } else {
            self.global_options.no_progress
        }
    }

    /// Determine the log level filter based on verbose and quiet counts.
    #[allow(unused)]
    fn log_level_filter(&self) -> LevelFilter {
        match (self.global_options.quiet, self.global_options.verbose) {
            // Quiet mode overrides verbose
            (q, _) if q > 0 => LevelFilter::OFF,
            // Custom verbosity levels
            (_, 0) => LevelFilter::ERROR, // Default
            (_, 1) => LevelFilter::WARN,  // -v
            (_, 2) => LevelFilter::INFO,  // -vv
            (_, 3) => LevelFilter::DEBUG, // -vvv
            (_, _) => LevelFilter::TRACE, // -vvvv+
        }
    }
}

impl GlobalOptions {
    /// The `untrusted-code-exec` switch of this invocation, if the flag or
    /// its environment variable was given. `matches` must be the matches the
    /// options were parsed from: only they know whether the value came from
    /// the command line or the environment.
    fn untrusted_code_exec_override(
        &self,
        matches: &ArgMatches,
    ) -> Option<UntrustedCodeExecOverride> {
        let origin = match matches.value_source("no_untrusted_code_exec")? {
            ValueSource::CommandLine => UntrustedCodeExecOrigin::Cli,
            ValueSource::EnvVariable => UntrustedCodeExecOrigin::Env,
            _ => return None,
        };
        Some(UntrustedCodeExecOverride {
            untrusted_code_exec: !self.no_untrusted_code_exec?,
            origin,
        })
    }

    /// How much of the reports of `pixi global` is shown. This rides along with
    /// the logging flags rather than having a knob of its own.
    fn report_verbosity(&self) -> pixi_global::report::Verbosity {
        if self.quiet > 0 {
            pixi_global::report::Verbosity::Quiet
        } else {
            pixi_global::report::Verbosity::Normal
        }
    }
}

#[derive(Parser, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Command {
    // Commands in alphabetical order
    #[clap(visible_alias = "a")]
    Add(add::Args),
    Auth(rattler::cli::auth::Args),
    #[clap(hide = true)]
    Build(build::Args),
    Clean(clean::Args),
    Completion(completion::Args),
    Config(config::Args),
    #[clap(visible_alias = "x")]
    Exec(exec::Args),
    #[clap(visible_alias = "g")]
    Global(global::Args),
    Info(info::Args),
    Init(init::Args),
    Import(import::Args),
    #[clap(visible_alias = "i")]
    Install(install::Args),
    #[clap(name = "__install-ping", hide = true)]
    InstallPing(install_ping::Args),
    #[clap(visible_alias = "ls")]
    List(list::Args),
    Lock(lock::Args),
    Reinstall(reinstall::Args),
    Publish(publish::Args),
    #[clap(visible_alias = "rm")]
    Remove(remove::Args),
    #[clap(visible_alias = "r")]
    Run(run::Args),
    Search(search::Args),
    #[cfg_attr(not(feature = "self_update"), clap(hide = true))]
    #[cfg_attr(feature = "self_update", clap(hide = false))]
    SelfUpdate(self_update::Args),
    #[clap(visible_alias = "s")]
    Shell(shell::Args),
    ShellHook(shell_hook::Args),
    Task(task::Args),
    #[clap(visible_alias = "t")]
    Tree(tree::Args),
    Update(update::Args),
    Upgrade(upgrade::Args),
    Upload(upload::Args),
    #[clap(alias = "project")]
    Workspace(workspace::Args),
    #[command(external_subcommand)]
    External(Vec<String>),
}

/// Configuration for lock file usage, used by LockFileUpdateConfig
#[derive(Parser, Debug, Default, Clone)]
pub struct LockFileUsageConfig {
    /// Install the environment as defined in the lock file, doesn't update
    /// lock file if it isn't up-to-date with the manifest file.
    #[clap(
        long,
        env = "PIXI_FROZEN",
        help_heading = consts::CLAP_UPDATE_OPTIONS
    )]
    pub frozen: bool,
    /// Check if lock file is up-to-date before installing the environment,
    /// aborts when lock file isn't up-to-date with the manifest file.
    #[clap(
        long,
        env = "PIXI_LOCKED",
        help_heading = consts::CLAP_UPDATE_OPTIONS
    )]
    pub locked: bool,
}

impl LockFileUsageConfig {
    pub fn to_usage(&self) -> LockFileUsage {
        if self.locked {
            LockFileUsage::Locked
        } else if self.frozen {
            LockFileUsage::Frozen
        } else {
            LockFileUsage::Update
        }
    }
}

/// Parses `argv` like [`Args::try_parse_from`], but also returns the
/// [`ArgMatches`], which know where each value came from.
fn parse_args_from<I, T>(argv: I) -> Result<(Args, ArgMatches), clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let matches = Args::command().try_get_matches_from(argv)?;
    // Not `from_arg_matches_mut`: that moves the values out of `matches`,
    // and their sources with them.
    let args =
        Args::from_arg_matches(&matches).map_err(|error| error.format(&mut Args::command()))?;
    Ok((args, matches))
}

pub async fn execute() -> miette::Result<ExitCode> {
    let (args, matches) = match parse_args_from(env::args_os()) {
        Ok(parsed) => parsed,
        Err(error) => {
            set_console_colors(None);
            let exit_code = process_exit::exit_code_from_code(error.exit_code());
            crate::shared::stdout::ignore_broken_pipe(error.print()).into_diagnostic()?;
            return Ok(exit_code);
        }
    };

    // Must stay before anything that loads a config: every `Config` applies
    // this switch on top of its files, and a config loaded earlier would miss
    // it.
    if let Some(switch) = args.global_options.untrusted_code_exec_override(&matches) {
        pixi_config::set_untrusted_code_exec_override(switch)
            .expect("the untrusted-code-exec switch is stored once, here");
    }

    let no_progress = args.no_progress();
    set_console_colors(Some(&args.global_options.color));

    let use_colors = console::colors_enabled_stderr();
    let in_ci = matches!(env::var("CI").as_deref(), Ok("1" | "true"));
    let no_wrap = matches!(env::var("PIXI_NO_WRAP").as_deref(), Ok("1" | "true"));
    miette::set_hook(Box::new(move |_| {
        Box::new(
            miette::MietteHandlerOpts::default()
                .color(use_colors)
                .with_syntax_highlighting(miette_arborium::MietteHighlighter::new())
                .wrap_lines(!in_ci && !no_wrap)
                .build(),
        )
    }))?;

    if no_progress {
        global_multi_progress().set_draw_target(ProgressDrawTarget::hidden());
    }

    if args.list {
        print_installed_commands();
        return Ok(ExitCode::SUCCESS);
    }

    setup_logging(&args, use_colors)?;
    pixi_global::report::set_verbosity(args.global_options.report_verbosity());

    let (Some(command), global_options) = (args.command, args.global_options) else {
        return Ok(ExitCode::from(2));
    };

    execute_command(command, &global_options).await
}

#[cfg(feature = "console-subscriber")]
fn setup_logging(_args: &Args, _use_colors: bool) -> miette::Result<()> {
    console_subscriber::init();
    Ok(())
}

#[cfg(not(feature = "console-subscriber"))]
fn setup_logging(args: &Args, use_colors: bool) -> miette::Result<()> {
    use pixi_utils::indicatif::IndicatifWriter;
    use tracing_subscriber::{
        EnvFilter, filter::LevelFilter, prelude::__tracing_subscriber_SubscriberExt,
        util::SubscriberInitExt,
    };

    let (low_level_filter, level_filter, pixi_level) = match args.log_level_filter() {
        LevelFilter::OFF => (LevelFilter::OFF, LevelFilter::OFF, LevelFilter::OFF),
        LevelFilter::ERROR => (LevelFilter::ERROR, LevelFilter::ERROR, LevelFilter::WARN),
        LevelFilter::WARN => (LevelFilter::WARN, LevelFilter::WARN, LevelFilter::INFO),
        LevelFilter::INFO => (LevelFilter::WARN, LevelFilter::INFO, LevelFilter::DEBUG),
        LevelFilter::DEBUG => (LevelFilter::INFO, LevelFilter::DEBUG, LevelFilter::TRACE),
        LevelFilter::TRACE => (LevelFilter::TRACE, LevelFilter::TRACE, LevelFilter::TRACE),
    };

    // Check if CLI verbosity flags were explicitly set
    let cli_verbosity_set = args.global_options.verbose > 0 || args.global_options.quiet > 0;

    // Build the filter with appropriate precedence:
    // - If CLI flags are set (--quiet/-v), use them and ignore RUST_LOG
    // - If no CLI flags, try and RUST_LOG if available
    let env_filter = if cli_verbosity_set {
        // CLI flags take precedence i.e. ignore RUST_LOG
        EnvFilter::builder()
            .with_default_directive(level_filter.into())
            .parse(format!(
                "apple_codesign=off,pixi={pixi_level},pixi_command_dispatcher={pixi_level},pixi_core={pixi_level},rattler_upload={pixi_level},uv_resolver={pixi_level},resolvo={low_level_filter}"
            ))
            .into_diagnostic()?
    } else {
        // No CLI flags - use RUST_LOG if set
        // Parse RUST_LOG because we need to set it other our other directives
        let env_directives = env::var("RUST_LOG").unwrap_or_default();
        let original_directives = format!(
            "apple_codesign=off,pixi={pixi_level},pixi_command_dispatcher={pixi_level},pixi_core={pixi_level},rattler_upload={pixi_level},uv_resolver={pixi_level},resolvo={low_level_filter}",
        );
        // Concatenate both directives where the LOG overrides the potential original directives
        let final_directives = if env_directives.is_empty() {
            original_directives
        } else {
            format!("{original_directives},{env_directives}")
        };

        EnvFilter::builder()
            .with_default_directive(level_filter.into())
            .parse(&final_directives)
            .into_diagnostic()?
    };

    // Set up the tracing subscriber
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(use_colors)
        // Our log messages embed `console::style` colours, which the default
        // sanitization would print as literal `\x1b` sequences
        .with_ansi_sanitization(false)
        .with_target(pixi_level >= LevelFilter::INFO)
        .with_writer(IndicatifWriter::new(pixi_progress::global_multi_progress()))
        .without_time();

    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .init();
    Ok(())
}

/// Maps command enum variants to their actual function handlers.
pub async fn execute_command(
    command: Command,
    global_options: &GlobalOptions,
) -> miette::Result<ExitCode> {
    let result = match command {
        Command::Completion(cmd) => completion::execute(cmd).map(|()| ExitCode::SUCCESS),
        Command::Config(cmd) => config::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Init(cmd) => init::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Add(cmd) => add::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Clean(cmd) => clean::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Run(cmd) => run::execute(cmd).await,
        Command::Global(cmd) => global::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Auth(cmd) => rattler::cli::auth::execute(
            cmd.with_default_oauth_audience("prefix.dev", "https://api.basilisk.prefix.dev"),
        )
        .await
        .into_diagnostic()
        .map(|()| ExitCode::SUCCESS),
        Command::Install(cmd) => install::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::InstallPing(cmd) => install_ping::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Reinstall(cmd) => reinstall::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Shell(cmd) => shell::execute(cmd).await,
        Command::ShellHook(cmd) => shell_hook::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Task(cmd) => task::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Info(cmd) => info::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Import(cmd) => import::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Publish(cmd) => publish::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Upload(cmd) => upload::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Search(cmd) => search::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Workspace(cmd) => workspace::execute(cmd).await,
        Command::Remove(cmd) => remove::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        #[cfg(feature = "self_update")]
        Command::SelfUpdate(cmd) => self_update::execute(cmd, global_options)
            .await
            .map(|()| ExitCode::SUCCESS),
        #[cfg(not(feature = "self_update"))]
        Command::SelfUpdate(cmd) => self_update::execute_stub(cmd, global_options)
            .await
            .map(|()| ExitCode::SUCCESS),
        Command::List(cmd) => list::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Tree(cmd) => tree::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Update(cmd) => update::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Upgrade(cmd) => upgrade::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Lock(cmd) => lock::execute(cmd).await.map(|()| ExitCode::SUCCESS),
        Command::Exec(args) => exec::execute(args).await,
        Command::Build(args) => build::execute(args).await.map(|()| ExitCode::SUCCESS),
        Command::External(args) => command_info::execute_external_command(args),
    };

    pixi_reporters::display_channel_notices();
    result.map_err(offline::attach_offline_hint)
}

/// Whether to use colored log format.
/// Option `Auto` enables color output only if the logging is done to a terminal
/// and  `NO_COLOR` environment variable is not set.
#[derive(clap::ValueEnum, Debug, Clone, Default)]
pub enum ColorOutput {
    Always,
    Never,

    #[default]
    Auto,
}

/// Applies the color choice to `console` and to clap's help and error output.
///
/// `color` is the parsed `--color` or `PIXI_COLOR`. Without it, e.g. when
/// printing help or an argument error, `PIXI_COLOR` is read directly.
fn set_console_colors(color: Option<&ColorOutput>) {
    // Honor FORCE_COLOR and NO_COLOR environment variables.
    // Those take precedence over the CLI flag and PIXI_COLOR
    let color = if env::var("FORCE_COLOR").is_ok() {
        ColorOutput::Always
    } else if env::var("NO_COLOR").is_ok() {
        ColorOutput::Never
    } else {
        color
            .cloned()
            .or_else(|| {
                env::var("PIXI_COLOR")
                    .ok()
                    .and_then(|value| ColorOutput::from_str(&value, false).ok())
            })
            .unwrap_or_default()
    };

    match color {
        ColorOutput::Always => {
            console::set_colors_enabled(true);
            console::set_colors_enabled_stderr(true);
            colorchoice::ColorChoice::Always.write_global();
        }
        ColorOutput::Never => {
            console::set_colors_enabled(false);
            console::set_colors_enabled_stderr(false);
            colorchoice::ColorChoice::Never.write_global();
        }
        // Let `console` and clap detect if colors should be enabled
        ColorOutput::Auto => {}
    };
}

pub fn get_styles() -> clap::builder::Styles {
    clap::builder::Styles::styled()
        .usage(
            Style::new()
                .bold()
                .underline()
                .fg_color(Some(Color::Ansi(AnsiColor::BrightGreen))),
        )
        .header(
            Style::new()
                .bold()
                .underline()
                .fg_color(Some(Color::Ansi(AnsiColor::BrightGreen))),
        )
        .literal(Style::new().fg_color(Some(Color::Ansi(AnsiColor::BrightCyan))))
        .invalid(
            Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Red))),
        )
        .error(
            Style::new()
                .bold()
                .fg_color(Some(Color::Ansi(AnsiColor::Red))),
        )
        .valid(
            Style::new()
                .bold()
                .underline()
                .fg_color(Some(Color::Ansi(AnsiColor::Green))),
        )
        .placeholder(Style::new().fg_color(Some(Color::Ansi(AnsiColor::BrightCyan))))
}

/// Print all installed commands (built-in and external extensions)
fn print_installed_commands() {
    use std::collections::BTreeMap;

    let use_colors = console::colors_enabled_stderr();

    // Header
    if use_colors {
        println!(
            "{}",
            console::style("Installed Commands:")
                .bold()
                .underlined()
                .bright()
                .green()
        );
    } else {
        println!("Installed Commands:");
    }

    // Built-in commands
    let mut builtins: BTreeMap<String, Option<String>> = BTreeMap::new();
    for sc in Args::command().get_subcommands() {
        builtins.insert(
            sc.get_name().to_string(),
            sc.get_about().map(|s| s.to_string()),
        );
    }

    for (name, about) in builtins {
        let summary = about
            .as_deref()
            .and_then(|s| s.lines().next())
            .unwrap_or("");
        if use_colors {
            println!(
                "    {} {}",
                console::style(format!("{name:<20}")).bright().cyan(),
                summary
            );
        } else {
            println!("    {name:<20} {summary}");
        }
    }

    // External commands (pixi-*)
    let mut external_names: Vec<String> =
        command_info::find_external_commands().into_keys().collect();
    external_names.sort();

    for name in external_names {
        let via = format!("(via pixi-{name})");
        if use_colors {
            println!(
                "    {} {}",
                console::style(format!("{name:<20}")).bright().cyan(),
                via
            );
        } else {
            println!("    {name:<20} {via}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_selector_is_exposed_only_by_the_explicit_allowlist() {
        fn collect(
            command: &clap::Command,
            parent: &str,
            commands: &mut std::collections::BTreeSet<String>,
        ) {
            let path = if parent.is_empty() {
                command.get_name().to_string()
            } else {
                format!("{parent} {}", command.get_name())
            };
            if command
                .get_arguments()
                .any(|argument| argument.get_long() == Some("script") && !argument.is_hide_set())
            {
                commands.insert(path.clone());
            }
            for subcommand in command.get_subcommands() {
                collect(subcommand, &path, commands);
            }
        }

        let command = Args::command();
        command.clone().debug_assert();

        let mut actual = std::collections::BTreeSet::new();
        collect(&command, "", &mut actual);

        let expected = [
            "pixi add",
            "pixi init",
            "pixi install",
            "pixi list",
            "pixi lock",
            "pixi remove",
            "pixi run",
            "pixi tree",
            "pixi update",
            "pixi workspace channel",
            "pixi workspace export conda-environment",
            "pixi workspace export conda-explicit-spec",
            "pixi workspace platform",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn workspace_only_mutations_reject_the_script_selector() {
        for command in [
            &["workspace", "description", "get"][..],
            &["workspace", "environment", "list"],
            &["workspace", "feature", "list"],
            &["workspace", "name", "get"],
            &["workspace", "register", "list"],
            &["workspace", "requires-pixi", "get"],
            &["workspace", "version", "get"],
            &["task", "list"],
        ] {
            let mut args = vec!["pixi"];
            args.extend_from_slice(command);
            args.extend(["--script", "example.py"]);
            assert!(
                Args::try_parse_from(args).is_err(),
                "`pixi {}` unexpectedly accepted --script",
                command.join(" ")
            );
        }
    }

    #[test]
    fn shared_script_selector_parses_and_conflicts_at_the_command_level() {
        let parsed =
            Args::try_parse_from(["pixi", "run", "-s", "example.py", "python", "-V"]).unwrap();
        let Some(Command::Run(run)) = parsed.command else {
            panic!("expected the run command");
        };
        assert_eq!(
            run.workspace_config.script.as_deref(),
            Some(std::path::Path::new("example.py"))
        );

        assert!(
            Args::try_parse_from([
                "pixi",
                "run",
                "--script",
                "example.py",
                "--manifest-path",
                "pixi.toml",
                "python",
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "pixi",
                "run",
                "--script",
                "example.py",
                "--workspace",
                "registered",
                "python",
            ])
            .is_err()
        );
    }

    #[test]
    fn script_execution_forwards_trailing_arguments() {
        let parsed = Args::try_parse_from([
            "pixi",
            "run",
            "--frozen",
            "--script",
            "example.py",
            "first",
            "--second",
        ])
        .unwrap();
        let Some(Command::Run(run)) = parsed.command else {
            panic!("expected the run command");
        };
        assert_eq!(
            run.workspace_config.script.as_deref(),
            Some(std::path::Path::new("example.py"))
        );
        assert_eq!(run.task, ["first", "--second"]);
        assert!(run.lock_and_install_config.lock_file_usage().is_ok());
    }

    #[test]
    fn script_initialization_is_available_on_init() {
        let parsed = Args::try_parse_from(["pixi", "init", "--script", "example.py"]).unwrap();
        let Some(Command::Init(init)) = parsed.command else {
            panic!("expected the init command");
        };
        assert_eq!(
            init.script.as_deref(),
            Some(std::path::Path::new("example.py"))
        );
    }

    #[test]
    fn test_clap_boolean_env_var_behavior() {
        // Test PIXI_FROZEN=true
        temp_env::with_var("PIXI_FROZEN", Some("true"), || {
            let result = LockFileUsageConfig::try_parse_from(["test"]);
            assert!(result.is_ok());
            let parsed = result.unwrap();
            assert!(
                parsed.frozen,
                "Expected PIXI_FROZEN=true to set frozen=true"
            );
            let usage = parsed.to_usage();
            assert!(matches!(
                usage,
                pixi_core::environment::LockFileUsage::Frozen
            ));
        });

        // Test PIXI_FROZEN=false
        temp_env::with_var("PIXI_FROZEN", Some("false"), || {
            let result = LockFileUsageConfig::try_parse_from(["test"]);
            assert!(result.is_ok());
            let parsed = result.unwrap();
            assert!(
                !parsed.frozen,
                "Expected PIXI_FROZEN=false to set frozen=false"
            );
            let usage = parsed.to_usage();
            assert!(matches!(
                usage,
                pixi_core::environment::LockFileUsage::Update
            ));
        });

        // Test unset
        temp_env::with_var_unset("PIXI_FROZEN", || {
            let result = LockFileUsageConfig::try_parse_from(["test"]);
            assert!(result.is_ok());
            let parsed = result.unwrap();
            assert!(!parsed.frozen, "Expected unset PIXI_FROZEN to be false");
        });
    }

    #[test]
    fn test_cli_args_override_env_vars() {
        // Test that CLI arguments take precedence over environment variables
        temp_env::with_var("PIXI_FROZEN", Some("false"), || {
            let result = LockFileUsageConfig::try_parse_from(["test", "--frozen"]);
            assert!(result.is_ok());
            let parsed = result.unwrap();
            let usage = parsed.to_usage();
            assert!(matches!(
                usage,
                pixi_core::environment::LockFileUsage::Frozen
            ));
        });
    }

    #[test]
    fn test_locked_env_and_precedence() {
        // PIXI_FROZEN=true and PIXI_LOCKED=false should work
        temp_env::with_vars(
            vec![
                ("PIXI_FROZEN", Some("true")),
                ("PIXI_LOCKED", Some("false")),
            ],
            || {
                let parsed = LockFileUsageConfig::try_parse_from(["test"]).unwrap();
                let usage = parsed.to_usage();
                assert!(matches!(
                    usage,
                    pixi_core::environment::LockFileUsage::Frozen
                ));
            },
        );

        // PIXI_FROZEN=true and PIXI_LOCKED=true should select Locked (locked wins)
        temp_env::with_vars(
            vec![("PIXI_FROZEN", Some("true")), ("PIXI_LOCKED", Some("true"))],
            || {
                let parsed = LockFileUsageConfig::try_parse_from(["test"]).unwrap();
                let usage = parsed.to_usage();
                assert!(matches!(
                    usage,
                    pixi_core::environment::LockFileUsage::Locked
                ));
            },
        );
    }

    /// The switch of this invocation, as `execute` would store it.
    fn untrusted_code_exec_switch(argv: &[&str]) -> Option<UntrustedCodeExecOverride> {
        let (args, matches) = parse_args_from(argv).unwrap();
        args.global_options.untrusted_code_exec_override(&matches)
    }

    #[test]
    fn no_untrusted_code_exec_flag_is_accepted_anywhere() {
        let disabled_by_flag = Some(UntrustedCodeExecOverride {
            untrusted_code_exec: false,
            origin: UntrustedCodeExecOrigin::Cli,
        });
        temp_env::with_var_unset("PIXI_NO_UNTRUSTED_CODE_EXEC", || {
            // Not given: nothing to store, the config files decide.
            assert_eq!(untrusted_code_exec_switch(&["pixi", "run", "x"]), None);
            assert_eq!(untrusted_code_exec_switch(&["pixi", "info"]), None);

            // Before or after the subcommand, also for nested subcommands.
            assert_eq!(
                untrusted_code_exec_switch(&["pixi", "--no-untrusted-code-exec", "run", "x"]),
                disabled_by_flag
            );
            assert_eq!(
                untrusted_code_exec_switch(&["pixi", "run", "--no-untrusted-code-exec", "x"]),
                disabled_by_flag
            );
            assert_eq!(
                untrusted_code_exec_switch(&[
                    "pixi",
                    "global",
                    "install",
                    "--no-untrusted-code-exec",
                    "x"
                ]),
                disabled_by_flag
            );

            // `=false` turns the restriction off again, e.g. to override a
            // config file.
            assert_eq!(
                untrusted_code_exec_switch(&["pixi", "info", "--no-untrusted-code-exec=false"]),
                Some(UntrustedCodeExecOverride {
                    untrusted_code_exec: true,
                    origin: UntrustedCodeExecOrigin::Cli,
                })
            );

            // The value must be attached with `=`, so the flag never swallows
            // a positional argument.
            assert_eq!(
                untrusted_code_exec_switch(&["pixi", "run", "--no-untrusted-code-exec", "false"]),
                disabled_by_flag
            );
        });
    }

    #[test]
    fn no_untrusted_code_exec_env_var() {
        // Boolish values are accepted and attributed to the environment.
        for (value, untrusted_code_exec) in [
            ("1", false),
            ("true", false),
            ("yes", false),
            ("on", false),
            ("0", true),
            ("false", true),
            ("no", true),
            ("off", true),
        ] {
            temp_env::with_var("PIXI_NO_UNTRUSTED_CODE_EXEC", Some(value), || {
                assert_eq!(
                    untrusted_code_exec_switch(&["pixi", "run", "x"]),
                    Some(UntrustedCodeExecOverride {
                        untrusted_code_exec,
                        origin: UntrustedCodeExecOrigin::Env,
                    }),
                    "PIXI_NO_UNTRUSTED_CODE_EXEC={value}"
                );
            });
        }

        // The flag wins over the environment variable, and the origin says so.
        temp_env::with_var("PIXI_NO_UNTRUSTED_CODE_EXEC", Some("1"), || {
            assert_eq!(
                untrusted_code_exec_switch(&["pixi", "run", "--no-untrusted-code-exec=false", "x"]),
                Some(UntrustedCodeExecOverride {
                    untrusted_code_exec: true,
                    origin: UntrustedCodeExecOrigin::Cli,
                })
            );
        });

        // Any other value, including an empty one, is a hard error (like
        // `PIXI_OFFLINE`), so a typo cannot silently leave untrusted code
        // execution enabled.
        for value in ["maybe", ""] {
            temp_env::with_var("PIXI_NO_UNTRUSTED_CODE_EXEC", Some(value), || {
                let error = parse_args_from(["pixi", "run", "x"]).unwrap_err();
                assert_eq!(
                    error.kind(),
                    clap::error::ErrorKind::ValueValidation,
                    "PIXI_NO_UNTRUSTED_CODE_EXEC={value:?}: {error}"
                );
                assert!(
                    error.to_string().contains("--no-untrusted-code-exec"),
                    "{error}"
                );
            });
        }
    }
}
