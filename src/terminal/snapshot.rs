//! A stopped terminal is a grid, not a VT replay log. Decode cells into the
//! native grids so subsequent viewport scrolling and resizes use normal reflow.

mod cells;
#[cfg(test)]
mod tests;

use alacritty_terminal::grid::{Cursor, Dimensions};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::vte::ansi::{Handler, NamedPrivateMode};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Cell, Grid, Listener, MAX_SCROLLBACK_LINES, Size, Term, TermMode, Terminal};
use cells::StoredRow;

/// Versioned by the enclosing daemon snapshot. History is primary-only,
/// oldest first; `alternate`, when present, is the live (non-reflowing) screen.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSnapshot {
    cols: u16,
    rows: u16,
    history_start: u64,
    history: Vec<StoredRow>,
    primary: Screen,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alternate: Option<Screen>,
    /// Enabled DEC private mode numbers from MODES, not dependency bitflags.
    modes: Vec<u16>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Screen {
    screen: Vec<StoredRow>,
    cursor: Position,
    saved_cursor: Position,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Position {
    col: u16,
    row: u16,
    wrap_pending: bool,
}

impl Position {
    fn capture(cursor: &Cursor<Cell>) -> Self {
        Self {
            col: cursor.point.column.0 as u16,
            row: cursor.point.line.0 as u16,
            wrap_pending: cursor.input_needs_wrap,
        }
    }

    fn validate(&self, size: Size) -> Result<()> {
        ensure!(
            self.col < size.cols() && self.row < size.rows(),
            "cursor outside screen"
        );
        Ok(())
    }

    fn install(self, cursor: &mut Cursor<Cell>) {
        cursor.point = Point::new(Line(self.row.into()), Column(self.col.into()));
        cursor.input_needs_wrap = self.wrap_pending;
    }
}

impl Screen {
    fn capture(grid: &Grid<Cell>) -> Self {
        Self {
            screen: (0..grid.screen_lines() as i32)
                .map(|y| StoredRow::capture(grid, Line(y)))
                .collect(),
            cursor: Position::capture(&grid.cursor),
            saved_cursor: Position::capture(&grid.saved_cursor),
        }
    }

    fn validate(&self, size: Size) -> Result<()> {
        ensure!(
            self.screen.len() == size.screen_lines(),
            "wrong screen row count"
        );
        self.cursor.validate(size)?;
        self.saved_cursor.validate(size)?;
        for row in &self.screen {
            row.validate(size.cols())?;
        }
        Ok(())
    }

    fn install(self, grid: &mut Grid<Cell>) {
        for (y, row) in self.screen.into_iter().enumerate() {
            row.install(grid, Line(y as i32));
        }
        self.cursor.install(&mut grid.cursor);
        self.saved_cursor.install(&mut grid.saved_cursor);
    }
}

// Only these typed mode transitions can be applied during restore. In
// particular, a snapshot cannot request a VT command, clipboard or PTY action.
const MODES: &[(NamedPrivateMode, TermMode)] = &[
    (NamedPrivateMode::CursorKeys, TermMode::APP_CURSOR),
    (NamedPrivateMode::LineWrap, TermMode::LINE_WRAP),
    (NamedPrivateMode::ShowCursor, TermMode::SHOW_CURSOR),
    (
        NamedPrivateMode::ReportMouseClicks,
        TermMode::MOUSE_REPORT_CLICK,
    ),
    (
        NamedPrivateMode::ReportCellMouseMotion,
        TermMode::MOUSE_DRAG,
    ),
    (
        NamedPrivateMode::ReportAllMouseMotion,
        TermMode::MOUSE_MOTION,
    ),
    (NamedPrivateMode::ReportFocusInOut, TermMode::FOCUS_IN_OUT),
    (NamedPrivateMode::Utf8Mouse, TermMode::UTF8_MOUSE),
    (NamedPrivateMode::SgrMouse, TermMode::SGR_MOUSE),
    (
        NamedPrivateMode::AlternateScroll,
        TermMode::ALTERNATE_SCROLL,
    ),
    (NamedPrivateMode::BracketedPaste, TermMode::BRACKETED_PASTE),
];

fn decode_modes(modes: &[u16]) -> Result<TermMode> {
    let mut enabled = TermMode::empty();
    ensure!(modes.len() <= MODES.len(), "too many terminal modes");
    for &id in modes {
        let &(_, bit) = MODES
            .iter()
            .find(|&&(mode, _)| mode as u16 == id)
            .context("unknown terminal mode")?;
        ensure!(!enabled.contains(bit), "duplicate terminal mode");
        enabled.insert(bit);
    }
    ensure!(
        (enabled & TermMode::MOUSE_MODE).bits().count_ones() <= 1,
        "conflicting mouse modes"
    );
    ensure!(
        !enabled.contains(TermMode::SGR_MOUSE | TermMode::UTF8_MOUSE),
        "conflicting mouse encodings"
    );
    Ok(enabled)
}

fn install_modes(term: &mut Term<Listener>, enabled: TermMode) {
    for &(mode, bit) in MODES {
        if enabled.contains(bit) {
            term.set_private_mode(mode.into());
        } else {
            term.unset_private_mode(mode.into());
        }
    }
}

impl Terminal {
    /// Capture both grids at one instant, independently of the display offset.
    pub fn snapshot(&self) -> TerminalSnapshot {
        let primary = self.term.grid();
        let modes = self.modes();
        TerminalSnapshot {
            cols: self.size.cols(),
            rows: self.size.rows(),
            history_start: self.history_start(),
            history: (primary.topmost_line().0..0)
                .map(|y| StoredRow::capture(primary, Line(y)))
                .collect(),
            primary: Screen::capture(primary),
            alternate: self
                .viewport
                .live_alternate()
                .map(|(grid, _)| Screen::capture(grid)),
            modes: MODES
                .iter()
                .filter_map(|&(mode, bit)| modes.contains(bit).then_some(mode as u16))
                .collect(),
        }
    }

    /// Restore at the saved layout size. The configured cap, not a saved cap,
    /// decides how many of the validated history rows survive. Parser state,
    /// child I/O queues, and the previous reader's scroll offset start fresh.
    pub fn restore(snapshot: TerminalSnapshot, size: Size, history_limit: usize) -> Result<Self> {
        let TerminalSnapshot {
            cols,
            rows,
            history_start,
            history,
            primary,
            alternate,
            modes,
        } = snapshot;
        ensure!(
            cols == size.cols() && rows == size.rows(),
            "terminal dimensions disagree with pane"
        );
        ensure!(
            history_limit <= MAX_SCROLLBACK_LINES,
            "scrollback limit too large"
        );
        ensure!(
            history.len() <= MAX_SCROLLBACK_LINES,
            "too many saved history rows"
        );
        let end = history_start
            .checked_add(history.len() as u64)
            .context("history IDs overflow")?;
        // Reserve the upper half of the ID space for future appends and reflow.
        // A forged near-u64::MAX start must not cause a panic on the next feed.
        ensure!(
            end <= i64::MAX as u64,
            "history ID outside restorable range"
        );
        let enabled = decode_modes(&modes)?;
        primary.validate(size).context("primary screen")?;
        if let Some(alt) = &alternate {
            alt.validate(size).context("alternate screen")?;
        }
        for row in &history {
            row.validate(cols).context("primary history")?;
        }

        let mut terminal = Self::with_history_limit(size, history_limit);
        // Entering alternate overwrites the primary's saved cursor. Build the
        // alternate first, park it, then install the actual primary cursor pair.
        if let Some(alt) = alternate {
            terminal.term.swap_alt();
            alt.install(terminal.term.grid_mut());
        }
        install_modes(&mut terminal.term, enabled);
        terminal.viewport.expose_primary(&mut terminal.term);
        let grid = terminal.term.grid_mut();
        let keep = history.len().min(history_limit);
        if keep != 0 {
            // Initialize the retained window without preallocating the full cap.
            grid.update_history(keep);
            grid.initialize_all();
            grid.update_history(history_limit);
            let drop_count = history.len() - keep;
            for (y, row) in (-(keep as i32)..0).zip(history.into_iter().skip(drop_count)) {
                row.install(grid, Line(y));
            }
        }
        terminal.history.end = end;
        primary.install(grid);
        Ok(terminal)
    }
}
