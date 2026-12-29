//! Plain-text building blocks of the human report: display widths, word
//! wrapping, and terminal hyperlinks.
//!
//! Text is measured and wrapped before styles and hyperlinks are applied, so
//! escape sequences never count as text and wrapping never splits a
//! hyperlink's destination.

use console::Style;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Replaces control, invisible, and bidirectional formatting characters
/// from advisory data, which could otherwise rewrite the terminal or
/// disguise text.
pub(in crate::audit) fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{061C}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{2028}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{FEFF}'
                )
            {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect()
}

/// The URL as a hyperlink destination, or `None` unless it is HTTP(S).
pub(in crate::audit) fn safe_link(url: &str) -> Option<String> {
    let url = url::Url::parse(url.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

pub(in crate::audit) fn width(text: &str) -> usize {
    text.width()
}

/// Wraps `text` at spaces into lines of at most `max` columns. Words longer
/// than a line are broken between characters, so nothing is dropped.
pub(in crate::audit) fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ').filter(|word| !word.is_empty()) {
        let needed = if line.is_empty() {
            width(word)
        } else {
            width(&line) + 1 + width(word)
        };
        if needed <= max {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for c in word.chars() {
            let char_width = c.width().unwrap_or(0);
            if !line.is_empty() && width(&line) + char_width > max {
                lines.push(std::mem::take(&mut line));
            }
            line.push(c);
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Wraps the text of `spans` like [`wrap`], keeping the style and link of
/// every character. Each line is a list of spans again.
pub(in crate::audit) fn wrap_spans(spans: &[Span], max: usize) -> Vec<Vec<Span>> {
    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    let mut owners = spans
        .iter()
        .enumerate()
        .flat_map(|(index, span)| span.text.chars().map(move |c| (c, index)))
        .peekable();
    wrap(&text, max)
        .into_iter()
        .map(|line| {
            let mut out: Vec<(usize, String)> = Vec::new();
            // `wrap` drops the spaces where it breaks a line.
            while owners.next_if(|(c, _)| *c == ' ').is_some() {}
            for expected in line.chars() {
                // `wrap` collapses runs of spaces into one.
                while expected != ' ' && owners.next_if(|(c, _)| *c == ' ').is_some() {}
                let Some((c, owner)) = owners.next() else {
                    break;
                };
                match out.last_mut() {
                    Some((last, text)) if *last == owner => text.push(c),
                    _ => out.push((owner, c.to_string())),
                }
            }
            out.into_iter()
                .map(|(owner, text)| Span {
                    text,
                    style: spans[owner].style.clone(),
                    link: spans[owner].link.clone(),
                })
                .collect()
        })
        .collect()
}

/// A run of plain text with its style and optional hyperlink.
#[derive(Debug, Clone)]
pub(in crate::audit) struct Span {
    pub text: String,
    pub style: Style,
    pub link: Option<String>,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Self {
        Self::styled(text, Style::new())
    }

    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
            link: None,
        }
    }

    pub fn width(&self) -> usize {
        width(&self.text)
    }

    /// Splits the span into wrapped lines that keep its style and link.
    pub fn wrap(&self, max: usize) -> Vec<Span> {
        wrap(&self.text, max)
            .into_iter()
            .map(|text| Span {
                text,
                style: self.style.clone(),
                link: self.link.clone(),
            })
            .collect()
    }

    /// The span for the terminal. With `hyperlinks`, a linked span is an
    /// OSC 8 hyperlink.
    pub fn render(&self, colors: bool, hyperlinks: bool) -> String {
        let styled = self
            .style
            .clone()
            .force_styling(colors)
            .apply_to(&self.text)
            .to_string();
        match &self.link {
            Some(link) if hyperlinks => format!("\x1b]8;;{link}\x1b\\{styled}\x1b]8;;\x1b\\"),
            _ => styled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_keeps_every_character() {
        assert_eq!(
            wrap("openssl 3.1.0 (conda-forge)", 14),
            ["openssl 3.1.0", "(conda-forge)"]
        );
        assert_eq!(
            wrap("averyveryverylongname", 8),
            ["averyver", "yverylon", "gname"]
        );
        // Wide characters take two columns.
        assert_eq!(wrap("包包包 x", 4), ["包包", "包 x"]);
        assert_eq!(wrap("", 4), [""]);
    }

    #[test]
    fn wrapped_spans_keep_their_styles() {
        let spans = [
            Span::styled("Audit:", Style::new().bold()),
            Span::plain(" fails if the EPSS "),
            Span::styled("percentile", Style::new().underlined()),
            Span::plain(" is high"),
        ];
        let lines: Vec<Vec<_>> = wrap_spans(&spans, 22)
            .into_iter()
            .map(|line| line.into_iter().map(|span| span.text).collect())
            .collect();
        assert_eq!(
            lines,
            [
                vec!["Audit:", " fails if the"],
                vec!["EPSS ", "percentile", " is"],
                vec!["high"]
            ]
        );
    }

    #[test]
    fn control_characters_and_unsafe_links_are_neutralized() {
        assert_eq!(
            sanitize("CVE-1\x1b]8;;evil\x07\u{202E}"),
            "CVE-1\u{FFFD}]8;;evil\u{FFFD}\u{FFFD}"
        );
        assert_eq!(sanitize("a\u{200B}b\u{FEFF}"), "a\u{FFFD}b\u{FFFD}");
        assert_eq!(safe_link("javascript:alert(1)"), None);
        assert_eq!(
            safe_link("https://example.com/a b\x1b").as_deref(),
            Some("https://example.com/a%20b")
        );
    }
}
