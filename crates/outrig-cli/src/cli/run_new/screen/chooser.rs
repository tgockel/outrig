//! A wrapped, focus-following list above the input (also usable by `/copy select`).
//! Markers are supplied as text, so focus and selection never depend on color.
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;

#[derive(Debug, Default)]
pub(super) struct List {
    pub rows: Vec<Line<'static>>,
    pub focus: usize,
    pub cursor: Option<(usize, usize)>,
}
impl List {
    /// The body rows that drawing will show, shared with clipping indicators.
    pub fn visible_range(&self, height: u16) -> std::ops::Range<usize> {
        let height = usize::from(height);
        if height == 0 {
            return 0..0;
        }
        let first = self
            .focus
            .saturating_sub(height - 1)
            .min(self.rows.len().saturating_sub(height));
        first..(first + height).min(self.rows.len())
    }
    /// Keep the focused row visible, even after a resize or a wrapped label.
    pub fn draw(&self, buf: &mut Buffer, area: Rect) -> Option<Position> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let range = self.visible_range(area.height);
        let first = range.start;
        let height = range.len();
        for (n, row) in self.rows.iter().skip(first).take(height).enumerate() {
            buf.set_line(area.x, area.y + n as u16, row, area.width);
        }
        self.cursor
            .filter(|(row, _)| *row >= first && *row < first + height)
            .map(|(row, col)| {
                Position::new(
                    area.x + col.min(usize::from(area.width) - 1) as u16,
                    area.y + (row - first) as u16,
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn list_follows_focus_and_keeps_cursor_inside_a_resized_area() {
        let list = List {
            rows: (0..20).map(|n| Line::raw(format!("row {n}"))).collect(),
            focus: 18,
            cursor: Some((18, 50)),
        };
        for width in [0, 1, 20] {
            for height in [0, 1, 3, 30] {
                let area = Rect::new(2, 3, width, height);
                let mut buf = Buffer::empty(area);
                if let Some(at) = list.draw(&mut buf, area) {
                    assert!(area.contains(at));
                }
            }
        }
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 3));
        list.draw(&mut buf, Rect::new(0, 0, 20, 3));
        assert_eq!(super::super::rows_of(&buf), ["row 16", "row 17", "row 18"]);
    }
}
