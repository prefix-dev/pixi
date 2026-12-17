//! Plan, solve and audit each candidate before changing either input file.
//! The default attempt preserves manifest requirements. Opt-in upgrades stage
//! manifest edits in memory; both attempts start from the original workspace.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::ExitCode,
};

use super::error::AuditCommandError;
use clap::Parser;
use itertools::Itertools;
use miette::Diagnostic;
use pixi_audit::{
    AuditReport, Coverage, CoverageRegression, EpssScore, ManifestRequirement, Match,
    PackageEcosystem, PackageId, PackageName, Percentile, PlanBlocker, Selection,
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
    Auditor, Format, Output, OutputArgs, PolicyArgs, ReportState, Session,
    render::{count, text::sanitize},
    verdict,
};

/// Update the lock file to fixed releases of vulnerable packages.
///
/// Without `--min-percentile`, attempts every available fix that no ignore
/// rule covers, also below the failure threshold and for vulnerabilities
/// without an EPSS percentile. By default, solves once with temporary
/// constraints without editing the manifest. With `--upgrade`, may also
/// upgrade manifest requirements. PyPI source resolution can use a temporary
/// build environment, without installing into project environments. Audits the
/// whole result. Fixes that cannot be solved are left out and listed, and
/// the others are still applied; for fixed releases newer than the
/// `exclude-newer` cutoff, the exemption that lets them through is shown.
/// The lock file is replaced only when the result resolves at
/// least one vulnerability, leaves fewer vulnerabilities than before, adds
/// none that fails the policy, keeps every package audited, and is audited
/// completely. Run `pixi install` afterwards. The
/// constraints are not saved, so a later unconstrained solve can select an
/// affected release again. Covers every environment and platform.
///
/// Exits with 1 when the audit policy fails afterwards, even if fixes were
/// applied, or when no fix could be applied safely.
#[derive(Debug, Parser)]
pub struct Args {
    /// Allow manifest upgrades if current requirements block a fix: first
    /// affected direct dependencies, then all upgradable dependencies if needed.
    #[arg(long)]
    pub upgrade: bool,

    /// Show the verified manifest and lock file changes without writing either file.
    #[arg(short = 'n', long, conflicts_with = "succeed_on_update")]
    pub dry_run: bool,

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
    pub config: pixi_config::ConfigCli,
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

    pub(super) fn changed_paths(&self) -> std::io::Result<Vec<PathBuf>> {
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
        "{} could not be loaded, so fixes cannot be selected and verified",
        .0.join(" and ")
    )]
    #[diagnostic(help(
        "check the network connection and the PIXI_AUDIT_EPSS_BASE_URL and PIXI_AUDIT_KEV_URL endpoints, then run `pixi audit fix` again"
    ))]
    BaselineIncomplete(Vec<&'static str>),

    #[error(
        "no selected vulnerability can be fixed with a temporary constraint:\n{}",
        .0.iter().map(|blocker| format!("  - {}", sanitize(&blocker.to_string()))).join("\n")
    )]
    #[diagnostic(help(
        "update or replace the affected dependencies by hand, or review eligible risks with `pixi audit accept`"
    ))]
    Blocked(Vec<PlanBlocker>),

    #[error(
        "none of the selected fixes could be solved:\n{}",
        .0.iter().map(|not_fixed| format!("  - {not_fixed}")).join("\n")
    )]
    #[diagnostic(help(
        "update or replace the affected dependencies by hand, or review eligible risks with `pixi audit accept`"
    ))]
    Unsolvable(Vec<NotFixed>),

    #[error("solving with the temporary constraints failed")]
    Solve(
        #[source]
        #[diagnostic_source]
        UpdateLockFileError,
    ),

    #[error("auditing the updated lock file failed")]
    CandidateAudit(
        #[source]
        #[diagnostic_source]
        Box<AuditCommandError>,
    ),

    #[error(
        "{} could not be loaded while auditing the updated lock file, so it cannot be verified",
        .0.join(" and ")
    )]
    #[diagnostic(help(
        "check the network connection and the PIXI_AUDIT_EPSS_BASE_URL and PIXI_AUDIT_KEV_URL endpoints, then run `pixi audit fix` again"
    ))]
    CandidateIncomplete(Vec<&'static str>),

    #[error(
        "the updated lock file would add vulnerabilities that fail the audit policy:\n{}",
        .0.iter().map(|line| format!("  - {line}")).join("\n")
    )]
    #[diagnostic(help(
        "the solver selected another affected release, or a dependency changed; update the affected dependencies by hand"
    ))]
    NewVulnerabilities(Vec<String>),

    #[error(
        "the updated lock file would add vulnerabilities without reducing their number ({before} before, {after} after):\n{}",
        .introduced.iter().map(|line| format!("  - {line}")).join("\n")
    )]
    #[diagnostic(help(
        "the solver selected another affected release, or a dependency changed; update the affected dependencies by hand"
    ))]
    NoNetReduction {
        before: usize,
        after: usize,
        introduced: Vec<String>,
    },

    #[error(
        "the updated lock file would resolve none of the selected vulnerabilities:\n{}",
        .0.iter().map(|line| format!("  - {line}")).join("\n")
    )]
    #[diagnostic(help(
        "a dependency may keep the package at an affected version, or the fixed releases may not be installable"
    ))]
    NoProgress(Vec<String>),

    #[error(
        "the updated lock file would audit fewer packages than the current one:\n{}",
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
    /// The candidate passed verification. Neither file has been written.
    Verified {
        manifest: Option<String>,
        report: Box<AuditReport>,
        lock_file: LockFile,
        lock_file_contents: String,
        constraints: Vec<TemporaryConstraint>,
        resolved: usize,
        remaining: Vec<String>,
        /// Vulnerabilities the update adds, none of which fails the policy.
        introduced: Vec<String>,
        /// Selected fixes that were left out because they could not be solved.
        not_fixed: Vec<NotFixed>,
    },
    /// Nothing was written.
    Rejected(FixRejected),
}

impl FixOutcome {
    /// Whether upgrading manifest requirements might fix more. The cutoff
    /// of `exclude-newer` is not lifted by an upgrade.
    fn upgrade_may_help(&self) -> bool {
        match self {
            Self::Rejected(rejection) => rejection.requirements_block_fix(),
            Self::Verified { not_fixed, .. } => not_fixed.iter().any(|n| !n.newer_than_cutoff),
            Self::NothingToFix => false,
        }
    }

    /// Whether the later attempt `self` replaces the earlier `other`: when
    /// it fixes more, or when neither fixes anything, because the later
    /// rejection explains what upgrading could not solve. Among verified
    /// updates the earlier one, which changes less, wins a tie.
    fn improves_on(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Verified { resolved, .. },
                Self::Verified {
                    resolved: before, ..
                },
            ) => resolved > before,
            (Self::Verified { .. }, _) => true,
            (_, Self::Verified { .. }) => false,
            (Self::Rejected(_), _) => true,
            (Self::NothingToFix, _) => false,
        }
    }
}

/// Explains how the fixes left out could still be applied.
fn print_not_fixed_hints(not_fixed: &[NotFixed], upgrade: bool) {
    let exemptions: Vec<String> = not_fixed.iter().filter_map(NotFixed::exemption).collect();
    if !exemptions.is_empty() {
        eprintln!(
            "{}The fixed releases of {} are newer than the `exclude-newer` cutoff. If you have reviewed them, exempt them and run `pixi audit fix` again:\n  pixi workspace exclude-newer exempt {}",
            console::style(console::Emoji("i ", "i ")).blue(),
            not_fixed
                .iter()
                .filter(|n| n.exemption().is_some())
                .map(|n| constraint_package(&n.constraint).to_string())
                .join(", "),
            sanitize(&exemptions.join(" "))
        );
    }
    if !upgrade && not_fixed.iter().any(|n| !n.newer_than_cutoff) {
        eprintln!(
            "{}Manifest requirements may hold back the fixes that were left out. To preview a fix that can upgrade them, run:\n  pixi audit fix --upgrade --dry-run",
            console::style(console::Emoji("i ", "i ")).blue(),
        );
    }
}

/// How many times a failed solve is retried without the fixes it names.
/// Every solve covers all environments and platforms, so this bounds the
/// cost on workspaces where many fixes conflict.
const MAX_SOLVE_RETRIES: usize = 5;

/// A selected fix that was left out of the update because the solve could
/// not satisfy its temporary constraint.
#[derive(Debug, Clone)]
pub(super) struct NotFixed {
    constraint: TemporaryConstraint,
    /// The solve that failed, e.g. an environment and platform.
    solve: String,
    /// Every release that satisfies the constraint was excluded by the
    /// `exclude-newer` cutoff, as far as the solver reported.
    newer_than_cutoff: bool,
}

impl NotFixed {
    /// The `pixi workspace exclude-newer exempt` argument that lets the
    /// fixed releases through the cutoff. Only conda exemptions can be
    /// limited to versions; a PyPI exemption would cover every release.
    fn exemption(&self) -> Option<String> {
        match &self.constraint {
            TemporaryConstraint::Conda { name, version, .. } if self.newer_than_cutoff => {
                Some(format!("'{}{version}'", name.as_normalized()))
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for NotFixed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let constraint = sanitize(&self.constraint.to_string());
        if self.newer_than_cutoff {
            write!(
                f,
                "{constraint}: the fixed releases are newer than the `exclude-newer` cutoff"
            )
        } else {
            // Pixi colors the environment name in the solve error itself.
            write!(
                f,
                "{constraint}: conflicts with other requirements ({})",
                sanitize(&console::strip_ansi_codes(&self.solve))
            )
        }
    }
}

fn constraint_package(constraint: &TemporaryConstraint) -> PackageName {
    match constraint {
        TemporaryConstraint::Conda { name, .. } => PackageName::Conda(name.clone()),
        TemporaryConstraint::Pypi { name, .. } => PackageName::Pypi(name.clone()),
    }
}

/// The messages of `err` and its sources, one per line.
fn error_chain_text(err: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(err), |err| err.source())
        .map(ToString::to_string)
        .join("\n")
}

/// The constraints a failed solve cannot fulfill, so the update can be
/// retried without them.
fn unsatisfied_constraints(
    err: &UpdateLockFileError,
    constraints: &[TemporaryConstraint],
    solve: &str,
) -> Vec<NotFixed> {
    match err.conda_conflict() {
        Some(conflict) => unsatisfied_conda_constraints(conflict, constraints, solve),
        None => unsatisfied_pypi_constraints(&error_chain_text(err), constraints, solve),
    }
}

/// The conda constraints the solver reports as unfulfillable. A fix is held
/// back by the `exclude-newer` cutoff when a release that satisfies its
/// constraint takes part in the conflict and was excluded for being newer
/// than the cutoff.
fn unsatisfied_conda_constraints(
    conflict: &rattler_solve::SolveConflict,
    constraints: &[TemporaryConstraint],
    solve: &str,
) -> Vec<NotFixed> {
    constraints
        .iter()
        .filter_map(|constraint| {
            let TemporaryConstraint::Conda { name, version, .. } = constraint else {
                return None;
            };
            let named = conflict.constraints.iter().any(|spec| {
                matches!(&spec.name, rattler_conda_types::PackageNameMatcher::Exact(n) if n == name)
            });
            let newer_than_cutoff = conflict.excluded.iter().any(|package| {
                package.name == *name
                    && version.matches(&package.version)
                    && matches!(
                        package.reason,
                        rattler_solve::ExclusionReason::ExcludeNewer(
                            rattler_solve::TimestampExclusionReason::NewerThanCutoff { .. }
                        )
                    )
            });
            named.then(|| NotFixed {
                constraint: constraint.clone(),
                solve: solve.to_string(),
                newer_than_cutoff,
            })
        })
        .collect()
}

/// The PyPI constraints a failed solve names. The PyPI solver only explains a
/// conflict as text, so this reads its message. That is safe because it only
/// decides what to retry without: the retried result is solved and audited
/// like any other.
fn unsatisfied_pypi_constraints(
    explanation: &str,
    constraints: &[TemporaryConstraint],
    solve: &str,
) -> Vec<NotFixed> {
    constraints
        .iter()
        .filter_map(|constraint| {
            let TemporaryConstraint::Pypi {
                name, specifiers, ..
            } = constraint
            else {
                return None;
            };
            explanation
                .contains(&format!("{name}{specifiers}"))
                .then(|| NotFixed {
                    constraint: constraint.clone(),
                    solve: solve.to_string(),
                    newer_than_cutoff: false,
                })
        })
        .collect()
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
fn introduced<'a>(baseline: &AuditReport, candidate: &'a AuditReport) -> Vec<(&'a Match, Scope)> {
    let before = known(&baseline.matches);
    candidate
        .matches
        .iter()
        .flat_map(|m| scopes(m).map(move |scope| (m, scope)))
        .filter(|(m, scope)| !before.get(scope).is_some_and(|known| known.covers(m)))
        .collect()
}

/// The number of distinct vulnerabilities with an active match.
fn active_vulnerabilities(report: &AuditReport) -> usize {
    report
        .vulnerabilities()
        .iter()
        .filter(|vulnerability| !vulnerability.active.is_empty())
        .count()
}

/// Whether the vulnerabilities `candidate` adds to `baseline` are an
/// acceptable trade: none fails the policy, and fewer vulnerabilities
/// remain overall. Returns the added ones to report.
fn check_introduced(
    policy: &pixi_audit::Policy,
    baseline: &AuditReport,
    candidate: &AuditReport,
) -> Result<Vec<String>, FixRejected> {
    let new = introduced(baseline, candidate);
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let failing: Vec<String> = new
        .iter()
        .filter(|(m, _)| policy.fails_match(m))
        .map(|(m, scope)| describe(m, scope))
        .collect();
    if !failing.is_empty() {
        return Err(FixRejected::NewVulnerabilities(failing));
    }
    let introduced = new.iter().map(|(m, scope)| describe(m, scope)).collect();
    let (before, after) = (
        active_vulnerabilities(baseline),
        active_vulnerabilities(candidate),
    );
    if after >= before {
        return Err(FixRejected::NoNetReduction {
            before,
            after,
            introduced,
        });
    }
    Ok(introduced)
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

/// The threat feeds that failed for a report with CVEs. Fix selection and
/// verification need the data even where the policy only warns.
fn threat_data_missing(report: &AuditReport) -> Vec<&'static str> {
    [
        ("EPSS scores", &report.threat_data.epss),
        ("the CISA KEV catalog", &report.threat_data.kev),
    ]
    .into_iter()
    .filter(|(_, status)| {
        !matches!(
            status,
            ThreatSourceStatus::Loaded { .. } | ThreatSourceStatus::Skipped
        )
    })
    .map(|(name, _)| name)
    .collect()
}

#[derive(Clone, Copy)]
enum UpgradeScope {
    None,
    Targeted,
    All,
}

/// Use the same upgradeable registry specs and pinning policy as `pixi upgrade`,
/// but stage all features/targets before running a single constrained solve.
fn stage_upgrades(
    original: &Workspace,
    edited: &mut pixi_core::workspace::WorkspaceMut,
    selected: Option<&BTreeSet<PackageName>>,
) -> miette::Result<Vec<pixi_core::workspace::PendingDependencyUpdate>> {
    let mut pending = Vec::new();
    let args = crate::upgrade::UpgradeSpecsArgs {
        packages: selected.map(|names| names.iter().map(ToString::to_string).collect()),
        ..Default::default()
    };
    for (_, feature) in original.workspace.value.all_features() {
        let targets = std::iter::once((None, feature.targets.default())).chain(
            feature
                .targets
                .user_defined_targets()
                .map(|(selector, target)| (Some(selector), target)),
        );
        for (selector, target) in targets {
            let (mut conda, mut pypi) =
                crate::upgrade::parse_specs_for_target(feature, &args, edited, selector, target);
            if let Some(names) = selected {
                // An equally named package in the other ecosystem is not a target.
                conda.retain(|name, _| names.contains(&PackageName::Conda(name.clone())));
                pypi.retain(|name, _| {
                    PackageName::pypi(name.as_normalized().as_ref())
                        .is_ok_and(|p| names.contains(&p))
                });
            }
            if conda.is_empty() && pypi.is_empty() {
                continue;
            }
            let (update, _) = edited.stage_dependency_update(
                conda,
                pypi,
                Default::default(),
                &feature.name,
                selector.map(std::slice::from_ref).unwrap_or_default(),
                false,
                pixi_manifest::DependencyOverwriteBehavior::Overwrite,
            )?;
            pending.push(update);
        }
    }
    Ok(pending)
}

impl FixRejected {
    fn requirements_block_fix(&self) -> bool {
        match self {
            Self::Blocked(blockers) => blockers
                .iter()
                .any(|b| matches!(b, PlanBlocker::IncompatibleRequirement { .. })),
            Self::Solve(err) => err.is_unsatisfiable(),
            Self::Unsolvable(not_fixed) => not_fixed.iter().any(|n| !n.newer_than_cutoff),
            _ => false,
        }
    }

    fn try_broader_upgrade(&self) -> bool {
        self.requirements_block_fix()
            || matches!(
                self,
                Self::CoverageLost(_)
                    | Self::NewVulnerabilities(_)
                    | Self::NoNetReduction { .. }
                    | Self::NoProgress(_)
            )
    }
}

async fn run(
    session: &Session,
    auditor: &Auditor<'_>,
    baseline: &AuditReport,
    selection: Selection,
    scope: UpgradeScope,
) -> miette::Result<FixOutcome> {
    let workspace = &session.workspace;
    let missing = threat_data_missing(baseline);
    if !missing.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::BaselineIncomplete(
            missing,
        )));
    }
    let targets = selection.targets(baseline);
    if targets.is_empty() {
        return Ok(FixOutcome::NothingToFix);
    }

    let mut preferences = session.lock_file.clone();
    let mut edits = match scope {
        UpgradeScope::None => None,
        UpgradeScope::Targeted | UpgradeScope::All => {
            let fixable = pixi_audit::remediation::plan(&targets, &[]);
            if fixable.constraints.is_empty() {
                return Ok(FixOutcome::Rejected(FixRejected::Blocked(fixable.blockers)));
            }
            let names = fixable.constraints.iter().map(constraint_package).collect();
            let mut edited = workspace.clone().modify()?;
            let pending = stage_upgrades(
                workspace,
                &mut edited,
                matches!(scope, UpgradeScope::Targeted).then_some(&names),
            )?;
            preferences = if matches!(scope, UpgradeScope::All) {
                LockFile::default()
            } else {
                pending.iter().fold(preferences, |lock, update| {
                    edited.unlock_dependency_update(update, &lock)
                })
            };
            Some((edited, pending))
        }
    };
    let workspace = edits
        .as_ref()
        .map_or(workspace, |(edited, _)| edited.workspace());
    let requirements = manifest_requirements(workspace);
    let mut plan = pixi_audit::remediation::plan(&targets, &requirements);
    for blocker in &plan.blockers {
        tracing::warn!("cannot fix: {}", sanitize(&blocker.to_string()));
    }
    let mut tried_later_releases = false;
    let mut retries = 0;
    let mut not_fixed: Vec<NotFixed> = Vec::new();
    let candidate = loop {
        if plan.constraints.is_empty() {
            return Ok(FixOutcome::Rejected(if not_fixed.is_empty() {
                FixRejected::Blocked(plan.blockers.clone())
            } else {
                FixRejected::Unsolvable(not_fixed)
            }));
        }
        eprintln!(
            "{}{} with temporary constraints: {}",
            console::style(console::Emoji("i ", "i ")).blue(),
            match scope {
                UpgradeScope::None => "Solving within current manifest requirements",
                UpgradeScope::Targeted => "Trying upgrades to affected direct dependencies",
                UpgradeScope::All => "Trying upgrades to all direct dependencies",
            },
            sanitize(&plan.constraints.iter().join(", "))
        );

        let (conda, pypi) = workspace_constraints(workspace, &plan.constraints)?;
        let constrained = workspace
            .clone()
            .with_temporary_prefixes()
            .map_err(|err| miette::miette!("could not create temporary resolver prefix: {err}"))?
            .with_extra_constraints(conda)
            .with_extra_pypi_constraints(pypi);
        let progress = pixi_reporters::TopLevelProgress::from_global();
        let clear_progress = pixi_reporters::TopLevelProgress::clear_when_done(Some(&progress));
        let solved = constrained
            .update_lock_file_from_lock_file(
                Some(progress.clone()),
                UpdateLockFileOptions {
                    lock_file_usage: LockFileUsage::DryRun,
                    no_install: false,
                    upgrade_lock_file_format: false,
                    max_concurrent_solves: constrained.config().max_concurrent_solves(),
                },
                preferences.clone(),
            )
            .await;
        drop(clear_progress);
        let err = match solved {
            Ok((derived, _)) => break derived.into_lock_file(),
            Err(err) => err,
        };
        if !err.is_unsatisfiable() {
            return Ok(FixOutcome::Rejected(FixRejected::Solve(err)));
        }

        // An exact reported fix may be unavailable while a later release
        // fixes the vulnerability too. Try that once before giving up on a
        // fix.
        if !tried_later_releases {
            tried_later_releases = true;
            let retry_targets: Vec<_> = targets
                .iter()
                .copied()
                .filter(|m| plan.includes(&m.package.name))
                .collect();
            let next = pixi_audit::remediation::plan_candidates(
                &retry_targets,
                &requirements,
                pixi_audit::remediation::UnboundedFix::TryLater,
            );
            if !next.constraints.is_empty() && next.constraints != plan.constraints {
                eprintln!(
                    "Exact reported fixes could not be solved together. Trying later releases for fixes without a range; the updated lock file must pass another audit."
                );
                plan = next;
                continue;
            }
        }

        // Leave out the fixes the solver names and keep the others.
        let unsatisfied = unsatisfied_constraints(&err, &plan.constraints, &err.to_string());
        if unsatisfied.is_empty() || retries == MAX_SOLVE_RETRIES {
            for left_out in &not_fixed {
                tracing::warn!("not fixed: {left_out}");
            }
            return Ok(FixOutcome::Rejected(FixRejected::Solve(err)));
        }
        retries += 1;
        eprintln!(
            "{}Leaving out fixes that cannot be solved: {}",
            console::style(console::Emoji("i ", "i ")).blue(),
            sanitize(&unsatisfied.iter().map(|n| &n.constraint).join(", "))
        );
        plan.constraints.retain(|constraint| {
            !unsatisfied
                .iter()
                .any(|n| constraint_package(&n.constraint) == constraint_package(constraint))
        });
        not_fixed.extend(unsatisfied);
    };
    let targets: Vec<&Match> = targets
        .into_iter()
        .filter(|m| plan.includes(&m.package.name))
        .collect();
    let manifest = if let Some((mut edited, pending)) = edits.take() {
        for update in pending {
            edited.finish_dependency_update(update, &candidate)?;
        }
        Some(
            edited
                .document()
                .render()
                .map_err(AuditCommandError::RenderManifest)?,
        )
    } else {
        None
    };
    let candidate_report = match auditor
        .audit(
            &session.clients,
            &candidate,
            "Auditing the updated lock file",
        )
        .await
    {
        Ok(report) => report,
        Err(err) => {
            return Ok(FixOutcome::Rejected(FixRejected::CandidateAudit(Box::new(
                err,
            ))));
        }
    };
    let missing = threat_data_missing(&candidate_report);
    if !missing.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::CandidateIncomplete(
            missing,
        )));
    }
    let regressions = Coverage::from_lock_file(&session.lock_file)
        .and_then(|before| Ok(before.regressions(&Coverage::from_lock_file(&candidate)?)))
        .map_err(|err| miette::miette!("{err}"))?;
    if !regressions.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::CoverageLost(
            regressions.iter().map(describe_regression).collect(),
        )));
    }
    let (resolved, remaining) = resolution(&targets, &candidate_report);
    if resolved == 0 {
        return Ok(FixOutcome::Rejected(FixRejected::NoProgress(remaining)));
    }
    let introduced = match check_introduced(&auditor.policy.policy, baseline, &candidate_report) {
        Ok(introduced) => introduced,
        Err(rejection) => return Ok(FixOutcome::Rejected(rejection)),
    };

    let contents = candidate
        .render_to_string()
        .map_err(|err| miette::miette!("failed to serialize the updated lock file: {err}"))?;
    let changed = session.inputs.changed_paths().map_err(|err| {
        miette::miette!("failed to re-read the inputs of `pixi audit fix`: {err}")
    })?;
    if !changed.is_empty() {
        return Ok(FixOutcome::Rejected(FixRejected::InputsChanged(changed)));
    }
    Ok(FixOutcome::Verified {
        manifest,
        report: Box::new(candidate_report),
        lock_file: candidate,
        lock_file_contents: contents,
        constraints: plan.constraints,
        resolved,
        remaining,
        introduced,
        not_fixed,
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
    /// Selected fixes that were left out because they could not be solved.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_fixed: Vec<NotFixedJson>,
}

#[derive(Serialize)]
struct NotFixedJson {
    package: String,
    ecosystem: PackageEcosystem,
    constraint: String,
    newer_than_cutoff: bool,
    reason: String,
}

impl From<&NotFixed> for NotFixedJson {
    fn from(not_fixed: &NotFixed) -> Self {
        let package = constraint_package(&not_fixed.constraint);
        Self {
            ecosystem: match package {
                PackageName::Conda(_) => PackageEcosystem::CondaForge,
                PackageName::Pypi(_) => PackageEcosystem::Pypi,
            },
            package: package.as_str().to_string(),
            constraint: not_fixed.constraint.to_string(),
            newer_than_cutoff: not_fixed.newer_than_cutoff,
            reason: not_fixed.to_string(),
        }
    }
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
    not_fixed: &[NotFixed],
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
        not_fixed: not_fixed.iter().map(NotFixedJson::from).collect(),
    }
}

/// Human output describes the remediation attempt; only machine formats
/// include the report data.
fn write(
    output: &Output<'_>,
    session: &Session,
    baseline: &AuditReport,
    report: &AuditReport,
    lock_file: &LockFile,
    not_fixed: &[NotFixed],
) -> miette::Result<()> {
    let policy = &session.policy.policy;
    match output.args.format() {
        Format::Human => {
            output.write_notices(report, policy);
            return Ok(());
        }
        Format::Sarif => return output.write(report, policy),
        Format::Json => {}
    }
    let json = fix_json(
        &session.workspace,
        baseline,
        report,
        &session.lock_file,
        lock_file,
        not_fixed,
    );
    let mut text = serde_json::to_string_pretty(&json).expect("fix outcomes serialize");
    text.push('\n');
    output.write_text(&text, report, policy)
}

/// The two files are replaced individually, after verification. Restore the
/// original manifest if replacing the lock file fails.
struct VerifiedChanges<'a> {
    manifest: Option<(&'a std::path::Path, &'a [u8], &'a str)>,
    lock_path: &'a std::path::Path,
    lock_contents: &'a str,
}

impl<'a> VerifiedChanges<'a> {
    fn new(
        session: &'a Session,
        manifest: Option<&'a str>,
        lock_contents: &'a str,
    ) -> miette::Result<Self> {
        let path = session.workspace.workspace.provenance.path.as_path();
        let manifest = if let Some(new) = manifest {
            let old = session
                .inputs
                .0
                .iter()
                .find(|(p, _)| p == path)
                .and_then(|(_, bytes)| bytes.as_deref())
                .ok_or_else(|| {
                    miette::miette!(
                        "missing original manifest contents for '{}'",
                        path.display()
                    )
                })?;
            (new.as_bytes() != old).then_some((path, old, new))
        } else {
            None
        };
        Ok(Self {
            manifest,
            lock_path: &session.lock_file_path,
            lock_contents,
        })
    }

    fn preview(&self) -> miette::Result<()> {
        if let Some((path, old, new)) = self.manifest {
            let old = std::str::from_utf8(old)
                .map_err(|err| AuditCommandError::ManifestEncoding(path.to_owned(), err))?;
            let path = path.display().to_string();
            eprintln!(
                "{}",
                similar::TextDiff::from_lines(old, new)
                    .unified_diff()
                    .header(&path, &path)
            );
        }
        Ok(())
    }

    fn apply(&self) -> miette::Result<()> {
        use pixi_utils::atomic_write::replace_atomically;
        if let Some((path, _, new)) = self.manifest {
            replace_atomically(path, new)
                .map_err(|err| AuditCommandError::SaveManifest(path.to_owned(), err))?;
        }
        if let Err(err) = replace_atomically(self.lock_path, self.lock_contents) {
            if let Some((path, old, _)) = self.manifest {
                replace_atomically(path, old).map_err(|restore| {
                    miette::miette!(
                        "could not replace the lock file ({err}) or restore '{}' ({restore})",
                        path.display()
                    )
                })?;
            }
            miette::bail!(
                "failed to replace '{}', which is unchanged: {err}",
                self.lock_path.display()
            );
        }
        if let Some((path, _, _)) = self.manifest {
            eprintln!("Updated dependency requirements in {}", path.display());
        }
        Ok(())
    }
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
        .await?;
    let selection = args
        .min_percentile
        .map_or(Selection::All, Selection::MinPercentile);
    let policy = &session.policy.policy;
    let lock_file_path = &session.lock_file_path;
    let unchanged = Output {
        args: &args.output,
        lock_file_path,
        lock_file_contents: &session.lock_file_contents,
        state: ReportState::Current,
    };

    let mut outcome = run(&session, &auditor, &baseline, selection, UpgradeScope::None).await?;
    if args.upgrade && outcome.upgrade_may_help() {
        eprintln!(
            "Current requirements block a fix; trying upgrades to affected direct dependencies."
        );
        let targeted = run(
            &session,
            &auditor,
            &baseline,
            selection,
            UpgradeScope::Targeted,
        )
        .await?;
        let try_all = match &targeted {
            FixOutcome::Rejected(reason) => reason.try_broader_upgrade(),
            verified @ FixOutcome::Verified { .. } => verified.upgrade_may_help(),
            FixOutcome::NothingToFix => false,
        };
        if targeted.improves_on(&outcome) {
            outcome = targeted;
        }
        if try_all {
            eprintln!("Targeted upgrade could not fix everything; trying all dependencies.");
            let all = run(&session, &auditor, &baseline, selection, UpgradeScope::All).await?;
            if all.improves_on(&outcome) {
                outcome = all;
            }
        }
    }
    match outcome {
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
                &[],
            )?;
            verdict(policy, &baseline, None)
        }
        FixOutcome::Rejected(rejection) => {
            let not_fixed: &[NotFixed] = match &rejection {
                FixRejected::Unsolvable(not_fixed) => not_fixed,
                _ => &[],
            };
            if !not_fixed.is_empty() {
                print_not_fixed_hints(not_fixed, args.upgrade);
            } else if !args.upgrade && rejection.requirements_block_fix() {
                eprintln!(
                    "Current requirements may block the fix. To preview a fix that can upgrade manifest requirements, run:\n  pixi audit fix --upgrade --dry-run"
                );
            }
            write(
                &unchanged,
                &session,
                &baseline,
                &baseline,
                &session.lock_file,
                not_fixed,
            )?;
            Err(miette::Report::new(rejection).wrap_err(format!(
                "`pixi audit fix` left {} unchanged",
                lock_file_path.display()
            )))
        }
        FixOutcome::Verified {
            manifest,
            report,
            lock_file,
            lock_file_contents,
            constraints,
            resolved,
            remaining,
            introduced,
            not_fixed,
        } => {
            let changes = VerifiedChanges::new(&session, manifest.as_deref(), &lock_file_contents)?;
            if args.dry_run {
                changes.preview()?;
                if args.output.format() != Format::Json {
                    LockFileDiff::from_lock_files(&session.lock_file, &lock_file)
                        .print()
                        .map_err(AuditCommandError::PrintDiff)?;
                }
            } else {
                changes.apply()?;
            }
            eprintln!(
                "{}{} {} with temporary constraints {}, resolving {}",
                console::style(console::Emoji("✔ ", "")).green(),
                if args.dry_run {
                    "Would update"
                } else {
                    "Updated"
                },
                lock_file_path.display(),
                sanitize(&constraints.iter().join(", ")),
                count(resolved, "vulnerability match", "vulnerability matches")
            );
            for line in &remaining {
                tracing::warn!("not resolved by the update: {line}");
            }
            for line in &introduced {
                tracing::warn!("added by the update, below the policy threshold: {line}");
            }
            for left_out in &not_fixed {
                eprintln!(
                    "{}Not fixed: {left_out}",
                    console::style(console::Emoji("✘ ", "x ")).red(),
                );
            }
            print_not_fixed_hints(&not_fixed, args.upgrade);
            if !args.dry_run {
                eprintln!(
                    "{}Run `pixi install` to install the updated lock file. The constraints are not saved, so a later unconstrained solve can select an affected release again",
                    console::style(console::Emoji("i ", "i ")).blue(),
                );
            } else {
                eprintln!("Dry run: no changes written.");
            }
            let output = Output {
                lock_file_contents: &lock_file_contents,
                state: if args.dry_run {
                    ReportState::Preview
                } else {
                    ReportState::Applied
                },
                ..unchanged
            };
            write(
                &output, &session, &baseline, &report, &lock_file, &not_fixed,
            )?;
            match verdict(
                policy,
                &report,
                (!args.dry_run).then_some("fixes were applied"),
            ) {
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

    fn conda_constraint(name: &str, version: &str) -> TemporaryConstraint {
        TemporaryConstraint::Conda {
            name: rattler_conda_types::PackageName::new_unchecked(name),
            version: version.parse().expect("a valid version spec"),
            advisories: vec![],
        }
    }

    fn spec(spec: &str) -> rattler_conda_types::MatchSpec {
        <rattler_conda_types::MatchSpec as std::str::FromStr>::from_str(spec)
            .expect("a valid match spec")
    }

    fn excluded(
        name: &str,
        version: &str,
        reason: rattler_solve::ExclusionReason,
    ) -> rattler_solve::ExcludedPackage {
        rattler_solve::ExcludedPackage {
            url: format!(
                "https://conda.anaconda.org/conda-forge/linux-64/{name}-{version}-h0_0.conda"
            )
            .parse()
            .expect("a valid url"),
            name: rattler_conda_types::PackageName::new_unchecked(name),
            version: version.parse().expect("a valid version"),
            build: "h0_0".parse().expect("a valid build string"),
            reason,
        }
    }

    fn newer_than_cutoff() -> rattler_solve::ExclusionReason {
        rattler_solve::ExclusionReason::ExcludeNewer(
            rattler_solve::TimestampExclusionReason::NewerThanCutoff {
                cutoff: "2026-12-08T16:41:12Z".parse().expect("a valid timestamp"),
            },
        )
    }

    /// From a solve of pixi's own workspace: the python fix is only blocked
    /// by the cutoff.
    #[test]
    fn a_fix_newer_than_the_cutoff_is_left_out_with_its_exemption() {
        let python = ">=3.14.11,<3.15.0a1|>=3.15.0rc3,<3.15.0|>=3.15.3";
        let constraints = [
            conda_constraint("python", python),
            conda_constraint("openssl", ">=3.6.5"),
        ];
        let conflict = rattler_solve::SolveConflict {
            constraints: vec![spec(&format!("python {python}"))],
            excluded: vec![
                excluded("python", "3.14.11", newer_than_cutoff()),
                excluded("python", "3.15.3", newer_than_cutoff()),
            ],
        };
        let not_fixed = unsatisfied_conda_constraints(&conflict, &constraints, "env 'a'");
        assert_eq!(not_fixed.len(), 1);
        assert!(not_fixed[0].newer_than_cutoff);
        assert_eq!(
            not_fixed[0].exemption().as_deref(),
            Some("'python>=3.14.11,<3.15.0a1|>=3.15.0rc3,<3.15.0|>=3.15.3'")
        );
        assert_eq!(
            not_fixed[0].to_string(),
            "python >=3.14.11,<3.15.0a1|>=3.15.0rc3,<3.15.0|>=3.15.3: the fixed releases are newer than the `exclude-newer` cutoff"
        );
    }

    /// From a solve of pixi's own workspace: libcurl conflicts with zstd, and
    /// only a release that would not fix it is newer than the cutoff.
    #[test]
    fn a_conflict_is_not_mistaken_for_the_cutoff() {
        let constraints = [
            conda_constraint("libcurl", ">=8.24.0"),
            conda_constraint("libxml2", ">=2.15.4"),
            conda_constraint("libxml2-16", ">=2.15.4"),
            conda_constraint("zstd", ">=1.6.0"),
        ];
        let conflict = rattler_solve::SolveConflict {
            constraints: vec![spec("libcurl >=8.24.0"), spec("libxml2 >=2.15.4")],
            excluded: vec![
                excluded("libcurl", "8.23.1", newer_than_cutoff()),
                excluded(
                    "libxml2",
                    "2.15.4",
                    rattler_solve::ExclusionReason::Other("strict channel priority".into()),
                ),
            ],
        };
        let not_fixed = unsatisfied_conda_constraints(&conflict, &constraints, "env 'a'");
        let names: Vec<String> = not_fixed
            .iter()
            .map(|n| constraint_package(&n.constraint).to_string())
            .collect();
        assert_eq!(names, ["libcurl", "libxml2"]);
        assert!(not_fixed.iter().all(|n| !n.newer_than_cutoff));
        assert!(not_fixed.iter().all(|n| n.exemption().is_none()));
        assert_eq!(
            not_fixed[0].to_string(),
            "libcurl >=8.24.0: conflicts with other requirements (env 'a')"
        );
    }

    #[test]
    fn the_colors_of_a_solve_error_are_removed() {
        let constraints = [conda_constraint("python", ">=3.14.11")];
        let conflict = rattler_solve::SolveConflict {
            constraints: vec![spec("python >=3.14.11")],
            excluded: vec![],
        };
        let environment = console::style("tests-numpy1").magenta().force_styling(true);
        let not_fixed = unsatisfied_conda_constraints(
            &conflict,
            &constraints,
            &format!("failed to solve environment '{environment}'"),
        );
        assert_eq!(
            not_fixed[0].to_string(),
            "python >=3.14.11: conflicts with other requirements (failed to solve environment 'tests-numpy1')"
        );
    }

    #[test]
    fn an_unrelated_failure_names_no_constraint() {
        let constraints = [conda_constraint("openssl", ">=3.6.5")];
        let conflict = rattler_solve::SolveConflict {
            constraints: vec![],
            excluded: vec![excluded("openssl", "3.6.5", newer_than_cutoff())],
        };
        assert!(unsatisfied_conda_constraints(&conflict, &constraints, "env").is_empty());
    }

    #[test]
    fn a_shared_alias_does_not_hide_a_new_cve() {
        let baseline = report(vec![finding("BSLK-1", &["CVE-2026-1"], "1.0")], vec![]);
        // The same CVE at another version under another advisory id is known.
        let moved = report(vec![finding("GHSA-1", &["CVE-2026-1"], "1.1")], vec![]);
        assert!(introduced(&baseline, &moved).is_empty());
        let describe_all = |new: Vec<(&Match, Scope)>| -> Vec<String> {
            new.iter().map(|(m, scope)| describe(m, scope)).collect()
        };
        // Another CVE on an advisory sharing one alias is new.
        let widened = report(
            vec![finding("GHSA-1", &["CVE-2026-1", "CVE-2026-2"], "1.1")],
            vec![],
        );
        assert_eq!(
            describe_all(introduced(&baseline, &widened)),
            ["GHSA-1 in openssl 1.1 (conda-forge, environment 'default')"]
        );
    }

    fn scored(id: &str, version: &str, percentile: f64) -> Match {
        let mut m = finding(id, &[], version);
        m.epss = vec![EpssScore {
            cve: id.to_string(),
            epss: 0.1,
            percentile,
            date: "2026-12-01".to_string(),
        }];
        m
    }

    #[test]
    fn an_update_may_add_a_vulnerability_below_the_threshold_if_fewer_remain() {
        let policy = pixi_audit::Policy::default();
        let baseline = report(
            vec![
                scored("CVE-2026-1", "1.0", 0.95),
                scored("CVE-2026-2", "1.0", 0.5),
            ],
            vec![],
        );
        let traded = report(vec![scored("CVE-2026-3", "1.1", 0.2)], vec![]);
        assert_eq!(
            check_introduced(&policy, &baseline, &traded).expect("fewer remain"),
            ["CVE-2026-3 in openssl 1.1 (conda-forge, environment 'default')"]
        );

        let same_count = report(
            vec![
                scored("CVE-2026-2", "1.1", 0.5),
                scored("CVE-2026-3", "1.1", 0.2),
            ],
            vec![],
        );
        assert!(matches!(
            check_introduced(&policy, &baseline, &same_count),
            Err(FixRejected::NoNetReduction {
                before: 2,
                after: 2,
                ..
            })
        ));

        let failing = report(vec![scored("CVE-2026-3", "1.1", 0.99)], vec![]);
        assert!(matches!(
            check_introduced(&policy, &baseline, &failing),
            Err(FixRejected::NewVulnerabilities(_))
        ));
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
