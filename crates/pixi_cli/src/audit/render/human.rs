//! The human report: one row per vulnerability with its affected packages,
//! EPSS percentile, and fix status, then a summary and next steps.
//!
//! The table is fitted to the terminal width. When its four columns cannot
//! be read at that width, each vulnerability becomes a stacked, labeled
//! entry instead. The policy is always evaluated on the whole report, never
//! on the rows shown.

use std::collections::{BTreeMap, BTreeSet};

use console::Style;
use pixi_audit::{
    AuditPackage, AuditReport, FixCoverage, IgnoreMode, PackageId, Policy, Vulnerability,
    VulnerabilityId,
};

use super::{
    count, percentile_label,
    text::{Span, safe_link, sanitize, width, wrap},
};

/// Vulnerabilities shown without `--full`.
const ROW_LIMIT: usize = 10;
/// Affected packages shown per vulnerability without `--full`.
const PACKAGE_LIMIT: usize = 2;
const GAP: &str = "  ";

/// How the report is laid out.
#[derive(Debug, Clone)]
pub(in crate::audit) struct Options {
    pub lock_file: String,
    /// The terminal width in columns.
    pub width: usize,
    pub colors: bool,
    pub hyperlinks: bool,
    /// Show every vulnerability and every affected package.
    pub full: bool,
}

impl Options {
    fn line(&self, spans: &[Span]) -> String {
        spans
            .iter()
            .map(|span| span.render(self.colors, self.hyperlinks))
            .collect()
    }
}

/// One vulnerability, ready to lay out.
struct Row {
    id: Span,
    known_exploited: bool,
    hidden_packages: usize,
    packages: Vec<Span>,
    percentile: Span,
    fix: Span,
    url: Option<String>,
}

const KNOWN_EXPLOITED_LABEL: &str = "Exploited in the wild";

fn package_label(package: &PackageId, ambiguous: bool) -> String {
    let mut label = format!(
        "{} {}",
        sanitize(package.name.as_str()),
        sanitize(&package.version)
    );
    if ambiguous {
        label.push_str(&format!(" ({})", sanitize(&package.ecosystem.to_string())));
    }
    label
}

/// Ordered by which status wins when several advisories name the same package.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EntryStatus {
    Failing,
    Warning,
    AcceptedUntilFixed,
    Accepted,
}

fn package_cell(v: &Vulnerability<'_>, policy: &Policy, all: bool) -> (Vec<Span>, usize) {
    let mut entries = BTreeMap::new();
    let mut ecosystems = BTreeMap::<_, BTreeSet<_>>::new();
    for (m, status) in v
        .active
        .iter()
        .map(|m| {
            (
                m,
                if policy.fails_entry(v, m) {
                    EntryStatus::Failing
                } else {
                    EntryStatus::Warning
                },
            )
        })
        .chain(v.ignored.iter().map(|m| {
            let mode = m
                .ignored_cves
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(v.id.as_str()))
                .map(|c| c.ignore_mode)
                .or(m.ignore_mode);
            (
                m,
                if mode == Some(IgnoreMode::UntilFixed) {
                    EntryStatus::AcceptedUntilFixed
                } else {
                    EntryStatus::Accepted
                },
            )
        }))
    {
        entries
            .entry(&m.package)
            .and_modify(|s: &mut EntryStatus| *s = (*s).min(status))
            .or_insert(status);
        ecosystems
            .entry(m.package.name.as_str())
            .or_default()
            .insert(&m.package.ecosystem);
    }
    let mut entries: Vec<_> = entries.into_iter().collect();
    entries.sort_by_key(|(p, status)| (*status, p.name.as_str(), &p.version));
    let limit = PACKAGE_LIMIT.max(
        entries
            .iter()
            .take_while(|(_, status)| *status == EntryStatus::Failing)
            .count(),
    );
    let hidden = if !all && entries.len() > limit + 1 {
        entries.len() - limit
    } else {
        0
    };
    entries.truncate(entries.len() - hidden);
    let mut spans: Vec<_> = entries
        .into_iter()
        .map(|(p, status)| {
            let mut label = package_label(p, ecosystems[p.name.as_str()].len() > 1);
            match status {
                EntryStatus::AcceptedUntilFixed => label.push_str(" (Accepted until fixed)"),
                EntryStatus::Accepted => label.push_str(" (Accepted)"),
                EntryStatus::Failing | EntryStatus::Warning => (),
            }
            Span::plain(label)
        })
        .collect();
    if hidden > 0 {
        spans.push(Span::styled(
            format!("+{hidden} non-failing entries"),
            Style::new().dim(),
        ));
    }
    (spans, hidden)
}

impl Row {
    fn new(vulnerability: &Vulnerability<'_>, policy: &Policy, options: &Options) -> Self {
        let all = options.full;
        let url = vulnerability.urls().into_iter().find_map(safe_link);
        let mut id = Span::plain(sanitize(vulnerability.id.as_str()));
        if let Some(url) = &url
            && options.hyperlinks
        {
            id.style = Style::new().underlined();
            id.link = Some(url.clone());
        }

        let (package_spans, hidden) = package_cell(vulnerability, policy, all);

        let percentile = match vulnerability.percentile() {
            Some(fraction) => {
                let style = if fraction > 0.95 {
                    Style::new().red()
                } else if fraction >= 0.90 {
                    Style::new().yellow()
                } else {
                    Style::new()
                };
                Span::styled(percentile_label(fraction, policy.fail_on_percentile), style)
            }
            None => Span::plain("Unknown"),
        };
        let matches = vulnerability.active.iter().chain(&vulnerability.ignored);
        let fix = Span::plain(
            match (
                matches.clone().any(|m| m.has_fix_after_locked_version()),
                matches.clone().all(|m| m.has_fix_after_locked_version()),
            ) {
                (false, _) => "No known fix",
                (true, true) => "Available",
                (true, false) => "Partial",
            },
        );
        Self {
            id,
            known_exploited: vulnerability.known_exploited(),
            hidden_packages: hidden,
            packages: package_spans,
            percentile,
            fix,
            url,
        }
    }

    fn exploitation_label(&self) -> Option<Span> {
        self.known_exploited
            .then(|| Span::styled(KNOWN_EXPLOITED_LABEL, Style::new().red()))
    }
}

fn max_width<'a>(spans: impl IntoIterator<Item = &'a Span>, floor: usize) -> usize {
    spans.into_iter().map(Span::width).fold(floor, usize::max)
}

/// Column widths that fit `available`, or `None` when the table would be
/// unreadable and the stacked layout is used instead.
fn column_widths(rows: &[Row], available: usize) -> Option<[usize; 4]> {
    let min_vulnerability = 15;
    let available = if rows.iter().any(|row| row.known_exploited) {
        available.saturating_sub(KNOWN_EXPLOITED_LABEL.len() + GAP.len())
    } else {
        available
    };
    const MAX_VULNERABILITY: usize = 40;
    const MIN_PACKAGES: usize = 16;
    const MIN_PERCENTILE: usize = "percentile".len();
    let gaps = GAP.len() * 3;
    let fix = max_width(rows.iter().map(|row| &row.fix), "Fix".len());
    let percentile = max_width(
        rows.iter().map(|row| &row.percentile),
        "EPSS percentile".len(),
    );
    let mut vulnerability = rows
        .iter()
        .map(|row| row.id.width())
        .fold("Vulnerability".len(), usize::max)
        .clamp(min_vulnerability, MAX_VULNERABILITY);
    let packages = max_width(
        rows.iter().flat_map(|row| &row.packages),
        "Affected packages".len(),
    );

    if min_vulnerability + MIN_PACKAGES + MIN_PERCENTILE + fix + gaps > available {
        return None;
    }
    let mut percentile = percentile;
    let fixed = |vulnerability: usize, percentile: usize| vulnerability + percentile + fix + gaps;
    // A two-line percentile header is preferred over wrapping packages.
    if fixed(vulnerability, percentile) + packages > available {
        percentile = MIN_PERCENTILE.max(
            rows.iter()
                .map(|row| row.percentile.width())
                .max()
                .unwrap_or(0),
        );
    }
    if fixed(vulnerability, percentile) + MIN_PACKAGES > available {
        vulnerability = min_vulnerability;
    }
    let packages = packages.min(available - fixed(vulnerability, percentile));
    Some([vulnerability, packages, percentile, fix])
}

fn table(rows: &[Row], widths: [usize; 4], options: &Options) -> Vec<String> {
    let header_style = Style::new().bold();
    let header = [
        "Vulnerability",
        "Affected packages",
        "EPSS percentile",
        "Fix",
    ]
    .map(|title| vec![Span::styled(title, header_style.clone())]);
    let mut lines = grid_lines(&header, widths, options);
    for row in rows {
        let cells = [
            vec![row.id.clone()],
            row.packages.clone(),
            vec![row.percentile.clone()],
            vec![row.fix.clone()],
        ];
        let mut entry = grid_lines(&cells, widths, options);
        if let Some(label) = row.exploitation_label() {
            entry[0].push_str(&" ".repeat(widths[3] - row.fix.width()));
            entry[0].push_str(GAP);
            entry[0].push_str(&options.line(&[label]));
        }
        lines.extend(entry);
    }
    lines
}

/// The lines of one table row. Every cell line is wrapped to its column.
fn grid_lines(cells: &[Vec<Span>; 4], widths: [usize; 4], options: &Options) -> Vec<String> {
    let wrapped: Vec<Vec<Span>> = cells
        .iter()
        .zip(widths)
        .map(|(cell, width)| cell.iter().flat_map(|span| span.wrap(width)).collect())
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(0);
    (0..height)
        .map(|index| {
            let mut line = String::new();
            for (column, (cell, width)) in wrapped.iter().zip(widths).enumerate() {
                if column > 0 {
                    line.push_str(GAP);
                }
                let span = cell.get(index);
                let padding = " ".repeat(width.saturating_sub(span.map_or(0, Span::width)));
                if column == 2 {
                    line.push_str(&padding);
                }
                if let Some(span) = span {
                    line.push_str(&span.render(options.colors, options.hyperlinks));
                }
                if column != 2 {
                    line.push_str(&padding);
                }
            }
            line.trim_end().to_string()
        })
        .collect()
}

fn stacked(rows: &[Row], options: &Options) -> Vec<String> {
    let mut lines = Vec::new();
    let indent = |depth: usize, spans: Vec<Span>, out: &mut Vec<String>| {
        let available = options.width.saturating_sub(depth);
        for span in spans.iter().flat_map(|span| span.wrap(available)) {
            out.push(format!("{}{}", " ".repeat(depth), options.line(&[span])));
        }
    };
    let label = |text: &str| Span::styled(text, Style::new().bold());
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            lines.push(String::new());
        }
        if let Some(label) = row.exploitation_label() {
            if row.id.width() + label.width() + GAP.len() <= options.width {
                lines.push(options.line(&[row.id.clone(), Span::plain(GAP), label]));
            } else {
                indent(0, vec![row.id.clone()], &mut lines);
                indent(2, vec![label], &mut lines);
            }
        } else {
            indent(0, vec![row.id.clone()], &mut lines);
        }
        lines.push(format!(
            "  {}",
            options.line(&[label("Affected packages:")])
        ));
        indent(4, row.packages.clone(), &mut lines);
        for (title, value) in [("EPSS percentile:", &row.percentile), ("Fix:", &row.fix)] {
            let spans = [label(title), Span::plain(" "), value.clone()];
            lines.push(format!("  {}", options.line(&spans)));
        }
        if !options.hyperlinks
            && let Some(url) = &row.url
        {
            // URLs stay intact for copying, even beyond the width.
            lines.push(format!("  {} {url}", options.line(&[label("Details:")])));
        }
    }
    lines
}

/// Wrap a paragraph within the space left by its indentation.
fn paragraph(text: &str, indent: &str, style: Style, options: &Options) -> Vec<String> {
    wrap(text, options.width.saturating_sub(width(indent)))
        .into_iter()
        .map(|line| {
            format!(
                "{indent}{}",
                options.line(&[Span::styled(line, style.clone())])
            )
        })
        .collect()
}

fn not_audited_list(packages: &[AuditPackage], all: bool) -> String {
    let shown = if all || packages.len() <= PACKAGE_LIMIT + 1 {
        packages.len()
    } else {
        PACKAGE_LIMIT
    };
    let mut names: Vec<String> = packages
        .iter()
        .take(shown)
        .map(|package| {
            format!(
                "{} {} ({})",
                sanitize(package.name.as_str()),
                sanitize(package.version.as_deref().unwrap_or("?")),
                sanitize(&package.ecosystem.to_string())
            )
        })
        .collect();
    let hidden = packages.len().saturating_sub(shown);
    if hidden > 0 {
        names.push(format!("+{hidden} more"));
    }
    names.join(", ")
}

/// Renders the human report.
pub(in crate::audit) fn render(report: &AuditReport, policy: &Policy, options: &Options) -> String {
    let vulnerabilities = report.vulnerabilities();
    let active: Vec<_> = vulnerabilities
        .iter()
        .filter(|v| !v.active.is_empty())
        .collect();
    let mut sections: Vec<Vec<String>> = Vec::new();

    let packages: BTreeSet<_> = vulnerabilities
        .iter()
        .flat_map(|v| v.active.iter().chain(&v.ignored).map(|m| &m.package.name))
        .collect();
    let mut headline = if vulnerabilities.is_empty() {
        "No vulnerabilities found".to_owned()
    } else {
        format!(
            "{} in {}",
            count(vulnerabilities.len(), "vulnerability", "vulnerabilities"),
            count(packages.len(), "package", "packages")
        )
    };
    let exploited = vulnerabilities
        .iter()
        .filter(|v| v.known_exploited())
        .count();
    if exploited > 0 {
        headline.push_str(&format!(" · {exploited} exploited in the wild"));
    }
    let mut coverage = paragraph(&headline, "", Style::new().bold(), options);
    let mut audited = format!(
        "{}: {} audited",
        options.lock_file,
        count(report.summary.audited, "package", "packages")
    );
    if report.summary.not_audited > 0 {
        audited.push_str(&format!(", {} not audited", report.summary.not_audited));
    }
    coverage.extend(paragraph(&audited, "", Style::new().dim(), options));
    if !report.not_audited.is_empty() {
        coverage.extend(paragraph(
            &format!(
                "Not audited: {}",
                not_audited_list(&report.not_audited, options.full)
            ),
            "  ",
            Style::new().dim(),
            options,
        ));
    }
    sections.push(coverage);

    let mut remaining =
        ROW_LIMIT.saturating_sub(vulnerabilities.iter().filter(|v| policy.fails(v)).count());
    let visible: Vec<_> = vulnerabilities
        .iter()
        .filter(|v| {
            if options.full || policy.fails(v) {
                return true;
            }
            if remaining == 0 {
                return false;
            }
            remaining -= 1;
            true
        })
        .collect();
    let shown = visible.len();
    let rows: Vec<Row> = visible
        .iter()
        .map(|vulnerability| Row::new(vulnerability, policy, options))
        .collect();
    if !rows.is_empty() {
        let linked = rows
            .iter()
            .zip(&visible)
            .filter(|(row, _)| row.url.is_some());
        let mut ids = linked
            .map(|(_, vulnerability)| &vulnerability.id)
            .peekable();
        if options.hyperlinks && ids.peek().is_some() {
            let hint = if ids.any(VulnerabilityId::is_cve) {
                "Open CVE links with Ctrl+click or Cmd+click in most terminals."
            } else {
                "Open advisory links with Ctrl+click or Cmd+click in most terminals."
            };
            sections
                .last_mut()
                .expect("coverage section")
                .extend(paragraph(hint, "", Style::new().dim(), options));
        }
        let table_section = sections.len();
        match column_widths(&rows, options.width) {
            Some(widths) => {
                sections.push(table(&rows, widths, options));
                let id_width = max_width(rows.iter().map(|row| &row.id), 0);
                let details: Vec<String> = rows
                    .iter()
                    .filter_map(|row| Some((row, row.url.as_ref()?)))
                    .map(|(row, url)| {
                        let padding = " ".repeat(id_width - row.id.width());
                        format!(
                            "  {}{padding}  {url}",
                            options.line(std::slice::from_ref(&row.id))
                        )
                    })
                    .collect();
                if !options.hyperlinks && !details.is_empty() {
                    let mut block =
                        vec![options.line(&[Span::styled("Details:", Style::new().bold())])];
                    block.extend(details);
                    sections.push(block);
                }
            }
            None => sections.push(stacked(&rows, options)),
        }

        if shown < vulnerabilities.len() || rows.iter().any(|r| r.hidden_packages > 0) {
            let text = format!(
                "Showing {shown} of {} vulnerabilities · Show all: pixi audit --full",
                vulnerabilities.len()
            );
            sections[table_section].extend(paragraph(&text, "", Style::new().dim(), options));
        }
        if visible.iter().any(|v| v.percentile().is_some()) {
            sections.push(paragraph(
                "EPSS percentile: how likely the CVE is to be exploited, ranked against all CVEs. 95 means more likely than 95% of them. It is not a severity.",
                "",
                Style::new().dim(),
                options,
            ));
        }
    }

    let mut actions = actions(&active, policy, options);
    if let Some(first) = actions.first_mut() {
        first.insert(
            0,
            options.line(&[Span::styled("Next steps:", Style::new().bold())]),
        );
    }
    sections.extend(actions);
    sections.push(summary(report, policy, options));
    let mut out = sections
        .into_iter()
        .filter(|section| !section.is_empty())
        .map(|section| section.join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n");
    out.push('\n');
    out
}

fn summary(report: &AuditReport, policy: &Policy, options: &Options) -> Vec<String> {
    let evaluation = policy.evaluate(report);
    let mut lines = Vec::new();
    if evaluation.failing > 0 {
        let marker = options.line(&[Span::styled("✘", Style::new().red())]);
        let message = format!(
            "✘ {} {} the audit policy",
            count(evaluation.failing, "vulnerability", "vulnerabilities"),
            if evaluation.failing == 1 {
                "fails"
            } else {
                "fail"
            }
        );
        lines.extend(
            wrap(&message, options.width)
                .into_iter()
                .map(|line| line.replacen('✘', &marker, 1)),
        );
        let mut rule = format!(
            "help: the policy fails if exploited in the wild or EPSS percentile ≥ {}.",
            policy.fail_on_percentile
        );
        for ecosystem in policy.warn_only.iter().collect::<BTreeSet<_>>() {
            rule.push_str(&format!(" {ecosystem} findings only warn."));
        }
        lines.extend(paragraph(&rule, "  ", Style::new(), options));
    } else if evaluation.incomplete.is_empty() {
        lines.push("✔ Audit policy passed".to_owned());
    }
    if !evaluation.incomplete.is_empty() {
        let sources: Vec<String> = evaluation
            .incomplete
            .iter()
            .map(ToString::to_string)
            .collect();
        lines.extend(paragraph(
            &format!(
                "✘ The audit is incomplete: {} could not be loaded.",
                sources.join(" and ")
            ),
            "",
            Style::new().red().bold(),
            options,
        ));
    }
    lines
}

fn actions(active: &[&Vulnerability<'_>], policy: &Policy, options: &Options) -> Vec<Vec<String>> {
    let mut sections = Vec::new();
    let mut suggest = |message: String, command: &str| {
        let mut section: Vec<_> = wrap(&message, options.width.saturating_sub(2))
            .into_iter()
            .enumerate()
            .map(|(i, line)| format!("{} {line}", if i == 0 { "•" } else { " " }))
            .collect();
        section.push(format!("  {command}"));
        sections.push(section);
    };
    let fixable = active
        .iter()
        .filter(|v| v.fix() != FixCoverage::None)
        .count();
    if fixable > 0 {
        suggest(
            format!(
                "{} {} a reported fix. To try updating the lock file, run:",
                count(fixable, "vulnerability", "vulnerabilities"),
                if fixable == 1 { "has" } else { "have" }
            ),
            "pixi audit fix",
        );
    }
    let unfixed = active
        .iter()
        .filter(|v| !super::super::accept::candidates(v, policy).is_empty())
        .count();
    if unfixed > 0 {
        suggest(
            format!(
                "{} {} no known fix. To review whether to accept the risk, run:",
                count(unfixed, "policy failure", "policy failures"),
                if unfixed == 1 { "has" } else { "have" }
            ),
            "pixi audit accept",
        );
    }
    sections
}

#[cfg(test)]
mod tests;
