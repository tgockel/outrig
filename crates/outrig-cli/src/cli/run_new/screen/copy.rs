//! Copy sources from retained conversation entries, never their rendered rows.
use std::io::{self, Write};
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::text::Line;

use super::questions::View;
use super::render::{self, Theme};
use super::transcript::{Kind, Transcript};

/// Limit the encoded sequence to a size commonly accepted by terminal emulators.
const OSC_LIMIT: usize = 64 * 1024;
const RECENT: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub label: String,
    pub text: String,
    pub what: &'static str,
}

fn preview(text: &str) -> String {
    crate::cli::log_divert::strip_escapes(text.lines().next().unwrap_or_default())
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect()
}

pub(super) fn candidates(transcript: &Transcript) -> Vec<Candidate> {
    let mut result = Vec::new();
    let entries: Vec<_> = transcript.copy_entries().rev().take(RECENT).collect();
    for entry in entries {
        let who = if entry.kind == Kind::Agent {
            "Agent"
        } else {
            "You"
        };
        result.push(Candidate {
            label: format!("{who} message: {}", preview(&entry.text)),
            text: entry.text.clone(),
            what: "message",
        });
        for (index, block) in render::code_blocks(&entry.text).into_iter().enumerate() {
            result.push(Candidate {
                label: format!("{who} code {}: {}", index + 1, preview(&block)),
                text: block,
                what: "code block",
            });
        }
    }
    result
}

pub(super) fn smart(transcript: &Transcript) -> Option<Candidate> {
    let entry = transcript
        .copy_entries()
        .rev()
        .find(|e| e.kind == Kind::Agent)?;
    let mut blocks = render::code_blocks(&entry.text);
    if blocks.len() == 1 {
        Some(Candidate {
            label: String::new(),
            text: blocks.pop().unwrap(),
            what: "code block",
        })
    } else {
        Some(Candidate {
            label: String::new(),
            text: entry.text.clone(),
            what: "message",
        })
    }
}

pub(super) struct Selection {
    items: Vec<Candidate>,
    focus: usize,
}
impl Selection {
    pub fn new(items: Vec<Candidate>) -> Self {
        Self { items, focus: 0 }
    }
    pub fn key(&mut self, key: KeyEvent) -> Option<Option<Candidate>> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        match key.code {
            KeyCode::Esc => Some(None),
            KeyCode::Enter => Some(Some(self.items[self.focus].clone())),
            KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                None
            }
            KeyCode::Down => {
                self.focus = (self.focus + 1).min(self.items.len() - 1);
                None
            }
            _ => None,
        }
    }
    pub fn view(&self, theme: Theme) -> View {
        View::copy(
            theme,
            self.items
                .iter()
                .enumerate()
                .map(|(n, item)| {
                    Line::styled(
                        format!("{} {}", if n == self.focus { ">" } else { " " }, item.label),
                        if n == self.focus {
                            theme.focus()
                        } else {
                            theme.secondary()
                        },
                    )
                })
                .collect(),
            self.focus,
        )
    }
}

/// Write only base64 to the terminal. Disabled or oversized payloads go into
/// an independently named file, never a truncated clipboard sequence.
pub(super) fn write(
    text: &str,
    tty: &mut impl Write,
    dir: &Path,
    disabled: bool,
) -> io::Result<String> {
    let lines = if text.is_empty() {
        0
    } else {
        text.split_terminator('\n').count()
    };
    let encoded_len = text.len().div_ceil(3) * 4;
    if disabled || encoded_len > OSC_LIMIT {
        let mut file = tempfile::Builder::new()
            .prefix("copy-")
            .suffix(".txt")
            .tempfile_in(dir)?;
        file.write_all(text.as_bytes())?;
        let (_, path) = file.keep().map_err(|e| e.error)?;
        return Ok(format!(
            "[outrig] copy saved to {} ({} lines)",
            path.display(),
            lines
        ));
    }
    write!(tty, "\x1b]52;c;{}\x07", STANDARD.encode(text.as_bytes()))?;
    tty.flush()?;
    Ok(format!("[outrig] copied, {lines} lines"))
}

#[cfg(test)]
mod tests {
    use super::super::transcript::Entry;
    use super::*;
    #[test]
    fn smart_keeps_exact_source_and_code() {
        let mut transcript = Transcript::default();
        let theme = Theme::plain();
        assert!(smart(&transcript).is_none());
        transcript.push(Entry::new(Kind::Agent, "a\n```sh\necho hi\n\n```\n"), theme);
        assert_eq!(smart(&transcript).unwrap().text, "echo hi\n\n");
        assert_eq!(candidates(&transcript).len(), 2);
        transcript.push(Entry::new(Kind::Agent, "**hello**\n"), theme);
        assert_eq!(smart(&transcript).unwrap().text, "**hello**\n");
        transcript.push(Entry::new(Kind::Agent, "```\na\n```\n```\nb\n```"), theme);
        assert_eq!(smart(&transcript).unwrap().what, "message");
    }
    #[test]
    fn chooser_lists_sources_and_can_cancel_or_pick() {
        let mut transcript = Transcript::default();
        transcript.push(Entry::new(Kind::User, "question\n"), Theme::plain());
        transcript.push(Entry::new(Kind::Agent, "```\nanswer\n```"), Theme::plain());
        let items = candidates(&transcript);
        assert_eq!(
            items.iter().map(|item| item.what).collect::<Vec<_>>(),
            ["message", "code block", "message"]
        );
        let mut selection = Selection::new(items);
        use ratatui::crossterm::event::KeyModifiers;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        selection.key(key(KeyCode::Down));
        assert_eq!(
            selection.key(key(KeyCode::Enter)).unwrap().unwrap().text,
            "answer\n"
        );
        assert!(selection.key(key(KeyCode::Esc)).unwrap().is_none());
    }
    #[test]
    fn code_blocks_keep_original_line_endings_in_both_copy_paths() {
        let mut transcript = Transcript::default();
        let theme = Theme::plain();
        let source = "```sh\r\nfirst\r\nsecond\nthird\r\n```\n";
        transcript.push(Entry::new(Kind::Agent, source), theme);
        let expected = "first\r\nsecond\nthird\r\n";
        assert_eq!(smart(&transcript).unwrap().text, expected);
        let selected = &candidates(&transcript)[1].text;
        assert_eq!(selected, expected);
        let dir = tempfile::tempdir().unwrap();
        let mut output = Vec::new();
        let note = write(selected, &mut output, dir.path(), true).unwrap();
        let path = note.split("copy saved to ").nth(1).unwrap().split(" (").next().unwrap();
        assert!(output.is_empty());
        assert_eq!(std::fs::read(path).unwrap(), expected.as_bytes());

        transcript.push(Entry::new(Kind::Agent, "    alpha\r\n    beta\n"), theme);
        assert_eq!(smart(&transcript).unwrap().text, "alpha\r\nbeta\n");
        assert_eq!(candidates(&transcript)[1].text, "alpha\r\nbeta\n");

        transcript.push(Entry::new(Kind::Agent, "> ```\r\n> x\r\n> y\n> ```"), theme);
        assert_eq!(smart(&transcript).unwrap().text, "x\r\ny\n");
        assert_eq!(candidates(&transcript)[1].text, "x\r\ny\n");
    }

    #[test]
    fn leading_and_prefixed_blank_crlf_and_partial_tabs_survive_copy() {
        let cases = [
            ("```\r\n\r\nabc\r\n```", "\r\nabc\r\n"),
            ("> ```\r\n> \r\n> foo\r\n> ```", "\r\nfoo\r\n"),
            ("    foo\r\n    \r\n    bar\n", "foo\r\n\r\nbar\n"),
            ("  ```python\n  if True:\n\tpass\n  ```", "if True:\n  pass\n"),
            ("```\na\rb", "a\rb"),
            ("```\n\rb", "\rb"),
            ("  ```\n  \rb", "\rb"),
            ("  ```\n  a\n  \rb", "a\n\rb"),
            ("```\r\nb", "b"),
            ("    a\rb", "a\rb"),
            ("```\na\rb\n", "a\rb\n"),
            ("```\na\rb\r\n", "a\rb\r\n"),
        ];
        for (source, expected) in cases {
            let mut transcript = Transcript::default();
            transcript.push(Entry::new(Kind::Agent, source), Theme::plain());
            assert_eq!(smart(&transcript).unwrap().text, expected, "{source:?}");
            let selected = &candidates(&transcript)[1].text;
            assert_eq!(selected, expected, "{source:?}");
            let dir = tempfile::tempdir().unwrap();
            let note = write(selected, &mut Vec::new(), dir.path(), true).unwrap();
            let path = note.split("copy saved to ").nth(1).unwrap().split(" (").next().unwrap();
            assert_eq!(std::fs::read(path).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn pathological_markdown_is_copied_whole_without_enumerating_blocks() {
        let theme = Theme::plain();
        for source in [
            "> ".repeat(64_000) + &"a  \n".repeat(64_000),
            "- ".repeat(64_000) + &"a  \n".repeat(64_000),
            ">".repeat(129) + " **literal**",
        ] {
            let mut transcript = Transcript::default();
            transcript.push(Entry::new(Kind::Agent, &source), theme);
            assert_eq!(smart(&transcript).unwrap().text, source);
            let items = candidates(&transcript);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].text, source);
        }
    }

    #[test]
    fn osc_and_file_are_lossless() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        write("hi\n", &mut out, dir.path(), false).unwrap();
        assert_eq!(out, b"\x1b]52;c;aGkK\x07");
        out.clear();
        let note = write("z", &mut out, dir.path(), true).unwrap();
        assert!(out.is_empty());
        let path = note
            .split("copy saved to ")
            .nth(1)
            .unwrap()
            .split(" (")
            .next()
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"z");
        let huge = "x".repeat(OSC_LIMIT);
        assert!(
            write(&huge, &mut out, dir.path(), false)
                .unwrap()
                .contains("saved")
        );
        assert!(out.is_empty());
    }
}
