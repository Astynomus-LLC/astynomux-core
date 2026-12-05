use std::mem;
use std::sync::Arc;

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, CellExtra};
use alacritty_terminal::{Grid, Term};

use super::{Listener, TermMode};

// Alacritty only exposes its active grid. Between parser calls a pane needs
// both the live alternate and the primary ring a reader might be viewing.
// Move the alternate into this slot while lending out cells; put it back
// before any parser action. Never clone a screen or reset the real alternate.
pub(super) struct Alternate {
    grid: Grid<Cell>,
    modes: Option<TermMode>,
}

impl Default for Alternate {
    fn default() -> Self {
        Self {
            grid: Grid::new(1, 2, 0),
            modes: None,
        }
    }
}

impl Alternate {
    pub(super) fn park(&mut self, term: &mut Term<Listener>) {
        self.modes = Some(*term.mode());
        mem::swap(&mut self.grid, term.grid_mut());
        term.swap_alt();
    }

    pub(super) fn resume(&mut self, term: &mut Term<Listener>) {
        if self.modes.take().is_some() {
            term.swap_alt();
            mem::swap(&mut self.grid, term.grid_mut());
        }
    }
}

/// Grid::scroll_up in Alacritty 0.26 increments display_offset even for an
/// interior scrolling region that didn't add a history row. Mark the first
/// cell of the displayed history while feeding a batch. The normal path is a
/// single identity check at the native offset, including when the ring is full.
/// No line is copied. The original cell metadata is back before inspection.
#[derive(Default)]
pub(super) struct Viewport {
    tag: Option<Arc<CellExtra>>,
    displaced: Option<(usize, Option<Arc<CellExtra>>)>,
    alternate: Option<Box<Alternate>>,
}

impl Viewport {
    pub(super) fn live_alternate(&self) -> Option<(&Grid<Cell>, TermMode)> {
        let slot = self.alternate.as_ref()?;
        Some((&slot.grid, slot.modes?))
    }

    pub(super) fn alternate_grid_mut(&mut self) -> Option<&mut Grid<Cell>> {
        let slot = self.alternate.as_mut()?;
        slot.modes?;
        Some(&mut slot.grid)
    }

    pub(super) fn expose_primary(&mut self, term: &mut Term<Listener>) {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            self.alternate.get_or_insert_with(Box::default).park(term);
        }
    }

    pub(super) fn resume(&mut self, term: &mut Term<Listener>) {
        if let Some(slot) = &mut self.alternate {
            slot.resume(term);
        }
    }

    pub(super) fn mark(&mut self, grid: &mut Grid<Cell>) {
        if grid.display_offset() == 0 {
            return;
        }
        let offset = grid.display_offset();
        let top = Line(-(offset as i32));
        let tag = self.tag.get_or_insert_with(Arc::default);
        self.displaced = Some((offset, grid[top][Column(0)].extra.replace(Arc::clone(tag))));
    }

    pub(super) fn restore(&mut self, grid: &mut Grid<Cell>) {
        let Some((before, extra)) = self.displaced.take() else {
            return;
        };
        let tag = self.tag.as_ref().unwrap();
        let history = grid.history_size();
        let native = grid.display_offset();
        let matches = |&offset: &usize| {
            grid[Line(-(offset as i32))][Column(0)]
                .extra
                .as_ref()
                .is_some_and(|v| Arc::ptr_eq(v, tag))
        };
        let found = if native != 0 && native <= history && matches(&native) {
            Some(native)
        } else if Arc::strong_count(tag) > 1 {
            (before..=native.min(history)).find(matches)
        } else {
            None
        };
        let target = if let Some(offset) = found {
            grid[Line(-(offset as i32))][Column(0)].extra = extra;
            offset
        } else if native == 0 {
            0 // Explicit clear-history or terminal reset.
        } else {
            history // Anchor was evicted: stop at the oldest surviving row.
        };
        if target != native {
            grid.scroll_display(Scroll::Delta(target as i32 - native as i32));
        }
    }
}
