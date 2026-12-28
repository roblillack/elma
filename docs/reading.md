# Reading and organizing mail

All keys are listed in [Keyboard shortcuts](keys.md).

## Acting on messages

Elma differentiates between two different types of actions on messages:

- Immediate actions: These simple actions are applied to the message right away. For
  example, starring or unstarring a message is an immediate action. Actions like these can
  usually easily be undone by performing the opposite action (e.g., unstarring a starred
  message) if you notice a mistake.

- Scheduled actions: These actions are marked for later application. For example, when you
  delete a message, it is marked for deletion but not removed from the list until you commit
  all the scheduled changes (by pressing `$`). This allows you to quickly go through a large
  amount of messages and review and modify your scheduled actions before they are finalized.

  Scheduled actions (`d`, `y`, `!`) are **idempotent**: pressing the same key on
  a message that is already scheduled for that action is a no-op — it keeps the
  action and advances to the next message. This means you can sweep through a
  list pressing `d` repeatedly without accidentally undeleting a message you
  marked earlier. To undo a scheduled action, press `u` — this removes the
  pending action, restores the message's original status, and advances to the
  next message.

### Archive, Spam and Trash

In these folders, the key that moves messages there takes them back to the inbox instead:
`y` in Archive, `!` in Spam, and `d` in Trash. In _All Mail_, `y` only does so for what is
not in the inbox. `u` takes that back, too, and the message stays where it is.

### Folders and labels

A message is either in one folder at a time, or it can be in several, which makes them
labels:

- `gmail` accounts have labels, and so has an `imap` account on a Gmail server.
- `jmap` accounts have labels if the server allows a message to be in more than one folder
  (`maxMailboxesPerEmail`).
- `imap` accounts have folders.

It makes a difference for what happens to a message that you archive with `y` or move with
`m`:

| | With folders | With labels |
| --- | --- | --- |
| Archive, in the Inbox | goes to Archive | leaves the Inbox, keeps its labels |
| Archive, in a folder of your own or Sent | goes to Archive | leaves the Inbox if it is there, and stays listed |
| Archive, in Starred or All Mail | goes to Archive, and stays listed | leaves the Inbox if it is there, and stays listed |
| Move, in the Inbox, a folder of your own or Sent | goes to the other folder | gets the new label instead of that of the open folder |
| Move, in Starred, All Mail or the results of a search | goes to the other folder | gets the new label, and leaves the Inbox |
| Archive or move, in Trash or Spam | goes to the other folder | leaves Trash or Spam |
| Delete or report as spam | goes to Trash or Spam | goes to Trash or Spam, and loses its labels |

With labels, a message has been archived if it is not in the Inbox. The archive is _All
Mail_ then, which has everything except for spam and trash, and is what `g` `a` opens. JMAP
servers also have an Archive folder for messages without any label. It is in the list of
`g` `f`.

On Gmail, what you have sent always stays in Sent.

### Labels

`l` adds labels to a message and removes them. `Tab` toggles the highlighted label, and
`Enter` does so and closes the list. A name that is not in the list can be created as a new
label, with `/` to put it below another one.

All of this happens right away, except for removing the label of the open folder: that takes
the message out of the folder, so it is scheduled like a move.

Labels are the folders of your own, on accounts that [have them](#folders-and-labels). On
JMAP accounts, a message that loses the last folder it is in goes to the Archive.

## Message flags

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
   - `○`: Marked as important
   - `⊛`: Marked as important and starred
3. Reply/forward state:
   - ` `: No reply/forward
   - `↩`: This message has been replied to
   - `→`: This message has been forwarded
   - `⇄`: This message has been both replied to and forwarded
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

## Threads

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

An open message that is part of a thread shows a small map of it next to the headers:
what the message answers, the answers to it, and the other answers next to it. Unread
ones stand out. `+3 more` in the frame says how many messages are left out: at the top
those before the open one, at the bottom those after it. Click a message to open it.

In a window of 108 columns or more, the map is next to the text, below the
headers. It takes the room there is, up to 40 columns, and grows as far down as
the thread needs. In a narrower one, it is only as high as the headers, and left
out if there is no room next to them. It never covers any text. If a thread is too
deep for the width of the map, its tree is drawn narrower, and `…` stands for the
levels that still do not fit.

With a `gmail` or `jmap` account, the map and `n` / `p` also cover the messages of the
thread that are in other folders, such as your own answers and what has been archived.
They are looked up when you open a message and are dimmed in the map. Drafts, spam and
what is in the trash are left out. You can read, answer and forward such a message, but
to star, move or delete it, go to its folder. See [Which backend to
use](backends.md#which-backend-to-use) for why `imap` accounts do not have this.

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

## Searching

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

## The status bar

The bar at the bottom of an open message says where you are:

```
Inbox 12/340 • ↩ • 2 scheduled      text/html (2 of 2) • 17K • 3 attachments • Line 53-94/220 (29%)
```

- The place of the message in the list. While searching, it is `Match 3/12`. A message of
  the thread that is in another folder is _read only_: it can be answered, but not moved
  or marked.
- Its [flags](#message-flags), and how many actions are scheduled in the whole mailbox.
- Its place in the [thread](#threads), if there is no room for the map.
- `raw`, if `u` has been pressed.
- The type of the part at the top of the screen, and which part of the message that is.
- The size of the message, and the number of attachments. Images that are part of the text
  do not count.
- The lines that are on screen. Headers that stay in place do not count.

In a narrow window, the less important of these are left out. The address of a highlighted
[link](#links) takes the place of what is at the left. So do messages about what you just
did, until you press the next key.

## The parts of a message

Many messages have the same text twice, as HTML and as plain text, and Elma shows the HTML.
`v` shows the plain text instead, and pressing it again goes back. If there are more parts,
`v` goes through all of them, one at a time, before it is back at the message as usual.

`u` shows the source of whatever is open. Attachments are not part of this: see below.

## Attachments

Messages that carry attachments are marked with `@` in the message list (see [Message
flags](#message-flags)); opening one lists them below the text with their type and size.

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

## Quotes and patches

In plain text messages, every level of quotes has a color of its own. Patches are
recognized as well, also within quotes and with answers in between: added and
removed lines, the `@@` lines, and the names of the files stand out. Elma goes by
the number of lines a patch says it has, so other text that starts with `+` or `-`
is left alone. Without color, bold, faint, italic, and underlined text take over.

## Signatures

Signatures are dimmed in open messages, also those within quotes. In plain text,
one starts below a line that consists of `-- `
([RFC 3676](https://www.rfc-editor.org/rfc/rfc3676#section-4.3)). In HTML, Elma
knows the elements that Gmail, Outlook, Apple Mail, Thunderbird, Proton Mail,
Zoho, Zimbra, Evolution, and some others put around theirs. The raw view (`u`)
shows everything as it is.

## Invitations

An invitation (`text/calendar`) is shown in a box with its time, in your time zone, its
place and its participants. A large green check mark, red cross or yellow question mark
says that it was accepted, declined or tentatively accepted: by you, or in a reply by its
sender.

## Links

Links are underlined. `Tab` and `Shift+Tab` in an open message go through them, starting
with those on the screen. The status bar shows where the highlighted one leads. `Enter`
opens it in the browser or, if it is an email address, starts a message to it. `c` copies
its address, and `Esc` removes the highlight.

`L` lists all links, with the full address of the selected one. `Enter` and `c` do the same
there.

## Unsubscribing

`U` in an open message unsubscribes from the mailing list it came over, if its
`List-Unsubscribe` header says how: with a single request (RFC 8058), by mail, or on a
page in the browser. Elma asks first, naming where the request goes.

## Viewing a message in the browser

`o` opens the HTML of a message in the browser, for messages that depend on their
layout or on images. Images that are part of the message are shown. Scripts never
run, and nothing is loaded from the internet, since that can tell the sender that
you have read the message. *View with remote content* in the menu (`.`) allows
remote images, fonts and style sheets for this one time, after asking.

The page is a file only you can read. It is removed when Elma exits.

`O` opens the message in the web interface of its account instead, or the current folder
if there is no message. This works for Gmail, for Fastmail, and for [other JMAP
servers](backends.md#jmap-accounts) whose addresses are configured.

## Copying a message

*Copy as Markdown* in the menu (`.`) copies the text of the open message, with its
links and formatting and without the line breaks of the terminal. Plain text is copied as
it is.

Elma uses the `OSC 52` escape sequence for that and for links, which also works over SSH if
your terminal supports it. In case it does not, `wl-copy`, `xclip`, `xsel` or
`pbcopy` get the text as well, if they are installed and you are not connected
over SSH. In tmux, `tmux load-buffer -w` passes it on to the terminal.

## Saving a message

*Save as an .eml file* in the menu (`.`) saves the original message with all of its
headers and attachments. The file has exactly the bytes the server has, so signatures
stay valid and `git am` can apply a patch. It is named after the subject and goes to the
download folder unless you type another path. If you enter a folder, the file is created
in there, and an existing file is never overwritten.

## Piping a message to a command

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
