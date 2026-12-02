//! The human report: one row per vulnerability with its affected packages,
//! EPSS percentile, and fix status, then a summary and next steps.
//!
//! The table is fitted to the terminal width. When its four columns cannot
//! be read at that width, each vulnerability becomes a stacked, labeled
//! entry instead. The policy is always evaluated on the whole report, never
//! on the rows shown.

use std::collections::BTreeSet;

use console::Style;
use pixi_audit::{
    AuditPackage, AuditReport, FixCoverage, PackageId, Policy, ThreatSource, Vulnerability,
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
    packages: Vec<Span>,
    percentile: Span,
    fix: Span,
    url: Option<String>,
}

const KNOWN_EXPLOITED: &str = "Known exploited";

fn known_exploited_span() -> Span {
    Span::styled(KNOWN_EXPLOITED, Style::new().red().bold())
}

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

        let packages = vulnerability.packages();
        // The same spelling in two ecosystems names two different packages.
        let ambiguous = |package: &PackageId| {
            packages.iter().any(|other| {
                other.name.as_str() == package.name.as_str() && other.ecosystem != package.ecosystem
            })
        };
        let shown = if all { packages.len() } else { PACKAGE_LIMIT };
        let mut package_spans: Vec<Span> = packages
            .iter()
            .take(shown)
            .map(|package| Span::plain(package_label(package, ambiguous(package))))
            .collect();
        let hidden = packages.len().saturating_sub(shown);
        if hidden > 0 {
            package_spans.push(Span::styled(format!("+{hidden} more"), Style::new().dim()));
        }
        let ignored: BTreeSet<&PackageId> = vulnerability
            .ignored
            .iter()
            .map(|m| &m.package)
            .filter(|package| !packages.contains(package))
            .collect();
        if !ignored.is_empty() {
            package_spans.push(Span::styled(
                format!("+{} ignored", ignored.len()),
                Style::new().dim(),
            ));
        }

        let percentile = match vulnerability.percentile() {
            Some(fraction) => {
                let style = if policy.meets_threshold(vulnerability) {
                    Style::new().yellow()
                } else {
                    Style::new()
                };
                Span::styled(percentile_label(fraction, policy.fail_on_percentile), style)
            }
            None => Span::plain("Unknown"),
        };
        let fix = Span::plain(match vulnerability.fix() {
            FixCoverage::Available => "Available",
            FixCoverage::Partial => "Partial",
            FixCoverage::None => "No known fix",
        });
        Self {
            id,
            known_exploited: vulnerability.known_exploited(),
            packages: package_spans,
            percentile,
            fix,
            url,
        }
    }

    fn vulnerability_cell(&self) -> Vec<Span> {
        let mut cell = vec![self.id.clone()];
        if self.known_exploited {
            cell.push(known_exploited_span());
        }
        cell
    }
}

fn max_width<'a>(spans: impl IntoIterator<Item = &'a Span>, floor: usize) -> usize {
    spans.into_iter().map(Span::width).fold(floor, usize::max)
}

/// Column widths that fit `available`, or `None` when the table would be
/// unreadable and the stacked layout is used instead.
fn column_widths(rows: &[Row], available: usize) -> Option<[usize; 4]> {
    const MIN_VULNERABILITY: usize = KNOWN_EXPLOITED.len();
    const MAX_VULNERABILITY: usize = 24;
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
        .clamp(MIN_VULNERABILITY, MAX_VULNERABILITY);
    let packages = max_width(
        rows.iter().flat_map(|row| &row.packages),
        "Affected packages".len(),
    );

    if MIN_VULNERABILITY + MIN_PACKAGES + MIN_PERCENTILE + fix + gaps > available {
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
        vulnerability = MIN_VULNERABILITY;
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
    let shown = if all { packages.len() } else { PACKAGE_LIMIT };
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
    let (active, ignored_only): (Vec<_>, Vec<_>) = vulnerabilities
        .iter()
        .partition(|vulnerability| !vulnerability.active.is_empty());
    let mut sections: Vec<Vec<String>> = Vec::new();

    let mut audited = format!(
        "Audited {}: {} audited",
        options.lock_file,
        count(report.summary.audited, "package", "packages")
    );
    if report.summary.not_audited > 0 {
        audited.push_str(&format!(", {} not audited", report.summary.not_audited));
    }
    sections.push(paragraph(&audited, false, Style::new().dim(), options));

    let shown = if options.all {
        active.len()
    } else {
        active.len().min(ROW_LIMIT)
    };
    let rows: Vec<Row> = active[..shown]
        .iter()
        .map(|vulnerability| Row::new(vulnerability, policy, options))
        .collect();
    if !rows.is_empty() {
        let linked = rows
            .iter()
            .zip(&active)
            .filter(|(row, _)| row.url.is_some());
        let mut ids = linked
            .map(|(_, vulnerability)| &vulnerability.id)
            .peekable();
        if options.hyperlinks && ids.peek().is_some() {
            let hint = if ids.any(VulnerabilityId::is_cve) {
                "Click a CVE to open vulnerability details."
            } else {
                "Click an advisory ID to open vulnerability details."
            };
            sections.push(paragraph(hint, false, Style::new().dim(), options));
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

        let entries = |vulnerabilities: &[&Vulnerability<'_>], limit: usize| -> usize {
            vulnerabilities
                .iter()
                .map(|v| v.packages().len().min(limit))
                .sum()
        };
        let total_entries = entries(&active, usize::MAX);
        let shown_entries = if options.all {
            total_entries
        } else {
            entries(&active[..shown], PACKAGE_LIMIT)
        };
        let mut hidden = Vec::new();
        if shown < active.len() {
            hidden.push(format!(
                "{shown} of {}",
                count(active.len(), "vulnerability", "vulnerabilities")
            ));
        }
        if shown_entries < total_entries {
            hidden.push(format!(
                "{shown_entries} of {total_entries} affected package entries"
            ));
        }
        if !hidden.is_empty() {
            let text = format!(
                "Showing {}. Run `pixi audit --all` to show all.",
                hidden.join(" and ")
            );
            sections.push(paragraph(&text, false, Style::new(), options));
        }
    }

    sections.push(summary(
        report,
        policy,
        &active,
        ignored_only.len(),
        options,
    ));
    sections.push(next_steps(report, &active, options));
    let mut out = sections
        .into_iter()
        .filter(|section| !section.is_empty())
        .map(|section| section.join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n");
    out.push('\n');
    out
}

fn summary(
    report: &AuditReport,
    policy: &Policy,
    active: &[&Vulnerability<'_>],
    ignored: usize,
    options: &Options,
) -> Vec<String> {
    let evaluation = policy.evaluate(report);
    let mut lines = Vec::new();
    let ignored_note = (ignored > 0).then(|| {
        format!(
            "{} ignored",
            count(ignored, "vulnerability", "vulnerabilities")
        )
    });
    if active.is_empty() {
        let mut text = "✔ No vulnerabilities found".to_string();
        if let Some(note) = &ignored_note {
            text.push_str(&format!(" ({note})"));
        }
        lines.extend(paragraph(
            &text,
            false,
            Style::new().green().bold(),
            options,
        ));
    } else {
        let packages: BTreeSet<&PackageId> = active.iter().flat_map(|v| v.packages()).collect();
        let found = format!(
            "{} in {}",
            count(active.len(), "vulnerability", "vulnerabilities"),
            count(packages.len(), "package", "packages")
        );
        let (text, style) = if evaluation.failing > 0 {
            (
                format!("✘ {found}, {} failing the audit policy", evaluation.failing),
                Style::new().red().bold(),
            )
        } else if !evaluation.incomplete.is_empty() {
            (
                format!("✘ {found}, not fully checked against the audit policy"),
                Style::new().red().bold(),
            )
        } else {
            (
                format!("{found}, none failing the audit policy"),
                Style::new().bold(),
            )
        };
        lines.extend(paragraph(&text, false, style, options));

        let mut details = vec![format!(
            "The policy fails at an EPSS percentile of {} or above, and for known exploited vulnerabilities.",
            policy.fail_on_percentile
        )];
        let exploited = active.iter().filter(|v| v.known_exploited()).count();
        if exploited > 0 {
            details.push(format!("{exploited} known exploited."));
        }
        // Without the EPSS feed, missing percentiles mean an incomplete
        // audit, not a warning.
        let unscored = evaluation.unscored;
        if unscored > 0 && !evaluation.incomplete.contains(&ThreatSource::Epss) {
            details.push(format!(
                "{} no EPSS percentile (Unknown) and only {}.",
                if unscored == 1 {
                    "1 has".to_string()
                } else {
                    format!("{unscored} have")
                },
                if unscored == 1 { "warns" } else { "warn" }
            ));
        }
        if let Some(note) = ignored_note {
            details.push(format!("{note}."));
        }
        lines.extend(paragraph(
            &details.join(" "),
            false,
            Style::new().dim(),
            options,
        ));
    }
    if !evaluation.incomplete.is_empty() {
        let sources: Vec<String> = evaluation
            .incomplete
            .iter()
            .map(ToString::to_string)
            .collect();
        lines.extend(paragraph(
            &format!(
                "The audit is incomplete: {} could not be loaded.",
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
    let unfixed = active.len() - fixable;
    if unfixed > 0 {
        steps.push(format!(
            "{} no known fix. Mitigate, remove, or replace the affected packages, or accept the risk explicitly with `pixi audit ignore <ID> --until-fixed`.",
            if unfixed == 1 {
                "1 vulnerability has".to_string()
            } else {
                format!("{unfixed} vulnerabilities have")
            }
        ));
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
        lines.extend(paragraph(&step, true, Style::new(), options));
    }
    lines
}

#[cfg(test)]
mod tests;
