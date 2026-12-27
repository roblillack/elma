# Colors

Elma draws its popups — compose, the dialogs, the shortcut menus — on a surface
of their own, and which surface reads as “this window has the keys” depends on
what the terminal puts behind it. On a light terminal the focused popup is dark
and whatever it covers is light grey; on a dark terminal the focused popup is
light grey and what it covers is black. Either way the box taking your
keystrokes is the one that stands out.

Which of the two the terminal is showing is worked out at startup, by asking the
terminal for its background color (the `OSC 11` query). Terminals that do not
answer fall back to the `COLORFGBG` environment variable, and then to assuming a
dark background. Say so in the configuration to skip the question:

```toml
# "dark", "light", or "auto" to ask the terminal. Default: auto.
background = "light"
```

## Themes

| `theme` | |
| --- | --- |
| `"default"` | Used if nothing else is configured. Only uses the 16 colors of the terminal, so it follows the palette you have set up there. |
| `"mono"` | No color at all. Always used if `NO_COLOR` is set or with `--no-color`, see [below](#without-color). |
| `"catppuccin"`, `"dracula"`, `"gruvbox"`, `"nord"`, `"solarized"`, `"tokyo-night"` | The ready-made themes in [`themes/`](../themes), for terminals that use the same theme. |

All of them work on dark and on light terminals. See [what they look
like](themes.md), or try one with the demo mailbox:

```bash
cargo run -- --demo --config themes/gruvbox.toml
```

To use a theme, put its name in the configuration:

```toml
theme = "gruvbox"
```

`"dark"` and `"light"`, from before there was a `background` setting, still work and
stand for the default theme on that background.

For all but `"default"` and `"mono"`, Elma looks for a file with that name, here
`gruvbox.toml`, in these folders, and takes the first one it finds:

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

## Your own colors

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

## Without color

`--no-color` draws the whole interface in bold, faint, italics, underlining and
reverse video instead — one theme that reads on a light terminal and a dark one
alike, for monochrome terminals, for terminals whose palette you would rather
Elma left alone, and for anyone who prefers it. The bars are reverse video,
unread messages are bold, a deleted one is struck through, and the popup with
the keys is the one framed in heavy lines while whatever it covers goes faint.

The [`NO_COLOR`](https://no-color.org) environment variable does the same thing,
and does it whatever `theme` says in the configuration file: the terminal
library drops every color Elma writes under `NO_COLOR` regardless, so the
alternative would be a color theme with its colors taken away. `theme =
"mono"` asks for it permanently.
