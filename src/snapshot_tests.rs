//! SVG snapshot tests covering the major views of the client.
//!
//! Each test drives the real [`App`](crate::app::App) through synthetic key
//! events against the fixture mailbox and snapshots the rendered terminal as
//! SVG (see [`crate::test_harness`]) -- twice: once as a dark terminal draws
//! it and once as a light one does, so a colour that only works against one of
//! the two backgrounds shows up as such.  Review changed snapshots with
//! `cargo insta review`; the `.snap.svg` files under `src/snapshots/` open
//! directly in a browser.

use std::io::Write as _;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};

use super::{
    CellMetrics, FixtureBackend, NOW, OPERATION_AGE, TerminalTheme, TestApp, account,
    buffer_to_svg, draw_once,
};
use crate::app::{LoadPhase, PlainTextLists};
use crate::clock;
use crate::model::{MailboxKind, MessageAttachment, MessageContent, MessageContentPart};
use crate::mouse::{Click, Clicks};
use crate::ui;

/// Terminal geometry every snapshot is taken at: wide enough for the message
/// list's five columns, tall enough for the compose dialog to sit inside the
/// frame rather than filling it.
const WIDTH: u16 = 100;
const HEIGHT: u16 = 32;

/// Snapshot the current frame once per terminal theme, as
/// `<name>-dark.svg` and `<name>-light.svg`.
///
/// The two differ only in what the terminal paints where the client asked for
/// no colour of its own, which is exactly the question a snapshot can answer
/// and a running client cannot: whether the view still reads on a background
/// the developer is not looking at.
fn assert_svg(name: &str, app: &mut TestApp) {
    for theme in TerminalTheme::ALL {
        let svg = app.svg(theme);
        write_svg(name, theme, svg);
    }
}

/// Snapshot the current frame as the client draws it for a user who has asked
/// for no colour, once per terminal theme.
///
/// Both terminals again, and for the same reason twice over: the monochrome
/// theme's whole claim is that bold, faint and reverse video say what colour
/// says, on a background it never has to know.
fn assert_mono_svg(name: &str, app: &mut TestApp) {
    for theme in TerminalTheme::ALL {
        let svg = app.svg_in_palette(ui::ThemeKind::Mono.into(), theme);
        write_svg(name, theme, svg);
    }
}

fn write_svg(name: &str, theme: TerminalTheme, svg: String) {
    let mut settings = insta::Settings::clone_current();
    settings.set_prepend_module_to_snapshot(false);
    settings.set_omit_expression(true);
    settings.bind(|| {
        insta::assert_binary_snapshot!(
            format!("{name}-{}.svg", theme.name()).as_str(),
            svg.into_bytes()
        );
    });
}

/// The standard app: one account on the fixture inbox, fully loaded.
fn inbox() -> TestApp {
    TestApp::inbox(WIDTH, HEIGHT)
}

/// The standard app with the newest message open in the viewer.
fn message_view() -> TestApp {
    let mut app = inbox();
    app.key(KeyCode::Enter);
    app
}

/// Assert that some row of the frame contains `needle`.
fn assert_on_screen(app: &TestApp, needle: &str) {
    assert!(
        app.buffer_lines().iter().any(|line| line.contains(needle)),
        "{needle:?} is not on screen:\n{}",
        app.buffer_lines().join("\n")
    );
}

// -- Welcome screen --------------------------------------------------------

/// Without an account there is only the way to one, and to the demo.
#[test]
fn welcome_screen() {
    let clicks = Clicks::default();
    let draw = |width, height, palette| {
        draw_once(width, height, |frame| {
            ui::render_welcome(
                frame,
                "/home/ada/.config/elma/config.toml",
                palette,
                &clicks,
            );
        })
    };
    for theme in TerminalTheme::ALL {
        for (name, palette) in [
            ("welcome", theme.ui_theme()),
            ("mono_welcome", ui::ThemeKind::Mono.into()),
        ] {
            let buffer = draw(WIDTH, HEIGHT, palette);
            let svg = buffer_to_svg(&buffer, None, CellMetrics::default(), theme);
            write_svg(name, theme, svg);
        }
    }

    // All of it fits the smallest terminal in common use, and the keys along
    // the bottom can be clicked.
    let buffer = draw(80, 24, ui::ThemeKind::Dark.into());
    let rows: Vec<String> = buffer
        .content
        .chunks(80)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect();
    let screen = rows.join("\n");
    for needle in [
        "/home/ada/.config/elma/config.toml",
        "backend = \"gmail\"",
        "#running",
    ] {
        assert!(screen.contains(needle), "{needle:?} is missing:\n{screen}");
    }
    let row = rows.iter().position(|row| row.contains("q:Quit")).unwrap();
    let before = rows[row].split("q:Quit").next().unwrap();
    let column = before.chars().count() as u16;
    assert!(matches!(
        clicks.at((column, row as u16).into()),
        Some(Click::Key(key)) if key.code == KeyCode::Char('q')
    ));

    // Too small for anything, but not a reason to panic.
    for (width, height) in [(1, 1), (10, 3), (30, 8)] {
        draw(width, height, ui::ThemeKind::Dark.into());
    }
}

// -- Message list ----------------------------------------------------------

/// The list itself: flags, dates, senders, sizes, labels, and one row per
/// message state -- unread red, archived teal italics, deleted struck through,
/// spam magenta -- with the newest message selected.
#[test]
fn message_list() {
    let mut app = inbox();
    assert_on_screen(&app, "Invoice 2026-0342 for February");
    assert_svg("message_list", &mut app);
}

/// A list taller than the screen scrolls with the selection: it opens on the
/// newest message at the bottom, and Home brings the oldest into view -- which
/// is also where the date column drops the time for a year.
#[test]
fn message_list_scrolls_with_the_selection() {
    // Short enough that the eleven fixture messages do not fit at once.
    let mut app = TestApp::inbox(WIDTH, 12);
    assert_svg("message_list_scrolled_to_the_newest", &mut app);

    app.key(KeyCode::Home);
    assert_on_screen(&app, "2025]");
    assert_svg("message_list_scrolled_to_the_oldest", &mut app);
}

/// Scheduled actions do not leave for the server until `$`: until then the
/// rows show what would happen (`D`/`A` flags, struck-through text) and the
/// action bar offers the commit.
#[test]
fn message_list_with_scheduled_actions() {
    let mut app = inbox();
    app.key(KeyCode::Home);
    app.char('d'); // delete the oldest message; selection moves to the next
    app.char('y'); // archive that one
    app.char('!'); // and mark the one after it as spam
    assert_on_screen(&app, "3 scheduled actions");
    assert_svg("message_list_with_scheduled_actions", &mut app);
}

/// The key of an action lights up its entry in the action bar, in the bar as it
/// was when the key was pressed: this message is starred, and the
/// key turns `s:Unstar` into `s:Star`.
#[test]
fn the_action_bar_flashes_the_entry_that_was_used() {
    let mut app = inbox();
    let shown = |app: &TestApp| app.buffer_lines()[0].clone();
    let before = shown(&app);

    clock::freeze(NOW, Duration::from_millis(50));
    app.char('s');
    assert_eq!(shown(&app), before);
    assert_svg("action_bar_flash", &mut app);
    assert_mono_svg("mono_action_bar_flash", &mut app);

    // Moving the selection has no entry to light up, and ends the highlight.
    app.key(KeyCode::Up);
    app.key(KeyCode::Down);
    assert!(app.app_mut().action_bar_flash().is_none());
    assert!(shown(&app).contains("s:Star"));

    // The entry stays where it was seen, whatever view the key leads to.
    app.key(KeyCode::Enter);
    assert!(shown(&app).contains("Enter:Open"));
    clock::freeze(NOW, OPERATION_AGE);
    app.draw();
    assert!(shown(&app).contains("q:Close"));
}

/// A mailbox whose headers are still arriving: the rows that have not landed
/// are placeholders, and the read-progress bar sits at the right of the action
/// bar.
#[test]
fn message_list_while_backfilling() {
    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![account(
            "Personal",
            FixtureBackend::backfilling(MailboxKind::Inbox, 18),
        )],
    );
    assert_on_screen(&app, "Loading message...");
    assert_svg("message_list_while_backfilling", &mut app);
}

/// Nothing to show, and nothing wrong -- distinct from a failed load.
#[test]
fn message_list_empty_mailbox() {
    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![account("Personal", FixtureBackend::empty())],
    );
    assert_svg("message_list_empty_mailbox", &mut app);
}

/// The Sent folder shows who a message went to where the inbox shows who it
/// came from.
#[test]
fn message_list_sent_shows_recipients() {
    let mut app = inbox();
    app.char('g');
    app.char('t');
    assert_on_screen(&app, "Sent");
    assert_svg("message_list_sent_shows_recipients", &mut app);
}

// -- Message view ----------------------------------------------------------

/// An HTML message rendered through the FTML viewer, under its metadata block,
/// with the attachments listed at the end.
#[test]
fn message_view_formatted() {
    let mut app = message_view();
    assert_on_screen(&app, "Invoice 2026-0342");
    assert_svg("message_view_formatted", &mut app);
}

/// Every kind of formatting a message can have, with and without colour.
#[test]
fn message_view_rich_formatting() {
    let mut app = message_view();
    let source = r#"<h2>Release notes</h2>
<p>This is <b>bold</b>, <i>italic</i>, <u>underlined</u>, <s>struck</s>,
<mark>marked</mark> and <code>code</code>, with a
<a href="https://example.com/notes">link</a> in it.</p>
<blockquote><p>Quoted, and <b>bold</b> in the quote.</p></blockquote>
<pre>fn main() {}</pre>
<table><tr><th>Item</th><th>Price</th></tr><tr><td>Hosting</td><td>899.00</td></tr></table>"#;
    let view = app.app_mut().message_view_mut().expect("a message is open");
    view.content.attachments.clear();
    view.body[0].document = Some(tdoc::html::parse(std::io::Cursor::new(source)).unwrap());
    assert_svg("message_view_rich_formatting", &mut app);
    assert_mono_svg("mono_message_view_rich_formatting", &mut app);
}

/// Names, addresses and labels stand out from the headers they are in, and what
/// the message consists of from its text.
#[test]
fn message_view_people_and_parts() {
    let mut app = message_view();
    let view = app.app_mut().message_view_mut().expect("a message is open");
    view.message.sender = "Vendor Billing <billing@vendor.example>".to_string();
    view.message.labels = ["Work", "\\Important", "\\Inbox"]
        .map(String::from)
        .to_vec();
    view.content.to = vec![
        "\"Doe, John\" <john@example.com>".to_string(),
        "rob@example.com".to_string(),
    ];
    view.content.cc = (1..=9)
        .map(|number| format!("Person {number} <p{number}@example.com>"))
        .collect();
    view.body[0].source = "Here it is.".to_string();
    view.body[0].document = None;
    app.draw();
    assert_on_screen(&app, "From:    Vendor Billing <billing@vendor.example>");
    assert_on_screen(
        &app,
        "To:      Doe, John <john@example.com>, rob@example.com",
    );
    assert_on_screen(&app, " and 7 more");
    assert_on_screen(&app, "Labels:  [Inbox] [Work]");
    assert_on_screen(&app, "Attachments:");
    assert_svg("message_view_people_and_parts", &mut app);
    assert_mono_svg("mono_message_view_people_and_parts", &mut app);
}

/// Signatures stand back behind the text, in HTML as well as in plain text.
#[test]
fn message_view_signatures() {
    let mut app = message_view();
    let source = r#"<p>See you on Monday!</p>
<div class="gmail_signature"><b>Ada Lovelace</b><br>Analytical Engines<br>
<a href="https://example.com">example.com</a></div>
<blockquote><p>When?</p><div id="x_Signature">Grace</div></blockquote>"#;
    let text = "Monday it is.\n\n-- \nGrace\n\nAda wrote:\n\n> See you!\n> -- \n> Ada\n";
    let view = app.app_mut().message_view_mut().expect("a message is open");
    view.content.attachments.clear();
    view.body[0].source = source.to_string();
    let marked = crate::signatures::mark_in_html(source);
    view.body[0].document = Some(tdoc::html::parse(std::io::Cursor::new(&*marked)).unwrap());
    view.body.push(crate::app::BodySection {
        part: 0,
        source: text.to_string(),
        document: None,
        first_link: 0,
        is_calendar: false,
    });
    assert_svg("message_view_signatures", &mut app);
    assert_mono_svg("mono_message_view_signatures", &mut app);
}

/// A review of a patch: quotes within quotes, and what the patch changes.
#[test]
fn message_view_patch() {
    let mut app = message_view();
    let text = "\
Ada wrote:
> Grace wrote:
> > Does it have to be sorted?
> It does. Here is what I have:
>
> diff --git a/engine.c b/engine.c
> index 1234567..89abcde 100644
> --- a/engine.c
> +++ b/engine.c
> @@ -1,3 +1,4 @@ int main(void)
>  {
> -\trun(cards);
> +\tsort(cards);
> +\trun(cards);

Looks good:
- one line less
+ two more

>  }
> --\x20
> Ada

--\x20
Grace
";
    let view = app.app_mut().message_view_mut().expect("a message is open");
    view.content.attachments.clear();
    view.body[0].source = text.to_string();
    view.body[0].document = None;
    assert_on_screen(&app, "Invoice 2026-0342");
    assert_svg("message_view_patch", &mut app);
    assert_mono_svg("mono_message_view_patch", &mut app);
}

/// `.` toggles to the HTML the server actually sent.
#[test]
fn message_view_raw_html() {
    let mut app = message_view();
    app.char('u');
    assert_on_screen(&app, "raw • text/html (2 of 2)");
    assert_svg("message_view_raw_html", &mut app);
}

/// The bar at the bottom of the open message.
fn status_bar(app: &TestApp) -> String {
    app.buffer_lines().last().expect("a screen").clone()
}

#[test]
fn the_status_bar_follows_the_parts_of_a_message() {
    let part = |content_type: &str, line: &str| MessageContentPart {
        content_type: content_type.to_string(),
        content: format!("{line}\n").repeat(40).into_bytes(),
        superseded: false,
    };
    let mut app = message_view();
    let content = MessageContent {
        parts: vec![
            part("text/plain", "First"),
            part("Text/X-Patch; charset=utf-8", "Second"),
        ],
        ..Default::default()
    };
    app.app_mut().show_loaded_message(1, content);
    app.draw();
    let bar = status_bar(&app);
    assert!(bar.contains("text/plain (1 of 2)"), "{bar}");
    assert!(bar.contains("Line 1-"), "{bar}");
    assert!(bar.trim_end().ends_with("(0%)"), "{bar}");

    // A blank line, 40 lines of the first part, and another blank line.
    for _ in 0..41 {
        app.key(KeyCode::Down);
    }
    let bar = status_bar(&app);
    assert!(bar.contains("text/plain (1 of 2)"), "{bar}");
    assert!(bar.contains("Line 42-"), "{bar}");
    app.key(KeyCode::Down);
    let bar = status_bar(&app);
    assert!(bar.contains("text/x-patch (2 of 2)"), "{bar}");

    for _ in 0..5 {
        app.key(KeyCode::PageDown);
    }
    let bar = status_bar(&app);
    assert!(bar.trim_end().ends_with("(100%)"), "{bar}");
}

/// The plain text next to the HTML can be read, too.
#[test]
fn the_parts_of_a_message_one_by_one() {
    let mut app = message_view();
    assert_on_screen(&app, "Dear customer,");
    app.key(KeyCode::PageDown);
    app.char('v');
    let bar = status_bar(&app);
    assert!(bar.starts_with("Showing only part 1 of 2"), "{bar}");
    assert!(bar.contains("text/plain (1 of 2)"), "{bar}");
    assert!(bar.contains("Line 1-"), "{bar}");
    assert!(!app.buffer_lines().concat().contains("Dear customer,"));
    assert_svg("message_view_plain_text_part", &mut app);

    // The HTML is all there is to the usual view, and not shown twice.  What
    // can be done with the message stays the same.
    app.char('.');
    assert_on_screen(&app, "Show the message as usual");
    assert_on_screen(&app, "View in the browser");
    app.key(KeyCode::Esc);
    app.char('v');
    assert!(status_bar(&app).starts_with("Showing the message as usual"));
    assert_on_screen(&app, "Dear customer,");
}

#[test]
fn an_invitation_is_a_part_like_any_other() {
    let part = |content_type: &str, content: &str, superseded| MessageContentPart {
        content_type: content_type.to_string(),
        content: content.as_bytes().to_vec(),
        superseded,
    };
    let source = "BEGIN:VCALENDAR\nMETHOD:REQUEST\nBEGIN:VEVENT\nUID:1\nSUMMARY:Planning\n\
        DTSTART:20260316T090000Z\nEND:VEVENT\nEND:VCALENDAR\n";
    let mut app = message_view();
    app.app_mut().show_loaded_message(
        1,
        MessageContent {
            parts: vec![
                part("text/plain", "Plain words", true),
                part("text/html", "<p>Formatted words</p>", false),
                part("text/calendar", source, true),
            ],
            ..Default::default()
        },
    );
    app.draw();
    // Which of the texts, the box and its source are there.
    let shown = |app: &TestApp| {
        ["Plain words", "Formatted words", "Planning", "BEGIN:VEVENT"]
            .map(|text| app.buffer_lines().iter().any(|line| line.contains(text)))
    };
    assert_eq!(shown(&app), [false, true, true, false]);
    app.char('v');
    assert_eq!(shown(&app), [true, false, false, false]);
    app.char('v');
    assert_eq!(shown(&app), [false, true, false, false]);
    app.char('v');
    assert_eq!(shown(&app), [false, false, true, false]);
    app.char('u');
    assert_eq!(shown(&app), [false, false, true, true]);
    app.char('u');
    app.char('v');
    assert_eq!(shown(&app), [false, true, true, false]);

    let content = MessageContent {
        parts: vec![part("text/plain", "Plain words", false)],
        ..Default::default()
    };
    app.app_mut().show_loaded_message(1, content);
    app.char('v');
    assert!(status_bar(&app).starts_with("There is no other part to show"));
    assert_eq!(shown(&app), [true, false, false, false]);
}

#[test]
fn a_notice_makes_room_again() {
    let mut app = message_view();
    let before = status_bar(&app);
    app.char('n');
    let bar = status_bar(&app);
    assert!(bar.starts_with("This is the last message"), "{bar}");
    assert!(bar.contains("Line 1-"), "{bar}");
    app.key(KeyCode::Up);
    assert_eq!(status_bar(&app), before);
}

/// Scrolling past the metadata block onto the body and the part listing.
#[test]
fn message_view_scrolled() {
    let mut app = message_view();
    app.key(KeyCode::PageDown);
    app.key(KeyCode::PageDown);
    assert_svg("message_view_scrolled", &mut app);
}

#[test]
fn message_view_with_all_headers() {
    let mut app = message_view();
    let before = app.buffer_lines();
    app.char('h');
    assert_on_screen(&app, "Message-ID: <invoice-2026-0342@vendor.example.com>");
    assert_svg("message_view_all_headers", &mut app);
    app.char('h');
    assert_eq!(app.buffer_lines()[1..20], before[1..20]);
}

/// A page is what is on screen, less two rows to keep one's bearings by.
#[test]
fn page_keys_move_by_a_screenful() {
    // Ten rows of messages between the two bars.
    let mut app = TestApp::inbox(WIDTH, 12);
    app.key(KeyCode::Home);
    app.key(KeyCode::PageDown);
    assert_on_screen(&app, "message 9/11");
    app.key(KeyCode::PageUp);
    assert_on_screen(&app, "message 1/11");

    app.key(KeyCode::End);
    app.key(KeyCode::Enter);
    let first = app.buffer_lines();
    for (down, up) in [
        (KeyCode::PageDown, KeyCode::PageUp),
        (KeyCode::Char(' '), KeyCode::PageUp),
    ] {
        app.key(down);
        assert_eq!(app.buffer_lines()[1..3], first[9..11]);
        app.key(up);
        assert_eq!(app.buffer_lines(), first);
    }
}

/// The headers stay where they are while the text scrolls below them, by pages
/// of what is left of the screen.
#[test]
fn the_usual_headers_do_not_scroll() {
    let mut app = message_view();
    app.resize(WIDTH, 16);
    let before = app.buffer_lines();
    let headers = 1..7;
    assert!(before[6].starts_with("Labels:"), "{before:#?}");
    app.key(KeyCode::PageDown);
    let after = app.buffer_lines();
    assert_eq!(after[headers.clone()], before[headers]);
    assert_eq!(after[7..9], before[13..15]);

    // All of them do.
    app.char('h');
    let before = app.buffer_lines();
    app.key(KeyCode::Down);
    assert_eq!(app.buffer_lines()[1..14], before[2..15]);
}

/// Too low a window has the headers scroll along, or there would be no room
/// left for the text.  Going back and forth keeps the place.
#[test]
fn headers_scroll_in_a_low_window() {
    let mut app = message_view();
    app.resize(WIDTH, 16);
    while !app.buffer_lines()[7].starts_with("payable within 14") {
        let before = app.buffer_lines();
        app.key(KeyCode::Down);
        assert_ne!(app.buffer_lines(), before, "it is in there somewhere");
    }
    let before = app.buffer_lines();
    app.resize(WIDTH, 9);
    let low = app.buffer_lines();
    assert!(low[1].starts_with("payable within 14"), "{low:#?}");
    app.resize(WIDTH, 16);
    assert_eq!(app.buffer_lines(), before);
}

/// The end of the message is where scrolling ends, so the first key press up
/// from there already shows.
#[test]
fn the_viewer_does_not_scroll_past_the_end() {
    let mut app = message_view();
    for _ in 0..50 {
        app.key(KeyCode::PageDown);
    }
    let end = app.buffer_lines();
    assert_on_screen(&app, "- text/html:");

    app.key(KeyCode::Down);
    assert_eq!(app.buffer_lines(), end);
    app.key(KeyCode::Up);
    assert_ne!(app.buffer_lines(), end);
}

/// Whatever was at the top of the screen stays there, through any number of
/// widths, and is back where it was in the end.
#[test]
fn a_resize_keeps_the_reading_position() {
    let mut app = TestApp::inbox(WIDTH, 12);
    app.key(KeyCode::Enter);
    let top = |app: &TestApp| app.buffer_lines()[1].trim().to_string();
    while !top(&app).starts_with("payable within 14") {
        let before = app.buffer_lines();
        app.key(KeyCode::Down);
        assert_ne!(app.buffer_lines(), before, "it is in there somewhere");
    }
    let before = app.buffer_lines();

    for width in [60, 40, 25, 33, 70] {
        app.resize(width, 12);
        assert_on_screen(&app, "payable");
        let lines = app.buffer_lines();
        assert!(lines[1].contains("payable"), "at the top at {width}");
    }
    app.resize(WIDTH, 12);
    assert_eq!(app.buffer_lines(), before);
}

/// The body has been asked for but has not arrived: the list stays up and the
/// info bar counts the wait next to a throbber.
#[test]
fn message_view_body_loading() {
    let mut app = inbox();
    app.key_without_settling(KeyCode::Enter);
    assert_on_screen(&app, "Loading 'Invoice 2026-0342");
    assert_svg("message_view_body_loading", &mut app);
    app.settle();
}

/// A message without attachments loses the `S:SaveAttachment` entry from the
/// action bar and the attachment list from the body.
#[test]
fn message_view_without_attachments() {
    let mut app = inbox();
    app.key(KeyCode::Up);
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Release notes for 0.3");
    assert_svg("message_view_without_attachments", &mut app);
}

/// `k` walks up the list from inside the viewer, opening the previous message
/// -- here one whose body the fixture backend has no content for, which is how
/// a failed body load reads.
#[test]
fn message_view_body_load_failed() {
    let mut app = message_view();
    app.char('k');
    app.char('k');
    assert_on_screen(&app, "Failed to load message");
    assert_svg("message_view_body_load_failed", &mut app);
}

/// The dialog that asks where an attachment should be written, listing every
/// file the message carries -- the inline logo included, which the list's `@`
/// marker deliberately ignores.
///
/// The folder it opens on is the one the machine running the tests would save
/// into, so the test types one of its own over it before drawing.
#[test]
fn save_attachment_dialog() {
    let mut app = message_view();
    app.key_with(KeyCode::Char('S'), KeyModifiers::SHIFT);
    assert_on_screen(&app, "Save attachment");

    app.key(KeyCode::Tab); // onto the folder field
    app.clear_field();
    app.type_text("/home/rob/Downloads");
    assert_svg("save_attachment_dialog_folder_focused", &mut app);

    app.key(KeyCode::Tab); // back onto the list, where the dialog opens
    assert_svg("save_attachment_dialog", &mut app);
}

/// The menu asks for the file to save the message to.
#[test]
fn save_message_prompt() {
    let mut app = message_view();
    app.char('.');
    app.click("Save as an .eml file...");
    app.clear_field();
    app.type_text("/home/rob/Downloads/Invoice.eml");
    assert_svg("save_message_prompt", &mut app);
    app.key(KeyCode::Esc);
    assert_on_screen(&app, "q:Close");
}

/// `|` asks for a command, and shows what it printed and how it ended.
#[cfg(unix)]
#[test]
fn pipe_message_to_a_command() {
    let mut app = message_view();
    app.char('|');
    app.type_text("cat; printf 'Applying:\\tfix' >&2; exit 3");
    app.key(KeyCode::Tab);
    assert_on_screen(&app, "decoded text");
    app.key(KeyCode::Tab);
    assert_svg("pipe_message_prompt", &mut app);

    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Exit status 3");
    assert_svg("pipe_message_output", &mut app);
    app.key(KeyCode::Esc);
    assert_on_screen(&app, "q:Close");

    app.char('|');
    app.type_text("seq 100; true");
    app.key(KeyCode::Enter);
    app.key(KeyCode::End);
    assert_on_screen(&app, "100");
}

/// `L` lists the links.  The address says what the text may not.
#[test]
fn link_picker() {
    let html = format!(
        "<p><a href='https://www.example.com/'>Our website</a>, \
         <a href='https://example.com.login.evil.example/reset?token={}'>https://example.com/reset</a>, \
         <a href='mailto:ann@example.com'>Ann</a>, <a href='https://example.org/'><img></a></p>",
        "0123456789".repeat(8)
    );
    let mut app = message_view();
    app.app_mut().show_loaded_message(
        1,
        MessageContent {
            parts: vec![MessageContentPart {
                content_type: "text/html".to_string(),
                content: html.into_bytes(),
                superseded: false,
            }],
            ..Default::default()
        },
    );
    app.char('L');
    assert_on_screen(&app, "▶ Our website");
    // Two spaces, as the text is in the message behind the popup as well.
    app.click("  https://example.com/reset");
    assert_svg("link_picker", &mut app);

    app.click("▶ https://example.com/reset");
    assert_on_screen(&app, "Opened https://example.com.login.evil.example/");

    // The address stays in view, even where there is hardly any room.
    app.char('L');
    app.key(KeyCode::Down);
    app.resize(40, 8);
    assert_on_screen(&app, "│ https://example.com.login.evil");
    app.resize(12, 3);
}

/// `Tab` goes from link to link, and the status bar says where each one leads.
#[test]
fn message_view_selected_link() {
    let filler = "<p>More to read</p>".repeat(30);
    let html = format!(
        "<p>Read the <a href='https://example.com/notes'>notes of the last meeting, which \
         was about everything that has happened in between</a> first.</p>\
         <pre>see https://example.com/code</pre>{filler}\
         <p><a href='mailto:ann@example.com'>Ann</a></p>"
    );
    let part = |content_type: &str, content: String| MessageContentPart {
        content_type: content_type.to_string(),
        content: content.into_bytes(),
        superseded: false,
    };
    let mut app = message_view();
    let content = MessageContent {
        parts: vec![
            part("text/html", html),
            part("text/plain", "> https://example.com/text.\n".to_string()),
        ],
        ..Default::default()
    };
    app.app_mut().show_loaded_message(1, content);
    app.draw();
    // What is at the left of it.
    let status = |app: &TestApp| {
        let bar = status_bar(app);
        assert!(bar.contains(" Line "), "{bar}");
        bar.split("  ").next().unwrap().to_string()
    };
    let before = status(&app);

    app.key(KeyCode::Tab);
    assert_eq!(status(&app), "https://example.com/notes");
    assert_svg("message_view_selected_link", &mut app);
    assert_mono_svg("mono_message_view_selected_link", &mut app);

    app.char('c');
    assert_eq!(status(&app), "Copied https://example.com/notes");
    app.key(KeyCode::Tab);
    assert_eq!(status(&app), "https://example.com/code");
    app.key(KeyCode::Enter);
    assert_eq!(status(&app), "Opened https://example.com/code");

    // The next ones are further down, and the first one follows the last.
    assert!(!app.buffer_lines().join("\n").contains("Ann"));
    app.key(KeyCode::Tab);
    assert_eq!(status(&app), "mailto:ann@example.com");
    assert_on_screen(&app, "Ann");
    app.key(KeyCode::Tab);
    assert_eq!(status(&app), "https://example.com/text");
    app.key(KeyCode::Tab);
    assert_eq!(status(&app), "https://example.com/notes");
    assert_on_screen(&app, "notes of the last meeting");
    app.key(KeyCode::BackTab);
    assert_eq!(status(&app), "https://example.com/text");

    // Out of sight, it is not where to go on from.
    for _ in 0..5 {
        app.key(KeyCode::PageUp);
    }
    app.key(KeyCode::BackTab);
    assert_eq!(status(&app), "https://example.com/code");

    // Without a highlighted link, the keys do what they always do.
    app.key(KeyCode::Esc);
    assert_eq!(status(&app), before);
    assert!(app.app_mut().message_view().is_some());
    app.key(KeyCode::Enter);
    assert_eq!(status(&app), before);

    // Only the plain text has links in the raw view.
    app.char('u');
    app.key(KeyCode::Tab);
    assert_eq!(status(&app), "https://example.com/text");

    app.key(KeyCode::Esc);
    app.key(KeyCode::Esc);
    assert!(app.app_mut().message_view().is_none());
}

/// The address stays for as long as the link is highlighted, next to the lines.
#[test]
fn the_status_bar_has_the_address_of_the_link() {
    let part = |content_type: &str, content: &str, superseded| MessageContentPart {
        content_type: content_type.to_string(),
        content: content.as_bytes().to_vec(),
        superseded,
    };
    let html = "<p><a href='https://www.bank.example.evil.example/login/with/a/long/path'>\
                Log in</a> <a href='https://example.com/'>or not</a></p>";
    let mut app = message_view();
    let content = MessageContent {
        parts: vec![
            part("text/plain", "https://example.com/plain", true),
            part("text/html", html, false),
        ],
        ..Default::default()
    };
    app.app_mut().show_loaded_message(1, content);
    app.draw();
    app.key(KeyCode::Tab);
    let address = "https://www.bank.example.evil.example/login/with/a/long/path  ";
    assert!(status_bar(&app).starts_with(address));
    assert!(status_bar(&app).contains(" Line 1-"));

    // Notices are gone with the next key, but it is not.
    app.char('c');
    assert!(status_bar(&app).starts_with("Copied https://www.bank.example"));
    for key in [KeyCode::Down, KeyCode::PageDown, KeyCode::Up] {
        app.key(key);
        assert!(status_bar(&app).starts_with(address));
    }

    // Whose it is and the lines are what is left in a narrow window.
    app.resize(45, HEIGHT);
    let bar = status_bar(&app);
    assert!(bar.contains("evil.example…  "), "{bar}");
    assert!(bar.contains("  Line 1-"), "{bar}");
    app.resize(WIDTH, HEIGHT);

    // The links are others in another part.
    app.char('v');
    app.key(KeyCode::Up);
    assert!(status_bar(&app).starts_with("Inbox "));
    app.key(KeyCode::Tab);
    assert!(status_bar(&app).starts_with("https://example.com/plain  "));
    app.char('L');
    assert!(!app.buffer_lines().concat().contains("Log in"));
    app.key(KeyCode::Esc);
    app.char('v');
    app.key(KeyCode::Up);
    assert!(status_bar(&app).starts_with("Inbox "));
}

/// An invitation comes before the text of the message, with its time on the
/// clock of the user.
#[test]
fn message_view_with_an_invitation() {
    let part = |content_type: &str, content: &str, superseded| MessageContentPart {
        content_type: content_type.to_string(),
        content: content.as_bytes().to_vec(),
        superseded,
    };
    let source = "BEGIN:VCALENDAR\nMETHOD:REQUEST\nBEGIN:VEVENT\nUID:1\n\
        SUMMARY:Quarterly planning\nLOCATION:Room 3\\, first floor\n\
        DTSTART:20260316T090000Z\nDTEND:20260316T103000Z\n\
        RRULE:FREQ=MONTHLY;INTERVAL=3;BYDAY=3MO\n\
        DESCRIPTION:Bring your numbers.\n\
        ORGANIZER;CN=Mira:mailto:mira@example.com\n\
        ATTENDEE;CN=Rob;PARTSTAT=NEEDS-ACTION:mailto:rob@example.com\n\
        ATTENDEE;CN=Anna;PARTSTAT=ACCEPTED:mailto:anna@example.com\n\
        ATTENDEE;CN=Jo;PARTSTAT=DECLINED:mailto:jo@example.com\n\
        END:VEVENT\nEND:VCALENDAR\n";

    let mut app = message_view();
    app.app_mut().show_loaded_message(
        1,
        MessageContent {
            parts: vec![
                part("text/plain", "Can we meet on Monday?", false),
                part("text/calendar", source, true),
            ],
            ..Default::default()
        },
    );
    app.draw();
    assert_on_screen(&app, "Mon, 16 Mar 2026, 09:00 – 10:30");
    assert_on_screen(&app, "Can we meet on Monday?");
    assert_svg("message_view_invitation", &mut app);

    // On its own, the description stands in for the text.
    app.app_mut().show_loaded_message(
        1,
        MessageContent {
            parts: vec![part("text/calendar", source, false)],
            ..Default::default()
        },
    );
    app.draw();
    assert_on_screen(&app, "Bring your numbers.");
    app.char('u');
    assert_on_screen(&app, "BEGIN:VCALENDAR");
}

/// The message view with a reply to an invitation.
fn invitation_reply(width: u16, status: &str) -> TestApp {
    let source = format!(
        "BEGIN:VCALENDAR\nMETHOD:REPLY\nBEGIN:VEVENT\nUID:1\n\
        SUMMARY:Quarterly planning\nDTSTART:20260316T090000Z\nDTEND:20260316T103000Z\n\
        ORGANIZER;CN=Rob:mailto:rob@example.com\n\
        ATTENDEE;CN=Anna;PARTSTAT={status}:mailto:anna@example.com\n\
        END:VEVENT\nEND:VCALENDAR\n"
    );
    let mut app = TestApp::inbox(width, HEIGHT);
    app.key(KeyCode::Enter);
    app.app_mut().show_loaded_message(
        1,
        MessageContent {
            parts: vec![MessageContentPart {
                content_type: "text/calendar".to_string(),
                content: source.into_bytes(),
                superseded: false,
            }],
            ..Default::default()
        },
    );
    app.draw();
    app
}

/// Each answer to an invitation has a mark of its own.
#[test]
fn message_view_with_an_answer_to_an_invitation() {
    for status in ["accepted", "declined", "tentative"] {
        let mut app = invitation_reply(WIDTH, status);
        assert_on_screen(&app, "Reply to an invitation");
        assert_svg(&format!("message_view_invitation_{status}"), &mut app);
    }

    let mut app = invitation_reply(WIDTH, "accepted");
    assert_mono_svg("mono_message_view_invitation_accepted", &mut app);
    assert_colourless(&mut app, "an answered invitation");
}

/// Without the room for it next to the text, the mark is above it, and the
/// frame stays whole.
#[test]
fn an_invitation_fits_a_narrow_window() {
    for width in [20, 30, 44, 60] {
        let app = invitation_reply(width, "accepted");
        let lines = app.buffer_lines();
        let framed: Vec<_> = lines
            .iter()
            .map(|line| line.trim_end())
            .filter(|line| line.starts_with(['┌', '│', '└']))
            .collect();
        assert!(framed.len() > 6, "{width}:\n{}", lines.join("\n"));
        for line in framed {
            assert!(line.ends_with(['┐', '│', '┘']), "{width}: {line}");
            assert_eq!(line.chars().count(), usize::from(width) - 2, "{line}");
        }
    }
}

/// Whether to open a program is asked over the dialog.
#[test]
fn save_attachment_dialog_asking_about_a_program() {
    let mut content = MessageContent::default();
    content.attachments.push(MessageAttachment {
        filename: Some("setup.exe".to_string()),
        mime_type: "application/octet-stream".to_string(),
        size: 2,
        data: Some(b"MZ".to_vec()),
        blob_id: None,
        inline: false,
        content_id: None,
    });
    let mut app = message_view();
    app.app_mut().show_loaded_message(1, content);
    app.char('S');
    // Not the folder of whoever runs the tests.
    app.key(KeyCode::Tab);
    app.clear_field();
    app.type_text("~/Downloads");
    app.key(KeyCode::Tab);
    app.char('o');
    app.settle();
    let question = "'setup.exe' is a program. Open it anyway?";
    let lines = app.buffer_lines();
    assert_eq!(
        lines.iter().filter(|line| line.contains(question)).count(),
        1
    );
    assert_svg("question_over_dialog", &mut app);
    app.char('n');
    assert!(
        !app.buffer_lines()
            .iter()
            .any(|line| line.contains(question))
    );
}

// -- Composer --------------------------------------------------------------

/// A blank message: header fields, an empty body, the button row.
#[test]
fn compose_blank() {
    let mut app = inbox();
    app.char('c');
    assert_svg("compose_blank", &mut app);
}

/// Esc on a message with something in it asks before throwing it away.
#[test]
fn compose_asks_before_discarding() {
    let mut app = inbox();
    app.char('c');
    app.type_text("ada@example.com");

    app.key(KeyCode::Esc);
    assert_on_screen(&app, "Discard this message?");
    assert_on_screen(&app, "n  Keep writing");
    assert_svg("question_over_compose", &mut app);

    app.char('n');
    assert_on_screen(&app, "ada@example.com");
}

/// A reply quotes the message and fills in recipient and subject.
#[test]
fn compose_reply() {
    let mut app = inbox();
    app.char('r');
    assert_on_screen(&app, "billing@vendor.example");
    assert_svg("compose_reply", &mut app);
}

/// Reply-to-all keeps everyone else the message went to, in the Cc -- but not
/// the account's own address.
#[test]
fn compose_reply_all() {
    let mut app = inbox();
    app.char('a');
    assert_on_screen(&app, "Cc: accounts@example.com ");
    assert_svg("compose_reply_all", &mut app);
}

/// Reply-to-all to a message that copied a list configured for plain text: the
/// title says so, the body is shown as it will go out, and the line under the
/// buttons names the list that decided it.
#[test]
fn compose_reply_all_in_plain_text() {
    let mut app = inbox();
    app.app_mut().set_plain_text_lists(
        PlainTextLists::parse(&["accounts@example.com"]).expect("the entry parses"),
    );
    app.char('a');
    assert_on_screen(&app, "Reply All (Plain Text)");
    assert_on_screen(&app, "Plain text only, for accounts@example.com.");
    assert_svg("compose_reply_all_in_plain_text", &mut app);
}

/// A forward carries the attachments over and leaves the recipient to fill in.
#[test]
fn compose_forward() {
    let mut app = inbox();
    app.char('f');
    assert_on_screen(&app, "invoice-2026-0342.pdf");
    assert_svg("compose_forward", &mut app);
}

/// Enter on a message in Drafts reopens it in the composer rather than in the
/// viewer, recipient, subject and body as they were saved.
#[test]
fn compose_editing_a_draft() {
    let mut app = inbox();
    app.char('g');
    app.char('d');
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Editing draft.");
    assert_svg("compose_editing_a_draft", &mut app);
}

/// Typing into the header fields, with the caret in the subject line.
#[test]
fn compose_filled_in() {
    let mut app = inbox();
    app.char('c');
    app.type_text("anna@example.com");
    app.key(KeyCode::Tab); // Cc
    app.key(KeyCode::Tab); // Bcc
    app.key(KeyCode::Tab); // Subject
    app.type_text("Thursday works");
    assert_svg("compose_filled_in", &mut app);
}

/// Tab from the To field to the Attach button.  Stopping anywhere short of it
/// matters: Enter on the body hands the message to `$EDITOR`.
fn focus_attach_button(app: &mut TestApp) {
    for _ in 0..5 {
        app.key(KeyCode::Tab); // Cc, Bcc, Subject, body, Attach
    }
}

/// The prompt that asks for a path to attach.
#[test]
fn compose_attachment_prompt() {
    let mut app = inbox();
    app.char('c');
    focus_attach_button(&mut app);
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Path:");
    assert_svg("compose_attachment_prompt", &mut app);
}

/// While the backend has the message, the composer is read-only: no lit
/// button, no caret, and the status line counts the wait.
#[test]
fn compose_sending() {
    let mut app = inbox();
    app.char('c');
    app.type_text("anna@example.com");
    for _ in 0..9 {
        app.key(KeyCode::Tab); // Cc, Bcc, Subject, body, then five buttons
    }
    app.key_without_settling(KeyCode::Enter);
    assert_on_screen(&app, "please wait");
    assert_svg("compose_sending", &mut app);
    app.settle();
}

/// A file that was attached shows up in its own pane above the body, with the
/// size the message will grow by.
#[test]
fn compose_with_attachment() {
    // A real file, because attaching reads one: written under a temporary
    // directory whose name never reaches the screen, only the file's does.
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("meeting-notes.txt");
    let mut file = std::fs::File::create(&path).expect("create the attachment");
    file.write_all(b"Agenda:\n- release 0.3\n- snapshot tests\n")
        .expect("write the attachment");

    let mut app = inbox();
    app.char('c');
    focus_attach_button(&mut app);
    app.key(KeyCode::Enter);
    app.type_text(path.to_str().expect("utf-8 path"));
    app.key(KeyCode::Enter);

    assert_on_screen(&app, "meeting-notes.txt");
    assert_svg("compose_with_attachment", &mut app);
}

// -- Search ----------------------------------------------------------------

/// `/` opens the search line at the bottom, with the caret in it and the list
/// unfiltered until something is typed.
#[test]
fn search_input_opened() {
    let mut app = inbox();
    app.char('/');
    assert_on_screen(&app, "Find:");
    assert_on_screen(&app, "<^F>/<^L> same sender/list)");
    assert_svg("search_input_opened", &mut app);
}

/// Typing filters the list as it goes, still with the input focused.
#[test]
fn search_filters_while_typing() {
    let mut app = inbox();
    app.char('/');
    app.type_text("example.org");
    assert_svg("search_filters_while_typing", &mut app);
}

/// `Ctrl+F` takes the sender of the selected message for the query.
#[test]
fn search_for_the_same_sender() {
    let mut app = inbox();
    app.char('/');
    app.key_with(KeyCode::Char('f'), KeyModifiers::CONTROL);
    assert_on_screen(&app, "Find: from:billing@vendor.example");
    assert_svg("search_for_the_same_sender", &mut app);
}

/// An umlaut is one character but two bytes, and the line has to draw with the
/// caret anywhere in the query -- after one, or in the middle of the word.
#[test]
fn search_input_takes_umlauts() {
    let mut app = inbox();
    app.char('/');
    app.type_text("grüße");
    app.key(KeyCode::Left);
    app.key(KeyCode::Left);
    app.char('ö');
    assert_on_screen(&app, "Find: grüöße");

    app.key(KeyCode::Enter);
    assert_on_screen(&app, "grüöße");
}

/// Enter hands the list back the keyboard and the query moves into a panel in
/// the corner, which is what says the list is still filtered.
#[test]
fn search_results_confirmed() {
    let mut app = inbox();
    app.char('/');
    app.type_text("invoice");
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Showing results for:");
    assert_svg("search_results_confirmed", &mut app);
}

/// A query nothing matches empties the list rather than falling back to all of
/// it.
#[test]
fn search_without_matches() {
    let mut app = inbox();
    app.char('/');
    app.type_text("nothing matches this");
    app.key(KeyCode::Enter);
    assert_svg("search_without_matches", &mut app);
}

/// `Tab` has the server search, which finds what is only in the text.
#[test]
fn search_on_the_server() {
    let mut app = inbox();
    app.char('/');
    app.key(KeyCode::Tab);
    app.type_text("payable");
    assert_svg("search_on_the_server_typing", &mut app);

    app.key_without_settling(KeyCode::Enter);
    assert_on_screen(&app, "Searching the server");
    assert_svg("search_on_the_server_waiting", &mut app);

    app.settle();
    app.draw();
    assert_on_screen(&app, "Found on the server for:");
    assert_on_screen(&app, "Invoice 2026-0342");
    assert_svg("search_on_the_server_found", &mut app);

    app.click("Tab:Search all folders");
    app.click("Tab:Filter list");
    assert_on_screen(&app, "Showing results for:");
    app.click("Tab:Search server");
    assert_on_screen(&app, "Found on the server for:");
}

/// Once more, and the results of all folders take the place of the open one.
#[test]
fn search_all_folders() {
    let mut app = inbox();
    app.char('/');
    app.key(KeyCode::Tab);
    app.key(KeyCode::Tab);
    app.type_text("Thursday");
    assert_svg("search_all_folders_typing", &mut app);

    app.key_without_settling(KeyCode::Enter);
    assert_on_screen(&app, "Searching all folders for:");

    app.settle();
    app.draw();
    assert_on_screen(&app, "Found in all folders for:");
    assert_on_screen(&app, "Search: Thursday");
    assert_svg("search_all_folders_found", &mut app);

    app.click("Tab:Filter list");
    assert_on_screen(&app, "Showing results for:");
    app.click("Tab:Search server");
    app.click("Tab:Search all folders");
    assert_on_screen(&app, "Found in all folders for:");
    app.key(KeyCode::Esc);
    assert_on_screen(&app, "Personal • Inbox");
}

/// The list falls back to what it can find by itself, and says so.
#[test]
fn search_the_server_refuses() {
    let mut app = inbox();
    app.char('/');
    app.type_text("refuse");
    app.key(KeyCode::Enter);
    app.key(KeyCode::Tab);
    assert_on_screen(&app, "The server did not search for:");
    assert_on_screen(&app, "the server refuses");
    assert_svg("search_the_server_refuses", &mut app);
}

// -- Loading overlay -------------------------------------------------------

/// The cold start: the mailbox is empty because the backend has not answered
/// yet, and the overlay says so rather than showing an empty inbox.
#[test]
fn loading_overlay_connecting() {
    let (backend, gate) = FixtureBackend::blocking();
    let mut app = TestApp::starting(WIDTH, HEIGHT, vec![account("Personal", backend)]);
    assert_on_screen(&app, "Connecting to the mail server");
    assert_svg("loading_overlay_connecting", &mut app);

    // Let the load through so the worker thread is not left parked on the gate.
    gate.open();
    app.settle();
}

/// Headers arriving, with the count the overlay reports.
#[test]
fn loading_overlay_receiving() {
    let (backend, gate) = FixtureBackend::blocking();
    let mut app = TestApp::starting(WIDTH, HEIGHT, vec![account("Personal", backend)]);
    app.app_mut().set_load_phase(LoadPhase::Receiving {
        loaded: 40,
        total: 250,
    });
    app.draw();
    assert_on_screen(&app, "40 of 250 headers");
    assert_svg("loading_overlay_receiving", &mut app);

    gate.open();
    app.settle();
}

/// A load that failed keeps the overlay and puts the reason in it -- with an
/// empty list, it is the only place the whole sentence fits.
#[test]
fn loading_overlay_failed() {
    let mut app = TestApp::starting(
        WIDTH,
        HEIGHT,
        vec![account(
            "Personal",
            FixtureBackend::failing("login failed: the server rejected the app-specific password"),
        )],
    );
    app.settle();
    app.draw();
    assert_on_screen(&app, "Could not open this mailbox");
    assert_svg("loading_overlay_failed", &mut app);
}

// -- Choosers --------------------------------------------------------------

/// `g` lists the mailboxes and the key each is behind.
#[test]
fn mailbox_chooser() {
    let mut app = inbox();
    app.char('g');
    assert_on_screen(&app, "Go to");
    assert_svg("mailbox_chooser", &mut app);
}

/// `G` lists the configured accounts, marking the one being looked at.
#[test]
fn account_chooser() {
    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![
            account("Personal", FixtureBackend::new()),
            account("Work", FixtureBackend::new()),
            account("rob@fastmail.example", FixtureBackend::empty()),
        ],
    );
    app.char('G');
    assert_on_screen(&app, "(current)");
    assert_svg("account_chooser", &mut app);
}

/// Picking another account switches the list to its mailbox.
#[test]
fn account_switched() {
    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![
            account("Personal", FixtureBackend::new()),
            account("Work", FixtureBackend::empty()),
        ],
    );
    app.char('G');
    app.char('2');
    assert_on_screen(&app, "Work");
    assert_svg("account_switched", &mut app);
}

#[test]
fn messages_are_selected_and_opened_with_the_mouse() {
    let mut app = inbox();
    app.click("Lunch on Thursday?");
    assert!(app.app.message_view().is_none());
    app.click("Lunch on Thursday?");
    assert_on_screen(&app, "q:Close");
    assert_on_screen(&app, "Subject: Lunch on Thursday?");

    // The bar at the top does what it says.
    app.click("s:Star");
    app.click("q:Close");
    assert!(app.app.message_view().is_none());

    let right = MouseEventKind::Down(MouseButton::Right);
    app.mouse(right, "Invoice 2026-0342");
    assert_on_screen(&app, "Reply to all");
    app.click("Reply to all");
    assert_on_screen(&app, "Re: Invoice 2026-0342");
}

fn threaded_inbox() -> TestApp {
    let accounts = vec![account("Personal", FixtureBackend::threaded())];
    TestApp::new(WIDTH, HEIGHT, accounts)
}

#[test]
fn threads_in_the_message_list() {
    use crate::threads::ThreadSettings;

    let mut app = threaded_inbox();
    assert_svg("threads", &mut app);
    assert_mono_svg("mono_threads", &mut app);

    app.app.set_threads(ThreadSettings {
        folded: true,
        ..ThreadSettings::default()
    });
    assert_svg("threads_folded", &mut app);
    assert_on_screen(&app, "[+4] Re: Release plan");

    // A click finds the message in the row, whatever its place in the mailbox.
    app.app.set_threads(ThreadSettings::default());
    app.click("Lunch on Thursday?");
    app.click("Lunch on Thursday?");
    assert_on_screen(&app, "Subject: Lunch on Thursday?");
}

#[test]
fn the_map_shows_the_thread_around_a_message() {
    let mut app = threaded_inbox();
    app.click("├─>");
    app.click("├─>");
    assert_on_screen(&app, "Thread 2/5");
    assert_svg("thread_map", &mut app);
    assert_mono_svg("mono_thread_map", &mut app);

    assert_on_screen(&app, "+1 more┘");
    let text_row = |app: &TestApp| {
        let lines = app.buffer_lines();
        lines.iter().position(|line| line.contains("Are you free"))
    };
    let with_map = text_row(&app);

    app.click("mira.tomassi ");
    assert_on_screen(&app, "Thread 1/5");
    app.key(KeyCode::Char('q'));
    app.click("┌─>");
    app.click("┌─>");
    // It is in the corner and as high as the headers, however small.
    let lines = app.buffer_lines();
    assert!(lines[1].contains("Thread 1/2") && lines[1].ends_with('┐'));
    let last_header = lines.iter().position(|line| line.starts_with("Labels:"));
    let bottom = lines.iter().position(|line| line.ends_with('┘'));
    assert!(bottom.is_some());
    assert_eq!(bottom, last_header);
    app.char('q');
    app.click("Release plan");
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Thread 1/5");
    app.click("n:Next");
    assert_on_screen(&app, "Thread 2/5");

    // It only shows up where it does not cover the text.  The status bar has
    // the place in the thread then, and only then.
    assert!(!status_bar(&app).contains("Thread"));
    for (width, height) in [(60, HEIGHT), (WIDTH, 12)] {
        app.resize(width, height);
        assert!(!app.buffer_lines().join("\n").contains('┐'));
        assert!(status_bar(&app).contains("Thread 2/5"));
    }
    app.resize(WIDTH, HEIGHT);
    app.char('h');
    app.char('q');
    app.click("Lunch on Thursday?");
    app.click("Lunch on Thursday?");
    assert_on_screen(&app, "Subject: Lunch on Thursday?");
    assert!(!app.buffer_lines().join("\n").contains("Thread "));
    assert_eq!(text_row(&app), with_map, "the map takes no room of its own");
}

#[test]
fn the_map_floats_in_a_wide_window() {
    const WIDE: u16 = 110;
    let mut app = threaded_inbox();
    app.resize(WIDE, HEIGHT);
    app.click("├─>");
    app.click("├─>");
    let map_size = |app: &TestApp| {
        let lines = app.buffer_lines();
        let top = lines
            .iter()
            .find(|line| line.contains("Thread 2/"))
            .unwrap();
        let left = top.chars().position(|symbol| symbol == '┌').unwrap();
        let first = lines.iter().position(|line| line.ends_with("┐ ")).unwrap();
        let bottom = lines.iter().position(|line| line.ends_with("┘ ")).unwrap();
        (top.trim_end().chars().count() - left, first, bottom)
    };
    // The frame around all five, a row below the headers.
    let (_, first, bottom) = map_size(&app);
    assert_eq!((first, bottom), (8, 14));
    assert!(app.buffer_lines()[first - 2].starts_with("Labels:"));
    assert!(!app.buffer_lines().join("\n").contains(" more"));

    assert_svg("thread_map_floating", &mut app);

    // It fills what is free beside the text, up to a point.
    for (width, map_width) in [(108, 24), (110, 26), (124, 40), (150, 40)] {
        app.resize(width, HEIGHT);
        assert_eq!(map_size(&app).0, map_width);
    }
    // With any less, it is next to the headers.
    app.resize(107, HEIGHT);
    assert!(app.buffer_lines()[1].contains("Thread 2/5"));
    app.resize(WIDE, HEIGHT);

    // Headers that scroll along are not covered either.
    let view = app.app.message_view_mut().unwrap();
    view.content.headers = (0..20)
        .map(|number| (format!("X-Header-{number}"), "value".to_string()))
        .collect();
    app.char('h');
    let below_headers = |app: &TestApp| {
        let lines = app.buffer_lines();
        let last = lines.iter().rposition(|line| line.starts_with("X-Header-"));
        last.unwrap() + 1
    };
    assert_eq!(below_headers(&app), 21);
    assert_eq!(map_size(&app).1, 22);
    app.resize(WIDE, 24);
    assert!(!app.buffer_lines().join("\n").contains("Thread 2/5"));
    // Without room for a margin, it does without.
    app.key(KeyCode::Down);
    app.key(KeyCode::Down);
    assert_eq!(below_headers(&app), 19);
    assert_eq!(map_size(&app).1, 19);
    app.key(KeyCode::Down);
    assert_eq!(below_headers(&app), 18);
    assert_eq!(map_size(&app).1, 19);
    app.resize(WIDE, HEIGHT);
    app.char('h');

    // A long one takes what there is.
    let mut messages = vec![app.app.message_view().unwrap().message.clone()];
    for id in 200..240 {
        let mut next = messages.last().unwrap().clone();
        next.id = id;
        next.sender = "somebody.with.a.long.name@example.com".to_string();
        next.thread.ancestors.extend(next.thread.id.take());
        next.thread.id = Some(id.to_string());
        messages.push(next);
    }
    app.app.add_to_open_thread(messages);
    app.draw();
    assert_eq!(map_size(&app), (26, 8, usize::from(HEIGHT) - 2));
    assert_on_screen(&app, "somebody");
    assert_svg("thread_map_long", &mut app);

    // Not even a line without a place to break it gets covered.
    let view = app.app.message_view_mut().unwrap();
    view.unformatted = true;
    let part = &mut view.content.parts[0];
    part.content = "x".repeat(400).into_bytes();
    let content = view.content.clone();
    let id = view.message_id;
    app.app.show_loaded_message(id, content);
    app.app.message_view_mut().unwrap().unformatted = true;
    for width in [108, 110, 124, 150] {
        app.resize(width, HEIGHT);
        let lines = app.buffer_lines();
        assert!(lines.concat().matches('x').count() >= 400, "{width}");
        let map = lines.iter().filter(|line| line.contains('│'));
        for line in map {
            let before = line.split('│').next().unwrap();
            assert!(before.ends_with(' '), "{width}: {line}");
        }
    }
}

#[test]
fn the_lines_of_a_deep_map_meet() {
    let mut app = threaded_inbox();
    app.resize(110, HEIGHT);
    app.click("Lunch on Thursday?");
    app.click("Lunch on Thursday?");

    // Each sender with the place of the message that is answered.
    let thread = [
        ("Casey Brown", 0),
        ("Morgan Ellis", 1),
        ("Alex Lee", 2),
        ("Jamie Evans", 3),
        ("Casey Miller", 4),
        ("Taylor Chen", 5),
        ("Jamie Clark", 6),
        ("Drew Nolan", 4),
        ("Riley Novak", 4),
        ("Jordan Ellis", 9),
        ("Jamie Hall", 10),
        ("Casey King", 10),
    ];
    let mut messages = vec![app.app.message_view().unwrap().message.clone()];
    for (id, (sender, parent)) in (200..).zip(thread) {
        let mut next = messages[parent].clone();
        next.id = id;
        next.sender = format!("{sender} <somebody@example.com>");
        next.thread.ancestors.extend(next.thread.id.take());
        next.thread.id = Some(id.to_string());
        messages.push(next);
    }
    app.app.add_to_open_thread(messages);
    app.draw();
    assert_on_screen(&app, "Thread 1/13");
    for row in [
        "    ├>Casey M.",
        "    │└>Taylor C.",
        "    │ └>Jamie C.",
        "    ├>Drew N.",
        "    └>Riley N.",
        "     └>Jordan E.",
        "      ├>Jamie H.",
        "      └>Casey K.",
    ] {
        assert_on_screen(&app, &format!("│ {row}"));
    }
    assert_svg("thread_map_deep", &mut app);
}

#[test]
fn the_map_goes_beyond_the_open_folder() {
    let accounts = vec![account("Personal", FixtureBackend::with_whole_threads())];
    let mut app = TestApp::new(WIDTH, HEIGHT, accounts);
    app.click("├─>");
    app.click("├─>");
    assert_on_screen(&app, "Thread 2/7");
    assert_svg("whole_thread_map", &mut app);

    app.char('n');
    assert_on_screen(&app, "From:    rob@example.com");
    assert_on_screen(&app, "Thread 3/7");
    assert_on_screen(&app, "Not listed in Inbox, read only");
    let bar = app.buffer_lines()[0].clone();
    assert!(!bar.contains("Star") && !bar.contains("Archive"), "{bar}");

    // Nothing is done to a message that is not in the list.
    for key in ['s', '+', 'd', 'y', 'm', '!'] {
        app.char(key);
        assert!(!app.buffer_lines()[0].contains("$:Commit"), "{key}");
        assert_on_screen(&app, "not listed in Inbox");
        assert_on_screen(&app, "Thread 3/7");
    }
    app.char('n');
    assert_on_screen(&app, "Thread 4/7");
    app.char('p');
    assert_on_screen(&app, "Thread 3/7");

    app.char('r');
    assert_on_screen(&app, "Re: Release plan");
    assert!(app.app.message_view().is_none());
}

#[test]
fn the_map_can_be_turned_off() {
    use crate::threads::ThreadSettings;

    let accounts = vec![account("Personal", FixtureBackend::with_whole_threads())];
    let mut app = TestApp::new(WIDTH, HEIGHT, accounts);
    app.click("├─>");
    app.click("├─>");
    assert_on_screen(&app, "Thread 2/7");

    app.app.set_threads(ThreadSettings {
        map: false,
        ..ThreadSettings::default()
    });
    for width in [WIDTH, 150] {
        app.resize(width, HEIGHT);
        assert!(!app.buffer_lines().concat().contains("Thread 2/7"));
    }

    // The keys still go through all of the thread.
    app.char('n');
    assert_on_screen(&app, "From:    rob@example.com");
    assert_on_screen(&app, "Not listed in Inbox, read only");
    app.char('p');
    assert_on_screen(&app, "From:    anna@example.com");
}

#[test]
fn the_map_is_as_high_as_wrapped_headers() {
    use crate::model::{EncryptionState, SecurityInfo};

    let mut app = threaded_inbox();
    app.click("├─>");
    app.click("├─>");
    let view = app.app.message_view_mut().unwrap();
    let reason = "none of the secret keys in the keyring is one of its recipients";
    view.content.security = Some(SecurityInfo {
        encryption: Some(EncryptionState::Failed(reason.to_string())),
        signatures: Vec::new(),
    });
    app.draw();

    // The verdict only wraps next to the map.
    let lines = app.buffer_lines();
    let verdict = lines.iter().position(|line| line.starts_with("OpenPGP:"));
    let bottom = lines.iter().position(|line| line.ends_with('┘'));
    assert_eq!(bottom, verdict.map(|row| row + 1), "{}", lines.join("\n"));
}

#[test]
fn a_deep_thread_leaves_room_for_the_subject() {
    let mut app = threaded_inbox();
    app.resize(56, 12);
    assert_on_screen(&app, "…");
    assert_on_screen(&app, "Release");
}

#[test]
fn a_click_beside_a_menu_closes_it() {
    let mut app = inbox();
    app.char('.');
    app.click("^Q:Quit");
    assert!(app.app.action_menu().is_none());
    assert!(!app.app.should_quit());
    assert!(app.app.question().is_none());

    app.click("g:GoToMailbox");
    app.click("Drafts");
    assert_on_screen(&app, "Drafts —");
}

#[test]
fn the_wheel_scrolls_the_list_and_the_message() {
    let mut app = inbox();
    app.resize(100, 7);
    app.key(KeyCode::Home);
    app.mouse(MouseEventKind::ScrollDown, "^Q");
    assert_eq!(app.app.inbox_scroll_top(), 3);
    assert_eq!(app.app.inbox_selected(), Some(3), "it stays in sight");
    app.mouse(MouseEventKind::ScrollUp, "^Q");
    assert_eq!(app.app.inbox_scroll_top(), 0);
    assert_eq!(app.app.inbox_selected(), Some(3));

    app.key(KeyCode::End);
    app.key(KeyCode::Enter);
    app.mouse(MouseEventKind::ScrollDown, "q:Close");
    let scroll = app.app.message_view().expect("an open message").scroll;
    assert_eq!(scroll, 3);
}

#[test]
fn a_message_is_written_with_the_mouse() {
    let mut app = inbox();
    app.click("c:Compose");
    app.click("Subject:");
    app.type_text("Hllo");
    app.click("Cc:");
    app.click("llo");
    app.char('e');
    assert_on_screen(&app, "Subject: Hello");

    app.click("[Attach file...]");
    assert_on_screen(&app, "Path:");
    // What is under the prompt is out of reach.
    app.click("[Cancel]");
    assert_on_screen(&app, "Path:");
    app.click("Esc:Cancel");
    // The dialog's own hint comes first on the screen, but not this time.
    assert!(app.app.compose_state().is_some());

    app.click("[Cancel]");
    let question = app.app.question();
    assert!(question.is_some());
    // Not an answer.
    app.click("[Send]");
    assert_eq!(app.app.question(), question);
    app.click("Keep writing");
    assert!(app.app.question().is_none());
    assert!(app.app.compose_state().is_some());
    app.click("[Cancel]");
    app.click("y  Discard");
    assert!(app.app.compose_state().is_none());
}

#[test]
fn quitting_with_scheduled_actions_asks_in_a_menu() {
    let mut app = inbox();
    app.char('d');
    app.key_with(KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert_on_screen(&app, "Quit without applying 1 scheduled action(s)?");
    assert_on_screen(&app, "y  Quit");
    assert_on_screen(&app, "n  Stay");
    assert_svg("question", &mut app);
    assert_mono_svg("mono_question", &mut app);

    app.click("n  Stay");
    assert!(app.app.question().is_none());
    assert!(!app.app.should_quit());

    // However small the window is, the answers are there.
    for (width, height) in [(24, 8), (12, 6), (3, 2), (1, 1)] {
        app.resize(width, height);
        app.key_with(KeyCode::Char('q'), KeyModifiers::CONTROL);
        if width >= 12 {
            assert_on_screen(&app, "y  Quit");
            assert_on_screen(&app, "n  Stay");
        }
        app.char('n');
    }
}

/// Going elsewhere from an open message asks as visibly as from the list.
#[test]
fn leaving_scheduled_actions_behind_asks_in_a_menu() {
    let mut app = inbox();
    app.char('d');
    app.key(KeyCode::Enter);
    app.char('g');
    app.char('t');
    assert_on_screen(&app, "1 scheduled action(s). Apply now?");
    assert_on_screen(&app, "Esc  Cancel");
    assert_svg("question_before_leaving", &mut app);

    // Neither another key nor a click beside it decides anything.
    app.char('x');
    app.click("q:Close");
    assert!(app.app.question().is_some());
    app.click("Esc  Cancel");
    assert!(app.app.question().is_none());
    assert!(app.app.message_view().is_some());
}

/// What went wrong is told where questions are asked.
#[test]
fn failures_are_told_in_a_menu() {
    let reason = "Could not connect to smtp.example.com: connection timed out";
    let backend = FixtureBackend::refusing(reason);
    let mut app = TestApp::new(WIDTH, HEIGHT, vec![account("Personal", backend)]);
    app.char('d');
    app.key(KeyCode::Enter);
    app.char('$');
    assert_on_screen(&app, "Failed to apply 1 action(s):");
    assert_on_screen(&app, "Esc  Keep scheduled");
    assert_svg("failed_actions", &mut app);
    app.click("Esc  Keep scheduled");
    assert!(app.app.question().is_none());
    app.key(KeyCode::Esc);

    app.char('c');
    app.type_text("ada@example.com");
    app.click("[Send]");
    assert_on_screen(&app, "r    Try again");
    assert_svg("failed_send", &mut app);
    app.click("r    Try again");
    assert_on_screen(&app, "r    Try again");
    app.click("Esc  Keep editing");
    assert!(app.app.question().is_none());
    assert_on_screen(&app, "ada@example.com");
}

/// `.` shows what there is to do, in the list and in a message.
#[test]
fn action_menu() {
    let mut app = inbox();
    app.char('.');
    app.key(KeyCode::Down);
    assert_on_screen(&app, "Reply to all");
    assert_svg("action_menu_list", &mut app);

    app.key(KeyCode::Esc);
    app.key(KeyCode::Enter);
    app.char('.');
    assert_on_screen(&app, "Show raw HTML");
    assert_svg("action_menu_message", &mut app);
}

/// People from the loaded messages are suggested under the field.
#[test]
fn compose_with_suggested_recipients() {
    let mut app = inbox();
    app.char('c');
    app.type_text("s");
    app.key(KeyCode::Down);
    app.key(KeyCode::Down);
    assert_on_screen(&app, " security@bank.example");
    assert_svg("compose_suggestions", &mut app);
}

/// `g f` lists every folder of the account: the standard ones first, then
/// the account's own by name, with the open one marked.
#[test]
fn folder_picker() {
    let mut app = inbox();
    app.char('g');
    app.char('f');
    assert_on_screen(&app, "Go to folder");
    assert_on_screen(&app, "Inbox (current)");
    assert_svg("folder_picker", &mut app);
}

/// Typing narrows the list as it goes, whichever part of the name matches.
#[test]
fn folder_picker_filtered() {
    let mut app = inbox();
    app.char('g');
    app.char('f');
    app.type_text("proj");
    app.key(KeyCode::Down);
    assert_on_screen(&app, "Projects/Elma");
    assert!(
        !app.buffer_lines()
            .iter()
            .any(|line| line.contains("Receipts")),
        "a folder the query does not match is filtered out"
    );
    assert_svg("folder_picker_filtered", &mut app);
}

/// Enter opens the highlighted folder like any other mailbox.
#[test]
fn folder_opened_from_picker() {
    let mut app = inbox();
    app.char('g');
    app.char('f');
    app.type_text("rec");
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Your receipt for March");
    assert!(
        !app.buffer_lines()
            .iter()
            .any(|line| line.contains("Go to folder")),
        "the picker closes once a folder is chosen"
    );
    assert_svg("folder_opened_from_picker", &mut app);
}

/// `m` picks from the same list, less the places nothing can be moved to.
#[test]
fn move_to_folder() {
    let mut app = inbox();
    app.char('m');
    assert_on_screen(&app, "Move to folder");
    assert!(
        !app.buffer_lines()
            .iter()
            .any(|line| line.contains("Starred") || line.contains("(current)")),
        "only folders a message can be moved to are listed"
    );
    assert_svg("move_to_folder", &mut app);

    app.type_text("rec");
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "1 scheduled action");
    assert_on_screen(&app, "Will be moved to Receipts.");
    assert_svg("moved_to_folder", &mut app);
}

/// `l` lists the labels there are, with those of the message checked.
#[test]
fn labels() {
    let mut app = inbox();
    app.char('l');
    assert_on_screen(&app, "Labels");
    assert_on_screen(&app, "[ ] Receipts");
    app.type_text("rec");
    app.key(KeyCode::Tab);
    assert_on_screen(&app, "[x] Receipts");
    app.clear_field();
    assert_svg("labels", &mut app);

    // A click does what Tab does.
    app.click("Projects/Elma");
    assert_on_screen(&app, "[x] Projects/Elma");
    app.click("Projects/Elma");
    assert_on_screen(&app, "[ ] Projects/Elma");

    app.key(KeyCode::Esc);
    assert_on_screen(&app, "[3 labels]");
}

/// What is typed can be made a label, if there is none of that name.
#[test]
fn new_label() {
    let mut app = inbox();
    app.char('l');
    app.type_text("Projects/New");
    assert_on_screen(&app, "Create \"Projects/New\"");
    app.clear_field();
    app.type_text("proj");
    app.key(KeyCode::Down);
    app.key(KeyCode::Down);
    assert_on_screen(&app, "Create \"proj\"");
    assert_svg("new_label", &mut app);

    app.click("Create \"proj\"");
    assert_on_screen(&app, "[x] proj");
    assert_on_screen(&app, "Added proj.");
}

/// They are changed in the open message just the same.
#[test]
fn labels_of_an_open_message() {
    let mut app = message_view();
    app.char('l');
    app.type_text("rec");
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Added Receipts.");
    let lines = app.buffer_lines();
    let labels = lines.iter().find(|line| line.starts_with("Labels:"));
    assert!(labels.is_some_and(|line| line.contains("Receipts")));
}

// -- Help ------------------------------------------------------------------

/// `?` lists the keys of the view it is pressed in, and gives the view back
/// as it was.
#[test]
fn help_for_the_message_list() {
    let mut app = inbox();
    let before = app.buffer_lines();
    app.char('?');
    assert_on_screen(&app, "Keys in the message list");
    assert_svg("help_message_list", &mut app);

    app.key(KeyCode::End);
    assert_on_screen(&app, "Quit");
    let end = app.buffer_lines();
    app.key(KeyCode::Down);
    assert_eq!(app.buffer_lines(), end, "there is nothing below the end");

    // Not a key of the list while the help is up.
    app.char('d');
    app.key(KeyCode::Esc);
    assert_eq!(app.buffer_lines(), before);
}

#[test]
fn help_for_an_open_message() {
    let mut app = message_view();
    app.char('?');
    assert_on_screen(&app, "Keys in a message");
    assert_svg("help_message_view", &mut app);
    app.char('?');
    assert_on_screen(&app, "Invoice 2026-0342");
}

/// A question mark is text in a field, where F1 takes its place.
#[test]
fn help_while_composing() {
    let mut app = inbox();
    app.char('c');
    app.char('?');
    assert_on_screen(&app, "To: ?");
    app.key(KeyCode::F(1));
    assert_on_screen(&app, "Keys while composing");
    assert_svg("help_compose", &mut app);
    app.key(KeyCode::Esc);
    assert_on_screen(&app, "To: ?");
}

/// The help still opens on a terminal it does not fit on.
#[test]
fn help_on_a_small_terminal() {
    for (width, height) in [(30, 8), (12, 3), (1, 1)] {
        let mut app = TestApp::inbox(width, height);
        app.char('?');
        app.key(KeyCode::PageDown);
        app.key(KeyCode::Esc);
    }
}

// -- Without colour --------------------------------------------------------

/// The list as `--color=never` would have it: the bars in reverse video, the
/// unread messages bold, the archived one in italics, the deleted one struck
/// through, and the labels told apart by which of them is a chip.
#[test]
fn mono_message_list() {
    let mut app = inbox();
    assert_mono_svg("mono_message_list", &mut app);
}

/// The bars with something on them: a mailbox still arriving puts the
/// read-progress indicator in the corner of a bar that is itself reverse video.
#[test]
fn mono_message_list_while_backfilling() {
    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![account(
            "Personal",
            FixtureBackend::backfilling(MailboxKind::Inbox, 18),
        )],
    );
    assert_on_screen(&app, "Loading message...");
    assert_mono_svg("mono_message_list_while_backfilling", &mut app);
}

/// Two popups, one on top of the other, without a colour between them: the
/// prompt taking keys is framed in heavy lines and the dialog underneath it
/// goes faint, name, fields, buttons and all.
#[test]
fn mono_compose_under_a_prompt() {
    let mut app = inbox();
    app.char('c');
    focus_attach_button(&mut app);
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Path:");
    assert_mono_svg("mono_compose_under_a_prompt", &mut app);
}

/// A search still in force, reported by a popup that has no keys: faint, in a
/// light frame, over a list that has them.
#[test]
fn mono_search_results() {
    let mut app = inbox();
    app.char('/');
    app.type_text("invoice");
    app.key(KeyCode::Enter);
    assert_on_screen(&app, "Showing results for:");
    assert_mono_svg("mono_search_results", &mut app);
}

/// A dialog with everything in it: a name, a field with the caret in it, a
/// list with a selection, and the keys along the bottom of the frame.
#[test]
fn mono_save_attachment_dialog() {
    let mut app = message_view();
    app.key_with(KeyCode::Char('S'), KeyModifiers::SHIFT);
    app.key(KeyCode::Tab); // onto the folder field
    app.clear_field();
    app.type_text("/home/rob/Downloads");
    assert_mono_svg("mono_save_attachment_dialog_folder_focused", &mut app);

    app.key(KeyCode::Tab); // back onto the list
    assert_mono_svg("mono_save_attachment_dialog", &mut app);
}

/// Not one colour anywhere in the interface, in any state of it.
///
/// The palette module holds itself to this, but it can only speak for the
/// styles it hands out: a call site that named a colour of its own would slip
/// past it, and would then be drawn against a terminal whose own two colours
/// the client has deliberately not asked about.
#[test]
fn nothing_in_the_monochrome_theme_names_a_colour() {
    let mut app = inbox();
    assert_colourless(&mut app, "the message list");

    app.char('g');
    assert_colourless(&mut app, "the mailbox chooser");
    app.key(KeyCode::Esc);

    app.char('/');
    app.type_text("invoice");
    assert_colourless(&mut app, "the search prompt");
    app.key(KeyCode::Enter);
    assert_colourless(&mut app, "a filtered list");
    app.key(KeyCode::Esc);

    app.char('c');
    focus_attach_button(&mut app);
    app.key(KeyCode::Enter);
    assert_colourless(&mut app, "the composer under a prompt");
    app.key(KeyCode::Esc);
    app.key(KeyCode::Esc);

    let mut app = message_view();
    assert_colourless(&mut app, "the message viewer");
    app.key_with(KeyCode::Char('S'), KeyModifiers::SHIFT);
    assert_colourless(&mut app, "the save dialog");

    // A load that failed and one still running: between them they cover the
    // error colour and the progress indicator.
    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![account(
            "Personal",
            FixtureBackend::failing("connection refused"),
        )],
    );
    assert_colourless(&mut app, "a failed load");

    let mut app = TestApp::new(
        WIDTH,
        HEIGHT,
        vec![account(
            "Personal",
            FixtureBackend::backfilling(MailboxKind::Inbox, 18),
        )],
    );
    assert_colourless(&mut app, "a mailbox still arriving");
}

/// Draw the current state in the monochrome palette and check that every cell
/// leaves its colours to the terminal.
fn assert_colourless(app: &mut TestApp, what: &str) {
    use ratatui::style::Color;

    app.draw_in(ui::ThemeKind::Mono.into());
    for cell in app.buffer().content() {
        for (role, colour) in [("foreground", cell.fg), ("background", cell.bg)] {
            assert_eq!(
                colour,
                Color::Reset,
                "{what}: {:?} asks for a {role} of {colour:?}",
                cell.symbol()
            );
        }
    }
}

// -- OpenPGP -----------------------------------------------------------------

/// A verdict on a signed and encrypted message sits under its headers, with
/// a mark that reads without colour as well as with it.
#[test]
fn message_view_signed_and_encrypted() {
    use crate::model::{EncryptionState, SecurityInfo, SignatureState, SignatureVerdict};

    let mut app = message_view();
    let view = app.app_mut().message_view_mut().expect("a message is open");
    view.content.security = Some(SecurityInfo {
        encryption: Some(EncryptionState::Decrypted),
        signatures: vec![SignatureState {
            verdict: SignatureVerdict::Good,
            signer: Some("Vendor Billing <billing@vendor.example>".to_string()),
            key: "0123456789ABCDEF0123456789ABCDEF01234567".to_string(),
            matches_sender: true,
        }],
    });
    app.draw();
    assert_on_screen(
        &app,
        "OpenPGP: ✔ Encrypted; Good signature from Vendor Billing <billing@vendor.example>",
    );
    assert_svg("message_view_signed_and_encrypted", &mut app);

    // A signature that does not hold up is the alarming kind.
    let view = app.app_mut().message_view_mut().expect("a message is open");
    view.content.security = Some(SecurityInfo {
        encryption: None,
        signatures: vec![SignatureState {
            verdict: SignatureVerdict::Bad("signature: invalid signed hash value".to_string()),
            signer: Some("Vendor Billing <billing@vendor.example>".to_string()),
            key: "0123456789ABCDEF0123456789ABCDEF01234567".to_string(),
            matches_sender: true,
        }],
    });
    app.draw();
    assert_on_screen(&app, "OpenPGP: ✘ BAD signature by Vendor Billing");
    assert_svg("message_view_bad_signature", &mut app);
}

/// With OpenPGP available, compose grows a row of switches under the subject,
/// reached with Tab and flipped with Space.
#[test]
fn compose_with_pgp() {
    use crate::app::PgpChoice;

    let mut app = inbox();
    app.char('c');
    app.app_mut()
        .compose_state_mut()
        .expect("compose is open")
        .offer_pgp(PgpChoice {
            sign: true,
            encrypt: false,
        });
    app.draw();
    assert_on_screen(&app, "PGP: [x] Sign  [ ] Encrypt");

    // To, Cc, Bcc, Subject, then the switches.
    for _ in 0..5 {
        app.key(KeyCode::Tab);
    }
    app.char(' ');
    assert_on_screen(&app, "PGP: [x] Sign  [x] Encrypt");
    assert_on_screen(&app, "Encryption on.");
    assert_svg("compose_with_pgp", &mut app);
}

/// A worker that needs a passphrase gets it from a prompt over whatever is on
/// screen, which shows how much has been typed and nothing of what.
#[test]
fn passphrase_prompt() {
    use crate::openpgp::prompt::{PassphraseRequest, PassphraseSource, channel};

    let mut app = message_view();
    let (mut asker, prompts) = channel();
    app.app_mut().listen_for_passphrases(prompts);
    let worker = std::thread::spawn(move || {
        asker.passphrase(&PassphraseRequest {
            description: "Unlock your OpenPGP key (held by gpg-agent)".to_string(),
            retry: true,
        })
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.app_mut().passphrase_prompt().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the prompt never came"
        );
        app.settle();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    app.type_text("hunter2");
    assert_on_screen(&app, "Passphrase: •••••••");
    assert!(
        !app.buffer_lines()
            .iter()
            .any(|line| line.contains("hunter2")),
        "the passphrase is never drawn"
    );
    assert_svg("passphrase_prompt", &mut app);

    app.key(KeyCode::Enter);
    let answer = worker.join().expect("the worker finishes");
    assert_eq!(answer.as_deref().map(String::as_str), Some("hunter2"));
    assert!(app.app_mut().passphrase_prompt().is_none());
}
