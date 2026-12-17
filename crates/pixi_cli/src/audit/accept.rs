//! Review package-scoped policy failures and record temporary exceptions.

use std::io::{IsTerminal, stderr, stdin};

use clap::Parser;
use dialoguer::{Confirm, Input, MultiSelect};
use pixi_audit::{PackageEcosystem, Policy, Vulnerability};
use pixi_core::WorkspaceLocator;
use pixi_manifest::{AuditEcosystem, AuditIgnoreList, AuditIgnoreRule};

use super::render::text::sanitize;
use super::{Auditor, PolicyArgs, Session, error::AuditCommandError};

/// Review failing findings with no known fix and record the selected risks in the manifest.
#[derive(Debug, Parser)]
pub struct Args {
    /// Limit the review to this vulnerability.
    #[arg(value_name = "CVE", required_if_eq("non_interactive", "true"))]
    id: Option<String>,
    /// Limit the review to this package (required for scripts).
    #[arg(long, required_if_eq("non_interactive", "true"))]
    package: Option<String>,
    /// Limit the review to this ecosystem (conda-forge or PyPI).
    #[arg(long, value_parser = parse_ecosystem)]
    ecosystem: Option<AuditEcosystem>,
    /// Why this risk is acceptable.
    #[arg(long, required_if_eq("non_interactive", "true"))]
    reason: Option<String>,
    /// Record one unambiguous decision without prompting.
    #[arg(long)]
    non_interactive: bool,
}

fn parse_ecosystem(value: &str) -> Result<AuditEcosystem, String> {
    value.parse()
}

pub(super) fn candidates(v: &Vulnerability<'_>, policy: &Policy) -> Vec<AuditIgnoreRule> {
    let mut rules = Vec::new();
    for m in &v.active {
        if !policy.fails_entry(v, m) || m.has_fix_after_locked_version() {
            continue;
        }
        let ecosystem = match m.package.ecosystem {
            PackageEcosystem::CondaForge => AuditEcosystem::CondaForge,
            PackageEcosystem::Pypi => AuditEcosystem::Pypi,
            PackageEcosystem::Other(_) => continue,
        };
        let rule = AuditIgnoreRule {
            id: Some(v.id.as_str().to_owned()),
            package: Some(m.package.name.as_str().to_owned()),
            ecosystem: Some(ecosystem),
            ..Default::default()
        };
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    rules
}

impl Args {
    fn matches(&self, rule: &AuditIgnoreRule) -> bool {
        self.id
            .as_ref()
            .is_none_or(|id| rule.id.as_ref().is_some_and(|r| r.eq_ignore_ascii_case(id)))
            && self
                .package
                .as_ref()
                .is_none_or(|p| rule.matches_package(p))
            && self.ecosystem.is_none_or(|e| rule.ecosystem == Some(e))
    }
}

pub(super) async fn execute(args: Args, locator: WorkspaceLocator) -> miette::Result<()> {
    if !args.non_interactive && !(stdin().is_terminal() && stderr().is_terminal()) {
        miette::bail!(
            "interactive review needs a terminal; use --non-interactive with a CVE, --package and --reason"
        );
    }
    if args.reason.as_ref().is_some_and(|r| r.trim().is_empty()) {
        miette::bail!("the reason must not be blank");
    }
    let session = Session::open(locator, &PolicyArgs::default()).await?;
    let auditor = Auditor {
        policy: session.policy.clone(),
        environments: &[],
        platforms: &[],
    };
    let report = auditor
        .audit(
            &session.clients,
            &session.lock_file,
            "Reviewing audit findings",
        )
        .await
        .map_err(AuditCommandError::from)?;
    if !auditor
        .policy
        .policy
        .evaluate(&report)
        .incomplete
        .is_empty()
    {
        miette::bail!("cannot review findings because the audit is incomplete");
    }
    let list = AuditIgnoreList::IgnoreUntilFixed;
    let existing = session
        .workspace
        .workspace
        .value
        .workspace
        .audit
        .rules(list);
    let findings = report.vulnerabilities();
    let rules: Vec<_> = findings
        .iter()
        .flat_map(|v| candidates(v, &auditor.policy.policy))
        .filter(|r| args.matches(r))
        .collect();
    let rules = if args.non_interactive {
        scripted_decision(&args, rules, existing, &findings)?
    } else {
        interactive_review(rules, args.reason)?
    };
    if rules.is_empty() {
        return Ok(());
    }
    if !session
        .inputs
        .changed_paths()
        .map_err(AuditCommandError::CheckInputs)?
        .is_empty()
    {
        miette::bail!("the manifest or lock file changed during review; run the command again");
    }
    if rules
        .iter()
        .any(|rule| existing.iter().any(|r| r.same_target(rule)))
    {
        miette::bail!("a rule for this target already exists; review the manifest");
    }
    let mut workspace = session.workspace.modify()?;
    let outcome = workspace.manifest().add_audit_ignore_rules(list, rules)?;
    let path = workspace.workspace().workspace.provenance.path.clone();
    workspace
        .save()
        .await
        .map_err(|source| AuditCommandError::SaveManifest(path, source))?;
    for rule in outcome.added {
        eprintln!("Accepted until fixed: {}", sanitize(&rule.to_string()));
    }
    Ok(())
}

fn scripted_decision(
    args: &Args,
    mut rules: Vec<AuditIgnoreRule>,
    existing: &[AuditIgnoreRule],
    findings: &[Vulnerability<'_>],
) -> miette::Result<Vec<AuditIgnoreRule>> {
    // Include previously recorded targets in disambiguation: retrying a
    // decision must not accidentally accept a newly introduced ecosystem.
    for r in existing.iter().filter(|r| {
        args.matches(r)
            && r.version.is_none()
            && r.up_to_version.is_none()
            && r.ecosystem.is_some()
            && findings.iter().any(|v| {
                r.id.as_deref()
                    .is_some_and(|id| v.id.as_str().eq_ignore_ascii_case(id))
                    && v.ignored.iter().any(|m| {
                        !m.has_fix_after_locked_version()
                            && r.matches_package(m.package.name.as_str())
                            && r.ecosystem
                                .is_some_and(|e| e.as_str() == m.package.ecosystem.osv_ecosystem())
                    })
            })
    }) {
        if !rules.iter().any(|candidate| r.same_target(candidate)) {
            rules.push(r.clone());
        }
    }
    match rules.as_slice() {
        [] => {
            return Err(miette::miette!(
                "no matching policy failure without a known fix"
            ));
        }
        [rule] => {
            if let Some(old) = existing.iter().find(|r| r.same_target(rule)) {
                if old.reason != args.reason || old.expired_at.is_some() {
                    miette::bail!(
                        "an acceptance rule for {} already exists with a different reason or expiry; review the manifest",
                        sanitize(&rule.to_string())
                    );
                }
                eprintln!("Already accepted: {}", sanitize(&rule.to_string()));
                return Ok(vec![]);
            }
        }
        _ => {
            return Err(miette::miette!(
                "multiple targets match; specify --ecosystem: {}",
                rules
                    .iter()
                    .map(|r| sanitize(&r.to_string()))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
    }
    rules[0].reason.clone_from(&args.reason);
    Ok(rules)
}

fn interactive_review(
    mut rules: Vec<AuditIgnoreRule>,
    reason: Option<String>,
) -> miette::Result<Vec<AuditIgnoreRule>> {
    if rules.is_empty() {
        eprintln!("No matching policy failures without a known fix.");
        return Ok(vec![]);
    }
    eprintln!("Use ↑/↓ to move, Space to toggle, Enter to continue, or Esc to cancel.");
    let Some(selected) = MultiSelect::new()
        .with_prompt("Select risks to accept until fixed")
        .items(rules.iter().map(|r| sanitize(&r.to_string())))
        .interact_opt()
        .map_err(AuditCommandError::Prompt)?
    else {
        return Ok(vec![]);
    };
    rules = selected.into_iter().map(|i| rules[i].clone()).collect();
    if rules.is_empty() {
        return Ok(vec![]);
    }
    let reason = match reason {
        Some(reason) => reason,
        None => Input::<String>::new()
            .with_prompt("Reason for accepting these risks")
            .validate_with(|value: &String| {
                if value.trim().is_empty() {
                    Err("enter a reason")
                } else {
                    Ok(())
                }
            })
            .interact_text()
            .map_err(AuditCommandError::Prompt)?,
    };
    for rule in &mut rules {
        rule.reason = Some(reason.clone());
    }
    eprintln!("Add to {}:", AuditIgnoreList::IgnoreUntilFixed.key());
    for rule in &rules {
        eprintln!("  {}", sanitize(&rule.to_toml_value().to_string()));
    }
    if !Confirm::new()
        .with_prompt("Write these rules to the manifest?")
        .default(false)
        .interact_opt()
        .map_err(AuditCommandError::Prompt)?
        .unwrap_or(false)
    {
        return Ok(vec![]);
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_must_name_one_package_and_supply_a_reason() {
        for args in [
            vec![
                "accept",
                "--non-interactive",
                "--package",
                "openssl",
                "--reason",
                "offline",
            ],
            vec![
                "accept",
                "CVE-1",
                "--non-interactive",
                "--reason",
                "offline",
            ],
            vec![
                "accept",
                "CVE-1",
                "--non-interactive",
                "--package",
                "openssl",
            ],
        ] {
            assert!(Args::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn scripts_cannot_accept_multiple_ecosystems() {
        let args = Args::try_parse_from([
            "accept",
            "CVE-1",
            "--package",
            "openssl",
            "--reason",
            "offline",
            "--non-interactive",
        ])
        .unwrap();
        let rules =
            [AuditEcosystem::Pypi, AuditEcosystem::CondaForge].map(|ecosystem| AuditIgnoreRule {
                id: args.id.clone(),
                package: args.package.clone(),
                ecosystem: Some(ecosystem),
                ..Default::default()
            });
        insta::assert_snapshot!(scripted_decision(&args, rules.to_vec(), &[], &[]).unwrap_err(), @"multiple targets match; specify --ecosystem: CVE-1 in package 'openssl', ecosystem 'PyPI'; CVE-1 in package 'openssl', ecosystem 'conda-forge'");
    }
}
