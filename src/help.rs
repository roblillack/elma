//! The help screen: every key of a view, with what it does.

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
            ("Esc", "End the search"),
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
            ("o, O", "Open the message, or the folder, on the web"),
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
            ("h", "Show all headers, or just the usual ones"),
            ("u", "Show the raw HTML, or the formatted text"),
            ("S", "Save or open an attachment"),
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
            ("o, O", "Open the message, or the folder, on the web"),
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
    scroll: usize,
    /// How many of its lines there are, and how many fit, as of the last time
    /// it was drawn.
    lines: usize,
    height: usize,
}

impl HelpScreen {
    pub(crate) fn new(topic: HelpTopic) -> Self {
        Self {
            topic,
            scroll: 0,
            lines: 0,
            height: 0,
        }
    }

    pub(crate) fn topic(&self) -> HelpTopic {
        self.topic
    }

    pub(crate) fn scroll(&self) -> usize {
        self.scroll
    }

    /// Take note of the size it is drawn in, and stay within that.
    pub(crate) fn set_extent(&mut self, lines: usize, height: usize) {
        self.lines = lines;
        self.height = height;
        self.scroll_by(0);
    }

    pub(crate) fn height(&self) -> usize {
        self.height
    }

    /// Scroll by `delta` lines, no further than to either end.
    pub(crate) fn scroll_by(&mut self, delta: isize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.lines.saturating_sub(self.height));
    }
}
