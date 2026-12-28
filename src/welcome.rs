//! What there is to see before an account is configured: where to put one, and
//! the demo mailbox to try instead.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// The least that makes an account.
pub(crate) const EXAMPLE: &str = r#"[[accounts]]
name = "Private"
backend = "gmail"
email = "user@gmail.com"
password = "app-specific-password""#;

const DOCUMENTATION: &str = concat!(
    env!("CARGO_PKG_REPOSITORY"),
    "/blob/master/docs/configuration.md"
);

/// The keys of the welcome screen.
pub(crate) const HINTS: [(&str, &str); 2] = [("d", "Try the demo"), ("q", "Quit")];

/// What the user wants to do without an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Demo,
    Quit,
}

impl Choice {
    /// What `key` stands for, if anything.
    pub(crate) fn from_key(key: &KeyEvent) -> Option<Self> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        match key.code {
            KeyCode::Char('q' | 'c') if key.modifiers == KeyModifiers::CONTROL => Some(Self::Quit),
            _ if !(key.modifiers - KeyModifiers::SHIFT).is_empty() => None,
            KeyCode::Char('d' | 'D') => Some(Self::Demo),
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => Some(Self::Quit),
            _ => None,
        }
    }
}

/// A part of what the welcome screen says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    Text(String),
    /// Something to be copied as it is.
    Literal(String),
}

/// How to configure an account in the file at `config_path`.
pub(crate) fn instructions(config_path: &str) -> Vec<Section> {
    vec![
        Section::Text("No account is configured yet. To read your mail, add one to".to_string()),
        Section::Literal(config_path.to_string()),
        Section::Text("For example:".to_string()),
        Section::Literal(EXAMPLE.to_string()),
        Section::Text(
            "Then start Elma again. Everything else that can go in there is at".to_string(),
        ),
        Section::Literal(DOCUMENTATION.to_string()),
    ]
}

/// The instructions for the shell, where they stay when Elma has quit.
pub(crate) fn plain_text(config_path: &str) -> String {
    let sections: Vec<_> = instructions(config_path)
        .into_iter()
        .map(|section| match section {
            Section::Text(text) => text,
            Section::Literal(text) => text
                .lines()
                .map(|line| format!("    {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        })
        .collect();
    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_makes_the_choice() {
        let choice = |code, modifiers| Choice::from_key(&KeyEvent::new(code, modifiers));
        let (none, control) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        assert_eq!(choice(KeyCode::Char('d'), none), Some(Choice::Demo));
        assert_eq!(choice(KeyCode::Char('q'), none), Some(Choice::Quit));
        assert_eq!(choice(KeyCode::Esc, none), Some(Choice::Quit));
        assert_eq!(choice(KeyCode::Char('q'), control), Some(Choice::Quit));
        assert_eq!(choice(KeyCode::Char('d'), control), None);
        assert_eq!(choice(KeyCode::Enter, none), None);
    }

    #[test]
    fn the_shell_gets_the_same_instructions() {
        let text = plain_text("/home/ada/.config/elma/config.toml");
        assert!(
            text.contains("\n\n    /home/ada/.config/elma/config.toml\n\n"),
            "{text}"
        );
        assert!(text.contains("\n    backend = \"gmail\"\n"), "{text}");
    }
}
