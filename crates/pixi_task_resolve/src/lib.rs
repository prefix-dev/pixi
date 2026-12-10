//! Resolves Pixi tasks from a workspace manifest into steps that run them.
//!
//! Running `pixi run <task>` takes two phases. Resolution reads the manifest:
//! it picks the environment the task runs in, follows `depends-on`, merges
//! arguments, and renders templates for one platform. Execution runs the
//! result in an activated environment. This crate does resolution and
//! nothing else. It reads only the manifest, never the machine, so its
//! output is the same whether the tasks will run here or somewhere else.
//! [`pixi_task_runner`] does execution.
//!
//! The crate splits that work into these modules:
//!
//! - [`ManifestEnvironment`] is one environment as the manifest declares it,
//!   with its tasks per platform.
//! - [`PlatformResolver`] is the one decision this crate leaves to its
//!   caller: which platform each environment resolves for, and whether that
//!   environment can run at all where the tasks will run.
//! - [`SearchEnvironments`] owns the rules that map a task name to an
//!   environment (`--environment`, the default environment,
//!   `default-environment`, ambiguity), and asks the resolver about each
//!   environment at most once.
//! - [`TaskGraph`] owns the task the user asked for and everything it
//!   depends on, each with its environment, platform and arguments.
//! - [`TaskGraph::steps`] and [`render_script`] turn resolved tasks into the
//!   [`TaskStep`](pixi_task_runner::TaskStep)s that run them.
//!
//! Errors are typed per phase: [`FindTaskError`] when a name matches no
//! single environment, and [`TaskGraphError`] for everything that can stop a
//! graph being built. Both carry the resolver's own error unchanged.

mod environment;
mod error;
mod graph;
mod platform;
mod search;
mod step;
#[cfg(test)]
mod testing;

pub use environment::ManifestEnvironment;
pub use error::{
    AmbiguousTaskError, InvalidArgValueError, MissingArgError, MissingTaskError,
    UnrunnableTaskError,
};
pub use graph::{GraphDependency, PreferExecutable, TaskGraph, TaskGraphError, TaskId, TaskNode};
pub use platform::{PlatformResolver, Unresolved};
pub use search::{
    AmbiguousTask, DisambiguateFn, DisambiguationError, DisambiguationSource, FindTaskError,
    FindTaskSource, NoDisambiguation, SearchEnvironments, TaskAndEnvironment, TaskDisambiguation,
};
pub use step::render_script;
