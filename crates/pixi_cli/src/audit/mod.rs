//! `pixi audit`: audits the workspace lock file for known vulnerabilities.

use std::{io::Write, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand, ValueEnum};
use itertools::Itertools;
use pixi_audit::{
    AuditReport, LockFileAuditError, PackageEcosystem, Percentile, Policy, ThreatSourceStatus,
};
use pixi_core::{Workspace, WorkspaceLocator};
use rattler_lock::{LockFile, ParseCondaLockError};

use crate::cli_config::WorkspaceConfig;
use error::AuditCommandError;

mod clients;
mod error;
mod explain;
mod fix;
mod ignore;
mod policy;
mod render;

use render::{
    annotations, human,
    sarif::{LockFileSource, SarifLog},
};

/// Audit the lock file of the workspace for known vulnerabilities.
///
/// Checks conda-forge packages with Basilisk and PyPI packages with OSV, and
/// ranks the vulnerabilities by their EPSS percentile and CISA's catalog of
/// known exploited vulnerabilities. Packages from other channels, private
/// indexes, Git, or paths are listed as not audited. The audit never solves
/// or installs.
///
/// Exits with 1 when a vulnerability fails the policy, or when the audit is
/// incomplete or cannot run. Run `pixi audit explain` to learn how to read
/// the report.
#[derive(Debug, Parser)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    #[clap(flatten)]
    pub config_source: pixi_config::ConfigSourceCli,

    #[clap(flatten)]
    pub workspace_config: WorkspaceConfig,

    #[clap(flatten)]
    pub config: pixi_config::ConfigCli,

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

    #[clap(flatten)]
    removed: RemovedArgs,
}

/// Options that decide which vulnerabilities fail.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct PolicyArgs {
    /// Ignore this advisory id or alias, case-insensitively (repeatable).
    /// Added to the ignore rules of `[workspace.audit]`.
    #[arg(long, value_name = "ID")]
    pub ignore: Vec<String>,

    /// Ignore this advisory id or alias while no fixed release newer than the
    /// locked version is reported in the package's own ecosystem
    /// (repeatable).
    #[arg(long, value_name = "ID")]
    pub ignore_until_fixed: Vec<String>,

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
        self.ignore.is_empty()
            && self.ignore_until_fixed.is_empty()
            && self.fail_on_percentile.is_none()
            && self.warn_only_ecosystem.is_empty()
    }
}

/// Options of the report on stdout.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct OutputArgs {
    /// Show every vulnerability and every affected package in the table.
    /// JSON and SARIF reports are always complete.
    #[arg(long)]
    pub all: bool,

    /// Print the report as JSON (same as `--format json`).
    #[arg(long, conflicts_with = "format")]
    pub json: bool,

    /// The format of the report on stdout.
    #[arg(long, value_enum, default_value_t = Format::Table)]
    pub format: Format,
}

impl OutputArgs {
    fn is_default(&self) -> bool {
        !self.all && !self.json && self.format == Format::Table
    }

    fn format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }
}

/// Flags of earlier versions, rejected with a pointer to their replacement.
#[derive(Debug, Clone, Default, clap::Args)]
pub(super) struct RemovedArgs {
    #[arg(long = "fix", hide = true)]
    fix: bool,
    #[arg(long = "explain", hide = true)]
    explain: bool,
    #[arg(long = "fail-on", hide = true)]
    fail_on: Option<String>,
    #[arg(long = "sort-by", hide = true)]
    sort_by: Option<String>,
    #[arg(long = "columns", hide = true)]
    columns: Option<String>,
}

impl RemovedArgs {
    pub(super) fn check(&self) -> miette::Result<()> {
        let message = if self.fix {
            "`--fix` was replaced by `pixi audit fix`"
        } else if self.explain {
            "`--explain` was replaced by `pixi audit explain`"
        } else if self.fail_on.is_some() {
            "`--fail-on` was replaced by `--fail-on-percentile`, which takes an EPSS percentile from 0 to 100"
        } else if self.sort_by.is_some() || self.columns.is_some() {
            "`--sort-by` and `--columns` were removed: the table always lists known exploited vulnerabilities first, then by EPSS percentile. Use `--json` for every field"
        } else {
            return Ok(());
        };
        miette::bail!("{message}");
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    Explain(explain::Args),
    Fix(fix::Args),
    Ignore(ignore::Args),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Format {
    /// One row per vulnerability, with a summary and next steps.
    #[default]
    Table,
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
    ) -> Result<AuditReport, LockFileAuditError> {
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
        .await?;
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

/// The workspace, its lock file, and the policy of one invocation.
struct Session {
    workspace: Workspace,
    lock_file_path: PathBuf,
    lock_file_contents: String,
    lock_file: LockFile,
    inputs: fix::InputSnapshot,
    policy: policy::EffectivePolicy,
    clients: clients::AuditClients,
}

impl Session {
    async fn open(locator: WorkspaceLocator, args: &PolicyArgs) -> miette::Result<Self> {
        let workspace = locator.locate().await?;
        let lock_file_path = workspace.lock_file_path();
        let inputs = fix::InputSnapshot::capture([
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
                ignore: args.ignore.clone(),
                ignore_until_fixed: args.ignore_until_fixed.clone(),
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
                "the ignore rule {} expired on {} and no longer applies",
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

/// Writes `text` to stdout, ignoring a closed pipe.
fn write_stdout(text: &str) -> std::io::Result<()> {
    pixi_utils::io::ignore_broken_pipe(
        std::io::stdout()
            .lock()
            .write_all(text.as_bytes())
            .and_then(|()| std::io::stdout().flush()),
    )
}

pub async fn execute(args: Args) -> miette::Result<ExitCode> {
    args.removed.check()?;
    let audit_options_given = !args.environments.is_empty()
        || !args.platforms.is_empty()
        || !args.policy.is_empty()
        || !args.output.is_default();
    if let Some(command) = &args.command
        && audit_options_given
    {
        let name = match command {
            Command::Explain(_) => "explain",
            Command::Fix(_) => "fix",
            Command::Ignore(_) => "ignore",
        };
        miette::bail!(
            help = "`pixi audit fix` takes its policy and output options after `fix`, and always covers every environment and platform",
            "the audit options before `{name}` do not apply to `pixi audit {name}`"
        );
    }

    let locator = crate::workspace_locator()
        .with_global_config_source(args.config_source.source())
        .with_search_start(args.workspace_config.workspace_locator_start())
        .with_cli_config(args.config.clone());
    match args.command {
        Some(Command::Explain(_)) => {
            write_stdout(explain::EXPLANATION)
                .map_err(|err| miette::miette!("failed to write the explanation: {err}"))?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Ignore(ignore_args)) => {
            ignore::execute(ignore_args, locator).await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Fix(fix_args)) => {
            fix_args.removed.check()?;
            let session = Session::open(locator, &fix_args.policy).await?;
            fix::execute(session, fix_args).await
        }
        None => {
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
                .await
                .map_err(AuditCommandError::from)?;
            let output = Output {
                args: &args.output,
                lock_file_path: &session.lock_file_path,
                lock_file_contents: &session.lock_file_contents,
                after_fix: false,
            };
            output.write(&report, &session.policy.policy)?;
            verdict(&session.policy.policy, &report, None)
        }
    }
}

/// Where and how a report is written.
struct Output<'a> {
    args: &'a OutputArgs,
    lock_file_path: &'a std::path::Path,
    lock_file_contents: &'a str,
    after_fix: bool,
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
            Format::Table => {
                let terminal = console::Term::stdout();
                human::render(
                    report,
                    policy,
                    &human::Options {
                        lock_file: display_path(self.lock_file_path),
                        width: terminal
                            .size_checked()
                            .map_or(80, |(_, columns)| usize::from(columns)),
                        colors: console::colors_enabled(),
                        hyperlinks: supports_hyperlinks::on(supports_hyperlinks::Stream::Stdout),
                        all: self.args.all,
                        after_fix: self.after_fix,
                    },
                )
            }
        }
    }

    /// Writes `text`, which stands for `report`, like [`Self::write`].
    fn write_text(&self, text: &str, report: &AuditReport, policy: &Policy) -> miette::Result<()> {
        if let Err(err) = write_stdout(text) {
            let err = miette::miette!("failed to write the report: {err}");
            return Err(if self.after_fix {
                err.wrap_err(format!(
                    "the lock file at '{}' was already updated",
                    self.lock_file_path.display()
                ))
            } else {
                err
            });
        }

        // The table states this itself.
        let unscored = policy.evaluate(report).unscored;
        if self.args.format() != Format::Table && unscored > 0 {
            tracing::warn!(
                "{} without an EPSS percentile only {}",
                render::count(unscored, "vulnerability", "vulnerabilities"),
                if unscored == 1 { "warns" } else { "warn" }
            );
        }
        for rule in &report.unused_ignores {
            tracing::warn!("the ignore rule {rule} matched no vulnerability");
        }
        if annotations::on_github_actions() {
            eprint!("{}", annotations::github_annotations(report, policy));
        }
        Ok(())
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

/// The lock file path relative to the current directory when it is inside
/// it.
fn display_path(path: &std::path::Path) -> String {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| path.strip_prefix(cwd).ok().map(PathBuf::from))
        .unwrap_or_else(|| path.to_path_buf())
        .display()
        .to_string()
}
