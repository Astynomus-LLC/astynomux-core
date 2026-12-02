//! Local PTY ownership and the visible terminal grid. Coordinates are zero-based
//! `(column, row)` throughout the public API.

mod input;
mod pty;
mod terminal;

pub use input::MouseButton;
pub use portable_pty::{CommandBuilder, ExitStatus};
pub use pty::{Pty, Signal};
pub use terminal::{Cell, Color, Flags, NamedColor, TermMode, Terminal};

/// Validated character-cell dimensions. A wide glyph needs two columns;
/// ConPTY takes signed 16-bit dimensions. Limit accidental grid allocations,
/// including sizes requested of the offline parser, to one mebicell per screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    cols: u16,
    rows: u16,
}

impl Size {
    pub fn new(cols: u16, rows: u16) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (2..=i16::MAX as u16).contains(&cols) && (1..=i16::MAX as u16).contains(&rows),
            "terminal size {cols}x{rows} is outside 2..=32767 columns, 1..=32767 rows"
        );
        anyhow::ensure!(
            u32::from(cols) * u32::from(rows) <= 1024 * 1024,
            "terminal size {cols}x{rows} exceeds the 1,048,576-cell limit"
        );
        Ok(Self { cols, rows })
    }

    pub fn cols(self) -> u16 {
        self.cols
    }

    pub fn rows(self) -> u16 {
        self.rows
    }
}

impl Default for Size {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

#[cfg(test)]
mod tests {
    use super::Size;

    #[test]
    fn dimensions_fit_a_fullwidth_glyph_conpty_and_the_allocation_budget() {
        assert!(Size::new(2, 1).is_ok());
        assert!(Size::new(1, 24).is_err());
        assert!(Size::new(80, 0).is_err());
        assert!(Size::new(32_768, 1).is_err());
        assert!(Size::new(2, 32_768).is_err());
        assert!(Size::new(1024, 1024).is_ok());
        assert!(Size::new(1024, 1025).is_err());
    }
}
