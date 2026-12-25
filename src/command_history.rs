//! The commands messages were piped to, to run them again.

use crate::{paths, private_file};
use anyhow::{Context, Result};
use std::{fs, io::ErrorKind, path::PathBuf};

/// How many commands are remembered, the most recent ones.
const MAX_REMEMBERED: usize = 500;

/// The commands of this session and, if there is a file for them, of the ones
/// before.
#[derive(Default)]
pub(crate) struct CommandHistory {
    /// One command per line, the most recent one last.
    path: Option<PathBuf>,
    commands: Vec<String>,
}

impl CommandHistory {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            commands: Vec::new(),
        }
    }

    /// `commands` among the state, or nowhere without a home directory.
    pub(crate) fn at_default_path() -> Self {
        paths::state_file("commands").map_or_else(Self::default, Self::new)
    }

    /// Go through the commands, starting behind the most recent one.
    pub(crate) fn recall(&mut self) -> Recall {
        // What cannot be read is reported once there is something to write.
        let _ = self.refresh();
        Recall {
            position: self.commands.len(),
            commands: self.commands.clone(),
            typed: String::new(),
        }
    }

    /// Remember a command, unless it begins with a space: as in a shell, that
    /// keeps it a secret.
    pub(crate) fn remember(&mut self, command: &str) -> Result<()> {
        if command.starts_with(' ') || command.trim().is_empty() {
            return Ok(());
        }
        let is_read = self.refresh();
        let command = command.trim_end();
        self.commands.retain(|other| other != command);
        self.commands.push(command.to_string());
        let excess = self.commands.len().saturating_sub(MAX_REMEMBERED);
        self.commands.drain(..excess);

        // Nothing is written over a file that could not be read.
        is_read?;
        match &self.path {
            Some(path) => private_file::replace(path, &(self.commands.join("\n") + "\n")),
            None => Ok(()),
        }
    }

    /// Get what is in the file, where another Elma may have added something.
    fn refresh(&mut self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        match fs::read_to_string(path) {
            Ok(text) => {
                let commands = text.lines().filter(|line| !line.trim().is_empty());
                self.commands = commands.map(str::to_string).collect();
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("unable to read {}", path.display())),
        }
    }
}

/// Where in the history the user is while a command is being typed in.
#[derive(Default)]
pub(crate) struct Recall {
    commands: Vec<String>,
    /// Behind the last command is what the user has typed.
    position: usize,
    typed: String,
}

impl Recall {
    /// The command before the one shown, which is `current`.
    pub(crate) fn older(&mut self, current: &str) -> Option<&str> {
        let position = self.position.checked_sub(1)?;
        if self.position == self.commands.len() {
            self.typed = current.to_string();
        }
        self.position = position;
        self.commands.get(position).map(String::as_str)
    }

    /// The command after the one shown or, at last, what was typed.
    pub(crate) fn newer(&mut self) -> Option<&str> {
        if self.position >= self.commands.len() {
            return None;
        }
        self.position += 1;
        let command = self.commands.get(self.position);
        Some(command.unwrap_or(&self.typed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(history: &mut CommandHistory) -> Vec<String> {
        history.recall().commands
    }

    #[test]
    fn commands_are_gone_through_and_back_to_what_was_typed() {
        let mut history = CommandHistory::default();
        assert_eq!(history.recall().older("x"), None);
        for command in ["one", "two"] {
            history.remember(command).unwrap();
        }
        let mut recall = history.recall();
        assert_eq!(recall.newer(), None);
        assert_eq!(recall.older("typed"), Some("two"));
        assert_eq!(recall.older("two, edited"), Some("one"));
        assert_eq!(recall.older("one"), None);
        assert_eq!(recall.newer(), Some("two"));
        assert_eq!(recall.newer(), Some("typed"));
        assert_eq!(recall.newer(), None);
    }

    #[test]
    fn a_command_is_there_once_and_secrets_are_not() {
        let mut history = CommandHistory::default();
        for command in ["one", "two", "one ", " secret", "  "] {
            history.remember(command).unwrap();
        }
        assert_eq!(commands(&mut history), ["two", "one"]);
    }

    #[test]
    fn commands_are_shared_through_the_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("elma").join("commands");
        let mut here = CommandHistory::new(&path);
        let mut there = CommandHistory::new(&path);
        here.remember("one").unwrap();
        there.remember("two").unwrap();
        assert_eq!(commands(&mut here), ["one", "two"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn the_oldest_are_forgotten() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("commands");
        let lines: Vec<_> = (0..MAX_REMEMBERED).map(|n| n.to_string()).collect();
        fs::write(&path, lines.join("\n")).unwrap();
        let mut history = CommandHistory::new(&path);
        history.remember("new").unwrap();
        let commands = commands(&mut history);
        assert_eq!(commands.len(), MAX_REMEMBERED);
        assert_eq!(commands[0], "1");
        assert_eq!(commands.last().unwrap(), "new");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("commands");
        fs::write(&path, b"\xff\n").unwrap();
        let mut history = CommandHistory::new(&path);
        assert!(history.remember("one").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"\xff\n");
        // It is still there for this session.
        assert_eq!(commands(&mut history), ["one"]);
    }
}
