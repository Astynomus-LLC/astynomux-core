//! In-band TSP. Only a complete, top-level `tsp;` opener claims bytes from VT.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

const ESC: u8 = 0x1b;
const BEL: u8 = 7;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
// omp's native backend targets 24 MiB per frame, normally split into 15 KiB APCs.
const MAX_STRING: usize = 32 * 1024 * 1024;
const MAX_PENDING: usize = 32 * 1024 * 1024;
const MAX_IDS: usize = 64;
const MAX_ID_BYTES: usize = 64;
const MAX_CHUNKS: usize = 8192;
// Well below the input tokenizer's 16 MiB string cap, including headers.
const REPLY_CHUNK: usize = 15 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Framing {
    Apc,
    Osc,
}

impl Framing {
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Apc => b"\x1b_tsp;",
            Self::Osc => b"\x1b]877;tsp;",
        }
    }

    fn end(self) -> &'static [u8] {
        match self {
            Self::Apc => b"\x1b\\",
            Self::Osc => b"\x07",
        }
    }

    pub(super) fn encode(self, verb: u8, body: &serde_json::Value) -> Vec<u8> {
        let mut wire = self.prefix().to_vec();
        wire.extend_from_slice(&[verb, b';']);
        let start = wire.len();
        serde_json::to_writer(&mut wire, body).expect("serializing JSON Value into Vec");
        if wire.len() - start <= REPLY_CHUNK {
            wire.extend_from_slice(self.end());
            return wire;
        }

        static NEXT_ID: AtomicU32 = AtomicU32::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut header = wire[..start].to_vec();
        write!(&mut header, "c={id:x};").unwrap();
        let mut chunks = Vec::with_capacity(wire.len() + wire.len().div_ceil(REPLY_CHUNK) * 32);
        let mut rest = &wire[start..];
        while !rest.is_empty() {
            let mut end = rest.len().min(REPLY_CHUNK);
            while end < rest.len() && rest[end] & 0xc0 == 0x80 {
                end -= 1;
            }
            // The app removes leading key=value; segments *per chunk*. Even inside a
            // JSON string, don't let a chunk look like one: split before the '='.
            if let Some(eq) = rest[..end].iter().position(|b| !key_byte(*b) && *b != b'-')
                && eq > 0
                && rest[eq] == b'='
                && rest[eq + 1..end].contains(&b';')
            {
                end = eq;
            }
            chunks.extend_from_slice(&header);
            if end < rest.len() {
                chunks.extend_from_slice(b"m=1;");
            }
            chunks.extend_from_slice(&rest[..end]);
            chunks.extend_from_slice(self.end());
            rest = &rest[end..];
        }
        chunks
    }
}

pub(super) enum Part<'a> {
    Bytes(&'a [u8]),
    Message {
        framing: Framing,
        verb: u8,
        body: Vec<u8>,
    },
    Lost,
}

fn key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[derive(Clone, Copy, Debug)]
enum Opaque {
    Osc,
    Other,
    DcsHead(usize),
    Tmux,
}

#[derive(Debug, Default)]
struct Vt {
    string: Option<Opaque>,
    escape: bool,
    utf8_tail: u8,
}

impl Vt {
    fn enter(&mut self, kind: Opaque) {
        self.string = Some(kind);
        self.escape = false;
    }

    /// Number of ordinary bytes before a possible TSP opener. Foreign control
    /// strings are streamed straight through, regardless of their length.
    fn ordinary(&mut self, bytes: &[u8]) -> usize {
        let mut i = 0;
        while i < bytes.len() {
            if self.string.is_none() && self.utf8_tail == 0 {
                let Some(n) = bytes[i..].iter().position(|&b| b == ESC || b >= 0x80) else {
                    break;
                };
                i += n;
            }
            let b = bytes[i];
            let continuation = self.utf8_tail != 0 && b & 0xc0 == 0x80;
            self.utf8_tail = if continuation {
                self.utf8_tail - 1
            } else {
                match b {
                    0xc2..=0xdf => 1,
                    0xe0..=0xef => 2,
                    0xf0..=0xf4 => 3,
                    _ => 0,
                }
            };
            if let Some(mut kind) = self.string {
                if let Opaque::DcsHead(n) = kind {
                    kind = if b != b"tmux;"[n] {
                        Opaque::Other
                    } else if n == 4 {
                        Opaque::Tmux
                    } else {
                        Opaque::DcsHead(n + 1)
                    };
                    self.string = Some(kind);
                }
                if matches!(b, CAN | SUB)
                    || (!continuation && b == 0x9c)
                    || (matches!(kind, Opaque::Osc) && b == BEL)
                    || (self.escape && b == b'\\')
                {
                    self.string = None;
                    self.escape = false;
                } else {
                    // In a tmux passthrough payload ESC ESC denotes one literal ESC.
                    self.escape = b == ESC && !(self.escape && matches!(kind, Opaque::Tmux));
                }
            } else if b == ESC {
                match bytes.get(i + 1) {
                    None => return i,
                    Some(b'_' | b']') => {
                        let framing = if bytes[i + 1] == b'_' {
                            Framing::Apc
                        } else {
                            Framing::Osc
                        };
                        let n = framing.prefix().len().min(bytes.len() - i);
                        if bytes[i..i + n] == framing.prefix()[..n] {
                            return i;
                        }
                        self.enter(if framing == Framing::Apc {
                            Opaque::Other
                        } else {
                            Opaque::Osc
                        });
                        i += 1;
                    }
                    Some(b'P') => {
                        self.enter(Opaque::DcsHead(0));
                        i += 1;
                    }
                    Some(b'X' | b'^') => {
                        self.enter(Opaque::Other);
                        i += 1;
                    }
                    _ => {}
                }
            } else if !continuation {
                // 8-bit VT introducers are ordinary, not pi-wire TSP openers. Never
                // interpret a UTF-8 continuation byte as one of these C1 controls.
                match b {
                    0x90 => self.enter(Opaque::DcsHead(0)),
                    0x9d => self.enter(Opaque::Osc),
                    0x98 | 0x9e | 0x9f => self.enter(Opaque::Other),
                    _ => {}
                }
            }
            i += 1;
        }
        bytes.len()
    }
}

#[derive(Default, Debug, Clone, Copy)]
enum Mode {
    #[default]
    Vt,
    Escape,
    Prefix(Framing, usize),
    Packet(Framing),
}

#[derive(Default, Debug, Clone, Copy)]
enum Payload {
    #[default]
    Verb,
    Separator(u8),
    Body(u8),
    Ignore,
    Invalid,
}

#[derive(Debug)]
struct Pending {
    framing: Framing,
    verb: u8,
    body: Vec<u8>,
    chunks: usize,
}

#[derive(Default, Debug)]
pub(super) struct Decoder {
    vt: Vt,
    mode: Mode,
    payload: Payload,
    // A possible ST inside an established TSP string (never forwarded).
    escape: bool,
    string: Vec<u8>,
    pending: HashMap<Vec<u8>, Pending>,
    pending_bytes: usize,
    pending_chunks: usize,
}

impl Decoder {
    pub(super) fn feed(&mut self, mut bytes: &[u8], mut emit: impl FnMut(Part<'_>)) {
        while !bytes.is_empty() {
            match self.mode {
                Mode::Vt => {
                    let n = self.vt.ordinary(bytes);
                    if n != 0 {
                        emit(Part::Bytes(&bytes[..n]));
                    }
                    bytes = &bytes[n..];
                    if !bytes.is_empty() {
                        bytes = &bytes[1..]; // ESC
                        self.mode = Mode::Escape;
                    }
                }
                Mode::Escape => {
                    let kind = match bytes[0] {
                        b'_' => Some(Framing::Apc),
                        b']' => Some(Framing::Osc),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        self.mode = Mode::Prefix(kind, 2);
                        bytes = &bytes[1..];
                    } else {
                        emit(Part::Bytes(b"\x1b"));
                        self.mode = Mode::Vt;
                        // The ESC may have arrived at the very end of the last read.
                        let opaque = match bytes[0] {
                            b'P' => Some(Opaque::DcsHead(0)),
                            b'X' | b'^' => Some(Opaque::Other),
                            _ => None,
                        };
                        if let Some(opaque) = opaque {
                            self.vt.enter(opaque);
                            emit(Part::Bytes(&bytes[..1]));
                            bytes = &bytes[1..];
                        }
                    }
                }
                Mode::Prefix(kind, n) => {
                    let prefix = kind.prefix();
                    if bytes[0] != prefix[n] {
                        emit(Part::Bytes(&prefix[..n]));
                        self.vt.enter(if kind == Framing::Osc {
                            Opaque::Osc
                        } else {
                            Opaque::Other
                        });
                        self.mode = Mode::Vt;
                    } else {
                        bytes = &bytes[1..];
                        if n + 1 == prefix.len() {
                            self.payload = Payload::Verb;
                            self.escape = false;
                            self.mode = Mode::Packet(kind);
                        } else {
                            self.mode = Mode::Prefix(kind, n + 1);
                        }
                    }
                }
                Mode::Packet(kind) => {
                    if self.escape {
                        self.escape = false;
                        if bytes[0] == b'\\' {
                            bytes = &bytes[1..];
                            self.finish(kind, &mut emit);
                            self.mode = Mode::Vt;
                        } else {
                            // A new escape sequence interrupted this packet (e.g. a
                            // fresh query after a torn frame); rescan from that ESC.
                            self.cancel(&mut emit);
                            self.mode = Mode::Escape;
                        }
                        continue;
                    }
                    let n = bytes
                        .iter()
                        .position(|&b| b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t'))
                        .unwrap_or(bytes.len());
                    self.append(&bytes[..n]);
                    bytes = &bytes[n..];
                    if let Some((&b, rest)) = bytes.split_first() {
                        bytes = rest;
                        match b {
                            ESC => self.escape = true,
                            BEL if kind == Framing::Osc => {
                                self.finish(kind, &mut emit);
                                self.mode = Mode::Vt;
                            }
                            CAN | SUB => {
                                self.cancel(&mut emit);
                                self.mode = Mode::Vt;
                            }
                            // Not JSON. BEL in particular does not end an APC;
                            // keep its tail out of VT until a real delimiter.
                            _ if !matches!(self.payload, Payload::Ignore) => {
                                self.payload = Payload::Invalid;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn append(&mut self, mut bytes: &[u8]) {
        if matches!(self.payload, Payload::Verb)
            && let Some((&verb, rest)) = bytes.split_first()
        {
            self.payload = match verb {
                b'q' | b'o' | b'f' | b'x' => Payload::Separator(verb),
                b'a'..=b'z' => Payload::Ignore, // Includes blobs, palettes and echoed r/e.
                _ => Payload::Invalid,
            };
            bytes = rest;
        }
        if let Payload::Separator(verb) = self.payload
            && let Some((&sep, rest)) = bytes.split_first()
        {
            self.payload = match sep {
                b';' => Payload::Body(verb),
                b'a'..=b'z' => Payload::Ignore, // Unknown multi-letter verb.
                _ => Payload::Invalid,
            };
            bytes = rest;
        }
        if matches!(self.payload, Payload::Body(_)) {
            if bytes.len() > MAX_STRING - self.string.len() {
                self.payload = Payload::Invalid;
                self.string = Vec::new();
            } else {
                self.string.extend_from_slice(bytes);
            }
        }
    }

    fn cancel(&mut self, emit: &mut impl FnMut(Part<'_>)) {
        if !matches!(self.payload, Payload::Ignore) {
            self.lost(emit);
        }
    }

    fn lost(&mut self, emit: &mut impl FnMut(Part<'_>)) {
        // A torn header needn't identify its chunk. Never join across the gap.
        self.string.clear();
        self.pending.clear();
        self.pending_bytes = 0;
        self.pending_chunks = 0;
        emit(Part::Lost);
    }

    fn finish(&mut self, framing: Framing, emit: &mut impl FnMut(Part<'_>)) {
        let verb = match self.payload {
            Payload::Ignore => return,
            Payload::Body(verb) => verb,
            _ => {
                self.lost(emit);
                return;
            }
        };
        let Some((id, more, offset)) = params(&self.string) else {
            self.lost(emit);
            return;
        };
        let Some(id) = id else {
            if offset == self.string.len() || std::str::from_utf8(&self.string[offset..]).is_err() {
                self.lost(emit);
                return;
            }
            let mut body = std::mem::take(&mut self.string);
            body.drain(..offset);
            emit(Part::Message {
                framing,
                verb,
                body,
            });
            return;
        };
        let piece = &self.string[offset..];
        if self.pending_bytes + piece.len() > MAX_PENDING || self.pending_chunks >= MAX_CHUNKS {
            self.lost(emit);
            return;
        }
        if let Some(entry) = self.pending.get_mut(id) {
            if entry.verb != verb || entry.framing != framing {
                self.lost(emit);
                return;
            }
            entry.body.extend_from_slice(piece);
            entry.chunks += 1;
        } else if more && self.pending.len() < MAX_IDS {
            self.pending.insert(
                id.to_vec(),
                Pending {
                    framing,
                    verb,
                    body: piece.to_vec(),
                    chunks: 1,
                },
            );
        } else {
            // omp only sends c= on split messages. A lone final is a lost tail.
            self.lost(emit);
            return;
        }
        self.pending_bytes += piece.len();
        self.pending_chunks += 1;
        if !more {
            let entry = self.pending.remove(id).unwrap();
            self.pending_bytes -= entry.body.len();
            self.pending_chunks -= entry.chunks;
            if entry.body.is_empty() || std::str::from_utf8(&entry.body).is_err() {
                self.lost(emit);
                return;
            }
            emit(Part::Message {
                framing,
                verb,
                body: entry.body,
            });
        }
        self.string.clear();
    }
}

/// Match native/apc.ts: a key is [A-Za-z0-9_]+ and the first segment
/// that doesn't match key=value; begins the body, including its semicolons.
fn params(bytes: &[u8]) -> Option<(Option<&[u8]>, bool, usize)> {
    let mut id = None;
    let mut more = None;
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let eq = rest.iter().take_while(|&&b| key_byte(b)).count();
        if eq == 0 || rest.get(eq) != Some(&b'=') {
            break;
        }
        let Some(end) = rest[eq + 1..].iter().position(|&b| b == b';') else {
            break;
        };
        let value = &rest[eq + 1..eq + 1 + end];
        match &rest[..eq] {
            b"c" if id.is_none() && !value.is_empty() && value.len() <= MAX_ID_BYTES => {
                id = Some(value)
            }
            b"m" if more.is_none() && matches!(value, b"1" | b"0") => more = Some(value == b"1"),
            b"c" | b"m" => return None,
            _ => {}
        }
        at += eq + end + 2;
    }
    if more.is_some() && id.is_none() {
        return None;
    }
    Some((id, more.unwrap_or(false), at))
}

#[cfg(test)]
mod tests;
