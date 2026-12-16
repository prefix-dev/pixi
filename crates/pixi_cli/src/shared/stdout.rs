//! Writing a command's output to stdout.

use std::{
    fmt::Display,
    io::{self, Write},
};

/// Writing a command's output to stdout failed for a reason other than a
/// closed pipe, such as a full disk.
#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("failed to write to stdout")]
pub struct StdoutError(#[source] pub(crate) io::Error);

/// Treat a closed output pipe as successful completion.
pub(crate) fn ignore_broken_pipe(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// Writes `output` to stdout and flushes it. A closed pipe (`| head`) counts
/// as success.
pub(crate) fn print(output: &str) -> Result<(), StdoutError> {
    let mut stdout = io::stdout().lock();
    ignore_broken_pipe(
        stdout
            .write_all(output.as_bytes())
            .and_then(|()| stdout.flush()),
    )
    .map_err(StdoutError)
}

/// Like [`print`], followed by a newline.
pub(crate) fn println(output: impl Display) -> Result<(), StdoutError> {
    print(&format!("{output}\n"))
}
