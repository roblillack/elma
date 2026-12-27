# Keyboard shortcuts

`?` or `F1` lists the keys of the current view, and `.` opens a menu of everything that can
be done with the selected or open message, each with its key. Pick with `Up`/`Down` and
`Enter`, or press the key. While composing, `?` is text in a field, but `F1` works
everywhere.

What is rarely needed has no key, and is at the end of that menu: it also [saves the message
as an `.eml` file](reading.md#saving-a-message), [opens it in the browser with remote
content](reading.md#viewing-a-message-in-the-browser) and [copies its text as
Markdown](reading.md#copying-a-message). In an open message, it also [lists only those of the
same sender or mailing list](reading.md#searching).

## Everywhere but while composing

These work on the selected message in the list as well as on the open one.

[Scheduled](reading.md#acting-on-messages) until you commit:

| Key | |
| --- | --- |
| `y` | Archive, or move back out of Archive. What that does depends on whether the account has [folders or labels](reading.md#folders-and-labels) |
| `d`, `#`, `Delete`, `Backspace` | Delete, or move back out of Trash |
| `!` | Move to Spam, or back out of it |
| `m` | Move to any folder: type part of its name to narrow the list, and press `Enter` |
| `Ctrl+Y`, `Ctrl+D` | Archive or delete the whole [thread](reading.md#threads) |
| `Ctrl+U` | Take that back or, if nothing is scheduled, mark the thread as read or unread |
| `$` | Commit everything that is scheduled. What fails stays scheduled, and Elma offers to try it again |

Applied right away:

| Key | |
| --- | --- |
| `s` | Star or unstar. In the list, `S` does the same |
| `+`, `=` | Mark as important |
| `-` | Mark as not important |
| `l` | Add or remove [labels](reading.md#labels). Removing that of the open folder is scheduled |
| `o` | [View the message in the browser](reading.md#viewing-a-message-in-the-browser) |
| `O` | Open the message, or the folder if there is none, in the [web interface](reading.md#viewing-a-message-in-the-browser) of the account |
| `\|` | [Pipe the message to a command](reading.md#piping-a-message-to-a-command) |

Writing:

| Key | |
| --- | --- |
| `c` | Compose a new message |
| `r` | Reply |
| `a` | Reply to all |
| `f` | Forward |

Getting around:

| Key | |
| --- | --- |
| `Ctrl+N`, `Ctrl+P` | Go to the next or previous thread |
| `g` | [Go to a mailbox](#going-to-a-mailbox) |
| `G` | Go to another account |
| `.` | Show everything to do with the message |
| `?`, `F1` | Show the help |
| `Ctrl+Q` | Quit |

## In the message list

| Key | |
| --- | --- |
| `Up`/`Down`, `k`/`j` | Select the previous or next message |
| `Page Up`/`Page Down` | Move by a page |
| `Home`/`End` | Go to the first or last message |
| `Enter`, `Right` | Open the message. On a draft, `Enter` edits it |
| `u` | Take back what is scheduled or, if nothing is, mark as read or unread |
| `t` | Show [threads](reading.md#threads), or messages as they arrived |
| `:`, `;` | Fold or unfold the thread |
| `/` | [Search](reading.md#searching) |
| `F5`, `Ctrl+R` | Refresh the mailbox |

While searching:

| Key | |
| --- | --- |
| `Tab` | Have the server search the folder, or all of them, or just filter the list |
| `Ctrl+F` | Search for messages from the sender of the selected one |
| `Ctrl+L` | Search for messages from its mailing list |
| `Enter` | Go back to the list and keep the search |
| `Esc` | End the search |

## In an open message

| Key | |
| --- | --- |
| `Up`/`Down` | Scroll by a line |
| `Page Up`/`Page Down`, `Shift+Space`/`Space` | Scroll by a page |
| `j`/`k` | Open the next or previous message |
| `n`/`p` | The same, within the [thread](reading.md#threads), also if the list does not show threads or during a search |
| `h` | Show all headers, or just the usual ones |
| `u` | Show the raw HTML, or the formatted text |
| `v` | Show the [parts of the message](reading.md#the-parts-of-a-message) one by one, such as the plain text next to the HTML |
| `S` | [Save or open an attachment](reading.md#attachments) |
| `Tab`/`Shift+Tab` | Highlight the next or previous [link](reading.md#links) |
| `L` | [List the links](reading.md#links), to open or copy one |
| `U` | [Unsubscribe](reading.md#unsubscribing) from the mailing list |
| `Esc`, `q`, `Left` | Close the message |

While a link is highlighted:

| Key | |
| --- | --- |
| `Enter` | Open the link |
| `c` | Copy its address |
| `Esc` | Stop highlighting it |

Scheduling an action opens the next message.

## Going to a mailbox

| Key | |
| --- | --- |
| `g` `i` | Inbox |
| `g` `a` | Archive, or _All Mail_ on [accounts with labels](reading.md#folders-and-labels) |
| `g` `s` | Starred |
| `g` `I` | Important |
| `g` `d` | Drafts |
| `g` `t` | Sent |
| `g` `S` | Spam |
| `g` `T` | Trash |
| `g` `f` | Any other folder or label: type part of its name to narrow the list, `Up`/`Down` to pick, `Enter` to open, `Esc` to cancel |

Going to a mailbox that is already open refreshes it if loading it had failed.

## While composing

| Key | |
| --- | --- |
| `Tab`/`Shift+Tab`, `Down`/`Up` | Go to the next or previous field |
| `Ctrl+X` | Send |
| `Ctrl+T` | Send [plain text](writing.md#plain-text) alone, or HTML with it |
| `Ctrl+R` | Switch between reply, reply to all and reply to the list |
| `Esc` | Discard the message |
| `F1` | Show the help |
| `Ctrl+Q` | Quit |

What else there is depends on where you are:

| Where | Key | |
| --- | --- | --- |
| Suggested recipients | `Up`/`Down` | Select a suggestion |
| | `Enter`, `Tab` | Take the selected one |
| | `Esc` | Hide them |
| [`PGP:` row](openpgp.md#writing) | `Space`, `Enter` | Switch the selected option |
| | `s` | Sign the message |
| | `e` | Encrypt the message |
| [Attachments](writing.md#attachments) | `Delete`, `Backspace` | Remove the selected one |
| Text of the message | `Enter`, `e` | Open it in [your editor](writing.md#the-editor) |
| | `Page Up`/`Page Down` | Scroll |
| Buttons | `Left`/`Right` | Select a button |
| | `Enter` | Press it |
| | `a` | Attach a file |
| | `e` | Open the text in your editor |
| | `d` | Save as a draft |
| | `s` | Send |
| | `c` | Discard the message |
