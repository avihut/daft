//! A live table laid out as lines, and the two ways of showing it.
//!
//! A screen describes itself once per frame as a [`Sheet`]. The live region
//! draws as much of it as fits; the exit print writes all of it. Both go
//! through [`paint`], so what is printed can't differ from what was drawn.

use crossterm::queue;
use crossterm::style::{ContentStyle, PrintStyledContent};
use ratatui::{
    backend::IntoCrossterm,
    buffer::{Buffer, Cell},
    layout::{Constraint, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Row, Table, Widget},
};
use std::io::{self, Write};

/// Inter-column spacing in the live tables.
pub(super) const COLUMN_SPACING: u16 = 2;

/// Lines painted at a time by [`Sheet::print`]. A buffer's height is a `u16`,
/// a sheet's is not.
const PRINT_CHUNK: usize = 256;

/// One line of a sheet.
pub enum SheetLine {
    /// Cells laid out in the sheet's columns.
    Cells(Row<'static>),
    /// Text across the full width, ignoring the columns.
    Text(Line<'static>),
    /// Cells, with text laid over them from a column to the right edge.
    Overlaid(Row<'static>, u16, Line<'static>),
}

impl SheetLine {
    pub fn blank() -> Self {
        Self::Text(Line::default())
    }
}

/// A whole screen, top to bottom.
#[derive(Default)]
pub struct Sheet {
    /// Above the rows: phases, sort summary, column header.
    pub head: Vec<SheetLine>,
    pub body: Vec<SheetLine>,
    /// Below the rows: size total, footer.
    pub foot: Vec<SheetLine>,
    pub widths: Vec<Constraint>,
}

impl Sheet {
    /// Lines in the sheet, as far as a `u16` can say: a verbose sync of a big
    /// fleet must clamp high, never wrap to a tiny value.
    pub fn height(&self) -> u16 {
        u16::try_from(self.lines().len()).unwrap_or(u16::MAX)
    }

    pub fn lines(&self) -> Vec<&SheetLine> {
        self.head
            .iter()
            .chain(&self.body)
            .chain(&self.foot)
            .collect()
    }

    /// Write every line as ordinary terminal output. `\r\n`, because callers
    /// hold raw mode until after the driver returns.
    pub fn print(&self, width: u16, out: &mut impl Write) -> io::Result<()> {
        for lines in self.lines().chunks(PRINT_CHUNK) {
            let area = Rect::new(0, 0, width, lines.len() as u16);
            let mut buf = Buffer::empty(area);
            paint(lines, &self.widths, area, &mut buf);
            for y in 0..area.height {
                print_row(&buf, y, out)?;
            }
        }
        Ok(())
    }
}

/// Draw consecutive lines from the top of `area`, clipped to it.
pub(super) fn paint(lines: &[&SheetLine], widths: &[Constraint], area: Rect, buf: &mut Buffer) {
    let rows = lines.iter().map(|line| match line {
        SheetLine::Cells(row) | SheetLine::Overlaid(row, ..) => row.clone(),
        SheetLine::Text(_) => Row::default().height(1),
    });
    Table::new(rows, widths)
        .column_spacing(COLUMN_SPACING)
        .render(area, buf);
    for (line, row) in lines.iter().zip(area.rows()) {
        match line {
            SheetLine::Cells(_) => {}
            SheetLine::Text(text) => Paragraph::new(text.clone()).render(row, buf),
            SheetLine::Overlaid(_, x, text) => {
                let x = (*x).min(row.width);
                let rest = Rect::new(row.x + x, row.y, row.width - x, 1);
                Paragraph::new(text.clone()).render(rest, buf);
            }
        }
    }
}

/// The style a cell would be printed with. `Reset` is the terminal's own
/// color, which needs no escape.
fn cell_style(cell: &Cell) -> Style {
    let mut style = Style::new().add_modifier(cell.modifier);
    if cell.fg != Color::Reset {
        style = style.fg(cell.fg);
    }
    if cell.bg != Color::Reset {
        style = style.bg(cell.bg);
    }
    style
}

/// Write one buffer row up to its last visible cell. A blank with a
/// background or a line through it is visible.
fn print_row(buf: &Buffer, y: u16, out: &mut impl Write) -> io::Result<()> {
    let width = buf.area.width;
    let blank = |x: u16| {
        let cell = &buf[(x, y)];
        cell.symbol().trim().is_empty() && cell.bg == Color::Reset && cell.modifier.is_empty()
    };
    let end = (0..width).rev().find(|x| !blank(*x)).map_or(0, |x| x + 1);

    let mut x = 0;
    while x < end {
        let style = cell_style(&buf[(x, y)]);
        let mut text = String::new();
        while x < end && cell_style(&buf[(x, y)]) == style {
            let symbol = buf[(x, y)].symbol();
            text.push_str(symbol);
            // A wide character's second cell is a blank the terminal has
            // already filled.
            x += (Span::raw(symbol).width() as u16).max(1);
        }
        let style: ContentStyle = style.into_crossterm();
        queue!(out, PrintStyledContent(style.apply(text)))?;
    }
    out.write_all(b"\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::widgets::Cell;

    fn printed(sheet: &Sheet, width: u16) -> String {
        // The escapes are under test, so a NO_COLOR in the environment must
        // not decide whether they are written.
        crossterm::style::force_color_output(true);
        let mut out = Vec::new();
        sheet.print(width, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn sheet(body: Vec<SheetLine>, widths: &[u16]) -> Sheet {
        Sheet {
            body,
            widths: widths.iter().map(|w| Constraint::Length(*w)).collect(),
            ..Sheet::default()
        }
    }

    fn cells<const N: usize>(texts: [&'static str; N]) -> Row<'static> {
        Row::new(texts.map(Cell::from))
    }

    #[test]
    fn print_is_not_limited_by_u16() {
        let count = usize::from(u16::MAX) + 10;
        let body = (0..count)
            .map(|n| SheetLine::Text(Line::from(format!("row {n}"))))
            .collect();
        let sheet = sheet(body, &[]);
        assert_eq!(sheet.height(), u16::MAX, "the live height saturates");
        let out = printed(&sheet, 20);
        let lines: Vec<&str> = out.split_terminator("\r\n").collect();
        assert_eq!(lines.len(), count);
        assert_eq!(lines[0], "row 0");
        assert_eq!(lines[count - 1], format!("row {}", count - 1));
    }

    #[test]
    fn print_trims_blanks_but_keeps_a_highlighted_row() {
        let current = cells(["here", ""]).style(Style::new().bg(Color::Red));
        let body = vec![
            SheetLine::Cells(cells(["plain", ""])),
            SheetLine::Cells(current),
        ];
        let out = printed(&sheet(body, &[6, 4]), 20);
        let lines: Vec<&str> = out.split_terminator("\r\n").collect();
        assert_eq!(lines[0], "plain");
        // Full width, so the highlight reaches the right edge.
        assert!(lines[1].contains(&format!("{:<20}", "here")), "{out:?}");
        assert!(lines[1].starts_with("\u{1b}["), "{out:?}");
    }

    #[test]
    fn print_counts_a_wide_character_once() {
        let body = vec![SheetLine::Cells(cells(["日本", "x"]))];
        assert_eq!(printed(&sheet(body, &[6, 1]), 20), "日本    x\r\n");
    }

    #[test]
    fn cells_text_and_overlays_share_one_grid() {
        let body = vec![
            SheetLine::Cells(cells(["a", "b"])),
            SheetLine::Text("a line wider than both columns".into()),
            SheetLine::Overlaid(cells(["a", ""]), 4, "over the second column".into()),
            SheetLine::blank(),
        ];
        assert_eq!(
            printed(&sheet(body, &[2, 2]), 40),
            "a   b\r\na line wider than both columns\r\na   over the second column\r\n\r\n"
        );
    }
}
