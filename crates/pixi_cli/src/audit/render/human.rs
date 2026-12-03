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

/// Vulnerabilities shown without `--all`.
const ROW_LIMIT: usize = 10;
/// Affected packages shown per vulnerability without `--all`.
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
    pub all: bool,
    /// The report describes the result of `pixi audit fix`.
    pub after_fix: bool,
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

const KNOWN_EXPLOITED_LABEL: &str = " (Known exploited)";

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
        let all = options.all;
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

    fn vulnerability_cell(&self) -> Vec<Span> {
        let mut heading = self.id.clone();
        if self.known_exploited {
            heading.text.push_str(KNOWN_EXPLOITED_LABEL);
            heading.style = heading.style.red().bold();
        }
        vec![heading]
    }
}

fn max_width<'a>(spans: impl IntoIterator<Item = &'a Span>, floor: usize) -> usize {
    spans.into_iter().map(Span::width).fold(floor, usize::max)
}

/// Column widths that fit `available`, or `None` when the table would be
/// unreadable and the stacked layout is used instead.
fn column_widths(rows: &[Row], available: usize) -> Option<[usize; 4]> {
    let min_vulnerability = rows
        .iter()
        .filter(|row| row.known_exploited)
        .map(|row| row.id.width() + KNOWN_EXPLOITED_LABEL.len())
        .max()
        .unwrap_or(15)
        .min(MAX_VULNERABILITY);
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
        .flat_map(Row::vulnerability_cell)
        .map(|span| span.width())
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
            row.vulnerability_cell(),
            row.packages.clone(),
            vec![row.percentile.clone()],
            vec![row.fix.clone()],
        ];
        lines.extend(grid_lines(&cells, widths, options));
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
                let used = match cell.get(index) {
                    Some(span) => {
                        line.push_str(&span.render(options.colors, options.hyperlinks));
                        span.width()
                    }
                    None => 0,
                };
                line.push_str(&" ".repeat(width.saturating_sub(used)));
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
        indent(0, row.vulnerability_cell(), &mut lines);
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

/// A paragraph wrapped to the width, with a hanging indent for bullets.
fn paragraph(text: &str, bullet: bool, style: Style, options: &Options) -> Vec<String> {
    let (first, rest) = if bullet { ("  • ", "    ") } else { ("", "") };
    wrap(text, options.width.saturating_sub(width(first)))
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let prefix = if index == 0 { first } else { rest };
            format!(
                "{prefix}{}",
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
        headline.push_str(&format!(" · {exploited} known exploited"));
    }
    sections.push(paragraph(&headline, false, Style::new().bold(), options));
    let mut audited = format!(
        "Audited {}: {} audited",
        options.lock_file,
        count(report.summary.audited, "package", "packages")
    );
    if report.summary.not_audited > 0 {
        audited.push_str(&format!(", {} not audited", report.summary.not_audited));
    }
    sections.push(paragraph(&audited, false, Style::new().dim(), options));

    let mut remaining =
        ROW_LIMIT.saturating_sub(vulnerabilities.iter().filter(|v| policy.fails(v)).count());
    let visible: Vec<_> = vulnerabilities
        .iter()
        .filter(|v| {
            if options.all || policy.fails(v) {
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
                "Open CVE links with your terminal’s link shortcut (often Ctrl+click or Cmd+click)."
            } else {
                "Open advisory links with your terminal’s link shortcut (often Ctrl+click or Cmd+click)."
            };
            sections
                .last_mut()
                .expect("coverage section")
                .extend(paragraph(hint, false, Style::new().dim(), options));
        }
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
                "Showing {shown} of {} vulnerabilities. For the full report: pixi audit --all",
                vulnerabilities.len()
            );
            sections.push(paragraph(&text, false, Style::new(), options));
        }
    }

    sections.push(summary(report, policy, options));
    sections.push(next_steps(report, &active, policy, options));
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
            false,
            Style::new().red().bold(),
            options,
        ));
    }
    lines
}

fn next_steps(
    report: &AuditReport,
    active: &[&Vulnerability<'_>],
    policy: &Policy,
    options: &Options,
) -> Vec<String> {
    let mut steps = Vec::new();
    let fixable = active
        .iter()
        .filter(|v| v.fix() != FixCoverage::None)
        .count();
    if fixable > 0 && !options.after_fix {
        steps.push(format!(
            "Run `pixi audit fix` to update the lock file to the fixed releases reported for {}.",
            count(fixable, "vulnerability", "vulnerabilities")
        ));
    }
    if active
        .iter()
        .any(|v| !super::super::accept::candidates(v, policy).is_empty())
    {
        steps.push("To review policy failures with no known fix:\npixi audit accept".to_owned());
    }
    if !report.not_audited.is_empty() {
        steps.push(format!(
            "{} could not be audited, so {} vulnerabilities are unknown: {}.",
            count(report.not_audited.len(), "package", "packages"),
            if report.not_audited.len() == 1 {
                "its"
            } else {
                "their"
            },
            not_audited_list(&report.not_audited, options.all)
        ));
    }
    steps.push("Run `pixi audit explain` to learn how to read this report.".to_string());

    let mut lines = vec![options.line(&[Span::styled("Next steps", Style::new().bold())])];
    for step in steps {
        if let Some((label, command)) = step.split_once('\n') {
            lines.extend(paragraph(label, true, Style::new(), options));
            lines.push(format!("    {command}"));
        } else {
            lines.extend(paragraph(&step, true, Style::new(), options));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
