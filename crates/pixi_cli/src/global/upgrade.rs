use clap::Parser;
use rattler_conda_types::Subdir;

use crate::{cli_config::ChannelsConfig, global::GlobalCommandError, has_specs::HasSpecs};

/// Upgrade specific package which is installed globally.
/// This command has been removed, please use `pixi global update` instead
#[derive(Parser, Debug)]
pub struct Args {
    /// Specifies the packages to upgrade.
    pub specs: Vec<String>,

    #[clap(flatten)]
    channels: ChannelsConfig,

    /// The platform to install the package for.
    #[clap(long, default_value_t = Subdir::current().unwrap_or(Subdir::NoArch))]
    platform: Subdir,
}

impl HasSpecs for Args {
    fn packages(&self) -> Vec<&str> {
        self.specs.iter().map(AsRef::as_ref).collect()
    }
}

pub async fn execute(_args: Args) -> Result<(), GlobalCommandError> {
    Err(GlobalCommandError::UpgradeRemoved)
}
