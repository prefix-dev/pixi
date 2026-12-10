use super::*;
use crate::{
    AffectedRange, PackageEcosystem, PackageId, RangeSource, RiskScore, SeverityRating,
    report::IgnoreMode,
};
use threat_feeds::{EpssScore, KevEntry, RansomwareCampaignUse};

fn events(events: &[(&str, &str)]) -> AffectedRange {
    AffectedRange {
        source: RangeSource::Ecosystem,
        events: events
            .iter()
            .map(|(kind, version)| match *kind {
                "introduced" => RangeEvent::Introduced(version.to_string()),
                "fixed" => RangeEvent::Fixed(version.to_string()),
                "last_affected" => RangeEvent::LastAffected(version.to_string()),
                other => panic!("unknown event {other}"),
            })
            .collect(),
    }
}

fn record(id: &str, ranges: Vec<AffectedRange>, versions: &[&str]) -> AdvisoryEvidence {
    AdvisoryEvidence {
        id: id.to_string(),
        ranges,
        versions: versions.iter().map(|v| v.to_string()).collect(),
        url: None,
    }
}

fn finding(name: PackageName, version: &str, advisories: Vec<AdvisoryEvidence>) -> Match {
    let ecosystem = match name {
        PackageName::Conda(_) => PackageEcosystem::CondaForge,
        PackageName::Pypi(_) => PackageEcosystem::Pypi,
    };
    let fixed_versions = advisories
        .iter()
        .flat_map(|advisory| &advisory.ranges)
        .flat_map(|range| &range.events)
        .filter_map(|event| match event {
            RangeEvent::Fixed(version) => Some(version.clone()),
            _ => None,
        })
        .collect();
    Match {
        package: PackageId {
            name,
            version: version.to_string(),
            ecosystem,
        },
        environments: vec!["default".to_string()],
        id: advisories
            .first()
            .map_or_else(|| "CVE-0".to_string(), |a| a.id.clone()),
        aliases: vec![],
        severity: SeverityRating::High,
        cvss_base_score: None,
        fixed_versions,
        advisories,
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

fn conda(name: &str) -> PackageName {
    PackageName::conda(name).unwrap()
}

fn pypi(name: &str) -> PackageName {
    PackageName::pypi(name).unwrap()
}

fn requirement(package: PackageName, spec: &str) -> ManifestRequirement {
    ManifestRequirement {
        package,
        spec: spec.to_string(),
    }
}

/// The plan's constraints and blockers, one per line.
fn planned(matches: Vec<Match>, requirements: &[ManifestRequirement]) -> String {
    let targets: Vec<&Match> = matches.iter().collect();
    let plan = plan(&targets, requirements);
    plan.constraints
        .iter()
        .map(ToString::to_string)
        .chain(
            plan.blockers
                .iter()
                .map(|blocker| format!("blocked: {blocker}")),
        )
        .collect::<Vec<_>>()
        .join("\n")
}

fn two_branches(id: &str) -> AdvisoryEvidence {
    record(
        id,
        vec![events(&[
            ("introduced", "0"),
            ("fixed", "1.2.5"),
            ("introduced", "2.0"),
            ("fixed", "2.0.3"),
        ])],
        &[],
    )
}

#[test]
fn a_single_fix_becomes_a_lower_bound() {
    let record = record(
        "CVE-1",
        vec![events(&[("introduced", "0"), ("fixed", "3.1.1")])],
        &[],
    );
    assert_eq!(
        planned(
            vec![finding(conda("openssl"), "3.1.0", vec![record.clone()])],
            &[]
        ),
        "openssl >=3.1.1"
    );
    assert_eq!(
        planned(vec![finding(pypi("Requests"), "3.1.0", vec![record])], &[]),
        "requests>=3.1.1"
    );
}

#[test]
fn basilisk_branch_fixes_constrain_the_solver() {
    use serde_json::json;
    let package = conda("openssl");
    let fixes = [("3.6.0", "3.6.5"), ("4.0.0", "4.0.3")].map(|(start, end)| {
        json!({
            "source_kind": "nvd", "reported_fix": end, "conda_publication": "published",
            "source_range": {"versionStartIncluding": start, "versionEndExcluding": end}
        })
    });
    let check = |fixes: serde_json::Value, locked, spec| {
        let doc = serde_json::from_value(json!({"id":"CVE-2026-35189", "affected":[{
            "package":{"name":"openssl", "ecosystem":"conda-forge"},
            "database_specific":{"basilisk":{"reported_fixes": fixes}}
        }]}))
        .unwrap();
        let evidence = crate::advisory::evidence(&doc, &package, "conda-forge");
        planned(
            vec![finding(package.clone(), locked, vec![evidence])],
            &[requirement(package.clone(), spec)],
        )
    };
    assert_eq!(
        check(json!(fixes), "3.6.3", "<4"),
        "openssl >=3.6.5,<4.0.0|>=4.0.3"
    );
    assert_eq!(check(json!(fixes), "4.0.2", "*"), "openssl >=4.0.3");
    let mut no_range = json!(fixes);
    for fix in no_range.as_array_mut().unwrap() {
        fix.as_object_mut().unwrap().remove("source_range");
    }
    assert_eq!(check(no_range, "3.6.3", "<4"), "openssl ==3.6.5|==4.0.3");
}

#[test]
fn sqlite_upper_bound_and_missing_range_are_distinct() {
    use serde_json::json;
    let package = conda("libsqlite");
    for (range, first) in [
        (
            Some(
                json!({"criteria": "cpe:2.3:a:sqlite:sqlite:*:*:*:*:*:*:*:*", "versionEndExcluding":"3.54.0"}),
            ),
            "libsqlite >=3.54.0",
        ),
        (None, "libsqlite ==3.54.0"),
    ] {
        let doc = serde_json::from_value(json!({"id":"CVE-1", "affected":[{
            "package":{"name":"libsqlite", "ecosystem":"conda-forge"},
            "database_specific":{"basilisk":{"reported_fixes":[{
                "source_kind":"nvd", "reported_fix":"3.54.0", "conda_publication":"published", "source_range":range
            }]}}
        }]})).unwrap();
        let m = finding(
            package.clone(),
            "3.53.3",
            vec![crate::advisory::evidence(&doc, &package, "conda-forge")],
        );
        assert_eq!(plan(&[&m], &[]).constraints[0].to_string(), first);
        assert_eq!(
            plan_candidates(&[&m], &[], UnboundedFix::TryLater).constraints[0].to_string(),
            "libsqlite >=3.54.0"
        );
    }
}

#[test]
fn release_branches_stay_separate() {
    // Conda can express both safe ranges; PEP 440 gets the highest one.
    assert_eq!(
        planned(
            vec![finding(
                conda("libfoo"),
                "2.0.1",
                vec![two_branches("CVE-1")]
            )],
            &[]
        ),
        "libfoo >=2.0.3"
    );
    assert_eq!(
        planned(
            vec![finding(
                conda("libfoo"),
                "1.2.0",
                vec![two_branches("CVE-1")]
            )],
            &[]
        ),
        "libfoo >=1.2.5,<2.0|>=2.0.3"
    );
    assert_eq!(
        planned(
            vec![finding(pypi("foo"), "2.0.1", vec![two_branches("CVE-1")])],
            &[]
        ),
        "foo>=2.0.3"
    );
}

#[test]
fn manifest_requirements_select_the_compatible_branch() {
    let findings = || vec![finding(pypi("foo"), "1.2.0", vec![two_branches("CVE-1")])];
    assert_eq!(
        planned(findings(), &[requirement(pypi("foo"), "<2")]),
        "foo>=1.2.5, <2.0"
    );
    assert_eq!(
        planned(
            vec![finding(
                conda("libfoo"),
                "1.2.0",
                vec![two_branches("CVE-1")]
            )],
            &[requirement(conda("libfoo"), "<2")]
        ),
        "libfoo >=1.2.5,<2.0|>=2.0.3"
    );
    assert_eq!(
        planned(findings(), &[requirement(pypi("foo"), ">=2.0,<2.0.3")]),
        "blocked: no safe release of foo satisfies the manifest requirement '>=2.0,<2.0.3'"
    );
    // Requirements without an exact interval form are left to the solver.
    assert_eq!(
        planned(findings(), &[requirement(pypi("foo"), "~=1.2")]),
        "foo>=2.0.3"
    );
}

#[test]
fn fixes_of_older_branches_are_not_downgrades() {
    let record = record(
        "CVE-1",
        vec![events(&[
            ("introduced", "0"),
            ("fixed", "1.9.5"),
            ("introduced", "2.0"),
        ])],
        &["not a version!"],
    );
    assert_eq!(
        planned(vec![finding(conda("libfoo"), "2.3", vec![record])], &[]),
        "blocked: libfoo 2.3 has no fixed release for CVE-1 in its own ecosystem"
    );
}

#[test]
fn findings_on_different_branches_keep_their_own_fix() {
    let record = || {
        record(
            "CVE-1",
            vec![events(&[
                ("introduced", "0"),
                ("fixed", "3.0.5"),
                ("introduced", "3.1.0"),
                ("fixed", "3.1.2"),
            ])],
            &[],
        )
    };
    assert_eq!(
        planned(
            vec![
                finding(conda("openssl"), "3.1.0", vec![record()]),
                finding(conda("openssl"), "3.0.4", vec![record()]),
            ],
            &[requirement(conda("openssl"), ">=3.0,<3.1")]
        ),
        "openssl >=3.0.5,<3.1.0|>=3.1.2"
    );
}

#[test]
fn records_are_intersected_and_affected_fixes_are_skipped() {
    // CVE-2 affects the release CVE-1 names as its fix, and lists 1.3 as
    // affected too. The later fix of CVE-2 remains admissible.
    let first = record(
        "CVE-1",
        vec![events(&[("introduced", "0"), ("fixed", "1.1")])],
        &[],
    );
    let second = record(
        "CVE-2",
        vec![events(&[("introduced", "1.1"), ("fixed", "1.2")])],
        &["1.3"],
    );
    assert_eq!(
        planned(
            vec![
                finding(conda("libfoo"), "1.0", vec![first.clone()]),
                finding(conda("libfoo"), "1.0", vec![second.clone()]),
            ],
            &[]
        ),
        "libfoo >=1.2,!=1.3"
    );
    assert_eq!(
        planned(vec![finding(pypi("foo"), "1.0", vec![first, second])], &[]),
        "foo>=1.2, !=1.3"
    );
}

#[test]
fn last_affected_excludes_the_last_affected_version() {
    let record = record(
        "CVE-1",
        vec![events(&[("introduced", "1.0"), ("last_affected", "1.4")])],
        &[],
    );
    assert_eq!(
        planned(vec![finding(pypi("foo"), "1.4", vec![record])], &[]),
        "foo>1.4"
    );
}

#[test]
fn recurrence_without_a_later_fix_has_no_safe_release() {
    let record = record(
        "CVE-1",
        vec![
            events(&[("introduced", "0"), ("fixed", "1.1")]),
            events(&[("introduced", "1.1")]),
        ],
        &[],
    );
    assert_eq!(
        planned(vec![finding(conda("libfoo"), "1.0", vec![record])], &[]),
        "blocked: every fixed release of libfoo reported by CVE-1 is affected by another of them"
    );
}

#[test]
fn versions_below_every_fix_are_not_remediation() {
    // Versions before `introduced` are unaffected, but no fix documents them.
    let record = record(
        "CVE-1",
        vec![events(&[("introduced", "2.0"), ("fixed", "2.5")])],
        &[],
    );
    assert_eq!(
        planned(
            vec![finding(conda("libfoo"), "2.1", vec![record])],
            &[requirement(conda("libfoo"), "<2")]
        ),
        "blocked: no safe release of libfoo satisfies the manifest requirement '<2'"
    );
}

#[test]
fn every_failing_match_needs_a_fix_in_its_own_ecosystem() {
    let mut elsewhere = finding(conda("libfoo"), "1.0", vec![]);
    elsewhere.id = "CVE-9".to_string();
    elsewhere.upstream_releases = vec![crate::UpstreamRelease {
        version: "1.1".to_string(),
        conda_forge_build: crate::CondaForgeBuild::Missing,
    }];
    let fixable = finding(
        pypi("foo"),
        "1.0",
        vec![record(
            "CVE-1",
            vec![events(&[("introduced", "0"), ("fixed", "1.1")])],
            &[],
        )],
    );
    // A blocked package does not block the others.
    assert_eq!(
        planned(vec![elsewhere, fixable], &[]),
        "foo>=1.1\nblocked: libfoo 1.0 has no fixed release for CVE-9 in its own ecosystem"
    );
}

#[test]
fn unbounded_matches_and_unparsable_fixes_block() {
    let mut unbounded = finding(
        conda("libfoo"),
        "1.0",
        vec![record(
            "CVE-1",
            vec![events(&[("introduced", "0"), ("fixed", "1.1")])],
            &[],
        )],
    );
    unbounded.match_confidence = MatchConfidence::VersionUnbounded;
    assert_eq!(
        planned(vec![unbounded], &[]),
        "blocked: CVE-1 affects every version of libfoo, so no constraint can avoid it"
    );

    let garbled = finding(
        pypi("foo"),
        "1.0",
        vec![record(
            "CVE-2",
            vec![events(&[("introduced", "0"), ("fixed", "not a version!")])],
            &[],
        )],
    );
    assert_eq!(
        planned(vec![garbled], &[]),
        "blocked: the fix data of CVE-2 for foo cannot be interpreted: 'not a version!' is not a valid version"
    );
}

fn fixable(name: &str, id: &str) -> Match {
    let mut vuln_match = finding(
        pypi(name),
        "1.0",
        vec![record(
            id,
            vec![events(&[("introduced", "0"), ("fixed", "1.1")])],
            &[],
        )],
    );
    vuln_match.aliases = vec![format!("CVE-{name}")];
    vuln_match
}

fn epss(cve: &str, percentile: f64) -> Vec<EpssScore> {
    vec![EpssScore {
        cve: cve.to_string(),
        epss: 0.1,
        percentile,
        date: "2026-12-01".to_string(),
    }]
}

#[test]
fn selection_ignores_the_failure_policy_and_respects_cutoffs() {
    let mut high = fixable("high", "GHSA-HIGH");
    high.epss = epss("CVE-high", 0.95);
    let mut low = fixable("low", "GHSA-LOW");
    low.epss = epss("CVE-low", 0.2);
    let unscored = fixable("unscored", "GHSA-UNSCORED");
    let mut exploited = fixable("exploited", "GHSA-EXPLOITED");
    exploited.kev = vec![KevEntry {
        cve: "CVE-exploited".to_string(),
        vendor_project: String::new(),
        product: String::new(),
        vulnerability_name: String::new(),
        date_added: String::new(),
        required_action: String::new(),
        due_date: String::new(),
        known_ransomware_campaign_use: RansomwareCampaignUse::Unknown,
        notes: String::new(),
    }];
    let mut unfixable = finding(pypi("unfixable"), "1.0", vec![]);
    unfixable.epss = epss("CVE-unfixable", 0.99);
    let mut ignored = fixable("ignored", "GHSA-IGNORED");
    ignored.ignore_mode = Some(IgnoreMode::Permanent);
    let report = AuditReport {
        matches: vec![high, low, unscored, exploited, unfixable],
        ignored: vec![ignored],
        ..AuditReport::default()
    };
    let names = |selection: Selection| -> Vec<String> {
        selection
            .targets(&report)
            .iter()
            .map(|m| m.package.name.to_string())
            .collect()
    };
    assert_eq!(
        names(Selection::All),
        ["high", "low", "unscored", "exploited"]
    );
    assert_eq!(
        names(Selection::MinPercentile(Percentile::new(90.0).unwrap())),
        ["high", "exploited"]
    );
    assert_eq!(
        names(Selection::MinPercentile(Percentile::new(0.0).unwrap())),
        ["high", "low", "exploited"]
    );
}
