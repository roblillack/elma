//! Telling mail that was sent by a machine from mail a person has written.

/// The headers [`is_automated`] looks at, for backends that have to ask for
/// them by name.
pub(crate) const HEADERS: [&str; 4] = [
    "List-Id",
    "List-Unsubscribe",
    "Auto-Submitted",
    "Precedence",
];

/// Parts of an address nobody reads the mail of, without punctuation.
const UNREAD: [&str; 4] = ["noreply", "donotreply", "mailerdaemon", "bounce"];

/// Words an address is made of when it belongs to a service.  They have to
/// stand on their own, so that `newsom@` is still a person.
const SERVICES: [&str; 16] = [
    "alert",
    "alerts",
    "automated",
    "help",
    "info",
    "mailer",
    "news",
    "newsletter",
    "newsletters",
    "notification",
    "notifications",
    "notifier",
    "notify",
    "postmaster",
    "support",
    "unattended",
];

/// Whether nobody reads what is sent to `address`.
pub(crate) fn is_noreply(address: &str) -> bool {
    let local: String = local_part(address)
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect();
    UNREAD.iter().any(|word| local.contains(word))
}

/// Whether a message was sent by a machine, going by its sender, as an address
/// or as `Name <address>`, and those of its headers that are known.
pub(crate) fn is_automated<'a>(
    sender: &str,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> bool {
    let address = match sender.trim().strip_suffix('>') {
        Some(rest) => rest.rsplit_once('<').map_or(rest, |(_, address)| address),
        None => sender,
    };
    is_noreply(address)
        || local_part(address)
            .split(|ch: char| !ch.is_alphanumeric())
            .any(|word| SERVICES.contains(&word))
        || headers
            .into_iter()
            .any(|(name, value)| says_automated(name, value))
}

fn local_part(address: &str) -> String {
    address
        .rsplit_once('@')
        .map_or(address, |(local, _)| local)
        .to_lowercase()
}

fn says_automated(name: &str, value: &str) -> bool {
    // `Auto-Submitted` can have parameters.
    let value = value.split(';').next().unwrap_or_default().trim();
    if value.is_empty() {
        return false;
    }
    match name.to_ascii_lowercase().as_str() {
        "list-id" | "list-unsubscribe" => true,
        // RFC 3834: anything but "no" was not sent by hand.
        "auto-submitted" => !value.eq_ignore_ascii_case("no"),
        "precedence" => ["bulk", "list", "junk", "auto_reply"]
            .iter()
            .any(|known| value.eq_ignore_ascii_case(known)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senders_nobody_answers_are_automated() {
        for sender in [
            "noreply@example.com",
            "Shop <no-reply@example.com>",
            "Do.Not_Reply@example.com",
            "no-reply+abc123@example.com",
            "Mail Delivery System <MAILER-DAEMON@example.com>",
            "GitHub <notifications@github.com>",
            "weekly-newsletter@example.com",
            "help@example.com",
            "Example Support <support+4711@example.com>",
            "info@example.com",
        ] {
            assert!(is_automated(sender, []), "{sender}");
        }
    }

    #[test]
    fn people_are_not_automated() {
        for sender in [
            "Ada Lovelace <ada@example.com>",
            "newsom@example.com",
            "ada@support.example.com",
            "\"noreply\" <ada@example.com>",
            "ada@noreply.example.com",
            "Unknown sender",
        ] {
            assert!(!is_automated(sender, []), "{sender}");
        }
    }

    #[test]
    fn headers_give_automation_away() {
        let with = |name, value| is_automated("ada@example.com", [(name, value)]);

        assert!(with("List-Id", "<dev.example.com>"));
        assert!(with("list-unsubscribe", "<https://example.com/leave>"));
        assert!(with("Auto-Submitted", " auto-generated; reason=x"));
        assert!(with("Precedence", "Bulk"));

        assert!(!with("Auto-Submitted", "no"));
        assert!(!with("Precedence", "first-class"));
        assert!(!with("List-Id", " "));
        assert!(!with("Subject", "bulk"));
    }
}
