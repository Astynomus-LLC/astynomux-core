//! Adapt Alacritty's bottom-anchored reflow to an initially top-aligned
//! viewport. Alacritty still moves the actual cells, wrap flags and cursor.
//! Real overflow stays in the primary grid up to its configured history limit.

use std::collections::HashMap;
use std::mem;
use std::sync::Arc;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::CellExtra;
use alacritty_terminal::{Grid, Term};

use super::geometry::clip_rows;
use super::images::Images;
use super::viewport::Alternate;
use super::{Cell, Flags, Listener, Size, TermMode};

pub(super) fn resize(term: &mut Term<Listener>, old: Size, new: Size, history_limit: usize) {
    if new.cols() >= old.cols() {
        if new.cols() == old.cols() {
            term.resize(new);
        } else if new.rows() < old.rows()
            && let Ok(wide_first) = Size::new(new.cols(), old.rows())
        {
            // Join continuations before a height reduction when possible.
            widen(term, wide_first, history_limit);
            term.resize(new);
        } else {
            if new.rows() != old.rows() {
                let taller_first =
                    Size::new(old.cols(), new.rows()).expect("no wider than final viewport");
                term.resize(taller_first);
            }
            widen(term, new, history_limit);
        }
        return;
    }

    // Prefer to give the reflow its final height. Extreme landscape-to-
    // portrait changes must not allocate old.cols * new.rows, which may far
    // exceed the cell limit despite each endpoint being within it.
    let mut rows = old.rows();
    if rows != new.rows()
        && let Ok(height_first) = Size::new(old.cols(), new.rows())
    {
        term.resize(height_first);
        rows = new.rows();
    }
    let narrow = Size::new(new.cols(), rows).expect("narrowing a valid viewport");
    let extra_height = new.screen_lines() - narrow.screen_lines();

    let (spare, top, cursor) = with_primary(term, |grid| {
        let spare = trailing_spare(grid);
        let cursor = (spare != 0 || extra_height != 0 || wide_before_cursor(grid))
            .then(|| CursorAnchor::mark(grid));
        // If history exists, it too may grow on reflow. Only pull rows that
        // came from the old *live* grid into the spare space, not older output.
        let top = (spare != 0 && grid.history_size() != 0)
            .then(|| Mark::place(&mut grid[Line(0)][Column(0)]));
        grid.update_history(history_limit + spare + extra_height);
        (spare, top, cursor)
    });
    term.resize(narrow);
    with_primary(term, |grid| {
        let overflow = top.map_or(grid.history_size(), |top| {
            top.remove(grid)
                .map_or(spare, |p| (-p.line.0).max(0) as usize)
        });
        let pull = spare.min(overflow);
        if pull != 0 {
            // Drop `pull` trailing blanks, then let native height growth pull
            // the same number of real rows from the ring. No dummy row can
            // split a logical line at the history/live boundary.
            let rows = grid.screen_lines();
            let cols = grid.columns();
            let saved = grid.saved_cursor.point.line;
            grid.resize(false, rows - pull, cols);
            grid.resize(false, rows, cols);
            grid.saved_cursor.point.line = saved;
        }
    });
    if extra_height != 0 {
        term.resize(new);
    }
    with_primary(term, |grid| {
        grid.update_history(history_limit);
        if let Some(anchor) = cursor {
            anchor.restore(grid);
        }
    });
}

// With history, a width increase can pull unrelated history down when native
// reflow joins two visible rows. Keep the old top in view instead of anchoring
// the content to the bottom. A logical line spanning history and live still
// rejoins because the native grid reflows both in one pass.
fn widen(term: &mut Term<Listener>, size: Size, history_limit: usize) {
    if history_limit == 0 {
        term.resize(size);
        return;
    }
    let marks = with_primary(term, |grid| {
        (grid.history_size() != 0).then(|| {
            let cursor = CursorAnchor::mark(grid);
            (Mark::place(&mut grid[Line(0)][Column(0)]), cursor)
        })
    });
    term.resize(size);
    if let Some((top, cursor)) = marks {
        with_primary(term, |grid| {
            if let Some(point) = top.remove(grid)
                && point.line > 0
            {
                let region = Line(0)..Line(grid.screen_lines() as i32);
                let template = mem::take(&mut grid.cursor.template);
                grid.scroll_up(&region, point.line.0 as usize);
                grid.cursor.template = template;
            }
            cursor.restore(grid);
        });
    }
}

// Native narrowing moves wide glyphs off a split boundary but counts the
// cursor in old columns, without the newly inserted leading spacer. Only a
// wide glyph in the cursor's logical prefix can change that mapping.
fn wide_before_cursor(grid: &Grid<Cell>) -> bool {
    let mut line = grid.cursor.point.line;
    let mut len = grid.cursor.point.column.0 + 1;
    loop {
        if grid[line]
            .into_iter()
            .take(len)
            .any(|c| c.flags.contains(Flags::WIDE_CHAR))
        {
            return true;
        }
        if line == grid.topmost_line()
            || !grid[line - 1i32][grid.last_column()]
                .flags
                .contains(Flags::WRAPLINE)
        {
            return false;
        }
        line -= 1;
        len = grid.columns();
    }
}

/// An identity attached only during a native resize. INVERSE makes even an
/// empty insertion point significant to Alacritty's whitespace trimming.
struct Mark {
    tag: Arc<CellExtra>,
    extra: Option<Arc<CellExtra>>,
    inverse: bool,
}

impl Mark {
    fn place(cell: &mut Cell) -> Self {
        let tag = Arc::new(CellExtra::default());
        let extra = cell.extra.replace(Arc::clone(&tag));
        let inverse = cell.flags.contains(Flags::INVERSE);
        cell.flags.insert(Flags::INVERSE);
        Self {
            tag,
            extra,
            inverse,
        }
    }

    fn remove(self, grid: &mut Grid<Cell>) -> Option<Point> {
        if Arc::strong_count(&self.tag) == 1 {
            return None;
        }
        let live = 0..grid.screen_lines() as i32;
        let history = grid.topmost_line().0..0;
        for y in live.chain(history.rev()) {
            let row = &mut grid[Line(y)];
            if let Some(x) = (&*row).into_iter().position(|cell| {
                cell.extra
                    .as_ref()
                    .is_some_and(|v| Arc::ptr_eq(v, &self.tag))
            }) {
                row[Column(x)].extra = self.extra;
                row[Column(x)].flags.set(Flags::INVERSE, self.inverse);
                return Some(Point::new(Line(y), Column(x)));
            }
        }
        None
    }
}

// Pin sparse placement anchors only across resize. Reuse the same temporary
// cell identity as cursor reflow, including for blank cells. Multiple images
// can share an anchor; find all their new coordinates in one native-grid
// pass, not one history traversal per image.
pub(super) struct PlacementMarks {
    marks: HashMap<*const CellExtra, ((i32, u16), Mark)>,
    positions: HashMap<(i32, u16), Option<Point>>,
    last: i32,
}

impl PlacementMarks {
    pub(super) fn place(grid: &mut Grid<Cell>, images: &Images) -> Self {
        let last = grid.bottommost_line().0;
        let mut positions = HashMap::new();
        let mut marks = HashMap::new();
        for p in images.placements() {
            // If the head is evicted by a height reduction, surviving lower
            // rows can still anchor the clipped image.
            for row in [p.row, (p.row + i32::from(p.rows) - 1).min(last)] {
                if positions.insert((row, p.col), None).is_none() {
                    let mark = Mark::place(&mut grid[Line(row)][Column(p.col.into())]);
                    marks.insert(Arc::as_ptr(&mark.tag), ((row, p.col), mark));
                }
            }
        }
        Self {
            marks,
            positions,
            last,
        }
    }

    pub(super) fn restore(mut self, grid: &mut Grid<Cell>, images: &mut Images) {
        if self.marks.is_empty() {
            return;
        }
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0 + 1;
        for y in (0..bottom).chain((top..0).rev()) {
            let row = &mut grid[Line(y)];
            for x in 0..row.len() {
                let col = Column(x);
                let Some(extra) = &row[col].extra else {
                    continue;
                };
                if let Some((old, mark)) = self.marks.remove(&Arc::as_ptr(extra)) {
                    row[col].extra = mark.extra;
                    row[col].flags.set(Flags::INVERSE, mark.inverse);
                    self.positions.insert(old, Some(Point::new(Line(y), col)));
                }
            }
            if self.marks.is_empty() {
                break;
            }
        }
        images.adjust(|p| {
            let tail = (p.row + i32::from(p.rows) - 1).min(self.last);
            if let Some(point) = self.positions[&(p.row, p.col)] {
                p.row = point.line.0;
                p.col = point.column.0 as u16;
            } else if let Some(point) = self.positions[&(tail, p.col)] {
                p.row = point.line.0 - (tail - p.row);
                p.col = point.column.0 as u16;
            } else {
                return false;
            }
            clip_rows(p, top, i32::MAX)
        });
    }
}

// During a very large aspect-ratio change the cursor's row may temporarily
// lie *above* the old-height viewport. Alacritty clamps it there before the
// height grows. Track its cell by identity across those two native resizes.
// Prefer an existing cell at the insertion point; at end of text, anchor the
// cell before it to avoid creating an extra row for a wrap-pending cursor.
struct CursorAnchor {
    mark: Mark,
    after: bool,
}

impl CursorAnchor {
    fn mark(grid: &mut Grid<Cell>) -> Self {
        let mut point = grid.cursor.point;
        let pending = grid.cursor.input_needs_wrap;
        let after = pending || (point.column.0 > 0 && grid[point.line][point.column].c == ' ');
        if after && !pending {
            point.column -= 1;
        }
        let cell = &mut grid[point.line][point.column];
        Self {
            mark: Mark::place(cell),
            after,
        }
    }

    fn restore(self, grid: &mut Grid<Cell>) {
        let columns = grid.columns();
        let rows = grid.screen_lines() as i32;
        if let Some(point) = self.mark.remove(grid)
            && point.line >= 0
        {
            let wrapped = grid[point].flags.contains(Flags::WRAPLINE);
            let col = point.column.0 + usize::from(self.after);
            let next_line = col == columns && wrapped && point.line.0 + 1 < rows;
            grid.cursor.input_needs_wrap = col == columns && !next_line;
            grid.cursor.point = if next_line {
                Point::new(point.line + 1i32, Column(0))
            } else {
                Point::new(point.line, Column(col.min(columns - 1)))
            };
            return;
        }
        // The cursor's text fell above even the final viewport.
        grid.cursor.point.line = Line(0);
    }
}

// Term does not expose the inactive grid. When primary is inactive, park
// the actual alternate, including its saved cursor, during this adjustment:
// entering alternate normally clears it. Both real screens are back in
// place before Term::resize or any VT action. No screen is copied.
fn with_primary<R>(term: &mut Term<Listener>, f: impl FnOnce(&mut Grid<Cell>) -> R) -> R {
    if !term.mode().contains(TermMode::ALT_SCREEN) {
        return f(term.grid_mut());
    }
    let mut alternate = Alternate::default();
    alternate.park(term);
    let result = f(term.grid_mut());
    alternate.resume(term);
    result
}

fn trailing_spare(grid: &Grid<Cell>) -> usize {
    let rows = grid.screen_lines() as i32;
    let blank = Cell::default();
    (grid.cursor.point.line.0 + 1..rows)
        .rev()
        .take_while(|&r| grid[Line(r)].into_iter().all(|cell| *cell == blank))
        .count()
}
