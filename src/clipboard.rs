//! The clipboard of the computer the user sits at.
//!
//! The terminal is asked with an `OSC 52` escape sequence, which also works
//! over SSH.  Not every terminal knows it, and none says whether it does, so
//! the programs the system has for the purpose get the text as well.

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use std::{
    env,
    io::{self, Write},
    process::{Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};

/// How long one of those programs may take.
const TIMEOUT: Duration = Duration::from_secs(3);

/// Copies a text, and says later on whether it is known to have worked.
pub(crate) type Clipboard = Box<dyn Fn(String) -> io::Result<Receiver<bool>>>;

pub(crate) fn copy(text: String) -> io::Result<Receiver<bool>> {
    let mut terminal = io::stdout().lock();
    terminal.write_all(osc52(&text).as_bytes())?;
    terminal.flush()?;

    let programs = programs(|name| env::var_os(name).is_some_and(|value| !value.is_empty()));
    let (sender, receiver) = channel();
    thread::spawn(move || {
        let is_copied = programs.iter().any(|program| hand_to(program, &text));
        let _ = sender.send(is_copied);
    });
    Ok(receiver)
}

fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", BASE64.encode(text))
}

/// What to try, best first, given which environment variables are set.
fn programs(is_set: impl Fn(&str) -> bool) -> Vec<&'static [&'static str]> {
    let mut programs: Vec<&[&str]> = Vec::new();
    // On the other end of an SSH connection, these would fill a clipboard
    // nobody is looking at.
    if !is_set("SSH_CONNECTION") && !is_set("SSH_TTY") {
        if cfg!(target_os = "macos") {
            programs.push(&["pbcopy"]);
        }
        if is_set("WAYLAND_DISPLAY") {
            programs.push(&["wl-copy", "--type", "text/plain;charset=utf-8"]);
        }
        if is_set("DISPLAY") {
            programs.push(&["xclip", "-selection", "clipboard"]);
            programs.push(&["xsel", "--clipboard", "--input"]);
        }
    }
    // By default, tmux keeps the escape sequence from the terminal.  This has
    // it send one of its own.
    if is_set("TMUX") {
        programs.push(&["tmux", "load-buffer", "-w", "-"]);
    }
    programs
}

/// Whether the program is there and has taken the text.
fn hand_to(program: &[&str], text: &str) -> bool {
    let Some((name, args)) = program.split_first() else {
        return false;
    };
    let child = Command::new(name)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let text = text.to_string();
        thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
    }
    let started = Instant::now();
    while started.elapsed() < TIMEOUT {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return false,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_terminal_gets_the_text_encoded() {
        assert_eq!(osc52("Grüße\x1b"), "\x1b]52;c;R3LDvMOfZRs=\x07");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn only_programs_that_reach_the_user_are_tried() {
        let names = |set: &[&str]| -> Vec<&str> {
            programs(|name| set.contains(&name))
                .iter()
                .map(|program| program[0])
                .collect()
        };
        assert_eq!(names(&[]), [""; 0]);
        assert_eq!(
            names(&["DISPLAY", "WAYLAND_DISPLAY", "TMUX"]),
            ["wl-copy", "xclip", "xsel", "tmux"]
        );
        assert_eq!(names(&["DISPLAY", "SSH_CONNECTION", "TMUX"]), ["tmux"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_has_to_be_there_and_to_succeed() {
        assert!(hand_to(&["sh", "-c", "test \"$(cat)\" = text"], "text"));
        assert!(!hand_to(&["sh", "-c", "exit 1"], "text"));
        assert!(!hand_to(&["elma-has-no-such-program"], "text"));
    }
}
