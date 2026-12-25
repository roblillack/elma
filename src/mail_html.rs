//! The HTML of other people's messages and of signatures, made ready to become
//! part of a message that is being written.
//!
//! [`embed`] turns a whole page into a single element: balanced, so nothing in
//! it can end the element early, without anything the user would not get to see
//! in Elma, such as scripts and comments, and with its style sheets limited to
//! the element.

use crate::mailto::percent_decode;
use std::ops::Range;

/// Marks the parts of a message Elma has to find again: in the editor, and in a
/// stored draft.  Never sent.
pub(crate) const MARKER: &str = "data-elma";

/// Keeps an editor from changing an element.
pub(crate) const LOCK: &str = "contenteditable";

/// Elements that go with everything inside of them.
const DROPPED: [&str; 14] = [
    "applet", "canvas", "iframe", "math", "nav", "noembed", "noframes", "object", "script", "svg",
    "template", "textarea", "title", "xmp",
];

/// Elements whose tags are left out, but not what is between them.
const UNWRAPPED: [&str; 11] = [
    "html", "head", "body", "form", "noscript", "base", "link", "meta", "input", "frame",
    "frameset",
];

/// What is inside of these is text, whatever it looks like.
const RAW_TEXT: [&str; 8] = [
    "iframe", "noembed", "noframes", "script", "style", "textarea", "title", "xmp",
];

const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "frame", "hr", "img", "input", "link", "meta", "source",
    "track", "wbr",
];

/// Elements that end by themselves where their container does.
const OPTIONAL_END: [&str; 15] = [
    "p", "li", "dt", "dd", "td", "th", "tr", "thead", "tbody", "tfoot", "caption", "colgroup",
    "option", "optgroup", "rp",
];

const TABLE_PARTS: [&str; 8] = [
    "table", "caption", "thead", "tbody", "tfoot", "tr", "td", "th",
];

const INLINE: [&str; 34] = [
    "a", "abbr", "acronym", "b", "bdi", "bdo", "big", "cite", "code", "data", "del", "dfn", "em",
    "font", "i", "ins", "kbd", "label", "mark", "nobr", "q", "s", "samp", "small", "span",
    "strike", "strong", "sub", "sup", "time", "tt", "u", "var", "blink",
];

const URL_ATTRIBUTES: [&str; 8] = [
    "action",
    "background",
    "cite",
    "href",
    "longdesc",
    "poster",
    "src",
    "xlink:href",
];

/// Whether the element never has any content.
pub(crate) fn is_void(name: &str) -> bool {
    VOID.contains(&name)
}

/// Whether what is inside of the element is not HTML.
pub(crate) fn is_raw_text(name: &str) -> bool {
    RAW_TEXT.contains(&name)
}

fn is_inline(name: &str) -> bool {
    // Word writes `<o:p>` and the like.
    INLINE.contains(&name) || name.contains(':')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Start,
    End,
    /// A comment, a doctype, or anything else without a meaning of its own.
    Other,
}

pub(crate) struct Token<'a> {
    pub(crate) kind: Kind,
    pub(crate) raw: &'a str,
    pub(crate) range: Range<usize>,
    /// Lowercase; empty unless it is a tag.
    pub(crate) name: String,
}

struct Attribute<'a> {
    /// Lowercase.
    name: String,
    /// As it is written in the source, entities included.
    value: Option<&'a str>,
    raw: &'a str,
}

/// Splits HTML up in the same places as a browser.
pub(crate) struct Scanner<'a> {
    source: &'a str,
    position: usize,
    /// The element whose text comes next, if it takes everything literally.
    raw_text: Option<String>,
}

impl<'a> Scanner<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        Self {
            source,
            position: 0,
            raw_text: None,
        }
    }

    fn token(&mut self, kind: Kind, end: usize, name: String) -> Token<'a> {
        let range = self.position..end;
        self.position = end;
        Token {
            kind,
            raw: &self.source[range.clone()],
            range,
            name,
        }
    }
}

impl<'a> Iterator for Scanner<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let rest = &self.source[self.position..];
        if rest.is_empty() {
            return None;
        }
        if let Some(name) = self.raw_text.take() {
            let end = find_end_tag(rest, &name).unwrap_or(rest.len());
            if end > 0 {
                return Some(self.token(Kind::Text, self.position + end, String::new()));
            }
        }

        let bytes = rest.as_bytes();
        let is_tag = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_alphabetic);
        if bytes[0] == b'<' {
            if let Some(comment) = rest.strip_prefix("<!--") {
                let length = if comment.starts_with('>') {
                    5
                } else {
                    comment.find("-->").map_or(rest.len(), |at| at + 7)
                };
                return Some(self.token(Kind::Other, self.position + length, String::new()));
            }
            let is_end = bytes.get(1) == Some(&b'/');
            if is_tag(1) || (is_end && is_tag(2)) {
                let start = if is_end { 2 } else { 1 };
                let name_length = rest[start..]
                    .find(|ch: char| ch.is_ascii_whitespace() || ch == '/' || ch == '>')
                    .unwrap_or(rest.len() - start);
                let name = rest[start..start + name_length].to_ascii_lowercase();
                let Some(length) = tag_length(rest, start + name_length) else {
                    // A tag that never ends is not shown by any browser.
                    return Some(self.token(Kind::Other, self.source.len(), String::new()));
                };
                let kind = if is_end { Kind::End } else { Kind::Start };
                if kind == Kind::Start && RAW_TEXT.contains(&name.as_str()) {
                    self.raw_text = Some(name.clone());
                }
                return Some(self.token(kind, self.position + length, name));
            }
            if matches!(bytes.get(1), Some(b'!' | b'?' | b'/')) {
                let length = rest.find('>').map_or(rest.len(), |at| at + 1);
                return Some(self.token(Kind::Other, self.position + length, String::new()));
            }
        }
        // The first character may be a `<` that starts nothing.
        let start = usize::from(bytes[0] == b'<');
        let length = rest[start..].find('<').map_or(rest.len(), |at| start + at);
        Some(self.token(Kind::Text, self.position + length, String::new()))
    }
}

/// Where `</name` starts in the text of an element that takes it literally.
fn find_end_tag(text: &str, name: &str) -> Option<usize> {
    text.match_indices("</").map(|(at, _)| at).find(|at| {
        let rest = &text.as_bytes()[at + 2..];
        rest.len() >= name.len()
            && rest[..name.len()].eq_ignore_ascii_case(name.as_bytes())
            && rest
                .get(name.len())
                .is_none_or(|next| next.is_ascii_whitespace() || matches!(next, b'/' | b'>'))
    })
}

/// How long the tag at the start of `text` is, given where its name ends.
fn tag_length(text: &str, name_end: usize) -> Option<usize> {
    let mut position = name_end;
    while let Some((_, next)) = next_attribute(text, position) {
        position = next;
    }
    let end = skip(text, position, |ch| ch.is_ascii_whitespace() || ch == b'/');
    text[end..].starts_with('>').then_some(end + 1)
}

fn skip(text: &str, from: usize, is_skipped: impl Fn(u8) -> bool) -> usize {
    text.as_bytes()[from..]
        .iter()
        .position(|ch| !is_skipped(*ch))
        .map_or(text.len(), |at| from + at)
}

/// The attribute at or after `position`, and where to look for the next one.
fn next_attribute(text: &str, position: usize) -> Option<(Attribute<'_>, usize)> {
    let start = skip(text, position, |ch| ch.is_ascii_whitespace() || ch == b'/');
    if matches!(text.as_bytes().get(start), None | Some(b'>')) {
        return None;
    }
    let is_name = |ch: u8| !(ch.is_ascii_whitespace() || matches!(ch, b'/' | b'>' | b'='));
    // A name may start with an equals sign.
    let name_end = match text.as_bytes()[start] {
        b'=' => skip(text, start + 1, is_name),
        _ => skip(text, start, is_name),
    };
    let equals = skip(text, name_end, |ch| ch.is_ascii_whitespace());
    let mut end = name_end;
    let mut value = None;
    if text.as_bytes().get(equals) == Some(&b'=') {
        let from = skip(text, equals + 1, |ch| ch.is_ascii_whitespace());
        match text.as_bytes().get(from) {
            Some(quote @ (b'"' | b'\'')) => {
                let close = skip(text, from + 1, |ch| ch != *quote);
                value = Some(&text[from + 1..close]);
                end = (close + 1).min(text.len());
            }
            _ => {
                end = skip(text, from, |ch| !ch.is_ascii_whitespace() && ch != b'>');
                value = Some(&text[from..end]);
            }
        }
    }
    let attribute = Attribute {
        name: text[start..name_end].to_ascii_lowercase(),
        value,
        raw: &text[start..end],
    };
    Some((attribute, end))
}

impl<'a> Token<'a> {
    fn attributes(&self) -> Vec<Attribute<'a>> {
        let mut attributes = Vec::new();
        let mut position = 1 + self.name.len();
        while let Some((attribute, next)) = next_attribute(self.raw, position) {
            attributes.push(attribute);
            position = next;
        }
        attributes
    }

    pub(crate) fn attribute(&self, name: &str) -> Option<&'a str> {
        self.attributes()
            .into_iter()
            .find(|attribute| attribute.name == name)
            .and_then(|attribute| attribute.value)
    }

    /// The start tag with only the attributes that `is_kept`.
    fn with_attributes(&self, is_kept: impl Fn(&Attribute) -> bool) -> String {
        let attributes = self.attributes();
        if attributes.iter().all(&is_kept) {
            return self.raw.to_string();
        }
        let mut tag = self.raw[..1 + self.name.len()].to_string();
        for attribute in attributes.iter().filter(|attribute| is_kept(attribute)) {
            tag.push(' ');
            tag.push_str(attribute.raw);
        }
        tag.push('>');
        tag
    }
}

pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Whether following the link runs something instead of opening a page.
fn is_script_url(value: &str, is_link: bool) -> bool {
    // Entities are resolved, and white space ignored, before it is looked at.
    let decoded = tdoc::html::parse(std::io::Cursor::new(format!(
        "<p>{}</p>",
        value.replace('<', "&lt;")
    )))
    .ok()
    .and_then(|document| document.paragraphs.into_iter().next())
    .map(|paragraph| {
        paragraph
            .content()
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>()
    })
    .unwrap_or_default();
    let url: String = decoded
        .chars()
        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
        .take(12)
        .collect::<String>()
        .to_ascii_lowercase();
    url.starts_with("javascript:")
        || url.starts_with("vbscript:")
        || (is_link && url.starts_with("data:"))
}

fn is_harmless(element: &str, attribute: &Attribute) -> bool {
    let name = attribute.name.as_str();
    if name.starts_with("on")
        || name == MARKER
        || name == LOCK
        || matches!(name, "autofocus" | "formaction" | "ping" | "srcdoc")
    {
        return false;
    }
    match attribute.value {
        Some(value) if URL_ATTRIBUTES.contains(&name) => {
            !is_script_url(value, matches!(element, "a" | "area"))
        }
        _ => true,
    }
}

/// Whether this names a part of the message it was found in.
fn is_part_url(value: &str) -> bool {
    value
        .trim_start()
        .get(..4)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("cid:"))
}

/// What is shown in place of an image that is a part of another message.
///
/// The parts are not carried over, and a reference to one that is missing would
/// show up as a broken image.
fn missing_image(token: &Token) -> Option<String> {
    if token.name != "img" || !token.attribute("src").is_some_and(is_part_url) {
        return None;
    }
    let text = token.attribute("alt").unwrap_or_default();
    Some(text.replace('<', "&lt;").replace('>', "&gt;"))
}

/// `page` without the images that are a part of the message it comes from.
pub(crate) fn without_part_images(page: &str) -> String {
    Scanner::new(page)
        .map(|token| match token.kind {
            Kind::Start => missing_image(&token).unwrap_or_else(|| token.raw.to_string()),
            _ => token.raw.to_string(),
        })
        .collect()
}

/// `page` as a browser may show it: without anything that runs, opens another
/// page or says how to load this one, and with `part` telling what to put in
/// for the parts of the message that it refers to.  Style sheets of others are
/// only left in with `is_remote_allowed`.
///
/// This is the smaller half of what keeps a message from doing harm.  The other
/// one is the policy of [`crate::browser_page`], which the browser enforces.
pub(crate) fn for_browser(
    page: &str,
    is_remote_allowed: bool,
    part: &mut dyn FnMut(&str) -> Option<String>,
) -> String {
    const DROPPED: [&str; 13] = [
        "applet", "embed", "frame", "iframe", "math", "noembed", "noframes", "object", "script",
        "svg", "template", "title", "xmp",
    ];
    const UNWRAPPED: [&str; 5] = ["base", "frameset", "link", "meta", "noscript"];

    let mut output = String::new();
    let mut tokens = Scanner::new(page);
    let mut is_style = false;
    while let Some(token) = tokens.next() {
        let name = token.name.as_str();
        let is_style_text = std::mem::replace(&mut is_style, false);
        match token.kind {
            Kind::Other => {}
            Kind::Text if is_style_text => output.push_str(&with_parts(token.raw, part)),
            Kind::Text => output.push_str(token.raw),
            Kind::Start if DROPPED.contains(&name) => {
                if !is_void(name) {
                    skip_element(&mut tokens, name);
                }
            }
            Kind::Start if is_remote_allowed && is_style_sheet(&token) => {
                output.push_str(&token.with_attributes(|attribute| {
                    matches!(attribute.name.as_str(), "rel" | "href" | "type" | "media")
                }));
            }
            Kind::Start | Kind::End if DROPPED.contains(&name) || UNWRAPPED.contains(&name) => {}
            Kind::Start => {
                is_style = name == "style";
                let tag = token.with_attributes(|attribute| {
                    is_harmless(name, attribute)
                        && (is_remote_allowed || !loads_from_elsewhere(name, attribute))
                });
                // A link would lead to the part on its own.
                output.push_str(&match name {
                    "a" | "area" => tag,
                    _ => with_parts(&tag, part),
                });
            }
            Kind::End => output.push_str(token.raw),
        }
    }
    output
}

/// Whether the attribute has the browser load something that is not a part of
/// the message.
///
/// The policy of the page forbids that, too, but Firefox looks ahead for images
/// to load before it knows of the policy.
fn loads_from_elsewhere(element: &str, attribute: &Attribute) -> bool {
    let is_link = matches!(element, "a" | "area");
    match attribute.name.as_str() {
        "srcset" | "imagesrcset" => true,
        "background" | "data" | "dynsrc" | "lowsrc" | "poster" | "src" => {
            !attribute.value.is_some_and(|value| {
                let value = value.trim_start().to_ascii_lowercase();
                value.starts_with("cid:") || value.starts_with("data:")
            })
        }
        "href" | "xlink:href" => !is_link,
        _ => false,
    }
}

fn is_style_sheet(token: &Token) -> bool {
    token.name == "link"
        && token
            .attribute("rel")
            .is_some_and(|rel| rel.trim().eq_ignore_ascii_case("stylesheet"))
}

/// `source`, a tag or a style sheet, with every `cid:…` in it replaced by what
/// `part` has for it.
fn with_parts(source: &str, part: &mut dyn FnMut(&str) -> Option<String>) -> String {
    const SCHEME: &str = "cid:";
    let mut output = String::new();
    let mut rest = source;
    while let Some(at) = rest
        .as_bytes()
        .windows(SCHEME.len())
        .position(|text| text.eq_ignore_ascii_case(SCHEME.as_bytes()))
    {
        let id_start = at + SCHEME.len();
        let is_whole_word = !rest[..at].ends_with(|ch: char| ch.is_ascii_alphanumeric());
        let ends = |ch: char| ch.is_whitespace() || "\"'()<>\\".contains(ch);
        let end = rest[id_start..]
            .find(ends)
            .map_or(rest.len(), |length| id_start + length);
        // The quotes around it in a `style` attribute may be entities.
        let id = &rest[id_start..end];
        let id = ["&quot;", "&#39;", "&#34;", "&apos;"]
            .iter()
            .filter_map(|quote| id.find(quote))
            .min()
            .map_or(id, |length| &id[..length]);
        let end = id_start + id.len();
        let found = is_whole_word
            .then(|| part(&percent_decode(&id.replace("&amp;", "&"))))
            .flatten();
        match found {
            Some(url) => {
                output.push_str(&rest[..at]);
                output.push_str(&url);
            }
            None => output.push_str(&rest[..end]),
        }
        rest = &rest[end..];
    }
    output + rest
}

/// `page` as it is sent: without what is only there for Elma and the editor.
pub(crate) fn without_markers(page: &str) -> String {
    Scanner::new(page)
        .map(|token| match token.kind {
            Kind::Start => token
                .with_attributes(|attribute| attribute.name != MARKER && attribute.name != LOCK),
            _ => token.raw.to_string(),
        })
        .collect()
}

/// Where the first element marked as `part` is.  `None` as well if it is never
/// closed.
pub(crate) fn find_marked(page: &str, part: &str) -> Option<Range<usize>> {
    let mut tokens = Scanner::new(page);
    let start =
        tokens.find(|token| token.kind == Kind::Start && token.attribute(MARKER) == Some(part))?;
    let mut depth = 1;
    for token in tokens.filter(|token| token.name == start.name) {
        match token.kind {
            Kind::Start => depth += 1,
            Kind::End => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(start.range.start..token.range.end);
        }
    }
    None
}

/// Whether the element `source` consists of is marked as `part`.
pub(crate) fn is_marked(source: &str, part: &str) -> bool {
    Scanner::new(source)
        .next()
        .is_some_and(|token| token.kind == Kind::Start && token.attribute(MARKER) == Some(part))
}

/// Puts the content of `page` into a `<div>` with `class` and `attributes`, in
/// front of which its style sheets are if `styles_first`, and inside of which
/// otherwise.  `None` if there is nothing in it.
pub(crate) fn embed(
    page: &str,
    class: &str,
    attributes: &str,
    styles_first: bool,
) -> Option<String> {
    let mut content = Content::default();
    content.read(page);
    if content.is_empty {
        return None;
    }
    let mut style = String::new();
    for css in &content.styles {
        let css = scope_styles(css, class, content.has_names);
        if !css.is_empty() {
            style.push_str(&css);
            style.push('\n');
        }
    }
    if !style.is_empty() {
        style = format!("<style>\n{style}</style>\n");
    }
    let class = std::iter::once(class)
        .chain(content.class.as_deref())
        .collect::<Vec<_>>()
        .join(" ");
    let start = format!("<div class=\"{class}\"{}{attributes}>", content.attributes);
    let body = content.output.trim();
    Some(if styles_first {
        format!("{style}{start}{body}</div>")
    } else {
        format!("{start}{style}{body}</div>")
    })
}

/// What [`embed`] has collected from a page.
struct Content {
    output: String,
    /// The elements that are open in `output`.
    open: Vec<String>,
    /// The style sheets, as they are.
    styles: Vec<String>,
    /// The class of the page, and what else says how it looks.
    class: Option<String>,
    attributes: String,
    /// Whether the page itself has a class or an id a style can refer to.
    has_names: bool,
    is_empty: bool,
}

impl Default for Content {
    fn default() -> Self {
        Self {
            output: String::new(),
            open: Vec::new(),
            styles: Vec::new(),
            class: None,
            attributes: String::new(),
            has_names: false,
            is_empty: true,
        }
    }
}

impl Content {
    fn read(&mut self, page: &str) {
        let mut tokens = Scanner::new(page);
        let mut root: Vec<(String, String)> = Vec::new();
        while let Some(token) = tokens.next() {
            let name = token.name.as_str();
            match token.kind {
                Kind::Other => {}
                Kind::Text => {
                    self.is_empty &= token.raw.trim().is_empty();
                    self.output.push_str(&token.raw.replace('<', "&lt;"));
                }
                Kind::Start if name == "style" => {
                    if let Some(css) = tokens.next().filter(|token| token.kind == Kind::Text) {
                        self.styles.push(match token.attribute("media") {
                            Some(media) if !media.contains(['{', '}', ';', '<']) => {
                                format!("@media {media} {{{}}}", css.raw)
                            }
                            _ => css.raw.to_string(),
                        });
                    }
                }
                Kind::Start if DROPPED.contains(&name) => skip_element(&mut tokens, name),
                Kind::Start if UNWRAPPED.contains(&name) => {
                    if matches!(name, "html" | "body") {
                        for attribute in token.attributes() {
                            let Some(value) = attribute.value else {
                                continue;
                            };
                            let is_used = match name {
                                "html" => matches!(attribute.name.as_str(), "dir" | "lang"),
                                _ => matches!(
                                    attribute.name.as_str(),
                                    "dir" | "lang" | "class" | "id" | "style" | "bgcolor" | "text"
                                ),
                            };
                            if is_used {
                                // Those of the body win.
                                root.retain(|(name, _)| *name != attribute.name);
                                let value = value.replace('"', "&quot;");
                                root.push((attribute.name, value));
                            }
                        }
                    }
                }
                Kind::Start => self.start(&token),
                Kind::End => self.end(&token),
            }
        }
        while let Some(name) = self.open.pop() {
            self.close(&name);
        }
        self.set_root(&root);
    }

    fn start(&mut self, token: &Token) {
        let name = token.name.as_str();
        let is_name = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '-' | '_');
        if !name.chars().all(is_name) {
            return;
        }
        if let Some(text) = missing_image(token) {
            self.is_empty &= text.trim().is_empty();
            self.output.push_str(&text);
            return;
        }
        self.is_empty &= !matches!(name, "img" | "hr");
        self.output.push_str(&token.with_attributes(|attribute| {
            is_harmless(name, attribute)
                && !(attribute.name == "background" && attribute.value.is_some_and(is_part_url))
        }));
        if VOID.contains(&name) {
            return;
        }
        if token.raw.ends_with("/>") {
            // Browsers ignore the slash, and other readers don't.
            let length = self.output.len();
            self.output.truncate(length - 2);
            self.output.push('>');
            self.output.push_str(&format!("</{name}>"));
            return;
        }
        self.open.push(token.name.clone());
    }

    fn end(&mut self, token: &Token) {
        let name = token.name.as_str();
        let is_table_part = TABLE_PARTS.contains(&name);
        for idx in (0..self.open.len()).rev() {
            let open = self.open[idx].as_str();
            if open == name {
                for name in self.open.split_off(idx).iter().skip(1).rev() {
                    self.close(name);
                }
                self.output.push_str(&format!("</{name}>"));
                return;
            }
            // Browsers ignore the end of anything that isn't within reach.
            let is_out_of_reach = if is_table_part {
                open == "table"
            } else {
                matches!(open, "td" | "th" | "caption" | "table")
                    || (is_inline(name) && !is_inline(open))
            };
            if is_out_of_reach {
                return;
            }
        }
    }

    fn close(&mut self, name: &str) {
        if !OPTIONAL_END.contains(&name) {
            self.output.push_str(&format!("</{name}>"));
        }
    }

    fn set_root(&mut self, root: &[(String, String)]) {
        let mut style = String::new();
        for (name, value) in root {
            match name.as_str() {
                "class" => {
                    self.has_names = true;
                    self.class = Some(value.clone());
                }
                "bgcolor" | "text" => {
                    let is_color = |ch: char| ch.is_ascii_alphanumeric() || ch == '#';
                    if !value.is_empty() && value.chars().all(is_color) {
                        let property = match name.as_str() {
                            "text" => "color",
                            _ => "background-color",
                        };
                        style.insert_str(0, &format!("{property}: {value}; "));
                    }
                }
                "style" => style.push_str(value),
                _ => {
                    self.has_names |= name == "id";
                    self.attributes.push_str(&format!(" {name}=\"{value}\""));
                }
            }
        }
        let style = style.trim();
        if !style.is_empty() {
            self.attributes.push_str(&format!(" style=\"{style}\""));
        }
    }
}

/// Moves on to the end of an element that has just been started.
fn skip_element(tokens: &mut Scanner, name: &str) {
    let mut depth = 1;
    for token in tokens.filter(|token| token.name == name) {
        match token.kind {
            Kind::Start if !token.raw.ends_with("/>") => depth += 1,
            Kind::End => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return;
        }
    }
}

/// Limits the style sheet to the elements within the one with `class`, which
/// takes the place of the page.  `has_names` says whether that element has
/// further classes or an id.
fn scope_styles(css: &str, class: &str, has_names: bool) -> String {
    let mut scoper = Scoper {
        css,
        position: 0,
        scope: format!(".{class}"),
        has_names,
    };
    let mut output = String::new();
    while scoper.position < css.len() {
        output.push_str(&scoper.rules());
        // A closing brace too many.
        scoper.position += 1;
    }
    output.trim().to_string()
}

struct Scoper<'a> {
    css: &'a str,
    position: usize,
    scope: String,
    has_names: bool,
}

impl Scoper<'_> {
    /// Reads rules up to the end of the block they are in.
    fn rules(&mut self) -> String {
        let mut output = String::new();
        loop {
            let prelude = self.until(&['{', ';', '}']);
            let prelude = prelude.replace("<!--", " ").replace("-->", " ");
            let prelude = prelude.trim();
            if !self.css[self.position..].starts_with('{') {
                if self.css[self.position..].starts_with(';') {
                    // `@import` and the like, which are about the whole page.
                    self.position += 1;
                    continue;
                }
                return output;
            }
            self.position += 1;
            let block = match prelude.strip_prefix('@') {
                Some(rule) => {
                    let name = rule
                        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    match name.as_str() {
                        "media" | "supports" | "container" | "layer" | "-moz-document" => {
                            let rules = self.rules();
                            Some(format!("{prelude} {{\n{rules}}}\n"))
                        }
                        "font-face" => Some(format!("{prelude} {{{}}}\n", self.block())),
                        name if name.ends_with("keyframes") => {
                            Some(format!("{prelude} {{{}}}\n", self.block()))
                        }
                        _ => {
                            self.block();
                            None
                        }
                    }
                }
                None => {
                    let block = self.block();
                    let selectors = self.selectors(prelude);
                    (!selectors.is_empty()).then(|| format!("{selectors} {{{block}}}\n"))
                }
            };
            // Past the end of the block.
            self.position = (self.position + 1).min(self.css.len());
            output.push_str(&block.unwrap_or_default());
        }
    }

    /// Reads the content of a block, including those inside of it.
    fn block(&mut self) -> String {
        let mut output = String::new();
        loop {
            output.push_str(&self.until(&['{', '}']));
            if !self.css[self.position..].starts_with('{') {
                return output;
            }
            self.position += 1;
            output.push('{');
            output.push_str(&self.block());
            output.push('}');
            self.position = (self.position + 1).min(self.css.len());
        }
    }

    /// Reads up to one of `ends`, unless it is in a string, a comment or in
    /// parentheses.  Comments are left out.
    fn until(&mut self, ends: &[char]) -> String {
        let mut output = String::new();
        let mut depth = 0usize;
        let mut quote = None;
        while let Some(ch) = self.css[self.position..].chars().next() {
            let rest = &self.css[self.position..];
            if quote.is_none() && rest.starts_with("/*") {
                self.position += rest.find("*/").map_or(rest.len(), |at| at + 2);
                output.push(' ');
                continue;
            }
            if quote.is_none() && ends.contains(&ch) && (depth == 0 || matches!(ch, '{' | '}')) {
                break;
            }
            self.position += ch.len_utf8();
            match ch {
                '\\' => {
                    output.push(ch);
                    if let Some(escaped) = self.css[self.position..].chars().next() {
                        self.position += escaped.len_utf8();
                        output.push(escaped);
                    }
                    continue;
                }
                // Nothing in a string may look like a tag.
                '<' if quote.is_some() => {
                    output.push_str("\\3c ");
                    continue;
                }
                // A string ends with its line, even if it isn't closed.
                '\n' => quote = None,
                '"' | '\'' => match quote {
                    None => quote = Some(ch),
                    Some(open) if open == ch => quote = None,
                    Some(_) => {}
                },
                '(' | '[' if quote.is_none() => depth += 1,
                ')' | ']' if quote.is_none() => depth = depth.saturating_sub(1),
                _ => {}
            }
            output.push(ch);
        }
        output
    }

    fn selectors(&self, prelude: &str) -> String {
        let mut selectors = Vec::new();
        for selector in split_selectors(prelude) {
            self.add_selectors(selector.trim(), &mut selectors);
        }
        selectors.join(", ")
    }

    fn add_selectors(&self, selector: &str, output: &mut Vec<String>) {
        let scope = &self.scope;
        let mut selector = selector;
        while !selector.is_empty() {
            let end = compound_end(selector);
            let (first, rest) = selector.split_at(end);
            if let Some(names) = strip_type(first, "body") {
                output.push(format!("{scope}{names}{rest}"));
                return;
            }
            if strip_type(first, "html").is_none() && strip_type(first, ":root").is_none() {
                output.push(format!("{scope} {selector}"));
                if self.has_names && first.starts_with(['.', '#']) {
                    output.push(format!("{scope}{selector}"));
                }
                return;
            }
            selector = rest.trim_start_matches([' ', '\t', '\r', '\n', '>']);
            if selector.is_empty() {
                output.push(scope.clone());
            }
        }
    }
}

/// What follows `name` at the start of a selector, if it does start with it.
fn strip_type<'a>(selector: &'a str, name: &str) -> Option<&'a str> {
    let start = selector.get(..name.len())?;
    let rest = &selector[name.len()..];
    let is_name = |ch: char| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '\\');
    (start.eq_ignore_ascii_case(name) && !rest.starts_with(is_name)).then_some(rest)
}

/// The places in `text` where one of the characters is on its own, i.e. not in
/// parentheses or a string.
fn find_outside(text: &str, is_wanted: impl Fn(char) -> bool) -> Vec<usize> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut is_escaped = false;
    for (at, ch) in text.char_indices() {
        if std::mem::take(&mut is_escaped) {
            continue;
        }
        match (ch, quote) {
            ('\\', _) => is_escaped = true,
            (_, Some(open)) => {
                if ch == open {
                    quote = None;
                }
            }
            ('"' | '\'', None) => quote = Some(ch),
            ('(' | '[', None) => depth += 1,
            (')' | ']', None) => depth = depth.saturating_sub(1),
            _ if depth == 0 && is_wanted(ch) => found.push(at),
            _ => {}
        }
    }
    found
}

fn split_selectors(prelude: &str) -> Vec<&str> {
    let mut start = 0;
    let mut selectors = Vec::new();
    for at in find_outside(prelude, |ch| ch == ',') {
        selectors.push(&prelude[start..at]);
        start = at + 1;
    }
    selectors.push(&prelude[start..]);
    selectors
}

/// Where the first part of a selector ends, which is about a single element.
fn compound_end(selector: &str) -> usize {
    find_outside(selector, |ch| {
        ch.is_whitespace() || matches!(ch, '>' | '+' | '~')
    })
    .first()
    .copied()
    .unwrap_or(selector.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn embedded(page: &str) -> String {
        let html = embed(page, "x", "", true).expect("some content");
        let start = html.find("<div class=\"x\"").expect("the element");
        let html = &html[start..];
        let content = html.find('>').unwrap() + 1;
        html[content..].strip_suffix("</div>").unwrap().to_string()
    }

    fn scoped(css: &str) -> String {
        scope_styles(css, "x", false)
    }

    #[test]
    fn what_needs_no_change_is_copied() {
        for html in [
            "<p  CLASS=a style='color:red'>One &amp; <B>two</B>&nbsp;<br/><img src=\"https://x/y.png\"></p>",
            "<table border=0><tr><td>a<td>b</table>",
            "<p>One<p>Two<ul><li>a<li>b</ul>",
        ] {
            let expected = html.replace("</B>", "</b>");
            assert_eq!(embedded(html), expected);
        }
    }

    #[test]
    fn what_the_user_cannot_see_is_removed() {
        for html in [
            "<!DOCTYPE html><html><head><title>t</title><meta charset=x></head><body>a</body></html>",
            "<!-- <p>b</p> -->a",
            "<!--[if mso]><p>b</p><![endif]-->a",
            "<![if !mso]>a<![endif]>",
            "a<script>if (x<y) '</p>';</script>",
            "a<SCRIPT src=x></SCRIPT >",
            "a<svg><script>b</script><svg/></svg>",
            "a<iframe src=x>b</iframe><base href=x><link rel=stylesheet href=x>",
            "<form action=x>a<input type=hidden name=b value=c></form>",
        ] {
            assert_eq!(embedded(html), "a", "{html}");
        }
        assert_eq!(embed("<p> <!-- a --></p>", "x", "", true), None);
        assert_eq!(embed("", "x", "", true), None);
    }

    #[test]
    fn attributes_that_do_something_are_removed() {
        for (html, expected) in [
            ("<p onclick='a(\">\")' class=b>x</p>", "<p class=b>x</p>"),
            ("<p/onclick=a>x</p>", "<p>x</p>"),
            (
                "<div data-elma=\"signature\" ContentEditable=false id=a>x</div>",
                "<div id=a>x</div>",
            ),
            ("<a href=\" java&#115;cript:a()\">x</a>", "<a>x</a>"),
            (
                "<a href='java\nscript:a()' title=b>x</a>",
                "<a title=b>x</a>",
            ),
            ("<a href='data:text/html,a'>x</a>", "<a>x</a>"),
            (
                "<img src='data:image/png;base64,AA'>",
                "<img src='data:image/png;base64,AA'>",
            ),
        ] {
            assert_eq!(embedded(html), expected, "{html}");
        }
    }

    #[test]
    fn nothing_can_break_out() {
        for (html, expected) in [
            ("a</div></blockquote>b", "ab"),
            ("<div>a", "<div>a</div>"),
            ("<div><b>a</div>b</b>", "<div><b>a</b></div>b"),
            ("<b><div>a</b>b</div>", "<b><div>ab</div></b>"),
            (
                "<div><table><tr><td></div>a</td></tr></table></div>",
                "<div><table><tr><td>a</td></tr></table></div>",
            ),
            ("a<p title=\"", "a"),
            ("a <- b < c", "a &lt;- b &lt; c"),
            ("<div/>a", "<div></div>a"),
            ("<x\"y>a", "a"),
            ("ä<ü<p ö=é>ß</p>→", "ä&lt;ü<p ö=é>ß</p>→"),
        ] {
            assert_eq!(embedded(html), expected, "{html}");
        }
    }

    #[test]
    fn images_of_the_message_are_replaced_by_their_text() {
        let html = "<p><img src=\"cid:a\" alt=\"A &amp; <b>\">b<img src=CID:c></p>";
        assert_eq!(embedded(html), "<p>A &amp; &lt;b&gt;b</p>");
        assert_eq!(
            without_part_images("<!-- a --><p><img src='cid:a'>b</p>"),
            "<!-- a --><p>b</p>"
        );
    }

    #[test]
    fn the_look_of_the_page_is_kept() {
        let page = "<html lang=en dir=ltr><head><style>.a p, body.b > p { margin: 0 }</style></head>\
                    <body dir=rtl class=b bgcolor=#fff style='font-family: \"A\"' onload=x><p>a</p></body></html>";
        assert_eq!(
            embed(page, "x", " data-elma=\"y\"", true).unwrap(),
            "<style>\n.x .a p, .x.a p, .x.b > p { margin: 0 }\n</style>\n\
             <div class=\"x b\" lang=\"en\" dir=\"rtl\" \
             style=\"background-color: #fff; font-family: &quot;A&quot;\" data-elma=\"y\">\
             <p>a</p></div>"
        );
        let inside = embed("<style>p{}</style>a", "x", "", false).unwrap();
        assert_eq!(
            inside,
            "<div class=\"x\"><style>\n.x p {}\n</style>\na</div>"
        );
    }

    #[test]
    fn styles_only_apply_to_the_element() {
        for (css, expected) in [
            ("p{color:red}", ".x p {color:red}"),
            (".ä,é{ö:\"→\"", ".x .ä, .x é {ö:\"→\"}"),
            ("p,a:not(.b, .c) > i{}", ".x p, .x a:not(.b, .c) > i {}"),
            ("html, body{a:b}", ".x, .x {a:b}"),
            (":root > body p{}", ".x p {}"),
            ("bodyguard{}", ".x bodyguard {}"),
            ("<!-- p{} -->", ".x p {}"),
            ("/* a{} */p/* b */{}", ".x p {}"),
            ("@import url('a;b'); p{}", ".x p {}"),
            ("@charset \"x\";p{}", ".x p {}"),
            ("@page{margin:0}p{}", ".x p {}"),
            ("[a=\"},{\"]{b:\"}\"}", ".x [a=\"},{\"] {b:\"}\"}"),
            (
                "p::before{content:\"</div>\"}",
                ".x p::before {content:\"\\3c /div>\"}",
            ),
            ("}p{} i{a:b", ".x p {}\n.x i {a:b}"),
            (
                "@media (max-width: 9px){p{a:b}i{}}b{}",
                "@media (max-width: 9px) {\n.x p {a:b}\n.x i {}\n}\n.x b {}",
            ),
            (
                "@keyframes a{from{b:c}to{b:d}}@font-face{src:url(a)}",
                "@keyframes a {from{b:c}to{b:d}}\n@font-face {src:url(a)}",
            ),
        ] {
            assert_eq!(scoped(css), expected, "{css}");
        }
    }

    #[test]
    fn marked_elements_are_found() {
        let page = "<p>a</p><div data-elma=\"b\"><div>c</div><!-- </div> --></div><p>d</p>";
        let range = find_marked(page, "b").unwrap();
        assert_eq!(
            &page[range.clone()],
            "<div data-elma=\"b\"><div>c</div><!-- </div> --></div>"
        );
        assert!(is_marked(&page[range], "b"));
        assert!(!is_marked(page, "b"));
        assert_eq!(find_marked(page, "c"), None);
        assert_eq!(find_marked("<div data-elma=b>a", "b"), None);
        assert_eq!(
            without_markers("<p  data-elma='b' id=c contenteditable=false>a</p>"),
            "<p id=c>a</p>"
        );
    }
}
