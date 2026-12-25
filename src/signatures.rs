//! Finds the signatures in messages, to show them less prominently.
//!
//! In HTML there is no standard for them, only what mail programs put around
//! theirs.  Where one starts and ends is marked with invisible characters in the
//! text, as these make it through the conversion to styled lines.

use crate::mail_html::{Kind, Scanner, Token, is_raw_text, is_void};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::borrow::Cow;

const START: char = '\u{2063}';
const END: char = '\u{2064}';

/// Ids of elements with a signature.
const IDS: [&str; 7] = [
    // Outlook on the web, and the new one for Windows and macOS.
    "Signature",
    // Outlook for iOS and Android.
    "ms-outlook-mobile-signature",
    "AppleMailSignature",
    "ymail_android_signature",
    "blackberry_signature_BBPPID",
    // Roundcube.
    "_rc_sig",
    // Zoho.
    "Zm-_Id_-Sgn",
];

/// Classes of elements with a signature.
const CLASSES: [&str; 11] = [
    "gmail_signature",
    // The separator above it.
    "gmail_signature_prefix",
    // Thunderbird.
    "moz-signature",
    // Thunderbird for Android.
    "k9mail-signature",
    "protonmail_signature_block",
    "yahoo_signature",
    "fairemail_signature",
    "zmail_signature_above",
    "zmail_signature_below",
    // Evolution.
    "-x-evo-signature",
    "-x-evo-signature-wrapper",
];

/// Other attributes of elements with a signature.
const ATTRIBUTES: [(&str, &str); 5] = [
    ("data-smartmail", "gmail_signature"),
    // Zimbra.
    ("data-marker", "__SIG_PRE__"),
    ("data-marker", "__SIG_POST__"),
    // Spark.
    ("name", "messageSignatureSection"),
    // Outlook for Windows, along with `BOOKMARK`.
    ("name", "_MailAutoSig"),
];

/// Part of the style of what Word has split off a signature.
const BOOKMARK: &str = "mso-bookmark:_MailAutoSig";

/// The line break Apple Mail puts in front of the element with a signature.
const APPLE_BREAK: &str = "lineBreakAtBeginningOfSignature";

/// How deep to look for the start of an element.
const MAX_DEPTH: usize = 200;

/// The name without what web mailers put in front of it when they show the
/// message, which stays there if it is quoted: `x_`, `m_123`, or `yiv123`.
fn original_name(name: &str) -> &str {
    let name = name.trim_start_matches("x_");
    for prefix in ["m_", "yiv"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            let rest = rest.strip_prefix('-').unwrap_or(rest);
            let original = rest.trim_start_matches(|ch: char| ch.is_ascii_digit());
            if original.len() < rest.len() {
                return original;
            }
        }
    }
    name
}

fn has_id(token: &Token, ids: &[&str]) -> bool {
    let id = token.attribute("id").map(|id| original_name(id.trim()));
    id.is_some_and(|id| ids.contains(&id))
}

fn has_class(token: &Token, classes: &[&str]) -> bool {
    let names = token.attribute("class").unwrap_or_default();
    names
        .split_ascii_whitespace()
        .any(|name| classes.contains(&original_name(name)))
}

fn starts_signature(token: &Token) -> bool {
    has_id(token, &IDS)
        || has_class(token, &CLASSES)
        || ATTRIBUTES
            .iter()
            .any(|(name, value)| token.attribute(name) == Some(value))
        || token
            .attribute("style")
            .is_some_and(|style| style.replace(' ', "").contains(BOOKMARK))
}

/// Whether another message starts here.  Some programs put it into the element
/// with the signature.
fn starts_quote(token: &Token) -> bool {
    token.name == "blockquote"
        || has_class(token, &["gmail_quote", "moz-cite-prefix"])
        || has_id(token, &["divRplyFwdMsg", "appendonsend"])
}

/// Where the text starts, behind all spaces: those that indent a line only do so
/// at its start.
fn text_start(text: &str) -> Option<usize> {
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        let trimmed = ["&nbsp;", "&#160;"]
            .iter()
            .find_map(|space| trimmed.strip_prefix(space))
            .unwrap_or(trimmed);
        if trimmed.len() == rest.len() {
            break;
        }
        rest = trimmed;
    }
    (!rest.is_empty()).then(|| text.len() - rest.len())
}

/// Marks the signatures in the text of a page.
pub(crate) fn mark_in_html(page: &str) -> Cow<'_, str> {
    // Where the text of the current one starts and ends.
    let mut text: Option<(usize, usize)> = None;
    let mut found = Vec::new();
    let mut open: Vec<String> = Vec::new();
    // How many elements were open where it starts.
    let mut depth: Option<usize> = None;
    let mut follows_break = false;
    for token in Scanner::new(page) {
        match token.kind {
            Kind::Other => {}
            Kind::Text => {
                if open.last().is_some_and(|name| is_raw_text(name)) {
                    continue;
                }
                let Some(start) = text_start(token.raw) else {
                    continue;
                };
                follows_break = false;
                if depth.is_some() {
                    let end = token.range.start + token.raw.trim_end().len();
                    let start = text.map_or(token.range.start + start, |(start, _)| start);
                    text = Some((start, end));
                }
            }
            Kind::Start => {
                if starts_quote(&token) {
                    follows_break = false;
                    depth = None;
                    found.extend(text.take());
                } else if depth.is_none() && (follows_break || starts_signature(&token)) {
                    if !is_void(&token.name) {
                        follows_break = false;
                        depth = Some(open.len());
                    }
                } else if has_id(&token, &[APPLE_BREAK]) {
                    follows_break = true;
                }
                if !is_void(&token.name) {
                    open.push(token.name);
                }
            }
            Kind::End => {
                let is_open = |name: &String| *name == token.name;
                let Some(at) = open.iter().rev().take(MAX_DEPTH).position(is_open) else {
                    continue;
                };
                open.truncate(open.len() - 1 - at);
                follows_break = false;
                if depth.is_some_and(|depth| open.len() <= depth) {
                    depth = None;
                    found.extend(text.take());
                }
            }
        }
    }
    found.extend(text);
    if found.is_empty() {
        return Cow::Borrowed(page);
    }

    let mut output = String::with_capacity(page.len() + 6 * found.len());
    let mut position = 0;
    for (start, end) in found {
        output.push_str(&page[position..start]);
        output.push(START);
        output.push_str(&page[start..end]);
        output.push(END);
        position = end;
    }
    output.push_str(&page[position..]);
    Cow::Owned(output)
}

/// Marks all of `text` as a signature.
pub(crate) fn mark(text: &str) -> String {
    let content = text.trim_start();
    let indentation = &text[..text.len() - content.len()];
    format!("{indentation}{START}{content}{END}")
}

/// Shows what is marked in `style`, and removes the marks.  Text that has a color
/// keeps it.
pub(crate) fn dim_marked(lines: &mut [Line<'static>], style: Style) {
    let mut is_signature = false;
    for line in lines {
        let has_mark = |span: &Span| span.content.contains([START, END]);
        if !is_signature && !line.spans.iter().any(has_mark) {
            continue;
        }
        let mut spans = Vec::with_capacity(line.spans.len());
        for span in line.spans.drain(..) {
            for part in span.content.split_inclusive([START, END]) {
                let text = part.trim_end_matches([START, END]);
                if !text.is_empty() {
                    let mut span = Span::styled(text.to_string(), span.style);
                    if is_signature {
                        dim(&mut span, style);
                    }
                    spans.push(span);
                }
                match part.chars().next_back() {
                    Some(START) => is_signature = true,
                    Some(END) => is_signature = false,
                    _ => {}
                }
            }
        }
        line.spans = spans;
    }
}

fn dim(span: &mut Span, style: Style) {
    let color = span.style.fg.filter(|color| *color != Color::Reset);
    span.style = span.style.patch(style);
    span.style.fg = color.or(style.fg);
}

/// The lines of a plain text, with signatures in `style`.
pub(crate) fn text_lines(text: &str, style: Style) -> Vec<Line<'static>> {
    let is_signature = find_in_text(text);
    text.lines()
        .zip(is_signature)
        .map(|(line, is_signature)| match is_signature {
            true => Line::styled(line.to_string(), style),
            false => Line::raw(line.to_string()),
        })
        .collect()
}

/// How often a line is quoted, and the rest of it.
fn split_quote_marks(line: &str) -> (usize, &str) {
    let mut depth = 0;
    let mut rest = line;
    while let Some(quoted) = rest.strip_prefix('>') {
        depth += 1;
        rest = quoted.strip_prefix(' ').unwrap_or(quoted);
    }
    (depth, rest)
}

/// Which lines belong to a signature.  It starts with a line that consists of two
/// dashes and a space (RFC 3676, section 4.3), and goes on until the end of the
/// message or the quote it is in.
fn find_in_text(text: &str) -> Vec<bool> {
    let lines: Vec<_> = text.lines().map(split_quote_marks).collect();
    let mut found = vec![false; lines.len()];
    let mut start: Option<(usize, usize)> = None;
    for (idx, &(depth, line)) in lines.iter().enumerate() {
        if let Some((first, signature_depth)) = start
            && depth != signature_depth
        {
            start = None;
            if depth > signature_depth {
                let introduction = introduction(&lines[first + 1..idx]);
                found[idx - introduction..idx].fill(false);
            }
        }
        if start.is_none() && line == "-- " {
            start = Some((idx, depth));
        }
        found[idx] = start.is_some();
    }
    found
}

/// The number of lines at the end that say where the quote below them is from.
fn introduction(lines: &[(usize, &str)]) -> usize {
    let is_blank = |line: &&(usize, &str)| line.1.trim().is_empty();
    let blank = lines.iter().rev().take_while(is_blank).count();
    let text = &lines[..lines.len() - blank];
    if !text
        .last()
        .is_some_and(|line| line.1.trim_end().ends_with(':'))
    {
        return 0;
    }
    let count = text.iter().rev().take_while(|line| !is_blank(line)).count();
    // Without an empty line above, it can't be told from the signature.
    let count = if count == text.len() { 1 } else { count };
    blank + count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Theme;
    use crate::viewer::render_document;
    use std::io::Cursor;

    /// What is marked, and what the page says without the marks.
    fn marked(page: &str) -> (Vec<String>, String) {
        let marked = mark_in_html(page).into_owned();
        let parts = marked.split(START).skip(1);
        let parts = parts.map(|part| part.split(END).next().unwrap().to_string());
        (parts.collect(), marked.replace([START, END], ""))
    }

    #[test]
    fn signatures_of_mail_programs_are_found() {
        for signature in [
            "<div class=\"gmail_signature\" data-smartmail=\"gmail_signature\">Rob</div>",
            "<div class='a m_-3794149014281513344gmail_signature'>Rob</div>",
            "<div data-smartmail=gmail_signature><div>Rob</div></div>",
            "<div id=\"Signature\"><p>Rob</div>",
            "<div id=\"x_x_Signature\">Rob</div>",
            "<div id=\"ms-outlook-mobile-signature\" dir=\"auto\">Rob</div>",
            "<div id=\"AppleMailSignature\">Rob</div>",
            "<br id=\"lineBreakAtBeginningOfSignature\">\n<div dir=\"ltr\">Rob</div>",
            "<p><a name=\"_MailAutoSig\"><span>Rob</span></a></p>",
            "<span style='mso-bookmark: _MailAutoSig'>Rob</span>",
            "<pre class=\"moz-signature\" cols=\"72\">Rob</pre>",
            "<div class=\"protonmail_signature_block\">Rob</div>",
            "<div data-marker=\"__SIG_PRE__\">Rob</div>",
            "<div name=\"messageSignatureSection\">Rob</div>",
            "<div id=\"Zm-_Id_-Sgn\">Rob</div>",
        ] {
            let page = format!("<body><div>Hello</div>{signature}<div>Below</div></body>");
            let (parts, rest) = marked(&page);
            assert_eq!(parts, ["Rob"], "{signature}");
            assert_eq!(rest, page);
        }
    }

    #[test]
    fn other_text_is_no_signature() {
        for page in [
            "<div class=\"signature-of-the-times\">News</div>",
            "<p id=\"m_Signature\">a</p>",
            "<div class=\"gmail_signature\"><img src=\"a.png\"><br>&nbsp; </div><p>a</p>",
            "<div class=\"gmail_signature\"><style>a { color: red }</style></div>a",
        ] {
            assert!(matches!(mark_in_html(page), Cow::Borrowed(_)), "{page}");
        }
    }

    #[test]
    fn a_signature_ends_where_a_quote_starts() {
        let (parts, _) = marked(
            "<div id=\"AppleMailSignature\">Rob<br>Berlin<blockquote>Hi\
             <div class=\"moz-signature\">Jane</div>Bye</blockquote>Below</div>",
        );
        assert_eq!(parts, ["Rob<br>Berlin", "Jane"]);
    }

    #[test]
    fn only_the_signature_is_dimmed() {
        let page = "<p>Hello</p><div class=\"gmail_signature\">&nbsp; Rob <b>B</b><br>\
                    <a href=\"https://example.com\">Web</a> site</div><p>Below</p>";
        let document = tdoc::html::parse(Cursor::new(mark_in_html(page).as_ref())).unwrap();
        let mut lines = render_document(&document, 40, Theme::Dark).unwrap();
        dim_marked(&mut lines, Style::new().fg(Color::Gray));
        let text: Vec<_> = lines.iter().map(|line| line.to_string()).collect();
        assert!(text.contains(&"  Rob B".to_string()), "{text:?}");
        let dimmed = lines.iter().flat_map(|line| &line.spans);
        let dimmed = dimmed.filter(|span| span.style.fg == Some(Color::Gray));
        let dimmed: Vec<_> = dimmed.map(|span| span.content.trim()).collect();
        assert_eq!(dimmed.concat(), "RobB¹ site", "{lines:?}");
    }

    #[test]
    fn a_line_with_two_dashes_and_a_space_starts_a_signature() {
        let dimmed = |text: &str| -> Vec<String> {
            let found = find_in_text(text);
            let lines = text.lines().zip(found).filter(|(_, is_found)| *is_found);
            lines.map(|(line, _)| line.to_string()).collect()
        };
        assert_eq!(
            dimmed("Hello\r\n-- \r\nRob\r\n\r\nBerlin\r\n"),
            ["-- ", "Rob", "", "Berlin"]
        );
        for text in [
            "Hello\n--\nRob",
            "Hello\n--- \nRob",
            " -- \nRob",
            "a -- \nb",
        ] {
            assert!(dimmed(text).is_empty(), "{text}");
        }
        assert_eq!(
            dimmed("Yes\n> Hi\n> -- \n> Jane\nNo\n>> a\n>> -- \n>> b\n> c"),
            ["> -- ", "> Jane", ">> -- ", ">> b"]
        );
        // The signature may be above the quote.
        assert_eq!(
            dimmed("Yes\n\n-- \nRob\n\nOn Monday,\nJane wrote:\n\n> Hi\n\nBye"),
            ["-- ", "Rob", ""]
        );
        assert_eq!(dimmed("-- \nRob\nJane wrote:\n> Hi"), ["-- ", "Rob"]);
    }
}
