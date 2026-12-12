//! A terminal that follows the output of a program without ever answering it, and the escape
//! sequences that rebuild its state in another terminal.

use std::{sync::Arc, time::Instant};

use alacritty_terminal::{
    event::{Event, EventListener},
    grid::{Cursor, Dimensions, Grid, Row},
    index::{Column, Line},
    term::{
        Config, Osc52, Term, TermMode,
        cell::{Cell, Flags, Hyperlink},
    },
    vte::ansi::{
        CharsetIndex, Color, CursorShape, CursorStyle, NamedColor, Processor, StandardCharset,
        StdSyncHandler,
    },
};
use parking_lot::Mutex;

use crate::mirror::SnapshotKind;

/// The attributes of a cell that SGR and OSC 8 set.
const PEN_FLAGS: Flags = Flags::BOLD
    .union(Flags::DIM)
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::INVERSE)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);
const CHARSET_INDEXES: [CharsetIndex; 4] = [
    CharsetIndex::G0,
    CharsetIndex::G1,
    CharsetIndex::G2,
    CharsetIndex::G3,
];
/// The palette, then the foreground, background and cursor colors, which OSC 10 to 12 set.
const SETTABLE_COLORS: usize = NamedColor::Cursor as usize + 1;

/// Keeps the title, and drops every answer to the program: the client displaying the terminal
/// answers, and the program must not get two answers.
#[derive(Clone, Default)]
pub(crate) struct MirrorListener(Arc<Mutex<MirrorEvents>>);

#[derive(Default)]
struct MirrorEvents {
    title: Option<String>,
    dropped_answers: usize,
}

impl EventListener for MirrorListener {
    fn send_event(&self, event: Event) {
        let mut events = self.0.lock();
        match event {
            Event::Title(title) => events.title = Some(title),
            Event::ResetTitle => events.title = None,
            Event::PtyWrite(_)
            | Event::ColorRequest(..)
            | Event::TextAreaSizeRequest(_)
            | Event::ClipboardLoad(..) => events.dropped_answers += 1,
            _ => {}
        }
    }
}

struct MirrorDimensions {
    columns: usize,
    lines: usize,
}

impl Dimensions for MirrorDimensions {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

fn mirror_config(history_lines: usize) -> Config {
    Config {
        scrolling_history: history_lines,
        osc52: Osc52::Disabled,
        kitty_keyboard: false,
        ..Config::default()
    }
}

pub(crate) struct MirrorTerm {
    term: Term<MirrorListener>,
    processor: Processor<StdSyncHandler>,
    listener: MirrorListener,
}

impl MirrorTerm {
    pub(crate) fn new(columns: usize, lines: usize, history_lines: usize) -> Self {
        let listener = MirrorListener::default();
        let term = Term::new(
            mirror_config(history_lines),
            &MirrorDimensions { columns, lines },
            listener.clone(),
        );
        Self {
            term,
            processor: Processor::new(),
            listener,
        }
    }

    pub(crate) fn advance(&mut self, bytes: &[u8]) {
        // A synchronized update that outlived its timeout ends, as it would on screen.
        if self
            .processor
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            self.processor.stop_sync(&mut self.term);
        }
        self.processor.advance(&mut self.term, bytes);
    }

    pub(crate) fn resize(&mut self, columns: usize, lines: usize) {
        self.term.resize(MirrorDimensions { columns, lines });
    }

    /// Clears the terminal the way the client does.
    pub(crate) fn clear(&mut self) {
        self.processor.stop_sync(&mut self.term);
        super::clear_saved_screen(&mut self.term);
    }

    pub(crate) fn set_history_limit(&mut self, history_lines: usize) {
        self.term.set_options(mirror_config(history_lines));
    }

    pub(crate) fn history_lines(&self) -> usize {
        self.term.grid().history_size()
    }

    pub(crate) fn title(&self) -> Option<String> {
        self.listener.0.lock().title.clone()
    }

    pub(crate) fn dropped_answers(&self) -> usize {
        self.listener.0.lock().dropped_answers
    }

    /// The memory of both screens and a full history.
    pub(crate) fn memory_capacity(columns: usize, lines: usize, history_lines: usize) -> usize {
        (history_lines + 2 * lines) * columns * size_of::<Cell>()
    }

    pub(crate) fn memory_estimate(&self) -> usize {
        let grid = self.term.grid();
        // Both screens, plus the history.
        let lines = grid.history_size() + 2 * grid.screen_lines();
        lines * grid.columns() * size_of::<Cell>() + self.processor.sync_bytes_count()
    }

    pub(crate) fn size(&self) -> (usize, usize) {
        (self.term.columns(), self.term.screen_lines())
    }

    /// The escape sequences that rebuild the state of the terminal: in a new terminal of the
    /// same size for a full snapshot, over the screen of a terminal that missed some output for
    /// a refresh.
    pub(crate) fn snapshot(&mut self, kind: SnapshotKind, history_lines: Option<usize>) -> Vec<u8> {
        // The state must be that of all the output so far.
        self.processor.stop_sync(&mut self.term);
        let title = self.title();
        serialize(&self.term, kind, history_lines, title.as_deref())
    }
}

fn serialize<T>(
    term: &Term<T>,
    kind: SnapshotKind,
    history_lines: Option<usize>,
    title: Option<&str>,
) -> Vec<u8> {
    let mut writer = VtWriter::default();
    let screen_lines = term.screen_lines();
    let alternate_screen = term.mode().contains(TermMode::ALT_SCREEN);
    let (primary, alternate) = if alternate_screen {
        (term.inactive_grid(), Some(term.grid()))
    } else {
        (term.grid(), None)
    };

    writer.reset(kind);
    if kind == SnapshotKind::Refresh {
        // Moves what the client shows into its history, which keeps what it already had, and
        // leaves a blank screen to write on: writing over a wide character at the start of a
        // line drops the spacer that wraps the line above.
        writer.cup(screen_lines - 1, 0);
        writer.text(&"\n".repeat(screen_lines));
    }
    // While the alternate screen is shown, the cursor of the primary one is also its saved
    // cursor: entering the alternate screen below sets both.
    if !alternate_screen {
        // Entering the alternate screen resets everything of it but its saved cursor.
        let saved_cursor = &term.inactive_grid().saved_cursor;
        if !is_default_cursor(saved_cursor) {
            writer.csi("?1049h");
            writer.saved_cursor(saved_cursor);
            writer.csi("?1049l");
        }
        writer.saved_cursor(&primary.saved_cursor);
    }
    let history_lines = match kind {
        SnapshotKind::Full => history_lines
            .unwrap_or(usize::MAX)
            .min(primary.history_size()),
        SnapshotKind::Refresh => 0,
    };
    writer.lines(primary, history_lines);
    if let Some(alternate) = alternate {
        writer.cursor(&primary.cursor, 0);
        writer.csi("?1049h");
        writer.saved_cursor(&alternate.saved_cursor);
        writer.lines(alternate, 0);
    }

    let active = term.grid();
    writer.csi("3g");
    for column in term.tab_stops() {
        writer.cup(0, column.0);
        writer.esc("H");
    }
    let region = term.scroll_region();
    // Regions of one line or none only come from a bottom margin beyond the screen.
    let bottom_margin = if region.end.0 as usize == screen_lines {
        region.end.0.max(region.start.0 + 2)
    } else {
        region.end.0
    };
    writer.csi(&format!("{};{bottom_margin}r", region.start.0 + 1));
    let origin = term.mode().contains(TermMode::ORIGIN);
    if origin {
        writer.csi("?6h");
    }
    if origin && !region.contains(&active.cursor.point.line) {
        // In origin mode, only restoring the saved cursor puts the cursor out of the region.
        writer.esc("8");
    } else {
        writer.cursor(&active.cursor, if origin { region.start.0 } else { 0 });
    }
    writer.active_charset(term.active_charset());
    writer.modes(*term.mode());
    writer.cursor_style(term.cursor_style());
    writer.colors(|index| term.colors()[index]);
    if let Some(title) = title {
        writer.osc(&format!("2;{title}"));
    }
    writer.bytes
}

fn is_default_cursor(cursor: &Cursor<Cell>) -> bool {
    cursor.point == Default::default()
        && !cursor.input_needs_wrap
        && Pen::of(&cursor.template) == Pen::default()
        && CHARSET_INDEXES
            .iter()
            .all(|index| cursor.charsets[*index] == StandardCharset::Ascii)
}

/// What SGR and OSC 8 set: the attributes a printed character takes.
#[derive(Clone, Debug, PartialEq)]
struct Pen {
    fg: Color,
    bg: Color,
    flags: Flags,
    underline_color: Option<Color>,
    hyperlink: Option<Hyperlink>,
}

impl Default for Pen {
    fn default() -> Self {
        Self::of(&Cell::default())
    }
}

impl Pen {
    fn of(cell: &Cell) -> Self {
        Self {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & PEN_FLAGS,
            underline_color: cell.underline_color(),
            hyperlink: cell.hyperlink(),
        }
    }
}

#[derive(Default)]
struct VtWriter {
    bytes: Vec<u8>,
    /// The pen of the terminal being written to, once known.
    pen: Option<Pen>,
}

impl VtWriter {
    fn text(&mut self, text: &str) {
        self.bytes.extend_from_slice(text.as_bytes());
    }

    fn esc(&mut self, sequence: &str) {
        self.bytes.push(0x1b);
        self.text(sequence);
    }

    fn csi(&mut self, sequence: &str) {
        self.text("\x1b[");
        self.text(sequence);
    }

    fn osc(&mut self, sequence: &str) {
        self.text("\x1b]");
        self.text(sequence);
        self.text("\x1b\\");
    }

    fn cup(&mut self, line: usize, column: usize) {
        self.csi(&format!("{};{}H", line + 1, column + 1));
    }

    /// Brings the terminal to a known state, in which writing lines from the top of the screen
    /// reproduces them.
    fn reset(&mut self, kind: SnapshotKind) {
        if kind == SnapshotKind::Refresh {
            self.csi("?1049l");
        }
        self.csi("r");
        self.csi("?6l");
        self.csi("?7h");
        self.csi("4l");
        self.csi("20l");
        self.charsets(&[StandardCharset::Ascii; 4]);
        self.bytes.push(0x0f);
        self.set_pen(&Pen::default(), true);
    }

    fn set_pen(&mut self, pen: &Pen, force: bool) {
        if !force && self.pen.as_ref() == Some(pen) {
            return;
        }
        let previous_hyperlink = self.pen.as_ref().and_then(|pen| pen.hyperlink.clone());
        let mut sgr = String::from("0");
        let flags = pen.flags;
        for (flag, code) in [
            (Flags::BOLD, "1"),
            (Flags::DIM, "2"),
            (Flags::ITALIC, "3"),
            (Flags::UNDERLINE, "4"),
            (Flags::DOUBLE_UNDERLINE, "4:2"),
            (Flags::UNDERCURL, "4:3"),
            (Flags::DOTTED_UNDERLINE, "4:4"),
            (Flags::DASHED_UNDERLINE, "4:5"),
            (Flags::INVERSE, "7"),
            (Flags::HIDDEN, "8"),
            (Flags::STRIKEOUT, "9"),
        ] {
            if flags.contains(flag) {
                sgr.push(';');
                sgr.push_str(code);
            }
        }
        push_color(&mut sgr, pen.fg, 30, 90, "38", NamedColor::Foreground);
        push_color(&mut sgr, pen.bg, 40, 100, "48", NamedColor::Background);
        if let Some(color) = pen.underline_color {
            push_color(&mut sgr, color, 0, 0, "58", NamedColor::Foreground);
        }
        sgr.push('m');
        self.csi(&sgr);
        if force || previous_hyperlink != pen.hyperlink {
            match &pen.hyperlink {
                Some(hyperlink) => {
                    self.osc(&format!("8;id={};{}", hyperlink.id(), hyperlink.uri()))
                }
                None => self.osc("8;;"),
            }
        }
        self.pen = Some(pen.clone());
    }

    fn charsets(&mut self, charsets: &[StandardCharset; 4]) {
        for (designator, charset) in ["(", ")", "*", "+"].iter().zip(charsets) {
            let charset = match charset {
                StandardCharset::Ascii => "B",
                StandardCharset::SpecialCharacterAndLineDrawing => "0",
            };
            self.esc(&format!("{designator}{charset}"));
        }
    }

    fn cursor_charsets(&mut self, cursor: &Cursor<Cell>) {
        self.charsets(&CHARSET_INDEXES.map(|index| cursor.charsets[index]));
    }

    fn active_charset(&mut self, index: CharsetIndex) {
        match index {
            CharsetIndex::G0 => self.bytes.push(0x0f),
            CharsetIndex::G1 => self.bytes.push(0x0e),
            CharsetIndex::G2 => self.esc("n"),
            CharsetIndex::G3 => self.esc("o"),
        }
    }

    fn cell(&mut self, cell: &Cell) {
        self.set_pen(&Pen::of(cell), false);
        // Tabs leave a tab character in the cell they start from, for copying: printing it would
        // move the cursor instead.
        let character = if cell.c == '\t' { ' ' } else { cell.c };
        let mut buffer = [0; 4];
        self.text(character.encode_utf8(&mut buffer));
        for character in cell.zerowidth().unwrap_or_default() {
            self.text(character.encode_utf8(&mut buffer));
        }
    }

    /// Writes the last `history_lines` lines of the history of `grid`, then its screen, from the
    /// top of the screen. A wrapped line continues on the next one by wrapping again, so that the
    /// client can reflow it.
    fn lines(&mut self, grid: &Grid<Cell>, history_lines: usize) {
        let first = -(history_lines as i32);
        let last = grid.screen_lines() as i32 - 1;
        self.cup(0, 0);
        let mut previous_wrapped = false;
        for line in first..=last {
            let row = &grid[Line(line)];
            let wrapped = line < last && is_wrapped(row);
            let next_starts_wide = line < last && starts_wide(&grid[Line(line + 1)]);
            if self.row(row, wrapped, previous_wrapped, next_starts_wide) {
                // Lines fill the screen from the top, then scroll it.
                let next_screen_line = (line - first + 1).min(last);
                self.remove_placeholder(next_screen_line as usize);
            }
            previous_wrapped = wrapped;
            if !wrapped && line < last {
                self.text("\r\n");
            }
        }
        if last >= 1 && is_wrapped(&grid[Line(last)]) {
            self.wrapped_bottom_row(grid, last);
        }
    }

    /// Writes the cells of a row, all of them when it wraps, and at least its first one after a
    /// row that wraps, which wraps on it.
    ///
    /// A row that wraps before a wide character ends with a spacer, which only writing a wide
    /// character that does not fit creates. When the next row does not start with one anymore,
    /// a placeholder wraps on it instead, and the cursor returns to its start: the next row
    /// overwrites the placeholder. Returns whether it did.
    fn row(
        &mut self,
        row: &Row<Cell>,
        wrapped: bool,
        after_wrapped_row: bool,
        next_starts_wide: bool,
    ) -> bool {
        let columns = row.len();
        let end = if wrapped {
            columns
        } else {
            let written = (0..columns)
                .rev()
                .find(|column| !is_blank(&row[Column(*column)]))
                .map_or(0, |column| column + 1);
            written.max(usize::from(after_wrapped_row))
        };
        self.cells(row, end);
        if wrapped {
            let last = &row[Column(columns - 1)];
            if last.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) && !next_starts_wide {
                self.set_pen(&Pen::of(last), false);
                self.text("\u{3000}");
                self.set_pen(&Pen::default(), false);
                return true;
            }
            return false;
        }
        // Lines scrolled in or erased take the background of the pen.
        self.set_pen(&Pen::default(), false);
        if end < columns {
            self.csi("K");
        }
        false
    }

    /// Writes the cells of `row` that cover its first `end` columns.
    fn cells(&mut self, row: &Row<Cell>, end: usize) {
        let last_column = row.len() - 1;
        let mut column = 0;
        while column < end {
            let cell = &row[Column(column)];
            column += 1;
            // Spacers are written with their wide character, which creates them. Deleting
            // characters can move a leading spacer from the end of its line, where it is blank.
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                || (cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                    && column - 1 == last_column)
            {
                continue;
            }
            self.cell(cell);
            // A wide character covers the next cell, even when deleting characters left it
            // without its spacer.
            if cell.flags.contains(Flags::WIDE_CHAR) {
                column += 1;
            }
        }
    }

    /// Scrolls the line of a placeholder out of a scroll region that starts there, which leaves
    /// the line above its spacer, unlike overwriting it. The region ends one line lower, or at
    /// the bottom of the screen, which it may exceed: lines below have not been written yet.
    fn remove_placeholder(&mut self, screen_line: usize) {
        self.csi(&format!("{};{}r", screen_line + 1, screen_line + 2));
        self.csi("1S");
        self.csi("r");
        self.cup(screen_line, 0);
    }

    /// A line only gets its wrap flag by wrapping, which the bottom line cannot do without
    /// scrolling the screen. It is written one line up, in a scroll region of the last two lines,
    /// wraps there, then scrolls down to the bottom. The line above is written again afterwards.
    ///
    /// Writing over wide characters changes the cells around them, and the spacer that wraps the
    /// line above: the cells written over are erased first, which changes nothing else.
    fn wrapped_bottom_row(&mut self, grid: &Grid<Cell>, last: i32) {
        let above = last - 1;
        let bottom = &grid[Line(last)];
        let above_row = &grid[Line(above)];
        for line in [above, last] {
            self.cup(line as usize, 0);
            self.csi("2K");
        }
        self.csi(&format!("{};{}r", above + 1, last + 1));
        self.cup(above as usize, 0);
        if !self.row(bottom, true, false, false) {
            self.text(" ");
        }
        self.set_pen(&Pen::default(), false);
        self.csi("1T");

        let above_wrapped = is_wrapped(above_row);
        if above_wrapped {
            let placeholder = !starts_wide(bottom)
                && above_row[Column(above_row.len() - 1)]
                    .flags
                    .contains(Flags::LEADING_WIDE_CHAR_SPACER);
            let erased = if placeholder || starts_wide(bottom) {
                2
            } else {
                1
            };
            self.cup(last as usize, 0);
            self.csi(&format!("{erased}X"));
        }
        self.cup(above as usize, 0);
        if self.row(above_row, above_wrapped, false, starts_wide(bottom)) {
            // The placeholder covers the first two cells of the bottom line. Writing over it
            // loses the spacer of the line above, a flag only reflowing looks at.
            self.cup(last as usize, 0);
            self.cells(bottom, 2);
        } else if above_wrapped {
            // Wraps on the bottom line by writing its first cell again.
            self.cells(bottom, 1);
        }
        self.set_pen(&Pen::default(), false);
        self.csi("r");
    }

    /// Leaves the next character to wrap, the cursor being in the last column, without writing
    /// anything: without automatic wrapping, a wide character that does not fit is not written.
    fn wait_to_wrap(&mut self) {
        self.csi("?7l");
        self.text("\u{3000}");
        self.csi("?7h");
    }

    /// Sets the saved cursor of the screen, then resets the pen and character sets.
    fn saved_cursor(&mut self, cursor: &Cursor<Cell>) {
        self.cup(cursor.point.line.0 as usize, cursor.point.column.0);
        if cursor.input_needs_wrap {
            self.wait_to_wrap();
        }
        self.set_pen(&Pen::of(&cursor.template), false);
        self.cursor_charsets(cursor);
        self.esc("7");
        self.charsets(&[StandardCharset::Ascii; 4]);
        self.set_pen(&Pen::default(), false);
    }

    /// Moves the cursor where it is in `grid`, `line_offset` being the top of the scroll region
    /// in origin mode, then sets its pen and character sets.
    fn cursor(&mut self, cursor: &Cursor<Cell>, line_offset: i32) {
        let line = (cursor.point.line.0 - line_offset).max(0) as usize;
        self.cup(line, cursor.point.column.0);
        if cursor.input_needs_wrap {
            self.wait_to_wrap();
        }
        self.set_pen(&Pen::of(&cursor.template), false);
        self.cursor_charsets(cursor);
    }

    fn modes(&mut self, mode: TermMode) {
        let mut private = |enabled: bool, code: &str| {
            let suffix = if enabled { 'h' } else { 'l' };
            self.csi(&format!("?{code}{suffix}"));
        };
        private(mode.contains(TermMode::APP_CURSOR), "1");
        private(mode.contains(TermMode::LINE_WRAP), "7");
        private(mode.contains(TermMode::SHOW_CURSOR), "25");
        // Mouse protocols and encodings are each exclusive: setting one unsets the others.
        for code in ["1000", "1002", "1003", "1005", "1006"] {
            private(false, code);
        }
        for (flag, code) in [
            (TermMode::MOUSE_REPORT_CLICK, "1000"),
            (TermMode::MOUSE_DRAG, "1002"),
            (TermMode::MOUSE_MOTION, "1003"),
            (TermMode::UTF8_MOUSE, "1005"),
            (TermMode::SGR_MOUSE, "1006"),
        ] {
            if mode.contains(flag) {
                private(true, code);
            }
        }
        private(mode.contains(TermMode::FOCUS_IN_OUT), "1004");
        private(mode.contains(TermMode::ALTERNATE_SCROLL), "1007");
        private(mode.contains(TermMode::URGENCY_HINTS), "1042");
        private(mode.contains(TermMode::BRACKETED_PASTE), "2004");
        let mut public = |enabled: bool, code: &str| {
            let suffix = if enabled { 'h' } else { 'l' };
            self.csi(&format!("{code}{suffix}"));
        };
        public(mode.contains(TermMode::INSERT), "4");
        public(mode.contains(TermMode::LINE_FEED_NEW_LINE), "20");
        self.esc(if mode.contains(TermMode::APP_KEYPAD) {
            "="
        } else {
            ">"
        });
    }

    fn cursor_style(&mut self, style: CursorStyle) {
        let code = if style == CursorStyle::default() {
            0
        } else {
            match (style.shape, style.blinking) {
                (CursorShape::Underline, true) => 3,
                (CursorShape::Underline, false) => 4,
                (CursorShape::Beam, true) => 5,
                (CursorShape::Beam, false) => 6,
                (_, true) => 1,
                (_, false) => 2,
            }
        };
        self.csi(&format!("{code} q"));
    }

    fn colors(&mut self, color: impl Fn(usize) -> Option<alacritty_terminal::vte::ansi::Rgb>) {
        self.osc("104");
        for code in ["110", "111", "112"] {
            self.osc(code);
        }
        for index in 0..SETTABLE_COLORS {
            let Some(rgb) = color(index) else {
                continue;
            };
            let spec = format!("rgb:{:02x}/{:02x}/{:02x}", rgb.r, rgb.g, rgb.b);
            match index {
                index if index < 256 => self.osc(&format!("4;{index};{spec}")),
                index if index == NamedColor::Foreground as usize => {
                    self.osc(&format!("10;{spec}"))
                }
                index if index == NamedColor::Background as usize => {
                    self.osc(&format!("11;{spec}"))
                }
                _ => self.osc(&format!("12;{spec}")),
            }
        }
    }
}

fn starts_wide(row: &Row<Cell>) -> bool {
    row[Column(0)].flags.contains(Flags::WIDE_CHAR)
}

fn is_wrapped(row: &Row<Cell>) -> bool {
    row[Column(row.len() - 1)].flags.contains(Flags::WRAPLINE)
}

/// A cell nothing was written to, or that was erased with the default background.
fn is_blank(cell: &Cell) -> bool {
    (cell.c == ' ' || cell.c == '\t')
        && Pen::of(cell) == Pen::default()
        && cell
            .zerowidth()
            .is_none_or(|zerowidth| zerowidth.is_empty())
        && !cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}

fn push_color(
    sgr: &mut String,
    color: Color,
    normal_base: u8,
    bright_base: u8,
    extended: &str,
    default: NamedColor,
) {
    match color {
        Color::Named(named) if named == default => {}
        Color::Named(named) if (named as usize) < 8 && normal_base > 0 => {
            sgr.push_str(&format!(";{}", normal_base as usize + named as usize));
        }
        Color::Named(named) if (named as usize) < 16 && bright_base > 0 => {
            sgr.push_str(&format!(";{}", bright_base as usize + named as usize - 8));
        }
        Color::Named(named) if (named as usize) < 16 => {
            sgr.push_str(&format!(";{extended};5;{}", named as usize));
        }
        // Other named colors are not set by escape sequences.
        Color::Named(_) => {}
        Color::Indexed(index) => sgr.push_str(&format!(";{extended};5;{index}")),
        Color::Spec(rgb) => {
            sgr.push_str(&format!(";{extended};2;{};{};{}", rgb.r, rgb.g, rgb.b));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use alacritty_terminal::{
        index::Column,
        vte::ansi::{Rgb, StandardCharset},
    };
    use proptest::prelude::*;

    use super::*;

    /// A cell, compared by what it shows: tab markers are spaces, and empty extra storage is
    /// none.
    #[derive(Debug, PartialEq)]
    struct CellState {
        character: char,
        fg: Color,
        bg: Color,
        flags: Flags,
        zerowidth: Vec<char>,
        underline_color: Option<Color>,
        hyperlink: Option<(String, String)>,
    }

    fn cell_state(cell: &Cell) -> CellState {
        CellState {
            character: if cell.c == '\t' { ' ' } else { cell.c },
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags,
            zerowidth: cell.zerowidth().unwrap_or_default().to_vec(),
            underline_color: cell.underline_color(),
            hyperlink: cell.hyperlink().map(|link| hyperlink_state(&link)),
        }
    }

    /// Links without an id get one from a counter of the process: links created on both sides
    /// after a snapshot get different ones.
    fn hyperlink_state(link: &Hyperlink) -> (String, String) {
        let id = if link.id().ends_with("_alacritty") {
            "generated"
        } else {
            link.id()
        };
        (id.to_string(), link.uri().to_string())
    }

    #[derive(Debug, PartialEq)]
    struct CursorState {
        line: i32,
        column: usize,
        input_needs_wrap: bool,
        pen: CellState,
        charsets: [StandardCharset; 4],
    }

    fn cursor_state(cursor: &Cursor<Cell>) -> CursorState {
        let mut pen = cell_state(&cursor.template);
        pen.character = ' ';
        pen.zerowidth.clear();
        pen.flags &= PEN_FLAGS;
        CursorState {
            line: cursor.point.line.0,
            column: cursor.point.column.0,
            input_needs_wrap: cursor.input_needs_wrap,
            pen,
            charsets: CHARSET_INDEXES.map(|index| cursor.charsets[index]),
        }
    }

    #[derive(Debug, PartialEq)]
    struct GridState {
        lines: Vec<Vec<CellState>>,
        cursor: CursorState,
        saved_cursor: CursorState,
    }

    fn grid_state(grid: &Grid<Cell>, with_history: bool) -> GridState {
        let first = if with_history {
            -(grid.history_size() as i32)
        } else {
            0
        };
        GridState {
            lines: (first..grid.screen_lines() as i32)
                .map(|line| {
                    (0..grid.columns())
                        .map(|column| cell_state(&grid[Line(line)][Column(column)]))
                        .collect()
                })
                .collect(),
            cursor: cursor_state(&grid.cursor),
            saved_cursor: cursor_state(&grid.saved_cursor),
        }
    }

    #[derive(Debug, PartialEq)]
    struct TermState {
        mode: TermMode,
        active: GridState,
        /// The primary screen while the alternate one is shown.
        primary: Option<GridState>,
        /// The saved cursor of the alternate screen while the primary one is shown: the next
        /// alternate screen restores it.
        alternate_saved_cursor: Option<CursorState>,
        scroll_region: Range<Line>,
        tab_stops: Vec<Column>,
        active_charset: CharsetIndex,
        colors: Vec<Option<Rgb>>,
        cursor_style: CursorStyle,
        title: Option<String>,
    }

    fn term_state(mirror: &MirrorTerm, with_history: bool) -> TermState {
        let term = &mirror.term;
        let alternate_screen = term.mode().contains(TermMode::ALT_SCREEN);
        TermState {
            mode: *term.mode(),
            active: grid_state(term.grid(), with_history),
            primary: alternate_screen.then(|| grid_state(term.inactive_grid(), with_history)),
            alternate_saved_cursor: (!alternate_screen)
                .then(|| cursor_state(&term.inactive_grid().saved_cursor)),
            scroll_region: term.scroll_region().clone(),
            tab_stops: term.tab_stops().collect(),
            active_charset: term.active_charset(),
            colors: (0..SETTABLE_COLORS)
                .map(|index| term.colors()[index])
                .collect(),
            cursor_style: term.cursor_style(),
            title: mirror.title(),
        }
    }

    /// Whether escape sequences can rebuild the state of `mirror`. No sequence does what follows,
    /// and the client that did it shows it as the mirror does until the next snapshot:
    /// - inserting or deleting characters can separate a wide character from its spacer, or give
    ///   it the spacer of another;
    /// - a resize can leave the next character to wrap away from the last column;
    /// - a resize on the alternate screen can move the cursor of the primary screen away from
    ///   its saved cursor, which entering the alternate screen sets to the cursor;
    /// - reflowing can put a leading spacer before a wide character of other attributes, where
    ///   writing it takes them;
    /// - deleting characters moves the wrap flag and leading spacer of a line into it, where they
    ///   mean nothing until inserting characters moves them back;
    /// - in origin mode, a cursor moved after being restored out of the scroll region is out of
    ///   reach of any sequence.
    ///
    /// Snapshots also lose the leading spacer of a line above a bottom line that wraps without
    /// starting with a wide character, a flag only reflowing looks at: the spacer comes from a
    /// placeholder that the bottom line overwrites.
    fn is_reproducible(mirror: &MirrorTerm) -> bool {
        let term = &mirror.term;
        let cursor = &term.grid().cursor;
        if term.mode().contains(TermMode::ORIGIN)
            && !term.scroll_region().contains(&cursor.point.line)
            && cursor_state(cursor) != cursor_state(&term.grid().saved_cursor)
        {
            return false;
        }
        if term.mode().contains(TermMode::ALT_SCREEN) {
            let primary = term.inactive_grid();
            if cursor_state(&primary.cursor) != cursor_state(&primary.saved_cursor) {
                return false;
            }
        }
        [term.grid(), term.inactive_grid()].into_iter().all(|grid| {
            let columns = grid.columns();
            let bottom = &grid[Line(grid.screen_lines() as i32 - 1)];
            let above = &grid[Line(grid.screen_lines() as i32 - 2)];
            if is_wrapped(bottom)
                && !starts_wide(bottom)
                && above[Column(columns - 1)]
                    .flags
                    .contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                return false;
            }
            let cursors_are_valid = [&grid.cursor, &grid.saved_cursor]
                .into_iter()
                .all(|cursor| !cursor.input_needs_wrap || cursor.point.column.0 + 1 == columns);
            let wide_characters_are_whole =
                (-(grid.history_size() as i32)..grid.screen_lines() as i32).all(|line| {
                    let row = &grid[Line(line)];
                    (0..columns).all(|column| {
                        let flags = row[Column(column)].flags;
                        let next_is_spacer = column + 1 < columns
                            && row[Column(column + 1)]
                                .flags
                                .contains(Flags::WIDE_CHAR_SPACER);
                        let previous_is_wide = column > 0
                            && row[Column(column - 1)].flags.contains(Flags::WIDE_CHAR)
                            && Pen::of(&row[Column(column - 1)]) == Pen::of(&row[Column(column)]);
                        let is_last = column + 1 == columns;
                        (!flags.contains(Flags::WIDE_CHAR) || next_is_spacer)
                            && (!flags.contains(Flags::WIDE_CHAR_SPACER) || previous_is_wide)
                            && (is_last
                                || !flags
                                    .intersects(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER))
                    })
                });
            let leading_spacers_match =
                (-(grid.history_size() as i32)..grid.screen_lines() as i32 - 1).all(|line| {
                    let spacer = &grid[Line(line)][Column(columns - 1)];
                    let next = &grid[Line(line + 1)][Column(0)];
                    !spacer.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                        || !next.flags.contains(Flags::WIDE_CHAR)
                        || Pen::of(spacer) == Pen::of(next)
                });
            cursors_are_valid && wide_characters_are_whole && leading_spacers_match
        })
    }

    /// The first difference between two states, if any, small enough to read.
    fn first_difference(expected: &TermState, actual: &TermState) -> Option<String> {
        fn grid_difference(name: &str, expected: &GridState, actual: &GridState) -> Option<String> {
            if expected.lines.len() != actual.lines.len() {
                return Some(format!(
                    "{name}: {} lines instead of {}",
                    actual.lines.len(),
                    expected.lines.len()
                ));
            }
            for (line, (expected_line, actual_line)) in
                expected.lines.iter().zip(&actual.lines).enumerate()
            {
                for (column, (expected_cell, actual_cell)) in
                    expected_line.iter().zip(actual_line).enumerate()
                {
                    if expected_cell != actual_cell {
                        return Some(format!(
                            "{name} cell {line},{column}: {actual_cell:?} instead of {expected_cell:?}"
                        ));
                    }
                }
            }
            if expected.cursor != actual.cursor {
                return Some(format!(
                    "{name} cursor: {:?} instead of {:?}",
                    actual.cursor, expected.cursor
                ));
            }
            if expected.saved_cursor != actual.saved_cursor {
                return Some(format!(
                    "{name} saved cursor: {:?} instead of {:?}",
                    actual.saved_cursor, expected.saved_cursor
                ));
            }
            None
        }
        if let Some(difference) = grid_difference("screen", &expected.active, &actual.active) {
            return Some(difference);
        }
        match (&expected.primary, &actual.primary) {
            (Some(expected), Some(actual)) => {
                if let Some(difference) = grid_difference("primary", expected, actual) {
                    return Some(difference);
                }
            }
            (None, None) => {}
            _ => return Some("only one is on the alternate screen".to_string()),
        }
        let fields = [
            (
                "mode",
                format!("{:?}", expected.mode),
                format!("{:?}", actual.mode),
            ),
            (
                "alternate saved cursor",
                format!("{:?}", expected.alternate_saved_cursor),
                format!("{:?}", actual.alternate_saved_cursor),
            ),
            (
                "scroll region",
                format!("{:?}", expected.scroll_region),
                format!("{:?}", actual.scroll_region),
            ),
            (
                "tab stops",
                format!("{:?}", expected.tab_stops),
                format!("{:?}", actual.tab_stops),
            ),
            (
                "active charset",
                format!("{:?}", expected.active_charset),
                format!("{:?}", actual.active_charset),
            ),
            (
                "colors",
                format!("{:?}", expected.colors),
                format!("{:?}", actual.colors),
            ),
            (
                "cursor style",
                format!("{:?}", expected.cursor_style),
                format!("{:?}", actual.cursor_style),
            ),
            (
                "title",
                format!("{:?}", expected.title),
                format!("{:?}", actual.title),
            ),
        ];
        fields
            .into_iter()
            .find(|(_, expected, actual)| expected != actual)
            .map(|(name, expected, actual)| format!("{name}: {actual} instead of {expected}"))
    }

    fn sgr() -> impl Strategy<Value = String> {
        let codes = prop::sample::select(vec![
            "0",
            "1",
            "2",
            "3",
            "4",
            "4:2",
            "4:3",
            "4:4",
            "4:5",
            "7",
            "8",
            "9",
            "21",
            "22",
            "23",
            "24",
            "27",
            "28",
            "29",
            "31",
            "37",
            "39",
            "42",
            "49",
            "91",
            "103",
            "38;5;123",
            "38;5;3",
            "48;2;1;2;3",
            "58;5;9",
            "58;2;9;8;7",
            "59",
        ]);
        prop::collection::vec(codes, 1..4).prop_map(|codes| format!("\x1b[{}m", codes.join(";")))
    }

    /// Escape sequences and text that exercise the state the serializer restores.
    fn operation() -> impl Strategy<Value = String> {
        let text = prop::sample::select(vec![
            "a",
            "hello",
            "wrapping text",
            " ",
            "漢",
            "字e\u{301}",
            "\u{2500}",
            "xyz",
            "\t",
        ])
        .prop_map(str::to_string);
        let fixed = prop::sample::select(vec![
            "\r",
            "\n",
            "\x08",
            "\t",
            "\x0e",
            "\x0f",
            "\x1bD",
            "\x1bM",
            "\x1bE",
            "\x1b7",
            "\x1b8",
            "\x1b[s",
            "\x1b[u",
            "\x1bH",
            "\x1b[g",
            "\x1b[3g",
            "\x1b(0",
            "\x1b(B",
            "\x1b)0",
            "\x1b)B",
            "\x1b[?47h",
            "\x1b[?47l",
            "\x1b[?1047h",
            "\x1b[?1047l",
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[?1h",
            "\x1b[?1l",
            "\x1b[?6h",
            "\x1b[?6l",
            "\x1b[?7h",
            "\x1b[?7l",
            "\x1b[?25h",
            "\x1b[?25l",
            "\x1b[?1000h",
            "\x1b[?1002h",
            "\x1b[?1003l",
            "\x1b[?1004h",
            "\x1b[?1005h",
            "\x1b[?1006h",
            "\x1b[?1007l",
            "\x1b[?2004h",
            "\x1b[?12h",
            "\x1b[?12l",
            "\x1b[4h",
            "\x1b[4l",
            "\x1b[20h",
            "\x1b[20l",
            "\x1b=",
            "\x1b>",
            "\x1b[r",
            "\x1b[2J",
            "\x1b[J",
            "\x1b[1J",
            "\x1b[3J",
            "\x1b[K",
            "\x1b[1K",
            "\x1b[2K",
            "\x1b#8",
            "\x1b]8;id=x;http://a\x1b\\",
            "\x1b]8;;http://b\x07",
            "\x1b]8;;\x1b\\",
            "\x1b]2;a title\x07",
            "\x1b]0;other\x1b\\",
            "\x1b]4;5;rgb:12/34/56\x07",
            "\x1b]10;rgb:aa/bb/cc\x07",
            "\x1b]11;rgb:01/02/03\x07",
            "\x1b]12;rgb:ff/00/ff\x07",
            "\x1b]104\x07",
            "\x1b]110\x07",
        ])
        .prop_map(str::to_string);
        let counted = (
            prop::sample::select(vec!['L', 'M', '@', 'X', 'S', 'T', 'A', 'B', 'C', 'D', 'G']),
            1..4u8,
        )
            .prop_map(|(command, count)| format!("\x1b[{count}{command}"));
        // Deleting more characters than follow the cursor also clears some before it in
        // alacritty, which can leave a wide character without its spacer: a state no sequence
        // rebuilds.
        let delete = Just("\x1b[P".to_string());
        prop_oneof![
            4 => text,
            4 => fixed,
            2 => sgr(),
            2 => counted,
            1 => delete,
            2 => (1..9u8, 1..15u8).prop_map(|(line, column)| format!("\x1b[{line};{column}H")),
            1 => (1..5u8, 0..4u8).prop_map(|(top, height)| format!("\x1b[{top};{}r", top + height)),
            1 => (0..7u8).prop_map(|style| format!("\x1b[{style} q")),
        ]
    }

    fn sequence(max_operations: usize) -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(operation(), 0..max_operations)
            .prop_map(|operations| operations.concat().into_bytes())
    }

    fn replay(columns: usize, lines: usize, history: usize, snapshot: &[u8]) -> MirrorTerm {
        let mut term = MirrorTerm::new(columns, lines, history);
        term.advance(snapshot);
        term
    }

    // Terminals of a single line are left out: their line can only wrap by scrolling, which
    // a snapshot cannot do without adding to the history. So are terminals of two columns,
    // where the spacer of a wide character is the last cell, which holds the wrap flag.
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// A full snapshot rebuilds the state in a new terminal, and both terminals then stay
        /// the same: state that the snapshot missed would show up once used.
        #[test]
        fn full_snapshots_rebuild_the_state(
            columns in 3..12usize,
            lines in 2..6usize,
            history in 0..12usize,
            output in sequence(60),
            resize in prop::option::of((3..12usize, 2..6usize)),
            continuation in sequence(30),
        ) {
            let mut original = MirrorTerm::new(columns, lines, history);
            original.advance(&output);
            if let Some((columns, lines)) = resize {
                original.resize(columns, lines);
            }
            prop_assume!(is_reproducible(&original));
            let (columns, lines) = original.size();
            let snapshot = original.snapshot(SnapshotKind::Full, None);
            let mut copy = replay(columns, lines, history, &snapshot);
            let snapshot_text = String::from_utf8_lossy(&snapshot).into_owned();
            let difference = first_difference(&term_state(&original, true), &term_state(&copy, true));
            prop_assert!(difference.is_none(), "{:?} after {:?}", difference, snapshot_text);

            // A resize leaves state no sequence sets, such as which cells of a line erasing
            // skips, and the client resizes at its own time anyway: until the next snapshot, the
            // two may differ.
            if resize.is_some() {
                return Ok(());
            }
            original.advance(&continuation);
            copy.advance(&continuation);
            let difference = first_difference(&term_state(&original, true), &term_state(&copy, true));
            prop_assert!(difference.is_none(), "continued: {:?} after {:?}", difference, snapshot_text);
        }

        /// A refresh brings a terminal that missed output to the same screen and state, history
        /// apart.
        #[test]
        fn refreshes_redraw_a_stale_terminal(
            columns in 3..12usize,
            lines in 2..6usize,
            stale_output in sequence(40),
            output in sequence(60),
            continuation in sequence(30),
        ) {
            let mut original = MirrorTerm::new(columns, lines, 10);
            original.advance(&stale_output);
            let mut copy = MirrorTerm::new(columns, lines, 10);
            copy.advance(&stale_output);
            original.advance(&output);
            prop_assume!(is_reproducible(&original));

            let snapshot = original.snapshot(SnapshotKind::Refresh, None);
            let snapshot_text = String::from_utf8_lossy(&snapshot).into_owned();
            copy.advance(&snapshot);
            let mut expected = term_state(&original, false);
            let mut actual = term_state(&copy, false);
            // A terminal has no sequence to forget its title.
            if expected.title.is_none() {
                actual.title = None;
            }
            let difference = first_difference(&expected, &actual);
            prop_assert!(difference.is_none(), "{:?} after {:?}", difference, snapshot_text);

            original.advance(&continuation);
            copy.advance(&continuation);
            expected = term_state(&original, false);
            actual = term_state(&copy, false);
            if expected.title.is_none() {
                actual.title = None;
            }
            let difference = first_difference(&expected, &actual);
            prop_assert!(difference.is_none(), "continued: {:?} after {:?}", difference, snapshot_text);
        }
    }

    #[test]
    fn full_screen_programs_are_restored() {
        let mut original = MirrorTerm::new(40, 10, 100);
        for line in 0..30 {
            original.advance(format!("shell line {line}\r\n").as_bytes());
        }
        original.advance(b"$ vim\r\n\x1b[?1049h\x1b[2;9r\x1b[H\x1b[44;97mstatus\x1b[0m");
        original.advance(b"\x1b]8;id=doc;https://zed.dev\x1b\\link\x1b]8;;\x1b\\");
        original.advance(b"\x1b[5;3H\x1b[1;38;2;200;100;50mcolored \xe6\xbc\xa2\x1b[?25l");
        let snapshot = original.snapshot(SnapshotKind::Full, None);
        let mut copy = replay(40, 10, 100, &snapshot);
        assert_eq!(term_state(&original, true), term_state(&copy, true));

        for term in [&mut original, &mut copy] {
            term.advance(b"\x1b[?1049l\x1b[?25h$ ");
        }
        assert_eq!(term_state(&original, true), term_state(&copy, true));
        assert!(copy.term.grid()[Line(8)][Column(0)].c == '$');
    }

    #[test]
    fn full_snapshots_bound_the_history() {
        let mut original = MirrorTerm::new(80, 24, 10_000);
        for line in 0..100_000 {
            original.advance(format!("line {line}\r\n").as_bytes());
        }
        assert_eq!(original.history_lines(), 10_000);
        let snapshot = original.snapshot(SnapshotKind::Full, None);
        assert!(snapshot.len() < 512 * 1024, "{} bytes", snapshot.len());
        let copy = replay(80, 24, 10_000, &snapshot);
        assert_eq!(term_state(&original, true), term_state(&copy, true));

        let short = original.snapshot(SnapshotKind::Full, Some(100));
        assert_eq!(replay(80, 24, 10_000, &short).history_lines(), 100);
    }
}
