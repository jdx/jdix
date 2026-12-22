//! Decode a version 2 or 3 packfile (gitformat-pack) into whole objects,
//! applying offset and reference deltas within the same pack.

use super::invalid;
use flate2::{Decompress, FlushDecompress, Status};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io;

pub(super) type Oid = [u8; 20];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }
}

/// Per-pack budgets.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub objects: usize,
    /// Inflated bytes across every entry and every resolved delta.
    pub inflated: usize,
}

/// Every object of one pack, addressed by its SHA-1 object ID.
#[derive(Default)]
pub(super) struct Objects {
    objects: Vec<(Kind, Vec<u8>)>,
    by_id: HashMap<Oid, usize>,
    consumed: Consumed,
}

/// What parsing a pack cost, counted as [Limits] counts it. Repeated
/// entries and deltas count although [Objects] keeps neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Consumed {
    pub entries: usize,
    pub inflated: usize,
}

impl Objects {
    pub(super) fn get(&self, id: &Oid) -> Option<(Kind, &[u8])> {
        self.by_id.get(id).map(|&index| {
            let (kind, data) = &self.objects[index];
            (*kind, data.as_slice())
        })
    }

    pub(super) fn consumed(&self) -> Consumed {
        self.consumed
    }

    /// Add an object read from a trusted local object database, keyed by
    /// the ID computed from its contents.
    pub(super) fn insert(&mut self, kind: Kind, data: Vec<u8>) -> Oid {
        let id = object_id(kind, &data);
        if !self.by_id.contains_key(&id) {
            self.by_id.insert(id, self.objects.len());
            self.objects.push((kind, data));
        }
        id
    }
}

pub(super) fn object_id(kind: Kind, data: &[u8]) -> Oid {
    let mut hasher = Sha1::new();
    hasher.update(kind.name());
    hasher.update(b" ");
    hasher.update(data.len().to_string());
    hasher.update([0]);
    hasher.update(data);
    hasher.finalize().into()
}

enum Raw {
    Whole(Kind, Vec<u8>),
    // The index of an earlier entry.
    Offset(usize, Vec<u8>),
    Reference(Oid, Vec<u8>),
}

enum Base {
    Entry(usize),
    Id(Oid),
}

/// Decode and authenticate a pack, then resolve every delta. The trailing
/// SHA-1 must match and nothing may follow it. Thin packs are rejected:
/// every base must be in the same pack.
pub(super) fn parse(pack: &[u8], limits: Limits) -> io::Result<Objects> {
    let Some((body, trailer)) = pack.split_last_chunk::<20>() else {
        return Err(invalid("truncated git pack"));
    };
    if Sha1::digest(body)[..] != trailer[..] {
        return Err(invalid("git pack checksum mismatch"));
    }
    let mut cursor = Cursor {
        bytes: body,
        pos: 0,
    };
    if cursor.take(4)? != b"PACK" {
        return Err(invalid("not a git pack"));
    }
    if !matches!(cursor.u32()?, 2 | 3) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported git pack version",
        ));
    }
    let count = cursor.u32()? as usize;
    if count > limits.objects {
        return Err(super::too_large("git pack exceeds the object limit"));
    }
    let mut budget = Budget(limits.inflated);
    let mut offsets = Vec::with_capacity(count);
    let mut raw = Vec::with_capacity(count);
    for _ in 0..count {
        let offset = cursor.pos;
        let (kind, size) = cursor.header()?;
        let entry = match kind {
            1..=4 => {
                let kind = [Kind::Commit, Kind::Tree, Kind::Blob, Kind::Tag][kind as usize - 1];
                Raw::Whole(kind, cursor.inflate(size, &mut budget)?)
            }
            6 => {
                let distance = cursor.offset()?;
                let base = offset
                    .checked_sub(distance)
                    .and_then(|base| offsets.binary_search(&base).ok())
                    .ok_or_else(|| invalid("git pack delta base is not an earlier entry"))?;
                Raw::Offset(base, cursor.inflate(size, &mut budget)?)
            }
            7 => {
                let base = cursor.take(20)?.try_into().expect("20 bytes");
                Raw::Reference(base, cursor.inflate(size, &mut budget)?)
            }
            _ => return Err(invalid("invalid git pack entry type")),
        };
        offsets.push(offset);
        raw.push(entry);
    }
    if cursor.pos != body.len() {
        return Err(invalid("trailing data in git pack"));
    }
    let mut objects = resolve(raw, &mut budget)?;
    objects.consumed = Consumed {
        entries: count,
        inflated: limits.inflated - budget.0,
    };
    Ok(objects)
}

// Resolve each delta once its base is known, in any order. Whole objects
// are added first. Each resolved entry wakes the deltas waiting on its
// entry index or object ID.
fn resolve(raw: Vec<Raw>, budget: &mut Budget) -> io::Result<Objects> {
    let mut objects = Objects::default();
    let add = |objects: &mut Objects, kind: Kind, data: Vec<u8>| {
        let id = object_id(kind, &data);
        // A repeated object keeps its first copy.
        let index = *objects.by_id.entry(id).or_insert_with(|| {
            objects.objects.push((kind, data));
            objects.objects.len() - 1
        });
        (index, id)
    };
    // Entry index to object index.
    let mut resolved: Vec<Option<usize>> = vec![None; raw.len()];
    let mut deltas: Vec<Option<(Base, Vec<u8>)>> = Vec::with_capacity(raw.len());
    let mut by_entry: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut by_id: HashMap<Oid, Vec<usize>> = HashMap::new();
    let mut done = Vec::new();
    for (index, entry) in raw.into_iter().enumerate() {
        deltas.push(match entry {
            Raw::Whole(kind, data) => {
                let (object, id) = add(&mut objects, kind, data);
                resolved[index] = Some(object);
                done.push((index, id));
                None
            }
            Raw::Offset(base, delta) => {
                by_entry.entry(base).or_default().push(index);
                Some((Base::Entry(base), delta))
            }
            Raw::Reference(id, delta) => {
                by_id.entry(id).or_default().push(index);
                Some((Base::Id(id), delta))
            }
        });
    }
    let mut ready = Vec::new();
    let mut wake = |ready: &mut Vec<usize>, index: usize, id: &Oid| {
        ready.extend(by_entry.remove(&index).unwrap_or_default());
        ready.extend(by_id.remove(id).unwrap_or_default());
    };
    for (index, id) in &done {
        wake(&mut ready, *index, id);
    }
    while let Some(index) = ready.pop() {
        let Some((base, delta)) = deltas[index].take() else {
            continue;
        };
        let base = match base {
            Base::Entry(entry) => resolved[entry],
            Base::Id(id) => objects.by_id.get(&id).copied(),
        }
        .expect("woken by its base");
        let (kind, data) = {
            let (kind, source) = &objects.objects[base];
            (*kind, apply(source, &delta, budget)?)
        };
        let (object, id) = add(&mut objects, kind, data);
        resolved[index] = Some(object);
        wake(&mut ready, index, &id);
    }
    if deltas.iter().any(Option::is_some) {
        return Err(invalid("git pack delta base is missing"));
    }
    Ok(objects)
}

struct Budget(usize);

impl Budget {
    fn charge(&mut self, bytes: usize) -> io::Result<()> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or_else(|| super::too_large("git pack exceeds the inflated size limit"))?;
        Ok(())
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        let bytes = self
            .bytes
            .get(self.pos..self.pos.saturating_add(len))
            .ok_or_else(|| invalid("truncated git pack"))?;
        self.pos += len;
        Ok(bytes)
    }

    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    // Type in bits 4-6 of the first byte, then a little-endian size.
    fn header(&mut self) -> io::Result<(u8, usize)> {
        let mut byte = self.byte()?;
        let kind = (byte >> 4) & 7;
        let mut size = (byte & 15) as u64;
        let mut shift = 4;
        while byte & 0x80 != 0 {
            byte = self.byte()?;
            if shift > 56 {
                return Err(invalid("invalid git pack entry size"));
            }
            size |= ((byte & 0x7f) as u64) << shift;
            shift += 7;
        }
        let size = usize::try_from(size).map_err(|_| invalid("invalid git pack entry size"))?;
        Ok((kind, size))
    }

    // The big-endian, offset-adjusted distance of an OFS_DELTA base.
    fn offset(&mut self) -> io::Result<usize> {
        let mut byte = self.byte()?;
        let mut distance = (byte & 0x7f) as usize;
        while byte & 0x80 != 0 {
            byte = self.byte()?;
            distance = distance
                .checked_add(1)
                .and_then(|d| d.checked_mul(128))
                .map(|d| d | (byte & 0x7f) as usize)
                .ok_or_else(|| invalid("invalid git pack delta offset"))?;
        }
        if distance == 0 {
            return Err(invalid("invalid git pack delta offset"));
        }
        Ok(distance)
    }

    // Inflate one zlib stream that must produce exactly `size` bytes.
    fn inflate(&mut self, size: usize, budget: &mut Budget) -> io::Result<Vec<u8>> {
        budget.charge(size)?;
        let input = &self.bytes[self.pos..];
        // One spare byte detects a stream longer than declared.
        let mut out = vec![0; size + 1];
        let mut zlib = Decompress::new(true);
        loop {
            let (read, written) = (zlib.total_in(), zlib.total_out());
            let status = zlib
                .decompress(
                    &input[read as usize..],
                    &mut out[written as usize..],
                    FlushDecompress::Finish,
                )
                .map_err(|_| invalid("corrupt git pack entry"))?;
            if status == Status::StreamEnd {
                break;
            }
            if zlib.total_in() == read && zlib.total_out() == written {
                return Err(invalid("corrupt git pack entry"));
            }
        }
        if zlib.total_out() != size as u64 {
            return Err(invalid("git pack entry size mismatch"));
        }
        out.truncate(size);
        self.pos += zlib.total_in() as usize;
        Ok(out)
    }
}

// A delta's little-endian base-128 size.
fn delta_size(delta: &[u8], pos: &mut usize) -> io::Result<usize> {
    let mut size = 0u64;
    let mut shift = 0;
    loop {
        let byte = *delta
            .get(*pos)
            .ok_or_else(|| invalid("truncated git delta"))?;
        *pos += 1;
        if shift > 56 {
            return Err(invalid("invalid git delta size"));
        }
        size |= ((byte & 0x7f) as u64) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return usize::try_from(size).map_err(|_| invalid("invalid git delta size"));
        }
    }
}

/// Apply one delta (gitformat-pack, "Deltified representation").
fn apply(base: &[u8], delta: &[u8], budget: &mut Budget) -> io::Result<Vec<u8>> {
    let mut pos = 0;
    if delta_size(delta, &mut pos)? != base.len() {
        return Err(invalid("git delta base size mismatch"));
    }
    let size = delta_size(delta, &mut pos)?;
    budget.charge(size)?;
    let mut out = Vec::with_capacity(size);
    while let Some(&op) = delta.get(pos) {
        pos += 1;
        if op & 0x80 != 0 {
            let mut field = |bits: u8, bytes: usize| -> io::Result<usize> {
                let mut value = 0;
                for i in 0..bytes {
                    if bits & (1 << i) != 0 {
                        let byte = *delta
                            .get(pos)
                            .ok_or_else(|| invalid("truncated git delta"))?;
                        pos += 1;
                        value |= (byte as usize) << (8 * i);
                    }
                }
                Ok(value)
            };
            let offset = field(op & 0x0f, 4)?;
            let len = match field((op >> 4) & 0x07, 3)? {
                0 => 0x10000,
                len => len,
            };
            let copy = offset
                .checked_add(len)
                .and_then(|end| base.get(offset..end))
                .ok_or_else(|| invalid("git delta copies outside its base"))?;
            out.extend_from_slice(copy);
        } else if op != 0 {
            let insert = delta
                .get(pos..pos + op as usize)
                .ok_or_else(|| invalid("truncated git delta"))?;
            pos += op as usize;
            out.extend_from_slice(insert);
        } else {
            return Err(invalid("reserved git delta instruction"));
        }
        if out.len() > size {
            return Err(invalid("git delta result size mismatch"));
        }
    }
    if out.len() != size {
        return Err(invalid("git delta result size mismatch"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
