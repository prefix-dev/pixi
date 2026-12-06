//! `pixi audit explain`: how to read and act on an audit report. The text is
//! static, so it needs no workspace, credentials, or network.

use clap::Parser;

/// Explain how to read and act on `pixi audit` reports.
///
/// Prints a static explanation; it does not run an audit.
#[derive(Debug, Parser)]
pub struct Args {}

pub(super) const EXPLANATION: &str = "\
How to read `pixi audit`

Each row is one vulnerability: a CVE, or an advisory ID when no CVE exists.
A CVE that affects several packages, environments, or platforms appears
once, with its affected packages and their locked versions.

EPSS percentile
  The rank of the CVE's predicted probability of exploitation in the next
  30 days among all CVEs that EPSS scores. A percentile of 95 means the CVE
  is predicted more likely to be exploited than 95% of scored CVEs. It is
  neither the impact or severity of the vulnerability nor the probability
  that your project is exploited. A low percentile does not mean safe.
  Unknown means EPSS has no score, for example for advisories without a CVE.

Exploited in the wild
  CISA's Known Exploited Vulnerabilities catalog lists the CVE as exploited
  in the wild. Shown in red and always listed first.

Order and limits
  Known exploited vulnerabilities come first, then the highest percentile;
  Unknown comes last. Every failing vulnerability and package is shown. Other
  findings fill the preview to ten, and non-failing packages may be collapsed. `pixi audit --all`
  shows everything. Hidden rows count toward the result like shown ones.

Colors and links
  Percentiles above 95 are red; 90 through 95 are amber. Where the
  terminal supports links, use its link shortcut on an underlined ID;
  otherwise the report prints the links. Basilisk and the linked advisories
  describe a vulnerability in general. `pixi audit --all` and the JSON and
  SARIF formats show which packages, versions, and environments of this
  workspace it affects.

Fix
  Available: every affected package has a newer fixed release in its own
  ecosystem. Partial: only some do. No known fix: none do; a fix may exist
  upstream or in another ecosystem, which pixi cannot install. A reported
  fix does not mean the manifest allows the upgrade.

Policy and exit status
  The audit fails for vulnerabilities at or above the EPSS percentile of
  `fail-on-percentile` in `[workspace.audit]` or `--fail-on-percentile`
  (90 by default), and for known exploited vulnerabilities whatever the
  threshold. The default is a choice favoring broader review, not a proven
  safety boundary. Unknown percentiles warn rather than fail. Ignored
  vulnerabilities and warning-only ecosystems never fail the audit.

  The audit needs the vulnerability databases, and, when a vulnerability
  has a CVE, the EPSS and CISA KEV feeds. If any of them cannot be reached,
  the report shows what is available, the audit is incomplete, and it fails.
  Threat feeds are cached according to their HTTP caching rules; the
  vulnerability databases are queried on every run.

Accepting risks
  `pixi audit accept` reviews policy failures without a known fix. Accepted
  entries remain visible but no longer fail policy. Temporary acceptance
  ends once a newer fixed release is reported in the package's ecosystem.
  Rules accepting a finding even when fixed must be written in the manifest.

Fixing vulnerabilities
  `pixi audit fix` updates the lock file to fixed releases where possible,
  without editing the manifest or installing anything; run `pixi install`
  afterwards. If requirements block the fix, `pixi audit fix --upgrade`
  can change the manifest, starting with affected direct dependencies and
  then trying a broader upgrade. Add `--dry-run` to preview both files.
  It attempts every available fix, also below the threshold and
  for Unknown percentiles. `--min-percentile <N>` limits it to percentiles
  of at least N and known exploited vulnerabilities. A fix is applied only
  when the new lock file is audited completely, resolves at least one
  vulnerability, and introduces none. The constraints it uses are not
  saved, so a later update can select an affected release again. When no
  fix exists, mitigate the vulnerability, or remove or replace the package.
";
