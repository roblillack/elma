//! The menu of everything that can be done with a message.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// What is too rare to have a key, and only to be found in the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuCommand {
    CopyAsMarkdown,
    LoadRemoteContent,
    SaveMessage,
    /// List nothing but messages from the same sender.
    ShowSender,
    /// The same for the mailing list.
    ShowList,
}

/// How an item is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// Like this key, which does it from outside the menu as well.
    Key(KeyEvent),
    Command(MenuCommand),
}

/// Something to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActionItem {
    pub(crate) label: &'static str,
    trigger: Trigger,
}

impl ActionItem {
    pub(crate) fn new(key: KeyCode, label: &'static str) -> Self {
        let modifiers = match key {
            KeyCode::Char(ch) if ch.is_uppercase() => KeyModifiers::SHIFT,
            _ => KeyModifiers::NONE,
        };
        Self {
            label,
            trigger: Trigger::Key(KeyEvent::new(key, modifiers)),
        }
    }

    /// What `Ctrl` and `letter` do.
    pub(crate) fn control(letter: char, label: &'static str) -> Self {
        let key = KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
        Self {
            label,
            trigger: Trigger::Key(key),
        }
    }

    pub(crate) fn without_key(command: MenuCommand, label: &'static str) -> Self {
        Self {
            label,
            trigger: Trigger::Command(command),
        }
    }

    pub(crate) fn trigger(&self) -> Trigger {
        self.trigger
    }

    fn key(&self) -> Option<KeyEvent> {
        match self.trigger {
            Trigger::Key(key) => Some(key),
            Trigger::Command(_) => None,
        }
    }

    /// Empty if there is no key.
    pub(crate) fn key_name(&self) -> String {
        match self.key() {
            Some(KeyEvent {
                code: KeyCode::Char(ch),
                modifiers: KeyModifiers::CONTROL,
                ..
            }) => format!("^{}", ch.to_ascii_uppercase()),
            // crossterm calls it "Return" on macOS, the rest of Elma does not.
            Some(KeyEvent {
                code: KeyCode::Enter,
                ..
            }) => "Enter".to_string(),
            Some(key) => key.code.to_string(),
            None => String::new(),
        }
    }
}

/// The menu while it is open.
#[derive(Debug)]
pub(crate) struct ActionMenu {
    items: Vec<ActionItem>,
    selected: usize,
}

impl ActionMenu {
    pub(crate) fn new(items: Vec<ActionItem>) -> Self {
        Self { items, selected: 0 }
    }

    pub(crate) fn items(&self) -> &[ActionItem] {
        &self.items
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn select(&mut self, index: usize) {
        self.selected = index.min(self.items.len().saturating_sub(1));
    }

    /// Go up or down, and on at the other end.
    pub(crate) fn move_by(&mut self, delta: isize) {
        let count = self.items.len() as isize;
        if count > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(count) as usize;
        }
    }

    /// The item that `key` stands for: the selected one for Enter, and for
    /// everything else the one with that key.
    pub(crate) fn chosen(&self, key: &KeyEvent) -> Option<&ActionItem> {
        // Enter opens a message, too, and that item is the first one.
        if key.code == KeyCode::Enter {
            return self.items.get(self.selected);
        }
        let is_control = |key: &KeyEvent| key.modifiers.contains(KeyModifiers::CONTROL);
        self.items.iter().find(|item| {
            item.key()
                .is_some_and(|own| own.code == key.code && is_control(&own) == is_control(key))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_item_is_chosen_by_its_key_or_by_going_there() {
        let mut menu = ActionMenu::new(vec![
            ActionItem::new(KeyCode::Enter, "Open"),
            ActionItem::new(KeyCode::Char('s'), "Star"),
            ActionItem::new(KeyCode::Char('S'), "Save"),
        ]);
        let label = |menu: &ActionMenu, key: KeyCode| {
            let item = menu.chosen(&KeyEvent::from(key));
            item.map(|item| item.label)
        };
        assert_eq!(label(&menu, KeyCode::Enter), Some("Open"));
        assert_eq!(label(&menu, KeyCode::Char('S')), Some("Save"));
        assert_eq!(label(&menu, KeyCode::Char('x')), None);
        menu.move_by(-1);
        assert_eq!(label(&menu, KeyCode::Enter), Some("Save"));
        menu.move_by(1);
        assert_eq!(menu.selected(), 0);
        menu.select(9);
        assert_eq!(menu.selected(), 2);
    }

    #[test]
    fn a_letter_with_control_is_an_item_of_its_own() {
        let menu = ActionMenu::new(vec![
            ActionItem::new(KeyCode::Char('d'), "Delete"),
            ActionItem::control('d', "Delete the thread"),
        ]);
        for item in menu.items() {
            assert_eq!(menu.chosen(&item.key().unwrap()), Some(item));
        }
        assert_eq!(menu.items()[1].key_name(), "^D");
    }
}
