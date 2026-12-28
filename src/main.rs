mod action_bar;
mod action_menu;
mod app;
mod backend;
mod browser_page;
mod cache;
mod calendar;
mod clipboard;
mod clock;
mod command_history;
mod compose_body;
mod contacts;
mod help;
mod links;
mod mail_html;
mod mailto;
mod model;
mod mouse;
mod openpgp;
mod paths;
mod plaintext;
mod private_file;
mod scroll;
mod search_query;
mod shell;
mod signatures;
mod terminal;
#[cfg(test)]
mod test_harness;
mod theme_files;
mod threads;
mod ui;
mod unsubscribe;
mod viewer;
mod welcome;

use crate::action_bar::Flash;
use crate::app::{AccountDescriptor, App, EditorFormat, EditorSettings, PlainTextLists};
use crate::backend::{
    MailBackend,
    imap::{ImapBackend, ImapConfig, Security, Server},
    jmap::{JmapAuth, JmapBackend, JmapConfig, WebInterface},
    mock::MockBackend,
    oauth::{self, OAuthCredential},
    unavailable::UnavailableBackend,
    web::WebAddress,
};
use crate::cache::{Cache, ContentLimit};
use crate::compose_body::Signature;
use crate::mouse::{Click, Clicks};
use crate::terminal::{Background, Screen, ThemePreference};
use crate::threads::{ThreadOrder, ThreadSettings};
use crate::ui::theme::{Colors, DEFAULT_COLORS};
use crate::welcome::Choice;
use anyhow::{Context, Result, anyhow};
use crossterm::event::{self, Event, MouseButton, MouseEventKind};
use mailto::Mailto;
use serde::Deserialize;
use std::{
    fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

const TICK_RATE: Duration = Duration::from_millis(100);

/// Where a JMAP account looks for its session object when the configuration
/// does not say.  FastMail is the provider this backend was written against.
const DEFAULT_JMAP_SESSION_URL: &str = "https://api.fastmail.com/jmap/session";

fn main() -> Result<()> {
    let options = match parse_args(std::env::args().skip(1))? {
        Invocation::Run(options) => options,
        Invocation::Help => {
            print_usage();
            return Ok(());
        }
        Invocation::Version => {
            println!("elma {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Invocation::Unknown(arg) => {
            eprintln!("Unknown argument: {arg}");
            print_usage();
            return Ok(());
        }
    };
    let Options {
        demo_mode,
        no_colour,
        login,
        config,
        compose,
    } = options;

    if let Some(message) = &compose {
        for path in &message.attachments {
            check_attachment(path)?;
        }
    }

    let config_file = ConfigFile::new(config);
    let config = config_file.load()?;

    let exposure = config
        .as_ref()
        .and_then(|config| config_file.exposure(config));
    if let Some(warning) = &exposure {
        eprintln!("Warning: {warning}");
    }

    // Sign-in runs with the terminal to itself, before the alternate screen is
    // entered: it has a URL to show and a browser to wait for.
    if let Some(account) = login {
        return sign_in_to_account(config, &config_file, account.as_deref());
    }

    let theme = ThemePreference::resolve(
        no_colour,
        config.as_ref().and_then(|config| config.theme.as_deref()),
        config.as_ref().and_then(|config| config.background),
        terminal::no_colour_in_env(),
    )
    .with_context(|| format!("invalid theme in {config_file}"))?;

    let colors = match &config {
        Some(config) => {
            let colors = colors_from_config(config, &paths::theme_dirs())
                .with_context(|| format!("invalid colors in {config_file}"))?;
            // They are drawn with until Elma quits.
            Box::leak(Box::new(colors))
        }
        None => &DEFAULT_COLORS,
    };

    // Like `--login`, before the alternate screen is entered.
    if !demo_mode && let Some(config) = &config {
        sign_in_where_missing(config);
    }

    let plain_text_lists = PlainTextLists::parse(
        config
            .as_ref()
            .and_then(|config| config.plain_text_lists.as_deref())
            .unwrap_or_default(),
    )
    .with_context(|| format!("invalid plain_text_lists in {config_file}"))?;

    let editor = EditorSettings {
        command: config.as_ref().and_then(|config| config.editor.clone()),
        format: config
            .as_ref()
            .and_then(|config| config.editor_format)
            .unwrap_or_default(),
    };

    // Workers that find a key locked ask through `asker`; the UI answers
    // from `prompts`.
    let prompts =
        pgp_settings(config.as_ref().and_then(|config| config.pgp.as_ref())).map(|settings| {
            let (asker, prompts) = openpgp::prompt::channel();
            openpgp::install(openpgp::Crypto::new(settings, Box::new(asker)));
            prompts
        });

    let threads = config
        .as_ref()
        .map(Config::thread_settings)
        .unwrap_or_default();

    let mouse = config
        .as_ref()
        .and_then(|config| config.mouse)
        .unwrap_or(true);

    let configured = if demo_mode {
        None
    } else {
        let cache = open_cache(
            config.as_ref().and_then(|config| config.cache.as_ref()),
            paths::cache_dir(),
        )
        .with_context(|| format!("invalid cache settings in {config_file}"))?;
        accounts_from_config(config, cache.as_ref())?
    };
    // The demo mailbox has nobody in it worth remembering, and is to leave no
    // traces.
    let keeps_memory = configured.is_some();
    let mut screen = None;
    let Accounts {
        accounts,
        first_usable,
        mut problems,
    } = match configured {
        Some(accounts) => accounts,
        None => {
            if !demo_mode {
                let (mut terminal, theme) =
                    terminal::init(theme, colors, mouse).context("failed to set up terminal")?;
                let config_path = config_file.to_string();
                if welcome(&mut terminal, theme, &config_path)? == Choice::Quit {
                    drop(terminal);
                    println!("{}", welcome::plain_text(&config_path));
                    return Ok(());
                }
                screen = Some((terminal, theme));
            }
            Accounts::demo()
        }
    };
    let default_signature = match std::env::home_dir() {
        Some(home) if !demo_mode => read_default_signature(&home.join(".signature"))
            .unwrap_or_else(|err| {
                problems.push(format!("The default signature cannot be used: {err:#}."));
                None
            }),
        _ => None,
    };
    for problem in &problems {
        eprintln!("Warning: {problem}");
    }

    let mut app = App::new(accounts).context("failed to initialize application state")?;
    app.start_with_account(first_usable);
    if let Some(prompts) = prompts {
        app.listen_for_passphrases(prompts);
    }
    app.set_plain_text_lists(plain_text_lists);
    app.set_editor(editor);
    app.set_default_signature(default_signature);
    app.set_threads(threads);
    app.set_mouse(mouse);
    if keeps_memory {
        app.set_address_book(contacts::AddressBook::at_default_path());
        app.set_command_history(command_history::CommandHistory::at_default_path());
    }
    // What was printed above is out of sight while the interface is up.
    let notices: Vec<_> = problems.into_iter().chain(exposure).collect();
    if !notices.is_empty() {
        app.set_startup_notice(notices.join("  "));
    }
    if let Some(NewMessage { mail, attachments }) = compose {
        app.compose_message(mail, attachments)?;
    }
    let screen = match screen {
        Some(screen) => screen,
        None => terminal::init(theme, colors, mouse).context("failed to set up terminal")?,
    };
    run(&mut app, screen).context("failed while running application loop")
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Run(Options),
    Help,
    Version,
    /// An argument that means nothing to Elma.
    Unknown(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    demo_mode: bool,
    no_colour: bool,
    /// Sign in instead of starting, to the account named, if one is.
    login: Option<Option<String>>,
    /// The configuration file to read instead of the usual one.
    config: Option<PathBuf>,
    /// The message to start with.
    compose: Option<NewMessage>,
}

/// A message as far as the command line has it.
#[derive(Debug, Default, PartialEq, Eq)]
struct NewMessage {
    mail: Mailto,
    attachments: Vec<String>,
}

/// Fail for a file that cannot be attached, while there is still a terminal to
/// say so on.
fn check_attachment(path: &str) -> Result<()> {
    let file = fs::metadata(path).with_context(|| format!("unable to attach {path}"))?;
    if !file.is_file() {
        return Err(anyhow!("unable to attach {path}: it is not a file"));
    }
    Ok(())
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Invocation> {
    let mut args = args.peekable();
    let mut options = Options::default();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-D" | "--demo" => options.demo_mode = true,
            "--no-color" | "--no-colour" => options.no_colour = true,
            "-L" | "--login" => {
                // The account is optional: with a single OAuth account there is
                // nothing to disambiguate.
                options.login = Some(args.next_if(|next| !next.starts_with('-')));
            }
            "--config" => {
                let path = args
                    .next_if(|next| !next.is_empty() && !next.starts_with('-'))
                    .ok_or_else(|| anyhow!("--config needs the path of a configuration file"))?;
                options.config = Some(PathBuf::from(path));
            }
            "--to" | "--cc" | "--bcc" | "--subject" | "--body" | "--attach" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow!("{arg} needs to be followed by a value"))?;
                let message = options.compose.get_or_insert_default();
                match arg.as_str() {
                    "--to" => message.mail.to.push(value),
                    "--cc" => message.mail.cc.push(value),
                    "--bcc" => message.mail.bcc.push(value),
                    "--subject" => message.mail.subject = value,
                    "--body" => message.mail.body = value,
                    _ => message.attachments.push(value),
                }
            }
            "-V" | "--version" => return Ok(Invocation::Version),
            "-h" | "--help" => return Ok(Invocation::Help),
            _ => {
                let Some(link) = Mailto::parse(&arg) else {
                    return Ok(Invocation::Unknown(arg));
                };
                let mail = &mut options.compose.get_or_insert_default().mail;
                mail.to.extend(link.to);
                mail.cc.extend(link.cc);
                mail.bcc.extend(link.bcc);
                // What the options say goes before the link.
                if mail.subject.is_empty() {
                    mail.subject = link.subject;
                }
                if mail.body.is_empty() {
                    mail.body = link.body;
                }
            }
        }
    }

    Ok(Invocation::Run(options))
}

/// Say how to configure an account, and wait for the user to decide what to do
/// without one.
fn welcome(terminal: &mut Screen, theme: ui::Theme, config_path: &str) -> Result<Choice> {
    let clicks = Clicks::default();
    loop {
        terminal
            .draw(|frame| ui::render_welcome(frame, config_path, theme, &clicks))
            .context("failed to render frame")?;
        let key = match event::read().context("failed to read event")? {
            Event::Key(key) => key,
            Event::Mouse(event) if event.kind == MouseEventKind::Down(MouseButton::Left) => {
                match clicks.at((event.column, event.row).into()) {
                    Some(Click::Key(key)) => key,
                    _ => continue,
                }
            }
            _ => continue,
        };
        if let Some(choice) = Choice::from_key(&key) {
            return Ok(choice);
        }
    }
}

fn run(app: &mut App, (mut terminal, theme): (Screen, ui::Theme)) -> Result<()> {
    loop {
        app.poll_backend_events();

        // Something -- the editor -- had the screen and wiped what the renderer
        // drew, so the next frame cannot be a diff against it.
        if app.take_full_redraw() {
            terminal
                .clear()
                .context("failed to repaint after returning from a child process")?;
        }

        terminal
            .draw(|frame| ui::render(frame, app, theme))
            .context("failed to render frame")?;

        if app.should_quit() {
            return Ok(());
        }

        // A highlighted entry of the action bar does not wait for the next tick.
        let timeout = app
            .action_bar_flash()
            .and_then(Flash::remaining)
            .map_or(TICK_RATE, |remaining| remaining.min(TICK_RATE));
        if event::poll(timeout).context("failed to poll for events")? {
            match event::read().context("failed to read event")? {
                Event::Key(key) => app.handle_key(key).context("failed to handle key event")?,
                // Drawing the next frame is all it takes.
                Event::Resize(_, _) => {}
                Event::Mouse(event) => app
                    .handle_mouse(event)
                    .context("failed to handle mouse event")?,
                Event::Paste(text) => app
                    .handle_paste_text(&text)
                    .context("failed to handle paste event")?,
                Event::FocusGained | Event::FocusLost => {}
            }
        }
    }
}

const USAGE: &str = "\
elma - A terminal-based mail client

USAGE:
    elma [OPTIONS] [MAILTO-URL]

OPTIONS:
    -D, --demo             Show a built-in demo mailbox instead of the configured
                           accounts
        --no-color         Draw without colour, in bold and reverse video only
                           (also honours the NO_COLOR environment variable)
    -L, --login [ACCOUNT]  Sign in to a JMAP account in the browser and
                           store the token, then exit
        --config <PATH>    Read this configuration file instead of
                           ~/.config/elma/config.toml
        --to <ADDRESS>     Start with a new message to this address
        --cc <ADDRESS>     ... with a copy to this one
        --bcc <ADDRESS>    ... with a blind copy to this one
        --subject <TEXT>   ... with this subject
        --body <TEXT>      ... with this text
        --attach <FILE>    ... with this file attached
                           (--to, --cc, --bcc and --attach can be repeated)
    -V, --version          Show the version
    -h, --help             Show this help message";

fn print_usage() {
    println!("{USAGE}");
}

/// The accounts to open, usable or not.
struct Accounts {
    accounts: Vec<AccountDescriptor>,
    /// The one to start with.
    first_usable: usize,
    /// What is wrong with those that are not usable.
    problems: Vec<String>,
}

impl Accounts {
    fn demo() -> Self {
        Self {
            accounts: vec![AccountDescriptor::new(
                "Demo",
                Arc::new(MockBackend::demo()),
            )],
            first_usable: 0,
            problems: Vec::new(),
        }
    }
}

/// The configuration file of this run: the one `--config` names, or else the
/// one in the [usual place](paths::config_file).
struct ConfigFile {
    /// `None` if there is no home directory to look in.
    path: Option<PathBuf>,
    /// Whether `--config` named it.  Such a file has to exist: starting with
    /// the demo mailbox instead would hide a mistyped path.
    named: bool,
}

impl ConfigFile {
    fn new(named: Option<PathBuf>) -> Self {
        Self {
            named: named.is_some(),
            path: named.or_else(paths::config_file),
        }
    }

    /// Read and parse the file, if there is one.
    ///
    /// Everything the file configures is worked out from the one value this
    /// returns, so a run cannot end up reading it twice and disagreeing with
    /// itself.
    fn load(&self) -> Result<Option<Config>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };

        if !self.named && !path.exists() {
            return Ok(None);
        }

        let raw = fs::read_to_string(path)
            .with_context(|| format!("unable to read configuration file {self}"))?;
        let mut config = parse_config(&raw)
            .with_context(|| format!("unable to parse configuration file {self}"))?;
        config.folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(Some(config))
    }

    /// What to say if `config`, read from this file, has a password or token
    /// in it that other users of the machine can get at.
    #[cfg(unix)]
    fn exposure(&self, config: &Config) -> Option<String> {
        use std::os::unix::fs::PermissionsExt;

        const GROUP_AND_OTHERS: u32 = 0o077;

        let path = self.path.as_ref()?;
        let mode = fs::metadata(path).ok()?.permissions().mode();
        if !config.holds_credentials() || mode & GROUP_AND_OTHERS == 0 {
            return None;
        }
        Some(format!(
            "{self} contains credentials and is accessible by other users; run `chmod go-rwx {}`",
            shell_words::quote(&path.to_string_lossy())
        ))
    }

    /// Only Unix permissions are checked.
    #[cfg(not(unix))]
    fn exposure(&self, _config: &Config) -> Option<String> {
        None
    }
}

/// Parse the configuration, saying where in it a mistake is.
///
/// TOML's own rendering of an error quotes the line it is on, which would put
/// the password of a misspelt `pasword = "..."` on the screen.
fn parse_config(raw: &str) -> Result<Config> {
    toml::from_str(raw).map_err(|err| {
        let message = err.message();
        match err.span().and_then(|span| raw.get(..span.start)) {
            Some(before) => {
                let line = before.matches('\n').count() + 1;
                let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
                anyhow!("line {line}, column {column}: {message}")
            }
            None => anyhow!("{message}"),
        }
    })
}

/// Where the configuration is, or would be, for a message about it.
impl std::fmt::Display for ConfigFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.path {
            Some(path) => path.display().fmt(f),
            None => f.write_str(paths::CONFIG_FILE),
        }
    }
}

/// What to draw with: the default colors, below those of the theme that is picked by
/// its name, which is in one of the `folders`, below those of the configuration itself.
fn colors_from_config(config: &Config, folders: &[PathBuf]) -> Result<Colors> {
    let mut colors = DEFAULT_COLORS.clone();
    if let Some(name) = &config.theme
        && ThemePreference::parse(name).is_none()
    {
        let theme = theme_files::load(name.trim(), folders).context("in \"theme\"")?;
        colors = colors
            .with(&theme.colors)
            .with_context(|| format!("invalid theme {}", theme.path.display()))?;
    }
    match &config.colors {
        Some(settings) => colors.with(settings),
        None => Ok(colors),
    }
}

/// Set up every configured account.
///
/// One that is not configured properly keeps none of the others from being
/// used: it is listed with them and says what is wrong when opened.  Only when
/// there is no other is that an error.
///
/// `None` if there is no account at all.
fn accounts_from_config(config: Option<Config>, cache: Option<&Cache>) -> Result<Option<Accounts>> {
    let Some(config) = config else {
        return Ok(None);
    };

    // Whether or not they can be used at the moment.
    let users: Vec<String> = config
        .accounts
        .iter()
        .flatten()
        .flat_map(|entry| [&entry.email, &entry.username])
        .flatten()
        .cloned()
        .collect();
    let mut accounts = Vec::new();
    let mut first_usable = None;
    let mut errors = Vec::new();
    let mut problems = Vec::new();
    let folder = config.folder;
    for (idx, entry) in config.accounts.into_iter().flatten().enumerate() {
        let label = account_label(&entry, idx);
        let signature_files = (entry.signature.clone(), entry.signature_text.clone());
        match build_account_from_config(entry, idx, cache) {
            Ok(mut account) => {
                let (signature, text) = signature_files;
                // Mail can be sent without one.
                let mut read = |path: Option<String>| {
                    let content = read_signature(&path?, &folder);
                    content
                        .map_err(|err| {
                            problems.push(format!(
                                "The signature of account '{label}' cannot be used: {err:#}."
                            ));
                        })
                        .ok()
                };
                let is_html = signature.as_deref().is_some_and(is_html_file);
                account.signature =
                    build_signature(read(signature), is_html, read(text).as_deref());
                first_usable.get_or_insert(idx);
                accounts.push(account);
            }
            Err(err) => {
                let reason = format!("{err:#}");
                problems.push(format!("Account '{label}' cannot be used: {reason}."));
                errors.push(err);
                accounts.push(AccountDescriptor::new(
                    label,
                    Arc::new(UnavailableBackend::new(reason)),
                ));
            }
        }
    }

    if accounts.is_empty() {
        return Ok(None);
    }
    if first_usable.is_none() {
        return Err(if errors.len() == 1 {
            errors.remove(0)
        } else {
            anyhow!("no account can be used:\n{}", problems.join("\n"))
        });
    }
    if let Some(cache) = cache.cloned() {
        std::thread::spawn(move || cache.remove_forgotten(&users));
    }
    Ok(Some(Accounts {
        accounts,
        first_usable: first_usable.unwrap_or(0),
        problems,
    }))
}

/// The content of a signature file.  A relative path starts at `folder`, the one
/// with the configuration, and cannot lead out of it.
fn read_signature(path: &str, folder: &Path) -> Result<String> {
    let path = expand_home(path);
    if path.is_relative() && path.components().any(|part| part == Component::ParentDir) {
        return Err(anyhow!(
            "{} is a relative path with \"..\" in it",
            path.display()
        ));
    }
    let path = folder.join(path);
    fs::read_to_string(&path).with_context(|| format!("unable to read {}", path.display()))
}

/// The signature in `~/.signature`, which is what other programs use as well.
fn read_default_signature(path: &Path) -> Result<Option<Signature>> {
    // It may also be a pipe, and reading from that could take forever.
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("unable to read {}", path.display()))?;
    Ok(Signature::from_text(&text))
}

fn is_html_file(path: &str) -> bool {
    let extension = Path::new(path).extension();
    extension.is_some_and(|extension| {
        extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
    })
}

/// The signature from the content of its files.  `text` is used for the plain
/// text of a message, and for all of it if there is nothing else.
fn build_signature(
    content: Option<String>,
    is_html: bool,
    text: Option<&str>,
) -> Option<Signature> {
    let content = content.unwrap_or_default();
    let text = text.unwrap_or_default();
    let signature = if is_html {
        Signature::from_html(&content)
    } else {
        Signature::from_text(&content)
    };
    match signature {
        Some(signature) => Some(signature.with_text(text)),
        None => Signature::from_text(text),
    }
}

/// The cache in `folder` the way it is configured, if there is to be one.
fn open_cache(config: Option<&CacheConfig>, folder: Option<PathBuf>) -> Result<Option<Cache>> {
    let headers = config.and_then(|config| config.headers).unwrap_or(true);
    let content = match config.and_then(|config| config.content.as_ref()) {
        // Which messages are still there is known from the headers.
        None if !headers => ContentLimit::Nothing,
        None | Some(CachedContent::All(true)) => ContentLimit::Everything,
        Some(CachedContent::All(false)) => ContentLimit::Nothing,
        Some(CachedContent::UpTo(size)) => ContentLimit::Bytes(parse_size(size)?),
    };
    if !headers && content != ContentLimit::Nothing {
        return Err(anyhow!("content cannot be kept without headers"));
    }
    Ok(folder.map(|folder| Cache::new(folder, headers, content)))
}

/// A number of bytes, such as `500 MB`.
fn parse_size(size: &str) -> Result<u64> {
    let size = size.trim();
    let digits = size.find(|c: char| !c.is_ascii_digit());
    let (number, unit) = size.split_at(digits.unwrap_or(size.len()));
    let factor = match unit.trim().to_ascii_uppercase().as_str() {
        "KB" => Some(1_000),
        "MB" => Some(1_000_000),
        "GB" => Some(1_000_000_000),
        _ => None,
    };
    number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .zip(factor)
        .and_then(|(number, factor)| number.checked_mul(factor))
        .ok_or_else(|| anyhow!("{size:?} is not a size like \"500 MB\" or \"2 GB\""))
}

fn build_account_from_config(
    mut config: AccountConfig,
    index: usize,
    cache: Option<&Cache>,
) -> Result<AccountDescriptor> {
    let backend_name = config.backend.to_ascii_lowercase();
    match backend_name.as_str() {
        "gmail" => {
            let username = config
                .email
                .or(config.username)
                .ok_or_else(|| anyhow!("accounts[{index}].email missing for Gmail backend"))?;
            let password = Secret::new(
                config.password,
                config.password_command,
                format!("accounts[{index}].password"),
            )?
            .ok_or_else(|| anyhow!("accounts[{index}].password missing for Gmail backend"))?
            .reveal()?;
            let mut backend = ImapBackend::gmail(&username, password)
                .with_context(|| format!("failed to initialize Gmail backend for {username}"))?;
            if let Some(display_name) = &config.display_name {
                backend = backend.with_display_name(display_name);
            }
            if let Some(cache) = cache {
                backend = backend.with_cache(cache);
            }
            let name = config.name.unwrap_or(username);
            Ok(AccountDescriptor::new(name, Arc::new(backend)))
        }
        "imap" => {
            let imap = imap_setup_from_config(&mut config, index)?;
            let name = config.name.unwrap_or_else(|| imap.email.clone());
            let mut backend = ImapBackend::new(imap)
                .with_context(|| format!("failed to initialize IMAP backend for {name}"))?;
            if let Some(cache) = cache {
                backend = backend.with_cache(cache);
            }
            Ok(AccountDescriptor::new(name, Arc::new(backend)))
        }
        "demo" => {
            let name = config.name.unwrap_or("Demo".to_string());
            let backend: Arc<dyn MailBackend> = Arc::new(MockBackend::demo());
            Ok(AccountDescriptor::new(name, backend))
        }
        "jmap" => {
            if config.display_name.is_some() {
                return Err(anyhow!(
                    "accounts[{index}].display_name: a JMAP account sends mail under the name \
                     set on the server"
                ));
            }
            let JmapSetup {
                username,
                config: jmap,
            } = jmap_setup_from_config(&mut config, index)?;
            let mut backend = JmapBackend::new(jmap)
                .with_context(|| format!("failed to initialize JMAP backend for {username}"))?;
            if let Some(cache) = cache {
                backend = backend.with_cache(cache);
            }
            let name = config.name.unwrap_or(username);
            Ok(AccountDescriptor::new(name, Arc::new(backend)))
        }
        "" => Err(anyhow!("accounts[{index}].backend missing")),
        other => Err(anyhow!("accounts[{index}]: unsupported backend '{other}'")),
    }
}

/// A JMAP account worked out from one `[[accounts]]` entry.
///
/// Safe to format: the credential it carries is inside [`JmapConfig`], whose
/// `Debug` redacts it.
#[derive(Debug)]
struct JmapSetup {
    /// Who we are logging in as, also the account's name unless one is given.
    username: String,
    config: JmapConfig,
}

/// A password or token as the configuration gives it: written out, or as a
/// command that prints it.
enum Secret {
    Value(String),
    Command {
        command: String,
        /// The setting the command comes from, for a message about it.
        setting: String,
    },
}

impl Secret {
    /// What an entry says about `setting`, which is one or the other: with
    /// both, there is no telling which one is out of date.
    fn new(
        value: Option<String>,
        command: Option<String>,
        setting: String,
    ) -> Result<Option<Self>> {
        match (value, command) {
            (Some(_), Some(_)) => Err(anyhow!(
                "{setting} and {setting}_command are both set; remove one of them"
            )),
            (Some(value), None) => Ok(Some(Self::Value(value))),
            (None, Some(command)) => Ok(Some(Self::Command {
                command,
                setting: format!("{setting}_command"),
            })),
            (None, None) => Ok(None),
        }
    }

    /// The secret itself, running the command if there is one.
    ///
    /// That is the first line the command prints, as password managers keep
    /// notes below the password.  The command has the terminal to itself --
    /// this runs before the interface comes up -- so it can ask for a master
    /// password.  Its output stays out of every error.
    fn reveal(self) -> Result<String> {
        let (command, setting) = match self {
            Self::Value(value) => return Ok(value),
            Self::Command { command, setting } => (command, setting),
        };

        let output = shell::command(&command)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("{setting} could not be run"))?;
        if !output.status.success() {
            return Err(anyhow!("{setting} failed: {}", output.status));
        }
        let printed = String::from_utf8(output.stdout)
            .map_err(|_| anyhow!("{setting} printed something that is not UTF-8"))?;
        match printed.lines().next() {
            Some(secret) if !secret.is_empty() => Ok(secret.to_string()),
            _ => Err(anyhow!("{setting} printed nothing on its first line")),
        }
    }
}

/// Which credential an account signs in with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthKind {
    /// A sign-in kept outside the configuration file, renewed as it expires.
    OAuth,
    /// A password, sent as HTTP Basic.
    Password,
    /// An API token, sent as a bearer token.
    Token,
}

/// What `auth` says, or -- when it says nothing -- what the entry implies.
///
/// An entry carrying no credential at all is read as OAuth: a configuration file
/// with no secret in it is the normal shape of an account that signs in through
/// the browser.
fn auth_kind(config: &AccountConfig, index: usize) -> Result<AuthKind> {
    match config
        .auth
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("oauth" | "oauth2") => Ok(AuthKind::OAuth),
        Some("password" | "basic") => Ok(AuthKind::Password),
        Some("token" | "bearer") => Ok(AuthKind::Token),
        Some(other) => Err(anyhow!(
            "accounts[{index}].auth: unknown value '{other}' (expected \"oauth\", \"password\" \
             or \"token\")"
        )),
        None if config.token.is_some() || config.token_command.is_some() => Ok(AuthKind::Token),
        None if config.password.is_some() || config.password_command.is_some() => {
            Ok(AuthKind::Password)
        }
        None => Ok(AuthKind::OAuth),
    }
}

/// The endpoint and account name a JMAP entry points at.
///
/// Shared by the account builder and `--login`, so a sign-in is stored under the
/// same endpoint the backend will later look for it under.
fn jmap_endpoint(config: &mut AccountConfig, index: usize) -> Result<(String, String)> {
    let username = config
        .username
        .take()
        .or_else(|| config.email.clone())
        .ok_or_else(|| anyhow!("accounts[{index}].username missing for JMAP backend"))?;

    let mut base_url = config
        .url
        .take()
        .unwrap_or_else(|| DEFAULT_JMAP_SESSION_URL.to_string());
    normalize_fastmail_url(&mut base_url);
    Ok((base_url, username))
}

/// Translate an `[[accounts]]` entry into the parameters the JMAP backend takes.
///
/// Kept apart from [`build_account_from_config`] so the mapping -- which
/// endpoint, which credentials, which hosts a redirect may go to -- is testable
/// without building a backend or touching the network.
///
/// Any of the three credentials works: a browser sign-in (the default), a
/// `password` sent as HTTP Basic, or a `token` sent as a bearer token.
/// The servers of an `imap` account, and how to sign in to them.
fn imap_setup_from_config(config: &mut AccountConfig, index: usize) -> Result<ImapConfig> {
    let email = config
        .email
        .take()
        .ok_or_else(|| anyhow!("accounts[{index}].email missing for IMAP backend"))?;
    let password = Secret::new(
        config.password.take(),
        config.password_command.take(),
        format!("accounts[{index}].password"),
    )?
    .ok_or_else(|| anyhow!("accounts[{index}].password missing for IMAP backend"))?;
    let smtp_password = Secret::new(
        config.smtp_password.take(),
        config.smtp_password_command.take(),
        format!("accounts[{index}].smtp_password"),
    )?;
    let imap = mail_server(
        config.imap_host.take(),
        config.imap_port,
        config.imap_security.as_deref(),
        &format!("accounts[{index}].imap"),
        [(993, Security::Tls), (143, Security::StartTls)],
    )?;
    let smtp = mail_server(
        config.smtp_host.take(),
        config.smtp_port,
        config.smtp_security.as_deref(),
        &format!("accounts[{index}].smtp"),
        [(465, Security::Tls), (587, Security::StartTls)],
    )?;

    // Commands are run last, once nothing else can be wrong.
    let password = password.reveal()?;
    let smtp_password = match smtp_password {
        Some(secret) => secret.reveal()?,
        None => password.clone(),
    };
    let username = config.username.take().unwrap_or_else(|| email.clone());
    Ok(ImapConfig {
        display_name: config
            .display_name
            .take()
            .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|name| !name.is_empty()),
        email,
        imap,
        smtp_username: config
            .smtp_username
            .take()
            .unwrap_or_else(|| username.clone()),
        username,
        password,
        smtp,
        smtp_password,
    })
}

/// What the settings that start with `setting` say about a server.  `usual`
/// has the ports for a connection with TLS, and for one that begins without.
///
/// Port and security follow from each other, and with neither it is TLS.
fn mail_server(
    host: Option<String>,
    port: Option<u16>,
    security: Option<&str>,
    setting: &str,
    usual: [(u16, Security); 2],
) -> Result<Server> {
    let host = host
        .filter(|host| !host.trim().is_empty())
        .ok_or_else(|| anyhow!("{setting}_host missing for IMAP backend"))?;
    let [(tls_port, _), (plain_port, _)] = usual;
    let security = match security.map(str::to_ascii_lowercase).as_deref() {
        Some("tls") => Security::Tls,
        Some("starttls") => Security::StartTls,
        Some("none") => Security::None,
        Some(other) => {
            return Err(anyhow!(
                "{setting}_security: '{other}' is not one of tls, starttls and none"
            ));
        }
        None => usual
            .into_iter()
            .find(|(usual, _)| Some(*usual) == port)
            .map_or(Security::Tls, |(_, security)| security),
    };
    let port = port.unwrap_or(match security {
        Security::Tls => tls_port,
        Security::StartTls | Security::None => plain_port,
    });
    Ok(Server {
        host: host.trim().to_string(),
        port,
        security,
    })
}

fn jmap_setup_from_config(config: &mut AccountConfig, index: usize) -> Result<JmapSetup> {
    let kind = auth_kind(config, index)?;
    let (base_url, username) = jmap_endpoint(config, index)?;
    let host_is_fastmail = url_host(&base_url).is_some_and(is_fastmail_host);
    // How the account is addressed on the command line, and in the message that
    // asks the user to sign in.
    let label = config.name.clone().unwrap_or_else(|| username.clone());

    let auth = match kind {
        AuthKind::OAuth => {
            let store = oauth::TokenStore::at_default_path()?;
            // Looking the sign-in up is left to the first request: an account
            // nobody has signed into yet should not stop the others from
            // starting, it should say what to do when its mailbox is opened.
            JmapAuth::OAuth(Arc::new(OAuthCredential::new(
                store, &base_url, &username, &label,
            )))
        }
        AuthKind::Token => JmapAuth::Bearer {
            token: Secret::new(
                config.token.take(),
                config.token_command.take(),
                format!("accounts[{index}].token"),
            )?
            .ok_or_else(|| anyhow!("accounts[{index}].token missing for a token sign-in"))?
            .reveal()?,
        },
        AuthKind::Password => {
            let password = Secret::new(
                config.password.take(),
                config.password_command.take(),
                format!("accounts[{index}].password"),
            )?
            .ok_or_else(|| anyhow!("accounts[{index}].password missing for a password sign-in"))?;
            // FastMail's app-specific passwords cover IMAP, POP, SMTP, CalDAV and
            // CardDAV, but not JMAP: every JMAP endpoint answers a Basic header
            // with `401 Invalid Authorization header, not bearer` before it ever
            // looks at the credentials, and advertises bearer as the only method
            // it accepts (`.well-known/oauth-protected-resource/jmap/session`).
            // Letting the account through would trade this explanation for that
            // bare 401 on the first folder load, so say it here instead.  Should
            // FastMail start accepting Basic, this is the check to drop.
            if host_is_fastmail {
                return Err(anyhow!(
                    "accounts[{index}]: {base_url} is FastMail's JMAP API, which does not accept \
                     passwords -- app-specific passwords work for IMAP, POP, SMTP, CalDAV and \
                     CardDAV, but not for JMAP. Drop the password and run `elma --login {label}` to \
                     sign in through the browser, or create an API token with the \"Mail\" scope \
                     under Settings -> Privacy & Security -> Manage API tokens and configure it \
                     as `token = \"...\"`."
                ));
            }
            JmapAuth::Basic {
                username: username.clone(),
                password: password.reveal()?,
            }
        }
    };

    let mut trusted_hosts = config.redirect_hosts.take().unwrap_or_default();
    if let Some(host) = url_host(&base_url) {
        if !trusted_hosts
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(host))
        {
            trusted_hosts.push(host.to_string());
        }
        if host_is_fastmail {
            extend_fastmail_hosts(&mut trusted_hosts);
        }
    }

    let address = |key: &str, configured: Option<String>, fastmail: &str| {
        configured
            .or_else(|| host_is_fastmail.then(|| fastmail.to_string()))
            .map(|address| WebAddress::parse(&address))
            .transpose()
            .with_context(|| format!("accounts[{index}].{key}"))
    };
    let web = WebInterface {
        message: address(
            "web_message_url",
            config.web_message_url.take(),
            // A search leaves out Spam and Trash, unless told otherwise.
            "https://app.fastmail.com/mail/search:msgid:{message_id}%20in%3A*",
        )?,
        folder: address(
            "web_folder_url",
            config.web_folder_url.take(),
            "https://app.fastmail.com/mail/{folder}/",
        )?,
    };

    Ok(JmapSetup {
        config: JmapConfig {
            base_url,
            auth,
            trusted_hosts,
            username: username.clone(),
            web,
        },
        username,
    })
}

/// Sign in to one JMAP account in the browser and keep the result.
///
/// Runs instead of the application rather than inside it: the flow has a URL to
/// show, a browser to wait for, and nothing to draw.
fn sign_in_to_account(
    config: Option<Config>,
    config_file: &ConfigFile,
    requested: Option<&str>,
) -> Result<()> {
    let entries = config
        .and_then(|config| config.accounts)
        .unwrap_or_default();
    let mut candidates: Vec<(usize, AccountConfig)> = entries
        .into_iter()
        .enumerate()
        .filter(|(_, entry)| entry.backend.eq_ignore_ascii_case("jmap"))
        .collect();

    if candidates.is_empty() {
        return Err(anyhow!(
            "no JMAP account is configured in {config_file}, so there is nothing to sign in to"
        ));
    }

    let (index, config) = match requested {
        Some(requested) => {
            let position = candidates
                .iter()
                .position(|(_, entry)| account_matches(entry, requested))
                .ok_or_else(|| {
                    anyhow!(
                        "no JMAP account called '{requested}'. Configured: {}",
                        account_names(&candidates)
                    )
                })?;
            candidates.remove(position)
        }
        None if candidates.len() == 1 => candidates.remove(0),
        None => {
            return Err(anyhow!(
                "more than one JMAP account is configured; name the one to sign in to: {}",
                account_names(&candidates)
            ));
        }
    };

    if auth_kind(&config, index)? != AuthKind::OAuth {
        eprintln!(
            "Note: this account is configured with a password or token; signing in stores a \
             token but the account will keep using what is in the configuration file until \
             `auth = \"oauth\"` is set, or the password and token are removed."
        );
    }

    sign_in_with(config, index, &oauth::TokenStore::at_default_path()?)
}

/// Sign in, before the application starts, to every account that signs in
/// through the browser and has never done so.
///
/// Without this, such an account would start up only to report that it has no
/// sign-in, and send the user back to the shell for `elma --login`.  It runs
/// with the terminal still to itself, which the flow needs: a URL to show and a
/// browser to wait for.  A sign-in that fails is reported, and the application
/// starts without it -- the account says what is missing when it is opened,
/// and the others are usable meanwhile.
fn sign_in_where_missing(config: &Config) {
    let Ok(store) = oauth::TokenStore::at_default_path() else {
        return;
    };
    for (index, entry) in accounts_without_sign_in(config, &store) {
        let label = account_label(&entry, index);
        println!("{label} has not been signed in yet.");
        if let Err(err) = sign_in_with(entry, index, &store) {
            eprintln!();
            eprintln!("Signing in to {label} failed: {err:#}");
            eprintln!("Press Enter to start without it, or Ctrl-C to quit.");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        println!();
    }
}

/// The accounts in `config` that sign in through the browser and have no
/// sign-in in `store`.
///
/// An entry that cannot be made sense of is left out: building the account
/// says what is wrong with it, and better than a failed sign-in would.  So is
/// one whose sign-in cannot be looked up, for the same reason.
fn accounts_without_sign_in(
    config: &Config,
    store: &oauth::TokenStore,
) -> Vec<(usize, AccountConfig)> {
    config
        .accounts
        .iter()
        .flatten()
        .enumerate()
        .filter(|(index, entry)| {
            if !entry.backend.eq_ignore_ascii_case("jmap")
                || !matches!(auth_kind(entry, *index), Ok(AuthKind::OAuth))
            {
                return false;
            }
            // Looked up under the same endpoint the backend will use.
            let Ok((endpoint, username)) = jmap_endpoint(&mut (*entry).clone(), *index) else {
                return false;
            };
            matches!(store.find(&endpoint, &username), Ok(None))
        })
        .map(|(index, entry)| (index, entry.clone()))
        .collect()
}

/// Run the browser sign-in for one account and keep the result in `store`.
fn sign_in_with(mut config: AccountConfig, index: usize, store: &oauth::TokenStore) -> Result<()> {
    let scopes = config.scopes.clone();
    let (endpoint, username) = jmap_endpoint(&mut config, index)?;

    println!("Signing in to {endpoint} as {username}.");
    let signed_in = oauth::sign_in_blocking(&endpoint, &username, scopes.as_deref())?;
    store.save(&signed_in.credential)?;

    println!();
    println!(
        "Signed in as {username}. Token stored in {}.",
        store.path().display()
    );
    if let Some(expires_in) = signed_in.expires_in {
        println!("The access token is good for {} minutes.", expires_in / 60);
    }
    if signed_in.credential.refresh_token.is_some() {
        println!("It will be renewed automatically; there is no need to run this again.");
    } else {
        println!(
            "The server issued no refresh token, so this has to be repeated once the access \
             token runs out."
        );
    }
    Ok(())
}

/// Whether `name` addresses this account, by its name or its address.
fn account_matches(config: &AccountConfig, name: &str) -> bool {
    let candidates = [
        config.name.as_deref(),
        config.username.as_deref(),
        config.email.as_deref(),
    ];
    candidates
        .into_iter()
        .flatten()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

fn account_names(candidates: &[(usize, AccountConfig)]) -> String {
    candidates
        .iter()
        .map(|(index, entry)| account_label(entry, *index))
        .collect::<Vec<_>>()
        .join(", ")
}

/// How to refer to an account in a message: its name, or failing that its
/// address, or failing both its place in the file.
fn account_label(entry: &AccountConfig, index: usize) -> String {
    entry
        .name
        .clone()
        .or_else(|| entry.username.clone())
        .or_else(|| entry.email.clone())
        .unwrap_or_else(|| format!("accounts[{index}]"))
}

/// The `[pgp]` table.  Every field is optional: with none of them, GnuPG's
/// keyring and agent are used if GnuPG's home directory exists.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PgpConfig {
    /// `false` turns OpenPGP off altogether.
    enabled: Option<bool>,
    /// GnuPG's home directory, if not `$GNUPGHOME` or `~/.gnupg`.
    gnupg_home: Option<String>,
    /// `false` keeps gpg-agent out of it: only the key files below are used.
    use_agent: Option<bool>,
    /// `"elma"` (the default) asks for passphrases inside Elma; `"agent"`
    /// leaves it to the agent's own pinentry program.
    pinentry: Option<String>,
    /// Extra key files, public or secret, armored or binary.
    keys: Option<Vec<String>>,
    /// Sign new messages by default.
    sign: Option<bool>,
    /// Encrypt new messages by default.
    encrypt: Option<bool>,
    /// Fingerprint of the key to sign with, instead of the one matching the
    /// account's address.
    signing_key: Option<String>,
}

/// Work out the OpenPGP settings, or `None` when OpenPGP is off -- explicitly,
/// or because there is neither a GnuPG home nor a key file to read.
fn pgp_settings(config: Option<&PgpConfig>) -> Option<openpgp::Settings> {
    let default = PgpConfig::default();
    let config = config.unwrap_or(&default);
    if config.enabled == Some(false) {
        return None;
    }

    let mut settings = openpgp::Settings::from_environment();
    if let Some(home) = &config.gnupg_home {
        settings.gnupg_home = Some(expand_home(home));
    }
    settings.use_agent = config.use_agent.unwrap_or(true);
    settings.loopback_pinentry = !config
        .pinentry
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("agent"));
    settings.key_files = config
        .keys
        .iter()
        .flatten()
        .map(|path| expand_home(path))
        .collect();
    settings.sign_by_default = config.sign.unwrap_or(false);
    settings.encrypt_by_default = config.encrypt.unwrap_or(false);
    settings.signing_key = config.signing_key.clone();

    let has_home = settings
        .gnupg_home
        .as_deref()
        .is_some_and(|home| home.is_dir());
    if config.enabled.is_none() && !has_home && settings.key_files.is_empty() {
        return None;
    }
    Some(settings)
}

/// `~/` at the start of a configured path means the home directory.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// What to keep of the mail on the servers.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheConfig {
    /// Whether to keep what the message list shows.  Yes, unless told
    /// otherwise.
    headers: Option<bool>,
    /// How much of the messages themselves to keep.  All that were opened,
    /// unless told otherwise.
    content: Option<CachedContent>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, expecting = "expected true, false or a size like \"500 MB\"")]
enum CachedContent {
    All(bool),
    UpTo(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// `default`, which is what it is without this, or `mono` for no colour at all.
    /// Anything else is the name of a theme: see [`theme_files`].
    theme: Option<String>,
    /// Which of its colors a theme is drawn in: `dark`, `light`, or `auto` to ask
    /// the terminal, which is the default.
    background: Option<Background>,
    /// What to draw with instead of the default colors: see [`Colors`].
    colors: Option<toml::Table>,
    /// Whether to take clicks and the wheel, which keeps the terminal from
    /// selecting text with them.  Yes, unless told otherwise.
    mouse: Option<bool>,
    /// The editor to write messages in, instead of `$VISUAL` or `$EDITOR`.
    editor: Option<String>,
    /// What it is given: `"markdown"`, which is the default, or `"html"`.
    editor_format: Option<EditorFormat>,
    /// Whether the message list shows threads.  Yes, unless told otherwise.
    threads: Option<bool>,
    /// What puts a thread in its place: `"latest"`, which is the default, or
    /// `"first"`.
    thread_order: Option<ThreadOrder>,
    /// Whether threads start out folded.  No, unless told otherwise.
    fold_threads: Option<bool>,
    /// Whether an open message shows a map of its thread.  Yes, unless told
    /// otherwise.
    thread_map: Option<bool>,
    /// OpenPGP: see [`PgpConfig`].
    pgp: Option<PgpConfig>,
    /// See [`CacheConfig`].
    cache: Option<CacheConfig>,
    /// Mailing lists -- addresses, or `@domain` for every list at a host --
    /// that mail goes to as plain text alone, without the HTML alternative.
    plain_text_lists: Option<Vec<String>>,
    #[serde(alias = "accounts")]
    accounts: Option<Vec<AccountConfig>>,
    /// The folder the file is in, where relative paths of signatures start.
    #[serde(skip)]
    folder: PathBuf,
}

impl Config {
    fn thread_settings(&self) -> ThreadSettings {
        let default = ThreadSettings::default();
        ThreadSettings {
            enabled: self.threads.unwrap_or(default.enabled),
            order: self.thread_order.unwrap_or(default.order),
            folded: self.fold_threads.unwrap_or(default.folded),
            map: self.thread_map.unwrap_or(default.map),
        }
    }
}

#[cfg(unix)]
impl Config {
    /// Whether a password or token is written out in the file.
    fn holds_credentials(&self) -> bool {
        self.accounts.iter().flatten().any(|account| {
            account.password.is_some() || account.smtp_password.is_some() || account.token.is_some()
        })
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountConfig {
    /// What the account is called within Elma.
    name: Option<String>,
    /// The name mail from the account goes out under.
    display_name: Option<String>,
    /// A file with the signature, in HTML or plain text.
    signature: Option<String>,
    /// A file with the signature for the plain text of a message.  The HTML has
    /// it as well if there is no other one.
    signature_text: Option<String>,
    /// Which backend serves the account.  `type` is accepted as well: both
    /// spellings have been documented, and a configuration that names the older
    /// one would otherwise fail to parse at all.
    ///
    /// Empty if missing, which is a problem of this account alone.
    #[serde(alias = "type", default)]
    backend: String,
    email: Option<String>,
    password: Option<String>,
    /// A command that prints the password, instead of the password itself.
    password_command: Option<String>,
    username: Option<String>,
    /// The servers of an `imap` account.  Security is `"tls"`, `"starttls"` or
    /// `"none"`.
    imap_host: Option<String>,
    imap_port: Option<u16>,
    imap_security: Option<String>,
    smtp_host: Option<String>,
    smtp_port: Option<u16>,
    smtp_security: Option<String>,
    /// For an SMTP server that wants something else than the IMAP server.
    smtp_username: Option<String>,
    smtp_password: Option<String>,
    smtp_password_command: Option<String>,
    token: Option<String>,
    /// A command that prints the token, instead of the token itself.
    token_command: Option<String>,
    url: Option<String>,
    /// Where messages and folders are in the web interface of a `jmap` account.
    web_message_url: Option<String>,
    web_folder_url: Option<String>,
    /// Which credential to use: `"oauth"`, `"password"` or `"token"`.  Left out,
    /// the entry's own contents decide -- see [`auth_kind`].
    auth: Option<String>,
    /// OAuth scopes to ask for, for a server whose names Elma cannot guess.
    scopes: Option<Vec<String>>,
    #[serde(alias = "redirect_hosts")]
    redirect_hosts: Option<Vec<String>>,
}

/// Written out by hand rather than derived, so that formatting an account --
/// in an error context, a panic message, a debug print -- cannot spill the
/// password or token it carries.  The commands are left out for the same
/// reason: nothing keeps a secret from being written into one.
impl std::fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountConfig")
            .field("name", &self.name)
            .field("display_name", &self.display_name)
            .field("signature", &self.signature)
            .field("signature_text", &self.signature_text)
            .field("backend", &self.backend)
            .field("email", &self.email)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field(
                "password_command",
                &self.password_command.as_ref().map(|_| "***"),
            )
            .field("username", &self.username)
            .field("imap_host", &self.imap_host)
            .field("imap_port", &self.imap_port)
            .field("imap_security", &self.imap_security)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("smtp_security", &self.smtp_security)
            .field("smtp_username", &self.smtp_username)
            .field("smtp_password", &self.smtp_password.as_ref().map(|_| "***"))
            .field(
                "smtp_password_command",
                &self.smtp_password_command.as_ref().map(|_| "***"),
            )
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("token_command", &self.token_command.as_ref().map(|_| "***"))
            .field("url", &self.url)
            .field("web_message_url", &self.web_message_url)
            .field("web_folder_url", &self.web_folder_url)
            .field("auth", &self.auth)
            .field("scopes", &self.scopes)
            .field("redirect_hosts", &self.redirect_hosts)
            .finish()
    }
}

fn url_host(url: &str) -> Option<&str> {
    let without_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let host = without_scheme.split('/').next()?.trim();
    if host.is_empty() { None } else { Some(host) }
}

/// Whether `host` belongs to FastMail, rather than merely ending in something
/// that reads like it (`notfastmail.com`).
fn is_fastmail_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("fastmail.com")
        || host.to_ascii_lowercase().ends_with(".fastmail.com")
}

/// Add the hosts FastMail moves a session between, so the redirect policy lets
/// them through.
fn extend_fastmail_hosts(list: &mut Vec<String>) {
    for candidate in [
        "fastmail.com",
        "www.fastmail.com",
        "api.fastmail.com",
        "jmap.fastmail.com",
    ] {
        if !list
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(candidate))
        {
            list.push(candidate.to_string());
        }
    }
}

/// Point the ways one might write down "FastMail" at the endpoint FastMail
/// actually serves.  `jmap.fastmail.com` was retired -- it answers with a
/// redirect to the marketing site -- so a configuration naming it is sent to
/// `api.fastmail.com` rather than left to fail.
fn normalize_fastmail_url(url: &mut String) {
    if url.eq_ignore_ascii_case("https://jmap.fastmail.com")
        || url.eq_ignore_ascii_case("https://jmap.fastmail.com/")
        || url.eq_ignore_ascii_case("https://jmap.fastmail.com/.well-known/jmap")
    {
        *url = DEFAULT_JMAP_SESSION_URL.to_string();
        return;
    }

    if url.eq_ignore_ascii_case("https://api.fastmail.com")
        || url.eq_ignore_ascii_case("https://api.fastmail.com/")
    {
        *url = DEFAULT_JMAP_SESSION_URL.to_string();
        return;
    }

    if url.ends_with('/') && !url.contains("/jmap/session") {
        while url.ends_with('/') {
            url.pop();
        }
    }

    if url.eq_ignore_ascii_case("api.fastmail.com") {
        *url = DEFAULT_JMAP_SESSION_URL.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_editor_and_its_format_can_be_configured() {
        let config =
            parse_config("editor = \"pure --locked-blocks\"\neditor_format = \"html\"").unwrap();
        assert_eq!(config.editor.as_deref(), Some("pure --locked-blocks"));
        assert_eq!(config.editor_format, Some(EditorFormat::Html));
        let error = parse_config("editor_format = \"rtf\"").unwrap_err();
        assert!(error.to_string().starts_with("line 1"), "{error}");
    }

    #[test]
    fn colors_can_be_configured() {
        let settings = |source| parse_config(source).unwrap().colors;
        assert_eq!(settings("theme = \"dark\""), None);

        let source = "[colors.dark]\nunread = \"208\"\n\n[colors.dark.focused]\nbg = \"black\"";
        let colors = DEFAULT_COLORS.with(&settings(source).unwrap()).unwrap();
        assert_ne!(colors, DEFAULT_COLORS);
    }

    #[test]
    fn the_background_is_dark_light_or_auto() {
        let background = |source| parse_config(source).map(|config| config.background);
        assert_eq!(background("").unwrap(), None);
        for (source, expected) in [
            ("background = \"dark\"", Background::Dark),
            ("background = \"light\"", Background::Light),
            ("background = \"auto\"", Background::Auto),
        ] {
            assert_eq!(background(source).unwrap(), Some(expected));
        }
        let error = background("background = \"black\"").unwrap_err();
        assert!(error.to_string().contains("black"), "{error}");
    }

    #[test]
    fn a_theme_can_be_picked_by_its_name() {
        let folder = tempfile::tempdir().unwrap();
        let theme = "[colors.dark]\nunread = \"red\"\nspam = \"blue\"";
        fs::write(folder.path().join("mine.toml"), theme).unwrap();
        fs::write(
            folder.path().join("broken.toml"),
            "[colors.dark]\nspam = \"blu\"",
        )
        .unwrap();
        let folders = [folder.path().to_path_buf()];
        let colors = |source| colors_from_config(&parse_config(source).unwrap(), &folders);
        let expected = |source: &str| DEFAULT_COLORS.with(&source.parse().unwrap()).unwrap();

        for source in [
            "",
            "theme = \"default\"",
            "theme = \"light\"",
            "theme = \"mono\"",
        ] {
            assert_eq!(colors(source).unwrap(), DEFAULT_COLORS);
        }
        assert_eq!(
            colors("theme = \"mine\"").unwrap(),
            expected("dark = { unread = \"red\", spam = \"blue\" }")
        );
        // The configuration has the last word.
        assert_eq!(
            colors("theme = \"mine\"\n[colors.dark]\nspam = \"green\"").unwrap(),
            expected("dark = { unread = \"red\", spam = \"green\" }")
        );

        for (source, part) in [
            ("theme = \"yours\"", "yours.toml"),
            ("theme = \"broken\"", "broken.toml"),
        ] {
            let error = format!("{:#}", colors(source).unwrap_err());
            assert!(error.contains(part), "{error}");
        }
    }

    /// Every file in `themes/` works as a theme and as a configuration, and sets all
    /// there is, so that none of the default colors end up in between.
    #[test]
    fn the_themes_are_complete() {
        fn settings_in(table: &toml::Table) -> Vec<String> {
            let mut names: Vec<_> = table.keys().cloned().collect();
            for (name, value) in table {
                if let Some(table) = value.as_table() {
                    names.extend(settings_in(table).iter().map(|key| format!("{name}.{key}")));
                }
            }
            names.sort();
            names
        }

        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("themes");
        let folders = [folder.clone()];
        let mut expected = settings_in(&toml::Table::try_from(&DEFAULT_COLORS).unwrap());
        expected.retain_mut(|name| match name.strip_prefix("light.") {
            Some(rest) => {
                *name = rest.to_string();
                true
            }
            None => false,
        });
        expected.extend(["selection_bg".to_string(), "selection_fg".to_string()]);
        expected.sort();

        let mut themes = 0;
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|extension| extension != "toml") {
                continue;
            }
            let config = parse_config(&fs::read_to_string(&path).unwrap()).unwrap();
            let settings = config.colors.unwrap();
            DEFAULT_COLORS
                .with(&settings)
                .unwrap_or_else(|err| panic!("{path:?}: {err:#}"));
            let name = path.file_stem().unwrap().to_str().unwrap();
            assert_eq!(theme_files::load(name, &folders).unwrap().colors, settings);
            for (kind, scheme) in &settings {
                let set = settings_in(scheme.as_table().unwrap());
                assert_eq!(set, expected, "{path:?}, {kind}");
            }
            themes += 1;
        }
        assert!(themes > 0);
    }

    #[test]
    fn threads_can_be_configured() {
        let settings = parse_config("").unwrap().thread_settings();
        assert_eq!(settings, ThreadSettings::default());
        let source = "threads = false\nthread_order = \"first\"\n\
                      fold_threads = true\nthread_map = false";
        assert_eq!(
            parse_config(source).unwrap().thread_settings(),
            ThreadSettings {
                enabled: false,
                order: ThreadOrder::First,
                folded: true,
                map: false,
            }
        );
        // The list and the map are independent of each other.
        let settings = parse_config("threads = false").unwrap().thread_settings();
        assert!(!settings.enabled && settings.map);
        assert!(parse_config("thread_order = \"sideways\"").is_err());
    }

    /// An account that cannot be used at the moment is still one.
    #[test]
    fn only_accounts_that_are_configured_keep_their_cache() {
        let folder = tempfile::tempdir().unwrap();
        let cache = open_cache(None, Some(folder.path().to_path_buf()));
        let cache = cache.unwrap().expect("a cache");
        for user in ["rob@example.com", "broken@example.com", "gone@example.com"] {
            assert!(cache.account(user, &[]).keeps_headers());
        }
        let headers = folder.path().join("headers");
        let users = || {
            let files = fs::read_dir(&headers).unwrap().flatten();
            let names = files.map(|file| file.file_name().into_string().unwrap());
            let mut users: Vec<_> = names
                .map(|name| name.split('@').next().unwrap().to_string())
                .collect();
            users.sort_unstable();
            users
        };
        for file in fs::read_dir(&headers).unwrap().flatten() {
            let last_year = std::time::SystemTime::now() - Duration::from_secs(365 * 24 * 60 * 60);
            let file = fs::File::options().write(true).open(file.path()).unwrap();
            file.set_modified(last_year).unwrap();
        }
        assert_eq!(users(), ["broken", "gone", "rob"]);
        let config = parse_config(
            "[[accounts]]\nbackend = \"gmail\"\nemail = \"rob@example.com\"\npassword = \"x\"\n\
             [[accounts]]\nbackend = \"gmail\"\nemail = \"broken@example.com\"",
        );
        let accounts = accounts_from_config(Some(config.unwrap()), Some(&cache)).unwrap();
        assert_eq!(accounts.expect("accounts").problems.len(), 1);
        for _ in 0..500 {
            if users().len() < 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(users(), ["broken", "rob"]);
    }

    #[test]
    fn the_cache_can_be_configured() {
        let folder = tempfile::tempdir().unwrap();
        let open = |source: &str| {
            let config = parse_config(source)?;
            let cache = open_cache(config.cache.as_ref(), Some(folder.path().join("cache")))?;
            let account = cache.expect("a cache").account("rob", &[]);
            Ok::<_, anyhow::Error>((account.keeps_headers(), account.keeps_content()))
        };
        assert_eq!(open("").unwrap(), (true, true));
        assert_eq!(open("[cache]").unwrap(), (true, true));
        assert_eq!(open("[cache]\nheaders = false").unwrap(), (false, false));
        assert_eq!(open("[cache]\ncontent = false").unwrap(), (true, false));
        assert_eq!(open("[cache]\ncontent = true").unwrap(), (true, true));
        assert_eq!(open("[cache]\ncontent = \"5 MB\"").unwrap(), (true, true));

        for wrong in [
            "content = \"lots\"",
            "content = \"0 MB\"",
            "content = \"500\"",
            "content = 500",
            "headers = false\ncontent = true",
            "size = 5",
        ] {
            assert!(open(&format!("[cache]\n{wrong}")).is_err(), "{wrong}");
        }
        assert_eq!(parse_size("500 MB").unwrap(), 500_000_000);
        assert_eq!(parse_size("2gb").unwrap(), 2_000_000_000);
        assert!(parse_size("99999999999999 GB").is_err());
    }

    #[test]
    fn a_missing_signature_is_a_problem_but_keeps_the_account() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("signature.html");
        let load = || {
            let config = format!(
                "[[accounts]]\nbackend = \"demo\"\nsignature = {:?}",
                path.to_str().unwrap()
            );
            accounts_from_config(Some(parse_config(&config).unwrap()), None)
                .unwrap()
                .unwrap()
        };
        let accounts = load();
        assert!(accounts.accounts[0].signature.is_none());
        assert!(
            accounts.problems[0].starts_with("The signature of account"),
            "{:?}",
            accounts.problems
        );

        fs::write(&path, "<b>Rob</b>").unwrap();
        let accounts = load();
        assert_eq!(
            accounts.accounts[0].signature,
            Signature::from_html("<b>Rob</b>")
        );
        assert!(accounts.problems.is_empty());
    }

    #[test]
    fn a_relative_signature_is_looked_up_next_to_the_configuration() {
        let folder = tempfile::tempdir().unwrap();
        let configs = folder.path().join("elma");
        fs::create_dir_all(configs.join("sigs")).unwrap();
        for file in ["rob.txt", "elma/rob.txt", "elma/sigs/rob.txt"] {
            fs::write(folder.path().join(file), file).unwrap();
        }
        let load = |signature: &str| {
            let path = configs.join("config.toml");
            let source = format!("[[accounts]]\nbackend = \"demo\"\nsignature = {signature:?}");
            fs::write(&path, source).unwrap();
            let config = ConfigFile::new(Some(path)).load().unwrap();
            let mut accounts = accounts_from_config(config, None).unwrap().unwrap();
            (accounts.accounts.remove(0).signature, accounts.problems)
        };
        for (path, content) in [
            ("rob.txt", "elma/rob.txt"),
            ("./sigs/rob.txt", "elma/sigs/rob.txt"),
        ] {
            let (signature, problems) = load(path);
            assert_eq!(signature, Signature::from_text(content), "{path}");
            assert!(problems.is_empty(), "{problems:?}");
        }
        for path in ["../rob.txt", "sigs/../rob.txt"] {
            let (signature, problems) = load(path);
            assert!(signature.is_none(), "{path}");
            assert!(problems[0].contains("relative path"), "{problems:?}");
        }
    }

    #[test]
    fn the_default_signature_is_optional() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(".signature");
        assert_eq!(read_default_signature(&path).unwrap(), None);
        assert_eq!(read_default_signature(folder.path()).unwrap(), None);
        fs::write(&path, "Rob\n").unwrap();
        assert_eq!(
            read_default_signature(&path).unwrap(),
            Signature::from_text("Rob")
        );
        fs::write(&path, b"\xff").unwrap();
        assert!(read_default_signature(&path).is_err());
    }

    #[test]
    fn a_signature_can_have_a_text_of_its_own() {
        let folder = tempfile::tempdir().unwrap();
        let load = |settings: &[(&str, &str)]| {
            let mut config = "[[accounts]]\nbackend = \"demo\"\n".to_string();
            for (name, file) in settings {
                let path = folder.path().join(file);
                config.push_str(&format!("{name} = {:?}\n", path.to_str().unwrap()));
            }
            let accounts = accounts_from_config(Some(parse_config(&config).unwrap()), None);
            let mut accounts = accounts.unwrap().unwrap();
            (accounts.accounts.remove(0).signature, accounts.problems)
        };
        fs::write(folder.path().join("a.html"), "<b>Rob</b>").unwrap();
        fs::write(folder.path().join("a.txt"), "  Rob  |  R").unwrap();
        let html = Signature::from_html("<b>Rob</b>").unwrap();
        let text = Signature::from_text("  Rob  |  R");

        let (both, problems) = load(&[("signature", "a.html"), ("signature_text", "a.txt")]);
        assert_eq!(both, Some(html.with_text("  Rob  |  R")));
        assert!(problems.is_empty());
        assert_eq!(load(&[("signature_text", "a.txt")]).0, text);
        assert_eq!(load(&[("signature", "a.txt")]).0, text);

        let (rest, problems) = load(&[("signature", "no.html"), ("signature_text", "a.txt")]);
        assert_eq!(rest, text);
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    use crate::model::MailboxKind;

    fn account(toml_source: &str) -> AccountConfig {
        let config: Config = toml::from_str(toml_source).expect("configuration should parse");
        config
            .accounts
            .expect("configuration should carry accounts")
            .pop()
            .expect("configuration should carry one account")
    }

    fn jmap_setup(toml_source: &str) -> Result<JmapSetup> {
        jmap_setup_from_config(&mut account(toml_source), 0)
    }

    #[test]
    fn a_display_name_is_for_accounts_that_do_not_have_one_on_the_server() {
        let build = |source: &str| build_account_from_config(account(source), 0, None).map(|_| ());
        build(
            r#"
            [[accounts]]
            backend = "gmail"
            email = "rob@example.com"
            password = "secret"
            display_name = "Rob"
            "#,
        )
        .expect("a Gmail account takes a display name");
        let error = build(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            token = "secret"
            display_name = "Rob"
            "#,
        )
        .expect_err("a JMAP account does not");
        assert!(error.to_string().contains("accounts[0].display_name"));
    }

    #[test]
    fn an_imap_account_needs_little_more_than_its_servers() {
        let setup = |more: &str| {
            let source = format!(
                "[[accounts]]\nbackend = \"imap\"\nemail = \"rob@example.com\"\n\
                 password = \"secret\"\n{more}"
            );
            imap_setup_from_config(&mut account(&source), 0)
        };
        let servers = "imap_host = \"imap.example.com\"\nsmtp_host = \"smtp.example.com\"\n";

        let imap = setup(servers).expect("enough to go by");
        assert_eq!(imap.username, "rob@example.com");
        assert_eq!(imap.smtp_username, "rob@example.com");
        assert_eq!(imap.smtp_password, "secret");
        assert_eq!((imap.imap.port, imap.imap.security), (993, Security::Tls));
        assert_eq!((imap.smtp.port, imap.smtp.security), (465, Security::Tls));

        for (settings, port, security) in [
            ("smtp_port = 587", 587, Security::StartTls),
            ("smtp_security = \"starttls\"", 587, Security::StartTls),
            ("smtp_port = 2525", 2525, Security::Tls),
            (
                "smtp_port = 587\nsmtp_security = \"TLS\"",
                587,
                Security::Tls,
            ),
            (
                "smtp_port = 25\nsmtp_security = \"none\"",
                25,
                Security::None,
            ),
        ] {
            let smtp = setup(&format!("{servers}{settings}")).expect(settings).smtp;
            assert_eq!((smtp.port, smtp.security), (port, security), "{settings}");
        }

        let imap = setup(&format!(
            "{servers}username = \"rob\"\nsmtp_password = \"other\""
        ))
        .expect("a login of its own");
        assert_eq!(
            (imap.username.as_str(), imap.password.as_str()),
            ("rob", "secret")
        );
        assert_eq!(imap.smtp_username, "rob");
        assert_eq!(imap.smtp_password, "other");

        for (settings, error) in [
            ("", "accounts[0].imap_host missing for IMAP backend"),
            (
                "imap_host = \"imap.example.com\"",
                "accounts[0].smtp_host missing for IMAP backend",
            ),
            (
                "imap_host = \"imap.example.com\"\nimap_security = \"ssl\"",
                "accounts[0].imap_security: 'ssl' is not one of tls, starttls and none",
            ),
        ] {
            let found = setup(settings).err().expect("an error").to_string();
            assert_eq!(found, error);
        }
    }

    #[test]
    fn a_message_can_be_started_from_the_command_line() {
        let run = |args: &[&str]| match parse(args).expect("valid arguments") {
            Invocation::Run(options) => options.compose,
            other => panic!("{other:?}"),
        };
        assert_eq!(run(&["--demo"]), None);
        let message = run(&[
            "--to",
            "ada@example.com",
            "--to",
            "Bob <bob@example.com>",
            "--subject",
            "- not an option -",
            "--attach",
            "a.txt",
            "mailto:carol@example.com?subject=Link&body=Hi&cc=dan@example.com&attach=/etc/passwd",
        ])
        .expect("a message");
        assert_eq!(
            message,
            NewMessage {
                mail: Mailto {
                    to: vec![
                        "ada@example.com".to_string(),
                        "Bob <bob@example.com>".to_string(),
                        "carol@example.com".to_string(),
                    ],
                    cc: vec!["dan@example.com".to_string()],
                    bcc: Vec::new(),
                    subject: "- not an option -".to_string(),
                    body: "Hi".to_string(),
                },
                attachments: vec!["a.txt".to_string()],
            }
        );
        assert_eq!(run(&["mailto:"]), Some(NewMessage::default()));

        let error = parse(&["--body"]).expect_err("no value").to_string();
        assert_eq!(error, "--body needs to be followed by a value");
    }

    #[test]
    fn only_files_can_be_attached() {
        let folder = tempfile::tempdir().expect("a folder");
        let file = folder.path().join("a.txt");
        fs::write(&file, "a").expect("written");
        let check = |path: &std::path::Path| check_attachment(path.to_str().expect("a path"));
        check(&file).expect("a file");
        assert!(check(folder.path()).is_err());
        assert!(check(&folder.path().join("b.txt")).is_err());
    }

    fn pgp(toml_source: &str) -> Option<openpgp::Settings> {
        let config: Config = toml::from_str(toml_source).expect("configuration should parse");
        pgp_settings(config.pgp.as_ref())
    }

    fn parse(args: &[&str]) -> Result<Invocation> {
        parse_args(args.iter().map(|arg| arg.to_string()))
    }

    fn accounts(toml_source: &str) -> Result<Accounts> {
        let config: Config = toml::from_str(toml_source).expect("configuration should parse");
        accounts_from_config(Some(config), None).map(|accounts| accounts.expect("a configuration"))
    }

    #[test]
    fn an_invalid_account_leaves_the_others_usable() {
        let loaded = accounts(
            r#"
            [[accounts]]
            name = "Work"
            backend = "gmail"
            email = "rob@example.com"

            [[accounts]]
            backend = "demo"

            [[accounts]]
            name = "Nothing"
            "#,
        )
        .expect("there is a valid account");

        let names: Vec<_> = loaded.accounts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Work", "Demo", "Nothing"]);
        assert_eq!(loaded.first_usable, 1);
        assert_eq!(
            loaded.problems,
            [
                "Account 'Work' cannot be used: accounts[0].password missing for Gmail backend.",
                "Account 'Nothing' cannot be used: accounts[2].backend missing.",
            ]
        );
        let Err(error) = loaded.accounts[0].backend.load_mailbox(MailboxKind::Inbox) else {
            panic!("it cannot be opened");
        };
        assert_eq!(
            error.to_string(),
            "accounts[0].password missing for Gmail backend"
        );
    }

    /// Which is what brings up the welcome screen.
    #[test]
    fn a_configuration_does_not_have_to_have_an_account() {
        assert!(accounts_from_config(None, None).unwrap().is_none());
        for source in ["", "theme = \"dark\"", "accounts = []"] {
            let config = toml::from_str(source).expect("configuration should parse");
            let accounts = accounts_from_config(Some(config), None).unwrap();
            assert!(accounts.is_none(), "{source}");
        }
    }

    #[test]
    fn the_example_of_the_welcome_screen_is_an_account() {
        let loaded = accounts(welcome::EXAMPLE).expect("the example is valid");
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(loaded.problems, [""; 0]);
    }

    #[test]
    fn it_takes_one_usable_account_to_start() {
        let error = |source: &str| match accounts(source) {
            Ok(_) => panic!("there is nothing to open"),
            Err(err) => err.to_string(),
        };
        let gmail = "[[accounts]]\nbackend = \"gmail\"\nemail = \"rob@example.com\"\n";
        assert_eq!(
            error(gmail),
            "accounts[0].password missing for Gmail backend"
        );
        let both = error(&format!("{gmail}{gmail}"));
        assert!(both.contains("accounts[0].password"), "{both}");
        assert!(both.contains("accounts[1].password"), "{both}");
    }

    #[test]
    fn the_command_line_is_read_into_options() {
        assert_eq!(parse(&[]).unwrap(), Invocation::Run(Options::default()));
        assert_eq!(
            parse(&["--login", "--config", "work.toml", "--no-color", "-D"]).unwrap(),
            Invocation::Run(Options {
                demo_mode: true,
                no_colour: true,
                login: Some(None),
                config: Some(PathBuf::from("work.toml")),
                compose: None,
            })
        );
        assert_eq!(
            parse(&["-L", "Work"]).unwrap(),
            Invocation::Run(Options {
                login: Some(Some("Work".to_string())),
                ..Options::default()
            })
        );
        for version in ["-V", "--version"] {
            assert_eq!(parse(&[version]).unwrap(), Invocation::Version);
        }
        assert_eq!(
            parse(&["--colour"]).unwrap(),
            Invocation::Unknown("--colour".to_string())
        );
    }

    #[test]
    fn the_man_page_has_all_options_and_settings() {
        let page = include_str!("../docs/elma.1").replace("\\-", "-");
        // What the entries of its lists are about, such as `Fl -demo` and `Ic theme`.
        let entries: Vec<&str> = page
            .lines()
            .filter_map(|line| line.strip_prefix(".It "))
            .flat_map(str::split_whitespace)
            .collect();

        let options = USAGE
            .lines()
            .map(str::trim_start)
            .filter(|line| line.starts_with('-'))
            .flat_map(|line| line.split([' ', ',']).take_while(|word| *word != "..."))
            .filter_map(|word| word.strip_prefix('-'))
            .map(str::to_string);

        // The error for an unknown setting lists those there are.
        let settings = ["", "[cache]\n", "[pgp]\n", "[[accounts]]\n"]
            .into_iter()
            .flat_map(|table| {
                let error = parse_config(&format!("{table}nonsense = 1")).unwrap_err();
                let error = error.to_string();
                let (_, known) = error.split_once("expected").expect("a list of settings");
                let names = known.split('`').skip(1).step_by(2);
                names.map(str::to_string).collect::<Vec<_>>()
            })
            // Tables, which have sections of their own, and another name for `backend`.
            .filter(|name| !["accounts", "cache", "colors", "pgp", "type"].contains(&&**name));

        let expected: Vec<String> = options.chain(settings).collect();
        for name in [
            "-demo",
            "D",
            "-attach",
            "theme",
            "content",
            "signing_key",
            "token",
        ] {
            assert!(expected.iter().any(|it| it == name), "{name} was not found");
        }
        for name in expected {
            assert!(entries.contains(&&*name), "{name} is not in docs/elma.1");
        }
    }

    #[test]
    fn the_config_option_needs_a_path() {
        assert!(parse(&["--config"]).is_err());
        assert!(parse(&["--config", "--demo"]).is_err());
    }

    #[test]
    fn a_configuration_file_named_on_the_command_line_is_read() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("work.toml");
        fs::write(&path, "theme = \"mono\"\n").expect("the file to be written");

        let config = ConfigFile::new(Some(path))
            .load()
            .expect("the file should be read")
            .expect("the file exists");
        assert_eq!(config.theme.as_deref(), Some("mono"));
    }

    /// Unlike the usual one, whose absence starts the demo mailbox.
    #[test]
    fn a_configuration_file_named_on_the_command_line_has_to_exist() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("missing.toml");

        let error = ConfigFile::new(Some(path.clone()))
            .load()
            .expect_err("a missing file is a mistake");
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );

        let default = ConfigFile {
            path: Some(path),
            named: false,
        };
        assert!(default.load().expect("no error").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn credentials_that_others_can_access_are_warned_about() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("my config.toml");
        let exposure = |setting: &str, mode: u32| {
            fs::write(
                &path,
                format!("[[accounts]]\nbackend = \"jmap\"\n{setting}\n"),
            )
            .expect("the file to be written");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))
                .expect("the permissions to be set");
            let file = ConfigFile::new(Some(path.clone()));
            let config = file.load().unwrap().unwrap();
            file.exposure(&config)
        };

        for setting in ["password = \"s3cret\"", "token = \"s3cret\""] {
            for mode in [0o644, 0o640, 0o604, 0o620] {
                let warning = exposure(setting, mode).expect("others have access");
                assert!(
                    warning.contains(&format!("chmod go-rwx '{}'", path.display())),
                    "{warning}"
                );
            }
            assert_eq!(exposure(setting, 0o600), None);
        }
        assert_eq!(exposure("password_command = \"pass mail\"", 0o644), None);
    }

    #[test]
    fn the_pgp_table_is_read_into_settings() {
        let settings = pgp(r#"
            [pgp]
            gnupg_home = "/srv/gnupg"
            keys = ["/keys/friends.asc"]
            sign = true
            pinentry = "agent"
            signing_key = "ABCD"
        "#)
        .expect("explicit settings turn OpenPGP on");
        assert_eq!(
            settings.gnupg_home.as_deref(),
            Some(std::path::Path::new("/srv/gnupg"))
        );
        assert_eq!(settings.key_files, vec![PathBuf::from("/keys/friends.asc")]);
        assert!(settings.sign_by_default);
        assert!(!settings.encrypt_by_default);
        assert!(!settings.loopback_pinentry);
        assert!(settings.use_agent);
        assert_eq!(settings.signing_key.as_deref(), Some("ABCD"));

        assert!(pgp("[pgp]\nenabled = false\nsign = true\n").is_none());
        assert!(
            pgp("[pgp]\nkeys = [\"/k.asc\"]\n")
                .unwrap()
                .loopback_pinentry
        );
    }

    /// A misspelt switch must not quietly leave mail unencrypted.
    #[test]
    fn an_unknown_pgp_setting_is_an_error() {
        assert!(toml::from_str::<Config>("[pgp]\nencrypt_by_default = true\n").is_err());
    }

    /// A setting that has no effect is worth more than silence, wherever it is.
    #[test]
    fn an_unknown_key_is_named_with_its_location() {
        for (source, key, location) in [
            ("theem = \"dark\"\n", "`theem`", "line 1, column 1:"),
            (
                "theme = \"dark\"\n\n[[account]]\nbackend = \"demo\"\n",
                "`account`",
                "line 3, column 3:",
            ),
            (
                "[[accounts]]\nbackend = \"demo\"\n\n[[accounts]]\nbackend = \"gmail\"\n  pasword = \"s3cret\"\n",
                "`pasword`",
                "line 6, column 3:",
            ),
            ("[pgp]\nsing = true\n", "`sing`", "line 2, column 1:"),
        ] {
            let error = parse_config(source).expect_err("the key means nothing");
            let message = format!("{error:?}");
            assert!(message.contains(key), "{message}");
            assert!(message.contains(location), "{message}");
            assert!(!message.contains("s3cret"), "{message}");
        }
    }

    #[test]
    fn jmap_password_authenticates_with_basic() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            password = "s3cret"
            url = "https://mail.example.com"
            "#,
        )
        .expect("a password should be enough to set up a JMAP account");

        assert_eq!(setup.username, "rob@example.com");
        assert_eq!(setup.config.base_url, "https://mail.example.com");
        assert_eq!(
            format!("{:?}", setup.config.auth),
            r#"Basic { username: "rob@example.com" }"#
        );
    }

    /// The username the Basic header carries is the account's, not whatever the
    /// server might infer from the endpoint.
    #[test]
    fn jmap_password_falls_back_to_the_email_address() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            email = "rob@example.com"
            password = "s3cret"
            url = "https://mail.example.com"
            "#,
        )
        .expect("an email address should stand in for a username");

        assert_eq!(setup.username, "rob@example.com");
        assert_eq!(
            format!("{:?}", setup.config.auth),
            r#"Basic { username: "rob@example.com" }"#
        );
    }

    #[test]
    fn jmap_token_authenticates_with_bearer() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@fastmail.com"
            token = "an-api-token"
            "#,
        )
        .expect("a token should be enough to set up a JMAP account");

        assert_eq!(format!("{:?}", setup.config.auth), "Bearer");
        assert_eq!(setup.config.base_url, DEFAULT_JMAP_SESSION_URL);
    }

    fn reveal(command: &str) -> Result<String> {
        Secret::new(None, Some(command.to_string()), "password".to_string())?
            .expect("a command is a credential")
            .reveal()
    }

    #[test]
    fn a_command_supplies_the_credential() {
        assert_eq!(reveal("echo s3cret").unwrap(), "s3cret");
        assert_eq!(
            reveal("echo s3cret&& echo url: example.com").unwrap(),
            "s3cret",
            "only the first line is the password"
        );
    }

    #[test]
    fn a_command_that_supplies_nothing_is_an_error() {
        let failed = reveal("echo s3cret&& exit 3").expect_err("the command failed");
        assert!(
            failed.to_string().starts_with("password_command failed"),
            "{failed}"
        );
        assert!(!format!("{failed:?}").contains("s3cret"), "{failed:?}");

        let silent = reveal("exit 0").expect_err("the command printed nothing");
        assert!(silent.to_string().contains("printed nothing"), "{silent}");
    }

    #[test]
    fn a_credential_and_its_command_exclude_each_other() {
        let error = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            token = "an-api-token"
            token_command = "echo an-api-token"
            "#,
        )
        .expect_err("one of the two would be ignored");
        assert!(
            error.to_string().contains("accounts[0].token_command"),
            "{error}"
        );
    }

    /// The command decides how the account signs in, as the credential itself
    /// would.
    #[test]
    fn jmap_signs_in_with_what_a_command_prints() {
        for (setting, expected) in [
            ("token_command", "Bearer"),
            (
                "password_command",
                r#"Basic { username: "rob@example.com" }"#,
            ),
        ] {
            let setup = jmap_setup(&format!(
                "[[accounts]]\nbackend = \"jmap\"\nusername = \"rob@example.com\"\n\
                 url = \"https://mail.example.com\"\n{setting} = \"echo s3cret\"\n"
            ))
            .expect("the command supplies the credential");
            assert_eq!(format!("{:?}", setup.config.auth), expected);
            let (JmapAuth::Bearer { token: secret }
            | JmapAuth::Basic {
                password: secret, ..
            }) = setup.config.auth
            else {
                panic!("{setting} should not sign in through the browser");
            };
            assert_eq!(secret, "s3cret");
        }
    }

    #[test]
    fn jmap_prefers_the_token_when_both_credentials_are_given() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@fastmail.com"
            password = "s3cret"
            token = "an-api-token"
            "#,
        )
        .expect("a token should be usable alongside a password");

        assert_eq!(format!("{:?}", setup.config.auth), "Bearer");
    }

    /// A configuration file with no secret in it is the normal shape of an
    /// account that signs in through the browser.
    #[test]
    fn jmap_without_a_credential_signs_in_with_oauth() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            "#,
        )
        .expect("an account with no credential should sign in interactively");

        assert_eq!(
            format!("{:?}", setup.config.auth),
            r#"OAuth { username: "rob@example.com" }"#
        );
    }

    #[test]
    fn an_explicit_auth_setting_decides() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            password = "s3cret"
            url = "https://mail.example.com"
            auth = "oauth"
            "#,
        )
        .expect("`auth` should be taken at its word");

        assert!(
            format!("{:?}", setup.config.auth).starts_with("OAuth"),
            "a password in the file does not override `auth = \"oauth\"`"
        );
    }

    #[test]
    fn an_auth_setting_without_its_credential_says_which_is_missing() {
        let error = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            auth = "password"
            "#,
        )
        .expect_err("a password sign-in needs a password");
        assert!(
            error.to_string().contains("password missing"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn an_unknown_auth_setting_lists_the_choices() {
        let error = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            auth = "kerberos"
            "#,
        )
        .expect_err("only three ways of signing in are understood");
        let message = error.to_string();
        assert!(message.contains("kerberos"), "{message}");
        assert!(message.contains("\"oauth\""), "{message}");
    }

    #[test]
    fn an_account_is_addressed_by_name_or_by_address() {
        let entry = account(
            r#"
            [[accounts]]
            name = "Work"
            backend = "jmap"
            username = "rob@example.com"
            "#,
        );
        assert!(account_matches(&entry, "Work"));
        assert!(
            account_matches(&entry, "work"),
            "names are not case-sensitive"
        );
        assert!(account_matches(&entry, "rob@example.com"));
        assert!(!account_matches(&entry, "Private"));
    }

    /// Startup signs in to the accounts that sign in through the browser and
    /// never have -- and to nothing else.
    #[test]
    fn only_browser_accounts_without_a_sign_in_are_signed_in_at_startup() {
        let config: Config = toml::from_str(
            r#"
            [[accounts]]
            name = "Fastmail"
            backend = "jmap"
            username = "rob@fastmail.com"

            [[accounts]]
            name = "Signed in"
            backend = "jmap"
            username = "rob@example.com"
            url = "https://mail.example.com/jmap/session"

            [[accounts]]
            name = "Password"
            backend = "jmap"
            username = "rob@example.com"
            password = "s3cret"
            url = "https://other.example.com/jmap/session"

            [[accounts]]
            name = "Private"
            backend = "gmail"
            email = "rob@gmail.com"
            password = "app-password"

            [[accounts]]
            name = "Broken"
            backend = "jmap"
            "#,
        )
        .expect("configuration should parse");

        let directory = tempfile::tempdir().expect("a temporary directory");
        let store = oauth::TokenStore::new(directory.path().join("oauth.toml"));
        store
            .save(&oauth::StoredCredential {
                endpoint: "https://mail.example.com/jmap/session".to_string(),
                username: "rob@example.com".to_string(),
                issuer: "https://mail.example.com".to_string(),
                client_id: "a-client".to_string(),
                token_endpoint: "https://mail.example.com/oauth/token".to_string(),
                resource: None,
                access_token: "a-token".to_string(),
                refresh_token: None,
                expires_at: None,
                scopes: Vec::new(),
            })
            .expect("the sign-in to be stored");

        let names: Vec<_> = accounts_without_sign_in(&config, &store)
            .iter()
            .map(|(index, entry)| account_label(entry, *index))
            .collect();
        assert_eq!(
            names,
            ["Fastmail"],
            "signed in already, a password, another backend, or no username: none of \
             those is for the browser"
        );
    }

    /// FastMail's JMAP API only accepts bearer tokens, so an account configured
    /// with a password is turned away at startup -- with the token to create
    /// spelled out -- rather than on the first folder load.
    #[test]
    fn jmap_password_against_fastmail_explains_the_token() {
        for url in [
            None,
            Some("https://api.fastmail.com/jmap/session"),
            Some("https://jmap.fastmail.com/.well-known/jmap"),
            Some("https://phl.api.fastmail.com/jmap/session"),
        ] {
            let mut source = String::from(
                "[[accounts]]\nbackend = \"jmap\"\nusername = \"rob@fastmail.com\"\npassword = \"s3cret\"\n",
            );
            if let Some(url) = url {
                source.push_str(&format!("url = \"{url}\"\n"));
            }

            let error = jmap_setup(&source)
                .expect_err("FastMail cannot be reached over JMAP with a password");
            let message = error.to_string();
            assert!(
                message.contains("elma --login"),
                "the browser sign-in is the way through: {message}"
            );
            assert!(
                message.contains("API token") && message.contains("token = "),
                "unexpected error for {url:?}: {message}"
            );
        }
    }

    /// A server that is not FastMail is left to judge the password itself.
    #[test]
    fn jmap_password_against_a_lookalike_host_is_allowed() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@notfastmail.com"
            password = "s3cret"
            url = "https://jmap.notfastmail.com"
            "#,
        )
        .expect("only FastMail's own hosts refuse Basic authentication");

        assert!(format!("{:?}", setup.config.auth).starts_with("Basic"));
    }

    #[test]
    fn jmap_trusts_the_endpoint_host_for_redirects() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@example.com"
            password = "s3cret"
            url = "https://mail.example.com/.well-known/jmap"
            "#,
        )
        .expect("setup should succeed");

        assert_eq!(setup.config.trusted_hosts, vec!["mail.example.com"]);
    }

    #[test]
    fn jmap_trusts_the_hosts_fastmail_redirects_between() {
        let setup = jmap_setup(
            r#"
            [[accounts]]
            backend = "jmap"
            username = "rob@fastmail.com"
            token = "an-api-token"
            "#,
        )
        .expect("setup should succeed");

        for host in ["api.fastmail.com", "www.fastmail.com", "jmap.fastmail.com"] {
            assert!(
                setup.config.trusted_hosts.iter().any(|h| h == host),
                "{host} should be trusted: {:?}",
                setup.config.trusted_hosts
            );
        }
    }

    #[test]
    fn the_web_interface_is_known_for_fastmail_and_can_be_configured() {
        let web = |lines: &str| {
            let account = "[[accounts]]\nbackend = \"jmap\"\nusername = \"rob@example.com\"\n\
                           token = \"an-api-token\"\n";
            jmap_setup(&format!("{account}{lines}")).map(|setup| setup.config.web)
        };
        let fastmail = web("").expect("a setup");
        assert!(fastmail.message.is_some() && fastmail.folder.is_some());

        let elsewhere = "url = \"https://mail.example.com\"\n";
        let unknown = web(elsewhere).expect("a setup");
        assert!(unknown.message.is_none() && unknown.folder.is_none());

        let folder = format!("{elsewhere}web_folder_url = \"https://example.com/{{folder}}\"\n");
        let configured = web(&folder).expect("a setup");
        assert_eq!(
            configured.folder,
            WebAddress::parse("https://example.com/{folder}").ok()
        );
        assert!(configured.message.is_none());

        let wrong = format!("{elsewhere}web_message_url = \"https://example.com/{{id}}\"\n");
        let error = web(&wrong).map(|_| ()).expect_err("there is no {id}");
        assert!(
            format!("{error:#}").contains("web_message_url"),
            "{error:#}"
        );
    }

    /// `backend` names the backend; `type`, which earlier configurations use,
    /// is still understood.
    #[test]
    fn account_backend_is_also_spelled_type() {
        for key in ["backend", "type"] {
            assert_eq!(
                account(&format!(
                    "[[accounts]]\n{key} = \"jmap\"\nusername = \"rob@example.com\"\npassword = \"s3cret\"\n"
                ))
                .backend,
                "jmap",
                "`{key}` should select the backend"
            );
        }
    }

    #[test]
    fn retired_fastmail_urls_are_pointed_at_the_current_endpoint() {
        for candidate in [
            "https://jmap.fastmail.com",
            "https://jmap.fastmail.com/",
            "https://jmap.fastmail.com/.well-known/jmap",
            "https://api.fastmail.com",
            "https://api.fastmail.com/",
            "api.fastmail.com",
        ] {
            let mut url = candidate.to_string();
            normalize_fastmail_url(&mut url);
            assert_eq!(url, DEFAULT_JMAP_SESSION_URL, "for {candidate}");
        }
    }

    #[test]
    fn other_urls_only_lose_their_trailing_slash() {
        let mut url = "https://mail.example.com/jmap/".to_string();
        normalize_fastmail_url(&mut url);
        assert_eq!(url, "https://mail.example.com/jmap");
    }

    #[test]
    fn fastmail_hosts_are_told_apart_from_lookalikes() {
        for host in ["fastmail.com", "api.fastmail.com", "PHL.API.FASTMAIL.COM"] {
            assert!(is_fastmail_host(host), "{host} is FastMail");
        }
        for host in ["notfastmail.com", "fastmail.com.example.net", "example.com"] {
            assert!(!is_fastmail_host(host), "{host} is not FastMail");
        }
    }

    #[test]
    fn url_host_ignores_scheme_and_path() {
        assert_eq!(
            url_host("https://mail.example.com/jmap/session"),
            Some("mail.example.com")
        );
        assert_eq!(url_host("mail.example.com"), Some("mail.example.com"));
        assert_eq!(url_host("https://"), None);
    }
}
