# Elma – Electronic Mail Agent

[![Build Status](https://github.com/roblillack/elma/workflows/build-lint-test/badge.svg)](https://github.com/roblillack/elma/actions)
[![Crates.io](https://img.shields.io/crates/v/elma-tui)](https://crates.io/crates/elma-tui)

Elma is an email client for the terminal. It is as quick to use with the keyboard as Mutt,
Pine and Elm, and does what you are used to from the web interface of your mail provider:
labels, conversations, search on the server, and mail that looks the way it should.

It works with Gmail, with Fastmail and other JMAP servers, and with nearly every IMAP
server. No other programs are needed to fetch, index or send mail. Elma runs on Linux,
macOS and Windows.

![Elma triaging a morning's mail: archiving, deleting and reporting spam, then committing the lot, saving an invoice's PDF and answering a colleague with the document she asked for attached](demo.gif)

## Features

**Getting through your inbox**

- Archive, delete, move or report as spam with a single key. Nothing happens until you
  commit all of it with `$`, so a slip of the finger is [easy to take
  back](docs/reading.md#acting-on-messages).
- [Threads](docs/reading.md#threads), drawn the way Mutt does it. On Gmail and JMAP, an
  open message also shows the parts of the conversation that are in other folders.
- [Search](docs/reading.md#searching) as you type, or have the server search the full text.
- [Labels](docs/reading.md#labels), stars and importance markers.
- Several accounts, and new mail shows up by itself.

**Reading**

- HTML mail as clean, formatted text. If that is not enough, [the browser shows
  it](docs/reading.md#viewing-a-message-in-the-browser), without running scripts or loading
  anything from the internet.
- [Attachments](docs/reading.md#attachments), [invitations](docs/reading.md#invitations),
  [links](docs/reading.md#links), and [unsubscribing](docs/reading.md#unsubscribing) from
  mailing lists.
- Colors for [quotes and patches](docs/reading.md#quotes-and-patches), and a key to [pipe a
  message](docs/reading.md#piping-a-message-to-a-command) to `git am` or any other command.

**Writing**

- Markdown in [your own editor](docs/writing.md#the-editor), sent as HTML and plain text, or
  as [plain text only](docs/writing.md#plain-text) for the mailing lists that insist on it.
- [Signatures](docs/writing.md#signatures), drafts, attachments by drag and drop, and
  suggestions for recipients.
- [OpenPGP](docs/openpgp.md), using the keys and the agent of your GnuPG setup.

**Making it yours**

- [Themes](docs/themes.md) for dark and light terminals, [colors of your
  own](docs/colors.md#your-own-colors), or no color at all.
- Made for the [keyboard](docs/keys.md), but the [mouse](docs/configuration.md#mouse) works
  as well.

## Screenshots

| | |
| --- | --- |
| ![The message list with five scheduled actions waiting to be committed](screenshots/1-triage.png) | ![The message viewer showing an HTML invoice](screenshots/2-viewer.png) |
| Triaging the inbox: messages to archive (`A`), to delete (`D`) and reported as spam (`!`) wait to be committed in one go. | Reading an HTML invoice, rendered as text. |
| ![The save-attachment dialog over the message viewer](screenshots/3-save-attachment.png) | ![The reply dialog with a PDF attached and the original message quoted](screenshots/4-reply.png) |
| Saving the PDF that came with it. | Replying with a document attached. |

The same in the dark, with a thread about a patch:

| | |
| --- | --- |
| ![The message list in Tokyo Night](docs/themes/tokyo-night-dark-list.png) | ![A message with quotes and a patch in Tokyo Night](docs/themes/tokyo-night-dark-message.png) |

There are pictures of all other themes in [Themes](docs/themes.md).

## Getting started

Download a binary from the [latest release](https://github.com/roblillack/elma/releases/latest),
or install Elma with Cargo:

```bash
cargo install elma-tui
```

In a checkout of the repository, `make && sudo make install` builds Elma and installs it
together with its man page and themes.

With Nix, `nix run github:roblillack/elma` runs it without installing anything.

To look around first, open the demo mailbox. It needs neither an account nor a network
connection:

```bash
elma --demo
```

For your own mail, add an account to `~/.config/elma/config.toml`, or
`%APPDATA%\elma\config.toml` on Windows. For Gmail, that is:

```toml
[[accounts]]
name = "Private"
backend = "gmail"
email = "user@gmail.com"
password = "app-specific-password"
```

And for Fastmail, where Elma opens the browser to sign in:

```toml
[[accounts]]
name = "Fastmail"
backend = "jmap"
username = "user@fastmail.com"
```

[Accounts and backends](docs/backends.md) has the details, also for all other servers, and
says how to keep the password out of the file.

Then run `elma`. `?` lists all keys, `.` shows what can be done with a message, and `Ctrl+Q`
quits.

## Documentation

- [Configuration](docs/configuration.md): the configuration file, the command line, and
  where Elma keeps its files
- [Accounts and backends](docs/backends.md): setting up Gmail, JMAP and IMAP accounts, and
  how they compare
- [Keyboard shortcuts](docs/keys.md)
- [Reading and organizing mail](docs/reading.md): scheduled actions, threads, search,
  attachments, and more
- [Writing messages](docs/writing.md): editor, signatures, attachments, and plain text
- [OpenPGP](docs/openpgp.md): signed and encrypted mail
- [Colors](docs/colors.md) and [themes](docs/themes.md)
- [Man page](docs/elma.1): options, settings and files in short
- [Development](docs/development.md): snapshot tests, and recording the demo

## License

[MIT](LICENSE)
