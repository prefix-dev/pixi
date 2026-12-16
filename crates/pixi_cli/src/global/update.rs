use crate::cli_interface::cli_global_context;
use crate::global::{
    EnvironmentAction, GlobalCommandError, report_failed_environment, report_failed_environments,
};
use clap::Parser;
use pixi_config::{Config, ConfigCli};
use pixi_global::EnvironmentName;
use pixi_global::report::EnvStatus;

/// Update global environments to the latest compatible package versions.
///
/// If no environments are specified, all global environments are updated.
/// Additionally, installed environments that are no longer listed in the global
/// manifest are removed.
#[derive(Parser, Debug, Clone)]
pub struct Args {
    /// The environments to update. Defaults to all environments.
    environments: Option<Vec<EnvironmentName>>,

    #[clap(flatten)]
    config: ConfigCli,
}

pub async fn execute(args: Args) -> Result<(), GlobalCommandError> {
    let config = Config::try_with_cli_config(&args.config)?;
    let project = pixi_global::Project::discover_or_create()
        .await?
        .with_cli_config(config.clone());

    // Environments the user named get a block even when nothing changed;
    // a sweep over all of them counts the unchanged ones instead.
    let named_environments = args.environments.is_some();
    let mut context = cli_global_context(project);
    let result = context.update_environments(args.environments).await?;
    let project = context.project();

    result.pruned.report(project).await;

    let mut unchanged = 0;
    let mut errors: Vec<(EnvironmentName, GlobalCommandError)> = Vec::new();
    for (env_name, outcome) in result.environments {
        match outcome {
            Ok(state_changes) => {
                for env_report in state_changes.reports_or_warn(project).await {
                    if !named_environments && env_report.status == Some(EnvStatus::Unchanged) {
                        unchanged += 1;
                    } else {
                        pixi_global::report::print(&env_report);
                    }
                }
            }
            Err(err) => {
                report_failed_environment(&env_name);
                errors.push((env_name, err.into()));
            }
        }
    }

    pixi_global::report::print_unchanged_summary(unchanged);
    pixi_global::report::print_nothing_to_do();

    report_failed_environments(EnvironmentAction::Update, errors)
}
