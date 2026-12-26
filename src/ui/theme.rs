//! Every colour the client draws with, resolved against the terminal's own
//! background, against whether a popup is the one taking keys -- and against
//! whether the user wants colour at all.
//!
//! The message list is painted straight onto the terminal's background, but a
//! popup needs a surface of its own -- and which surface reads as "this window
//! has focus" depends on what the terminal puts behind it.  On a light terminal
//! the focused popup is the dark one; on a dark terminal it is the light one.
//! Whatever the popup covers takes the tone closest to the terminal's own, so it
//! recedes without disappearing:
//!
//! ```text
//!            focused              covered
//!   light    INK (black)          PAPER (light grey)
//!   dark     PAPER (light grey)   SLATE (dark grey)
//!   mono     heavy frame          faint, in a light frame
//! ```
//!
//! Every colour a popup uses comes out of its [`Surface`] rather than being
//! named at the call site, because a palette that reads on black -- bright
//! yellow key hints, cyan labels -- washes out on light grey, and the other way
//! round.  The accents are Tango's, the same palette the snapshot terminals are
//! built from (see [`crate::test_harness::TerminalTheme`]): its bright variants
//! on the dark surfaces, its dark ones on the light surface.
//!
//! [`Theme::Mono`] is the same interface with the colour taken out.  It says
//! everything the other two say in weight instead -- bold, faint, italics,
//! reverse video, a heavier frame -- which is what a terminal without colour
//! has, and which reads the same on either background:
//!
//! ```text
//!   role                 coloured                     monochrome
//!   ordinary text        the surface's own            the terminal's own
//!   a dialog's name      blue, bold                   bold
//!   a field's label      cyan or teal, bold           bold
//!   a key, an error      red, bold                    bold
//!   help, a placeholder  grey                         faint
//!   a selected row       the accent, behind the text  reverse video
//!   a focused field      a darker background          underlined
//!   a header's name      cyan or teal                 italics
//!   parts, attachments   cyan or teal                 faint
//!   the action bar       grey, along the top          reverse video
//!   a covered popup      a background nearer the      faint, and framed in
//!                        terminal's own               light rather than heavy
//! ```
//!
//! The colours of the other two can be configured: [`Colors`] is what they are,
//! and [`DEFAULT_COLORS`] what they are unless told otherwise.

use std::borrow::Cow;

use anyhow::{Context, Result, bail};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::BorderType;
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use super::DisplayLabelKind;
use crate::app::ProgressMode;
use crate::calendar::Answer;
use crate::model::MessageStatus;
use crate::plaintext::Kind;

/// Which of its palettes the client draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeKind {
    Dark,
    Light,
    /// No colour at all, for `NO_COLOR`, `--no-color`, and terminals that have
    /// none to give.
    Mono,
}

impl ThemeKind {
    /// The one for a background of this colour, by its perceived brightness
    /// (ITU-R BT.709).
    pub fn for_rgb((r, g, b): (u8, u8, u8)) -> Self {
        let luminance = 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
        if luminance >= 128.0 {
            Self::Light
        } else {
            Self::Dark
        }
    }

    /// The one for a background from the 256 colours of a terminal.  What the
    /// first 16 look like is up to the terminal, so go by what is common.
    pub fn for_index(index: u8) -> Self {
        let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
        match index {
            0..=6 | 8 => Self::Dark,
            7 | 9..=15 => Self::Light,
            16..=231 => {
                let cube = index - 16;
                Self::for_rgb((level(cube / 36), level(cube / 6 % 6), level(cube % 6)))
            }
            232..=255 => {
                let gray = 8 + 10 * (index - 232);
                Self::for_rgb((gray, gray, gray))
            }
        }
    }
}

/// What the client draws with: one of its palettes, in the configured colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    kind: ThemeKind,
    colors: &'static Colors,
}

/// In the default colours.
impl From<ThemeKind> for Theme {
    fn from(kind: ThemeKind) -> Self {
        Self::new(kind, &DEFAULT_COLORS)
    }
}

/// Where a popup sits in the stack: the one keys go to, or one covered by it.
///
/// The search popup is [`Focus::Covered`] whenever it is drawn, since it is the
/// resting state of a search the user has already confirmed -- what it shows is
/// a filter still in force, not a window to type into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Focused,
    Covered,
}

/// Everything that can be configured in the `[colors]` section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Colors {
    /// On a dark terminal.
    dark: Scheme,
    /// On a light one.
    light: Scheme,
}

/// The colours for one of the terminal's two backgrounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scheme {
    /// The bar along the top of the client and the one along the bottom, and the
    /// selected message while a popup has the keys.
    bar_fg: Color,
    bar_bg: Color,
    /// The selected message.  Reverse video if there is neither.
    selection_fg: Option<Color>,
    selection_bg: Option<Color>,
    unread: Color,
    /// A message that has been archived or moved.
    archived: Color,
    spam: Color,
    /// The `[Work]`, `[Invoices]` chips the user names.
    label_fg: Color,
    label_bg: Color,
    /// The `[Inbox]`, `[Sent]`, `[Trash]` ones the server names itself, and the
    /// entry of the action bar whose key was just pressed.
    special_label_fg: Color,
    special_label_bg: Color,
    /// Something wrong with a message, and the progress of a write.
    alert_fg: Color,
    alert_bg: Color,
    /// Behind the headers of a message, and their text.
    header_fg: Color,
    header_bg: Color,
    /// The names of the headers.
    header_name: Color,
    /// What a message consists of, listed below its text.
    details: Color,
    /// Secondary text drawn straight onto the terminal's own background rather
    /// than onto a popup: the search prompt's hint.
    muted: Color,
    /// A signature in an open message.  Dimmed if there is none.
    signature: Option<Color>,
    /// Quotes in a plain text, one per level, starting over after the last.
    quotes: Cow<'static, [Color]>,
    /// The lines of a patch.
    added: Color,
    removed: Color,
    hunk: Color,
    /// In formatted text.
    pub link: Color,
    pub code: Color,
    pub code_bg: Color,
    /// The popup taking keys.
    focused: Palette,
    /// A popup covered by it, the search popup, and boxes next to or within the
    /// text of a message.
    covered: Palette,
}

/// The colours of one popup surface: a background and everything that has to
/// read on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Palette {
    /// What the popup fills its area with.
    pub bg: Color,
    /// Ordinary text: values, prose, whatever carries no meaning of its own.
    pub fg: Color,
    /// The frame around the popup -- a step back from `fg`, so the box reads as
    /// a container rather than as more text.
    pub border: Color,
    /// The name of a dialog, in the top of its frame.  See [`Surface::title`].
    pub title: Color,
    /// Field labels inside a dialog: `To:`, `Folder:`, `Attachments (3):`.
    pub label: Color,
    /// Keys the user can press, and errors.
    pub key: Color,
    /// The value of whichever field has focus, and a warning that is not yet an
    /// error.
    pub warning: Color,
    /// Something that was agreed to.
    pub accepted: Color,
    /// Something still open.  Only for large marks: on a light surface, a yellow
    /// that looks like one is too pale for text.
    pub tentative: Color,
    /// Placeholders and help text: present, but not competing with `fg`.
    pub muted: Color,
    /// Behind the text field that has focus, so the caret sits in a lit row.
    pub field_bg: Color,
    /// The selected row of a list, or a button with focus.
    pub selection_fg: Color,
    pub selection_bg: Color,
}

/// How one popup is drawn: with a palette of its own, or without colour at all.
///
/// The monochrome surface carries only its place in the stack, because without
/// colour that is the whole of what separates the popup taking keys from the
/// one underneath it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Colour(Palette),
    Mono(Focus),
}

/// Focused on a light terminal: white on black, framed in light grey.
const INK: Palette = Palette {
    bg: Color::Black,
    fg: Color::White,
    border: Color::Rgb(211, 211, 211),
    label: Color::Cyan,
    title: Color::LightBlue,
    warning: Color::Yellow,
    // Tango's bright scarlet.  The normal one is dark enough against black that
    // a lit key reads as a smudge.
    key: Color::LightRed,
    accepted: Color::LightGreen,
    tentative: Color::Yellow,
    // Tango Aluminium 4.  Brighter than the DarkGray placeholders used to be,
    // which on black were barely there.
    muted: Color::Rgb(136, 138, 133),
    field_bg: Color::DarkGray,
    selection_bg: Color::Cyan,
    selection_fg: Color::Black,
};

/// Covered on a light terminal, focused on a dark one: black on light grey.
///
/// The background is the action bar's, so the search popup -- which is drawn on
/// this surface in both themes -- goes on matching the bar it belongs to.
const PAPER: Palette = Palette {
    bg: Color::Rgb(211, 211, 211),
    fg: Color::Black,
    border: Color::Rgb(105, 105, 105),
    label: Color::Rgb(0, 92, 94),
    // Tango Sky Blue 3 and Chocolate 3: the dark ends of the palette, which are
    // the only ones that hold up against a light grey.
    title: Color::Rgb(32, 74, 135),
    warning: Color::Rgb(143, 89, 2),
    key: Color::Rgb(164, 0, 0),
    // Tango Chameleon 3.
    accepted: Color::Rgb(78, 154, 6),
    // Tango Butter 3.
    tentative: Color::Rgb(196, 160, 0),
    muted: Color::Rgb(85, 87, 83),
    field_bg: Color::Rgb(186, 189, 182),
    selection_bg: Color::Rgb(0, 92, 94),
    selection_fg: Color::Rgb(238, 238, 236),
};

/// Covered on a dark terminal: light grey on dark grey.
///
/// Lighter than any Tango dark background, so the box still reads as a box
/// against the terminal it is drawn on.
const SLATE: Palette = Palette {
    bg: Color::Rgb(72, 72, 72),
    fg: Color::Rgb(238, 238, 236),
    border: Color::Rgb(136, 138, 133),
    label: Color::LightCyan,
    title: Color::LightBlue,
    warning: Color::LightYellow,
    key: Color::LightRed,
    accepted: Color::LightGreen,
    tentative: Color::LightYellow,
    muted: Color::Rgb(186, 189, 182),
    field_bg: Color::Rgb(95, 95, 95),
    selection_bg: Color::Cyan,
    selection_fg: Color::Black,
};

/// What the client draws with unless the configuration says otherwise.
pub static DEFAULT_COLORS: Colors = Colors {
    dark: Scheme {
        bar_fg: Color::Rgb(105, 105, 105),
        bar_bg: Color::Rgb(211, 211, 211),
        selection_fg: None,
        selection_bg: None,
        unread: Color::Red,
        // Dark enough to read on either terminal.
        archived: Color::Rgb(0, 139, 139),
        spam: Color::Magenta,
        label_fg: Color::Black,
        label_bg: Color::Rgb(224, 224, 224),
        special_label_fg: Color::White,
        special_label_bg: Color::Rgb(64, 64, 64),
        alert_fg: Color::White,
        alert_bg: Color::Red,
        // The grey next to the terminal's own background.  From its sixteen
        // colours, so that it follows the user's palette.
        header_fg: Color::White,
        header_bg: Color::DarkGray,
        header_name: Color::LightCyan,
        details: Color::LightCyan,
        // Tango Aluminium 4, the one grey that keeps its distance from both of
        // the terminal's backgrounds.
        muted: Color::Rgb(136, 138, 133),
        signature: None,
        // Red and green are left to patches.
        quotes: Cow::Borrowed(&[Color::LightBlue, Color::LightYellow, Color::LightMagenta]),
        added: Color::LightGreen,
        removed: Color::LightRed,
        hunk: Color::LightCyan,
        link: Color::LightBlue,
        code: Color::LightMagenta,
        code_bg: Color::Indexed(236),
        focused: PAPER,
        covered: SLATE,
    },
    light: Scheme {
        bar_fg: Color::Rgb(105, 105, 105),
        bar_bg: Color::Rgb(211, 211, 211),
        selection_fg: None,
        selection_bg: None,
        unread: Color::Red,
        // Dark enough to read on either terminal.
        archived: Color::Rgb(0, 139, 139),
        spam: Color::Magenta,
        label_fg: Color::Black,
        label_bg: Color::Rgb(224, 224, 224),
        special_label_fg: Color::White,
        special_label_bg: Color::Rgb(64, 64, 64),
        alert_fg: Color::White,
        alert_bg: Color::Red,
        header_fg: Color::Black,
        header_bg: Color::Gray,
        header_name: PAPER.label,
        details: PAPER.label,
        // Tango Aluminium 4, the one grey that keeps its distance from both of
        // the terminal's backgrounds.
        muted: Color::Rgb(136, 138, 133),
        // Dimming leaves too little contrast on a light background.
        signature: Some(Color::DarkGray),
        // Tango Sky Blue 3, Chocolate 3, and Plum 3.
        quotes: Cow::Borrowed(&[
            Color::Rgb(32, 74, 135),
            Color::Rgb(143, 89, 2),
            Color::Rgb(92, 53, 102),
        ]),
        // Darker than any green of Tango's, for text.
        added: Color::Rgb(40, 100, 0),
        removed: PAPER.key,
        hunk: PAPER.label,
        link: Color::Blue,
        code: Color::Magenta,
        code_bg: Color::Indexed(255),
        focused: INK,
        covered: PAPER,
    },
};

impl Colors {
    /// These ones with what a `[colors]` section changes about them.
    pub fn with(&self, settings: &Table) -> Result<Self> {
        let mut colors = Table::try_from(self)?;
        merge(&mut colors, settings)?;
        Ok(colors.try_into()?)
    }
}

/// Put `settings` in the place of what `colors` has under the same names.
fn merge(colors: &mut Table, settings: &Table) -> Result<()> {
    for (name, setting) in settings {
        match (colors.get_mut(name), setting) {
            (Some(Value::Table(colors)), Value::Table(settings)) => merge(colors, settings),
            _ => {
                colors.insert(name.clone(), setting.clone());
                check(setting)
            }
        }
        .with_context(|| format!("in \"{name}\""))?;
    }
    Ok(())
}

/// Say which of the colors in `setting` is none.
fn check(setting: &Value) -> Result<()> {
    match setting {
        Value::String(color) => match color.parse::<Color>() {
            Ok(_) => Ok(()),
            Err(_) => bail!(
                "\"{color}\" is not a color: expected a name like \"light-blue\", \
                 a number up to \"255\", or \"#rrggbb\""
            ),
        },
        Value::Array(colors) => colors.iter().try_for_each(check),
        // Reported for what is expected in its place.
        _ => Ok(()),
    }
}

impl Theme {
    pub const fn new(kind: ThemeKind, colors: &'static Colors) -> Self {
        Self { kind, colors }
    }

    pub fn kind(self) -> ThemeKind {
        self.kind
    }

    /// The colours to draw with, if there are to be any.
    pub const fn scheme(self) -> Option<&'static Scheme> {
        match self.kind {
            ThemeKind::Dark => Some(&self.colors.dark),
            ThemeKind::Light => Some(&self.colors.light),
            ThemeKind::Mono => None,
        }
    }

    /// The theme for text on a popup, which has a background of its own.
    pub fn on(self, surface: Surface) -> Self {
        let kind = match surface {
            Surface::Mono(_) => ThemeKind::Mono,
            Surface::Colour(palette) => match palette.bg {
                Color::Reset => self.kind,
                Color::Rgb(r, g, b) => ThemeKind::for_rgb((r, g, b)),
                Color::Indexed(index) => ThemeKind::for_index(index),
                Color::Black
                | Color::Red
                | Color::Green
                | Color::Yellow
                | Color::Blue
                | Color::Magenta
                | Color::Cyan
                | Color::DarkGray => ThemeKind::Dark,
                _ => ThemeKind::Light,
            },
        };
        Self { kind, ..self }
    }

    /// Text that is quoted `depth` times, starting at one.
    pub fn quote_style(self, depth: usize) -> Style {
        let level = depth.saturating_sub(1);
        let style = Style::new();
        match self.scheme() {
            Some(scheme) if scheme.quotes.is_empty() => style,
            Some(scheme) => style.fg(scheme.quotes[level % scheme.quotes.len()]),
            None if level.is_multiple_of(2) => style.add_modifier(Modifier::ITALIC),
            None => style.add_modifier(Modifier::ITALIC | Modifier::DIM),
        }
    }

    /// A line of a patch, unless it looks like the text around it.
    pub fn patch_style(self, kind: Kind) -> Option<Style> {
        let style = Style::new();
        let style = match (kind, self.scheme()) {
            (Kind::Text | Kind::Signature | Kind::Context, _) => return None,
            (Kind::FileHeader, Some(_)) => style.add_modifier(Modifier::BOLD),
            (Kind::FileHeader, None) => style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            (Kind::HunkHeader, Some(scheme)) => style.fg(scheme.hunk),
            (Kind::HunkHeader, None) => style.add_modifier(Modifier::UNDERLINED),
            (Kind::Added, Some(scheme)) => style.fg(scheme.added),
            (Kind::Added, None) => style.add_modifier(Modifier::BOLD),
            (Kind::Removed, Some(scheme)) => style.fg(scheme.removed),
            (Kind::Removed, None) => style.add_modifier(Modifier::DIM),
        };
        Some(style)
    }

    /// A signature in an open message.
    pub fn signature_style(self) -> Style {
        match self.scheme() {
            Some(Scheme {
                signature: Some(color),
                ..
            }) => Style::new().fg(*color),
            Some(_) => Style::new().fg(Color::Gray).add_modifier(Modifier::DIM),
            None => Style::new().add_modifier(Modifier::DIM),
        }
    }

    /// The surface a popup in `focus` is drawn on.
    pub const fn surface(self, focus: Focus) -> Surface {
        match (self.scheme(), focus) {
            (Some(scheme), Focus::Focused) => Surface::Colour(scheme.focused),
            (Some(scheme), Focus::Covered) => Surface::Colour(scheme.covered),
            (None, focus) => Surface::Mono(focus),
        }
    }

    /// The surface of the popup taking keys.
    pub const fn focused(self) -> Surface {
        self.surface(Focus::Focused)
    }

    /// The surface of a popup something else is covering.
    pub const fn covered(self) -> Surface {
        self.surface(Focus::Covered)
    }

    /// The surface of a box within the text of a message: near the terminal's
    /// own background, as it is for reading and takes no keys.
    pub const fn card(self) -> Surface {
        match self.kind {
            // The covered one would be faint.
            ThemeKind::Mono => self.focused(),
            ThemeKind::Dark | ThemeKind::Light => self.covered(),
        }
    }

    /// The surface the headers of a message are drawn on.
    pub const fn header(self) -> Surface {
        match self.scheme() {
            Some(scheme) => Surface::Colour(Palette {
                fg: scheme.header_fg,
                bg: scheme.header_bg,
                ..scheme.covered
            }),
            None => self.focused(),
        }
    }

    /// A row of the headers of a message.  Without colour, a rule under the
    /// `last` one is what sets them apart.
    pub fn header_style(self, last: bool) -> Style {
        let style = self.header().style();
        if self.scheme().is_none() && last {
            style.add_modifier(Modifier::UNDERLINED)
        } else {
            style
        }
    }

    /// The name of a header.
    pub fn header_name_style(self) -> Style {
        match self.scheme() {
            Some(scheme) => Style::new().fg(scheme.header_name),
            // Bold is for the names of people.
            None => Style::new().add_modifier(Modifier::ITALIC),
        }
    }

    /// The parts and attachments of a message, listed below its text.
    pub fn details_style(self) -> Style {
        match self.scheme() {
            Some(scheme) => Style::new().fg(scheme.details),
            None => Style::new().add_modifier(Modifier::DIM),
        }
    }

    /// What is above each of these lists.
    pub fn details_title_style(self) -> Style {
        match self.scheme() {
            Some(_) => self.details_style().add_modifier(Modifier::BOLD),
            None => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Something wrong with a message, among its headers.  Red does not read on
    /// dark grey, so it is what is behind the text instead.
    pub fn header_alert_style(self) -> Style {
        let style = Style::new().add_modifier(Modifier::BOLD);
        match self.scheme() {
            Some(scheme) => style.fg(scheme.alert_fg).bg(scheme.alert_bg),
            None => style,
        }
    }

    /// The bar of keys along the top of the client, and the bar of counts along
    /// the bottom.
    ///
    /// Reverse video is what a terminal without colour has in place of a filled
    /// bar, and it is what these two have always been in mail clients that
    /// predate colour.
    pub fn bar_style(self) -> Style {
        match self.scheme() {
            Some(scheme) => Style::new().bg(scheme.bar_bg).fg(scheme.bar_fg),
            None => Style::new().add_modifier(Modifier::REVERSED),
        }
    }

    /// Help text drawn on the terminal's own background rather than on a popup:
    /// what the search prompt says about the keys it takes.
    pub fn hint_style(self) -> Style {
        match self.scheme() {
            Some(scheme) => Style::new().fg(scheme.muted),
            None => Style::new().add_modifier(Modifier::DIM),
        }
    }

    /// The selected row of the message list.  `active` is false while a popup
    /// has the keys, so the list shows where the selection is without claiming
    /// to be what the next key moves.
    pub fn selection_style(self, active: bool) -> Style {
        let style = Style::new();
        match (self.scheme(), active) {
            (Some(scheme), true) => match (scheme.selection_fg, scheme.selection_bg) {
                (None, None) => style.add_modifier(Modifier::REVERSED),
                (fg, bg) => Style { fg, bg, ..style },
            },
            (Some(scheme), false) => style.fg(scheme.bar_fg).bg(scheme.bar_bg),
            (None, true) => style.add_modifier(Modifier::REVERSED),
            (None, false) => style.add_modifier(Modifier::REVERSED | Modifier::DIM),
        }
    }

    /// One row of the message list, by what has become of the message.
    ///
    /// Without colour the flag column still spells each state out -- `N`, `A`,
    /// `D`, `!` -- so the row only has to carry how much of the user's
    /// attention it deserves.
    pub fn row_style(self, status: MessageStatus, starred: bool) -> Style {
        let style = Style::new();
        let mut style = match (status, self.scheme()) {
            (MessageStatus::New, Some(scheme)) => style.fg(scheme.unread),
            (MessageStatus::New, None) => style.add_modifier(Modifier::BOLD),
            (MessageStatus::Archived | MessageStatus::Moved, Some(scheme)) => {
                style.fg(scheme.archived).add_modifier(Modifier::ITALIC)
            }
            (MessageStatus::Archived, None) => style.add_modifier(Modifier::ITALIC),
            (MessageStatus::Moved, None) => {
                style.add_modifier(Modifier::ITALIC | Modifier::UNDERLINED)
            }
            (MessageStatus::Deleted, _) => {
                style.add_modifier(Modifier::CROSSED_OUT | Modifier::DIM)
            }
            (MessageStatus::PendingInbox, _) => style.add_modifier(Modifier::DIM),
            (MessageStatus::Spam, Some(scheme)) => {
                style.fg(scheme.spam).add_modifier(Modifier::DIM)
            }
            (MessageStatus::Spam, None) => style.add_modifier(Modifier::DIM | Modifier::ITALIC),
            (MessageStatus::Read, _) => style,
        };

        if starred {
            style = style.add_modifier(Modifier::BOLD);
        }

        style
    }

    /// A `[Label]` chip in the subject column.
    ///
    /// A highlighted row is already reverse video from end to end, and a chip
    /// that painted itself over that would punch a hole in the selection, so on
    /// that one row the chips are left as plain text.
    pub fn chip_style(self, kind: DisplayLabelKind, highlighted: bool) -> Style {
        if highlighted {
            return Style::new();
        }

        let style = Style::new();
        match (self.scheme(), kind) {
            (Some(scheme), DisplayLabelKind::Special) => style
                .fg(scheme.special_label_fg)
                .bg(scheme.special_label_bg),
            (Some(scheme), DisplayLabelKind::Normal) => {
                style.fg(scheme.label_fg).bg(scheme.label_bg)
            }
            // The brackets already say "label", so the user's own need only
            // stay out of the subject's way; the ones the server names itself
            // are worth a chip.
            (None, DisplayLabelKind::Special) => style.add_modifier(Modifier::REVERSED),
            (None, DisplayLabelKind::Normal) => style.add_modifier(Modifier::DIM),
        }
    }

    /// The entry of the action bar whose key was just pressed.
    ///
    /// Without colour it is a hole in the bar, as [`Self::indicator_style`] has
    /// it for a write in flight.
    pub fn flash_style(self) -> Style {
        let style = Style::new().add_modifier(Modifier::BOLD);
        match self.scheme() {
            Some(scheme) => style
                .fg(scheme.special_label_fg)
                .bg(scheme.special_label_bg),
            None => style.remove_modifier(Modifier::REVERSED),
        }
    }

    /// The progress indicator at the right of the action bar.
    ///
    /// Without colour the bar is reverse video, so a write in flight is drawn
    /// the right way round: a hole in the bar, which is harder to miss than
    /// anything that could be added to it.
    pub fn indicator_style(self, mode: ProgressMode) -> Style {
        let style = Style::new();
        match (self.scheme(), mode) {
            (Some(scheme), ProgressMode::Write) => style.fg(scheme.alert_fg).bg(scheme.alert_bg),
            (Some(scheme), ProgressMode::Read) => style.fg(scheme.alert_bg).bg(scheme.bar_bg),
            (None, ProgressMode::Write) => style.add_modifier(Modifier::BOLD),
            (None, ProgressMode::Read) => style.add_modifier(Modifier::REVERSED),
        }
    }

    /// What the indicator is drawn on, which is the rest of its corner of the
    /// bar.
    pub fn indicator_fill_style(self, mode: ProgressMode) -> Style {
        let style = Style::new();
        match (self.scheme(), mode) {
            (Some(scheme), ProgressMode::Write) => style.bg(scheme.alert_bg),
            (Some(scheme), ProgressMode::Read) => style.bg(scheme.bar_bg),
            (None, ProgressMode::Write) => style,
            (None, ProgressMode::Read) => style.add_modifier(Modifier::REVERSED),
        }
    }
}

impl Surface {
    /// Text on the surface: what every widget inside the popup starts from.
    pub fn style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().bg(palette.bg).fg(palette.fg),
            // Without a colour to fill it with, a popup steps back by going
            // faint rather than by changing what is behind it.  Everything
            // drawn inside inherits this, which is the point: a covered dialog
            // recedes whole.
            Self::Mono(Focus::Focused) => Style::new(),
            Self::Mono(Focus::Covered) => Style::new().add_modifier(Modifier::DIM),
        }
    }

    /// The frame.  Carries no background of its own, so it inherits the block's.
    pub fn border_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().fg(palette.border),
            // Including whether the block it belongs to is faint.
            Self::Mono(_) => Style::new(),
        }
    }

    /// How heavy the frame is drawn.
    ///
    /// Without colour this is what says which popup has the keys even on a
    /// terminal that ignores `dim` -- and it is the one difference between two
    /// popups that no amount of squinting can lose.
    pub fn border_type(self) -> BorderType {
        match self {
            Self::Mono(Focus::Focused) => BorderType::Thick,
            Self::Colour(_) | Self::Mono(Focus::Covered) => BorderType::Plain,
        }
    }

    /// A span of ordinary text, where the surrounding widget is drawn in
    /// something else.
    pub fn text_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().fg(palette.fg),
            Self::Mono(_) => Style::new(),
        }
    }

    /// A field's label.
    pub fn label_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().fg(palette.label).add_modifier(Modifier::BOLD),
            Self::Mono(_) => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Something that wants looking at but is not yet wrong: the value of the
    /// field with focus, a file large enough to ask about, a save in flight.
    pub fn warning_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().fg(palette.warning),
            Self::Mono(_) => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// A key the user can press, or an error.
    pub fn hot_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().fg(palette.key).add_modifier(Modifier::BOLD),
            Self::Mono(_) => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// The large mark for the answer to an invitation.
    pub fn answer_style(self, answer: Answer) -> Style {
        match (self, answer) {
            (Self::Colour(palette), Answer::Accepted) => Style::new().fg(palette.accepted),
            (Self::Colour(palette), Answer::Declined) => Style::new().fg(palette.key),
            (Self::Colour(palette), Answer::Tentative) => Style::new().fg(palette.tentative),
            (Self::Mono(_), _) => Style::new(),
        }
    }

    /// A placeholder, or help text under something that matters more.
    pub fn muted_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().fg(palette.muted),
            Self::Mono(_) => Style::new().add_modifier(Modifier::DIM),
        }
    }

    /// A selected row, or the button focus sits on.
    pub fn select_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new()
                .fg(palette.selection_fg)
                .bg(palette.selection_bg)
                .add_modifier(Modifier::BOLD),
            Self::Mono(_) => Style::new().add_modifier(Modifier::REVERSED),
        }
    }

    /// The selected row of a list whose popup has the keys elsewhere: where the
    /// selection is, without claiming the next key moves it.
    pub fn marked_style(self) -> Style {
        match self {
            Self::Colour(palette) => Style::new().bg(palette.field_bg),
            Self::Mono(_) => Style::new().add_modifier(Modifier::REVERSED | Modifier::DIM),
        }
    }

    /// The row a text field with focus sits on, so the caret has somewhere to
    /// be.
    pub fn field_style(self) -> Style {
        match self {
            Self::Colour(palette) => self.style().bg(palette.field_bg),
            // A rule under the whole row, which is what an input line looked
            // like before terminals could fill one.
            Self::Mono(_) => self.style().add_modifier(Modifier::UNDERLINED),
        }
    }

    /// The message body while it has focus.  Not bold, so that what is bold in
    /// the message stands out -- except without colour, where a field's rule
    /// would run the depth of the pane and weight is all that is left.
    pub fn body_style(self) -> Style {
        match self {
            Self::Colour(palette) => self.style().fg(palette.warning).bg(palette.field_bg),
            Self::Mono(_) => self.style().add_modifier(Modifier::BOLD),
        }
    }

    /// A dialog's name, for the top of its frame.
    ///
    /// Every popup that has a name wears it the same way -- in the frame rather
    /// than on a line of its own -- so that the first row inside a dialog is
    /// always its content.
    pub fn title(self, name: &str) -> Line<'static> {
        let style = match self {
            Self::Colour(palette) => Style::new().fg(palette.title),
            Self::Mono(_) => Style::new(),
        };
        Line::styled(format!(" {name} "), style.add_modifier(Modifier::BOLD))
    }

    /// The keys a dialog takes, for the bottom of its frame: `Enter:Save
    /// Esc:Cancel`, the key lit and the action beside it.
    ///
    /// Reads as the action bar does, which is where a user looks for keys
    /// everywhere else in the client.
    pub fn key_hints(self, hints: &[(&str, &str)]) -> Line<'static> {
        let key_style = self.hot_style();
        // A step back from both the key and the action: the frame's colour
        // where there is one, faint where there is not.
        let separator_style = match self {
            Self::Colour(_) => self.border_style(),
            Self::Mono(_) => Style::new().add_modifier(Modifier::DIM),
        };
        let action_style = self.text_style();

        let mut spans = Vec::with_capacity(hints.len() * 4);
        for (key, action) in hints {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled((*key).to_string(), key_style));
            spans.push(Span::styled(":", separator_style));
            spans.push(Span::styled((*action).to_string(), action_style));
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: [Kind; 4] = [
        Kind::FileHeader,
        Kind::HunkHeader,
        Kind::Added,
        Kind::Removed,
    ];

    /// Every style a popup can be drawn with, for the tests that have to hold
    /// them all to one rule.
    fn every_style(surface: Surface) -> Vec<(&'static str, Style)> {
        vec![
            ("style", surface.style()),
            ("border", surface.border_style()),
            ("text", surface.text_style()),
            ("label", surface.label_style()),
            ("warning", surface.warning_style()),
            ("hot", surface.hot_style()),
            ("accepted", surface.answer_style(Answer::Accepted)),
            ("declined", surface.answer_style(Answer::Declined)),
            ("tentative", surface.answer_style(Answer::Tentative)),
            ("muted", surface.muted_style()),
            ("select", surface.select_style()),
            ("marked", surface.marked_style()),
            ("field", surface.field_style()),
            ("body", surface.body_style()),
            ("title", surface.title("Compose").style),
            (
                "hint key",
                surface.key_hints(&[("Esc", "Cancel")]).spans[0].style,
            ),
            (
                "hint separator",
                surface.key_hints(&[("Esc", "Cancel")]).spans[1].style,
            ),
            (
                "hint action",
                surface.key_hints(&[("Esc", "Cancel")]).spans[2].style,
            ),
        ]
    }

    /// Every style the client draws outside a popup.
    fn every_chrome_style(theme: Theme) -> Vec<(&'static str, Style)> {
        let mut styles = vec![
            ("bar", theme.bar_style()),
            ("header", theme.header_style(false)),
            ("last header", theme.header_style(true)),
            ("header alert", theme.header_alert_style()),
            ("header name", theme.header_name_style()),
            ("details", theme.details_style()),
            ("title of the details", theme.details_title_style()),
            ("hint", theme.hint_style()),
            ("selection", theme.selection_style(true)),
            ("inactive selection", theme.selection_style(false)),
            (
                "write indicator",
                theme.indicator_style(ProgressMode::Write),
            ),
            ("read indicator", theme.indicator_style(ProgressMode::Read)),
            (
                "write indicator fill",
                theme.indicator_fill_style(ProgressMode::Write),
            ),
            (
                "read indicator fill",
                theme.indicator_fill_style(ProgressMode::Read),
            ),
            (
                "special label",
                theme.chip_style(DisplayLabelKind::Special, false),
            ),
            ("label", theme.chip_style(DisplayLabelKind::Normal, false)),
            ("flash", theme.flash_style()),
            ("quote", theme.quote_style(1)),
            ("nested quote", theme.quote_style(2)),
            ("signature", theme.signature_style()),
        ];
        for kind in PATCH {
            styles.push(("patch", theme.patch_style(kind).unwrap()));
        }
        for status in [
            MessageStatus::New,
            MessageStatus::Read,
            MessageStatus::Archived,
            MessageStatus::Deleted,
            MessageStatus::PendingInbox,
            MessageStatus::Moved,
            MessageStatus::Spam,
        ] {
            styles.push(("row", theme.row_style(status, false)));
            styles.push(("starred row", theme.row_style(status, true)));
        }
        styles
    }

    /// The point of the whole module: the popup taking keys never shares a
    /// background with the one underneath it, in either terminal.
    #[test]
    fn focus_is_visible_in_both_themes() {
        for theme in [ThemeKind::Dark, ThemeKind::Light].map(Theme::from) {
            assert_ne!(
                theme.focused().style().bg,
                theme.covered().style().bg,
                "{theme:?}: a covered popup must not look like the focused one"
            );
        }
    }

    /// A focused popup is the surface furthest from the terminal's own
    /// background: dark on a light terminal, light on a dark one.
    #[test]
    fn the_focused_surface_opposes_the_terminal() {
        assert_eq!(
            Theme::from(ThemeKind::Light).focused(),
            Surface::Colour(INK)
        );
        assert_eq!(
            Theme::from(ThemeKind::Dark).focused(),
            Surface::Colour(PAPER)
        );
    }

    /// Nothing on a surface may be drawn in the surface's own background
    /// colour, which would make it invisible.
    #[test]
    fn no_colour_disappears_into_its_surface() {
        for palette in [INK, PAPER, SLATE] {
            for (role, colour) in [
                ("fg", palette.fg),
                ("border", palette.border),
                ("title", palette.title),
                ("label", palette.label),
                ("key", palette.key),
                ("warning", palette.warning),
                ("accepted", palette.accepted),
                ("tentative", palette.tentative),
                ("muted", palette.muted),
                ("field_bg", palette.field_bg),
                ("selection_bg", palette.selection_bg),
            ] {
                assert_ne!(colour, palette.bg, "{role} vanishes into the background");
            }
        }
    }

    /// The monochrome theme has to be exactly that, everywhere: a single colour
    /// asked for anywhere in it would be a colour drawn against a terminal
    /// whose own two are unknown.
    #[test]
    fn the_monochrome_theme_names_no_colour() {
        let theme = Theme::from(ThemeKind::Mono);
        for focus in [Focus::Focused, Focus::Covered] {
            for (role, style) in every_style(theme.surface(focus)) {
                assert_eq!(style.fg, None, "{focus:?} {role} names a foreground");
                assert_eq!(style.bg, None, "{focus:?} {role} names a background");
            }
        }

        for (role, style) in every_chrome_style(theme) {
            assert_eq!(style.fg, None, "{role} names a foreground");
            assert_eq!(style.bg, None, "{role} names a background");
        }
    }

    /// Which popup has the keys still has to be visible without colour, and by
    /// more than one sign: `dim` is the first thing a bare terminal drops.
    #[test]
    fn focus_is_visible_without_colour() {
        let theme = Theme::from(ThemeKind::Mono);
        let focused = theme.focused();
        let covered = theme.covered();

        assert_ne!(focused.style(), covered.style());
        assert_ne!(focused.border_type(), covered.border_type());
    }

    /// Every state a message row can be in has to stay distinguishable once the
    /// colours are gone, or the list is a wall of identical text.
    #[test]
    fn message_states_stay_apart_without_colour() {
        let theme = Theme::from(ThemeKind::Mono);
        let states = [
            MessageStatus::New,
            MessageStatus::Read,
            MessageStatus::Archived,
            MessageStatus::Deleted,
            MessageStatus::PendingInbox,
            MessageStatus::Moved,
            MessageStatus::Spam,
        ];

        for (index, status) in states.iter().enumerate() {
            for other in &states[index + 1..] {
                assert_ne!(
                    theme.row_style(*status, false),
                    theme.row_style(*other, false),
                    "{status:?} and {other:?} are drawn the same way"
                );
            }
        }
    }

    /// The parts of a patch are told apart from each other, and from the quote or
    /// the signature they may be next to.
    #[test]
    fn patches_and_quotes_stay_apart() {
        for theme in [ThemeKind::Dark, ThemeKind::Light, ThemeKind::Mono].map(Theme::from) {
            let mut styles = vec![Style::new(), theme.quote_style(1), theme.quote_style(2)];
            styles.extend(PATCH.map(|kind| theme.patch_style(kind).unwrap()));
            for (index, style) in styles.iter().enumerate() {
                assert!(!styles[..index].contains(style), "{theme:?}: {style:?}");
            }
        }
    }

    fn configured(settings: &str) -> Result<Colors> {
        DEFAULT_COLORS.with(&settings.parse().unwrap())
    }

    /// Every setting there is, by the tables it is in and its name.
    fn every_setting() -> Vec<String> {
        fn collect(table: &Table, path: &str, settings: &mut Vec<String>) {
            for (name, value) in table {
                let path = format!("{path}{name}");
                match value {
                    Value::Table(table) => collect(table, &format!("{path}."), settings),
                    _ => settings.push(path),
                }
            }
        }

        let mut settings = Vec::new();
        collect(
            &Table::try_from(&DEFAULT_COLORS).unwrap(),
            "",
            &mut settings,
        );
        // Those without a default.
        for name in [
            "dark.selection_fg",
            "dark.selection_bg",
            "light.selection_fg",
            "light.selection_bg",
            "dark.signature",
        ] {
            settings.push(name.to_string());
        }
        settings
    }

    /// Everything that is drawn with a theme.
    fn every_theme_style(theme: Theme) -> Vec<(&'static str, Style)> {
        let scheme = theme.scheme().unwrap();
        let mut styles = every_chrome_style(theme);
        styles.extend(every_style(theme.focused()));
        styles.extend(every_style(theme.covered()));
        styles.push(("link", Style::new().fg(scheme.link)));
        styles.push(("code", Style::new().fg(scheme.code).bg(scheme.code_bg)));
        styles
    }

    /// Nothing can be set that would not change anything, or that would change
    /// the colours for the other background.
    #[test]
    fn every_setting_has_an_effect() {
        let styles = |kind, colors| {
            every_theme_style(Theme::new(kind, colors))
                .into_iter()
                .map(|(_, style)| style)
                .collect::<Vec<_>>()
        };
        let settings = every_setting();
        assert!(settings.contains(&"light.covered.field_bg".to_string()));
        for setting in settings {
            let value = match setting.ends_with("quotes") {
                true => "[\"#010203\"]",
                false => "\"#010203\"",
            };
            let colors = configured(&format!("{setting} = {value}")).unwrap();
            let colors = Box::leak(Box::new(colors));
            for kind in [ThemeKind::Dark, ThemeKind::Light] {
                let is_set = setting.starts_with("dark") == (kind == ThemeKind::Dark);
                let changed = styles(kind, colors) != styles(kind, &DEFAULT_COLORS);
                assert_eq!(changed, is_set, "{setting} with {kind:?}");
            }
        }
    }

    /// The themes that come with Elma set all there is, for both backgrounds.
    #[test]
    fn every_theme_is_complete() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/themes");
        let mut themes = 0;
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "toml") {
                continue;
            }
            themes += 1;
            let theme: Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
            let colors = theme["colors"].as_table().unwrap();
            DEFAULT_COLORS.with(colors).unwrap();
            for setting in every_setting() {
                let mut names = setting.split('.');
                let first = colors.get(names.next().unwrap());
                let value = names.fold(first, |value, name| value?.get(name));
                assert!(value.is_some(), "{} has no {setting}", path.display());
            }
        }
        assert!(themes > 0);
    }

    #[test]
    fn what_is_not_configured_keeps_its_default() {
        assert_eq!(configured("").unwrap(), DEFAULT_COLORS);

        let colors = configured(
            "[dark]\nunread = \"208\"\nquotes = [\"light-green\"]\nfocused.bg = \"#102030\"",
        )
        .unwrap();
        let mut expected = DEFAULT_COLORS.clone();
        expected.dark.unread = Color::Indexed(208);
        expected.dark.quotes = vec![Color::LightGreen].into();
        expected.dark.focused.bg = Color::Rgb(16, 32, 48);
        assert_eq!(colors, expected);
    }

    #[test]
    fn a_mistake_in_the_colors_is_reported() {
        for (settings, expected) in [
            ("dark.unread = \"purpel\"", ["dark", "unread", "purpel"]),
            (
                "light.quotes = [\"red\", \"#12345\"]",
                ["light", "quotes", "#12345"],
            ),
            ("dark.unraed = \"red\"", ["dark", "unraed", "unknown"]),
            ("dark.covered.key = 208", ["dark", "covered", "key"]),
            ("unread = \"red\"", ["unread", "dark", "light"]),
        ] {
            let error = format!("{:#}", configured(settings).unwrap_err());
            for part in expected {
                assert!(error.contains(part), "{settings}: {error}");
            }
        }
    }

    #[test]
    fn quotes_can_go_without_a_color() {
        let colors = configured("dark.quotes = []").unwrap();
        let theme = Theme::new(ThemeKind::Dark, Box::leak(Box::new(colors)));
        assert_eq!(theme.quote_style(1), Style::new());
    }

    /// What is written on a popup goes by the background of that instead of the
    /// one of the terminal, whichever it has been given.
    #[test]
    fn text_on_a_popup_goes_by_its_background() {
        let theme = Theme::from(ThemeKind::Dark);
        assert_eq!(theme.on(theme.focused()).kind(), ThemeKind::Light);
        assert_eq!(theme.on(theme.covered()).kind(), ThemeKind::Dark);

        for (bg, expected) in [
            ("#002b36", ThemeKind::Dark),
            ("#fdf6e3", ThemeKind::Light),
            ("17", ThemeKind::Dark),
            ("230", ThemeKind::Light),
            ("235", ThemeKind::Dark),
            ("254", ThemeKind::Light),
            ("blue", ThemeKind::Dark),
            ("white", ThemeKind::Light),
            ("reset", ThemeKind::Dark),
        ] {
            let colors = configured(&format!("dark.focused.bg = \"{bg}\"")).unwrap();
            let theme = Theme::new(ThemeKind::Dark, Box::leak(Box::new(colors)));
            assert_eq!(theme.on(theme.focused()).kind(), expected, "{bg}");
        }
    }
}
