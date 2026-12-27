# Configuration

Elma reads `~/.config/elma/config.toml`, or `%APPDATA%\elma\config.toml` on Windows; see
[Files](#files). `--config <path>` reads another file instead, also together with `--login`.

As long as no account is configured, Elma starts with a screen that says how to add one
and offers the demo mailbox. An account is a few lines:

```toml
[[accounts]]
name = "Private"
backend = "gmail"
email = "user@gmail.com"
password = "app-specific-password"
```

What else goes there depends on the kind of server; see [Accounts and
backends](backends.md).

A key Elma does not know is an error, which names the key and where it is.

A file with a password or token in it should be yours alone to read (`chmod 600
~/.config/elma/config.toml`). On Unix, Elma warns at startup if the group or others have
access to it.

## Settings

These go at the top of the file, before the first `[[accounts]]` or other table:

| Setting | Default | |
| --- | --- | --- |
| `theme` | `"default"` | See [Themes](colors.md#themes) |
| `background` | `"auto"` | `"dark"` or `"light"` if Elma [gets it wrong](colors.md) |
| `mouse` | `true` | See [Mouse](#mouse) |
| `threads` | `true` | See [Threads](reading.md#threads), also for the next three |
| `thread_order` | `"latest"` | |
| `fold_threads` | `false` | |
| `thread_map` | `true` | |
| `editor` | `$VISUAL`, `$EDITOR` or `vi` | See [The editor](writing.md#the-editor) |
| `editor_format` | `"markdown"` | `"html"` for an editor that can handle it |
| `plain_text_lists` | none | See [Plain text](writing.md#plain-text) |

And these are tables of their own:

| Table | |
| --- | --- |
| `[[accounts]]` | One for each account; see [Accounts and backends](backends.md) |
| `[cache]` | See [Cache](#cache) |
| `[colors.dark]`, `[colors.light]` | See [Your own colors](colors.md#your-own-colors) |
| `[pgp]` | See [OpenPGP](openpgp.md#configuration) |

## Mouse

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

## Files

Elma follows the [XDG Base Directory Specification][xdg], on macOS as well:

| What | Where | On Windows |
| --- | --- | --- |
| Configuration | `$XDG_CONFIG_HOME/elma/config.toml` | `%APPDATA%\elma` |
| [Themes](colors.md#themes) | `$XDG_CONFIG_HOME/elma/themes` | `%APPDATA%\elma\themes` |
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

## Cache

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

## Command line

`elma --help` lists all options. `--demo` opens a demo mailbox instead of your accounts,
and `--login` [signs in](backends.md#signing-in-through-the-browser) to a JMAP account.

To start with a new message, say what is known about it already:

```bash
elma --to ada@example.com --subject "Minutes" --attach minutes.pdf
elma "mailto:ada@example.com?subject=Minutes"
```

`--cc`, `--bcc` and `--body` work the same way. The compose view opens with all of it
filled in, and nothing is sent until you do so there. A `mailto:` URL cannot attach
files. On Linux, a desktop entry makes Elma available as the default mail application:

```ini
[Desktop Entry]
Type=Application
Name=Elma
Exec=elma %u
Terminal=true
MimeType=x-scheme-handler/mailto;
```
