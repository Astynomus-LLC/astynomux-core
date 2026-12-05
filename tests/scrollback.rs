use std::fmt::Write;

use astynomux_core::{Color, Flags, NamedColor, SCROLLBACK_LIMIT, Size, Terminal};

fn pane(cols: u16, rows: u16) -> Terminal {
    Terminal::with_scrollback(Size::new(cols, rows).unwrap())
}

#[test]
fn full_ring_holds_the_anchor_until_its_row_is_evicted() {
    let mut t = pane(8, 3);
    let mut output = String::from("0");
    for n in 1..=SCROLLBACK_LIMIT + 2 {
        write!(&mut output, "\r\n{n}").unwrap();
    }
    t.feed(output.as_bytes());
    assert_eq!(t.history_len(), 10_000);
    assert_eq!(t.history_row_text(0).as_deref(), Some("0"));
    assert_eq!(t.history_row_text(9_999).as_deref(), Some("9999"));
    t.scroll_up(9_998);
    t.feed(b"\r\n10003");
    assert_eq!(t.scroll_offset(), 9_999);
    assert_eq!(t.view_row_text(0).as_deref(), Some("2"));
    assert_eq!(t.view_row_text(2).as_deref(), Some("4"));
    assert_eq!(t.row_text(2).as_deref(), Some("10003"));

    t.feed(b"\r\n10004\r\n10005\r\n10006\r\n10007");
    assert_eq!(t.history_len(), 10_000);
    assert_eq!(t.scroll_offset(), 10_000);
    assert_eq!(t.history_row_text(0).as_deref(), Some("5"));
    assert_eq!(t.view_row_text(0).as_deref(), Some("5"));
    assert_eq!(t.view_row_text(2).as_deref(), Some("7"));
    t.scroll_down(usize::MAX);
    t.feed(b"\r\n10008");
    assert_eq!(t.scroll_offset(), 0);
    assert_eq!(t.view_row_text(2).as_deref(), Some("10008"));
}

#[test]
fn history_and_view_preserve_cells_without_moving_the_live_cursor() {
    let mut t = pane(6, 2);
    t.feed("\x1b[1;31m界e\u{301}\x1b[0m\r\none\r\ntwo".as_bytes());
    t.scroll_up(usize::MAX);
    assert_eq!(t.cursor(), (3, 1));
    assert_eq!(t.cell(0, 0).unwrap().c, 'o');
    assert_eq!(t.view_row_text(0).as_deref(), Some("界e\u{301}"));
    let cell = t.view_cell(0, 0).unwrap();
    assert!(cell.flags.contains(Flags::BOLD | Flags::WIDE_CHAR));
    assert_eq!(cell.fg, Color::Named(NamedColor::Red));
    assert_eq!(cell, t.history_cell(0, 0).unwrap());
    assert_eq!(
        t.history_cell(2, 0).unwrap().zerowidth(),
        Some(&['\u{301}'][..])
    );
    t.feed(b"!");
    assert_eq!(t.view_row_text(0), t.history_row_text(0));
    assert_eq!(t.row_text(1).as_deref(), Some("two!"));
    t.scroll_down(1);
    assert_eq!(t.view_cell(0, 0), t.cell(0, 0));
    assert_eq!(t.cursor(), (4, 1));
    assert!(t.history_cell(6, 0).is_none());
    assert!(t.history_row_text(usize::MAX).is_none());
    assert!(t.view_cell(0, 2).is_none());
    assert!(t.view_row_text(2).is_none());
}

#[test]
fn interior_scrolls_and_alternate_output_leave_primary_history_anchored() {
    let mut t = pane(8, 4);
    t.feed(b"old0\r\nold1\r\nheader\r\na\r\nb\r\nfooter");
    t.scroll_up(1);
    t.feed(b"\x1b[?1049h\x1b[Ha\r\nb\r\nc\r\nd\r\ne");
    assert_eq!(t.history_len(), 2);
    assert_eq!(t.view_row_text(0).as_deref(), Some("old1"));
    assert_eq!(t.row_text(0).as_deref(), Some("b"));
    t.feed(b"\x1b[?1049l\x1b[2;3r\x1b[3;1H\r\nx\r\ny");
    assert_eq!(t.history_len(), 2);
    assert_eq!(t.scroll_offset(), 1);
    assert_eq!(t.view_row_text(0).as_deref(), Some("old1"));
    assert_eq!(t.row_text(0).as_deref(), Some("header"));
    assert_eq!(t.row_text(3).as_deref(), Some("footer"));

    // A region that DOES include the physical top scrolls real rows off it.
    t.feed(b"\x1b[1;3r\x1b[3;1H\r\nz");
    assert_eq!(t.history_len(), 3);
    assert_eq!(t.history_row_text(2).as_deref(), Some("header"));
    assert_eq!(t.view_row_text(0).as_deref(), Some("old1"));
}

#[test]
fn a_scrolled_view_outlives_an_alternate_screen_repaint_and_resize() {
    let mut t = pane(12, 3);
    t.feed(b"keep\r\nA\r\nB\r\nC");
    t.scroll_up(1);
    t.feed(b"\x1b[?1049h\x1b[H\x1b[32mALT\x1b7");
    t.feed(b"\x1b[3;3H\x1b[?2004hQ");
    assert_eq!(t.cursor(), (3, 2));
    assert_eq!(t.row_text(0).as_deref(), Some("ALT"));
    assert_eq!(t.cell(0, 0).unwrap().fg, Color::Named(NamedColor::Green));
    assert_eq!(t.view_row_text(0).as_deref(), Some("keep"));
    assert_eq!(t.view_cell(0, 0).unwrap().c, 'k');
    assert!(t.modes().contains(
        astynomux_core::TermMode::ALT_SCREEN | astynomux_core::TermMode::BRACKETED_PASTE
    ));
    t.resize(Size::new(10, 3).unwrap());
    t.feed(b"\x1b8!");
    assert_eq!(t.row_text(0).as_deref(), Some("ALT!"));
    assert_eq!(t.cursor(), (4, 0));
    assert_eq!(t.view_row_text(0).as_deref(), Some("keep"));
    t.scroll_down(1);
    assert_eq!(t.view_row_text(0), t.row_text(0));
    assert_eq!(t.view_cell(0, 0), t.cell(0, 0));
    t.feed(b"\x1b[?1049l");
    assert_eq!(t.row_text(0).as_deref(), Some("A"));
    assert_eq!(t.history_row_text(0).as_deref(), Some("keep"));
}

#[test]
fn narrowing_uses_spare_live_rows_without_pulling_unrelated_history() {
    let mut t = pane(10, 4);
    t.feed(b"ABCDEFGHI\r\nh2\r\na\r\nb\r\nc\r\nd\x1b[H\x1b[J\x1b[32mabcdefghi");
    t.resize(Size::new(5, 4).unwrap());
    assert_eq!(t.history_len(), 3);
    assert_eq!(t.history_row_text(0).as_deref(), Some("ABCDE"));
    assert_eq!(t.history_row_text(1).as_deref(), Some("FGHI"));
    assert_eq!(t.history_row_text(2).as_deref(), Some("h2"));
    assert_eq!(t.row_text(0).as_deref(), Some("abcde"));
    assert_eq!(t.row_text(1).as_deref(), Some("fghi"));
    assert_eq!(t.row_text(2).as_deref(), Some(""));
    assert_eq!(t.cursor(), (4, 1));
    t.feed(b"!");
    assert_eq!(t.cell(4, 1).unwrap().fg, Color::Named(NamedColor::Green));
    assert_eq!(t.row_text(1).as_deref(), Some("fghi!"));
    t.resize(Size::new(10, 4).unwrap());
    assert_eq!(t.history_len(), 2);
    assert_eq!(t.history_row_text(0).as_deref(), Some("ABCDEFGHI"));
    assert_eq!(t.history_row_text(1).as_deref(), Some("h2"));
    assert_eq!(t.row_text(0).as_deref(), Some("abcdefghi!"));
    assert_eq!(t.cursor(), (9, 0));
}

#[test]
fn narrowing_keeps_real_overflow_and_rejoins_it_across_the_live_boundary() {
    let mut t = pane(8, 2);
    t.feed(b"abcdefg\r\ntail");
    t.resize(Size::new(4, 2).unwrap());
    assert_eq!(t.history_row_text(0).as_deref(), Some("abcd"));
    assert_eq!(t.row_text(0).as_deref(), Some("efg"));
    assert!(
        t.history_cell(3, 0)
            .unwrap()
            .flags
            .contains(Flags::WRAPLINE)
    );
    t.resize(Size::new(8, 2).unwrap());
    assert_eq!(t.history_len(), 0);
    assert_eq!(t.row_text(0).as_deref(), Some("abcdefg"));
    assert_eq!(t.row_text(1).as_deref(), Some("tail"));
}
