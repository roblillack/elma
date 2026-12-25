//! Commands of the user's, run by the system's shell.

use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

/// How much of what a command prints is kept.
const MAX_OUTPUT: u64 = 1024 * 1024;

/// How often to check on a running command.
const CHECK_INTERVAL: Duration = Duration::from_millis(20);

/// How long a command has to clean up after it was told to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// `command`, to be run by the system's shell, so that it can hold a pipe or
/// a variable.
#[cfg(not(windows))]
pub(crate) fn command(command: &str) -> Command {
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(command);
    shell
}

/// `command`, to be run by the system's shell, so that it can hold a pipe or
/// a variable.
///
/// `cmd` does not undo the escaping Rust applies to arguments.  It is given
/// the command as written, in the pair of quotes `/S` makes it strip.
#[cfg(windows)]
pub(crate) fn command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;

    let mut shell = Command::new("cmd");
    shell
        .args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{command}\""));
    shell
}

/// What came of a command.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// What it printed, to standard output and standard error alike, as text
    /// that is safe to show.
    pub(crate) output: String,
    /// How it ended: `Exit status 0`.
    pub(crate) status: String,
    pub(crate) success: bool,
}

/// Run `source` with `input` as its standard input, and wait for it to end or
/// for `stop` to be set.
///
/// The screen and the keyboard stay with Elma: the command gets no terminal.
pub(crate) fn pipe(source: &str, input: Vec<u8>, stop: &AtomicBool) -> Result<Outcome> {
    // A file, rather than pipes: it has everything in the order it was
    // printed, and there is no waiting for a program left in the background
    // that holds on to it.
    let output = NamedTempFile::new().context("cannot create a temporary file")?;
    let stdout = output.reopen()?;
    let stderr = stdout.try_clone()?;
    let mut shell = command(source);
    shell.stdin(Stdio::piped()).stdout(stdout).stderr(stderr);
    detach(&mut shell);
    let mut child = shell.spawn().context("cannot start the shell")?;

    if let Some(mut stdin) = child.stdin.take() {
        // A command does not have to read all of its input, or any.
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stop.load(Ordering::Relaxed) {
            break end(&mut child)?;
        }
        thread::sleep(CHECK_INTERVAL);
    };
    Ok(Outcome {
        output: read_output(output.reopen()?)?,
        status: describe(status),
        success: status.success(),
    })
}

/// Take the terminal away from the command, which would draw over Elma and
/// compete for its keys, and put it in a process group of its own.
#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: `setsid` is async-signal-safe and touches no memory.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
}

#[cfg(not(unix))]
fn detach(_command: &mut Command) {}

/// End a command that is still running, with everything it has started.
#[cfg(unix)]
fn end(child: &mut Child) -> std::io::Result<ExitStatus> {
    let group = -(child.id() as libc::pid_t);
    // SAFETY: the child has not been waited for, so the group is still its own.
    unsafe { libc::kill(group, libc::SIGTERM) };
    let started = Instant::now();
    while started.elapsed() < STOP_TIMEOUT {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        thread::sleep(CHECK_INTERVAL);
    }
    // SAFETY: as above.
    unsafe { libc::kill(group, libc::SIGKILL) };
    child.wait()
}

#[cfg(not(unix))]
fn end(child: &mut Child) -> std::io::Result<ExitStatus> {
    child.kill()?;
    child.wait()
}

fn describe(status: ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return format!("Ended by signal {signal}");
    }
    match status.code() {
        Some(code) => format!("Exit status {code}"),
        None => status.to_string(),
    }
}

fn read_output(file: File) -> Result<String> {
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_OUTPUT)
        .read_to_end(&mut bytes)
        .context("cannot read the output")?;
    let mut output = printable(&String::from_utf8_lossy(&bytes));
    if file.metadata()?.len() > MAX_OUTPUT {
        output.push_str("\n[The rest of the output is not shown]");
    }
    Ok(output)
}

/// `text` without anything a terminal would act on, as it would look once all
/// of it was printed.
fn printable(text: &str) -> String {
    let lines = text.lines().map(|line| {
        // Progress is shown by writing over the same line.
        let line = line.trim_end_matches('\r');
        let line = line.rsplit('\r').next().unwrap_or_default();
        without_escapes(line)
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn without_escapes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    chars.find(|ch| ('\x40'..='\x7e').contains(ch));
                }
                // A title or a link, up to a bell or `ESC \`.
                Some(']') => {
                    if chars.find(|ch| matches!(ch, '\x07' | '\x1b')) == Some('\x1b') {
                        chars.next();
                    }
                }
                Some(' '..='/') => {
                    chars.next();
                }
                _ => {}
            },
            '\t' => out.push(ch),
            _ if ch.is_control() => {}
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_shown_without_what_a_terminal_would_act_on() {
        for (printed, shown) in [
            ("one\ntwo\n", "one\ntwo"),
            ("one\r\ntwo", "one\ntwo"),
            ("10%\r50%\r100%\n", "100%"),
            ("\x1b[1;31mred\x1b[0m \x1b(Bend", "red end"),
            (
                "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x07.",
                "link.",
            ),
            ("a\x07b\tc", "ab\tc"),
            ("\x1b[", ""),
        ] {
            assert_eq!(printable(printed), shown, "{printed:?}");
        }
    }

    #[cfg(unix)]
    mod on_unix {
        use super::*;
        use std::sync::Arc;

        fn run(source: &str, input: &[u8]) -> Outcome {
            pipe(source, input.to_vec(), &AtomicBool::new(false)).expect("the command to run")
        }

        #[test]
        fn a_command_gets_the_input_as_it_is() {
            let outcome = run("od -An -c | tr -d ' \\n'", b"a\r\n\0\xff");
            assert_eq!(outcome.output, "a\\r\\n\\0377");
            assert!(outcome.success);
            assert_eq!(outcome.status, "Exit status 0");
        }

        #[test]
        fn output_and_errors_come_in_the_order_they_were_printed() {
            let outcome = run("echo one; echo two >&2; echo three; exit 3", b"");
            assert_eq!(outcome.output, "one\ntwo\nthree");
            assert!(!outcome.success);
            assert_eq!(outcome.status, "Exit status 3");
        }

        /// More than fits into the buffer of a pipe.
        #[test]
        fn input_does_not_have_to_be_read() {
            assert!(run("exec true", &vec![b'x'; 1 << 20]).success);
        }

        #[test]
        fn a_command_has_no_terminal() {
            assert!(!run("exec < /dev/tty", b"").success);
        }

        #[test]
        fn a_program_in_the_background_is_not_waited_for() {
            let started = Instant::now();
            assert_eq!(run("sleep 20 & echo $!", b"").status, "Exit status 0");
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[test]
        fn a_command_can_be_stopped_with_all_it_started() {
            let stop = Arc::new(AtomicBool::new(false));
            let setter = Arc::clone(&stop);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                setter.store(true, Ordering::Relaxed);
            });
            let started = Instant::now();
            let outcome = pipe("sleep 20 | sleep 20", Vec::new(), &stop).unwrap();
            assert!(started.elapsed() < Duration::from_secs(10));
            assert_eq!(outcome.status, "Ended by signal 15");
        }
    }
}
