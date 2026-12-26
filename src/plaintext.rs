//! Reads what plain text messages mark up by convention: quotes, signatures, and
//! patches.
//!
//! Every line is a number of quote marks with some content behind them.  What the
//! content is depends on the lines before it at the same quote level, as someone
//! may have answered in between.

use crate::app::expand_tabs;
use crate::ui::Theme;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

/// The line above a signature (RFC 3676, section 4.3).
const SIGNATURE_START: &str = "-- ";

/// The lines `git diff` and others put between the start of a file and its hunks.
const FILE_HEADERS: [&str; 16] = [
    "--- ",
    "+++ ",
    "index ",
    "old mode ",
    "new mode ",
    "new file mode ",
    "deleted file mode ",
    "similarity index ",
    "dissimilarity index ",
    "rename from ",
    "rename to ",
    "copy from ",
    "copy to ",
    "Binary files ",
    "GIT binary patch",
    "=======",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Signature,
    /// Which file the changes below are for.
    FileHeader,
    /// Which lines the changes below are for.
    HunkHeader,
    Added,
    Removed,
    /// Anything else within a hunk.
    Context,
}

/// A line without its quote marks.
#[derive(Clone, Copy)]
struct Quoted<'a> {
    depth: usize,
    /// The length of the quote marks, including the space after each.
    marks: usize,
    /// What follows the space after the last mark.
    content: &'a str,
    /// What follows the last mark itself.
    unpadded: &'a str,
}

impl<'a> Quoted<'a> {
    fn new(line: &'a str) -> Self {
        let mut depth = 0;
        let mut content = line;
        let mut unpadded = line;
        while let Some(rest) = content.strip_prefix('>') {
            depth += 1;
            unpadded = rest;
            content = rest.strip_prefix(' ').unwrap_or(rest);
        }
        Self {
            depth,
            marks: line.len() - content.len(),
            content,
            unpadded,
        }
    }
}

/// Where in a patch the last line of a quote level was.
#[derive(Clone, Copy, Default)]
enum Patch {
    #[default]
    None,
    FileHeader,
    Hunk {
        /// How many lines of the old and the new version are still to come.
        old: usize,
        new: usize,
        /// Whether there is a space between the quote marks and the content.
        /// Without one, a space there belongs to the patch.
        padded: bool,
    },
}

/// What each line of `text` is.
pub(crate) fn parse(text: &str) -> Vec<Kind> {
    let lines: Vec<_> = text.lines().map(Quoted::new).collect();
    let mut kinds = Vec::with_capacity(lines.len());
    // By quote level.
    let mut patches: Vec<Patch> = Vec::new();
    // Where the current signature starts.
    let mut signature: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate() {
        if patches.len() <= line.depth {
            patches.resize(line.depth + 1, Patch::None);
        }
        let kind = read_patch(&mut patches[line.depth], &lines[idx..]);

        // It goes on until the end of the message or the quote it is in, or until
        // a patch starts.
        if let Some(start) = signature
            && (line.depth != lines[start].depth || kind.is_some())
        {
            signature = None;
            if line.depth > lines[start].depth {
                let introduction = introduction(&lines[start + 1..idx]);
                kinds[idx - introduction..].fill(Kind::Text);
            }
        }
        if signature.is_none() && kind.is_none() && line.content == SIGNATURE_START {
            signature = Some(idx);
        }
        kinds.push(match kind {
            Some(kind) => kind,
            None if signature.is_some() => Kind::Signature,
            None => Kind::Text,
        });
    }
    kinds
}

/// What the first of `lines` is in a patch, or `None` if it is not part of one.
fn read_patch(patch: &mut Patch, lines: &[Quoted]) -> Option<Kind> {
    let line = &lines[0];
    if let Some((old, new)) = hunk_size(line.content) {
        let padded = line.content.len() < line.unpadded.len();
        *patch = Patch::Hunk { old, new, padded };
        return Some(Kind::HunkHeader);
    }
    if starts_file(*patch, lines) {
        *patch = Patch::FileHeader;
        return Some(Kind::FileHeader);
    }
    let kind = match patch {
        Patch::None => None,
        Patch::FileHeader => FILE_HEADERS
            .iter()
            .any(|header| line.content.starts_with(header))
            .then_some(Kind::FileHeader),
        Patch::Hunk { old, new, padded } => {
            let content = if *padded { line.content } else { line.unpadded };
            let ends_early = is_signature_in_hunk(lines, *old, *new);
            match content.chars().next() {
                // "\ No newline at end of file" is not counted, and may follow the
                // last line.
                Some('\\') => Some(Kind::Context),
                Some('+') if *new > 0 => {
                    *new -= 1;
                    Some(Kind::Added)
                }
                Some('-') if *old > 0 && !ends_early => {
                    *old -= 1;
                    Some(Kind::Removed)
                }
                // The space of an empty line often gets lost.
                Some(' ') | None if *old > 0 && *new > 0 => {
                    *old -= 1;
                    *new -= 1;
                    Some(Kind::Context)
                }
                _ => None,
            }
        }
    };
    if kind.is_none() {
        *patch = Patch::None;
    }
    kind
}

/// Whether the changes of another file start with the first of `lines`.
fn starts_file(patch: Patch, lines: &[Quoted]) -> bool {
    let depth = lines[0].depth;
    let content = |idx: usize| {
        let line = lines.get(idx).filter(|line| line.depth == depth);
        line.map_or("", |line| line.content)
    };
    let is_pair = |idx| content(idx).starts_with("--- ") && content(idx + 1).starts_with("+++ ");
    if content(0).starts_with("diff --git ") {
        return true;
    }
    if content(0).starts_with("diff ") {
        return is_pair(1);
    }
    if content(0).starts_with("Index: ") {
        return content(1).starts_with("=======");
    }
    // These may just as well be the last two changes of a hunk.
    let ends_hunk = matches!(patch, Patch::Hunk { old: 1, new: 1, .. });
    !ends_hunk && is_pair(0) && hunk_size(content(2)).is_some()
}

/// Whether the first of `lines` starts a signature although the hunk above it lacks
/// some lines, which happens if someone has shortened a quote.  Otherwise, it is a
/// line that has been removed.
fn is_signature_in_hunk(lines: &[Quoted], old: usize, new: usize) -> bool {
    let goes_on = lines.get(1).is_some_and(|next| {
        next.depth == lines[0].depth
            && (next.content.is_empty() || next.content.starts_with([' ', '+', '-', '\\']))
    });
    lines[0].content == SIGNATURE_START && (old, new) != (1, 0) && !goes_on
}

/// The number of lines a hunk has in the old and the new version, if `line` is the
/// start of one: `@@ -1,2 +3,4 @@`.
fn hunk_size(line: &str) -> Option<(usize, usize)> {
    let (old, rest) = line.strip_prefix("@@ -")?.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let count = |range: &str| {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        start.parse::<usize>().ok()?;
        count.parse().ok()
    };
    Some((count(old)?, count(new)?))
}

/// The number of lines at the end that say where the quote below them is from.
fn introduction(lines: &[Quoted]) -> usize {
    let is_blank = |line: &&Quoted| line.content.trim().is_empty();
    let blank = lines.iter().rev().take_while(is_blank).count();
    let text = &lines[..lines.len() - blank];
    if !text
        .last()
        .is_some_and(|line| line.content.trim_end().ends_with(':'))
    {
        return 0;
    }
    let count = text.iter().rev().take_while(|line| !is_blank(line)).count();
    // Without an empty line above, it can't be told from the signature.
    let count = if count == text.len() { 1 } else { count };
    blank + count
}

/// The lines of a plain text in the colors of `theme`, with signatures in the style
/// `signature`.
pub(crate) fn render(text: &str, theme: Theme, signature: Style) -> Vec<Line<'static>> {
    text.lines()
        .zip(parse(text))
        .map(|(line, kind)| render_line(line, kind, theme, signature))
        .collect()
}

fn render_line(line: &str, kind: Kind, theme: Theme, signature: Style) -> Line<'static> {
    // Tabs are not drawn at all.
    let line = expand_tabs(line);
    if kind == Kind::Signature {
        return Line::styled(line, signature);
    }
    let Quoted {
        depth,
        marks,
        content,
        ..
    } = Quoted::new(&line);
    let starts: Vec<_> = line[..marks].match_indices('>').map(|(at, _)| at).collect();
    let ends = starts.iter().skip(1).copied().chain([marks]);
    let mut spans: Vec<_> = starts
        .iter()
        .zip(ends)
        .enumerate()
        .map(|(level, (&start, end))| {
            Span::styled(line[start..end].to_string(), theme.quote_style(level + 1))
        })
        .collect();
    if !content.is_empty() {
        let style = theme.patch_style(kind).unwrap_or(match depth {
            0 => Style::new(),
            _ => theme.quote_style(depth),
        });
        spans.push(Span::styled(content.to_string(), style));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::ThemeKind;
    use ratatui::style::Color;

    /// The lines with a letter in front that says what they are.
    fn parsed(text: &str) -> Vec<String> {
        let kinds = parse(text);
        assert_eq!(kinds.len(), text.lines().count());
        let letter = |kind| match kind {
            Kind::Text => 't',
            Kind::Signature => 's',
            Kind::FileHeader => 'f',
            Kind::HunkHeader => 'h',
            Kind::Added => 'a',
            Kind::Removed => 'r',
            Kind::Context => 'c',
        };
        let lines = text.lines().zip(kinds);
        lines
            .map(|(line, kind)| format!("{}|{line}", letter(kind)))
            .collect()
    }

    /// Checks `expected`, which has the letters already, against what is parsed.
    #[track_caller]
    fn check(expected: &str) {
        let expected: Vec<_> = expected.lines().collect();
        let text: Vec<_> = expected.iter().map(|line| &line[2..]).collect();
        assert_eq!(parsed(&text.join("\n")), expected);
    }

    #[test]
    fn quote_marks_are_counted() {
        for (line, depth, content) in [
            ("a > b", 0, "a > b"),
            (" > a", 0, " > a"),
            ("", 0, ""),
            (">", 1, ""),
            ("> a", 1, "a"),
            (">a", 1, "a"),
            (">  a", 1, " a"),
            (">> a", 2, "a"),
            ("> > a", 2, "a"),
            ("> >> > a", 4, "a"),
        ] {
            let quoted = Quoted::new(line);
            assert_eq!((quoted.depth, quoted.content), (depth, content), "{line}");
            assert_eq!(&line[quoted.marks..], content);
        }
    }

    #[test]
    fn a_line_with_two_dashes_and_a_space_starts_a_signature() {
        assert_eq!(
            parsed("Hello\r\n-- \r\nRob\r\n\r\nBerlin\r\n"),
            ["t|Hello", "s|-- ", "s|Rob", "s|", "s|Berlin"]
        );
        check("t|Hello\nt|--\nt|Rob");
        check("t|Hello\nt|--- \nt|Rob");
        check("t| -- \nt|Rob");
        check("t|a -- \nt|b");
        check("t|Yes\nt|> Hi\ns|> -- \ns|> Jane\nt|No\nt|>> a\ns|>> -- \ns|>> b\nt|> c");
        // The signature may be above the quote.
        check("t|Yes\nt|\ns|-- \ns|Rob\ns|\nt|On Monday,\nt|Jane wrote:\nt|\nt|> Hi\nt|\nt|Bye");
        check("s|-- \ns|Rob\nt|Jane wrote:\nt|> Hi");
    }

    #[test]
    fn a_patch_is_found_in_a_message() {
        check(
            "\
t|Fix it.
t|---
t| src/a.lua | 4 ++--
t|
f|diff --git a/src/a.lua b/src/a.lua
f|index 1234567..89abcde 100644
f|--- a/src/a.lua
f|+++ b/src/a.lua
h|@@ -1,6 +1,6 @@ function a()
c| one
r|--- a comment
a|+++ i
r|-- 
a|+
c|
c| two
c| three
h|@@ -9 +9 @@
r|-old
c|\\ No newline at end of file
a|+new
c|\\ No newline at end of file
f|diff --git a/b b/c
f|similarity index 100%
f|rename from b
f|rename to c
s|-- 
s|2.43.0
s|
s|- list footer",
        );
    }

    #[test]
    fn other_patches_are_found_too() {
        check("f|--- a.c\t2026-01-01\nf|+++ b.c\t2026-01-02\nh|@@ -1 +1 @@\nr|-a\na|+b\nt|+c");
        check("f|diff -ru a/a b/a\nf|--- a/a\nf|+++ b/a\nh|@@ -0,0 +1 @@\na|+b\nt|\nt|Bye");
        check("f|Index: a.c\nf|==========\nf|--- a.c\nf|+++ a.c\nh|@@ -1 +0,0 @@\nr|-b");
        // Files without a line of their own in front.
        check(
            "f|--- a\nf|+++ b\nh|@@ -1 +1 @@\nr|-a\na|+b\n\
             f|--- c\nf|+++ d\nh|@@ -1 +1 @@\nr|-- a\na|+++ b\nh|@@ -3 +3 @@\nr|-a\na|+b",
        );
        // The last two lines of a hunk may look like the start of a file.
        check("h|@@ -1 +1 @@\nr|--- a\na|+++ b\nh|@@ -3 +3 @@\nr|-a\na|+b");
    }

    #[test]
    fn a_patch_ends_a_signature() {
        check("t|Hi\ns|-- \ns|Rob\nf|diff --git a/a b/a\nf|index 1..2\nt|\nt|Bye");
    }

    #[test]
    fn text_that_looks_like_a_patch_is_none() {
        for text in [
            "Shopping:\n+ milk\n- eggs\n-- bread",
            "--- a\nb",
            "--- a\n+++ b\nc",
            "diff the files\n- a",
            "Index: 1\n- a",
            "@@ home @@\n+ a",
            "@@ -a +b @@\n+ a",
            "@@@ -1 -1 +1 @@@\n++a",
            "index 1..2\nrename from a",
            "> - a\n> + b",
        ] {
            let kinds = parse(text);
            assert!(kinds.iter().all(|kind| *kind == Kind::Text), "{text}");
        }
    }

    #[test]
    fn a_patch_goes_on_after_an_answer() {
        check(
            "\
t|Rob wrote:
h|> @@ -1,9 +1,9 @@
c|>  one
r|> -two
t|
t|- Why?
t|+ Please keep it.
t|
a|> +three
c|>
t|> [...]
t|> - four
f|> diff --git a/b b/b
f|> --- a/b
f|> +++ b/b
h|> @@ -1,9 +1,9 @@
c|>  one
s|> -- 
s|> 2.43.0
t|Thanks!",
        );
        // Lines that have been left out may be the ones before another file.
        check("h|> @@ -1,9 +1,9 @@\nr|> -a\nf|> --- b\nf|> +++ b\nh|> @@ -1 +1 @@\nr|> -a");
    }

    #[test]
    fn quote_marks_need_no_space_behind_them() {
        check("h|>@@ -1,3 +1,3 @@\nc|> one\nr|>-two\na|>+three\nc|>  four\nt|>five");
        check("h|>> @@ -1,2 +1,2 @@\nc|>>  one\nr|>> -two\na|>> +three\nt|>> four");
    }

    #[test]
    fn a_line_has_the_colors_of_its_quotes_and_its_content() {
        let theme = Theme::from(ThemeKind::Dark);
        let signature = Style::new().fg(Color::Gray);
        let lines = render(
            "a\tb\n> >b\n> @@ -1 +1 @@\n> -\ta\n> +b\n>\n> -- \n> c",
            theme,
            signature,
        );
        let line = |spans: &[(&str, Style)]| {
            let spans = spans.iter();
            Line::from_iter(spans.map(|(text, style)| Span::styled(text.to_string(), *style)))
        };
        let (one, two) = (theme.quote_style(1), theme.quote_style(2));
        let patch = |kind| theme.patch_style(kind).unwrap();
        assert_ne!(one, two);
        assert_eq!(
            lines,
            [
                line(&[("a       b", Style::new())]),
                line(&[("> ", one), (">", two), ("b", two)]),
                line(&[("> ", one), ("@@ -1 +1 @@", patch(Kind::HunkHeader))]),
                line(&[("> ", one), ("-     a", patch(Kind::Removed))]),
                line(&[("> ", one), ("+b", patch(Kind::Added))]),
                line(&[(">", one)]),
                Line::styled("> -- ", signature),
                Line::styled("> c", signature),
            ]
        );
    }
}
