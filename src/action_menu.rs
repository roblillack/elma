//! The menu of everything that can be done with a message.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Something to do, and the key that does it from outside the menu as well.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActionItem {
    pub(crate) label: &'static str,
    key: KeyCode,
}

impl ActionItem {
    pub(crate) fn new(key: KeyCode, label: &'static str) -> Self {
        Self { label, key }
    }

    pub(crate) fn key(&self) -> KeyEvent {
        let modifiers = match self.key {
            KeyCode::Char(ch) if ch.is_uppercase() => KeyModifiers::SHIFT,
            _ => KeyModifiers::NONE,
        };
        KeyEvent::new(self.key, modifiers)
    }

    pub(crate) fn key_name(&self) -> String {
        self.key.to_string()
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
    pub(crate) fn chosen(&self, key: KeyCode) -> Option<&ActionItem> {
        // Enter opens a message, too, and that item is the first one.
        if key == KeyCode::Enter {
            return self.items.get(self.selected);
        }
        self.items.iter().find(|item| item.key == key)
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
        let label = |menu: &ActionMenu, key| menu.chosen(key).map(|item| item.label);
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
}
