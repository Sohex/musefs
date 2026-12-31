use std::borrow::Cow;

use std::ops::Range;

use super::{
    ArtInput, BinaryTagInput, BoxRef, FormatError, Mp4Scan, RegionLayout, Result, Segment,
    TagInput, child_boxes, child_boxes_lenient, find_path, is_keyed_meta, offsets, read_box,
    read_u32_be, read_u64_be, size,
};

pub(super) fn boxed(kind: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>> {
    let size = u32::try_from(8 + payload.len()).map_err(|_| FormatError::TooLarge)?;
    let mut v = size.to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    Ok(v)
}

/// Build a UTF-8 `data` sub-box: a `1u32` type tag (UTF-8), a `0u32` locale, then
/// the value bytes, wrapped as a `data` box. Shared by `text_atom` and
/// `freeform_atom`, whose value lists emit one of these per value.
fn utf8_data_box(value: &str) -> Result<Vec<u8>> {
    let mut data = 1u32.to_be_bytes().to_vec(); // type 1 = UTF-8
    data.extend_from_slice(&0u32.to_be_bytes()); // locale
    data.extend_from_slice(value.as_bytes());
    boxed(b"data", &data)
}

fn text_atom(kind: &[u8; 4], values: &[&str]) -> Result<Vec<u8>> {
    let mut inner = Vec::new();
    for v in values {
        inner.extend(utf8_data_box(v)?);
    }
    boxed(kind, &inner)
}

fn number_atom(kind: &[u8; 4], number: u16, total: u16, width: usize) -> Result<Vec<u8>> {
    debug_assert!(
        width >= 6,
        "number_atom width must hold the 2-byte reserved prefix + number + total"
    );
    let mut data = 0u32.to_be_bytes().to_vec(); // type 0 = binary
    data.extend_from_slice(&0u32.to_be_bytes()); // locale
    let mut body = vec![0u8, 0];
    body.extend_from_slice(&number.to_be_bytes());
    body.extend_from_slice(&total.to_be_bytes());
    body.resize(width, 0);
    data.extend_from_slice(&body);
    boxed(kind, &boxed(b"data", &data)?)
}

/// Emit an iTunes integer atom (`tmpo`/`cpil`/`pgap`/`stik`): a `data` sub-box of type
/// code 21 (signed big-endian integer) carrying the low `width` bytes of `n`.
fn integer_atom(kind: &[u8; 4], n: u64, width: usize) -> Result<Vec<u8>> {
    debug_assert!(
        (1..=8).contains(&width),
        "integer_atom width must be 1..=8 bytes"
    );
    let mut data = 21u32.to_be_bytes().to_vec(); // type 21 = signed BE integer
    data.extend_from_slice(&0u32.to_be_bytes()); // locale
    data.extend_from_slice(&n.to_be_bytes()[8 - width..]);
    boxed(kind, &boxed(b"data", &data)?)
}

/// Parse a canonical `tracknumber`/`discnumber` value into `(number, total)`:
/// `"N"` or `"N/M"` (the ID3 `TRCK`/`TPOS` shape), a missing total being 0. `None`
/// when either part is not a number the atom can hold.
fn parse_number_total(raw: &str) -> Option<(u16, u16)> {
    let (number, total) = raw.split_once('/').unwrap_or((raw, ""));
    let total = if total.is_empty() {
        0
    } else {
        total.parse().ok()?
    };
    Some((number.parse().ok()?, total))
}

/// Parse a value for an integer atom `width` bytes wide, `None` when it is not a
/// number or needs more bytes than that.
fn parse_integer(raw: &str, width: usize) -> Option<u64> {
    let n: u64 = raw.parse().ok()?;
    n.to_be_bytes()[..8 - width]
        .iter()
        .all(|&b| b == 0)
        .then_some(n)
}

/// The key a scan gives the item that `key` is written to.
fn item_key(key: &str) -> Cow<'_, str> {
    crate::tagmap::mp4_freeform_to_key("com.apple.iTunes", key)
        .unwrap_or(key)
        .into()
}

/// Emit an atom that holds a single number: `atom` over the first of `tags` whose
/// value it accepts. Every other value follows as a `----` freeform under its own
/// key, so none is dropped (#776).
fn single_value_atom(
    tags: &[&TagInput],
    atom: impl Fn(&str) -> Option<Result<Vec<u8>>>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut taken = false;
    let mut rest: Vec<&TagInput> = Vec::new();
    for tag in tags {
        match atom(&tag.value) {
            Some(bytes) if !taken => {
                out.extend(bytes?);
                taken = true;
            }
            _ => rest.push(tag),
        }
    }
    for same_key in rest.chunk_by(|a, b| a.key == b.key) {
        let values: Vec<&str> = same_key.iter().map(|t| t.value.as_str()).collect();
        out.extend(freeform_atom(
            "com.apple.iTunes",
            &same_key[0].key,
            &values,
        )?);
    }
    Ok(out)
}

/// Emit a `----` freeform atom: a `mean` and `name` sub-box (each with a 4-byte
/// FullBox prefix) followed by one UTF-8 `data` sub-box per value (the iTunes
/// multi-value convention). The scan path (`read_freeform`) reads every `data`
/// sub-box, so multi-value freeform tags round-trip completely.
fn freeform_atom(mean: &str, name: &str, values: &[&str]) -> Result<Vec<u8>> {
    let mut inner = Vec::new();
    let mut mean_body = 0u32.to_be_bytes().to_vec(); // version/flags
    mean_body.extend_from_slice(mean.as_bytes());
    inner.extend(boxed(b"mean", &mean_body)?);
    let mut name_body = 0u32.to_be_bytes().to_vec();
    name_body.extend_from_slice(name.as_bytes());
    inner.extend(boxed(b"name", &name_body)?);
    for v in values {
        inner.extend(utf8_data_box(v)?);
    }
    boxed(b"----", &inner)
}

/// Parse a `----:<mean>:<name>` opaque key back into `(mean, name)`. `name` may
/// contain `:` (only the first separator splits). `None` if not a freeform key.
fn parse_freeform_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("----:")?.split_once(':')
}

/// Inline framing for an opaque binary `----` atom whose `data` value
/// (`payload_len` bytes) streams next:
/// `[---- size][----][mean box][name box][data size][data][type 0][locale 0]`.
/// Mirrors `freeform_atom` but emits type code 0 (binary) and no value bytes — the
/// value is served from the DB as a `Segment::BinaryTag`.
pub(super) fn freeform_binary_prefix(mean: &str, name: &str, payload_len: u64) -> Result<Vec<u8>> {
    let mut mean_body = 0u32.to_be_bytes().to_vec(); // version/flags
    mean_body.extend_from_slice(mean.as_bytes());
    let mean_box = boxed(b"mean", &mean_body)?;
    let mut name_body = 0u32.to_be_bytes().to_vec();
    name_body.extend_from_slice(name.as_bytes());
    let name_box = boxed(b"name", &name_body)?;

    let data_size = size::checked_add(16, payload_len)?; // data header + type + locale + payload
    let inner_len = size::checked_sum([mean_box.len() as u64, name_box.len() as u64, data_size])?;

    let outer_len = size::checked_add(8, inner_len)?;
    let mut out = u32::try_from(outer_len)
        .map_err(|_| FormatError::TooLarge)?
        .to_be_bytes()
        .to_vec();
    out.extend_from_slice(b"----");
    out.extend_from_slice(&mean_box);
    out.extend_from_slice(&name_box);
    out.extend_from_slice(
        &u32::try_from(data_size)
            .map_err(|_| FormatError::TooLarge)?
            .to_be_bytes(),
    );
    out.extend_from_slice(b"data");
    out.extend_from_slice(&0u32.to_be_bytes()); // type 0 = binary/implicit
    out.extend_from_slice(&0u32.to_be_bytes()); // locale
    Ok(out)
}

/// Build the `udta` box as an ordered segment list: `Segment::Inline` for all box
/// framing, with each opaque `----` value and each cover image streamed from the DB
/// (`Segment::BinaryTag`/`Segment::ArtImage`) rather than materialized. Returns
/// `(segments, streamed_total)` where `streamed_total` sums every streamed payload
/// length (binary `----` values + art). Every enclosing box size
/// (`----`/`ilst`/`meta`/`udta`) accounts for `streamed_total` at the right nesting
/// depth, so the streamed bytes splice in correctly at read time.
///
/// `chpl` is the original `udta`'s Nero chapter-list box, complete with its
/// header, copied through verbatim after the regenerated `meta` (#672). It is
/// the one part of the old `udta` that is not rebuilt from the store: ffmpeg
/// writes a `chpl` alongside the chapter *track* by default, and a player that
/// reads only `chpl` would otherwise see an audiobook lose its chapters.
/// Copying is safe because `chpl` holds timestamps and titles — never a file
/// offset — so relocating `mdat` does not touch it.
pub(super) fn build_udta(
    tags: &[TagInput],
    binary_tags: &[BinaryTagInput],
    arts: &[ArtInput],
    chpl: Option<&[u8]>,
) -> Result<(Vec<Segment>, u64)> {
    let tags = crate::tagmap::join_totals(tags, item_key);
    let groups = crate::tagmap::group_by_field(&*tags, item_key);

    // ilst content: text atoms first (materialized), then opaque `----` (streamed),
    // then cover art (streamed). `ilst_inline` accumulates framing until a streamed
    // segment forces a flush.
    let mut ilst_inline: Vec<u8> = Vec::new();
    for (key, tags) in &groups {
        let values: Vec<&str> = tags.iter().map(|t| t.value.as_str()).collect();
        match crate::tagmap::key_to_mp4(key) {
            Some(crate::tagmap::Mp4Slot::Text(atom)) => {
                ilst_inline.extend(text_atom(atom, &values)?);
            }
            Some(crate::tagmap::Mp4Slot::Number(atom, width)) => {
                ilst_inline.extend(single_value_atom(tags, |value| {
                    let (n, total) = parse_number_total(value)?;
                    Some(number_atom(atom, n, total, width))
                })?);
            }
            Some(crate::tagmap::Mp4Slot::Integer(atom, width)) => {
                ilst_inline.extend(single_value_atom(tags, |value| {
                    Some(integer_atom(atom, parse_integer(value, width)?, width))
                })?);
            }
            Some(crate::tagmap::Mp4Slot::Freeform(mean, name)) => {
                ilst_inline.extend(freeform_atom(mean, name, &values)?);
            }
            None => ilst_inline.extend(match super::unlisted_atom(key) {
                Some(atom) => text_atom(&atom, &values)?,
                None => freeform_atom("com.apple.iTunes", key, &values)?,
            }),
        }
    }

    let mut ilst_segments: Vec<Segment> = Vec::new();
    let mut streamed_total: u64 = 0;

    for bt in binary_tags {
        if let Some(atom) = super::unlisted_atom(&bt.key) {
            let size = size::checked_add(8, bt.len.get())?;
            let size = u32::try_from(size).map_err(|_| FormatError::TooLarge)?;
            ilst_inline.extend_from_slice(&size.to_be_bytes());
            ilst_inline.extend_from_slice(&atom);
        } else if let Some((mean, name)) = parse_freeform_key(&bt.key) {
            ilst_inline.extend_from_slice(&freeform_binary_prefix(mean, name, bt.len.get())?);
        } else {
            // A key that no scan of an M4A gives; skip defensively (no double-store path).
            continue;
        }
        ilst_segments.push(Segment::Inline(std::mem::take(&mut ilst_inline)));
        ilst_segments.push(Segment::BinaryTag {
            payload_id: bt.payload_id,
            len: bt.len,
        });
        streamed_total = size::checked_add(streamed_total, bt.len.get())?;
    }

    if !arts.is_empty() {
        // One covr atom; each art is its own `data` child (the iTunes
        // convention for multiple artworks).
        let covr_size: u64 = arts.iter().try_fold(8u64, |acc, a| {
            size::checked_add(acc, size::checked_add(16, a.data_len.get())?)
        })?;
        ilst_inline.extend_from_slice(
            &u32::try_from(covr_size)
                .map_err(|_| FormatError::TooLarge)?
                .to_be_bytes(),
        );
        ilst_inline.extend_from_slice(b"covr");
        for a in arts {
            let type_code: u32 = if a.mime == "image/png" { 14 } else { 13 };
            let data_size = size::checked_add(16, a.data_len.get())?; // data header + type + locale + image
            ilst_inline.extend_from_slice(
                &u32::try_from(data_size)
                    .map_err(|_| FormatError::TooLarge)?
                    .to_be_bytes(),
            );
            ilst_inline.extend_from_slice(b"data");
            ilst_inline.extend_from_slice(&type_code.to_be_bytes());
            ilst_inline.extend_from_slice(&0u32.to_be_bytes()); // locale; image streams next
            ilst_segments.push(Segment::Inline(std::mem::take(&mut ilst_inline)));
            ilst_segments.push(Segment::ArtImage {
                art_id: a.art_id,
                len: a.data_len,
            });
            streamed_total = size::checked_add(streamed_total, a.data_len.get())?;
        }
    } else if !ilst_inline.is_empty() {
        ilst_segments.push(Segment::Inline(std::mem::take(&mut ilst_inline)));
    }

    let ilst_inline_len: u64 = ilst_segments
        .iter()
        .map(|s| match s {
            Segment::Inline(b) => b.len() as u64,
            _ => 0,
        })
        .sum();

    let mut hdlr_body = vec![0u8; 8];
    hdlr_body.extend_from_slice(b"mdir");
    hdlr_body.extend_from_slice(b"appl");
    hdlr_body.extend_from_slice(&[0u8; 9]);
    let hdlr = boxed(b"hdlr", &hdlr_body)?;

    // Box sizes. Each enclosing box adds its 8-byte header to the inline content of
    // its child and carries `streamed_total` through unchanged (the streamed bytes
    // live at the deepest level, inside ilst).
    let ilst_size = size::checked_sum([8, ilst_inline_len, streamed_total])?;
    let meta_inline_len = 4 + hdlr.len() as u64 + 8 + ilst_inline_len; // [vf][hdlr][ilst hdr][ilst inline]
    let meta_size = size::checked_sum([8, meta_inline_len, streamed_total])?;
    // [meta hdr][meta inline][chpl], the chpl copied verbatim after meta.
    let chpl_len = chpl.map_or(0, <[u8]>::len) as u64;
    let udta_inline_len = size::checked_sum([8, meta_inline_len, chpl_len])?;
    let udta_size = size::checked_sum([8, udta_inline_len, streamed_total])?;

    // MP4 box sizes are 32-bit. udta encloses all inner boxes, so converting it
    // first bounds them all; refuse oversized metadata at the format boundary
    // rather than emit a silently-truncated (corrupt) size field.
    let udta_size = u32::try_from(udta_size).map_err(|_| FormatError::TooLarge)?;
    let meta_size = u32::try_from(meta_size).map_err(|_| FormatError::TooLarge)?;
    let ilst_size = u32::try_from(ilst_size).map_err(|_| FormatError::TooLarge)?;

    // Leading framing: everything up to the start of ilst content.
    let mut header = udta_size.to_be_bytes().to_vec();
    header.extend_from_slice(b"udta");
    header.extend_from_slice(&meta_size.to_be_bytes());
    header.extend_from_slice(b"meta");
    header.extend_from_slice(&0u32.to_be_bytes()); // meta FullBox version/flags
    header.extend_from_slice(&hdlr);
    header.extend_from_slice(&ilst_size.to_be_bytes());
    header.extend_from_slice(b"ilst");

    // Merge the header into the first ilst inline segment (always Inline when present,
    // since streamed segments are preceded by their framing).
    let mut segments: Vec<Segment> = Vec::new();
    let mut lead = header;
    for seg in ilst_segments {
        match seg {
            Segment::Inline(b) => lead.extend_from_slice(&b),
            other => {
                segments.push(Segment::Inline(std::mem::take(&mut lead)));
                segments.push(other);
            }
        }
    }
    // The chpl closes the udta, after the meta box the ilst segments just ended.
    if let Some(chpl) = chpl {
        lead.extend_from_slice(chpl);
    }
    // `lead` is empty only when the loop's last segment was streamed (it was
    // `take`n) and there is no chpl; otherwise it still holds the udta/meta/ilst
    // header (when there are no streamed segments) or trailing framing. Pushing an
    // empty `lead` would produce an EmptySegment that fails layout validation, so
    // guard on non-empty.
    if !lead.is_empty() {
        segments.push(Segment::Inline(lead));
    }
    Ok((segments, streamed_total))
}

/// Re-emit a `trak` or `mdia` box (`b`, parsed from `container`) without the
/// QuickTime keyed-metadata `meta` children it holds, descending into `mdia`
/// when `descend` is set, so the track and media levels are both covered and
/// nothing deeper (#771). The size is rewritten in the header width the box was
/// written with — 8-byte, or 16-byte largesize.
///
/// The walk is lenient, the same walk `keyed_metas` reads with: the well-formed
/// prefix of children is re-emitted (minus keyed `meta`s) and everything from the
/// first unreadable child on is copied through verbatim. A strict walk would fail a
/// file for a garbled box in one of several `mdia`, and a verbatim copy would serve a keyed
/// `meta` the scan ingested. The scan refuses a track with several (#859), but that is not
/// for this to rely on.
fn without_keyed_meta(container: &[u8], b: BoxRef, descend: bool) -> Result<Vec<u8>> {
    let payload = b.payload(container);
    let children = child_boxes_lenient(payload);
    let mut body = Vec::with_capacity(payload.len());
    for c in &children {
        if &c.kind == b"meta" && is_keyed_meta(c.payload(payload)) {
            continue;
        }
        if descend && &c.kind == b"mdia" {
            body.extend(without_keyed_meta(payload, *c, false)?);
        } else {
            body.extend_from_slice(&payload[c.start..c.end()]);
        }
    }
    body.extend_from_slice(&payload[children.last().map_or(0, BoxRef::end)..]);

    let total = b.header_len + body.len();
    let mut out = Vec::with_capacity(total);
    if b.header_len == 16 {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&b.kind);
        out.extend_from_slice(&(total as u64).to_be_bytes());
    } else {
        out.extend_from_slice(
            &u32::try_from(total)
                .map_err(|_| FormatError::TooLarge)?
                .to_be_bytes(),
        );
        out.extend_from_slice(&b.kind);
    }
    out.extend(body);
    Ok(out)
}

/// Patch every `stco` (4-byte) or `co64` (8-byte) chunk offset in `kept` (the
/// moov children synthesis keeps) by `delta`. Errors if a 32-bit offset would
/// overflow.
///
/// Every track is walked, not just the first. A chaptered `.m4b` carries its
/// chapter text track's chunks in the same (single) `mdat` as the audio, so they
/// relocate by the same `delta`; patching only the first `trak` would leave the
/// second pointing into the old layout (#672). A `trak` with no chunk-offset box
/// is rejected rather than skipped — `stbl` requires one, and silently leaving a
/// track unpatched is corruption.
pub(super) fn patch_chunk_offsets(kept: &mut [u8], delta: i64) -> Result<()> {
    let mut tables = chunk_offset_tables(kept)?;
    // Sample auxiliary information is in the `mdat` too: the scan made sure (#822).
    tables.extend(offsets::saio_tables(kept)?);
    for (entries, entry) in tables {
        for pos in entries.step_by(entry) {
            if entry == 4 {
                let v = i64::from(read_u32_be(kept, pos)?) + delta;
                let new_val = u32::try_from(v).map_err(|_| FormatError::TooLarge)?;
                kept[pos..pos + 4].copy_from_slice(&new_val.to_be_bytes());
            } else {
                // `checked_add_signed` rejects both a negative relocated offset
                // (underflow) and one past u64::MAX (overflow) — adding `delta` via a
                // signed cast overflowed i64 for offsets near its bounds (fuzz crash).
                let v = read_u64_be(kept, pos)?
                    .checked_add_signed(delta)
                    .ok_or(FormatError::Malformed)?;
                kept[pos..pos + 8].copy_from_slice(&v.to_be_bytes());
            }
        }
    }
    Ok(())
}

/// Where each track's chunk offsets are in a `moov` payload, and how wide each is:
/// 4 bytes in an `stco`, 8 in a `co64`. The scan asks too, so that it refuses a file synthesis could
/// not serve.
pub(super) fn chunk_offset_tables(kept: &[u8]) -> Result<Vec<(Range<usize>, usize)>> {
    // A box on the way to the table that cannot be read leaves it as unusable.
    let unusable = |_| FormatError::Mp4ChunkOffsets;
    let mut tables = Vec::new();
    for t in child_boxes(kept)?
        .into_iter()
        .filter(|b| &b.kind == b"trak")
    {
        let base = t.payload_start();
        let trak = t.payload(kept);
        let (range, entry) =
            match find_path(trak, &[b"mdia", b"minf", b"stbl", b"stco"]).map_err(unusable)? {
                Some(r) => (r, 4usize),
                None => match find_path(trak, &[b"mdia", b"minf", b"stbl", b"co64"])
                    .map_err(unusable)?
                {
                    Some(r) => (r, 8usize),
                    None => return Err(FormatError::Mp4ChunkOffsets),
                },
            };
        let (start, len) = range;
        let count = read_u32_be(trak, start + 4).map_err(unusable)? as usize;
        let entries_len = count.saturating_mul(entry);
        if entries_len.saturating_add(8) > len {
            return Err(FormatError::Mp4ChunkOffsets);
        }
        let entries = base + start + 8;
        tables.push((entries..entries + entries_len, entry));
    }
    if tables.is_empty() {
        return Err(FormatError::Mp4ChunkOffsets);
    }
    Ok(tables)
}

/// Write the size of the box that fills `whole`, where it says 0 for "to the end": it
/// would take in what synthesis puts after it.
fn state_size(whole: &mut [u8]) -> Result<()> {
    let len = u32::try_from(whole.len()).map_err(|_| FormatError::TooLarge)?;
    if let Some(size) = whole.first_chunk_mut::<4>()
        && *size == [0; 4]
    {
        *size = len.to_be_bytes();
    }
    Ok(())
}

/// Regenerate a re-tagged `moov` and produce the serving layout
/// `[ftyp][regenerated moov][mdat header][mdat payload]`. The mdat payload is
/// served verbatim, merely relocated, so every chunk offset shifts by a constant
/// `delta`. Every box size synthesis changes — the rebuilt `udta`, and a `trak`
/// or `mdia` a keyed `meta` was removed from — is settled into `kept` and the
/// `udta` segments before `new_moov_size` is summed, and patching then touches
/// only offset VALUES, so `delta` is computed from the final layout with no
/// circular dependency. Cover art (every non-empty art row, in input order) and
/// opaque `----` binary tags stream from the DB at read time, splicing into the
/// layout.
///
/// The served file carries one metadata system, the store's: besides the old
/// `udta`, every QuickTime keyed-metadata `meta` (handler `mdta`) at the movie,
/// track and media levels is dropped (#771). A `meta` under any other handler,
/// and every box the store does not model, passes through untouched.
pub fn synthesize_layout(
    scan: &Mp4Scan,
    tags: &[TagInput],
    binary_tags: &[BinaryTagInput],
    arts: &[ArtInput],
) -> Result<RegionLayout> {
    let moov_payload_start = read_box(&scan.moov, 0)?.payload_start();
    let moov_payload = &scan.moov[moov_payload_start..];
    let mut kept = Vec::new();
    let mut chpl: Option<Vec<u8>> = None;
    for b in child_boxes(moov_payload)? {
        match &b.kind {
            b"udta" => {
                // The old udta is dropped — the store is the source of truth for
                // tags and art — except its Nero chapter list, which the store
                // does not model and which is carried through verbatim (#672).
                // The walk is lenient: a garbled sibling in a metadata box must
                // not fail synthesis of the audio.
                let udta = b.payload(moov_payload);
                if let Some(c) = child_boxes_lenient(udta)
                    .into_iter()
                    .find(|c| &c.kind == b"chpl")
                {
                    let mut copy = udta[c.start..c.end()].to_vec();
                    state_size(&mut copy)?;
                    chpl = Some(copy);
                }
            }
            b"meta" if is_keyed_meta(b.payload(moov_payload)) => {}
            b"trak" => kept.extend(without_keyed_meta(moov_payload, b, true)?),
            _ => {
                let at = kept.len();
                kept.extend_from_slice(&moov_payload[b.start..b.end()]);
                state_size(&mut kept[at..])?;
            }
        }
    }

    // All art inputs are non-zero-length (the bridge drops zero-length at construction).
    let arts: Vec<ArtInput> = arts.to_vec();
    let (udta_segments, _streamed_total) = build_udta(tags, binary_tags, &arts, chpl.as_deref())?;
    let udta_total: u64 = udta_segments.iter().map(Segment::len).sum();

    let new_moov_size = size::checked_sum([8, kept.len() as u64, udta_total])?;
    // MP4 box sizes are 32-bit; mirror build_udta's bound. The try_from below
    // (writing the size field) is the enforcing check.
    let new_moov_size_u32 = u32::try_from(new_moov_size).map_err(|_| FormatError::TooLarge)?;
    let new_mdat_payload_pos = size::checked_sum([
        scan.ftyp.len() as u64,
        new_moov_size,
        scan.mdat_header.len() as u64,
    ])?;
    let delta = new_mdat_payload_pos.cast_signed() - scan.mdat_payload_offset.cast_signed();

    patch_chunk_offsets(&mut kept, delta)?;

    let mut head = Vec::new();
    head.extend_from_slice(&scan.ftyp);
    state_size(&mut head)?;
    head.extend_from_slice(&new_moov_size_u32.to_be_bytes());
    head.extend_from_slice(b"moov");
    head.extend_from_slice(&kept);

    // Splice the udta segment list after the moov head. `build_udta` guarantees a
    // non-empty list whose first element is the leading `Inline` framing (it opens
    // with the udta/meta/ilst header), so fold that into `head`; the rest (streamed
    // payloads + interleaved inline) follow. Finally append the truncated mdat header
    // to the last inline run before backing audio.
    let mut udta_iter = udta_segments.into_iter();
    let Some(Segment::Inline(first)) = udta_iter.next() else {
        // build_udta always yields a leading Inline; anything else is a producer bug.
        return Err(FormatError::ProducerBug(
            "build_udta did not yield a leading Inline framing segment",
        ));
    };
    head.extend_from_slice(&first);
    let mut segments: Vec<Segment> = vec![Segment::Inline(head)];
    segments.extend(udta_iter);
    match segments.last_mut() {
        Some(Segment::Inline(b)) => b.extend_from_slice(&scan.mdat_header),
        _ => segments.push(Segment::Inline(scan.mdat_header.clone())),
    }
    segments.push(Segment::BackingAudio {
        offset: scan.mdat_payload_offset,
        len: scan.mdat_payload_len,
    });
    Ok(RegionLayout::validated(segments)?)
}

#[cfg(test)]
mod single_value_tests {
    use super::*;

    /// The text tags a synthesized `udta` holding `tags` scans back to.
    fn served(tags: &[(&str, &str)]) -> Vec<(String, String)> {
        let inputs: Vec<TagInput> = tags.iter().map(|(k, v)| TagInput::new(k, v)).collect();
        let (segments, _) = build_udta(&inputs, &[], &[], None).unwrap();
        let udta: Vec<u8> = segments
            .iter()
            .flat_map(|s| match s {
                Segment::Inline(b) => b.clone(),
                _ => Vec::new(),
            })
            .collect();
        crate::mp4::read_tags(&boxed(b"moov", &udta).unwrap())
    }

    #[track_caller]
    fn assert_served(tags: &[(&str, &str)], expected: &[(&str, &str)]) {
        let got = served(tags);
        let got: Vec<(&str, &str)> = got.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(got, expected);
    }

    /// A freeform's native name joins the key it stands for, in one atom.
    #[test]
    fn a_native_freeform_name_shares_its_keys_atom() {
        assert_served(
            &[
                ("MusicBrainz Album Id", "two"),
                ("musicbrainz_albumid", "one"),
            ],
            &[
                ("musicbrainz_albumid", "one"),
                ("musicbrainz_albumid", "two"),
            ],
        );
    }

    /// #776: a number atom takes the first value it can hold, and every other
    /// value is served as a freeform under its own key.
    #[test]
    fn values_a_number_atom_cannot_hold_are_served_as_freeforms() {
        assert_served(
            &[("bpm", "119.98"), ("bpm", "120"), ("bpm", "121")],
            &[("bpm", "120"), ("bpm", "119.98"), ("bpm", "121")],
        );
        assert_served(
            &[("BPM", "119.98"), ("bpm", "120")],
            &[("bpm", "120"), ("BPM", "119.98")],
        );
        assert_served(
            &[("BPM", "fast"), ("bpm", "slow"), ("bpm", "slower")],
            &[("bpm", "slow"), ("bpm", "slower"), ("BPM", "fast")],
        );
        assert_served(
            &[("tracknumber", "A3"), ("discnumber", "1/B")],
            &[("tracknumber", "A3"), ("discnumber", "1/B")],
        );
        assert_served(&[("tracknumber", "03/12")], &[("tracknumber", "3/12")]);
        assert_served(&[("tracknumber", "3/")], &[("tracknumber", "3")]);
    }

    /// A number wider than its atom is not cut down to it.
    #[test]
    fn a_number_wider_than_its_atom_is_not_truncated() {
        for value in ["65535", "65536", "70000"] {
            assert_served(&[("bpm", value)], &[("bpm", value)]);
        }
        assert_eq!(parse_integer("65535", 2), Some(65535));
        assert_eq!(parse_integer("65536", 2), None);
        assert_eq!(parse_integer("255", 1), Some(255));
        assert_eq!(parse_integer("256", 1), None);
        assert_eq!(parse_integer("yes", 1), None);
    }
}
