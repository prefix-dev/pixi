//! Labels shared by every report format, and the formats themselves.

use pixi_audit::{
    CondaForgeBuild, EpssScore, FixAvailability, KevEntry, Match, MatchConfidence,
    OtherEcosystemFix, PackageEcosystem, Percentile, RansomwareCampaignUse, RiskScore,
    UpstreamRelease,
};

pub(super) mod annotations;
pub(super) mod human;
pub(super) mod sarif;
pub(super) mod text;

pub(super) fn count(number: usize, singular: &str, plural: &str) -> String {
    format!("{number} {}", if number == 1 { singular } else { plural })
}

/// An EPSS percentile, reported as a fraction, from 0 to 100 with at least
/// one decimal, or as many as `threshold` has. Digits are truncated rather
/// than rounded, so the label never shows a percentile reaching a threshold
/// the value does not reach, nor one below a threshold it reaches.
pub(super) fn percentile_label(fraction: f64, threshold: Percentile) -> String {
    let threshold = threshold.to_string();
    let decimals = threshold
        .split_once('.')
        .map_or(1, |(_, decimals)| decimals.len().max(1));
    // `Display` of an `f64` is its exact shortest decimal without exponent.
    let text = format!("{}", fraction.clamp(0.0, 1.0));
    let (integer, fraction_digits) = text.split_once('.').unwrap_or((&text, ""));
    let digits: String = fraction_digits
        .chars()
        .chain(std::iter::repeat('0'))
        .take(2 + decimals)
        .collect();
    let whole = integer.parse::<u32>().unwrap_or(0) * 100 + digits[..2].parse::<u32>().unwrap_or(0);
    format!("{whole}.{}", &digits[2..])
}

/// The risk score with one decimal, `< 0.1` below that, or `None` when
/// there is no threat data behind it.
pub(super) fn risk_label(risk: RiskScore) -> Option<String> {
    let value = risk.value();
    if value == 0.0 {
        None
    } else if value < 0.1 {
        Some("< 0.1".to_string())
    } else {
        Some(format!("{value:.1}"))
    }
}

/// EPSS probability followed by percentile, for SARIF.
pub(super) fn epss_probability_first_label(epss: &[EpssScore]) -> Option<String> {
    let score = highest_epss(epss)?;
    Some(format!(
        "{} (percentile {})",
        probability(score),
        percentile_label(score.percentile, Percentile::default())
    ))
}

fn probability(score: &EpssScore) -> String {
    let probability = score.epss * 100.0;
    if probability < 0.1 {
        "< 0.1%".to_string()
    } else {
        format!("{probability:.1}%")
    }
}

fn highest_epss(epss: &[EpssScore]) -> Option<&EpssScore> {
    epss.iter()
        .max_by(|left, right| left.epss.total_cmp(&right.epss))
}

/// `kev`, or `kev, ransomware` when any entry reports ransomware use.
pub(super) fn kev_label(entries: &[KevEntry]) -> Option<&'static str> {
    if entries.is_empty() {
        return None;
    }
    let ransomware = entries
        .iter()
        .any(|entry| entry.known_ransomware_campaign_use == RansomwareCampaignUse::Known);
    Some(if ransomware { "kev, ransomware" } else { "kev" })
}

/// The match confidence as the Confidence column shows it.
pub(super) fn confidence_label(confidence: MatchConfidence) -> Option<&'static str> {
    match confidence {
        MatchConfidence::Evaluated => Some("affects version"),
        MatchConfidence::Unevaluated => Some("version not checked"),
        MatchConfidence::VersionUnbounded => Some("no version limits"),
        MatchConfidence::Unspecified => None,
    }
}

/// Describes the advisory's version match in human-readable output.
pub(super) fn confidence_note(vuln_match: &Match) -> Option<&'static str> {
    match vuln_match.match_confidence {
        MatchConfidence::VersionUnbounded => Some("confidence: no version limits"),
        MatchConfidence::Unevaluated => Some("confidence: version not checked"),
        MatchConfidence::Evaluated => Some("confidence: affects version"),
        MatchConfidence::Unspecified
            if vuln_match.package.ecosystem == PackageEcosystem::CondaForge =>
        {
            Some("match details unavailable")
        }
        MatchConfidence::Unspecified => None,
    }
}

/// Every fix outside the audited ecosystem spelled out, `; `-separated.
fn describe_fixes_elsewhere(vuln_match: &Match) -> String {
    vuln_match
        .other_ecosystem_fixes
        .iter()
        .map(|fix: &OtherEcosystemFix| format!("{} on {}", fix.version, fix.ecosystem))
        .chain(
            vuln_match
                .upstream_releases
                .iter()
                .map(describe_upstream_release),
        )
        .collect::<Vec<_>>()
        .join("; ")
}

fn describe_upstream_release(release: &UpstreamRelease) -> String {
    match release.conda_forge_build {
        CondaForgeBuild::Missing => {
            format!(
                "{} released upstream, no conda-forge build",
                release.version
            )
        }
        CondaForgeBuild::Unknown => format!(
            "{} released upstream, conda-forge build unconfirmed",
            release.version
        ),
        CondaForgeBuild::Available => format!("{} released upstream", release.version),
    }
}

/// `fixed in 3.1.1`, `fix released elsewhere: ...`, or
/// `no known fixed version`.
pub(super) fn fix_summary(vuln_match: &Match) -> String {
    match vuln_match.fix_availability() {
        FixAvailability::Available => {
            format!("fixed in {}", vuln_match.fixed_versions.join(", "))
        }
        FixAvailability::ElsewhereOnly => format!(
            "fix released elsewhere: {}",
            describe_fixes_elsewhere(vuln_match)
        ),
        FixAvailability::None => "no known fixed version".to_string(),
    }
}
