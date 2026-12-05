use super::*;
use serde_json::json;

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Bytes(Vec<u8>),
    Message(Framing, u8, Vec<u8>),
    Lost,
}

impl Seen {
    fn bytes(bytes: &[u8]) -> Self {
        Self::Bytes(bytes.to_vec())
    }

    fn message(framing: Framing, verb: u8, body: &str) -> Self {
        Self::Message(framing, verb, body.as_bytes().to_vec())
    }
}

#[derive(Default)]
struct Stream {
    decoder: Decoder,
    seen: Vec<Seen>,
}

impl Stream {
    fn write(&mut self, bytes: &[u8]) {
        self.decoder.feed(bytes, |part| match part {
            Part::Lost => self.seen.push(Seen::Lost),
            Part::Message {
                framing,
                verb,
                body,
            } => self.seen.push(Seen::Message(framing, verb, body)),
            Part::Bytes(bytes) => {
                if let Some(Seen::Bytes(prev)) = self.seen.last_mut() {
                    prev.extend_from_slice(bytes);
                } else {
                    self.seen.push(Seen::bytes(bytes));
                }
            }
        });
    }
}

fn seams(bytes: &[u8], expected: &[Seen]) {
    for split in 0..=bytes.len() {
        let mut stream = Stream::default();
        stream.write(&bytes[..split]);
        stream.write(&bytes[split..]);
        assert_eq!(stream.seen, expected, "split {split}");
    }
    let mut stream = Stream::default();
    for byte in bytes.chunks(1) {
        stream.write(byte);
    }
    assert_eq!(stream.seen, expected, "one byte per read");
}

#[test]
fn queries_precede_da_and_adjacent_frames() {
    use Framing::{Apc, Osc};
    let bytes = "行🌲\x1b_tsp;q;{\"app\":\"omp\"}\x1b\\\x1b[c\x1b]877;tsp;o;{}\x07\x1b]877;tsp;f;{\"t\":\"λ;🌲\"}\x1b\\\x1b_tsp;x;{}\x1b\\done";
    seams(
        bytes.as_bytes(),
        &[
            Seen::bytes("行🌲".as_bytes()),
            Seen::message(Apc, b'q', r#"{"app":"omp"}"#),
            Seen::bytes(b"\x1b[c"),
            Seen::message(Osc, b'o', "{}"),
            Seen::message(Osc, b'f', r#"{"t":"λ;🌲"}"#),
            Seen::message(Apc, b'x', "{}"),
            Seen::bytes(b"done"),
        ],
    );
}

#[test]
fn foreign_strings_utf8_and_quoted_tmux_st_are_opaque() {
    // U+041D contains a 9D continuation byte, not an OSC. C2 9C inside OSC
    // is a character, not ST. A raw 9D outside UTF-8 *does* start an OSC.
    let vt = b"text\x1b[38;2;0;1;2m\xd0\x9d\x1b[?1;2c\x1b[5 q\
        \x1b]877;tspX;\xc2\x9c\x1b_tsp;q;{}\x07\
        \x1b_Ga=T;\x07\x1b_tsp;q;{}\x1b\\\
        \x1bPmisc;\x1b]877;tsp;o;{}\x07\x1b\\\
        \x1bPtmux;\x1b\x1b_tsp;f;{}\x1b\x1b\\\x1b\x1b_tsp;q;{}\x1b\x1b\\\x1b\\\
        \x1b^opaque\x1b_tsp;q;{}\x1b\\\x1bXopaque\x18\
        \x9dname\x1b_tsp;q;{}\x9c\x1b_\x1a\x1b]8;;link\x1b\\OK\xff\xd0\x90";
    let mut wire = vt.to_vec();
    wire.extend_from_slice(b"\x1b_tsp;q;{}\x1b\\");
    seams(
        &wire,
        &[Seen::bytes(vt), Seen::message(Framing::Apc, b'q', "{}")],
    );
}

#[test]
fn interleaved_chunks_join_in_completion_order() {
    let wire = "\x1b_tsp;f;v=yes;c=0;m=1;{\"text\":\"\x1b\\\
        \x1b]877;tsp;o;c=1;m=1;{\"id\":\x07ordinary\
        \x1b_tsp;f;c=0;m=1;🌲;\x1b\\\
        \x1b]877;tsp;o;c=1;\"a\"}\x1b\\\
        \x1b_tsp;f;c=0;z\"}\x1b\\";
    seams(
        wire.as_bytes(),
        &[
            Seen::bytes(b"ordinary"),
            Seen::message(Framing::Osc, b'o', r#"{"id":"a"}"#),
            Seen::message(Framing::Apc, b'f', r#"{"text":"🌲;z"}"#),
        ],
    );
}

#[test]
fn broken_strings_recover_without_leaking_payloads() {
    let wire = b"\x1b_tsp;f;broken\x07tail\x1b\\A\
        \x1b]877;tsp;o;broken\x18B\x1b_tsp;f;broken\x1aC\
        \x1b_tsp;f;torn\x1b[c\
        \x1b_tsp;q;m=1;{}\x1b\\\x1b_tsp;x;\xff\x1b\\\
        \x1b_tsp;f;\x1b_tsp;q;{}\x1b\\";
    seams(
        wire,
        &[
            Seen::Lost,
            Seen::bytes(b"A"),
            Seen::Lost,
            Seen::bytes(b"B"),
            Seen::Lost,
            Seen::bytes(b"C"),
            Seen::Lost,
            Seen::bytes(b"\x1b[c"),
            Seen::Lost,
            Seen::Lost,
            Seen::Lost,
            Seen::message(Framing::Apc, b'q', "{}"),
        ],
    );
}

#[test]
fn blobs_palettes_echoes_and_unknown_verbs_are_not_collected() {
    let payload = [b'A'; 32 * 1024];
    for verb in ["b", "t", "e", "r", "future", "z"] {
        let mut stream = Stream::default();
        stream.write(format!("\x1b_tsp;{verb};c=busy;m=1;").as_bytes());
        stream.write(&payload);
        assert_eq!(stream.decoder.string.capacity(), 0);
        stream.write(b"\x1b\\rows");
        assert_eq!(stream.seen, [Seen::bytes(b"rows")]);
    }
}

#[test]
fn rejects_too_many_open_ids_or_empty_chunks_and_resynchronizes() {
    let mut stream = Stream::default();
    for id in 0..=MAX_IDS {
        stream.write(format!("\x1b_tsp;f;c={id};m=1;\x1b\\").as_bytes());
    }
    for _ in 0..=MAX_CHUNKS {
        stream.write(b"\x1b_tsp;f;c=i;m=1;\x1b\\");
    }
    stream.write(b"\x1b_tsp;f;c=i;tail\x1b\\t\x1b_tsp;q;{}\x1b\\");
    assert_eq!(
        stream.seen,
        [
            Seen::Lost,
            Seen::Lost,
            Seen::Lost,
            Seen::bytes(b"t"),
            Seen::message(Framing::Apc, b'q', "{}")
        ]
    );
}

#[test]
fn oversized_physical_string_is_discarded_through_st() {
    let mut stream = Stream::default();
    stream.write(b"\x1b_tsp;f;");
    let block = [b'a'; 16 * 1024];
    for _ in 0..MAX_STRING / block.len() {
        stream.write(&block);
    }
    stream.write(b"oversize-tail\x1b\\ordinary\x1b_tsp;q;{}\x1b\\");
    assert_eq!(
        stream.seen,
        [
            Seen::Lost,
            Seen::bytes(b"ordinary"),
            Seen::message(Framing::Apc, b'q', "{}")
        ]
    );
}

#[test]
fn caps_total_payload_across_interleaved_ids() {
    let mut stream = Stream::default();
    let block = [b'a'; 64 * 1024];
    for i in 0..MAX_PENDING / block.len() {
        stream.write(if i % 2 == 0 {
            b"\x1b_tsp;f;c=a;m=1;"
        } else {
            b"\x1b_tsp;f;c=b;m=1;"
        });
        stream.write(&block);
        stream.write(b"\x1b\\");
    }
    stream.write(b"\x1b_tsp;f;c=a;!\x1b\\\x1b_tsp;q;{}\x1b\\");
    assert_eq!(
        stream.seen,
        [Seen::Lost, Seen::message(Framing::Apc, b'q', "{}")]
    );
}

#[test]
fn delivers_native_frame_larger_than_the_input_string_limit() {
    // Upstream MAX_FRAME_BYTES, transported with native/connection.ts's
    // MAX_APC_BODY. A cap copied from the *input* tokenizer would drop it.
    const TEXT: usize = 24 * 1024 * 1024;
    const PREFIX: &[u8] = b"{\"text\":\"";
    let mut stream = Stream::default();
    let block = [b'x'; 15 * 1024];
    stream.write(b"\x1b_tsp;f;c=id;m=1;");
    stream.write(PREFIX);
    stream.write(b"\x1b\\");
    let mut left = TEXT;
    while left > 0 {
        let n = left.min(block.len());
        stream.write(b"\x1b_tsp;f;c=id;m=1;");
        stream.write(&block[..n]);
        stream.write(b"\x1b\\");
        left -= n;
    }
    stream.write(b"\x1b_tsp;f;c=id;\"}\x1b\\");
    let [Seen::Message(Framing::Apc, b'f', body)] = stream.seen.as_slice() else {
        panic!("native-sized frame not delivered");
    };
    let text = body
        .strip_prefix(PREFIX)
        .unwrap()
        .strip_suffix(b"\"}")
        .unwrap();
    assert_eq!(text.len(), TEXT);
    assert!(text.iter().all(|&b| b == b'x'));
}

#[test]
fn reply_chunks_fit_tokenizer_and_do_not_lose_parameter_shaped_text() {
    for framing in [Framing::Apc, Framing::Osc] {
        let short = framing.encode(b'r', &json!({"v": 1}));
        assert_eq!(
            short,
            [framing.prefix(), b"r;{\"v\":1}", framing.end()].concat()
        );

        // The JSON string opens with a quote; "key-name=...;" would look like
        // a parameter when the next chunk begins exactly at REPLY_CHUNK.
        let text = "a".repeat(REPLY_CHUNK - 1) + "key-name=keep;" + &"🌲".repeat(REPLY_CHUNK);
        let body = json!(text);
        let wire = framing.encode(b'e', &body);
        let mut rest = wire.as_slice();
        let mut joined = Vec::new();
        let mut first_id = None;
        while !rest.is_empty() {
            rest = rest
                .strip_prefix(framing.prefix())
                .unwrap()
                .strip_prefix(b"e;")
                .unwrap();
            let end = rest
                .windows(framing.end().len())
                .position(|w| w == framing.end())
                .unwrap();
            let packet = &rest[..end];
            rest = &rest[end + framing.end().len()..];
            let (id, more, at) = params(packet).unwrap();
            let id = id.unwrap();
            assert_eq!(*first_id.get_or_insert(id), id);
            assert_eq!(more, !rest.is_empty());
            let piece = &packet[at..];
            assert!(piece.len() <= REPLY_CHUNK);
            assert!(std::str::from_utf8(piece).is_ok());
            // driver/input/tsp.ts accepts hyphens in parameter keys, too.
            assert!(!piece.starts_with(b"key-name="));
            joined.extend_from_slice(piece);
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&joined).unwrap(),
            body
        );
    }
}
