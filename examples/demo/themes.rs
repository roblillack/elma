//! The pictures in `docs/themes/`: the message list, a message, and a
//! reply, in the default theme, without color, and in each of the themes in
//! `themes/`.

use std::path::Path;
use std::sync::Arc;
use std::{fs, thread};

use anyhow::{Context, Result, anyhow};
use crossterm::event::{KeyCode, KeyModifiers};
use toml::Table;

use crate::app::AccountDescriptor;
use crate::mailbox::DemoBackend;
use crate::recorder::Recorder;
use crate::test_harness::{TerminalTheme, TestApp};
use crate::ui::{Theme, ThemeKind, theme::DEFAULT_COLORS};

/// The size of the terminal in the pictures.
const COLUMNS: u16 = 90;
const ROWS: u16 = 26;

/// A theme for one of the two backgrounds, and the text and background color of
/// the terminal it is made for.
struct Variant {
    /// `default`, `mono`, or the name of a file.
    name: &'static str,
    background: ThemeKind,
    fg: &'static str,
    bg: &'static str,
}

const fn dark(name: &'static str, fg: &'static str, bg: &'static str) -> Variant {
    Variant {
        name,
        background: ThemeKind::Dark,
        fg,
        bg,
    }
}

const fn light(name: &'static str, fg: &'static str, bg: &'static str) -> Variant {
    Variant {
        name,
        background: ThemeKind::Light,
        fg,
        bg,
    }
}

/// What the demo is recorded in.
const DEMO: Variant = light("tokyo-night", "#3354a8", "#e1e2e7");

const VARIANTS: [Variant; 16] = [
    // Tango, which is where the 16 colors of the terminal are from.
    dark("default", "#d3d7cf", "#2e3436"),
    light("default", "#2e3436", "#eeeeec"),
    dark("mono", "#d3d7cf", "#2e3436"),
    light("mono", "#2e3436", "#eeeeec"),
    dark("catppuccin", "#cdd6f4", "#1e1e2e"),
    light("catppuccin", "#4c4f69", "#eff1f5"),
    dark("dracula", "#f8f8f2", "#282a36"),
    light("dracula", "#1f1f1f", "#fffbeb"),
    dark("gruvbox", "#ebdbb2", "#282828"),
    light("gruvbox", "#3c3836", "#fbf1c7"),
    dark("nord", "#e5e9f0", "#2e3440"),
    light("nord", "#2e3440", "#eceff4"),
    dark("solarized", "#93a1a1", "#002b36"),
    light("solarized", "#586e75", "#fdf6e3"),
    dark("tokyo-night", "#c0caf5", "#1a1b26"),
    DEMO,
];

/// The terminal the demo is recorded on, given the folder with the `themes`.
pub fn demo_terminal(themes: &Path) -> Result<TerminalTheme> {
    DEMO.terminal(themes)
}

/// Save the pictures of all `themes` in the folder `pictures`.
pub fn record(themes: &Path, pictures: &Path) -> Result<()> {
    thread::scope(|scope| {
        let threads: Vec<_> = VARIANTS
            .iter()
            .map(|variant| scope.spawn(|| variant.record(themes, pictures)))
            .collect();
        threads.into_iter().try_for_each(|thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err(anyhow!("a recording has panicked")))
        })
    })
}

impl Variant {
    fn record(&self, themes: &Path, pictures: &Path) -> Result<()> {
        let account = AccountDescriptor::new("Personal", Arc::new(DemoBackend::with_patch()));
        let app = TestApp::new(COLUMNS, ROWS, vec![account]);
        let mut recorder = Recorder::start(app, self.terminal(themes)?);
        let press = |recorder: &mut Recorder, code| {
            recorder.press(code, KeyModifiers::NONE, 0);
        };

        // From the newsletter on, each of these moves the selection down.
        for _ in 0..6 {
            press(&mut recorder, KeyCode::Up);
        }
        for action in ['d', '!', 'y'] {
            press(&mut recorder, KeyCode::Char(action));
        }
        self.save(&mut recorder, pictures, "list")?;

        press(&mut recorder, KeyCode::End);
        press(&mut recorder, KeyCode::Enter);
        self.save(&mut recorder, pictures, "message")?;

        press(&mut recorder, KeyCode::Char('r'));
        // As plain text, for the colors of the quotes.
        recorder.press(KeyCode::Char('t'), KeyModifiers::CONTROL, 0);
        press(&mut recorder, KeyCode::Tab);
        self.save(&mut recorder, pictures, "reply")
    }

    /// The terminal, with a client that is configured to use the theme.
    fn terminal(&self, themes: &Path) -> Result<TerminalTheme> {
        let theme = match self.name {
            "default" => self.background.into(),
            "mono" => ThemeKind::Mono.into(),
            name => {
                let path = themes.join(name).with_extension("toml");
                let config: Table = fs::read_to_string(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?
                    .parse()?;
                let settings = config["colors"].as_table().context("no colors")?;
                let colors = Box::leak(Box::new(DEFAULT_COLORS.with(settings)?));
                Theme::new(self.background, colors)
            }
        };
        Ok(TerminalTheme::Custom {
            fg: self.fg,
            bg: self.bg,
            theme,
        })
    }

    fn save(&self, recorder: &mut Recorder, pictures: &Path, view: &str) -> Result<()> {
        let background = match self.background {
            ThemeKind::Light => "light",
            _ => "dark",
        };
        recorder.still(
            &pictures.join(format!("{}-{background}-{view}.png", self.name)),
            1.0,
        )
    }
}
