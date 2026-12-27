//! Ratatui rendering helpers for the Elma mail client.
//!
//! The module contains a thin layer that maps the abstract application state to
//! widgets.  All layout decisions are centralised here so the controller logic in
//! [`crate::app`] remains agnostic of the terminal representation.

use crate::action_bar::Flash;
use crate::action_menu::{ActionItem, ActionMenu};
use crate::app::{
    ActiveView, App, AttachmentUse, BodySection, ComposeButton, ComposeField, ComposeFocus,
    ComposeState, FolderListState, FolderPicker, FolderPurpose, LoadPhase, LoadingState,
    MessageLayout, MessageViewState, PipeState, ProgressMode, Question, SaveAttachmentDialog,
    SaveAttachmentFocus, SearchScope, SearchSource, SecurityToggle, ShortcutMenu, byte_index_for,
    expand_tabs,
};
use crate::calendar::{Answer, Invitation};
use crate::clock;
use crate::help::HelpTopic;
use crate::links::{Link, LinkPart, LinkPicker, ShownLinks};
use crate::model::{
    MailboxKind, MessageAttachment, MessageContent, MessageId, MessageStatus, SecurityInfo,
    SecurityLevel, format_size, short_sender,
};
use crate::mouse::{Click, Clicks};
use crate::plaintext;
use crate::signatures;
use crate::threads::MapRow;
use crate::viewer;
use crate::welcome::{self, Section};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Padding, Paragraph, Row, Table, TableState, Wrap},
};
use std::{collections::BTreeMap, ops::Range, time::Duration};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod headers;
mod reading;
mod status_bar;
pub mod theme;

use theme::Surface;
pub use theme::{Theme, ThemeKind};

/// Visible window of a single-line text field, plus the cursor's column in it.
///
/// A field is one row tall, so a value wider than the row scrolls with the
/// cursor instead of being clipped at the end.  Both the window and the caret
/// are measured in display columns, so double-width characters (CJK, emoji)
/// keep the caret over the text it belongs to.
fn text_field_view(value: &str, cursor: usize, width: u16) -> (&str, u16) {
    if width == 0 {
        return ("", 0);
    }

    let cursor_idx = byte_index_for(value, cursor);
    // Keep one column free for the caret when it sits past the last character.
    let before_budget = width.saturating_sub(1) as usize;

    let mut start = cursor_idx;
    let mut before = 0usize;
    for (idx, ch) in value[..cursor_idx].char_indices().rev() {
        let ch_width = ch.width().unwrap_or(0);
        if before + ch_width > before_budget {
            break;
        }
        before += ch_width;
        start = idx;
    }

    let mut end = cursor_idx;
    let mut used = before;
    for (idx, ch) in value[cursor_idx..].char_indices() {
        let ch_width = ch.width().unwrap_or(0);
        if used + ch_width > width as usize {
            break;
        }
        used += ch_width;
        end = cursor_idx + idx + ch.len_utf8();
    }

    (&value[start..end], before as u16)
}

/// The first character of `value` that [`text_field_view`] shows.
fn text_field_start(value: &str, cursor: usize, width: u16) -> usize {
    let (visible, before) = text_field_view(value, cursor, width);
    let mut columns = 0;
    let shown = visible
        .chars()
        .take_while(|ch| {
            columns += ch.width().unwrap_or(0);
            columns <= usize::from(before)
        })
        .count();
    cursor.saturating_sub(shown)
}

/// Render the entire UI based on the currently active view.
///
/// `theme` says what the terminal puts behind the frame, which is what decides
/// how a popup has to be coloured to read as focused -- see [`self::theme`].
pub fn render(frame: &mut Frame<'_>, app: &mut App, theme: Theme) {
    // A shortcut menu is drawn last and takes the next key, so whatever it is
    // drawn over steps back.
    let clicks = app.clicks().clone();
    clicks.clear();
    let question = app.question();
    let menu_open =
        app.shortcut_menu().is_some() || app.help_screen().is_some() || question.is_some();
    // For popups that a question may come up over.
    let surface = if question.is_some() {
        theme.covered()
    } else {
        theme.focused()
    };

    if app.compose_state().is_some() {
        render_inbox(frame, app, theme);
        render_compose(frame, app, theme, menu_open);
        if let Some(menu) = app.shortcut_menu() {
            render_shortcut_menu(frame, menu, surface, &clicks);
        }
        render_help(frame, app, surface);
        if let Some(question) = &question {
            render_question(frame, question, theme.focused(), &clicks);
        }
        render_passphrase_prompt(frame, app, theme);
        return;
    }

    match app.active_view() {
        ActiveView::Mailbox => render_inbox(frame, app, theme),
        ActiveView::Message => render_message(frame, app, theme),
        ActiveView::Compose => render_compose(frame, app, theme, menu_open),
    }

    if let Some(menu) = app.shortcut_menu() {
        render_shortcut_menu(frame, menu, surface, &clicks);
    }

    if let Some(menu) = app.action_menu() {
        render_action_menu(frame, menu, surface, &clicks);
    }

    if let Some(picker) = app.folder_picker()
        && let Some((x, y)) =
            render_folder_picker(frame, picker, &app.picker_labels(), surface, &clicks)
        && question.is_none()
    {
        frame.set_cursor_position((x, y));
    }

    if let Some(dialog) = app.save_attachment_dialog() {
        let attachments = app.save_attachment_attachments();
        let cursor = render_save_attachment_dialog(frame, dialog, attachments, surface, &clicks);
        if let Some((x, y)) = cursor
            && question.is_none()
        {
            frame.set_cursor_position((x, y));
        }
    }

    if let Some(prompt) = app.message_prompt() {
        let prompt = TextPrompt {
            title: prompt.title(),
            label: prompt.label(),
            hints: prompt.hints(),
            input: prompt.input(),
            note: prompt.note(),
        };
        let area = frame.area();
        if let Some(cursor) = render_text_prompt(frame, area, &prompt, surface, &clicks)
            && question.is_none()
        {
            frame.set_cursor_position(cursor);
        }
    }

    if let Some(picker) = app.link_picker() {
        render_link_picker(frame, picker, surface, &clicks);
    }

    render_piped_message(frame, app, surface);
    render_help(frame, app, surface);
    if let Some(question) = &question {
        render_question(frame, question, theme.focused(), &clicks);
    }
    render_passphrase_prompt(frame, app, theme);
}

/// Say how to configure an account in the file at `config_path`, on a screen
/// that has nothing else to show.
pub(crate) fn render_welcome(
    frame: &mut Frame<'_>,
    config_path: &str,
    theme: Theme,
    clicks: &Clicks,
) {
    clicks.clear();
    let surface = theme.focused();
    let mut lines = Vec::new();
    for section in welcome::instructions(config_path) {
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        match section {
            Section::Text(text) => lines.push(Line::styled(text, surface.text_style())),
            Section::Literal(text) => lines.extend(
                text.lines()
                    .map(|line| Line::styled(format!("  {line}"), surface.label_style())),
            ),
        }
    }

    let area = frame.area();
    let content_width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = content_width.saturating_add(4).min(area.width);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title("Welcome to Elma"))
        .title_bottom(surface.key_hints(&welcome::HINTS))
        .padding(Padding::horizontal(1));
    let paragraph = Paragraph::new(lines)
        .style(surface.style())
        .block(block)
        .wrap(Wrap { trim: false });
    let height = u16::try_from(paragraph.line_count(width))
        .unwrap_or(u16::MAX)
        .min(area.height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    if popup.height > 0 {
        clicks.add_hints(popup, &welcome::HINTS);
    }
    frame.render_widget(paragraph, popup);
}

/// List the keys of the current view, over that view.
fn render_help(frame: &mut Frame<'_>, app: &mut App, surface: Surface) {
    let clicks = app.clicks().clone();
    let Some(help) = app.help_screen_mut() else {
        return;
    };
    const HINTS: [(&str, &str); 2] = [("Up/Down", "Scroll"), ("Esc", "Close")];
    let lines = help_lines(help.topic(), surface);

    let area = frame.area();
    let content_width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (content_width + 4).min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    if width < 20 || height < 3 {
        return;
    }
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title(help.topic().title()))
        .title_bottom(surface.key_hints(&HINTS))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);
    clicks.add(area, Click::Dismiss);
    clicks.add(popup, Click::Nothing);
    clicks.add_hints(popup, &HINTS);
    help.scroll.set_extent(lines.len(), inner.height as usize);
    let scroll = u16::try_from(help.scroll.offset()).unwrap_or(u16::MAX);

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines)
            .style(surface.style())
            .block(block)
            .scroll((scroll, 0)),
        popup,
    );
}

fn help_lines(topic: HelpTopic, surface: Surface) -> Vec<Line<'static>> {
    let sections = topic.sections();
    let key_width = sections
        .iter()
        .flat_map(|section| section.keys)
        .map(|(key, _)| key.width())
        .max()
        .unwrap_or(0);

    let mut lines = Vec::new();
    for section in sections {
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            section.heading,
            surface.label_style(),
        )));
        for (key, description) in section.keys {
            lines.push(Line::from(vec![
                Span::styled(format!("  {key:<key_width$}"), surface.hot_style()),
                Span::styled(format!("  {description}"), surface.text_style()),
            ]));
        }
    }
    lines
}

/// Show the command a message was handed to, and what it printed.
fn render_piped_message(frame: &mut Frame<'_>, app: &mut App, surface: Surface) {
    let clicks = app.clicks().clone();
    let Some(piped) = app.piped_message_mut() else {
        return;
    };
    let hints: &[(&str, &str)] = match piped.state() {
        PipeState::Running { .. } => &[("Esc", "Stop")],
        PipeState::Done(_) => &[("Up/Down", "Scroll"), ("Esc", "Close")],
    };
    let strong = |style: Style| style.add_modifier(Modifier::BOLD);
    let (status, output) = match piped.state() {
        PipeState::Running { started, .. } => (
            Line::styled(
                progress_text("Running", clock::elapsed(*started)),
                strong(surface.warning_style()),
            ),
            Vec::new(),
        ),
        PipeState::Done(outcome) => {
            let style = match outcome.success {
                true => surface.label_style(),
                false => strong(surface.warning_style()),
            };
            let output = match outcome.output.as_str() {
                "" => vec![Line::styled("(no output)", surface.muted_style())],
                output => output
                    .lines()
                    .map(|line| Line::raw(expand_tabs(line)))
                    .collect(),
            };
            (Line::styled(outcome.status.clone(), style), output)
        }
    };

    let screen = frame.area();
    let width = screen.width.saturating_sub(4).min(100);
    let text = Paragraph::new(output)
        .style(surface.style())
        .wrap(Wrap { trim: false });
    let rows = text.line_count(width.saturating_sub(4));
    // The status, and the frame around it all.
    let around = 4;
    let height = u16::try_from(rows + around).unwrap_or(u16::MAX);
    let height = height.min(screen.height.saturating_sub(2));
    if width < 20 || height < 4 {
        return;
    }
    let popup = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    let title = piped.command().replace(char::is_control, " ");
    let title = fit_text_with_padding(&title, usize::from(width) - 6, false);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title(&title))
        .title_bottom(surface.key_hints(hints))
        .padding(Padding::horizontal(1));
    let [status_area, _, text_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(block.inner(popup));
    clicks.add(screen, Click::Nothing);
    clicks.add_hints(popup, hints);
    piped.scroll.set_extent(rows, text_area.height.into());
    let scroll = u16::try_from(piped.scroll.offset()).unwrap_or(u16::MAX);

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    frame.render_widget(status, status_area);
    frame.render_widget(text.scroll((scroll, 0)), text_area);
}

/// Ask for the passphrase a worker is waiting on, over whatever is showing.
///
/// What is typed is shown as a run of dots, and only up to a point: the length
/// of a passphrase is a secret of its own.
fn render_passphrase_prompt(frame: &mut Frame<'_>, app: &App, theme: Theme) {
    let Some(prompt) = app.passphrase_prompt() else {
        return;
    };
    let surface = theme.focused();
    let area = frame.area();
    let width = area.width.saturating_sub(4).min(64);
    let height: u16 = 6;
    if width < 20 || area.height < height {
        return;
    }
    let popup = Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title("OpenPGP passphrase"))
        .title_bottom(surface.key_hints(&[("Enter", "Unlock"), ("Esc", "Cancel")]));
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.height < 3 || inner.width == 0 {
        return;
    }

    let request = prompt.request();
    let mut lines = vec![Line::from(Span::styled(
        request.description.clone(),
        surface.text_style(),
    ))];
    lines.push(if request.retry {
        Line::from(Span::styled(
            "That passphrase was wrong; try again.",
            surface.hot_style(),
        ))
    } else {
        Line::raw("")
    });

    let label = "Passphrase: ";
    let room = (inner.width as usize).saturating_sub(label.width() + 1);
    let mask = "•".repeat(prompt.typed().min(room).min(16));
    lines.push(Line::from(vec![
        Span::styled(label, surface.label_style()),
        Span::styled(
            mask.clone(),
            surface.warning_style().add_modifier(Modifier::BOLD),
        ),
    ]));

    let paragraph = Paragraph::new(lines)
        .style(surface.style())
        .wrap(Wrap { trim: true });
    frame.render_widget(paragraph, inner);

    let cursor_x = inner.x + (label.width() + mask.chars().count()) as u16;
    frame.set_cursor_position((cursor_x.min(inner.x + inner.width - 1), inner.y + 2));
}

/// Frame of the throbber shown next to a background operation.
///
/// Driven purely by elapsed time, so every spinner in the UI animates off the
/// main loop's redraw tick without any state of its own.
fn spinner_frame(elapsed: Duration) -> char {
    const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let idx = (elapsed.as_millis() / 80) as usize % SPINNER.len();
    SPINNER[idx]
}

/// `⠹ Loading 'Invoice' (1.2s)` — one line describing work still running.
fn progress_text(label: &str, elapsed: Duration) -> String {
    format!(
        "{} {label} ({:.1}s)",
        spinner_frame(elapsed),
        elapsed.as_secs_f32()
    )
}

/// Draw the action bar, optionally reserving space for the commit indicator.
/// While an entry is highlighted, `flash` has the bar to show instead of `text`.
fn render_action_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    text: String,
    flash: Option<&Flash>,
    indicator: Option<(String, ProgressMode)>,
    theme: Theme,
    clicks: Option<&Clicks>,
) {
    if area.width == 0 {
        return;
    }
    if let Some(clicks) = clicks {
        clicks.add_action_bar(area, flash.map_or(text.as_str(), Flash::bar));
    }
    let line = match flash {
        Some(flash) => {
            let [before, entry, after] = flash.parts();
            Line::from(vec![
                Span::raw(before),
                Span::styled(entry, theme.flash_style()),
                Span::raw(after),
            ])
        }
        None => Line::raw(text),
    };

    if let Some((indicator, mode)) = indicator {
        let indicator_style = theme.indicator_style(mode);
        let indicator_block_style = theme.indicator_fill_style(mode);

        let indicator_width = indicator.chars().count() as u16;

        if indicator_width >= area.width {
            let indicator_widget = Paragraph::new(indicator)
                .style(indicator_style)
                .block(Block::default().style(indicator_block_style));
            frame.render_widget(indicator_widget, area);
            return;
        }

        let segments = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(indicator_width)])
            .split(area);

        let action_bar = Paragraph::new(line)
            .style(theme.bar_style())
            .block(Block::default());
        frame.render_widget(action_bar, segments[0]);

        let indicator_widget = Paragraph::new(indicator)
            .style(indicator_style)
            .block(Block::default().style(indicator_block_style));
        frame.render_widget(indicator_widget, segments[1]);
        if let Some(clicks) = clicks {
            clicks.add(segments[1], Click::Nothing);
        }
    } else {
        let action_bar = Paragraph::new(line)
            .style(theme.bar_style())
            .block(Block::default());
        frame.render_widget(action_bar, area);
    }
}

/// Render the inbox list together with action and status bars.
fn render_inbox(frame: &mut Frame<'_>, app: &mut App, theme: Theme) {
    let search_focused = app.search_state().is_some_and(|s| s.2);
    let layout = if search_focused {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(0),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(frame.area())
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(frame.area())
    };

    render_action_bar(
        frame,
        layout[0],
        app.inbox_action_bar(),
        app.action_bar_flash(),
        app.commit_indicator(),
        theme,
        // Its keys are text while there is a query to type.
        (!search_focused).then(|| app.clicks()),
    );

    let message_area = layout[1];
    let info_area = layout[2];

    render_message_table(frame, app, message_area, theme);

    // Render unfocused search as a popup overlay in the top-right of the message area.
    if !search_focused {
        render_search_popup(frame, message_area, app, theme.covered());
    }

    if let Some((account, mailbox, state)) = app.loading_overlay() {
        // Nothing else is up while the list is still empty, so the overlay is
        // what the user is looking at even though it takes no keys.
        render_loading_overlay(
            frame,
            message_area,
            account,
            mailbox,
            state,
            theme.focused(),
        );
    }

    let mut info_text = app.inbox_info_bar();
    // A load in flight outranks the last status: it is what the user is waiting for.
    if let Some((label, elapsed)) = app.pending_message_load() {
        info_text.push_str(" — ");
        info_text.push_str(&progress_text(label, elapsed));
    } else if let Some(status) = app.inbox_status_line()
        && !status.is_empty()
    {
        info_text.push_str(" — ");
        info_text.push_str(status);
    }
    let info_bar = Paragraph::new(info_text)
        .style(theme.bar_style())
        .block(Block::default());
    frame.render_widget(info_bar, info_area);

    if search_focused {
        let cursor_pos = render_search_panel(frame, layout[3], app, theme);
        if let Some((x, y)) = cursor_pos
            && app.question().is_none()
        {
            frame.set_cursor_position((x, y));
        }
    }
}

/// Explain the wait while a mailbox has nothing to show yet.
///
/// Shown on the cold start, when switching accounts and when switching
/// mailboxes -- anywhere the list is empty because a load is still running.  It
/// takes no keys: the app stays usable underneath, and the overlay disappears by
/// itself as soon as the first messages land.
fn render_loading_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    account: &str,
    mailbox: MailboxKind,
    state: &LoadingState,
    surface: Surface,
) {
    let (headline, detail) = match &state.phase {
        LoadPhase::Connecting => (
            "Connecting to the mail server".to_string(),
            "Signing in and opening the mailbox...".to_string(),
        ),
        LoadPhase::Opening => (
            "Opening the folder".to_string(),
            "Fetching the message list...".to_string(),
        ),
        LoadPhase::Receiving { loaded, total } => (
            "Receiving messages".to_string(),
            format!("{loaded} of {total} headers"),
        ),
        LoadPhase::Failed(reason) => ("Could not open this mailbox".to_string(), reason.clone()),
    };

    let failed = matches!(state.phase, LoadPhase::Failed(_));

    let title = format!("{account} • {mailbox}");
    let elapsed = state.elapsed();
    // A failure is not still running, so it gets neither throbber nor timer.
    let status = if failed {
        headline
    } else {
        format!(
            "{} {} ({:.1}s)",
            spinner_frame(elapsed),
            headline,
            elapsed.as_secs_f32()
        )
    };

    // Wide enough for the longest line, but never wider than the space there is.
    let content_width = [title.as_str(), status.as_str(), detail.as_str()]
        .iter()
        .map(|line| text_width(line))
        .max()
        .unwrap_or(0) as u16;
    let width = (content_width + 4).clamp(24, 72).min(area.width);
    if area.width < 24 {
        return;
    }

    // A backend error is a sentence, not a label, so the box grows to however
    // many rows it wraps to rather than clipping the half that says why.
    let text_width_available = width.saturating_sub(4).max(1) as usize;
    let detail_rows = text_width(&detail).div_ceil(text_width_available).max(1) as u16;
    // Two borders and the status line, plus however far the detail wraps, and
    // the way out of a failure.
    let hint_rows = if failed { 1 } else { 0 };
    let height = (3 + detail_rows + hint_rows).min(area.height);
    if height < 4 {
        return;
    }

    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect::new(x, y, width, height);

    // Same surface as every other popup: the frame carries the popup background
    // rather than letting the message list show through it.  The overlay takes
    // no keys, so its frame carries a name and nothing else.
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title(&title))
        .padding(Padding::horizontal(1));
    let inner = block.inner(popup);

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // The name in the frame says which mailbox is being waited on, so it is the
    // headline underneath that has to say a failure is one.
    let status_style = if failed {
        surface.hot_style()
    } else {
        Style::default()
    };
    let mut lines = vec![
        Line::from(Span::styled(status, status_style)),
        Line::from(Span::styled(detail, surface.muted_style())),
    ];
    if failed {
        lines.push(Line::from("Press F5 to try again."));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .style(surface.style())
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_search_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    theme: Theme,
) -> Option<(u16, u16)> {
    let (value, cursor, _focused) = app.search_state()?;

    if area.height == 0 || area.width == 0 {
        return None;
    }

    let scope = app.search_scope();
    let label = match scope {
        SearchScope::Loaded => "Find: ",
        SearchScope::Folder => "Find on the server: ",
        SearchScope::Everywhere => "Find in all folders: ",
    };
    let label_width = label.width() as u16;
    let (visible, cursor_col) =
        text_field_view(value, cursor, area.width.saturating_sub(label_width));
    let enter = match scope {
        SearchScope::Loaded => "activate",
        SearchScope::Folder | SearchScope::Everywhere => "search",
    };
    let tab = match app.next_search_scope() {
        SearchScope::Loaded => "filter the list instead",
        SearchScope::Folder => "search on the server",
        SearchScope::Everywhere => "search all folders",
    };
    let help = format!(" (<Enter> {enter}, <Tab> {tab}, <Esc> cancel, <^F>/<^L> same sender/list)");

    let spans = vec![
        Span::raw(label),
        Span::raw(visible),
        Span::styled(help, theme.hint_style()),
    ];
    let paragraph = Paragraph::new(Line::from(spans));
    frame.render_widget(paragraph, area);

    let max_x = area.x + area.width.saturating_sub(1);
    let cursor_x = (area.x + label_width + cursor_col).min(max_x);
    Some((cursor_x, area.y))
}

/// Render the search panel as a popup overlay in the top-right of `area`.
///
/// Always drawn on the covered surface: it reports a filter that is still in
/// force, and the keys are going to the message list underneath it.
fn render_search_popup(frame: &mut Frame<'_>, area: Rect, app: &App, surface: Surface) {
    let Some((value, _cursor, _focused)) = app.search_state() else {
        return;
    };

    let margin_top: u16 = 1;
    let margin_right: u16 = 3;

    let is_everywhere = app.search_scope() == SearchScope::Everywhere;
    let line1 = match app.search_source() {
        SearchSource::Loaded => "Showing results for:".to_string(),
        SearchSource::Waiting(elapsed) if is_everywhere => {
            progress_text("Searching all folders for:", elapsed)
        }
        SearchSource::Waiting(elapsed) => progress_text("Searching the server for:", elapsed),
        SearchSource::Server if is_everywhere => "Found in all folders for:".to_string(),
        SearchSource::Server => "Found on the server for:".to_string(),
        SearchSource::Failed(_) => "The server did not search for:".to_string(),
    };
    let reason = match app.search_source() {
        SearchSource::Failed(reason) => reason,
        _ => "",
    };
    // 1 char padding on each side inside the border
    let inner_width = text_width(&line1).max(value.width()) as u16 + 2;

    let toggle = match app.next_search_scope() {
        SearchScope::Loaded => "Filter list",
        SearchScope::Folder => "Search server",
        SearchScope::Everywhere => "Search all folders",
    };
    let hints = [("/", "Change"), ("Tab", toggle), ("Esc", "Clear")];
    let hints_width = surface.key_hints(&hints).width() as u16;
    let inner_width = inner_width.max(hints_width);

    let width = inner_width + 2; // borders only; padding handled by Block
    // It is a sentence, so it wraps, with room for the words that do not fit.
    let reason_width = usize::from(inner_width).saturating_sub(12).max(1);
    let reason_height = text_width(reason).div_ceil(reason_width).min(6) as u16;
    let height = 2 + reason_height + 2; // 2 content lines + 2 border

    if area.width < width + margin_right || area.height < height + margin_top {
        return;
    }

    let x = area.x + area.width - width - margin_right;
    let y = area.y + margin_top;
    let popup_area = Rect::new(x, y, width, height);

    app.clicks().add(popup_area, Click::Nothing);
    app.clicks().add_hints(popup_area, &hints);

    let popup_style = surface.style();
    let text_style = surface.text_style();

    let block = Block::default()
        .borders(Borders::ALL)
        .style(popup_style)
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title("Search"))
        .title_bottom(surface.key_hints(&hints))
        .padding(Padding::horizontal(1));

    let value_style = text_style.add_modifier(Modifier::BOLD);

    let mut lines = vec![
        Line::from(Span::styled(line1, text_style)),
        Line::from(Span::styled(value, value_style)),
    ];
    if !reason.is_empty() {
        lines.push(Line::from(Span::styled(reason, surface.warning_style())));
    }

    frame.render_widget(Clear, popup_area);
    let paragraph = Paragraph::new(lines)
        .style(popup_style)
        .wrap(Wrap { trim: true })
        .block(block);
    frame.render_widget(paragraph, popup_area);
}

/// Render the compose dialog.
///
/// `covered_by_menu` says whether a shortcut menu is going to be drawn on top;
/// the two prompts compose puts up itself are found here.  Either way the
/// dialog steps back to the covered surface, so the box taking keys is the one
/// that stands out.
/// How tall the line under the compose buttons may grow.
const COMPOSE_STATUS_MAX_LINES: usize = 4;

/// `text` broken into lines of at most `width` columns at spaces, a word too
/// long for a line split where it must.  More than `max_lines` and the last
/// one ends in `…`.
fn wrap_words(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let needed = if line.is_empty() { 0 } else { line.width() + 1 } + word.width();
        if needed <= width {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        for ch in word.chars() {
            if line.width() + ch.width().unwrap_or(0) > width {
                lines.push(std::mem::take(&mut line));
            }
            line.push(ch);
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        let last = lines.last_mut().expect("max_lines is not zero");
        while !last.is_empty() && last.width() + 1 > width {
            last.pop();
        }
        last.push('…');
    }
    lines
}

fn render_compose(frame: &mut Frame<'_>, app: &mut App, theme: Theme, covered_by_menu: bool) {
    if app.compose_state().is_none() {
        render_inbox(frame, app, theme);
        return;
    }

    let covered = covered_by_menu
        || app.compose_state().is_some_and(|state| {
            state.attachment_prompt().is_some() || state.large_attachment_question().is_some()
        });
    let surface = if covered {
        theme.covered()
    } else {
        theme.focused()
    };

    let frame_area = frame.area();
    let dialog_width = if frame_area.width >= 90 {
        80u16.min(frame_area.width)
    } else {
        frame_area.width
    };
    let dialog_height = if frame_area.height > 30 {
        ((frame_area.height as u32 * 80) / 100).max(1) as u16
    } else {
        frame_area.height
    };

    let offset_x = frame_area
        .width
        .saturating_sub(dialog_width)
        .saturating_div(2);
    let offset_y = frame_area
        .height
        .saturating_sub(dialog_height)
        .saturating_div(2);

    let modal_area = Rect::new(
        frame_area.x + offset_x,
        frame_area.y + offset_y,
        dialog_width,
        dialog_height,
    );

    let keys = if covered {
        Vec::new()
    } else {
        app.compose_keys()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title(&app.compose_title()))
        // Whatever covers the dialog has the keys, so the dialog stops
        // offering its own -- the same rule that empties them mid-send.
        .title_bottom(surface.key_hints(&keys));
    let inner = block.inner(modal_area);

    frame.render_widget(Clear, modal_area);
    frame.render_widget(block, modal_area);
    let clicks = app.clicks().clone();
    clicks.add(frame_area, Click::Nothing);
    clicks.add_hints(modal_area, &keys);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let attachment_count = app
        .compose_state()
        .map(|state| state.attachments().len())
        .unwrap_or(0);
    let has_pgp_row = app
        .compose_state()
        .is_some_and(|state| state.pgp().is_some());
    let header_rows: u16 = if has_pgp_row { 5 } else { 4 };

    // While the backend has the message the whole view is read-only, so nothing
    // offers focus: no lit button, no cursor.
    let pending_outgoing = app
        .pending_outgoing()
        .map(|(label, elapsed)| format!("{} — please wait", progress_text(label, elapsed)));
    let busy = pending_outgoing.is_some();

    // The frame lists the keys, so the line under the buttons is left with what
    // no key can tell the user.
    let status_text = pending_outgoing
        .or_else(|| app.compose_status_line().map(|text| text.to_string()))
        .or_else(|| app.compose_format_note())
        .unwrap_or_else(|| "Drop a file on the terminal to attach it.".to_string());
    // An error is only useful whole -- the reason comes last -- so the line
    // grows to take it, at the body's expense.
    let status_lines = wrap_words(&status_text, inner.width as usize, COMPOSE_STATUS_MAX_LINES);
    let status_height = status_lines.len().max(1) as u16;

    let attachments_height = if attachment_count == 0 {
        0
    } else {
        (attachment_count as u16).saturating_add(1).min(6)
    };

    // The name and the keys live in the frame, so the first row inside the
    // dialog is the first field.
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_rows),
            Constraint::Length(attachments_height),
            Constraint::Min(4),
            Constraint::Length(2),
            Constraint::Length(status_height),
        ])
        .split(inner);

    let field_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(if has_pgp_row { 1 } else { 0 }),
        ])
        .split(layout[0]);

    let mut cursor_pos = None;

    {
        let state = app.compose_state().expect("compose state should exist");
        for (area, label, field) in [
            (field_rows[0], "To", ComposeField::To),
            (field_rows[1], "Cc", ComposeField::Cc),
            (field_rows[2], "Bcc", ComposeField::Bcc),
            (field_rows[3], "Subject", ComposeField::Subject),
        ] {
            let (value, cursor) = state.field_data(field);
            let left = area.x + label.width() as u16 + 2;
            let view_cursor = if state.is_field_focused(field) {
                cursor
            } else {
                0
            };
            let first = text_field_start(value, view_cursor, area.right().saturating_sub(left));
            clicks.add(area, Click::Field { field, left, first });
            if cursor_pos.is_none() {
                cursor_pos = render_compose_field(frame, area, state, label, field, surface);
            } else {
                render_compose_field(frame, area, state, label, field, surface);
            }
        }
        render_compose_security(frame, field_rows[4], state, surface, &clicks);
    }

    if attachments_height > 0 {
        let state = app.compose_state().expect("compose state should exist");
        render_compose_attachments(frame, layout[1], state, surface, &clicks);
    }

    render_compose_body(frame, layout[2], app, theme, surface);
    clicks.add(layout[2], Click::ComposeText);

    {
        let state = app.compose_state().expect("compose state should exist");
        render_compose_buttons(frame, layout[3], state, busy, surface, &clicks);
    }

    if !covered && !busy {
        let state = app.compose_state().expect("compose state should exist");
        render_suggestions(frame, field_rows.as_ref(), inner, state, surface, &clicks);
    }

    let status = Paragraph::new(status_lines.into_iter().map(Line::from).collect::<Vec<_>>())
        .style(if busy {
            surface.style().patch(surface.warning_style())
        } else {
            surface.style()
        })
        .alignment(Alignment::Center);
    frame.render_widget(status, layout[4]);

    // Quitting asks its question over these as well.
    let prompt_surface = if covered_by_menu {
        theme.covered()
    } else {
        theme.focused()
    };
    if let Some(prompt) = app
        .compose_state()
        .and_then(|state| state.attachment_prompt().map(|(v, c)| (v.to_string(), c)))
    {
        let prompt_cursor =
            render_attachment_prompt(frame, modal_area, &prompt, prompt_surface, &clicks);
        if let Some(pos) = prompt_cursor {
            cursor_pos = Some(pos);
        }
    }

    if let Some((name, size, projected)) = app
        .compose_state()
        .and_then(|state| state.large_attachment_question())
    {
        let sizes = (size, projected);
        let surface = prompt_surface;
        render_large_attachment_prompt(frame, modal_area, &name, sizes, surface, &clicks);
        // The question owns the view until it is answered; nothing underneath
        // it takes typing, so nothing underneath it shows a caret.
        cursor_pos = None;
    }

    if busy || app.question().is_some() {
        cursor_pos = None;
    }

    if let Some((x, y)) = cursor_pos {
        frame.set_cursor_position((x, y));
    }
}

fn render_compose_attachments(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ComposeState,
    surface: Surface,
    clicks: &Clicks,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let focused = state.is_attachments_focused();
    let attachments = state.attachments();
    let selected = state.attachment_selected();

    let label_style = surface.label_style();
    let muted = surface.muted_style();

    let header = Paragraph::new(Line::from(vec![
        Span::styled(format!("Attachments ({}):", attachments.len()), label_style),
        // What the message weighs on the wire, which is what a provider's limit
        // is measured against -- see ComposeState::message_size.
        Span::styled(
            format!(
                "  message size {}",
                format_size(state.message_size()).trim()
            ),
            surface.text_style(),
        ),
        Span::styled("  [Del/Backspace to remove]", muted),
    ]))
    .style(surface.style());
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    frame.render_widget(header, rows[0]);

    let list_area = rows[1];
    if list_area.height == 0 {
        return;
    }

    let visible = list_area.height as usize;
    let total = attachments.len();
    let sel = selected.unwrap_or(0);
    let start = if total > visible {
        sel.saturating_sub(visible - 1)
    } else {
        0
    };

    let entry_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Length(1); visible.min(total.max(1))])
        .split(list_area);

    for (row_idx, attachment_idx) in (start..total.min(start + visible)).enumerate() {
        let Some(area) = entry_rows.get(row_idx) else {
            break;
        };
        let attachment = &attachments[attachment_idx];
        let is_selected = Some(attachment_idx) == selected;
        let row_style = if focused && is_selected {
            surface.select_style()
        } else if is_selected {
            surface.marked_style()
        } else {
            Style::default()
        };
        let marker = if is_selected { "▶ " } else { "  " };
        let text = format!(
            "{marker}{name}  ({mime}, {size})",
            name = attachment.filename,
            mime = attachment.mime_type,
            size = format_size(attachment.size()).trim()
        );
        let line = Line::from(Span::styled(text, row_style));
        let paragraph = Paragraph::new(line).style(surface.style());
        frame.render_widget(paragraph, *area);
        clicks.add(*area, Click::Attachment(attachment_idx));
    }

    if total == 0 {
        let placeholder =
            Paragraph::new(Line::from(Span::styled("(none)", muted))).style(surface.style());
        if let Some(area) = entry_rows.first() {
            frame.render_widget(placeholder, *area);
        }
    }
}

fn render_attachment_prompt(
    frame: &mut Frame<'_>,
    modal_area: Rect,
    (value, cursor): &(String, usize),
    surface: Surface,
    clicks: &Clicks,
) -> Option<(u16, u16)> {
    let prompt = TextPrompt {
        title: "Attach file",
        label: "Path: ",
        hints: &[("Enter", "Attach"), ("Esc", "Cancel")],
        input: (value, *cursor),
        note: "",
    };
    render_text_prompt(frame, modal_area, &prompt, surface, clicks)
}

/// A popup with a single field.
struct TextPrompt<'a> {
    title: &'a str,
    label: &'a str,
    hints: &'a [(&'a str, &'a str)],
    /// The text, and where in it the cursor is.
    input: (&'a str, usize),
    /// What to say below the field.
    note: &'a str,
}

/// Ask for a line of text in the middle of `modal_area`.
fn render_text_prompt(
    frame: &mut Frame<'_>,
    modal_area: Rect,
    prompt: &TextPrompt<'_>,
    surface: Surface,
    clicks: &Clicks,
) -> Option<(u16, u16)> {
    let min_width: u16 = 50;
    let width = modal_area
        .width
        .saturating_sub(4)
        .min(80)
        .max(min_width.min(modal_area.width));
    if width < 10 {
        return None;
    }
    let height: u16 = 4;
    if modal_area.height < height + 2 {
        return None;
    }

    let x = modal_area.x + modal_area.width.saturating_sub(width) / 2;
    let y = modal_area.y + modal_area.height.saturating_sub(height) / 2;
    let area = Rect::new(x, y, width, height);

    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title(prompt.title))
        .title_bottom(surface.key_hints(prompt.hints));
    let inner = block.inner(area);
    clicks.add(modal_area, Click::Nothing);
    clicks.add_hints(area, prompt.hints);

    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }

    let label = prompt.label;
    let label_width = label.width() as u16;
    let (value, cursor) = prompt.input;
    let (visible, cursor_col) =
        text_field_view(value, cursor, inner.width.saturating_sub(label_width));

    let line = Line::from(vec![
        Span::styled(label, surface.label_style()),
        Span::styled(
            visible.to_string(),
            surface.warning_style().add_modifier(Modifier::BOLD),
        ),
    ]);
    let note = Line::styled(prompt.note, surface.muted_style());
    let paragraph = Paragraph::new(vec![line, note]).style(surface.style());
    frame.render_widget(paragraph, inner);

    let max_x = inner.x + inner.width.saturating_sub(1);
    let cursor_x = (inner.x + label_width + cursor_col).min(max_x);
    Some((cursor_x, inner.y))
}

/// Ask whether a file large enough to matter should really be attached.
///
/// No text field, so nothing here claims the cursor: the dialog takes a yes or
/// a no and hands compose straight back.
fn render_large_attachment_prompt(
    frame: &mut Frame<'_>,
    modal_area: Rect,
    name: &str,
    (size, projected): (usize, usize),
    surface: Surface,
    clicks: &Clicks,
) {
    const HINTS: [(&str, &str); 2] = [("Enter/y", "Attach"), ("Esc/n", "Skip")];
    let min_width: u16 = 50;
    let width = modal_area
        .width
        .saturating_sub(4)
        .min(80)
        .max(min_width.min(modal_area.width));
    if width < 10 {
        return;
    }
    let height: u16 = 4;
    if modal_area.height < height + 2 {
        return;
    }

    let x = modal_area.x + modal_area.width.saturating_sub(width) / 2;
    let y = modal_area.y + modal_area.height.saturating_sub(height) / 2;
    let area = Rect::new(x, y, width, height);

    // A question about a limit rather than a form, so the frame itself is drawn
    // as a warning -- but the name and the keys read the same as every other
    // dialog's.
    let warning = surface.warning_style().add_modifier(Modifier::BOLD);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.warning_style())
        .border_type(surface.border_type())
        .title_top(surface.title("Large attachment"))
        .title_bottom(surface.key_hints(&HINTS));
    let inner = block.inner(area);
    clicks.add(modal_area, Click::Nothing);
    clicks.add_hints(area, &HINTS);

    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // The size leads the second line rather than trailing the name, so a long
    // name being clipped cannot take the number with it.
    let lines = vec![
        Line::from(Span::styled(name.to_string(), warning)),
        Line::from(Span::raw(format!(
            "{}. Attach anyway? Message would be {}.",
            format_size(size).trim(),
            format_size(projected).trim()
        ))),
    ];
    frame.render_widget(Paragraph::new(lines).style(surface.style()), inner);
}

/// List the suggested recipients under the field they are for.
fn render_suggestions(
    frame: &mut Frame<'_>,
    rows: &[Rect],
    dialog: Rect,
    state: &ComposeState,
    surface: Surface,
    clicks: &Clicks,
) {
    let (suggestions, selected) = state.suggestions();
    let field = [
        (ComposeField::To, "To: "),
        (ComposeField::Cc, "Cc: "),
        (ComposeField::Bcc, "Bcc: "),
    ]
    .into_iter()
    .zip(rows)
    .find(|((field, _), _)| state.is_field_focused(*field));
    let Some(((_, label), row)) = field else {
        return;
    };

    let widest = suggestions.iter().map(|text| text.width()).max();
    let indent = label.width() as u16;
    let area = Rect {
        x: row.x + indent,
        y: row.y + 1,
        width: (widest.unwrap_or(0) as u16).saturating_add(2),
        height: suggestions.len() as u16,
    }
    .intersection(dialog);
    if area.is_empty() {
        return;
    }
    for (index, row) in area.rows().enumerate() {
        clicks.add(row, Click::Suggestion(index));
    }

    let lines: Vec<_> = suggestions
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let style = if selected == Some(index) {
                surface.select_style()
            } else {
                surface.field_style()
            };
            let width = usize::from(area.width);
            Line::from(Span::styled(
                format!("{:<width$}", format!(" {text}")),
                style,
            ))
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).style(surface.field_style()), area);
}

fn render_compose_field(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ComposeState,
    label: &str,
    field: ComposeField,
    surface: Surface,
) -> Option<(u16, u16)> {
    if area.height == 0 || area.width == 0 {
        return None;
    }

    let focused = state.is_field_focused(field);
    let (value, cursor) = state.field_data(field);

    let label_text = format!("{label}: ");
    let label_style = surface.label_style();
    let placeholder_style = surface.muted_style();
    let value_style = if focused {
        surface.warning_style().add_modifier(Modifier::BOLD)
    } else {
        surface.text_style()
    };

    let label_width = label_text.width() as u16;
    // An unfocused field scrolls back to the start: its cursor is wherever the
    // user last left it, and the head of an address is the useful part.
    let view_cursor = if focused { cursor } else { 0 };
    let (visible, cursor_col) =
        text_field_view(value, view_cursor, area.width.saturating_sub(label_width));

    let mut spans = vec![Span::styled(label_text, label_style)];
    if value.is_empty() {
        spans.push(Span::styled("<empty>".to_string(), placeholder_style));
    } else {
        spans.push(Span::styled(visible.to_string(), value_style));
    }

    let base_style = if focused {
        surface.field_style()
    } else {
        surface.style()
    };

    let paragraph = Paragraph::new(Line::from(spans)).style(base_style);
    frame.render_widget(paragraph, area);

    if !focused {
        return None;
    }

    let max_x = area.x + area.width.saturating_sub(1);
    let cursor_x = (area.x + label_width + cursor_col).min(max_x);

    Some((cursor_x, area.y))
}

/// The OpenPGP switches, lined up with the fields above them.
fn render_compose_security(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ComposeState,
    surface: Surface,
    clicks: &Clicks,
) {
    let Some(choice) = state.pgp() else {
        return;
    };
    if area.height == 0 || area.width == 0 {
        return;
    }

    let mut spans = vec![Span::styled("PGP: ", surface.label_style())];
    for (index, (toggle, label, on)) in [
        (SecurityToggle::Sign, "Sign", choice.sign),
        (SecurityToggle::Encrypt, "Encrypt", choice.encrypt),
    ]
    .into_iter()
    .enumerate()
    {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let mark = if on { "x" } else { " " };
        let focused = state.focus() == ComposeFocus::Security(toggle);
        let style = if focused {
            surface.select_style()
        } else if on {
            surface.text_style().add_modifier(Modifier::BOLD)
        } else {
            surface.text_style()
        };
        let left = area.x + spans.iter().map(Span::width).sum::<usize>() as u16;
        let text = format!("[{mark}] {label}");
        let switch = Rect::new(left, area.y, text.width() as u16, 1);
        clicks.add(switch.intersection(area), Click::Security(toggle));
        spans.push(Span::styled(text, style));
    }

    let paragraph = Paragraph::new(Line::from(spans)).style(surface.style());
    frame.render_widget(paragraph, area);
}

fn render_compose_body(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut App,
    theme: Theme,
    surface: Surface,
) {
    if area.height == 0 || area.width == 0 {
        if let Some(state) = app.compose_state_mut() {
            state.set_body_view_height(0);
            state.set_body_scroll(0);
        }
        return;
    }

    let (focused, all_lines) = {
        let Some(state) = app.compose_state() else {
            return;
        };

        let focused = state.is_body_focused();
        if state.body_text().is_empty() {
            let placeholder =
                Line::styled("Press [Edit message] to compose.", surface.muted_style());
            (focused, vec![placeholder])
        } else if state.is_plain_text() {
            // Shown as it goes out: what the formatting comes to without HTML
            // is exactly what is worth seeing before sending.
            let text = state.body_plain().unwrap_or_default();
            let lines = plaintext::render(text, theme.on(surface), surface.muted_style());
            (focused, lines)
        } else {
            let mut lines =
                viewer::render_document(state.body_text(), area.width, theme.on(surface));
            signatures::dim_marked(&mut lines, surface.muted_style());
            (focused, lines)
        }
    };

    let viewport = area.height as usize;
    if viewport == 0 {
        if let Some(state) = app.compose_state_mut() {
            state.set_body_view_height(0);
            state.set_body_scroll(0);
        }
        return;
    }

    let visible_count = viewport.max(1);

    let scroll = {
        let Some(state) = app.compose_state_mut() else {
            return;
        };
        state.set_body_view_height(visible_count);
        let max_scroll = all_lines.len().saturating_sub(visible_count);
        let clamped = state.body_scroll().min(max_scroll);
        if clamped != state.body_scroll() {
            state.set_body_scroll(clamped);
        }
        clamped
    };

    let mut lines: Vec<Line> = all_lines
        .iter()
        .skip(scroll)
        .take(visible_count)
        .cloned()
        .collect();

    while lines.len() < visible_count {
        lines.push(Line::raw(String::new()));
    }

    let base_style = if focused {
        surface.body_style()
    } else {
        surface.style()
    };

    let paragraph = Paragraph::new(lines)
        .style(base_style)
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

fn render_compose_buttons(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ComposeState,
    disabled: bool,
    surface: Surface,
    clicks: &Clicks,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let buttons = [
        (ComposeButton::Attach, "Attach file..."),
        (ComposeButton::Cancel, "Cancel"),
        (ComposeButton::Edit, "Edit message"),
        (ComposeButton::Draft, "Draft"),
        (ComposeButton::Send, "Send"),
    ];

    let mut spans = Vec::new();
    for (idx, (button, label)) in buttons.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw("   "));
        }
        if disabled {
            spans.push(Span::styled(format!("[{label}]"), surface.muted_style()));
            continue;
        }
        let focused = matches!(state.focus(), ComposeFocus::Button(active) if active == *button);
        if focused {
            spans.push(Span::styled(format!("[{label}]"), surface.select_style()));
        } else {
            spans.push(Span::styled(format!("[{label}]"), surface.text_style()));
        }
    }

    let line = Line::from(spans);
    if !disabled {
        // Every other span is a button, and the line is centered.
        let mut left = area.x + (area.width.saturating_sub(line.width() as u16)) / 2;
        for (index, span) in line.spans.iter().enumerate() {
            let width = span.width() as u16;
            if index % 2 == 0 {
                let button = Rect::new(left, area.y, width, 1).intersection(area);
                clicks.add(button, Click::Button(buttons[index / 2].0));
            }
            left += width;
        }
    }

    let paragraph = Paragraph::new(line)
        .style(surface.style())
        .alignment(Alignment::Center);

    frame.render_widget(paragraph, area);
}

/// Render the message view, falling back to the inbox if no message is open.
fn render_message(frame: &mut Frame<'_>, app: &mut App, theme: Theme) {
    let Some(view) = app.message_view() else {
        render_inbox(frame, app, theme);
        return;
    };

    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_action_bar(
        frame,
        layout[0],
        app.message_action_bar(view),
        app.action_bar_flash(),
        app.commit_indicator(),
        theme,
        Some(app.clicks()),
    );

    let notice = match app.pending_message_load() {
        Some((label, elapsed)) => Some(progress_text(label, elapsed)),
        None => match app.pending_unsubscribe() {
            Some(elapsed) => Some(progress_text("Unsubscribing", elapsed)),
            None => view.info_line.clone(),
        },
    };
    app.clicks().add(layout[1], Click::MessageText);

    let map = thread_map(app, layout[1], theme);
    let text_width = message_text_width(app, layout[1].width);
    let clicks = app.clicks().clone();
    let Some(view) = app.message_view_mut() else {
        return;
    };
    let place = render_message_body(frame, view, layout[1], text_width, map, &clicks, theme);

    // Which lines are on screen is only known now that they are.
    if let Some(view) = app.message_view() {
        let width = layout[2].width;
        let status = status_bar::message_status(app, view, notice, &place, width);
        frame.render_widget(Paragraph::new(status).style(theme.bar_style()), layout[2]);
    }
}

/// What of the open message is on screen.
struct MessagePlace {
    /// The part of the message the top of the screen is in.
    part: Option<usize>,
    /// Whether the map of the thread is there, too.
    has_map: bool,
}

/// How much of a window the text of a message makes use of, however wide that is.
const FULL_TEXT_WIDTH: u16 = 82;

/// The map of the thread around the open message, ready to be drawn next to
/// the headers or, in a wide window, next to the text below them.
struct MapPopup {
    /// Whether it is next to the text.
    floats: bool,
    title: Line<'static>,
    hints: Vec<(&'static str, &'static str)>,
    /// How much is left out, for the right of the line above and below.
    more_before: Line<'static>,
    more_after: Line<'static>,
    lines: Vec<Line<'static>>,
    /// Which message each line stands for.
    targets: Vec<Option<MessageId>>,
    width: u16,
    surface: Surface,
}

impl MapPopup {
    /// Between the popup and what is to the left of it.
    const GAP: u16 = 1;
    /// The headers do not get narrower than this.
    const MIN_HEADER_WIDTH: u16 = 40;
    /// It only floats if there is room for this many columns next to the text.
    const MIN_FLOATING_WIDTH: u16 = 24;
    /// What is left free to the right of it, if it floats.
    const MARGIN: u16 = 1;
    /// The frame and two messages, which is the least there is to show.
    const MIN_HEIGHT: usize = 4;
    /// It does not get wider than this, with its frame.
    const MAX_WIDTH: u16 = 40;
    /// The frame and a space inside of it, on both sides.
    const FRAME_WIDTH: u16 = 4;

    /// How wide it is if it floats, in a window that is wide enough for that.
    fn floating_width(window: u16) -> Option<u16> {
        let left = window.checked_sub(FULL_TEXT_WIDTH + Self::GAP + Self::MARGIN)?;
        (left >= Self::MIN_FLOATING_WIDTH).then(|| left.min(Self::MAX_WIDTH))
    }

    /// How many columns the headers lose.
    fn taken(&self) -> u16 {
        self.width + Self::GAP
    }

    /// How many of `rows` to leave free above it, if it floats.
    fn top_margin(rows: usize) -> usize {
        usize::from(rows > Self::MIN_HEIGHT)
    }

    /// Draw it at the right of `area`: as high as it needs to be if it floats,
    /// and otherwise from top to bottom.
    fn render(self, frame: &mut Frame<'_>, area: Rect, clicks: &Clicks) {
        let height = match self.floats {
            true => area.height.min(self.lines.len() as u16 + 2),
            false => area.height,
        };
        let popup = Rect {
            x: area.right() - self.width,
            width: self.width,
            height,
            ..area
        };
        clicks.add(popup, Click::Nothing);
        clicks.add_hints(popup, &self.hints);

        let surface = self.surface;
        let block = Block::default()
            .borders(Borders::ALL)
            .style(surface.style())
            .border_style(surface.border_style())
            .border_type(surface.border_type())
            .title_top(self.title)
            .title_top(self.more_before.right_aligned())
            .title_bottom(surface.key_hints(&self.hints))
            .title_bottom(self.more_after.right_aligned())
            .padding(Padding::horizontal(1));
        let inner = block.inner(popup);
        for (row, target) in inner.rows().zip(self.targets) {
            if let Some(id) = target {
                clicks.add(row, Click::InThread(id));
            }
        }
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(self.lines).block(block), popup);
    }
}

/// How many columns the text of the open message gets.  A map that floats never
/// covers any of it.
///
/// This does not depend on whether there is a place for the map at the moment, or
/// the text would change as it scrolls.
fn message_text_width(app: &App, window: u16) -> u16 {
    match MapPopup::floating_width(window) {
        Some(map) if app.thread_map(usize::MAX).is_some() => {
            window - map - MapPopup::GAP - MapPopup::MARGIN
        }
        _ => window,
    }
}

/// The map to show in `area`, if the open message is part of a thread and
/// there is room.
fn thread_map(app: &App, area: Rect, theme: Theme) -> Option<MapPopup> {
    let surface = theme.covered();
    let view = app.message_view()?;
    let floating_width = MapPopup::floating_width(area.width);
    let max_width = floating_width.unwrap_or(MapPopup::MAX_WIDTH);
    // The headers take the rows they need, and the map has to do with those, or
    // with what they leave of the window.
    let (_, header_rows) = message_headers(view, area.width, theme);
    let rows = if floating_width.is_some() {
        let shown = if has_fixed_headers(view, header_rows, area) {
            header_rows
        } else {
            let text_width = message_text_width(app, area.width);
            let (_, header_rows) = message_headers(view, text_width, theme);
            header_rows.saturating_sub(usize::from(view.scroll))
        };
        let left = usize::from(area.height).saturating_sub(shown);
        left - MapPopup::top_margin(left)
    } else {
        header_rows
    };
    let mut map = app.thread_map(rows.saturating_sub(2))?;
    let max_content = usize::from(max_width - MapPopup::FRAME_WIDTH);
    // A deep thread leaves at least half of the row to the name.
    let room_for_tree = |row: &MapRow| {
        let sender = short_sender(&app.map_entry(row).0.sender);
        let room = max_content.saturating_sub(sender.width());
        room.max(max_content / 2)
    };
    let room: Vec<usize> = map.rows.iter().map(room_for_tree).collect();
    map.fit(&room);

    let mut lines = Vec::new();
    let mut targets = Vec::new();
    for row in map.rows {
        let (message, is_listed) = app.map_entry(&row);
        let id = message.id;
        let MapRow { tree, open, .. } = row;
        let sender = short_sender(&message.sender);
        let sender = fit_text_with_padding(&sender, max_content - tree.width(), false);
        let style = if open {
            surface.select_style()
        } else if message.status == MessageStatus::New {
            surface.label_style()
        } else if !is_listed {
            surface.muted_style()
        } else {
            surface.text_style()
        };
        lines.push(Line::from(vec![
            Span::styled(tree, surface.text_style()),
            Span::styled(sender, style),
        ]));
        targets.push((!open).then_some(id));
    }

    let title = surface.title(&format!("Thread {}/{}", map.place, map.count));
    let mut hints = Vec::new();
    if map.place < map.count {
        hints.push(("n", "Next"));
    }
    if map.place > 1 {
        hints.push(("p", "Prev"));
    }
    let content = lines.iter().map(Line::width).max().unwrap_or(0) + 2;
    // What is on the lines above and below, without the corners.
    let max_beside = usize::from(max_width) - 2;
    let more = |count: usize, left: usize| {
        let mut text = match count {
            0 => String::new(),
            _ => format!("+{count} more"),
        };
        if left + 1 + text.width() > max_beside {
            text = format!("+{count}");
        }
        Line::styled(text, surface.muted_style())
    };
    let more_before = more(map.more_before, title.width());
    let more_after = more(map.more_after, surface.key_hints(&hints).width());
    // With some of the frame to see between the two.
    let beside = |left: usize, more: &Line<'_>| match more.width() {
        0 => left,
        more => left + 1 + more,
    };
    let above = beside(title.width(), &more_before);
    let below = beside(surface.key_hints(&hints).width(), &more_after);
    let needed = content.max(above).max(below) as u16 + 2;
    let popup = MapPopup {
        floats: floating_width.is_some(),
        title,
        hints,
        more_before,
        more_after,
        lines,
        targets,
        width: floating_width.unwrap_or(needed.min(max_width)),
        surface,
    };
    (area.width >= popup.taken() + MapPopup::MIN_HEADER_WIDTH).then_some(popup)
}

/// Build the inbox table, handling scrolling and selection.
fn render_message_table(frame: &mut Frame<'_>, app: &mut App, area: Rect, theme: Theme) {
    let total = app.visible_message_count();
    let height = area.height as usize;

    let mut top = app.inbox_scroll_top();
    if height > 0 {
        if top > total.saturating_sub(1) {
            top = total.saturating_sub(1);
        }

        if let Some(selected) = app.inbox_selected() {
            if selected < top {
                top = selected;
            } else if selected >= top + height {
                top = selected + 1 - height;
            }
        }

        if top + height > total {
            top = total.saturating_sub(height);
        }
    } else {
        top = 0;
    }

    app.set_inbox_viewport(top, height);
    for (index, row) in (top..total).zip(area.rows()) {
        app.clicks().add(row, Click::Message(index));
    }

    let now = clock::now_utc();
    let widths = [
        Constraint::Length(4),
        Constraint::Length(14),
        Constraint::Length(21),
        Constraint::Length(5),
        Constraint::Min(10),
    ];
    let column_spacing = 1u16;
    let subject_column_width = area
        .width
        .saturating_sub(4 + 14 + 21 + 5 + column_spacing * (widths.len() as u16 - 1));

    let selected_index = app.inbox_selected();
    let visible_rows = (top..total)
        .take(height)
        .filter_map(|index| {
            let row = app.message_row(index, now)?;
            Some((row, selected_index == Some(index)))
        })
        .map(|(row, highlighted)| {
            let style = theme.row_style(row.status, row.starred);
            let subject_cell = build_subject_cell(&row, subject_column_width, highlighted, theme);
            Row::new(vec![
                Cell::from(row.flags),
                Cell::from(row.date),
                Cell::from(row.sender),
                Cell::from(row.size),
                subject_cell,
            ])
            .style(style)
        })
        .collect::<Vec<_>>();

    let table = Table::new(visible_rows, widths)
        .block(Block::default().borders(Borders::NONE))
        .column_spacing(column_spacing)
        // A focused search prompt or an open menu takes the keys the selection
        // would otherwise move, so the bar steps back while one is up.
        .row_highlight_style(theme.selection_style(
            !(app.search_state().is_some_and(|s| s.2)
                || app.shortcut_menu().is_some()
                || app.action_menu().is_some()
                || app.help_screen().is_some()),
        ))
        .highlight_symbol("");

    let mut state = TableState::default();
    if let Some(selected) = app.inbox_selected()
        && selected >= top
    {
        let relative = selected - top;
        if height == 0 || relative < height {
            state.select(Some(relative));
        }
    }

    frame.render_stateful_widget(table, area, &mut state);
}

#[derive(Clone)]
struct DisplayLabel {
    text: String,
    kind: DisplayLabelKind,
}

impl DisplayLabel {
    fn chip(self, highlighted: bool, theme: Theme) -> Span<'static> {
        Span::styled(
            format!("[{}]", self.text),
            theme.chip_style(self.kind, highlighted),
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DisplayLabelKind {
    Special,
    Normal,
}

struct LabelRender {
    spans: Vec<Span<'static>>,
    width: usize,
}

enum SpecialLabelMapping {
    Display(&'static str),
    Hidden,
}

fn build_subject_cell(
    row: &crate::app::MessageRow,
    subject_width: u16,
    highlighted: bool,
    theme: Theme,
) -> Cell<'static> {
    if subject_width == 0 {
        return Cell::from("");
    }

    let mut remaining = subject_width as usize;
    let base_subject = if row.same_subject {
        String::new()
    } else if row.subject.trim().is_empty() {
        String::from("(no subject)")
    } else {
        row.subject.clone()
    };
    let base_subject = match row.folded {
        0 => base_subject,
        folded => format!("[+{folded}] {base_subject}"),
    };

    let mut spans = Vec::new();
    if !row.tree.is_empty() {
        let tree = fit_tree(&row.tree, remaining / 2);
        remaining -= text_width(&tree);
        spans.push(Span::raw(tree));
    }
    let label_render = format_labels(&row.labels, remaining, highlighted, theme);

    if label_render.width > 0 {
        remaining = remaining.saturating_sub(label_render.width);
        spans.extend(label_render.spans);
    }

    if !base_subject.is_empty() && remaining > 0 {
        if label_render.width > 0 {
            if remaining == 0 {
                return Cell::from(Line::from(spans));
            }
            spans.push(Span::raw(" "));
            remaining = remaining.saturating_sub(1);
        }

        if remaining > 0 {
            let subject_text = fit_text_with_padding(&base_subject, remaining, false);
            if !subject_text.is_empty() {
                spans.push(Span::raw(subject_text));
            }
        }
    }

    Cell::from(Line::from(spans))
}

fn format_labels(
    labels: &[String],
    subject_width: usize,
    highlighted: bool,
    theme: Theme,
) -> LabelRender {
    if subject_width == 0 {
        return LabelRender {
            spans: Vec::new(),
            width: 0,
        };
    }

    let mut display_labels = prepare_display_labels(labels);
    if display_labels.is_empty() {
        return LabelRender {
            spans: Vec::new(),
            width: 0,
        };
    }

    if display_labels.len() > 2 {
        let count = display_labels.len();
        display_labels = vec![DisplayLabel {
            text: format!("{count} labels"),
            kind: DisplayLabelKind::Normal,
        }];
    }

    let mut spans = Vec::new();
    let mut width = 0usize;

    for (index, label) in display_labels.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
            width += 1;
        }
        let chip = label.chip(highlighted, theme);
        width += chip.width();
        spans.push(chip);
    }

    if width > subject_width {
        return LabelRender {
            spans: Vec::new(),
            width: 0,
        };
    }

    LabelRender { spans, width }
}

fn prepare_display_labels(labels: &[String]) -> Vec<DisplayLabel> {
    let mut prepared = Vec::new();

    for raw_label in labels {
        let cleaned = raw_label.trim().trim_matches('"');
        if cleaned.is_empty() {
            continue;
        }

        if let Some(mapping) = map_special_use_label(cleaned) {
            match mapping {
                SpecialLabelMapping::Hidden => continue,
                SpecialLabelMapping::Display(name) => prepared.push(DisplayLabel {
                    text: name.to_string(),
                    kind: DisplayLabelKind::Special,
                }),
            }
        } else {
            prepared.push(DisplayLabel {
                text: cleaned.to_string(),
                kind: DisplayLabelKind::Normal,
            });
        }
    }

    prepared.sort_by(|a, b| {
        let a_key = a.text.to_ascii_lowercase();
        let b_key = b.text.to_ascii_lowercase();
        a_key.cmp(&b_key).then_with(|| a.text.cmp(&b.text))
    });

    prepared
}

fn map_special_use_label(label: &str) -> Option<SpecialLabelMapping> {
    let normalized = label.trim();
    if normalized.is_empty() {
        return None;
    }

    let lower = normalized.to_ascii_lowercase();
    let stripped = lower.trim_start_matches('\\');
    match stripped {
        "starred" | "[gmail]/starred" => Some(SpecialLabelMapping::Hidden),
        "important" | "[gmail]/important" => Some(SpecialLabelMapping::Hidden),
        "inbox" | "[gmail]/inbox" => Some(SpecialLabelMapping::Display("Inbox")),
        "sent" | "sent mail" | "[gmail]/sent mail" | "[gmail]/sent" => {
            Some(SpecialLabelMapping::Display("Sent"))
        }
        "draft" | "drafts" | "[gmail]/drafts" => Some(SpecialLabelMapping::Display("Drafts")),
        "spam" | "[gmail]/spam" => Some(SpecialLabelMapping::Display("Spam")),
        "trash" | "[gmail]/trash" => Some(SpecialLabelMapping::Display("Trash")),
        "all" | "all mail" | "[gmail]/all mail" | "archive" | "[gmail]/archive" => {
            Some(SpecialLabelMapping::Display("Archive"))
        }
        _ => None,
    }
}

fn fit_text_with_padding(text: &str, target_width: usize, pad: bool) -> String {
    if target_width == 0 {
        return String::new();
    }

    let current_width = text_width(text);
    if current_width <= target_width {
        if !pad {
            return text.to_string();
        }
        let mut result = text.to_string();
        result.extend(std::iter::repeat_n(
            ' ',
            target_width.saturating_sub(current_width),
        ));
        return result;
    }

    if target_width == 1 {
        return "…".to_string();
    }

    let mut result = String::new();
    for ch in text.chars().take(target_width.saturating_sub(1)) {
        result.push(ch);
    }
    result.push('…');

    if pad {
        let result_width = text_width(&result);
        if result_width < target_width {
            result.extend(std::iter::repeat_n(' ', target_width - result_width));
        }
    }

    result
}

/// The end of the branch that leads to a message, which is what says where it
/// belongs, if all of it is too wide.
fn fit_tree(tree: &str, width: usize) -> String {
    let excess = text_width(tree).saturating_sub(width);
    if excess == 0 {
        return tree.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let end: String = tree.chars().skip(excess + 1).collect();
    format!("…{end}")
}

fn text_width(value: &str) -> usize {
    value.chars().count()
}

fn render_shortcut_menu(
    frame: &mut Frame<'_>,
    menu: &ShortcutMenu,
    surface: Surface,
    clicks: &Clicks,
) {
    let title = surface.title(menu.title());

    let mut lines = Vec::new();
    // The menu is a column of key hints, so its keys are lit the way the ones
    // along the bottom of a dialog frame are.
    let key_style = surface.hot_style();

    for entry in menu.entries() {
        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(entry.key.to_string(), key_style),
            Span::raw(format!("  {}", entry.description)),
        ]);
        lines.push(line);
    }

    let content_width = lines
        .iter()
        .map(|line| line.width() as u16)
        .max()
        .unwrap_or(0);
    let inner_width = content_width.max(title.width() as u16);
    let inner_height = lines.len() as u16;

    if inner_width == 0 || inner_height == 0 {
        return;
    }

    let width = inner_width + 2;
    let height = inner_height + 2;

    let frame_area = frame.area();
    if frame_area.width < width || frame_area.height < height {
        return;
    }

    let x = frame_area.x;
    let y = frame_area.y + frame_area.height - height - 1;
    let area = Rect::new(x, y, width, height);

    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(title);
    clicks.add(frame_area, Click::Dismiss);
    clicks.add(area, Click::Nothing);
    for (entry, row) in menu.entries().zip(block.inner(area).rows()) {
        clicks.add_key(row, &entry.key.to_string());
    }

    frame.render_widget(Clear, area);
    let paragraph = Paragraph::new(lines)
        .style(surface.style())
        .block(block)
        .wrap(Wrap { trim: false });

    frame.render_widget(paragraph, area);
}

/// Ask `question` in a menu of its answers, in the corner where the other menus
/// that take a single key open.
fn render_question(frame: &mut Frame<'_>, question: &Question, surface: Surface, clicks: &Clicks) {
    const MAX_TEXT_WIDTH: u16 = 60;
    // The frame, and a blank on either side.
    const FRAME_WIDTH: u16 = 4;

    let screen = frame.area();
    let answers = &question.answers;
    let keys: Vec<String> = answers.iter().map(|(key, _)| key.to_string()).collect();
    let key_width = keys.iter().map(|key| key.width()).max().unwrap_or(0);

    let text_width = MAX_TEXT_WIDTH.min(screen.width.saturating_sub(FRAME_WIDTH));
    // The answers and the bar at the bottom stay in sight, whatever is asked.
    let text_rows = usize::from(screen.height).saturating_sub(answers.len() + 3);
    let strong = surface.warning_style().add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line> = wrap_words(&question.text, text_width.into(), text_rows)
        .into_iter()
        .map(|text| Line::styled(text, strong))
        .collect();
    let first_answer = lines.len();
    lines.extend(keys.iter().zip(answers).map(|(key, (_, label))| {
        Line::from(vec![
            Span::styled(format!("{key:<key_width$}"), surface.hot_style()),
            Span::raw(format!("  {label}")),
        ])
    }));

    let content_width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (content_width + FRAME_WIDTH).min(screen.width);
    let height = (lines.len() as u16 + 2).min(screen.height);
    let area = Rect::new(
        screen.x,
        screen.bottom().saturating_sub(height + 1).max(screen.y),
        width,
        height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.warning_style())
        .border_type(surface.border_type())
        .padding(Padding::horizontal(1));
    clicks.add(screen, Click::Nothing);
    let rows = block.inner(area).rows().skip(first_answer);
    for ((key, _), row) in answers.iter().zip(rows) {
        clicks.add(row, Click::Answer(*key));
    }

    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).style(surface.style()).block(block),
        area,
    );
}

/// Most folders the picker shows at once; past this the list scrolls.
const FOLDER_PICKER_ROWS: usize = 12;

/// Draw the folder picker in the middle of the screen, returning where the
/// cursor goes in its query field.
fn render_action_menu(frame: &mut Frame<'_>, menu: &ActionMenu, surface: Surface, clicks: &Clicks) {
    const HINTS: [(&str, &str); 2] = [("Enter", "Do it"), ("Esc", "Close")];
    let items = menu.items();
    let keys: Vec<String> = items.iter().map(ActionItem::key_name).collect();
    let key_width = keys.iter().map(|key| key.width()).max().unwrap_or(0);
    let label_width = items.iter().map(|item| item.label.width()).max();
    let label_width = label_width.unwrap_or(0);
    // A blank on either side, and two between the columns.
    let content_width = key_width + label_width + 4;

    let screen = frame.area();
    let width = (content_width as u16 + 2).min(screen.width);
    // The bars at the top and bottom stay in sight.
    let height = (items.len() as u16 + 2).min(screen.height.saturating_sub(2));
    if width < 10 || height < 3 {
        return;
    }
    let area = Rect::new(screen.x, screen.bottom() - height - 1, width, height);
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title("Message"))
        .title_bottom(surface.key_hints(&HINTS));
    let rows = usize::from(block.inner(area).height);
    let top = (menu.selected() + 1).saturating_sub(rows);
    clicks.add(screen, Click::Dismiss);
    clicks.add(area, Click::Nothing);
    clicks.add_hints(area, &HINTS);
    for (index, row) in (top..items.len()).zip(block.inner(area).rows()) {
        clicks.add(row, Click::Action(index));
    }

    let lines: Vec<Line> = items
        .iter()
        .zip(&keys)
        .enumerate()
        .skip(top)
        .map(|(index, (item, key))| {
            let key = Span::raw(format!(" {key:<key_width$}  "));
            let label = Span::raw(format!("{:<label_width$} ", item.label));
            if index == menu.selected() {
                Line::from(vec![key, label]).style(surface.select_style())
            } else {
                Line::from(vec![key.style(surface.hot_style()), label])
            }
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).style(surface.style()).block(block),
        area,
    );
}

fn render_folder_picker(
    frame: &mut Frame<'_>,
    picker: &FolderPicker,
    labels: &[String],
    surface: Surface,
    clicks: &Clicks,
) -> Option<(u16, u16)> {
    let frame_area = frame.area();
    // Sized by the whole list, not by what matches, so the box holds still
    // while the user types.
    let is_for_labels = matches!(picker.purpose(), FolderPurpose::Label(_));
    // With room for the one that can be created.
    let rows = picker.folder_count() + usize::from(is_for_labels);
    let list_rows = rows.clamp(1, FOLDER_PICKER_ROWS) as u16;
    let width = frame_area.width.min(60);
    let height = (1 /* top border */ + 1 /* query */ + 1 /* spacer */ + list_rows
        + 1/* bottom border */)
        .min(frame_area.height);
    if width < 20 || height < 5 {
        return None;
    }

    let x = frame_area.x + frame_area.width.saturating_sub(width) / 2;
    let y = frame_area.y + frame_area.height.saturating_sub(height) / 2;
    let area = Rect::new(x, y, width, height);

    let (title, hints): (_, &[_]) = match picker.purpose() {
        FolderPurpose::Open => (
            "Go to folder",
            &[("Up/Down", "Pick"), ("Enter", "Open"), ("Esc", "Cancel")],
        ),
        FolderPurpose::Move => (
            "Move to folder",
            &[("Up/Down", "Pick"), ("Enter", "Move"), ("Esc", "Cancel")],
        ),
        FolderPurpose::Label(_) => (
            "Labels",
            &[
                ("Tab", "Add/Remove"),
                ("Enter", "Add/Remove and close"),
                ("Esc", "Close"),
            ],
        ),
    };
    clicks.add(frame_area, Click::Dismiss);
    clicks.add(area, Click::Nothing);
    clicks.add_hints(area, hints);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .style(surface.style())
        .title_top(surface.title(title))
        .title_bottom(surface.key_hints(hints))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);

    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let label = if is_for_labels { "Label: " } else { "Folder: " };
    let label_width = label.width() as u16;
    let (query, cursor) = picker.query();
    let (visible, cursor_col) =
        text_field_view(query, cursor, layout[0].width.saturating_sub(label_width));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(label, surface.label_style()),
            Span::styled(
                visible.to_string(),
                surface.field_style().add_modifier(Modifier::BOLD),
            ),
        ]))
        .style(surface.style()),
        layout[0],
    );

    let list_area = layout[2];
    let mut lines = Vec::new();
    let state = picker.state();
    let failed = matches!(state, FolderListState::Failed(_));
    match state {
        FolderListState::Loading(elapsed) => lines.push(Line::from(Span::styled(
            progress_text("Loading folders...", elapsed),
            surface.warning_style(),
        ))),
        FolderListState::Failed(error) => lines.push(Line::from(Span::styled(
            format!("Could not list the folders: {error}"),
            surface.warning_style(),
        ))),
        FolderListState::Ready => {
            let matches: Vec<(&str, bool)> = picker.matches().collect();
            let new_label = picker.new_label();
            let row_count = matches.len() + usize::from(new_label.is_some());
            if row_count == 0 {
                let text = if is_for_labels && query.is_empty() {
                    "(no labels yet, type a name to create one)"
                } else if is_for_labels {
                    "(no label matches)"
                } else {
                    "(no folder matches)"
                };
                lines.push(Line::from(Span::styled(text, surface.muted_style())));
            }
            let visible_rows = list_area.height.max(1) as usize;
            let selected = picker.selected();
            let start = selected.saturating_sub(visible_rows - 1);
            for (index, row) in (start..row_count).zip(list_area.rows()) {
                clicks.add(row, Click::Folder(index));
            }
            let existing = matches.iter().map(|(name, current)| {
                let checkbox = match labels.iter().any(|label| label == name) {
                    _ if !is_for_labels => "",
                    true => "[x] ",
                    false => "[ ] ",
                };
                (format!("{checkbox}{name}"), *current)
            });
            let new = new_label.map(|name| (format!("Create \"{name}\""), false));
            let rows = existing.chain(new).enumerate();
            for (index, (text, current)) in rows.skip(start).take(visible_rows) {
                let is_selected = index == selected;
                let marker = if is_selected { "▶ " } else { "  " };
                let mut spans = vec![Span::raw(format!("{marker}{text}"))];
                if current {
                    // Muted on the plain rows; on the bar it takes the bar's
                    // colours, against which the muted ones would not read.
                    let style = if is_selected {
                        Style::default()
                    } else {
                        surface.muted_style()
                    };
                    spans.push(Span::styled(" (current)", style));
                }
                let mut line = Line::from(spans);
                if is_selected {
                    // Out to the edge, so the highlight reads as a bar.
                    let fill = (list_area.width as usize).saturating_sub(line.width());
                    line.push_span(Span::raw(" ".repeat(fill)));
                    line = line.style(surface.select_style());
                }
                lines.push(line);
            }
        }
    }
    // A long folder name is cut off rather than pushing the ones after it
    // down; only an error, which has to be read in full, wraps.
    let mut list = Paragraph::new(lines).style(surface.style());
    if failed {
        list = list.wrap(Wrap { trim: true });
    }
    frame.render_widget(list, list_area);

    let max_x = layout[0].x + layout[0].width.saturating_sub(1);
    let cursor_x = (layout[0].x + label_width + cursor_col).min(max_x);
    Some((cursor_x, layout[0].y))
}

/// List the links of a message, with the full address of the selected one below.
fn render_link_picker(
    frame: &mut Frame<'_>,
    picker: &LinkPicker,
    surface: Surface,
    clicks: &Clicks,
) {
    const HINTS: [(&str, &str); 4] = [
        ("Up/Down", "Pick"),
        ("Enter", "Open"),
        ("c", "Copy"),
        ("Esc", "Close"),
    ];
    // The frame, and a line between the list and the address.
    const AROUND: u16 = 3;
    let screen = frame.area();
    let width = screen.width.saturating_sub(4).min(80);
    let max_height = screen.height.saturating_sub(2);
    if width < 20 || max_height < AROUND + 2 {
        return;
    }
    let text_width = usize::from(width) - 4;

    // Sized by the longest address, so that the box holds still while another
    // one is picked.
    let links = picker.links();
    let url_rows = links
        .iter()
        .map(|link| link.url.as_str().len().div_ceil(text_width))
        .max()
        .unwrap_or(1);
    let rows = max_height - AROUND;
    let url_rows = url_rows.min(usize::from(rows / 2).max(1)) as u16;
    let list_rows = links.len().min(usize::from(rows - url_rows)) as u16;
    let height = list_rows + url_rows + AROUND;
    let area = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .style(surface.style())
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .title_top(surface.title("Links"))
        .title_bottom(surface.key_hints(&HINTS))
        .padding(Padding::horizontal(1));
    let [list_area, _, url_area] = Layout::vertical([
        Constraint::Length(list_rows),
        Constraint::Length(1),
        Constraint::Length(url_rows),
    ])
    .areas(block.inner(area));
    clicks.add(screen, Click::Dismiss);
    clicks.add(area, Click::Nothing);
    clicks.add_hints(area, &HINTS);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let top = (picker.selected() + 1).saturating_sub(list_rows.into());
    for ((index, link), row) in links.iter().enumerate().skip(top).zip(list_area.rows()) {
        clicks.add(row, Click::Link(index));
        let is_selected = index == picker.selected();
        let marker = if is_selected { "▶ " } else { "  " };
        let text = match link.text.as_str() {
            "" => link.url.as_str(),
            text => text,
        };
        let text = fit_text_with_padding(text, text_width - 2, true);
        let style = match is_selected {
            true => surface.select_style(),
            false => surface.text_style(),
        };
        frame.render_widget(Line::styled(format!("{marker}{text}"), style), row);
    }
    frame.render_widget(
        Paragraph::new(link_target_lines(
            picker.selected_link(),
            text_width,
            url_rows.into(),
            surface,
        )),
        url_area,
    );
}

/// The address of a link, with the part that says whose it is standing out.
///
/// It is cut off if it takes more than `max_rows`, but never at the start.
fn link_target_lines(
    link: &Link,
    width: usize,
    max_rows: usize,
    surface: Surface,
) -> Vec<Line<'static>> {
    // A URL is ASCII all the way through, once it was parsed.
    let url = link.url.as_str();
    let host = link.url.host_str().map_or(0..0, |host| {
        let start = link.url[..url::Position::BeforeHost].len();
        start..start + host.len()
    });
    let mut chars: Vec<(char, bool)> = url
        .char_indices()
        .map(|(at, ch)| (ch, host.contains(&at)))
        .collect();
    if chars.len() > width * max_rows {
        chars.truncate(width * max_rows - 1);
        chars.push(('…', false));
    }
    chars
        .chunks(width)
        .map(|row| {
            let runs = row.chunk_by(|(_, one), (_, other)| one == other);
            let spans = runs.map(|run| {
                let text: String = run.iter().map(|(ch, _)| ch).collect();
                match run[0].1 {
                    true => Span::styled(text, surface.hot_style()),
                    false => Span::styled(text, surface.text_style()),
                }
            });
            Line::from(spans.collect::<Vec<_>>())
        })
        .collect()
}

fn render_save_attachment_dialog(
    frame: &mut Frame<'_>,
    dialog: &SaveAttachmentDialog,
    attachments: &[MessageAttachment],
    surface: Surface,
    clicks: &Clicks,
) -> Option<(u16, u16)> {
    const HINTS: [(&str, &str); 5] = [
        ("Tab", "Switch focus"),
        ("Up/Down", "Pick"),
        ("Enter", "Save"),
        ("o", "Open"),
        ("Esc", "Close"),
    ];
    let frame_area = frame.area();
    let width = frame_area.width.min(80).max(30.min(frame_area.width));
    let list_rows = attachments.len().min(10) as u16;
    let height = (1 /* top border */ + 1 /* folder label */ + 1 /* folder value */ + 1 /* spacer */
        + 1 /* list header */
        + list_rows.max(1)
        + 1 /* status */
        + 1/* bottom border */)
        .min(frame_area.height);

    if width < 20 || height < 6 {
        return None;
    }

    let x = frame_area.x + frame_area.width.saturating_sub(width) / 2;
    let y = frame_area.y + frame_area.height.saturating_sub(height) / 2;
    let area = Rect::new(x, y, width, height);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(surface.border_style())
        .border_type(surface.border_type())
        .style(surface.style())
        .title_top(surface.title("Save attachment"))
        .title_bottom(surface.key_hints(&HINTS));
    let inner = block.inner(area);
    clicks.add(frame_area, Click::Nothing);
    clicks.add_hints(area, &HINTS);

    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }

    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let label_style = surface.label_style();

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled("Folder:", label_style))).style(surface.style()),
        layout[0],
    );

    clicks.add(layout[1], Click::SaveFolder);

    let folder_focused = matches!(dialog.focus(), SaveAttachmentFocus::Folder);
    let (folder_value, folder_cursor) = dialog.folder_data();
    // The leading space in front of the value.
    let folder_indent = 1u16;
    let (folder_visible, folder_cursor_col) = text_field_view(
        folder_value,
        if folder_focused { folder_cursor } else { 0 },
        layout[1].width.saturating_sub(folder_indent),
    );
    let folder_style = if folder_focused {
        surface
            .field_style()
            .patch(surface.warning_style())
            .add_modifier(Modifier::BOLD)
    } else {
        surface.text_style()
    };
    let folder_text = if folder_value.is_empty() {
        Span::styled("<empty>", surface.muted_style())
    } else {
        Span::styled(folder_visible.to_string(), folder_style)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![Span::raw(" "), folder_text])).style(surface.style()),
        layout[1],
    );

    let list_focused = matches!(dialog.focus(), SaveAttachmentFocus::List);
    let list_header = format!("Attachments ({}):", attachments.len());
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(list_header, label_style))).style(surface.style()),
        layout[3],
    );

    let list_area = layout[4];
    if list_area.height > 0 {
        let visible = list_area.height as usize;
        let total = attachments.len();
        let selected = dialog.selected().min(total.saturating_sub(1));
        let start = if total > visible {
            selected.saturating_sub(visible - 1)
        } else {
            0
        };

        let row_constraints: Vec<_> =
            std::iter::repeat_n(Constraint::Length(1), visible.min(total.max(1))).collect();
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints(row_constraints)
            .split(list_area);

        if total == 0 {
            if let Some(area) = rows.first() {
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled("(none)", surface.muted_style())))
                        .style(surface.style()),
                    *area,
                );
            }
        } else {
            for (row_idx, attachment_idx) in (start..total.min(start + visible)).enumerate() {
                let Some(area) = rows.get(row_idx) else {
                    break;
                };
                clicks.add(*area, Click::SaveAttachment(attachment_idx));
                let attachment = &attachments[attachment_idx];
                let is_selected = attachment_idx == selected;
                let row_style = if list_focused && is_selected {
                    surface.select_style()
                } else if is_selected {
                    surface.marked_style()
                } else {
                    Style::default()
                };
                let marker = if is_selected { "▶ " } else { "  " };
                let name = attachment
                    .filename
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .unwrap_or("(unnamed attachment)");
                let text = format!(
                    "{marker}{name}  ({mime}, {size}{inline})",
                    mime = attachment.mime_type,
                    size = format_size(attachment.size).trim(),
                    // Saying so explains why the message carries no `@`.
                    inline = if attachment.inline { ", inline" } else { "" }
                );
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(text, row_style)))
                        .style(surface.style()),
                    *area,
                );
            }
        }
    }

    let status_line = if let Some((purpose, filename, elapsed)) = dialog.active_operation() {
        let doing = match purpose {
            AttachmentUse::Save => "Saving",
            AttachmentUse::Open => "Opening",
        };
        Line::from(vec![
            Span::styled(
                spinner_frame(elapsed).to_string(),
                surface.warning_style().add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!("{doing} '{filename}' ({:.1}s)...", elapsed.as_secs_f32()),
                surface.warning_style(),
            ),
        ])
    } else {
        // The keys are in the frame, so this row stays clear until there is
        // something to report about a save.
        let status_text = dialog.status().unwrap_or_default().to_string();
        Line::from(Span::styled(status_text, surface.muted_style()))
    };
    frame.render_widget(
        Paragraph::new(status_line).style(surface.style()),
        layout[5],
    );

    if folder_focused && !dialog.is_busy() {
        let max_x = layout[1].x + layout[1].width.saturating_sub(1);
        let cursor_x = (layout[1].x + folder_indent + folder_cursor_col).min(max_x);
        Some((cursor_x, layout[1].y))
    } else {
        None
    }
}

/// Whether the headers stay in place while the text scrolls.
fn has_fixed_headers(view: &MessageViewState, header_rows: usize, area: Rect) -> bool {
    !view.all_headers && header_rows <= usize::from(area.height / 2)
}

/// Render the message body pane, including metadata and FTML/HTML content.
///
/// The usual headers stay in place while the text below them scrolls.  All of
/// them can be longer than the screen, so those scroll along, and so do the
/// usual ones where they would take up more than half of it.
fn render_message_body(
    frame: &mut Frame<'_>,
    view: &mut MessageViewState,
    area: Rect,
    text_width: u16,
    map: Option<MapPopup>,
    clicks: &Clicks,
    theme: Theme,
) -> MessagePlace {
    let width = area.width;
    let max_fixed_rows = usize::from(area.height / 2);
    let (mut headers, mut header_rows) = message_headers(view, width, theme);
    let layout = MessageLayout {
        width: text_width,
        fixed_headers: has_fixed_headers(view, header_rows, area),
    };
    if !layout.fixed_headers {
        // They are part of the text.
        (headers, header_rows) = message_headers(view, text_width, theme);
    }

    // The map never covers anything.  Unless it floats, it is next to the
    // headers, which make room for it, and where they scroll away there is no
    // place for it.
    let mut header_width = width;
    let map = map.filter(|map| {
        if map.floats {
            return true;
        }
        let (narrow, rows) = message_headers(view, width - map.taken(), theme);
        if !layout.fixed_headers || rows > max_fixed_rows {
            return false;
        }
        (headers, header_rows) = (narrow, rows);
        header_width = width - map.taken();
        true
    });

    // Another layout puts another part of the text at the same scroll position.
    if let Some((position, before)) = view.position_before_resize(layout) {
        let position = position.unwrap_or_else(|| {
            let lines = message_text(view, before, theme).lines;
            reading::position_at(&lines, before.width, view.scroll)
        });
        let lines = message_text(view, layout, theme).lines;
        view.restore_position(position, reading::row_of(&lines, layout.width, position));
    }

    let fixed_rows = if layout.fixed_headers {
        header_rows as u16
    } else {
        0
    };
    let [header_area, text_area] =
        Layout::vertical([Constraint::Length(fixed_rows), Constraint::Min(0)]).areas(area);
    let MessageText {
        mut lines,
        links,
        mut parts,
    } = message_text(view, layout, theme);
    if parts.len() > 1 {
        for (start, _) in &mut parts {
            *start = reading::rows_of(&lines[..*start], layout.width);
        }
    }

    // How far there is to scroll, and where the links are, only shows once the
    // text is wrapped.
    let (rows, link_rows) = link_rows(&lines, &links.parts, layout.width);
    view.set_extent(rows, layout, text_area.height);
    view.set_shown_links(links.targets, link_rows);
    for part in links.parts {
        let is_selected = view.is_link_selected(part.link);
        reading::restyle(&mut lines[part.line], part.chars, |style| {
            link_style(style, is_selected)
        });
    }
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    let place = MessagePlace {
        part: part_at(&parts, usize::from(view.scroll)),
        has_map: map.is_some(),
    };

    // What is behind the headers comes first, as it goes from edge to edge,
    // past the end of every line.
    let scrolled = if layout.fixed_headers { 0 } else { view.scroll };
    let rows = area
        .rows()
        .take(header_rows.saturating_sub(usize::from(scrolled)));
    let last = header_rows.saturating_sub(usize::from(scrolled) + 1);
    for (index, row) in rows.enumerate() {
        let style = theme.header_style(index == last);
        frame.buffer_mut().set_style(row, style);
    }

    let beside_map = Rect {
        width: header_width,
        ..header_area
    };
    frame.render_widget(headers, beside_map);
    let beside_floating_map = Rect {
        width: layout.width,
        ..text_area
    };
    frame.render_widget(text.scroll((view.scroll, 0)), beside_floating_map);
    if let Some(map) = map {
        let area = if map.floats {
            // It stays below headers that scroll along, too.
            let shown = header_rows.saturating_sub(usize::from(scrolled));
            let left = usize::from(area.height).saturating_sub(shown);
            let height = (left - MapPopup::top_margin(left)) as u16;
            Rect {
                y: area.bottom() - height,
                width: area.width - MapPopup::MARGIN,
                height,
                ..area
            }
        } else {
            header_area
        };
        map.render(frame, area, clicks);
    }
    place
}

/// The part that is in `row`, of `parts` with the row each one starts in.
fn part_at(parts: &[(usize, Option<usize>)], row: usize) -> Option<usize> {
    let above = parts.iter().rev().find(|(start, _)| *start <= row);
    above.or(parts.first()).and_then(|(_, part)| *part)
}

/// The rows of the mark for an answer, all of the same width.
fn answer_mark(answer: Answer) -> [&'static str; 4] {
    match answer {
        Answer::Accepted => ["       ▄██", "▄▄   ▄██▀ ", "▀██▄██▀   ", "  ▀█▀     "],
        Answer::Declined => ["██▄  ▄██", " ▀████▀ ", " ▄████▄ ", "██▀  ▀██"],
        Answer::Tentative => ["▄█▀▀█▄", "   ▄█▀", "  ██  ", "  ▄▄  "],
    }
}

/// The event a message is about in a box `width` columns wide, next to a mark
/// for the answer to it.
fn invitation_lines(
    invitation: &Invitation,
    with_description: bool,
    width: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    /// The frame and a space inside of it, on both sides.
    const FRAME_WIDTH: usize = 4;
    const MARK_GAP: usize = 3;
    /// With less room than this for the text, the mark goes above it.
    const MIN_TEXT_WIDTH: usize = 40;

    let surface = theme.card();
    let inner = usize::from(width).saturating_sub(FRAME_WIDTH).max(1);
    let mark = invitation.answer.map(answer_mark);
    let mark_style = invitation
        .answer
        .map(|answer| surface.answer_style(answer))
        .unwrap_or_default();
    let indent = mark.map_or(0, |mark| mark[0].width() + MARK_GAP);
    let beside = inner >= indent + MIN_TEXT_WIDTH;

    let mut rows: Vec<Line<'static>> = Vec::new();
    match mark {
        Some(mark) if beside => {
            let mut text =
                invitation_text(invitation, with_description, inner - indent, surface).into_iter();
            let mut mark = mark.into_iter();
            loop {
                let (mark, text) = (mark.next(), text.next());
                if mark.is_none() && text.is_none() {
                    break;
                }
                let mark = format!("{:<indent$}", mark.unwrap_or_default());
                let mut spans = vec![Span::styled(mark, mark_style)];
                spans.extend(text.unwrap_or_default().spans);
                rows.push(Line::from(spans));
            }
        }
        _ => {
            if let Some(mark) = mark.filter(|mark| mark[0].width() <= inner) {
                rows.extend(mark.map(|row| Line::from(Span::styled(row, mark_style))));
                rows.push(Line::raw(""));
            }
            rows.extend(invitation_text(
                invitation,
                with_description,
                inner,
                surface,
            ));
        }
    }

    let border = surface.border_type().to_border_set();
    let border_style = surface.border_style();
    let rule = |length: usize| border.horizontal_top.repeat(length);
    let mut title = surface.title(invitation.kind.label());
    if title.width() > inner {
        title = Line::raw("");
    }
    let rest = rule(inner + 1 - title.width());
    let mut top = vec![Span::styled(
        format!("{}{}", border.top_left, rule(1)),
        border_style,
    )];
    let title_style = title.style;
    top.extend(
        title
            .spans
            .into_iter()
            .map(|span| span.patch_style(title_style)),
    );
    top.push(Span::styled(
        format!("{rest}{}", border.top_right),
        border_style,
    ));

    let mut lines = vec![Line::from(top)];
    for row in rows {
        let padding = " ".repeat(inner.saturating_sub(row.width()));
        let mut spans = vec![Span::styled(
            format!("{} ", border.vertical_left),
            border_style,
        )];
        spans.extend(row.spans);
        spans.push(Span::styled(
            format!("{padding} {}", border.vertical_right),
            border_style,
        ));
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(Span::styled(
        format!(
            "{}{}{}",
            border.bottom_left,
            rule(inner + 2),
            border.bottom_right
        ),
        border_style,
    )));
    lines
        .into_iter()
        .map(|line| line.style(surface.style()))
        .collect()
}

/// What there is to say about an event, in lines of at most `width` columns,
/// with its description if there is no other text to read.
fn invitation_text(
    invitation: &Invitation,
    with_description: bool,
    width: usize,
    surface: theme::Surface,
) -> Vec<Line<'static>> {
    /// As much room as a long list of participants gets.
    const MAX_FIELD_LINES: usize = 6;
    const LABEL_WIDTH: usize = 14;

    let title = match invitation.title.as_str() {
        "" => "(no title)",
        title => title,
    };
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines: Vec<_> = wrap_words(title, width, MAX_FIELD_LINES)
        .into_iter()
        .map(|line| Line::from(Span::styled(line, bold)))
        .collect();

    let participants = invitation.participants.join(", ");
    for (label, value) in [
        ("When:", invitation.when.as_str()),
        (
            "Repeats:",
            invitation.repeats.as_deref().unwrap_or_default(),
        ),
        ("Where:", &invitation.place),
        (
            "Organizer:",
            invitation.organizer.as_deref().unwrap_or_default(),
        ),
        ("Participants:", &participants),
    ] {
        if value.is_empty() {
            continue;
        }
        if width < 2 * LABEL_WIDTH {
            // Too narrow for two columns.
            lines.extend(
                wrap_words(label, width, 1)
                    .into_iter()
                    .map(|label| Line::from(Span::styled(label, surface.label_style()))),
            );
            lines.extend(
                wrap_words(value, width, MAX_FIELD_LINES)
                    .into_iter()
                    .map(Line::raw),
            );
            continue;
        }
        let wrapped = wrap_words(value, width - LABEL_WIDTH, MAX_FIELD_LINES);
        for (index, text) in wrapped.into_iter().enumerate() {
            let label = if index == 0 { label } else { "" };
            lines.push(Line::from(vec![
                Span::styled(format!("{label:<LABEL_WIDTH$}"), surface.label_style()),
                Span::raw(text),
            ]));
        }
    }
    if invitation.others > 0 {
        let others = format!("And {} more event(s) in this message.", invitation.others);
        lines.extend(
            wrap_words(&others, width, usize::MAX)
                .into_iter()
                .map(Line::raw),
        );
    }

    if with_description && !invitation.description.is_empty() {
        lines.push(Line::raw(""));
        for line in invitation.description.lines() {
            lines.extend(
                wrap_words(line, width, usize::MAX)
                    .into_iter()
                    .map(Line::raw),
            );
        }
    }
    lines
}

/// The width that the parts of a message are laid out for in an area of
/// `area_width`.
fn message_content_width(area_width: u16) -> u16 {
    area_width.min(FULL_TEXT_WIDTH).saturating_sub(2)
}

/// The headers wrapped to `width`, and how many rows that takes.
fn message_headers(
    view: &MessageViewState,
    width: u16,
    theme: Theme,
) -> (Paragraph<'static>, usize) {
    let lines = message_header_lines(view, width, theme);
    let headers = Paragraph::new(lines).wrap(Wrap { trim: false });
    let rows = headers.line_count(width);
    (headers, rows)
}

/// The headers of the open message and the verdict on its signature, before
/// they are wrapped to `area_width`.
fn message_header_lines(
    view: &MessageViewState,
    area_width: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    let mut lines = message_metadata_lines(view, message_content_width(area_width), theme);
    if let Some(security) = &view.content.security {
        lines.push(security_line(security, theme));
    }
    lines
}

/// The style of a link whose text has `style` otherwise.
fn link_style(style: Style, is_selected: bool) -> Style {
    if !is_selected {
        style.underlined()
    } else if style.add_modifier.contains(Modifier::REVERSED) {
        // It has to differ from the highlighted text around it.
        style.not_underlined().not_reversed()
    } else {
        style.not_underlined().reversed()
    }
}

/// How many rows `lines` have in total when wrapped to `width`, and which of them
/// each of the `links` is in, by its number.
fn link_rows(
    lines: &[Line<'_>],
    links: &[LinkPart],
    width: u16,
) -> (usize, BTreeMap<usize, Range<usize>>) {
    let mut link_rows: BTreeMap<usize, Range<usize>> = BTreeMap::new();
    let mut links = links.iter().peekable();
    let mut above = 0;
    for (index, line) in lines.iter().enumerate() {
        let count = reading::row_count(line, width);
        while let Some(part) = links.next_if(|part| part.line == index) {
            let rows = reading::rows_of_chars(line, width, count, part.chars.clone());
            let rows = above + rows.start..above + rows.end;
            link_rows
                .entry(part.link)
                .and_modify(|all| all.end = rows.end)
                .or_insert(rows);
        }
        above += count;
    }
    (above, link_rows)
}

/// Everything of the open message that scrolls, before it is wrapped.
struct MessageText {
    lines: Vec<Line<'static>>,
    links: ShownLinks,
    /// The line each part of the message starts in, and which one that is.
    /// `None` is an invitation that is attached rather than a part of the text.
    parts: Vec<(usize, Option<usize>)>,
}

fn message_text(view: &MessageViewState, layout: MessageLayout, theme: Theme) -> MessageText {
    let mut links = ShownLinks::default();
    let content_width = message_content_width(layout.width);
    let mut lines = if layout.fixed_headers {
        Vec::new()
    } else {
        message_header_lines(view, layout.width, theme)
    };

    lines.push(Line::raw(""));
    let mut parts = Vec::new();

    // An invitation is shown in place of its source, except in the raw view.
    let invitation = view.shown_invitation();
    let sections: Vec<_> = view
        .body
        .iter()
        .filter(|section| invitation.is_none() || !section.is_calendar)
        .collect();
    if let Some(invitation) = invitation {
        parts.push((lines.len(), view.content.calendar_part()));
        lines.extend(invitation_lines(
            invitation,
            sections.is_empty(),
            content_width,
            theme,
        ));
        if !sections.is_empty() {
            lines.push(Line::raw(""));
        }
    } else if sections.is_empty() {
        lines.push(Line::raw(if view.unformatted {
            "No raw content available."
        } else {
            "No viewable content for this message."
        }));
    }
    for (index, section) in sections.into_iter().enumerate() {
        if index > 0 {
            lines.push(Line::raw(""));
        }
        parts.push((lines.len(), Some(section.part)));
        let (rendered, found) = section_text(section, view.unformatted, content_width, theme);
        links.append(found, lines.len());
        lines.extend(rendered);
    }

    lines.push(Line::raw(""));
    lines.extend(details_lines(&view.content, theme));
    MessageText {
        lines,
        links,
        parts,
    }
}

/// The lines of a part of the message, and where the links are in them.
fn section_text(
    section: &BodySection,
    unformatted: bool,
    width: u16,
    theme: Theme,
) -> (Vec<Line<'static>>, ShownLinks) {
    if let Some(document) = section.document.as_ref().filter(|_| !unformatted) {
        let (mut lines, links) = viewer::render_with_links(document, width, theme);
        signatures::dim_marked(&mut lines, theme.signature_style());
        return (lines, links);
    }
    let lines = if unformatted {
        let lines = section.source.lines();
        lines.map(|line| Line::raw(line.to_string())).collect()
    } else {
        plaintext::render(&section.source, theme, theme.signature_style())
    };
    // Addresses in the source of a page may be written with entities.
    let links = match section.document {
        None if !section.is_calendar => ShownLinks::in_lines(&lines),
        _ => ShownLinks::default(),
    };
    (lines, links)
}

/// What a message consists of, to be listed below its text.
fn details_lines(content: &MessageContent, theme: Theme) -> Vec<Line<'static>> {
    let style = theme.details_style();
    let title_style = theme.details_title_style();
    let mut lines = vec![
        Line::styled("---", style),
        Line::styled("Message parts:", title_style),
    ];
    for part in &content.parts {
        lines.push(Line::styled(
            format!("- {}: {} bytes", part.content_type, part.content.len()),
            style,
        ));
    }

    if !content.attachments.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled("Attachments:", title_style));
        for attachment in &content.attachments {
            let name = attachment
                .filename
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or("(unnamed attachment)");
            let mime = &attachment.mime_type;
            let size = format_size(attachment.size);
            let size = size.trim();
            let inline = if attachment.inline { ", inline" } else { "" };
            lines.push(Line::styled(
                format!("- {name} ({mime}, {size}{inline})"),
                style,
            ));
        }
    }
    lines
}

/// The verdict on a signed or encrypted message, under its headers.
///
/// A mark leads the line so that it reads without colour too: a tick when all
/// is well, a question mark when the signature is good but proves less than it
/// seems -- an unknown key, or a key that is not the sender's -- and a cross
/// when something is wrong.
fn security_line(security: &SecurityInfo, theme: Theme) -> Line<'static> {
    let surface = theme.header();
    let (mark, style) = match security.level() {
        SecurityLevel::Good => ("✔", Style::default().add_modifier(Modifier::BOLD)),
        SecurityLevel::Uncertain => ("?", surface.warning_style().add_modifier(Modifier::BOLD)),
        SecurityLevel::Bad => ("✘", theme.header_alert_style()),
    };
    Line::from(vec![
        Span::styled("OpenPGP: ", theme.header_name_style()),
        Span::styled(format!("{mark} {}", security.summary()), style),
    ])
}

fn message_metadata_lines(view: &MessageViewState, width: u16, theme: Theme) -> Vec<Line<'static>> {
    let name_style = theme.header_name_style();
    if view.all_headers {
        return headers::all_lines(&view.content.headers, width, name_style);
    }

    let message = &view.message;
    let date = {
        let sent = clock::to_local(message.sent);
        let year = sent.year();
        let month = sent.month() as u8;
        let day = sent.day();
        let hour = sent.hour();
        let minute = sent.minute();
        let second = sent.second();
        let total_minutes = sent.offset().whole_minutes() as i32;
        let sign = if total_minutes < 0 { '-' } else { '+' };
        let abs_minutes = total_minutes.abs();
        let offset_hours = abs_minutes / 60;
        let offset_minutes = abs_minutes % 60;
        format!(
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} {sign}{offset_hours:02}{offset_minutes:02}"
        )
    };

    // As wide as the longest one, with a space after it.
    let name = |name: &str| Span::styled(format!("{name:<9}"), name_style);
    let field = |label: &str, value: String| {
        let line = Line::from(vec![name(label), Span::raw(value)]);
        headers::fit(line, usize::from(width))
    };
    let people = |label: &str, people: &[String]| {
        let people = people.iter().map(|person| headers::person(person));
        headers::list_line(name(label), people, ", ", width)
    };

    let mut lines = vec![field("Date:", date)];
    lines.extend(people("From:", std::slice::from_ref(&message.sender)));

    // The list has the recipients as well, if only by name.
    let content = &view.content;
    let unaddressed = content.to.is_empty() && content.cc.is_empty();
    let to = if unaddressed {
        &message.recipients
    } else {
        &content.to
    };
    lines.extend(people("To:", to));
    lines.extend(people("Cc:", &content.cc));

    lines.push(field("Subject:", message.subject.clone()));
    if !content.mailer.is_empty() {
        lines.push(field("Mailer:", content.mailer.clone()));
    }

    let labels = prepare_display_labels(&message.labels)
        .into_iter()
        .map(|label| vec![label.chip(false, theme)]);
    lines.push(
        headers::list_line(name("Labels:"), labels, " ", width)
            .unwrap_or_else(|| field("Labels:", "(none)".to_string())),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::{
        Clicks, LoadPhase, LoadingState, MailboxKind, Surface, Theme, ThemeKind, text_field_view,
        theme, wrap_words,
    };

    #[test]
    fn the_selected_link_always_stands_out() {
        use ratatui::style::{Modifier, Style};
        for text in [Style::new(), Style::new().reversed()] {
            // The way they are in formatted text.
            let text = text.underlined();
            let selected = super::link_style(text, true);
            assert!(!selected.add_modifier.contains(Modifier::UNDERLINED));
            assert_ne!(
                selected.add_modifier.contains(Modifier::REVERSED),
                text.add_modifier.contains(Modifier::REVERSED)
            );
            assert_eq!(super::link_style(text, false), text);
        }
        // Plain text.
        let link = super::link_style(Style::new(), false);
        assert_eq!(link.add_modifier, Modifier::UNDERLINED);
    }

    #[test]
    fn a_long_status_wraps_at_spaces_and_keeps_its_end() {
        let error = "Failed to send: building outgoing message: encrypting the message: \
                     no usable OpenPGP key for rob@example.com";
        let lines = wrap_words(error, 40, 4);
        assert!(
            lines.iter().all(|line| line.chars().count() <= 40),
            "{lines:?}"
        );
        assert_eq!(lines.join(" "), error);
        assert!(
            lines.last().unwrap().ends_with("rob@example.com"),
            "{lines:?}"
        );
    }

    #[test]
    fn a_status_too_long_for_its_lines_ends_in_an_ellipsis() {
        let lines = wrap_words(&"word ".repeat(40), 20, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with('…'), "{lines:?}");
        assert!(lines[1].chars().count() <= 20);
    }

    #[test]
    fn a_word_longer_than_the_line_is_split() {
        assert_eq!(wrap_words("abcdefgh", 3, 4), vec!["abc", "def", "gh"]);
        assert_eq!(wrap_words("", 10, 4), vec![""]);
    }

    /// What a popup with focus is drawn on for these tests.  Which theme it
    /// comes from does not matter to anything asserted here -- only that every
    /// popup is asked for one and honours it.
    const SURFACE: Surface = Theme::new(ThemeKind::Light, &theme::DEFAULT_COLORS).focused();

    #[test]
    fn text_field_view_shows_the_whole_value_when_it_fits() {
        assert_eq!(text_field_view("draft.txt", 9, 20), ("draft.txt", 9));
        assert_eq!(text_field_view("draft.txt", 0, 20), ("draft.txt", 0));
        assert_eq!(text_field_view("", 0, 20), ("", 0));
    }

    #[test]
    fn text_field_view_scrolls_with_the_cursor() {
        let path = "/home/rob/documents/invoice.pdf";

        // Cursor at the end: the window ends there and keeps one column for the
        // caret, so the tail of a long path stays readable instead of clipping.
        assert_eq!(text_field_view(path, path.len(), 10), ("voice.pdf", 9));

        // Cursor at the start: the window starts there and fills the field.
        assert_eq!(text_field_view(path, 0, 10), ("/home/rob/", 0));

        // Cursor in the middle: the text before it fills the field, and one
        // more character shows on the far side.
        assert_eq!(text_field_view(path, 12, 10), ("me/rob/doc", 9));
    }

    #[test]
    fn text_field_view_measures_in_display_columns() {
        // Each of these is two columns wide, so only four fit in a field of
        // nine columns once the caret's column is reserved.
        let (visible, cursor) = text_field_view("日本語表示", 5, 9);
        assert_eq!(visible, "本語表示");
        assert_eq!(cursor, 8);
    }

    #[test]
    fn attachment_prompt_renders_a_wide_path_without_panicking() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut terminal = Terminal::new(TestBackend::new(40, 12)).expect("terminal");
        let path = "/home/rob/文書/very-long-attachment-name.pdf";
        for cursor in [0usize, 12, path.chars().count()] {
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    super::render_attachment_prompt(
                        frame,
                        area,
                        &(path.to_string(), cursor),
                        SURFACE,
                        &Clicks::default(),
                    );
                })
                .expect("draw");
        }
    }

    #[test]
    fn text_field_view_handles_a_zero_width_field() {
        assert_eq!(text_field_view("anything", 4, 0), ("", 0));
    }

    #[test]
    fn the_large_attachment_question_reaches_the_screen() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut terminal = Terminal::new(TestBackend::new(60, 14)).expect("terminal");
        terminal
            .draw(|frame| {
                let area = frame.area();
                super::render_large_attachment_prompt(
                    frame,
                    area,
                    "holiday.mov",
                    (24_000_000, 33_000_000),
                    SURFACE,
                    &Clicks::default(),
                );
            })
            .expect("draw");

        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(screen.contains("holiday.mov"), "{screen}");
        assert!(screen.contains("Large attachment"), "{screen}");
        // Both sizes: what the file weighs and what it would do to the message.
        assert!(screen.contains("24M"), "{screen}");
        assert!(screen.contains("33M"), "{screen}");
        assert!(screen.contains("attach"), "{screen}");
    }

    /// A terminal too short for the dialog must skip it, not panic.
    #[test]
    fn the_large_attachment_question_gives_up_on_a_tiny_screen() {
        use ratatui::{Terminal, backend::TestBackend};

        for (width, height) in [(60u16, 4u16), (8, 14), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    super::render_large_attachment_prompt(
                        frame,
                        area,
                        "holiday.mov",
                        (24_000_000, 33_000_000),
                        SURFACE,
                        &Clicks::default(),
                    );
                })
                .expect("draw");
        }
    }

    /// Draw the overlay in `phase` and return what landed on the screen.
    fn loading_screen(phase: LoadPhase) -> String {
        use ratatui::{Terminal, backend::TestBackend};

        let state = LoadingState::in_phase(phase);
        let mut terminal = Terminal::new(TestBackend::new(70, 16)).expect("terminal");
        terminal
            .draw(|frame| {
                let area = frame.area();
                super::render_loading_overlay(
                    frame,
                    area,
                    "Work",
                    MailboxKind::Inbox,
                    &state,
                    SURFACE,
                );
            })
            .expect("draw");

        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    #[test]
    fn the_loading_overlay_names_the_account_it_is_waiting_on() {
        let screen = loading_screen(LoadPhase::Connecting);
        // With four accounts configured, which one this is matters.
        assert!(screen.contains("Work"), "{screen}");
        assert!(screen.contains("Inbox"), "{screen}");
        assert!(screen.contains("Connecting to the mail server"), "{screen}");
    }

    /// The overlay has to sit in the middle of the list and read as a popup,
    /// not as a box floating over whatever the terminal's background happens to
    /// be.
    #[test]
    fn the_loading_overlay_is_centred_on_the_usual_popup_surface() {
        use ratatui::{Terminal, backend::TestBackend};

        let state = LoadingState::in_phase(LoadPhase::Connecting);
        // Four rows of overlay want an even number of rows around them for the
        // margins above and below to come out equal.
        let mut terminal = Terminal::new(TestBackend::new(70, 16)).expect("terminal");
        terminal
            .draw(|frame| {
                let area = frame.area();
                super::render_loading_overlay(
                    frame,
                    area,
                    "Vizzlo",
                    MailboxKind::Inbox,
                    &state,
                    SURFACE,
                );
            })
            .expect("draw");
        let buf = terminal.backend().buffer().clone();

        let drawn =
            |row: u16| (0..buf.area.width).any(|col| buf.cell((col, row)).unwrap().symbol() != " ");
        let top = (0..buf.area.height).find(|&row| drawn(row)).expect("drawn");
        let bottom = (0..buf.area.height)
            .rev()
            .find(|&row| drawn(row))
            .expect("drawn");
        assert_eq!(
            top,
            buf.area.height - 1 - bottom,
            "the same number of rows has to be clear above and below"
        );

        let border_col = (0..buf.area.width)
            .find(|&col| buf.cell((col, top)).unwrap().symbol() != " ")
            .expect("a border cell");
        let border = buf.cell((border_col, top)).unwrap();
        assert_eq!(Some(border.fg), SURFACE.border_style().fg);
        assert_eq!(Some(border.bg), SURFACE.style().bg);
    }

    /// Opening a folder on a live session must not claim to be connecting.
    #[test]
    fn opening_a_folder_does_not_read_as_a_reconnect() {
        let screen = loading_screen(LoadPhase::Opening);
        assert!(screen.contains("Opening the folder"), "{screen}");
        assert!(screen.contains("Fetching the message list"), "{screen}");
        assert!(
            !screen.contains("Connecting"),
            "a folder switch keeps the session, {screen}"
        );
    }

    #[test]
    fn the_loading_overlay_counts_messages_once_they_arrive() {
        let screen = loading_screen(LoadPhase::Receiving {
            loaded: 24,
            total: 100,
        });
        assert!(screen.contains("Receiving messages"), "{screen}");
        assert!(screen.contains("24 of 100 headers"), "{screen}");
    }

    #[test]
    fn a_failure_reaches_the_screen_in_full() {
        let screen = loading_screen(LoadPhase::Failed(
            "logging in to Gmail: authentication failed".to_string(),
        ));
        assert!(screen.contains("Could not open this mailbox"), "{screen}");
        assert!(screen.contains("authentication failed"), "{screen}");
    }

    /// A terminal too small for the overlay must skip it, not panic.
    #[test]
    fn the_loading_overlay_gives_up_on_a_tiny_screen() {
        use ratatui::{Terminal, backend::TestBackend};

        let state = LoadingState::in_phase(LoadPhase::Connecting);
        for (width, height) in [(70u16, 4u16), (10, 16), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    super::render_loading_overlay(
                        frame,
                        area,
                        "Work",
                        MailboxKind::Inbox,
                        &state,
                        SURFACE,
                    );
                })
                .expect("draw");
        }
    }
}
