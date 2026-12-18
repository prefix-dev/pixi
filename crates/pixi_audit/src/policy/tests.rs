use super::*;
use crate::{
    IgnoreMode,
    test_support::{conda_name, epss_score, kev_entry, pypi_name, vuln_match},
    threat::ThreatDataStatus,
};

fn loaded() -> ThreatDataStatus {
    ThreatDataStatus {
        epss: ThreatSourceStatus::Loaded { date: None },
        kev: ThreatSourceStatus::Loaded { date: None },
    }
}

fn scored(name: &str, cve: &str, percentile: f64) -> Match {
    let mut m = vuln_match(conda_name(name), cve);
    m.epss = vec![epss_score(cve, percentile)];
    m
}

fn report(matches: Vec<Match>) -> AuditReport {
    AuditReport {
        matches,
        threat_data: loaded(),
        ..AuditReport::default()
    }
}

fn percentile(value: f64) -> Policy {
    Policy {
        fail_on_percentile: Percentile::new(value).unwrap(),
        ..Policy::default()
    }
}

#[test]
fn percentiles_parse_strictly() {
    assert_eq!(Percentile::default().to_string(), "90");
    assert_eq!("99.5".parse::<Percentile>().unwrap().value(), 99.5);
    for invalid in ["-1", "100.1", "nan", "inf", "ninety", ""] {
        assert_eq!(
            invalid.parse::<Percentile>().unwrap_err().to_string(),
            format!("'{invalid}' is not a percentile (expected a number from 0 to 100)")
        );
    }
}

#[test]
fn thresholds_compare_exactly_with_the_source_values() {
    // 0.29 * 100 is 28.999999999999996 in floating point; the threshold
    // must still be met by the source's 0.29.
    let policy = percentile(29.0);
    assert_eq!(
        policy
            .evaluate(&report(vec![scored("a", "CVE-1", 0.29)]))
            .failing,
        1
    );
    let policy = percentile(90.7);
    assert_eq!(
        policy
            .evaluate(&report(vec![scored("a", "CVE-1", 0.907)]))
            .failing,
        1
    );
    assert_eq!(
        policy
            .evaluate(&report(vec![scored("a", "CVE-1", 0.90699)]))
            .failing,
        0
    );
}

#[test]
fn the_default_fails_at_the_90th_percentile_and_known_exploitation() {
    let policy = Policy::default();
    let at = scored("a", "CVE-1", 0.9);
    let below = scored("b", "CVE-2", 0.89999);
    let mut exploited = scored("c", "CVE-3", 0.01);
    exploited.kev = vec![kev_entry("CVE-3")];
    assert_eq!(
        policy.evaluate(&report(vec![at, below, exploited.clone()])),
        Evaluation {
            failing: 2,
            ..Evaluation::default()
        }
    );
    // A threshold never exempts known exploitation.
    assert_eq!(
        percentile(100.0).evaluate(&report(vec![exploited])).failing,
        1
    );
}

#[test]
fn unscored_vulnerabilities_warn_unless_known_exploited() {
    let policy = Policy::default();
    let unscored = vuln_match(conda_name("a"), "CVE-1");
    let advisory = vuln_match(conda_name("b"), "GHSA-1");
    let mut exploited = vuln_match(conda_name("c"), "CVE-2");
    exploited.kev = vec![kev_entry("CVE-2")];
    assert_eq!(
        policy.evaluate(&report(vec![unscored, advisory, exploited])),
        Evaluation {
            failing: 1,
            unscored: 2,
            incomplete: vec![],
        }
    );
}

#[test]
fn missing_threat_data_leaves_the_audit_incomplete_only_when_needed() {
    let policy = Policy::default();
    let mut failed = report(vec![vuln_match(pypi_name("a"), "CVE-1")]);
    failed.threat_data.epss = ThreatSourceStatus::Failed {
        error: "boom".to_string(),
    };
    let evaluation = policy.evaluate(&failed);
    assert_eq!(evaluation.incomplete, [ThreatSource::Epss]);
    assert!(!evaluation.passes());

    // Advisories without a CVE do not need the feeds.
    failed.matches = vec![vuln_match(conda_name("a"), "GHSA-1")];
    assert!(policy.evaluate(&failed).passes());

    // Neither does an empty report or one whose findings cannot fail.
    failed.matches = vec![];
    assert!(policy.evaluate(&failed).passes());
    let warn_only = Policy {
        warn_only: vec![PackageEcosystem::Pypi],
        ..Policy::default()
    };
    failed.matches = vec![
        vuln_match(conda_name("a"), "CVE-1"),
        vuln_match(pypi_name("b"), "CVE-2"),
    ];
    assert!(warn_only.evaluate(&failed).passes());
}

#[test]
fn warning_only_ecosystems_and_ignored_scopes_never_fail() {
    let policy = Policy {
        warn_only: vec![PackageEcosystem::Pypi],
        ..Policy::default()
    };
    let mut pypi = vuln_match(pypi_name("requests"), "CVE-1");
    pypi.epss = vec![epss_score("CVE-1", 0.99)];
    assert!(policy.evaluate(&report(vec![pypi.clone()])).passes());
    let mixed = report(vec![scored("openssl", "CVE-1", 0.4), pypi.clone()]);
    assert_eq!(mixed.vulnerabilities()[0].percentile(), Some(0.99));
    assert!(policy.evaluate(&mixed).passes());
    assert!(!Policy::default().evaluate(&mixed).passes());

    // The same CVE in a conda-forge package fails, even though its PyPI
    // scope only warns.
    let conda = scored("openssl", "CVE-1", 0.99);
    assert_eq!(
        policy.evaluate(&report(vec![pypi, conda.clone()])).failing,
        1
    );

    let mut ignored = conda;
    ignored.ignore_mode = Some(IgnoreMode::Permanent);
    let mut only_ignored = report(vec![]);
    only_ignored.ignored = vec![ignored];
    assert!(Policy::default().evaluate(&only_ignored).passes());
}
