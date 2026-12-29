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
        lock_file: "pixi.lock".to_owned(),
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
    pixi.lock: 8 packages audited, 1 not audited
      Not audited: samtools 1.19 (bioconda)

    Audit: Fails if exploited in the wild or EPSS percentile ≥ 90

      Vulnerability              EPSS  Affected                   Installed  Fix
                           percentile
    ✘ CVE-2024-3094              99.9  xz                         5.6.0      5.6.2
      Exploited in the wild
    ✘ CVE-2023-0464              90.0  libssl-with-a-rather-long  1.1.1w     Unknown
                                       -package-name
                                       openssl (PyPI)             3.0.8      Unknown
                                       openssl (conda-forge)      3.1.0      3.1.1
                                       openssl-legacy (Accepted)  1.0.2      Unknown
      CVE-2023-45853             89.9  zlib                       1.3        Unknown
      CVE-2026-9999           Unknown  libxml2                    2.12.0     Unknown
      GHSA-9wx4-h78v-vm56     Unknown  requests                   2.31.0     Unknown

    5 vulnerabilities in 8 packages

    Details:
      CVE-2024-3094        https://basilisk.prefix.dev/advisories/CVE-2024-3094
      CVE-2023-0464        https://basilisk.prefix.dev/advisories/BSLK-OPENSSL
      CVE-2023-45853       https://basilisk.prefix.dev/advisories/CVE-2023-45853
      CVE-2026-9999        https://basilisk.prefix.dev/advisories/CVE-2026-9999
      GHSA-9wx4-h78v-vm56  https://github.com/advisories/GHSA-9wx4-h78v-vm56

    To try fixing the 2 vulnerabilities with a reported fix:
      pixi audit fix

    To review the 1 policy failure without a known fix:
      pixi audit accept

    ✘ Audit failed: 2 vulnerabilities fail the policy
    ");
}

#[test]
fn exploitation_is_at_the_end_of_the_line_when_it_fits() {
    let text = rendered(&report(), &options(130));
    let table: Vec<&str> = text.lines().skip(5).take(4).collect();
    insta::assert_snapshot!(table.join("\n"), @"
      Vulnerability        EPSS percentile  Affected                                Installed  Fix
    ✘ CVE-2024-3094                   99.9  xz                                      5.6.0      5.6.2    Exploited in the wild
    ✘ CVE-2023-0464                   90.0  libssl-with-a-rather-long-package-name  1.1.1w     Unknown
                                            openssl (PyPI)                          3.0.8      Unknown
    ");
}

#[test]
fn wide_terminals_keep_headers_on_one_line() {
    insta::assert_snapshot!(rendered(&report(), &options(120)), @"
    pixi.lock: 8 packages audited, 1 not audited
      Not audited: samtools 1.19 (bioconda)

    Audit: Fails if exploited in the wild or EPSS percentile ≥ 90

      Vulnerability        EPSS percentile  Affected                                Installed  Fix
    ✘ CVE-2024-3094                   99.9  xz                                      5.6.0      5.6.2
      Exploited in the wild
    ✘ CVE-2023-0464                   90.0  libssl-with-a-rather-long-package-name  1.1.1w     Unknown
                                            openssl (PyPI)                          3.0.8      Unknown
                                            openssl (conda-forge)                   3.1.0      3.1.1
                                            openssl-legacy (Accepted)               1.0.2      Unknown
      CVE-2023-45853                  89.9  zlib                                    1.3        Unknown
      CVE-2026-9999                Unknown  libxml2                                 2.12.0     Unknown
      GHSA-9wx4-h78v-vm56          Unknown  requests                                2.31.0     Unknown

    5 vulnerabilities in 8 packages

    Details:
      CVE-2024-3094        https://basilisk.prefix.dev/advisories/CVE-2024-3094
      CVE-2023-0464        https://basilisk.prefix.dev/advisories/BSLK-OPENSSL
      CVE-2023-45853       https://basilisk.prefix.dev/advisories/CVE-2023-45853
      CVE-2026-9999        https://basilisk.prefix.dev/advisories/CVE-2026-9999
      GHSA-9wx4-h78v-vm56  https://github.com/advisories/GHSA-9wx4-h78v-vm56

    To try fixing the 2 vulnerabilities with a reported fix:
      pixi audit fix

    To review the 1 policy failure without a known fix:
      pixi audit accept

    ✘ Audit failed: 2 vulnerabilities fail the policy
    ");
}

#[test]
fn narrow_terminals_wrap_and_then_stack() {
    insta::assert_snapshot!(rendered(&report(), &options(60)), @"
    pixi.lock: 8 packages audited, 1 not audited
      Not audited: samtools 1.19 (bioconda)

    Audit: Fails if exploited in the wild or EPSS percentile ≥
    90

    ✘ CVE-2024-3094  Exploited in the wild
      EPSS percentile: 99.9
      Affected packages:
        xz 5.6.0, fixed in 5.6.2
      Details: https://basilisk.prefix.dev/advisories/CVE-2024-3094

    ✘ CVE-2023-0464
      EPSS percentile: 90.0
      Affected packages:
        libssl-with-a-rather-long-package-name 1.1.1w, no known
        fix
        openssl 3.0.8 (PyPI), no known fix
        openssl 3.1.0 (conda-forge), fixed in 3.1.1
        openssl-legacy 1.0.2 (Accepted), no known fix
      Details: https://basilisk.prefix.dev/advisories/BSLK-OPENSSL

    CVE-2023-45853
      EPSS percentile: 89.9
      Affected packages:
        zlib 1.3, no known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2023-45853

    CVE-2026-9999
      EPSS percentile: Unknown
      Affected packages:
        libxml2 2.12.0, no known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2026-9999

    GHSA-9wx4-h78v-vm56
      EPSS percentile: Unknown
      Affected packages:
        requests 2.31.0, no known fix
      Details: https://github.com/advisories/GHSA-9wx4-h78v-vm56

    5 vulnerabilities in 8 packages

    To try fixing the 2 vulnerabilities with a reported fix:
      pixi audit fix

    To review the 1 policy failure without a known fix:
      pixi audit accept

    ✘ Audit failed: 2 vulnerabilities fail the policy
    ");
    insta::assert_snapshot!(rendered(&report(), &options(40)), @"
    pixi.lock: 8 packages audited, 1 not
    audited
      Not audited: samtools 1.19 (bioconda)

    Audit: Fails if exploited in the wild or
    EPSS percentile ≥ 90

    ✘ CVE-2024-3094  Exploited in the wild
      EPSS percentile: 99.9
      Affected packages:
        xz 5.6.0, fixed in 5.6.2
      Details: https://basilisk.prefix.dev/advisories/CVE-2024-3094

    ✘ CVE-2023-0464
      EPSS percentile: 90.0
      Affected packages:
        libssl-with-a-rather-long-package-na
        me 1.1.1w, no known fix
        openssl 3.0.8 (PyPI), no known fix
        openssl 3.1.0 (conda-forge), fixed
        in 3.1.1
        openssl-legacy 1.0.2 (Accepted), no
        known fix
      Details: https://basilisk.prefix.dev/advisories/BSLK-OPENSSL

    CVE-2023-45853
      EPSS percentile: 89.9
      Affected packages:
        zlib 1.3, no known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2023-45853

    CVE-2026-9999
      EPSS percentile: Unknown
      Affected packages:
        libxml2 2.12.0, no known fix
      Details: https://basilisk.prefix.dev/advisories/CVE-2026-9999

    GHSA-9wx4-h78v-vm56
      EPSS percentile: Unknown
      Affected packages:
        requests 2.31.0, no known fix
      Details: https://github.com/advisories/GHSA-9wx4-h78v-vm56

    5 vulnerabilities in 8 packages

    To try fixing the 2 vulnerabilities with
    a reported fix:
      pixi audit fix

    To review the 1 policy failure without a
    known fix:
      pixi audit accept

    ✘ Audit failed: 2 vulnerabilities fail
    the policy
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
    assert!(!text.contains("Details:"));
    assert!(text.contains("\x1b]8;;https://basilisk.prefix.dev/advisories/CVE-2024-3094\x1b\\"));
    assert!(text.contains("\x1b[31m99.9\x1b[0m"));
    assert!(text.contains("\x1b[31m90.0\x1b[0m"));
    assert!(!text.contains("\x1b[31m89.9"));
    assert!(text.contains(&format!("\x1b]8;;{EPSS_PERCENTILE_URL}\x1b\\")));
    // Escape sequences never count toward the width.
    let plain = console::strip_ansi_codes(&text).to_string();
    for line in plain.lines() {
        let visible = line.replace("]8;;", "");
        assert!(
            width(line) <= 60 || visible.contains("https://"),
            "{line:?}"
        );
    }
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
        text.contains(
            "Showing 10 of 17 vulnerabilities in 20 packages, to show all: pixi audit --full"
        ),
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
    assert!(all.contains("openssl (conda-forge)"));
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
    pixi.lock: 3 packages audited

    Audit: Fails if exploited in the wild or EPSS percentile ≥ 90

    ✔ Audit passed: no known vulnerabilities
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
    insta::assert_debug_snapshot!(row.package_labels().into_iter().map(|p| p.text).collect::<Vec<_>>(), @r#"
    [
        "pkg-0 1, no known fix",
        "pkg-1 1, no known fix",
        "pkg-2 1, no known fix",
        "pkg-3 1, no known fix",
        "pkg-4 1, no known fix",
        "+3 non-failing entries",
    ]
    "#);
}

#[test]
fn percentiles_are_red_only_when_they_fail_the_policy() {
    let opts = options(120);
    let policy = Policy {
        fail_on_percentile: pixi_audit::Percentile::new(95.0).unwrap(),
        ..Default::default()
    };
    for (fraction, accepted, red) in [
        (0.949, false, false),
        (0.95, false, true),
        (0.99, false, true),
        (0.99, true, false),
    ] {
        let mut m = finding(conda("pkg"), "1", "CVE-1");
        m.epss.push(epss("CVE-1", fraction));
        let report = if accepted {
            m.ignore_mode = Some(IgnoreMode::Permanent);
            AuditReport {
                ignored: vec![m],
                ..Default::default()
            }
        } else {
            AuditReport {
                matches: vec![m],
                ..Default::default()
            }
        };
        let row = Row::new(&report.vulnerabilities()[0], &policy, &opts);
        let expected = if red {
            format!("\x1b[31m{}\x1b[0m", row.percentile.text)
        } else {
            row.percentile.text.clone()
        };
        assert_eq!(row.percentile.render(true, false), expected);
        assert_eq!(row.failing, red);
    }
}

#[test]
fn unknown_values_are_dimmed() {
    let opts = options(120);
    let policy = Policy::default();
    for (fixed_versions, expected) in [
        (vec![], "\x1b[2mUnknown\x1b[0m"),
        (vec!["2".to_owned()], "2"),
    ] {
        let mut m = finding(conda("pkg"), "1", "CVE-1");
        m.fixed_versions = fixed_versions;
        let report = AuditReport {
            matches: vec![m],
            ..Default::default()
        };
        let row = Row::new(&report.vulnerabilities()[0], &policy, &opts);
        assert_eq!(
            row.packages[0].fixed_in_cell().render(true, false),
            expected
        );
    }

    let mut m = finding(conda("pkg"), "1", "CVE-1");
    m.epss.clear();
    let report = AuditReport {
        matches: vec![m],
        ..Default::default()
    };
    let row = Row::new(&report.vulnerabilities()[0], &policy, &opts);
    assert_eq!(row.percentile.render(true, false), "\x1b[2mUnknown\x1b[0m");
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
    insta::assert_snapshot!(summary, @"✘ Audit incomplete: EPSS scores could not be loaded");
}

#[test]
fn policy_line_uses_the_effective_threshold_and_warning_only_ecosystems() {
    let policy = Policy {
        fail_on_percentile: pixi_audit::Percentile::new(98.5).unwrap(),
        warn_only: vec![PackageEcosystem::Pypi],
    };
    insta::assert_snapshot!(policy_line(&policy, &options(120)).join("\n"), @"Audit: Fails if exploited in the wild or EPSS percentile ≥ 98.5, PyPI findings only warn");
    insta::assert_snapshot!(result(&report(), &policy, false, &options(120)).join("\n"), @"✘ Audit failed: 1 vulnerability fails the policy");
}

#[test]
fn passing_reports_have_no_failure_markers() {
    let mut below = finding(conda("zlib"), "1.3", "CVE-2023-45853");
    below.epss = vec![epss("CVE-2023-45853", 0.5)];
    let report = AuditReport {
        matches: vec![below],
        summary: AuditSummary {
            audited: 3,
            vulnerable: 1,
            ..AuditSummary::default()
        },
        ..AuditReport::default()
    };
    insta::assert_snapshot!(rendered(&report, &options(80)), @"
    pixi.lock: 3 packages audited

    Audit: Fails if exploited in the wild or EPSS percentile ≥ 90

    Vulnerability    EPSS percentile  Affected  Installed  Fix
    CVE-2023-45853              50.0  zlib      1.3        Unknown

    1 vulnerability in 1 package

    Details:
      CVE-2023-45853  https://basilisk.prefix.dev/advisories/CVE-2023-45853

    ✔ Audit passed
    ");
}
