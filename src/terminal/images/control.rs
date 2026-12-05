use std::fmt::Write;

use super::{Error, INVALID, Result, UNSUPPORTED};

#[derive(Default, Clone, Copy)]
pub(super) struct Control {
    pub action: u8,
    pub medium: u8,
    pub compression: u8,
    pub delete: u8,
    pub format: u32,
    pub id: u32,
    pub number: u32,
    pub pid: u32,
    pub quiet: u32,
    pub more: u32,
    pub width: u32,
    pub height: u32,
    pub size: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub dx: u32,
    pub dy: u32,
    pub cols: u32,
    pub rows: u32,
    pub no_move: u32,
    pub z: i32,
    seen: u128,
}

impl Control {
    fn put(&mut self, field: &[u8]) -> Result<()> {
        let &[key, b'=', ref value @ ..] = field else {
            return Err(INVALID);
        };
        if !key.is_ascii_alphabetic() || value.is_empty() || self.has(key) {
            return Err(INVALID);
        }
        self.seen |= 1u128 << key;
        let byte = || match value {
            [b] if b.is_ascii_alphabetic() => Ok(*b),
            _ => Err(INVALID),
        };
        let number = || {
            if !value.iter().all(u8::is_ascii_digit) {
                return Err(INVALID);
            }
            std::str::from_utf8(value)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or(INVALID)
        };
        match key {
            b'a' => self.action = byte()?,
            b't' => self.medium = byte()?,
            b'o' => self.compression = byte()?,
            b'd' => self.delete = byte()?,
            b'f' => self.format = number()?,
            b'i' => self.id = number()?,
            b'I' => self.number = number()?,
            b'p' => self.pid = number()?,
            b'q' => self.quiet = number()?,
            b'm' => self.more = number()?,
            b's' => self.width = number()?,
            b'v' => self.height = number()?,
            b'S' => self.size = number()?,
            b'x' => self.x = number()?,
            b'y' => self.y = number()?,
            b'w' => self.w = number()?,
            b'h' => self.h = number()?,
            b'X' => self.dx = number()?,
            b'Y' => self.dy = number()?,
            b'c' => self.cols = number()?,
            b'r' => self.rows = number()?,
            b'C' => self.no_move = number()?,
            b'z' => {
                let digits = value.strip_prefix(b"-").unwrap_or(value);
                if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                    return Err(INVALID);
                }
                self.z = std::str::from_utf8(value)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or(INVALID)?;
            }
            b'N' => {
                number()?;
            } // Optional storage hint.
            _ => return Err(UNSUPPORTED),
        }
        Ok(())
    }

    pub fn has(&self, key: u8) -> bool {
        self.seen & (1u128 << key) != 0
    }

    pub fn continuation(&self) -> bool {
        self.has(b'm') && self.seen & !((1u128 << b'm') | (1u128 << b'q')) == 0
    }

    pub fn parse(header: &[u8]) -> (Self, Result<()>) {
        let mut ctl = Self {
            action: b't',
            medium: b'd',
            format: 32,
            delete: b'a',
            ..Self::default()
        };
        if header.len() > 1024 {
            return (ctl, Err(INVALID));
        }
        let mut result = Ok(());
        // Read the entire bounded header: even errors must respect a later q=2 and
        // may only echo parsed numeric identifiers, never caller-controlled text.
        if !header.is_empty() {
            for field in header.split(|&b| b == b',') {
                result = result.and(ctl.put(field));
            }
        }
        if ctl.quiet > 2 || ctl.more > 1 || ctl.no_move > 1 || (ctl.has(b'i') && ctl.has(b'I')) {
            result = Err(INVALID);
        }
        (ctl, result)
    }

    pub fn reply(&self, error: Option<Error>) -> Option<String> {
        if self.id == 0 && self.number == 0 || self.quiet >= 2 || error.is_none() && self.quiet == 1
        {
            return None;
        }
        let mut reply = String::from("\x1b_G");
        if self.id != 0 {
            write!(reply, "i={}", self.id).unwrap();
        }
        if self.number != 0 {
            if self.id != 0 {
                reply.push(',');
            }
            write!(reply, "I={}", self.number).unwrap();
        }
        if self.pid != 0 {
            write!(reply, ",p={}", self.pid).unwrap();
        }
        reply.push(';');
        reply.push_str(error.unwrap_or("OK"));
        reply.push_str("\x1b\\");
        Some(reply)
    }
}
