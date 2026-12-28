//! The help screen: every key of a view, with what it does.

use crate::scroll::Scroll;

/// Which keys a [`HelpScreen`] is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HelpTopic {
    MessageList,
    MessageView,
    Compose,
}

/// The keys that go together, under a heading.
pub(crate) struct HelpSection {
    pub(crate) heading: &'static str,
    /// The keys, and what they do.
    pub(crate) keys: &'static [(&'static str, &'static str)],
}

impl HelpTopic {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::MessageList => "Keys in the message list",
            Self::MessageView => "Keys in a message",
            Self::Compose => "Keys while composing",
        }
    }

    pub(crate) fn sections(self) -> &'static [HelpSection] {
        match self {
            Self::MessageList => MESSAGE_LIST,
            Self::MessageView => MESSAGE_VIEW,
            Self::Compose => COMPOSE,
        }
    }
}

const MESSAGE_LIST: &[HelpSection] = &[
    HelpSection {
        heading: "Moving around",
        keys: &[
            ("Up/Down, k/j", "Select the previous or next message"),
            ("Page Up/Page Down", "Move by a page"),
            ("Home/End", "Go to the first or last message"),
            ("Enter", "Open the message, or edit the draft"),
            ("Right", "Open the message"),
            ("/", "Search the list"),
            (
                "/ Ctrl+F",
                "Search for messages from the sender of the selected one",
            ),
            ("/ Ctrl+L", "Search for messages from its mailing list"),
            (
                "Tab",
                "Have the server search the folder, or all of them, or just filter",
            ),
            ("Esc", "End the search"),
        ],
    },
    HelpSection {
        heading: "Threads",
        keys: &[
            ("Ctrl+N/Ctrl+P", "Go to the next or previous thread"),
            ("Ctrl+Y/Ctrl+D", "Archive or delete the thread"),
            ("Ctrl+U", "Take that back, or mark it as read or unread"),
            ("; / :", "Unfold or fold the thread"),
            ("t", "Show threads, or messages as they arrived"),
        ],
    },
    HelpSection {
        heading: "Scheduled until you commit",
        keys: &[
            ("y", "Archive, or move back out of Archive"),
            ("d, #, Del, Backspace", "Delete, or move back out of Trash"),
            ("!", "Move to Spam, or back out of it"),
            ("m", "Move to a folder picked by name"),
            ("u", "Take back what is scheduled"),
            ("$", "Commit everything that is scheduled"),
        ],
    },
    HelpSection {
        heading: "Applied right away",
        keys: &[
            ("s", "Star or unstar"),
            ("+, =", "Mark as important"),
            ("-", "Mark as not important"),
            ("l", "Add or remove labels"),
            ("o", "View the message in the browser"),
            ("O", "Open the message in the web interface"),
            ("|", "Pipe the message to a command"),
            ("u", "Mark as read or unread"),
        ],
    },
    HelpSection {
        heading: "Writing",
        keys: &[
            ("c", "Compose a new message"),
            ("r", "Reply"),
            ("a", "Reply to all"),
            ("f", "Forward"),
        ],
    },
    HelpSection {
        heading: "Mailboxes and accounts",
        keys: &[
            ("g", "Go to a mailbox"),
            ("g f", "Go to any folder by name"),
            ("G", "Go to another account"),
            ("F5, Ctrl+R", "Refresh the mailbox"),
            (".", "Show everything to do with the message"),
            ("?, F1", "Show this help"),
            ("Ctrl+Q", "Quit"),
        ],
    },
];

const MESSAGE_VIEW: &[HelpSection] = &[
    HelpSection {
        heading: "Reading",
        keys: &[
            ("Up/Down", "Scroll by a line"),
            ("Page Up/Page Down", "Scroll by a page"),
            ("Space, Shift+Space", "Scroll by a page"),
            ("j/k", "Open the next or previous message"),
            ("n/p", "The same, within the thread"),
            ("Ctrl+N/Ctrl+P", "Open the next or previous thread"),
            ("Ctrl+Y/Ctrl+D", "Archive or delete the whole thread"),
            ("Ctrl+U", "Take that back, or mark it as read or unread"),
            ("h", "Show all headers, or just the usual ones"),
            ("u", "Show the raw HTML, or the formatted text"),
            ("v", "Show each part alone, such as the plain text"),
            ("S", "Save or open an attachment"),
            ("Tab, Shift+Tab", "Go to the next or previous link"),
            ("Enter, c", "Open or copy the highlighted link"),
            ("L", "List the links, to open or copy one"),
            ("U", "Unsubscribe from the mailing list"),
            ("Esc, q, Left", "Close the message"),
        ],
    },
    HelpSection {
        heading: "Scheduled until you commit",
        keys: &[
            ("y", "Archive, or move back out of Archive"),
            ("d, #, Del, Backspace", "Delete, or move back out of Trash"),
            ("!", "Move to Spam, or back out of it"),
            ("m", "Move to a folder picked by name"),
            ("$", "Commit everything that is scheduled"),
        ],
    },
    HelpSection {
        heading: "Applied right away",
        keys: &[
            ("s", "Star or unstar"),
            ("+, =", "Mark as important"),
            ("-", "Mark as not important"),
            ("l", "Add or remove labels"),
            ("o", "View the message in the browser"),
            ("O", "Open the message in the web interface"),
            ("|", "Pipe the message to a command"),
        ],
    },
    HelpSection {
        heading: "Writing",
        keys: &[
            ("c", "Compose a new message"),
            ("r", "Reply"),
            ("a", "Reply to all"),
            ("f", "Forward"),
        ],
    },
    HelpSection {
        heading: "Mailboxes and accounts",
        keys: &[
            ("g", "Go to a mailbox"),
            ("g f", "Go to any folder by name"),
            ("G", "Go to another account"),
            (".", "Show everything to do with the message"),
            ("?, F1", "Show this help"),
            ("Ctrl+Q", "Quit"),
        ],
    },
];

const COMPOSE: &[HelpSection] = &[
    HelpSection {
        heading: "Anywhere",
        keys: &[
            ("Tab, Shift+Tab", "Go to the next or previous field"),
            ("Up/Down", "The same"),
            ("Ctrl+X", "Send"),
            ("Ctrl+T", "Send plain text alone, or HTML with it"),
            ("Ctrl+R", "Switch between reply, reply all and list"),
            ("Esc", "Discard the message"),
            ("F1", "Show this help"),
            ("Ctrl+Q", "Quit"),
        ],
    },
    HelpSection {
        heading: "On suggested recipients",
        keys: &[
            ("Up/Down", "Select a suggestion"),
            ("Enter, Tab", "Take the selected one"),
            ("Esc", "Hide them"),
        ],
    },
    HelpSection {
        heading: "On the PGP row",
        keys: &[
            ("Space, Enter", "Switch the selected option"),
            ("s", "Sign the message"),
            ("e", "Encrypt the message"),
        ],
    },
    HelpSection {
        heading: "On the attachments",
        keys: &[("Del, Backspace", "Remove the selected attachment")],
    },
    HelpSection {
        heading: "On the message text",
        keys: &[
            ("Enter, e", "Open the text in your editor"),
            ("Page Up/Page Down", "Scroll"),
        ],
    },
    HelpSection {
        heading: "On the buttons",
        keys: &[
            ("Left/Right", "Select a button"),
            ("Enter", "Press it"),
            ("a", "Attach a file"),
            ("e", "Open the text in your editor"),
            ("d", "Save as a draft"),
            ("s", "Send"),
            ("c", "Discard the message"),
        ],
    },
];

/// The help screen while it is open.
pub(crate) struct HelpScreen {
    topic: HelpTopic,
    pub(crate) scroll: Scroll,
}

impl HelpScreen {
    pub(crate) fn new(topic: HelpTopic) -> Self {
        Self {
            topic,
            scroll: Scroll::default(),
        }
    }

    pub(crate) fn topic(&self) -> HelpTopic {
        self.topic
    }
}
