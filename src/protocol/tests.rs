use super::*;
use crate::{Size, Terminal};
use serde_json::json;
use tokio::io::BufReader;

#[tokio::test]
async fn fragmented_and_adjacent_records_check_version_before_dispatch() {
    let bytes =
        b"{\"type\":\"future_command\",\"name\":{},\"version\":{\"major\":2,\"minor\":37}}\n";
    let e = read_request(&mut BufReader::with_capacity(3, bytes.as_slice()))
        .await
        .unwrap_err();
    assert_eq!(e.code, "unsupported_version");
    assert!(e.to_string().contains("2.37"));
    assert!(
        e.to_string()
            .contains(&format!("expected {}.{}", VERSION.major, VERSION.minor))
    );

    let lines = b"{\"version\":{\"major\":1,\"minor\":42},\"type\":\"list\",\"new_field\":{}}\r\n{\"type\":\"kill\",\"session\":9,\"version\":{\"major\":1,\"minor\":0}}\n";
    let mut reader = BufReader::with_capacity(7, lines.as_slice());
    assert!(matches!(
        read_request(&mut reader).await.unwrap(),
        Some(Request::List)
    ));
    assert!(matches!(
        read_request(&mut reader).await.unwrap(),
        Some(Request::Kill { session: 9 })
    ));
    assert!(read_request(&mut reader).await.unwrap().is_none());
}

#[tokio::test]
async fn reply_versions_belong_to_individual_records() {
    let lines = b"{\"type\":\"subscribed\",\"states\":[],\"version\":{\"major\":1,\"minor\":42}}\n{\"version\":{\"major\":1,\"minor\":0},\"type\":\"ended\"}\n";
    let mut reader = BufReader::with_capacity(7, lines.as_slice());
    assert!(matches!(
        read_versioned_reply(&mut reader).await.unwrap(),
        Some((
            Version {
                major: 1,
                minor: 42
            },
            Reply::Subscribed { .. }
        ))
    ));
    assert!(matches!(
        read_versioned_reply(&mut reader).await.unwrap(),
        Some((Version { major: 1, minor: 0 }, Reply::Ended))
    ));
    assert!(read_versioned_reply(&mut reader).await.unwrap().is_none());
}

#[tokio::test]
async fn valid_json_at_eof_is_not_a_complete_record_and_unknown_types_are_not_accepted() {
    for line in [
        &b"{\"version\":{\"major\":1,\"minor\":0},\"type\":\"list\"}"[..],
        b"{\"version\":{\"major\":1,\"minor\":0},\"type\":\"undefined\"}\n",
        b"{\"version\":{\"major\":1,\"minor\":0},\"type\":\"list\",\"extra\":\"\xff\"}\n",
        b"{\"type\":\"list\"}\n",
        b"\n",
    ] {
        assert_eq!(
            read_request(&mut &*line).await.unwrap_err().code,
            "invalid_message"
        );
    }
}

#[tokio::test]
async fn overlong_requests_fail_without_waiting_for_lf() {
    let mut line = Vec::from(&b"{\"version\":{\"major\":1,\"minor\":0},\"type\":\"list\"}"[..]);
    line.resize(MAX_REQUEST_BYTES, b' ');
    line.push(b'\n');
    assert!(matches!(
        read_request(&mut BufReader::new(line.as_slice()))
            .await
            .unwrap(),
        Some(Request::List)
    ));
    line[MAX_REQUEST_BYTES] = b' ';
    assert_eq!(
        read_request(&mut BufReader::new(line.as_slice()))
            .await
            .unwrap_err()
            .code,
        "message_too_large"
    );
    let mut sent = Vec::new();
    let oversized = Request::Create {
        name: "oversized".into(),
        repo: None,
        adapter: None,
        tsp: false,
        command: vec!["x".repeat(MAX_REQUEST_BYTES)],
        cols: 80,
        rows: 24,
    };
    assert!(write_request(&mut sent, &oversized).await.is_err());
    assert!(sent.is_empty());
}

#[test]
fn logical_keys_use_the_childs_modes_but_text_and_bytes_are_literal() {
    assert_eq!(
        Input::Key { key: Key::Left }.into_bytes(|| TermMode::APP_CURSOR),
        b"\x1bOD"
    );
    assert_eq!(
        Input::Key { key: Key::Left }.into_bytes(TermMode::empty),
        b"\x1b[D"
    );
    assert_eq!(
        Input::Key { key: Key::Enter }.into_bytes(TermMode::empty),
        b"\r"
    );
    assert_eq!(
        Input::Text {
            text: "界\n".into()
        }
        .into_bytes(|| TermMode::BRACKETED_PASTE),
        "界\n".as_bytes()
    );
    assert_eq!(
        Input::Bytes {
            bytes: vec![0, 255]
        }
        .into_bytes(TermMode::empty),
        [0, 255]
    );
}

#[tokio::test]
async fn physical_cells_survive_wire_and_safe_ansi_rendering() {
    let size = Size::new(4, 3).unwrap();
    let mut term = Terminal::new(size);
    term.feed(b"\x1b[?1h\x1b[?25l\x1b[?2004h");
    term.feed("abc\x1b[1;38;5;125;48;2;1;2;3m界\u{301}\x1b[0mx".as_bytes());
    let reply = Reply::Frame {
        frame: Frame::capture(&term, 3, 4, 9, None),
    };
    let mut line = Vec::new();
    write_reply(&mut line, &reply).await.unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&line).unwrap();
    assert_eq!(wire["version"], json!({"major":1,"minor":0}));
    assert_eq!(wire["type"], "frame");
    assert_eq!(wire["frame"]["screen"][1]["chars"], "界 x");
    assert_eq!(
        wire["frame"]["screen"][1]["marks"],
        json!([{"col":0,"text":"\u{301}"}])
    );
    let Some(Reply::Frame { frame }) = read_reply(&mut line.as_slice()).await.unwrap() else {
        panic!("not a frame")
    };
    let [a, b, _] = &frame.screen[..] else {
        panic!("wrong height")
    };
    assert!(a.wrapped);
    assert!(frame.application_cursor && frame.bracketed_paste && !frame.cursor_visible);
    assert_eq!(frame.cursor, (3, 1));
    assert_eq!(a.text(), "abc");
    assert_eq!(b.text(), "界\u{301}x");
    assert_eq!(a.styles.last().unwrap().style.flags & 1024, 1024);
    assert_eq!(b.styles[0].style.flags, 32 | 2);
    assert_eq!(b.styles[0].style.fg, Some(Paint::Indexed(125)));
    assert_eq!(b.styles[0].style.bg, Some(Paint::Rgb([1, 2, 3])));
    let mut painted = Vec::new();
    b.write_ansi(&mut painted, size.cols()).unwrap();
    let mut view = Terminal::new(size);
    view.feed(&painted);
    assert_eq!(view.row_text(0).as_deref(), Some("界\u{301}x"));
    assert_eq!(view.cell(0, 0), term.cell(0, 1));
    assert_eq!(view.cell(2, 0), term.cell(2, 1));
}

#[test]
fn untrusted_grid_text_and_link_metadata_never_execute_host_controls() {
    let row: Row = serde_json::from_value(json!({
        "chars":"\u{1b}]52;c;PAYLOAD\u{7}\tX", "marks":[{"col":0,"text":"\u{9b}\r"}],
        "links":[{"start":0,"end":1,"id":"id","uri":"file:///secret\u{1b}\\"}]
    }))
    .unwrap();
    let mut painted = Vec::new();
    row.write_ansi(&mut painted, 80).unwrap();
    let text = std::str::from_utf8(&painted)
        .unwrap()
        .strip_prefix("\x1b[0m")
        .unwrap();
    assert!(!text.chars().any(char::is_control));
    assert!(!text.contains("secret"));
    assert!(text.ends_with(" X"));
}

#[test]
fn history_splices_survive_a_skipped_revision_clear_and_reflow() {
    let mut term = Terminal::with_scrollback(Size::new(6, 2).unwrap());
    term.feed(b"one\r\ntwo\r\nthree");
    let first = Frame::capture(&term, 1, 2, 1, None);
    assert_eq!(first.history_from, first.history_start);
    assert_eq!(texts(&first.history), ["one"]);
    let previous = first.history_from + first.history.len() as u64;
    term.feed(b"\r\nfour");
    term.feed(b"\r\nfive");
    let next = Frame::capture(&term, 1, 2, 3, Some(previous));
    assert_eq!(next.history_start, first.history_start);
    assert_eq!(next.history_from, previous);
    assert_eq!(texts(&next.history), ["two", "three"]);
    assert_eq!(texts(&next.screen), ["four", "five"]);
    let prev_end = next.history_from + next.history.len() as u64;
    term.feed(b"\x1b[3J\r\nsix");
    let cleared = Frame::capture(&term, 1, 2, 4, Some(prev_end));
    assert!(cleared.history_start >= prev_end);
    assert_eq!(texts(&cleared.history), ["four"]);
    term.resize(Size::new(4, 2).unwrap());
    let resized = Frame::capture(&term, 1, 2, 5, Some(cleared.history_from + 1));
    assert_eq!(resized.history_from, resized.history_start);
    assert_eq!(resized.history.len(), term.history_len());
    for (i, row) in resized.history.iter().enumerate() {
        assert_eq!(Some(row.text()), term.history_row_text(i));
    }
}

#[test]
fn styled_trailing_blanks_keep_their_columns_colors_and_inert_links() {
    let size = Size::new(10, 3).unwrap();
    let mut term = Terminal::new(size);
    term.feed(b"a\x1b]8;id=inspect;https://example.invalid/\x1b\\\x1b[4:3;58;2;7;8;9;44m  \x1b]8;;\x1b\\\x1b[0m");
    let frame = Frame::capture(&term, 1, 2, 0, None);
    let row = &frame.screen[0];
    assert_eq!(row.text(), "a");
    let [link] = &row.links[..] else {
        panic!("expected one link run")
    };
    assert_eq!(
        (link.start, link.end, link.id.as_str(), link.uri.as_str()),
        (1, 3, "inspect", "https://example.invalid/")
    );
    let [run] = &row.styles[..] else {
        panic!("expected one style run")
    };
    assert_eq!((run.start, run.end, run.style.flags), (1, 3, 4096));
    assert_eq!(run.style.underline, Some(Paint::Rgb([7, 8, 9])));
    let mut output = Vec::new();
    row.write_ansi(&mut output, size.cols()).unwrap();
    let mut painted = Terminal::new(size);
    painted.feed(&output);
    for col in 1..3 {
        let actual = painted.cell(col, 0).unwrap();
        let source = term.cell(col, 0).unwrap();
        assert_eq!(actual.underline_color(), source.underline_color());
        assert_eq!(actual.bg, source.bg);
        assert_eq!(actual.flags, source.flags);
        assert!(actual.hyperlink().is_none());
    }
}

fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter().map(Row::text).collect()
}

#[tokio::test]
async fn attachments_share_a_cut_but_never_share_an_image_delivery_cursor() {
    let mut term = Terminal::new(Size::new(24, 8).unwrap());
    term.feed(b"\x1b[3;5H\x1b_Ga=T,f=24,s=1,v=1,i=77,C=1,q=2;/wAA\x1b\\\x1b[>3u");
    let mut viewer = FrameCursor::new(true);
    let first = viewer.capture(&term, 1, 2, 7);
    let mut line = Vec::new();
    write_reply(&mut line, &Reply::Frame { frame: first })
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&line).unwrap();
    assert_eq!(json["version"], json!({"major":1,"minor":4}));
    assert_eq!(json["frame"]["keyboard_flags"], 3);
    assert_eq!(json["frame"]["images"][0]["rgba"], "/wAA/w==");
    let Some(Reply::Frame { frame }) = read_reply(&mut line.as_slice()).await.unwrap() else {
        panic!("expected raster frame")
    };
    let [image] = frame.images.as_slice() else {
        panic!("missing image")
    };
    let [p] = frame.placements.as_slice() else {
        panic!("missing placement")
    };
    assert_eq!((p.image, p.col, p.row), (image.id, 4, 2));
    assert_eq!(
        (image.width, image.height, &*image.rgba),
        (1, 1, &[255, 0, 0, 255][..])
    );

    // A coalesced move has all current placements, not another pixel transfer.
    term.feed(b"\x1b[4;6H\x1b_Ga=p,i=77,p=2,C=1,q=2\x1b\\more text");
    let moved = viewer.capture(&term, 1, 2, 15);
    assert_eq!(moved.placements.len(), 2);
    assert!(moved.images.is_empty());
    let independent = FrameCursor::new(true).capture(&term, 1, 2, 15);
    assert_eq!(independent.images, frame.images);
    assert_eq!(independent.placements, moved.placements);
    let cli = FrameCursor::new(false).capture(&term, 1, 2, 15);
    assert!(cli.placements.is_empty() && cli.images.is_empty());
    assert_eq!(cli.screen, moved.screen);

    term.feed(b"\x1b_Ga=d,d=i,i=77,q=2\x1b\\");
    assert!(viewer.capture(&term, 1, 2, 16).placements.is_empty());
    term.feed(b"\x1b_Ga=p,i=77,C=1,q=2\x1b\\");
    assert_eq!(viewer.capture(&term, 1, 2, 17).images, frame.images);
}
