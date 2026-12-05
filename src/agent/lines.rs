//! Native NDJSON framing, shared by a finite stdin stream and an append-only
//! file. At a live file's temporary EOF an incomplete record remains buffered.

use anyhow::{Result, ensure};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

pub const MAX_NATIVE_BYTES: usize = 16 * 1024 * 1024;

pub fn native_object(bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes)?;
    ensure!(value.is_object(), "expected a native JSON event object");
    Ok(value)
}

pub struct NativeLines<R> {
    reader: R,
    partial: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> NativeLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            partial: Vec::new(),
        }
    }

    pub fn has_partial(&self) -> bool {
        !self.partial.is_empty()
    }

    pub async fn next_record(&mut self) -> Result<Option<Value>> {
        let remaining = MAX_NATIVE_BYTES + 1 - self.partial.len();
        (&mut self.reader)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.partial)
            .await?;
        if self.partial.last() != Some(&b'\n') {
            ensure!(
                self.partial.len() <= MAX_NATIVE_BYTES,
                "native record exceeds 16 MiB"
            );
            return Ok(None);
        }
        let value = native_object(&self.partial)?;
        self.partial.clear();
        Ok(Some(value))
    }
}
