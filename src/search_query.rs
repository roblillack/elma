//! What can be typed into the search field: words, `"quoted phrases"`, `from:`
//! for the sender and `list:` for the mailing list.
//!
//! Gmail and Fastmail call these two the same.

use crate::model::Message;
use lettre::message::Mailbox;
use std::ops::Range;

/// Something that a message has to have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Term<'a> {
    /// This, anywhere.
    Text { text: &'a str, is_quoted: bool },
    /// This in the name or address of the sender.
    From(&'a str),
    /// This in the `List-Id`, at the start or after a dot.
    List(&'a str),
}

const FROM: &str = "from:";
const LIST: &str = "list:";

/// A [`Term`] as it was typed.
struct Token<'a> {
    /// Where it is in the query.
    range: Range<usize>,
    operator: Option<&'static str>,
    /// Empty if it has yet to be typed.
    value: &'a str,
    is_quoted: bool,
}

/// Take `query` apart.  An operator without a value is left out, as it has yet
/// to be typed.
pub(crate) fn parse(query: &str) -> Vec<Term<'_>> {
    let tokens = tokens(query).into_iter();
    tokens
        .filter(|token| !token.value.is_empty())
        .map(|token| match token.operator {
            Some(FROM) => Term::From(token.value),
            Some(_) => Term::List(token.value),
            None => Term::Text {
                text: token.value,
                is_quoted: token.is_quoted,
            },
        })
        .collect()
}

fn tokens(query: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut rest = query.trim_start();
    while !rest.is_empty() {
        let start = query.len() - rest.len();
        let end = rest.find(|ch: char| ch.is_whitespace() || ch == '"');
        let (word, after) = rest.split_at(end.unwrap_or(rest.len()));
        let (operator, mut value) = split_operator(word);
        rest = after;
        // Quotes begin a term of their own, unless they are the value.
        let is_quoted = value.is_empty() && rest.starts_with('"');
        if is_quoted {
            let quoted = &rest[1..];
            (value, rest) = quoted.split_once('"').unwrap_or((quoted, ""));
            value = value.trim();
        }
        tokens.push(Token {
            range: start..query.len() - rest.len(),
            operator,
            value,
            is_quoted,
        });
        rest = rest.trim_start();
    }
    tokens
}

/// `query` with `term` added, which is from [`same_sender`] or [`same_list`].
/// It takes the place of any other with the same operator.
pub(crate) fn narrowed(query: &str, term: &str) -> String {
    let (operator, _) = split_operator(term);
    let mut narrowed = String::new();
    let mut end = 0;
    for token in tokens(query) {
        if token.operator.is_some() && token.operator == operator {
            narrowed.push_str(&query[end..token.range.start]);
            end = query.len() - query[token.range.end..].trim_start().len();
        }
    }
    narrowed.push_str(&query[end..]);
    let mut narrowed = narrowed.trim().to_string();
    // Or else the term would become a part of the phrase.
    if narrowed.matches('"').count() % 2 == 1 {
        narrowed.push('"');
    }
    if !narrowed.is_empty() {
        narrowed.push(' ');
    }
    narrowed + term
}

fn split_operator(word: &str) -> (Option<&'static str>, &str) {
    for operator in [FROM, LIST] {
        if let Some((start, value)) = word.split_at_checked(operator.len())
            && start.eq_ignore_ascii_case(operator)
        {
            return (Some(operator), value);
        }
    }
    (None, word)
}

impl Term<'_> {
    /// Whether `message` has this.  `text` is everything that can be searched
    /// for words, in lower case.
    pub(crate) fn matches(&self, message: &Message, text: &str) -> bool {
        match self {
            Self::Text { text: wanted, .. } => text.contains(&wanted.to_lowercase()),
            Self::From(wanted) => {
                let sender = message.sender.to_lowercase();
                let wanted = wanted.to_lowercase();
                if wanted.find('@').is_some_and(|at| at > 0) {
                    // ada@example.com is not hada@example.com.
                    contains_after(&sender, &wanted, |before| {
                        !before.is_alphanumeric() && !"._%+-".contains(before)
                    })
                } else {
                    sender.contains(&wanted)
                }
            }
            Self::List(wanted) => message.list_id.as_ref().is_some_and(|id| {
                // dev.example.org is not web-dev.example.org.
                contains_after(&id.to_lowercase(), &wanted.to_lowercase(), |before| {
                    before == '.'
                })
            }),
        }
    }
}

/// Whether `text` contains `wanted`, at the start or after a character that
/// `is_boundary` says yes to.
fn contains_after(text: &str, wanted: &str, is_boundary: impl Fn(char) -> bool) -> bool {
    text.match_indices(wanted)
        .any(|(start, _)| text[..start].chars().next_back().is_none_or(&is_boundary))
}

/// The query for everything from the sender of `message`.
pub(crate) fn same_sender(message: &Message) -> String {
    let address = message.sender.parse::<Mailbox>().ok();
    let address = address.map(|mailbox| mailbox.email.to_string());
    format!(
        "{FROM}{}",
        value(address.as_ref().unwrap_or(&message.sender))
    )
}

/// The query for everything that came through the same mailing list as
/// `message`, if it came through one.
pub(crate) fn same_list(message: &Message) -> Option<String> {
    let id = message.list_id.as_ref()?;
    Some(format!("{LIST}{}", value(id)))
}

fn value(text: &str) -> String {
    let text = text.replace('"', "");
    match text.contains(char::is_whitespace) {
        true => format!("\"{text}\""),
        false => text,
    }
}

/// The id in a `List-Id` header (RFC 2919), which can have a description in
/// front of it.
pub(crate) fn list_id(header: &str) -> Option<String> {
    let id = match header.rsplit_once('<') {
        Some((_, rest)) => rest.split('>').next().unwrap_or_default(),
        None => header,
    };
    let id = id.split_whitespace().collect::<Vec<_>>().join(" ");
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MessageStatus, ThreadIds};
    use time::OffsetDateTime;

    fn message(sender: &str, list_id: Option<&str>) -> Message {
        Message {
            id: 1,
            sent: OffsetDateTime::UNIX_EPOCH,
            sender: sender.to_string(),
            recipients: Vec::new(),
            subject: String::new(),
            size: 0,
            starred: false,
            important: false,
            answered: false,
            forwarded: false,
            draft: false,
            status: MessageStatus::Read,
            labels: Vec::new(),
            uid: 1,
            seq: 1,
            has_attachments: false,
            thread: ThreadIds::default(),
            list_id: list_id.map(str::to_string),
        }
    }

    fn text(text: &str, is_quoted: bool) -> Term<'_> {
        Term::Text { text, is_quoted }
    }

    #[test]
    fn a_query_is_words_phrases_and_operators() {
        assert_eq!(
            parse(" plan from:ada \"to do\" LIST:dev.example.org from:\"Ada L\" "),
            [
                text("plan", false),
                Term::From("ada"),
                text("to do", true),
                Term::List("dev.example.org"),
                Term::From("Ada L"),
            ]
        );
        // As far as it has been typed.
        assert_eq!(parse("from:"), []);
        assert_eq!(parse("from: list:\"\" \"\""), []);
        assert_eq!(parse("from:\"Ada"), [Term::From("Ada")]);
        // None of these is an operator.
        assert_eq!(
            parse("\"from:ada\" -from:ada fröm:ada a\"b c\""),
            [
                text("from:ada", true),
                text("-from:ada", false),
                text("fröm:ada", false),
                text("a", false),
                text("b c", true),
            ]
        );
    }

    #[test]
    fn a_term_is_added_to_what_was_typed() {
        for (query, expected) in [
            ("", "from:ada"),
            ("plan ", "plan from:ada"),
            ("from:", "from:ada"),
            ("from:bob", "from:ada"),
            ("a FROM:\"Bob B\" b from:bob list:x", "a b list:x from:ada"),
            // What only some servers understand stays as it is.
            (
                "subject:\"to do\" -from:bob",
                "subject:\"to do\" -from:bob from:ada",
            ),
            ("\"to do", "\"to do\" from:ada"),
            ("from:\"Bob", "from:ada"),
        ] {
            assert_eq!(narrowed(query, "from:ada"), expected, "{query}");
        }
    }

    #[test]
    fn an_address_is_not_part_of_another() {
        let is_from = |wanted, sender| Term::From(wanted).matches(&message(sender, None), "");
        assert!(is_from("ada@example.com", "Ada <Ada@Example.com>"));
        assert!(is_from("ada@example.com", "ada@example.com"));
        assert!(!is_from("ada@example.com", "Hada <hada@example.com>"));
        assert!(!is_from("ada@example.com", "not.ada@example.com"));
        assert!(is_from("@example.com", "Ada <ada@example.com>"));
        assert!(is_from("love", "Ada Lovelace <ada@example.com>"));
        assert!(!is_from("bob", "Ada <ada@example.com>"));
    }

    #[test]
    fn a_list_is_not_part_of_another() {
        let is_on = |wanted, id| Term::List(wanted).matches(&message("ada", id), "");
        assert!(is_on("dev.example.org", Some("Dev.Example.org")));
        assert!(!is_on("dev.example.org", Some("web-dev.example.org")));
        assert!(is_on("ada.github.com", Some("engine.ada.github.com")));
        assert!(!is_on("dev.example.org", None));
    }

    #[test]
    fn the_same_sender_or_list_is_found_again() {
        for (sender, query) in [
            ("Ada <ada@example.com>", "from:ada@example.com"),
            ("ada@example.com", "from:ada@example.com"),
            ("\"Doe, John\" <john@example.com>", "from:john@example.com"),
            ("Ada Lovelace", "from:\"Ada Lovelace\""),
        ] {
            let message = message(sender, Some("a list"));
            assert_eq!(same_sender(&message), query);
            assert!(parse(query)[0].matches(&message, ""), "{query}");
            let query = same_list(&message).unwrap();
            assert_eq!(query, "list:\"a list\"");
            assert!(parse(&query)[0].matches(&message, ""));
        }
        assert_eq!(same_list(&message("ada", None)), None);
    }

    #[test]
    fn the_description_of_a_list_is_not_its_id() {
        for header in [
            "The <b> developers <dev.example.org>",
            " <dev.example.org>\r\n",
            "dev.example.org",
        ] {
            assert_eq!(list_id(header).as_deref(), Some("dev.example.org"));
        }
        assert_eq!(list_id(" <> "), None);
        assert_eq!(list_id(""), None);
    }
}
