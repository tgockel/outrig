//! What the screen draws, as pure functions of what it shows: the
//! conversation's lines, the viewport at the bottom, and the detail view.
//!
//! Lines are wrapped here rather than by ratatui, so the screen knows how many
//! rows an entry takes before it scrolls them into place. The wrap measures
//! what ratatui draws and nothing else: a grapheme holding a control character,
//! or one with no width, is left out, as ratatui leaves it out, and a tab is
//! expanded to spaces first. So a row is never wider than the screen, and an
//! entry never takes more rows than were made for it.

mod markdown;
pub(in crate::cli::run_new::screen) use markdown::code_blocks;

use std::collections::VecDeque;

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use super::editor::{Editor, TAB_STOP};
use super::status::Shown;
use super::transcript::{Entry, Kind};

/// The most rows the input box takes; a longer message scrolls inside it.
pub(super) const BOX_ROWS: usize = 8;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const PROMPT: &str = "› ";
const INDENT: &str = "  ";
/// The cells [`PROMPT`] and [`INDENT`] take.
const MARGIN: usize = 2;

/// Terminal color depth. ANSI palette entries use the terminal's own theme;
/// fixed RGB defaults are chosen for contrast on both light and dark backgrounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth { Plain, Ansi, Indexed, Truecolor }

#[derive(Debug, Clone, Copy)]
pub(super) struct Theme { depth: Depth }

#[derive(Debug, Clone, Copy)]
enum Role {
    Accent, Error, Secondary, User, Agent, Thinking, Note, Hint,
    InlineCode, CodeBlock, CodeGutter, Heading, Link, LinkDestination,
    Quote, DetailTitle, Status, InputPrompt,
}

impl Theme {
    pub(super) fn from_env() -> Self {
        Self::detect(
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var("TERM").ok().as_deref(),
        )
    }

    fn detect(no_color: Option<&std::ffi::OsStr>, color_term: Option<&str>, term: Option<&str>) -> Self {
        let depth = if no_color.is_some_and(|value| !value.is_empty()) {
            Depth::Plain
        } else if color_term.is_some_and(|value| value.eq_ignore_ascii_case("truecolor") || value.eq_ignore_ascii_case("24bit")) {
            Depth::Truecolor
        } else if term.is_some_and(|value| value.contains("256color")) {
            Depth::Indexed
        } else {
            Depth::Ansi
        };
        Self { depth }
    }

    pub(super) fn plain() -> Self { Self { depth: Depth::Plain } }

    pub(super) fn focus(self) -> Style {
        if self.depth == Depth::Plain {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            self.style(Role::Accent).add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        }
    }

    pub(super) fn secondary(self) -> Style { self.style(Role::Secondary) }

    fn style(self, role: Role) -> Style {
        use Role::*;
        let plain = self.depth == Depth::Plain;
        let color = |ansi: Color, indexed: u8, rgb: (u8, u8, u8)| match self.depth {
            Depth::Plain => None,
            Depth::Ansi => Some(ansi),
            Depth::Indexed => Some(Color::Indexed(indexed)),
            Depth::Truecolor => Some(Color::Rgb(rgb.0, rgb.1, rgb.2)),
        };
        let mut style = Style::new();
        let fg = match role {
            Accent | InputPrompt | Heading | Link => color(Color::Magenta, 97, (155, 95, 165)),
            Error => color(Color::Red, 131, (180, 90, 100)),
            Secondary | Thinking | Note | Hint | CodeGutter | LinkDestination | Quote =>
                color(Color::DarkGray, 243, (118, 118, 118)),
            InlineCode => color(Color::Magenta, 96, (160, 96, 151)),
            _ => None,
        };
        if let Some(fg) = fg { style = style.fg(fg); }
        match role {
            User | Heading => style = style.add_modifier(Modifier::BOLD),
            Hint | Quote => style = style.add_modifier(Modifier::ITALIC),
            Link => style = style.add_modifier(Modifier::UNDERLINED),
            _ => {}
        }
        if plain {
            style = match role {
                Accent | InputPrompt | Error => style.add_modifier(Modifier::BOLD),
                Secondary | Thinking | Note | Hint | CodeGutter | LinkDestination | Quote =>
                    style.add_modifier(Modifier::DIM),
                InlineCode | DetailTitle => style.add_modifier(Modifier::REVERSED),
                _ => style,
            };
            // The old quote had no modifier, only its prefix.
            if matches!(role, Quote | Link | LinkDestination) { style = Style::new(); }
        } else if matches!(role, DetailTitle) {
            // A single title row, not a background tint across the conversation.
            style = style.bg(match self.depth {
                Depth::Ansi => Color::Gray,
                Depth::Indexed => Color::Indexed(243),
                Depth::Truecolor => Color::Rgb(118, 118, 118),
                Depth::Plain => unreachable!(),
            }).fg(Color::Black).add_modifier(Modifier::BOLD);
        }
        style
    }
}

/// `text` as rows at most `width` cells wide: each of its lines broken after
/// the last space that fits, or anywhere in a word too long for a row.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        wrap_line(&expand_tabs(line), width, &mut rows);
    }
    rows
}

fn wrap_line(line: &str, width: usize, rows: &mut Vec<String>) {
    let mut row = String::new();
    let mut row_width = 0;
    // Where the row may be broken: just after its last space, as a byte
    // offset and a width.
    let mut space: Option<(usize, usize)> = None;
    for (grapheme, grapheme_width) in visible(line) {
        // A grapheme wider than a row has one to itself.
        if row_width > 0 && row_width + grapheme_width > width {
            match space {
                Some((at, at_width)) if at < row.len() => {
                    let rest = row.split_off(at);
                    rows.push(std::mem::replace(&mut row, rest));
                    row_width -= at_width;
                }
                _ => {
                    rows.push(std::mem::take(&mut row));
                    row_width = 0;
                }
            }
            space = None;
            // What carried over, with this, may still not fit.
            if row_width + grapheme_width > width && row_width > 0 {
                rows.push(std::mem::take(&mut row));
                row_width = 0;
            }
            // A space that ends a row is not carried to the next.
            if grapheme == " " && row_width == 0 {
                continue;
            }
        }
        row.push_str(grapheme);
        row_width += grapheme_width;
        if grapheme == " " {
            space = Some((row.len(), row_width));
        }
    }
    rows.push(row);
}

/// The graphemes ratatui draws, with their widths.
fn visible(text: &str) -> impl Iterator<Item = (&str, usize)> {
    text.graphemes(true)
        .map(|grapheme| (grapheme, grapheme_cells(grapheme)))
        .filter(|(_, width)| *width > 0)
}

/// The cells one grapheme takes as ratatui draws it: none for one it leaves
/// out, one holding a control character.
fn grapheme_cells(grapheme: &str) -> usize {
    if grapheme.contains(char::is_control) {
        0
    } else {
        usize::from(grapheme.cell_width())
    }
}

/// The cells `text` takes as ratatui draws it.
fn cells(text: &str) -> usize {
    visible(text).map(|(_, width)| width).sum()
}

/// `line` with each tab replaced by spaces to the next stop.
fn expand_tabs(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.contains('\t') {
        return line.into();
    }
    let mut expanded = String::with_capacity(line.len() + TAB_STOP);
    let mut column = 0;
    for grapheme in line.graphemes(true) {
        if grapheme == "\t" {
            let spaces = TAB_STOP - column % TAB_STOP;
            expanded.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
        } else {
            expanded.push_str(grapheme);
            if !grapheme.contains(char::is_control) {
                column += usize::from(grapheme.cell_width());
            }
        }
    }
    expanded.into()
}

/// `entry` as the lines it takes at `width`: in the conversation, or with
/// `dim`, set back from it, as the detail is when `-v` shows it there.
pub(super) fn entry_lines(
    entry: &Entry,
    width: u16,
    theme: Theme,
    dim: bool,
) -> Vec<Line<'static>> {
    let width = usize::from(width);
    let mut lines = Vec::new();
    let body = match entry.kind {
        Kind::User => {
            // A blank line sets each of the user's messages apart.
            lines.push(Line::default());
            let style = theme.style(Role::User);
            for (i, row) in wrap(&entry.text, width.saturating_sub(MARGIN))
                .into_iter()
                .enumerate()
            {
                let prefix = if i == 0 {
                    Span::styled(PROMPT, theme.style(Role::InputPrompt))
                } else {
                    Span::raw(INDENT)
                };
                lines.push(Line::from(vec![prefix, Span::styled(row, style)]));
            }
            return lines;
        }
        Kind::Agent | Kind::Question => theme.style(Role::Agent),
        Kind::Thinking => theme.style(Role::Thinking),
        Kind::Note | Kind::Trace => theme.style(Role::Note),
        Kind::Error => theme.style(Role::Error),
        Kind::Hint => theme.style(Role::Hint),
        Kind::Detail => Style::new(),
    };
    let body = if dim { body.patch(theme.style(Role::Secondary)) } else { body };
    let indent = if let Some(title) = &entry.title {
        let style = if dim || entry.kind == Kind::Thinking {
            theme.style(Role::Secondary)
        } else {
            theme.style(Role::Accent).add_modifier(Modifier::BOLD)
        };
        for row in wrap(title, width) {
            lines.push(Line::styled(row, style));
        }
        // Structured question details may need two cells for a wide grapheme,
        // even before their own indentation is applied.
        let text_cells = if entry.question.is_some() { 2 } else { 1 };
        &INDENT[..MARGIN.min(width.saturating_sub(text_cells))]
    } else {
        ""
    };
    if let Some(question) = &entry.question {
        for mut line in themed_question_rows(question, width.saturating_sub(indent.len()), None, &[], theme).0 {
            if dim {
                line.style = line.style.patch(theme.style(Role::Secondary));
            }
            if !indent.is_empty() {
                line.spans.insert(0, Span::raw(indent));
            }
            lines.push(line);
        }
        return lines;
    }
    if entry.text.is_empty() {
        return lines;
    }
    if matches!(entry.kind, Kind::Agent | Kind::Thinking) {
        for mut line in markdown::themed_lines(&entry.text, width.saturating_sub(indent.len()), theme) {
            line.style = body;
            if !indent.is_empty() {
                line.spans.insert(0, Span::raw(indent));
            }
            lines.push(line);
        }
        return lines;
    }
    for row in wrap(&entry.text, width.saturating_sub(indent.len())) {
        lines.push(Line::from(vec![Span::raw(indent), Span::styled(row, body)]));
    }
    lines
}

/// Wrap a semantic question row, retaining its indentation on every continuation.
/// Reduce indentation to leave room for the widest visible grapheme.
pub(super) fn question_row(
    text: &str,
    width: usize,
    indent: usize,
    style: Style,
) -> Vec<Line<'static>> {
    // Expanding a tab can change grapheme boundaries (for example, a following
    // spacing mark may join the last inserted space). Measure what wrap draws,
    // with tab stops reset at each newline, not the unexpanded source.
    let text_cells = text
        .split('\n')
        .map(|line| {
            visible(&expand_tabs(line))
                .map(|(_, cells)| cells)
                .max()
                .unwrap_or(1)
        })
        .max()
        .unwrap_or(1);
    let indent = " ".repeat(indent.min(width.saturating_sub(text_cells)));
    wrap(text, width.saturating_sub(indent.len()))
        .into_iter()
        .map(|row| Line::styled(format!("{indent}{row}"), style))
        .collect()
}

/// The same plain-text hierarchy in the modal chooser and the transcript.
/// Only the modal has focus and selection markers; none of the styles needs color.
#[cfg(test)]
pub(super) fn question_rows(
    q: &outrig::harness::Question,
    width: usize,
    focus: Option<usize>,
    selected: &[bool],
) -> (Vec<Line<'static>>, usize) {
    themed_question_rows(q, width, focus, selected, Theme::plain())
}

pub(super) fn themed_question_rows(
    q: &outrig::harness::Question,
    width: usize,
    focus: Option<usize>,
    selected: &[bool],
    theme: Theme,
) -> (Vec<Line<'static>>, usize) {
    let normal = Style::new();
    let dim = theme.style(Role::Secondary);
    let mut rows = question_row(&q.text, width, 0, normal.add_modifier(Modifier::BOLD));
    if let Some(context) = &q.context {
        if !context.description.is_empty() {
            rows.extend(question_row(&context.description, width, 2, dim));
        }
        for r in &context.references {
            let at = r.line.map_or(String::new(), |n| format!(":{n}"));
            let end = r.end_line.map_or(String::new(), |n| format!("-{n}"));
            rows.extend(question_row(
                &format!("{}{at}{end} {}", r.path, r.description),
                width,
                2,
                dim,
            ));
        }
    }
    let mut focused_row = 0;
    for (n, c) in q.choices.iter().enumerate() {
        let focused = focus == Some(n);
        if focused {
            focused_row = rows.len();
        }
        let prefix = if focus.is_some() {
            let chosen = selected.get(n) == Some(&true);
            let marker = if q.multiple {
                if chosen { "[x]" } else { "[ ]" }
            } else if chosen {
                "(*)"
            } else {
                "( )"
            };
            format!("{} {marker} ", if focused { ">" } else { " " })
        } else {
            String::new()
        };
        let style = if focused {
            theme.focus()
        } else {
            normal
        };
        rows.extend(question_row(
            &format!("{prefix}{}. {}", n + 1, c.label),
            width,
            0,
            style,
        ));
        if !c.description.is_empty() {
            rows.extend(question_row(&c.description, width, 4, dim));
        }
    }
    (rows, focused_row)
}

/// The input box laid out: its rows, and the row and column of the cursor in
/// them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Layout {
    pub(super) rows: Vec<String>,
    pub(super) cursor: (usize, usize),
}

/// `editor`'s box laid out for a viewport `width` cells wide.
pub(super) fn layout(editor: &Editor, width: u16) -> Layout {
    let width = usize::from(width).saturating_sub(MARGIN);
    input_rows(editor.text(), editor.cursor(), width)
}

/// A modal field without the conversation prompt's margin.
pub(super) fn field_layout(editor: &Editor, width: u16) -> Layout {
    input_rows(editor.text(), editor.cursor(), usize::from(width))
}

/// The input box's rows at `width` cells, after its prompt. Rows break at each
/// newline and wherever a row is full, so the cursor is placed where it is
/// drawn.
fn input_rows(text: &str, cursor: usize, width: usize) -> Layout {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut column = 0;
    let mut at = None;
    for (offset, grapheme) in text.grapheme_indices(true) {
        if offset == cursor {
            at = Some((rows.len() - 1, column));
        }
        if grapheme == "\n" {
            rows.push(String::new());
            column = 0;
            continue;
        }
        let grapheme_width = grapheme_cells(grapheme);
        if grapheme_width == 0 {
            continue;
        }
        if column + grapheme_width > width {
            rows.push(String::new());
            column = 0;
            if offset == cursor {
                at = Some((rows.len() - 1, 0));
            }
        }
        rows.last_mut().expect("never empty").push_str(grapheme);
        column += grapheme_width;
    }
    let cursor = at.unwrap_or_else(|| {
        // At the end; past a full row it starts the next.
        if column >= width {
            rows.push(String::new());
            (rows.len() - 1, 0)
        } else {
            (rows.len() - 1, column)
        }
    });
    Layout { rows, cursor }
}

/// How many rows the viewport takes: the status line, and the input box as
/// tall as what is typed, up to [`BOX_ROWS`], or one row once input has ended.
pub(super) fn viewport_height(input: Option<&Layout>) -> u16 {
    1 + input.map_or(1, |input| input.rows.len()).min(BOX_ROWS) as u16
}

/// Draw the viewport in `buf`: the status line, with a spinner while the
/// session is busy and `hint` at its right, and the input box below it, laid
/// out for `buf`'s width, or a note that input has ended when `input` is
/// `None`. Returns where the cursor goes.
pub(super) fn draw_viewport(
    buf: &mut Buffer,
    status: &Shown,
    frame: usize,
    hint: &str,
    input: Option<&Layout>,
    theme: Theme,
) -> Option<Position> {
    let area = buf.area;
    if area.height == 0 || area.width == 0 {
        return None;
    }
    draw_status(buf, status, frame, hint, theme);

    let box_area = Rect {
        y: area.y + 1,
        height: area.height - 1,
        ..area
    };
    if box_area.height == 0 {
        return None;
    }
    let Some(Layout {
        rows,
        cursor: (row, column),
    }) = input
    else {
        buf.set_line(
            box_area.x,
            box_area.y,
            &Line::styled(
                "input has ended",
                theme.style(Role::Secondary).add_modifier(Modifier::ITALIC),
            ),
            box_area.width,
        );
        return None;
    };
    let (row, column) = (*row, *column);
    let shown = usize::from(box_area.height);
    let first = row
        .saturating_sub(shown - 1)
        .min(rows.len().saturating_sub(shown));
    for (i, text) in rows.iter().skip(first).take(shown).enumerate() {
        let prefix = if first + i == 0 {
            Span::styled(PROMPT, theme.style(Role::Accent))
        } else {
            Span::raw(INDENT)
        };
        let line = Line::from(vec![prefix, Span::raw(text.as_str())]);
        buf.set_line(box_area.x, box_area.y + i as u16, &line, box_area.width);
    }
    let x = box_area.x + (MARGIN + column).min(usize::from(box_area.width) - 1) as u16;
    Some(Position::new(x, box_area.y + (row - first) as u16))
}

/// The status row, shared by the editor and modal views.
pub(super) fn draw_status(
    buf: &mut Buffer,
    status: &Shown,
    frame: usize,
    hint: &str,
    theme: Theme,
) {
    let area = buf.area;
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut left = vec![];
    if status.busy {
        left.push(Span::styled(SPINNER[frame % SPINNER.len()], theme.style(Role::Accent)));
        left.push(Span::raw(" "));
    }
    left.push(Span::styled(status.text.as_str(), theme.style(Role::Status)));
    let left = Line::from(left);
    let hint_width = cells(hint);
    let fits = left.width() + 2 + hint_width <= usize::from(area.width);
    buf.set_line(area.x, area.y, &left, area.width);
    if fits && !hint.is_empty() {
        let x = area.x + area.width - hint_width as u16;
        buf.set_line(
            x,
            area.y,
            &Line::styled(hint, theme.style(Role::Secondary)),
            hint_width as u16,
        );
    }
}

/// Draw the detail view in `buf`: a title row, then `lines` scrolled `scroll`
/// rows up from the bottom. Returns `scroll` as far as it can go, so scrolling
/// past the top stops there.
pub(super) fn draw_detail(
    buf: &mut Buffer,
    lines: &VecDeque<Line<'static>>,
    scroll: usize,
    dropped: u64,
    theme: Theme,
) -> usize {
    let area = buf.area;
    if area.height == 0 {
        return 0;
    }
    let bar = theme.style(Role::DetailTitle);
    buf.set_style(Rect { height: 1, ..area }, bar);
    let mut title = String::from(" detail");
    if dropped > 0 {
        title.push_str(&format!(" ({dropped} earliest not kept)"));
    }
    title.push_str(" · Esc closes · ↑ ↓ PgUp PgDn Home End scroll");
    buf.set_line(area.x, area.y, &Line::styled(title, bar), area.width);

    let rows = usize::from(area.height - 1);
    let scroll = scroll.min(lines.len().saturating_sub(rows));
    let end = lines.len() - scroll;
    let start = end.saturating_sub(rows);
    for (i, line) in lines.range(start..end).enumerate() {
        buf.set_line(area.x, area.y + 1 + i as u16, line, area.width);
    }
    scroll
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::run_new::screen::rows_of;

    #[test]
    fn color_depth_detection_and_no_color_override() {
        use std::ffi::OsStr;
        for (no, ct, term, expected) in [
            (None, Some("truecolor"), Some("xterm-256color"), Depth::Truecolor),
            (None, Some("24bit"), Some("screen"), Depth::Truecolor),
            (None, Some("yes"), Some("screen-256color"), Depth::Indexed),
            (None, None, Some("xterm"), Depth::Ansi),
            (Some(OsStr::new("")), Some("24bit"), None, Depth::Truecolor),
            (Some(OsStr::new("1")), Some("24bit"), Some("xterm-256color"), Depth::Plain),
        ] {
            assert_eq!(Theme::detect(no, ct, term).depth, expected);
        }
    }

    #[test]
    fn role_styles_are_pinned_at_every_depth() {
        use Role::*;
        let roles = [Accent, Error, Secondary, User, Agent, Thinking, Note, Hint,
            InlineCode, CodeBlock, CodeGutter, Heading, Link, LinkDestination,
            Quote, DetailTitle, Status, InputPrompt];
        // Each cell is (foreground, background, modifier). A missing color is
        // the terminal default, not an assumed light or dark background.
        let base = [
            (None, None, Modifier::BOLD), // Accent
            (None, None, Modifier::BOLD), // Error
            (None, None, Modifier::DIM), // Secondary
            (None, None, Modifier::BOLD), // User
            (None, None, Modifier::empty()), // Agent
            (None, None, Modifier::DIM), // Thinking
            (None, None, Modifier::DIM), // Note
            (None, None, Modifier::DIM | Modifier::ITALIC), // Hint
            (None, None, Modifier::REVERSED), // InlineCode
            (None, None, Modifier::empty()), // CodeBlock
            (None, None, Modifier::DIM), // CodeGutter
            (None, None, Modifier::BOLD), // Heading
            (None, None, Modifier::empty()), // Link
            (None, None, Modifier::empty()), // LinkDestination
            (None, None, Modifier::empty()), // Quote
            (None, None, Modifier::REVERSED), // DetailTitle
            (None, None, Modifier::empty()), // Status
            (None, None, Modifier::BOLD), // InputPrompt
        ];
        for (role, (fg, bg, modifiers)) in roles.into_iter().zip(base) {
            let style = Theme::plain().style(role);
            assert_eq!((style.fg, style.bg, style.add_modifier), (fg, bg, modifiers), "plain {role:?}");
        }
        for (depth, accent, error, muted, code, title_bg) in [
            (Depth::Ansi, Color::Magenta, Color::Red, Color::DarkGray, Color::Magenta, Color::Gray),
            (Depth::Indexed, Color::Indexed(97), Color::Indexed(131), Color::Indexed(243), Color::Indexed(96), Color::Indexed(243)),
            (Depth::Truecolor, Color::Rgb(155, 95, 165), Color::Rgb(180, 90, 100), Color::Rgb(118, 118, 118), Color::Rgb(160, 96, 151), Color::Rgb(118, 118, 118)),
        ] {
            let expected = [
                (Some(accent), None, Modifier::empty()),
                (Some(error), None, Modifier::empty()),
                (Some(muted), None, Modifier::empty()),
                (None, None, Modifier::BOLD),
                (None, None, Modifier::empty()),
                (Some(muted), None, Modifier::empty()),
                (Some(muted), None, Modifier::empty()),
                (Some(muted), None, Modifier::ITALIC),
                (Some(code), None, Modifier::empty()),
                (None, None, Modifier::empty()),
                (Some(muted), None, Modifier::empty()),
                (Some(accent), None, Modifier::BOLD),
                (Some(accent), None, Modifier::UNDERLINED),
                (Some(muted), None, Modifier::empty()),
                (Some(muted), None, Modifier::ITALIC),
                (Some(Color::Black), Some(title_bg), Modifier::BOLD),
                (None, None, Modifier::empty()),
                (Some(accent), None, Modifier::empty()),
            ];
            for (role, expected) in roles.into_iter().zip(expected) {
                let style = Theme { depth }.style(role);
                assert_eq!((style.fg, style.bg, style.add_modifier), expected, "{depth:?} {role:?}");
                assert!(!style.add_modifier.contains(Modifier::REVERSED));
            }
        }
    }

    #[test]
    fn question_focus_uses_color_instead_of_reverse_video() {
        use outrig::harness::{Choice, Question};
        let question = Question {
            text: "Choose".into(),
            choices: vec![Choice { label: "first".into(), description: "details".into() }],
            multiple: false, other: false, name: None, context: None,
        };
        for depth in [Depth::Ansi, Depth::Indexed, Depth::Truecolor] {
            let theme = Theme { depth };
            let (rows, _) = themed_question_rows(&question, 80, Some(0), &[], theme);
            assert_eq!(rows[1].style, theme.focus());
            assert_eq!(rows[2].style, theme.secondary());
            assert!(!rows[1].style.add_modifier.contains(Modifier::REVERSED));
        }
        let (rows, _) = question_rows(&question, 80, Some(0), &[]);
        assert_eq!(rows[1].style.add_modifier, Modifier::REVERSED);
    }

    #[test]
    fn colored_detail_and_viewport_do_not_color_neighbor_rows() {
        let theme = Theme { depth: Depth::Truecolor };
        let mut buf = Buffer::empty(Rect::new(0, 0, 36, 4));
        let lines = VecDeque::from([Line::raw("uncolored detail")]);
        draw_detail(&mut buf, &lines, 0, 0, theme);
        assert_eq!(buf[(0, 0)].bg, Color::Rgb(118, 118, 118));
        assert_eq!(buf[(0, 1)].bg, Color::Reset);
        assert_eq!(buf[(0, 2)].bg, Color::Reset);
        assert_eq!(buf[(0, 1)].fg, Color::Reset);
        let status = Shown { text: "ready".into(), busy: false };
        let mut viewport = Buffer::empty(Rect::new(0, 0, 36, 2));
        let input = layout(&Editor::default(), 36);
        draw_viewport(&mut viewport, &status, 0, "hint", Some(&input), theme);
        assert_eq!(viewport[(0, 0)].fg, Color::Reset);
        assert_eq!(viewport[(0, 1)].fg, Color::Rgb(155, 95, 165));
        assert_eq!(viewport[(2, 1)].fg, Color::Reset);
    }

    /// Emit cells from the actual renderer for the visual captures in
    /// doc/reference/images. Run only when the screenshot directory is set.
    #[test]
    fn export_visual_fixture() {
        let Ok(dir) = std::env::var("OUTRIG_SCREENSHOT_DIR") else { return };
        for (name, theme) in [
            ("light-ansi", Theme { depth: Depth::Ansi }),
            ("dark-truecolor", Theme { depth: Depth::Truecolor }),
        ] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 78, 23));
            let entries = [
                Entry::new(Kind::User, "How does the screen render `run-new` output?"),
                Entry::titled(Kind::Thinking, "Thinking", "Checking the terminal layout and color depth."),
                Entry::new(Kind::Agent, "# Rendering the conversation\n\nThe **user** has a prompt. Agent replies can link to [the CLI guide](doc/reference/cli.md), and inline `code` has its own color.\n\n> Quoted context stays distinct without a tinted row.\n\n```rust\nlet theme = Theme::from_env();\nprintln!(\"ready\");\n```\n\nNext, the status and input stay separate from the response."),
                Entry::new(Kind::Note, "[tool] cargo test finished"),
            ];
            let mut y = 0;
            for entry in &entries {
                for line in entry_lines(entry, 78, theme, false) {
                    if y >= 20 { break; }
                    buf.set_line(0, y, &line, 78);
                    y += 1;
                }
            }
            let status = Shown { text: "Ready · 4 messages".into(), busy: false };
            let input = layout(&Editor::default(), 78);
            let mut viewport = Buffer::empty(Rect::new(0, 21, 78, 2));
            draw_viewport(&mut viewport, &status, 0, "Ctrl-O detail", Some(&input), theme);
            for row in 21..23 {
                for col in 0..78 {
                    buf[(col, row)] = viewport[(col, row)].clone();
                }
            }
            let rows: Vec<Vec<_>> = (0..23).map(|row| (0..78).map(|col| {
                let cell = &buf[(col, row)];
                serde_json::json!([cell.symbol(), format!("{:?}", cell.fg),
                    format!("{:?}", cell.bg), format!("{:?}", cell.modifier)])
            }).collect()).collect();
            std::fs::write(format!("{dir}/{name}.json"), serde_json::to_vec(&rows).unwrap()).unwrap();
        }
    }

    /// Each row as ratatui would draw it, whatever its styling.
    fn texts_of(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn text_wraps_after_the_last_space_that_fits() {
        assert_eq!(wrap("the quick brown fox", 10), ["the quick ", "brown fox"]);
        assert_eq!(wrap("a  b", 2), ["a ", "b"]);
        assert_eq!(wrap("one\n\ntwo", 10), ["one", "", "two"]);
        assert_eq!(wrap("", 10), [""]);
    }

    #[test]
    fn a_word_longer_than_a_row_is_broken_anywhere() {
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("ab cdefghij", 4), ["ab ", "cdef", "ghij"]);
    }

    /// Rows are measured as ratatui draws: a wide character takes two cells
    /// and never straddles a row, and what ratatui leaves out takes none.
    #[test]
    fn rows_are_measured_as_drawn() {
        assert_eq!(wrap("日本語の", 5), ["日本", "語の"]);
        assert_eq!(wrap("a\u{7}b\u{200b}c", 2), ["ab", "c"]);
        assert_eq!(wrap("\tx", 8), ["    x"]);
        assert_eq!(wrap("ab\tx", 8), ["ab  x"]);
        for text in [
            "日本語の text\twith\u{7}tabs",
            "e\u{301}e\u{301}e\u{301}",
            "a b c d e",
        ] {
            for width in 1..12 {
                for row in wrap(text, width) {
                    assert!(cells(&row) <= width.max(2), "{row:?} at {width}");
                }
            }
        }
    }

    /// Drawn into a buffer as wide as it was wrapped for, no row of an entry
    /// runs past the edge: what is measured is what is drawn.
    #[test]
    fn a_drawn_entry_fits_its_rows() {
        let entry = Entry::new(Kind::Agent, "日本語 and\ttabs, wide and narrow, wrapped");
        for width in 3..20u16 {
            let lines = entry_lines(&entry, width, Theme::plain(), false);
            let mut buf = Buffer::empty(Rect::new(0, 0, width, lines.len() as u16));
            for (i, line) in lines.iter().enumerate() {
                let (end, _) = buf.set_line(0, i as u16, line, width);
                assert!(end <= width);
                assert_eq!(usize::from(end), line.width(), "{line:?} at {width}");
            }
        }
    }

    #[test]
    fn only_agent_and_thinking_text_are_markdown_and_their_source_is_untouched() {
        let source = "**bold** and `code`";
        for kind in [
            Kind::User,
            Kind::Detail,
            Kind::Trace,
            Kind::Note,
            Kind::Error,
        ] {
            let rows = entry_lines(&Entry::new(kind, source), 80, Theme::plain(), false);
            assert!(texts_of(&rows).join("\n").contains(source), "{kind:?}");
        }
        let entry = Entry::new(Kind::Agent, source);
        let rows = entry_lines(&entry, 80, Theme::plain(), false);
        assert_eq!(texts_of(&rows), ["bold and code"]);
        assert_eq!(entry.text, source);
        let dim = entry_lines(&entry, 80, Theme::plain(), true);
        assert!(dim[0].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(rows[0].spans, dim[0].spans);
        // A following entry has neither the agent's bold nor its code style.
        let next = entry_lines(&Entry::new(Kind::Agent, "plain"), 80, Theme::plain(), false);
        assert_eq!(next[0].spans.last().unwrap().style, Style::new());
    }

    #[test]
    fn thinking_is_labeled_indented_and_dim_even_without_color() {
        for theme in [Theme::plain(), Theme { depth: Depth::Ansi }] {
            let entry = Entry::titled(Kind::Thinking, "Thinking", "**Reading** the code");
            let rows = entry_lines(&entry, 80, theme, false);
            assert_eq!(texts_of(&rows), ["Thinking", "  Reading the code"]);
            if theme.depth == Depth::Plain {
                assert!(rows[0].style.add_modifier.contains(Modifier::DIM));
                assert!(rows[1].style.add_modifier.contains(Modifier::DIM));
            } else {
                assert_eq!(rows[0].style.fg, Some(Color::DarkGray));
                assert_eq!(rows[1].style.fg, Some(Color::DarkGray));
            }
            let explicit = entry_lines(
                &Entry::new(Kind::Agent, "Reading the code"),
                80,
                theme,
                false,
            );
            assert!(!explicit[0].style.add_modifier.contains(Modifier::DIM));
            assert_eq!(entry.text, "**Reading** the code");
        }
    }

    #[test]
    fn thinking_markdown_fits_even_a_one_cell_terminal() {
        let entry = Entry::titled(
            Kind::Thinking,
            "Thinking",
            "**日本語**\n\n```py\nx = 1\n```",
        );
        for width in 1..20 {
            let rows = entry_lines(&entry, width, Theme::plain(), false);
            assert!(
                rows.iter().all(|line| line.width() <= usize::from(width)),
                "{width}: {rows:?}"
            );
        }
    }

    #[test]
    fn indented_wide_question_details_remain_visible_at_narrow_widths() {
        use outrig::harness::{Choice, Question, QuestionContext};
        for text in ["日", "🦀", "a日🦀b", "\t\u{ff9e}", "a\n\t\u{ff9e}"] {
            let question = Question {
                text: "Q".into(),
                choices: vec![Choice {
                    label: "A".into(),
                    description: text.into(),
                }],
                multiple: false,
                other: false,
                name: None,
                context: Some(QuestionContext {
                    description: text.into(),
                    references: vec![],
                }),
            };
            for width in 2..12 {
                for modal in [true, false] {
                    let lines = if modal {
                        question_rows(&question, width, Some(0), &[false]).0
                    } else {
                        entry_lines(
                            &Entry::asked("Question".into(), question.clone()),
                            width as u16,
                            Theme::plain(),
                            false,
                        )
                    };
                    let mut buf = Buffer::empty(Rect::new(0, 0, width as u16, lines.len() as u16));
                    for (y, line) in lines.iter().enumerate() {
                        assert!(line.width() <= width, "{width}: {line:?}");
                        buf.set_line(0, y as u16, line, width as u16);
                    }
                    let details: String = rows_of(&buf)
                        .iter()
                        .enumerate()
                        .filter(|(y, _)| lines[*y].style.add_modifier.contains(Modifier::DIM))
                        .flat_map(|(_, row)| row.chars().filter(|c| !c.is_whitespace()))
                        .collect();
                    let expected: String = text
                        .repeat(2)
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    assert_eq!(details, expected, "width {width}, modal {modal}");
                    for y in 0..buf.area.height {
                        for x in 0..buf.area.width {
                            if ["日", "🦀"].contains(&buf[(x, y)].symbol()) {
                                assert!(buf[(x, y)].modifier.contains(Modifier::DIM));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn asked_question_scrollback_keeps_plain_text_hierarchy_in_both_themes() {
        use outrig::harness::{Choice, Question, QuestionContext, QuestionReference};
        let entry = Entry::asked(
            "Question q-7k3f · main".into(),
            Question {
                text: "Which?\n**Literal text**".into(),
                choices: vec![Choice {
                    label: "Option".into(),
                    description: "Explanation".into(),
                }],
                multiple: false,
                other: false,
                name: None,
                context: Some(QuestionContext {
                    description: "Background".into(),
                    references: vec![QuestionReference {
                        path: "src/main.rs".into(),
                        line: Some(2),
                        end_line: None,
                        description: "Reference".into(),
                    }],
                }),
            },
        );
        for theme in [Theme::plain(), Theme { depth: Depth::Ansi }] {
            let lines = entry_lines(&entry, 80, theme, false);
            let mut buf = Buffer::empty(Rect::new(0, 0, 80, lines.len() as u16));
            for (n, line) in lines.iter().enumerate() {
                buf.set_line(0, n as u16, line, 80);
            }
            assert_eq!(
                rows_of(&buf),
                [
                    "Question q-7k3f · main",
                    "  Which?",
                    "  **Literal text**",
                    "    Background",
                    "    src/main.rs:2 Reference",
                    "  1. Option",
                    "      Explanation",
                ]
            );
            for (y, x, modifier) in [
                (0, 0, Modifier::BOLD),
                (1, 2, Modifier::BOLD),
                (2, 2, Modifier::BOLD),
                (3, 4, Modifier::DIM),
                (4, 4, Modifier::DIM),
                (5, 2, Modifier::empty()),
                (6, 6, Modifier::DIM),
            ] {
                assert_eq!(buf[(x, y)].modifier, if theme.depth != Depth::Plain && modifier == Modifier::DIM { Modifier::empty() } else { modifier });
                if theme.depth == Depth::Plain {
                    assert_eq!(buf[(x, y)].fg, Color::Reset);
                }
            }
            for width in 1..30 {
                let lines = entry_lines(&entry, width, theme, false);
                assert!(lines.iter().all(|l| l.width() <= usize::from(width)));
            }
        }
        let settled = Entry::titled(Kind::Question, "Question q-7k3f settled", "Answered: Option");
        let lines = entry_lines(&settled, 80, Theme::plain(), false);
        assert_eq!(
            texts_of(&lines),
            ["Question q-7k3f settled", "  Answered: Option"]
        );
        assert!(
            !lines[1]
                .spans
                .last()
                .unwrap()
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn a_users_message_is_set_apart_and_marked() {
        let entry = Entry::new(Kind::User, "count the files\nby crate");
        assert_eq!(
            texts_of(&entry_lines(&entry, 40, Theme::plain(), false)),
            ["", "› count the files", "  by crate"]
        );
    }

    #[test]
    fn a_detail_entry_is_titled_and_indented() {
        let entry = Entry::titled(Kind::Detail, "python · execution 7", "x = 1\nprint(x)");
        assert_eq!(
            texts_of(&entry_lines(&entry, 40, Theme::plain(), false)),
            ["python · execution 7", "  x = 1", "  print(x)"]
        );
        let bare = Entry::titled(Kind::Detail, "round 2", "");
        assert_eq!(
            texts_of(&entry_lines(&bare, 40, Theme::plain(), false)),
            ["round 2"]
        );
    }

    #[test]
    fn the_input_box_places_the_cursor_where_it_is_drawn() {
        let laid = |rows: &[&str], cursor| Layout {
            rows: rows.iter().map(|row| row.to_string()).collect(),
            cursor,
        };
        assert_eq!(input_rows("", 0, 10), laid(&[""], (0, 0)));
        assert_eq!(input_rows("abc", 1, 10), laid(&["abc"], (0, 1)));
        assert_eq!(
            input_rows("abcdef", 6, 3),
            laid(&["abc", "def", ""], (2, 0))
        );
        assert_eq!(input_rows("ab\ncd", 3, 10), laid(&["ab", "cd"], (1, 0)));
        // A wide character that does not fit starts the next row, cursor too.
        assert_eq!(input_rows("ab日", 2, 3), laid(&["ab", "日"], (1, 0)));
    }

    #[test]
    fn the_viewport_shows_the_status_the_hint_and_the_box() {
        let mut editor = Editor::default();
        editor.paste("hello\nworld");
        let input = layout(&editor, 30);
        let height = viewport_height(Some(&input));
        assert_eq!(height, 3);
        let mut buf = Buffer::empty(Rect::new(0, 5, 30, height));
        let status = Shown {
            text: "ready".into(),
            busy: false,
        };
        let cursor = draw_viewport(
            &mut buf,
            &status,
            0,
            "Ctrl-O detail",
            Some(&input),
            Theme::plain(),
        );
        assert_eq!(
            rows_of(&buf),
            ["ready            Ctrl-O detail", "› hello", "  world"]
        );
        assert_eq!(cursor, Some(Position::new(7, 7)));

        // Too narrow for both, the status wins; a busy session spins.
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 2));
        let busy = Shown {
            text: "Python running".into(),
            busy: true,
        };
        draw_viewport(&mut buf, &busy, 1, "Ctrl-O detail", None, Theme::plain());
        assert_eq!(rows_of(&buf), ["⠙ Python run", "input has en"]);
    }

    /// A box taller than [`BOX_ROWS`] shows the rows around the cursor.
    #[test]
    fn a_tall_box_scrolls_to_the_cursor() {
        let mut editor = Editor::default();
        let text = (0..12)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        editor.paste(&text);
        let input = layout(&editor, 20);
        assert_eq!(viewport_height(Some(&input)), 1 + BOX_ROWS as u16);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 1 + BOX_ROWS as u16));
        let status = Shown {
            text: String::new(),
            busy: false,
        };
        let cursor = draw_viewport(&mut buf, &status, 0, "", Some(&input), Theme::plain());
        let rows = rows_of(&buf);
        assert_eq!(rows[1], "  4");
        assert_eq!(rows[BOX_ROWS], "  11");
        assert_eq!(cursor, Some(Position::new(4, BOX_ROWS as u16)));
    }

    #[test]
    fn the_detail_view_follows_the_bottom_until_scrolled() {
        let lines: VecDeque<Line<'static>> =
            (0..10).map(|i| Line::raw(format!("line {i}"))).collect();
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, 4));
        assert_eq!(draw_detail(&mut buf, &lines, 0, 0, Theme::plain()), 0);
        assert_eq!(&rows_of(&buf)[1..], ["line 7", "line 8", "line 9"]);

        let mut buf = Buffer::empty(Rect::new(0, 0, 60, 4));
        assert_eq!(draw_detail(&mut buf, &lines, 2, 3, Theme::plain()), 2);
        assert_eq!(&rows_of(&buf)[1..], ["line 5", "line 6", "line 7"]);
        assert!(rows_of(&buf)[0].contains("3 earliest not kept"));

        // Past the top it stops at the first line.
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, 4));
        assert_eq!(draw_detail(&mut buf, &lines, 50, 0, Theme::plain()), 7);
        assert_eq!(rows_of(&buf)[1], "line 0");
    }

    #[test]
    fn plans_wrap_as_inert_subdued_text_above_a_separate_status_row() {
        let text = "Migration: 1/3 done · implement\n  [!] item \u{1b}[31m **not bold**\n    Reason: waiting\n    Expected: report.txt\n    Reported: actual.txt";
        let entry = Entry::new(Kind::Note, text);
        for width in 1..40 {
            let lines = entry_lines(&entry, width, Theme::plain(), false);
            let height = lines.len() as u16;
            let mut buf = Buffer::empty(Rect::new(0, 0, width, height + 2));
            for (i, line) in lines.iter().enumerate() {
                assert!(line.width() <= usize::from(width));
                buf.set_line(0, i as u16, line, width);
                assert!(
                    line.style.add_modifier.contains(Modifier::DIM)
                        || line
                            .spans
                            .iter()
                            .filter(|s| !s.content.is_empty())
                            .all(|s| s.style.add_modifier.contains(Modifier::DIM))
                );
            }
            let mut footer = Buffer::empty(Rect::new(0, height, width, 2));
            draw_viewport(
                &mut footer,
                &Shown {
                    text: "doing: implement".into(),
                    busy: false,
                },
                0,
                "",
                None,
                Theme::plain(),
            );
            buf.merge(&footer);
            assert_eq!(buf[(0, height)].symbol(), "d");
            assert!(
                buf.content
                    .iter()
                    .all(|cell| !cell.symbol().contains('\u{1b}'))
            );
            assert!(buf.content.iter().all(|cell| cell.fg == Color::Reset));
        }
    }
}
