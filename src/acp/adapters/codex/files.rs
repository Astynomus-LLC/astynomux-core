//! `diff` is full text for Add and Delete, a numbered unified diff for Update.
//! Streaming previews may instead contain unnumbered `@@` argument fragments
//! (and an empty placeholder for a deletion). They are useful tool arguments,
//! not authoritative full-file images. Nothing here writes to the workspace.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::Output;

#[derive(Default)]
pub(super) struct Files {
    // Relative preview paths and absolute canonical item paths can denote the
    // same file. A failed scoped read is unknown, never an absent preimage.
    before: HashMap<PathBuf, Option<Option<String>>>,
    pub changes: Value,
}

impl Files {
    async fn capture(&mut self, cwd: &Path, path: &str, out: &Output) {
        let key = cwd.join(path);
        if let std::collections::hash_map::Entry::Vacant(entry) = self.before.entry(key) {
            entry.insert(out.snapshot(path).await.ok());
        }
    }

    pub async fn project(
        &mut self,
        cwd: &Path,
        changes: Value,
        preview: bool,
        status: &str,
        out: &Output,
    ) -> (Value, Value) {
        let mut locations = Vec::new();
        let mut content = Vec::new();
        for change in changes.as_array().into_iter().flatten() {
            let (Some(path), Some(diff)) = (change["path"].as_str(), change["diff"].as_str())
            else {
                continue;
            };
            locations.push(json!({"path":path}));
            match change["kind"]["type"].as_str() {
                Some("delete") => {
                    // Actual started/completed FileChange records contain the
                    // deleted text, even if the native CLI already removed it.
                    if !preview {
                        content.push(block(path, Some(diff), ""));
                    }
                }
                Some("add") => {
                    // Codex can overwrite a file with an Add. Where possible
                    // use a pre-execution snapshot rather than inventing absence.
                    if status == "inProgress" {
                        self.capture(cwd, path, out).await;
                    }
                    if !preview {
                        match self.before.get(&cwd.join(path)) {
                            Some(Some(before)) if before.as_deref() != Some(diff) => {
                                content.push(block(path, before.as_deref(), diff))
                            }
                            // Without any snapshot the native item still explicitly
                            // reports an addition, not a host-observed write.
                            None => content.push(block(path, None, diff)),
                            _ => {} // read failed, or the disk already contains the new text
                        }
                    }
                }
                Some("update") => {
                    let dest = change["kind"]["move_path"]
                        .as_str()
                        .filter(|d| cwd.join(d) != cwd.join(path));
                    let patch = if let Some(dest) = dest {
                        locations.push(json!({"path":dest}));
                        if status == "inProgress" {
                            self.capture(cwd, dest, out).await;
                        }
                        diff.strip_suffix(&format!("\n\nMoved to: {dest}"))
                            .unwrap_or(diff)
                    } else {
                        diff
                    };
                    if status == "inProgress" {
                        self.capture(cwd, path, out).await;
                    }
                    let before = self
                        .before
                        .get(&cwd.join(path))
                        .and_then(|s| s.as_ref()?.as_deref());
                    // Even item/started can race the write. Insertion-only or
                    // repeated-text hunks may fit BOTH directions. Delay that
                    // preview until the terminal snapshot resolves the ambiguity.
                    if patch.is_empty() && dest.is_none() {
                        continue;
                    }
                    let mut images = before.and_then(|s| {
                        let new = transform(s, patch, false)?;
                        if new != s && status != "declined" && transform(s, patch, true).is_some() {
                            return None;
                        }
                        Some((s.to_owned(), new))
                    });
                    if status == "completed"
                        && images.is_none()
                        && let Ok(Some(new)) = out.snapshot(dest.unwrap_or(path)).await
                        && let Some(old) = transform(&new, patch, true)
                    {
                        images = Some((old, new));
                    }
                    if let Some((old, new)) = images {
                        if let Some(dest) = dest {
                            content.push(block(path, Some(&old), ""));
                            if let Some(Some(dest_before)) = self.before.get(&cwd.join(dest)) {
                                content.push(block(dest, dest_before.as_deref(), &new));
                            }
                        } else {
                            content.push(block(path, Some(&old), &new));
                        }
                    }
                }
                _ => {}
            }
        }
        self.changes = changes;
        (Value::Array(locations), Value::Array(content))
    }
}

fn block(path: &str, old: Option<&str>, new: &str) -> Value {
    json!({"type":"diff","path":path,"oldText":old,"newText":new})
}

// (zero-based boundary before a hunk, number of physical lines). For a
// zero-length range, the unified format already names the preceding line.
fn range(s: &str, sign: char) -> Option<(usize, usize)> {
    let s = s.strip_prefix(sign)?;
    let (start, count) = s.split_once(',').unwrap_or((s, "1"));
    let start: usize = start.parse().ok()?;
    let count: usize = count.parse().ok()?;
    Some((
        if count == 0 {
            start
        } else {
            start.checked_sub(1)?
        },
        count,
    ))
}

// The producer (similar::TextDiff::from_lines) tokenizes CR, CRLF and LF.
// Keep all terminators attached so mixed-EOL and classic Mac text round-trip.
fn physical_lines(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let end = text.find(['\r', '\n']).map_or(text.len(), |i| {
            i + if text[i..].starts_with("\r\n") { 2 } else { 1 }
        });
        let (line, rest) = text.split_at(end);
        text = rest;
        Some(line)
    })
}

/// Apply to a *string* only. Exact coordinates, hunk counts, removed/context
/// bytes and newline markers must agree; no fuzz, trimming or line rejoining.
fn transform(image: &str, patch: &str, reverse: bool) -> Option<String> {
    if patch.is_empty() {
        return Some(image.to_owned());
    } // pure move
    let mut lines = physical_lines(image);
    let mut patch = physical_lines(patch).peekable();
    if patch.peek()?.starts_with("--- ") {
        patch.next();
        patch.next()?.strip_prefix("+++ ")?;
    }
    let mut result = String::new();
    let (mut consumed, mut produced) = (0usize, 0usize);
    patch.peek()?;
    while let Some(header) = patch.next() {
        let (ranges, _) = header.strip_prefix("@@ ")?.split_once(" @@")?;
        let (old, new) = ranges.split_once(' ')?;
        let (old, new) = (range(old, '-')?, range(new, '+')?);
        let ((src, mut take), (dst, mut emit)) = if reverse { (new, old) } else { (old, new) };
        let skip = src.checked_sub(consumed)?;
        if dst.checked_sub(produced)? != skip {
            return None;
        }
        for _ in 0..skip {
            result.push_str(lines.next()?);
        }
        consumed = src.checked_add(take)?;
        produced = dst.checked_add(emit)?;
        while take != 0 || emit != 0 {
            let record = patch.next()?;
            let (tag, mut data) = (record.as_bytes().first()?, record.get(1..)?);
            if patch
                .peek()
                .is_some_and(|s| s.trim_end_matches(['\r', '\n']) == "\\ No newline at end of file")
            {
                patch.next();
                data = data.strip_suffix('\n')?;
            }
            let (from, to) = match tag {
                b' ' => (true, true),
                b'-' => (!reverse, reverse),
                b'+' => (reverse, !reverse),
                _ => return None,
            };
            if from {
                take = take.checked_sub(1)?;
                if lines.next()? != data {
                    return None;
                }
            }
            if to {
                emit = emit.checked_sub(1)?;
                result.push_str(data);
            }
        }
    }
    for line in lines {
        result.push_str(line);
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_multihunk_preserves_crlf_and_unterminated_tail_in_both_directions() {
        let before = "a\r\nb\r\nc\r\ntail";
        let after = "A\r\nb\r\nc\r\n";
        let patch = "@@ -1 +1 @@\n-a\r\n+A\r\n@@ -4 +3,0 @@\n-tail\n\\ No newline at end of file\n";
        assert_eq!(transform(before, patch, false).as_deref(), Some(after));
        assert_eq!(transform(after, patch, true).as_deref(), Some(before));
        assert_eq!(
            transform("a\rb\n", "@@ -1 +1 @@\n-a\r+A\r", false).as_deref(),
            Some("A\rb\n")
        );
        for invalid in [
            "@@\n-a\n+b\n",
            "@@ -1,2 +1 @@\n-a\r\n+A\r\n",
            "@@ -1 +2 @@\n-a\r\n+A\r\n",
            "@@ -1 +1 @@\n-a\n+A\n",
        ] {
            assert_eq!(transform(before, invalid, false), None);
        }
    }
}
