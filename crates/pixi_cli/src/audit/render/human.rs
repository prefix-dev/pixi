//! The human report: what was audited and by which policy, one row per
//! vulnerability with its EPSS percentile and its affected packages with
//! their versions and fixes, then the next steps and the result.
//!
//! The table is fitted to the terminal width. When its five columns cannot
//! be read at that width, each vulnerability becomes a stacked, labeled
//! entry instead. Vulnerabilities that fail the policy are marked with a
//! `✘`. The policy is always evaluated on the whole report, never on the
//! rows shown.

use std::collections::{BTreeMap, BTreeSet};

use console::Style;
use pixi_audit::{
    AuditPackage, AuditReport, FixCoverage, IgnoreMode, PackageId, PackageVersion, Policy,
    Vulnerability,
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
    url: Option<String>,
}

const KNOWN_EXPLOITED_LABEL: &str = "Exploited in the wild";
/// Dimmed in place of a missing EPSS score, and of a missing fixed release
/// newer than the locked version in the package's own ecosystem.
fn unknown() -> Span {
    Span::styled("Unknown", Style::new().dim())
}

/// One affected package of a vulnerability.
struct PackageEntry {
    name: String,
    version: String,
    /// The ecosystem when the name alone is ambiguous, and whether the
    /// vulnerability is accepted for this package, each in parentheses.
    notes: String,
    /// The lowest fixed version newer than the locked one, if any.
    fixed_in: Option<String>,
}

impl PackageEntry {
    /// The package column of the table, without the version.
    fn name_cell(&self) -> Span {
        Span::plain(format!("{}{}", self.name, self.notes))
    }

    fn fixed_in_cell(&self) -> Span {
        match &self.fixed_in {
            Some(version) => Span::plain(version.as_str()),
            None => unknown(),
        }
    }

    /// The whole entry on one line, as in the stacked layout.
    fn label(&self) -> Span {
        let fix = match &self.fixed_in {
            Some(version) => format!("fixed in {version}"),
            None => "no known fix".to_owned(),
        };
        Span::plain(format!(
            "{} {}{}, {fix}",
            self.name, self.version, self.notes
        ))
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

/// The fixed version of a package that several advisories may report: the
/// highest of their fixes, so that every advisory considers it fixed.
fn fixed_in(package: &PackageId, fixes: &[&str]) -> Option<String> {
    fixes
        .iter()
        .copied()
        .max_by(|a, b| {
            let parse = |version| PackageVersion::parse(&package.ecosystem, version).ok();
            parse(a)
                .partial_cmp(&parse(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(sanitize)
}

fn package_cell(v: &Vulnerability<'_>, policy: &Policy, all: bool) -> (Vec<PackageEntry>, usize) {
    let mut entries = BTreeMap::new();
    let mut fixes = BTreeMap::<_, Vec<&str>>::new();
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
        fixes
            .entry(&m.package)
            .or_default()
            .extend(m.next_fixed_version());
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
            let mut notes = String::new();
            if ecosystems[p.name.as_str()].len() > 1 {
                notes.push_str(&format!(" ({})", sanitize(&p.ecosystem.to_string())));
            }
            match status {
                EntryStatus::AcceptedUntilFixed => notes.push_str(" (Accepted until fixed)"),
                EntryStatus::Accepted => notes.push_str(" (Accepted)"),
                EntryStatus::Failing | EntryStatus::Warning => (),
            }
            PackageEntry {
                name: sanitize(p.name.as_str()),
                version: sanitize(&p.version),
                notes,
                fixed_in: fixed_in(p, &fixes[p]),
            }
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

        let (packages, hidden) = package_cell(vulnerability, policy, all);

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
            None => unknown(),
        };
        Self {
            id,
            failing,
            known_exploited: vulnerability.known_exploited(),
            hidden_packages: hidden,
            packages,
            percentile,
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

/// The widths of the table columns: the vulnerability and its EPSS
/// percentile, then the affected packages with their versions and fixes.
#[derive(Clone, Copy)]
struct Widths {
    vulnerability: usize,
    percentile: usize,
    packages: usize,
    version: usize,
    fixed_in: usize,
    /// Whether "Exploited in the wild" fits at the end of the line, after the
    /// fix; otherwise it goes below the id.
    exploited_at_end: bool,
}

impl Widths {
    /// The columns of the vulnerability itself, with their gap.
    fn left(&self) -> usize {
        self.vulnerability + GAP.len() + self.percentile
    }
}

/// Column widths that fit `available`, or `None` when the table would be
/// unreadable and the stacked layout is used instead.
fn column_widths(rows: &[Row], available: usize) -> Option<Widths> {
    const MIN_VULNERABILITY: usize = 15;
    const MAX_VULNERABILITY: usize = 40;
    const MIN_PACKAGES: usize = 16;
    const MAX_VERSION: usize = 20;
    const MIN_PERCENTILE: usize = "percentile".len();
    let gaps = GAP.len() * 4;
    let entries = || rows.iter().flat_map(|row| &row.packages);
    let version = entries()
        .map(|entry| width(&entry.version))
        .fold("Installed".len(), usize::max)
        .min(MAX_VERSION);
    let fixed_in = entries()
        .map(|entry| entry.fixed_in_cell().width())
        .fold("Fix".len(), usize::max)
        .min(MAX_VERSION);
    let mut vulnerability = rows
        .iter()
        .map(|row| row.id.width())
        .fold("Vulnerability".len(), usize::max)
        .clamp(MIN_VULNERABILITY, MAX_VULNERABILITY);
    let packages = rows
        .iter()
        .flat_map(|row| {
            row.packages
                .iter()
                .map(PackageEntry::name_cell)
                .chain(row.hidden_note())
        })
        .map(|span| span.width())
        .fold("Affected".len(), usize::max);
    let mut percentile = max_width(
        rows.iter().map(|row| &row.percentile),
        "EPSS percentile".len(),
    );

    if MIN_VULNERABILITY + MIN_PERCENTILE + MIN_PACKAGES + version + fixed_in + gaps > available {
        return None;
    }
    let fixed = |vulnerability: usize, percentile: usize| {
        vulnerability + percentile + version + fixed_in + gaps
    };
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
    // Below the id, the label spans both of the vulnerability's columns, which
    // are always wide enough for it.
    let exploited_at_end =
        fixed(vulnerability, percentile) + packages + GAP.len() + KNOWN_EXPLOITED_LABEL.len()
            <= available;
    Some(Widths {
        vulnerability,
        percentile,
        packages,
        version,
        fixed_in,
        exploited_at_end,
    })
}

/// The table, with a marker column before the vulnerabilities when one of
/// them fails the policy. The vulnerability's own columns come first, and
/// every affected package has its own line.
fn table(rows: &[Row], widths: Widths, options: &Options) -> Vec<String> {
    let marked = rows.iter().any(|row| row.failing);
    let blank = " ".repeat(width(FAILURE_MARKER) + 1);
    let bold = |title| vec![Span::styled(title, Style::new().bold())];
    let header = join(
        grid_lines(
            &[bold("Vulnerability"), bold("EPSS percentile")],
            &[widths.vulnerability, widths.percentile],
            options,
        ),
        grid_lines(
            &[bold("Affected"), bold("Installed"), bold("Fix")],
            &[widths.packages, widths.version, widths.fixed_in],
            options,
        ),
        widths.left(),
    );
    let mut lines: Vec<String> = header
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
        let mut left = grid_lines(
            &[vec![row.id.clone()], vec![row.percentile.clone()]],
            &[widths.vulnerability, widths.percentile],
            options,
        );
        let label = row.exploitation_label();
        if let Some(label) = label.clone().filter(|_| !widths.exploited_at_end) {
            left.extend(grid_lines(&[vec![label]], &[widths.left()], options));
        }
        let mut right: Vec<String> = Vec::new();
        for package in &row.packages {
            right.extend(grid_lines(
                &[
                    vec![package.name_cell()],
                    vec![Span::plain(&package.version)],
                    vec![package.fixed_in_cell()],
                ],
                &[widths.packages, widths.version, widths.fixed_in],
                options,
            ));
        }
        if let Some(note) = row.hidden_note() {
            right.extend(grid_lines(&[vec![note]], &[widths.packages], options));
        }
        if let (Some(label), Some(first)) =
            (label.filter(|_| widths.exploited_at_end), right.first_mut())
        {
            first.push_str(GAP);
            first.push_str(&options.line(&[label]));
        }
        let mut entry = join(left, right, widths.left());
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

/// Puts the lines of `right` beside those of `left`, which are `left_width`
/// columns wide, and trims the trailing padding.
fn join(left: Vec<String>, right: Vec<String>, left_width: usize) -> Vec<String> {
    let height = left.len().max(right.len());
    let blank = " ".repeat(left_width);
    (0..height)
        .map(|index| {
            let line = format!(
                "{}{GAP}{}",
                left.get(index).unwrap_or(&blank),
                right.get(index).map_or("", String::as_str)
            );
            line.trim_end().to_string()
        })
        .collect()
}

/// The lines of cells side by side, each wrapped and padded to its column.
/// Numbers in the percentile column are right-aligned.
fn grid_lines(cells: &[Vec<Span>], widths: &[usize], options: &Options) -> Vec<String> {
    let wrapped: Vec<Vec<Span>> = cells
        .iter()
        .zip(widths)
        .map(|(cell, width)| cell.iter().flat_map(|span| span.wrap(*width)).collect())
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
                // In the vulnerability's columns, the second is the percentile.
                let right_aligned = column == 1 && cells.len() == 2;
                if right_aligned {
                    line.push_str(&padding);
                }
                if let Some(span) = span {
                    line.push_str(&span.render(options.colors, options.hyperlinks));
                }
                if !right_aligned {
                    line.push_str(&padding);
                }
            }
            line
        })
        .collect()
}

fn max_width<'a>(spans: impl IntoIterator<Item = &'a Span>, floor: usize) -> usize {
    spans.into_iter().map(Span::width).fold(floor, usize::max)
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
        let spans = [
            label("EPSS percentile:"),
            Span::plain(" "),
            row.percentile.clone(),
        ];
        lines.push(format!("  {}", options.line(&spans)));
        lines.push(format!(
            "  {}",
            options.line(&[label("Affected packages:")])
        ));
        indent(4, row.package_labels(), &mut lines);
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
        match column_widths(&rows, options.width.saturating_sub(marker_width)) {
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
