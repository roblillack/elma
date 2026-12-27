# Themes

Without any configuration, Elma uses the [default](#default) theme, or [mono](#mono) if
`NO_COLOR` is set. Both are built in. The others are files in [`themes/`](../themes).
Try one of them with the demo mailbox:

```bash
elma --demo --config themes/gruvbox.toml
```

To keep it, copy the file to `~/.config/elma/themes/`, unless it was installed along
with Elma, and put its name in your `config.toml`:

```toml
theme = "gruvbox"
```

What the settings in the files mean is in [Your own colors](colors.md#your-own-colors).

The text and the background of the message list and of messages are those of your
terminal, so use the same theme there. Every theme works on both dark and light
terminals, and Elma picks the right colors, or those for the `background` you configure.

Some colors differ a little from the original theme, where text would be hard to read
otherwise. All pictures show the message list, a message, and a reply.

## Default

`theme = "default"`, which is what Elma uses if nothing else is configured.

It only uses the 16 colors of the terminal, so it follows the palette you have set up
there. The pictures show it with that of Tango. Which of the 16 are used for what depends
on whether the background is dark or light.

### Default on a dark terminal

| | | |
| --- | --- | --- |
| ![The message list in the default theme on a dark terminal](themes/default-dark-list.png) | ![A message with quotes and a patch in the default theme on a dark terminal](themes/default-dark-message.png) | ![A reply in the default theme on a dark terminal](themes/default-dark-reply.png) |

### Default on a light terminal

| | | |
| --- | --- | --- |
| ![The message list in the default theme on a light terminal](themes/default-light-list.png) | ![A message with quotes and a patch in the default theme on a light terminal](themes/default-light-message.png) | ![A reply in the default theme on a light terminal](themes/default-light-reply.png) |

## Mono

`theme = "mono"`, which uses no color at all, just bold, faint, italic, underlined and
reversed text.

It is always used if the [`NO_COLOR`](https://no-color.org) environment variable is set,
or with `--no-color`, whatever `theme` is configured.

### Mono on a dark terminal

| | | |
| --- | --- | --- |
| ![The message list in the mono theme on a dark terminal](themes/mono-dark-list.png) | ![A message with quotes and a patch in the mono theme on a dark terminal](themes/mono-dark-message.png) | ![A reply in the mono theme on a dark terminal](themes/mono-dark-reply.png) |

### Mono on a light terminal

| | | |
| --- | --- | --- |
| ![The message list in the mono theme on a light terminal](themes/mono-light-list.png) | ![A message with quotes and a patch in the mono theme on a light terminal](themes/mono-light-message.png) | ![A reply in the mono theme on a light terminal](themes/mono-light-reply.png) |

## Catppuccin

[`catppuccin.toml`](../themes/catppuccin.toml), based on [Catppuccin](https://catppuccin.com).

### Catppuccin Mocha

| | | |
| --- | --- | --- |
| ![The message list in Catppuccin Mocha](themes/catppuccin-dark-list.png) | ![A message with quotes and a patch in Catppuccin Mocha](themes/catppuccin-dark-message.png) | ![A reply in Catppuccin Mocha](themes/catppuccin-dark-reply.png) |

### Catppuccin Latte

| | | |
| --- | --- | --- |
| ![The message list in Catppuccin Latte](themes/catppuccin-light-list.png) | ![A message with quotes and a patch in Catppuccin Latte](themes/catppuccin-light-message.png) | ![A reply in Catppuccin Latte](themes/catppuccin-light-reply.png) |

## Dracula

[`dracula.toml`](../themes/dracula.toml), based on [Dracula](https://draculatheme.com).

### Dracula

| | | |
| --- | --- | --- |
| ![The message list in Dracula](themes/dracula-dark-list.png) | ![A message with quotes and a patch in Dracula](themes/dracula-dark-message.png) | ![A reply in Dracula](themes/dracula-dark-reply.png) |

### Alucard

| | | |
| --- | --- | --- |
| ![The message list in Alucard](themes/dracula-light-list.png) | ![A message with quotes and a patch in Alucard](themes/dracula-light-message.png) | ![A reply in Alucard](themes/dracula-light-reply.png) |

## Gruvbox

[`gruvbox.toml`](../themes/gruvbox.toml), based on [Gruvbox](https://github.com/morhetz/gruvbox).

### Gruvbox Dark

| | | |
| --- | --- | --- |
| ![The message list in Gruvbox Dark](themes/gruvbox-dark-list.png) | ![A message with quotes and a patch in Gruvbox Dark](themes/gruvbox-dark-message.png) | ![A reply in Gruvbox Dark](themes/gruvbox-dark-reply.png) |

### Gruvbox Light

| | | |
| --- | --- | --- |
| ![The message list in Gruvbox Light](themes/gruvbox-light-list.png) | ![A message with quotes and a patch in Gruvbox Light](themes/gruvbox-light-message.png) | ![A reply in Gruvbox Light](themes/gruvbox-light-reply.png) |

## Nord

[`nord.toml`](../themes/nord.toml), based on [Nord](https://www.nordtheme.com).

### Polar Night

| | | |
| --- | --- | --- |
| ![The message list in Polar Night](themes/nord-dark-list.png) | ![A message with quotes and a patch in Polar Night](themes/nord-dark-message.png) | ![A reply in Polar Night](themes/nord-dark-reply.png) |

### Snow Storm

| | | |
| --- | --- | --- |
| ![The message list in Snow Storm](themes/nord-light-list.png) | ![A message with quotes and a patch in Snow Storm](themes/nord-light-message.png) | ![A reply in Snow Storm](themes/nord-light-reply.png) |

## Solarized

[`solarized.toml`](../themes/solarized.toml), based on [Solarized](https://ethanschoonover.com/solarized/).

### Solarized Dark

| | | |
| --- | --- | --- |
| ![The message list in Solarized Dark](themes/solarized-dark-list.png) | ![A message with quotes and a patch in Solarized Dark](themes/solarized-dark-message.png) | ![A reply in Solarized Dark](themes/solarized-dark-reply.png) |

### Solarized Light

| | | |
| --- | --- | --- |
| ![The message list in Solarized Light](themes/solarized-light-list.png) | ![A message with quotes and a patch in Solarized Light](themes/solarized-light-message.png) | ![A reply in Solarized Light](themes/solarized-light-reply.png) |

## Tokyo Night

[`tokyo-night.toml`](../themes/tokyo-night.toml), based on [Tokyo Night](https://github.com/folke/tokyonight.nvim).

### Night

| | | |
| --- | --- | --- |
| ![The message list in Tokyo Night](themes/tokyo-night-dark-list.png) | ![A message with quotes and a patch in Tokyo Night](themes/tokyo-night-dark-message.png) | ![A reply in Tokyo Night](themes/tokyo-night-dark-reply.png) |

### Day

| | | |
| --- | --- | --- |
| ![The message list in Tokyo Night Day](themes/tokyo-night-light-list.png) | ![A message with quotes and a patch in Tokyo Night Day](themes/tokyo-night-light-message.png) | ![A reply in Tokyo Night Day](themes/tokyo-night-light-reply.png) |
