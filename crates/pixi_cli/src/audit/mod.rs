//! `pixi audit`: audits the workspace lock file for known vulnerabilities.

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand, ValueEnum};
use itertools::Itertools;
use pixi_audit::{AuditReport, PackageEcosystem, Percentile, Policy, ThreatSourceStatus};
use pixi_core::{Workspace, WorkspaceLocator};
use rattler_lock::{LockFile, ParseCondaLockError};

use crate::cli_config::WorkspaceConfig;
use error::AuditCommandError;

mod accept;
mod clients;
mod error;
mod fix;
mod policy;
mod render;

use render::{
    annotations, human,
    sarif::{LockFileSource, SarifLog},
};

/// Audit the lock file of the workspace for known vulnerabilities.
///
/// Only the conda and PyPI packages in `pixi.lock` are audited. Other lock
/// files in the workspace, such as `Cargo.lock` or `package-lock.json`, are
/// not read. Conda-forge packages are checked with Basilisk and PyPI packages
/// with OSV. Packages from other channels, private indexes, Git, or paths are
/// listed as not audited. The audit never solves or installs.
///
/// Vulnerabilities are ranked by their EPSS percentile: how the predicted
/// chance of exploitation of a CVE ranks among all CVEs, so 95 means more
/// likely to be exploited than 95% of them. It is not a severity. CVEs in
/// CISA's catalog of known exploited vulnerabilities always come first.
///
/// Exits with 1 when a vulnerability fails the policy, or when the audit is
/// incomplete or cannot run. See
/// <https://pixi.sh/latest/security/#auditing-for-vulnerabilities> for
/// how to read and act on the report.
#[derive(Debug, Parser)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub workspace_config: WorkspaceConfig,

    #[clap(flatten)]
    pub config: NetworkConfigCli,

    /// Audit only this environment (repeatable).
    #[arg(long = "environment", short = 'e', value_name = "ENVIRONMENT")]
    pub environments: Vec<String>,

    /// Audit only this platform (repeatable).
    #[arg(long = "platform", short = 'p', value_name = "PLATFORM")]
    pub platforms: Vec<String>,

    #[clap(flatten)]
    pub policy: PolicyArgs,

    #[clap(flatten)]
    pub output: OutputArgs,
}

/// The configuration options that apply to commands that only make network
/// requests. `pixi audit fix` solves, so it takes all of them.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct NetworkConfigCli {
    /// Path to the file containing the authentication token.
    #[arg(long, help_heading = pixi_consts::consts::CLAP_CONFIG_OPTIONS)]
    pub auth_file: Option<PathBuf>,

    /// Run without network access, using only cached data. Commands fail if
    /// data is missing from the cache. Pass `--offline=false` to override an
    /// `offline` setting from the configuration.
    #[arg(
        long,
        env = "PIXI_OFFLINE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new(),
        help_heading = pixi_consts::consts::CLAP_CONFIG_OPTIONS
    )]
    pub offline: Option<bool>,

    #[clap(flatten)]
    pub tls: pixi_config::ConfigCliTls,
}

impl NetworkConfigCli {
    /// `config` with these options where it does not set them itself.
    fn fill(self, mut config: pixi_config::ConfigCli) -> pixi_config::ConfigCli {
        config.auth_file = config.auth_file.or(self.auth_file);
        config.offline = config.offline.or(self.offline);
        config.tls.tls_no_verify |= self.tls.tls_no_verify;
        config.tls.tls_root_certs = config.tls.tls_root_certs.or(self.tls.tls_root_certs);
        config
    }
}

impl From<NetworkConfigCli> for pixi_config::Config {
    fn from(cli: NetworkConfigCli) -> Self {
        pixi_config::ConfigCli {
            auth_file: cli.auth_file,
            offline: cli.offline,
            tls: cli.tls,
            ..Default::default()
        }
        .into()
    }
}

/// Options that decide which vulnerabilities fail.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct PolicyArgs {
    /// Fail for vulnerabilities at or above this EPSS percentile (0-100).
    /// Known exploited vulnerabilities fail regardless. Overrides
    /// `fail-on-percentile` of `[workspace.audit]`; the default is 90.
    #[arg(long, value_name = "PERCENTILE")]
    pub fail_on_percentile: Option<Percentile>,

    /// Report vulnerabilities in this ecosystem without failing the audit
    /// (repeatable).
    #[arg(long, value_enum, value_name = "ECOSYSTEM")]
    pub warn_only_ecosystem: Vec<WarnOnlyEcosystem>,
}

impl PolicyArgs {
    fn is_empty(&self) -> bool {
        self.fail_on_percentile.is_none() && self.warn_only_ecosystem.is_empty()
    }
}

/// Options of the report on stdout.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct OutputArgs {
    /// Show every vulnerability and every affected package instead of a
    /// preview. JSON and SARIF reports are always complete.
    #[arg(long, conflicts_with_all = ["json", "sarif"])]
    pub full: bool,

    /// Print the report as JSON, with every vulnerability match.
    #[arg(long, conflicts_with = "sarif")]
    pub json: bool,

    /// Print the report as SARIF 2.1.0, for GitHub code scanning and similar
    /// tools.
    #[arg(long)]
    pub sarif: bool,
}

impl OutputArgs {
    fn is_default(&self) -> bool {
        !self.full && !self.json && !self.sarif
    }

    fn format(&self) -> Format {
        if self.json {
            Format::Json
        } else if self.sarif {
            Format::Sarif
        } else {
            Format::Human
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    Fix(fix::Args),
    Accept(accept::Args),
}

/// The format of the report on stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// One entry per vulnerability, with a summary and next steps.
    Human,
    /// Pretty-printed JSON with every vulnerability match.
    Json,
    /// SARIF 2.1.0, for GitHub code scanning and similar tools.
    Sarif,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WarnOnlyEcosystem {
    CondaForge,
    Pypi,
}

impl From<WarnOnlyEcosystem> for PackageEcosystem {
    fn from(ecosystem: WarnOnlyEcosystem) -> Self {
        match ecosystem {
            WarnOnlyEcosystem::CondaForge => PackageEcosystem::CondaForge,
            WarnOnlyEcosystem::Pypi => PackageEcosystem::Pypi,
        }
    }
}

/// Audits lock files with the settings of one invocation, so the candidate
/// of `pixi audit fix` is audited exactly like the original.
struct Auditor<'a> {
    policy: policy::EffectivePolicy,
    environments: &'a [String],
    platforms: &'a [String],
}

impl Auditor<'_> {
    async fn audit(
        &self,
        clients: &clients::AuditClients,
        lock_file: &LockFile,
        message: &str,
    ) -> Result<AuditReport, AuditCommandError> {
        let message = format!(
            "{message} against {} and {}",
            clients.basilisk_url, clients.osv_url
        );
        let report = pixi_progress::await_in_progress(message, |_| {
            pixi_audit::audit_lock_file(
                &clients.basilisk,
                &clients.osv,
                lock_file,
                self.environments,
                self.platforms,
                &self.policy.rules,
                clients.threat_sources(),
            )
        })
        .await
        .map_err(|error| AuditCommandError::from_audit(error, clients.sent_credential()))?;
        for (name, source) in [
            ("EPSS scores", &report.threat_data.epss),
            ("the CISA KEV catalog", &report.threat_data.kev),
        ] {
            if let ThreatSourceStatus::Failed { error } = source {
                tracing::warn!("{name} could not be loaded: {error}");
            }
        }
        Ok(report)
    }
}

/// Reads the lock file, refusing a newer format instead of treating it as
/// missing.
fn read_lock_file(path: &std::path::Path) -> miette::Result<(String, LockFile)> {
    let contents = match fs_err::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            miette::bail!(
                help = "run `pixi lock` first",
                "the workspace has no lock file at '{}'",
                path.display()
            );
        }
        Err(source) => {
            return Err(AuditCommandError::Read {
                path: path.to_path_buf(),
                source,
            }
            .into());
        }
    };
    let lock_file = LockFile::from_str_with_base_directory(&contents, path.parent())
        .map_err(|err| match err {
            ParseCondaLockError::IncompatibleVersion {
                lock_file_version,
                max_supported_version,
            } => miette::miette!(
                help = "update pixi to read it",
                "the lock file uses format version {lock_file_version}, but this pixi supports up to {max_supported_version}"
            ),
            err => miette::miette!("failed to parse '{}': {err}", path.display()),
        })?;
    Ok((contents, lock_file))
}

/// The bytes of the files a command depends on, captured before it starts so
/// changes made while it runs are detected before either file is replaced.
///
/// This is an optimistic check, not a compare-and-swap: a writer that does
/// not cooperate can still change a file between the check and the rename.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputSnapshot(Vec<(PathBuf, Option<Vec<u8>>)>);

impl InputSnapshot {
    fn capture(paths: impl IntoIterator<Item = PathBuf>) -> std::io::Result<Self> {
        paths
            .into_iter()
            .map(|path| {
                let contents = match fs_err::read(&path) {
                    Ok(contents) => Some(contents),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                    Err(err) => return Err(err),
                };
                Ok((path, contents))
            })
            .collect::<std::io::Result<_>>()
            .map(Self)
    }

    fn changed_paths(&self) -> std::io::Result<Vec<PathBuf>> {
        let current = Self::capture(self.0.iter().map(|(path, _)| path.clone()))?;
        Ok(self
            .0
            .iter()
            .zip(&current.0)
            .filter(|(before, after)| before != after)
            .map(|((path, _), _)| path.clone())
            .collect())
    }
}

/// The workspace, its lock file, and the policy of one invocation.
struct Session {
    workspace: Workspace,
    lock_file_path: PathBuf,
    lock_file_contents: String,
    lock_file: LockFile,
    inputs: InputSnapshot,
    policy: policy::EffectivePolicy,
    clients: clients::AuditClients,
}

impl Session {
    async fn open(locator: WorkspaceLocator, args: &PolicyArgs) -> miette::Result<Self> {
        let workspace = locator.locate().await?;
        let lock_file_path = workspace.lock_file_path();
        let inputs = InputSnapshot::capture([
            lock_file_path.clone(),
            workspace.workspace.provenance.path.clone(),
        ])
        .map_err(|source| AuditCommandError::Read {
            path: workspace.root().to_path_buf(),
            source,
        })?;
        let (lock_file_contents, lock_file) = read_lock_file(&lock_file_path)?;

        let policy = policy::resolve(
            &workspace.workspace.value.workspace.audit,
            &policy::CliPolicy {
                fail_on_percentile: args.fail_on_percentile,
                warn_only: args
                    .warn_only_ecosystem
                    .iter()
                    .map(|&e| PackageEcosystem::from(e))
                    .collect(),
            },
            policy::today(),
        )?;
        for expired in &policy.expired {
            tracing::warn!(
                "the acceptance rule {} expired on {} and no longer applies",
                expired.rule,
                expired.expired_at
            );
        }
        let clients = clients::build(workspace.config())?;
        Ok(Self {
            workspace,
            lock_file_path,
            lock_file_contents,
            lock_file,
            inputs,
            policy,
            clients,
        })
    }
}

pub async fn execute(args: Args) -> miette::Result<ExitCode> {
    let audit_options_given = !args.environments.is_empty()
        || !args.platforms.is_empty()
        || !args.policy.is_empty()
        || !args.output.is_default();
    if let Some(command) = &args.command
        && audit_options_given
    {
        let name = match command {
            Command::Fix(_) => "fix",
            Command::Accept(_) => "accept",
        };
        miette::bail!(
            help = "`pixi audit fix` takes its policy and output options after `fix`, and always covers every environment and platform",
            "the audit options before `{name}` do not apply to `pixi audit {name}`"
        );
    }

    let locator = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.workspace_config.workspace_locator_start());
    match args.command {
        Some(Command::Accept(accept_args)) => {
            accept::execute(accept_args, locator.with_cli_config(args.config)).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Fix(fix_args)) => {
            let locator = locator.with_cli_config(args.config.fill(fix_args.config.clone()));
            let session = Session::open(locator, &fix_args.policy).await?;
            fix::execute(session, fix_args).await
        }
        None => {
            let locator = locator.with_cli_config(args.config.clone());
            let session = Session::open(locator, &args.policy).await?;
            let auditor = Auditor {
                policy: session.policy.clone(),
                environments: &args.environments,
                platforms: &args.platforms,
            };
            let report = auditor
                .audit(
                    &session.clients,
                    &session.lock_file,
                    "Auditing the lock file",
                )
                .await?;
            let output = Output {
                args: &args.output,
                lock_file_path: &session.lock_file_path,
                lock_file_contents: &session.lock_file_contents,
                state: ReportState::Current,
            };
            output.write(&report, &session.policy.policy)?;
            if args.output.format() == Format::Human {
                return Ok(if session.policy.policy.evaluate(&report).passes() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                });
            }
            verdict(&session.policy.policy, &report, None)
        }
    }
}

/// Where and how a report is written.
struct Output<'a> {
    args: &'a OutputArgs,
    lock_file_path: &'a std::path::Path,
    lock_file_contents: &'a str,
    state: ReportState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportState {
    Current,
    Preview,
    Applied,
}

impl Output<'_> {
    /// Writes the report to stdout, its ignore warnings and GitHub
    /// annotations to stderr.
    fn write(&self, report: &AuditReport, policy: &Policy) -> miette::Result<()> {
        self.write_text(&self.render(report, policy), report, policy)
    }

    fn render(&self, report: &AuditReport, policy: &Policy) -> String {
        match self.args.format() {
            Format::Json => {
                let mut json = serde_json::to_string_pretty(report).expect("reports serialize");
                json.push('\n');
                json
            }
            Format::Sarif => {
                let log = SarifLog::from_report(
                    report,
                    policy,
                    &LockFileSource {
                        path: self.lock_file_path,
                        contents: self.lock_file_contents,
                    },
                );
                let mut json = serde_json::to_string_pretty(&log).expect("SARIF logs serialize");
                json.push('\n');
                json
            }
            Format::Human => {
                let terminal = console::Term::stdout();
                human::render(
                    report,
                    policy,
                    &human::Options {
                        lock_file: self.lock_file_path.file_name().map_or_else(
                            || self.lock_file_path.display().to_string(),
                            |name| name.to_string_lossy().into_owned(),
                        ),
                        width: terminal
                            .size_checked()
                            .map_or(80, |(_, columns)| usize::from(columns)),
                        colors: console::colors_enabled(),
                        hyperlinks: supports_hyperlinks::on(supports_hyperlinks::Stream::Stdout),
                        full: self.args.full,
                    },
                )
            }
        }
    }

    /// Writes `text`, which stands for `report`, like [`Self::write`].
    fn write_text(&self, text: &str, report: &AuditReport, policy: &Policy) -> miette::Result<()> {
        if let Err(err) = crate::shared::stdout::print(text) {
            let err = miette::miette!("failed to write the report: {}", err.0);
            return Err(if self.state == ReportState::Applied {
                err.wrap_err(format!(
                    "the lock file at '{}' was already updated",
                    self.lock_file_path.display()
                ))
            } else {
                err
            });
        }

        self.write_notices(report, policy);
        Ok(())
    }

    fn write_notices(&self, report: &AuditReport, policy: &Policy) {
        // The table states this itself.
        let unscored = policy.evaluate(report).unscored;
        if self.args.format() != Format::Human && unscored > 0 {
            tracing::warn!(
                "{} without an EPSS percentile only {}",
                render::count(unscored, "vulnerability", "vulnerabilities"),
                if unscored == 1 { "warns" } else { "warn" }
            );
        }
        for rule in &report.unused_ignores {
            tracing::warn!("the acceptance rule {rule} matched no vulnerability");
        }
        if annotations::on_github_actions() {
            eprint!("{}", annotations::github_annotations(report, policy));
        }
    }
}

/// The exit status of `report` under `policy`. A failure after `applied`
/// fixes says so, so a partial fix is not mistaken for a passing audit.
fn verdict(
    policy: &Policy,
    report: &AuditReport,
    applied: Option<&str>,
) -> miette::Result<ExitCode> {
    let evaluation = policy.evaluate(report);
    if evaluation.passes() {
        return Ok(ExitCode::SUCCESS);
    }
    let mut reasons = Vec::new();
    if evaluation.failing > 0 {
        reasons.push(format!(
            "{} the audit policy",
            if evaluation.failing == 1 {
                "1 vulnerability fails".to_string()
            } else {
                format!("{} vulnerabilities fail", evaluation.failing)
            }
        ));
    }
    if !evaluation.incomplete.is_empty() {
        reasons.push(format!(
            "the audit is incomplete because {} could not be loaded",
            evaluation.incomplete.iter().format(" and ")
        ));
    }
    let mut message = reasons.join(", and ");
    if let Some(applied) = applied {
        message = format!("{applied}, but {message}");
    }
    Err(if evaluation.incomplete.is_empty() {
        miette::miette!("{message}")
    } else {
        miette::miette!(
            help = "check the network connection and the PIXI_AUDIT_EPSS_BASE_URL and PIXI_AUDIT_KEV_URL endpoints, then run the audit again",
            "{message}"
        )
    })
}
