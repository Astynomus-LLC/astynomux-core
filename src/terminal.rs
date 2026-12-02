//! Visible, zero-history terminal state. All bytes, including APCs, go to one
//! persistent Alacritty processor. The graphics tap only observes wire frames.

mod graphics;
mod reflow;

use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::{Config, Osc52};
use alacritty_terminal::vte::ansi::{Processor, Timeout};

pub use alacritty_terminal::term::TermMode;
pub use alacritty_terminal::term::cell::{Cell, Flags};
pub use alacritty_terminal::vte::ansi::{Color, NamedColor};

use crate::Size;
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

#[derive(Default)]
struct Replies {
    bytes: Vec<u8>,
    dropped: u64,
}

#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Replies>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        // A headless grid owns no system clipboard, pixel metrics or palette.
        if let Event::PtyWrite(text) = event {
            let mut replies = self.0.lock().unwrap();
            if text.len() <= REPLY_LIMIT - replies.bytes.len() {
                replies.bytes.extend_from_slice(text.as_bytes());
            } else {
                replies.dropped = replies.dropped.saturating_add(1);
            }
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
}

impl Terminal {
    pub fn new(size: Size) -> Self {
        let listener = Listener::default();
        let config = Config {
            scrolling_history: 0,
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
        }
    }

    pub fn feed(&mut self, mut bytes: &[u8]) {
        self.graphics.feed(bytes);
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
            self.parser.advance(&mut self.term, head);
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
        self.parser.advance(&mut self.term, bytes);
    }

    /// Alacritty reflows soft wraps on the primary grid (even when inactive),
    /// resizing the alternate grid without reflow. Primary narrowing first
    /// consumes unused trailing rows below the cursor; real overflow is
    /// discarded. For simultaneous widening and height reduction, widen
    /// first if the intermediate viewport fits the allocation limit;
    /// otherwise Alacritty crops the height first.
    pub fn resize(&mut self, size: Size) {
        reflow::resize(&mut self.term, self.size, size);
        self.size = size;
    }

    pub fn size(&self) -> Size {
        self.size
    }

    /// Zero-based column and row. At the right margin, a wrap-pending cursor
    /// still points at the last column until the next character arrives.
    pub fn cursor(&self) -> (u16, u16) {
        let point = self.term.grid().cursor.point;
        (point.column.0 as u16, point.line.0 as u16)
    }

    pub fn cell(&self, col: u16, row: u16) -> Option<&Cell> {
        (col < self.size.cols() && row < self.size.rows())
            .then(|| &self.term.grid()[Line(row.into())][Column(col.into())])
    }

    /// Text of one physical row; never joins soft wraps. Preserves combining
    /// marks and skips both kinds of wide glyph padding. Only U+0020 is trimmed.
    pub fn row_text(&self, row: u16) -> Option<String> {
        if row >= self.size.rows() {
            return None;
        }
        let row = &self.term.grid()[Line(row.into())];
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
        Some(text)
    }

    pub fn modes(&self) -> TermMode {
        *self.term.mode()
    }

    /// Drain complete 7-bit Kitty APC frames, oldest first. Framing bytes are
    /// included. Drop *new* whole frames above 64 KiB/frame, 1 MiB of queued
    /// wire data, or 256 queued frames. No payload decoding or rendering.
    pub fn take_graphics(&mut self) -> Vec<Vec<u8>> {
        self.graphics.take()
    }

    /// Drain the saturating count of complete frames lost to limits. Aborted
    /// and unterminated frames are not records and do not count as losses.
    pub fn take_graphics_dropped(&mut self) -> u64 {
        mem::take(&mut self.graphics.dropped)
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
