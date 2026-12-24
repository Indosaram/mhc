//! Windows only in use, compiled everywhere: turns the byte stream of a Windows pseudo console into
//! text that keeps its lines.
//!
//! ConPTY does not pass on what the program wrote. It draws a screen, so an empty line, an indent or
//! a tab can arrive as a cursor move to a row and column of the viewport. What such a move means
//! depends on the screen size and on everything before it, while the session log is read in pieces
//! (deltas, tails, monitor lines). [`ConptyText`] therefore follows the cursor as the output arrives and
//! rewrites every move: new rows become line breaks, skipped columns become spaces, and a return to
//! an earlier row becomes `ESC[<n>A`, counted in lines of the text. A line that wrapped at the edge of
//! the screen stays one line. `output_format::lay_out` resolves what is left.
use crate::screen_text::normalize_dimension;
use std::collections::VecDeque;
use std::fmt::Write as _;

pub const TAB_STOP: usize = 8;

/// One piece of terminal output; `Escape` is any complete sequence other than a CSI one.
pub enum Token<'a> {
    Char(char),
    Csi(Csi<'a>),
    Escape(&'a str),
}

pub struct Csi<'a> {
    pub raw: &'a str,
    pub params: &'a str,
    pub last: char,
}

impl Csi<'_> {
    /// The parameter at `index`; a missing one and zero mean one, as in every cursor sequence.
    pub fn number(&self, index: usize) -> usize {
        self.params
            .split(';')
            .nth(index)
            .and_then(|value| value.parse().ok())
            .filter(|value| *value > 0)
            .unwrap_or(1)
    }
}

enum Next {
    More,
    Done,
    Broken,
}

/// Splits output into characters and escape sequences; a sequence may arrive in several pieces.
#[derive(Default)]
pub struct EscapeParser {
    pending: String,
}

impl EscapeParser {
    pub fn feed(&mut self, text: &str, mut on: impl FnMut(Token<'_>)) {
        for ch in text.chars() {
            self.step(ch, &mut on);
        }
    }

    fn step(&mut self, ch: char, on: &mut impl FnMut(Token<'_>)) {
        // Inside an OSC string: the escape character that may start its terminator.
        let closing = self.pending.len() > 1 && self.pending.ends_with('\x1b');
        let next = match self.pending.as_bytes() {
            [] if ch != '\x1b' => return on(Token::Char(ch)),
            [] => Next::More,
            [_] => match ch {
                '[' | ']' | '(' | ')' | '#' | '%' | '*' | '+' => Next::More,
                _ if ch.is_control() => Next::Broken,
                _ => Next::Done,
            },
            [_, b'[', ..] => match ch {
                ' '..='?' => Next::More,
                '@'..='~' => Next::Done,
                _ => Next::Broken,
            },
            [_, b']', ..] => match ch {
                '\x07' if !closing => Next::Done,
                '\\' if closing => Next::Done,
                '\x1b' if !closing => Next::More,
                _ if closing || ch.is_control() => Next::Broken,
                _ => Next::More,
            },
            _ if ch.is_control() => Next::Broken,
            _ => Next::Done,
        };
        match next {
            Next::More => self.pending.push(ch),
            Next::Done => {
                self.pending.push(ch);
                let raw = std::mem::take(&mut self.pending);
                if raw.starts_with("\x1b[") {
                    on(Token::Csi(Csi {
                        raw: &raw,
                        params: &raw[2..raw.len() - ch.len_utf8()],
                        last: ch,
                    }));
                } else {
                    on(Token::Escape(&raw));
                }
            }
            // Never swallow the text after an unfinished sequence: drop only the sequence.
            Next::Broken => {
                self.pending.clear();
                if closing {
                    self.pending.push('\x1b');
                }
                self.step(ch, on);
            }
        }
    }
}

/// Columns a character takes in a terminal; zero for controls and combining marks.
pub fn char_width(ch: char) -> usize {
    if ch.is_ascii() {
        usize::from(!ch.is_ascii_control())
    } else {
        maho_tui::utils::visible_width(ch.encode_utf8(&mut [0; 4]))
    }
}

/// One row of the viewport.
#[derive(Clone, Copy, Default)]
struct Row {
    /// Column of its text line at which the row begins; above zero when the row above wrapped into it.
    start: usize,
    /// Columns of the row that hold text.
    used: usize,
}

pub struct ConptyText {
    parser: EscapeParser,
    cols: usize,
    rows: VecDeque<Row>,
    /// The cursor of the screen. `col` equals `cols` after the last column was written.
    row: usize,
    col: usize,
    /// The lowest row that exists in the text.
    bottom: usize,
    /// Where the text handed out so far stands: a row, and a column of that row's text line. Moves
    /// up and sideways are written only when something is drawn, so this can lag behind the cursor.
    text_row: usize,
    text_col: usize,
    resized: Option<(u16, u16)>,
}

impl ConptyText {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = normalize_dimension(usize::from(cols), crate::screen::DEFAULT_COLS);
        let rows = normalize_dimension(usize::from(rows), crate::screen::DEFAULT_ROWS);
        Self {
            parser: EscapeParser::default(),
            cols,
            rows: VecDeque::from(vec![Row::default(); rows]),
            row: 0,
            col: 0,
            bottom: 0,
            text_row: 0,
            text_col: 0,
            resized: None,
        }
    }

    /// The new size counts for the output that arrives from now on; zero keeps a dimension.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.resized = Some((cols, rows));
    }

    pub fn feed(&mut self, raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        if let Some((cols, rows)) = self.resized.take() {
            self.apply_size(cols, rows, &mut out);
        }
        let mut parser = std::mem::take(&mut self.parser);
        parser.feed(raw, |token| match token {
            Token::Char(ch) => self.put(ch, &mut out),
            Token::Csi(csi) => self.control(&csi, &mut out),
            Token::Escape(raw) => out.push_str(raw),
        });
        self.parser = parser;
        out
    }

    fn apply_size(&mut self, cols: u16, rows: u16, out: &mut String) {
        let rows = normalize_dimension(usize::from(rows), self.rows.len());
        self.settle_row(out);
        while self.rows.len() > rows {
            if self.rows.len() - 1 > self.bottom || self.row == 0 {
                self.rows.pop_back();
                self.bottom = self.bottom.min(self.rows.len() - 1);
            } else {
                self.rows.pop_front();
                self.row -= 1;
                self.text_row -= 1;
                self.bottom -= 1;
            }
        }
        self.rows.resize(rows, Row::default());
        self.cols = normalize_dimension(usize::from(cols), self.cols);
        self.col = self.col.min(self.cols);
    }

    fn put(&mut self, ch: char, out: &mut String) {
        match ch {
            '\n' => self.line_feed(out),
            '\r' => {
                self.col = 0;
                if self.text_row == self.row && self.rows[self.row].start == 0 {
                    out.push('\r');
                    self.text_col = 0;
                }
            }
            '\x08' => self.col = self.column().saturating_sub(1),
            '\t' => self.tab(out),
            _ => {
                let width = char_width(ch);
                if width > 0 {
                    if self.col > 0 && self.col + width > self.cols {
                        self.wrap(out);
                    }
                    self.seek(out);
                    self.advance(width);
                }
                out.push(ch);
            }
        }
    }

    /// The column the cursor is shown in.
    fn column(&self) -> usize {
        self.col.min(self.cols - 1)
    }

    /// Account for `width` columns written at the cursor.
    fn advance(&mut self, width: usize) {
        self.col += width;
        self.text_col += width;
        let row = &mut self.rows[self.row];
        row.used = row.used.max(self.col);
    }

    fn tab(&mut self, out: &mut String) {
        let next = (self.col / TAB_STOP + 1) * TAB_STOP;
        let row = self.rows[self.row];
        if next < self.cols && self.col >= row.used && row.start.is_multiple_of(TAB_STOP) {
            self.seek(out);
            out.push('\t');
            self.advance(next - self.col);
        } else {
            self.col = self.col.max(next.min(self.cols - 1));
        }
    }

    fn line_feed(&mut self, out: &mut String) {
        self.settle_row(out);
        self.col = 0;
        if self.row + 1 == self.rows.len() {
            self.rows.pop_front();
            self.rows.push_back(Row::default());
        } else {
            self.row += 1;
        }
        if self.rows[self.row].start == 0 {
            out.push('\n');
            self.text_col = 0;
        }
        self.text_row = self.row;
        self.bottom = self.bottom.max(self.row);
    }

    /// The row is full: go on in the next one, which continues the same text line unless it already
    /// holds a line of its own.
    fn wrap(&mut self, out: &mut String) {
        self.settle_row(out);
        let continued = Row {
            start: self.rows[self.row].start + self.col,
            used: 0,
        };
        self.col = 0;
        if self.row + 1 == self.rows.len() {
            self.rows.pop_front();
            self.rows.push_back(continued);
        } else {
            self.row += 1;
            if self.row > self.bottom {
                self.rows[self.row] = continued;
            }
        }
        if self.rows[self.row].start > 0 {
            self.text_row = self.row;
        }
    }

    /// Bring the text to the cursor's row.
    fn settle_row(&mut self, out: &mut String) {
        let (from, to) = (self.text_row, self.row);
        let lines = |rows: &VecDeque<Row>, first: usize, last: usize| {
            rows.range(first..=last)
                .filter(|row| row.start == 0)
                .count()
        };
        if to > from {
            let down = lines(&self.rows, from + 1, to);
            if down > 0 {
                out.push_str(&"\r\n".repeat(down));
                self.text_col = 0;
            }
        } else if from > to {
            let up = lines(&self.rows, to + 1, from);
            if up > 0 {
                let _ = write!(out, "\x1b[{up}A");
            }
        }
        self.text_row = to;
        self.bottom = self.bottom.max(to);
    }

    /// Bring the text to the cursor, with spaces for columns nothing was written to yet.
    fn seek(&mut self, out: &mut String) {
        self.settle_row(out);
        let row = self.rows[self.row];
        let filled = self.col.min(row.used);
        let column = row.start + filled;
        if self.text_col != column {
            if column == 0 {
                out.push('\r');
            } else {
                let _ = write!(out, "\x1b[{}G", column + 1);
            }
        }
        out.extend(std::iter::repeat_n(' ', self.col - filled));
        self.text_col = row.start + self.col;
        self.rows[self.row].used = row.used.max(self.col);
    }

    /// Blank the columns `from..to` of the cursor's row; the cursor stays. The row can hold more than
    /// `cols` columns after the screen became narrower, so "to the end" is `usize::MAX`.
    fn erase(&mut self, from: usize, to: usize, out: &mut String) {
        let used = self.rows[self.row].used;
        let to = to.min(used);
        if to <= from {
            return;
        }
        let col = std::mem::replace(&mut self.col, from);
        self.seek(out);
        self.col = col;
        let wrapped = self.row < self.bottom && self.rows[self.row + 1].start > 0;
        if to == used && !wrapped {
            out.push_str("\x1b[K");
            self.rows[self.row].used = from;
        } else {
            let _ = write!(out, "\x1b[{}X", to - from);
        }
    }

    fn erase_rows(&mut self, rows: std::ops::Range<usize>, out: &mut String) {
        let row = self.row;
        for erased in rows {
            self.row = erased;
            self.erase(0, usize::MAX, out);
        }
        self.row = row;
    }

    fn erase_below(&mut self, out: &mut String) {
        if self.bottom > self.row {
            self.erase_rows(self.row + 1..self.bottom + 1, out);
            // All of it is blank now, so no row below continues a wrapped line any more.
            self.settle_row(out);
            self.rows
                .range_mut(self.row + 1..)
                .for_each(|row| *row = Row::default());
            self.bottom = self.row;
        }
        self.erase(self.col, usize::MAX, out);
    }

    /// The whole screen was cleared. The text keeps what was on it, as a terminal keeps its
    /// scrollback, and the new screen starts below.
    fn start_screen(&mut self, out: &mut String) {
        if self.rows.iter().all(|row| row.used == 0) {
            return;
        }
        let row = std::mem::replace(&mut self.row, self.bottom);
        self.settle_row(out);
        self.row = row;
        let last = self.rows[self.bottom];
        if last.start + last.used > 0 {
            out.push_str("\r\n");
        }
        self.rows.iter_mut().for_each(|row| *row = Row::default());
        self.bottom = 0;
        self.text_row = 0;
        self.text_col = 0;
    }

    fn control(&mut self, csi: &Csi<'_>, out: &mut String) {
        if let Some(modes) = csi.params.strip_prefix('?') {
            if matches!(csi.last, 'h' | 'l')
                && modes
                    .split(';')
                    .any(|mode| matches!(mode, "47" | "1047" | "1049"))
            {
                self.start_screen(out);
            }
            out.push_str(csi.raw);
            return;
        }
        let (count, col) = (csi.number(0), self.column());
        let (last_row, last_col) = (self.rows.len() - 1, self.cols - 1);
        let up = self.row.saturating_sub(count);
        let down = self.row.saturating_add(count).min(last_row);
        match csi.last {
            'A' => (self.row, self.col) = (up, col),
            'B' => (self.row, self.col) = (down, col),
            'C' => self.col = col.saturating_add(count).min(last_col),
            'D' => self.col = col.saturating_sub(count),
            'E' => (self.row, self.col) = (down, 0),
            'F' => (self.row, self.col) = (up, 0),
            'G' | '`' => self.col = (count - 1).min(last_col),
            'd' => (self.row, self.col) = ((count - 1).min(last_row), col),
            'H' | 'f' => {
                self.row = (count - 1).min(last_row);
                self.col = (csi.number(1) - 1).min(last_col);
            }
            'X' => self.erase(self.col, self.col.saturating_add(count), out),
            'K' => match csi.params {
                "1" => self.erase(0, col + 1, out),
                "2" => self.erase(0, usize::MAX, out),
                _ => self.erase(self.col, usize::MAX, out),
            },
            'J' => match csi.params {
                "1" => {
                    self.erase_rows(0..self.row, out);
                    self.erase(0, col + 1, out);
                }
                "2" => self.start_screen(out),
                "3" => {}
                _ => self.erase_below(out),
            },
            _ => out.push_str(csi.raw),
        }
        // A move down ends the line. Write that now: nothing may follow for a long time, and a
        // monitor waits for the end of the line.
        if matches!(csi.last, 'B' | 'E' | 'H' | 'd' | 'f') && self.row > self.text_row {
            self.settle_row(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_format::lay_out;

    /// What the tools show for a raw stream, however it is cut into chunks.
    fn shown(cols: u16, rows: u16, raw: &str) -> String {
        let whole = ConptyText::new(cols, rows).feed(raw);
        let mut pieces = ConptyText::new(cols, rows);
        let pieced = raw
            .chars()
            .map(|ch| pieces.feed(ch.encode_utf8(&mut [0; 4])))
            .collect::<String>();
        assert_eq!(pieced, whole);
        lay_out(&whole)
    }

    // The streams marked "captured" were recorded on Windows 11 (build 26200); the expected text is
    // what the same command wrote to a pipe, with tabs drawn as spaces.

    #[test]
    fn captured_git_status_keeps_every_line_and_indent() {
        let raw = "O\x1b[?25ln branch main\r\nChanges not staged for commit:\r\n  (use \"git add <file>...\" to update what will be committed)\r\n  (use \"git restore <file>...\" to discard changes in working directory)\x1b[31m\x1b[5;9Hmodified:   a.txt\x1b[m\x1b[7;1HUntracked files:\r\n  (use \"git add <file>...\" to include in what will be committed)\x1b[31m\x1b[9;9Hblank.js\x1b[10;9Hcursor.js\x1b[11;9Hkorean.js\x1b[12;9Hlong.js\x1b[13;9Hnew.txt\x1b[14;9Hpackage.json\x1b[15;9Hprogress.js\x1b[16;9Hscroll.js\x1b[17;9Htable.js\x1b[m\x1b[19;1Hno changes added to commit (use \"git add\" and/or \"git commit -a\")\r\n\x1b[?25h";
        let expected = "On branch main\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n  (use \"git restore <file>...\" to discard changes in working directory)\n        modified:   a.txt\n\nUntracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n        blank.js\n        cursor.js\n        korean.js\n        long.js\n        new.txt\n        package.json\n        progress.js\n        scroll.js\n        table.js\n\nno changes added to commit (use \"git add\" and/or \"git commit -a\")\n";
        assert_eq!(shown(120, 30, raw), expected);
    }

    #[test]
    fn captured_dir_and_blank_lines_keep_the_empty_lines() {
        assert_eq!(
            shown(
                120,
                30,
                "\x1b[?25l 볼륨 일련 번호: 1234-ABCD\x1b[3;1H C:\\repo 디렉터리\x1b[5;1H2026-12-24  오전 03:02    <DIR>          .\r\n2026-12-24  오전 03:02                 8 a.txt\r\n"
            ),
            " 볼륨 일련 번호: 1234-ABCD\n\n C:\\repo 디렉터리\n\n2026-12-24  오전 03:02    <DIR>          .\n2026-12-24  오전 03:02                 8 a.txt\n"
        );
        assert_eq!(
            shown(
                80,
                24,
                "\x1b[?25lfirst\x1b[4;1Hafter two blanks\r\n    indented\r\n\x1b[?25h"
            ),
            "first\n\n\nafter two blanks\n    indented\n"
        );
    }

    #[test]
    fn captured_tables_and_korean_keep_their_spaces() {
        for line in [
            "name                        size         date\r\nalpha                          1         2026-12-24\r\n                                         only-last\r\n",
            "한글   가나   end\r\n",
        ] {
            assert_eq!(shown(80, 24, line), line.replace("\r\n", "\n"));
        }
    }

    #[test]
    fn captured_redraws_are_not_duplicated() {
        // `npm install`, a progress counter, and a program that goes back two lines.
        assert_eq!(
            shown(
                80,
                24,
                "\\\x1b[?25l\x1b[H\x1b[?25h\x1b[K\r\nadded 1 package in 343ms\r\n\x1b[K"
            ),
            "\nadded 1 package in 343ms\n"
        );
        assert_eq!(
            shown(
                80,
                24,
                "progress 0%   \x1b[?25l\x1b[Hprogress 100%   \r\ndone\r\n\x1b[?25h"
            ),
            "progress 100%   \ndone\n"
        );
        assert_eq!(
            shown(
                80,
                24,
                "one\r\ntwo\r\nthree\r\n\x1b[?25l\x1b[2;1HTWO again\x1b[K\x1b[4;1Hend\r\n\x1b[?25h"
            ),
            "one\nTWO again\nthree\nend\n"
        );
    }

    #[test]
    fn captured_long_line_stays_one_line_and_keeps_later_rows_right() {
        let long = "0123456789".repeat(20);
        for cols in [80, 120] {
            assert_eq!(
                shown(cols, 24, &format!("{long}\r\nafter\r\n")),
                format!("{long}\nafter\n")
            );
        }
        // At 80 columns the line fills rows 1 to 3, so row 5 is one empty line further down.
        assert_eq!(
            shown(80, 24, &format!("{long}\x1b[5;1Hafter\x1b[3;1HXY")),
            format!("{}XY{}\n\nafter", &long[..160], &long[162..])
        );
    }

    #[test]
    fn captured_scrolling_keeps_all_lines() {
        let raw = (1..=60)
            .map(|line| format!("line {line}{}end\r\n", " ".repeat(line % 7)))
            .collect::<String>();
        assert_eq!(shown(80, 24, &raw), raw.replace("\r\n", "\n"));
    }

    #[test]
    fn rows_count_from_the_top_of_a_scrolled_screen() {
        let lines = (1..=8)
            .map(|line| format!("{line}\r\n"))
            .collect::<String>();
        // Five rows show the lines 5 to 8 and the empty one the cursor is on.
        assert_eq!(
            shown(
                80,
                5,
                &format!("{lines}\x1b[4;1Hnew\x1b[5;1H9\r\n\x1b[5;1H10")
            ),
            "1\n2\n3\n4\n5\n6\n7\nnew\n9\n10"
        );
        let mut resized = ConptyText::new(80, 24);
        let mut text = resized.feed(&lines);
        resized.resize(80, 5);
        text.push_str(&resized.feed("\x1b[4;1Hnew"));
        assert_eq!(lay_out(&text), "1\n2\n3\n4\n5\n6\n7\nnew\n");
    }

    #[test]
    fn a_line_from_before_the_screen_became_narrower_is_erased_whole() {
        let mut conpty = ConptyText::new(80, 24);
        let mut text = conpty.feed("0123456789abcdef");
        conpty.resize(10, 24);
        text.push_str(&conpty.feed("\r\x1b[Knew"));
        assert_eq!(lay_out(&text), "new");
    }

    #[test]
    fn moves_become_line_breaks_and_spaces() {
        assert_eq!(shown(80, 24, "a\x1b[2;1Hb"), "a\nb");
        assert_eq!(shown(80, 24, "a\x1b[3Cb"), "a   b");
        assert_eq!(shown(80, 24, "a\x1b[3X\x1b[3Cb"), "a   b");
        assert_eq!(shown(80, 24, "한글\x1b[1;6Hx"), "한글 x");
        assert_eq!(shown(80, 24, "a\tb\x1b[1;5Hx"), "a   x   b");
        // Monitors read the lines without laying them out.
        assert_eq!(
            ConptyText::new(80, 24).feed("a\x1b[3;5Hb\r\n"),
            "a\r\n\r\n    b\r\n"
        );
    }

    #[test]
    fn erasing_follows_the_screen() {
        assert_eq!(shown(80, 24, "abcdef\x1b[1;3H\x1b[2X"), "ab  ef");
        assert_eq!(shown(80, 24, "abcdef\x1b[1;3H\x1b[K"), "ab");
        assert_eq!(shown(80, 24, "abcdef\x1b[1;3H\x1b[1K"), "   def");
        assert_eq!(
            shown(80, 24, "one\r\ntwo two\r\nthree\x1b[2;1H\x1b[Jend"),
            "one\nend\n"
        );
        // A frame that wrapped is replaced by two short lines.
        assert_eq!(shown(10, 5, "0123456789abc\x1b[1;1H\x1b[Jx\r\ny"), "x\ny");
    }

    #[test]
    fn a_cleared_screen_keeps_the_text_before_it() {
        assert_eq!(shown(80, 24, "\x1b[2J\x1b[Hnew"), "new");
        assert_eq!(shown(80, 24, "old\r\n\x1b[2J\x1b[Hnew"), "old\nnew");
        assert_eq!(shown(80, 24, "old\x1b[?1049h\x1b[Hnew"), "old\nnew");
    }

    #[test]
    fn an_unfinished_sequence_does_not_swallow_text() {
        assert_eq!(shown(80, 24, "\x1b]0;title\r\nkept"), "\nkept");
        assert_eq!(shown(80, 24, "\x1b]0;title\x1b[31mkept"), "kept");
        assert_eq!(shown(80, 24, "\x1b]0;title\x1b\\kept\x1b[3"), "kept");
    }
}
