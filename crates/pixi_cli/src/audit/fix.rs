//! `pixi audit fix`: one constrained solve, one complete audit of the
//! candidate, and a single atomic lock file replacement when the candidate
//! is a verified improvement.
//!
//! The order is fixed: select the vulnerability matches to fix, derive
//! temporary constraints for the packages that can be planned, solve once
//! from exactly the audited lock file without installing anything, audit
//! the whole candidate, verify that it resolves at least one target and
//! introduces no vulnerability or coverage loss, check that the inputs did
//! not change, then replace the lock file. Nothing is written before the
//! candidate is verified, the manifest is never edited, and project and
//! solve environments are never installed. A vulnerability that remains
//! does not prevent applying the others; the final verdict still fails.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::ExitCode,
};

use clap::Parser;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_audit::{
    AuditReport, Coverage, CoverageRegression, EpssScore, LockFileAuditError, ManifestRequirement,
    Match, PackageEcosystem, PackageId, PackageName, Percentile, PlanBlocker, Selection,
    TemporaryConstraint, ThreatSourceStatus, VulnerabilityId,
};
use pixi_core::{
    Workspace,
    environment::LockFileUsage,
    lock_file::{UpdateLockFileError, UpdateLockFileOptions},
};
use pixi_diff::{LockFileDiff, LockFileJsonDiff};
use pixi_manifest::{CondaConstraints, FeaturesExt, HasWorkspaceManifest, PyPiConstraints};
use pixi_pypi_spec::{PixiPypiSource, PixiPypiSpec, PypiPackageName, VersionOrStar};
use pixi_spec::PixiSpec;
use rattler_conda_types::NamelessMatchSpec;
use rattler_lock::LockFile;
use serde::Serialize;
use thiserror::Error;

use super::{
    Auditor, Format, Output, OutputArgs, PolicyArgs, RemovedArgs, Session,
    render::{count, text::sanitize},
    verdict,
};

/// Update the lock file to fixed releases of vulnerable packages.
///
/// Without `--min-percentile`, attempts every available fix that no ignore
/// rule covers, also below the failure threshold and for vulnerabilities
/// without an EPSS percentile. Solves once with temporary constraints,
/// without installing anything or editing the manifest, then audits the
/// whole result. The lock file is replaced only when the result resolves at
/// least one vulnerability, introduces none, keeps every package audited,
/// and is audited completely. Run `pixi install` afterwards. The
/// constraints are not saved, so a later unconstrained solve can select an
/// affected release again. Covers every environment and platform.
///
/// Exits with 1 when the audit policy fails afterwards, even if fixes were
/// applied, or when no fix could be applied safely.
#[derive(Debug, Parser)]
pub struct Args {
    /// Only fix vulnerabilities at or above this EPSS percentile (0-100), and
    /// known exploited ones. Vulnerabilities without a percentile are then
    /// skipped.
    #[arg(long, value_name = "PERCENTILE")]
    pub min_percentile: Option<Percentile>,

    /// Exit with 0 when the lock file was updated, even if vulnerabilities
    /// still fail the policy, for example to open a pull request from CI.
    #[arg(long)]
    pub succeed_on_update: bool,

    #[clap(flatten)]
    pub policy: PolicyArgs,

    #[clap(flatten)]
    pub output: OutputArgs,

    #[clap(flatten)]
    pub(super) removed: RemovedArgs,
}

/// The bytes of the files `--fix` depends on, captured before solving so
/// changes made while it runs are detected before the lock file is replaced.
///
/// This is an optimistic check, not a compare-and-swap: a writer that does
/// not cooperate can still change a file between the check and the rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InputSnapshot(Vec<(PathBuf, Option<Vec<u8>>)>);

impl InputSnapshot {
    pub fn capture(paths: impl IntoIterator<Item = PathBuf>) -> std::io::Result<Self> {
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

/// Why `pixi audit fix` did not replace the lock file.
#[derive(Debug, Error, Diagnostic)]
pub(super) enum FixRejected {
    #[error(
        "the audit of the current lock file is incomplete, so fixes cannot be selected and verified"
    )]
    #[diagnostic(help("run `pixi audit` to see which data is missing"))]
    BaselineIncomplete,

    #[error(
        "no selected vulnerability can be fixed with a temporary constraint:\n{}",
        .0.iter().map(|blocker| format!("  - {}", sanitize(&blocker.to_string()))).join("\n")
    )]
    #[diagnostic(help(
        "update or replace the affected dependencies by hand, or record an accepted risk with `pixi audit ignore`"
    ))]
    Blocked(Vec<PlanBlocker>),

    #[error("solving with the temporary constraints failed")]
    Solve(
        #[source]
        #[diagnostic_source]
        UpdateLockFileError,
    ),

    #[error("auditing the candidate lock file failed")]
    CandidateAudit(#[source] LockFileAuditError),

    #[error("the audit of the candidate lock file is incomplete, so it cannot be verified")]
    CandidateIncomplete,

    #[error(
        "the candidate lock file introduces vulnerabilities:\n{}",
        .0.iter().map(|line| format!("  - {line}")).join("\n")
    )]
    #[diagnostic(help(
        "the solver selected another affected release, or a dependency changed; update the affected dependencies by hand"
    ))]
    NewVulnerabilities(Vec<String>),

    #[error(
        "the candidate lock file resolves none of the selected vulnerabilities:\n{}",
        .0.iter().map(|line| format!("  - {line}")).join("\n")
    )]
    #[diagnostic(help(
        "a dependency may keep the package at an affected version, or the fixed releases may not be installable"
    ))]
    NoProgress(Vec<String>),

    #[error(
        "the candidate lock file audits less than the current one:\n{}",
        .0.iter().map(|line| format!("  - {line}")).join("\n")
    )]
    CoverageLost(Vec<String>),

    #[error(
        "{} changed while `pixi audit fix` was running",
        .0.iter().map(|path| path.display().to_string()).join(", ")
    )]
    #[diagnostic(help("run `pixi audit fix` again"))]
    InputsChanged(Vec<PathBuf>),
}

/// What `pixi audit fix` did.
enum FixOutcome {
    /// No selected vulnerability has an available fix.
    NothingToFix,
    /// The lock file was replaced. The report describes the new lock file.
    Applied {
        report: AuditReport,
        lock_file: LockFile,
        lock_file_contents: String,
        constraints: Vec<TemporaryConstraint>,
        resolved: usize,
        remaining: Vec<String>,
    },
    /// Nothing was written.
    Rejected(FixRejected),
}

/// Every version requirement the manifest places on a package, so the
/// temporary constraints leave room for them.
fn manifest_requirements(workspace: &Workspace) -> Vec<ManifestRequirement> {
    let mut requirements = BTreeSet::new();
    let manifest = &workspace.workspace_manifest().workspace;
    for environment in workspace.environments() {
        let platforms = environment
            .platforms()
            .into_iter()
            .filter_map(|name| manifest.platform_by_name(&name).cloned())
            .collect_vec();
        for platform in std::iter::once(None).chain(platforms.iter().map(Some)) {
            let conda = environment.combined_dependencies(platform);
            let constraints = environment.combined_constraints(platform);
            for (name, spec) in conda.iter_specs().chain(constraints.iter_specs()) {
                if let Some(version) = spec.as_version_spec() {
                    requirements.insert((PackageName::Conda(name.clone()), version.to_string()));
                }
            }
            let pypi = environment.pypi_dependencies(platform);
            let pypi_constraints = environment.combined_pypi_constraints(platform);
            for (name, spec) in pypi.iter_specs().chain(pypi_constraints.iter_specs()) {
                if let (Some(VersionOrStar::Version(version)), Ok(name)) = (
                    spec.as_version(),
                    PackageName::pypi(name.as_normalized().as_ref()),
                ) {
                    requirements.insert((name, version.to_string()));
                }
            }
        }
    }
    requirements
        .into_iter()
        .map(|(package, spec)| ManifestRequirement { package, spec })
        .collect()
}

/// The planned constraints as typed workspace constraints.
fn workspace_constraints(
    workspace: &Workspace,
    constraints: &[TemporaryConstraint],
) -> miette::Result<(CondaConstraints, PyPiConstraints)> {
    let channel_config = workspace.channel_config();
    let mut conda = CondaConstraints::default();
    let mut pypi = PyPiConstraints::default();
    for constraint in constraints {
        match constraint {
            TemporaryConstraint::Conda { name, version, .. } => conda.insert(
                name.clone(),
                PixiSpec::from_nameless_matchspec(
                    NamelessMatchSpec {
                        version: Some(version.clone()),
                        ..NamelessMatchSpec::default()
                    },
                    &channel_config,
                ),
            ),
            TemporaryConstraint::Pypi {
                name, specifiers, ..
            } => {
                let name = name
                    .as_str()
                    .parse::<pep508_rs::PackageName>()
                    .map_err(|err| miette::miette!("invalid PyPI package name '{name}': {err}"))?;
                let specifiers =
                    pixi_uv_conversions::to_version_specifiers(specifiers).map_err(|err| {
                        miette::miette!("invalid PyPI constraint '{specifiers}': {err}")
                    })?;
                pypi.insert(
                    PypiPackageName::from_normalized(name),
                    PixiPypiSpec::new(PixiPypiSource::Registry {
                        version: VersionOrStar::Version(specifiers),
                        index: None,
                    }),
                );
            }
        }
    }
    Ok((conda, pypi))
}

fn describe_regression(regression: &CoverageRegression) -> String {
    let (key, source, what) = match regression {
        CoverageRegression::NewlyUnaudited { key, source } => {
            (key, source, "is new and cannot be audited")
        }
        CoverageRegression::LostCoverage { key, source } => {
            (key, source, "would no longer be audited")
        }
    };
    format!(
        "{} from {source} in environment '{}' for '{}' {what}",
        key.name, key.environment, key.platform
    )
}

/// A package in one environment. Versions are deliberately not part of it:
/// moving a package to another affected version is not a new vulnerability.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    name: String,
    ecosystem: PackageEcosystem,
    environment: String,
}

fn scopes(vuln_match: &Match) -> impl Iterator<Item = Scope> + '_ {
    vuln_match.environments.iter().map(|environment| Scope {
        name: vuln_match.package.name.as_str().to_string(),
        ecosystem: vuln_match.package.ecosystem.clone(),
        environment: environment.clone(),
    })
}

fn ids(vuln_match: &Match) -> BTreeSet<String> {
    std::iter::once(&vuln_match.id)
        .chain(&vuln_match.aliases)
        .map(|id| id.to_ascii_uppercase())
        .collect()
}

/// The ids of the vulnerabilities in one scope.
#[derive(Default)]
struct Known {
    cves: BTreeSet<String>,
    ids: BTreeSet<String>,
}

impl Known {
    /// Whether every vulnerability of `vuln_match` is known: each of its
    /// CVEs, or, without a CVE, the advisory by any id. An advisory that
    /// shares one alias with a known one can still bring in a new CVE.
    fn covers(&self, vuln_match: &Match) -> bool {
        let cves = active_cves(vuln_match);
        if cves.is_empty() {
            !self.ids.is_disjoint(&ids(vuln_match))
        } else {
            cves.iter().all(|cve| self.cves.contains(cve))
        }
    }

    /// Whether any id of `vuln_match` is known.
    fn shares_any(&self, vuln_match: &Match) -> bool {
        !self.ids.is_disjoint(&ids(vuln_match))
    }
}

/// The CVEs of `vuln_match` that no ignore rule covers.
fn active_cves(vuln_match: &Match) -> Vec<String> {
    vuln_match
        .cve_ids()
        .into_iter()
        .filter(|cve| !vuln_match.ignores_cve(cve))
        .collect()
}

fn known<'a>(matches: impl IntoIterator<Item = &'a Match>) -> BTreeMap<Scope, Known> {
    let mut known: BTreeMap<Scope, Known> = BTreeMap::new();
    for vuln_match in matches {
        for scope in scopes(vuln_match) {
            let entry = known.entry(scope).or_default();
            entry.cves.extend(active_cves(vuln_match));
            entry.ids.extend(ids(vuln_match));
        }
    }
    known
}

fn describe(vuln_match: &Match, scope: &Scope) -> String {
    sanitize(&format!(
        "{} in {} {} ({}, environment '{}')",
        vuln_match.id,
        vuln_match.package.name,
        vuln_match.package.version,
        vuln_match.package.ecosystem,
        scope.environment
    ))
}

/// Active matches of `candidate` with a vulnerability that `baseline` had
/// no active match for in the same scope.
fn introduced(baseline: &AuditReport, candidate: &AuditReport) -> Vec<String> {
    let before = known(&baseline.matches);
    candidate
        .matches
        .iter()
        .flat_map(|m| scopes(m).map(move |scope| (m, scope)))
        .filter(|(m, scope)| !before.get(scope).is_some_and(|known| known.covers(m)))
        .map(|(m, scope)| describe(m, &scope))
        .collect()
}

/// Splits the targets into those the candidate resolved and those it still
/// has in some environment, ignored or not.
fn resolution(targets: &[&Match], candidate: &AuditReport) -> (usize, Vec<String>) {
    let after = known(candidate.matches.iter().chain(&candidate.ignored));
    let mut resolved = 0;
    let mut remaining = Vec::new();
    for target in targets {
        let still: Vec<String> = scopes(target)
            .filter(|scope| {
                after
                    .get(scope)
                    .is_some_and(|known| known.shares_any(target))
            })
            .map(|scope| describe(target, &scope))
            .collect();
        if still.is_empty() {
            resolved += 1;
        }
        remaining.extend(still);
    }
    (resolved, remaining)
}

/// Whether a threat feed failed for a report with CVEs. Fix selection and
/// verification need the data even where the policy only warns.
fn threat_data_missing(report: &AuditReport) -> bool {
    [&report.threat_data.epss, &report.threat_data.kev]
        .into_iter()
        .any(|status| {
            !matches!(
                status,
                ThreatSourceStatus::Loaded { .. } | ThreatSourceStatus::Skipped
            )
        })
}

async fn run(
    session: &Session,
    auditor: &Auditor<'_>,
    baseline: &AuditReport,
    selection: Selection,
) -> miette::Result<FixOutcome> {
    let workspace = &session.workspace;
    if threat_data_missing(baseline) {
        return Ok(FixOutcome::Rejected(FixRejected::BaselineIncomplete));
    }
    let targets = selection.targets(baseline);
    if targets.is_empty() {
        return Ok(FixOutcome::NothingToFix);
    }

    let plan = pixi_audit::remediation::plan(&targets, &manifest_requirements(workspace));
    if plan.constraints.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::Blocked(plan.blockers)));
    }
    for blocker in &plan.blockers {
        tracing::warn!("cannot fix: {}", sanitize(&blocker.to_string()));
    }
    let planned: BTreeSet<PackageName> = plan
        .constraints
        .iter()
        .map(|constraint| match constraint {
            TemporaryConstraint::Conda { name, .. } => PackageName::Conda(name.clone()),
            TemporaryConstraint::Pypi { name, .. } => PackageName::Pypi(name.clone()),
        })
        .collect();
    let targets: Vec<&Match> = targets
        .into_iter()
        .filter(|m| planned.contains(&m.package.name))
        .collect();
    eprintln!(
        "{}Solving with temporary constraints: {}",
        console::style(console::Emoji("i ", "i ")).blue(),
        sanitize(&plan.constraints.iter().join(", "))
    );

    let (conda, pypi) = workspace_constraints(workspace, &plan.constraints)?;
    let constrained = workspace
        .clone()
        .with_extra_constraints(conda)
        .with_extra_pypi_constraints(pypi);
    let progress = pixi_reporters::TopLevelProgress::from_global();
    let clear_progress = pixi_reporters::TopLevelProgress::clear_when_done(Some(&progress));
    let solved = constrained
        .update_lock_file_from_lock_file(
            Some(progress.clone()),
            UpdateLockFileOptions {
                lock_file_usage: LockFileUsage::DryRun,
                no_install: true,
                upgrade_lock_file_format: false,
                max_concurrent_solves: constrained.config().max_concurrent_solves(),
            },
            session.lock_file.clone(),
        )
        .await;
    drop(clear_progress);
    let candidate = match solved {
        Ok((derived, _)) => derived.into_lock_file(),
        Err(err) => return Ok(FixOutcome::Rejected(FixRejected::Solve(err))),
    };

    let candidate_report = match auditor
        .audit(
            &session.clients,
            &candidate,
            "Auditing the candidate lock file",
        )
        .await
    {
        Ok(report) => report,
        Err(err) => return Ok(FixOutcome::Rejected(FixRejected::CandidateAudit(err))),
    };
    if threat_data_missing(&candidate_report) {
        return Ok(FixOutcome::Rejected(FixRejected::CandidateIncomplete));
    }
    let regressions = Coverage::from_lock_file(&session.lock_file)
        .and_then(|before| Ok(before.regressions(&Coverage::from_lock_file(&candidate)?)))
        .map_err(|err| miette::miette!("{err}"))?;
    if !regressions.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::CoverageLost(
            regressions.iter().map(describe_regression).collect(),
        )));
    }
    let new = introduced(baseline, &candidate_report);
    if !new.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::NewVulnerabilities(new)));
    }
    let (resolved, remaining) = resolution(&targets, &candidate_report);
    if resolved == 0 {
        return Ok(FixOutcome::Rejected(FixRejected::NoProgress(remaining)));
    }

    let contents = candidate
        .render_to_string()
        .map_err(|err| miette::miette!("failed to serialize the candidate lock file: {err}"))?;
    let changed = session.inputs.changed_paths().map_err(|err| {
        miette::miette!("failed to re-read the inputs of `pixi audit fix`: {err}")
    })?;
    if !changed.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::InputsChanged(changed)));
    }
    let lock_file_path = &session.lock_file_path;
    pixi_utils::atomic_write::replace_atomically(lock_file_path, &contents).map_err(|err| {
        miette::miette!(
            "failed to replace '{}', which is unchanged: {err}",
            lock_file_path.display()
        )
    })?;

    Ok(FixOutcome::Applied {
        report: candidate_report,
        lock_file: candidate,
        lock_file_contents: contents,
        constraints: plan.constraints,
        resolved,
        remaining,
    })
}

/// `pixi audit fix --json`: the lock file diff in the format of
/// `pixi update --json`, which `pixi-diff-to-markdown` reads, and what
/// became of each vulnerability.
#[derive(Serialize)]
struct FixJson {
    #[serde(flatten)]
    diff: LockFileJsonDiff,
    vulnerabilities: Vec<VulnerabilityOutcome>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Resolved,
    Remaining,
}

/// A vulnerability of the lock file before the fix.
#[derive(Serialize)]
struct VulnerabilityOutcome {
    id: String,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    epss: Option<EpssScore>,
    known_exploited: bool,
    /// The affected packages before the fix.
    packages: Vec<PackageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

fn fix_json(
    workspace: &Workspace,
    baseline: &AuditReport,
    report: &AuditReport,
    before: &LockFile,
    after: &LockFile,
) -> FixJson {
    let remaining: BTreeSet<VulnerabilityId> = report
        .vulnerabilities()
        .into_iter()
        .filter(|vulnerability| !vulnerability.active.is_empty())
        .map(|vulnerability| vulnerability.id)
        .collect();
    let vulnerabilities = baseline
        .vulnerabilities()
        .into_iter()
        .filter(|vulnerability| !vulnerability.active.is_empty())
        .map(|vulnerability| VulnerabilityOutcome {
            status: if remaining.contains(&vulnerability.id) {
                Status::Remaining
            } else {
                Status::Resolved
            },
            epss: vulnerability.epss.cloned(),
            known_exploited: vulnerability.known_exploited(),
            packages: vulnerability.packages().into_iter().cloned().collect(),
            url: vulnerability.urls().first().map(|url| url.to_string()),
            id: vulnerability.id.as_str().to_string(),
        })
        .collect();
    FixJson {
        diff: LockFileJsonDiff::new(
            Some(workspace.named_environments()),
            LockFileDiff::from_lock_files(before, after),
        ),
        vulnerabilities,
    }
}

/// Writes the outcome of a fix: the diff for JSON, the audit of the
/// resulting lock file otherwise.
fn write(
    output: &Output<'_>,
    session: &Session,
    baseline: &AuditReport,
    report: &AuditReport,
    lock_file: &LockFile,
) -> miette::Result<()> {
    let policy = &session.policy.policy;
    if output.args.format() != Format::Json {
        return output.write(report, policy);
    }
    let json = fix_json(
        &session.workspace,
        baseline,
        report,
        &session.lock_file,
        lock_file,
    );
    let mut text = serde_json::to_string_pretty(&json).expect("fix outcomes serialize");
    text.push('\n');
    output.write_text(&text, report, policy)
}

pub(super) async fn execute(session: Session, args: Args) -> miette::Result<ExitCode> {
    let auditor = Auditor {
        policy: session.policy.clone(),
        environments: &[],
        platforms: &[],
    };
    let baseline = auditor
        .audit(
            &session.clients,
            &session.lock_file,
            "Auditing the lock file",
        )
        .await
        .map_err(super::error::AuditCommandError::from)?;
    let selection = args
        .min_percentile
        .map_or(Selection::All, Selection::MinPercentile);
    let policy = &session.policy.policy;
    let lock_file_path = &session.lock_file_path;
    let unchanged = Output {
        args: &args.output,
        lock_file_path,
        lock_file_contents: &session.lock_file_contents,
        after_fix: false,
    };

    match run(&session, &auditor, &baseline, selection).await? {
        FixOutcome::NothingToFix => {
            eprintln!(
                "{}No selected vulnerability has an available fix, so the lock file is unchanged",
                console::style(console::Emoji("i ", "i ")).blue(),
            );
            write(
                &unchanged,
                &session,
                &baseline,
                &baseline,
                &session.lock_file,
            )?;
            verdict(policy, &baseline, None)
        }
        FixOutcome::Rejected(rejection) => {
            write(
                &unchanged,
                &session,
                &baseline,
                &baseline,
                &session.lock_file,
            )?;
            Err(miette::Report::new(rejection).wrap_err(format!(
                "`pixi audit fix` left {} unchanged",
                lock_file_path.display()
            )))
        }
        FixOutcome::Applied {
            report,
            lock_file,
            lock_file_contents,
            constraints,
            resolved,
            remaining,
        } => {
            eprintln!(
                "{}Updated {} with temporary constraints {}, resolving {}",
                console::style(console::Emoji("✔ ", "")).green(),
                lock_file_path.display(),
                sanitize(&constraints.iter().join(", ")),
                count(resolved, "vulnerability match", "vulnerability matches")
            );
            for line in &remaining {
                tracing::warn!("not resolved by the update: {line}");
            }
            eprintln!(
                "{}Run `pixi install` to install the updated lock file. The constraints are not saved, so a later unconstrained solve can select an affected release again",
                console::style(console::Emoji("i ", "i ")).blue(),
            );
            let output = Output {
                lock_file_contents: &lock_file_contents,
                after_fix: true,
                ..unchanged
            };
            write(&output, &session, &baseline, &report, &lock_file)?;
            match verdict(policy, &report, Some("fixes were applied")) {
                Err(failure) if args.succeed_on_update => {
                    tracing::warn!("{failure}");
                    Ok(ExitCode::SUCCESS)
                }
                exit => exit,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pixi_audit::{MatchConfidence, PackageId, RiskScore, SeverityRating};

    use super::*;

    fn finding(id: &str, aliases: &[&str], version: &str) -> Match {
        Match {
            package: PackageId {
                name: PackageName::conda("openssl").expect("valid name"),
                version: version.to_string(),
                ecosystem: PackageEcosystem::CondaForge,
            },
            environments: vec!["default".to_string()],
            id: id.to_string(),
            aliases: aliases.iter().map(ToString::to_string).collect(),
            severity: SeverityRating::Unknown,
            cvss_base_score: None,
            fixed_versions: vec![],
            advisories: vec![],
            other_ecosystem_fixes: vec![],
            upstream_releases: vec![],
            match_confidence: MatchConfidence::Unspecified,
            matched_identity: None,
            summary: None,
            url: None,
            epss: vec![],
            kev: vec![],
            risk: RiskScore::NONE,
            ignore_mode: None,
            ignored_cves: vec![],
        }
    }

    fn report(matches: Vec<Match>, ignored: Vec<Match>) -> AuditReport {
        AuditReport {
            matches,
            ignored,
            ..AuditReport::default()
        }
    }

    #[test]
    fn a_shared_alias_does_not_hide_a_new_cve() {
        let baseline = report(vec![finding("BSLK-1", &["CVE-2026-1"], "1.0")], vec![]);
        // The same CVE at another version under another advisory id is known.
        let moved = report(vec![finding("GHSA-1", &["CVE-2026-1"], "1.1")], vec![]);
        assert!(introduced(&baseline, &moved).is_empty());
        // Another CVE on an advisory sharing one alias is new.
        let widened = report(
            vec![finding("GHSA-1", &["CVE-2026-1", "CVE-2026-2"], "1.1")],
            vec![],
        );
        assert_eq!(
            introduced(&baseline, &widened),
            ["GHSA-1 in openssl 1.1 (conda-forge, environment 'default')"]
        );
    }

    #[test]
    fn a_target_moved_under_an_ignore_rule_is_not_resolved() {
        let target = finding("BSLK-1", &["CVE-2026-1"], "1.0");
        let mut ignored = finding("BSLK-1", &["CVE-2026-1"], "1.1");
        ignored.ignore_mode = Some(pixi_audit::IgnoreMode::Permanent);
        let (resolved, remaining) = resolution(&[&target], &report(vec![], vec![ignored]));
        assert_eq!(resolved, 0);
        assert_eq!(remaining.len(), 1);
        let (resolved, _) = resolution(&[&target], &report(vec![], vec![]));
        assert_eq!(resolved, 1);
    }
}
