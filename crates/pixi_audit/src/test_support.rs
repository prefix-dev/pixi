pub use pixi_audit_test_support::spawn_router;
use reqwest_middleware::ClientWithMiddleware;
use url::Url;

use crate::{
    client::{BasiliskClient, OsvDevClient},
    report::PackageName,
};

fn http_client() -> ClientWithMiddleware {
    reqwest_middleware::ClientBuilder::new(reqwest::Client::new()).build()
}

pub fn basilisk_client(base_url: Url) -> BasiliskClient {
    BasiliskClient::new(http_client(), base_url)
}

pub fn osv_client(base_url: Url) -> OsvDevClient {
    OsvDevClient::new(http_client(), base_url)
}

pub fn conda_name(name: &str) -> PackageName {
    PackageName::conda(name).unwrap()
}

pub fn pypi_name(name: &str) -> PackageName {
    PackageName::pypi(name).unwrap()
}

/// A vulnerability match of `id` in `name` 1.0, with nothing else known.
pub fn vuln_match(name: PackageName, id: &str) -> crate::Match {
    let ecosystem = match name {
        PackageName::Conda(_) => crate::PackageEcosystem::CondaForge,
        PackageName::Pypi(_) => crate::PackageEcosystem::Pypi,
    };
    crate::Match {
        package: crate::PackageId {
            name,
            version: "1.0".to_string(),
            ecosystem,
        },
        environments: vec!["default".to_string()],
        id: id.to_string(),
        aliases: vec![],
        severity: crate::SeverityRating::Unknown,
        cvss_base_score: None,
        fixed_versions: vec![],
        advisories: vec![],
        other_ecosystem_fixes: vec![],
        upstream_releases: vec![],
        match_confidence: crate::MatchConfidence::Unspecified,
        matched_identity: None,
        summary: None,
        url: None,
        epss: vec![],
        kev: vec![],
        risk: crate::RiskScore::NONE,
        ignore_mode: None,
        ignored_cves: vec![],
    }
}

pub fn epss_score(cve: &str, percentile: f64) -> threat_feeds::EpssScore {
    threat_feeds::EpssScore {
        cve: cve.to_string(),
        epss: 0.01,
        percentile,
        date: "2026-12-01".to_string(),
    }
}

pub fn kev_entry(cve: &str) -> threat_feeds::KevEntry {
    threat_feeds::KevEntry {
        cve: cve.to_string(),
        vendor_project: "Vendor".to_string(),
        product: "Product".to_string(),
        vulnerability_name: "Name".to_string(),
        date_added: "2026-08-01".to_string(),
        required_action: "Apply updates".to_string(),
        due_date: "2026-08-22".to_string(),
        known_ransomware_campaign_use: threat_feeds::RansomwareCampaignUse::Unknown,
        notes: String::new(),
    }
}
