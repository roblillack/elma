use ansi_to_tui::IntoText;
use anyhow::{Context, Result};
use crossterm::style::{SetBackgroundColor, SetForegroundColor};
use ratatui::{prelude::IntoCrossterm, style::Color, text::Line};
use tdoc::{
    Document, InlineStyle,
    formatter::{Formatter, FormattingStyle, StyleTags},
};

use crate::ui::{Theme, ThemeKind};

/// A document as styled lines, with the targets of its links listed below each
/// section.
///
/// `theme` is the one for what the lines are drawn on, which inside a popup is not
/// the one of the terminal: see [`Theme::on`].
pub fn render_document(
    document: &Document,
    width: u16,
    theme: Theme,
) -> Result<Vec<Line<'static>>> {
    render(document, style(width, theme), theme)
}

/// The same without the targets of the links, for where these can be selected.
pub fn render_without_targets(
    document: &Document,
    width: u16,
    theme: Theme,
) -> Result<Vec<Line<'static>>> {
    let mut style = style(width, theme);
    style.link_footnotes = false;
    render(document, style, theme)
}

fn render(document: &Document, style: FormattingStyle, theme: Theme) -> Result<Vec<Line<'static>>> {
    let mut buffer = Vec::new();
    Formatter::new(&mut buffer, style)
        .write_document(document)
        .context("failed to render FTML document")?;

    // Escape sequences in the document itself are not a concern: tdoc replaces
    // control characters, so the only ones in here are its own.
    let mut lines = buffer
        .into_text()
        .context("failed to convert rendered FTML output")?
        .lines;
    if theme.kind() == ThemeKind::Mono {
        for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
            span.style.fg = None;
            span.style.bg = None;
        }
    }
    Ok(lines)
}

fn style(width: u16, theme: Theme) -> FormattingStyle {
    let mut style = FormattingStyle::ansi();
    style.wrap_width = width.max(10) as usize;
    // Ratatui has no notion of hyperlinks.
    style.enable_osc8_hyperlinks = false;
    if let Some(scheme) = theme.scheme() {
        style.set_light_background(theme.kind() == ThemeKind::Light);
        for (inline, color) in [
            (InlineStyle::Link, scheme.link),
            (InlineStyle::Code, scheme.code),
        ] {
            let tags = StyleTags::new(foreground(color), "\x1b[39m");
            style.text_styles.insert(inline, tags);
        }
        style.code_block_style = StyleTags::new(background(scheme.code_bg), "\x1b[49m");
    } else {
        // Links are told apart by colour alone otherwise.
        style
            .text_styles
            .insert(InlineStyle::Link, StyleTags::new("\x1b[4m", "\x1b[24m"));
    }
    style
}

/// What switches the terminal to a colour of the text.
fn foreground(color: Color) -> String {
    SetForegroundColor(color.into_crossterm()).to_string()
}

/// What switches the terminal to a colour behind the text.
fn background(color: Color) -> String {
    SetBackgroundColor(color.into_crossterm()).to_string()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use ratatui::style::{Modifier, Style};
    use tdoc::html;

    use super::*;
    use crate::ui::theme::DEFAULT_COLORS;

    fn rendered(source: &str, kind: ThemeKind) -> Vec<Line<'static>> {
        let document = html::parse(Cursor::new(source)).unwrap();
        render_document(&document, 40, kind.into()).unwrap()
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
        for background in [ThemeKind::Dark, ThemeKind::Light] {
            let lines = rendered(SOURCE, background);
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
    fn links_and_code_have_the_configured_colors() {
        let settings = "[dark]\nlink = \"#010203\"\ncode = \"208\"\ncode_bg = \"blue\"";
        let colors = DEFAULT_COLORS.with(&settings.parse().unwrap()).unwrap();
        let theme = Theme::new(ThemeKind::Dark, Box::leak(Box::new(colors)));
        let source = format!("{SOURCE}<p><code>inline</code></p>");
        let document = html::parse(Cursor::new(source)).unwrap();
        let lines = render_document(&document, 40, theme).unwrap();
        assert_eq!(style_of(&lines, "link").fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(style_of(&lines, "inline").fg, Some(Color::Indexed(208)));
        // The number is what crossterm writes for any of the first 16.
        assert_eq!(style_of(&lines, "code").bg, Some(Color::Indexed(4)));
        assert_eq!(style_of(&lines, "after"), Style::new());
    }

    #[test]
    fn without_colour_only_weight_is_left() {
        let lines = rendered(SOURCE, ThemeKind::Mono);
        for span in lines.iter().flat_map(|line| &line.spans) {
            assert_eq!((span.style.fg, span.style.bg), (None, None), "{span:?}");
        }
        assert_eq!(style_of(&lines, "bold").add_modifier, Modifier::BOLD);
        assert_eq!(style_of(&lines, "link").add_modifier, Modifier::UNDERLINED);
    }

    #[test]
    fn a_message_cannot_style_itself() {
        let lines = rendered("<p>a\u{1b}[31mred</p>", ThemeKind::Dark);
        assert_eq!(style_of(&lines, "red"), Style::new());
        assert!(lines[0].to_string().contains("[31mred"), "{lines:?}");
    }
}
