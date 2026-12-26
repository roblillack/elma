//! The headers of an open message: whose names and addresses are in them, and
//! how those are told apart.

use std::borrow::Cow;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::wrap_words;

const NAME: Style = Style::new().add_modifier(Modifier::BOLD);
const ADDRESS: Style = Style::new().add_modifier(Modifier::UNDERLINED);

/// `Name <address>`, in parts.
#[derive(Debug, PartialEq, Eq)]
struct Person<'a> {
    name: Cow<'a, str>,
    address: &'a str,
}

impl<'a> Person<'a> {
    /// Either part can be missing from `text`, and is empty then.
    fn parse(text: &'a str) -> Self {
        let text = text.trim();
        let (name, address) = match text
            .strip_suffix('>')
            .and_then(|text| text.rsplit_once('<'))
        {
            Some((name, address)) => (name, address.trim()),
            None if text.contains('@') && !text.contains(char::is_whitespace) => ("", text),
            None => (text, ""),
        };
        let mut name = unquoted(name);
        if name.eq_ignore_ascii_case(address) {
            name = "".into();
        }
        Self { name, address }
    }
}

/// `name` without the quotes around it, those that some clients add included.
fn unquoted(name: &str) -> Cow<'_, str> {
    let inside = |name: &str, quote| {
        let inner = name.strip_prefix(quote)?.strip_suffix(quote)?.trim();
        (!inner.is_empty()).then(|| inner.to_string())
    };
    let name = name.trim();
    let Some(quoted) = inside(name, '"') else {
        return inside(name, '\'').map_or(name.into(), Cow::from);
    };
    let mut chars = quoted.chars();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        result.push(match ch {
            '\\' => chars.next().unwrap_or(ch),
            _ => ch,
        });
    }
    inside(&result, '\'').unwrap_or(result).into()
}

/// A sender or recipient, with the name and the address standing out.
pub(super) fn person(text: &str) -> Vec<Span<'static>> {
    let Person { name, address } = Person::parse(text);
    let name = Span::styled(name.into_owned(), NAME);
    let address = Span::styled(address.to_string(), ADDRESS);
    match (name.content.is_empty(), address.content.is_empty()) {
        (true, _) => vec![address],
        (_, true) => vec![name],
        _ => vec![name, Span::raw(" <"), address, Span::raw(">")],
    }
}

/// `items` behind `label`, as many as fit into `width` columns and the number of
/// those that do not.  `None` if there are none at all.
///
/// The first one is always there, to be cut off if it has to be.
pub(super) fn list_line(
    label: Span<'static>,
    items: impl IntoIterator<Item = Vec<Span<'static>>>,
    separator: &'static str,
    width: u16,
) -> Option<Line<'static>> {
    let width = usize::from(width);
    let mut items = items.into_iter().collect::<Vec<_>>().into_iter();
    let mut line = Line::from(label);
    line.spans.extend(items.next()?);
    let rest = |left| match left {
        0 => String::new(),
        left => format!(" and {left} more"),
    };
    while let Some(item) = items.as_slice().first() {
        let needed = line.width()
            + separator.width()
            + item.iter().map(Span::width).sum::<usize>()
            + rest(items.len() - 1).width();
        if needed > width {
            break;
        }
        line.push_span(separator);
        line.spans.extend(items.next().unwrap_or_default());
    }
    // Not cut off along with a first one too long for the line.
    let rest = rest(items.len());
    let mut line = fit(line, width.saturating_sub(rest.width()));
    if !rest.is_empty() {
        line.push_span(rest);
    }
    Some(line)
}

/// `line`, cut off if it takes more than `width` columns.
pub(super) fn fit(mut line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width {
        return line;
    }
    let mut left = width.saturating_sub(1);
    let mut kept = Vec::new();
    for span in std::mem::take(&mut line.spans) {
        if span.width() <= left {
            left -= span.width();
            kept.push(span);
            continue;
        }
        let mut text = String::new();
        for ch in span.content.chars() {
            let taken = ch.width().unwrap_or(0);
            if taken > left {
                break;
            }
            left -= taken;
            text.push(ch);
        }
        if width > 0 {
            text.push('…');
        }
        kept.push(Span::styled(text, span.style));
        break;
    }
    line.spans = kept;
    line
}

/// Every one of `headers` as it is, with what does not fit on a line below it,
/// indented.
pub(super) fn all_lines(
    headers: &[(String, String)],
    width: u16,
    name_style: Style,
) -> Vec<Line<'static>> {
    const INDENT: &str = "    ";
    let width = usize::from(width).saturating_sub(INDENT.len()).max(1);
    headers
        .iter()
        .flat_map(|(name, value)| {
            let mut spans = vec![(format!("{name}:"), name_style), (" ".into(), Style::new())];
            if has_addresses(name) {
                spans.extend(
                    split_addresses(value)
                        .into_iter()
                        .map(|(text, style)| (text.to_string(), style)),
                );
            } else {
                spans.push((value.clone(), Style::new()));
            }
            wrap(&spans, width)
                .into_iter()
                .enumerate()
                .map(|(index, mut line)| {
                    if index > 0 {
                        line.spans.insert(0, Span::raw(INDENT));
                    }
                    line
                })
        })
        .collect()
}

/// Whether the header called `name` says who a message is from or for.
fn has_addresses(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.strip_prefix("resent-").unwrap_or(&name),
        "from"
            | "sender"
            | "reply-to"
            | "to"
            | "cc"
            | "bcc"
            | "return-path"
            | "delivered-to"
            | "x-original-to"
            | "disposition-notification-to"
    )
}

/// All of `value`, a list of people, in pieces.
fn split_addresses(value: &str) -> Vec<(&str, Style)> {
    let mut pieces = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        let end = end_of_first(rest);
        let (first, after) = rest.split_at(end);
        match first.rfind('<').zip(first.rfind('>')) {
            Some((open, close)) if open < close => {
                pieces.push((&first[..open], NAME));
                pieces.push(("<", Style::new()));
                pieces.push((&first[open + 1..close], ADDRESS));
                pieces.push((&first[close..], Style::new()));
            }
            _ => pieces.extend(first.split_inclusive(char::is_whitespace).map(|word| {
                let style = if word.contains('@') { ADDRESS } else { NAME };
                (word, style)
            })),
        }
        let separator = after.chars().next().map_or(0, char::len_utf8);
        pieces.push((&after[..separator], Style::new()));
        rest = &after[separator..];
    }
    pieces
}

/// Where the comma after the first one in a list of people is, or the end.
fn end_of_first(list: &str) -> usize {
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in list.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => return index,
            _ => {}
        }
    }
    list.len()
}

/// Break a text into lines like [`wrap_words`], and keep the style of each of its
/// pieces.
fn wrap(pieces: &[(String, Style)], width: usize) -> Vec<Line<'static>> {
    let text: String = pieces.iter().map(|(text, _)| text.as_str()).collect();
    // Only spaces get lost or moved, so everything else is found by counting.
    let mut styles = pieces
        .iter()
        .flat_map(|(text, style)| {
            let letters = text.chars().filter(|ch| !ch.is_whitespace());
            letters.map(move |_| *style)
        })
        .peekable();
    wrap_words(&text, width, usize::MAX)
        .into_iter()
        .map(|line| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for ch in line.chars() {
                let last = spans.last().map(|span| span.style);
                let style = if ch.is_whitespace() {
                    last.filter(|style| styles.peek() == Some(style))
                } else {
                    styles.next()
                }
                .unwrap_or_default();
                match spans.last_mut() {
                    Some(span) if span.style == style => span.content.to_mut().push(ch),
                    _ => spans.push(Span::styled(ch.to_string(), style)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_addresses_are_told_apart() {
        for (text, name, address) in [
            ("Ada <ada@example.com>", "Ada", "ada@example.com"),
            ("ada@example.com", "", "ada@example.com"),
            ("<ada@example.com>", "", "ada@example.com"),
            ("Unknown sender", "Unknown sender", ""),
            ("Doe, John <j@example.com>", "Doe, John", "j@example.com"),
            (
                "\"Doe, John\" <j@example.com>",
                "Doe, John",
                "j@example.com",
            ),
            (
                r#""The \"Boss\"" <b@example.com>"#,
                "The \"Boss\"",
                "b@example.com",
            ),
            ("'Ada' <ada@example.com>", "Ada", "ada@example.com"),
            ("\"'Ada'\" <ada@example.com>", "Ada", "ada@example.com"),
            (
                "'Ada' via List <l@example.com>",
                "'Ada' via List",
                "l@example.com",
            ),
            (
                "\"ada@example.com\" <Ada@example.com>",
                "",
                "Ada@example.com",
            ),
            ("a <b> <c@example.com>", "a <b>", "c@example.com"),
            ("\"", "\"", ""),
            ("", "", ""),
        ] {
            let name = Cow::from(name);
            assert_eq!(Person::parse(text), Person { name, address }, "{text}");
        }
    }

    #[test]
    fn a_long_list_is_counted_rather_than_cut_off() {
        let people: Vec<String> = (1..=9).map(|n| format!("p{n}@example.com")).collect();
        let line = |count: usize, width| {
            let people = people[..count].iter().map(|text| person(text));
            list_line("To: ".into(), people, ", ", width).map(|line| line.to_string())
        };

        assert_eq!(line(0, 40), None);
        assert_eq!(line(1, 40).as_deref(), Some("To: p1@example.com"));
        assert_eq!(
            line(2, 40).as_deref(),
            Some("To: p1@example.com, p2@example.com")
        );
        assert_eq!(
            line(3, 40).as_deref(),
            Some("To: p1@example.com and 2 more"),
            "the count has to fit as well"
        );
        assert_eq!(
            line(9, 45).as_deref(),
            Some("To: p1@example.com, p2@example.com and 7 more")
        );
        assert_eq!(
            line(9, 44).as_deref(),
            Some("To: p1@example.com and 8 more")
        );
        assert_eq!(line(3, 20).as_deref(), Some("To: p1@e… and 2 more"));
        assert_eq!(line(1, 10).as_deref(), Some("To: p1@ex…"));
    }

    #[test]
    fn a_line_is_cut_off_by_columns() {
        let line = |width| fit(Line::from(vec!["日本".into(), "語!".into()]), width).to_string();
        assert_eq!(line(7), "日本語!");
        assert_eq!(line(6), "日本…");
        assert_eq!(line(5), "日本…");
        assert_eq!(line(1), "…");
        assert_eq!(line(0), "");
    }

    /// The text of `lines`, with names in `*` and addresses in `_`.
    fn marked(lines: &[Line<'_>]) -> Vec<String> {
        let mark = |span: &Span<'_>| match span.style {
            NAME => format!("*{}*", span.content),
            ADDRESS => format!("_{}_", span.content),
            _ => span.content.to_string(),
        };
        lines
            .iter()
            .map(|line| line.spans.iter().map(mark).collect())
            .collect()
    }

    #[test]
    fn all_headers_keep_their_text() {
        let lines = |name: &str, value: &str, width| {
            let headers = [(name.to_string(), value.to_string())];
            let lines = all_lines(&headers, width, Style::new().add_modifier(Modifier::ITALIC));
            assert_eq!(lines[0].spans[0].content, format!("{name}:"));
            marked(&lines)
        };

        assert_eq!(
            lines("To", "\"Doe, J\" <j@x.org>, ada@x.org", 80),
            ["To: *\"Doe, J\"* <_j@x.org_>, _ada@x.org_"]
        );
        assert_eq!(
            lines("Cc", "Ada Lovelace <ada@x.org>, grace@x.org (Grace)", 24),
            [
                "Cc: *Ada Lovelace*",
                "    <_ada@x.org_>,",
                "    _grace@x.org_ *(Grace)*"
            ]
        );
        assert_eq!(lines("Return-Path", "<>", 80), ["Return-Path: <>"]);
        assert_eq!(
            lines("Message-ID", "<1@x.org>", 80),
            ["Message-ID: <1@x.org>"]
        );
    }
}
