use std::sync::Arc;

use astynomux_core::protocol::Frame;
use astynomux_core::{Size, Terminal};

const PUT: &[u8] = b"\x1b_Ga=T,f=32,s=1,v=1,i=7,C=1;/wAA/w==\x1b\\";
// A 1x2 red/blue raster drawn at exactly 16x32 virtual pixels.
const TALL: &[u8] = b"\x1b_Ga=T,f=32,s=1,v=2,i=8,c=2,r=2,C=1;/wAA/wAA//8=\x1b\\";

fn size(cols: u16, rows: u16) -> Size {
    Size::new(cols, rows).unwrap()
}
fn frame(t: &Terminal) -> Frame {
    Frame::capture(t, 1, 1, 1, None)
}

#[test]
fn fragmented_apc_is_anchored_at_st_and_replies_are_in_vt_order() {
    let wire = [
        b"\x1b[2;4H\x1b[>1u\x1b[?u".as_slice(),
        PUT,
        b"\x1b[c\x1b[14t\x1b[16t\x1b[H!",
    ]
    .concat();
    for split in 0..=wire.len() {
        let mut t = Terminal::new(size(10, 4));
        t.feed(&wire[..split]);
        t.feed(&wire[split..]);
        assert_eq!(
            t.take_replies(),
            b"\x1b[?1u\x1b_Gi=7;OK\x1b\\\x1b[?6c\x1b[4;64;80t\x1b[6;16;8t",
            "split {split}"
        );
        let snapshot = frame(&t);
        assert_eq!(snapshot.keyboard_flags, 1);
        let [p] = snapshot.placements.as_slice() else {
            panic!("missing placement at {split}")
        };
        assert_eq!((p.col, p.row, p.cols, p.rows), (3, 1, 1, 1));
        assert_eq!(snapshot.images[0].rgba, [255, 0, 0, 255]);
        assert_eq!(t.cursor(), (1, 0));
        assert_eq!(t.take_graphics(), [PUT]);
    }
}

#[test]
fn a_full_passive_capture_queue_does_not_discard_rasters_or_redraw_state() {
    let mut t = Terminal::new(size(8, 2));
    t.feed(&b"\x1b_Ga=d,q=2\x1b\\".repeat(256));
    for byte in PUT {
        t.feed(std::slice::from_ref(byte));
    }
    let first = frame(&t);
    assert_eq!(t.take_graphics_dropped(), 1);
    t.feed(b"\x1b[Habc\x1b[2K"); // Other text erasures do not erase graphics.
    let second = frame(&t);
    assert_eq!(first.placements, second.placements);
    assert!(Arc::ptr_eq(&first.images[0], &second.images[0]));
    t.feed(b"\x1b[2J");
    assert!(frame(&t).placements.is_empty());
}

#[test]
fn scroll_clips_only_the_lost_pixels_and_keeps_retained_history() {
    for history in [false, true] {
        let mut t = if history {
            Terminal::with_scrollback(size(6, 2))
        } else {
            Terminal::new(size(6, 2))
        };
        t.feed(TALL);
        t.feed(b"\x1b[2;1H\n");
        let visible = frame(&t);
        let p = &visible.placements[0];
        if history {
            assert_eq!((p.row, p.rows, p.source), (-1, 2, [0, 0, 1, 2]));
            t.feed(b"\x1b[3J");
        }
        let clipped = frame(&t);
        let p = &clipped.placements[0];
        assert_eq!(
            (p.row, p.rows, p.source, p.destination),
            (0, 1, [0, 1, 1, 1], [0, 0, 16, 16])
        );
        t.feed(b"\n");
        if history {
            t.feed(b"\x1b[3J");
        }
        assert!(frame(&t).placements.is_empty());
    }
}

#[test]
fn clear_screen_removes_placements_in_history_and_on_screen() {
    let mut t = Terminal::with_scrollback(size(8, 2));
    t.feed(PUT);
    t.feed(b"\x1b[2;1H\n");
    t.feed(TALL);
    let before = frame(&t);
    assert_eq!(
        before.placements.iter().map(|p| p.row).collect::<Vec<_>>(),
        [-1, 1]
    );
    t.feed(b"\x1b[2J");
    let clear = frame(&t);
    assert!(clear.placements.is_empty() && clear.images.is_empty());
    // Named resources are still addressable by the application, but only an
    // explicit new placement can make one appear in a later frame.
    t.feed(b"\x1b[H\x1b_Ga=p,i=7,C=1\x1b\\");
    assert_eq!(frame(&t).placements[0].row, 0);
}

#[test]
fn scroll_margins_preserve_fixed_rows_and_crop_a_placement_at_the_margin() {
    let mut t = Terminal::with_scrollback(size(6, 5));
    t.feed(PUT); // Header row.
    t.feed(b"\x1b[2;1H");
    t.feed(TALL);
    t.feed(b"\x1b[2;4r\x1b[4;1H\n");
    let f = frame(&t);
    assert_eq!(t.history_len(), 0);
    let [head, inside] = f.placements.as_slice() else {
        panic!("missing region graphics")
    };
    assert_eq!(head.row, 0);
    assert_eq!(
        (inside.row, inside.rows, inside.source),
        (1, 1, [0, 1, 1, 1])
    );
    t.feed(b"\x1b[2;1H\x1bM");
    assert_eq!(frame(&t).placements[1].row, 2);
}

#[test]
fn alternate_images_and_primary_history_never_cover_the_wrong_screen() {
    let mut t = Terminal::with_scrollback(size(6, 2));
    t.feed(TALL);
    t.feed(b"\x1b[2;1H\n\x1b[?1049h\x1b[H");
    t.feed(PUT);
    let f = frame(&t);
    let [history, active] = f.placements.as_slice() else {
        panic!("wrong alternate projection")
    };
    assert_eq!(
        (history.row, history.rows, history.source),
        (-1, 1, [0, 0, 1, 1])
    );
    assert_eq!(active.row, 0);
    t.feed(b"\x1b[?1049l");
    let primary = frame(&t);
    assert_eq!(primary.placements.len(), 1);
    assert_eq!(
        (primary.placements[0].row, primary.placements[0].rows),
        (-1, 2)
    );
    t.feed(b"\x1b[?1049h");
    let again = frame(&t);
    assert_eq!(again.placements, [history.clone()]);
    t.feed(b"\x1bc");
    assert!(frame(&t).placements.is_empty());
    t.feed(PUT);
    assert!(frame(&t).placements[0].image > active.image);
}

#[test]
fn placement_anchor_reflows_with_its_glyph_even_on_an_inactive_primary() {
    let mut t = Terminal::with_scrollback(size(8, 4));
    t.feed(b"abcde");
    t.feed(PUT);
    t.feed(b"fgh\x1b[?1049h");
    t.resize(size(4, 4));
    t.feed(b"\x1b[?1049l");
    let f = frame(&t);
    let p = &f.placements[0];
    assert_eq!((p.col, p.row), (1, 1));
    assert_eq!(t.cell(p.col, p.row as u16).unwrap().c, 'f');
}

#[test]
fn keyboard_negotiation_has_independent_bounded_stacks_and_reports_live_flags() {
    let mut t = Terminal::new(size(8, 2));
    // Replace the base; push, union, subtract; an unmatched pop resets.
    t.feed(b"\x1b[=8u\x1b[>1u\x1b[=6;2u\x1b[=2;3u\x1b[?u\x1b[<u\x1b[?u");
    assert_eq!(t.take_replies(), b"\x1b[?5u\x1b[?8u");
    t.feed(b"\x1b[?1049h\x1b[?u\x1b[>3u");
    assert_eq!(frame(&t).keyboard_flags, 3);
    t.feed(b"\x1b[?1049l\x1b[?u\x1b[?1049h\x1b[?u");
    assert_eq!(t.take_replies(), b"\x1b[?0u\x1b[?8u\x1b[?3u");
    t.feed(&b"\x1b[>16u".repeat(4100));
    t.feed(b"\x1b[?u\x1b[<4099u\x1b[?u\x1bc\x1b[?u\x1b[?1049h\x1b[?u");
    assert_eq!(t.take_replies(), b"\x1b[?16u\x1b[?0u\x1b[?0u\x1b[?0u");
}

#[test]
fn default_cursor_policy_scrolls_to_fit_and_precedes_the_next_vt_action() {
    let mut t = Terminal::with_scrollback(size(6, 3));
    t.feed(b"\x1b[3;3H\x1b_Ga=T,f=32,s=1,v=1,c=2,r=2;/wAA/w==\x1b\\\x1b[6nX");
    assert_eq!(t.take_replies(), b"\x1b[3;5R");
    let f = frame(&t);
    let p = &f.placements[0];
    assert_eq!((p.col, p.row, p.cols, p.rows), (2, 1, 2, 2));
    assert_eq!(t.cell(4, 2).unwrap().c, 'X');
}

#[test]
fn cancelling_a_fragment_cannot_complete_a_stale_upload() {
    let mut t = Terminal::new(size(6, 3));
    t.feed(b"\x1b_Ga=T,f=32,s=1,v=1,m=1;/wAA\x1b\\");
    t.feed(b"\x1b_Gm=0;\x18\x1b_Gm=0;/w==\x1b\\");
    assert!(frame(&t).placements.is_empty());
    t.feed(PUT);
    assert_eq!(frame(&t).images[0].rgba, [255, 0, 0, 255]);
}
