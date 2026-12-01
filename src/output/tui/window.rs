//! A live table laid out as lines, and the two ways of showing it.
//!
//! A screen describes itself once per frame as a [`Sheet`]. The live region
//! draws as much of it as fits; the exit print writes all of it. Both go
//! through [`paint`], so what is printed can't differ from what was drawn.

use crate::output::summary::SEPARATOR;
use crossterm::event::KeyCode;
use crossterm::queue;
use crossterm::style::{ContentStyle, PrintStyledContent};
use ratatui::{
    backend::IntoCrossterm,
    buffer::{Buffer, Cell},
    layout::{Constraint, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Paragraph, Row, Table, Widget},
};
use std::io::{self, Write};
use std::ops::Range;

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
    /// Body lines to keep in view until the person scrolls: the ones being
    /// worked on.
    pub follow: Option<Range<usize>>,
}

impl Sheet {
    /// Lines in the sheet, as far as a `u16` can say: a verbose sync of a big
    /// fleet must clamp high, never wrap to a tiny value.
    pub fn height(&self) -> u16 {
        u16::try_from(self.lines().len()).unwrap_or(u16::MAX)
    }

    /// End the sheet with a line of counts, after a blank one unless the size
    /// total already brought it. Broken where it doesn't fit: a count cut off
    /// the end could be the one that says something failed.
    pub fn push_summary(&mut self, counts: Vec<Span<'static>>, width: u16) {
        if counts.is_empty() {
            return;
        }
        if self.foot.is_empty() {
            self.foot.push(SheetLine::blank());
        }
        let mut line = Line::default();
        for count in counts {
            if !line.spans.is_empty() {
                let with_count = line.width() + SEPARATOR.chars().count() + count.width();
                if with_count > usize::from(width) {
                    self.foot.push(SheetLine::Text(std::mem::take(&mut line)));
                } else {
                    line.push_span(SEPARATOR.dim());
                }
            }
            line.push_span(count);
        }
        self.foot.push(SheetLine::Text(line));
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

/// Rows kept on screen before the pinned lines around them are.
const MIN_ROWS: usize = 3;

/// Which of a sheet's rows the live region shows.
pub struct Scroll {
    offset: usize,
    /// Rows on screen in the last frame, which is what a page is.
    page: usize,
    /// The person has scrolled, so the window is theirs.
    taken: bool,
    /// Whether keys reach this run, so whether to say which ones scroll.
    pub keys: bool,
}

impl Default for Scroll {
    fn default() -> Self {
        Self {
            offset: 0,
            page: 1,
            taken: false,
            keys: true,
        }
    }
}

impl Scroll {
    pub fn key(&mut self, code: KeyCode) {
        self.offset = match code {
            KeyCode::Up | KeyCode::Char('k') => self.offset.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.offset.saturating_add(1),
            KeyCode::PageUp => self.offset.saturating_sub(self.page),
            KeyCode::PageDown => self.offset.saturating_add(self.page),
            KeyCode::Char('g') => 0,
            // The next frame stops it at the last page.
            KeyCode::Char('G') => usize::MAX - self.page,
            _ => return,
        };
        self.taken = true;
    }

    /// Cut `sheet` down to `height` lines. The lines around the rows stay put
    /// and the rows scroll between them, with a marker under them for those
    /// out of view.
    pub fn fit(&mut self, mut sheet: Sheet, width: u16, height: u16) -> Vec<SheetLine> {
        let height = usize::from(height);
        if sheet.lines().len() <= height {
            self.offset = 0;
            self.page = sheet.body.len().max(1);
            sheet.head.append(&mut sheet.body);
            sheet.head.append(&mut sheet.foot);
            return sheet.head;
        }

        // One line for the marker, where there is one to spare. When the
        // pinned lines leave too little, the phases and the sort line go
        // first, then the totals, then the column header.
        let marker = usize::from(height > 1);
        let spare = (height - marker).saturating_sub(MIN_ROWS.min(height - marker));
        let mut excess = (sheet.head.len() + sheet.foot.len()).saturating_sub(spare);
        let mut cut = |lines: &mut Vec<SheetLine>, keep: usize| {
            let count = excess.min(lines.len().saturating_sub(keep));
            lines.drain(..count);
            excess -= count;
        };
        cut(&mut sheet.head, 1);
        cut(&mut sheet.foot, 0);
        cut(&mut sheet.head, 0);

        let rows = height - marker - sheet.head.len() - sheet.foot.len();
        if let Some(follow) = sheet.follow.filter(|_| !self.taken) {
            self.offset = self.offset.max(follow.end.saturating_sub(rows));
            self.offset = self.offset.min(follow.start);
        }
        let last = sheet.body.len().saturating_sub(rows);
        self.offset = self.offset.min(last);
        self.page = rows.max(1);

        let mut lines = sheet.head;
        lines.extend(sheet.body.into_iter().skip(self.offset).take(rows));
        if marker == 1 {
            lines.push(SheetLine::Text(self.marker(last, width)));
        }
        lines.append(&mut sheet.foot);
        lines
    }

    fn marker(&self, last: usize, width: u16) -> Line<'static> {
        let mut parts = Vec::new();
        if self.offset > 0 {
            parts.push(format!("\u{2191} {} above", self.offset));
        }
        if self.offset < last {
            parts.push(format!("\u{2193} {} below", last - self.offset));
        }
        let text = format!(" {}", parts.join(" \u{b7} "));
        let with_keys = format!("{text} \u{b7} j/k scroll");
        let fits = Span::raw(&with_keys).width() <= usize::from(width);
        Line::from(if self.keys && fits { with_keys } else { text }).dim()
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

    // ── The live window ─────────────────────────────────────────────────

    fn text(line: &SheetLine) -> String {
        match line {
            SheetLine::Text(line) => line.to_string(),
            _ => String::new(),
        }
    }

    fn named(prefix: &str, count: usize) -> Vec<SheetLine> {
        (1..=count)
            .map(|n| SheetLine::Text(format!("{prefix}{n}").into()))
            .collect()
    }

    /// Two pinned lines above (the second stands for the column header), 41
    /// rows, two pinned lines below.
    fn long_sheet() -> Sheet {
        Sheet {
            head: named("head", 2),
            body: named("row", 41),
            foot: named("foot", 2),
            ..Sheet::default()
        }
    }

    fn shown(scroll: &mut Scroll, height: u16) -> Vec<String> {
        let lines = scroll.fit(long_sheet(), 80, height);
        lines.iter().map(text).collect()
    }

    fn rows(lines: &[String]) -> Vec<usize> {
        lines
            .iter()
            .filter_map(|line| line.strip_prefix("row")?.parse().ok())
            .collect()
    }

    #[test]
    fn a_sheet_that_fits_is_shown_whole_with_no_marker() {
        let lines = shown(&mut Scroll::default(), 45);
        assert_eq!(lines.len(), 45);
        assert_eq!(rows(&lines), (1..=41).collect::<Vec<_>>());
        assert_eq!((&*lines[0], &*lines[44]), ("head1", "foot2"));
    }

    #[test]
    fn the_lines_around_the_rows_stay_pinned_and_the_marker_counts() {
        let mut scroll = Scroll::default();
        let pinned = |lines: &[String]| {
            assert_eq!(lines[..2], ["head1", "head2"]);
            assert_eq!(lines[8..], ["foot1", "foot2"]);
        };
        // 10 lines: 2 + 5 rows + the marker + 2.
        let lines = shown(&mut scroll, 10);
        pinned(&lines);
        assert_eq!(rows(&lines), [1, 2, 3, 4, 5]);
        assert_eq!(lines[7], " \u{2193} 36 below \u{b7} j/k scroll");

        scroll.key(KeyCode::Char('j'));
        let lines = shown(&mut scroll, 10);
        pinned(&lines);
        assert_eq!(rows(&lines), [2, 3, 4, 5, 6]);
        assert_eq!(
            lines[7],
            " \u{2191} 1 above \u{b7} \u{2193} 35 below \u{b7} j/k scroll"
        );

        scroll.key(KeyCode::Char('G'));
        let lines = shown(&mut scroll, 10);
        pinned(&lines);
        assert_eq!(rows(&lines), [37, 38, 39, 40, 41]);
        assert_eq!(lines[7], " \u{2191} 36 above \u{b7} j/k scroll");
    }

    #[test]
    fn every_scroll_key_moves_and_none_leaves_the_table() {
        use KeyCode::{Char, Down, PageDown, PageUp, Up};
        let mut scroll = Scroll::default();
        shown(&mut scroll, 10);
        for (key, first) in [
            (Char('k'), 1),
            (Down, 2),
            (Char('j'), 3),
            (Up, 2),
            (Char('k'), 1),
            (PageDown, 6),
            (PageDown, 11),
            (PageUp, 6),
            (Char('G'), 37),
            (Char('j'), 37),
            (PageDown, 37),
            (Char('G'), 37),
            (Char('k'), 36),
            (Char('g'), 1),
            (Char('x'), 1),
        ] {
            scroll.key(key);
            assert_eq!(rows(&shown(&mut scroll, 10))[0], first, "after {key:?}");
        }
    }

    /// Keys that arrive between two frames add up before the window is fitted.
    #[test]
    fn paging_past_the_end_between_frames_stays_at_the_end() {
        for key in [KeyCode::PageDown, KeyCode::Down] {
            let mut scroll = Scroll::default();
            shown(&mut scroll, 20);
            scroll.key(KeyCode::Char('G'));
            let end = shown(&mut scroll, 20);
            scroll.key(KeyCode::Char('G'));
            for _ in 0..50 {
                scroll.key(key);
            }
            assert_eq!(shown(&mut scroll, 20), end, "{key:?}");
        }
    }

    #[test]
    fn the_window_follows_active_rows_until_the_person_scrolls() {
        let mut scroll = Scroll::default();
        let at = |scroll: &mut Scroll, follow: Option<Range<usize>>| {
            let mut sheet = long_sheet();
            sheet.follow = follow;
            let lines: Vec<String> = scroll.fit(sheet, 80, 10).iter().map(text).collect();
            rows(&lines)
        };
        assert_eq!(at(&mut scroll, Some(0..1))[0], 1);
        assert_eq!(at(&mut scroll, Some(19..20)), [16, 17, 18, 19, 20]);
        // Already in view: the window holds still.
        assert_eq!(at(&mut scroll, Some(17..18)), [16, 17, 18, 19, 20]);
        // Nothing active: it stays where it was.
        assert_eq!(at(&mut scroll, None), [16, 17, 18, 19, 20]);
        assert_eq!(at(&mut scroll, Some(3..4))[0], 4);
        // More than fits: the first of them.
        assert_eq!(at(&mut scroll, Some(10..30))[0], 11);
        scroll.key(KeyCode::Char('g'));
        assert_eq!(at(&mut scroll, Some(30..31))[0], 1, "the person scrolled");
    }

    #[test]
    fn the_marker_drops_its_key_hint_where_it_does_not_fit_or_apply() {
        let marker = |scroll: &mut Scroll, width: u16| {
            let lines = scroll.fit(long_sheet(), width, 10);
            text(&lines[7])
        };
        let mut scroll = Scroll::default();
        assert!(marker(&mut scroll, 24).ends_with("j/k scroll"));
        assert_eq!(marker(&mut scroll, 23), " \u{2193} 36 below");
        scroll.keys = false;
        assert_eq!(marker(&mut scroll, 80), " \u{2193} 36 below");
    }

    #[test]
    fn rows_outlast_the_pinned_lines_on_a_short_terminal() {
        for height in 0..12u16 {
            let lines = shown(&mut Scroll::default(), height);
            assert_eq!(lines.len(), usize::from(height), "at {height}");
            let rows = rows(&lines).len();
            assert!(rows >= 1 || height == 0, "no row at {height}: {lines:?}");
            assert!(rows >= 3 || height < 4, "at {height}: {lines:?}");
        }
        // The phases give way first, then the totals, then the column header.
        assert_eq!(shown(&mut Scroll::default(), 7)[0], "head2");
        assert_eq!(shown(&mut Scroll::default(), 7)[5..], ["foot1", "foot2"]);
        assert_eq!(shown(&mut Scroll::default(), 5)[0], "head2");
        assert_eq!(shown(&mut Scroll::default(), 4)[0], "row1");
    }
}
