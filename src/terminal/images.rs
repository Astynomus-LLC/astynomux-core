//! Kitty APCs terminate here. Client-supplied names identify replaceable images;
//! wire ids identify immutable rasters and come from the terminal, not the screen.

mod control;
mod decode;
mod geometry;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::Size;
use crate::protocol::{GraphicImage, MAX_GRAPHICS_BYTES, MAX_PLACEMENTS, Placement};
use control::Control;
use decode::Upload;

type Error = &'static str;
type Result<T, E = Error> = std::result::Result<T, E>;
type Advance = Option<(u16, u16)>;
const INVALID: Error = "EINVAL:Invalid graphics command or data";
const UNSUPPORTED: Error = "ENOTSUP:Unsupported graphics feature";
const LIMIT: Error = "E2BIG:Graphics data exceeds limit";
const FULL: Error = "ENOSPC:Image store is full";
const MISSING: Error = "ENOENT:Image not found";
// A byte quota alone permits millions of individually addressable single pixels.
const MAX_RESOURCES: usize = MAX_PLACEMENTS;

struct Resource {
    image: Arc<GraphicImage>,
    client: u32,
    number: u32,
    placements: usize,
}

#[derive(Default)]
struct Resources {
    by_id: BTreeMap<u64, Resource>,
    by_client: BTreeMap<u32, u64>,
    bytes: usize,
    generated: u32,
}

impl Resources {
    fn resolve(&self, ctl: &Control) -> Option<u64> {
        if ctl.id != 0 {
            return self.by_client.get(&ctl.id).copied();
        }
        if ctl.number == 0 {
            return None;
        }
        self.by_id
            .iter()
            .rev()
            .find(|(_, r)| r.number == ctl.number)
            .map(|(&id, _)| id)
    }

    fn generate_client_id(&mut self) -> u32 {
        loop {
            self.generated = self
                .generated
                .checked_sub(1)
                .filter(|&n| n != 0)
                .unwrap_or(u32::MAX);
            if !self.by_client.contains_key(&self.generated) {
                return self.generated;
            }
        }
    }

    fn remove(&mut self, id: u64) {
        let r = self.by_id.remove(&id).unwrap();
        self.bytes -= r.image.rgba.len();
        if r.client != 0 {
            self.by_client.remove(&r.client);
        }
    }

    // Prefer the oldest unplaced named images. Never partially evict or remove
    // a visible image on a malformed or oversized replacement.
    fn make_room(&mut self, bytes: usize, old: Option<u64>) -> Result<()> {
        let mut count = self.by_id.len() + 1 - usize::from(old.is_some());
        let mut total = self.bytes + bytes - old.map_or(0, |id| self.by_id[&id].image.rgba.len());
        if count <= MAX_RESOURCES && total <= MAX_GRAPHICS_BYTES {
            return Ok(());
        }
        let mut evict = Vec::new();
        for (&id, r) in &self.by_id {
            if Some(id) == old || r.placements != 0 {
                continue;
            }
            evict.push(id);
            count -= 1;
            total -= r.image.rgba.len();
            if count <= MAX_RESOURCES && total <= MAX_GRAPHICS_BYTES {
                for id in evict {
                    self.remove(id);
                }
                return Ok(());
            }
        }
        Err(FULL)
    }
}

struct Entry {
    pid: u32,
    placement: Placement,
}

#[derive(Default)]
pub(super) struct Images {
    storage: Resources,
    placed: Vec<Entry>,
    pending: Option<Upload>,
}

impl Images {
    pub(super) fn cancel_pending(&mut self) {
        self.pending = None;
    }

    pub(super) fn placements(&self) -> impl Iterator<Item = &Placement> {
        self.placed.iter().map(|e| &e.placement)
    }

    pub(super) fn image(&self, id: u64) -> Option<&Arc<GraphicImage>> {
        self.storage.by_id.get(&id).map(|r| &r.image)
    }

    pub(super) fn adjust(&mut self, mut f: impl FnMut(&mut Placement) -> bool) {
        self.placed.retain_mut(|e| {
            if f(&mut e.placement) {
                return true;
            }
            let id = e.placement.image;
            let r = self.storage.by_id.get_mut(&id).unwrap();
            r.placements -= 1;
            if r.placements == 0 && r.client == 0 {
                self.storage.remove(id);
            }
            false
        });
    }

    pub(super) fn command(
        &mut self,
        frame: &[u8],
        col: u16,
        row: i32,
        size: Size,
        next_id: &mut u64,
    ) -> (Option<String>, Advance) {
        let Some(body) = frame
            .strip_prefix(b"\x1b_G")
            .and_then(|b| b.strip_suffix(b"\x1b\\"))
        else {
            self.cancel_pending();
            return (None, None);
        };
        let (header, data) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        let (mut ctl, parsed) = Control::parse(header);
        // Feature discovery is optional; do not claim support for features we do
        // not report, and do not disturb an upload with this out-of-band query.
        if ctl.action == b'q' && ctl.has(b'e') {
            return (None, None);
        }
        let pending = self.pending.take();
        let upload = if ctl.continuation() {
            let Some(mut upload) = pending else {
                return (None, None);
            };
            if ctl.has(b'q') {
                upload.ctl.quiet = ctl.quiet;
            }
            upload.ctl.more = ctl.more;
            ctl = upload.ctl;
            Some(upload)
        } else {
            None
        };
        let result = parsed.and_then(|()| match ctl.action {
            b't' | b'T' | b'q' => {
                if ctl.action == b'q' && ctl.id == 0 {
                    return Err(INVALID);
                }
                let mut upload = match upload {
                    Some(upload) => upload,
                    None => Upload::new(ctl)?,
                };
                upload.append(data)?;
                if ctl.more != 0 {
                    self.pending = Some(upload);
                    return Ok((false, None));
                }
                let image = upload.finish()?;
                let advance = if ctl.action == b'q' {
                    None
                } else {
                    self.install(&mut ctl, image, col, row, next_id)?
                };
                Ok((true, advance))
            }
            b'p' if data.is_empty() && ctl.more == 0 => {
                let id = self.storage.resolve(&ctl).ok_or(MISSING)?;
                let resource = &self.storage.by_id[&id];
                ctl.id = resource.client;
                let placement = ctl.placement(&resource.image, col, row)?;
                let replaced = (ctl.pid != 0)
                    .then(|| {
                        self.placed
                            .iter()
                            .position(|e| e.placement.image == id && e.pid == ctl.pid)
                    })
                    .flatten();
                if let Some(idx) = replaced {
                    self.placed.remove(idx);
                    self.storage.by_id.get_mut(&id).unwrap().placements -= 1;
                } else if self.placed.len() == MAX_PLACEMENTS {
                    return Err(FULL);
                }
                Ok((true, self.place(ctl, placement)))
            }
            b'd' if data.is_empty() && ctl.more == 0 => {
                self.delete(&ctl, col, row, size)?;
                Ok((false, None)) // Kitty never sends a success response to deletes.
            }
            b'd' | b'p' => Err(INVALID),
            _ => Err(UNSUPPORTED),
        });
        match result {
            Ok((ack, advance)) => (if ack { ctl.reply(None) } else { None }, advance),
            Err(error) => (ctl.reply(Some(error)), None),
        }
    }

    fn install(
        &mut self,
        ctl: &mut Control,
        mut image: GraphicImage,
        col: u16,
        row: i32,
        next_id: &mut u64,
    ) -> Result<Advance> {
        if ctl.action == b't' && ctl.id == 0 && ctl.number == 0 {
            return Ok(None);
        }
        let id = next_id.checked_add(1).ok_or(FULL)?;
        image.id = id;
        let placement = if ctl.action == b'T' {
            Some(ctl.placement(&image, col, row)?)
        } else {
            None
        };
        let old = self.storage.by_client.get(&ctl.id).copied();
        if placement.is_some()
            && self.placed.len() == MAX_PLACEMENTS
            && old.is_none_or(|r| self.storage.by_id[&r].placements == 0)
        {
            return Err(FULL);
        }
        self.storage.make_room(image.rgba.len(), old)?;
        if let Some(old) = old {
            self.placed.retain(|e| e.placement.image != old);
            self.storage.remove(old);
        }
        *next_id = id;
        if ctl.number != 0 {
            ctl.id = self.storage.generate_client_id();
        }
        if ctl.id != 0 {
            self.storage.by_client.insert(ctl.id, id);
        }
        self.storage.bytes += image.rgba.len();
        self.storage.by_id.insert(
            id,
            Resource {
                client: ctl.id,
                number: ctl.number,
                image: Arc::new(image),
                placements: 0,
            },
        );
        Ok(placement.and_then(|p| self.place(*ctl, p)))
    }

    fn place(&mut self, ctl: Control, placement: Placement) -> Advance {
        let advance = (ctl.no_move == 0).then_some((placement.cols, placement.rows));
        self.storage
            .by_id
            .get_mut(&placement.image)
            .unwrap()
            .placements += 1;
        let key = (placement.z, placement.image);
        let i = self
            .placed
            .partition_point(|e| (e.placement.z, e.placement.image) <= key);
        self.placed.insert(
            i,
            Entry {
                pid: if ctl.id == 0 { 0 } else { ctl.pid },
                placement,
            },
        );
        advance
    }

    fn delete(&mut self, ctl: &Control, col: u16, row: i32, size: Size) -> Result<()> {
        let kind = ctl.delete.to_ascii_lowercase();
        let hard = ctl.delete.is_ascii_uppercase();
        match kind {
            b'i' if ctl.id == 0 => return Err(INVALID),
            b'n' if ctl.number == 0 => return Err(INVALID),
            b'p' | b'q' if ctl.x == 0 || ctl.y == 0 => return Err(INVALID),
            b'x' if ctl.x == 0 => return Err(INVALID),
            b'y' if ctl.y == 0 => return Err(INVALID),
            b'r' if ctl.x > ctl.y => return Err(INVALID),
            b'a' | b'i' | b'n' | b'c' | b'p' | b'q' | b'r' | b'x' | b'y' | b'z' => (),
            _ => return Err(UNSUPPORTED),
        }
        let target = self.storage.resolve(ctl);
        let (x, y) = if kind == b'c' {
            (i64::from(col), i64::from(row))
        } else {
            (i64::from(ctl.x) - 1, i64::from(ctl.y) - 1)
        };
        let range = ctl.x..=ctl.y;
        let storage = &mut self.storage;
        self.placed.retain(|e| {
            let p = &e.placement;
            let left = i64::from(p.col);
            let top = i64::from(p.row);
            let hit_x = (left..left + i64::from(p.cols)).contains(&x);
            let hit_y = (top..top + i64::from(p.rows)).contains(&y);
            let hit = match kind {
                b'a' => {
                    p.col < size.cols()
                        && top < i64::from(size.rows())
                        && top + i64::from(p.rows) > 0
                }
                b'i' | b'n' => Some(p.image) == target && (ctl.pid == 0 || ctl.pid == e.pid),
                b'c' | b'p' => hit_x && hit_y,
                b'q' => hit_x && hit_y && p.z == ctl.z,
                b'x' => hit_x,
                b'y' => hit_y,
                b'z' => p.z == ctl.z,
                _ => {
                    let client = storage.by_id[&p.image].client;
                    client != 0 && range.contains(&client)
                }
            };
            if !hit {
                return true;
            }
            let r = storage.by_id.get_mut(&p.image).unwrap();
            r.placements -= 1;
            if r.placements == 0 && (hard || r.client == 0) {
                storage.remove(p.image);
            }
            false
        });
        // A hard delete by name also applies to an upload that was never placed.
        if hard && matches!(kind, b'i' | b'n') && ctl.pid == 0 {
            if let Some(id) =
                target.filter(|id| storage.by_id.get(id).is_some_and(|r| r.placements == 0))
            {
                storage.remove(id);
            }
        } else if hard && kind == b'r' {
            let unused: Vec<_> = storage
                .by_client
                .range(range)
                .map(|(_, &id)| id)
                .filter(|id| storage.by_id[id].placements == 0)
                .collect();
            for id in unused {
                storage.remove(id);
            }
        }
        Ok(())
    }
}
