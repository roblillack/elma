//! Scrolling through text in a popup.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::page_rows;

/// How far a popup has been scrolled.
#[derive(Default)]
pub(crate) struct Scroll {
    offset: usize,
    /// How many lines there are, and how many fit, as of the last time it was
    /// drawn.
    lines: usize,
    height: usize,
}

impl Scroll {
    /// The first line that can be seen.
    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    /// Take note of the size it is drawn in, and stay within that.
    pub(crate) fn set_extent(&mut self, lines: usize, height: usize) {
        self.lines = lines;
        self.height = height;
        self.by(0);
    }

    /// Scroll by `delta` lines, no further than to either end.
    pub(crate) fn by(&mut self, delta: isize) {
        self.offset = self
            .offset
            .saturating_add_signed(delta)
            .min(self.lines.saturating_sub(self.height));
    }

    /// Whether `key` is one that scrolls, which it has done then.
    pub(crate) fn handle_key(&mut self, key: &KeyEvent) -> bool {
        let page = page_rows(self.height) as isize;
        self.by(match key.code {
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::Down | KeyCode::Char('j') => 1,
            KeyCode::Char(' ') if key.modifiers.contains(KeyModifiers::SHIFT) => -page,
            KeyCode::PageUp => -page,
            KeyCode::PageDown | KeyCode::Char(' ') => page,
            KeyCode::Home => isize::MIN,
            KeyCode::End => isize::MAX,
            _ => return false,
        });
        true
    }
}
