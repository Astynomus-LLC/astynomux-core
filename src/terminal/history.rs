//! Give retained physical rows stable IDs without maintaining a second ring.
//! A batch of VT input can append/evict, clear, or leave history unchanged;
//! length alone cannot distinguish those cases once the ring is full.

use std::sync::Arc;

use alacritty_terminal::Grid;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::CellExtra;

use super::{Cell, Flags};

#[derive(Default)]
pub(super) struct History {
    pub(super) end: u64,
    tag: Option<Arc<CellExtra>>,
}

pub(super) struct Tail {
    extra: Option<Arc<CellExtra>>,
    leading_spacer: bool,
}

impl History {
    pub(super) fn mark(&mut self, grid: &mut Grid<Cell>) -> Option<Tail> {
        if grid.history_size() == 0 {
            return None;
        }
        let tag = self.tag.get_or_insert_with(Arc::default);
        let last_col = grid.last_column();
        let row = &mut grid[Line(-1)];
        Some(Tail {
            extra: row[Column(0)].extra.replace(Arc::clone(tag)),
            // Overwriting a wide glyph at the top of the live screen can
            // clear a leading spacer on the preceding (history) row.
            leading_spacer: row[last_col]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER),
        })
    }

    pub(super) fn advance(&mut self, grid: &mut Grid<Cell>, tail: Option<Tail>) {
        let len = grid.history_size();
        if let Some(tail) = tail {
            let tag = self.tag.as_ref().unwrap();
            if Arc::strong_count(tag) > 1 {
                let last_col = grid.last_column();
                // Normally the first comparison succeeds. Scan only the new
                // suffix, and only as far as the retained part of the ring.
                for appended in 0..len {
                    let line = Line(-1 - appended as i32);
                    if grid[line][Column(0)]
                        .extra
                        .as_ref()
                        .is_some_and(|v| Arc::ptr_eq(v, tag))
                    {
                        let row = &mut grid[line];
                        row[Column(0)].extra = tail.extra;
                        let spacer = row[last_col]
                            .flags
                            .contains(Flags::LEADING_WIDE_CHAR_SPACER);
                        self.end += if spacer == tail.leading_spacer {
                            appended
                        } else {
                            len
                        } as u64;
                        return;
                    }
                }
                // ED 3 may leave inaccessible storage allocated. Never reuse
                // the identity of a tag still present in that storage.
                self.tag = None;
            }
        }
        self.replace(len);
    }

    pub(super) fn replace(&mut self, len: usize) {
        self.end += len as u64;
    }
}

#[cfg(test)]
mod tests;
