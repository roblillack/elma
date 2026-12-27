//! The bar below an open message: what state it is in at the left, or where the
//! highlighted link leads, and where in it one is at the right.

use ratatui::text::Line;
use unicode_width::UnicodeWidthStr;

use super::{MessagePlace, headers};
use crate::app::{App, MessageViewState};
use crate::links::address_within;
use crate::model::format_size;

/// Between two things that are next to each other.
const SEPARATOR: &str = " • ";
/// The least there is between the two sides.
const GAP: usize = 2;

/// How long something stays as the window gets narrower, the first to go first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Size,
    PartType,
    PlaceInList,
    Attachments,
    Thread,
    Raw,
    Essential,
}

type Item = (Rank, String);

/// What the bar says in `width` columns.  The address of the highlighted link takes
/// the place of what is at the left, and a `notice` that of both.
pub(super) fn message_status(
    app: &App,
    view: &MessageViewState,
    notice: Option<String>,
    place: &MessagePlace,
    width: u16,
) -> Line<'static> {
    let width = usize::from(width);
    let left = match (notice, view.selected_link()) {
        (Some(notice), _) => vec![(Rank::Essential, notice)],
        (None, Some(link)) => {
            // Cut off like any other text, it might no longer say whose it is.
            let room = width.saturating_sub(view.position_text().width() + GAP);
            vec![(Rank::Essential, address_within(link, room))]
        }
        (None, None) => state_items(app, view, place),
    };
    arrange(left, reading_items(view, place), width)
}

/// What is to be known about the message as a whole.
fn state_items(app: &App, view: &MessageViewState, place: &MessagePlace) -> Vec<Item> {
    let mut items = vec![match view.message_index {
        Some(_) => (Rank::PlaceInList, app.place_in_list(view)),
        None => (Rank::Essential, app.place_elsewhere()),
    }];
    // The attachments are counted at the other side, and a new message is about
    // to be marked as read, just by being open.
    let is_shown = |flag: &char| match flag {
        ' ' | '@' => false,
        'N' => view.read_at.is_none(),
        _ => true,
    };
    let flags: String = view
        .message
        .flag_string()
        .chars()
        .filter(is_shown)
        .collect();
    if !flags.is_empty() {
        items.push((Rank::Essential, flags));
    }
    if !place.has_map
        && let Some(map) = app.thread_map(usize::MAX)
    {
        let text = format!("Thread {}/{}", map.place, map.count);
        items.push((Rank::Thread, text));
    }
    match app.scheduled_count() {
        0 => {}
        count => items.push((Rank::Essential, format!("{count} scheduled"))),
    }
    items
}

/// What is on screen of the message.
fn reading_items(view: &MessageViewState, place: &MessagePlace) -> Vec<Item> {
    let mut items = Vec::new();
    if view.unformatted {
        items.push((Rank::Raw, "raw".to_string()));
    }
    let parts = &view.content.parts;
    if let Some((index, part)) = place
        .part
        .and_then(|index| Some((index, parts.get(index)?)))
    {
        let mime_type = part.content_type.split(';').next().unwrap_or_default();
        let mime_type = mime_type.trim().to_ascii_lowercase();
        let text = match parts.len() {
            1 => mime_type,
            count => format!("{mime_type} ({} of {count})", index + 1),
        };
        items.push((Rank::PartType, text));
    }
    if view.message.size > 0 {
        let size = format_size(view.message.size);
        items.push((Rank::Size, size.trim().to_string()));
    }
    let attachments = &view.content.attachments;
    match attachments.iter().filter(|file| !file.inline).count() {
        0 => {}
        1 => items.push((Rank::Attachments, "1 attachment".to_string())),
        count => items.push((Rank::Attachments, format!("{count} attachments"))),
    }
    items.push((Rank::Essential, view.position_text()));
    items
}

/// Put both sides into `width` columns, without the least important items if
/// there is no room for all of them.
fn arrange(mut left: Vec<Item>, mut right: Vec<Item>, width: usize) -> Line<'static> {
    loop {
        let start = join(&left);
        let end = join(&right);
        let room = width.saturating_sub(end.width() + GAP);
        if start.width() <= room {
            let padding = width - start.width() - end.width();
            return Line::raw(format!("{start}{}{end}", " ".repeat(padding)));
        }
        let least = left.iter().chain(&right).map(|(rank, _)| *rank).min();
        match least {
            Some(rank) if rank < Rank::Essential => {
                left.retain(|(other, _)| *other != rank);
                right.retain(|(other, _)| *other != rank);
            }
            // The position stays, unless it is all there is room for.
            _ if room > 0 => {
                let start = headers::fit(Line::raw(start), room).to_string();
                let padding = width - start.width() - end.width();
                return Line::raw(format!("{start}{}{end}", " ".repeat(padding)));
            }
            _ => return headers::fit(Line::raw(end), width),
        }
    }
}

fn join(items: &[Item]) -> String {
    let texts: Vec<&str> = items.iter().map(|(_, text)| text.as_str()).collect();
    texts.join(SEPARATOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arranged(left: &str, width: usize) -> String {
        let left = vec![
            (Rank::PlaceInList, "Inbox 3/9".to_string()),
            (Rank::Essential, left.to_string()),
        ];
        let right = vec![
            (Rank::PartType, "text/html".to_string()),
            (Rank::Size, "17K".to_string()),
            (Rank::Essential, "Line 1-9/9".to_string()),
        ];
        let line = arrange(left, right, width).to_string();
        assert!(line.width() <= width, "{line:?} in {width} columns");
        line
    }

    #[test]
    fn the_least_important_goes_first() {
        assert_eq!(
            arranged("D", 45),
            "Inbox 3/9 • D    text/html • 17K • Line 1-9/9"
        );
        assert_eq!(
            arranged("D", 42),
            "Inbox 3/9 • D       text/html • Line 1-9/9"
        );
        assert_eq!(arranged("D", 30), "Inbox 3/9 • D       Line 1-9/9");
        assert_eq!(arranged("D", 20), "D         Line 1-9/9");
    }

    #[test]
    fn the_position_outlasts_a_long_text() {
        assert_eq!(arranged("日本語 and more", 20), "日本語 …  Line 1-9/9");
        assert_eq!(arranged("D", 12), "Line 1-9/9");
        assert_eq!(arranged("D", 6), "Line …");
        assert_eq!(arranged("D", 0), "");
    }
}
