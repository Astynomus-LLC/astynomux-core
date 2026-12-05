use crate::{Flags, Size, Terminal};

fn retained(t: &Terminal) -> Vec<(u64, String)> {
    (0..t.history_len())
        .map(|i| (t.history_start() + i as u64, t.history_row_text(i).unwrap()))
        .collect()
}

#[test]
fn physical_row_ids_survive_eviction_even_when_text_repeats() {
    let mut t = Terminal::with_history_limit(Size::new(12, 2).unwrap(), 3);
    t.feed(b"dup\r\ndup\r\ndup\r\nx\r\ny");
    let first = retained(&t);
    assert_eq!(
        first,
        [(0, "dup".into()), (1, "dup".into()), (2, "dup".into())]
    );
    t.scroll_up(1);
    t.feed(b"\x1b[?1049h\x1b[Halternate\x1b[?1049l!");
    assert_eq!(retained(&t), first);
    t.feed(b"\r\nz");
    assert_eq!(
        retained(&t),
        [(1, "dup".into()), (2, "dup".into()), (3, "x".into())]
    );
    t.feed(b"\x1b[3J\r\na\r\nb");
    let replaced = retained(&t);
    assert_eq!(replaced, [(4, "y!".into()), (5, "z".into())]);
    t.resize(Size::new(10, 2).unwrap());
    assert!(t.history_start() >= 6, "reflow reused prior physical IDs");
    assert_eq!(t.history_row_text(1).as_deref(), Some("z"));
    t.feed(b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6");
    assert_eq!(t.history_row_text(0).as_deref(), Some("2"));
    assert_eq!(t.history_row_text(2).as_deref(), Some("4"));
    assert!(
        t.history_start() >= 8,
        "a batch evicting the entire ring reused IDs"
    );
}

#[test]
fn overwriting_a_wrapped_wide_glyph_invalidates_its_historical_spacer() {
    let mut t = Terminal::with_history_limit(Size::new(4, 2).unwrap(), 3);
    t.feed("abc界\r\nnext".as_bytes());
    assert_eq!(t.history_len(), 1);
    assert!(
        t.history_cell(3, 0)
            .unwrap()
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER)
    );
    let old = t.history_start();
    t.feed(b"\x1b[Hx");
    assert!(
        !t.history_cell(3, 0)
            .unwrap()
            .flags
            .contains(Flags::LEADING_WIDE_CHAR_SPACER)
    );
    assert!(t.history_start() > old);
}
