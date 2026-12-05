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
    // vte 0.15 dispatches CSI 14 t but not CSI 16 t.
    CellSize(usize),
    Payload,
    PayloadEscape,
}

pub(super) enum Action {
    Frame(Vec<u8>),
    Aborted,
    CellSize,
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

    // The semantic consumer has already seen this frame; a full passive
    // capture queue cannot prevent decoding or a reply.
    pub(super) fn record(&mut self, frame: Vec<u8>) {
        if self.ready.len() < RECORD_LIMIT && frame.len() <= BYTE_LIMIT - self.queued_bytes {
            self.queued_bytes += frame.len();
            self.ready.push(frame);
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    /// Stop at the first extension action, returning exactly how many bytes
    /// the native processor must consume *before* executing it.
    pub(super) fn scan(&mut self, mut bytes: &[u8]) -> (usize, Option<Action>) {
        let len = bytes.len();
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
                CellSize(index) => {
                    let b = bytes[0];
                    bytes = &bytes[1..];
                    self.state = if b == b"16t"[index] {
                        if index == 2 {
                            self.state = Ground;
                            return (len - bytes.len(), Some(Action::CellSize));
                        }
                        CellSize(index + 1)
                    } else if b == ESC {
                        Escape
                    } else {
                        Ground
                    };
                }
                Escape | Apc | PayloadEscape => {
                    let b = bytes[0];
                    bytes = &bytes[1..];
                    let abandoned = matches!(self.state, PayloadEscape) && b != b'\\';
                    self.state = match (self.state, b) {
                        (PayloadEscape, b'\\') => {
                            self.state = Ground;
                            let action = if let Some(mut frame) = self.current.take() {
                                frame.extend_from_slice(b"\x1b\\");
                                Action::Frame(frame)
                            } else {
                                self.dropped = self.dropped.saturating_add(1);
                                Action::Aborted
                            };
                            return (len - bytes.len(), Some(action));
                        }
                        (PayloadEscape | Escape, b'_') => {
                            self.current = None;
                            Apc
                        }
                        (PayloadEscape | Escape, b'[') => {
                            self.current = None;
                            CellSize(0)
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
                    if abandoned {
                        return (len - bytes.len(), Some(Action::Aborted));
                    }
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
                            return (len - rest.len(), Some(Action::Aborted));
                        }
                        bytes = rest;
                    }
                }
            }
        }
        (len, None)
    }
}
