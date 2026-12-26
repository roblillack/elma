//! The mouse: what is where on the screen, and how to be told of clicks.

use crate::action_bar;
use crate::app::{ComposeButton, ComposeField, SecurityToggle};
use crate::model::MessageId;
#[cfg(windows)]
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::{
    Command,
    event::{KeyCode, KeyEvent, KeyModifiers},
};
use ratatui::layout::{Position, Rect};
use std::{cell::RefCell, fmt, rc::Rc};
use unicode_width::UnicodeWidthStr;

/// How far one step of the wheel goes.
pub(crate) const WHEEL_STEP: isize = 3;

/// Something on the screen that a click means something to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Click {
    /// The name of a key, or what it is for.
    Key(KeyEvent),
    /// A row of the message list.
    Message(usize),
    /// A message in the map of the thread.
    InThread(MessageId),
    /// The text of the open message.
    MessageText,
    /// An entry of the action menu.
    Action(usize),
    /// A row of the folder picker.
    Folder(usize),
    /// A row of the links in a message.
    Link(usize),
    /// The folder to save attachments to.
    SaveFolder,
    /// A row of the attachments to save.
    SaveAttachment(usize),
    /// A field of the compose view, whose text begins in column `left` with
    /// the character at `first`.
    Field {
        field: ComposeField,
        left: u16,
        first: usize,
    },
    Suggestion(usize),
    Security(SecurityToggle),
    /// An attachment of the message being written.
    Attachment(usize),
    ComposeText,
    Button(ComposeButton),
    /// An answer to the question on screen, given with this key.
    Answer(KeyCode),
    /// Next to a popup that a click there closes.
    Dismiss,
    /// Under a popup, or a part of one that does nothing.
    Nothing,
}

/// Where everything was in the last frame.
#[derive(Clone, Default)]
pub(crate) struct Clicks(Rc<RefCell<Vec<(Rect, Click)>>>);

impl Clicks {
    pub(crate) fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    /// `area` is for `click` from here on, whatever is below it.
    pub(crate) fn add(&self, area: Rect, click: Click) {
        self.0.borrow_mut().push((area, click));
    }

    /// Add the key `name` stands for in `area`, if it is one to press.
    pub(crate) fn add_key(&self, area: Rect, name: &str) {
        if let Some(key) = key_named(name) {
            self.add(area, Click::Key(key));
        }
    }

    /// Add what a popup in `area` lists along its bottom edge.
    pub(crate) fn add_hints(&self, area: Rect, hints: &[(&str, &str)]) {
        let mut left = area.x + 1;
        for (key, action) in hints {
            let width = (key.width() + 1 + action.width()) as u16;
            if left + width >= area.right() {
                break;
            }
            self.add_key(Rect::new(left, area.bottom() - 1, width, 1), key);
            left += width + 2;
        }
    }

    /// Add the keys in the text of an action bar: `q:Close s:Star`.
    pub(crate) fn add_action_bar(&self, area: Rect, text: &str) {
        for entry in action_bar::entries(text) {
            let left = area
                .x
                .saturating_add(text[..entry.range.start].width() as u16);
            let width = text[entry.range].width() as u16;
            let entry_area = Rect::new(left, area.y, width, 1).intersection(area);
            self.add_key(entry_area, entry.keys);
        }
    }

    /// What is on top at `position`.
    pub(crate) fn at(&self, position: Position) -> Option<Click> {
        let clicks = self.0.borrow();
        let found = clicks
            .iter()
            .rev()
            .find(|(area, _)| area.contains(position));
        found.map(|(_, click)| *click)
    }
}

/// The key that the interface calls `name`: the first of them, if there are
/// several.  There is nothing to be gained from clicking on one that moves the
/// selection.
fn key_named(name: &str) -> Option<KeyEvent> {
    let plain = |code| Some(KeyEvent::new(code, KeyModifiers::NONE));
    let mut chars = name.chars();
    match (chars.next()?, chars.next(), chars.next()) {
        ('^', Some(ch), None) => {
            let ch = ch.to_ascii_lowercase();
            return Some(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
        }
        (ch, None, None) if ch.is_uppercase() => {
            return Some(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT));
        }
        (ch, None, None) | (ch, Some('/'), Some(_)) => return plain(KeyCode::Char(ch)),
        _ => {}
    }
    match name {
        "Enter" => plain(KeyCode::Enter),
        "Esc" => plain(KeyCode::Esc),
        "Tab" => plain(KeyCode::Tab),
        "Shift+Tab" => plain(KeyCode::BackTab),
        "F1" => plain(KeyCode::F(1)),
        _ => None,
    }
}

/// Ask the terminal to report buttons and the wheel.
///
/// crossterm's own command also asks for every movement in between, and each
/// of those would have the screen drawn again for nothing.
pub(crate) struct CaptureMouse;

impl Command for CaptureMouse {
    fn write_ansi(&self, out: &mut impl fmt::Write) -> fmt::Result {
        out.write_str("\x1b[?1000h\x1b[?1006h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        EnableMouseCapture.execute_winapi()
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

/// Take back [`CaptureMouse`].
pub(crate) struct ReleaseMouse;

impl Command for ReleaseMouse {
    fn write_ansi(&self, out: &mut impl fmt::Write) -> fmt::Result {
        out.write_str("\x1b[?1006l\x1b[?1000l")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        DisableMouseCapture.execute_winapi()
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_on_top_gets_the_click() {
        let clicks = Clicks::default();
        clicks.add(Rect::new(0, 0, 10, 10), Click::Message(1));
        clicks.add(Rect::new(2, 2, 3, 3), Click::Nothing);
        assert_eq!(clicks.at(Position::new(0, 0)), Some(Click::Message(1)));
        assert_eq!(clicks.at(Position::new(4, 4)), Some(Click::Nothing));
        assert_eq!(clicks.at(Position::new(10, 0)), None);
        clicks.clear();
        assert_eq!(clicks.at(Position::new(0, 0)), None);
    }

    #[test]
    fn the_action_bar_can_be_clicked() {
        let clicks = Clicks::default();
        let text = "^Q:Quit S:Save +/=:Important Up/Down:Scroll /:Search";
        clicks.add_action_bar(Rect::new(0, 0, 50, 1), text);
        let key = |column: usize| match clicks.at(Position::new(column as u16, 0)) {
            Some(Click::Key(key)) => Some((key.code, key.modifiers)),
            _ => None,
        };
        let at = |word: &str| key(text.find(word).expect(word));
        assert_eq!(key(0), Some((KeyCode::Char('q'), KeyModifiers::CONTROL)));
        assert_eq!(at("Quit"), key(0));
        assert_eq!(at(" S:"), None);
        assert_eq!(at("Save"), Some((KeyCode::Char('S'), KeyModifiers::SHIFT)));
        assert_eq!(
            at("Important"),
            Some((KeyCode::Char('+'), KeyModifiers::NONE))
        );
        assert_eq!(at("Up/Down"), None);
        assert_eq!(
            at("/:Search"),
            Some((KeyCode::Char('/'), KeyModifiers::NONE))
        );
        // Cut off by the edge of the screen.
        assert_eq!(key(51), None);
    }
}
