use clap::CommandFactory;
use is_executable::IsExecutable;
use pixi_config::pixi_home;
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use super::{Args, Command, get_styles, process_exit};

/// Get all built-in command names including aliases (discovered dynamically from clap)
fn get_builtin_commands_with_aliases() -> Vec<String> {
    let mut commands = Vec::new();

    for subcommand in Args::command().get_subcommands() {
        // Add main command name
        commands.push(subcommand.get_name().to_string());

        // Add all aliases
        commands.extend(subcommand.get_all_aliases().map(|alias| alias.to_string()));
    }

    commands
}

/// All available commands (built-in + external)
fn get_all_available_commands() -> Vec<String> {
    let mut all_commands = HashSet::new();

    all_commands.extend(get_builtin_commands_with_aliases());

    all_commands.extend(find_external_commands().into_keys());

    all_commands.into_iter().collect()
}

/// Find similar commands using Jaro similarity
fn find_similar_commands(input: &str) -> Vec<String> {
    let available_commands = get_all_available_commands();
    let mut suggestions: Vec<(f64, String)> = Vec::new();
    let threshold = 0.6;

    let input_len = input.chars().count();

    for command in available_commands {
        // Jaro similarity is not normalised by length, so a one-character
        // command scores above the threshold against any long input that
        // happens to contain that character. Skip anything shorter than half
        // the input, which keeps the short aliases as suggestions for short
        // typos without letting them beat a real near-match.
        if command.chars().count() * 2 < input_len {
            continue;
        }

        let similarity = strsim::jaro(input, &command);
        if similarity > threshold {
            suggestions.push((similarity, command));
        }
    }

    // Sort by similarity (ascending), (most similar at the end)
    suggestions.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    suggestions.into_iter().map(|(_, cmd)| cmd).collect()
}

/// Find all external commands available in PATH
pub(crate) fn find_external_commands() -> HashMap<String, PathBuf> {
    let mut commands = HashMap::new();

    if let Some(dirs) = search_directories() {
        for dir in dirs {
            if let Ok(entries) = fs_err::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        // Check if it's a pixi extension
                        if let Some(cmd_name) = name.strip_prefix("pixi-") {
                            // Remove .exe suffix on Windows
                            let cmd_name = {
                                #[cfg(target_family = "windows")]
                                {
                                    cmd_name
                                        .strip_suffix(env::consts::EXE_SUFFIX)
                                        .unwrap_or(cmd_name)
                                }
                                #[cfg(not(target_family = "windows"))]
                                {
                                    cmd_name
                                }
                            };

                            let path = entry.path();
                            if path.is_executable() {
                                commands.insert(cmd_name.to_string(), path);
                            }
                        }
                    }
                }
            }
        }
    }

    commands
}

/// Find a specific external subcommand by name
/// Based on cargo's find_external_subcommand function
pub fn find_external_subcommand(cmd: &str) -> Option<PathBuf> {
    let command_exe = format!("pixi-{}{}", cmd, env::consts::EXE_SUFFIX);
    search_directories().and_then(|dirs| {
        dirs.into_iter()
            .map(|dir| dir.join(&command_exe))
            .find(|path| path.is_executable())
    })
}

/// An error from running an external `pixi-<name>` subcommand.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub(crate) enum ExternalCommandError {
    #[error("no external subcommand was passed")]
    NoSubcommand,

    #[error("failed to set the ctrl-c handler")]
    CtrlCHandler(#[source] ctrlc::Error),

    #[error("failed to print the unrecognized subcommand error")]
    PrintUnrecognized(#[source] std::io::Error),

    #[cfg(target_family = "unix")]
    #[error("failed to execute command '{program}'")]
    Exec {
        program: String,
        #[source]
        source: std::io::Error,
    },

    #[cfg(target_family = "windows")]
    #[error("failed to spawn the child process '{program}'")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },

    #[cfg(target_family = "windows")]
    #[error("failed to wait for the child process '{program}'")]
    Wait {
        program: String,
        #[source]
        source: std::io::Error,
    },
}

/// Execute an external subcommand
pub fn execute_external_command(args: Vec<String>) -> miette::Result<ExitCode> {
    execute_external_command_inner(args).map_err(miette::Report::new)
}

fn execute_external_command_inner(args: Vec<String>) -> Result<ExitCode, ExternalCommandError> {
    let command_name = args.first().ok_or(ExternalCommandError::NoSubcommand)?;
    let command_args = &args[1..];

    if let Some(path) = find_external_subcommand(command_name) {
        ctrlc::set_handler(move || {}).map_err(ExternalCommandError::CtrlCHandler)?;

        let mut command = std::process::Command::new(&path);
        command.args(command_args);
        imp::execute_command(command)
    } else {
        let mut suggestions = find_similar_commands(command_name);
        let styles = get_styles();
        let invalid = styles.get_invalid();
        let tip = styles.get_valid();
        let mut message = format!("unrecognized subcommand '{invalid}{command_name}{invalid:#}'");

        if let Some(most_similar) = suggestions.pop() {
            message.push_str(&format!(
                "\n\n  {tip}tip{tip:#}: a similar subcommand exists: '{tip}{most_similar}{tip:#}'",
            ));
        }

        let error = Command::command()
            .styles(styles)
            .error(clap::error::ErrorKind::InvalidSubcommand, message);
        let exit_code = process_exit::exit_code_from_code(error.exit_code());
        crate::shared::stdout::ignore_broken_pipe(error.print())
            .map_err(ExternalCommandError::PrintUnrecognized)?;
        Ok(exit_code)
    }
}

/// Get directories to search for external commands by looking over PATH and pixi global directory
fn search_directories() -> Option<Vec<PathBuf>> {
    let mut directories = Vec::new();

    // PATH directories
    if let Some(path_dirs) = env::var_os("PATH") {
        directories.extend(env::split_paths(&path_dirs));
    }

    // pixi global bin directory
    if let Some(pixi_home_path) = pixi_home() {
        let global_bin = pixi_home_path.join("bin");
        directories.push(global_bin);
    }

    if directories.is_empty() {
        None
    } else {
        Some(directories)
    }
}

#[cfg(target_family = "unix")]
mod imp {
    use std::os::unix::process::CommandExt;

    use super::ExternalCommandError;

    pub(crate) fn execute_command(
        mut command: std::process::Command,
    ) -> Result<std::process::ExitCode, ExternalCommandError> {
        let source = command.exec();
        Err(ExternalCommandError::Exec {
            program: command.get_program().to_string_lossy().into_owned(),
            source,
        })
    }
}

#[cfg(target_family = "windows")]
mod imp {
    use super::ExternalCommandError;

    /// On windows, we will rely on spawning the child process
    /// using `CreateProcess``
    /// and waiting for it to complete, since we cannot use `exec`.
    pub(crate) fn execute_command(
        mut command: std::process::Command,
    ) -> Result<std::process::ExitCode, ExternalCommandError> {
        let program = command.get_program().to_string_lossy().into_owned();
        let mut child = command
            .spawn()
            .map_err(|source| ExternalCommandError::Spawn {
                program: program.clone(),
                source,
            })?;

        let status = child
            .wait()
            .map_err(|source| ExternalCommandError::Wait { program, source })?;

        Ok(super::process_exit::exit_code_from_status(status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tee_suggests_tree() {
        let suggestions = find_similar_commands("tee");
        assert!(suggestions.contains(&"tree".to_string()));
    }

    #[test]
    fn test_long_nonsense_does_not_suggest_a_single_character_alias() {
        assert!(find_similar_commands("foo-bar-spam").is_empty());
    }

    #[test]
    fn test_common_typos_still_resolve() {
        // spellchecker:off
        for (typo, expected) in [
            ("isntall", "install"),
            ("remvoe", "remove"),
            ("serch", "search"),
            ("tre", "tree"),
        ] {
            // spellchecker:on
            let suggestions = find_similar_commands(typo);
            assert!(
                suggestions.contains(&expected.to_string()),
                "{typo} should still suggest {expected}, got {suggestions:?}"
            );
        }
    }

    #[test]
    fn test_short_typo_still_suggests_a_single_character_alias() {
        let suggestions = find_similar_commands("xx");
        assert!(suggestions.contains(&"x".to_string()));
    }
}
