//! Turns documents into styled lines.

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use tdoc::{
    AlertKind, Document, InlineStyle,
    formatter::{Decoration, FormattingStyle, StyledSpan, lay_out},
};

use crate::links::ShownLinks;
use crate::ui::{Theme, ThemeKind};

/// A document as styled lines, with the targets of its links listed below each
/// section.
///
/// `theme` is the one for what the lines are drawn on, which inside a popup is not
/// the one of the terminal: see [`Theme::on`].
pub(crate) fn render_document(document: &Document, width: u16, theme: Theme) -> Vec<Line<'static>> {
    render(document, &style(width, theme), theme).0
}

/// The same without the targets of the links, for where these can be selected, and
/// where the links are.
pub(crate) fn render_with_links(
    document: &Document,
    width: u16,
    theme: Theme,
) -> (Vec<Line<'static>>, ShownLinks) {
    let mut style = style(width, theme);
    style.link_footnotes = false;
    render(document, &style, theme)
}

fn render(
    document: &Document,
    style: &FormattingStyle,
    theme: Theme,
) -> (Vec<Line<'static>>, ShownLinks) {
    let text = lay_out(document, style);
    let links = ShownLinks::in_text(&text);
    let lines = text.lines.into_iter().map(|line| {
        let spans = line.spans.into_iter();
        let spans = spans.map(|span| {
            let style = style_of(&span, theme);
            Span::styled(span.text, style)
        });
        Line::from_iter(spans)
    });
    // There is some space below the text.
    (lines.chain([Line::default()]).collect(), links)
}

fn style(width: u16, theme: Theme) -> FormattingStyle {
    let mut style = FormattingStyle::ansi();
    style.wrap_width = width.max(10) as usize;
    if theme.scheme().is_some() {
        // Code blocks have a background, which has to go all the way to the right.
        style.set_light_background(theme.kind() == ThemeKind::Light);
    }
    style
}

fn style_of(span: &StyledSpan, theme: Theme) -> Style {
    let scheme = theme.scheme();
    let mut style = Style::new();
    if let Some(scheme) = scheme.filter(|_| span.is_code_block) {
        style = style.bg(scheme.code_bg);
    }
    // The color of the innermost one is what counts.
    for inline in &span.styles {
        style = match inline {
            InlineStyle::Bold => style.add_modifier(Modifier::BOLD),
            InlineStyle::Italic => style.add_modifier(Modifier::ITALIC),
            InlineStyle::Underline => style.add_modifier(Modifier::UNDERLINED),
            InlineStyle::Strike => style.add_modifier(Modifier::CROSSED_OUT),
            InlineStyle::Highlight => style.add_modifier(Modifier::REVERSED),
            InlineStyle::Link => Style {
                fg: scheme.map(|scheme| scheme.link),
                ..style.add_modifier(Modifier::UNDERLINED)
            },
            InlineStyle::Code => Style {
                fg: scheme.map(|scheme| scheme.code),
                ..style
            },
            _ => style,
        };
    }
    match &span.decoration {
        Some(decoration) => style.patch(decoration_style(decoration, theme.kind())),
        None => style,
    }
}

fn decoration_style(decoration: &Decoration, theme: ThemeKind) -> Style {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let kind = match decoration {
        Decoration::Rule => return dim,
        Decoration::Alert(kind) => kind.as_ref(),
        _ => None,
    };
    let (dark, light) = match kind {
        Some(AlertKind::Note) => (Color::LightBlue, Color::Blue),
        Some(AlertKind::Tip) => (Color::LightGreen, Color::Green),
        Some(AlertKind::Important) => (Color::LightMagenta, Color::Magenta),
        Some(AlertKind::Warning) => (Color::LightYellow, Color::Yellow),
        Some(AlertKind::Caution) => (Color::LightRed, Color::Red),
        // Dimming leaves too little contrast on a light background.
        _ => match theme {
            ThemeKind::Dark => return dim.fg(Color::Gray),
            ThemeKind::Light => return Style::new().fg(Color::DarkGray),
            ThemeKind::Mono => return dim,
        },
    };
    match theme {
        ThemeKind::Dark => Style::new().fg(dark),
        ThemeKind::Light => Style::new().fg(light),
        ThemeKind::Mono => Style::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tdoc::html;

    use super::*;
    use crate::ui::theme::DEFAULT_COLORS;

    fn rendered(source: &str, kind: ThemeKind) -> Vec<Line<'static>> {
        let document = html::parse(Cursor::new(source)).unwrap();
        render_document(&document, 40, kind.into())
    }

    fn style_at(lines: &[Line<'_>], text: &str) -> Style {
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
            assert_eq!(style_at(&lines, "plain"), Style::new());
            assert_eq!(style_at(&lines, "bold").add_modifier, Modifier::BOLD);
            assert_eq!(style_at(&lines, "italic").add_modifier, Modifier::ITALIC);
            let link = style_at(&lines, "link");
            assert!(link.fg.is_some());
            assert_eq!(link.add_modifier, Modifier::UNDERLINED);
            assert!(style_at(&lines, "code").bg.is_some());
            // Not the terminal's default colour, which a popup does not have.
            assert_eq!(style_at(&lines, "after"), Style::new());
        }
    }

    #[test]
    fn links_and_code_have_the_configured_colors() {
        let settings = "[dark]\nlink = \"#010203\"\ncode = \"208\"\ncode_bg = \"blue\"";
        let colors = DEFAULT_COLORS.with(&settings.parse().unwrap()).unwrap();
        let theme = Theme::new(ThemeKind::Dark, Box::leak(Box::new(colors)));
        let source = format!("{SOURCE}<p><code>inline</code></p>");
        let document = html::parse(Cursor::new(source)).unwrap();
        let lines = render_document(&document, 40, theme);
        assert_eq!(style_at(&lines, "link").fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(style_at(&lines, "inline").fg, Some(Color::Indexed(208)));
        assert_eq!(style_at(&lines, "code").bg, Some(Color::Blue));
        assert_eq!(style_at(&lines, "after"), Style::new());
    }

    #[test]
    fn without_colour_only_weight_is_left() {
        let lines = rendered(SOURCE, ThemeKind::Mono);
        for span in lines.iter().flat_map(|line| &line.spans) {
            assert_eq!((span.style.fg, span.style.bg), (None, None), "{span:?}");
        }
        assert_eq!(style_at(&lines, "bold").add_modifier, Modifier::BOLD);
        assert_eq!(style_at(&lines, "link").add_modifier, Modifier::UNDERLINED);
    }

    #[test]
    fn a_message_cannot_style_itself() {
        let lines = rendered("<p>a\u{1b}[31mred</p>", ThemeKind::Dark);
        assert_eq!(style_at(&lines, "red"), Style::new());
        assert!(lines[0].to_string().contains("[31mred"), "{lines:?}");
    }
}
