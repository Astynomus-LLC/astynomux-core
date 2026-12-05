//! Extend the native VTE handler at dispatch, not by replaying controls or
//! comparing the beginning and end of an arbitrary PTY read.

use std::collections::VecDeque;
use std::ops::Range;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::Line;
use alacritty_terminal::vte::ansi::{self, Handler};
use unicode_width::UnicodeWidthChar;

use super::geometry::{clip_rows, clip_width};
use super::graphics::Action;
use super::images::Images;
use super::{Event, EventListener, Listener, Size, Term, TermMode};
use crate::protocol::{GRAPHIC_CELL_HEIGHT, GRAPHIC_CELL_WIDTH, Placement};

#[derive(Default)]
struct Keyboard(VecDeque<u8>);

impl Keyboard {
    fn flags(&self) -> u8 {
        self.0.back().copied().unwrap_or(0)
    }

    fn push(&mut self, flags: u8) {
        if self.0.len() == 32 {
            self.0.pop_front();
        }
        self.0.push_back(flags);
    }
}

pub(super) struct Kitty {
    pub(super) screens: [Images; 2],
    pub(super) printed: bool,
    keyboards: [Keyboard; 2],
    margins: Range<i32>,
    next_id: u64,
}

impl Kitty {
    pub(super) fn new(size: Size) -> Self {
        Self {
            screens: Default::default(),
            printed: false,
            keyboards: Default::default(),
            margins: 0..size.rows().into(),
            next_id: 0,
        }
    }

    pub(super) fn resized(&mut self, size: Size) {
        self.margins = 0..size.rows().into();
    }

    pub(super) fn flags(&self, modes: TermMode) -> u8 {
        self.keyboards[usize::from(modes.contains(TermMode::ALT_SCREEN))].flags()
    }

    pub(super) fn placements(&self, size: Size, history: usize, alt: bool) -> Vec<Placement> {
        let mut result = Vec::new();
        let mut extend = |screen: usize, top, bottom| {
            result.extend(self.screens[screen].placements().filter_map(|placement| {
                let mut p = placement.clone();
                (clip_rows(&mut p, top, bottom) && clip_width(&mut p, size.cols())).then_some(p)
            }));
        };
        extend(
            0,
            -(history as i32),
            if alt { 0 } else { size.rows().into() },
        );
        if alt {
            extend(1, 0, size.rows().into());
        }
        result.sort_unstable_by_key(|p| (p.z, p.image));
        result
    }

    pub(super) fn handler<'a>(
        &'a mut self,
        term: &'a mut Term<Listener>,
        listener: &'a Listener,
        size: Size,
    ) -> Vt<'a> {
        let track = self.screens.iter().any(|s| s.placements().next().is_some());
        Vt {
            term,
            listener,
            kitty: self,
            size,
            track,
        }
    }
}

pub(super) struct Vt<'a> {
    term: &'a mut Term<Listener>,
    listener: &'a Listener,
    kitty: &'a mut Kitty,
    size: Size,
    // Constant throughout this native advance. No glyph measurement or image
    // lookup in the ordinary text-only input path.
    track: bool,
}

impl Vt<'_> {
    fn active(&self) -> usize {
        usize::from(self.term.mode().contains(TermMode::ALT_SCREEN))
    }

    fn keyboard(&mut self) -> &mut Keyboard {
        let screen = self.active();
        &mut self.kitty.keyboards[screen]
    }

    fn reply(&self, text: String) {
        self.listener.send_event(Event::PtyWrite(text));
    }

    // After native VT movement, history_size is the exact retention bound,
    // even with disabled history or a completely full ring. The history
    // moves iff the native rotation includes row 0 and moves text upwards.
    fn shifted(&mut self, start: i32, delta: i32) {
        let end = self.kitty.margins.end;
        if !self.track || delta == 0 || start >= end {
            return;
        }
        let dy = delta.clamp(start - end, end - start);
        let into_history = start == 0 && dy < 0;
        let history_top = self.term.grid().topmost_line().0;
        let full = start == 0 && end == i32::from(self.size.rows());
        let active = self.active();
        self.kitty.screens[active].adjust(|p| {
            let bottom = p.row + i32::from(p.rows);
            if bottom <= 0 {
                if into_history {
                    p.row += dy;
                    return clip_rows(p, history_top, 0);
                }
                return true;
            }
            // With margins, only images contained within the region move,
            // and no part can escape into a fixed row (including history).
            if !full && (p.row < start || bottom > end) {
                return true;
            }
            p.row += dy;
            let top = if full { history_top } else { start };
            clip_rows(p, top, if full && dy < 0 { i32::MAX } else { end })
        });
    }

    fn at_bottom_margin(&self) -> bool {
        self.term.grid().cursor.point.line.0 + 1 == self.kitty.margins.end
    }

    fn modes_changed(&mut self, mode: ansi::PrivateMode) {
        if mode == ansi::NamedPrivateMode::ColumnMode.into() {
            self.kitty.resized(self.size);
            let active = self.active();
            self.kitty.screens[active].cancel_pending();
            self.kitty.screens[active].adjust(|p| clip_rows(p, i32::MIN, 0));
        }
    }

    fn advance_cursor(&mut self, cols: u16, rows: u16) {
        // Kitty's reference implementation leaves the cursor on the last
        // occupied row, just to the right of the rectangle. Keep it in the
        // active scroll region; don't generate thousands of blank history
        // rows for a rectangle substantially taller than the screen.
        let row = self.term.grid().cursor.point.line.0;
        let margins = self.kitty.margins.clone();
        let down = i32::from(rows) - 1;
        if margins.contains(&row) {
            let scroll = (row + down + 1 - margins.end).clamp(0, margins.end - margins.start);
            if scroll != 0 {
                self.scroll_up(scroll as usize);
            }
            self.term.grid_mut().cursor.point.line = Line((row + down).min(margins.end - 1));
        } else {
            self.term.grid_mut().cursor.point.line =
                Line((row + down).min(i32::from(self.size.rows()) - 1));
        }
        self.term.move_forward(usize::from(cols));
    }

    pub(super) fn action(&mut self, action: Action) -> Option<Vec<u8>> {
        let active = self.active();
        match action {
            Action::Frame(frame) => {
                let point = self.term.grid().cursor.point;
                let (reply, advance) = self.kitty.screens[active].command(
                    &frame,
                    point.column.0 as u16,
                    point.line.0,
                    self.size,
                    &mut self.kitty.next_id,
                );
                if let Some(reply) = reply {
                    self.reply(reply);
                }
                if let Some((cols, rows)) = advance {
                    self.track = true;
                    self.advance_cursor(cols, rows);
                }
                return Some(frame);
            }
            Action::Aborted => self.kitty.screens[active].cancel_pending(),
            Action::CellSize => self.reply(format!(
                "\x1b[6;{GRAPHIC_CELL_HEIGHT};{GRAPHIC_CELL_WIDTH}t"
            )),
        }
        None
    }
}

// All ordinary VT actions remain native, including cursor saves, REP, OSC,
// tab stops and reply generation. Only the hooks below own extra behavior.
macro_rules! forward {
    ($($name:ident($($arg:ident : $ty:ty),*));+ $(;)?) => {$(
        #[inline]
        fn $name(&mut self, $($arg: $ty),*) { self.term.$name($($arg),*); }
    )+};
}

impl Handler for Vt<'_> {
    forward!(
        set_title(v: Option<String>); set_cursor_style(v: Option<ansi::CursorStyle>);
        set_cursor_shape(v: ansi::CursorShape); goto(y: i32, x: usize); goto_line(y: i32); goto_col(x: usize);
        insert_blank(n: usize); move_up(n: usize); move_down(n: usize); identify_terminal(v: Option<char>);
        device_status(n: usize); move_forward(n: usize); move_backward(n: usize); move_down_and_cr(n: usize);
        move_up_and_cr(n: usize); backspace(); carriage_return(); bell(); substitute(); set_horizontal_tabstop();
        erase_chars(n: usize); delete_chars(n: usize); move_backward_tabs(n: u16); move_forward_tabs(n: u16);
        save_cursor_position(); restore_cursor_position(); clear_line(v: ansi::LineClearMode);
        clear_tabs(v: ansi::TabulationClearMode); set_tabs(n: u16); terminal_attribute(v: ansi::Attr);
        set_mode(v: ansi::Mode); unset_mode(v: ansi::Mode); report_mode(v: ansi::Mode); report_private_mode(v: ansi::PrivateMode);
        set_keypad_application_mode(); unset_keypad_application_mode(); set_active_charset(v: ansi::CharsetIndex);
        configure_charset(i: ansi::CharsetIndex, v: ansi::StandardCharset); set_color(i: usize, v: ansi::Rgb);
        dynamic_color_sequence(prefix: String, i: usize, end: &str); reset_color(i: usize);
        clipboard_store(kind: u8, data: &[u8]); clipboard_load(kind: u8, end: &str); decaln(); push_title(); pop_title();
        text_area_size_chars(); set_hyperlink(v: Option<ansi::Hyperlink>); set_mouse_cursor_icon(v: ansi::cursor_icon::CursorIcon);
        set_modify_other_keys(v: ansi::ModifyOtherKeys); report_modify_other_keys();
        set_scp(path: ansi::ScpCharPath, mode: ansi::ScpUpdateMode);
    );

    #[inline]
    fn input(&mut self, c: char) {
        self.kitty.printed = true;
        let cursor = &self.term.grid().cursor;
        let scroll = self.track
            && cursor.point.column == self.term.last_column()
            && self.at_bottom_margin()
            && self.term.mode().contains(TermMode::LINE_WRAP)
            && c.width()
                .is_some_and(|width| width > 0 && (width > 1 || cursor.input_needs_wrap));
        self.term.input(c);
        if scroll {
            self.shifted(self.kitty.margins.start, -1);
        }
    }

    fn put_tab(&mut self, count: u16) {
        let scroll = self.track
            && self.term.grid().cursor.input_needs_wrap
            && self.at_bottom_margin()
            && self.term.mode().contains(TermMode::LINE_WRAP);
        self.term.put_tab(count);
        if scroll {
            self.shifted(self.kitty.margins.start, -1);
        }
    }

    fn linefeed(&mut self) {
        let scroll = self.track && self.at_bottom_margin();
        self.term.linefeed();
        if scroll {
            self.shifted(self.kitty.margins.start, -1);
        }
    }

    fn newline(&mut self) {
        self.linefeed();
        if self.term.mode().contains(TermMode::LINE_FEED_NEW_LINE) {
            self.term.carriage_return();
        }
    }

    fn reverse_index(&mut self) {
        let top = self.kitty.margins.start;
        let scroll = self.term.grid().cursor.point.line.0 == top;
        self.term.reverse_index();
        if scroll {
            self.shifted(top, 1);
        }
    }

    fn scroll_up(&mut self, n: usize) {
        self.term.scroll_up(n);
        self.shifted(self.kitty.margins.start, -(n as i32));
    }

    fn scroll_down(&mut self, n: usize) {
        self.term.scroll_down(n);
        self.shifted(self.kitty.margins.start, n as i32);
    }

    fn insert_blank_lines(&mut self, n: usize) {
        let start = self.term.grid().cursor.point.line.0;
        self.term.insert_blank_lines(n);
        if self.kitty.margins.contains(&start) {
            self.shifted(start, n as i32);
        }
    }

    fn delete_lines(&mut self, n: usize) {
        let start = self.term.grid().cursor.point.line.0;
        self.term.delete_lines(n);
        if self.kitty.margins.contains(&start) {
            self.shifted(start, -(n as i32));
        }
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let rows = self.size.screen_lines();
        let end = bottom.unwrap_or(rows);
        if top < end {
            self.kitty.margins = ((top - 1).min(rows) as i32)..(end.min(rows) as i32);
        }
        self.term.set_scrolling_region(top, bottom);
    }

    fn set_private_mode(&mut self, mode: ansi::PrivateMode) {
        self.term.set_private_mode(mode);
        self.modes_changed(mode);
    }

    fn unset_private_mode(&mut self, mode: ansi::PrivateMode) {
        let before = self.active();
        self.term.unset_private_mode(mode);
        if before == 1 && self.active() == 0 {
            self.kitty.screens[1] = Images::default();
        }
        self.modes_changed(mode);
    }

    fn clear_screen(&mut self, mode: ansi::ClearMode) {
        let active = self.active();
        let images = &mut self.kitty.screens[active];
        match mode {
            // ED2 clears graphics, even though the native primary grid may
            // move formerly visible text to history instead of erasing it.
            ansi::ClearMode::All => {
                images.cancel_pending();
                images.adjust(|_| false);
            }
            ansi::ClearMode::Saved => images.adjust(|p| clip_rows(p, 0, i32::MAX)),
            _ => (),
        }
        self.term.clear_screen(mode);
    }

    fn reset_state(&mut self) {
        self.term.reset_state();
        self.kitty.keyboards = Default::default();
        self.kitty.screens = Default::default();
        self.kitty.resized(self.size);
    }

    fn report_keyboard_mode(&mut self) {
        let flags = self.keyboard().flags();
        self.reply(format!("\x1b[?{flags}u"));
    }

    fn push_keyboard_mode(&mut self, mode: ansi::KeyboardModes) {
        self.keyboard().push(mode.bits());
    }

    fn pop_keyboard_modes(&mut self, n: u16) {
        let stack = &mut self.keyboard().0;
        stack.truncate(stack.len().saturating_sub(usize::from(n)));
    }

    fn set_keyboard_mode(
        &mut self,
        mode: ansi::KeyboardModes,
        behavior: ansi::KeyboardModesApplyBehavior,
    ) {
        let stack = self.keyboard();
        let flags = match behavior {
            ansi::KeyboardModesApplyBehavior::Replace => mode.bits(),
            ansi::KeyboardModesApplyBehavior::Union => stack.flags() | mode.bits(),
            ansi::KeyboardModesApplyBehavior::Difference => stack.flags() & !mode.bits(),
        };
        if let Some(current) = stack.0.back_mut() {
            *current = flags;
        } else {
            stack.push(flags);
        }
    }

    fn text_area_size_pixels(&mut self) {
        self.reply(format!(
            "\x1b[4;{};{}t",
            u32::from(self.size.rows()) * GRAPHIC_CELL_HEIGHT,
            u32::from(self.size.cols()) * GRAPHIC_CELL_WIDTH
        ));
    }
}

#[cfg(test)]
mod tests {
    use crate::{Size, Terminal};

    #[test]
    fn autowrap_evicts_the_last_image_row_even_when_history_length_is_constant() {
        let mut t = Terminal::with_history_limit(Size::new(2, 1).unwrap(), 2);
        t.feed(b"\x1b_Ga=T,f=32,s=1,v=1,C=1;/wAA/w==\x1b\\");
        t.feed(b"abcdef");
        assert_eq!(t.history_len(), 2);
        assert_eq!(t.placements()[0].row, -2);
        t.feed("\u{301}".as_bytes()); // zero width at a wrap-pending margin
        assert_eq!(t.placements()[0].row, -2);
        t.feed("界".as_bytes());
        assert_eq!(t.history_len(), 2);
        assert!(t.placements().is_empty());
    }
}
