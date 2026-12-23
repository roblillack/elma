use ansi_to_tui::IntoText;
use anyhow::{Context, Result};
use ratatui::text::Line;
use tdoc::{
    Document, InlineStyle,
    formatter::{Formatter, FormattingStyle, StyleTags},
};

use crate::ui::Theme;

/// A document as styled lines.
///
/// `background` is what the lines are drawn on, which inside a popup is not
/// the theme of the terminal: see [`crate::ui::Surface::background`].
pub fn render_document(
    document: &Document,
    width: u16,
    background: Theme,
) -> Result<Vec<Line<'static>>> {
    let mut buffer = Vec::new();
    Formatter::new(&mut buffer, style(width, background))
        .write_document(document)
        .context("failed to render FTML document")?;

    // Escape sequences in the document itself are not a concern: tdoc replaces
    // control characters, so the only ones in here are its own.
    let mut lines = buffer
        .into_text()
        .context("failed to convert rendered FTML output")?
        .lines;
    if background == Theme::Mono {
        for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
            span.style.fg = None;
            span.style.bg = None;
        }
    }
    Ok(lines)
}

fn style(width: u16, background: Theme) -> FormattingStyle {
    let mut style = FormattingStyle::ansi();
    style.wrap_width = width.max(10) as usize;
    // Ratatui has no notion of hyperlinks.
    style.enable_osc8_hyperlinks = false;
    match background {
        Theme::Dark => style.set_light_background(false),
        Theme::Light => style.set_light_background(true),
        // Links are told apart by colour alone otherwise.
        Theme::Mono => {
            style
                .text_styles
                .insert(InlineStyle::Link, StyleTags::new("\x1b[4m", "\x1b[24m"));
        }
    }
    style
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use ratatui::style::{Modifier, Style};
    use tdoc::html;

    use super::*;

    fn render(source: &str, background: Theme) -> Vec<Line<'static>> {
        let document = html::parse(Cursor::new(source)).unwrap();
        render_document(&document, 40, background).unwrap()
    }

    fn style_of(lines: &[Line<'_>], text: &str) -> Style {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains(text))
            .unwrap_or_else(|| panic!("no span with {text:?} in {lines:?}"))
            .style
    }

    const SOURCE: &str = "<p>plain <b>bold</b> <i>italic</i> \
        <a href=\"https://example.com/\">link</a> after</p><pre>code</pre>";

    #[test]
    fn formatting_becomes_styles() {
        for background in [Theme::Dark, Theme::Light] {
            let lines = render(SOURCE, background);
            assert_eq!(style_of(&lines, "plain"), Style::new());
            assert_eq!(style_of(&lines, "bold").add_modifier, Modifier::BOLD);
            assert_eq!(style_of(&lines, "italic").add_modifier, Modifier::ITALIC);
            assert!(style_of(&lines, "link").fg.is_some());
            assert!(style_of(&lines, "code").bg.is_some());
            // Not the terminal's default colour, which a popup does not have.
            assert_eq!(style_of(&lines, "after"), Style::new());
        }
    }

    #[test]
    fn without_colour_only_weight_is_left() {
        let lines = render(SOURCE, Theme::Mono);
        for span in lines.iter().flat_map(|line| &line.spans) {
            assert_eq!((span.style.fg, span.style.bg), (None, None), "{span:?}");
        }
        assert_eq!(style_of(&lines, "bold").add_modifier, Modifier::BOLD);
        assert_eq!(style_of(&lines, "link").add_modifier, Modifier::UNDERLINED);
    }

    #[test]
    fn a_message_cannot_style_itself() {
        let lines = render("<p>a\u{1b}[31mred</p>", Theme::Dark);
        assert_eq!(style_of(&lines, "red"), Style::new());
        assert!(lines[0].to_string().contains("[31mred"), "{lines:?}");
    }
}
