use serde_json::{Value, json};

use super::{Size, Terminal, TerminalSnapshot};
use crate::{Color, Flags, MouseButton, TermMode};

fn persisted(t: &Terminal) -> TerminalSnapshot {
    serde_json::from_slice(&serde_json::to_vec(&t.snapshot()).unwrap()).unwrap()
}

#[test]
fn restores_styled_linked_history_pending_cursor_and_input_modes() {
    let size = Size::new(4, 2).unwrap();
    let mut t = Terminal::with_scrollback(size);
    t.feed(b"\x1b[?1h\x1b[?25l\x1b[?2004h\x1b[?1002h\x1b[?1006h");
    t.feed(b"abc\x1b]8;id=mark;https://example.invalid/grid\x1b\\");
    t.feed("\x1b[1;4:3;38;5;125;48;2;1;2;3;58;2;7;8;9m界\u{301}xy".as_bytes());
    t.feed(b"\x1b]8;;\x1b\\\x1b[0m\r\n1234\r\nlast");
    t.scroll_up(2);

    let mut r = Terminal::restore(persisted(&t), size, 8).unwrap();
    assert_eq!(r.scroll_offset(), 0);
    assert_eq!(r.history_start(), t.history_start());
    assert_eq!(r.history_row_text(1).as_deref(), Some("界\u{301}xy"));
    assert!(
        r.history_cell(3, 0)
            .unwrap()
            .flags
            .contains(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER)
    );
    let wide = r.history_cell(0, 1).unwrap();
    assert_eq!(Some(wide), t.history_cell(0, 1));
    assert!(
        wide.flags
            .contains(Flags::WIDE_CHAR | Flags::BOLD | Flags::UNDERCURL)
    );
    assert_eq!(wide.fg, Color::Indexed(125));
    assert_eq!(
        wide.hyperlink().unwrap().uri(),
        "https://example.invalid/grid"
    );
    assert!(
        r.history_cell(1, 1)
            .unwrap()
            .flags
            .contains(Flags::WIDE_CHAR_SPACER)
    );
    assert_eq!(r.row_text(1).as_deref(), Some("last"));
    assert_eq!(r.cursor(), (3, 1));
    assert!(!r.modes().contains(TermMode::SHOW_CURSOR));
    assert!(
        r.modes()
            .contains(TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE)
    );
    assert_eq!(
        r.mouse_button(MouseButton::Left, true, 1, 0).unwrap(),
        b"\x1b[<0;2;1M"
    );
    r.feed(b"!"); // Wrap pending at the margin; not an overwrite at column 3.
    assert_eq!(r.row_text(0).as_deref(), Some("last"));
    assert_eq!(r.row_text(1).as_deref(), Some("!"));
}

#[test]
fn alternate_truncates_while_hidden_primary_reflows_with_or_without_history() {
    let size = Size::new(12, 5).unwrap();
    for cap in [0, 3] {
        let mut original = Terminal::with_history_limit(size, cap);
        original.feed(b"abcdefghij\x1b[?1049h\x1b[Halternate\x1b[3;3H\x1b7\x1b[2;1H");
        let mut restored = Terminal::restore(persisted(&original), size, cap).unwrap();
        assert_eq!(restored.snapshot(), original.snapshot());
        let narrow = Size::new(6, 5).unwrap();
        restored.resize(narrow);
        assert_eq!(restored.row_text(0).as_deref(), Some("altern"));
        assert_eq!(restored.row_text(1).as_deref(), Some(""));
        restored.feed(b"\x1b8");
        assert_eq!(restored.cursor(), (2, 2));
        restored.feed(b"\x1b[?1049l");
        assert_eq!(restored.row_text(0).as_deref(), Some("abcdef"));
        assert_eq!(restored.row_text(1).as_deref(), Some("ghij"));
        assert_eq!(restored.cursor(), (4, 1));
    }
}

#[test]
fn smaller_configured_cap_preserves_ids_of_surviving_rows_and_next_append() {
    let size = Size::new(5, 1).unwrap();
    let mut t = Terminal::with_history_limit(size, 3);
    t.feed(b"a\r\nb\r\nc\r\nd");
    t.feed(b"\r\ne");
    let end = t.history_start() + t.history_len() as u64;
    let mut trimmed = Terminal::restore(persisted(&t), size, 1).unwrap();
    assert_eq!(trimmed.history_start(), end - 1);
    assert_eq!(trimmed.history_len(), 1);
    assert_eq!(trimmed.history_row_text(0).as_deref(), Some("d"));
    trimmed.feed(b"\r\nf");
    assert_eq!(trimmed.history_start(), end);
    assert_eq!(trimmed.history_row_text(0).as_deref(), Some("e"));
    let empty = Terminal::restore(persisted(&t), size, 0).unwrap();
    assert_eq!(empty.history_len(), 0);
    assert_eq!(empty.history_start(), end);
}

#[test]
fn rejects_inconsistent_geometry_row_metadata_and_unusable_ids() {
    let size = Size::new(4, 2).unwrap();
    let mut t = Terminal::with_scrollback(size);
    t.feed(b"old\r\nmid\r\nnew");
    let valid = serde_json::to_value(t.snapshot()).unwrap();
    for (path, value) in [
        ("/cols", json!(5)),
        ("/primary/cursor/col", json!(4)),
        ("/primary/saved_cursor/row", json!(2)),
        ("/primary/screen", json!([{}])),
        ("/primary/screen/0", json!({"chars":"abcde"})),
        ("/primary/screen/0", json!({"marks":[{"col":4,"text":"́"}]})),
        (
            "/primary/screen/0",
            json!({"wrapped":true,"wrap_columns":[2,1]}),
        ),
        (
            "/primary/screen/0",
            json!({"styles":[{"start":0,"end":3},{"start":2,"end":4}]}),
        ),
        (
            "/primary/screen/0",
            json!({"styles":[{"start":0,"end":1,"flags":16}]}),
        ),
        (
            "/primary/screen/0",
            json!({"styles":[{"start":0,"end":1,"fg":{"named":44}}]}),
        ),
        (
            "/history/0",
            json!({"links":[{"start":1,"end":6,"id":"x","uri":"uri"}]}),
        ),
        ("/history_start", json!(u64::MAX)),
        ("/history_start", json!(u64::MAX - 10)),
        ("/modes", json!([1000, 1002])),
        ("/modes", json!([1049])),
    ] {
        let mut bad: Value = valid.clone();
        *bad.pointer_mut(path).unwrap() = value;
        // Even history that would be dropped by the cap must be valid.
        let decoded = serde_json::from_value(bad).unwrap();
        assert!(
            Terminal::restore(decoded, size, 0).is_err(),
            "accepted {path}"
        );
    }
}

#[test]
fn alternate_retains_displaced_soft_wrap_and_primary_history() {
    let mut t = Terminal::with_scrollback(Size::new(4, 2).unwrap());
    t.feed(b"old\r\nline\r\np");
    t.feed(b"\x1b[?1049h\x1b[Habcde");
    let wide = Size::new(8, 2).unwrap();
    t.resize(wide); // no alt reflow; old margin is now an interior column
    let restored = Terminal::restore(persisted(&t), wide, 10).unwrap();
    assert!(restored.cell(3, 0).unwrap().flags.contains(Flags::WRAPLINE));
    assert!(!restored.cell(7, 0).unwrap().flags.contains(Flags::WRAPLINE));
    assert_eq!(restored.history_row_text(0).as_deref(), Some("old"));
    assert_eq!(restored.history_start(), t.history_start());
    assert_eq!(restored.row_text(1).as_deref(), Some("e"));
}

#[test]
fn control_looking_cells_are_data_not_parser_input() {
    let size = Size::new(8, 1).unwrap();
    let t = Terminal::new(size);
    let mut snapshot = t.snapshot();
    snapshot.primary.screen[0].row.chars = "\x1b[6n".into();
    let mut restored = Terminal::restore(snapshot, size, 0).unwrap();
    assert_eq!(restored.row_text(0).as_deref(), Some("\x1b[6n"));
    assert!(restored.take_replies().is_empty());
    assert_eq!(restored.cursor(), (0, 0));
}
