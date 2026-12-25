//! The links in a message, and the popup to pick one from.

use tdoc::{Document, InlineStyle, Paragraph, Span, paragraph::ChecklistItem};
use url::Url;

/// What a link may lead to.  Others could start a program with whatever the
/// sender wants it to do.
const SCHEMES: [&str; 3] = ["https", "http", "mailto"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Link {
    /// What the message says, which may be anything.
    pub(crate) text: String,
    /// Where it really leads.  Characters of other scripts in the name of the
    /// host are encoded (`xn--`), so they do not pass for Latin ones.
    pub(crate) url: Url,
}

/// The links of a message, in order and without repetitions.
#[derive(Default)]
pub(crate) struct Links(Vec<Link>);

impl Links {
    pub(crate) fn into_vec(self) -> Vec<Link> {
        self.0
    }

    fn add(&mut self, text: &str, target: &str) {
        let Ok(url) = Url::parse(target.trim()) else {
            return;
        };
        if !SCHEMES.contains(&url.scheme()) {
            return;
        }
        let text: String = text.chars().filter(|ch| !is_invisible(*ch)).collect();
        let link = Link {
            text: text.split_whitespace().collect::<Vec<_>>().join(" "),
            url,
        };
        if !self.0.contains(&link) {
            self.0.push(link);
        }
    }

    pub(crate) fn add_document(&mut self, document: &Document) {
        self.add_paragraphs(&document.paragraphs);
    }

    fn add_paragraphs(&mut self, paragraphs: &[Paragraph]) {
        for paragraph in paragraphs {
            self.add_spans(paragraph.content());
            self.add_paragraphs(paragraph.children());
            for entry in paragraph.entries() {
                self.add_paragraphs(entry);
            }
            self.add_checklist(paragraph.checklist_items());
            for cell in paragraph.rows().iter().flat_map(|row| &row.cells) {
                self.add_spans(&cell.content);
            }
            for item in paragraph.definition_items() {
                for term in &item.terms {
                    self.add_spans(term);
                }
                self.add_paragraphs(&item.definition);
            }
        }
    }

    fn add_checklist(&mut self, items: &[ChecklistItem]) {
        for item in items {
            self.add_spans(&item.content);
            self.add_checklist(&item.children);
        }
    }

    fn add_spans(&mut self, spans: &[Span]) {
        for span in spans {
            match &span.link_target {
                Some(target) if span.style == InlineStyle::Link => {
                    self.add(&text_of(span), target);
                }
                _ => {
                    self.add_text(&span.text);
                    self.add_spans(&span.children);
                }
            }
        }
    }

    /// Add the addresses that are written out in `text`.
    pub(crate) fn add_text(&mut self, text: &str) {
        let is_end = |ch: char| ch.is_whitespace() || ch.is_control() || "<>\"`".contains(ch);
        for word in text.split(is_end) {
            let lower = word.to_ascii_lowercase();
            let start = SCHEMES
                .iter()
                .filter_map(|scheme| match *scheme {
                    "mailto" => lower.find("mailto:"),
                    scheme => lower.find(&format!("{scheme}://")),
                })
                .min();
            if let Some(start) = start {
                let target = without_punctuation(&word[start..]);
                self.add(target, target);
            }
        }
    }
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
        links
            .into_vec()
            .into_iter()
            .map(|link| (link.text, link.url.to_string()))
            .collect()
    }

    fn in_html(source: &str) -> Vec<(String, String)> {
        let document = tdoc::html::parse(Cursor::new(source)).unwrap();
        found(|links| links.add_document(&document))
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
}
