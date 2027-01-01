# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
While pre-1.0, the minor version is bumped for breaking changes.

<!-- next-header -->

## [Unreleased] - ReleaseDate

## [0.6.2] - 2027-01-01

### Fixed

- macOS: Storing a message in the cache no longer fails when another account or
  another Elma is making room at the same time. (#244)
- macOS: The action menu calls the Enter key "Enter", like the rest of Elma. (#244)
- JMAP: Signing in to Fastmail through the browser no longer fails with "could not
  dynamically register client". (#241)

## [0.6.1] - 2026-12-28

### Added

- A man page, `elma(1)`, with the options, settings, files and most important
  keys. (#238)
- `make && sudo make install` installs Elma from a checkout of the repository,
  together with the man page and the themes. (#238)

### Fixed

- An unknown argument on the command line is an error: the exit status is 1
  instead of 0, and the help goes to standard error. (#239)
- The link on the welcome screen leads to the documentation of the configuration
  again. (#240)

## [0.6.0] - 2026-12-28

### Added

- Every color can be changed in the configuration, separately for dark and light
  terminals, and `theme` picks a theme by its name. Catppuccin, Dracula,
  Gruvbox, Nord, Solarized and Tokyo Night are in `themes/`. (#225)
- The message list can be filtered by sender or mailing list: Ctrl+F and Ctrl+L
  in the search field take them from the selected message, the menu of an open
  message has entries for both, and `from:` and `list:` can be typed in every
  kind of search. (#227)
- Tab and Shift+Tab go through the links of an open message. Enter opens the
  highlighted one, `c` copies its address, and the status bar shows where it
  leads. Addresses written out in HTML messages are links, too. (#235)
- Quotes and patches in plain text messages are shown in color. (#224)
- The status bar of an open message shows its place in the list, its flags, size
  and attachments, and the lines on screen. (#236)
- `v` goes through the parts of an open message one by one, including the plain
  text next to the HTML. (#236)
- JMAP accounts with labels have an _All Mail_ view, which `g` `a` opens. (#231)

### Changed

- **Archiving and moving follow the same rules in all accounts**, depending on
  whether they have folders or labels. With labels, archiving takes a message
  out of the Inbox and keeps its labels, and moving replaces the label of the
  open folder. On Gmail, `y` in a label no longer removes that label and leaves
  the message in the Inbox, but the other way around. (#231)
- Questions are asked in a menu instead of the status line, where they were easy
  to miss. Failures to send a message, save a draft or apply scheduled actions
  are reported there as well, and can be tried again. (#229)
- Up to 100 messages at a time are moved, archived or deleted together over
  IMAP, instead of one by one. The progress bar counts the finished actions.
  (#222)
- Messages that are still in the open folder after an action stay in the list.
  (#231)
- The list of labels includes the one of the open folder. Removing it is
  scheduled like a move. (#231)
- Relative paths in `signature` and `signature_text` start at the folder of the
  configuration file instead of the current one. (#228)
- HTML messages no longer have footnotes with the addresses of their links.
  (#235)
- Notices in the status bar of an open message disappear with the next key
  press. (#236)
- The documentation has moved from the README to `docs/`. (#232)

### Fixed

- Leaving a mailbox with scheduled actions while a message is open shows the
  question whether to apply them. It was invisible before, although `n` discards
  the actions. (#229)
- Elma no longer exits if scheduled actions are refused right away, as JMAP
  accounts do without a session. (#229)
- A damaged cache is replaced instead of crashing Elma, also if several
  instances are running. (#234)
- JMAP servers that allow less than 128 messages per request no longer refuse to
  list them. (#234)
- JMAP accounts are up to date right after standby, instead of up to five
  minutes later. (#234)
- IMAP accounts go on loading a mailbox after losing the connection several
  times in a row. (#234)
- Tabs in plain text messages are no longer dropped, which had removed the
  indentation of patches. (#224)
- The lines in the map of a deep thread meet. (#233)

## [0.5.0] - 2026-12-25

### Added

- Threads: the message list shows answers below the message they answer, and an
  open message has a map of its thread. `t` switches threads off and on, `:` and
  `;` fold and unfold them, `n` and `p` go through the messages of one, and
  Ctrl+D and Ctrl+Y delete and archive it as a whole. On Gmail and JMAP, a
  thread includes messages from other folders. (#209)
- Search on the server: Tab in the search field switches between filtering the
  list, searching the open folder, and searching all folders, including the text
  of messages. Other IMAP accounts than Gmail can only search the open folder.
  (#220)
- Headers and opened messages are cached between runs, so mailboxes appear at
  once. `[cache]` in the configuration turns this off or limits the size. (#218)
- `l` adds and removes the labels of a message, and creates new ones, on Gmail
  and JMAP accounts. (#219)
- Signatures in HTML (`signature`), plain text (`signature_text`) or both.
  Without them, the one on the JMAP server or `~/.signature` is used. (#207)
- `L` lists the links of an open message and opens them in the browser.
  `mailto:` links start a new message. (#214)
- `o` shows a message in the browser, without scripts and remote content. The
  menu has an entry that loads the latter. (#212)
- `|` pipes a message to a shell command and shows its output. (#211)
- Messages can be saved as `.eml` files from the menu. (#210)
- The text of an open message can be copied as Markdown from the menu, also over
  SSH. (#213)
- `editor_format = "html"` hands messages to the editor as HTML instead of
  Markdown. (#207)

### Changed

- **Files are kept in the XDG base directories**, on macOS as well: the
  configuration in `~/.config/elma/config.toml` instead of `~/.elmarc`, and
  recipients and OAuth tokens in `~/.local/state/elma/` instead of `~/.elma/`.
  Windows has them in `%APPDATA%\elma` and `%LOCALAPPDATA%\elma`. Existing files
  in the old places are still used. (#216)
- **`O` opens a message in the web interface**, which was `o` before. The
  current folder can only be opened there if it has no messages. (#212)
- Replies to and forwards of HTML messages quote their HTML, so what isn't
  edited is sent the way it was written. (#207)
- Signatures in messages are dimmed. (#207)
- Nested labels of JMAP accounts are shown with their path. (#219)

### Fixed

- The flags of all messages are brought up to date after a reconnect, not only
  those of the latest 100. (#218)
- Changes to messages further down the list of a JMAP account show up while the
  folder is open. (#218)
- Loading a mailbox goes on where it was interrupted after a reconnect. (#218)
- Gmail labels with umlauts or quotes in their names are shown correctly. (#219)
- Actions that fail right away are reported in an open message, too, not just in
  the list. (#219)

## [0.4.0] - 2026-12-23

### Added

- Accounts on any IMAP and SMTP server, with `backend = "imap"`. (#192)
- `m` moves a message to any folder. (#189)
- The mouse works in the whole interface. `mouse = false` leaves it to the
  terminal. (#197)
- `.` opens a menu of everything that can be done with a message. (#196)
- `?` and F1 show all keys. (#183)
- Recipients are suggested while composing. (#190)
- Calendar invitations are shown with their time, place and participants. (#187)
- `U` unsubscribes from the mailing list an open message came from. (#188)
- Attachments can be opened with the application the system uses for them.
  (#185)
- `password_command` and `token_command` take credentials from a command, such
  as a password manager. (#151)
- `--to`, `--cc`, `--bcc`, `--subject`, `--body`, `--attach` and `mailto:`
  addresses on the command line start a new message, so Elma can be the default
  mail application. (#195)
- A welcome screen explains how to set up an account if there is none, instead
  of showing the demo mailbox. (#204)
- `o` and `O` open the message and the folder in the web interface of Gmail,
  Fastmail, and other JMAP servers whose addresses are configured. (#198)
- F5 and Ctrl+R refresh the open mailbox. (#162)
- `h` shows all headers of an open message. (#184)
- To and Cc are shown in an open message. (#180)
- Ctrl+X sends the message being composed. (#186)
- `j` and `k` move the selection in the message list. (#181)
- `display_name` sets the name that mail from Gmail accounts goes out under.
  (#191)
- Elma warns at startup if others can read the credentials in the configuration.
  (#152)
- `--config` reads another configuration file, and `--version` prints the
  version. (#150)
- The entry of the action bar whose key was pressed is highlighted for a moment.
  (#203)
- A Nix flake.

### Changed

- **Unknown settings in the configuration are an error** instead of being
  ignored. (#153)
- Messages are shown with their formatting: bold, italic and underlined text,
  colored links and code, quote bars, and tables. (#202)
- The keys to archive, delete, mark as spam and commit work in an open message,
  too, as does Ctrl+Q. (#164)
- JMAP accounts show changes as soon as the server announces them, instead of
  every 45 seconds. (#193)
- `u` is the only key that shows the raw HTML of a message. `U` and `.` have new
  meanings. (#188, #196)
- Page Up, Page Down and Space move by a full page instead of five rows. (#182)
- JMAP accounts accept certificates from the authorities the system trusts.
  (#194)
- The editor is taken from `$VISUAL` before `$EDITOR`, and gets a file ending in
  `.md`. (#147, #148)

### Fixed

- Messages sent from JMAP accounts are delivered to Bcc recipients. (#155)
- Received messages with a label such as "RFC drafts" are no longer taken for
  drafts, which deleted them after sending. (#156)
- New mail is no longer lost from the list, and rows no longer stay on
  "Loading", if it arrives while many messages are being moved on Gmail. (#60)
- Gmail accounts keep receiving mail after a message fails to open. (#160)
- The message list of Gmail accounts is brought up to date after a reconnect,
  including messages that were removed in the meantime. (#161)
- Scheduled actions on Gmail no longer fail while the connection is being
  restored. (#58)
- Gmail mailboxes with messages that have `.mhtml` files attached are loaded
  completely. (#59)
- Replies are assigned to the right thread by other mail programs, as messages
  have `Message-ID`, `In-Reply-To` and `References` headers. (#163)
- All parts of a message's text are shown and quoted, not just one. (#158)
- Attached HTML files are no longer shown instead of the text of a message.
  (#157)
- Drafts can be saved with missing or incomplete recipients. (#166)
- Lists, patches and line breaks in quoted plain text stay as they were written.
  (#159)
- A mailbox that failed to load can be loaded again. (#162)
- Letters pressed together with Ctrl or Alt no longer trigger the action of the
  letter. (#165)
- `--help` calls the program `elma`. (#149)

## [0.3.0] - 2026-11-16

### Added

- OpenPGP: signed and encrypted messages can be read and sent, with the keys and
  the agent of GnuPG. (#53)
- JMAP accounts can sign in with the browser (OAuth), for example on Fastmail.
  (#28)
- `g` `f` goes to any folder or label by its name. (#56)
- Ctrl+R switches between replying to the sender, to all, and to the mailing
  list while composing. (#54)
- Ctrl+T sends a message as plain text only. `plain_text_lists` makes this the
  default for mailing lists. (#55)

### Changed

- Elma asks before Esc or Ctrl+Q discard a message or scheduled actions. (#44)
- Replies go to the `Reply-To` address, and replies to all leave out the
  account's own addresses and respect `Mail-Followup-To`. (#54)
- Errors in the status line include their cause. (#54)

### Fixed

- Actions on Gmail no longer hit another message when switching folders right
  after committing them. (#40)
- Keys always act on the message that is shown or selected, also while a message
  is loading, new mail arrives, or a search is open. (#37, #38, #39)
- Messages restored from Trash, Spam or Archive on Gmail are moved back to the
  Inbox. They used to stay where they were, and were deleted for good after 30
  days in Trash or Spam. (#43)
- Archiving or restoring a message on JMAP keeps its labels and other folders.
  (#48)
- Reopening a draft keeps its Cc and Bcc recipients. (#42)
- Replying on Gmail fills in the addresses of the recipients, not just their
  names, which made sending fail. (#47)
- Typing an umlaut in the search field no longer crashes Elma. (#52)
- New mail no longer replaces other messages in the list. (#41)
- Messages whose scheduled actions failed return to the mailbox they are from,
  not the open one. (#46)
- Gmail accounts no longer hang if the connection stops answering, for example
  after standby. (#49, #51)
- Messages moved or deleted by other programs disappear from the list of JMAP
  accounts. (#45)
- Marking a message as read or unread on JMAP no longer moves it to the Inbox.
  (#43)
- Accounts in the background are kept up to date, and no longer use more and
  more memory. (#34)
- Keys are no longer handled twice on Windows. (#35)
- The configuration file is found on Windows. (#28)

## [0.2.1] - 2026-08-18

### Added

- `--no-color`, `theme = "mono"` and the `NO_COLOR` environment variable turn
  off all colors. (#31)
- Sent messages have an `X-Mailer` header. (#33)

### Changed

- Colors that suit dark terminals, and the same style for all dialogs. (#31)

### Fixed

- Messages sent from JMAP accounts no longer stay drafts, and are marked as
  read. (#32)
- Removing the star or a flag from a message works on Fastmail. (#32)

## [0.2.0] - 2026-08-11

### Added

- Attachments: `@` marks messages that have some, `S` saves them, and files can
  be attached by their path or by dropping them onto the terminal. Forwards and
  reopened drafts keep theirs. (#21)
- JMAP accounts can use an API token, which Fastmail requires, and `url` names
  the server. (#27)

### Changed

- Elma starts right away and shows when a folder is loading, instead of not
  responding. Sending messages and saving drafts no longer block it, either.
  (#21, #25)
- OpenSSL is no longer needed. (#19)
- The message list no longer shows the internal numbers of messages. (#29)
- The label of the open folder is not shown on JMAP accounts. (#23)

### Fixed

- New mail and changed flags that arrive while a Gmail mailbox is loading are
  handled correctly. (#12)
- Messages of the previous folder no longer end up in the list after switching
  folders on JMAP. (#24)
- The _Important_ folder opens on Gmail accounts in other languages than
  English. (#22)
- Pasting works in all text fields. (#21)
- The terminal is set up correctly for the editor, and restored afterwards.
  (#21)
- The debug log of Gmail accounts no longer contains the password. (#26)

## [0.1.0] - 2026-03-01

Initial release, with Gmail and JMAP accounts, several of them at once:

- HTML messages are shown as formatted text.
- Messages can be archived, deleted, and marked as spam. This is scheduled first
  and applied together with `$`.
- Messages can be written, answered and forwarded, and saved as drafts.
- Folders, labels, stars, and important messages.
- `/` filters the message list.
- `--demo` shows a mailbox to try Elma without an account.

<!-- next-url -->
[Unreleased]: https://github.com/roblillack/elma/compare/v0.6.2...HEAD
[0.6.2]: https://github.com/roblillack/elma/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/roblillack/elma/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/roblillack/elma/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/roblillack/elma/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/roblillack/elma/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/roblillack/elma/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/roblillack/elma/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/roblillack/elma/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/roblillack/elma/releases/tag/v0.1.0
