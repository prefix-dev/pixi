//! Whether an audit report passes the selected policy. Shared by the normal
//! audit and the final verdict after remediation, so both agree on which
//! vulnerabilities fail.
//!
//! The policy ranks vulnerabilities by their EPSS percentile: the rank of a
//! CVE's predicted exploitation probability among all scored CVEs. It is
//! neither an impact severity nor the probability that a particular project
//! is exploited. Known exploitation, according to CISA's catalog, always
//! fails, whatever the percentile.

use std::{fmt, str::FromStr};

use thiserror::Error;

use crate::{
    report::{AuditReport, Match, PackageEcosystem},
    threat::ThreatSourceStatus,
    vulnerability::Vulnerability,
};

/// An EPSS percentile from 0 to 100.
///
/// EPSS reports percentiles as fractions such as `0.907`. The threshold is
/// converted by shifting its decimal point rather than by dividing, so a
/// threshold of `90.7` compares exactly like the source's `0.907`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Percentile {
    value: f64,
    fraction: f64,
}

/// A value that is not a percentile from 0 to 100.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("'{0}' is not a percentile (expected a number from 0 to 100)")]
pub struct InvalidPercentile(String);

impl Percentile {
    /// The default failure threshold: a product choice favoring broader
    /// review, not a proven safety boundary.
    pub const DEFAULT_FAIL_ON: f64 = 90.0;

    pub fn new(value: f64) -> Result<Self, InvalidPercentile> {
        if !value.is_finite() || !(0.0..=100.0).contains(&value) {
            return Err(InvalidPercentile(value.to_string()));
        }
        // Normalizes -0 to 0.
        let value = value + 0.0;
        // `Display` of an `f64` is its shortest round-tripping decimal, so
        // the exponent moves the decimal point without arithmetic.
        let fraction = format!("{value}e-2")
            .parse()
            .expect("a finite decimal with an exponent parses");
        Ok(Self { value, fraction })
    }

    /// The percentile from 0 to 100, as configured.
    pub fn value(self) -> f64 {
        self.value
    }

    /// Whether `fraction`, a percentile as EPSS reports it (0.0-1.0), is at
    /// or above this one.
    pub fn is_met_by(self, fraction: f64) -> bool {
        fraction >= self.fraction
    }
}

impl Default for Percentile {
    fn default() -> Self {
        Self::new(Self::DEFAULT_FAIL_ON).expect("the default is a percentile")
    }
}

impl fmt::Display for Percentile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.value)
    }
}

impl FromStr for Percentile {
    type Err = InvalidPercentile;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidPercentile(s.to_string());
        let value: f64 = s.trim().parse().map_err(|_| invalid())?;
        Self::new(value).map_err(|_| invalid())
    }
}

/// A threat-data source the policy depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreatSource {
    Epss,
    Kev,
}

impl fmt::Display for ThreatSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ThreatSource::Epss => "EPSS scores",
            ThreatSource::Kev => "the CISA KEV catalog",
        })
    }
}

/// The parts of the policy applied after ignore rules: which remaining
/// vulnerabilities fail the audit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Policy {
    /// Fail for vulnerabilities at or above this EPSS percentile.
    pub fail_on_percentile: Percentile,
    /// Ecosystems whose matches are reported without failing the audit.
    pub warn_only: Vec<PackageEcosystem>,
}

/// What a report means for the policy. Counts are distinct vulnerabilities,
/// not packages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evaluation {
    /// Vulnerabilities that fail the policy.
    pub failing: usize,
    /// Vulnerabilities that could fail the policy but have no EPSS
    /// percentile and are not known exploited. They warn rather than fail.
    pub unscored: usize,
    /// Sources whose data the policy needed but which could not be loaded.
    /// The audit is incomplete and fails.
    pub incomplete: Vec<ThreatSource>,
}

impl Evaluation {
    pub fn passes(&self) -> bool {
        self.failing == 0 && self.incomplete.is_empty()
    }
}

impl Policy {
    /// Whether matches in this package's ecosystem can fail the audit.
    fn eligible(&self, vuln_match: &Match) -> bool {
        !self.warn_only.contains(&vuln_match.package.ecosystem)
    }

    /// Whether `vuln_match` fails the audit through any CVE no ignore rule
    /// covers.
    pub fn fails_match(&self, vuln_match: &Match) -> bool {
        self.fails_for(vuln_match, |cve| !vuln_match.ignores_cve(cve))
    }

    fn fails_for(&self, m: &Match, applies: impl Fn(&str) -> bool) -> bool {
        self.eligible(m)
            && (m.kev.iter().any(|entry| applies(&entry.cve))
                || m.epss.iter().any(|score| {
                    applies(&score.cve) && self.fail_on_percentile.is_met_by(score.percentile)
                }))
    }

    /// Whether `vulnerability` fails the audit: it is severe and affects a
    /// package that no ignore rule covers outside the warning-only
    /// ecosystems.
    pub fn fails(&self, vulnerability: &Vulnerability<'_>) -> bool {
        vulnerability
            .active
            .iter()
            .any(|m| self.fails_entry(vulnerability, m))
    }

    /// Evaluate this vulnerability for one of its active package entries.
    /// A match may name several CVEs with different threat data.
    pub fn fails_entry(&self, vulnerability: &Vulnerability<'_>, active: &Match) -> bool {
        // Basilisk and the PyPI feeds can have different snapshots for the
        // same CVE. A warning-only or accepted entry must not fail another.
        self.fails_for(active, |cve| {
            cve.eq_ignore_ascii_case(vulnerability.id.as_str())
        })
    }

    /// Whether the percentile of `vulnerability` is at or above the threshold.
    pub fn meets_threshold(&self, vulnerability: &Vulnerability<'_>) -> bool {
        vulnerability
            .percentile()
            .is_some_and(|p| self.fail_on_percentile.is_met_by(p))
    }

    pub fn evaluate(&self, report: &AuditReport) -> Evaluation {
        let mut evaluation = Evaluation::default();
        let mut needs_threat_data = false;
        for vulnerability in report.vulnerabilities() {
            if !vulnerability.active.iter().any(|m| self.eligible(m)) {
                continue;
            }
            needs_threat_data |= vulnerability.id.is_cve()
                && vulnerability
                    .active
                    .iter()
                    .any(|m| m.package.ecosystem == PackageEcosystem::Pypi && self.eligible(m));
            if self.fails(&vulnerability) {
                evaluation.failing += 1;
            } else if vulnerability.epss.is_none() {
                evaluation.unscored += 1;
            }
        }
        if needs_threat_data {
            for (source, status) in [
                (ThreatSource::Epss, &report.threat_data.epss),
                (ThreatSource::Kev, &report.threat_data.kev),
            ] {
                if !matches!(status, ThreatSourceStatus::Loaded { .. }) {
                    evaluation.incomplete.push(source);
                }
            }
        }
        evaluation
    }
}

#[cfg(test)]
mod tests;
