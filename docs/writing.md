# Writing messages

`c` starts a new message, `r` and `a` reply, and `f` forwards. The keys within the
compose view are listed in [Keyboard shortcuts](keys.md#while-composing).

`Ctrl+X` sends the message from anywhere in the compose view.

While you type in _To_, _Cc_ or _Bcc_, Elma suggests people you have written to
and people in the loaded messages: `Down` selects one, and `Enter` or `Tab`
takes it. Whom you write to is remembered in `~/.local/state/elma/recipients.toml`,
a file only you can read; delete it to start over.

`Ctrl+R` switches a reply between the sender, everyone, and the mailing list.

## The editor

`Enter` on the body of a message in the compose view opens it in your editor:
the one `editor` names in the configuration, or else `$VISUAL`, or else
`$EDITOR`, or else `vi`. The body is Markdown, in a file ending in `.md`.

An editor that can handle HTML may get the message as such, including the signature.
[Pure](https://github.com/roblillack/pure) does, and with `--locked-blocks` it keeps you
from changing the signature by accident:

```toml
editor = "pure --locked-blocks"
editor_format = "html"      # or "markdown", the default
```

## Quoting HTML

Replying to or forwarding an HTML message quotes its HTML, and the parts of the
quote you don't edit are sent the way they were written. You can still trim the
quote, or split it to answer in between. Scripts, comments and the like are
removed, and images that are a part of the original message are replaced by their
description.

## Signatures

An account can have a signature in HTML, in plain text, or both:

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

## Attachments

In the compose view, `Tab` to the _Attach_ button and press `Enter` (or `a`) to get a
path prompt; `~` and shell-style escapes are understood. Dropping files onto the
terminal works too — Elma treats a paste as a file drop when every item in it is an
absolute path that exists, and as ordinary text otherwise. With one or more files
attached, the attachment list becomes a focus stop of its own: `Up`/`Down` select,
`Delete`/`Backspace` removes. Sending and saving a draft run in the background, so a
large upload does not freeze the UI; compose stays open and read-only until the backend
has accepted the message.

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

## Plain text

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

## From the command line

Elma can start with a new message, and be the application for `mailto:` links. See [Command
line](configuration.md#command-line).
