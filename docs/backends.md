# Accounts and backends

Every account is an `[[accounts]]` table in the [configuration](configuration.md), and
there can be any number of them. Its `backend` says how Elma talks to the server:

- `gmail`: Gmail, via IMAP and SMTP.
- `jmap`: any JMAP server, such as Fastmail.
- `imap`: any other IMAP and SMTP server.
- `demo`: made-up messages to try out Elma, without network access. New ones arrive
  every few seconds.

`G` switches between accounts.

## Which backend to use

IMAP works with nearly every server, but it only knows folders of messages. Where
there is something better, Elma can do more:

| | `gmail` | `jmap` | `imap` |
| --- | --- | --- | --- |
| [Threads](reading.md#threads) in an open message | across folders | across folders | in the open folder |
| Archive, Sent, Trash and so on | known | named by the server | named by the server, or guessed |
| [Search](reading.md#searching) on the server | with Gmail's search operators | full text | full text, slow on some servers |
| [Search](reading.md#searching) in all folders | yes | yes | no, one folder at a time |
| [Labels](reading.md#folders-and-labels) | yes | the other folders a message is in | no |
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

## All accounts

`name` is what the account is called within Elma. For mail to go out under your
own name, and not just your address, set `display_name` on a `gmail` or `imap`
account:

```toml
display_name = "Ada Lovelace"
```

A JMAP account uses the name set on the server.

An account can have a [signature](writing.md#signatures) as well.

`type` is accepted as a spelling of `backend`, and `username` as a spelling of `email`.

An account that is not configured properly is listed all the same. Opening it
shows what is wrong; the other accounts are not affected.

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

## Gmail accounts

Gmail needs an [app password](https://support.google.com/accounts/answer/185833), as it
does not accept your usual one here:

```toml
[[accounts]]
name = "Private"
backend = "gmail"
email = "user@gmail.com"
password = "app-specific-password"
```

## IMAP accounts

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

## JMAP accounts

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

`O` opens the message at hand in the web interface, or the folder if there is none.
Where that is comes with Elma for Fastmail; for any other server, say so in the account:

```toml
web_message_url = "https://webmail.example.com/mail/{folder_id}/{thread_id}"
web_folder_url = "https://webmail.example.com/mail/{folder_id}"
```

`{folder}` stands for the name of the folder and `{folder_id}` for its JMAP id.
An address of a message can also have `{email_id}` and `{thread_id}`, which are
JMAP ids, and `{message_id}`, which is the `Message-ID` header.

### Signing in through the browser

An account that signs in through the browser and has never done so is signed in
when Elma starts, before the interface comes up. To sign in again -- after the
sign-in was revoked, say -- run:

```console
$ elma --login Fastmail
```

Either way, this runs the whole OAuth flow on your machine — there is no server of
Elma's in the middle, and the token never passes through one:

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

### Fastmail and app-specific passwords

Fastmail's app-specific passwords cover IMAP, POP, SMTP, CalDAV and CardDAV, but
**not** JMAP: its JMAP endpoints answer any Basic credential with `401 Invalid
Authorization header, not bearer`, and advertise bearer tokens as the only method
they accept. So a Fastmail account over JMAP either signs in through the browser
(above) or uses an API token, and Elma says as much at startup rather than
letting the login fail later. An app-specific password is still the credential to
use for Fastmail over IMAP, with an `imap` account.

## Server certificates

Every backend accepts what your operating system trusts. A CA that you or your
administrator installed works for all accounts, be it an internal one or that of
a proxy which inspects TLS.

`jmap` also accepts the Mozilla root list compiled into the binary, so it still
trusts a public CA that you have removed from your system. `gmail` and `imap` do
not.
