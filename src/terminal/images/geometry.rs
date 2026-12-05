use super::{Control, INVALID, LIMIT, Result};
use crate::protocol::{
    GRAPHIC_CELL_HEIGHT as CH, GRAPHIC_CELL_WIDTH as CW, GraphicImage, Placement,
};

impl Control {
    pub(super) fn placement(&self, image: &GraphicImage, col: u16, row: i32) -> Result<Placement> {
        if self.x >= image.width || self.y >= image.height || self.dx >= CW || self.dy >= CH {
            return Err(INVALID);
        }
        let crop = |bound: u32, start: u32, extent: u32| {
            let remaining = bound - start;
            if extent == 0 {
                remaining
            } else {
                remaining.min(extent)
            }
        };
        let sw = crop(image.width, self.x, self.w);
        let sh = crop(image.height, self.y, self.h);
        let (mut cols, mut rows) = (self.cols, self.rows);
        if cols > u32::from(u16::MAX) || rows > u32::from(u16::MAX) {
            return Err(LIMIT);
        }
        let scale = |extent: u32, numer: u32, denom: u32| -> Result<u32> {
            let px = (u64::from(extent) * u64::from(numer) / u64::from(denom)).max(1);
            u32::try_from(px).map_err(|_| LIMIT)
        };
        let (mut left, mut top) = (self.dx, self.dy);
        let (w, h) = match (cols != 0, rows != 0) {
            (false, false) => (sw, sh),
            (true, false) => {
                let w = cols * CW - left;
                (w, scale(w, sh, sw)?)
            }
            (false, true) => {
                let h = rows * CH - top;
                (scale(h, sw, sh)?, h)
            }
            (true, true) => {
                let (aw, ah) = (cols * CW - left, rows * CH - top);
                let (w, h) = if u64::from(aw) * u64::from(sh) <= u64::from(ah) * u64::from(sw) {
                    (aw, scale(aw, sh, sw)?)
                } else {
                    (scale(ah, sw, sh)?, ah)
                };
                left += (aw - w) / 2;
                top += (ah - h) / 2;
                (w, h)
            }
        };
        if cols == 0 {
            cols = w.checked_add(left).ok_or(LIMIT)?.div_ceil(CW);
        }
        if rows == 0 {
            rows = h.checked_add(top).ok_or(LIMIT)?.div_ceil(CH);
        }
        Ok(Placement {
            image: image.id,
            col,
            row,
            cols: cols.try_into().map_err(|_| LIMIT)?,
            rows: rows.try_into().map_err(|_| LIMIT)?,
            source: [self.x, self.y, sw, sh],
            destination: [left, top, w, h],
            z: self.z,
        })
    }
}
