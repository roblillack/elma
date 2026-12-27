//! The links in a message: finding them, telling where they are once the text is
//! laid out, and the popup to pick one from.

use crate::signatures;
use ratatui::text::Line;
use std::ops::Range;
use tdoc::{Document, InlineStyle, Paragraph, Span, paragraph::ChecklistItem};
use unicode_width::UnicodeWidthChar;
use url::{Position, Url};

/// What a link may lead to.  Others could start a program with whatever the
/// sender wants it to do.
const SCHEMES: [&str; 3] = ["https", "http", "mailto"];

/// The digits of the number behind every character of a link in a document.
///
/// They are invisible and take no space, so they make it through the conversion
/// to styled lines, which may put parts of several links on one line.
const MARKS: [char; 2] = ['\u{2061}', '\u{2062}'];

/// Makes one emoji of several.
const JOINER: char = '\u{200d}';

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Link {
    /// What the message says, which may be anything.
    pub(crate) text: String,
    /// Where it really leads.  Characters of other scripts in the name of the
    /// host are encoded (`xn--`), so they do not pass for Latin ones.
    pub(crate) url: Url,
}

impl Link {
    /// The address in no more than `width` columns, always with the end of the
    /// host, as that is what says whose it is.
    pub(crate) fn address_within(&self, width: usize) -> String {
        // A URL is ASCII all the way through, once it was parsed.
        let url = self.url.as_str();
        let host_end = self.url[..Position::AfterHost].len();
        if url.len() <= width {
            url.to_string()
        } else if width < 3 {
            String::new()
        } else if host_end < width {
            format!("{}…", &url[..width - 1])
        } else {
            format!("…{}…", &url[host_end + 2 - width..host_end])
        }
    }
}

/// A piece of a link within a line of text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkPart {
    /// The number of the link in the message.
    pub(crate) link: usize,
    pub(crate) line: usize,
    /// Where it is in the line, counted in characters.
    pub(crate) chars: Range<usize>,
}

/// The links of a message, in order.
#[derive(Default)]
pub(crate) struct Links(Vec<Link>);

impl Links {
    pub(crate) fn into_vec(self) -> Vec<Link> {
        self.0
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// The number of the link, if it is one to follow.
    fn add(&mut self, text: &str, target: &str) -> Option<usize> {
        let url = parse_target(target)?;
        let text: String = text.chars().filter(|ch| !is_invisible(*ch)).collect();
        self.0.push(Link {
            text: text.split_whitespace().collect::<Vec<_>>().join(" "),
            url,
        });
        Some(self.0.len() - 1)
    }

    /// Add the links of `document`, and mark them in there for [`take_marks`].
    /// Addresses that are written out become links as well.
    pub(crate) fn mark_document(&mut self, document: &mut Document) {
        self.mark_paragraphs(&mut document.paragraphs);
    }

    fn mark_paragraphs(&mut self, paragraphs: &mut [Paragraph]) {
        for paragraph in paragraphs {
            match paragraph {
                Paragraph::Text { content }
                | Paragraph::Header1 { content }
                | Paragraph::Header2 { content }
                | Paragraph::Header3 { content }
                | Paragraph::Header4 { content }
                | Paragraph::Header5 { content }
                | Paragraph::Header6 { content }
                | Paragraph::CodeBlock { content, .. } => self.mark_spans(content),
                Paragraph::Quote { children }
                | Paragraph::Alert { children, .. }
                | Paragraph::Footnote { children, .. } => self.mark_paragraphs(children),
                Paragraph::OrderedList { entries } | Paragraph::UnorderedList { entries } => {
                    for entry in entries {
                        self.mark_paragraphs(entry);
                    }
                }
                Paragraph::Checklist { items } => self.mark_checklist(items),
                Paragraph::Table { rows } => {
                    for cell in rows.iter_mut().flat_map(|row| &mut row.cells) {
                        self.mark_spans(&mut cell.content);
                    }
                }
                Paragraph::DefinitionList { items } => {
                    for item in items {
                        for term in &mut item.terms {
                            self.mark_spans(term);
                        }
                        self.mark_paragraphs(&mut item.definition);
                    }
                }
                Paragraph::HorizontalRule => {}
            }
        }
    }

    fn mark_checklist(&mut self, items: &mut [ChecklistItem]) {
        for item in items {
            self.mark_spans(&mut item.content);
            self.mark_checklist(&mut item.children);
        }
    }

    fn mark_spans(&mut self, spans: &mut [Span]) {
        for span in spans {
            // Marks of the sender would pass one link off as another.
            span.text.retain(|ch| !MARKS.contains(&ch));
            match &span.link_target {
                Some(target) if span.style == InlineStyle::Link => {
                    span.children.iter_mut().for_each(remove_marks);
                    if let Some(link) = self.add(&text_of(span), target) {
                        mark_span(span, link);
                    }
                }
                _ if span.style == InlineStyle::Footnote => {}
                _ => {
                    let written_out = self.split_text(&span.text);
                    self.mark_spans(&mut span.children);
                    if !written_out.is_empty() {
                        span.text.clear();
                        span.children.splice(0..0, written_out);
                    }
                }
            }
        }
    }

    /// `text` as spans, with the addresses in it as links.  Empty if there are
    /// none.
    fn split_text(&mut self, text: &str) -> Vec<Span> {
        let mut spans = Vec::new();
        let mut position = 0;
        for range in addresses(text) {
            let address = &text[range.clone()];
            let Some(link) = self.add(address, address) else {
                continue;
            };
            if position < range.start {
                spans.push(Span::new_text(&text[position..range.start]));
            }
            let mut span = Span::new_styled(InlineStyle::Link).with_link_target(address);
            span.text = address.to_string();
            mark_span(&mut span, link);
            spans.push(span);
            position = range.end;
        }
        if !spans.is_empty() && position < text.len() {
            spans.push(Span::new_text(&text[position..]));
        }
        spans
    }

    /// Add the addresses that are written out in `text`.
    pub(crate) fn add_text(&mut self, text: &str) {
        for range in addresses(text) {
            let address = &text[range];
            self.add(address, address);
        }
    }
}

/// `links` with each of them only once.
pub(crate) fn without_repetitions(links: &[Link]) -> Vec<Link> {
    let mut different: Vec<Link> = Vec::new();
    for link in links {
        if !different.contains(link) {
            different.push(link.clone());
        }
    }
    different
}

fn parse_target(target: &str) -> Option<Url> {
    let url = Url::parse(target.trim()).ok()?;
    SCHEMES.contains(&url.scheme()).then_some(url)
}

/// Where addresses are written out in `text`.
fn addresses(text: &str) -> impl Iterator<Item = Range<usize>> {
    let is_end = |ch: char| {
        ch.is_whitespace() || ch.is_control() || "<>\"`".contains(ch) || signatures::is_mark(ch)
    };
    let mut next = 0;
    text.split_inclusive(is_end).filter_map(move |word| {
        let at = next;
        next += word.len();
        let word = word.trim_end_matches(is_end);
        let lower = word.to_ascii_lowercase();
        let start = SCHEMES
            .iter()
            .filter_map(|scheme| match *scheme {
                "mailto" => lower.find("mailto:"),
                scheme => lower.find(&format!("{scheme}://")),
            })
            .min()?;
        let start_in_text = at + start;
        Some(start_in_text..start_in_text + without_punctuation(&word[start..]).len())
    })
}

fn remove_marks(span: &mut Span) {
    span.text.retain(|ch| !MARKS.contains(&ch));
    span.children.iter_mut().for_each(remove_marks);
}

/// Put the number of the `link` behind every character of `span`.
fn mark_span(span: &mut Span, link: usize) {
    // The first digit is never 0, which tells how many there are.
    let number = link + 1;
    let mark: String = (0..=number.ilog2())
        .rev()
        .map(|digit| MARKS[number >> digit & 1])
        .collect();
    mark_text(span, &mark);
}

fn mark_text(span: &mut Span, mark: &str) {
    let mut marked = String::with_capacity(span.text.len() * (1 + mark.len()));
    let mut chars = span.text.chars().peekable();
    // Whether there is something to see that the mark can belong to.
    let mut is_visible = false;
    while let Some(ch) = chars.next() {
        marked.push(ch);
        is_visible = !ch.is_whitespace() && (is_visible || takes_space(ch));
        // What is made up of several characters stays together.
        let goes_on = ch == JOINER || chars.peek().is_some_and(|next| !takes_space(*next));
        if is_visible && !goes_on {
            marked.push_str(mark);
        }
    }
    span.text = marked;
    for child in &mut span.children {
        mark_text(child, mark);
    }
}

fn takes_space(ch: char) -> bool {
    // Control characters have no width, but something is shown in their place.
    ch.width() != Some(0)
}

/// Remove the marks from the lines a document was turned into, and tell which
/// links they were for.
pub(crate) fn take_marks(lines: &mut [Line<'_>]) -> Vec<LinkPart> {
    let mut parts: Vec<LinkPart> = Vec::new();
    for (index, line) in lines.iter_mut().enumerate() {
        if !line.spans.iter().any(|span| span.content.contains(MARKS)) {
            continue;
        }
        let first = parts.len();
        let mut add = |chars: &[char], number: usize| {
            let visible_before = |end: usize| {
                let visible = chars[..end].iter().rposition(|ch| takes_space(*ch));
                visible.unwrap_or(end)
            };
            let mut start = visible_before(chars.len());
            while start > 1 && chars[start - 1] == JOINER {
                start = visible_before(start - 1);
            }
            let last = parts[first..]
                .iter_mut()
                .rfind(|part| part.link + 1 == number);
            match last {
                // Spaces are not marked.
                Some(part) if is_blank(&chars[part.chars.end..start]) => {
                    part.chars.end = chars.len();
                }
                _ => parts.push(LinkPart {
                    link: number - 1,
                    line: index,
                    chars: start..chars.len(),
                }),
            }
        };
        let mut chars: Vec<char> = Vec::new();
        let mut number = 0;
        for span in &mut line.spans {
            let mut text = String::with_capacity(span.content.len());
            for ch in span.content.chars() {
                if let Some(digit) = MARKS.iter().position(|mark| *mark == ch) {
                    number = number << 1 | digit;
                    continue;
                }
                if number > 0 {
                    add(&chars, number);
                    number = 0;
                }
                chars.push(ch);
                text.push(ch);
            }
            span.content = text.into();
        }
        if number > 0 {
            add(&chars, number);
        }
    }
    parts
}

fn is_blank(chars: &[char]) -> bool {
    chars
        .iter()
        .all(|ch| ch.is_whitespace() || !takes_space(*ch))
}

/// Where the addresses written out in `lines` are, which are the same as those of
/// [`Links::add_text`].  The first of them has the number `first`.
pub(crate) fn find_in_lines(lines: &[Line<'_>], first: usize) -> Vec<LinkPart> {
    let mut parts = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let text = line.to_string();
        for range in addresses(&text) {
            if parse_target(&text[range.clone()]).is_some() {
                let start = text[..range.start].chars().count();
                parts.push(LinkPart {
                    link: first + parts.len(),
                    line: index,
                    chars: start..start + text[range].chars().count(),
                });
            }
        }
    }
    parts
}

fn text_of(span: &Span) -> String {
    let mut text = span.text.clone();
    for child in &span.children {
        text.push_str(&text_of(child));
    }
    text
}

/// Characters that take no space, or that change the order of others.
fn is_invisible(ch: char) -> bool {
    (ch.is_control() && !ch.is_whitespace())
        || matches!(
            ch,
            '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
        )
}

/// `url` without what belongs to the sentence around it.
fn without_punctuation(url: &str) -> &str {
    let mut url = url;
    loop {
        let is_unpaired = |open: char, close: char| {
            url.ends_with(close) && url.matches(close).count() > url.matches(open).count()
        };
        let is_extra = url.ends_with(['.', ',', ';', ':', '!', '?', '\'', '*', '’', '”'])
            || is_unpaired('(', ')')
            || is_unpaired('[', ']')
            || is_unpaired('{', '}');
        match url.char_indices().next_back() {
            Some((last, _)) if is_extra => url = &url[..last],
            _ => return url,
        }
    }
}

/// The popup with the links of a message, while it is open.
pub(crate) struct LinkPicker {
    links: Vec<Link>,
    selected: usize,
}

impl LinkPicker {
    /// `None` if there is nothing to pick from.
    pub(crate) fn new(links: Vec<Link>) -> Option<Self> {
        (!links.is_empty()).then_some(Self { links, selected: 0 })
    }

    pub(crate) fn links(&self) -> &[Link] {
        &self.links
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_link(&self) -> &Link {
        &self.links[self.selected]
    }

    pub(crate) fn select(&mut self, index: usize) {
        self.selected = index.min(self.links.len() - 1);
    }

    pub(crate) fn move_by(&mut self, delta: isize) {
        self.select(self.selected.saturating_add_signed(delta));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn found(add: impl Fn(&mut Links)) -> Vec<(String, String)> {
        let mut links = Links::default();
        add(&mut links);
        without_repetitions(&links.into_vec())
            .into_iter()
            .map(|link| (link.text, link.url.to_string()))
            .collect()
    }

    fn in_html(source: &str) -> Vec<(String, String)> {
        let document = tdoc::html::parse(Cursor::new(source)).unwrap();
        found(|links| links.mark_document(&mut document.clone()))
    }

    fn in_text(source: &str) -> Vec<String> {
        let links = found(|links| links.add_text(source));
        links.into_iter().map(|(_, url)| url).collect()
    }

    #[test]
    fn links_are_found_wherever_they_are() {
        let links = in_html(
            "<h1><a href='https://a.example/1'>One</a></h1>\
             <p>Text <b>and <a href='https://a.example/2'>number <i>two</i></a></b></p>\
             <ul><li><a href='https://a.example/3'>3</a><ul><li><a href='https://a.example/4'>4</a></ul></ul>\
             <blockquote><p><a href='https://a.example/5'>5</a></blockquote>\
             <table><tr><th>x<th>y<tr><td><a href='https://a.example/6'>6</a><td>z</table>\
             <p>https://a.example/7 <a href='https://a.example/5'>5</a></p>",
        );
        let urls: Vec<_> = links.iter().map(|(_, url)| url.as_str()).collect();
        let expected: Vec<_> = (1..=7)
            .map(|number| format!("https://a.example/{number}"))
            .collect();
        assert_eq!(urls, expected);
        assert_eq!(links[1].0, "number two");
    }

    #[test]
    fn a_link_cannot_hide_where_it_leads() {
        assert_eq!(
            in_html(
                "<p><a href='https://pаypal.com/login'>https://paypal.com\u{202e}/\u{200b}login</a></p>"
            ),
            [(
                "https://paypal.com/login".to_string(),
                "https://xn--pypal-4ve.com/login".to_string()
            )]
        );
    }

    #[test]
    fn only_links_to_pages_and_addresses_count() {
        assert_eq!(
            in_html(
                "<p><a href='javascript:x'>a</a> <a href='file:///etc/passwd'>b</a> \
                 <a href='#top'>c</a> <a href='steam://run/1'>d</a> \
                 <a href='MAILTO:ann@example.com?subject=Hi'>e</a></p>"
            ),
            [(
                "e".to_string(),
                "mailto:ann@example.com?subject=Hi".to_string()
            )]
        );
    }

    #[test]
    fn addresses_in_text_end_where_the_sentence_goes_on() {
        assert_eq!(
            in_text(
                "See https://a.example/x. (Or http://b.example/y_(z)), <https://c.example/?q=1&r=2>\n\
                 url=HTTPS://D.example/! mailto:ann@example.com, http:// nohttps"
            ),
            [
                "https://a.example/x",
                "http://b.example/y_(z)",
                "https://c.example/?q=1&r=2",
                "https://d.example/",
                "mailto:ann@example.com",
            ]
        );
    }

    /// What is found of each link once `source` is laid out in `width` columns,
    /// line by line, and the addresses the links lead to.
    fn laid_out(source: &str, width: u16) -> (Vec<Vec<String>>, Vec<String>) {
        let mut document = tdoc::html::parse(Cursor::new(source)).unwrap();
        let mut links = Links::default();
        links.mark_document(&mut document);
        let theme = crate::ui::ThemeKind::Dark.into();
        let mut lines =
            crate::viewer::render_without_targets(&document, width, theme).expect("some lines");
        let parts = take_marks(&mut lines);
        let mut texts = vec![Vec::new(); links.len()];
        for part in parts {
            let line = lines[part.line].to_string();
            assert!(!line.contains(MARKS), "{line:?}");
            let text = line.chars().skip(part.chars.start).take(part.chars.len());
            texts[part.link].push(text.collect());
        }
        let urls = links.into_vec();
        let urls = urls.into_iter().map(|link| link.url.to_string());
        (texts, urls.collect())
    }

    #[test]
    fn links_are_found_again_in_the_lines() {
        let (texts, urls) = laid_out(
            "<p>One <a href='https://a.example/1'>two <b>three</b> four five</a>, \
             <a href='#top'>top</a> https://a.example/2.</p>\
             <pre>x = https://a.example/3\nhttps://a.example/4/and/more\n</pre>\
             <ul><li><a href='https://a.example/5'>Shop</a></ul>",
            22,
        );
        assert_eq!(texts[0], ["two three four", "five"]);
        assert_eq!(texts[1], ["https://a.example/2"]);
        assert_eq!(texts[2], ["https://a.example/", "3"]);
        assert_eq!(texts[3], ["https://a.example/4/an", "d/more"]);
        assert_eq!(texts[4], ["Shop"]);
        let expected = ["1", "2", "3", "4/and/more", "5"];
        assert_eq!(
            urls,
            expected.map(|path| format!("https://a.example/{path}"))
        );
    }

    /// The lines of the cells in a row alternate.
    #[test]
    fn links_next_to_each_other_in_a_table_are_told_apart() {
        let (texts, _) = laid_out(
            "<table><tr><th>A<th>B<tr><td><a href='https://a.example/'>one two three four</a>\
             <td><a href='https://b.example/'>five six seven eight nine</a></table>",
            24,
        );
        assert!(texts[0].len() > 1 && texts[1].len() > 1, "{texts:?}");
        assert_eq!(texts[0].join(" "), "one two three four");
        assert_eq!(texts[1].join(" "), "five six seven eight nine");
    }

    #[test]
    fn characters_that_belong_together_stay_together() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let (texts, _) = laid_out(
            &format!("<p>a<a href='https://a.example/'>{family} e\u{301}\u{2063}!</a>b</p>"),
            40,
        );
        assert_eq!(texts, [[format!("{family} e\u{301}\u{2063}!")]]);
    }

    #[test]
    fn a_message_cannot_bring_its_own_marks() {
        let forged = MARKS[1];
        let (texts, _) = laid_out(
            &format!(
                "<p>good{forged} <a href='#{forged}'></a> \
                 <a href='https://a.example/'>b{forged}{forged}ad</a></p>"
            ),
            40,
        );
        assert_eq!(texts, [["bad"]]);
    }

    #[test]
    fn addresses_in_lines_have_the_same_numbers() {
        let text = "https://a.example/ http:// (https://b.example/)\n> ä mailto:c@example.com";
        let mut links = Links::default();
        links.add_text(text);
        let lines: Vec<_> = text.lines().map(Line::raw).collect();
        let parts = find_in_lines(&lines, 5);
        assert_eq!(parts.len(), links.len());
        let last = LinkPart {
            link: 7,
            line: 1,
            chars: 4..24,
        };
        assert_eq!(parts[2], last);
    }

    #[test]
    fn a_shortened_address_still_says_whose_it_is() {
        let link = |url: &str| Link {
            text: String::new(),
            url: Url::parse(url).unwrap(),
        };
        let page = link("https://a.example/some/page");
        assert_eq!(page.address_within(27), "https://a.example/some/page");
        assert_eq!(page.address_within(20), "https://a.example/s…");
        for url in [
            "https://www.bank.example@evil.example/login",
            "https://www.bank.example.evil.example/login",
        ] {
            assert_eq!(link(url).address_within(14), "…evil.example…");
        }
        assert_eq!(page.address_within(2), "");
    }
}
