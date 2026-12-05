//! Sparse physical rows shared by frame transport and terminal persistence.

use std::io::{self, Write};

use alacritty_terminal::Grid;
use alacritty_terminal::index::Line;
use serde::{Deserialize, Serialize};

use super::{Cell, Color, Flags, NamedColor, Terminal};

/// Base scalars, marks, and style runs use **physical-column** coordinates. No
/// client-side Unicode width table is needed to recover a cell from the wire.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chars: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<Marks>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub styles: Vec<Run>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub wrapped: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marks {
    pub col: u16,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub start: u16,
    pub end: u16,
    pub id: String,
    pub uri: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub start: u16,
    pub end: u16,
    #[serde(flatten)]
    pub style: Style,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Style {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub flags: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<Paint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<Paint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underline: Option<Paint>,
}

fn is_zero(value: &u16) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Paint {
    Named(u16),
    Indexed(u8),
    Rgb([u8; 3]),
}

impl From<Color> for Paint {
    fn from(color: Color) -> Self {
        match color {
            Color::Named(name) => Self::Named(name as u16),
            Color::Indexed(index) => Self::Indexed(index),
            Color::Spec(rgb) => Self::Rgb([rgb.r, rgb.g, rgb.b]),
        }
    }
}

// These are wire constants, not unspecified dependency internals. Make any
// incompatible upstream renumbering require an explicit conversion here.
const _: () = {
    assert!(Flags::INVERSE.bits() == 1 && Flags::BOLD.bits() == 2 && Flags::ITALIC.bits() == 4);
    assert!(
        Flags::UNDERLINE.bits() == 8
            && Flags::WRAPLINE.bits() == 16
            && Flags::WIDE_CHAR.bits() == 32
    );
    assert!(
        Flags::WIDE_CHAR_SPACER.bits() == 64
            && Flags::DIM.bits() == 128
            && Flags::HIDDEN.bits() == 256
    );
    assert!(Flags::STRIKEOUT.bits() == 512 && Flags::LEADING_WIDE_CHAR_SPACER.bits() == 1024);
    assert!(Flags::DOUBLE_UNDERLINE.bits() == 2048 && Flags::UNDERCURL.bits() == 4096);
    assert!(Flags::DOTTED_UNDERLINE.bits() == 8192 && Flags::DASHED_UNDERLINE.bits() == 16384);
    assert!(NamedColor::Black as u16 == 0 && NamedColor::BrightWhite as u16 == 15);
    assert!(NamedColor::Foreground as u16 == 256 && NamedColor::DimForeground as u16 == 268);
};

impl Row {
    pub(super) fn capture<'a>(
        cells: impl Iterator<Item = &'a Cell>,
        mut wrap_column: impl FnMut(u16),
    ) -> Self {
        let mut row = Self::default();
        let mut chars_end = 0;
        for (col, cell) in cells.enumerate() {
            let col = col as u16;
            if cell.c != ' ' {
                for _ in chars_end..col {
                    row.chars.push(' ');
                }
                row.chars.push(cell.c);
                chars_end = col + 1;
            }
            if let Some(marks) = cell.zerowidth().filter(|m| !m.is_empty()) {
                row.marks.push(Marks {
                    col,
                    text: marks.iter().collect(),
                });
            }
            if let Some(link) = cell.hyperlink() {
                if let Some(last) = row.links.last_mut().filter(|last| {
                    last.end == col && last.id == link.id() && last.uri == link.uri()
                }) {
                    last.end += 1;
                } else {
                    row.links.push(Link {
                        start: col,
                        end: col + 1,
                        id: link.id().into(),
                        uri: link.uri().into(),
                    });
                }
            }
            if cell.flags.contains(Flags::WRAPLINE) {
                row.wrapped = true;
                wrap_column(col);
            }
            let style = Style {
                flags: (cell.flags - Flags::WRAPLINE).bits(),
                fg: (cell.fg != Color::Named(NamedColor::Foreground)).then(|| cell.fg.into()),
                bg: (cell.bg != Color::Named(NamedColor::Background)).then(|| cell.bg.into()),
                underline: cell.underline_color().map(Into::into),
            };
            if style != Style::default() {
                if let Some(last) = row
                    .styles
                    .last_mut()
                    .filter(|last| last.end == col && last.style == style)
                {
                    last.end += 1;
                } else {
                    row.styles.push(Run {
                        start: col,
                        end: col + 1,
                        style,
                    });
                }
            }
        }
        row
    }

    /// Visit up to the last cell carrying glyph or style data; unspecified
    /// trailing cells are ordinary default spaces. Hyperlinks are inert metadata.
    fn visit(
        &self,
        cols: u16,
        mut cell: impl FnMut(u16, char, &str, Style) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut bases = self.chars.chars();
        let mut marks = self.marks.iter().peekable();
        let mut styles = self.styles.iter().peekable();
        for col in 0..cols {
            while styles.peek().is_some_and(|run| run.end <= col) {
                styles.next();
            }
            while marks.peek().is_some_and(|m| m.col < col) {
                marks.next();
            }
            let base = match bases.next() {
                Some(c) => c,
                None if styles.peek().is_none() && marks.peek().is_none() => break,
                None => ' ',
            };
            let extra = marks
                .next_if(|m| m.col == col)
                .map_or("", |m| m.text.as_str());
            let style = styles
                .peek()
                .filter(|s| s.start <= col)
                .map_or_else(Style::default, |s| s.style);
            cell(col, base, extra, style)?;
        }
        Ok(())
    }

    /// Human-readable row as in `Terminal::row_text`: no wide padding, no
    /// trailing ASCII spaces. Not an escape-safe terminal renderer.
    pub fn text(&self) -> String {
        let mut result = String::new();
        self.visit(u16::MAX, |_, c, marks, style| {
            if style.flags & (Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER).bits() == 0
            {
                result.push(c);
                result.push_str(marks);
            }
            Ok(())
        })
        .expect("appending to a String does not return I/O errors");
        result.truncate(result.trim_end_matches(' ').len());
        result
    }

    /// Paint at most `cols` columns on a cleared line, without double-advancing
    /// for wide spacers or emitting a half glyph at a narrow viewer's edge.
    pub fn write_ansi(&self, out: &mut impl Write, cols: u16) -> io::Result<()> {
        out.write_all(b"\x1b[0m")?;
        let mut current = Style::default();
        self.visit(cols, |col, c, marks, mut style| {
            if style.flags & Flags::WIDE_CHAR_SPACER.bits() != 0 {
                return Ok(());
            }
            let blank = style.flags & Flags::LEADING_WIDE_CHAR_SPACER.bits() != 0
                || (col + 1 == cols && style.flags & Flags::WIDE_CHAR.bits() != 0);
            style.flags &= !(Flags::WIDE_CHAR | Flags::LEADING_WIDE_CHAR_SPACER).bits();
            if style != current {
                style.sgr(out)?;
                current = style;
            }
            if blank {
                return out.write_all(b" ");
            }
            let mut buf = [0; 4];
            for c in std::iter::once(c).chain(marks.chars()) {
                // An HT can be retained as one physical cell by the VT core.
                // Never replay controls (including C1), OSC links, APC, etc.
                let c = if c == '\t' {
                    ' '
                } else if c.is_control() {
                    '\u{fffd}'
                } else {
                    c
                };
                out.write_all(c.encode_utf8(&mut buf).as_bytes())?;
            }
            Ok(())
        })?;
        if current != Style::default() {
            out.write_all(b"\x1b[0m")?;
        }
        Ok(())
    }
}

impl Style {
    fn sgr(self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(b"\x1b[0")?;
        for (flag, sgr) in [
            (Flags::BOLD, ";1"),
            (Flags::DIM, ";2"),
            (Flags::ITALIC, ";3"),
            (Flags::UNDERLINE, ";4"),
            (Flags::INVERSE, ";7"),
            (Flags::HIDDEN, ";8"),
            (Flags::STRIKEOUT, ";9"),
            (Flags::DOUBLE_UNDERLINE, ";4:2"),
            (Flags::UNDERCURL, ";4:3"),
            (Flags::DOTTED_UNDERLINE, ";4:4"),
            (Flags::DASHED_UNDERLINE, ";4:5"),
        ] {
            if self.flags & flag.bits() != 0 {
                out.write_all(sgr.as_bytes())?;
            }
        }
        for (channel, paint) in [(38u8, self.fg), (48, self.bg), (58, self.underline)] {
            match paint {
                Some(Paint::Rgb([r, g, b])) => write!(out, ";{channel};2;{r};{g};{b}")?,
                Some(Paint::Indexed(index)) => write!(out, ";{channel};5;{index}")?,
                Some(Paint::Named(n @ 0..=15)) if channel != 58 => {
                    let base = if n < 8 { 30 } else { 90 } + if channel == 48 { 10 } else { 0 };
                    write!(out, ";{}", base + n % 8)?;
                }
                Some(Paint::Named(n @ 0..=15)) => write!(out, ";58;5;{n}")?,
                // ANSI has no independent dim palette or arbitrary default-role
                // substitution. Approximate theme-specific roles on a host TTY.
                Some(Paint::Named(n @ 259..=266)) => write!(out, ";{channel};5;{}", n - 259)?,
                _ => {}
            }
        }
        out.write_all(b"m")
    }
}

impl Row {
    pub(super) fn capture_line(grid: &Grid<Cell>, line: Line) -> Self {
        Self::capture((&grid[line]).into_iter(), |_| {})
    }
}

impl Terminal {
    /// Capture one physical row of the live screen, ignoring the reader's viewport.
    pub fn screen_row(&self, row: u16) -> Option<Row> {
        (row < self.size.rows()).then(|| Row::capture_line(self.live_grid(), Line(row.into())))
    }

    /// Capture one primary history row, oldest first, including on alternate.
    pub fn history_row(&self, index: usize) -> Option<Row> {
        self.history_line(index)
            .map(|line| Row::capture_line(self.term.grid(), line))
    }
}
