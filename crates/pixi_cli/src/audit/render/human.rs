//! The human report: what was audited and by which policy, one row per
//! vulnerability with its affected packages, EPSS percentile, and fix
//! status, then the next steps and the result.
//!
//! The table is fitted to the terminal width. When its four columns cannot
//! be read at that width, each vulnerability becomes a stacked, labeled
//! entry instead. Vulnerabilities that fail the policy are marked with a
//! `✘`. The policy is always evaluated on the whole report, never on the
//! rows shown.

use std::collections::{BTreeMap, BTreeSet};

use console::Style;
use pixi_audit::{
    AuditPackage, AuditReport, FixCoverage, IgnoreMode, PackageId, Policy, Vulnerability,
};

use super::{
    count, percentile_label,
    text::{Span, safe_link, sanitize, width, wrap_spans},
};

/// Vulnerabilities shown without `--full`.
const ROW_LIMIT: usize = 10;
/// Affected packages shown per vulnerability without `--full`.
const PACKAGE_LIMIT: usize = 2;
const GAP: &str = "  ";
/// Marks the vulnerabilities that fail the policy, in the table and in the
/// result line.
const FAILURE_MARKER: &str = "✘";
/// Explains EPSS percentiles, linked from the policy line.
const EPSS_PERCENTILE_URL: &str = "https://www.first.org/epss/articles/prob_percentile_bins";

/// How the report is laid out.
#[derive(Debug, Clone)]
pub(in crate::audit) struct Options {
    /// The name of the audited lock file.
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
    /// Whether the vulnerability fails the policy.
    failing: bool,
    known_exploited: bool,
    hidden_packages: usize,
    packages: Vec<PackageEntry>,
    percentile: Span,
    fix: Span,
    url: Option<String>,
}

const KNOWN_EXPLOITED_LABEL: &str = "Exploited in the wild";

/// One affected package of a vulnerability.
struct PackageEntry {
    name: String,
    version: String,
    /// The ecosystem when the name alone is ambiguous, and whether the
    /// vulnerability is accepted for this package, each in parentheses.
    notes: String,
}

impl PackageEntry {
    fn new(package: &PackageId, ambiguous: bool) -> Self {
        let mut notes = String::new();
        if ambiguous {
            notes.push_str(&format!(" ({})", sanitize(&package.ecosystem.to_string())));
        }
        Self {
            name: sanitize(package.name.as_str()),
            version: sanitize(&package.version),
            notes,
        }
    }

    /// The package column of the table, without the version.
    fn name_cell(&self) -> Span {
        Span::plain(format!("{}{}", self.name, self.notes))
    }

    /// The whole entry on one line, as in the stacked layout.
    fn label(&self) -> Span {
        Span::plain(format!("{} {}{}", self.name, self.version, self.notes))
    }
}

/// Ordered by which status wins when several advisories name the same package.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EntryStatus {
    Failing,
    Warning,
    AcceptedUntilFixed,
    Accepted,
}

fn package_cell(v: &Vulnerability<'_>, policy: &Policy, all: bool) -> (Vec<PackageEntry>, usize) {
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
    let packages = entries
        .into_iter()
        .map(|(p, status)| {
            let mut entry = PackageEntry::new(p, ecosystems[p.name.as_str()].len() > 1);
            match status {
                EntryStatus::AcceptedUntilFixed => entry.notes.push_str(" (Accepted until fixed)"),
                EntryStatus::Accepted => entry.notes.push_str(" (Accepted)"),
                EntryStatus::Failing | EntryStatus::Warning => (),
            }
            entry
        })
        .collect();
    (packages, hidden)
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

        let failing = policy.fails(vulnerability);
        let percentile = match vulnerability.percentile() {
            Some(fraction) => {
                // Red only when the percentile is why the audit fails.
                let style = if failing && policy.meets_threshold(vulnerability) {
                    Style::new().red()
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
                (false, _) => "Unknown",
                (true, true) => "Available",
                (true, false) => "Partial",
            },
        );
        Self {
            id,
            failing,
            known_exploited: vulnerability.known_exploited(),
            hidden_packages: hidden,
            packages: package_spans,
            percentile,
            fix,
            url,
        }
    }

    /// The note on the packages left out, if any.
    fn hidden_note(&self) -> Option<Span> {
        (self.hidden_packages > 0).then(|| {
            Span::styled(
                format!("+{} non-failing entries", self.hidden_packages),
                Style::new().dim(),
            )
        })
    }

    /// Every package entry on one line, then the note on the hidden ones.
    fn package_labels(&self) -> Vec<Span> {
        self.packages
            .iter()
            .map(PackageEntry::label)
            .chain(self.hidden_note())
            .collect()
    }

    fn exploitation_label(&self) -> Option<Span> {
        self.known_exploited
            .then(|| Span::styled(KNOWN_EXPLOITED_LABEL, Style::new().red()))
    }

    /// The failure marker followed by a space, or as many spaces.
    fn marker(&self, options: &Options) -> String {
        if self.failing {
            format!("{} ", options.line(&[failure_marker()]))
        } else {
            " ".repeat(width(FAILURE_MARKER) + 1)
        }
    }
}

fn failure_marker() -> Span {
    Span::styled(FAILURE_MARKER, Style::new().red())
}

fn max_width<'a>(spans: impl IntoIterator<Item = &'a Span>, floor: usize) -> usize {
    spans.into_iter().map(Span::width).fold(floor, usize::max)
}

/// Where a row shows that its vulnerability is exploited in the wild.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelPlacement {
    /// After the fix column.
    Right,
    /// On its own line below the row, in the packages column.
    Below,
}

/// The table columns in order.
const COLUMNS: usize = 5;
const VULNERABILITY: usize = 0;
const PERCENTILE: usize = 3;
const FIX: usize = 4;

/// Column widths that fit `available`, preferring exploitation labels to the
/// right of the rows, or `None` when the table would be unreadable and the
/// stacked layout is used instead.
fn table_layout(rows: &[Row], available: usize) -> Option<([usize; COLUMNS], LabelPlacement)> {
    if rows.iter().any(|row| row.known_exploited)
        && let Some(widths) = column_widths(
            rows,
            available.saturating_sub(KNOWN_EXPLOITED_LABEL.len() + GAP.len()),
        )
    {
        return Some((widths, LabelPlacement::Right));
    }
    column_widths(rows, available).map(|widths| (widths, LabelPlacement::Below))
}

/// Column widths that fit `available`, or `None` when the table would be
/// unreadable.
fn column_widths(rows: &[Row], available: usize) -> Option<[usize; COLUMNS]> {
    let min_vulnerability = 15;
    const MAX_VULNERABILITY: usize = 40;
    const MIN_PACKAGES: usize = 16;
    const MAX_VERSION: usize = 20;
    const MIN_PERCENTILE: usize = "percentile".len();
    let gaps = GAP.len() * (COLUMNS - 1);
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
    let version = rows
        .iter()
        .flat_map(|row| &row.packages)
        .map(|entry| width(&entry.version))
        .fold("Version".len(), usize::max)
        .min(MAX_VERSION);
    let packages = rows
        .iter()
        .flat_map(|row| {
            row.packages
                .iter()
                .map(PackageEntry::name_cell)
                .chain(row.hidden_note())
        })
        .map(|span| span.width())
        .fold("Affected packages".len(), usize::max);

    if min_vulnerability + MIN_PACKAGES + version + MIN_PERCENTILE + fix + gaps > available {
        return None;
    }
    let mut percentile = percentile;
    let fixed =
        |vulnerability: usize, percentile: usize| vulnerability + version + percentile + fix + gaps;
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
    Some([vulnerability, packages, version, percentile, fix])
}

/// The table, with a marker column before the vulnerabilities when one of
/// them fails the policy. Every affected package has its own line.
fn table(
    rows: &[Row],
    widths: [usize; COLUMNS],
    placement: LabelPlacement,
    options: &Options,
) -> Vec<String> {
    let marked = rows.iter().any(|row| row.failing);
    let blank = " ".repeat(width(FAILURE_MARKER) + 1);
    let header_style = Style::new().bold();
    let header = [
        "Vulnerability",
        "Affected packages",
        "Version",
        "EPSS percentile",
        "Fix",
    ]
    .map(|title| vec![Span::styled(title, header_style.clone())]);
    let mut lines: Vec<String> = grid_lines(&header, widths, options)
        .into_iter()
        .map(|line| {
            if marked {
                format!("{blank}{line}")
            } else {
                line
            }
        })
        .collect();
    for row in rows {
        let mut entry = Vec::new();
        let mut packages = row
            .packages
            .iter()
            .map(|package| (package.name_cell(), Some(Span::plain(&package.version))))
            .chain(row.hidden_note().map(|note| (note, None)))
            .peekable();
        let mut first = true;
        while first || packages.peek().is_some() {
            let (name, version) = packages.next().unzip();
            let mut cells: [Vec<Span>; COLUMNS] = Default::default();
            cells[1].extend(name);
            cells[2].extend(version.flatten());
            if first {
                cells[VULNERABILITY].push(row.id.clone());
                cells[PERCENTILE].push(row.percentile.clone());
                cells[FIX].push(row.fix.clone());
            }
            let mut lines = grid_lines(&cells, widths, options);
            if first
                && placement == LabelPlacement::Right
                && let Some(label) = row.exploitation_label()
            {
                lines[0].push_str(&" ".repeat(widths[FIX] - row.fix.width()));
                lines[0].push_str(GAP);
                lines[0].push_str(&options.line(&[label]));
            }
            entry.extend(lines);
            first = false;
        }
        if placement == LabelPlacement::Below
            && let Some(label) = row.exploitation_label()
        {
            entry.push(format!(
                "{}{GAP}{}",
                " ".repeat(widths[VULNERABILITY]),
                options.line(&[label])
            ));
        }
        if marked {
            for (index, line) in entry.iter_mut().enumerate() {
                let prefix = if index == 0 {
                    row.marker(options)
                } else {
                    blank.clone()
                };
                line.insert_str(0, &prefix);
                if line.trim().is_empty() {
                    line.clear();
                }
            }
        }
        lines.extend(entry);
    }
    lines
}

/// The lines of one table row. Every cell line is wrapped to its column.
fn grid_lines(
    cells: &[Vec<Span>; COLUMNS],
    widths: [usize; COLUMNS],
    options: &Options,
) -> Vec<String> {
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
                if column == PERCENTILE {
                    line.push_str(&padding);
                }
                if let Some(span) = span {
                    line.push_str(&span.render(options.colors, options.hyperlinks));
                }
                if column != PERCENTILE {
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
        let mut heading = vec![row.id.clone()];
        if row.failing {
            heading.insert(0, failure_marker());
            heading.insert(1, Span::plain(" "));
        }
        let heading_width: usize = heading.iter().map(Span::width).sum();
        if let Some(label) = row.exploitation_label() {
            if heading_width + label.width() + GAP.len() <= options.width {
                heading.extend([Span::plain(GAP), label]);
                lines.push(options.line(&heading));
            } else {
                lines.extend(paragraph(&heading, "", options));
                indent(2, vec![label], &mut lines);
            }
        } else {
            lines.extend(paragraph(&heading, "", options));
        }
        lines.push(format!(
            "  {}",
            options.line(&[label("Affected packages:")])
        ));
        indent(4, row.package_labels(), &mut lines);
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
fn paragraph(spans: &[Span], indent: &str, options: &Options) -> Vec<String> {
    wrap_spans(spans, options.width.saturating_sub(width(indent)))
        .into_iter()
        .map(|line| format!("{indent}{}", options.line(&line)))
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
    let mut sections: Vec<Vec<String>> =
        vec![coverage(report, options), policy_line(policy, options)];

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
        let mut table_section = sections.len();
        let marker_width = if rows.iter().any(|row| row.failing) {
            width(FAILURE_MARKER) + 1
        } else {
            0
        };
        match table_layout(&rows, options.width.saturating_sub(marker_width)) {
            Some((widths, placement)) => {
                sections.push(table(&rows, widths, placement, options));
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
            None => {
                sections.push(stacked(&rows, options));
                // The count would read as part of the last entry.
                table_section = sections.len();
                sections.push(Vec::new());
            }
        }

        let packages = vulnerabilities
            .iter()
            .flat_map(|v| v.active.iter().chain(&v.ignored))
            .map(|m| &m.package)
            .collect::<BTreeSet<_>>()
            .len();
        let found = format!(
            "{} in {}",
            count(vulnerabilities.len(), "vulnerability", "vulnerabilities"),
            count(packages, "package", "packages")
        );
        let dim = Style::new().dim();
        let spans = if shown < vulnerabilities.len() || rows.iter().any(|r| r.hidden_packages > 0) {
            vec![
                Span::styled(
                    format!("Showing {shown} of {found}, to show all: "),
                    dim.clone(),
                ),
                Span::styled("pixi audit --full", dim.bold()),
            ]
        } else {
            vec![Span::styled(found, dim)]
        };
        sections[table_section].extend(paragraph(&spans, "", options));
    }

    sections.extend(actions(&active, policy, options));
    sections.push(result(report, policy, vulnerabilities.is_empty(), options));
    let mut out = sections
        .into_iter()
        .filter(|section| !section.is_empty())
        .map(|section| section.join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n");
    out.push('\n');
    out
}

/// What was audited, and which packages were not.
fn coverage(report: &AuditReport, options: &Options) -> Vec<String> {
    let dim = Style::new().dim();
    let mut headline = format!(
        "{}: {} audited",
        sanitize(&options.lock_file),
        count(report.summary.audited, "package", "packages")
    );
    if !report.not_audited.is_empty() {
        headline.push_str(&format!(", {} not audited", report.not_audited.len()));
    }
    let mut lines = paragraph(&[Span::styled(headline, dim.clone())], "", options);
    if !report.not_audited.is_empty() {
        lines.extend(paragraph(
            &[Span::styled(
                format!(
                    "Not audited: {}",
                    not_audited_list(&report.not_audited, options.full)
                ),
                dim,
            )],
            "  ",
            options,
        ));
    }
    lines
}

/// When the audit fails.
fn policy_line(policy: &Policy, options: &Options) -> Vec<String> {
    let mut epss = Span::plain("EPSS percentile");
    if options.hyperlinks {
        epss.style = Style::new().underlined();
        epss.link = Some(EPSS_PERCENTILE_URL.to_owned());
    }
    let mut spans = vec![
        Span::styled("Audit:", Style::new().bold()),
        Span::plain(" Fails if exploited in the wild or "),
        epss,
        Span::plain(format!(" ≥ {}", policy.fail_on_percentile)),
    ];
    for ecosystem in policy.warn_only.iter().collect::<BTreeSet<_>>() {
        spans.push(Span::plain(format!(", {ecosystem} findings only warn")));
    }
    paragraph(&spans, "", options)
}

/// The last line: whether the audit passed, and why not.
fn result(report: &AuditReport, policy: &Policy, clean: bool, options: &Options) -> Vec<String> {
    let evaluation = policy.evaluate(report);
    let bold = Style::new().bold();
    let mut lines = Vec::new();
    if evaluation.failing > 0 {
        lines.extend(paragraph(
            &[
                failure_marker(),
                Span::styled(" Audit failed:", bold.clone()),
                Span::plain(format!(
                    " {} {} the policy",
                    count(evaluation.failing, "vulnerability", "vulnerabilities"),
                    if evaluation.failing == 1 {
                        "fails"
                    } else {
                        "fail"
                    }
                )),
            ],
            "",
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
            &[
                failure_marker(),
                Span::styled(" Audit incomplete:", bold.clone()),
                Span::plain(format!(" {} could not be loaded", sources.join(" and "))),
            ],
            "",
            options,
        ));
    }
    if lines.is_empty() {
        let mut spans = vec![
            Span::styled("✔", Style::new().green()),
            Span::styled(" Audit passed", bold),
        ];
        if clean {
            spans.push(Span::plain(": no known vulnerabilities"));
        }
        lines.extend(paragraph(&spans, "", options));
    }
    lines
}

/// What to run next, one section per command.
fn actions(active: &[&Vulnerability<'_>], policy: &Policy, options: &Options) -> Vec<Vec<String>> {
    let mut sections = Vec::new();
    let mut suggest = |message: String, command: &str| {
        let mut section = paragraph(&[Span::plain(message)], "", options);
        section.push(format!(
            "  {}",
            options.line(&[Span::styled(command, Style::new().bold())])
        ));
        sections.push(section);
    };
    let fixable = active
        .iter()
        .filter(|v| v.fix() != FixCoverage::None)
        .count();
    if fixable > 0 {
        suggest(
            format!(
                "To try fixing the {} with a reported fix:",
                count(fixable, "vulnerability", "vulnerabilities")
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
                "To review the {} without a known fix:",
                count(unfixed, "policy failure", "policy failures")
            ),
            "pixi audit accept",
        );
    }
    sections
}

#[cfg(test)]
mod tests;
