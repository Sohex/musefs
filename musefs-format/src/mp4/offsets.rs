//! What a `moov` says about places in files, beside its chunk offsets (#822).
//!
//! Synthesis moves the audio payload, so everything that points into it has to move by
//! the same distance. `saio` is moved with the chunk offsets; a file that points
//! anywhere else, or has a track whose data is not in it, is refused.

use std::collections::HashSet;
use std::ops::Range;

use super::{
    FormatError, Result, be_unsigned, child_boxes, child_boxes_lenient, child_payloads, find_path,
    is_keyed_meta, meta_children, read_u32_be, read_u64_be,
};
use crate::convert::usize_from;

const SAIO: FormatError = FormatError::Mp4Unsupported("a `saio` box points outside the audio data");
const ILOC: FormatError =
    FormatError::Mp4Unsupported("an `iloc` box locates items by their place in the file");
const EXTERNAL: FormatError =
    FormatError::Mp4Unsupported("a track's audio is not in the file's `mdat` box");

const SAMPLES: FormatError = FormatError::Damaged("its sample tables point outside the `mdat` box");
const SAMPLE_TABLES: FormatError = FormatError::Damaged("its sample tables cannot be read");
const SEVERAL_TABLES: FormatError =
    FormatError::Damaged("a track has two of a box that it can have one of");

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
        if let Some((start, len)) = find_path(trak, &[b"mdia", b"minf", b"stbl"])?
            && !samples_within(&trak[start..start + len], &mdat).ok_or(SAMPLE_TABLES)?
        {
            return Err(SAMPLES);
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

/// Refuse a track that has two of any box that is read of it, or on the way to one. One player
/// goes by the first and another by the last, so what is made sure of one would say nothing of
/// the other. The sizes of samples are in one of two kinds of box, and so are chunk offsets.
pub(super) fn one_of_each(trak: &[u8]) -> Result<()> {
    /// A box, those in it of which there can be one, and where to go on in it.
    struct Within(&'static [&'static [[u8; 4]]], &'static [([u8; 4], Within)]);
    const TRAK: Within = Within(
        &[&[*b"mdia"]],
        &[(
            *b"mdia",
            Within(&[&[*b"hdlr"], &[*b"minf"]], &[(*b"minf", MINF)]),
        )],
    );
    const MINF: Within = Within(
        &[&[*b"dinf"], &[*b"stbl"]],
        &[
            (*b"dinf", Within(&[&[*b"dref"]], &[])),
            (*b"stbl", Within(STBL, &[])),
        ],
    );
    const STBL: &[&[[u8; 4]]] = &[
        &[*b"stsd"],
        &[*b"stsc"],
        &[*b"stsz", *b"stz2"],
        &[*b"stco", *b"co64"],
    ];
    fn any_twice(payload: &[u8], Within(ones, deeper): &Within) -> bool {
        let boxes = child_boxes_lenient(payload);
        let count = |kinds: &[[u8; 4]]| boxes.iter().filter(|b| kinds.contains(&b.kind)).count();
        ones.iter().any(|kinds| count(kinds) > 1)
            || deeper.iter().any(|(kind, within)| {
                let inner = boxes.iter().find(|b| b.kind == *kind);
                inner.is_some_and(|b| any_twice(b.payload(payload), within))
            })
    }
    if any_twice(trak, &TRAK) {
        return Err(SEVERAL_TABLES);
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

/// Are all samples of a track inside `mdat` (#859)? `None` where its tables cannot be read.
///
/// Its samples lie in chunks. Each chunk starts at an offset (`stco`, `co64`), holds as
/// many samples as `stsc` says, and these follow each other at the sizes in `stsz` or
/// `stz2`. A track without sizes has no samples.
///
/// A size of 1 for each is what QuickTime gives audio whose samples take more, as PCM does,
/// or less, as ADPCM does. The sample description says how much, if it is of a version that
/// has room for it, or of PCM ([`framing`]). If not, only the start of each chunk is checked.
///
/// How many samples there are says nothing of those, nor of any that last one tick each and
/// have such a description: players go by that, and play each chunk in full. Of anything
/// else they play no more than have a size.
fn samples_within(stbl: &[u8], mdat: &Range<u64>) -> Option<bool> {
    let table = |kind| child_payloads(stbl, kind).first().copied();
    let sizes = match (table(b"stsz"), table(b"stz2")) {
        (Some(stsz), _) => Sizes::of_stsz(stsz)?,
        (None, Some(stz2)) => Sizes::of_stz2(stz2)?,
        (None, None) => return Some(true),
    };
    let (offsets, width) = match (table(b"stco"), table(b"co64")) {
        (Some(stco), _) => (stco, 4),
        (None, Some(co64)) => (co64, 8),
        // Synthesis refuses a track without either, whatever its sizes.
        (None, None) => return None,
    };
    let chunks = entries(offsets, width)?
        .chunks_exact(width)
        .map(be_unsigned);
    let runs = entries(table(b"stsc")?, 12)?;
    let runs: Vec<_> = runs.as_chunks::<12>().0.iter().map(run).collect();
    let framing = table(b"stsd").and_then(framing);
    // `stts`: a count of entries, and of each how many samples last how long.
    let by_tick = table(b"stts").is_some_and(|stts| {
        read_u32_be(stts, 4).is_ok_and(|n| n == 1) && read_u32_be(stts, 12).is_ok_and(|n| n == 1)
    });
    let in_full = framing
        .filter(|(frames, _)| *frames == 1 || by_tick || matches!(sizes.each, Each::Alike(1)));
    let has_samples = sizes.count > 0 || in_full.is_some() && chunks.len() > 0;
    if has_samples && !are_in_order(&runs) {
        return None;
    }
    let mut runs = runs.into_iter().map(|[first, samples, _]| (first, samples));
    let mut next_run = runs.next();
    let mut per_chunk = 0;
    let mut sample = 0;
    for (number, start) in (1..).zip(chunks) {
        while let Some((_, samples)) = next_run.filter(|&(first, _)| first <= number) {
            per_chunk = samples;
            next_run = runs.next();
        }
        let samples = per_chunk.min(sizes.count - sample);
        let whole = in_full.map_or(Some(0), |(frames, bytes)| {
            (per_chunk / frames).checked_mul(bytes)
        });
        if samples == 0 && whole == Some(0) {
            continue;
        }
        let len = match (&sizes.each, framing) {
            (Each::Alike(1), Some((frames, bytes))) => (samples / frames).checked_mul(bytes),
            (Each::Alike(1), None) => Some(1),
            _ => Some(sizes.of(sample, samples)?),
        };
        let end = len.max(whole).filter(|_| len.is_some() && whole.is_some());
        let end = end.and_then(|len| start.checked_add(len));
        if start < mdat.start || end.is_none_or(|end| end > mdat.end) {
            return Some(false);
        }
        sample += samples;
    }
    // More samples than the chunks hold are nowhere, for a player as well.
    Some(true)
}

/// An entry of `stsc`: the first chunk that it is for, how many samples each has, and the
/// number of their description.
fn run(entry: &[u8; 12]) -> [u64; 3] {
    [&entry[..4], &entry[4..8], &entry[8..]].map(be_unsigned)
}

/// Do the entries of `stsc` say how many samples each chunk has? From the first chunk on,
/// each for later ones than the entry before it, and with samples and a description, both
/// counted from 1. A player guesses what is meant by any other, and may find samples in
/// chunks that have none by this.
fn are_in_order(runs: &[[u64; 3]]) -> bool {
    runs.first().is_some_and(|[first, ..]| *first == 1)
        && runs.is_sorted_by(|[before, ..], [after, ..]| before < after)
        && runs
            .iter()
            .all(|[_, samples, description]| *samples > 0 && *description > 0)
}

/// How many samples a packet of the track's audio holds, and how many bytes that is for all
/// channels together. It is in a QuickTime sound description of version 1 or 2, after the
/// fields that every version has. Of PCM the kind says it, with the fields that all have.
fn framing(stsd: &[u8]) -> Option<(u64, u64)> {
    const ENTRY: usize = 8;
    // With several, `stsc` says which one a chunk goes by.
    if read_u32_be(stsd, 4).ok()? != 1 {
        return None;
    }
    let at = |place: usize| read_u32_be(stsd, ENTRY + place).ok();
    let stated = match stsd.get(ENTRY + 16..ENTRY + 18)? {
        [0, 1] => at(36).zip(at(44)),
        // The fields for all have fixed values here.
        [0, 2] => {
            return at(68)
                .zip(at(64))
                .filter(|(samples, bytes)| *samples > 0 && *bytes > 0)
                .map(|(samples, bytes)| (samples.into(), bytes.into()));
        }
        _ => None,
    };
    if let Some((samples, bytes)) = stated.filter(|(samples, bytes)| *samples > 0 && *bytes > 0) {
        return Some((samples.into(), bytes.into()));
    }
    let channels = be_unsigned(stsd.get(ENTRY + 24..ENTRY + 26)?);
    let bits = be_unsigned(stsd.get(ENTRY + 26..ENTRY + 28)?);
    let width = match stsd.get(ENTRY + 4..ENTRY + 8)? {
        b"ulaw" | b"alaw" => 1,
        b"in24" => 3,
        b"in32" | b"fl32" => 4,
        b"fl64" => 8,
        b"NONE" | b"raw " | b"twos" | b"sowt" | b"ipcm" | b"fpcm" => bits / 8,
        _ => return None,
    };
    let bytes = channels * width;
    (bytes > 0).then_some((1, bytes))
}

/// The entries of a table after its version, flags and count, `width` bytes each.
fn entries(table: &[u8], width: usize) -> Option<&[u8]> {
    let count = read_u32_be(table, 4).ok()? as usize;
    table.get(8..)?.get(..count.checked_mul(width)?)
}

/// The sizes of a track's samples.
struct Sizes<'a> {
    count: u64,
    each: Each<'a>,
}

enum Each<'a> {
    Alike(u64),
    /// So many bits for each.
    Listed(&'a [u8], u64),
}

impl<'a> Sizes<'a> {
    fn of_stsz(stsz: &'a [u8]) -> Option<Self> {
        let size = read_u32_be(stsz, 4).ok()?;
        let count = u64::from(read_u32_be(stsz, 8).ok()?);
        if size > 0 {
            let each = Each::Alike(size.into());
            return Some(Sizes { count, each });
        }
        Self::listed(count, stsz, 32)
    }

    fn of_stz2(stz2: &'a [u8]) -> Option<Self> {
        let bits = u64::from(*stz2.get(7)?);
        if ![4, 8, 16].contains(&bits) {
            return None;
        }
        Self::listed(read_u32_be(stz2, 8).ok()?.into(), stz2, bits)
    }

    fn listed(count: u64, table: &'a [u8], bits: u64) -> Option<Self> {
        let list = table.get(12..)?;
        if (list.len() as u64) * 8 < count * bits {
            return None;
        }
        let each = Each::Listed(list, bits);
        let sizes = Sizes { count, each };
        // Listed or not, sizes of 1 may stand for others: see `samples_within`.
        if (0..count).all(|n| sizes.of(n, 1) == Some(1)) {
            let each = Each::Alike(1);
            return Some(Sizes { count, each });
        }
        Some(sizes)
    }

    /// What `samples` samples from number `first` on take. `None` if it overflows.
    fn of(&self, first: u64, samples: u64) -> Option<u64> {
        match self.each {
            Each::Alike(size) => size.checked_mul(samples),
            Each::Listed(list, 4) => Some(
                (first..first + samples)
                    .map(|n| {
                        let pair = list[usize_from(n / 2)];
                        u64::from(if n % 2 == 0 { pair >> 4 } else { pair & 0xF })
                    })
                    .sum(),
            ),
            Each::Listed(list, bits) => {
                let width = usize_from(bits / 8);
                let list = &list[usize_from(first) * width..usize_from(first + samples) * width];
                Some(list.chunks_exact(width).map(be_unsigned).sum())
            }
        }
    }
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
