//! Adapt Alacritty's bottom-anchored reflow to an initially top-aligned
//! viewport. Alacritty still moves the actual cells, wrap flags and cursor.
//! No history is available to the parser, including between successive resizes.

use std::mem;
use std::sync::Arc;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::CellExtra;
use alacritty_terminal::{Grid, Term};

use super::{Cell, Flags, Listener, Size, TermMode};

pub(super) fn resize(term: &mut Term<Listener>, old: Size, new: Size) {
    if new.cols() >= old.cols() {
        // Join continuations before a height reduction where possible: rows
        // that merge into an earlier line need not be cropped independently.
        if new.cols() > old.cols()
            && new.rows() < old.rows()
            && let Ok(wide_first) = Size::new(new.cols(), old.rows())
        {
            term.resize(wide_first);
        }
        term.resize(new);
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

    let (spare, anchor) = with_primary(term, |grid| {
        let anchor =
            (extra_height != 0 || wide_before_cursor(grid)).then(|| CursorAnchor::mark(grid));
        let spare = pad(grid);
        grid.update_history(spare + extra_height);
        (spare, anchor)
    });
    term.resize(narrow);
    with_primary(term, |grid| {
        unpad(grid, spare, extra_height);
    });
    if extra_height != 0 {
        term.resize(new);
    }
    if let Some(anchor) = anchor {
        with_primary(term, |grid| {
            grid.update_history(0);
            anchor.restore(grid);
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
        if line == Line(0)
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

// During a very large aspect-ratio change the cursor's row may temporarily
// lie *above* the old-height viewport. Alacritty clamps it there before the
// height grows. Track its cell by identity across those two native resizes.
// Prefer an existing cell at the insertion point; at end of text, anchor the
// cell before it to avoid creating an extra row for a wrap-pending cursor.
struct CursorAnchor {
    tag: Arc<CellExtra>,
    extra: Option<Arc<CellExtra>>,
    inverse: bool,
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
        let tag = Arc::new(CellExtra::default());
        let extra = cell.extra.replace(Arc::clone(&tag));
        let inverse = cell.flags.contains(Flags::INVERSE);
        // A blank before the insertion point is significant cursor spacing.
        cell.flags.insert(Flags::INVERSE);
        Self {
            tag,
            extra,
            inverse,
            after,
        }
    }

    fn restore(self, grid: &mut Grid<Cell>) {
        let columns = grid.columns();
        let rows = grid.screen_lines() as i32;
        for y in 0..rows {
            let row = &mut grid[Line(y)];
            if let Some(x) = (&*row).into_iter().position(|cell| {
                cell.extra
                    .as_ref()
                    .is_some_and(|tag| Arc::ptr_eq(tag, &self.tag))
            }) {
                let cell = &mut row[Column(x)];
                cell.extra = self.extra;
                cell.flags.set(Flags::INVERSE, self.inverse);
                let wrapped = cell.flags.contains(Flags::WRAPLINE);
                let col = x + usize::from(self.after);
                let next_line = col == columns && wrapped && y + 1 < rows;
                grid.cursor.input_needs_wrap = col == columns && !next_line;
                grid.cursor.point = if next_line {
                    Point::new(Line(y + 1), Column(0))
                } else {
                    Point::new(Line(y), Column(col.min(columns - 1)))
                };
                return;
            }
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
    let alternate = mem::replace(term.grid_mut(), Grid::new(1, 2, 0));
    term.swap_alt();
    let result = f(term.grid_mut());
    term.swap_alt();
    *term.grid_mut() = alternate;
    result
}

fn pad(grid: &mut Grid<Cell>) -> usize {
    let rows = grid.screen_lines() as i32;
    let blank = Cell::default();
    let spare = (grid.cursor.point.line.0 + 1..rows)
        .rev()
        .take_while(|&r| grid[Line(r)].into_iter().all(|cell| *cell == blank))
        .count();
    if spare > 0 {
        // Rotate only unused trailing rows above the content. This also lets
        // Alacritty track a cursor *before* the wrap without clamping it at
        // the top before the new rows have been accounted for.
        let template = mem::take(&mut grid.cursor.template);
        grid.scroll_down(&(Line(0)..Line(rows)), spare);
        grid.cursor.template = template;
        grid.cursor.point.line += spare;
    }
    spare
}

fn unpad(grid: &mut Grid<Cell>, spare: usize, extra_height: usize) {
    let overflow = grid.history_size();
    // Retain only content about to be pulled into newly visible rows. In the
    // ordinary case the temporary overflow served solely as a row counter.
    grid.update_history(overflow.saturating_sub(spare).min(extra_height));
    let unused = spare.saturating_sub(overflow);
    if unused > 0 {
        let region = Line(0)..Line(grid.screen_lines() as i32);
        let template = mem::take(&mut grid.cursor.template);
        grid.scroll_up(&region, unused);
        grid.cursor.template = template;
        grid.cursor.point.line -= unused;
    }
}
