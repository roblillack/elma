# Elma – Electronic Mail Agent

[![Build Status](https://github.com/roblillack/elma/workflows/build-lint-test/badge.svg)](https://github.com/roblillack/elma/actions)
[![Crates.io](https://img.shields.io/crates/v/elma-tui)](https://crates.io/crates/elma-tui)

Elma is a Ratatui-based terminal mail user agent. It focuses on keyboard-driven navigation and efficiency, inspired by tools like Mutt, Pine, and Elm, while
offering a modern feature set out-of-the-box.

![Elma triaging a morning's mail: archiving, deleting and reporting spam, then committing the lot, saving an invoice's PDF and answering a colleague with the document she asked for attached](demo.gif)

Features include:

- Crisp HTML email rendering,
- Full-text search on the server, spam handling, and draft management,
- Threads, drawn the way Mutt does it,
- Support for special-use mailboxes and labels, like starring and marking as important,
- Multiple account support,
- Attachments: an at-a-glance indicator in the message list, saving to disk, opening with the system's application, and attaching files when composing,
- Scheduled message actions (archive/delete),
- Extensibility for additional backends.

Elma strives to provide a productive and enjoyable email experience directly
from the terminal while staying compatible with the established workflows of
current web-based email services.

## Running

A “mock” backend is available via `--demo` for you to try out Elma without
setting up an email account:

```bash
cargo run -- --demo
```

Without that flag the application loads accounts from
`~/.config/elma/config.toml` -- on Windows, `%APPDATA%\elma\config.toml`; see
[Files](#files). Multiple accounts are supported via the `[[accounts]]` table:

```toml
[[accounts]]
name = "Private"
backend = "gmail"
email = "user@gmail.com"
password = "app-specific-password"

[[accounts]]
name = "Demo"
backend = "demo"
```

Supported backends are:

- `gmail`: Connects to Gmail via IMAP and SMTP.
- `imap`: Connects to any other IMAP and SMTP server; see
  [IMAP accounts](#imap-accounts).
- `jmap`: Connects to any JMAP-compatible server (e.g., Fastmail).
- `demo`: A mock backend that generates fake messages for demonstration
  purposes.

`gmail` and `jmap` can do more than `imap`, so use them where you can. See
[Which backend to use](#which-backend-to-use).

An account that is not configured properly is listed all the same. Opening it
shows what is wrong; the other accounts are not affected.

`--config <path>` reads another file instead, also together with `--login`.

To start with a new message, say what is known about it already:

```bash
elma --to ada@example.com --subject "Minutes" --attach minutes.pdf
elma "mailto:ada@example.com?subject=Minutes"
```

`--cc`, `--bcc` and `--body` work the same way. The compose view opens with all of
it filled in, and nothing is sent until you do so there. A `mailto:` URL cannot
attach files. On Linux, a desktop entry makes Elma available as the default mail
application:

```ini
[Desktop Entry]
Type=Application
Name=Elma
Exec=elma %u
Terminal=true
MimeType=x-scheme-handler/mailto;
```

`type` is accepted as a spelling of `backend`, and `username` as a spelling of
`email`. A key Elma does not know is an error, which names the key and where it
is.

As long as no account is configured, Elma starts with a screen that says how to
add one and offers the demo mailbox. That one needs no network access, and new
mock messages arrive every few seconds to keep the inbox active.

A file with a password or token in it should be yours alone to read
(`chmod 600 ~/.config/elma/config.toml`). On Unix, Elma warns at startup if the group or others
have access to it.

`name` is what the account is called within Elma. For mail to go out under your
own name, and not just your address, set `display_name` on a `gmail` or `imap`
account:

```toml
display_name = "Ada Lovelace"
```

A JMAP account uses the name set on the server.

### Credentials from a command

A password or token does not have to be in the file. `password_command` and
`token_command` name a command that prints it, such as a password manager's:

```toml
[[accounts]]
name = "Private"
backend = "gmail"
email = "user@gmail.com"
password_command = "pass show mail/gmail"
```

The command is run by `sh` (`cmd` on Windows) each time Elma starts, before the
interface comes up, so it can ask for a passphrase. The first line it prints is
the credential. If it fails or prints nothing, Elma says so and does not start.
Each is used in place of `password` or `token`; setting both is an error.

### Which backend to use

IMAP works with nearly every server, but it only knows folders of messages. Where
there is something better, Elma can do more:

| | `gmail` | `jmap` | `imap` |
| --- | --- | --- | --- |
| [Threads](#threads) in an open message | across folders | across folders | in the open folder |
| Archive, Sent, Trash and so on | known | named by the server | named by the server, or guessed |
| [Search](#searching) on the server | with Gmail's search operators | full text | full text, slow on some servers |
| [Search](#searching) in all folders | yes | yes | no, one folder at a time |
| [Labels](#folders-and-labels) | yes | the other folders a message is in | no |
| Sending | SMTP, already set up | JMAP, nothing to set up | SMTP, to be set up |
| Copy in Sent | kept by the server | kept by the server | uploaded separately |
| Your name and signature | from the configuration | also from the server | from the configuration |
| Signing in | app password | browser, token or password | password |
| Web interface (`O`) | yes | Fastmail, others to be set up | no |

So use `gmail` for Gmail, and `jmap` for Fastmail and any other server that offers
it, such as Stalwart or Cyrus. `imap` is for everything else.

The difference shows most in conversations. Your own answers are in Sent, and what
you are done with is in the archive. Gmail and JMAP servers keep track of which
messages belong together, so Elma can ask for all of them at once. With plain
IMAP, it would have to search one folder after the other, which many servers are
slow at, so there a thread ends where the folder does.

For Gmail, Elma looks for the thread in _All Mail_, over a second connection that
it opens with the first message you read. If you have turned off _Show in IMAP_
for _All Mail_ in Gmail's label settings, threads are limited to the open folder.
An `imap` account on a Gmail server gets the same treatment as a `gmail` one.

### Folders and labels

A message is either in one folder at a time, or it can be in several, which makes
them labels:

- `gmail` accounts have labels, and so has an `imap` account on a Gmail server.
- `jmap` accounts have labels if the server allows a message to be in more than one
  folder (`maxMailboxesPerEmail`).
- `imap` accounts have folders.

It makes a difference for what happens to a message that you archive with `y` or
move with `m`:

| | With folders | With labels |
| --- | --- | --- |
| Archive, in the Inbox | goes to Archive | leaves the Inbox, keeps its labels |
| Archive, in a folder of your own or Sent | goes to Archive | leaves the Inbox if it is there, and stays listed |
| Archive, in Starred or All Mail | goes to Archive, and stays listed | leaves the Inbox if it is there, and stays listed |
| Move, in the Inbox, a folder of your own or Sent | goes to the other folder | gets the new label instead of that of the open folder |
| Move, in Starred, All Mail or the results of a search | goes to the other folder | gets the new label, and leaves the Inbox |
| Archive or move, in Trash or Spam | goes to the other folder | leaves Trash or Spam |
| Delete or report as spam | goes to Trash or Spam | goes to Trash or Spam, and loses its labels |

With labels, a message has been archived if it is not in the Inbox. The archive is
_All Mail_ then, which has everything except for spam and trash, and is what `g` `a`
opens. JMAP servers also have an Archive folder for messages without any label. It is
in the list of `g` `f`.

On Gmail, what you have sent always stays in Sent.

### IMAP accounts

An `imap` account names the servers to read mail from and to send it through:

```toml
[[accounts]]
name = "Work"
backend = "imap"
email = "ada@example.com"
password = "password"
imap_host = "imap.example.com"
smtp_host = "smtp.example.com"
```

These are optional:

- `username`: what to sign in with, if it is not the address.
- `imap_security` and `smtp_security`: `tls`, `starttls`, or `none` for a
  connection without encryption, which gives the password away to anyone along
  the way. The default follows from the port: `starttls` for IMAP on 143 and SMTP
  on 587, `tls` for everything else.
- `imap_port` and `smtp_port`: 993 and 465 by default, or 143 and 587 without
  `tls`.
- `smtp_username` and `smtp_password` (or `smtp_password_command`): for an SMTP
  server that wants something else than the IMAP server.

Elma goes by what the server says its folders are for, or else by common names
such as _Sent_, _Trash_ and _Junk_. An action that needs a folder the account
does not have fails and says which one. Starred messages have no folder of their
own on most servers. A server without `IDLE` is asked for new mail once a
minute. Sent messages are saved to the Sent folder.

### JMAP accounts

New mail and other changes show up as soon as the server announces them. A
server without an event stream is asked every 45 seconds.

A JMAP account signs in one of three ways, and reads its session object from
`url` — which defaults to Fastmail's endpoint:

```toml
[[accounts]]
name = "Fastmail"
backend = "jmap"
username = "user@fastmail.com"
# No credential here: Elma signs in through the browser the first time it
# starts, and keeps the token in a file of its own.

[[accounts]]
name = "Work"
backend = "jmap"
username = "user@example.com"
# Sent as HTTP Basic, for a server that asks for a password.
password = "password"
url = "https://mail.example.com"

[[accounts]]
name = "Scripted"
backend = "jmap"
username = "user@fastmail.com"
# Sent as a bearer token, for a server that issues them. On Fastmail:
# Settings → Privacy & Security → Manage API tokens, with the "Mail" scope.
token = "api-token"
```

Which one is used follows from what the entry contains: a `token` is sent as a
bearer token, a `password` as HTTP Basic, and an entry with neither signs in
through the browser. `token_command` and `password_command` count as the
credential they print. `auth = "oauth"`, `"password"` or `"token"` says so
outright, for an entry that carries more than one.

`url` may name either the session object itself or the host that serves
`/.well-known/jmap`. Should the server redirect the session fetch elsewhere, the
target host has to be listed in `redirect_hosts` for the redirect to be
followed; the host in `url` — plus Fastmail's own hosts, for a Fastmail URL — is
trusted already.

`O` opens the message at hand in the web interface, or the folder if there is
none. Where that is comes with Elma for Fastmail; for any other server, say so in the
account:

```toml
web_message_url = "https://webmail.example.com/mail/{folder_id}/{thread_id}"
web_folder_url = "https://webmail.example.com/mail/{folder_id}"
```

`{folder}` stands for the name of the folder and `{folder_id}` for its JMAP id.
An address of a message can also have `{email_id}` and `{thread_id}`, which are
JMAP ids, and `{message_id}`, which is the `Message-ID` header.

#### Signing in through the browser

An account that signs in through the browser and has never done so is signed in
when Elma starts, before the interface comes up. To sign in again -- after the
sign-in was revoked, say -- run:

```console
$ elma --login Fastmail
```

Either way, this runs the whole OAuth flow on your machine — there is no server of Elma's in
the middle, and the token never passes through one:

- The endpoint is asked who authorizes access to it: an unauthenticated request
  answers with a `WWW-Authenticate` challenge naming its metadata
  ([RFC 9728][rfc9728]), which names the authorization server, whose own
  metadata ([RFC 8414][rfc8414]) gives the endpoints and scopes.
- Elma registers itself as a client on the spot
  ([RFC 7591][rfc7591]) — no client ID is shipped in the binary or held anywhere
  else — as a public client with no secret to keep.
- The browser opens at the provider's own sign-in page. The URL is printed too,
  for a machine where opening a browser is not on the cards.
- The authorization code comes back to a listener on `127.0.0.1` and is
  redeemed with PKCE ([RFC 7636][rfc7636]), which is what makes a code
  intercepted on the way back useless to anyone else.
- The tokens land in `~/.local/state/elma/oauth.toml` (mode `0600`), not in the
  configuration. A refresh token, where the server issues one, means this is a
  one-off: access tokens are renewed as they expire.

None of this is Fastmail-specific — any JMAP server publishing the same metadata
works the same way, and `scopes = ["..."]` names the scope to ask for if Elma
cannot recognise one on offer. A server that does not offer registration or PKCE
is reported as such, and the account can use a password or a token instead.

If the sign-in is revoked, the status line says so and names the command to run
again. Signing in again from inside the TUI is not wired up yet: today it is
`elma --login`, from a shell.

[rfc9728]: https://www.rfc-editor.org/rfc/rfc9728
[rfc8414]: https://www.rfc-editor.org/rfc/rfc8414
[rfc7591]: https://www.rfc-editor.org/rfc/rfc7591
[rfc7636]: https://www.rfc-editor.org/rfc/rfc7636

#### Fastmail and app-specific passwords

Fastmail's app-specific passwords cover IMAP, POP, SMTP, CalDAV and CardDAV, but
**not** JMAP: its JMAP endpoints answer any Basic credential with `401 Invalid
Authorization header, not bearer`, and advertise bearer tokens as the only method
they accept. So a Fastmail account over JMAP either signs in through the browser
(above) or uses an API token, and Elma says as much at startup rather than
letting the login fail later. An app-specific password is still the credential to
use for Fastmail over IMAP, with an `imap` account.

### Files

Elma follows the [XDG Base Directory Specification][xdg], on macOS as well:

| What | Where | On Windows |
| --- | --- | --- |
| Configuration | `$XDG_CONFIG_HOME/elma/config.toml` | `%APPDATA%\elma` |
| [Themes](#themes) | `$XDG_CONFIG_HOME/elma/themes` | `%APPDATA%\elma\themes` |
| People you have written to | `$XDG_STATE_HOME/elma/recipients.toml` | `%LOCALAPPDATA%\elma` |
| Commands you have piped messages to | `$XDG_STATE_HOME/elma/commands` | `%LOCALAPPDATA%\elma` |
| Tokens of JMAP accounts | `$XDG_STATE_HOME/elma/oauth.toml` | `%LOCALAPPDATA%\elma` |
| [Cache](#cache) | `$XDG_CACHE_HOME/elma` | `%LOCALAPPDATA%\elma\cache` |

Without these variables, that is `~/.config`, `~/.local/state` and `~/.cache`.

Up to version 0.4, the configuration was `~/.elmarc`, and the other files were in
`~/.elma`. They are still used as long as the new ones do not exist. To move them,
quit Elma and run:

```bash
mkdir -p ~/.config/elma ~/.local/state/elma
mv ~/.elmarc ~/.config/elma/config.toml
mv ~/.elma/recipients.toml ~/.elma/oauth.toml ~/.local/state/elma/
```

If you keep signatures in `~/.elma`, they stay where the configuration says they
are.

[xdg]: https://specifications.freedesktop.org/basedir-spec/latest/

### Cache

Elma keeps what the message list shows -- senders, recipients, subjects, dates
and flags -- as well as the messages you have opened, so that it does not have to
load them again each time. There is no limit to how much that is, unless you set
one:

```toml
[cache]
# Keep what the message list shows. Without it, no messages are kept, either.
# Default: true.
headers = true
# Keep messages: up to this size for all accounts together, true for no limit, or
# false for none at all. Default: true.
content = "500 MB"
```

Over the limit, the messages that you have not opened for the longest time go
first. So do the oldest ones if the disk is full. What is turned off is deleted
the next time Elma starts, unless another one that is running still uses it. What
is left of an account that you have removed from the configuration is deleted
once it has not been used for 30 days. It is safe to delete the whole folder
while Elma is not running.

The server always has the last word. A folder is shown once the server has said
which messages are in it and what has changed since the last time. For that,
Elma relies on:

- **IMAP**: `UIDVALIDITY` and persistent UIDs. With `CONDSTORE`, only the flags
  that have changed are loaded, and otherwise all of them. The same goes for the
  labels on Gmail, where all are loaded again whenever a label was added, renamed
  or removed.
- **JMAP**: `Email/changes`.

What the server says is checked against what it has said before. If something is
missing or does not add up, Elma says so in the status line and goes on without
the cache.

The files are not encrypted, but only you can read them. An encrypted message is
kept the way it was sent, never decrypted. If Elma runs more than once, the first
one has the cache of the message list, and the others load it from the server.

### Server certificates

Every backend accepts what your operating system trusts. A CA that you or your
administrator installed works for all accounts, be it an internal one or that of
a proxy which inspects TLS.

`jmap` also accepts the Mozilla root list compiled into the binary, so it still
trusts a public CA that you have removed from your system. `gmail` and `imap` do
not.

### Colours

Elma draws its popups — compose, the dialogs, the shortcut menus — on a surface
of their own, and which surface reads as “this window has the keys” depends on
what the terminal puts behind it. On a light terminal the focused popup is dark
and whatever it covers is light grey; on a dark terminal the focused popup is
light grey and what it covers is black. Either way the box taking your
keystrokes is the one that stands out.

Which of the two the terminal is showing is worked out at startup, by asking the
terminal for its background colour (the `OSC 11` query). Terminals that do not
answer fall back to the `COLORFGBG` environment variable, and then to assuming a
dark background. Say so in the configuration to skip the question:

```toml
# "dark", "light", or "auto" to ask the terminal. Default: auto.
background = "light"
```

#### Themes

| `theme` | |
| --- | --- |
| `"default"` | Used if nothing else is configured. Only uses the 16 colors of the terminal, so it follows the palette you have set up there. |
| `"mono"` | No color at all. Always used if `NO_COLOR` is set or with `--no-color`, see [below](#without-colour). |
| `"catppuccin"`, `"dracula"`, `"gruvbox"`, `"nord"`, `"solarized"`, `"tokyo-night"` | The ready-made themes in [`themes/`](themes), for terminals that use the same theme. |

All of them work on dark and on light terminals. See [what they look
like](docs/themes.md), or try one with the demo mailbox:

```bash
cargo run -- --demo --config themes/gruvbox.toml
```

To use a theme, put its name in the configuration:

```toml
theme = "gruvbox"
```

`"dark"` and `"light"`, from before there was a `background` setting, still work and
stand for the default theme on that background.

For all but `"default"` and `"mono"`, Elma looks for a file with that name, here `gruvbox.toml`, in these folders, and takes
the first one it finds:

1. your own themes, in `~/.config/elma/themes/`,
2. those for all users, in `elma/themes/` within each folder of `$XDG_DATA_DIRS`, which
   are `/usr/local/share` and `/usr/share` if it is not set,
3. those that came with Elma, in `share/elma/themes/` next to the `bin` folder it is in.

On Windows, that is `%APPDATA%\elma\themes`, and `%PROGRAMDATA%\elma\themes` for all
users.

Which colors of a theme are used, the dark or the light ones, depends on the background
of the terminal, as above. To always use the light ones:

```toml
theme = "gruvbox"
background = "light"
```

#### Your own colors

Every color can be changed, separately for dark and for light terminals, in the
configuration or in a theme of your own. The configuration comes before the theme, and
what is in neither keeps its default:

```toml
[colors.dark]
unread = "light-yellow"
selection_fg = "black"
selection_bg = "#fabd2f"
quotes = ["#83a598", "#d3869b"]

# The popup that has the keys.
[colors.dark.focused]
bg = "#3c3836"
fg = "#ebdbb2"
border = "#a89984"
title = "#83a598"
label = "#8ec07c"
key = "#fb4934"
warning = "#fabd2f"
muted = "#a89984"
field_bg = "#504945"
selection_fg = "#282828"
selection_bg = "#8ec07c"
```

A color is one of the 16 of the terminal, like `red`, `light-red`, `gray` or
`dark-gray`, a number up to `"255"` from its extended palette, `"#rrggbb"` on
terminals that support it, or `reset` for the terminal's own text or background
color. Always put it in quotes.

These go in `[colors.dark]` and `[colors.light]`:

| Setting | What it colors |
| --- | --- |
| `bar_fg`, `bar_bg` | The bars at the top and the bottom, and the selected message while a popup has the keys |
| `selection_fg`, `selection_bg` | The selected message; reverse video if neither is set |
| `unread`, `archived`, `spam` | Messages in the list; `archived` is for moved ones as well |
| `label_fg`, `label_bg` | Your own labels |
| `special_label_fg`, `special_label_bg` | Labels like `[Inbox]`, and the entry of the top bar whose key was just pressed |
| `alert_fg`, `alert_bg` | Problems with a signature or an encrypted message, and changes being saved |
| `header_fg`, `header_bg` | The headers of an open message |
| `header_name` | The names of the headers |
| `details` | The list of parts and attachments below a message |
| `muted` | The help next to the search prompt |
| `signature` | Signatures; dimmed on dark terminals if not set |
| `quotes` | A list with one color per level of quotes, starting over after the last one |
| `added`, `removed`, `hunk` | Lines of a patch; `hunk` is for the `@@` lines |
| `link`, `code`, `code_bg` | Links and code in formatted messages |

Popups have a palette of their own: `[colors.dark.focused]` for the one that has
the keys, and `[colors.dark.covered]` for those behind it, the search popup, the map
of a thread, and invitations. The same goes for `light`:

| Setting | What it colors |
| --- | --- |
| `bg`, `fg`, `border` | The popup itself |
| `title` | Its name |
| `label` | The names of fields |
| `key` | Keys to press, errors, and declined invitations |
| `warning` | Warnings, and the text being edited |
| `accepted`, `tentative` | The answer to an invitation |
| `muted` | Placeholders and help |
| `field_bg` | The field being edited |
| `selection_fg`, `selection_bg` | The selected entry or button |

The text of a message being composed is shown in a popup, so its quotes, patches,
links and code are those of `[colors.light]` if the popup has a light background, and
those of `[colors.dark]` if it has a dark one.

#### Without colour

`--no-color` draws the whole interface in bold, faint, italics, underlining and
reverse video instead — one theme that reads on a light terminal and a dark one
alike, for monochrome terminals, for terminals whose palette you would rather
Elma left alone, and for anyone who prefers it. The bars are reverse video,
unread messages are bold, a deleted one is struck through, and the popup with
the keys is the one framed in heavy lines while whatever it covers goes faint.

The [`NO_COLOR`](https://no-color.org) environment variable does the same thing,
and does it whatever `theme` says in the configuration file: the terminal
library drops every colour Elma writes under `NO_COLOR` regardless, so the
alternative would be a colour theme with its colours taken away. `theme =
"mono"` asks for it permanently.

#### Mouse

The wheel scrolls the message list and the open message. A click selects a
message, and a click on the selected one opens it. Menu entries, buttons, fields
and the keys in the bar at the top can be clicked, too, and a right click opens
the menu of what can be done with a message.

A terminal that reports the mouse does not select text with it. Most still do
while `Shift` is held. To leave the mouse to the terminal altogether, put this
in the configuration:

```toml
# Default: true.
mouse = false
```

### General use

Elma presents a terminal-based email client interface with a focus on keyboard navigation and
efficiency. The main screen displays a list of emails in the selected mailbox, along with key
information such as sender, subject, and date. Users can navigate through emails, open them for
reading, and perform various actions like archiving, deleting, or starring messages.

### Threads

The message list puts answers below the message they answer:

```
  Lunch on Thursday?
  Release plan
  ├─>
  │ ├─>
  │ └─>Changelog (was: Release plan)
  └─>Re: Release plan
```

The subject is left out where it is the same as in the row above. If the message
that started a thread is not in the mailbox, the answers to it are still kept
together, starting with `┌─>`. What answers what is taken from the `References`
and `In-Reply-To` headers, never guessed from the subject.

An open message that is part of a thread shows a small map of it next to the
headers: what the message answers, the answers to it, and the other answers next
to it. Unread ones stand out. `+3 more` in the frame says how many messages are
left out: at the top those before the open one, at the bottom those after it. Click a message to open it.

In a window of 108 columns or more, the map is next to the text, below the
headers. It takes the room there is, up to 40 columns, and grows as far down as
the thread needs. In a narrower one, it is only as high as the headers, and left
out if there is no room next to them. It never covers any text.

With a `gmail` or `jmap` account, the map and `n` / `p` also cover the messages of
the thread that are in other folders, such as your own answers and what has been
archived. They are looked up when you open a message and are dimmed in the map.
Drafts, spam and what is in the trash are left out. You can read, answer and
forward such a message, but to star, move or delete it, go to its folder. See
[Which backend to use](#which-backend-to-use) for why `imap` accounts do not have
this.

`t` switches between threads and messages in the order they arrived. `:` folds
the selected thread into its latest message, and `;` unfolds it. `[+4]` says
that four more messages are folded into the row. Opening a folded thread unfolds
it and shows its first unread message or, if all are read, the latest one.

`Ctrl+Y` archives and `Ctrl+D` deletes the whole thread, once you commit with
`$`. `Ctrl+U` takes that back or, if nothing is scheduled, marks the thread as
read or unread. In a search, only the matches are affected. All other keys apply
to a single message, which is the latest one in a folded thread.

These are the defaults in `~/.config/elma/config.toml`:

```toml
threads = true             # false: messages in the order they arrived
thread_order = "latest"    # an answer moves its thread to the end of the list;
                           # "first" leaves it where it started
fold_threads = false       # true: threads start out folded
thread_map = true          # false: no map of the thread in an open message
```

`threads` is only about the message list. The map, and `n` / `p` in an open
message, work without it, and those keys also work without the map.

### Searching

`/` searches the open folder. While you type, the list is filtered by sender,
recipients and subject, among the messages that are loaded. `Enter` keeps the
filter and goes back to the list, and `Esc` ends the search.

`Tab` has the server search the folder instead, before or after `Enter`. That also
finds what is in the text of the messages, and messages that have not been loaded
yet. Up to 500 or so of these are loaded right away, the latest first. If there are
more, they are added to the list as the folder goes on loading.

`Tab` once more has it search all folders except _Spam_ and _Trash_, on `gmail` and
`jmap` accounts. The results, or the latest 500 of them, take the place of the folder
in the message list, and the labels say where each one is. They work like any other
messages: you can open, answer, move, label and archive them, and what a key does
goes by the folder the message is in. New matches do not show up by themselves;
`F5` searches again. `Esc` goes back to the folder, which has been kept up to date in
the meantime. The next `Tab` does so as well, and filters it.

On `imap` accounts, `Tab` goes back to the filter right after the folder. IMAP can only
search one folder at a time, and going through all of them would take most servers too
long. To find a message there, open the folder it could be in and search that.

Two things can be asked for by name, with any account and in every kind of search:

- `from:ada` finds what is in the name or address of the sender, `from:"Ada Lovelace"`
  if there are blanks in it.
- `list:dev.example.org` finds what came through a mailing list, by the id in its
  `List-Id` header.

You do not need to type these for a message you have at hand. In the search field,
`Ctrl+F` adds the sender of the selected message to the query, and `Ctrl+L` adds its
mailing list. In an open message, the menu (`.`) has _Show only this sender_ and _Show
only this mailing list_, which take the place of any other search.

What else a query can say is up to the server:

- `gmail` accounts take everything Gmail's own search field does, such as
  `from:ada has:attachment older_than:1y`.
- `jmap` accounts look for all of the other words, and for `"quoted phrases"`. Servers may
  support more than that.
- `imap` accounts look for all of the other words and `"quoted phrases"`. A server without
  an index has to read the whole folder for that, which can take a while.

On Gmail, a search in all folders goes through _All Mail_. If you have hidden that from
other programs, turn on _Show in IMAP_ for it in the label settings of Gmail.

### Acting on messages

Elma differentiates between two different types of actions on messages:

- Immediate actions: These simple actions are applied to the message right away. For example, starring or
  unstarring a message is an immediate action. Actions like these can usually easily be undone by
  performing the opposite action (e.g., unstarring a starred message) if you notice a mistake.

- Scheduled actions: These actions are marked for later application. For example, when you delete a
  message, it is marked for deletion but not removed from the list until you commit all the scheduled changes (by
  pressing `$`). This allows you to quickly go through a large amount of messages and review and modify your scheduled actions before they are finalized.

  Scheduled actions (`d`, `y`, `!`) are **idempotent**: pressing the same key on
  a message that is already scheduled for that action is a no-op — it keeps the
  action and advances to the next message. This means you can sweep through a
  list pressing `d` repeatedly without accidentally undeleting a message you
  marked earlier. To undo a scheduled action, press `u` — this removes the
  pending action, restores the message's original status, and advances to the
  next message.

### Email flags

Message status is indicated by a four symbol character prefix in the message list:

1. Read/unread/scheduled action status:
   - ` `: This is a read message
   - `N`: New/unread message
   - `n`: There are unread messages in the thread that is folded into this one
   - `D`: Scheduled for deletion
   - `A`: Scheduled for archival
   - `!`: Scheduled to move to spam
   - `I`: Scheduled to move to inbox
   - `M`: Scheduled to move to another folder
2. Starred/unstarred and important status:
   - ` `: Regular message
   - `*`: Starred
   - `○`: Marked as important (ASCII mode: `+`)
   - `⊛`: Marked as important and starred (ASCII mode: `#`)
3. Reply/forward state:
   - ` `: No reply/forward
   - `↩`: This message has been replied to (ASCII mode: `r`)
   - `→`: This message has been forwarded (ASCII mode: `f`)
   - `⇄`: This message has been both replied to and forwarded (ASCII mode: `x`)
4. Attachment indicator:
   - ` `: No attachment
   - `@`: Message has one or more attachments

   A part counts as an attachment when it is not body text and the message
   body cannot display it itself. An image an HTML mail references as `cid:…`
   — a signature logo, say — is part of how the message reads rather than
   something the sender attached, so it earns no marker unless the sender said
   otherwise. It is still a file: the save dialog lists it as `inline`, so an
   embedded photo can be kept like any other (see [Attachments](#attachments)).

   Before a message is opened the marker comes from what the server reports
   about its structure (the IMAP `BODYSTRUCTURE`, JMAP's `hasAttachment`).
   Opening, replying to, or forwarding a message parses the real MIME tree and
   corrects the marker in the list if the two disagree.

### Signatures

Signatures are dimmed in open messages, also those within quotes. In plain text,
one starts below a line that consists of `-- `
([RFC 3676](https://www.rfc-editor.org/rfc/rfc3676#section-4.3)). In HTML, Elma
knows the elements that Gmail, Outlook, Apple Mail, Thunderbird, Proton Mail,
Zoho, Zimbra, Evolution, and some others put around theirs. The raw view (`u`)
shows everything as it is.

### Quotes and patches

In plain text messages, every level of quotes has a color of its own. Patches are
recognized as well, also within quotes and with answers in between: added and
removed lines, the `@@` lines, and the names of the files stand out. Elma goes by
the number of lines a patch says it has, so other text that starts with `+` or `-`
is left alone. Without color, bold, faint, italic, and underlined text take over.

### Key bindings

- `?` or `F1` lists the keys of the current view. While composing, `?` is text in a field, and `F1` works everywhere.
- `.` opens a menu of everything that can be done with the selected or open message, each with its key. Pick with `Up`/`Down` and `Enter`, or press the key. What is rarely needed has no key and is at the end: the menu also [saves the message as an `.eml` file](#saving-a-message), [opens it in the browser with remote content](#viewing-a-message-in-the-browser) and [copies its text as Markdown](#copying-a-message). In an open message, it also [lists only those of the same sender or mailing list](#searching).
- `Ctrl+Q` quits to the shell.
- `Enter`/`Right` opens the selected message; `Esc`/`Left` closes the viewer.
- `d`, `Delete`, or `Backspace` schedule the message for deletion.
- `y` schedules the message for archival. What that does depends on whether the account has [folders or labels](#folders-and-labels).
- `!` schedules the message to move to spam.
- `m` schedules the message to move to any folder: type part of its name to narrow the list, and press `Enter`.
- `l` adds labels to the message and removes them. `Tab` toggles the highlighted label, and `Enter` does so and closes the list. A name that is not in the list can be created as a new label, with `/` to put it below another one. Labels are the folders of your own, on Gmail and JMAP accounts. All of this happens right away, except for removing the label of the open folder: that takes the message out of the folder, so it is scheduled like a move. On JMAP accounts, a message that loses the last folder it is in goes to the Archive.
- `o` opens the selected or open message in the browser, see [Viewing a message in the browser](#viewing-a-message-in-the-browser).
- `O` opens it in the web interface of its account, or the current folder if there is no message. This works for Gmail, for Fastmail, and for [other JMAP servers](#jmap-accounts) whose addresses are configured.
- `|` hands the selected or open message to a command, see [Piping a message to a command](#piping-a-message-to-a-command).
- `u` unschedules a pending action (delete/archive/spam/move), or toggles unread/read state on normal messages.
- `s` toggles the star flag. In the message list `S` does the same; in the
  message viewer `S` opens the _Save attachment_ dialog instead (see
  [Attachments](#attachments)).
- `c` composes a new message; `r` replies, `a` replies to all, and `f` forwards
  the selected or open message.
- `F5` or `Ctrl+R` refreshes the open mailbox. Going to a mailbox that is already open does so too, if loading it had failed.
- `$` commits scheduled actions (removing archived/deleted messages from the list). Those that fail stay scheduled, and Elma offers to try them again.
- Arrow keys, `j`/`k`, `PageUp`/`PageDown`, `Home`, `End` move the cursor in the inbox.
  `PageUp`/`PageDown` move by a screenful, there and in an open message.
- While a message is open, `j` / `k` jump to the next/previous message and `u` toggles raw HTML.
  `d`, `y`, `!`, `m`, `l` and `$` work as in the list: scheduling an action opens the next message.
- `n` / `p` in an open message go to the next/previous message of its thread, also if the list does not show threads or, in a search, that message.
- `Ctrl+N` / `Ctrl+P` go to the next/previous thread, in the list and in an open message.
- `/` [searches](#searching) the list. `Ctrl+F` in the search field adds the sender of the selected message to the query, and `Ctrl+L` its mailing list.
- `Ctrl+Y` archives the whole [thread](#threads), `Ctrl+D` deletes it, and `Ctrl+U` takes that back or marks it as read or unread.
- `t` shows threads or messages as they arrived, `:` folds the selected [thread](#threads), and `;` unfolds it.
- `h` in an open message shows all of its headers.
- `L` in an open message lists its links, with the full address of the selected one. `Enter` opens it in the browser or, if it is an email address, starts a message to it.
- `U` in an open message unsubscribes from the mailing list it came over, if its `List-Unsubscribe` header says how: with a single request (RFC 8058), by mail, or on a page in the browser. Elma asks first, naming where the request goes.
- An invitation (`text/calendar`) is shown in a box with its time, in your time zone, its place and its participants.
  A large green check mark, red cross or yellow question mark says that it was accepted, declined or tentatively
  accepted: by you, or in a reply by its sender.
- `g` go to mailbox:
  - `i` Inbox
  - `a` Archive, or _All Mail_ on [accounts with labels](#folders-and-labels)
  - `s` Starred
  - `I` Important
  - `d` Drafts
  - `t` Sent
  - `S` Spam (Should be `j` or even `!`?)
  - `T` Trash (Should be `g` `r` or even `g` `#`?)
  - `f` any other folder or label: type part of its name to narrow the list,
    `Up`/`Down` to pick, `Enter` to open, `Esc` to cancel

When viewing a special mailbox (Archive, Spam, Trash), the primary action key for that mailbox is flipped: `d` in Trash, `y` in Archive, and `!` in Spam each schedule a move back to inbox instead. In _All Mail_, `y` only does so for what is not in the inbox. Pressing `u` then unstages that move, keeping the message where it is.

### Writing messages

`Ctrl`+`X` sends the message from anywhere in the compose view.

While you type in _To_, _Cc_ or _Bcc_, Elma suggests people you have written to
and people in the loaded messages: `Down` selects one, and `Enter` or `Tab`
takes it. Whom you write to is remembered in `~/.local/state/elma/recipients.toml`,
a file only you can read; delete it to start over.

`Enter` on the body of a message in the compose view opens it in your editor:
the one `editor` names in the configuration, or else `$VISUAL`, or else
`$EDITOR`, or else `vi`. The body is Markdown, in a file ending in `.md`.

Replying to or forwarding an HTML message quotes its HTML, and the parts of the
quote you don't edit are sent the way they were written. You can still trim the
quote, or split it to answer in between. Scripts, comments and the like are
removed, and images that are a part of the original message are replaced by their
description.

**Signature.** An account can have a signature in HTML, in plain text, or both:

```toml
signature = "signature.html"
signature_text = "signatures/private.txt"
```

Relative paths start at the folder the configuration file is in, and cannot
contain `..`. Absolute paths and those starting with `~/` work as well.

In plain text, Elma puts the usual separator, a line with `-- `, above the
signature, so the files don't need one.

The plain text version of a message gets the text exactly as it is in the file,
spaces and long lines included. Without a `signature_text`, it is derived from
the HTML. With only a text, the HTML version of the message shows that text in a
monospaced font. `signature` can also name a text file, which is any that doesn't
end in `.html` or `.htm`.

If neither is set, a JMAP account uses the signature stored on the server. An
account that has no signature at all uses the text in `~/.signature`, if that file
exists. In the editor, the line

```markdown
<!-- signature -->
```

stands for it: move the line to move the signature, delete it to send none, and
type it to get it back. Images in a signature need an `https:` or `data:`
address.

**Editing HTML.** An editor that can handle HTML may get the message as such,
including the signature. [Pure](https://github.com/roblillack/pure) does, and
with `--locked-blocks` it keeps you from changing the signature by accident:

```toml
editor = "pure --locked-blocks"
editor_format = "html"      # or "markdown", the default
```

### Attachments

Messages that carry attachments are marked with `@` in the message list (see
[Email flags](#email-flags)); opening one lists them above the body with their
type and size.

**Saving.** `S` in the message viewer opens the _Save attachment_ dialog.
`Tab` switches between the attachment list and the target folder, `Up`/`Down`
pick an attachment, and `Enter` writes it. Images the body embeds are listed
too, marked `inline` — the message list ignores them, but a photo sent that way
(Apple Mail does this routinely) is still a file you can keep. The folder defaults to
`$XDG_DOWNLOAD_DIR` (falling back to `~/Downloads`), `~` is expanded, and an
existing file is never overwritten — Elma appends ` (1)`, ` (2)`, … instead.
Backends that hand out attachment bodies on demand (JMAP) download in the
background, so the dialog stays responsive; `Esc` closes it and cancels the
save before anything is written.

**Opening.** `o` in the same dialog opens the attachment with the application
your system uses for it. The application gets a read-only copy in a private
temporary folder, which is removed when Elma exits, so save the attachment
first to keep changes. Elma asks before it opens a program or script.

**Attaching.** In the compose view, `Tab` to the _Attach_ button and press
`Enter` (or `a`) to get a path prompt; `~` and shell-style escapes are
understood. Dropping files onto the terminal works too — Elma treats a paste
as a file drop when every item in it is an absolute path that exists, and as
ordinary text otherwise. With one or more files attached, the attachment list
becomes a focus stop of its own: `Up`/`Down` select, `Delete`/`Backspace`
removes. Sending and saving a draft run in the background, so a large upload
does not freeze the UI; compose stays open and read-only until the backend has
accepted the message.

A file of 10 MiB or more is not attached until you say so: Elma names it, says
what it would do to the message, and takes `Enter`/`y` or `Esc`/`n`. The rest of
a multi-file drop waits its turn and continues once the question is answered.
The attachment list header carries the running message size — attachments are
base64-encoded on the wire, so it counts the encoded figure, which is the one a
provider measures against its limit (25 MB for Gmail).

Forwarding a message or reopening a draft keeps the original attachments;
anything that cannot be recovered is reported in the status line rather than
silently dropped. Replying does not — a reply carries the quoted text, not the
files that came with it. Inline images stay behind on a forward as well: the
quoted body no longer references them, so carrying them over would attach a
signature logo to every forwarded newsletter.

### Viewing a message in the browser

`o` opens the HTML of a message in the browser, for messages that depend on their
layout or on images. Images that are part of the message are shown. Scripts never
run, and nothing is loaded from the internet, since that can tell the sender that
you have read the message. *View with remote content* in the menu (`.`) allows
remote images, fonts and style sheets for this one time, after asking.

The page is a file only you can read. It is removed when Elma exits.

### Copying a message

*Copy as Markdown* in the menu (`.`) copies the text of the open message, with its
links and formatting and without the line breaks of the terminal. Plain text is copied as
it is.

Elma uses the `OSC 52` escape sequence for that, which also works over SSH if
your terminal supports it. In case it does not, `wl-copy`, `xclip`, `xsel` or
`pbcopy` get the text as well, if they are installed and you are not connected
over SSH. In tmux, `tmux load-buffer -w` passes it on to the terminal.

### Saving a message

*Save as an .eml file* in the menu (`.`) saves the original message with all of its
headers and attachments. The file has exactly the bytes the server has, so signatures stay valid and `git am` can
apply a patch. It is named after the subject and goes to the download folder
unless you type another path. If you enter a folder, the file is created in there,
and an existing file is never overwritten.

### Piping a message to a command

`|` asks for a shell command and runs it with the message as its standard input,
for example `git -C ~/src/elma am` to apply a patch. What the command prints is
shown together with its exit status.

The command gets the original message, just like a saved `.eml` file. `Tab`
switches to the decoded text: the most important headers and the body, with HTML
turned into plain text, for example to print it with `lpr`.

`Up` and `Down` go through the commands you have run before. They are kept in
`~/.local/state/elma/commands`, a file only you can read. A command that begins
with a space is not remembered.

The command does not get the terminal, so it cannot ask for anything. `Esc` stops
one that is still running.

### OpenPGP

Elma reads and writes OpenPGP mail — PGP/MIME (RFC 3156) and inline PGP —
using your existing GnuPG setup. There is nothing to export or import: public
keys come straight from the keyring `gpg` itself reads (`pubring.gpg` if
there is one, otherwise `pubring.kbx`), and secret keys stay in `gpg-agent`, which Elma asks to decrypt
and sign the same way `gpg` does. The agent's passphrase cache is shared with
`gpg`, keys on a smartcard are reached through the agent like any other, and a
key you `gpg --import` while Elma is running is picked up by the next message
that needs it. The OpenPGP itself is done by
[rPGP](https://github.com/rpgp/rpgp); Elma never runs `gpg`.

**Reading.** A signed or encrypted message opens as what it protects, with an
`OpenPGP:` line under the headers:

- `✔` — a good signature from a key carrying the sender's address, and/or
  successfully decrypted.
- `?` — a good signature that proves less than it seems: by a key Elma does not
  have, or by a key that is not the sender's. Also mail encrypted the way it
  was before OpenPGP had integrity protection (into the early 2000s): it
  opens, but it could have been changed on the way without that showing.
- `✘` — a bad signature, a revoked or expired signing key, or a message that
  could not be decrypted (its text says why, and the ciphertext is offered as
  `encrypted.asc` in the _Save attachment_ dialog).

Elma checks that a key's self-signatures, subkey bindings, expiry and
revocations hold up, but does not consult GnuPG's web of trust: a ✔ means
"signed by a key that says it belongs to the sender", not "a key you have
certified". In inline PGP, text outside the signed or encrypted block — a
mailing list footer, say — is fenced off with `[-- End signed text --]`.

**Writing.** With OpenPGP available, compose has a `PGP:` row under the subject:
`Tab` to it, then `Space` (or `s` / `e`) switches _Sign_ and _Encrypt_.
Messages are signed with the key matching the account's address and encrypted
to every recipient, Bcc included, and to you, so the copy in Sent stays
readable. A recipient without a key is named as soon as encryption is switched
on, and sending fails rather than going out unencrypted. Replies and forwards
of encrypted mail start out encrypted, replies to signed mail start out signed,
and a draft of an encrypted message is stored encrypted to you alone. The
subject line is not encrypted.

**Passphrases.** When the agent needs a passphrase, Elma asks for it in a
prompt of its own (the agent's “loopback” pinentry mode), so it works over SSH
and never draws a pinentry over the terminal. If the agent is configured to
refuse loopback, or `pinentry = "agent"` is set, the agent's own pinentry
program is used instead — which should then be a graphical one.

OpenPGP is on whenever GnuPG's home directory (`$GNUPGHOME`, or `~/.gnupg`)
exists. Everything else is optional:

```toml
[pgp]
# enabled = false            # turn OpenPGP off altogether
# gnupg_home = "~/.gnupg"    # default: $GNUPGHOME, or ~/.gnupg
# pinentry = "agent"         # use the agent's pinentry instead of Elma's prompt
# use_agent = false          # only use the key files below
# keys = ["~/keys/friends.asc", "~/keys/me.sec.asc"]  # public or secret, armored or binary
# signing_key = "0123456789ABCDEF0123456789ABCDEF01234567"  # instead of the one for your address
sign = true                  # sign new messages by default
# encrypt = true             # encrypt new messages by default
```

Secret keys in `keys` files are used directly, asking for their passphrase in
the same prompt every time they are needed; there is no cache outside the
agent.

### Plain text

A message goes out as plain text with an HTML version alongside it. `Ctrl+T` in
the compose view sends the plain text alone instead — and `Ctrl+T` again brings
the HTML back. While a message is plain text only, the dialog's title says
`(Plain Text)` and the body is shown as it will be sent, so you can see what
your formatting comes to without HTML. It is wrapped at 72 columns, as mailing
lists ask, rather than the 80 of the text that accompanies HTML.

Mailing lists that turn HTML away, or that you would rather not send it to, can
be made plain text by default in the configuration:

```toml
# An address is matched as a whole, "@domain" matches every address there.
plain_text_lists = ["dev@lists.example.org", "@vger.kernel.org"]
```

Any message with one of them among its recipients — To, Cc or Bcc, whether a
reply filled them in or you typed them — leaves the HTML out, and the line under
the buttons names the list that decided it. `Ctrl+T` still overrides it for the
message at hand, and that choice then holds whoever the message ends up
addressed to. A draft reopens in the format it was saved in.

## Screenshots

Triaging the inbox: messages flagged for archiving (`A`), deletion (`D`) and as
spam (`!`) wait until the scheduled actions are committed in one go.

![The message list with five scheduled actions waiting to be committed](screenshots/1-triage.png)

Reading an HTML invoice, rendered as text, with its PDF listed among the
attachments.

![The message viewer showing an HTML invoice](screenshots/2-viewer.png)

Saving that PDF to the download folder.

![The save-attachment dialog over the message viewer](screenshots/3-save-attachment.png)

Replying with a document attached.

![The reply dialog with a PDF attached and the original message quoted](screenshots/4-reply.png)

## Development

`cargo test` runs the unit tests and the snapshot tests together.

### Snapshot tests

Every major view — message list, viewer, composer, search, the loading
overlay, the mailbox and account choosers, the save-attachment dialog — is
covered by a snapshot test that drives the real application through synthetic
key events and renders the resulting terminal to SVG. The tests live in
`src/snapshot_tests.rs`, the harness that runs them in `src/test_harness.rs`,
and the frames themselves in `src/snapshots/*.snap.svg` — open one in a browser
to see exactly what the client drew, colours and all.

Each view is snapshotted twice, as `<view>-dark.snap.svg` and
`<view>-light.snap.svg`, in the classic **Tango Dark** and **Tango Light** the
Ubuntu-era GNOME Terminal shipped and most emulators copied. The pair differs
only in the two colours the terminal supplies rather than Elma — Tango Light is
`#2e3436` text on `#eeeeec`, Tango Dark the same two the other way round — and
uses one and the same 16-colour Tango palette, which is how the scheme is
defined. Anything Elma colours itself is therefore identical in both frames,
and the pair shows at a glance which of those choices stop working when the
terminal is not the one you happen to use.

Nothing in a frame comes from the machine it was taken on: the mail comes from
a fixture backend rather than the randomised mock one, and the clock the views
read (`src/clock.rs`) is frozen for the duration of a test, so the dates in the
message list and the seconds next to a throbber are the same on every run.

A change to the UI therefore shows up as a changed frame. Review the difference
with

```bash
cargo insta review        # cargo install cargo-insta
```

which shows each changed snapshot and writes back the ones you accept, or set
`INSTA_UPDATE=always` to take the new frames unseen.

### The demo GIF and screenshots

The animation at the top of this file, and the screenshots above, are recorded through the same harness, by
a script that presses keys: triage a morning's mail and commit the scheduled
actions, open the invoice that is left and save its PDF, then answer the
colleague who asked for a document with that document attached, archive her
message and commit that too. The story is `examples/demo/main.rs`, the mail it
works through `examples/demo/mailbox.rs`, and the camera that rasterises the
SVG frames into a GIF `examples/demo/recorder.rs`. It is recorded in the light colors of
Tokyo Night, which is chosen in `examples/demo/themes.rs`. Along the way the script saves four of its
moments, at twice the GIF's resolution, as the PNGs in `screenshots/`.
Re-record both with

```bash
cargo run --release --example demo --features recorder
```

Because it is the real client throughout — real event handling, real rendering,
real backend threads — the recording cannot drift away from what Elma does; a
changed view simply shows up in the next take. Set `ELMA_DEMO_FRAMES=<dir>` to
also dump every frame as a PNG while working on the script.

The pictures of the [themes](docs/themes.md) are taken the same way, and end up in
`docs/themes/`. A new theme has to be added to `examples/demo/themes.rs` for that:

```bash
cargo run --release --example demo --features recorder -- themes
```
