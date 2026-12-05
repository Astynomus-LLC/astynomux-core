use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Hyperlink;
use alacritty_terminal::vte::ansi::Rgb;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::super::row::{Paint, Row};
use super::super::{Cell, Color, Flags, Grid, NamedColor};

/// Frame Row plus one optional lossless detail: editing or resizing without
/// reflow can move a wrap marker away from the right edge. In that case store
/// *all* physical wrap columns; otherwise `wrapped` unambiguously suffices.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredRow {
    #[serde(flatten)]
    pub(super) row: Row,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    wrap_columns: Vec<u16>,
}

impl StoredRow {
    pub(super) fn capture(grid: &Grid<Cell>, line: Line) -> Self {
        let last = grid.last_column().0 as u16;
        let mut wrap_columns = Vec::new();
        let row = Row::capture((&grid[line]).into_iter(), |col| {
            if col != last || !wrap_columns.is_empty() {
                wrap_columns.push(col);
            }
        });
        Self { row, wrap_columns }
    }

    pub(super) fn validate(&self, cols: u16) -> Result<()> {
        let row = &self.row;
        ensure!(
            row.chars.chars().count() <= usize::from(cols),
            "too many base cells"
        );
        ensure!(
            self.wrap_columns.is_empty() || row.wrapped,
            "inconsistent wrap columns"
        );
        check_columns(self.wrap_columns.iter().copied(), cols)?;
        check_columns(row.marks.iter().map(|m| m.col), cols)?;
        ensure!(row.marks.iter().all(|m| !m.text.is_empty()), "empty marks");
        check_runs(row.styles.iter().map(|s| (s.start, s.end)), cols)?;
        check_runs(row.links.iter().map(|l| (l.start, l.end)), cols)?;
        for run in &row.styles {
            let style = run.style;
            ensure!(
                Flags::from_bits(style.flags).is_some()
                    && style.flags & Flags::WRAPLINE.bits() == 0,
                "unknown or reserved style bits"
            );
            for paint in [style.fg, style.bg, style.underline].into_iter().flatten() {
                ensure!(color(paint).is_some(), "unknown named color");
            }
        }
        // Do not infer wide glyph pairing from Unicode widths. Native alternate
        // truncation, insert/delete, and overwrites can leave isolated spacers.
        Ok(())
    }

    /// The destination is a fresh, default-filled row. Visiting only specified
    /// cells preserves native occupancy and avoids scanning wide blank rows.
    pub(super) fn install(self, grid: &mut Grid<Cell>, line: Line) {
        let last = grid.last_column();
        let dst = &mut grid[line];
        let row = self.row;
        for (x, c) in row.chars.chars().enumerate() {
            dst[Column(x)].c = c;
        }
        for run in row.styles {
            let style = run.style;
            let mut template = Cell {
                flags: Flags::from_bits_retain(style.flags),
                fg: style
                    .fg
                    .and_then(color)
                    .unwrap_or(Color::Named(NamedColor::Foreground)),
                bg: style
                    .bg
                    .and_then(color)
                    .unwrap_or(Color::Named(NamedColor::Background)),
                ..Cell::default()
            };
            template.set_underline_color(style.underline.and_then(color));
            for x in run.start..run.end {
                let cell = &mut dst[Column(x.into())];
                cell.flags = template.flags;
                cell.fg = template.fg;
                cell.bg = template.bg;
                cell.extra.clone_from(&template.extra);
            }
        }
        for link in row.links {
            // A link often spans an entire row. Share its extra data just as
            // the VT writer shares its cursor template; split on underline changes.
            let mut template = Cell::default();
            template.set_hyperlink(Some(Hyperlink::new(Some(link.id), link.uri)));
            for x in link.start..link.end {
                let cell = &mut dst[Column(x.into())];
                let underline = cell.underline_color();
                if template.underline_color() != underline {
                    template.set_underline_color(underline);
                }
                cell.extra.clone_from(&template.extra);
            }
        }
        for mark in row.marks {
            let cell = &mut dst[Column(mark.col.into())];
            for c in mark.text.chars() {
                cell.push_zerowidth(c);
            }
        }
        if row.wrapped && self.wrap_columns.is_empty() {
            dst[last].flags.insert(Flags::WRAPLINE);
        } else {
            for col in self.wrap_columns {
                dst[Column(col.into())].flags.insert(Flags::WRAPLINE);
            }
        }
    }
}

fn check_columns(columns: impl Iterator<Item = u16>, cols: u16) -> Result<()> {
    let mut next = 0;
    for col in columns {
        ensure!(
            col >= next && col < cols,
            "unordered or out-of-bounds column"
        );
        next = col + 1;
    }
    Ok(())
}

fn check_runs(runs: impl Iterator<Item = (u16, u16)>, cols: u16) -> Result<()> {
    let mut next = 0;
    for (start, end) in runs {
        ensure!(
            next <= start && start < end && end <= cols,
            "overlapping or out-of-bounds run"
        );
        next = end;
    }
    Ok(())
}

fn color(paint: Paint) -> Option<Color> {
    use NamedColor::*;
    const ANSI: [NamedColor; 16] = [
        Black,
        Red,
        Green,
        Yellow,
        Blue,
        Magenta,
        Cyan,
        White,
        BrightBlack,
        BrightRed,
        BrightGreen,
        BrightYellow,
        BrightBlue,
        BrightMagenta,
        BrightCyan,
        BrightWhite,
    ];
    const ROLES: [NamedColor; 13] = [
        Foreground,
        Background,
        Cursor,
        DimBlack,
        DimRed,
        DimGreen,
        DimYellow,
        DimBlue,
        DimMagenta,
        DimCyan,
        DimWhite,
        BrightForeground,
        DimForeground,
    ];
    Some(match paint {
        Paint::Rgb([r, g, b]) => Color::Spec(Rgb { r, g, b }),
        Paint::Indexed(i) => Color::Indexed(i),
        Paint::Named(n @ 0..=15) => Color::Named(ANSI[n as usize]),
        Paint::Named(n @ 256..=268) => Color::Named(ROLES[(n - 256) as usize]),
        Paint::Named(_) => return None,
    })
}
