//! What a `moov` says about places in files, beside its chunk offsets (#822).
//!
//! Synthesis moves the audio payload, so everything that points into it has to move by
//! the same distance. `saio` is moved with the chunk offsets; a file that points
//! anywhere else, or has a track whose data is not in it, is refused.

use std::collections::HashSet;
use std::ops::Range;

use super::{
    FormatError, Result, be_unsigned, child_boxes, child_payloads, find_path, is_keyed_meta,
    meta_children, read_u32_be, read_u64_be,
};
use crate::convert::usize_from;

const SAIO: FormatError = FormatError::Mp4Unsupported("a `saio` box points outside the audio data");
const ILOC: FormatError =
    FormatError::Mp4Unsupported("an `iloc` box locates items by their place in the file");
const EXTERNAL: FormatError =
    FormatError::Mp4Unsupported("a track's audio is not in the file's `mdat` box");

/// Refuse a `moov` that names places synthesis cannot keep right, given the file range
/// of the audio payload.
pub(super) fn validate(moov: &[u8], mdat: Range<u64>) -> Result<()> {
    for (range, width) in saio_tables(moov)? {
        for at in range.step_by(width) {
            let offset = if width == 4 {
                read_u32_be(moov, at)?.into()
            } else {
                read_u64_be(moov, at)?
            };
            if !mdat.contains(&offset) {
                return Err(SAIO);
            }
        }
    }
    let mut holders = vec![moov];
    for trak in child_payloads(moov, b"trak") {
        holders.push(trak);
        holders.extend(child_payloads(trak, b"mdia"));
        if is_external(trak) {
            return Err(EXTERNAL);
        }
    }
    let metas = holders.into_iter().flat_map(|h| child_payloads(h, b"meta"));
    for meta in metas.filter(|meta| !is_keyed_meta(meta)) {
        let ilocs = child_payloads(meta_children(meta), b"iloc");
        if ilocs.into_iter().any(locates_by_file_offset) {
            return Err(ILOC);
        }
    }
    Ok(())
}

/// Where the offsets of each `saio` box in a `moov` payload are, and how wide each is
/// (§8.7.9): version and flags, a type and its parameter if flag 1 is set, a count,
/// and the offsets, which are of 64 bits from version 1.
pub(super) fn saio_tables(moov: &[u8]) -> Result<Vec<(Range<usize>, usize)>> {
    let mut tables = Vec::new();
    for t in child_boxes(moov)?.iter().filter(|b| &b.kind == b"trak") {
        let trak = t.payload(moov);
        let Some((start, len)) = find_path(trak, &[b"mdia", b"minf", b"stbl"])? else {
            continue;
        };
        let stbl = &trak[start..start + len];
        for b in child_boxes(stbl)?.iter().filter(|b| &b.kind == b"saio") {
            let saio = b.payload(stbl);
            let version_flags = read_u32_be(saio, 0).map_err(|_| SAIO)?;
            let width = if version_flags >> 24 == 0 { 4 } else { 8 };
            let count_at = if version_flags & 1 == 0 { 4 } else { 12 };
            let count = read_u32_be(saio, count_at).map_err(|_| SAIO)? as usize;
            let entries = count_at + 4;
            let entries_len = count.saturating_mul(width);
            if entries_len > saio.len() - entries {
                return Err(SAIO);
            }
            let base = t.payload_start() + start + b.payload_start() + entries;
            tables.push((base..base + entries_len, width));
        }
    }
    Ok(tables)
}

/// Does a sample description of `trak` say that its samples are somewhere other than
/// this file (§8.7.2)? One whose entry has no location is taken to mean this file,
/// whatever its flag says: some muxers leave the flag out, and players do not mind.
fn is_external(trak: &[u8]) -> bool {
    let table = |path: &[&[u8; 4]]| {
        let (start, len) = find_path(trak, path).ok()??;
        // Version and flags, and a count, precede the entries.
        child_boxes(trak[start..start + len].get(8..)?)
            .ok()
            .map(|entries| (start + 8, entries))
    };
    let Some((dref_at, dref)) = table(&[b"mdia", b"minf", b"dinf", b"dref"]) else {
        return false;
    };
    let Some((stsd_at, stsd)) = table(&[b"mdia", b"minf", b"stbl", b"stsd"]) else {
        return false;
    };
    // Only the descriptions that chunks use, by number from 1, count.
    let used: HashSet<u32> = find_path(trak, &[b"mdia", b"minf", b"stbl", b"stsc"])
        .ok()
        .flatten()
        .and_then(|(start, len)| trak[start..start + len].get(8..))
        .unwrap_or_default()
        .as_chunks::<12>()
        .0
        .iter()
        .map(|entry| u32::from_be_bytes([entry[8], entry[9], entry[10], entry[11]]))
        .collect();
    (1..).zip(&stsd).any(|(number, entry)| {
        if !used.is_empty() && !used.contains(&number) {
            return false;
        }
        let index = entry.payload(&trak[stsd_at..]).get(6..8);
        let index = index.map_or(0, |i| usize::from(u16::from_be_bytes([i[0], i[1]])));
        let Some(source) = index.checked_sub(1).and_then(|i| dref.get(i)) else {
            return false;
        };
        let body = source.payload(&trak[dref_at..]);
        match &source.kind {
            // The samples are in an `imda` box, by its number or its order.
            b"imdt" | b"snim" => true,
            _ => {
                body.get(3).is_some_and(|flags| flags & 1 == 0) && body[4..].iter().any(|&b| b != 0)
            }
        }
    })
}

/// Does an `iloc` box (§8.11.3) place any item by file offset? `true` as well for one
/// that cannot be read.
fn locates_by_file_offset(iloc: &[u8]) -> bool {
    items_by_file_offset(iloc).unwrap_or(true)
}

fn items_by_file_offset(iloc: &[u8]) -> Option<bool> {
    let mut at = 0;
    let mut take = |len: usize| -> Option<&[u8]> {
        let bytes = iloc.get(at..at + len)?;
        at += len;
        Some(bytes)
    };
    let version = be_unsigned(take(1)?);
    take(3)?;
    let sizes = be_unsigned(take(2)?);
    let nibble = |shift: u32| usize_from(sizes >> shift & 0xF);
    // The last is reserved in version 0, where no item gets as far as its extents.
    let (offset, length, base, index) = (nibble(12), nibble(8), nibble(4), nibble(0));
    let id_len = if version < 2 { 2 } else { 4 };
    let items = be_unsigned(take(id_len)?);
    for _ in 0..items {
        take(id_len)?;
        // Of three ways to place an item, 0 is by file offset, and the only one in
        // version 0. The others count from `idat` and from another item.
        let method = if version == 0 {
            0
        } else {
            be_unsigned(take(2)?) & 0xF
        };
        let by_file = method == 0;
        take(2)?;
        take(base)?;
        let extents = be_unsigned(take(2)?);
        if by_file && extents > 0 {
            return Some(true);
        }
        // At once: they may be of no size, and there may be billions.
        take(usize_from(extents) * (index + offset + length))?;
    }
    Some(false)
}
