//! Modal question state shared by the keyboard and drawing threads.
//! No terminal I/O, and no answer encoded as a command or ordinary user text.
use outrig::harness::{Answer, Question, Settle};
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;

use super::chooser::List;
use super::editor::Editor;
use super::render::{self, Theme};
use crate::cli::log_divert::strip_escapes;

#[derive(Default)]
pub(super) struct Dialogs {
    open: Vec<Pending>,
    active: Option<u64>,
    aside: bool,
    /// Last rendered width; paging has no visible position before the first layout.
    width: Option<u16>,
}
struct Pending {
    id: u64,
    label: String,
    asker: String,
    question: Question,
    focus: usize,
    selected: Vec<bool>,
    other: Option<String>,
    field: Option<Field>,
    submitting: bool,
    browse: isize,
}
struct Field {
    decline: bool,
    /// A seeded suggestion edit: Esc discards it instead of setting the dialog aside.
    editing_choice: bool,
    editor: Editor,
}
impl Pending {
    fn new(id: u64, label: String, asker: String, question: Question) -> Self {
        let field = question.choices.is_empty().then(|| Field {
            decline: false,
            editing_choice: false,
            editor: Editor::default(),
        });
        Self {
            id,
            label,
            asker,
            selected: vec![false; question.choices.len()],
            question,
            focus: 0,
            other: None,
            field,
            submitting: false,
            browse: 0,
        }
    }
    fn reply(&self) -> Settle {
        Settle::Reply(
            serde_json::to_value(Answer {
                choices: self
                    .question
                    .choices
                    .iter()
                    .zip(&self.selected)
                    .filter(|(_, selected)| **selected)
                    .map(|(c, _)| c.label.clone())
                    .collect(),
                text: self.other.clone(),
                by: "user".into(),
                chain: Vec::new(),
            })
            .expect("answer JSON"),
        )
    }
    fn choose(&mut self, n: usize) -> Option<Settle> {
        if n >= self.selected.len() {
            return None;
        }
        self.focus = n;
        if self.question.multiple {
            self.selected[n] = !self.selected[n];
            None
        } else {
            self.selected.fill(false);
            self.selected[n] = true;
            Some(self.reply())
        }
    }
}
impl Dialogs {
    pub fn asked(&mut self, id: u64, label: String, asker: String, q: Question, draft_empty: bool) {
        if self.open.iter().any(|p| p.id == id) {
            return;
        }
        self.open.push(Pending::new(id, label, asker, q));
        self.present(draft_empty);
    }
    pub fn closed(&mut self, id: u64, draft_empty: bool) {
        let was_active = self.active == Some(id);
        self.open.retain(|p| p.id != id);
        if was_active {
            self.active = None;
        }
        if self.open.is_empty() {
            self.aside = false;
        }
        self.present(was_active || draft_empty);
    }
    pub fn retry(&mut self, id: u64, draft_empty: bool) {
        if let Some(p) = self.open.iter_mut().find(|p| p.id == id) {
            p.submitting = false;
        }
        self.present(draft_empty);
    }
    pub fn sent(&mut self) {
        self.aside = false;
        self.present(true);
    }
    fn present(&mut self, draft_empty: bool) {
        if self.active.is_none() && draft_empty && !self.aside {
            self.active = self.open.iter().find(|p| !p.submitting).map(|p| p.id);
        }
    }
    pub fn visible(&self) -> bool {
        self.active.is_some()
    }
    pub fn hint(&self) -> Option<String> {
        let p = self.open.iter().find(|p| !p.submitting)?;
        Some(format!(
            "{} has asked {} question{} · Ctrl-Q answer",
            safe(&p.asker),
            self.open.len(),
            if self.open.len() == 1 { "" } else { "s" }
        ))
    }
    pub fn paste(&mut self, text: &str) {
        if let Some(p) = self.open.iter_mut().find(|p| Some(p.id) == self.active)
            && let Some(field) = &mut p.field
        {
            p.browse = 0;
            field.editor.paste(text);
        }
    }
    /// Global control keys are dispatched by the keyboard before this method.
    pub fn key(&mut self, mut key: KeyEvent) -> Option<(u64, Settle)> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        // Newline bytes (including typed-ahead input) arrive as Ctrl-J. Confirm
        // before Editor::submit can take the text out of the field.
        if key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL) {
            key.code = KeyCode::Enter;
            key.modifiers
                .remove(KeyModifiers::CONTROL | KeyModifiers::ALT);
        }
        let index = self.open.iter().position(|p| Some(p.id) == self.active)?;
        if key.code == KeyCode::Esc {
            let p = &mut self.open[index];
            if p.field.as_ref().is_some_and(|f| f.editing_choice) {
                p.field = None;
                p.browse = 0;
                return None;
            }
            self.active = None;
            self.aside = true;
            return None;
        }
        // Switching works in a field too; literal tab belongs to neither field.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let step =
                if key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.open.len() - 1
                } else {
                    1
                };
            for n in 1..=self.open.len() {
                let next = (index + step * n) % self.open.len();
                if !self.open[next].submitting {
                    self.active = Some(self.open[next].id);
                    break;
                }
            }
            return None;
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            // Reconcile against the latest wrapped bounds before *each* key,
            // including repeat bursts that arrive between drawing frames.
            let view = self.view(self.width?)?;
            let row = view.list.focus;
            let next = if key.code == KeyCode::PageUp {
                row.saturating_sub(1)
            } else {
                (row + 1).min(view.list.rows.len().saturating_sub(1))
            };
            self.open[index].browse += next as isize - row as isize;
            return None;
        }
        let p = &mut self.open[index];
        // Any field edit or cursor movement returns to its caret. Keep paging
        // deliberate, but never accept text into an invisible field.
        p.browse = 0;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('n') => {
                    let id = p.id;
                    p.submitting = true;
                    self.active = None;
                    self.present(true);
                    return Some((id, Settle::Fail("not relevant".into())));
                }
                KeyCode::Char('r') => {
                    p.field = Some(Field {
                        decline: true,
                        editing_choice: false,
                        editor: Editor::default(),
                    });
                    return None;
                }
                _ => {}
            }
        }
        let result = if let Some(field) = &mut p.field {
            if key.code == KeyCode::Char('b')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && (field.decline || !p.question.choices.is_empty())
            {
                p.field = p.question.choices.is_empty().then(|| Field {
                    decline: false,
                    editing_choice: false,
                    editor: Editor::default(),
                });
                return None;
            }
            if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::ALT) {
                let text = field.editor.text().to_string();
                if field.decline {
                    Some(Settle::Fail(text))
                } else if p.question.multiple && !p.question.choices.is_empty() {
                    // An empty edit removes previously committed Other text;
                    // the offered choices (including none) are still valid.
                    p.other = (!text.trim().is_empty()).then_some(text);
                    p.field = None;
                    p.focus = 0;
                    None
                } else if text.trim().is_empty() {
                    None
                } else {
                    p.other = Some(text);
                    p.selected.fill(false);
                    Some(p.reply())
                }
            } else {
                // Ctrl-D/C in a field must not end input or clear a draft.
                let _ = field.editor.key(key);
                None
            }
        } else {
            if key.code == KeyCode::Char('e')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && p.question.other
                && let Some(choice) = p.question.choices.get(p.focus)
            {
                let mut editor = Editor::default();
                editor.paste(&choice.label);
                p.field = Some(Field {
                    decline: false,
                    editing_choice: true,
                    editor,
                });
                return None;
            }
            let count = p.question.choices.len() + usize::from(p.question.other);
            match key.code {
                KeyCode::Up => {
                    p.focus = p.focus.saturating_sub(1);
                    None
                }
                KeyCode::Down => {
                    p.focus = (p.focus + 1).min(count.saturating_sub(1));
                    None
                }
                KeyCode::Char(c @ '1'..='9') => p.choose((c as u8 - b'1') as usize),
                KeyCode::Char(' ') if p.focus < p.selected.len() => {
                    if p.question.multiple {
                        p.selected[p.focus] = !p.selected[p.focus];
                    }
                    None
                }
                KeyCode::Enter | KeyCode::Char(' ')
                    if p.focus == p.selected.len() && p.question.other =>
                {
                    let mut editor = Editor::default();
                    if let Some(text) = &p.other {
                        editor.paste(text);
                    }
                    p.field = Some(Field {
                        decline: false,
                        editing_choice: false,
                        editor,
                    });
                    None
                }
                KeyCode::Enter if p.question.multiple => Some(p.reply()),
                KeyCode::Enter => p.choose(p.focus),
                _ => None,
            }
        };
        let id = p.id;
        if let Some(answer) = result {
            p.submitting = true;
            self.active = None;
            self.present(true);
            Some((id, answer))
        } else {
            None
        }
    }
    pub fn view(&mut self, width: u16) -> Option<View> {
        self.view_themed(width, Theme::plain())
    }

    pub fn view_themed(&mut self, width: u16, theme: Theme) -> Option<View> {
        self.width = Some(width);
        let index = self.open.iter().position(|p| Some(p.id) == self.active)?;
        let outstanding = self.open.len();
        let can_switch = self.open.iter().filter(|p| !p.submitting).count() > 1;
        let p = &mut self.open[index];
        let width = usize::from(width).max(1);
        let mut list = List::default();
        (list.rows, list.focus) =
            render::themed_question_rows(&p.question, width, Some(p.focus), &p.selected, theme);
        if p.question.other && !p.question.choices.is_empty() {
            if p.focus == p.selected.len() {
                list.focus = list.rows.len();
            }
            list.rows.extend(render::question_row(
                &format!(
                    "{} Other{}",
                    if p.focus == p.selected.len() {
                        ">"
                    } else {
                        " "
                    },
                    p.other.as_ref().map_or(String::new(), |t| format!(": {t}"))
                ),
                width,
                0,
                if p.focus == p.selected.len() {
                    theme.focus()
                } else {
                    Style::new()
                },
            ));
        }
        if let Some(field) = &p.field {
            list.rows.push(
                if field.decline {
                    "Decline reason:"
                } else {
                    "Your answer:"
                }
                .into(),
            );
            let layout = render::field_layout(&field.editor, width as u16);
            let start = list.rows.len();
            list.rows.extend(layout.rows.into_iter().map(Line::raw));
            list.focus = start + layout.cursor.0;
            list.cursor = Some((list.focus, layout.cursor.1));
        }
        let anchor = list.focus;
        list.focus = anchor
            .saturating_add_signed(p.browse)
            .min(list.rows.len().saturating_sub(1));
        // Store the clamped offset as well. A resize can reduce the bounds even
        // with no paging key, and must not leave reverse-navigation debt.
        p.browse = list.focus as isize - anchor as isize;
        let has_choices = !p.question.choices.is_empty();
        let mut hints = vec![
            if p.field.as_ref().is_some_and(|f| f.editing_choice) {
                "Esc choices"
            } else {
                "Esc aside"
            },
            if p.field.is_some() || p.question.multiple {
                "Enter confirm"
            } else {
                "Enter pick"
            },
        ];
        if can_switch {
            hints.push("Tab next");
        }
        hints.extend(["Ctrl-N not relevant", "Ctrl-R decline"]);
        if let Some(field) = &p.field {
            if has_choices {
                hints.push("Ctrl-B choices");
            } else if field.decline {
                hints.push("Ctrl-B answer");
            }
        } else if has_choices {
            hints.push("↑↓/1-9 choose");
            if p.question.multiple {
                hints.push("Space toggle");
            }
            if p.question.other && p.focus < p.selected.len() {
                hints.push("Ctrl-E edit");
            }
        }
        let hint = hints.join(" · ");
        Some(View {
            theme,
            title: format!(
                "{} · {} · {} of {}",
                safe(&p.asker),
                safe(&p.label),
                index + 1,
                outstanding
            ),
            footer: render::wrap(&hint, width),
            scrolling_footer: render::wrap(&format!("PgUp/PgDn scroll · {hint}"), width),
            list,
        })
    }
}
fn safe(text: &str) -> String {
    strip_escapes(text)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}
pub(super) struct View {
    theme: Theme,
    title: String,
    footer: Vec<String>,
    scrolling_footer: Vec<String>,
    list: List,
}
impl View {
    pub(super) fn copy(theme: Theme, rows: Vec<Line<'static>>, focus: usize) -> Self {
        Self {
            theme,
            title: "Copy source".into(),
            footer: vec!["Enter copy · Esc cancel · ↑↓ choose".into()],
            scrolling_footer: vec!["Enter copy · Esc cancel · ↑↓ scroll".into()],
            list: List {
                rows,
                focus,
                cursor: None,
            },
        }
    }
    pub fn height(&self, terminal_height: u16) -> u16 {
        // Half the terminal, with a nine-row floor independent of the input box.
        // Keep three conversation rows where possible; on tiny terminals prefer
        // a status, title and body, plus the viewport's one conversation row.
        let available = terminal_height
            .saturating_sub(3)
            .max(3)
            .min(terminal_height.saturating_sub(1));
        let budget = (terminal_height / 2).max(9).min(available);
        (self.list.rows.len() + 2 + self.footer.len().min(2)).min(usize::from(budget)) as u16
    }
    fn layout(&self, height: u16) -> (&[String], u16) {
        let max_footer = usize::from(height.saturating_sub(3)).min(2);
        let body = height.saturating_sub(2 + self.footer.len().min(max_footer) as u16);
        let footer = if self.list.rows.len() > usize::from(body) {
            &self.scrolling_footer
        } else {
            &self.footer
        };
        let footer = &footer[..footer.len().min(max_footer)];
        (footer, height.saturating_sub(2 + footer.len() as u16))
    }
    /// The caller draws the status row; this replaces only the input box.
    pub fn draw(&self, buf: &mut Buffer) -> Option<Position> {
        let area = buf.area;
        if area.height <= 1 || area.width == 0 {
            return None;
        }
        let style = self.theme.secondary();
        buf.set_stringn(
            area.x,
            area.y + 1,
            "─".repeat(usize::from(area.width)),
            usize::from(area.width),
            style,
        );
        let (footer, body_height) = self.layout(area.height);
        let range = self.list.visible_range(body_height);
        let title = if !range.is_empty() && range.len() < self.list.rows.len() {
            format!(
                "rows {}-{} of {} · {}",
                range.start + 1,
                range.end,
                self.list.rows.len(),
                self.title
            )
        } else {
            self.title.clone()
        };
        buf.set_stringn(
            area.x,
            area.y + 1,
            format!("─ {title} "),
            usize::from(area.width),
            Style::new()
                .add_modifier(Modifier::BOLD)
                .remove_modifier(Modifier::DIM),
        );
        if area.height <= 2 {
            return None;
        }
        let footer_y = area.bottom() - footer.len() as u16;
        for (n, row) in footer.iter().enumerate() {
            buf.set_stringn(
                area.x,
                footer_y + n as u16,
                row,
                usize::from(area.width),
                style,
            );
        }
        self.list
            .draw(buf, Rect::new(area.x, area.y + 2, area.width, body_height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use outrig::harness::Choice;
    fn q(multiple: bool, other: bool) -> Question {
        Question {
            text: "Which?".into(),
            choices: vec![
                Choice {
                    label: "one".into(),
                    description: "first".into(),
                },
                Choice {
                    label: "two".into(),
                    description: "second".into(),
                },
            ],
            multiple,
            other,
            context: None,
            name: None,
        }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn opened(question: Question) -> Dialogs {
        let mut d = Dialogs::default();
        d.asked(1, "q-7k3f".into(), "main".into(), question, true);
        d
    }
    fn answer(result: Option<(u64, Settle)>) -> Answer {
        let (_, Settle::Reply(value)) = result.expect("answered") else {
            panic!("not a reply")
        };
        serde_json::from_value(value).unwrap()
    }
    fn assert_form(d: &mut Dialogs, markers: &[&str], footer: &str) {
        // Keep the footer on one line so this checks its exact text, not wrapping.
        let view = d.view(300).unwrap();
        let rows: Vec<_> = view.list.rows.iter().map(ToString::to_string).collect();
        let choices: Vec<_> = rows
            .iter()
            .filter(|row| row.contains("1. one") || row.contains("2. two"))
            .map(String::as_str)
            .collect();
        assert_eq!(choices, markers);
        assert_eq!(view.footer, [footer]);
        assert_eq!(
            view.scrolling_footer,
            [format!("PgUp/PgDn scroll · {footer}")]
        );
    }

    #[test]
    fn focused_suggestion_can_be_edited_into_a_single_text_answer() {
        let mut d = opened(q(false, true));
        d.open[0].selected[0] = true; // A previous choice whose submission failed.
        d.open[0].other = Some("old text".into());
        d.key(key(KeyCode::Down));
        assert!(d.key(ctrl('e')).is_none());
        let field = d.open[0].field.as_ref().expect("editing suggestion");
        assert_eq!(field.editor.text(), "two");
        assert_eq!(d.view(300).unwrap().footer, [
            "Esc choices · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · Ctrl-B choices"
        ]);
        d.paste(" with changes");
        let a = answer(d.key(key(KeyCode::Enter)));
        assert!(a.choices.is_empty());
        assert_eq!(a.text.as_deref(), Some("two with changes"));
        assert_eq!(a.by, "user");
    }

    #[test]
    fn edited_suggestion_joins_ticked_choices_in_a_multi_select_answer() {
        for selected in [false, true] {
            let mut d = opened(q(true, true));
            if selected {
                d.key(key(KeyCode::Char('1')));
            }
            d.key(key(KeyCode::Down));
            d.key(ctrl('e'));
            assert_eq!(d.open[0].field.as_ref().unwrap().editor.text(), "two");
            d.paste(" with context");
            assert!(d.key(key(KeyCode::Enter)).is_none());
            assert!(d.open[0].field.is_none());
            assert_eq!(d.open[0].selected, [selected, false]);
            let a = answer(d.key(key(KeyCode::Enter)));
            let expected = if selected { vec!["one"] } else { vec![] };
            assert_eq!(a.choices, expected);
            assert_eq!(a.text.as_deref(), Some("two with context"));
        }
    }

    #[test]
    fn cancelling_a_suggestion_edit_preserves_focus_selections_and_other_text() {
        for multiple in [false, true] {
            for cancel in [key(KeyCode::Esc), ctrl('b')] {
                let mut d = opened(q(multiple, true));
                // Preserve even a selection left behind by a failed submission.
                d.open[0].selected[0] = true;
                d.open[0].other = Some("earlier Other text".into());
                d.key(key(KeyCode::Down));
                d.key(ctrl('e'));
                assert_eq!(d.open[0].field.as_ref().unwrap().editor.text(), "two");
                d.paste(" discarded");
                assert!(d.key(cancel).is_none());
                assert!(d.visible());
                assert!(d.open[0].field.is_none());
                assert_eq!(d.open[0].focus, 1);
                assert_eq!(d.open[0].selected, [true, false]);
                assert_eq!(d.open[0].other.as_deref(), Some("earlier Other text"));
                d.key(ctrl('e'));
                assert_eq!(d.open[0].field.as_ref().unwrap().editor.text(), "two");
            }
        }
    }

    #[test]
    fn suggestion_edit_is_only_offered_for_choices_that_allow_other() {
        for multiple in [false, true] {
            let mut d = opened(q(multiple, false));
            assert!(d.key(ctrl('e')).is_none());
            assert!(d.open[0].field.is_none());
            assert!(!d.view(300).unwrap().footer.join(" ").contains("Ctrl-E"));
            assert_eq!(d.open[0].focus, 0);
            assert_eq!(d.open[0].selected, [false, false]);

            let mut d = opened(q(multiple, true));
            assert!(d.view(300).unwrap().footer.join(" ").contains("Ctrl-E edit"));
            d.key(key(KeyCode::Down));
            d.key(key(KeyCode::Down)); // Other is not an offered choice label.
            assert!(d.key(ctrl('e')).is_none());
            assert!(d.open[0].field.is_none());
            assert!(!d.view(300).unwrap().footer.join(" ").contains("Ctrl-E"));
            d.key(key(KeyCode::Enter));
            d.paste("Other text");
            d.key(ctrl('e')); // In a field this remains the editor's end-of-line key.
            assert_eq!(d.open[0].field.as_ref().unwrap().editor.text(), "Other text");
        }
    }

    #[test]
    fn free_form_markers_and_footer() {
        let mut question = q(false, false);
        question.choices.clear();
        let mut d = opened(question);
        assert_form(
            &mut d,
            &[],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline",
        );
        d.key(ctrl('r'));
        assert_form(
            &mut d,
            &[],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · Ctrl-B answer",
        );
        d.key(ctrl('b'));
        assert!(!d.open[0].field.as_ref().unwrap().decline);
    }

    #[test]
    fn single_choice_markers_and_footer() {
        let mut d = opened(q(false, false));
        assert_form(
            &mut d,
            &["> ( ) 1. one", "  ( ) 2. two"],
            "Esc aside · Enter pick · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose",
        );
        assert!(d.key(key(KeyCode::Char(' '))).is_none());
        assert!(d.open[0].selected.iter().all(|selected| !selected));
        assert_eq!(answer(d.key(key(KeyCode::Enter))).choices, ["one"]);
        d.retry(1, true);
        assert_form(
            &mut d,
            &["> (*) 1. one", "  ( ) 2. two"],
            "Esc aside · Enter pick · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose",
        );
    }

    #[test]
    fn single_with_other_markers_and_footer() {
        let mut d = opened(q(false, true));
        assert_form(
            &mut d,
            &["> ( ) 1. one", "  ( ) 2. two"],
            "Esc aside · Enter pick · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose · Ctrl-E edit",
        );
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Enter));
        assert_form(
            &mut d,
            &["  ( ) 1. one", "  ( ) 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · Ctrl-B choices",
        );
        d.key(ctrl('b'));
        assert!(d.open[0].field.is_none());
    }

    #[test]
    fn multi_choice_markers_and_footer() {
        let mut d = opened(q(true, false));
        assert_form(
            &mut d,
            &["> [ ] 1. one", "  [ ] 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose · Space toggle",
        );
        d.key(key(KeyCode::Char(' ')));
        assert_form(
            &mut d,
            &["> [x] 1. one", "  [ ] 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose · Space toggle",
        );
        d.key(ctrl('r'));
        assert_form(
            &mut d,
            &["> [x] 1. one", "  [ ] 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · Ctrl-B choices",
        );
    }

    #[test]
    fn multi_with_other_markers_and_footer() {
        let mut d = opened(q(true, true));
        assert_form(
            &mut d,
            &["> [ ] 1. one", "  [ ] 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose · Space toggle · Ctrl-E edit",
        );
        d.key(key(KeyCode::Char('1')));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Enter));
        assert_form(
            &mut d,
            &["  [x] 1. one", "  [ ] 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · Ctrl-B choices",
        );
        d.paste("another");
        d.key(key(KeyCode::Enter));
        assert_form(
            &mut d,
            &["> [x] 1. one", "  [ ] 2. two"],
            "Esc aside · Enter confirm · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose · Space toggle · Ctrl-E edit",
        );
    }

    #[test]
    fn next_question_hint_requires_another_answerable_question() {
        let mut d = opened(q(false, false));
        d.asked(2, "q-9h2m".into(), "child".into(), q(false, false), true);
        assert_form(
            &mut d,
            &["> ( ) 1. one", "  ( ) 2. two"],
            "Esc aside · Enter pick · Tab next · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose",
        );
        assert_eq!(d.view(80).unwrap().title, "main · q-7k3f · 1 of 2");
        d.key(key(KeyCode::Tab));
        assert_eq!(d.active, Some(2));
        assert_eq!(d.view(80).unwrap().title, "child · q-9h2m · 2 of 2");
        d.key(key(KeyCode::Enter));
        assert_form(
            &mut d,
            &["> ( ) 1. one", "  ( ) 2. two"],
            "Esc aside · Enter pick · Ctrl-N not relevant · Ctrl-R decline · ↑↓/1-9 choose",
        );
    }

    #[test]
    fn arrival_respects_drafts_and_aside_until_submit_or_explicit_reopen() {
        let mut d = Dialogs::default();
        d.asked(1, "q-7k3f".into(), "main".into(), q(false, false), false);
        assert!(!d.visible());
        assert!(d.hint().unwrap().contains("main has asked 1 question"));
        d.sent();
        assert!(d.visible());
        d.key(key(KeyCode::Esc));
        assert!(!d.visible());
        d.asked(2, "q-9h2m".into(), "main".into(), q(false, false), true);
        assert!(
            !d.visible(),
            "another question must not steal the keyboard after Esc"
        );
        assert!(d.hint().unwrap().contains("2 questions"));
        d.sent();
        assert_eq!(d.active, Some(1));
        assert!(d.view(80).unwrap().title.contains("1 of 2"));
        d.key(key(KeyCode::Tab));
        assert_eq!(d.active, Some(2));
        d.key(key(KeyCode::BackTab));
        assert_eq!(d.active, Some(1));
        d.key(key(KeyCode::Enter));
        assert_eq!(d.active, Some(2));
        d.closed(1, true);
        assert!(d.view(80).unwrap().title.contains("1 of 1"));
    }
    #[test]
    fn empty_input_presents_at_once_and_single_choice_accepts_arrows_or_numbers() {
        let mut d = opened(q(false, false));
        assert!(d.visible());
        d.key(key(KeyCode::Down));
        let a = answer(d.key(key(KeyCode::Enter)));
        assert_eq!(a.choices, ["two"]);
        assert_eq!(a.by, "user");
        assert!(!d.visible(), "an in-flight answer cannot be sent twice");
        let mut d = opened(q(false, false));
        assert_eq!(answer(d.key(key(KeyCode::Char('1')))).choices, ["one"]);
    }
    #[test]
    fn multi_select_toggles_and_orders_choices_and_can_confirm_none() {
        let mut d = opened(q(true, false));
        assert!(d.key(key(KeyCode::Char('2'))).is_none());
        d.key(key(KeyCode::Up));
        d.key(key(KeyCode::Char(' ')));
        let a = answer(d.key(key(KeyCode::Enter)));
        assert_eq!(a.choices, ["one", "two"]);
        let mut d = opened(q(true, false));
        d.key(key(KeyCode::Char('1')));
        d.key(key(KeyCode::Char('1')));
        assert!(answer(d.key(key(KeyCode::Enter))).choices.is_empty());
    }
    #[test]
    fn free_text_digits_spaces_and_other_are_structured_not_parsed_as_commands() {
        let mut free = q(false, false);
        free.choices.clear();
        let mut d = opened(free);
        d.key(key(KeyCode::Char('1')));
        d.key(key(KeyCode::Char(' ')));
        d.paste("2 /answer --decline");
        d.key(ctrl('b')); // In a free-form answer this is the editor's cursor-left, not discard.
        let a = answer(d.key(key(KeyCode::Enter)));
        assert_eq!(a.text.as_deref(), Some("1 2 /answer --decline"));
        assert!(a.choices.is_empty());
        let mut d = opened(q(true, true));
        d.key(key(KeyCode::Char('1')));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Enter));
        d.paste("another 3");
        assert!(d.key(key(KeyCode::Enter)).is_none());
        let a = answer(d.key(key(KeyCode::Enter)));
        assert_eq!(a.choices, ["one"]);
        assert_eq!(a.text.as_deref(), Some("another 3"));
    }
    #[test]
    fn declines_work_even_inside_a_free_form_field_and_preserve_the_reason() {
        let mut free = q(false, false);
        free.choices.clear();
        let mut d = opened(free.clone());
        let (_, Settle::Fail(reason)) = d.key(ctrl('n')).unwrap() else {
            panic!("not declined")
        };
        assert_eq!(reason, "not relevant");
        let mut d = opened(free);
        d.key(ctrl('r'));
        d.paste(" I don't know  ");
        let (_, Settle::Fail(reason)) = d.key(key(KeyCode::Enter)).unwrap() else {
            panic!("not declined")
        };
        assert_eq!(reason, " I don't know  ");
    }
    #[test]
    fn cancellation_drops_a_half_answer_and_moves_on_but_does_not_reopen_aside() {
        let mut d = opened(q(true, true));
        d.asked(
            2,
            "q-9h2m".into(),
            "child via main".into(),
            q(true, false),
            true,
        );
        d.key(ctrl('r'));
        d.paste("half an answer");
        d.closed(1, true);
        assert_eq!(d.active, Some(2));
        assert!(d.open[0].field.is_none());
        d.key(key(KeyCode::Esc));
        d.closed(2, true);
        assert!(!d.visible());
        assert!(d.hint().is_none());
        assert!(d.key(key(KeyCode::Enter)).is_none());
    }
    #[test]
    fn cancelling_the_recalled_modal_advances_even_with_a_preserved_draft() {
        let mut d = Dialogs::default();
        d.asked(1, "q-7k3f".into(), "main".into(), q(false, false), false);
        d.asked(2, "q-9h2m".into(), "main".into(), q(false, false), false);
        d.sent();
        d.closed(1, false);
        assert_eq!(d.active, Some(2));
        d.key(key(KeyCode::Esc));
        d.closed(2, false);
        d.asked(3, "q-0azx".into(), "main".into(), q(false, false), true);
        assert_eq!(d.active, Some(3), "aside ends when its questions are gone");
    }

    #[test]
    fn failed_settlement_can_be_retried_without_losing_the_question() {
        let mut d = opened(q(true, false));
        d.key(key(KeyCode::Enter));
        assert!(!d.visible());
        d.retry(1, true);
        assert!(d.visible());
        assert_eq!(d.active, Some(1));
    }
    #[test]
    fn an_empty_other_edit_removes_committed_text_without_changing_selections() {
        let mut d = opened(q(true, true));
        d.key(key(KeyCode::Char('1')));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Enter));
        d.paste("old Other text");
        assert!(d.key(key(KeyCode::Enter)).is_none());
        assert_eq!(d.open[0].other.as_deref(), Some("old Other text"));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Enter));
        d.key(ctrl('u'));
        assert!(d.key(key(KeyCode::Enter)).is_none());
        assert!(d.open[0].other.is_none());
        assert!(d.open[0].field.is_none());
        let a = answer(d.key(key(KeyCode::Enter)));
        assert_eq!(a.choices, ["one"]);
        assert!(a.text.is_none());
        let mut free = q(true, true);
        free.choices.clear();
        let mut d = opened(free);
        assert!(
            d.key(key(KeyCode::Enter)).is_none(),
            "free-form still requires text"
        );
        assert!(d.visible());
    }

    #[test]
    fn ctrl_j_confirms_fields_without_discarding_their_text() {
        let mut free = q(false, false);
        free.choices.clear();
        let mut d = opened(free.clone());
        d.paste("typed ahead answer");
        assert_eq!(
            answer(d.key(ctrl('j'))).text.as_deref(),
            Some("typed ahead answer")
        );
        let mut d = opened(free);
        d.key(ctrl('r'));
        d.paste("ask later");
        let (_, Settle::Fail(reason)) = d.key(ctrl('j')).unwrap() else {
            panic!("not declined")
        };
        assert_eq!(reason, "ask later");
        let mut d = opened(q(true, true));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Down));
        d.key(key(KeyCode::Enter));
        d.paste("Other text");
        assert!(d.key(ctrl('j')).is_none());
        assert_eq!(answer(d.key(ctrl('j'))).text.as_deref(), Some("Other text"));
    }

    #[test]
    fn editing_or_moving_a_field_caret_returns_from_context_browsing() {
        for decline in [false, true] {
            for action in [
                Some(key(KeyCode::Char('a'))),
                Some(key(KeyCode::Left)),
                Some(key(KeyCode::Right)),
                None,
            ] {
                let mut free = q(false, false);
                free.choices.clear();
                free.text = (0..30)
                    .map(|n| format!("context-{n}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut d = opened(free);
                if decline {
                    d.key(ctrl('r'));
                }
                d.paste("text");
                d.view(80);
                for _ in 0..20 {
                    d.key(key(KeyCode::PageUp));
                }
                let mut buf = Buffer::empty(Rect::new(0, 0, 80, 9));
                assert!(
                    d.view(80).unwrap().draw(&mut buf).is_none(),
                    "field was scrolled out"
                );
                if let Some(action) = action {
                    d.key(action);
                } else {
                    d.paste("pasted");
                }
                assert_eq!(d.open[0].browse, 0);
                let mut buf = Buffer::empty(Rect::new(0, 0, 80, 9));
                let cursor = d
                    .view(80)
                    .unwrap()
                    .draw(&mut buf)
                    .expect("caret follows editing");
                assert!(buf.area.contains(cursor));
                assert!(
                    super::super::rows_of(&buf)
                        .iter()
                        .any(|row| row.contains("text"))
                );
            }
        }
    }

    #[test]
    fn every_context_row_is_reachable_with_one_or_two_body_rows_after_resize() {
        let mut free = q(false, false);
        free.choices.clear();
        let context: Vec<_> = (0..20).map(|n| format!("context-{n}")).collect();
        free.text = context.join("\n");
        let mut d = opened(free);
        // Resizing preserves deliberate browsing. Single-row movement works even
        // when the height budget leaves less than a traditional page step.
        for height in [5, 6, 5] {
            let mut visible = std::collections::HashSet::new();
            let count = d.view(80).unwrap().list.rows.len();
            for code in [KeyCode::PageUp, KeyCode::PageDown] {
                for _ in 0..count {
                    let mut buf = Buffer::empty(Rect::new(0, 0, 80, height));
                    d.view(80).unwrap().draw(&mut buf);
                    visible.extend(super::super::rows_of(&buf));
                    d.key(key(code));
                }
            }
            assert!(
                context.iter().all(|row| visible.contains(row)),
                "height {height}: {visible:?}"
            );
        }
    }

    #[test]
    fn repeated_boundary_keys_do_not_delay_reverse_browsing_even_between_frames() {
        let mut free = q(false, false);
        free.choices.clear();
        free.text = (0..12)
            .map(|n| format!("context-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut d = opened(free);
        d.view(80);
        for _ in 0..40 {
            d.key(key(KeyCode::PageUp));
        }
        assert_eq!(d.view(80).unwrap().list.focus, 0);
        d.key(key(KeyCode::PageDown));
        assert_eq!(
            d.view(80).unwrap().list.focus,
            1,
            "reverse immediately at the top"
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 5)); // one body row
        d.view(80).unwrap().draw(&mut buf);
        assert_eq!(super::super::rows_of(&buf)[2], "context-1");
        for _ in 0..40 {
            d.key(key(KeyCode::PageDown));
        }
        let view = d.view(80).unwrap();
        let last = view.list.rows.len() - 1;
        assert_eq!(view.list.focus, last);
        d.key(key(KeyCode::PageUp));
        assert_eq!(
            d.view(80).unwrap().list.focus,
            last - 1,
            "reverse immediately at the bottom"
        );
    }

    #[test]
    fn resizing_reconciles_stored_browse_offsets_at_both_wrapped_bounds() {
        for top in [false, true] {
            let mut question = q(true, true);
            question.text = "long question background with many wrapped rows ".repeat(4);
            let mut d = opened(question);
            d.view(4);
            for _ in 0..200 {
                d.key(key(if top {
                    KeyCode::PageUp
                } else {
                    KeyCode::PageDown
                }));
            }
            // Widening dramatically shortens the wrapped content. Clamp stored
            // state now, rather than only clamping what this frame displays.
            let view = d.view(80).unwrap();
            let last = view.list.rows.len() - 1;
            assert_eq!(view.list.focus, if top { 0 } else { last });
            d.key(key(if top {
                KeyCode::PageDown
            } else {
                KeyCode::PageUp
            }));
            assert_eq!(
                d.view(80).unwrap().list.focus,
                if top { 1 } else { last - 1 }
            );
        }
    }

    fn drawn(view: &View, width: u16, terminal_height: u16) -> Vec<String> {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, view.height(terminal_height)));
        view.draw(&mut buf);
        super::super::rows_of(&buf)
    }

    #[test]
    fn tall_question_fits_on_a_tall_terminal_and_reflows_on_resize() {
        let mut question = q(true, false);
        question.text = (0..10).map(|n| format!("Question row {n}\n")).collect();
        let mut d = opened(question);
        let view = d.view(80).unwrap();
        assert!(view.height(50) > 9, "not the input box's budget");
        let rows = drawn(&view, 80, 50);
        assert!(rows.iter().any(|r| r.contains("Question row 0")));
        assert!(rows.iter().any(|r| r.contains("second")));
        assert!(!rows[1].contains("rows "));
        assert!(!rows.join(" ").contains("PgUp/PgDn"));

        let rows = drawn(&view, 80, 24);
        assert_eq!(view.height(24), 12);
        assert!(rows[1].contains("rows "));
        assert!(rows.join(" ").contains("PgUp/PgDn scroll"));

        // Width changes rebuild the wrapped body as well as height changes.
        let narrow = d.view(8).unwrap();
        assert!(narrow.list.rows.len() > view.list.rows.len());
        assert!(drawn(&narrow, 8, 50)[1].starts_with("─ rows"));
        let wide = d.view(80).unwrap();
        assert!(!drawn(&wide, 80, 50)[1].contains("rows "));
    }

    #[test]
    fn clipped_title_reports_the_visible_range_at_top_middle_and_bottom() {
        let mut d = opened(q(true, false));
        let mut view = d.view(100).unwrap();
        view.list.rows = (1..=20).map(|n| Line::raw(format!("row {n}"))).collect();
        // An eight-row viewport: status, title, four body rows, two hints.
        for (focus, first, last) in [(0, 1, 4), (8, 6, 9), (19, 17, 20)] {
            view.list.focus = focus;
            let rows = drawn(&view, 100, 11);
            assert_eq!(view.height(11), 8);
            assert!(rows[1].contains(&format!("rows {first}-{last} of 20")));
            assert_eq!(rows[2], format!("row {first}"));
            assert_eq!(rows[5], format!("row {last}"));
            assert!(rows[6..].join(" ").contains("PgUp/PgDn scroll"));
        }
        let rows = drawn(&view, 100, 60);
        assert!(!rows[1].contains("rows "));
        assert!(!rows.join(" ").contains("PgUp/PgDn"));
    }

    #[test]
    fn height_budget_preserves_conversation_and_a_body_row_on_short_terminals() {
        let mut question = q(false, false);
        question.choices.clear();
        let mut d = opened(question);
        d.paste(&"answer\n".repeat(100));
        let view = d.view(80).unwrap();
        for terminal_height in 0..100 {
            let height = view.height(terminal_height);
            assert!(height <= terminal_height.saturating_sub(1));
            if terminal_height >= 6 {
                assert!(height <= terminal_height - 3);
            }
            let mut buf = Buffer::empty(Rect::new(2, 3, 80, height));
            let cursor = view.draw(&mut buf);
            if terminal_height >= 4 {
                assert!(height >= 3);
                let cursor = cursor.expect("the focused field has a body row");
                assert!(buf.area.contains(cursor));
                assert!(cursor.y >= 5);
            }
        }
        assert!(drawn(&view, 80, 24).join(" ").contains("PgUp/PgDn scroll"));
    }

    #[test]
    fn modal_layout_separates_title_body_and_hints_without_color() {
        let mut d = opened(q(true, false));
        d.key(key(KeyCode::Char('1')));
        let view = d.view(80).unwrap();
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, view.height(24)));
        view.draw(&mut buf);
        let rows = super::super::rows_of(&buf);
        assert_eq!(rows[0], "", "status is drawn separately");
        assert!(rows[1].starts_with("─ main · q-7k3f · 1 of 1 ─"));
        assert_eq!(rows[2], "Which?");
        assert!(rows[3].starts_with("> [x] 1. one"));
        assert_eq!(rows[4], "    first");
        assert!(rows[5].starts_with("  [ ] 2. two"));
        assert_eq!(rows[6], "    second");
        assert!(rows[7].starts_with("Esc aside"));
        assert!(rows[7..].join(" ").contains("Ctrl-N not relevant"));
    }

    #[test]
    fn dialog_buffer_has_hierarchy_and_focus_without_color() {
        use outrig::harness::{QuestionContext, QuestionReference};
        let mut question = q(true, false);
        question.text = "Which?\nChoose carefully".into();
        question.context = Some(QuestionContext {
            description: "Background".into(),
            references: vec![QuestionReference {
                path: "src/main.rs".into(),
                line: Some(3),
                end_line: Some(7),
                description: "Read this".into(),
            }],
        });
        let mut d = opened(question);
        for focused in [0, 1] {
            let view = d.view(80).unwrap();
            // Enough room to inspect the entire body independently of the height budget.
            let mut buf = Buffer::empty(Rect::new(2, 3, 80, 15));
            view.draw(&mut buf);
            let rows = super::super::rows_of(&buf);
            assert!(rows[1].starts_with("─ main · q-7k3f · 1 of 1"));
            let check = |text: &str, column: u16, modifier: Modifier| {
                let y = rows.iter().position(|r| r.contains(text)).unwrap() as u16 + 3;
                let cell = &buf[(2 + column, y)];
                assert_eq!(cell.modifier, modifier, "{text}");
                assert_eq!(cell.fg, ratatui::style::Color::Reset);
                assert_eq!(cell.bg, ratatui::style::Color::Reset);
            };
            check("main · q-7k3f", 2, Modifier::BOLD);
            check("Which?", 0, Modifier::BOLD);
            check("Choose carefully", 0, Modifier::BOLD);
            check("Background", 2, Modifier::DIM);
            check("src/main.rs:3-7 Read this", 2, Modifier::DIM);
            check(
                "1. one",
                2,
                if focused == 0 {
                    Modifier::REVERSED
                } else {
                    Modifier::empty()
                },
            );
            check(
                "2. two",
                2,
                if focused == 1 {
                    Modifier::REVERSED
                } else {
                    Modifier::empty()
                },
            );
            check("first", 4, Modifier::DIM);
            check("second", 4, Modifier::DIM);
            check("Esc aside", 0, Modifier::DIM);
            assert!(rows.iter().any(|r| r.starts_with("> [ ]")));
            d.key(key(KeyCode::Down));
        }
    }

    #[test]
    fn long_labels_and_details_wrap_on_separate_styled_rows() {
        let mut question = q(true, true);
        question.choices[0].label = "abcdefghij".repeat(4);
        question.choices[0].description = "detail".repeat(6);
        let mut d = opened(question);
        for width in [1, 2, 5, 13, 80] {
            let view = d.view(width).unwrap();
            let rows = &view.list.rows;
            assert!(rows.iter().all(|r| r.width() <= usize::from(width)));
            let label = rows
                .iter()
                .position(|r| r.style.add_modifier.contains(Modifier::REVERSED))
                .unwrap();
            let detail = rows
                .iter()
                .position(|r| r.style.add_modifier.contains(Modifier::DIM))
                .unwrap();
            assert!(label < detail);
            assert!(
                rows[label..detail]
                    .iter()
                    .all(|r| r.style.add_modifier.contains(Modifier::REVERSED))
            );
            let mut buf = Buffer::empty(Rect::new(0, 0, width, rows.len() as u16));
            view.list
                .draw(&mut buf, Rect::new(0, 0, width, rows.len() as u16));
            assert!(buf[(0, label as u16)].modifier.contains(Modifier::REVERSED));
            let indent = 4.min(width - 1);
            assert!(
                buf[(indent, detail as u16)]
                    .modifier
                    .contains(Modifier::DIM)
            );
        }
    }

    #[test]
    fn field_cursor_tracks_unicode_and_wrapping_without_touching_the_status() {
        let mut question = q(false, false);
        question.choices.clear();
        let mut d = opened(question);
        d.paste("界e\u{301} 123456789");
        for width in [1, 2, 10, 80] {
            let view = d.view(width).unwrap();
            let mut buf = Buffer::empty(Rect::new(0, 0, width, view.height(24)));
            let cursor = view.draw(&mut buf).expect("field cursor");
            assert!(buf.area.contains(cursor));
            assert!(cursor.y >= 2);
        }
    }

    #[test]
    fn layout_is_bounded_wraps_and_scrolls_through_choices_and_background_on_resize() {
        let mut question = q(true, true);
        question.text = "Long question text. ".repeat(20);
        question.choices.extend((3..35).map(|n| Choice {
            label: format!("choice {n} 界 with a long label"),
            description: "description ".repeat(3),
        }));
        let mut d = opened(question);
        for _ in 0..30 {
            d.key(key(KeyCode::Down));
        }
        for width in [0, 1, 7, 30, 80, 140] {
            let view = d.view(width).unwrap();
            assert!(view.height(24) <= 12);
            for height in 0..12 {
                let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
                if let Some(at) = view.draw(&mut buf) {
                    assert!(buf.area.contains(at));
                }
            }
        }
        // Paging can reveal the rest of a long label, or the question above the choices.
        let before = d.view(20).unwrap().list.focus;
        d.key(key(KeyCode::PageDown));
        assert!(d.view(20).unwrap().list.focus > before);
        for _ in 0..1000 {
            d.key(key(KeyCode::PageUp));
        }
        assert_eq!(d.view(20).unwrap().list.focus, 0);
        let mut d = opened(q(true, false));
        let view = d.view(80).unwrap();
        assert!(
            view.list
                .rows
                .iter()
                .any(|row| row.to_string().contains("> [ ] 1. one"))
        );
    }
}
