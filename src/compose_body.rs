//! The body of a message that is being written.
//!
//! The text is edited as a [`Document`], which has no equivalent for much of
//! what is in an HTML mail.  That is why the HTML it was made from is kept as
//! well: whatever was not edited is sent as it is in there.  The signature is a
//! single paragraph that carries its HTML, see [`Paragraph::is_locked`].

use crate::mail_html::{self, embed, escape};
use crate::signatures;
use anyhow::{Context, Result, anyhow};
use std::io::Cursor;
use tdoc::{ChecklistItem, Document, InlineStyle, Paragraph, SourceDocument, SourceFormat, Span};
use tdoc::{html, markdown};

/// Stands for the signature in Markdown.
const SIGNATURE_COMMENT: &str = "<!-- signature -->";

/// Stands for it while Markdown is read or written.
const SIGNATURE_TOKEN: &str = "ElmaSignature7f3a91c05be24d68";

/// The line above a signature in plain text, which mail programs recognize it by.
const SEPARATOR: &str = "-- ";

/// Where a signature that is plain text starts and ends in HTML.  It may be
/// laid out with spaces, so all characters need to have the same width.
const TEXT_START: &str = "<div style=\"font-family: monospace\">";
const TEXT_END: &str = "</div>";

/// Where the text goes in a page that is about to be edited.
const EMPTY_PARAGRAPH: &str = "<p></p>\n";

/// The signature of an account.
#[derive(Debug, Clone, PartialEq)]
pub struct Signature {
    /// The element with the signature.
    html: String,
    /// What it is in plain text, with the separator.  It is sent exactly like
    /// this, since it may be laid out with spaces.
    text: String,
    /// The element as a part of a document.
    paragraph: Paragraph,
}

impl Signature {
    /// `None` if there is nothing in it.
    pub fn from_html(source: &str) -> Option<Self> {
        Self::from_element(&signature_element(source)?)
    }

    /// `None` if there is nothing in it.
    pub fn from_text(text: &str) -> Option<Self> {
        let text = clean_text(text)?;
        Some(Self::from_html(&text_to_html(&text))?.with_text(&text))
    }

    /// Use `text` for the plain text of a message, unless it is empty.
    pub fn with_text(mut self, text: &str) -> Self {
        if let Some(text) = clean_text(text) {
            self.text = below_separator(&text);
        }
        self
    }

    fn from_element(html: &str) -> Option<Self> {
        let document = html::parse_with_locked_blocks(Cursor::new(html)).ok()?;
        match document.document().paragraphs.as_slice() {
            [paragraph] if is_signature(paragraph) => Some(Self::from_paragraph(paragraph)),
            _ => None,
        }
    }

    fn from_paragraph(paragraph: &Paragraph) -> Self {
        let html = locked_source(paragraph).unwrap_or_default().to_string();
        Self {
            text: below_separator(
                &text_from_html(&html).unwrap_or_else(|| derived_text(paragraph, &html)),
            ),
            html,
            paragraph: paragraph.clone(),
        }
    }
}

/// The element for a signature, which looks like those of Gmail and Outlook, so
/// that other mail programs can tell what it is.  `None` if it is empty.
fn signature_element(source: &str) -> Option<String> {
    let content = embed(source, "elma-signature", "", false)?;
    // Only styles need an element of their own.
    let plain = content
        .strip_prefix("<div class=\"elma-signature\">")
        .filter(|content| !content.starts_with("<style>"))
        .and_then(|content| content.strip_suffix("</div>"));
    let content = plain.unwrap_or(&content);
    let (marker, lock) = (mail_html::MARKER, mail_html::LOCK);
    Some(format!(
        "<div id=\"Signature\" class=\"gmail_signature\" data-smartmail=\"gmail_signature\" \
         {marker}=\"signature\" {lock}=\"false\">\n\
         <table role=\"presentation\" border=\"0\" cellpadding=\"0\" cellspacing=\"0\">\
         <tbody><tr><td>\n{content}\n</td></tr></tbody></table>\n</div>"
    ))
}

fn is_separator(line: &str) -> bool {
    line.trim_end() == SEPARATOR.trim_end()
}

/// `text` with a separator above it, unless it has one or is empty.
fn below_separator(text: &str) -> String {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    match text {
        "" => String::new(),
        _ if is_separator(first) => format!("{SEPARATOR}\n{rest}"),
        _ => format!("{SEPARATOR}\n{text}"),
    }
}

/// The text of a signature that only has HTML.
fn derived_text(paragraph: &Paragraph, html: &str) -> String {
    let text = &paragraph.content()[0].children[0].text;
    // Without any text in it, this is the HTML.
    match text.split_whitespace().eq(html.split_whitespace()) {
        true => String::new(),
        false => text.clone(),
    }
}

/// The text of a signature with its layout, but without a separator and empty
/// lines around it.  `None` if there is nothing in it.
fn clean_text(text: &str) -> Option<String> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let lines: Vec<_> = text.trim_end().lines().map(expand_tabs).collect();
    let first = |lines: &[String]| lines.iter().position(|line| !line.trim().is_empty());
    let mut lines = &lines[first(&lines)?..];
    if is_separator(&lines[0]) {
        lines = &lines[1..];
        lines = &lines[first(lines)?..];
    }
    Some(lines.join("\n"))
}

/// Not everybody has their tabs at the same places.
fn expand_tabs(line: &str) -> String {
    let mut output = String::new();
    let mut column = 0;
    for ch in line.chars() {
        let width = if ch == '\t' { 8 - column % 8 } else { 1 };
        match ch {
            '\t' => output.extend(std::iter::repeat_n(' ', width)),
            _ => output.push(ch),
        }
        column += width;
    }
    output
}

/// Text with its line breaks and spaces, without making it a block of code.
fn text_to_html(text: &str) -> String {
    let lines: Vec<_> = text.lines().map(line_to_html).collect();
    format!("{TEXT_START}{}{TEXT_END}", lines.join("<br>\n"))
}

/// Spaces at the start of a line, and all but the last of several, would not be
/// visible.
fn line_to_html(line: &str) -> String {
    let mut output = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        let is_lost = ch == ' ' && (output.is_empty() || chars.peek() == Some(&' '));
        match is_lost {
            true => output.push_str("&nbsp;"),
            false => output.push_str(&escape(ch.encode_utf8(&mut [0; 4]))),
        }
    }
    output
}

/// The text of a signature that was made by [`Signature::from_text`].
fn text_from_html(html: &str) -> Option<String> {
    let html = html.replace("\r\n", "\n");
    let (_, content) = html.split_once(TEXT_START)?;
    let (content, _) = content.split_once(TEXT_END)?;
    let text = content
        .replace("<br>\n", "\n")
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    // Anything else is HTML that only looks similar.
    (signature_element(&text_to_html(&text))? == html).then_some(text)
}

/// Whether both are the same, no matter how a server stores the line breaks.
fn is_same_html(a: &str, b: &str) -> bool {
    a.lines().eq(b.lines())
}

/// The HTML of a paragraph that must not be edited.
fn locked_source(paragraph: &Paragraph) -> Option<&str> {
    if !paragraph.is_locked() {
        return None;
    }
    paragraph.content()[0].raw_source(SourceFormat::Html)
}

fn is_signature(paragraph: &Paragraph) -> bool {
    locked_source(paragraph).is_some_and(|source| mail_html::is_marked(source, "signature"))
}

fn text_paragraph(text: impl Into<String>) -> Paragraph {
    Paragraph::new_text().with_content(vec![Span::new_text(text)])
}

/// A part of a message that is quoted.
pub(crate) enum Quoted {
    Html(String),
    Text(Vec<Paragraph>),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Body {
    document: Document,
    /// The page `document` was read from, before it was edited.
    source: Option<SourceDocument>,
    /// What the user can put into the message, whether it is in there or not.
    signature: Option<Signature>,
}

impl Body {
    pub(crate) fn new(document: Document) -> Self {
        Self {
            document,
            ..Self::default()
        }
    }

    /// The answer to a message, or a message that is passed on: `introduction`
    /// says where the quote is from.  `document` is what the parts look like.
    pub(crate) fn quoting(
        introduction: &[String],
        parts: &[Quoted],
        document: Document,
        signature: Option<Signature>,
    ) -> Self {
        let is_html = parts.iter().any(|part| matches!(part, Quoted::Html(_)));
        if is_html && let Some(body) = Self::quoting_html(introduction, parts, signature.clone()) {
            return body;
        }

        let mut paragraphs = vec![Paragraph::new_text()];
        paragraphs.extend(
            signature
                .iter()
                .map(|signature| signature.paragraph.clone()),
        );
        paragraphs.extend(introduction.iter().map(text_paragraph));
        paragraphs.push(Paragraph::new_text());
        paragraphs.push(Paragraph::new_quote().with_children(document.paragraphs));
        Self {
            document: Document::new().with_paragraphs(paragraphs),
            source: None,
            signature,
        }
    }

    /// `None` if the HTML can't be read, or if there is nothing to quote.
    fn quoting_html(
        introduction: &[String],
        parts: &[Quoted],
        signature: Option<Signature>,
    ) -> Option<Self> {
        let marker = mail_html::MARKER;
        let mut page = String::new();
        if let Some(signature) = &signature {
            page.push_str(&signature.html);
            page.push('\n');
        }
        for line in introduction {
            page.push_str(&format!(
                "<p {marker}=\"attribution\">{}</p>\n",
                escape(line)
            ));
        }
        page.push_str(&format!("<blockquote type=\"cite\" {marker}=\"quote\">\n"));
        for part in parts {
            match part {
                Quoted::Html(source) => {
                    page.push_str(&embed(source, "elma-original", "", true).unwrap_or_default());
                }
                Quoted::Text(paragraphs) => {
                    let document = Document::new().with_paragraphs(paragraphs.clone());
                    page.push_str(&write_html(&document).ok()?);
                }
            }
            page.push('\n');
        }
        page.push_str("</blockquote>\n");

        let source = html::parse_with_locked_blocks(Cursor::new(page)).ok()?;
        let mut paragraphs = source.document().paragraphs.clone();
        let count = usize::from(signature.is_some()) + introduction.len() + 1;
        if paragraphs.len() != count || !matches!(paragraphs.last(), Some(Paragraph::Quote { .. }))
        {
            return None;
        }
        // Room for the text, and for a line in front of the quote.  They are no
        // part of the HTML.
        paragraphs.insert(count - 1, Paragraph::new_text());
        paragraphs.insert(0, Paragraph::new_text());
        Some(Self {
            document: Document::new().with_paragraphs(paragraphs),
            source: Some(source),
            signature,
        })
    }

    /// A stored draft.  If there is a signature in it, that one is used instead
    /// of the one of the account.
    pub(crate) fn from_draft_html(page: &str) -> Result<Self> {
        let page = mail_html::without_part_images(page);
        let source = html::parse_with_locked_blocks(Cursor::new(page))
            .map_err(|err| anyhow!("failed to parse HTML: {err}"))?;
        let mut document = source.document().clone();
        let signature = document.paragraphs.iter().find(|p| is_signature(p));
        let signature = signature.map(Signature::from_paragraph);
        if document.paragraphs.first().is_some_and(is_signature) {
            document.paragraphs.insert(0, Paragraph::new_text());
        }
        Ok(Self {
            document,
            source: Some(source),
            signature,
        })
    }

    /// A draft that was stored as plain text, which `parse` reads.  The text of
    /// `signature` is recognized, as it would not survive that.
    pub(crate) fn from_draft_text(
        text: &str,
        signature: Option<Signature>,
        parse: impl Fn(&str) -> Vec<Paragraph>,
    ) -> Self {
        let found = signature.as_ref().and_then(|signature| {
            let lines: Vec<_> = text.lines().collect();
            let wanted: Vec<_> = signature.text.lines().collect();
            let start = lines.windows(wanted.len()).position(|part| {
                let mut pairs = part.iter().zip(&wanted);
                // Spaces at the end of a line may get lost on the way.
                pairs.all(|(a, b)| a.trim_end() == b.trim_end())
            })?;
            let is_blank = |line: Option<&&str>| line.is_none_or(|line| line.trim().is_empty());
            let end = start + wanted.len();
            let is_alone =
                (start == 0 || is_blank(lines.get(start - 1))) && is_blank(lines.get(end));
            is_alone.then(|| {
                let mut paragraphs = parse(&lines[..start].join("\n"));
                if paragraphs.is_empty() {
                    paragraphs.push(Paragraph::new_text());
                }
                paragraphs.push(signature.paragraph.clone());
                paragraphs.extend(parse(&lines[end..].join("\n")));
                paragraphs
            })
        });
        let paragraphs = found.unwrap_or_else(|| parse(text));
        Self {
            document: Document::new().with_paragraphs(paragraphs),
            source: None,
            signature,
        }
    }

    /// Let the user add `signature`, and do it for them if nothing has been
    /// written yet.
    pub(crate) fn offer_signature(&mut self, signature: Option<Signature>) {
        if self.signature.is_some() {
            return;
        }
        if let Some(signature) = &signature
            && self.is_blank()
        {
            self.document.paragraphs = vec![Paragraph::new_text(), signature.paragraph.clone()];
            self.source = None;
        }
        self.signature = signature;
    }

    /// Let the user add `signature`, unless there is another one in it already.
    pub(crate) fn allow_signature(&mut self, signature: Option<Signature>) {
        // If it is the same one, this one also knows its plain text.
        let is_other = |present: &Signature| {
            let signature = signature.as_ref();
            !signature.is_some_and(|signature| is_same_html(&signature.html, &present.html))
        };
        self.signature = self.signature.take().filter(is_other).or(signature);
    }

    /// Put the signature below what is there.
    pub(crate) fn append_signature(&mut self, signature: Option<Signature>) {
        if let Some(signature) = &signature {
            self.document.add_paragraph(signature.paragraph.clone());
        }
        self.signature = signature;
    }

    /// Whether there is nothing in it but the signature.
    pub(crate) fn is_blank(&self) -> bool {
        let mut document = self.document.clone();
        document.paragraphs.retain(|p| !is_signature(p));
        let mut output = Vec::new();
        markdown::write(&mut output, &document).is_ok() && output.trim_ascii().is_empty()
    }

    /// What the HTML says, without anything that only makes sense in there, and
    /// with the signature marked.
    pub(crate) fn to_text_document(&self) -> Document {
        self.with_signature_as(|paragraph| {
            let text = text_from_html(locked_source(paragraph)?);
            let text = text.unwrap_or_else(|| paragraph.content()[0].children[0].text.clone());
            Some(signatures::mark(&text))
        })
    }

    /// The plain text to send: what `render` makes of the document, with the
    /// text of the signature as it is.
    pub(crate) fn to_plain_text(
        &self,
        render: impl Fn(&Document) -> Result<String>,
    ) -> Result<String> {
        let text = |paragraph: &Paragraph| {
            let signature = self.signature.as_ref()?;
            let is_same = is_same_html(locked_source(paragraph)?, &signature.html);
            is_same.then_some(signature.text.as_str())
        };
        let document = self
            .with_signature_as(|paragraph| text(paragraph).map(|_| SIGNATURE_TOKEN.to_string()));
        let output = render(&document)?;
        let text = self.document.paragraphs.iter().find_map(text);
        Ok(match text {
            Some(text) => output.replace(SIGNATURE_TOKEN, text),
            None => output,
        })
    }

    /// The document as text, with what `text` returns for the signature.
    fn with_signature_as(&self, text: impl Fn(&Paragraph) -> Option<String>) -> Document {
        let paragraphs = self.document.paragraphs.iter().flat_map(|paragraph| {
            let text = Some(paragraph).filter(|p| is_signature(p)).and_then(&text);
            match text {
                Some(text) => vec![text_paragraph(text)],
                None => as_text(std::slice::from_ref(paragraph)),
            }
        });
        Document::new().with_paragraphs(paragraphs.collect())
    }

    /// The HTML to send.
    pub(crate) fn to_html(&self) -> Result<String> {
        let page = self.to_draft_html()?;
        if self.source.is_none() && !page.contains(mail_html::MARKER) {
            return Ok(page);
        }
        Ok(mail_html::without_markers(&page))
    }

    /// The HTML to store, which [`Self::from_draft_html`] can read.
    pub(crate) fn to_draft_html(&self) -> Result<String> {
        let Some(source) = &self.source else {
            return write_html(&self.document);
        };
        let mut output = Vec::new();
        html::write_spliced(&mut output, source, &self.document)
            .context("failed to convert the body to HTML")?;
        String::from_utf8(output).context("HTML serialization produced invalid UTF-8")
    }

    /// The page to edit, for an editor that can handle HTML.
    pub(crate) fn to_html_page(&self) -> Result<String> {
        let page = self.to_draft_html()?;
        let has_room = match self.document.paragraphs.first() {
            Some(first) => first.is_leaf() && first.content().is_empty(),
            None => true,
        };
        Ok(match has_room && !page.starts_with(EMPTY_PARAGRAPH) {
            true => format!("{EMPTY_PARAGRAPH}{page}"),
            false => page,
        })
    }

    /// Take over what the user made of [`Self::to_html_page`].
    pub(crate) fn update_from_html(&mut self, page: &str) -> Result<()> {
        if self.to_html_page().is_ok_and(|before| before == page) {
            return Ok(());
        }
        let mut page = page
            .strip_prefix(EMPTY_PARAGRAPH)
            .unwrap_or(page)
            .to_string();
        // Not every editor knows what must not be edited.
        if let Some(signature) = &self.signature
            && let Some(range) = mail_html::find_marked(&page, "signature")
        {
            page.replace_range(range, &signature.html);
        }
        let source = html::parse_with_locked_blocks(Cursor::new(page))
            .map_err(|err| anyhow!("Failed to parse HTML: {err}"))?;
        self.document = source.document().clone();
        self.source = Some(source);
        Ok(())
    }

    /// The text to edit, for every other editor.
    pub(crate) fn to_markdown(&self) -> Result<String> {
        let mut has_signature = false;
        let paragraphs = self.document.paragraphs.iter().flat_map(|paragraph| {
            if !has_signature && is_signature(paragraph) {
                has_signature = true;
                return vec![text_paragraph(SIGNATURE_TOKEN)];
            }
            as_text(std::slice::from_ref(paragraph))
        });
        let paragraphs = paragraphs.collect();
        let output = write_markdown(paragraphs)?;
        Ok(output.replacen(SIGNATURE_TOKEN, SIGNATURE_COMMENT, 1))
    }

    /// Take over what the user made of [`Self::to_markdown`].
    pub(crate) fn update_from_markdown(&mut self, text: &str) -> Result<()> {
        if self.to_markdown().is_ok_and(|before| before == text) {
            return Ok(());
        }
        let text = match self.signature {
            Some(_) => with_signature_token(text),
            None => text.to_string(),
        };
        let mut document = markdown::parse(Cursor::new(text))
            .map_err(|err| anyhow!("Failed to parse Markdown: {err}"))?;
        if let Some(signature) = &self.signature {
            let token = text_paragraph(SIGNATURE_TOKEN);
            for paragraph in &mut document.paragraphs {
                if *paragraph == token {
                    *paragraph = signature.paragraph.clone();
                }
            }
        }
        // Without a source, the document is all there is.
        if self.source.is_some() {
            document.paragraphs = restore(&self.document.paragraphs, document.paragraphs).0;
        }
        self.document = document;
        Ok(())
    }
}

fn write_html(document: &Document) -> Result<String> {
    let mut output = Vec::new();
    html::write(&mut output, document).context("failed to convert the body to HTML")?;
    String::from_utf8(output).context("HTML serialization produced invalid UTF-8")
}

fn write_markdown(paragraphs: Vec<Paragraph>) -> Result<String> {
    let mut output = Vec::new();
    markdown::write(&mut output, &Document::new().with_paragraphs(paragraphs))
        .context("failed to convert the body to Markdown")?;
    String::from_utf8(output).context("Markdown serialization produced invalid UTF-8")
}

/// Replaces the first line that stands for the signature.
///
/// The parser drops comments, so this has to happen before it gets to see them.
fn with_signature_token(text: &str) -> String {
    let mut fence: Option<&str> = None;
    let lines: Vec<_> = text.lines().collect();
    let position = lines.iter().position(|line| {
        let content = line.trim();
        match fence {
            Some(open) => {
                if content.starts_with(open) {
                    fence = None;
                }
                return false;
            }
            None => fence = ["```", "~~~"].into_iter().find(|f| content.starts_with(f)),
        }
        let comment = content
            .strip_prefix("<!--")
            .and_then(|rest| rest.strip_suffix("-->"));
        !line.starts_with("    ")
            && comment.is_some_and(|name| name.trim().eq_ignore_ascii_case("signature"))
    });
    let Some(position) = position else {
        return text.to_string();
    };

    let mut output = String::with_capacity(text.len() + SIGNATURE_TOKEN.len());
    let is_text = |idx: usize| lines.get(idx).is_some_and(|line| !line.trim().is_empty());
    for (idx, line) in lines.iter().enumerate() {
        if idx != position {
            output.push_str(line);
            output.push('\n');
            continue;
        }
        // It is a paragraph of its own, even right below another one.
        if idx > 0 && is_text(idx - 1) {
            output.push('\n');
        }
        output.push_str(SIGNATURE_TOKEN);
        output.push('\n');
        if is_text(idx + 1) {
            output.push('\n');
        }
    }
    output
}

/// The paragraphs without the HTML they carry: images are replaced by their
/// text, and paragraphs that consist of nothing else are left out.
fn as_text(paragraphs: &[Paragraph]) -> Vec<Paragraph> {
    paragraphs
        .iter()
        .filter_map(|paragraph| {
            if paragraph.is_locked() {
                return Some(text_paragraph(
                    paragraph.content()[0].children[0].text.clone(),
                ));
            }
            let mut result = paragraph.clone();
            match &mut result {
                Paragraph::HorizontalRule => {}
                Paragraph::Table { rows } => {
                    for cell in rows.iter_mut().flat_map(|row| &mut row.cells) {
                        cell.content = spans_as_text(&cell.content);
                    }
                }
                Paragraph::Checklist { items } => items.iter_mut().for_each(item_as_text),
                Paragraph::DefinitionList { items } => {
                    for item in items {
                        for term in &mut item.terms {
                            *term = spans_as_text(term);
                        }
                        item.definition = as_text(&item.definition);
                    }
                }
                Paragraph::OrderedList { entries } | Paragraph::UnorderedList { entries } => {
                    for entry in entries.iter_mut() {
                        *entry = as_text(entry);
                    }
                    entries.retain(|entry| !entry.is_empty());
                    if entries.is_empty() {
                        return None;
                    }
                }
                leaf if leaf.is_leaf() => {
                    let content = spans_as_text(leaf.content());
                    if content.is_empty() && !leaf.content().is_empty() {
                        return None;
                    }
                    *leaf.content_mut() = content;
                }
                container => {
                    let children = as_text(container.children());
                    if children.is_empty() && !container.children().is_empty() {
                        return None;
                    }
                    *container.children_mut() = children;
                }
            }
            Some(result)
        })
        .collect()
}

fn item_as_text(item: &mut ChecklistItem) {
    item.content = spans_as_text(&item.content);
    item.children.iter_mut().for_each(item_as_text);
}

fn has_image(span: &Span) -> bool {
    span.raw_source(SourceFormat::Html).is_some() || span.children.iter().any(has_image)
}

fn spans_as_text(spans: &[Span]) -> Vec<Span> {
    if !spans.iter().any(has_image) {
        return spans.to_vec();
    }
    let mut output = replace_images(spans);
    // There may be spaces left on both sides of what was removed.
    let mut follows_space = true;
    trim_spaces(&mut output, &mut follows_space);
    if let Some(last) = output.last_mut() {
        let mut last = last;
        while !last.children.is_empty() {
            last = last.children.last_mut().expect("there is one");
        }
        last.text.truncate(last.text.trim_end_matches(' ').len());
    }
    output.retain(|span| !is_empty_span(span));
    output
}

fn is_empty_span(span: &Span) -> bool {
    span.text.is_empty() && span.children.iter().all(is_empty_span)
}

fn replace_images(spans: &[Span]) -> Vec<Span> {
    let mut output = Vec::new();
    for span in spans {
        if span.raw_source(SourceFormat::Html).is_some() {
            // Without a text of its own, it is shown as its address or source.
            let text: String = span.children.iter().map(|c| c.text.as_str()).collect();
            let is_text = Some(&text) != span.link_target.as_ref() && !text.starts_with('<');
            if span.style != InlineStyle::Link || is_text {
                output.push(Span::new_text(text));
            }
            continue;
        }
        let mut span = span.clone();
        let had_children = !span.children.is_empty();
        span.children = replace_images(&span.children);
        if !had_children || !is_empty_span(&span) {
            output.push(span);
        }
    }
    output
}

/// Removes spaces that follow another one, or are at the start.
fn trim_spaces(spans: &mut [Span], follows_space: &mut bool) {
    for span in spans {
        if !span.text.is_empty() {
            if *follows_space {
                span.text = span.text.trim_start_matches(' ').to_string();
            }
            if !span.text.is_empty() {
                *follows_space = span.text.ends_with([' ', '\n']);
            }
        }
        trim_spaces(&mut span.children, follows_space);
    }
}

/// What is left of paragraphs after they were edited as Markdown, without having
/// been changed.
fn round_trip(paragraphs: &[Paragraph]) -> Vec<Paragraph> {
    if let [paragraph] = paragraphs
        && is_signature(paragraph)
    {
        return vec![paragraph.clone()];
    }
    write_markdown(as_text(paragraphs))
        .ok()
        .and_then(|text| markdown::parse(Cursor::new(text)).ok())
        .map(|document| document.paragraphs)
        .unwrap_or_default()
}

fn is_list(paragraph: &Paragraph) -> bool {
    matches!(
        paragraph,
        Paragraph::OrderedList { .. }
            | Paragraph::UnorderedList { .. }
            | Paragraph::Checklist { .. }
    )
}

fn is_empty_paragraph(paragraph: &Paragraph) -> bool {
    matches!(paragraph, Paragraph::Text { content } if content.iter().all(is_empty_span))
}

/// Puts the original paragraphs back where the text was not edited.  Returns
/// them along with the number of those that were.
///
/// Markdown alone changes some paragraphs, so what was edited is not compared
/// with the originals, but with what Markdown makes of them.
fn restore(originals: &[Paragraph], edited: Vec<Paragraph>) -> (Vec<Paragraph>, usize) {
    // Empty ones are only there for the looks.
    let originals: Vec<_> = originals
        .iter()
        .filter(|paragraph| !is_empty_paragraph(paragraph))
        .cloned()
        .collect();
    // Lists that follow each other are a single one in Markdown.
    let originals: Vec<_> = originals
        .chunk_by(|a, b| is_list(a) && a.paragraph_type() == b.paragraph_type())
        .collect();
    let expected: Vec<_> = originals.iter().map(|group| round_trip(group)).collect();
    let flat: Vec<_> = expected
        .iter()
        .enumerate()
        .flat_map(|(idx, paragraphs)| paragraphs.iter().map(move |p| (idx, p)))
        .collect();

    // Which of the edited paragraphs each original is, if all of it is there.
    let mut found: Vec<Vec<usize>> = vec![Vec::new(); originals.len()];
    for (old, new) in common(&flat, &edited, |(_, a), b| *a == b) {
        found[flat[old].0].push(new);
    }
    let places: Vec<Option<usize>> = found
        .iter()
        .zip(&expected)
        .map(|(found, expected)| {
            let is_whole = !found.is_empty()
                && found.len() == expected.len()
                && found.windows(2).all(|pair| pair[0] + 1 == pair[1]);
            is_whole.then(|| found[0])
        })
        .collect();

    // What is not visible in Markdown stays next to what was above it.
    let mut kept_at: Vec<Vec<usize>> = vec![Vec::new(); edited.len()];
    let mut above: Option<usize> = None;
    let mut waiting = Vec::new();
    let mut is_first = true;
    for (idx, place) in places.iter().enumerate() {
        if expected[idx].is_empty() {
            match above {
                Some(place) => kept_at[place].push(idx),
                None if is_first => waiting.push(idx),
                None => {}
            }
            continue;
        }
        is_first = false;
        above = *place;
        let waiting = std::mem::take(&mut waiting);
        if let Some(place) = place {
            kept_at[*place].extend(waiting);
            kept_at[*place].push(idx);
        }
    }
    let mut is_covered = vec![false; edited.len()];
    for (idx, place) in places.iter().enumerate() {
        if let Some(place) = place {
            is_covered[*place..*place + expected[idx].len()].fill(true);
        }
    }

    let quotes: Vec<_> = originals
        .iter()
        .zip(&places)
        .filter_map(|(group, place)| match group {
            [Paragraph::Quote { children }] if place.is_none() => Some(children),
            _ => None,
        })
        .collect();
    let mut count = places.iter().flatten().count();
    let mut output = Vec::new();
    for (idx, paragraph) in edited.into_iter().enumerate() {
        if is_covered[idx] {
            output.extend(kept_at[idx].iter().flat_map(|idx| originals[*idx]).cloned());
            continue;
        }
        // Text was added to the quote, removed from it, or it was split.
        if let Paragraph::Quote { children } = &paragraph {
            let restored = quotes
                .iter()
                .map(|quote| restore(quote, children.clone()))
                .max_by_key(|(_, count)| *count);
            if let Some((children, inner)) = restored.filter(|(_, count)| *count > 0) {
                count += inner;
                output.push(Paragraph::new_quote().with_children(children));
                continue;
            }
        }
        output.push(paragraph);
    }
    (output, count)
}

/// The longest sequence of pairs of equal elements that is in both lists.
fn common<A, B>(a: &[A], b: &[B], is_equal: impl Fn(&A, &B) -> bool) -> Vec<(usize, usize)> {
    let start = a.iter().zip(b).take_while(|(a, b)| is_equal(a, b)).count();
    let end = a[start..]
        .iter()
        .rev()
        .zip(b[start..].iter().rev())
        .take_while(|(a, b)| is_equal(a, b))
        .count();
    let (rows, columns) = (a.len() - start - end, b.len() - start - end);

    // Too many to compare all of them.
    let (rows, columns) = match rows.saturating_mul(columns) {
        0..=4_000_000 => (rows, columns),
        _ => (0, 0),
    };

    let mut equal = vec![false; rows * columns];
    let mut lengths = vec![0u32; (rows + 1) * (columns + 1)];
    let at = |row: usize, column: usize| row * (columns + 1) + column;
    for row in (0..rows).rev() {
        for column in (0..columns).rev() {
            let is_same = is_equal(&a[start + row], &b[start + column]);
            equal[row * columns + column] = is_same;
            lengths[at(row, column)] = if is_same {
                lengths[at(row + 1, column + 1)] + 1
            } else {
                lengths[at(row + 1, column)].max(lengths[at(row, column + 1)])
            };
        }
    }

    let mut pairs: Vec<_> = (0..start).map(|idx| (idx, idx)).collect();
    let (mut row, mut column) = (0, 0);
    while row < rows && column < columns {
        if equal[row * columns + column] {
            pairs.push((start + row, start + column));
            row += 1;
            column += 1;
        } else if lengths[at(row + 1, column)] >= lengths[at(row, column + 1)] {
            row += 1;
        } else {
            column += 1;
        }
    }
    pairs.extend(
        (0..end)
            .rev()
            .map(|idx| (a.len() - 1 - idx, b.len() - 1 - idx)),
    );
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &str = r#"<html><head><style>p { margin: 0 }</style></head><body style="color: navy">
<p class="logo"><img src="https://example.com/logo.png"></p>
<p class="a"><span style="color:red">One</span> <img src="https://example.com/b.png" alt="Smile"></p>
<table width="600"><tr><td style="padding: 9px"><p class="b">Two <font size=2>words</font></p></td></tr></table>
<ul class="c"><li>a</li><li>b</li></ul>
<ul class="d"><li>c</li></ul>
<p class="e">Three<br>lines</p>
<!-- hidden -->
</body></html>"#;

    fn signature() -> Signature {
        Signature::from_html(
            "<table><tr><td><b style=\"color:#c00\">Rob</b><br>Example</td></tr></table>",
        )
        .expect("a signature")
    }

    fn reply_to(page: &str) -> Body {
        let document = html::parse(Cursor::new(page)).unwrap();
        Body::quoting(
            &["On Monday, Jane <jane@example.com> wrote:".to_string()],
            &[Quoted::Html(page.to_string())],
            document,
            Some(signature()),
        )
    }

    fn edit(body: &mut Body, change: impl Fn(String) -> String) {
        let before = body.to_markdown().unwrap();
        let after = change(before.clone());
        assert_ne!(before, after);
        body.update_from_markdown(&after).unwrap();
    }

    /// The quote as it was before any edit.
    fn quote_of(html: &str) -> &str {
        &html[html.find("<blockquote").expect("a quote")..]
    }

    #[test]
    fn a_reply_has_the_html_of_the_original() {
        let body = reply_to(MAIL);
        let html = body.to_html().unwrap();
        for part in [
            "<p>On Monday, Jane &lt;jane@example.com&gt; wrote:</p>",
            "<style>\n.elma-original p { margin: 0 }\n</style>",
            "<div class=\"elma-original\" style=\"color: navy\">",
            "<p class=\"a\"><span style=\"color:red\">One</span> <img",
            "<td style=\"padding: 9px\">",
            "<b style=\"color:#c00\">Rob</b>",
        ] {
            assert!(html.contains(part), "{part}: {html}");
        }
        for part in ["hidden", "data-elma", "contenteditable"] {
            assert!(!html.contains(part), "{part}: {html}");
        }
        assert!(
            body.to_draft_html()
                .unwrap()
                .contains("data-elma=\"quote\"")
        );
        assert!(html.find("Rob").unwrap() < html.find("On Monday").unwrap());
    }

    #[test]
    fn text_written_as_markdown_leaves_the_quote_alone() {
        let mut body = reply_to(MAIL);
        let before = body.to_html().unwrap();
        let markdown = body.to_markdown().unwrap();
        assert!(markdown.contains("\n<!-- signature -->\n"), "{markdown}");
        assert!(!markdown.contains("https://"), "{markdown}");
        assert!(markdown.contains("> One Smile\n"), "{markdown}");

        edit(&mut body, |text| format!("Hello *Jane*,\n\nbye\n{text}"));
        let after = body.to_html().unwrap();
        assert!(
            after.starts_with("<p>Hello <i>Jane</i>,</p>\n<p>bye</p>\n<div"),
            "{after}"
        );
        assert_eq!(quote_of(&after), quote_of(&before));

        // And once more.
        edit(&mut body, |text| text.replace("bye", "Bye"));
        let after = body.to_html().unwrap();
        assert!(after.contains("<p>Bye</p>"), "{after}");
        assert_eq!(quote_of(&after), quote_of(&before));
    }

    #[test]
    fn an_answer_within_the_quote_splits_it() {
        let mut body = reply_to(MAIL);
        edit(&mut body, |text| {
            text.replace("> Two words\n", "> Two words\n\nIndeed.\n\n")
        });
        let html = body.to_html().unwrap();
        assert_eq!(
            html.matches("<blockquote type=\"cite\"").count(),
            2,
            "{html}"
        );
        let (first, second) = html.split_once("<p>Indeed.</p>").expect("the answer");
        for (part, names) in [(first, ["a", "b", "logo"]), (second, ["c", "d", "e"])] {
            for name in names {
                let class = format!("class=\"{name}\"");
                assert_eq!(html.matches(&class).count(), 1, "{name}: {html}");
                assert!(part.contains(&class), "{name}: {html}");
            }
            assert!(part.contains("margin: 0"), "{html}");
        }
    }

    #[test]
    fn a_trimmed_quote_keeps_the_rest() {
        let mut body = reply_to(MAIL);
        edit(&mut body, |text| {
            let start = text.find("> - a").unwrap();
            let end = text.find("> Three").unwrap();
            format!("{}{}", &text[..start], &text[end..])
        });
        let html = body.to_html().unwrap();
        assert!(
            html.contains("class=\"a\"") && html.contains("class=\"e\""),
            "{html}"
        );
        assert!(
            !html.contains("class=\"c\"") && !html.contains("class=\"d\""),
            "{html}"
        );
    }

    #[test]
    fn the_signature_is_where_its_line_is() {
        let position = |body: &Body| {
            let html = body.to_html().unwrap();
            (
                html.find("Rob"),
                html.find("Example"),
                html.matches("Rob").count(),
            )
        };
        let mut body = reply_to(MAIL);
        // Moved to the end.
        edit(&mut body, |text| {
            format!(
                "{}\n<!-- signature -->\n",
                text.replace("<!-- signature -->", "")
            )
        });
        let html = body.to_html().unwrap();
        assert!(html.find("Rob") > html.find("</blockquote>"), "{html}");
        assert!(html.contains("<b style=\"color:#c00\">Rob</b>"), "{html}");
        // Deleted.
        edit(&mut body, |text| text.replace("<!-- signature -->", ""));
        assert_eq!(position(&body), (None, None, 0));
        assert!(!body.to_markdown().unwrap().contains("<!--"));
        // Typed again, right below the text, and more than once.
        edit(&mut body, |text| {
            format!("Hello\n<!--Signature-->\n<!-- signature -->\n{text}")
        });
        assert_eq!(position(&body).2, 1);
        let html = body.to_html().unwrap();
        assert!(
            html.starts_with("<p>Hello</p>\n<div id=\"Signature\" class=\"gmail_signature\""),
            "{html}"
        );
    }

    #[test]
    fn only_a_line_of_its_own_is_the_signature() {
        for text in [
            "a <!-- signature -->",
            "> <!-- signature -->",
            "```\n<!-- signature -->\n```",
            "    <!-- signature -->",
        ] {
            assert_eq!(with_signature_token(text), text);
        }
        assert_eq!(
            with_signature_token("```\n```\n\n<!-- signature -->\nb"),
            format!("```\n```\n\n{SIGNATURE_TOKEN}\n\nb\n")
        );
    }

    #[test]
    fn html_is_edited_as_it_is() {
        let mut body = reply_to(MAIL);
        let before = body.to_html().unwrap();
        let page = body.to_html_page().unwrap();
        assert!(page.starts_with(EMPTY_PARAGRAPH), "{page}");
        body.update_from_html(&page).unwrap();
        assert_eq!(body.to_html().unwrap(), before);

        // An editor that doesn't know about locks may change the signature.
        let edited = page
            .replace("<p></p>", "<p>Hi</p>")
            .replace(">Rob<", ">Bob<")
            .replace(">Three<", ">Four<");
        body.update_from_html(&edited).unwrap();
        let html = body.to_html().unwrap();
        assert_eq!(
            html,
            format!("<p>Hi</p>\n{}", before.replace(">Three<", ">Four<"))
        );

        // The next edit may be in Markdown.
        edit(&mut body, |text| text.replace("Hi", "Hello"));
        assert_eq!(body.to_html().unwrap(), html.replace("<p>Hi<", "<p>Hello<"));

        let page = body.to_html_page().unwrap();
        let range = mail_html::find_marked(&page, "signature").unwrap();
        let mut page = page;
        page.replace_range(range, "");
        body.update_from_html(&page).unwrap();
        assert!(!body.to_html().unwrap().contains("Rob"));
    }

    #[test]
    fn a_draft_is_read_back() {
        let mut body = reply_to(MAIL);
        edit(&mut body, |text| format!("Hello\n{text}"));
        let mut draft = Body::from_draft_html(&body.to_draft_html().unwrap()).unwrap();
        assert_eq!(draft.to_html().unwrap(), body.to_html().unwrap());
        edit(&mut draft, |text| {
            assert!(text.contains(SIGNATURE_COMMENT));
            text.replace("Hello", "Hi")
        });
        let expected = body.to_html().unwrap().replace("Hello", "Hi");
        assert_eq!(draft.to_html().unwrap(), expected);
    }

    #[test]
    fn a_sender_cannot_fake_a_signature() {
        let body = reply_to(
            "<div data-elma=\"signature\" contenteditable=\"false\">Fake</div><p>a</p></blockquote><p>b</p>",
        );
        let markdown = body.to_markdown().unwrap();
        assert!(
            markdown.contains("> Fake") && markdown.contains("> b"),
            "{markdown}"
        );
    }

    #[test]
    fn a_new_message_starts_with_the_signature() {
        let mut body = Body::default();
        body.offer_signature(Some(signature()));
        assert!(body.is_blank());
        edit(&mut body, |text| format!("Hello{text}"));
        assert!(!body.is_blank());
        assert_eq!(
            body.to_html().unwrap(),
            "<p>Hello</p>\n\n\
             <div id=\"Signature\" class=\"gmail_signature\" data-smartmail=\"gmail_signature\">\n\
             <table role=\"presentation\" border=\"0\" cellpadding=\"0\" cellspacing=\"0\">\
             <tbody><tr><td>\n\
             <table><tr><td>\
             <b style=\"color:#c00\">Rob</b><br>Example</td></tr></table>\n\
             </td></tr></tbody></table>\n</div>\n"
        );
    }

    #[test]
    fn the_text_of_a_signature_is_used_for_plain_text() {
        let text_of = |signature: Signature| {
            let mut body = Body::default();
            body.offer_signature(Some(signature));
            let text = plain_text(&body);
            text.trim_matches('\n').to_string()
        };
        assert_eq!(text_of(signature()), "-- \nRob\nExample");
        assert_eq!(text_of(signature().with_text(ART)), below_separator(ART));
        assert_eq!(
            text_of(signature().with_text("\r\n-- \r\na\tb\r\n")),
            "-- \na       b"
        );
        assert_eq!(text_of(signature().with_text(" \n")), "-- \nRob\nExample");
        assert_eq!(
            text_of(Signature::from_text(ART).unwrap()),
            below_separator(ART)
        );
        assert_eq!(Signature::from_text(" \n"), None);
        assert_eq!(Signature::from_text("-- \n"), None);
        assert_eq!(Signature::from_html("<p></p>"), None);
    }

    /// Its layout is lost if anything reads it as text to be wrapped.
    const ART: &str = "  /\\_/\\    Rob <r@example.com>\n ( o.o )   *Example* & Sons\n\n    ------------------------------------------------------------------------------------ end";

    #[test]
    fn only_the_text_of_a_signature_has_a_separator() {
        let text = Signature::from_text("Rob");
        for with_separator in ["-- \nRob", "--\nRob", "\n-- \r\n\r\nRob\r\n"] {
            assert_eq!(Signature::from_text(with_separator), text);
        }
        for source in ["<b>Rob</b>", "-- <br><b>Rob</b>", "<div>--</div><p>Rob</p>"] {
            let signature = Signature::from_html(source).unwrap();
            assert_eq!(signature.text, "-- \nRob");
            assert!(signature.html.contains(&format!("<td>\n{source}\n</td>")));
        }
        assert!(!text.unwrap().html.contains("--"));
        let image = Signature::from_html("<img src=\"https://example.com/a.png\">");
        assert_eq!(image.unwrap().text, "");
    }

    fn plain_text(body: &Body) -> String {
        body.to_plain_text(|document| {
            let mut output = Vec::new();
            tdoc::formatter::Formatter::new_ascii(&mut output).write_document(document)?;
            Ok(String::from_utf8(output)?)
        })
        .unwrap()
    }

    #[test]
    fn a_signature_that_is_only_text_keeps_its_lines_in_html() {
        let mut body = Body::default();
        body.offer_signature(Signature::from_text(ART));
        let html = body.to_html().unwrap();
        let expected = "<div style=\"font-family: monospace\">\
             &nbsp; /\\_/\\&nbsp;&nbsp;&nbsp; Rob &lt;r@example.com&gt;<br>\n\
             &nbsp;( o.o )&nbsp;&nbsp; *Example* &amp; Sons<br>\n<br>\n&nbsp;";
        assert!(html.contains(expected), "{html}");

        // It is not a block of code for whoever reads it.
        let received = html.replace('\n', "\r\n");
        let read = html::parse(Cursor::new(&received)).unwrap();
        let is_text = |p: &Paragraph| matches!(p, Paragraph::Text { .. });
        assert!(read.paragraphs.iter().all(is_text), "{read:?}");
        assert!(!format!("{read:?}").contains("\\r"), "{read:?}");
        assert_eq!(
            body.to_text_document().paragraphs.last(),
            Some(&text_paragraph(signatures::mark(ART)))
        );
    }

    #[test]
    fn the_styles_of_a_signature_only_apply_to_it() {
        let html = |source: &str| Signature::from_html(source).unwrap().html;
        let styled = html("<style>b { color: red }</style><b>Rob</b>");
        assert!(
            styled.contains(
                "<div class=\"elma-signature\"><style>\n.elma-signature b { color: red }"
            ),
            "{styled}"
        );
        let body = html("<body style=\"color: red\"><b>Rob</b></body>");
        assert!(
            body.contains("<div class=\"elma-signature\" style=\"color: red\"><b>Rob</b></div>"),
            "{body}"
        );
        assert!(!html("<div><b>Rob</b></div>").contains("elma-signature"));
    }

    #[test]
    fn a_draft_keeps_the_text_of_the_signature() {
        let stored = |signature: &Signature| {
            let mut body = Body::default();
            body.offer_signature(Some(signature.clone()));
            let page = body.to_draft_html().unwrap().replace('\n', "\r\n");
            Body::from_draft_html(&page).unwrap()
        };
        // Even if the account has another one by now.
        let mut draft = stored(&Signature::from_text(ART).unwrap());
        draft.allow_signature(Some(signature()));
        assert_eq!(plain_text(&draft).trim_matches('\n'), below_separator(ART));

        let both = signature().with_text(ART);
        let mut draft = stored(&both);
        assert_eq!(plain_text(&draft).trim_matches('\n'), "-- \nRob\nExample");
        draft.allow_signature(Some(both));
        assert_eq!(plain_text(&draft).trim_matches('\n'), below_separator(ART));
    }

    #[test]
    fn the_signature_is_found_in_a_draft_that_is_only_text() {
        let parse = |text: &str| markdown::parse(Cursor::new(text)).unwrap().paragraphs;
        let read = |text: &str| Body::from_draft_text(text, Signature::from_text(ART), parse);
        let text = format!("Hello\n\n{}\n\nBelow\n", below_separator(ART));
        let body = read(&text);
        assert_eq!(plain_text(&body), text);
        let markdown = body.to_markdown().unwrap();
        assert_eq!(markdown, "Hello\n\n<!-- signature -->\n\nBelow\n");

        let quoted = format!(
            "Hello\n\n{}\n",
            below_separator(ART).replace("  /", ">   /")
        );
        assert!(!read(&quoted).document.paragraphs.iter().any(is_signature));
    }

    #[test]
    fn an_empty_message_can_be_answered() {
        let body = reply_to("<!-- nothing -->");
        assert_eq!(body.document.paragraphs.len(), 5);
        assert!(body.to_html().unwrap().contains("Rob"));
    }
}
