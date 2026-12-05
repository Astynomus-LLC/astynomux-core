//! A splice payload is a JavaScript substring, not necessarily a Unicode string:
//! pi-tui's reconciler takes the common prefix/suffix in UTF-16 *code units*.
//! Keep this exception inside the wire decoder. Public tree text is always UTF-8.
use std::fmt;

use anyhow::{Context, Result, bail, ensure};
use serde::{
    Deserialize, Deserializer,
    de::{self, SeqAccess, Visitor, value::SeqAccessDeserializer},
};
use serde_json::Value;

pub(super) enum Operation {
    Structural(Vec<Value>),
    Text(Value, TextChange),
}
pub(super) enum TextChange {
    Append(String),
    Replace(String),
    Splice {
        at: usize,
        delete: usize,
        insert: Fragment,
    },
}
pub(super) struct Fragment(Vec<u8>);

impl<'de> Deserialize<'de> for Operation {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Tuple;
        impl<'de> Visitor<'de> for Tuple {
            type Value = Operation;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a TSP operation tuple")
            }
            fn visit_seq<S: SeqAccess<'de>>(self, mut s: S) -> Result<Operation, S::Error> {
                let name = s
                    .next_element::<String>()?
                    .ok_or_else(|| de::Error::custom("missing operation name"))?;
                Ok(match name.as_str() {
                    "splice" => {
                        let (id, at, delete, insert) =
                            Deserialize::deserialize(SeqAccessDeserializer::new(s))?;
                        Operation::Text(id, TextChange::Splice { at, delete, insert })
                    }
                    "text" => {
                        #[derive(Deserialize)]
                        #[serde(rename_all = "lowercase")]
                        enum Mode {
                            Append,
                            Replace,
                        }
                        let (id, mode, text) =
                            Deserialize::deserialize(SeqAccessDeserializer::new(s))?;
                        Operation::Text(
                            id,
                            match mode {
                                Mode::Append => TextChange::Append(text),
                                Mode::Replace => TextChange::Replace(text),
                            },
                        )
                    }
                    _ => {
                        let mut parts = vec![Value::String(name)];
                        while let Some(arg) = s.next_element()? {
                            parts.push(arg);
                        }
                        Operation::Structural(parts)
                    }
                })
            }
        }
        d.deserialize_seq(Tuple)
    }
}
impl<'de> Deserialize<'de> for Fragment {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Bytes;
        impl Visitor<'_> for Bytes {
            type Value = Fragment;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON string slice")
            }
            // serde_json's byte-string visitor decodes \u escapes into WTF-8.
            // No sequence visitor: a JSON array is not a string slice.
            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Fragment, E> {
                Ok(Fragment(bytes.into()))
            }
        }
        d.deserialize_bytes(Bytes)
    }
}

/// Byte index of the boundary, or the start and value of the split scalar.
fn boundary(text: &str, units: usize) -> Result<(usize, Option<char>)> {
    if units == 0 {
        return Ok((0, None));
    }
    let mut n = 0;
    for (i, c) in text.char_indices() {
        n += c.len_utf16();
        if n == units {
            return Ok((i + c.len_utf8(), None));
        }
        if n > units {
            return Ok((i, Some(c)));
        }
    }
    bail!("offset past end of text")
}
pub(super) fn byte_at(text: &str, units: usize) -> Result<usize> {
    let (byte, split) = boundary(text, units)?;
    ensure!(split.is_none(), "offset is not a UTF-16 scalar boundary");
    Ok(byte)
}

fn surrogate(bytes: &[u8], low: bool) -> Option<u16> {
    let &[0xed, b, c] = bytes else {
        return None;
    };
    let range = if low { 0xb0..=0xbf } else { 0xa0..=0xaf };
    (range.contains(&b) && (0x80..=0xbf).contains(&c))
        .then(|| 0xd000 | (((b & 63) as u16) << 6) | (c & 63) as u16)
}

impl TextChange {
    pub(super) fn range(self, old: &str) -> Result<(usize, usize, String)> {
        let (at, delete, Fragment(bytes)) = match self {
            Self::Append(s) => return Ok((old.len(), old.len(), s)),
            Self::Replace(s) => return Ok((0, old.len(), s)),
            Self::Splice { at, delete, insert } => (at, delete, insert),
        };
        let (a, head) = boundary(old, at)?;
        let (b, tail) = boundary(
            &old[a..],
            delete
                .checked_add(usize::from(head.is_some()))
                .context("splice length overflow")?,
        )?;
        if head.is_none() && tail.is_none() {
            return Ok((a, a + b, String::from_utf8(bytes)?));
        }

        // Only the first low and/or last high surrogate can be unpaired in a
        // fragment of a valid result. Rejoin those boundaries, not the document.
        let mut rest = bytes.as_slice();
        let low = rest.get(..3).and_then(|s| surrogate(s, true));
        if low.is_some() {
            rest = &rest[3..];
        }
        let high = rest
            .get(rest.len().saturating_sub(3)..)
            .and_then(|s| surrogate(s, false));
        if high.is_some() {
            rest = &rest[..rest.len() - 3];
        }
        let units = head
            .map(|c| c.encode_utf16(&mut [0; 2])[0])
            .into_iter()
            .chain(low)
            .chain(std::str::from_utf8(rest)?.encode_utf16())
            .chain(high)
            .chain(tail.map(|c| c.encode_utf16(&mut [0; 2])[1]));
        let insert = char::decode_utf16(units).collect::<Result<String, _>>()?;
        Ok((a, a + b + tail.map_or(0, char::len_utf8), insert))
    }
}
