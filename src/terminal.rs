//! Terminal setup and teardown, and working out which of its two backgrounds
//! the terminal is showing.
//!
//! Elma paints popups differently on a dark terminal than on a light one (see
//! [`crate::ui::theme`]), which means it has to know which it is on.  Nothing in
//! the terminal API says so, so this asks in the only way there is: the OSC 11
//! query, `ESC ] 11 ; ? ST`, which a terminal answers with its background
//! colour.  Terminals that do not know the query stay silent, so the query is
//! sent with a primary device attributes request behind it -- every terminal
//! answers that one, which is what makes it safe to stop reading.
//!
//! Two fallbacks stand behind the query, and the configuration stands in front
//! of it: `background = "dark"` or `"light"` in the configuration skips the
//! handshake entirely.  So does anything that asks for no colour at all --
//! `--no-color`, `NO_COLOR`, `theme = "mono"` -- since what the background is does
//! not matter to a client that is not going to paint anything over it.

use std::io::{self, IsTerminal, Read, Stdout, Write};
use std::ops::{Deref, DerefMut};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use std::{panic, thread};

use anyhow::{Context, Result, bail};
use crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, prelude::CrosstermBackend};
use serde::Deserialize;

use crate::mouse::{CaptureMouse, ReleaseMouse};
use crate::ui::{Theme, ThemeKind, theme::Colors};

/// How long the terminal has to answer the background query.  Long enough for
/// a round trip over a slow ssh link, short enough not to read as a hang.
const QUERY_TIMEOUT: Duration = Duration::from_millis(150);

/// How much longer a colour has to arrive once the terminal has answered the
/// query behind it.  Only spent on terminals that do not support the question.
const FENCE_GRACE: Duration = Duration::from_millis(20);

/// What the client should use when nothing says otherwise.  Dark terminals are
/// both the more common and the more forgiving of the two: the light popup
/// surface a dark theme puts on top still reads on a light terminal, while the
/// black one a light theme uses does not read on a dark one.
const FALLBACK: ThemeKind = ThemeKind::Dark;

/// What the configuration asks for, which may be "work it out".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
    /// Ask the terminal, and fall back if it will not say.
    #[default]
    Auto,
    Fixed(ThemeKind),
}

/// What the configuration says about the background of the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Background {
    /// Nothing, so ask the terminal.
    #[default]
    Auto,
    Dark,
    Light,
}

impl ThemePreference {
    /// Read a `theme = ...` value from the configuration file.
    ///
    /// The default theme has colours for either background.  `auto`, `dark` and
    /// `light` are from before there was a `background` to configure, and mean the
    /// default theme on that one.
    ///
    /// Anything else is the name of a theme, see [`crate::theme_files`].
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "default" | "auto" | "" => Some(Self::Auto),
            "dark" => Some(Self::Fixed(ThemeKind::Dark)),
            "light" => Some(Self::Fixed(ThemeKind::Light)),
            "mono" | "monochrome" => Some(Self::Fixed(ThemeKind::Mono)),
            _ => None,
        }
    }

    /// Settle what the command line, the configuration file and the
    /// environment between them are asking for.
    ///
    /// Either way of asking for no colour wins over a `theme` in the file, and
    /// not only out of deference to the convention: crossterm honours
    /// `NO_COLOR` itself and drops every colour the client writes under it, so
    /// a configured `theme = "dark"` could not put the colours back -- it could
    /// only ask for a dark theme's layout to be drawn with its palette
    /// stripped, which is the one combination that reads worse than either.
    ///
    /// A theme that is picked by its name has colours for either background, so
    /// which ones to use is up to `background`, and otherwise to the terminal.
    pub fn resolve(
        no_colour_flag: bool,
        configured: Option<&str>,
        background: Option<Background>,
        no_colour_env: bool,
    ) -> Result<Self> {
        let theme = configured.and_then(Self::parse).unwrap_or_default();
        let background = match background.unwrap_or_default() {
            Background::Auto => Self::Auto,
            Background::Dark => Self::Fixed(ThemeKind::Dark),
            Background::Light => Self::Fixed(ThemeKind::Light),
        };
        let preference = match (theme, background) {
            (Self::Auto, _) => background,
            (Self::Fixed(ThemeKind::Mono), _) | (_, Self::Auto) => theme,
            _ if theme == background => theme,
            _ => bail!("\"theme\" and \"background\" contradict each other"),
        };

        if no_colour_flag || no_colour_env {
            return Ok(Self::Fixed(ThemeKind::Mono));
        }
        Ok(preference)
    }
}

/// Whether the environment asks for no colour.
///
/// The `NO_COLOR` convention (<https://no-color.org>): any value at all, as
/// long as it is not the empty string, means every program that would add
/// colour should not.
pub fn no_colour_in_env() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}

/// Enter raw mode and the alternate screen, and report the theme to draw in.
///
/// The theme is settled here because the query has to go out after raw mode is
/// on -- otherwise the terminal's answer is echoed and line-buffered -- and
/// before the alternate screen is up, so a terminal that answers with something
/// unparseable leaves its debris on the shell's screen rather than in the middle
/// of the mailbox.
///
/// The terminal is back to normal once the [`Screen`] is gone, however that
/// comes about, and before a panic is reported.
pub fn init(
    preference: ThemePreference,
    colors: &'static Colors,
    mouse: bool,
) -> Result<(Screen, Theme)> {
    install_panic_hook();
    let modes = Modes::enter()?;

    let kind = match preference {
        ThemePreference::Fixed(kind) => kind,
        ThemePreference::Auto => detect_theme(),
    };

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)
        .context("failed to enter alternate screen")?;
    if mouse {
        execute!(stdout, CaptureMouse).context("failed to turn on the mouse")?;
    }
    let backend = CrosstermBackend::new(stdout);
    let terminal = Terminal::new(backend).context("failed to create terminal instance")?;
    Ok((
        Screen {
            terminal,
            _modes: modes,
        },
        Theme::new(kind, colors),
    ))
}

/// The terminal while the interface has it.
pub struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    /// Dropped after `terminal`, which has a last word about the cursor.
    _modes: Modes,
}

impl Deref for Screen {
    type Target = Terminal<CrosstermBackend<Stdout>>;

    fn deref(&self) -> &Self::Target {
        &self.terminal
    }
}

impl DerefMut for Screen {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.terminal
    }
}

/// Whether the terminal is in the modes the interface needs, and has to be
/// taken out of them before anything else can use it.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// What threads other than the one drawing had to say when they panicked.
/// Printed right away it would end up in the middle of the interface, and be
/// gone with it.
static HELD_BACK: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Raw mode, the alternate screen, bracketed paste and the mouse, until dropped.
struct Modes;

impl Modes {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("failed to enable raw mode")?;
        TAKEN.store(true, Ordering::SeqCst);
        Ok(Self)
    }
}

impl Drop for Modes {
    fn drop(&mut self) {
        restore();
    }
}

/// Give the terminal back in the state it was found in.  Does nothing if that
/// has happened already.
///
/// Failing to goes unreported: the terminal it would be reported on is the one
/// that just failed.
fn restore() {
    if !TAKEN.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = disable_raw_mode();
    // On its own, as it may fail if the mouse was never captured.
    let _ = execute!(io::stdout(), ReleaseMouse);
    let _ = leave_screen(&mut io::stdout());

    let held_back = std::mem::take(&mut *HELD_BACK.lock().unwrap_or_else(|err| err.into_inner()));
    for message in held_back {
        eprintln!("{message}");
    }
}

fn leave_screen(out: &mut impl Write) -> io::Result<()> {
    execute!(out, DisableBracketedPaste, LeaveAlternateScreen, Show)
}

/// Have a panic reported on a terminal that is fit for it.
///
/// Only one on the calling thread, which is the one drawing, ends the program.
/// A worker that panics leaves the interface running, so the terminal stays as
/// it is and the report waits.
fn install_panic_hook() {
    let drawing = thread::current().id();
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if thread::current().id() == drawing {
            restore();
        } else if TAKEN.load(Ordering::SeqCst) {
            HELD_BACK
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(format!("A background thread {info}"));
            return;
        }
        report(info);
    }));
}

/// Work out the terminal's background: ask it, then believe `COLORFGBG`, then
/// give up and assume a dark one.
///
/// Only called with raw mode already on.
fn detect_theme() -> ThemeKind {
    if io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && let Some(background) = query_background(QUERY_TIMEOUT)
    {
        return ThemeKind::for_rgb(background);
    }

    std::env::var("COLORFGBG")
        .ok()
        .and_then(|value| theme_from_colorfgbg(&value))
        .unwrap_or(FALLBACK)
}

/// Ask the terminal for its background colour and wait for the answer.
///
/// Reads from stdin directly rather than through crossterm's event loop, which
/// has no notion of an OSC reply.  That is safe only here, before the main loop
/// starts reading keys.
///
/// Reading goes on until the device attributes answer lands even once the
/// colour is in hand, because a terminal answers queries in the order it was
/// asked: whatever is left in the buffer when this returns is read as input by
/// the main loop, and `ESC [ ? 6 2 ; 1 c` arriving as keystrokes would delete a
/// message.
#[cfg(unix)]
fn query_background(timeout: Duration) -> Option<(u8, u8, u8)> {
    let mut stdout = io::stdout();
    // OSC 11 asks the question; DA1 behind it is the fence.  A terminal that
    // does not know OSC 11 ignores it silently but still answers DA1, and that
    // answer is what says "no colour is coming" without waiting out the timeout.
    stdout.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
    stdout.flush().ok()?;

    let mut deadline = Instant::now() + timeout;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 128];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !readable(remaining) {
            break;
        }
        match io::stdin().read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => reply.extend_from_slice(&chunk[..read]),
        }
        if ends_device_attributes(&reply) {
            if parse_background(&reply).is_some() {
                break;
            }
            // The fence came back without a colour in front of it.  Usually
            // that means the terminal has no answer to give, but a colour
            // arriving late would be read as keystrokes, so wait out a moment
            // rather than the rest of the timeout.
            deadline = deadline.min(Instant::now() + FENCE_GRACE);
        }
    }

    parse_background(&reply)
}

/// No stdin poll off Unix, so nothing is asked and the fallbacks decide.
#[cfg(not(unix))]
fn query_background(_timeout: Duration) -> Option<(u8, u8, u8)> {
    None
}

/// Wait until stdin has something to read, or `timeout` runs out.
#[cfg(unix)]
fn readable(timeout: Duration) -> bool {
    let mut poll_fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one initialised pollfd is described to poll, which writes back
    // only into `revents`.
    unsafe { libc::poll(&mut poll_fd, 1, millis) > 0 }
}

/// Pull the background colour out of an `OSC 11 ; rgb:RRRR/GGGG/BBBB ST` reply.
///
/// The components are hex of any width -- 4 digits is what most terminals send,
/// but 2 and 1 are both legal -- and are scaled to 8 bits by their width, so
/// `ffff`, `ff` and `f` all mean full brightness.
fn parse_background(reply: &[u8]) -> Option<(u8, u8, u8)> {
    let text = String::from_utf8_lossy(reply);
    let body = text.split("\x1b]11;").nth(1)?;
    // The reply ends at BEL or at ST; until one of them lands it is still
    // arriving, and a component read now could be half a number.
    let end = body.find(['\x07', '\x1b'])?;
    let components = body[..end].strip_prefix("rgb:")?;

    let mut parts = components.split('/');
    let r = scale_component(parts.next()?)?;
    let g = scale_component(parts.next()?)?;
    let b = scale_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((r, g, b))
}

/// One `RRRR`-style component of an OSC colour, as 8 bits.
fn scale_component(digits: &str) -> Option<u8> {
    let digits = digits.trim();
    if digits.is_empty() || digits.len() > 4 {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    let max = (1u32 << (4 * digits.len())) - 1;
    Some((value * 255 / max) as u8)
}

/// Whether the reply carries a primary device attributes answer,
/// `ESC [ ? ... c`, which is the terminal saying it has answered everything it
/// is going to.
fn ends_device_attributes(reply: &[u8]) -> bool {
    reply
        .windows(3)
        .position(|window| window == b"\x1b[?")
        .is_some_and(|start| reply[start + 3..].contains(&b'c'))
}

/// Read a theme out of `COLORFGBG`, the convention rxvt started and konsole and
/// others kept: foreground and background as palette indices, sometimes with a
/// third field between them.
///
/// Only the 16 base colours are understood.  A terminal that reports something
/// else is left to the fallback rather than guessed at.
fn theme_from_colorfgbg(value: &str) -> Option<ThemeKind> {
    let background: u8 = value.rsplit(';').next()?.trim().parse().ok()?;
    (background < 16).then(|| ThemeKind::for_index(background))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unix only, as a Windows console may be driven without escape sequences.
    #[cfg(unix)]
    #[test]
    fn leaving_undoes_every_mode_and_shows_the_cursor() {
        let mut out = Vec::new();
        leave_screen(&mut out).expect("writing to memory");
        assert_eq!(out, b"\x1b[?2004l\x1b[?1049l\x1b[?25h");
    }

    #[test]
    fn a_configured_theme_is_taken_literally() {
        assert_eq!(
            ThemePreference::parse("dark").unwrap(),
            ThemePreference::Fixed(ThemeKind::Dark)
        );
        assert_eq!(
            ThemePreference::parse(" Light ").unwrap(),
            ThemePreference::Fixed(ThemeKind::Light)
        );
        for name in ["default", "auto"] {
            assert_eq!(ThemePreference::parse(name), Some(ThemePreference::Auto));
        }
    }

    #[test]
    fn the_background_can_be_configured() {
        let resolve =
            |theme, background| ThemePreference::resolve(false, theme, Some(background), false);
        let (dark, light) = (Background::Dark, Background::Light);
        for theme in [None, Some("default"), Some("auto"), Some("solarized")] {
            for (background, expected) in [
                (Background::Auto, ThemePreference::Auto),
                (dark, ThemePreference::Fixed(ThemeKind::Dark)),
                (light, ThemePreference::Fixed(ThemeKind::Light)),
            ] {
                assert_eq!(resolve(theme, background).unwrap(), expected, "{theme:?}");
            }
        }

        // It makes no difference without color, or if the theme says the same.
        let mono = ThemePreference::Fixed(ThemeKind::Mono);
        assert_eq!(resolve(Some("mono"), light).unwrap(), mono);
        let expected = ThemePreference::Fixed(ThemeKind::Light);
        assert_eq!(resolve(Some("light"), light).unwrap(), expected);
        assert_eq!(resolve(Some("light"), Background::Auto).unwrap(), expected);

        assert!(resolve(Some("light"), dark).is_err());
        assert!(resolve(Some("dark"), light).is_err());
        // That is reported even if the colors are not used this time.
        assert!(ThemePreference::resolve(true, Some("dark"), Some(light), true).is_err());
    }

    #[test]
    fn anything_else_is_the_name_of_a_theme() {
        assert_eq!(ThemePreference::parse("solarized"), None);
        assert_eq!(
            ThemePreference::resolve(false, Some("solarized"), None, false).unwrap(),
            ThemePreference::Auto
        );
    }

    /// Either way of saying "no colour" says it, whatever else is configured:
    /// under `NO_COLOR` crossterm drops the colours anyway, so a theme that
    /// depends on them would only come out half-drawn.
    #[test]
    fn asking_for_no_colour_is_asking_for_the_monochrome_theme() {
        assert_eq!(
            ThemePreference::parse("mono").unwrap(),
            ThemePreference::Fixed(ThemeKind::Mono)
        );

        for configured in [
            None,
            Some("default"),
            Some("dark"),
            Some("light"),
            Some("auto"),
            Some("nord"),
        ] {
            for (flag, env) in [(true, false), (false, true), (true, true)] {
                assert_eq!(
                    ThemePreference::resolve(flag, configured, None, env).unwrap(),
                    ThemePreference::Fixed(ThemeKind::Mono),
                    "{configured:?} with --no-color={flag} and NO_COLOR={env}"
                );
            }
        }
    }

    /// With nobody asking for anything else, the file decides and an empty file
    /// leaves it to the terminal.
    #[test]
    fn the_configured_theme_decides_when_colour_is_allowed() {
        assert_eq!(
            ThemePreference::resolve(false, Some("light"), None, false).unwrap(),
            ThemePreference::Fixed(ThemeKind::Light)
        );
        assert_eq!(
            ThemePreference::resolve(false, None, None, false).unwrap(),
            ThemePreference::Auto
        );
    }

    #[test]
    fn a_background_query_answer_is_understood() {
        // What xterm, kitty, iTerm2 and friends send back.
        assert_eq!(
            parse_background(b"\x1b]11;rgb:2e2e/3434/3636\x1b\\"),
            Some((46, 52, 54))
        );
        // BEL-terminated, and two digits per component.
        assert_eq!(
            parse_background(b"\x1b]11;rgb:ee/ee/ec\x07"),
            Some((238, 238, 236))
        );
        // Padded to full brightness whatever the width.
        assert_eq!(
            parse_background(b"\x1b]11;rgb:f/f/f\x07"),
            Some((255, 255, 255))
        );
        // A DA1 answer arriving first does not get in the way.
        assert_eq!(
            parse_background(b"\x1b[?62;c\x1b]11;rgb:0000/0000/0000\x07"),
            Some((0, 0, 0))
        );
    }

    #[test]
    fn a_half_arrived_or_nonsense_answer_is_not_guessed_at() {
        // No terminator yet: the rest may still be on its way.
        assert_eq!(parse_background(b"\x1b]11;rgb:2e2e/3434/36"), None);
        // Answers to something else entirely.
        assert_eq!(parse_background(b"\x1b[?62;1;c"), None);
        assert_eq!(parse_background(b""), None);
        // A colour space the client cannot read.
        assert_eq!(parse_background(b"\x1b]11;cmy:0.1/0.2/0.3\x07"), None);
        // Too many components to be a colour.
        assert_eq!(parse_background(b"\x1b]11;rgb:11/22/33/44\x07"), None);
    }

    #[test]
    fn brightness_decides_which_theme_a_background_is() {
        // Tango's two: #2e3436 and #eeeeec.
        assert_eq!(ThemeKind::for_rgb((46, 52, 54)), ThemeKind::Dark);
        assert_eq!(ThemeKind::for_rgb((238, 238, 236)), ThemeKind::Light);
        // Green weighs the most, blue the least: a saturated blue is still dark.
        assert_eq!(ThemeKind::for_rgb((0, 0, 255)), ThemeKind::Dark);
        assert_eq!(ThemeKind::for_rgb((0, 200, 0)), ThemeKind::Light);
    }

    #[test]
    fn the_da1_fence_is_recognised() {
        assert!(ends_device_attributes(b"\x1b[?62;1;6c"));
        assert!(ends_device_attributes(b"\x1b]11;rgb:00/00/00\x07\x1b[?6c"));
        // Still arriving: the final `c` has not landed.
        assert!(!ends_device_attributes(b"\x1b[?62;1;6"));
        assert!(!ends_device_attributes(b"\x1b]11;rgb:00/00/00\x07"));
    }

    #[test]
    fn colorfgbg_says_which_background_it_has() {
        assert_eq!(theme_from_colorfgbg("15;0"), Some(ThemeKind::Dark));
        assert_eq!(theme_from_colorfgbg("0;15"), Some(ThemeKind::Light));
        // konsole writes three fields, the background last.
        assert_eq!(theme_from_colorfgbg("15;default;0"), Some(ThemeKind::Dark));
        assert_eq!(theme_from_colorfgbg("0;default;7"), Some(ThemeKind::Light));
        // Nothing usable: the caller falls back rather than guessing.
        assert_eq!(theme_from_colorfgbg("15;default"), None);
        assert_eq!(theme_from_colorfgbg("12;250"), None);
        assert_eq!(theme_from_colorfgbg(""), None);
    }
}
