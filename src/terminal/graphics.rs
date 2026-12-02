//! Passive 7-bit APC framing: ESC _ G ... ESC \\. CAN/SUB cancel the frame;
//! an ESC not followed by `\\` abandons it and may start another introducer.
//! Other bytes (including non-UTF-8) are opaque. This observer never removes,
//! delays, or re-injects bytes in the VT stream.

use std::mem;

const FRAME_LIMIT: usize = 64 * 1024;
const BYTE_LIMIT: usize = 1024 * 1024;
const RECORD_LIMIT: usize = 256;
const ESC: u8 = 0x1b;

#[derive(Default, Clone, Copy)]
enum State {
    #[default]
    Ground,
    Escape,
    Apc,
    Payload,
    PayloadEscape,
}

#[derive(Default)]
pub(super) struct Graphics {
    state: State,
    // None in Payload/PayloadEscape means this frame exceeded FRAME_LIMIT.
    current: Option<Vec<u8>>,
    ready: Vec<Vec<u8>>,
    queued_bytes: usize,
    pub(super) dropped: u64,
}

impl Graphics {
    pub(super) fn take(&mut self) -> Vec<Vec<u8>> {
        self.queued_bytes = 0;
        mem::take(&mut self.ready)
    }

    fn finish(&mut self) {
        if let Some(mut frame) = self.current.take() {
            let len = frame.len() + 2;
            if self.ready.len() < RECORD_LIMIT && len <= BYTE_LIMIT - self.queued_bytes {
                frame.extend_from_slice(b"\x1b\\");
                self.queued_bytes += len;
                self.ready.push(frame);
                return;
            }
        }
        self.dropped = self.dropped.saturating_add(1);
    }

    pub(super) fn feed(&mut self, mut bytes: &[u8]) {
        use State::*;
        while !bytes.is_empty() {
            match self.state {
                Ground => {
                    let Some(i) = bytes.iter().position(|&b| b == ESC) else {
                        break;
                    };
                    self.state = Escape;
                    bytes = &bytes[i + 1..];
                }
                Escape | Apc | PayloadEscape => {
                    let b = bytes[0];
                    bytes = &bytes[1..];
                    self.state = match (self.state, b) {
                        (PayloadEscape, b'\\') => {
                            self.finish();
                            Ground
                        }
                        (PayloadEscape | Escape, b'_') => {
                            self.current = None;
                            Apc
                        }
                        (Apc, b'G') => {
                            self.current = Some(b"\x1b_G".to_vec());
                            Payload
                        }
                        (_, byte) => {
                            self.current = None;
                            if byte == ESC { Escape } else { Ground }
                        }
                    };
                }
                Payload => {
                    let i = bytes
                        .iter()
                        .position(|b| matches!(*b, ESC | 0x18 | 0x1a))
                        .unwrap_or(bytes.len());
                    if let Some(frame) = &mut self.current {
                        if i <= FRAME_LIMIT - 2 - frame.len() {
                            frame.extend_from_slice(&bytes[..i]);
                        } else {
                            self.current = None;
                        }
                    }
                    bytes = &bytes[i..];
                    if let Some((&b, rest)) = bytes.split_first() {
                        if b == ESC {
                            self.state = PayloadEscape;
                        } else {
                            self.current = None;
                            self.state = Ground;
                        }
                        bytes = rest;
                    }
                }
            }
        }
    }
}
