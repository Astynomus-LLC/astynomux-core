use std::borrow::Cow;

use crate::{TermMode, Terminal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

impl Terminal {
    /// Encode pasted text using the mode selected by the application. In bracketed
    /// mode the payload cannot inject its own closing delimiter (7- or 8-bit CSI).
    /// Without bracketing, these are literal input bytes, not shell-escaped text.
    pub fn paste<'a>(&self, text: &'a str) -> Cow<'a, [u8]> {
        if !self.modes().contains(TermMode::BRACKETED_PASTE) {
            return Cow::Borrowed(text.as_bytes());
        }
        let mut bytes = Vec::with_capacity(12 + text.len());
        bytes.extend_from_slice(b"\x1b[200~");
        for part in text.split(['\x1b', '\u{9b}']) {
            bytes.extend_from_slice(part.as_bytes());
        }
        bytes.extend_from_slice(b"\x1b[201~");
        Cow::Owned(bytes)
    }

    /// Report an unmodified button transition, not a motion or wheel event.
    /// No report for disabled tracking, a point outside the viewport, or a
    /// coordinate the selected legacy protocol cannot represent.
    pub fn mouse_button(
        &self,
        button: MouseButton,
        pressed: bool,
        col: u16,
        row: u16,
    ) -> Option<Vec<u8>> {
        let modes = self.modes();
        if !modes.intersects(TermMode::MOUSE_MODE)
            || col >= self.size().cols()
            || row >= self.size().rows()
        {
            return None;
        }
        let code = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        };
        let (x, y) = (col + 1, row + 1);
        if modes.contains(TermMode::SGR_MOUSE) {
            let suffix = if pressed { 'M' } else { 'm' };
            return Some(format!("\x1b[<{code};{x};{y}{suffix}").into_bytes());
        }
        let utf8 = modes.contains(TermMode::UTF8_MOUSE);
        if x.max(y) > if utf8 { 2015 } else { 223 } {
            return None;
        }
        let mut report = Vec::with_capacity(if utf8 { 8 } else { 6 });
        report.extend_from_slice(b"\x1b[M");
        report.push(32 + if pressed { code } else { 3 });
        for coord in [x + 32, y + 32] {
            if utf8 {
                // 33..=2047: never a surrogate, always fits two UTF-8 bytes.
                let mut buf = [0; 4];
                report.extend_from_slice(
                    char::from_u32(u32::from(coord))
                        .unwrap()
                        .encode_utf8(&mut buf)
                        .as_bytes(),
                );
            } else {
                report.push(coord as u8);
            }
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Size;

    #[test]
    fn pasted_delimiter_cannot_close_the_bracket_early() {
        let mut t = Terminal::new(Size::default());
        t.feed(b"\x1b[?2004h");
        assert_eq!(
            &*t.paste("é\x1b[201~\n\u{9b}201~"),
            "\x1b[200~é[201~\n201~\x1b[201~".as_bytes()
        );
        t.feed(b"\x1b[?2004l");
        assert_eq!(&*t.paste("é\n"), "é\n".as_bytes());
    }

    #[test]
    fn mouse_reports_respect_encoding_limits_and_release_semantics() {
        let mut t = Terminal::new(Size::new(2017, 2).unwrap());
        let mouse = |t: &Terminal, x| t.mouse_button(MouseButton::Right, false, x, 1);
        assert_eq!(mouse(&t, 7), None);
        t.feed(b"\x1b[?1000h");
        assert_eq!(mouse(&t, 222).unwrap(), b"\x1b[M#\xff\x22");
        assert_eq!(mouse(&t, 223), None);
        t.feed(b"\x1b[?1005h");
        assert_eq!(mouse(&t, 2014).unwrap(), b"\x1b[M#\xdf\xbf\x22");
        assert_eq!(mouse(&t, 2015), None);
        t.feed(b"\x1b[?1006h");
        assert_eq!(mouse(&t, 2016).unwrap(), b"\x1b[<2;2017;2m");
        assert_eq!(mouse(&t, 2017), None);
    }
}
