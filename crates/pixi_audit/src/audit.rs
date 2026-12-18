//! Audit orchestration across the Basilisk and PyPI databases, plus the
//! threat-data enrichment of the resulting vulnerability matches.

mod matches;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;

use futures::{StreamExt, TryStreamExt};
use threat_feeds::{EpssClient, EpssScore, KevCatalog, KevClient};

use matches::MatchGroups;

use crate::{
    advisory::{
        BasiliskMatch, FixedVersions, basilisk_advisory_url, basilisk_match, epss_score, evidence,
        fixed_versions, kev_entry, priority_signals, pypi_advisory_url, severities,
    },
    client::{AuditError, BasiliskClient, OsvDevClient},
    report::{
        AdvisoryEvidence, AuditPackage, AuditReport, IgnoreMode, IgnoreRule, IgnoredCve, Match,
        MatchConfidence, PackageEcosystem, PackageId, severity_summary,
    },
    threat::{RiskScore, ThreatDataStatus, ThreatSourceStatus, ThreatSources},
    types::{BatchResult, OsvQuery, OsvVulnerability, QueryPackage},
};

const MAX_CONCURRENT_DETAIL_FETCHES: usize = 16;

/// The vulnerability database a package is checked against, together with
/// the policy for interpreting what that database returns.
///
/// The discriminants index [`Database::ALL`] and the per-database tables in
/// [`query_databases`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Database {
    /// Basilisk, which answers for conda-forge packages.
    Basilisk = 0,
    /// OSV.dev, which answers for PyPI packages.
    Pypi = 1,
}

impl Database {
    const ALL: [Database; 2] = [Database::Basilisk, Database::Pypi];

    fn for_ecosystem(ecosystem: &PackageEcosystem) -> Option<Self> {
        match ecosystem {
            PackageEcosystem::CondaForge => Some(Database::Basilisk),
            PackageEcosystem::Pypi => Some(Database::Pypi),
            PackageEcosystem::Other(_) => None,
        }
    }

    fn summary(self, doc: &OsvVulnerability) -> Option<String> {
        match self {
            Database::Basilisk => doc.summary.clone(),
            // OSV.dev summaries are hard-wrapped; fold them onto one line.
            Database::Pypi => doc
                .summary
                .as_ref()
                .map(|summary| summary.split_whitespace().collect::<Vec<_>>().join(" ")),
        }
    }

    fn url(self, doc: &OsvVulnerability) -> Option<String> {
        Some(match self {
            Database::Basilisk => basilisk_advisory_url(doc),
            Database::Pypi => pypi_advisory_url(doc),
        })
    }

    fn fixed_versions(self, doc: &OsvVulnerability, package: &AuditPackage) -> FixedVersions {
        let mut fixes = fixed_versions(doc, &package.name, package.ecosystem.osv_ecosystem());
        if self == Database::Pypi {
            // Only PEP 440 versions are installable for a PyPI package, and
            // fixes outside PyPI are not reported for it.
            fixes
                .same_ecosystem
                .retain(|version| uv_pep440::Version::from_str(version).is_ok());
            fixes.other_ecosystem.clear();
            fixes.upstream_releases.clear();
        }
        fixes
    }

    /// How the database matched the advisory to the package. Only
    /// basilisk records this.
    fn basilisk_match(
        self,
        doc: &OsvVulnerability,
        package: &AuditPackage,
    ) -> Option<BasiliskMatch> {
        match self {
            Database::Basilisk => {
                basilisk_match(doc, &package.name, package.ecosystem.osv_ecosystem())
            }
            Database::Pypi => None,
        }
    }
}

struct Databases<'a> {
    basilisk: &'a BasiliskClient,
    pypi: &'a OsvDevClient,
}

impl Databases<'_> {
    fn client(&self, database: Database) -> &osv_client::OsvClient {
        match database {
            Database::Basilisk => self.basilisk.osv_client(),
            Database::Pypi => self.pypi.osv_client(),
        }
    }
}

/// A versioned package in a supported ecosystem, with its database query identity.
struct PlannedQuery<'a> {
    package: &'a AuditPackage,
    database: Database,
    /// The version as sent to the database.
    query_version: String,
    /// The package as locked, reported on vulnerability matches.
    id: PackageId,
}

impl PlannedQuery<'_> {
    fn osv_query(&self) -> OsvQuery {
        OsvQuery {
            package: QueryPackage {
                name: Some(self.package.name.to_string()),
                ecosystem: Some(self.package.ecosystem.osv_ecosystem().to_string()),
                purl: None,
            },
            version: Some(self.query_version.clone()),
            page_token: None,
        }
    }
}

/// Whether `package` can be checked against a vulnerability database.
pub(crate) fn is_auditable(package: &AuditPackage) -> bool {
    plan_query(package).is_some()
}

/// Versionless OSV queries match every affected version, so they are never sent.
fn plan_query(package: &AuditPackage) -> Option<PlannedQuery<'_>> {
    let version = package.version.clone()?;
    let database = Database::for_ecosystem(&package.ecosystem)?;
    let query_version = match database {
        Database::Basilisk => version.clone(),
        // Only PEP 440 versions are safe to send to OSV; a PyPI entry whose
        // version does not parse remains explicitly not audited.
        Database::Pypi => uv_pep440::Version::from_str(&version).ok()?.to_string(),
    };
    Some(PlannedQuery {
        package,
        database,
        query_version,
        id: PackageId {
            name: package.name.clone(),
            version,
            ecosystem: package.ecosystem.clone(),
        },
    })
}

/// Runs every planned query against its database, both databases in
/// parallel. The result at position `i` belongs to `planned[i]`.
async fn query_databases(
    databases: &Databases<'_>,
    planned: &[PlannedQuery<'_>],
) -> Result<Vec<BatchResult>, AuditError> {
    let mut positions: [Vec<usize>; Database::ALL.len()] = Default::default();
    let mut queries: [Vec<OsvQuery>; Database::ALL.len()] = Default::default();
    for (position, query) in planned.iter().enumerate() {
        positions[query.database as usize].push(position);
        queries[query.database as usize].push(query.osv_query());
    }
    let batches = futures::future::try_join_all(Database::ALL.iter().map(|&database| {
        databases
            .client(database)
            .query_batch(&queries[database as usize])
    }))
    .await?;

    let mut results = vec![BatchResult::default(); planned.len()];
    for (positions, batch) in positions.iter().zip(batches) {
        for (&position, result) in positions.iter().zip(batch) {
            results[position] = result;
        }
    }
    Ok(results)
}

/// Fetches each distinct referenced vulnerability document once, keyed by
/// database because the two databases have independent id spaces.
async fn fetch_documents(
    databases: &Databases<'_>,
    references: BTreeSet<(Database, String)>,
) -> Result<HashMap<(Database, String), OsvVulnerability>, AuditError> {
    futures::stream::iter(references)
        .map(|(database, id)| async move {
            let doc = databases.client(database).get_vuln(&id).await?;
            Ok::<_, AuditError>(((database, id), doc))
        })
        .buffer_unordered(MAX_CONCURRENT_DETAIL_FETCHES)
        .try_collect()
        .await
}

/// Audits `packages` against the vulnerability databases, applying the
/// `ignore` rules (vulnerability ids or aliases match case-insensitively;
/// permanent rules win over until-fixed ones), and attaches EPSS and KEV data
/// from Basilisk for conda-forge and `threat` for PyPI.
///
/// A failed vulnerability lookup aborts the audit without a partial report.
/// Threat-feed failures are recorded in [`ThreatDataStatus`]; the policy
/// decides whether the missing data leaves the audit incomplete. The threat
/// feeds are only consulted when a PyPI match has a CVE.
pub async fn audit(
    client: &BasiliskClient,
    osv_client: &OsvDevClient,
    packages: Vec<AuditPackage>,
    ignore: &[IgnoreRule],
    threat: ThreatSources<'_>,
) -> Result<AuditReport, AuditError> {
    let databases = Databases {
        basilisk: client,
        pypi: osv_client,
    };
    let mut not_audited = Vec::new();
    let mut planned = Vec::with_capacity(packages.len());
    for package in &packages {
        match plan_query(package) {
            Some(query) => planned.push(query),
            None => not_audited.push(package.clone()),
        }
    }
    let results = query_databases(&databases, &planned).await?;

    let references: BTreeSet<(Database, String)> = planned
        .iter()
        .zip(&results)
        .flat_map(|(query, result)| {
            result
                .vulns
                .iter()
                .map(move |vuln| (query.database, vuln.id.clone()))
        })
        .collect();
    let documents = fetch_documents(&databases, references).await?;
    let mut report = assemble_report(&planned, &results, &documents, ignore)?;
    report.not_audited = not_audited;

    report.threat_data = attach_threat_data(&mut report, &documents, threat).await;
    report.sort();

    report.summary.not_audited = report.not_audited.len();
    Ok(report)
}

fn assemble_report(
    planned: &[PlannedQuery<'_>],
    results: &[BatchResult],
    documents: &HashMap<(Database, String), OsvVulnerability>,
    ignore: &[IgnoreRule],
) -> Result<AuditReport, AuditError> {
    let mut report = AuditReport::default();
    let mut ignores = Ignores::new(ignore);
    for (query, result) in planned.iter().zip(results) {
        let mut matches = MatchGroups::with_capacity(result.vulns.len());
        let package = query.package;
        for vuln in &result.vulns {
            let doc = documents
                .get(&(query.database, vuln.id.clone()))
                .ok_or_else(|| AuditError::MissingDocument {
                    id: vuln.id.clone(),
                })?;
            if doc.withdrawn.is_some() {
                continue;
            }
            let fixes = query.database.fixed_versions(doc, package);
            let basilisk_match = query.database.basilisk_match(doc, package);
            let (severity, cvss_base_score) = severity_summary(severities(
                doc,
                &package.name,
                package.ecosystem.osv_ecosystem(),
            ));
            let vuln_match = Match {
                package: query.id.clone(),
                environments: package.environments.clone(),
                id: doc.id.clone(),
                aliases: doc.aliases.clone(),
                severity,
                cvss_base_score,
                fixed_versions: fixes.same_ecosystem,
                advisories: vec![AdvisoryEvidence {
                    url: query.database.url(doc),
                    ..evidence(doc, &package.name, package.ecosystem.osv_ecosystem())
                }],
                other_ecosystem_fixes: fixes.other_ecosystem,
                upstream_releases: fixes.upstream_releases,
                match_confidence: basilisk_match
                    .as_ref()
                    .map_or(MatchConfidence::Unspecified, |m| m.match_confidence),
                matched_identity: basilisk_match.and_then(|m| m.matched_identity),
                summary: query.database.summary(doc),
                url: query.database.url(doc),
                epss: Vec::new(),
                kev: Vec::new(),
                risk: RiskScore::NONE,
                ignore_mode: None,
                ignored_cves: Vec::new(),
            };
            matches.push(vuln_match);
        }
        for vuln_match in matches.into_matches() {
            record_match(&mut report, vuln_match, &mut ignores);
        }
    }
    report.unused_ignores = ignores.unmatched();
    report.summary.audited = planned.len();
    report.summary.vulnerable = report.matches.len();
    report.summary.ignored = report.ignored.len();
    Ok(report)
}

async fn load_kev_catalog(client: Option<&KevClient>) -> (ThreatSourceStatus, KevCatalog) {
    let Some(client) = client else {
        return (ThreatSourceStatus::Disabled, KevCatalog::default());
    };
    match client.catalog().await {
        Ok(catalog) => {
            let date = catalog.date_released().map(str::to_string);
            (ThreatSourceStatus::Loaded { date }, catalog)
        }
        Err(err) => (
            ThreatSourceStatus::Failed {
                error: error_chain(&err),
            },
            KevCatalog::default(),
        ),
    }
}

async fn load_epss_scores(
    client: Option<&EpssClient>,
    cves: &[String],
) -> (ThreatSourceStatus, HashMap<String, EpssScore>) {
    let Some(client) = client else {
        return (ThreatSourceStatus::Disabled, HashMap::new());
    };
    match client.scores(cves).await {
        Ok(scores) => {
            let date = scores.first().map(|score| score.date.clone());
            // A percentile outside 0-1 is no score at all.
            let by_cve = scores
                .into_iter()
                .filter(|score| (0.0..=1.0).contains(&score.percentile))
                .map(|score| (score.cve.to_ascii_uppercase(), score))
                .collect();
            (ThreatSourceStatus::Loaded { date }, by_cve)
        }
        Err(err) => (
            ThreatSourceStatus::Failed {
                error: error_chain(&err),
            },
            HashMap::new(),
        ),
    }
}

/// Looks up EPSS scores and KEV entries for every CVE across the report's
/// vulnerability matches, attaches them, and computes each match's risk.
/// Neither source is consulted when no match has a CVE.
async fn attach_threat_data(
    report: &mut AuditReport,
    documents: &HashMap<(Database, String), OsvVulnerability>,
    threat: ThreatSources<'_>,
) -> ThreatDataStatus {
    let mut pypi = BTreeSet::new();
    let mut conda = BTreeSet::new();
    for m in report.matches.iter().chain(&report.ignored) {
        match m.package.ecosystem {
            PackageEcosystem::Pypi => pypi.extend(m.cve_ids()),
            PackageEcosystem::CondaForge => conda.extend(m.cve_ids()),
            PackageEcosystem::Other(_) => (),
        }
    }
    if conda.is_empty() && pypi.is_empty() {
        return ThreatDataStatus {
            epss: ThreatSourceStatus::Skipped,
            kev: ThreatSourceStatus::Skipped,
        };
    }
    let mut conda_scores = HashMap::new();
    let mut entries = Vec::new();
    let mut catalog_date = None;
    for ((database, _), doc) in documents {
        if *database != Database::Basilisk || doc.withdrawn.is_some() {
            continue;
        }
        let Some(signals) = priority_signals(doc) else {
            continue;
        };
        let cve = doc.id.to_ascii_uppercase();
        if !conda.contains(&cve) {
            continue;
        }
        if let Some(score) = epss_score(&cve, signals) {
            conda_scores.insert(cve.clone(), score);
        }
        if let Some((date, entry)) = kev_entry(&cve, signals) {
            if catalog_date.as_ref().is_none_or(|old| &date < old) {
                catalog_date = Some(date);
            }
            entries.push(entry);
        }
    }
    let conda_kev = KevCatalog::from_entries(catalog_date, entries);
    // Missing signals on a Basilisk advisory are authoritative. Only OSV
    // findings need direct feed lookups, even in a mixed workspace.
    attach_signals(
        report,
        PackageEcosystem::CondaForge,
        &conda_scores,
        &conda_kev,
    );
    if pypi.is_empty() {
        let date = conda_scores
            .values()
            .map(|score| &score.date)
            .min()
            .cloned();
        return ThreatDataStatus {
            epss: ThreatSourceStatus::Loaded { date },
            kev: ThreatSourceStatus::Loaded {
                date: conda_kev.date_released().map(str::to_owned),
            },
        };
    }
    let ids = pypi.into_iter().collect::<Vec<_>>();
    let ((epss, scores), (kev, catalog)) = futures::future::join(
        load_epss_scores(threat.epss, &ids),
        load_kev_catalog(threat.kev),
    )
    .await;
    attach_signals(report, PackageEcosystem::Pypi, &scores, &catalog);
    ThreatDataStatus { epss, kev }
}

fn attach_signals(
    report: &mut AuditReport,
    ecosystem: PackageEcosystem,
    epss_scores: &HashMap<String, EpssScore>,
    kev: &KevCatalog,
) {
    for vuln_match in report
        .matches
        .iter_mut()
        .chain(&mut report.ignored)
        .filter(|m| m.package.ecosystem == ecosystem)
    {
        let cves = vuln_match.cve_ids();
        vuln_match.epss = cves
            .iter()
            .filter_map(|cve| epss_scores.get(cve).cloned())
            .collect();
        vuln_match.kev = cves
            .iter()
            .filter_map(|cve| kev.get(cve).cloned())
            .collect();
        vuln_match.risk = RiskScore::compute(
            vuln_match.severity,
            vuln_match.cvss_base_score,
            &vuln_match.epss,
            &vuln_match.kev,
        );
    }
}

/// The error and every cause below it, joined for a one-line status.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// A single rule list and an indexed record of every rule that matched.
struct Ignores<'a> {
    rules: &'a [IgnoreRule],
    needs_locked_version: bool,
    /// Matching is recorded even when another rule wins or a fix is known.
    matched: Vec<bool>,
}

impl<'a> Ignores<'a> {
    fn new(rules: &'a [IgnoreRule]) -> Self {
        Self {
            rules,
            needs_locked_version: rules.iter().any(IgnoreRule::needs_locked_version),
            matched: vec![false; rules.len()],
        }
    }

    /// Which parts of `vuln_match` are ignored. A rule naming one of
    /// several CVEs of the match covers only that CVE; any other rule covers
    /// the whole match. Unconditional rules win over until-fixed ones, which
    /// lapse once a fixed release newer than the locked version is reported
    /// in the package's own ecosystem.
    fn decide(&mut self, vuln_match: &Match) -> Decision {
        // Parse once per vulnerability match, and only when a rule has version bounds.
        let locked = if self.needs_locked_version {
            vuln_match.package.parsed_version().ok()
        } else {
            None
        };
        let cves = vuln_match.cve_ids();
        let mut whole = Modes::default();
        let mut per_cve: BTreeMap<String, Modes> = BTreeMap::new();
        for (index, rule) in self.rules.iter().enumerate() {
            if !rule.applies_to(vuln_match, locked.as_ref()) {
                continue;
            }
            self.matched[index] = true;
            let modes = match rule.id().map(str::to_ascii_uppercase) {
                Some(id) if cves.len() > 1 && cves.contains(&id) => per_cve.entry(id).or_default(),
                _ => &mut whole,
            };
            modes.add(rule.mode());
        }
        let fixed_in_ecosystem = vuln_match.has_fix_after_locked_version();
        if let Some(mode) = whole.effective(fixed_in_ecosystem) {
            return Decision::Ignored(mode);
        }
        let ignored_cves: Vec<IgnoredCve> = per_cve
            .into_iter()
            .filter_map(|(id, modes)| {
                Some(IgnoredCve {
                    ignore_mode: modes.effective(fixed_in_ecosystem)?,
                    id,
                })
            })
            .collect();
        if !cves.is_empty() && ignored_cves.len() == cves.len() {
            let permanent = ignored_cves
                .iter()
                .all(|cve| cve.ignore_mode == IgnoreMode::Permanent);
            Decision::Ignored(if permanent {
                IgnoreMode::Permanent
            } else {
                IgnoreMode::UntilFixed
            })
        } else {
            Decision::Active(ignored_cves)
        }
    }

    /// Unmatched rules in their original spelling and order. Unscoped ids
    /// are deduplicated case-insensitively across both ignore modes.
    fn unmatched(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.rules
            .iter()
            .zip(&self.matched)
            .filter(|(rule, matched)| {
                !**matched
                    && (!rule.scope().is_empty()
                        || rule.id().is_none_or(|id| seen.insert(id.to_lowercase())))
            })
            .map(|(rule, _)| rule.to_string())
            .collect()
    }
}

/// The ignore rules matching one rule target.
#[derive(Default)]
struct Modes {
    permanent: bool,
    until_fixed: bool,
}

impl Modes {
    fn add(&mut self, mode: IgnoreMode) {
        match mode {
            IgnoreMode::Permanent => self.permanent = true,
            IgnoreMode::UntilFixed => self.until_fixed = true,
        }
    }

    fn effective(&self, fixed_in_ecosystem: bool) -> Option<IgnoreMode> {
        if self.permanent {
            Some(IgnoreMode::Permanent)
        } else if self.until_fixed && !fixed_in_ecosystem {
            Some(IgnoreMode::UntilFixed)
        } else {
            None
        }
    }
}

enum Decision {
    /// Every vulnerability of the match is ignored.
    Ignored(IgnoreMode),
    /// The match stays active, apart from these CVEs.
    Active(Vec<IgnoredCve>),
}

fn record_match(report: &mut AuditReport, mut vuln_match: Match, ignores: &mut Ignores) {
    match ignores.decide(&vuln_match) {
        Decision::Ignored(mode) => {
            vuln_match.ignore_mode = Some(mode);
            report.ignored.push(vuln_match);
        }
        Decision::Active(ignored_cves) => {
            vuln_match.ignored_cves = ignored_cves;
            report.matches.push(vuln_match);
        }
    }
}

#[cfg(test)]
mod tests;
