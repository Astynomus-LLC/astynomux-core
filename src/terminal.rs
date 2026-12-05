//! VT state with separate live and display coordinates. All bytes, including
//! APCs, go to one persistent Alacritty processor.

mod geometry;
mod graphics;
mod history;
mod images;
mod kitty;
mod reflow;
pub mod row;
mod snapshot;
mod viewport;

use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::{Config, Osc52};
use alacritty_terminal::vte::ansi::{Processor, Timeout};
use alacritty_terminal::{Grid, Term};

pub use alacritty_terminal::term::TermMode;
pub use alacritty_terminal::term::cell::{Cell, Flags};
pub use alacritty_terminal::vte::ansi::{Color, NamedColor};

pub use snapshot::TerminalSnapshot;

use crate::Size;
use crate::protocol::{GraphicImage, Placement};
use graphics::Graphics;

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        self.rows().into()
    }

    fn columns(&self) -> usize {
        self.cols().into()
    }
}

// Synchronized updates suppress renderer redraws, not model mutations. There
// is no renderer to defer here; never strand output waiting for an end marker.
#[derive(Default)]
struct Immediate;

impl Timeout for Immediate {
    fn set_timeout(&mut self, _: Duration) {}
    fn clear_timeout(&mut self) {}
    fn pending_timeout(&self) -> bool {
        false
    }
}

const REPLY_LIMIT: usize = 64 * 1024;

/// Default retained primary-screen history, in physical rows.
pub const SCROLLBACK_LIMIT: usize = 10_000;
/// Upper bound on the configurable pane history, in physical rows.
pub const MAX_SCROLLBACK_LINES: usize = 100_000;

#[derive(Default)]
struct Replies {
    bytes: Vec<u8>,
    dropped: u64,
}

#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Replies>>);

impl Listener {
    fn push(&self, bytes: &[u8]) {
        let mut replies = self.0.lock().unwrap();
        if bytes.len() <= REPLY_LIMIT - replies.bytes.len() {
            replies.bytes.extend_from_slice(bytes);
        } else {
            replies.dropped = replies.dropped.saturating_add(1);
        }
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        // A headless grid owns no system clipboard or palette.
        if let Event::PtyWrite(text) = event {
            self.push(text.as_bytes());
        }
    }
}

pub struct Terminal {
    size: Size,
    term: Term<Listener>,
    parser: Processor<Immediate>,
    partial: [u8; 4],
    partial_len: usize,
    listener: Listener,
    graphics: Graphics,
    kitty: kitty::Kitty,
    history_limit: usize,
    history: history::History,
    viewport: viewport::Viewport,
}

impl Terminal {
    pub fn new(size: Size) -> Self {
        Self::with_history_limit(size, 0)
    }

    /// Create a pane terminal with bounded native Alacritty scrollback. A
    /// primary scroll region contributes history only when it includes row 0;
    /// alternate-screen output never contributes to primary history.
    pub fn with_scrollback(size: Size) -> Self {
        Self::with_history_limit(size, SCROLLBACK_LIMIT)
    }

    pub(crate) fn with_history_limit(size: Size, history_limit: usize) -> Self {
        let listener = Listener::default();
        let config = Config {
            scrolling_history: history_limit,
            osc52: Osc52::Disabled,
            ..Config::default()
        };
        Self {
            size,
            term: Term::new(config, &size, listener.clone()),
            parser: Processor::new(),
            partial: [0; 4],
            partial_len: 0,
            listener,
            graphics: Graphics::default(),
            kitty: kitty::Kitty::new(size),
            history_limit,
            history: history::History::default(),
            viewport: viewport::Viewport::default(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let tail = if self.history_limit != 0 {
            self.viewport.mark(self.term.grid_mut());
            self.history.mark(self.term.grid_mut())
        } else {
            None
        };
        // Between calls the primary is always accessible to snapshot(), even
        // when scrollback is disabled and the alternate screen is live.
        self.viewport.resume(&mut self.term);
        self.advance(bytes);
        self.viewport.expose_primary(&mut self.term);
        if self.history_limit != 0 {
            self.history.advance(self.term.grid_mut(), tail);
            self.viewport.restore(self.term.grid_mut());
        }
    }

    fn advance(&mut self, mut bytes: &[u8]) {
        // Keep extension framing ordered with native actions (including DA
        // replies and screen switches), even when one read has many APCs.
        while !bytes.is_empty() {
            let (n, action) = self.graphics.scan(bytes);
            self.advance_native(&bytes[..n]);
            bytes = &bytes[n..];
            if let Some(action) = action {
                let mut handler = self
                    .kitty
                    .handler(&mut self.term, &self.listener, self.size);
                if let Some(frame) = handler.action(action) {
                    self.graphics.record(frame);
                }
            }
        }
    }

    fn advance_native(&mut self, mut bytes: &[u8]) {
        let mut handler = self
            .kitty
            .handler(&mut self.term, &self.listener, self.size);
        // vte 0.15 dispatches a completed split scalar differently from one
        // supplied whole (notably C1 controls and malformed lookahead). Give
        // it complete scalars where possible, without decoding or filtering
        // the stream. Inspect only the seam, never rescan the printable run.
        if self.partial_len != 0 {
            let n = bytes
                .iter()
                .take(4 - self.partial_len)
                .take_while(|&&b| b & 0xc0 == 0x80)
                .count();
            self.partial[self.partial_len..self.partial_len + n].copy_from_slice(&bytes[..n]);
            self.partial_len += n;
            bytes = &bytes[n..];
            let head = &self.partial[..self.partial_len];
            if bytes.is_empty() && incomplete_scalar(head) {
                return;
            }
            self.parser.advance(&mut handler, head);
            self.partial_len = 0;
        }
        let suffix = &bytes[bytes.len().saturating_sub(3)..];
        if let Some(i) = suffix.iter().rposition(|&b| b & 0xc0 != 0x80) {
            let tail = &suffix[i..];
            if tail[0] >= 0xc2 && incomplete_scalar(tail) {
                self.partial[..tail.len()].copy_from_slice(tail);
                self.partial_len = tail.len();
                bytes = &bytes[..bytes.len() - tail.len()];
            }
        }
        self.parser.advance(&mut handler, bytes);
    }

    /// Alacritty reflows soft wraps on the primary grid (even when inactive),
    /// resizing the alternate grid without reflow. Primary narrowing first
    /// consumes unused trailing rows below the cursor; real overflow is
    /// retained up to the configured history limit. Growing taller can bring
    /// history back into view. For simultaneous widening and height reduction,
    /// widen first if the intermediate viewport fits the allocation limit.
    pub fn resize(&mut self, size: Size) {
        if size == self.size {
            return;
        }
        let primary = reflow::PlacementMarks::place(self.term.grid_mut(), &self.kitty.screens[0]);
        let alternate = self
            .viewport
            .alternate_grid_mut()
            .map(|grid| reflow::PlacementMarks::place(grid, &self.kitty.screens[1]));
        self.viewport.resume(&mut self.term);
        reflow::resize(&mut self.term, self.size, size, self.history_limit);
        self.viewport.expose_primary(&mut self.term);
        primary.restore(self.term.grid_mut(), &mut self.kitty.screens[0]);
        if let Some((marks, grid)) = alternate.zip(self.viewport.alternate_grid_mut()) {
            marks.restore(grid, &mut self.kitty.screens[1]);
        }
        self.kitty.resized(size);
        if self.history_limit != 0 {
            // Reflow can rewrite even the oldest retained physical row.
            self.history.replace(self.term.grid().history_size());
        }
        self.size = size;
    }

    pub fn size(&self) -> Size {
        self.size
    }

    fn live_grid(&self) -> &Grid<Cell> {
        self.viewport
            .live_alternate()
            .map_or_else(|| self.term.grid(), |(grid, _)| grid)
    }

    fn view_grid(&self) -> &Grid<Cell> {
        if self.scroll_offset() == 0 {
            self.live_grid()
        } else {
            self.term.grid()
        }
    }

    /// Zero-based column and row. At the right margin, a wrap-pending cursor
    /// still points at the last column until the next character arrives.
    pub fn cursor(&self) -> (u16, u16) {
        let point = self.live_grid().cursor.point;
        (point.column.0 as u16, point.line.0 as u16)
    }

    pub fn cell(&self, col: u16, row: u16) -> Option<&Cell> {
        (col < self.size.cols() && row < self.size.rows())
            .then(|| &self.live_grid()[Line(row.into())][Column(col.into())])
    }

    /// Text of one physical row; never joins soft wraps. Preserves combining
    /// marks and skips both kinds of wide glyph padding. Only U+0020 is trimmed.
    pub fn row_text(&self, row: u16) -> Option<String> {
        (row < self.size.rows()).then(|| Self::line_text(self.live_grid(), Line(row.into())))
    }

    /// Retained primary rows, available even while the application uses alternate.
    pub fn history_len(&self) -> usize {
        self.term.grid().history_size()
    }

    /// Absolute index of the oldest retained primary row. Within one pane,
    /// retained row IDs are contiguous; an ID is never reused for new content.
    pub fn history_start(&self) -> u64 {
        self.history.end - self.history_len() as u64
    }

    fn history_line(&self, index: usize) -> Option<Line> {
        let len = self.history_len();
        (index < len).then(|| Line(index as i32 - len as i32))
    }

    /// History is indexed oldest first and excludes the live screen.
    pub fn history_row_text(&self, index: usize) -> Option<String> {
        self.history_line(index)
            .map(|line| Self::line_text(self.term.grid(), line))
    }

    pub fn history_cell(&self, col: u16, index: usize) -> Option<&Cell> {
        let line = self.history_line(index)?;
        (col < self.size.cols()).then(|| &self.term.grid()[line][Column(col.into())])
    }

    /// Move only the display viewport, not the cursor or live grid.
    pub fn scroll_up(&mut self, lines: usize) {
        let delta = lines.min(self.history_len() - self.scroll_offset());
        self.term
            .grid_mut()
            .scroll_display(Scroll::Delta(delta as i32));
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let delta = lines.min(self.scroll_offset());
        self.term
            .grid_mut()
            .scroll_display(Scroll::Delta(-(delta as i32)));
    }

    /// Number of rows above live output; zero follows the application.
    pub fn scroll_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    fn view_line(&self, row: u16) -> Option<Line> {
        (row < self.size.rows()).then(|| Line(i32::from(row) - self.scroll_offset() as i32))
    }

    pub fn view_row_text(&self, row: u16) -> Option<String> {
        self.view_line(row)
            .map(|line| Self::line_text(self.view_grid(), line))
    }

    pub fn view_cell(&self, col: u16, row: u16) -> Option<&Cell> {
        let line = self.view_line(row)?;
        (col < self.size.cols()).then(|| &self.view_grid()[line][Column(col.into())])
    }

    fn line_text(grid: &Grid<Cell>, line: Line) -> String {
        let row = &grid[line];
        let padding = Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER;
        let end = row.into_iter().rposition(|cell| {
            !cell.flags.intersects(padding)
                && (cell.c != ' ' || cell.zerowidth().is_some_and(|marks| !marks.is_empty()))
        });
        let len = end.map_or(0, |i| i + 1);
        let mut text = String::with_capacity(len);
        for cell in row.into_iter().take(len) {
            if !cell.flags.intersects(padding) {
                text.push(cell.c);
                if let Some(marks) = cell.zerowidth() {
                    text.extend(marks);
                }
            }
        }
        text
    }

    pub fn modes(&self) -> TermMode {
        self.viewport
            .live_alternate()
            .map_or_else(|| *self.term.mode(), |(_, modes)| modes)
    }

    pub(crate) fn keyboard_flags(&self) -> u8 {
        self.kitty.flags(self.modes())
    }

    pub(crate) fn placements(&self) -> Vec<Placement> {
        self.kitty.placements(
            self.size,
            self.history_len(),
            self.modes().contains(TermMode::ALT_SCREEN),
        )
    }

    pub(crate) fn graphic_image(&self, id: u64) -> Option<&Arc<GraphicImage>> {
        self.kitty
            .screens
            .iter()
            .find_map(|screen| screen.image(id))
    }

    /// Drain complete 7-bit Kitty APC frames, oldest first. Framing bytes are
    /// included. Drop *new* whole frames above 64 KiB/frame, 1 MiB of queued
    /// wire data, or 256 queued frames. Independent of decoded image state.
    pub fn take_graphics(&mut self) -> Vec<Vec<u8>> {
        self.graphics.take()
    }

    /// Drain the saturating count of complete frames lost to limits. Aborted
    /// and unterminated frames are not records and do not count as losses.
    pub fn take_graphics_dropped(&mut self) -> u64 {
        mem::take(&mut self.graphics.dropped)
    }

    pub(crate) fn queue_reply(&self, bytes: &[u8]) {
        self.listener.push(bytes);
    }

    /// Evidence of actual row output, not an OSC title, probe, or idle timer.
    pub(crate) fn take_printed(&mut self) -> bool {
        mem::take(&mut self.kitty.printed)
    }

    /// Drain concatenated terminal-generated PTY replies, in order. The queue
    /// admits only whole replies that fit within its 64 KiB byte limit.
    pub fn take_replies(&mut self) -> Vec<u8> {
        mem::take(&mut self.listener.0.lock().unwrap().bytes)
    }

    /// Drain the saturating count of replies rejected for lack of space.
    pub fn take_replies_dropped(&mut self) -> u64 {
        mem::take(&mut self.listener.0.lock().unwrap().dropped)
    }
}

fn incomplete_scalar(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_err_and(|err| err.error_len().is_none())
}
