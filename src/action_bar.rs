//! The bar of keys along the top, and the entry in it that was just used.

use crate::clock;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{
    ops::Range,
    time::{Duration, Instant},
};

/// How long an entry stays highlighted.
const FLASH_DURATION: Duration = Duration::from_millis(100);

/// An entry of an action bar, `+/=:Important`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry<'a> {
    /// What comes before the colon: `+/=`.
    pub(crate) keys: &'a str,
    /// Where the entry is in the text of the bar, in bytes.
    pub(crate) range: Range<usize>,
}

impl Entry<'_> {
    fn has_key(&self, name: &str) -> bool {
        self.keys == name || self.keys.split('/').any(|key| key == name)
    }
}

/// The entries in the text of an action bar: `q:Close s:Star`.
pub(crate) fn entries(text: &str) -> impl Iterator<Item = Entry<'_>> {
    let mut start = 0;
    text.split(' ').filter_map(move |word| {
        let range = start..start + word.len();
        start = range.end + 1;
        // The first character may be a colon that is a key.
        let (colon, _) = word.char_indices().skip(1).find(|(_, ch)| *ch == ':')?;
        Some(Entry {
            keys: &word[..colon],
            range,
        })
    })
}

/// The entry whose key was pressed, highlighted for a moment.
///
/// It comes with the bar it was in: what the key did may have changed or
/// removed the entry, and the one to highlight is the one that was used.
#[derive(Debug)]
pub(crate) struct Flash {
    bar: String,
    entry: Range<usize>,
    since: Instant,
}

impl Flash {
    /// Highlight what `key` stands for in `bar`, if it is in there.
    pub(crate) fn new(key: &KeyEvent, bar: String) -> Option<Self> {
        let entry = key_names(key)
            .iter()
            .find_map(|name| entries(&bar).find(|entry| entry.has_key(name)))?
            .range;
        Some(Self {
            bar,
            entry,
            since: Instant::now(),
        })
    }

    /// How much longer the entry stays highlighted, or `None` if that is over.
    pub(crate) fn remaining(&self) -> Option<Duration> {
        FLASH_DURATION
            .checked_sub(clock::elapsed(self.since))
            .filter(|remaining| !remaining.is_zero())
    }

    pub(crate) fn bar(&self) -> &str {
        &self.bar
    }

    /// The bar before the highlighted entry, the entry, and the bar after it.
    pub(crate) fn parts(&self) -> [&str; 3] {
        [
            &self.bar[..self.entry.start],
            &self.bar[self.entry.clone()],
            &self.bar[self.entry.end..],
        ]
    }
}

/// What the bar may call `key`, the best match first.
///
/// Scrolling is left out: its effect is plain to see, and the entry would stay
/// lit for as long as the key is held.
fn key_names(key: &KeyEvent) -> Vec<String> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return match key.code {
            KeyCode::Char(ch) if key.modifiers == KeyModifiers::CONTROL => {
                vec![format!("^{}", ch.to_ascii_uppercase())]
            }
            _ => Vec::new(),
        };
    }
    let name = match key.code {
        KeyCode::Char('#') | KeyCode::Delete | KeyCode::Backspace => "d",
        KeyCode::Enter | KeyCode::Right => "Enter",
        KeyCode::Esc | KeyCode::Left => "q",
        KeyCode::F(1) => "?",
        // Most keys do the same in upper case.
        KeyCode::Char(ch) if ch.is_ascii_uppercase() => {
            return vec![ch.to_string(), ch.to_ascii_lowercase().to_string()];
        }
        KeyCode::Char(ch) => return vec![ch.to_string()],
        _ => return Vec::new(),
    };
    vec![name.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: &str = "^Q:Quit ?:Help s:Star S:Save +/=:Important d:Delete \
                       Up/Down/Space:Scroll — j:Next /:Search";

    fn flashed(code: KeyCode, modifiers: KeyModifiers) -> Option<String> {
        Flash::new(&KeyEvent::new(code, modifiers), BAR.to_string())
            .map(|flash| flash.parts()[1].to_string())
    }

    #[test]
    fn a_key_highlights_its_entry() {
        for (code, entry) in [
            (KeyCode::Char('s'), "s:Star"),
            (KeyCode::Char('S'), "S:Save"),
            (KeyCode::Char('J'), "j:Next"),
            (KeyCode::Char('+'), "+/=:Important"),
            (KeyCode::Char('='), "+/=:Important"),
            (KeyCode::Char('/'), "/:Search"),
            (KeyCode::Delete, "d:Delete"),
            (KeyCode::F(1), "?:Help"),
        ] {
            assert_eq!(flashed(code, KeyModifiers::NONE).as_deref(), Some(entry));
        }
        assert_eq!(
            flashed(KeyCode::Char('q'), KeyModifiers::CONTROL).as_deref(),
            Some("^Q:Quit")
        );
    }

    #[test]
    fn a_key_that_is_not_in_the_bar_highlights_nothing() {
        for (code, modifiers) in [
            (KeyCode::Char('x'), KeyModifiers::NONE),
            (KeyCode::Char('q'), KeyModifiers::NONE),
            (KeyCode::Char('s'), KeyModifiers::CONTROL),
            (KeyCode::Char('s'), KeyModifiers::ALT),
            (KeyCode::Down, KeyModifiers::NONE),
            (KeyCode::Char(' '), KeyModifiers::NONE),
        ] {
            assert_eq!(flashed(code, modifiers), None, "{code:?}");
        }
    }

    #[test]
    fn the_parts_make_up_the_bar() {
        let key = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        let flash = Flash::new(&key, BAR.to_string()).expect("j is in the bar");
        assert_eq!(flash.parts().concat(), BAR);
    }
}
