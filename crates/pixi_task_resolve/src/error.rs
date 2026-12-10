//! Why a task name or its arguments do not resolve.
//!
//! These errors describe a problem with what the user asked for, in terms
//! they can act on: their messages and help name the task, the environments
//! and the arguments involved. They hold names and rendered values, never
//! references into the manifest, so they outlive the resolution that raised
//! them.

use std::fmt::{Display, Formatter};

use fancy_display::FancyDisplay;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_consts::consts;
use thiserror::Error;

use pixi_manifest::{EnvironmentName, PixiPlatformName, TaskName};

/// No environment that a search looked at defines the task.
#[derive(Debug, Error, Diagnostic)]
#[error("could not find the task '{0}'", task_name.fancy_display())]
pub struct MissingTaskError {
    /// The task that was asked for.
    pub task_name: TaskName,
}

/// The task exists in the workspace but not where the user asked to run it:
/// the selected environment doesn't define it, or the environments that do
/// don't apply to the selected platform / this machine.
#[derive(Debug, Error)]
pub struct UnrunnableTaskError {
    /// The task that was asked for.
    pub task_name: TaskName,
    /// Environments that define the task, for any of their platforms.
    pub environments: Vec<EnvironmentName>,
    /// The environment the user selected with `--environment`, if any.
    pub explicit_environment: Option<EnvironmentName>,
    /// The platform the task search was pinned to, if any.
    pub platform: Option<PixiPlatformName>,
}

impl Display for UnrunnableTaskError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the task '{}' is not available",
            self.task_name.fancy_display()
        )?;
        if let Some(environment) = &self.explicit_environment {
            write!(f, " in environment '{}'", environment.fancy_display())
        } else if let Some(platform) = &self.platform {
            write!(f, " for platform '{platform}'")
        } else {
            write!(f, " on this machine")
        }
    }
}

impl Diagnostic for UnrunnableTaskError {
    fn help<'a>(&'a self) -> Option<Box<dyn Display + 'a>> {
        let first = self.environments.first()?;
        Some(Box::new(format!(
            "The task is defined in environment(s): {}.\n\nRun it there with:\n\n\tpixi run --environment {} {}",
            self.environments
                .iter()
                .map(|env| env.as_str())
                .format(", "),
            first,
            self.task_name,
        )))
    }
}

/// More than one environment defines the task differently, and nothing
/// chose between them. Its help lists the environments and how to pick one
/// with `--environment`.
#[derive(Debug, Error)]
pub struct AmbiguousTaskError {
    /// The task that was asked for.
    pub task_name: TaskName,
    /// Every environment that defines the task; at least two.
    pub environments: Vec<EnvironmentName>,
}

impl Display for AmbiguousTaskError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "the task '{}' is ambiguous", self.task_name)
    }
}

impl Diagnostic for AmbiguousTaskError {
    fn help<'a>(&'a self) -> Option<Box<dyn Display + 'a>> {
        Some(Box::new(format!(
            "These environments provide the task '{task_name}': {}\n\nSpecify the '--environment' flag to run the task in a specific environment, e.g:.\n\n\tpixi run --environment {} {task_name}",
            self.environments
                .iter()
                .map(|env| env.as_str())
                .format(", "),
            self.environments
                .first()
                .expect("there should be at least two environment"),
            task_name = self.task_name
        )))
    }
}

/// A typed argument of a task received no value and has no default.
#[derive(Debug, Error)]
pub struct MissingArgError {
    /// The argument's name.
    pub arg: String,
    /// The task that declares the argument.
    pub task: String,
    /// The values the argument accepts, comma-separated, when it limits them.
    pub choices: Option<String>,
}

impl Display for MissingArgError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no value provided for argument '{}' of task '{}'",
            consts::TASK_STYLE.apply_to(&self.arg),
            consts::TASK_STYLE.apply_to(&self.task),
        )?;
        if let Some(choices) = &self.choices {
            write!(f, ", choose from: {}", consts::TASK_STYLE.apply_to(choices))?;
        }
        Ok(())
    }
}

/// A typed argument received a value outside the `choices` it declares.
#[derive(Debug, Error)]
pub struct InvalidArgValueError {
    /// The argument's name.
    pub arg: String,
    /// The task that declares the argument.
    pub task: String,
    /// The value it received.
    pub value: String,
    /// The values the argument accepts, comma-separated.
    pub choices: String,
}

impl Display for InvalidArgValueError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "got '{}' for argument '{}' of task '{}', choose from: {}",
            consts::TASK_ERROR_STYLE.apply_to(&self.value),
            consts::TASK_STYLE.apply_to(&self.arg),
            consts::TASK_STYLE.apply_to(&self.task),
            consts::TASK_STYLE.apply_to(&self.choices),
        )
    }
}
