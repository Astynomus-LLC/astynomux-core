//! Local session daemon, socket transport and protocol, backed by in-process
//! sessions, split layouts, PTYs and terminal grids. Grid coordinates are
//! zero-based `(column, row)` throughout the public API.

mod acp;
pub mod agent;
mod cli;
pub use cli::run_cli;
/// The package release, independent of the wire protocol version.
pub const RELEASE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub mod config;
pub mod conversation;
#[doc(hidden)]
pub mod github_cli;
pub mod handoff;
mod input;
pub mod intercept;
mod layout;
pub mod mail;
pub mod managed;
pub mod protocol;
mod pty;
pub mod schedule;
pub mod server;
mod session;
mod store;
pub mod surface;
mod terminal;
pub mod transport;
mod tsp;
mod worktree;

pub use input::MouseButton;
pub use layout::{Axis, Direction, Layout, Rect};
pub use portable_pty::{CommandBuilder, ExitStatus};
pub use pty::{PaneView, Pty, Signal};
pub use session::{Pane, PaneId, PaneLaunch, Session, SessionId, Sessions};
pub use terminal::{
    Cell, Color, Flags, MAX_SCROLLBACK_LINES, NamedColor, SCROLLBACK_LIMIT, TermMode, Terminal,
};
pub use terminal::{TerminalSnapshot, row};

/// Control identity inherited by every daemon-launched pane, including shells.
/// Separate from native producer credentials, which screen-only panes never receive.
pub const SESSION_ENV: &str = "ASTYNOMUX_SESSION";
pub const CONTROL_SOCKET_ENV: &str = "ASTYNOMUX_CONTROL_SOCKET";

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

/// Live control addresses, unique for 2^52 allocations per daemon and exactly
/// representable by JSON clients. A restart selects a new random base.
fn action_key() -> anyhow::Result<u64> {
    use std::sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    };
    static NEXT: LazyLock<Result<AtomicU64, getrandom::Error>> =
        LazyLock::new(|| getrandom::u64().map(AtomicU64::new));
    let sequence = NEXT
        .as_ref()
        .map_err(|e| anyhow::anyhow!("allocate action handle: {e}"))?;
    Ok(1 + (sequence.fetch_add(1, Ordering::Relaxed) & ((1 << 52) - 1)))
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
