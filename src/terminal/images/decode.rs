use std::io::Cursor;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::{Decompress, FlushDecompress, Status};
use png::{BitDepth, ColorType, Decoder, Limits, Transformations};

use super::{Control, INVALID, LIMIT, Result, UNSUPPORTED};
use crate::protocol::{GraphicImage, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION};

fn pixels(width: u32, height: u32) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(INVALID);
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(LIMIT);
    }
    let n = width as usize * height as usize;
    if n > MAX_IMAGE_BYTES / 4 {
        return Err(LIMIT);
    }
    Ok(n)
}

pub(super) struct Upload {
    pub ctl: Control,
    data: Vec<u8>,
    padded: bool,
    expected: Option<usize>,
    input_limit: usize,
}

impl Upload {
    pub fn new(ctl: Control) -> Result<Self> {
        if ctl.medium != b'd' || !matches!(ctl.compression, 0 | b'z') {
            return Err(UNSUPPORTED);
        }
        let expected = match ctl.format {
            24 | 32 => {
                let bytes = pixels(ctl.width, ctl.height)? * (ctl.format as usize / 8);
                if ctl.size != 0 && ctl.size as usize != bytes {
                    return Err(INVALID);
                }
                Some(bytes)
            }
            100 => {
                if ctl.size as usize > MAX_IMAGE_BYTES {
                    return Err(LIMIT);
                }
                if ctl.size == 0 && ctl.compression != 0 {
                    return Err(INVALID);
                }
                (ctl.size != 0).then_some(ctl.size as usize)
            }
            _ => return Err(UNSUPPORTED),
        };
        let input_limit = if ctl.compression == 0 {
            expected.unwrap_or(MAX_IMAGE_BYTES)
        } else {
            MAX_IMAGE_BYTES
        };
        Ok(Self {
            ctl,
            expected,
            input_limit,
            data: Vec::new(),
            padded: false,
        })
    }

    pub fn append(&mut self, payload: &[u8]) -> Result<()> {
        if payload.len() > 4096 {
            return Err(LIMIT);
        }
        if payload.is_empty() {
            return Ok(());
        }
        if self.padded || !payload.len().is_multiple_of(4) {
            return Err(INVALID);
        }
        self.padded = payload.ends_with(b"=");
        let padding = usize::from(self.padded) + usize::from(payload.ends_with(b"=="));
        let n = payload.len() / 4 * 3 - padding;
        let start = self.data.len();
        let end = start + n;
        if end > self.input_limit {
            return Err(if end > MAX_IMAGE_BYTES {
                LIMIT
            } else {
                INVALID
            });
        }
        if end > self.data.capacity() {
            // Amortized growth without allowing Vec to double past the negotiated maximum.
            let target = end.max(self.data.capacity() * 2).min(self.input_limit);
            self.data
                .try_reserve_exact(target - start)
                .map_err(|_| LIMIT)?;
        }
        self.data.resize(end, 0);
        STANDARD
            .decode_slice(payload, &mut self.data[start..])
            .map_err(|_| INVALID)?;
        Ok(())
    }

    pub fn finish(self) -> Result<GraphicImage> {
        let mut data = self.data;
        if self.ctl.compression != 0 {
            // Output size is known from RGB dimensions or the mandatory S for compressed PNG.
            // Require both stream end (including Adler-32) and exact consumption, not just EOF.
            let mut zlib = Decompress::new(true);
            let mut decoded = Vec::new();
            decoded
                .try_reserve_exact(self.expected.ok_or(INVALID)?)
                .map_err(|_| LIMIT)?;
            let status = zlib
                .decompress_vec(&data, &mut decoded, FlushDecompress::Finish)
                .map_err(|_| INVALID)?;
            if status != Status::StreamEnd || zlib.total_in() != data.len() as u64 {
                return Err(INVALID);
            }
            data = decoded;
        }
        if self.expected.is_some_and(|n| n != data.len()) {
            return Err(INVALID);
        }
        let (width, height, rgba) = match self.ctl.format {
            100 => png(&data)?,
            24 => (self.ctl.width, self.ctl.height, rgba(data, ColorType::Rgb)?),
            _ => (self.ctl.width, self.ctl.height, data),
        };
        Ok(GraphicImage {
            id: 0,
            width,
            height,
            rgba,
        })
    }
}

fn png(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut decoder = Decoder::new_with_limits(
        Cursor::new(data),
        Limits {
            bytes: MAX_IMAGE_BYTES,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.ignore_checksums(false);
    decoder.set_transformations(Transformations::normalize_to_color8());
    let header = decoder.read_header_info().map_err(|_| INVALID)?;
    let (w, h) = (header.width, header.height);
    pixels(w, h)?;
    let mut reader = decoder.read_info().map_err(|_| INVALID)?;
    if reader.info().animation_control.is_some() {
        return Err(UNSUPPORTED);
    }
    let bytes = reader
        .output_buffer_size()
        .filter(|&n| n <= MAX_IMAGE_BYTES)
        .ok_or(LIMIT)?;
    let mut data = vec![0; bytes];
    let output = reader.next_frame(&mut data).map_err(|_| INVALID)?;
    if output.width != w || output.height != h || output.bit_depth != BitDepth::Eight {
        return Err(INVALID);
    }
    reader.finish().map_err(|_| INVALID)?; // A valid IDAT alone is not a complete PNG.
    Ok((w, h, rgba(data, output.color_type)?))
}

fn rgba(data: Vec<u8>, color: ColorType) -> Result<Vec<u8>> {
    if color == ColorType::Rgba {
        return Ok(data);
    }
    let mut out = Vec::with_capacity(data.len() / color.samples() * 4);
    match color {
        ColorType::Grayscale => {
            for l in data {
                out.extend_from_slice(&[l, l, l, 255]);
            }
        }
        ColorType::GrayscaleAlpha => {
            for p in data.chunks_exact(2) {
                out.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        }
        ColorType::Rgb => {
            for p in data.chunks_exact(3) {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        _ => return Err(INVALID),
    }
    Ok(out)
}
