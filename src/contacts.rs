//! The people to suggest as recipients: those the user has written to, which
//! are remembered in a file, and those in the messages that are loaded.

use crate::backend::compose_address;
use anyhow::{Context, Result};
use lettre::Address;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

/// How many people written to are remembered, the most recent ones.
const MAX_REMEMBERED: usize = 2000;
/// How many people are suggested at once.
const MAX_SUGGESTIONS: usize = 5;

/// Someone to write to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Contact {
    /// As it goes into a recipient field: `Name <address>`.
    pub(crate) recipient: String,
    /// The address alone, in small letters.
    address: String,
}

impl Contact {
    /// `None` for anything that is not an address to write to.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (name, address) = match text
            .strip_suffix('>')
            .and_then(|rest| rest.rsplit_once('<'))
        {
            Some((name, address)) => (name.trim(), address.trim()),
            None => ("", text),
        };
        address.parse::<Address>().ok()?;
        let name = match name
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        {
            Some(quoted) => quoted.replace("\\\"", "\"").replace("\\\\", "\\"),
            None => name.to_string(),
        };
        // Some mailers put the address in both places.
        let name = Some(name.as_str()).filter(|name| !name.eq_ignore_ascii_case(address));
        Some(Self {
            recipient: compose_address(name, address),
            address: address.to_lowercase(),
        })
    }

    fn has_name(&self) -> bool {
        self.recipient.ends_with('>')
    }

    /// Whether nobody reads what is sent there.
    fn is_automatic(&self) -> bool {
        let local: String = self
            .address
            .split('@')
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|ch| ch.is_alphanumeric())
            .collect();
        ["noreply", "donotreply", "mailerdaemon", "bounce"]
            .iter()
            .any(|word| local.contains(word))
    }

    /// Whether every one of the words begins a part of the name or address.
    fn matches(&self, words: &[String]) -> bool {
        let text = self.recipient.to_lowercase();
        words.iter().all(|word| {
            self.address.starts_with(word.as_str())
                || text
                    .match_indices(word.as_str())
                    .any(|(at, _)| !text[..at].ends_with(char::is_alphanumeric))
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Remembered {
    recipient: String,
    /// How many messages went to them.
    count: u32,
}

#[derive(Default, Deserialize, Serialize)]
struct BookFile {
    /// Whoever was written to last comes last.
    #[serde(default)]
    recipients: Vec<Remembered>,
}

/// The people the user has written to.
#[derive(Default)]
pub(crate) struct AddressBook {
    /// Where they are kept, or `None` to forget them on exit.
    path: Option<PathBuf>,
}

impl AddressBook {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
        }
    }

    /// `~/.elma/recipients.toml`, or nowhere without a home directory.
    pub(crate) fn at_default_path() -> Self {
        std::env::home_dir().map_or_else(Self::default, |home| {
            Self::new(home.join(".elma").join("recipients.toml"))
        })
    }

    /// Remember a message to `recipients`.
    pub(crate) fn remember<'a>(&self, recipients: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        // Read again, for another Elma may have written it since.
        let mut file = read(path)?;
        for contact in recipients.into_iter().filter_map(Contact::parse) {
            let known = file.recipients.iter().position(|entry| {
                Contact::parse(&entry.recipient)
                    .is_some_and(|known| known.address == contact.address)
            });
            let known = known.map(|index| file.recipients.remove(index));
            let count = known.as_ref().map_or(0, |entry| entry.count);
            file.recipients.push(Remembered {
                // An address typed in on its own does not undo a name.
                recipient: match known {
                    Some(known) if !contact.has_name() => known.recipient,
                    _ => contact.recipient,
                },
                count: count.saturating_add(1),
            });
        }
        let excess = file.recipients.len().saturating_sub(MAX_REMEMBERED);
        file.recipients.drain(..excess);
        write(path, &file)
    }

    /// Everyone to suggest, the likeliest first: those written to, by how
    /// often, then those in `loaded`, the senders and recipients of messages.
    pub(crate) fn contacts<'a>(&self, loaded: impl IntoIterator<Item = &'a str>) -> Vec<Contact> {
        // A file that cannot be read costs suggestions, and nothing else.
        let mut remembered = self
            .path
            .as_deref()
            .and_then(|path| read(path).ok())
            .unwrap_or_default()
            .recipients;
        remembered.reverse();
        remembered.sort_by_key(|entry| std::cmp::Reverse(entry.count));

        let mut contacts: Vec<Contact> = Vec::new();
        let mut known: HashMap<String, usize> = HashMap::new();
        for contact in remembered
            .iter()
            .filter_map(|entry| Contact::parse(&entry.recipient))
        {
            if !known.contains_key(&contact.address) {
                known.insert(contact.address.clone(), contacts.len());
                contacts.push(contact);
            }
        }

        let written_to = contacts.len();
        let mut seen: Vec<u32> = vec![0; written_to];
        for contact in loaded.into_iter().filter_map(Contact::parse) {
            match known.get(&contact.address) {
                Some(&index) => {
                    seen[index] += 1;
                    if !contacts[index].has_name() {
                        contacts[index] = contact;
                    }
                }
                None if contact.is_automatic() => {}
                None => {
                    known.insert(contact.address.clone(), contacts.len());
                    contacts.push(contact);
                    seen.push(1);
                }
            }
        }
        let mut others: Vec<_> = contacts
            .split_off(written_to)
            .into_iter()
            .zip(seen.split_off(written_to))
            .collect();
        others.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        contacts.extend(others.into_iter().map(|(contact, _)| contact));
        contacts
    }
}

/// Those of `contacts` that `typed` may be the beginning of, leaving out the
/// ones that are in `present` already.
pub(crate) fn suggest(contacts: &[Contact], typed: &str, present: &[String]) -> Vec<String> {
    let words: Vec<String> = typed
        .trim_start_matches('"')
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    if words.is_empty() {
        return Vec::new();
    }
    let present: Vec<_> = present
        .iter()
        .filter_map(|recipient| Contact::parse(recipient))
        .collect();
    contacts
        .iter()
        .filter(|contact| contact.matches(&words))
        .filter(|contact| !present.iter().any(|other| other.address == contact.address))
        .take(MAX_SUGGESTIONS)
        .map(|contact| contact.recipient.clone())
        .collect()
}

fn read(path: &Path) -> Result<BookFile> {
    match fs::read_to_string(path) {
        Ok(text) => {
            toml::from_str(&text).with_context(|| format!("unable to parse {}", path.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BookFile::default()),
        Err(err) => Err(err).with_context(|| format!("unable to read {}", path.display())),
    }
}

/// Replace the file, which nobody but the user can read, in one go.
fn write(path: &Path, file: &BookFile) -> Result<()> {
    let text = toml::to_string(file).context("unable to write the recipients down")?;
    let folder = path.parent().context("no folder to write to")?;
    if !folder.is_dir() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(folder)
            .with_context(|| format!("unable to create {}", folder.display()))?;
    }
    // Private from the start: that is how tempfile creates one.
    let mut temporary = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("unable to write to {}", folder.display()))?;
    temporary.write_all(text.as_bytes())?;
    temporary
        .persist(path)
        .with_context(|| format!("unable to write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contacts(list: &[&str]) -> Vec<Contact> {
        list.iter()
            .map(|text| Contact::parse(text).expect(text))
            .collect()
    }

    fn book() -> (tempfile::TempDir, AddressBook) {
        let folder = tempfile::tempdir().expect("a folder");
        let book = AddressBook::new(folder.path().join("elma").join("recipients.toml"));
        (folder, book)
    }

    fn names(contacts: &[Contact]) -> Vec<&str> {
        contacts
            .iter()
            .map(|contact| contact.recipient.as_str())
            .collect()
    }

    #[test]
    fn only_addresses_are_contacts() {
        for (text, recipient) in [
            ("ada@example.com", Some("ada@example.com")),
            ("Ada <ada@example.com>", Some("Ada <ada@example.com>")),
            (
                "Lovelace, Ada <ada@example.com>",
                Some("\"Lovelace, Ada\" <ada@example.com>"),
            ),
            (
                "\"Lovelace, \\\"Ada\\\"\" <ada@example.com>",
                Some("\"Lovelace, \\\"Ada\\\"\" <ada@example.com>"),
            ),
            ("ada@example.com <ada@example.com>", Some("ada@example.com")),
            ("Ada", None),
            ("Unknown sender", None),
            ("Ada <>", None),
            ("", None),
        ] {
            let contact = Contact::parse(text).map(|contact| contact.recipient);
            assert_eq!(contact.as_deref(), recipient, "{text}");
        }
    }

    #[test]
    fn people_are_found_by_the_beginning_of_any_part() {
        let people = contacts(&[
            "Ada Lovelace <countess@example.com>",
            "\"Müller, Jörg\" <jm@example.org>",
            "grace.hopper@navy.example",
        ]);
        for (typed, found) in [
            ("ad", vec!["Ada Lovelace <countess@example.com>"]),
            ("LOVE", vec!["Ada Lovelace <countess@example.com>"]),
            ("love ada", vec!["Ada Lovelace <countess@example.com>"]),
            ("countess@ex", vec!["Ada Lovelace <countess@example.com>"]),
            ("\"mül", vec!["\"Müller, Jörg\" <jm@example.org>"]),
            ("hopper", vec!["grace.hopper@navy.example"]),
            ("navy", vec!["grace.hopper@navy.example"]),
            ("ovelace", vec![]),
            ("ada hopper", vec![]),
            ("", vec![]),
            ("  ", vec![]),
        ] {
            assert_eq!(suggest(&people, typed, &[]), found, "{typed}");
        }
    }

    #[test]
    fn nobody_is_suggested_twice() {
        let people = contacts(&["Ada <ada@example.com>", "adam@example.com"]);
        assert_eq!(
            suggest(&people, "ada", &["ADA@example.com".to_string()]),
            ["adam@example.com"]
        );
    }

    #[test]
    fn those_written_to_come_first_and_are_remembered() {
        let (_folder, book) = book();
        assert!(book.contacts([]).is_empty());
        for recipients in [
            vec!["Bob <bob@example.com>", "carol@example.com"],
            vec!["bob@example.com", "not an address"],
            vec!["dan@example.com"],
        ] {
            book.remember(recipients).expect("written");
        }
        let loaded = [
            "Eve <eve@example.com>",
            "Fay <fay@example.com>",
            "Fay <fay@example.com>",
            "Carol <carol@example.com>",
            "News <no-reply@example.com>",
        ];
        assert_eq!(
            names(&book.contacts(loaded)),
            [
                "Bob <bob@example.com>",
                "dan@example.com",
                "Carol <carol@example.com>",
                "Fay <fay@example.com>",
                "Eve <eve@example.com>",
            ]
        );
    }

    #[test]
    fn the_oldest_are_forgotten() {
        let (_folder, book) = book();
        let everyone: Vec<String> = (0..MAX_REMEMBERED + 1)
            .map(|index| format!("p{index}@example.com"))
            .collect();
        book.remember(everyone.iter().map(String::as_str))
            .expect("written");
        let contacts = book.contacts([]);
        assert_eq!(contacts.len(), MAX_REMEMBERED);
        assert!(!names(&contacts).contains(&"p0@example.com"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_nobody_elses_business() {
        use std::os::unix::fs::PermissionsExt;
        let (folder, book) = book();
        book.remember(["bob@example.com"]).expect("written");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        let path = folder.path().join("elma");
        assert_eq!(mode(&path), 0o700);
        assert_eq!(mode(&path.join("recipients.toml")), 0o600);
    }

    #[test]
    fn a_broken_file_is_left_alone() {
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("recipients.toml");
        fs::write(&path, "recipients = 7").expect("written");
        let book = AddressBook::new(&path);
        assert!(book.contacts([]).is_empty());
        assert!(book.remember(["bob@example.com"]).is_err());
        assert_eq!(fs::read_to_string(&path).expect("read"), "recipients = 7");
    }
}
