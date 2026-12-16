// This crate is an edge of the error handling, where errors become `miette::Report`s.
#![allow(clippy::disallowed_types, clippy::disallowed_macros)]

mod config;
mod protocol;
mod rattler_build;

use protocol::RattlerBuildBackendInstantiator;

#[tokio::main]
pub async fn main() {
    if let Err(err) = pixi_build_backend::cli::main(RattlerBuildBackendInstantiator::new).await {
        eprintln!("{err:?}");
        std::process::exit(1);
    }
}
