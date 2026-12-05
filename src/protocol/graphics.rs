//! A pane uses one display-independent pixel grid, even with no viewers or
//! several viewers with different fonts and backing scales. IDs name immutable
//! rasters within a single pane generation, not application-supplied Kitty IDs.
use std::fmt;

use base64::{Engine as _, display::Base64Display, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub const GRAPHIC_CELL_WIDTH: u32 = 8;
pub const GRAPHIC_CELL_HEIGHT: u32 = 16;
/// Leave one guard texel per edge on a portable 4096-pixel GPU texture.
pub const MAX_IMAGE_DIMENSION: u32 = 4094;
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_GRAPHICS_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PLACEMENTS: usize = 4096;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphicImage {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    /// Straight-alpha sRGB RGBA8, top to bottom, no stride padding.
    #[serde(serialize_with = "encode", deserialize_with = "decode")]
    pub rgba: Vec<u8>,
}

fn encode<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&Base64Display::new(bytes, &STANDARD))
}

fn decode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    struct Pixels;
    impl de::Visitor<'_> for Pixels {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("standard base64 RGBA8 pixels")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
            if value.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
                return Err(E::custom("image exceeds byte limit"));
            }
            STANDARD.decode(value).map_err(E::custom)
        }
    }
    deserializer.deserialize_str(Pixels)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub image: u64,
    pub col: u16,
    /// Signed offset from the live screen's first row; negative in history.
    pub row: i32,
    pub cols: u16,
    pub rows: u16,
    /// Source pixel rectangle (x, y, width, height) in the referenced raster.
    pub source: [u32; 4],
    /// Destination pixel rectangle relative to the top left of the cell box.
    pub destination: [u32; 4],
    pub z: i32,
}
