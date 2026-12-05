//! Intersect a placement in cell coordinates without stretching its surviving pixels.

use crate::protocol::{GRAPHIC_CELL_HEIGHT, GRAPHIC_CELL_WIDTH, Placement};

fn crop(source: &mut [u32; 4], dest: &mut [u32; 4], axis: usize, start: u32, end: u32) -> bool {
    let d = dest[axis];
    let len = dest[axis + 2];
    let left = d.max(start);
    let right = (d + len).min(end);
    if left >= right {
        return false;
    }
    if left != d || right != d + len {
        // Round the sampled interval outwards: one source pixel stretched over
        // several cells must remain visible on either side of a clip boundary.
        let n = u64::from(source[axis + 2]);
        let first = u64::from(left - d) * n / u64::from(len);
        let last = (u64::from(right - d) * n).div_ceil(u64::from(len));
        source[axis] += first as u32;
        source[axis + 2] = (last - first) as u32;
    }
    dest[axis] = left - start;
    dest[axis + 2] = right - left;
    true
}

pub(super) fn clip_rows(p: &mut Placement, top: i32, bottom: i32) -> bool {
    let start = p.row.max(top);
    let end = (p.row + i32::from(p.rows)).min(bottom);
    if end <= start {
        return false;
    }
    if start == p.row && end == p.row + i32::from(p.rows) {
        return true;
    }
    let visible = crop(
        &mut p.source,
        &mut p.destination,
        1,
        (start - p.row) as u32 * GRAPHIC_CELL_HEIGHT,
        (end - p.row) as u32 * GRAPHIC_CELL_HEIGHT,
    );
    p.row = start;
    p.rows = (end - start) as u16;
    visible
}

pub(super) fn clip_width(p: &mut Placement, cols: u16) -> bool {
    let visible = p.cols.min(cols.saturating_sub(p.col));
    if visible == 0 {
        return false;
    }
    if visible == p.cols {
        return true;
    }
    p.cols = visible;
    crop(
        &mut p.source,
        &mut p.destination,
        0,
        0,
        u32::from(visible) * GRAPHIC_CELL_WIDTH,
    )
}
