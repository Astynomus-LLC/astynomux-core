use astynomux_core::{Color, Flags, NamedColor, Size, TermMode, Terminal};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

fn size(cols: u16, rows: u16) -> Size {
    Size::new(cols, rows).unwrap()
}

fn row(term: &Terminal, index: u16) -> String {
    term.row_text(index).unwrap()
}

#[test]
fn edits_in_a_scrolling_region_leave_fixed_rows_and_cell_styles_intact() {
    let mut t = Terminal::new(size(8, 4));
    t.feed(b"header\r\nabcde\r\n12345\r\nfooter");
    t.feed(b"\x1b[2;3r\x1b[3;1H\n\r\x1b[1;4;31;48;5;27mZ\x1b[0m");
    assert_eq!(row(&t, 0), "header");
    assert_eq!(row(&t, 1), "12345");
    assert_eq!(row(&t, 2), "Z");
    assert_eq!(row(&t, 3), "footer");
    let z = t.cell(0, 2).unwrap();
    assert_eq!(z.fg, Color::Named(NamedColor::Red));
    assert_eq!(z.bg, Color::Indexed(27));
    assert!(z.flags.contains(Flags::BOLD | Flags::UNDERLINE));

    t.feed(b"\x1b[2;2H\x1b[2P\x1b[@X");
    assert_eq!(row(&t, 1), "1X45");
    t.feed(b"\x1b[K");
    assert_eq!(row(&t, 1), "1X");
    assert!(t.cell(8, 0).is_none());
    assert!(t.cell(0, 4).is_none());
    assert!(t.row_text(4).is_none());
}

#[test]
fn unicode_padding_marks_and_wrap_are_chunk_independent() {
    let mut t = Terminal::new(size(4, 3));
    for byte in "abc界\u{301}x".as_bytes() {
        t.feed(std::slice::from_ref(byte));
    }
    assert_eq!(row(&t, 0), "abc");
    assert!(
        t.cell(3, 0)
            .unwrap()
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER)
    );
    assert_eq!(row(&t, 1), "界\u{301}x");
    assert_eq!(t.cell(0, 1).unwrap().zerowidth(), Some(&['\u{301}'][..]));
    assert!(
        t.cell(1, 1)
            .unwrap()
            .flags
            .contains(Flags::WIDE_CHAR_SPACER)
    );
    assert_eq!(t.cursor(), (3, 1));
}

#[test]
fn malformed_utf8_recovery_preserves_the_next_valid_character() {
    for split in 0..=4 {
        let mut t = Terminal::new(size(8, 1));
        let data = b"\xc3\xa9a\xff";
        t.feed(&data[..split]);
        t.feed(&data[split..]);
        assert_eq!(row(&t, 0), "éa�", "cut at {split}");
    }
}

#[test]
fn a_split_encoded_c1_control_does_not_replace_the_preceding_glyph() {
    let mut t = Terminal::new(size(8, 1));
    t.feed(b"A\xc2");
    t.feed(b"\x85\x1b[2b");
    assert_eq!(row(&t, 0), "AAA");
}

#[test]
fn resize_reflows_primary_styles_hard_breaks_and_insertion_position() {
    let mut t = Terminal::new(size(10, 5));
    t.feed(b"\x1b[4;1Hhard\r\n\x1b[32mabcdefghi");
    t.resize(size(5, 5));
    assert_eq!(row(&t, 2), "hard");
    assert_eq!(row(&t, 3), "abcde");
    assert!(t.cell(4, 3).unwrap().flags.contains(Flags::WRAPLINE));
    assert_eq!(row(&t, 4), "fghi");
    assert_eq!(t.cell(0, 4).unwrap().fg, Color::Named(NamedColor::Green));
    assert_eq!(t.cursor(), (4, 4));
    t.feed(b"\x1b[?1049h\x1b[Halt");
    assert!(t.modes().contains(TermMode::ALT_SCREEN));
    assert_eq!(row(&t, 0), "alt");
    t.resize(size(12, 5)); // primary is inactive during growth
    t.feed(b"\x1b[?1049l!");
    assert!(!t.modes().contains(TermMode::ALT_SCREEN));
    assert_eq!(row(&t, 2), "hard");
    assert_eq!(row(&t, 3), "abcdefghi!");
    assert_eq!(t.cell(5, 3).unwrap().fg, Color::Named(NamedColor::Green));
    assert_eq!(t.cursor(), (10, 3));
}

#[test]
fn a_top_line_uses_empty_space_below_it_during_reflow() {
    for alternate in [false, true] {
        let mut t = Terminal::new(size(12, 5));
        t.feed(b"\x1b[1;31mabcdefghij");
        if alternate {
            t.feed(b"\x1b[?1049h\x1b[Halternate\x1b[3;3H\x1b7\x1b[2;1H");
        }
        t.resize(size(6, 5));
        if alternate {
            assert_eq!(row(&t, 0), "altern"); // alternate truncates, not reflows
            assert_eq!(row(&t, 1), "");
            assert_eq!(t.cursor(), (0, 1));
            t.feed(b"\x1b8");
            assert_eq!(t.cursor(), (2, 2)); // actual alternate DECSC survives
            t.feed(b"\x1b[?1049l");
        }
        assert_eq!(row(&t, 0), "abcdef");
        assert_eq!(row(&t, 1), "ghij");
        assert_eq!(t.cursor(), (4, 1));
        let g = t.cell(0, 1).unwrap();
        assert!(g.flags.contains(Flags::BOLD));
        assert_eq!(g.fg, Color::Named(NamedColor::Red));
        t.resize(size(12, 5));
        assert_eq!(row(&t, 0), "abcdefghij");
        assert_eq!(row(&t, 1), "");
        assert_eq!(t.cursor(), (10, 0));
    }
}

#[test]
fn a_cursor_before_a_wrap_does_not_follow_the_wrapped_tail() {
    let mut t = Terminal::new(size(12, 5));
    t.feed(b"abcdefghij\x1b[1;2H\x1b7");
    t.resize(size(6, 5));
    assert_eq!(t.cursor(), (1, 0));
    t.feed(b"\x1b[4;4H\x1b8!");
    assert_eq!(row(&t, 0), "a!cdef");
    assert_eq!(row(&t, 1), "ghij");
}

#[test]
fn overflow_during_reflow_is_not_scrollback() {
    let mut t = Terminal::new(size(8, 3));
    t.feed(b"first\r\nsecond\r\nabcdefg");
    t.resize(size(4, 3));
    assert_eq!([row(&t, 0), row(&t, 1), row(&t, 2)], ["nd", "abcd", "efg"]);
    t.resize(size(8, 6));
    assert_eq!(row(&t, 0), "nd");
    assert_eq!(row(&t, 1), "abcdefg");
    assert_eq!(row(&t, 2), "");
}

#[test]
fn combined_width_growth_and_height_shrink_join_before_cropping() {
    let mut t = Terminal::new(size(6, 4));
    t.feed(b"abcdefghij");
    t.resize(size(12, 1));
    assert_eq!(row(&t, 0), "abcdefghij");
    assert_eq!(t.cursor(), (10, 0));
}

#[test]
fn extreme_aspect_change_preserves_text_relative_cursor_and_attributes() {
    // Both endpoints are small, but the old width times the new height
    // exceeds the legal cell budget. The cursor is inside, not after, text.
    let mut t = Terminal::new(size(32767, 1));
    t.feed(b"\x1b[4mabcdefghij\x1b[1;4H");
    t.resize(size(2, 33));
    for (i, expected) in ["ab", "cd", "ef", "gh", "ij"].into_iter().enumerate() {
        assert_eq!(row(&t, i as u16), expected);
    }
    assert_eq!(t.cursor(), (1, 1));
    assert_eq!(
        t.cell(1, 1).unwrap().flags,
        Flags::UNDERLINE | Flags::WRAPLINE
    );
}

#[test]
fn inserting_a_leading_wide_spacer_reflows_the_cursor_with_its_text() {
    let mut t = Terminal::new(size(12, 5));
    t.feed("abc界e\u{301}".as_bytes());
    t.resize(size(4, 5));
    assert_eq!(row(&t, 0), "abc");
    assert_eq!(row(&t, 1), "界e\u{301}");
    assert_eq!(t.cursor(), (3, 1));
    t.feed(b"!");
    assert_eq!(row(&t, 1), "界e\u{301}!");
    t.resize(size(12, 5));
    assert_eq!(row(&t, 0), "abc界e\u{301}!");
    assert_eq!(t.cursor(), (7, 0));
}

#[test]
fn growing_height_cannot_recover_scrolled_out_content() {
    let mut t = Terminal::new(size(8, 2));
    t.feed(b"old\r\none\r\ntwo\r\nthree");
    t.resize(size(8, 4));
    assert_eq!(
        [row(&t, 0), row(&t, 1), row(&t, 2), row(&t, 3)],
        ["two", "three", "", ""]
    );
}

#[test]
fn modes_and_terminal_generated_replies() {
    let mut t = Terminal::new(size(12, 3));
    let flags = TermMode::BRACKETED_PASTE | TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
    t.feed(b"\x1b[?2004;1000;1006h\x1b[3;4H\x1b[5n\x1b[6n\x1b[18t");
    assert!(t.modes().contains(flags));
    assert_eq!(t.take_replies(), b"\x1b[0n\x1b[3;4R\x1b[8;3;12t");
    assert!(t.take_replies().is_empty());
    t.feed(b"\x1b[?2004;1000;1006l");
    assert!(!t.modes().intersects(flags));
}

#[test]
fn incomplete_controls_never_hide_future_sync_output() {
    let mut t = Terminal::new(size(12, 1));
    t.feed(b"\x1b[?2026hA\x1b[123;\x18B\x1b[?2026lC");
    assert_eq!(row(&t, 0), "ABC");
}

#[test]
fn kitty_capture_is_wire_exact_across_every_cut_and_resynchronizes() {
    let mut t = Terminal::new(size(8, 2));
    let first = b"\x1b_Ga=T;\xff\x00\x07\x1b\\";
    let last = b"\x1b_G\x1b\\";
    let wire = [
        b"A\x1b_nonkitty\x1b\\\x1b_Gaborted\x18\x1b_Gsub\x1a\x1b_Gnew".as_slice(),
        first,
        b"B",
        last,
        b"\x1b_Gincomplete\x1b",
    ]
    .concat();
    for cut in 0..=wire.len() {
        t.feed(&wire[..cut]);
        t.feed(&wire[cut..]);
        assert_eq!(
            t.take_graphics(),
            [first.to_vec(), last.to_vec()],
            "cut at {cut}"
        );
        assert_eq!(row(&t, 0), "AB");
        assert_eq!(t.take_graphics_dropped(), 0);
        t = Terminal::new(size(8, 2));
    }
}

#[test]
fn graphics_limits_drop_only_whole_frames_and_drains_restore_capacity() {
    let mut t = Terminal::new(size(4, 1));
    let max = [b"\x1b_G".as_slice(), &vec![b'x'; 64 * 1024 - 5], b"\x1b\\"].concat();
    for _ in 0..16 {
        t.feed(&max);
    }
    t.feed(b"\x1b_Gsmall\x1b\\");
    assert_eq!(t.take_graphics_dropped(), 1);
    let full = t.take_graphics();
    assert_eq!(full.len(), 16);
    assert!(full.iter().all(|f| f == &max));
    t.feed(&max[..max.len() - 2]);
    t.feed(b"y\x1b\\"); // one byte over the frame limit
    let small = b"\x1b_G\x1b\\";
    t.feed(&small.repeat(257));
    assert_eq!(t.take_graphics_dropped(), 2);
    assert_eq!(t.take_graphics(), vec![small.to_vec(); 256]);
    t.feed(small);
    assert_eq!(t.take_graphics(), [small.to_vec()]);
    assert_eq!(t.take_graphics_dropped(), 0);
}

#[test]
fn reply_limits_never_split_an_escape_sequence() {
    let mut t = Terminal::new(size(4, 1));
    let reply = b"\x1b[1;1R";
    let fit = 64 * 1024 / reply.len();
    t.feed(&b"\x1b[6n".repeat(fit + 1));
    assert_eq!(t.take_replies(), reply.repeat(fit));
    assert_eq!(t.take_replies_dropped(), 1);
    t.feed(b"\x1b[6n");
    assert_eq!(t.take_replies(), reply);
    assert_eq!(t.take_replies_dropped(), 0);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 80,
        rng_seed: RngSeed::Fixed(0xa57_2024),
        max_shrink_iters: 128,
        ..ProptestConfig::default()
    })]

    // Independent oracle: with enough rows, a single soft-wrapped line
    // must read like the original cells rechunked to the new width. The
    // sentinel checks where the *next* write goes, including at a margin.
    #[test]
    fn reflow_preserves_a_logical_line_and_its_next_insertion(
        cells in prop::collection::vec((b'a'..=b'z', any::<bool>()), 0..=48),
        initial in 2u16..=20, intermediate in 2u16..=20, final_width in 2u16..=20,
    ) {
        let mut t = Terminal::new(size(initial, 26));
        for &(byte, bold) in &cells {
            t.feed(if bold { b"\x1b[1m" } else { b"\x1b[22m" });
            t.feed(&[byte]);
        }
        t.resize(size(intermediate, 26));
        t.resize(size(final_width, 26));
        t.feed(b"\x1b[0m!");
        for (i, (byte, bold)) in cells.into_iter().chain([(b'!', false)]).enumerate() {
            let i = i as u16;
            let cell = t.cell(i % final_width, i / final_width).unwrap();
            prop_assert_eq!(cell.c, char::from(byte));
            prop_assert_eq!(cell.flags.contains(Flags::BOLD), bold);
        }
    }

    // Bounded work per case (at most 8 resizes, 768 wire bytes and 200
    // visible cells per snapshot); compare the full model, not just text.
    #[test]
    fn arbitrary_streams_survive_chunking_and_resizes(
        steps in prop::collection::vec((
            prop::collection::vec(any::<u8>(), 0..=96),
            1usize..=13, 2u16..=20, 1u16..=10,
        ), 1..=8),
    ) {
        let mut bulk = Terminal::new(size(12, 5));
        let mut cut = Terminal::new(size(12, 5));
        for (bytes, stride, cols, rows) in steps {
            bulk.feed(&bytes);
            for chunk in bytes.chunks(stride) {
                cut.feed(chunk);
            }
            let target = size(cols, rows);
            bulk.resize(target);
            cut.resize(target);
            prop_assert_eq!(bulk.size(), target);
            prop_assert_eq!(bulk.cursor(), cut.cursor());
            let (x, y) = bulk.cursor();
            prop_assert!(x < cols && y < rows);
            prop_assert_eq!(bulk.modes(), cut.modes());
            for r in 0..rows {
                for c in 0..cols {
                    prop_assert_eq!(bulk.cell(c, r).unwrap(), cut.cell(c, r).unwrap());
                }
            }
            prop_assert_eq!(bulk.take_graphics(), cut.take_graphics());
            prop_assert_eq!(bulk.take_replies(), cut.take_replies());
        }
    }
}
