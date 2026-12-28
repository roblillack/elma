//! Finding places in a text that is wrapped, and the same place after it has been
//! wrapped anew.
//!
//! A place is told by the number of letters and digits from there to the end.
//! Those are the same however the text is wrapped, while line breaks,
//! indentation, the `|` in front of every line of a quote and the length of a
//! ruler are not.  From the end, because the headers at the beginning are
//! shortened to fit.

use std::ops::Range;

use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};

/// The place at the top of the screen when `lines`, wrapped to `width`, are
/// scrolled down by `scroll` rows.
pub(super) fn position_at(lines: &[Line<'_>], width: u16, scroll: u16) -> usize {
    let mut rows_left = scroll as usize;
    let mut before = 0;
    for line in lines {
        let rows = row_count(line, width);
        if rows > rows_left {
            let above = letters_by_row(line, width, rows);
            before += above.iter().take(rows_left).sum::<usize>();
            break;
        }
        rows_left -= rows;
        before += letters_in(line);
    }
    total(lines) - before
}

/// The row `position` is in when `lines` are wrapped to `width`.
pub(super) fn row_of(lines: &[Line<'_>], width: u16, position: usize) -> usize {
    let mut letters_left = total(lines).saturating_sub(position);
    let mut row = 0;
    for line in lines {
        let rows = row_count(line, width);
        let in_line = letters_in(line);
        if in_line > letters_left {
            for in_row in letters_by_row(line, width, rows) {
                if in_row > letters_left {
                    break;
                }
                letters_left -= in_row;
                row += 1;
            }
            return row;
        }
        letters_left -= in_line;
        row += rows;
    }
    row
}

/// How many rows `lines` take when they are wrapped to `width`.
pub(super) fn rows_of(lines: &[Line<'_>], width: u16) -> usize {
    lines.iter().map(|line| row_count(line, width)).sum()
}

/// Which rows of a single `line`, wrapped to `width`, the characters in `chars` are
/// in.  `rows` is how many it has.
pub(super) fn rows_of_chars(
    line: &Line<'_>,
    width: u16,
    rows: usize,
    chars: Range<usize>,
) -> Range<usize> {
    if rows <= 1 {
        return 0..rows;
    }
    let mut line = Line::raw(line.to_string());
    restyle(&mut line, chars, |style| style.reversed());
    let area = Rect::new(0, 0, width, u16::try_from(rows).unwrap_or(u16::MAX));
    let mut buffer = Buffer::empty(area);
    wrapped(&line).render(area, &mut buffer);
    let is_reversed = |row: &[Cell]| {
        let mut cells = row.iter();
        cells.any(|cell| cell.modifier.contains(Modifier::REVERSED))
    };
    let mut rows = buffer.content().chunks(width.max(1) as usize);
    let start = rows.position(is_reversed).unwrap_or(0);
    let more = rows.take_while(|row| is_reversed(row)).count();
    start..start + 1 + more
}

/// Change the style of the characters of `line` that are in `chars`.
pub(super) fn restyle(line: &mut Line<'_>, chars: Range<usize>, change: impl Fn(Style) -> Style) {
    let mut spans = Vec::with_capacity(line.spans.len() + 2);
    let mut position = 0;
    for span in line.spans.drain(..) {
        let length = span.content.chars().count();
        let end = position + length;
        let start_within = chars.start.clamp(position, end) - position;
        let end_within = chars.end.clamp(position, end) - position;
        position = end;
        if start_within >= end_within {
            spans.push(span);
            continue;
        }
        let mut add = |range: Range<usize>, style: Style| {
            if !range.is_empty() {
                let chars = span.content.chars().skip(range.start).take(range.len());
                spans.push(Span::styled(chars.collect::<String>(), style));
            }
        };
        add(0..start_within, span.style);
        add(start_within..end_within, change(span.style));
        add(end_within..length, span.style);
    }
    line.spans = spans;
}

fn total(lines: &[Line<'_>]) -> usize {
    lines.iter().map(letters_in).sum()
}

fn wrapped<'a>(line: &Line<'a>) -> Paragraph<'a> {
    Paragraph::new(line.clone()).wrap(Wrap { trim: false })
}

pub(super) fn row_count(line: &Line<'_>, width: u16) -> usize {
    wrapped(line).line_count(width)
}

/// How many letters each of the `rows` of a single wrapped `line` has.
fn letters_by_row(line: &Line<'_>, width: u16, rows: usize) -> Vec<usize> {
    if rows <= 1 {
        return vec![letters_in(line)];
    }
    let area = Rect::new(0, 0, width, u16::try_from(rows).unwrap_or(u16::MAX));
    let mut buffer = Buffer::empty(area);
    wrapped(line).render(area, &mut buffer);
    buffer
        .content()
        .chunks(width.max(1) as usize)
        .map(|row| letters(row.iter().map(|cell| cell.symbol())))
        .collect()
}

fn letters_in(line: &Line<'_>) -> usize {
    letters(line.spans.iter().map(|span| span.content.as_ref()))
}

fn letters<'a>(texts: impl Iterator<Item = &'a str>) -> usize {
    texts
        .flat_map(str::chars)
        .filter(|ch| ch.is_alphanumeric())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_found_again_at_another_width() {
        let lines = [
            Line::raw("From: someone"),
            Line::raw(""),
            Line::raw("one two three four five six seven eight nine ten"),
            Line::raw("the end"),
        ];
        // At 10 columns, "seven" is on row 6; at 24, it is in the second row of
        // its line.
        let position = position_at(&lines, 10, 6);
        assert_eq!(position, "seveneightninetentheend".len());
        assert_eq!(row_of(&lines, 24, position), 3);
        assert_eq!(row_of(&lines, 10, position), 6, "and back");
        assert_eq!(row_of(&lines, 100, position), 2);
        assert_eq!((rows_of(&lines, 10), rows_of(&lines, 100)), (10, 4));

        let shortened = [Line::raw("From: so..."), lines[2].clone(), lines[3].clone()];
        assert_eq!(row_of(&shortened, 100, position), 1);
        assert_eq!(row_of(&lines, 10, position_at(&lines, 10, 0)), 0);
    }

    /// Wide characters take two cells and are still one letter each.
    #[test]
    fn wide_characters_count_once() {
        let lines = [Line::raw("日本語日本語"), Line::raw("end")];
        assert_eq!(position_at(&lines, 6, 1), 3 + 3);
        assert_eq!(row_of(&lines, 6, 3 + 3), 1);
        assert_eq!(row_of(&lines, 40, 3), 1);
    }

    #[test]
    fn the_rows_of_a_part_of_a_line_are_found() {
        let line = Line::raw("one two three four");
        let rows = row_count(&line, 9);
        assert_eq!(rows, 3);
        assert_eq!(rows_of_chars(&line, 9, rows, 0..3), 0..1);
        assert_eq!(rows_of_chars(&line, 9, rows, 4..13), 0..2);
        assert_eq!(rows_of_chars(&line, 9, rows, 14..18), 2..3);
        assert_eq!(rows_of_chars(&line, 40, 1, 14..18), 0..1);
    }

    #[test]
    fn only_what_was_asked_for_is_reversed() {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut line = Line::from(vec![Span::raw("äbc"), Span::styled("def", bold)]);
        restyle(&mut line, 1..4, |style| style.reversed());
        let reversed = |style: Style| style.add_modifier(Modifier::REVERSED);
        assert_eq!(
            line.spans,
            [
                Span::raw("ä"),
                Span::styled("bc", reversed(Style::new())),
                Span::styled("d", reversed(bold)),
                Span::styled("ef", bold),
            ]
        );
    }
}
