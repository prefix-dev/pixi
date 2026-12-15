use pixi_audit::{
    AuditSummary, EpssScore, IgnoreMode, KevEntry, Match, MatchConfidence, PackageEcosystem,
    PackageName, RansomwareCampaignUse, RiskScore, SeverityRating, ThreatDataStatus,
    ThreatSourceStatus,
};

use super::*;

fn finding(name: PackageName, version: &str, id: &str) -> Match {
    let ecosystem = match name {
        PackageName::Conda(_) => PackageEcosystem::CondaForge,
        PackageName::Pypi(_) => PackageEcosystem::Pypi,
    };
    Match {
        package: PackageId {
            name,
            version: version.to_string(),
            ecosystem,
        },
        environments: vec!["default".to_string()],
        id: id.to_string(),
        aliases: vec![],
        severity: SeverityRating::High,
        cvss_base_score: None,
        fixed_versions: vec![],
        advisories: vec![],
        other_ecosystem_fixes: vec![],
        upstream_releases: vec![],
        match_confidence: MatchConfidence::Evaluated,
        matched_identity: None,
        summary: None,
        url: Some(format!("https://basilisk.prefix.dev/advisories/{id}")),
        epss: vec![],
        kev: vec![],
        risk: RiskScore::NONE,
        ignore_mode: None,
        ignored_cves: vec![],
    }
}

fn conda(name: &str) -> PackageName {
    PackageName::conda(name).expect("valid name")
}

fn pypi(name: &str) -> PackageName {
    PackageName::pypi(name).expect("valid name")
}

fn epss(cve: &str, percentile: f64) -> EpssScore {
    EpssScore {
        cve: cve.to_string(),
        epss: 0.5,
        percentile,
        date: "2026-12-01".to_string(),
    }
}

fn kev(cve: &str) -> KevEntry {
    KevEntry {
        cve: cve.to_string(),
        vendor_project: String::new(),
        product: String::new(),
        vulnerability_name: String::new(),
        date_added: String::new(),
        required_action: String::new(),
        due_date: String::new(),
        known_ransomware_campaign_use: RansomwareCampaignUse::Unknown,
        notes: String::new(),
    }
}

/// Known exploited, scored at and below the threshold, unscored, a
/// no-CVE advisory, a CVE in several packages and ecosystems, a partially
/// ignored CVE, and a package that is not audited.
fn report() -> AuditReport {
    let mut exploited = finding(conda("xz"), "5.6.0", "CVE-2024-3094");
    exploited.epss = vec![epss("CVE-2024-3094", 0.99999)];
    exploited.kev = vec![kev("CVE-2024-3094")];
    exploited.fixed_versions = vec!["5.6.2".to_string()];

    let shared = |name, version: &str| {
        let mut m = finding(name, version, "BSLK-OPENSSL");
        m.aliases = vec!["CVE-2023-0464".to_string()];
        m.epss = vec![epss("CVE-2023-0464", 0.9)];
        m
    };
    let mut fixed_openssl = shared(conda("openssl"), "3.1.0");
    fixed_openssl.fixed_versions = vec!["3.1.1".to_string()];
    let pypi_openssl = shared(pypi("openssl"), "3.0.8");
    let libssl = shared(conda("libssl-with-a-rather-long-package-name"), "1.1.1w");
    let mut ignored = shared(conda("openssl-legacy"), "1.0.2");
    ignored.ignore_mode = Some(IgnoreMode::Permanent);

    let mut below = finding(conda("zlib"), "1.3", "CVE-2023-45853");
    below.epss = vec![epss("CVE-2023-45853", 0.89999)];
    let unscored = finding(conda("libxml2"), "2.12.0", "CVE-2026-9999");
    let mut advisory = finding(pypi("requests"), "2.31.0", "GHSA-9wx4-h78v-vm56");
    advisory.url = Some("https://github.com/advisories/GHSA-9wx4-h78v-vm56".to_string());

    AuditReport {
        matches: vec![
            exploited,
            fixed_openssl,
            pypi_openssl,
            libssl,
            below,
            unscored,
            advisory,
        ],
        ignored: vec![ignored],
        not_audited: vec![AuditPackage {
            name: conda("samtools"),
            version: Some("1.19".to_string()),
            ecosystem: PackageEcosystem::Other("bioconda".to_string()),
            environments: vec!["default".to_string()],
        }],
        summary: AuditSummary {
            audited: 8,
            vulnerable: 7,
            ignored: 1,
            not_audited: 1,
        },
        threat_data: ThreatDataStatus {
            epss: ThreatSourceStatus::Loaded { date: None },
            kev: ThreatSourceStatus::Loaded { date: None },
        },
        ..AuditReport::default()
    }
}

fn options(width: usize) -> Options {
    Options {
        lock_file: "pixi.lock".to_string(),
        width,
        colors: false,
        hyperlinks: false,
        full: false,
    }
}

/// Renders plain text and checks that every line except a printed URL fits.
fn rendered(report: &AuditReport, options: &Options) -> String {
    let text = render(report, &Policy::default(), options);
    for line in text.lines() {
        assert!(
            width(line) <= options.width || line.contains("https://"),
            "line exceeds {} columns: {line:?}",
            options.width
        );
    }
    text
}

#[test]
fn renders_one_row_per_vulnerability_at_80_columns() {
    insta::assert_snapshot!(rendered(&report(), &options(80)), @"
    5 vulnerabilities in 8 packages · 1 exploited in the wild
    pixi.lock: 8 packages audited, 1 not audited
      Not audited: samtools 1.19 (bioconda)

    CVE-2024-3094  Exploited in the wild
      Affected packages:
        xz 5.6.0
      EPSS percentile: 99.9
      Fix: Available
      Details: https://basilisk.prefix.dev/advisories/CVE-2024-3094

    CVE-2023-0464
      Affected packages:
        libssl-with-a-rather-long-package-name 1.1.1w
        openssl 3.0.8 (PyPI)
        openssl 3.1.0 (conda-forge)
        openssl-legacy 1.0.2 (Accepted)
      EPSS percentile: 90.0
      Fix: Partial
      Details: https://basilisk.prefix.dev/advisories/BSLK-OPENSSL

    CVE-2023-45853
      Affected packages:
        zlib 1.3
      EPSS percentile: 89.9
      Fix: No known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2023-45853

    CVE-2026-9999
      Affected packages:
        libxml2 2.12.0
      EPSS percentile: Unknown
      Fix: No known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2026-9999

    GHSA-9wx4-h78v-vm56
      Affected packages:
        requests 2.31.0
      EPSS percentile: Unknown
      Fix: No known fix
      Details: https://github.com/advisories/GHSA-9wx4-h78v-vm56

    EPSS percentile: how likely the CVE is to be exploited, ranked against all CVEs.
    95 means more likely than 95% of them. It is not a severity.

    Next steps:
    • 2 vulnerabilities have a reported fix. To try updating the lock file, run:
      pixi audit fix

    • 1 policy failure has no known fix. To review whether to accept the risk, run:
      pixi audit accept

    ✘ 2 vulnerabilities fail the audit policy
      help: the policy fails if exploited in the wild or EPSS percentile ≥ 90.
    ");
}

#[test]
fn wide_terminals_keep_headers_on_one_line() {
    insta::assert_snapshot!(rendered(&report(), &options(120)), @"
    5 vulnerabilities in 8 packages · 1 exploited in the wild
    pixi.lock: 8 packages audited, 1 not audited
      Not audited: samtools 1.19 (bioconda)

    Vulnerability        Affected packages                              EPSS percentile  Fix
    CVE-2024-3094        xz 5.6.0                                                  99.9  Available     Exploited in the wild
    CVE-2023-0464        libssl-with-a-rather-long-package-name 1.1.1w             90.0  Partial
                         openssl 3.0.8 (PyPI)
                         openssl 3.1.0 (conda-forge)
                         openssl-legacy 1.0.2 (Accepted)
    CVE-2023-45853       zlib 1.3                                                  89.9  No known fix
    CVE-2026-9999        libxml2 2.12.0                                         Unknown  No known fix
    GHSA-9wx4-h78v-vm56  requests 2.31.0                                        Unknown  No known fix

    Details:
      CVE-2024-3094        https://basilisk.prefix.dev/advisories/CVE-2024-3094
      CVE-2023-0464        https://basilisk.prefix.dev/advisories/BSLK-OPENSSL
      CVE-2023-45853       https://basilisk.prefix.dev/advisories/CVE-2023-45853
      CVE-2026-9999        https://basilisk.prefix.dev/advisories/CVE-2026-9999
      GHSA-9wx4-h78v-vm56  https://github.com/advisories/GHSA-9wx4-h78v-vm56

    EPSS percentile: how likely the CVE is to be exploited, ranked against all CVEs. 95 means more likely than 95% of them.
    It is not a severity.

    Next steps:
    • 2 vulnerabilities have a reported fix. To try updating the lock file, run:
      pixi audit fix

    • 1 policy failure has no known fix. To review whether to accept the risk, run:
      pixi audit accept

    ✘ 2 vulnerabilities fail the audit policy
      help: the policy fails if exploited in the wild or EPSS percentile ≥ 90.
    ");
}

#[test]
fn narrow_terminals_wrap_and_then_stack() {
    insta::assert_snapshot!(rendered(&report(), &options(60)), @"
    5 vulnerabilities in 8 packages · 1 exploited in the wild
    pixi.lock: 8 packages audited, 1 not audited
      Not audited: samtools 1.19 (bioconda)

    CVE-2024-3094  Exploited in the wild
      Affected packages:
        xz 5.6.0
      EPSS percentile: 99.9
      Fix: Available
      Details: https://basilisk.prefix.dev/advisories/CVE-2024-3094

    CVE-2023-0464
      Affected packages:
        libssl-with-a-rather-long-package-name 1.1.1w
        openssl 3.0.8 (PyPI)
        openssl 3.1.0 (conda-forge)
        openssl-legacy 1.0.2 (Accepted)
      EPSS percentile: 90.0
      Fix: Partial
      Details: https://basilisk.prefix.dev/advisories/BSLK-OPENSSL

    CVE-2023-45853
      Affected packages:
        zlib 1.3
      EPSS percentile: 89.9
      Fix: No known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2023-45853

    CVE-2026-9999
      Affected packages:
        libxml2 2.12.0
      EPSS percentile: Unknown
      Fix: No known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2026-9999

    GHSA-9wx4-h78v-vm56
      Affected packages:
        requests 2.31.0
      EPSS percentile: Unknown
      Fix: No known fix
      Details: https://github.com/advisories/GHSA-9wx4-h78v-vm56

    EPSS percentile: how likely the CVE is to be exploited,
    ranked against all CVEs. 95 means more likely than 95% of
    them. It is not a severity.

    Next steps:
    • 2 vulnerabilities have a reported fix. To try updating the
      lock file, run:
      pixi audit fix

    • 1 policy failure has no known fix. To review whether to
      accept the risk, run:
      pixi audit accept

    ✘ 2 vulnerabilities fail the audit policy
      help: the policy fails if exploited in the wild or EPSS
      percentile ≥ 90.
    ");
    insta::assert_snapshot!(rendered(&report(), &options(40)), @"
    5 vulnerabilities in 8 packages · 1
    exploited in the wild
    pixi.lock: 8 packages audited, 1 not
    audited
      Not audited: samtools 1.19 (bioconda)

    CVE-2024-3094  Exploited in the wild
      Affected packages:
        xz 5.6.0
      EPSS percentile: 99.9
      Fix: Available
      Details: https://basilisk.prefix.dev/advisories/CVE-2024-3094

    CVE-2023-0464
      Affected packages:
        libssl-with-a-rather-long-package-na
        me 1.1.1w
        openssl 3.0.8 (PyPI)
        openssl 3.1.0 (conda-forge)
        openssl-legacy 1.0.2 (Accepted)
      EPSS percentile: 90.0
      Fix: Partial
      Details: https://basilisk.prefix.dev/advisories/BSLK-OPENSSL

    CVE-2023-45853
      Affected packages:
        zlib 1.3
      EPSS percentile: 89.9
      Fix: No known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2023-45853

    CVE-2026-9999
      Affected packages:
        libxml2 2.12.0
      EPSS percentile: Unknown
      Fix: No known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2026-9999

    GHSA-9wx4-h78v-vm56
      Affected packages:
        requests 2.31.0
      EPSS percentile: Unknown
      Fix: No known fix
      Details: https://github.com/advisories/GHSA-9wx4-h78v-vm56

    EPSS percentile: how likely the CVE is
    to be exploited, ranked against all
    CVEs. 95 means more likely than 95% of
    them. It is not a severity.

    Next steps:
    • 2 vulnerabilities have a reported fix.
      To try updating the lock file, run:
      pixi audit fix

    • 1 policy failure has no known fix. To
      review whether to accept the risk,
      run:
      pixi audit accept

    ✘ 2 vulnerabilities fail the audit
    policy
      help: the policy fails if exploited in
      the wild or EPSS percentile ≥ 90.
    ");
}

#[test]
fn hyperlinks_and_colors_survive_wrapping() {
    let options = Options {
        colors: true,
        hyperlinks: true,
        ..options(60)
    };
    let text = render(&report(), &Policy::default(), &options);
    let plain = console::strip_ansi_codes(&text);
    assert!(plain.contains("(bioconda)\nOpen CVE links"));
    assert!(!text.contains("Details:"));
    assert!(text.contains("\x1b]8;;https://basilisk.prefix.dev/advisories/CVE-2024-3094\x1b\\"));
    assert!(text.contains("\x1b[31m99.9\x1b[0m"));
    assert!(text.contains("\x1b[33m90.0\x1b[0m"));
    assert!(!text.contains("\x1b[33m89.9"));
    // Escape sequences never count toward the width.
    let plain = console::strip_ansi_codes(&text).to_string();
    for line in plain.lines() {
        let visible = line.replace("]8;;", "");
        assert!(
            width(line) <= 60 || visible.contains("https://"),
            "{line:?}"
        );
    }

    // Only advisories without CVEs: the hint names advisory IDs.
    let mut advisories = report();
    advisories.matches.retain(|m| m.id.starts_with("GHSA"));
    advisories.ignored.clear();
    let text = render(&advisories, &Policy::default(), &options);
    assert!(text.contains("Open advisory links"));
}

#[test]
fn limits_count_hidden_rows_and_packages_exactly() {
    let mut report = report();
    for index in 0..12 {
        let mut m = finding(
            conda(&format!("pkg{index:02}")),
            "1.0",
            &format!("CVE-2020-{index:04}"),
        );
        m.epss = vec![epss(&format!("CVE-2020-{index:04}"), 0.5)];
        report.matches.push(m);
    }
    // 5 + 12 vulnerabilities; the shown rows list 6 + 5 of 7 + 12 packages.
    let text = rendered(&report, &options(80)).replace('\n', " ");
    assert!(
        text.contains("Showing 10 of 17 vulnerabilities · Show all: pixi audit --full"),
        "{text}"
    );
    assert!(!text.contains("+1 more"));
    let all = rendered(
        &report,
        &Options {
            full: true,
            ..options(80)
        },
    );
    assert!(!all.contains("Showing"));
    assert!(all.contains("CVE-2020-0011"));
    assert!(all.contains("openssl 3.1.0"));
}

#[test]
fn reports_without_vulnerabilities_are_short() {
    let report = AuditReport {
        summary: AuditSummary {
            audited: 3,
            ..AuditSummary::default()
        },
        ..AuditReport::default()
    };
    insta::assert_snapshot!(rendered(&report, &options(80)), @"
    No vulnerabilities found
    pixi.lock: 3 packages audited

    ✔ Audit policy passed
    ");
}

#[test]
fn source_text_cannot_inject_terminal_sequences() {
    let mut report = report();
    report.matches[0].id = "CVE-2024-3094\x1b]8;;https://evil\x07".to_string();
    report.matches[0].url = Some("javascript:alert(1)".to_string());
    let text = render(&report, &Policy::default(), &options(80));
    assert!(!text.contains('\x1b'));
    assert!(!text.contains("javascript:"));
}

#[test]
fn percentiles_show_the_precision_of_the_threshold() {
    let policy = Policy {
        fail_on_percentile: "99.95".parse().expect("valid percentile"),
        ..Policy::default()
    };
    assert_eq!(
        percentile_label(0.99955, policy.fail_on_percentile),
        "99.95"
    );
    assert_eq!(
        percentile_label(0.99949, policy.fail_on_percentile),
        "99.94"
    );
    assert_eq!(
        percentile_label(0.9, Policy::default().fail_on_percentile),
        "90.0"
    );
    assert_eq!(
        percentile_label(1.0, Policy::default().fail_on_percentile),
        "100.0"
    );
}

#[test]
fn all_policy_failures_survive_the_preview_limit() {
    let mut report = AuditReport::default();
    let mut accepted = finding(conda("accepted"), "1", "CVE-1");
    accepted.kev = vec![kev("CVE-1")];
    accepted.ignore_mode = Some(IgnoreMode::UntilFixed);
    report.ignored.push(accepted);
    for i in 0..11 {
        let id = format!("CVE-20{i:02}");
        let mut m = finding(conda("test"), "1", &id);
        m.epss.push(epss(&id, 0.95));
        report.matches.push(m);
        let output = rendered(&report, &options(120));
        for m in &report.matches {
            assert!(output.contains(&m.id));
        }
        assert_eq!(output.contains("Accepted until fixed"), i < 9);
    }
}

#[test]
fn mixed_rows_collapse_only_non_failing_entries() {
    let mut report = AuditReport::default();
    let policy = Policy {
        warn_only: vec![PackageEcosystem::Pypi],
        ..Default::default()
    };
    for i in 0..5 {
        let mut m = finding(conda(&format!("pkg-{i}")), "1", "CVE-1");
        m.kev = vec![kev("CVE-1")];
        report.matches.push(m);
    }
    for i in 0..3 {
        report
            .matches
            .push(finding(pypi(&format!("warn-{i}")), "1", "CVE-1"));
    }
    let v = report.vulnerabilities();
    let row = Row::new(&v[0], &policy, &options(120));
    insta::assert_debug_snapshot!(row.packages.iter().map(|p| &p.text).collect::<Vec<_>>(), @r#"
    [
        "pkg-0 1",
        "pkg-1 1",
        "pkg-2 1",
        "pkg-3 1",
        "pkg-4 1",
        "+3 non-failing entries",
    ]
    "#);
}

#[test]
fn percentile_colors_do_not_follow_the_policy_threshold() {
    let opts = options(120);
    let policy = Policy {
        fail_on_percentile: pixi_audit::Percentile::new(99.0).unwrap(),
        ..Default::default()
    };
    for (fraction, color) in [
        (0.899, None),
        (0.90, Some(33)),
        (0.95, Some(33)),
        (0.951, Some(31)),
    ] {
        let mut m = finding(conda("pkg"), "1", "CVE-1");
        m.epss.push(epss("CVE-1", fraction));
        let report = AuditReport {
            matches: vec![m],
            ..Default::default()
        };
        let row = Row::new(&report.vulnerabilities()[0], &policy, &opts);
        let expected = color.map_or_else(
            || row.percentile.text.clone(),
            |color| format!("\x1b[{color}m{}\x1b[0m", row.percentile.text),
        );
        assert_eq!(row.percentile.render(true, false), expected);
    }
}

#[test]
fn a_missing_feed_is_not_reported_as_passing() {
    let mut report = report();
    for m in report.matches.iter_mut().chain(&mut report.ignored) {
        m.epss.clear();
        m.kev.clear();
    }
    report.threat_data.epss = ThreatSourceStatus::Failed {
        error: "boom".to_string(),
    };
    let text = rendered(&report, &options(120));
    let summary = text
        .split("\n\n")
        .find(|section| section.starts_with('✘'))
        .expect("a failure");
    insta::assert_snapshot!(summary, @"✘ The audit is incomplete: EPSS scores could not be loaded.");
}

#[test]
fn policy_footer_uses_the_effective_threshold_and_warning_only_ecosystems() {
    let policy = Policy {
        fail_on_percentile: pixi_audit::Percentile::new(98.5).unwrap(),
        warn_only: vec![PackageEcosystem::Pypi],
    };
    insta::assert_snapshot!(summary(&report(), &policy, &options(120)).join("\n"), @"
    ✘ 1 vulnerability fails the audit policy
      help: the policy fails if exploited in the wild or EPSS percentile ≥ 98.5. PyPI findings only warn.
    ");
}
