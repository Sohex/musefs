use crate::bytes::{read_u32_be, read_u32_le};
use crate::convert::usize_from;
use crate::error::{FormatError, Result};
use crate::id3v2;
use crate::input::{BinaryTagInput, EmbeddedBinaryTag, EmbeddedPicture};
use crate::mp3::Mp3Metadata;
use crate::probe::Extent;
use crate::size;
use crate::skipped::Skipped;
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZeroU64;

/// The served audio bounds of a WAV: the `data` chunk's payload.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WavBounds {
    pub audio_offset: u64,
    pub audio_length: u64,
}

/// The structural chunks preserved for synthesis: the required `fmt ` payload and
/// the optional `fact` payload (present for non-PCM codecs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavScan {
    pub fmt: Vec<u8>,
    pub fact: Option<Vec<u8>>,
    /// The source's byte order, which the synthesized front must share: the
    /// preserved `fmt `/`fact` payloads are only meaningful under it.
    pub byte_order: ByteOrder,
}

/// The byte order of a WAVE file's integers, fixed by its container magic.
/// Deliberately not `#[non_exhaustive]`: there is no third.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteOrder {
    /// `RIFF`: every size field and `fmt ` field is little-endian.
    Little,
    /// `RIFX`: the big-endian variant. Every integer the container holds is
    /// big-endian — the form size, each chunk size (`LIST`/`INFO` subchunks
    /// included), and the `fmt `/`fact` fields.
    Big,
}

impl ByteOrder {
    /// The container FourCC that declares this byte order.
    fn form_id(self) -> &'static [u8; 4] {
        match self {
            ByteOrder::Little => b"RIFF",
            ByteOrder::Big => b"RIFX",
        }
    }

    fn read_u32(self, buf: &[u8], pos: usize) -> Result<u32> {
        match self {
            ByteOrder::Little => read_u32_le(buf, pos),
            ByteOrder::Big => read_u32_be(buf, pos),
        }
    }

    fn u32_bytes(self, v: u32) -> [u8; 4] {
        match self {
            ByteOrder::Little => v.to_le_bytes(),
            ByteOrder::Big => v.to_be_bytes(),
        }
    }
}

/// Validate the RIFF/WAVE container header and return `(first_chunk_offset,
/// form_end, byte_order)`, where `form_end = 8 + riff_size` is the byte just past
/// the declared form. Both count from the start of `buf`: the container may stand
/// behind a run of ID3v2 tags, which is stepped over (#809). Accepts `RIFF` and its
/// big-endian twin `RIFX`; rejects RF64/BW64 (64-bit sizes in a `ds64` chunk, out of
/// scope) by name, and any non-`WAVE` form.
fn riff_wave_start(buf: &[u8]) -> Result<(usize, u64, ByteOrder)> {
    let Extent::Complete(base) = id3v2::leading_tags_len(buf)? else {
        return Err(FormatError::NotWav);
    };
    let form = &buf[base..];
    if form.len() < 12 || &form[8..12] != b"WAVE" {
        return Err(FormatError::NotWav);
    }
    let order = match &form[0..4] {
        b"RIFF" => ByteOrder::Little,
        b"RIFX" => ByteOrder::Big,
        b"RF64" | b"BW64" => return Err(FormatError::Wav64),
        _ => return Err(FormatError::NotWav),
    };
    let riff_size = order
        .read_u32(form, 4)
        .expect("form size field within the validated 12-byte header");
    Ok((base + 12, base as u64 + 8 + u64::from(riff_size), order))
}

/// A top-level chunk of the form: where its payload is, and how long it says that is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chunk {
    id: [u8; 4],
    offset: u64,
    len: u64,
    /// The type of a `LIST`, where it and the file are long enough to hold it.
    list: Option<[u8; 4]>,
}

/// Most chunks a file may have. Real files have a dozen, and a file of nothing but chunk
/// headers would have half a billion.
const MAX_CHUNKS: usize = 1 << 16;

/// Walk the chunks from `start` to the end of the declared form, or of the file, which is
/// `file_len` long: what lies past the form is no part of it, so it must not surface to the audio
/// locator or to tag extraction. Sizes are in the form's byte order. Goes from header to
/// header, past the padding of odd payloads, and reads no payload. Stops (after recording
/// it) at a chunk that runs past that.
fn chunks_from<R: Read + Seek>(
    r: &mut R,
    start: u64,
    form_end: u64,
    file_len: u64,
    order: ByteOrder,
) -> io::Result<Vec<Chunk>> {
    let mut out = Vec::new();
    let mut pos = start;
    let ceiling = form_end.min(file_len);
    // One more than is allowed shows that there are too many.
    while out.len() <= MAX_CHUNKS && ceiling.saturating_sub(pos) >= 8 {
        // The header, and the type of a `LIST` behind it.
        let mut head = [0; 12];
        let len = usize_from((file_len - pos).min(12));
        r.seek(SeekFrom::Start(pos))?;
        r.read_exact(&mut head[..len])?;
        let [id, _, list] = *head.as_chunks::<4>().0 else {
            unreachable!("three times four bytes")
        };
        let size = order.read_u32(&head, 4).expect("within the header");
        let size = u64::from(size);
        out.push(Chunk {
            id,
            offset: pos + 8,
            len: size,
            list: (&id == b"LIST" && size >= 4 && len == 12).then_some(list),
        });
        pos += 8 + size + (size & 1); // word-align: pad odd payloads
    }
    Ok(out)
}

/// 64 MiB in blocks of 4 KiB: as much as is read of the metadata of any file. A recorder can
/// have made the file as long as the disk allowed.
const MOST_PAST_FORM: u32 = 16 * 1024;

/// Is there a `data` chunk among the chunks from `pos` to the end of the file, which are
/// past the form? They are no part of it, but players that do not go by its size play it.
/// Reads all of what is there but the payloads, a block at a time, since it can be a long
/// run of zeros, which are chunks of no length. [`MOST_PAST_FORM`] blocks are the most.
fn data_past_form<R: Read + Seek>(
    r: &mut R,
    mut pos: u64,
    file_len: u64,
    order: ByteOrder,
) -> io::Result<bool> {
    let mut block = [0; 4096];
    for _ in 0..MOST_PAST_FORM {
        let Some(left @ 1..) = file_len.checked_sub(pos) else {
            break;
        };
        let len = usize_from(left.min(4096));
        let block = &mut block[..len];
        r.seek(SeekFrom::Start(pos))?;
        r.read_exact(block)?;
        let mut at = 0;
        // No more often than there are bytes, whatever they say.
        for _ in 0..len {
            let Some(head) = block
                .get(usize_from(at)..)
                .and_then(<[u8]>::first_chunk::<8>)
            else {
                break;
            };
            if head.starts_with(b"data") {
                return Ok(true);
            }
            let size = u64::from(order.read_u32(head, 4).expect("within the header"));
            at += 8 + size + (size & 1);
        }
        // Of what is too short for a header, past the end.
        pos += at.max(8);
    }
    Ok(false)
}

/// The chunks of a file in memory, or of its front.
fn walk_chunks(buf: &[u8]) -> Vec<Chunk> {
    let Ok((start, form_end, order)) = riff_wave_start(buf) else {
        return Vec::new();
    };
    let len = buf.len() as u64;
    chunks_from(
        &mut io::Cursor::new(buf),
        start as u64,
        form_end,
        len,
        order,
    )
    .expect("memory can be read")
}

/// The payload of `chunk` if it is whole in `buf`.
fn payload(buf: &[u8], chunk: Chunk) -> Option<&[u8]> {
    chunk_slice(buf, usize_from(chunk.offset), chunk.len)
}

/// Borrow a chunk's payload bytes if they fit fully in `buf`.
fn chunk_slice(buf: &[u8], offset: usize, len: u64) -> Option<&[u8]> {
    let end = offset.checked_add(crate::convert::usize_from(len))?;
    buf.get(offset..end)
}

/// Where the chunks after the last of `chunks`, or after the form's header, would begin.
fn end_of(chunks: &[Chunk], start: u64) -> u64 {
    chunks
        .last()
        .map_or(start, |last| last.offset + last.len + (last.len & 1))
}

const SEVERAL_DATA: FormatError = FormatError::Damaged("there is more than one `data` chunk");
const EMPTY_DATA: FormatError =
    FormatError::Damaged("its `data` chunk says it is empty, and more of the file follows");

/// The `data` payload bounds of a file `file_len` long, out of the `chunks` of its form,
/// which ends at `form_end`. Requires a `fmt ` and a top-level `data` after it, the order
/// RIFF gives and the only one [`read_structure`] can read (#818). A file with
/// `fmt ` whose waveform is a `LIST('wavl')` instead is refused by name (#769): no
/// mainstream decoder plays one.
///
/// So is one that leaves open which bytes are its audio (#860): of two `data` chunks some
/// players take the first and some the last, and one of no length is what a recorder
/// leaves that never came to fill it in, which players read to the end of the file.
fn data_bounds(chunks: &[Chunk], form_end: u64, file_len: u64) -> Result<WavBounds> {
    if form_end > file_len || chunks.len() > MAX_CHUNKS {
        return Err(FormatError::Malformed);
    }
    let named = |id| chunks.iter().filter(move |chunk| &chunk.id == id);
    match (named(b"fmt ").next(), named(b"data").next()) {
        (Some(fmt), Some(data)) if fmt.offset > data.offset => Err(FormatError::WavFormatAfterData),
        (Some(_), Some(data)) => {
            // The walk keeps headers within the form; this keeps the payload there.
            if data.offset + data.len > form_end {
                return Err(FormatError::Malformed);
            }
            if named(b"data").count() > 1 {
                return Err(SEVERAL_DATA);
            }
            if data.len == 0 && data.offset < file_len {
                return Err(EMPTY_DATA);
            }
            Ok(WavBounds {
                audio_offset: data.offset,
                audio_length: data.len,
            })
        }
        (Some(_), None) if chunks.iter().any(|chunk| chunk.list == Some(*b"wavl")) => {
            Err(FormatError::WavWaveList)
        }
        _ => Err(FormatError::NotWav),
    }
}

/// Parse the file and return the `data` chunk payload bounds, or an error to skip
/// it. Requires both `fmt ` and `data` within the declared RIFF form, and the
/// `data` payload must fit in that form. No other `data` may follow the form.
pub fn locate_audio(buf: &[u8]) -> Result<WavBounds> {
    let (start, form_end, order) = riff_wave_start(buf)?;
    let chunks = walk_chunks(buf);
    let len = buf.len() as u64;
    let bounds = data_bounds(&chunks, form_end, len)?;
    let past = end_of(&chunks, start as u64);
    if data_past_form(&mut io::Cursor::new(buf), past, len, order).expect("memory can be read") {
        return Err(SEVERAL_DATA);
    }
    Ok(bounds)
}

/// A WAV as [`read_without_audio`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WavFront {
    pub bounds: WavBounds,
    /// All that stands before the audio, as in the file.
    pub front: Vec<u8>,
    /// The same with an empty `data` chunk, and what chunks after it say of tags: for
    /// [`read_metadata`], to which it is as good as the file.
    pub metadata: Vec<u8>,
}

/// Error from [`read_without_audio`]: the file could not be read, or not be made out.
#[derive(Debug, thiserror::Error)]
pub enum WavReadError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Format(#[from] FormatError),
    #[error("WAV metadata is {size} bytes, exceeds the {cap}-byte metadata cap")]
    MetadataTooLarge { size: u64, cap: u64 },
}

/// [`locate_audio`] for a file `file_len` long, seeking from chunk to chunk: the audio is
/// not read, nor any chunk that has no say in the tags. What is read is in memory at once,
/// so more than `cap` bytes of it is an error.
pub fn read_without_audio<R: Read + Seek>(
    r: &mut R,
    file_len: u64,
    cap: u64,
) -> std::result::Result<WavFront, WavReadError> {
    // The form's header, and whatever tags are in front of it.
    let mut head = Vec::new();
    let (mut have, mut want) = (0, 12u64);
    while let Some(missing) = NonZeroU64::new(want.saturating_sub(have)) {
        if want > file_len {
            return Err(FormatError::NotWav.into());
        }
        if want > cap {
            return Err(WavReadError::MetadataTooLarge { size: want, cap });
        }
        append_region(r, have, missing.get(), &mut head)?;
        have = want;
        want = match id3v2::leading_tags_len(&head)? {
            // It asks for more each time, up to a limit on tags.
            Extent::NeedMore { up_to } => up_to,
            Extent::Complete(tags) => tags as u64 + 12,
        };
    }
    let (start, form_end, order) = riff_wave_start(&head)?;
    let chunks = chunks_from(r, start as u64, form_end, file_len, order)?;
    let bounds = data_bounds(&chunks, form_end, file_len)?;
    if data_past_form(r, end_of(&chunks, start as u64), file_len, order)? {
        return Err(SEVERAL_DATA.into());
    }

    // One that begins in the form counts, though it may run past a size that is too small.
    let trailing: Vec<_> = tags_after_audio(&chunks, file_len).collect();
    let padded = |chunk: &&Chunk| 8 + chunk.len + chunk.len % 2;
    let size = bounds.audio_offset + trailing.iter().map(padded).sum::<u64>();
    if size > cap {
        return Err(WavReadError::MetadataTooLarge { size, cap });
    }
    let mut front = Vec::new();
    append_region(r, 0, bounds.audio_offset, &mut front)?;
    let mut metadata = front.clone();
    let data_len = metadata.len() - 4;
    metadata[data_len..].fill(0);
    for chunk in trailing {
        append_region(r, chunk.offset - 8, 8 + chunk.len, &mut metadata)?;
        // By its own length, as the walk has it: tags in front may be of an odd one.
        metadata.resize(metadata.len() + usize_from(chunk.len % 2), 0);
    }
    let form = start - 12;
    let form_len = u32::try_from(metadata.len() - form - 8).map_err(|_| FormatError::Malformed)?;
    metadata[form + 4..form + 8].copy_from_slice(&order.u32_bytes(form_len));
    Ok(WavFront {
        bounds,
        front,
        metadata,
    })
}

/// Append the `len` bytes at `start` to `out`.
fn append_region<R: Read + Seek>(
    r: &mut R,
    start: u64,
    len: u64,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    let from = out.len();
    out.resize(from + usize_from(len), 0);
    r.seek(SeekFrom::Start(start))?;
    r.read_exact(&mut out[from..])
}

/// Those of `chunks` that come after the audio, are whole in a file `file_len` long, and
/// can say something of tags.
fn tags_after_audio(chunks: &[Chunk], file_len: u64) -> impl Iterator<Item = &Chunk> {
    chunks
        .iter()
        .skip_while(|chunk| &chunk.id != b"data")
        .filter(move |chunk| chunk.offset + chunk.len <= file_len && has_tags(chunk))
}

/// The chunks with tags after the audio of `buf`, which is a file or
/// [`WavFront::metadata`]. Each has its header, and not the byte that pads an odd length.
pub fn tag_chunks_after_audio(buf: &[u8]) -> Vec<&[u8]> {
    tags_after_audio(&walk_chunks(buf), buf.len() as u64)
        .map(|chunk| &buf[usize_from(chunk.offset) - 8..usize_from(chunk.offset + chunk.len)])
        .collect()
}

/// Is it a chunk that [`read_metadata`] reads? The fingerprint of a file covers these, so one
/// more here gives the files that have it another fingerprint.
fn has_tags(chunk: &Chunk) -> bool {
    matches!(&chunk.id, b"id3 " | b"ID3 " | b"CSET") || chunk.list == Some(*b"INFO")
}

/// Read the preserved structural chunks (`fmt `, optional `fact`) from the front
/// of the file (everything before the `data` payload). Errors if `fmt ` is absent
/// or a preserved chunk's payload is truncated.
pub fn read_structure(front: &[u8]) -> Result<WavScan> {
    let (_, _, byte_order) = riff_wave_start(front)?;
    let chunks = walk_chunks(front);

    let whole = |chunk| {
        let payload = payload(front, chunk).ok_or(FormatError::Malformed);
        payload.map(<[u8]>::to_vec)
    };
    let named = |id| chunks.iter().copied().find(|chunk| &chunk.id == id);
    let fmt = whole(named(b"fmt ").ok_or(FormatError::NotWav)?)?;
    let fact = named(b"fact").map(whole).transpose()?;

    Ok(WavScan {
        fmt,
        fact,
        byte_order,
    })
}

use crate::input::{ArtInput, TagInput};
use crate::layout::{RegionLayout, Segment};

/// Canonical (lowercase) tag key -> RIFF `INFO` subchunk FourCC. INFO is the
/// broad-compatibility surface with a small vocabulary; richer fields
/// (albumartist, disc, MusicBrainz ids) ride only in the `id3 ` chunk.
fn info_fourcc(key: &str) -> Option<&'static [u8; 4]> {
    Some(match key {
        "title" => b"INAM",
        "artist" => b"IART",
        "album" => b"IPRD",
        "date" => b"ICRD",
        "genre" => b"IGNR",
        "comment" => b"ICMT",
        "tracknumber" => b"ITRK",
        "copyright" => b"ICOP",
        _ => return None,
    })
}

/// Build the `LIST`/`INFO` chunk payload (`"INFO"` + subchunks) from the first
/// value of each mappable field, grouped as the `id3 ` chunk's are so that the two
/// agree on it, in first-seen order. Subchunk sizes are
/// written in `order`. Returns `None` when no tag maps to an INFO field (so the
/// chunk is omitted entirely).
fn build_info_payload(tags: &[TagInput], order: ByteOrder) -> Result<Option<Vec<u8>>> {
    let tags = crate::mp3::split_rows(tags);
    let tags = crate::tagmap::join_totals(&tags, crate::mp3::frame_key);
    let entries: Vec<(&'static [u8; 4], &str)> =
        crate::tagmap::group_by_field(&*tags, crate::mp3::frame_key)
            .into_iter()
            .filter_map(|(key, tags)| Some((info_fourcc(&key)?, tags[0].value.as_str())))
            .collect();
    if entries.is_empty() {
        return Ok(None);
    }
    let mut payload = Vec::new();
    payload.extend_from_slice(b"INFO");
    for (cc, value) in entries {
        let mut v = value.as_bytes().to_vec();
        v.push(0x00); // INFO values are NUL-terminated
        append_chunk(&mut payload, cc, &v, order)?;
    }
    Ok(Some(payload))
}

/// 8-byte RIFF chunk header: fourcc + u32 size in `order`.
fn chunk_header(id: &[u8; 4], len: u32, order: ByteOrder) -> [u8; 8] {
    let mut h = [0u8; 8];
    h[..4].copy_from_slice(id);
    h[4..].copy_from_slice(&order.u32_bytes(len));
    h
}

/// Append a chunk (`fourcc + size + payload + word-align pad`) to `out`.
fn append_chunk(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8], order: ByteOrder) -> Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| FormatError::TooLarge)?;
    out.extend_from_slice(&chunk_header(id, len, order));
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0x00);
    }
    Ok(())
}

/// Push a fully-inline chunk (`fourcc + size + payload + word-align pad`).
fn push_inline_chunk(
    segments: &mut Vec<Segment>,
    id: &[u8; 4],
    payload: &[u8],
    order: ByteOrder,
) -> Result<()> {
    let mut chunk = Vec::with_capacity(8 + payload.len() + 1);
    append_chunk(&mut chunk, id, payload, order)?;
    segments.push(Segment::Inline(chunk));
    Ok(())
}

/// Build the synthesized WAV region: a fresh `RIFF`/`WAVE` front carrying the
/// preserved `fmt `/`fact`, a native `LIST`/`INFO` chunk, and an embedded `id3 `
/// chunk (full ID3v2 + APIC art), followed by the untouched `data` payload as a
/// `BackingAudio` segment. Every length is known up front, so the `RIFF` and
/// chunk size fields are byte-exact. A `RIFX` source (`scan.byte_order` big)
/// gets a `RIFX` front with every size big-endian: the preserved `fmt `/`fact`
/// payloads are big-endian, and a container claiming otherwise would misdescribe
/// them.
pub fn synthesize_layout(
    scan: &WavScan,
    audio_offset: u64,
    audio_length: u64,
    tags: &[TagInput],
    binary_tags: &[BinaryTagInput],
    arts: &[ArtInput],
) -> Result<RegionLayout> {
    let audio_length_u32 = u32::try_from(audio_length).map_err(|_| FormatError::TooLarge)?; // RF64 territory; out of scope

    let order = scan.byte_order;
    let mut segments: Vec<Segment> = Vec::new();

    push_inline_chunk(&mut segments, b"fmt ", &scan.fmt, order)?;
    if let Some(fact) = &scan.fact {
        push_inline_chunk(&mut segments, b"fact", fact, order)?;
    }
    if let Some(info) = build_info_payload(tags, order)? {
        push_inline_chunk(&mut segments, b"LIST", &info, order)?;
    }

    // Embedded `id3 ` chunk: 8-byte chunk header + the ID3v2 tag segments, padded.
    // Zero-length art inputs are impossible (BlobLen is non-zero by construction),
    // so WAV inherits that invariant by delegating to `build_id3v2_segments`.
    let (tag_segments, tag_len) = crate::mp3::build_id3v2_segments(tags, binary_tags, arts)?;
    let tag_len_u32 = u32::try_from(tag_len).map_err(|_| FormatError::TooLarge)?;
    segments.push(Segment::Inline(
        chunk_header(b"id3 ", tag_len_u32, order).to_vec(),
    ));
    segments.extend(tag_segments);
    if tag_len % 2 == 1 {
        segments.push(Segment::Inline(vec![0x00]));
    }

    // `data` chunk: header + the original payload (BackingAudio) + word-align pad.
    segments.push(Segment::Inline(
        chunk_header(b"data", audio_length_u32, order).to_vec(),
    ));
    segments.push(Segment::BackingAudio {
        offset: audio_offset,
        len: audio_length,
    });
    if audio_length % 2 == 1 {
        segments.push(Segment::Inline(vec![0x00]));
    }

    // RIFF size = (everything after the 8-byte "RIFF"+size prefix) = body + "WAVE".
    let body_len: u64 = size::checked_sum(segments.iter().map(Segment::len))?;
    let riff_size =
        u32::try_from(size::checked_add(body_len, 4)?).map_err(|_| FormatError::TooLarge)?;
    let mut header = Vec::with_capacity(12);
    header.extend_from_slice(order.form_id());
    header.extend_from_slice(&order.u32_bytes(riff_size));
    header.extend_from_slice(b"WAVE");
    segments.insert(0, Segment::Inline(header));

    Ok(RegionLayout::validated(segments)?)
}

/// RIFF `INFO` subchunk FourCC -> canonical (lowercase) tag key: every one
/// `info_fourcc` gives, and others that mean the same.
fn info_to_key(id: &[u8; 4]) -> Option<&'static str> {
    Some(match id {
        b"INAM" => "title",
        b"IART" => "artist",
        b"IPRD" => "album",
        b"ICRD" => "date",
        b"IGNR" => "genre",
        b"ICMT" => "comment",
        // The second is ffmpeg's, among others.
        b"ITRK" | b"IPRT" => "tracknumber",
        b"ICOP" => "copyright",
        _ => return None,
    })
}

/// Find the embedded ID3v2 tag chunk payload, accepting `id3 ` or `ID3 ` casing.
fn find_id3_chunk<'a>(buf: &'a [u8], chunks: &[Chunk]) -> Option<&'a [u8]> {
    let chunk = chunks
        .iter()
        .find(|chunk| matches!(&chunk.id, b"id3 " | b"ID3 "))?;
    payload(buf, *chunk)
}

/// The code page of a WAV's `INFO` text, which a `CSET` chunk may name. RIFF makes it
/// ISO 8859-1 otherwise, and where the chunk says 0.
fn info_code_page(buf: &[u8], chunks: &[Chunk], order: ByteOrder) -> u16 {
    let cset = chunks
        .iter()
        .find(|chunk| &chunk.id == b"CSET")
        .and_then(|&chunk| payload(buf, chunk)?.first_chunk::<2>());
    match (cset, order) {
        (None, _) => 0,
        (Some(&raw), ByteOrder::Little) => u16::from_le_bytes(raw),
        (Some(&raw), ByteOrder::Big) => u16::from_be_bytes(raw),
    }
}

/// Decode an `INFO` value, which ends at its first NUL. Many tools write UTF-8, which
/// RIFF has no way to say, so text that is valid UTF-8 is taken for it. `Err` names
/// a code page musefs cannot read.
fn info_text(raw: &[u8], code_page: u16) -> std::result::Result<String, u16> {
    let raw = raw.split(|&b| b == 0).next().unwrap_or_default();
    if let Ok(text) = std::str::from_utf8(raw) {
        return Ok(text.to_string());
    }
    match code_page {
        // Windows-1252 is ISO 8859-1 with characters in place of the C1 controls,
        // and what Windows programs write for either.
        0 | 1252 | 28591 | 65001 => Ok(raw.iter().map(|&b| windows_1252(b)).collect()),
        other => Err(other),
    }
}

fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž',
        '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}',
        'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9F => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// Parse `LIST`/`INFO` subchunks into canonical `(key, value)` pairs. `body` is the
/// INFO payload after the leading `"INFO"` FourCC; subchunk sizes are in `order`.
/// Values that cannot be decoded are left out, noted in `skipped`, and have their keys
/// added to `unread`.
fn read_info_tags(
    body: &[u8],
    order: ByteOrder,
    code_page: u16,
    skipped: &mut Skipped,
    unread: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut part = None;
    let mut pos = 0usize;
    while pos + 8 <= body.len() {
        let mut id = [0u8; 4];
        id.copy_from_slice(&body[pos..pos + 4]);
        let size = order
            .read_u32(body, pos + 4)
            .expect("subchunk size field within the loop-guarded bounds")
            as usize;
        let val_start = pos + 8;
        let val_end = val_start.saturating_add(size).min(body.len());
        if let Some(key) = info_to_key(&id) {
            match info_text(&body[val_start..val_end], code_page) {
                Ok(value) if &id == b"IPRT" => part = Some((key.to_string(), value)),
                Ok(value) => out.push((key.to_string(), value)),
                Err(page) => {
                    skipped.add(|| format!("{}: it is in code page {page}", id.escape_ascii()));
                    unread.push(key.to_string());
                }
            }
        }
        pos = val_start.saturating_add(size + (size & 1));
    }
    // One number, however many ways it is written.
    if !out.iter().any(|(key, _)| key == "tracknumber") {
        out.extend(part);
    }
    out
}

/// Everything scan-time seeding takes from a WAV: its embedded `id3 ` chunk (full
/// ID3v2), and its `LIST`/`INFO` chunks, merged per field with id3 taking precedence
/// and INFO filling gaps, keys compared in any case as synthesis does. Pictures and
/// binary frames live only in the former. Walks chunk headers without reading the
/// `data` payload.
///
/// Every `LIST` of type `INFO` is read, wherever other `LIST` types (`adtl` cue
/// labels) stand, in file order: a later one replaces the values of each key it
/// carries and leaves the rest, as ffmpeg reads them (#775).
pub fn read_metadata(buf: &[u8]) -> Mp3Metadata {
    let Ok((_, _, order)) = riff_wave_start(buf) else {
        return Mp3Metadata::default();
    };
    let chunks = walk_chunks(buf);
    let mut metadata = find_id3_chunk(buf, &chunks)
        .map(crate::mp3::read_one)
        .unwrap_or_default();
    let code_page = info_code_page(buf, &chunks, order);

    // Last list first: a value stays unless a source already taken has its key.
    let mut taken: HashSet<String> = metadata
        .tags
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    let mut lists: Vec<Vec<(String, String)>> = Vec::new();
    for body in chunks
        .iter()
        .rev()
        .filter_map(|&chunk| payload(buf, chunk).filter(|_| &chunk.id == b"LIST"))
        .filter_map(|list| list.strip_prefix(b"INFO"))
    {
        let mut unread = Vec::new();
        let mut list = read_info_tags(body, order, code_page, &mut metadata.skipped, &mut unread);
        list.retain(|(k, _)| !taken.contains(k));
        taken.extend(list.iter().map(|(k, _)| k.clone()));
        // One that cannot be read has still replaced those before it.
        taken.extend(unread);
        lists.push(list);
    }

    // A blank value has replaced those before it, and is none itself.
    let from_info = lists.into_iter().rev().flatten();
    metadata
        .tags
        .extend(from_info.filter(|(_, v)| !v.is_empty()));
    metadata
}

/// The text tags of [`read_metadata`], promoted values included.
pub fn read_tags(buf: &[u8]) -> Vec<(String, String)> {
    read_metadata(buf).tags
}

/// Extract binary ID3 frames from a WAV's embedded `id3 ` chunk. Classification is
/// identical to MP3 (`mp3::read_binary_tags`); only the chunk extraction differs.
/// Returns `(opaque, promoted)`; empty when there is no `id3 ` chunk.
pub fn read_binary_tags(data: &[u8]) -> (Vec<EmbeddedBinaryTag>, Vec<(String, String)>) {
    let chunks = walk_chunks(data);
    match find_id3_chunk(data, &chunks) {
        Some(id3_bytes) => crate::mp3::read_binary_tags(id3_bytes),
        None => (Vec::new(), Vec::new()),
    }
}

/// The pictures of [`read_metadata`].
pub fn read_pictures(buf: &[u8]) -> Vec<EmbeddedPicture> {
    read_metadata(buf).pictures
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each as it is in the file, with its header and not its pad byte. Only those with tags,
    /// whole ones, and none from before the audio.
    #[test]
    fn the_chunks_with_tags_after_the_audio_are_taken_as_they_are() {
        let chunk =
            |id: &[u8; 4], len: u32, body: &[u8]| [&id[..], &len.to_le_bytes(), body].concat();
        let (info, id3) = (chunk(b"LIST", 4, b"INFO"), chunk(b"id3 ", 3, b"odd"));
        let body = [
            chunk(b"fmt ", 16, &[0; 16]),
            chunk(b"CSET", 2, b"in"),
            chunk(b"data", 2, b"au"),
            info.clone(),
            chunk(b"bext", 2, b"no"),
            chunk(b"LIST", 4, b"adtl"),
            id3.clone(),
            vec![0],
            chunk(b"CSET", 9, b"cut"),
        ]
        .concat();
        let form = u32::try_from(body.len() + 4).unwrap();
        let file = [b"RIFF", &form.to_le_bytes()[..], b"WAVE", &body].concat();
        assert_eq!(tag_chunks_after_audio(&file), [&info[..], &id3]);
        assert!(tag_chunks_after_audio(b"no WAV").is_empty());

        let len = file.len() as u64;
        let read = read_without_audio(&mut io::Cursor::new(&file), len, len).unwrap();
        assert_eq!(tag_chunks_after_audio(&read.metadata), [&info[..], &id3]);
    }

    /// One too short to have a type is not given that of the bytes behind it, which are of
    /// the next chunk.
    #[test]
    fn a_list_too_short_for_a_type_has_none() {
        // The payload, and the name of the chunk after it: together they read `INFO`.
        for (payload, next) in [(&b""[..], b"INFO"), (b"IN", b"FO  ")] {
            let file = wav(&[
                (b"fmt ", fmt_pcm()),
                (b"data", vec![1; 8]),
                (b"LIST", payload.to_vec()),
                (next, vec![2; 4]),
            ]);
            assert!(tag_chunks_after_audio(&file).is_empty(), "{next:?}");
            let len = file.len() as u64;
            let read = read_without_audio(&mut io::Cursor::new(&file), len, len).unwrap();
            assert_eq!(read.metadata.len(), read.front.len(), "{next:?}");
        }
    }

    /// Regression for the fuzz-discovered WAV OOM vector
    /// (fuzz/artifacts/wav/oom-4a21767820d5f05328f01d975fb6d3314f3fb902):
    /// a crafted WAV whose "ID3 " chunk body starts with "RIFF" (not "ID3"),
    /// but contains a nested ID3v2.3 tag deeper inside with a "TDA " frame
    /// declaring size 0xF6000000 (~4.1 GiB).  id3::Tag::read_from2 scans
    /// forward and would OOM on the huge frame, so the chunk body (which does not
    /// start with "ID3") must never reach it.
    #[test]
    fn wav_oom_crash_artifact_is_safe() {
        // Full 181-byte crash artifact.
        const CRASH: &[u8] = &[
            0x52, 0x49, 0x46, 0x46, 0x32, 0x00, 0x00, 0x00, 0x57, 0x41, 0x56, 0x45, 0x49, 0x44,
            0x33, 0x20, 0x38, 0x00, 0x00, 0x00, 0x52, 0x49, 0x46, 0x46, 0x32, 0x00, 0x00, 0x00,
            0x57, 0x41, 0x56, 0x45, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x4c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0x44, 0x33, 0x20, 0x15, 0x00, 0x00, 0x00,
            0x49, 0x44, 0x33, 0x03, 0x00, 0x00, 0x00, 0xf7, 0x00, 0x00, 0x54, 0x44, 0x41, 0x03,
            0xf6, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x01, 0x00, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8,
            0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8,
            0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8,
            0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8,
            0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8,
            0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0xa8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert!(
            read_tags(CRASH).is_empty(),
            "read_tags must not OOM on WAV crash artifact"
        );
        assert!(
            read_pictures(CRASH).is_empty(),
            "read_pictures must not OOM on WAV crash artifact"
        );
    }

    #[test]
    fn riff_wave_start_accepts_exactly_twelve_bytes() {
        // :24 `< → <=`: a valid 12-byte RIFF/WAVE buffer must be accepted.
        // The `<=` mutant computes `12 <= 12` (true) and wrongly rejects it.
        let buf = b"RIFF\0\0\0\0WAVE".to_vec();
        assert_eq!(buf.len(), 12);
        assert_eq!(riff_wave_start(&buf), Ok((12, 8, ByteOrder::Little)));
    }

    #[test]
    fn riff_wave_start_rejects_eleven_byte_riff_without_panic() {
        // :24 `< → ==`: an 11-byte buffer that starts with "RIFF". The original
        // short-circuits on `len < 12` → NotWav. The `==` mutant computes
        // `11 == 12` (false), falls through, and indexes `buf[8..12]` on an 11-byte
        // slice → panic. Asserting the clean Err kills it (panic ≠ Err).
        let buf = b"RIFF\0\0\0\0WAV".to_vec();
        assert_eq!(buf.len(), 11);
        assert_eq!(riff_wave_start(&buf), Err(FormatError::NotWav));
    }

    /// Build a minimal `RIFF/WAVE` buffer from `(fourcc, payload)` chunks in order,
    /// padding odd payloads to a word boundary (the on-disk RIFF layout).
    fn wav(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, payload) in chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
            body.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                body.push(0x00);
            }
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(&body);
        out
    }

    /// Build a minimal big-endian `RIFX/WAVE` buffer: [`wav`] with every size field
    /// (the form size and each chunk's) written big-endian, payloads untouched.
    fn rifx(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, payload) in chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
            body.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                body.push(0x00);
            }
        }
        let mut out = b"RIFX".to_vec();
        out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(&body);
        out
    }

    /// The 16-byte PCM `fmt ` payload of a RIFX file: the same fields as
    /// [`fmt_pcm`], stored big-endian.
    fn fmt_pcm_be() -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&1u16.to_be_bytes());
        f.extend_from_slice(&1u16.to_be_bytes());
        f.extend_from_slice(&44_100u32.to_be_bytes());
        f.extend_from_slice(&88_200u32.to_be_bytes());
        f.extend_from_slice(&2u16.to_be_bytes());
        f.extend_from_slice(&16u16.to_be_bytes());
        f
    }

    /// An `INFO` payload whose subchunk sizes are big-endian, as a RIFX file stores them.
    fn info_payload_be(pairs: &[(&[u8; 4], &str)]) -> Vec<u8> {
        let mut p = b"INFO".to_vec();
        for (cc, val) in pairs {
            let mut v = val.as_bytes().to_vec();
            v.push(0x00);
            p.extend_from_slice(*cc);
            p.extend_from_slice(&u32::try_from(v.len()).unwrap().to_be_bytes());
            p.extend_from_slice(&v);
            if v.len() % 2 == 1 {
                p.push(0x00);
            }
        }
        p
    }

    #[test]
    fn locate_audio_reads_rifx_sizes_big_endian() {
        // A size of 0x0000_0100 read little-endian is 0x0001_0000: past the file, so
        // an LE walk of this RIFX buffer cannot find the payload where it lies.
        let buf = rifx(&[
            (b"fmt ", fmt_pcm_be()),
            (b"fact", vec![0, 0, 0, 7]),
            (b"data", vec![0x5A; 0x100]),
        ]);
        let b = locate_audio(&buf).unwrap();
        assert_eq!(b.audio_offset, 12 + 8 + 16 + 8 + 4 + 8);
        assert_eq!(b.audio_length, 0x100);
    }

    #[test]
    fn rifx_form_end_is_decoded_big_endian() {
        // The form size alone decides this: data spans 36..52 while the BE form
        // size puts form_end at 48, so the payload spills out of the form. Read LE,
        // 40 would be a size of 0x2800_0000 and fail the physical-length check instead.
        let mut buf = rifx(&[(b"fmt ", fmt_pcm_be()), (b"data", vec![0x11; 8])]);
        let file_len = buf.len() as u64;
        buf[4..8].copy_from_slice(&40u32.to_be_bytes());
        assert_eq!(riff_wave_start(&buf), Ok((12, 48, ByteOrder::Big)));
        assert_eq!(locate_audio(&buf), Err(FormatError::Malformed));
        assert_eq!(seek(&buf, file_len), Err(FormatError::Malformed));
    }

    #[test]
    fn riff_wave_start_names_each_byte_order() {
        assert_eq!(
            riff_wave_start(b"RIFF\x04\0\0\0WAVE"),
            Ok((12, 12, ByteOrder::Little))
        );
        assert_eq!(
            riff_wave_start(b"RIFX\0\0\0\x04WAVE"),
            Ok((12, 12, ByteOrder::Big))
        );
        // RF64 and BW64 are refused by name; a magic in another case is not one.
        for (magic, error) in [
            (b"rifx", FormatError::NotWav),
            (b"XFIR", FormatError::NotWav),
            (b"RF64", FormatError::Wav64),
            (b"BW64", FormatError::Wav64),
        ] {
            let mut buf = magic.to_vec();
            buf.extend_from_slice(b"\0\0\0\x04WAVE");
            assert_eq!(riff_wave_start(&buf).as_ref(), Err(&error));
            if error == FormatError::Wav64 {
                assert_eq!(seek(&buf, 1 << 20), Err(error));
            }
        }
    }

    #[test]
    fn seeking_reads_rifx_front() {
        let data_len = 0x0300u32;
        let mut front = b"RIFX".to_vec();
        front.extend_from_slice(&(36 + data_len).to_be_bytes());
        front.extend_from_slice(b"WAVE");
        front.extend_from_slice(b"fmt ");
        front.extend_from_slice(&16u32.to_be_bytes());
        front.extend_from_slice(&fmt_pcm_be());
        front.extend_from_slice(b"data");
        front.extend_from_slice(&data_len.to_be_bytes());
        let audio_offset = front.len() as u64;
        let b = seek(&front, audio_offset + u64::from(data_len)).unwrap();
        assert_eq!(b.audio_offset, audio_offset);
        assert_eq!(b.audio_length, u64::from(data_len));
    }

    #[test]
    fn read_structure_of_rifx_front_keeps_payloads_verbatim() {
        let fact = vec![0, 0, 0x30, 0x39];
        let buf = rifx(&[
            (b"fmt ", fmt_pcm_be()),
            (b"fact", fact.clone()),
            (b"data", vec![0u8; 64]),
        ]);
        let front = &buf[..usize_from(locate_audio(&buf).unwrap().audio_offset)];
        let scan = read_structure(front).unwrap();
        assert_eq!(scan.fmt, fmt_pcm_be());
        assert_eq!(scan.fact, Some(fact));
        assert_eq!(scan.byte_order, ByteOrder::Big);
        let le = wav(&[(b"fmt ", fmt_pcm()), (b"data", vec![0u8; 4])]);
        assert_eq!(read_structure(&le).unwrap().byte_order, ByteOrder::Little);
    }

    #[test]
    fn read_tags_reads_rifx_info_and_id3_chunks() {
        use id3::{Tag, TagLike, Version};
        let mut tag = Tag::new();
        tag.set_album_artist("Various");
        let mut id3 = Vec::new();
        id3::Encoder::new()
            .version(Version::Id3v24)
            .encode(&tag, &mut id3)
            .unwrap();
        let buf = rifx(&[
            (b"fmt ", fmt_pcm_be()),
            (
                b"LIST",
                info_payload_be(&[(b"INAM", "Big Title"), (b"IART", "Big Artist")]),
            ),
            (b"id3 ", id3),
            (b"data", vec![0u8; 8]),
        ]);
        let tags = read_tags(&buf);
        for (k, v) in [
            ("title", "Big Title"),
            ("artist", "Big Artist"),
            ("albumartist", "Various"),
        ] {
            assert!(
                tags.contains(&(k.to_string(), v.to_string())),
                "{k} missing from {tags:?}"
            );
        }
    }

    /// Resolve an inline-only-except-audio layout against `audio` (no art, no
    /// binary tags), yielding the served bytes.
    fn serve(layout: &RegionLayout, audio: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for s in layout.segments() {
            match s {
                Segment::Inline(b) => out.extend_from_slice(b),
                Segment::BackingAudio { offset, len } => out.extend_from_slice(
                    &audio[usize_from(*offset)..usize_from(*offset) + usize_from(*len)],
                ),
                other => panic!("unexpected segment {other:?}"),
            }
        }
        out
    }

    #[test]
    fn synthesize_rifx_source_emits_rifx_with_big_endian_sizes() {
        let audio: Vec<u8> = (0..=6u8).collect(); // odd: exercises the data pad
        let src = rifx(&[
            (b"fmt ", fmt_pcm_be()),
            (b"fact", vec![0, 0, 0, 7]),
            (b"data", audio.clone()),
        ]);
        let bounds = locate_audio(&src).unwrap();
        let scan = read_structure(&src[..usize_from(bounds.audio_offset)]).unwrap();
        let tags = [
            TagInput::new("title", "Big"),
            TagInput::new("albumartist", "Various"),
        ];
        let layout = synthesize_layout(
            &scan,
            bounds.audio_offset,
            bounds.audio_length,
            &tags,
            &[],
            &[],
        )
        .unwrap();
        let out = serve(&layout, &src);

        assert_eq!(&out[0..4], b"RIFX");
        assert_eq!(
            u32::from_be_bytes(out[4..8].try_into().unwrap()) as usize,
            out.len() - 8
        );
        // Every chunk the synthesizer writes carries a big-endian size: walked BE,
        // the chunks tile the form exactly and each lands where its size says.
        let chunks = walk_chunks(&out);
        let ids: Vec<[u8; 4]> = chunks.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![*b"fmt ", *b"fact", *b"LIST", *b"id3 ", *b"data"]);
        let &Chunk {
            offset: last_off,
            len: last_len,
            ..
        } = chunks.last().unwrap();
        assert_eq!(last_off + last_len + (last_len & 1), out.len() as u64);
        // The source payloads ride through untouched, and so does the audio.
        let again = locate_audio(&out).unwrap();
        assert_eq!(
            &out[usize_from(again.audio_offset)..usize_from(again.audio_offset) + audio.len()],
            audio.as_slice()
        );
        assert_eq!(again.audio_length, 7);
        let rescan = read_structure(&out).unwrap();
        assert_eq!(rescan, scan);
        // The INFO subchunk sizes inside the LIST are big-endian too.
        let info = chunks.iter().find(|c| &c.id == b"LIST").unwrap();
        let body = payload(&out, *info).unwrap();
        assert_eq!(&body[4..8], b"INAM");
        assert_eq!(u32::from_be_bytes(body[8..12].try_into().unwrap()), 4);
        let tags = read_tags(&out);
        assert!(tags.contains(&("title".to_string(), "Big".to_string())));
        assert!(tags.contains(&("albumartist".to_string(), "Various".to_string())));
    }

    /// A `LIST('wavl')` waveform (#769): a `data` run, then a `slnt` silence of
    /// 1 000 samples, in place of a top-level `data` chunk.
    fn wavl_list(order: ByteOrder) -> Vec<u8> {
        let mut list = b"wavl".to_vec();
        for (id, payload) in [
            (b"data", vec![0x11u8; 4]),
            (b"slnt", order.u32_bytes(1_000).to_vec()),
        ] {
            list.extend_from_slice(id);
            list.extend_from_slice(&order.u32_bytes(4));
            list.extend_from_slice(&payload);
        }
        list
    }

    #[test]
    fn a_wavl_waveform_is_refused_by_name() {
        let le = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"LIST", wavl_list(ByteOrder::Little)),
        ]);
        let be = rifx(&[
            (b"fmt ", fmt_pcm_be()),
            (b"LIST", wavl_list(ByteOrder::Big)),
        ]);
        for buf in [le, be] {
            let len = buf.len() as u64;
            assert_eq!(locate_audio(&buf), Err(FormatError::WavWaveList));
            assert_eq!(seek(&buf, len).unwrap_err(), FormatError::WavWaveList);
            assert_eq!(
                seek(&buf[..12 + 24 + 12], len),
                Err(FormatError::WavWaveList),
                "the ceiling path sees only the list's header and type"
            );
        }
        assert!(
            FormatError::WavWaveList
                .to_string()
                .contains("LIST('wavl')")
        );
    }

    #[test]
    fn only_a_wavl_list_standing_in_for_data_is_refused_by_name() {
        // Another list type without `data` is still just not a WAV.
        let info = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"LIST", info_payload(&[(b"INAM", "x")])),
        ]);
        assert_eq!(locate_audio(&info), Err(FormatError::NotWav));
        // So is a wavl list with no `fmt ` to describe it.
        let no_fmt = wav(&[(b"LIST", wavl_list(ByteOrder::Little))]);
        assert_eq!(locate_audio(&no_fmt), Err(FormatError::NotWav));
        let len = no_fmt.len() as u64;
        assert_eq!(seek(&no_fmt, len), Err(FormatError::NotWav));
        // A list header whose type lies past the buffer cannot be named.
        let le = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"LIST", wavl_list(ByteOrder::Little)),
        ]);
        assert_eq!(
            seek(&le[..12 + 24 + 8], le.len() as u64),
            Err(FormatError::NotWav)
        );
        // A top-level `data` chunk is the waveform, whatever else the file holds.
        let both = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"LIST", wavl_list(ByteOrder::Little)),
            (b"data", vec![0x22; 6]),
        ]);
        assert_eq!(locate_audio(&both).unwrap().audio_length, 6);
        // It is the type of a `LIST` that says so, whole, and not what another chunk holds.
        let other = wav(&[(b"fmt ", fmt_pcm()), (b"junk", b"wavl".to_vec())]);
        assert_eq!(locate_audio(&other), Err(FormatError::NotWav));
    }

    #[test]
    fn walk_chunks_advances_past_each_payload() {
        // :47 the `8 + size (+ size&1)` advance. An odd first payload forces the
        // word-align term to matter; a wrong advance (either `+ → -`) lands off the
        // next header, so the second chunk is lost or misread.
        let buf = wav(&[(b"AAAA", vec![0x11; 3]), (b"data", vec![0xBB; 8])]);
        let ids: Vec<[u8; 4]> = walk_chunks(&buf).iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![*b"AAAA", *b"data"]);
    }

    /// A 16-byte PCM `fmt ` payload: mono, 44.1 kHz, 16-bit.
    fn fmt_pcm() -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&44_100u32.to_le_bytes());
        f.extend_from_slice(&88_200u32.to_le_bytes());
        f.extend_from_slice(&2u16.to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes());
        f
    }

    #[test]
    fn locate_requires_fmt_chunk() {
        // :67 `== → !=`: a data-only WAV (no `fmt `). Original: `any(id == "fmt ")`
        // is false → NotWav. The `!=` mutant is true (the data chunk is != "fmt ")
        // → has_fmt, so it returns Ok/Malformed instead of NotWav.
        let buf = wav(&[(b"data", vec![0x11; 8])]);
        assert_eq!(locate_audio(&buf), Err(FormatError::NotWav));
    }

    #[test]
    fn locate_accepts_data_with_trailing_chunk() {
        // :71 `> → <`: a valid WAV with a chunk AFTER `data`, so off+len < buf.len.
        // Original `off+len > buf.len` is false → Ok. The `<` mutant is true →
        // Malformed.
        let buf = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"data", vec![0x11; 8]),
            (b"junk", vec![0x00; 4]),
        ]);
        let bounds = locate_audio(&buf).unwrap();
        assert_eq!(bounds.audio_length, 8);
    }

    #[test]
    fn info_fourcc_emits_each_mapped_key() {
        // :119-124 arm deletions: each key must map to its INFO FourCC. A deleted
        // arm makes the key unmapped → no payload (single-tag input → None).
        let cases: [(&str, &[u8; 4]); 6] = [
            ("artist", b"IART"),
            ("album", b"IPRD"),
            ("date", b"ICRD"),
            ("genre", b"IGNR"),
            ("comment", b"ICMT"),
            ("tracknumber", b"ITRK"),
        ];
        for (key, cc) in cases {
            let payload = build_info_payload(&[TagInput::new(key, "X")], ByteOrder::Little)
                .unwrap()
                .unwrap_or_else(|| panic!("INFO payload for {key}"));
            assert!(
                payload.windows(4).any(|w| w == &cc[..]),
                "key {key} must emit FourCC {:?}",
                std::str::from_utf8(cc).unwrap()
            );
        }
    }

    #[test]
    fn build_info_payload_word_aligns_values() {
        // :155 `v.len() % 2 == 1`. v = value bytes + NUL.
        // Value "a"  -> v.len()=2 (even, NO pad). Kills `% → /` (2/2==1 pads) and
        //               `== → !=` (2%2=0 != 1 pads).
        // Value "ab" -> v.len()=3 (odd, padded). Kills `% → +` (3+2 != 1, no pad).
        let even = build_info_payload(&[TagInput::new("title", "a")], ByteOrder::Little)
            .unwrap()
            .unwrap();
        // "INFO"(4) + "INAM"(4) + len(4) + "a\0"(2) = 14, no pad.
        assert_eq!(even.len(), 14);

        let odd = build_info_payload(&[TagInput::new("title", "ab")], ByteOrder::Little)
            .unwrap()
            .unwrap();
        // "INFO"(4) + "INAM"(4) + len(4) + "ab\0"(3) + pad(1) = 16.
        assert_eq!(odd.len(), 16);
    }

    /// The `id3 ` chunk serves the canonical key's value first, whatever the order.
    #[test]
    fn info_holds_the_value_id3_serves_first() {
        for (tags, value) in [
            (
                &[("TITLE", "custom"), ("title", "built-in")][..],
                "built-in",
            ),
            (&[("TIT2", "native")], "native"),
        ] {
            let tags: Vec<_> = tags.iter().map(|(k, v)| TagInput::new(k, v)).collect();
            let info = build_info_payload(&tags, ByteOrder::Little)
                .unwrap()
                .unwrap();
            let read = read_info_tags(
                &info[4..],
                ByteOrder::Little,
                0,
                &mut Skipped::default(),
                &mut vec![],
            );
            assert_eq!(read, [("title".to_string(), value.to_string())]);
        }
    }

    #[test]
    fn info_has_the_total_as_the_id3_chunk_has() {
        // The second as a store of an old scan can have it, with two values in one row.
        for number in ["3", "3\x004"] {
            let tags = [
                TagInput::new("tracknumber", number),
                TagInput::new("tracktotal", "9"),
            ];
            let info = build_info_payload(&tags, ByteOrder::Little).unwrap();
            assert_eq!(info.unwrap(), b"INFOITRK\x04\0\0\x003/9\0");
        }
    }

    #[test]
    fn push_inline_chunk_word_aligns_payload() {
        // :168 `payload.len() % 2 == 1`.
        // Even payload (len 2): NO pad. Kills `% → /` (2/2==1 pads).
        let mut segs = Vec::new();
        push_inline_chunk(&mut segs, b"test", &[0xAA, 0xBB], ByteOrder::Little).unwrap();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].len(), 10); // "test"(4) + len(4) + payload(2)

        // Odd payload (len 3): padded. Kills `% → +` (3+2 != 1, no pad).
        let mut segs2 = Vec::new();
        push_inline_chunk(&mut segs2, b"test", &[0xAA, 0xBB, 0xCC], ByteOrder::Little).unwrap();
        assert_eq!(segs2[0].len(), 12); // 4 + 4 + 3 + pad(1)
    }

    /// An `INFO` payload: `"INFO"` FourCC + NUL-terminated, word-aligned subchunks.
    fn info_payload(pairs: &[(&[u8; 4], &str)]) -> Vec<u8> {
        let mut p = b"INFO".to_vec();
        for (cc, val) in pairs {
            let mut v = val.as_bytes().to_vec();
            v.push(0x00);
            p.extend_from_slice(*cc);
            p.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            p.extend_from_slice(&v);
            if v.len() % 2 == 1 {
                p.push(0x00);
            }
        }
        p
    }

    #[test]
    fn info_to_key_decodes_each_mapped_fourcc() {
        // :245-249 arm deletions: each INFO FourCC must decode to its tag key.
        let cases: [(&[u8; 4], &str, &str); 4] = [
            (b"IPRD", "album", "Anthology"),
            (b"ICRD", "date", "1999"),
            (b"ICMT", "comment", "Nice"),
            (b"ITRK", "tracknumber", "3"),
        ];
        for (cc, key, val) in cases {
            let buf = wav(&[
                (b"fmt ", fmt_pcm()),
                (b"LIST", info_payload(&[(cc, val)])),
                (b"data", vec![0x00; 4]),
            ]);
            let tags = read_tags(&buf);
            assert!(
                tags.contains(&(key.to_string(), val.to_string())),
                "FourCC {:?} must decode to {key}",
                std::str::from_utf8(cc).unwrap()
            );
        }
    }

    #[test]
    fn read_tags_rejects_short_list_without_panic() {
        // :300 `&& → ||`: a LIST chunk with a <4-byte payload. Original
        // short-circuits (`len >= 4` false → no INFO, empty). The `||` mutant
        // evaluates `&slice[0..4]` on the 2-byte slice → panic. Asserting the clean
        // empty result kills it (panic ≠ empty).
        let buf = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"LIST", vec![0x49, 0x4E]), // "IN" — 2 bytes, < 4
            (b"data", vec![0x00; 4]),
        ]);
        assert!(read_tags(&buf).is_empty());
    }

    /// Byte offset, in the assembled stream, of the first `Inline` segment whose
    /// first four bytes are `fourcc`. Used to assert RIFF word-alignment.
    fn inline_offset_of(layout: &RegionLayout, fourcc: &[u8; 4]) -> u64 {
        let mut off = 0u64;
        for s in layout.segments() {
            if let Segment::Inline(b) = s
                && b.len() >= 4
                && &b[0..4] == fourcc
            {
                return off;
            }
            off += s.len();
        }
        panic!("no inline chunk starting with {fourcc:?}");
    }

    #[test]
    fn synthesize_word_aligns_embedded_id3_chunk() {
        // :207 `tag_len % 2 == 1` — the pad after the `id3 ` chunk. When tag_len is
        // odd, the original pads so the following `data` chunk starts on an even
        // byte (RIFF word-alignment). Both mutants (`/`, `+`) drop that pad for odd
        // tag_len, landing `data` on an odd offset.
        //
        // Find tags whose ID3v2 tag_len is odd (parity depends on id3 framing, so
        // discover it rather than hard-code). "albumartist" maps to id3 only (no
        // INFO/LIST chunk), keeping the layout simple.
        let mut tags = Vec::new();
        let mut tag_len = 0u64;
        for n in 1..64 {
            let cand = vec![TagInput::new("albumartist", &"x".repeat(n))];
            let (_, tl) = crate::mp3::build_id3v2_segments(&cand, &[], &[]).unwrap();
            if tl % 2 == 1 {
                tags = cand;
                tag_len = tl;
                break;
            }
        }
        assert_eq!(tag_len % 2, 1, "expected to find an odd-length id3 tag");

        let scan = WavScan {
            fmt: fmt_pcm(),
            fact: None,
            byte_order: ByteOrder::Little,
        };
        let layout = synthesize_layout(&scan, 0, 8, &tags, &[], &[]).unwrap();
        assert_eq!(
            inline_offset_of(&layout, b"data") % 2,
            0,
            "the data chunk must be word-aligned"
        );
    }

    #[test]
    fn synthesize_rejects_riff_size_overflow() {
        // `BackingAudio` is virtual (no real allocation), so we can pass
        // `audio_length == u32::MAX`: it passes the audio_length u32 check but makes
        // `riff_size > u32::MAX` once the other chunks are added.
        //
        // NOTE — this must use exactly u32::MAX, not `u32::MAX + 1`: the larger
        // value is caught by the audio_length conversion first and never reaches
        // the riff_size check.
        let scan = WavScan {
            fmt: fmt_pcm(),
            fact: None,
            byte_order: ByteOrder::Little,
        };
        let res = synthesize_layout(&scan, 0, u64::from(u32::MAX), &[], &[], &[]);
        assert_eq!(res, Err(FormatError::TooLarge));
    }

    /// A file of `front`, and zeros up to `len`, that notes how much is read of it.
    struct Long<'a> {
        front: &'a [u8],
        len: u64,
        pos: u64,
        read: u64,
    }

    impl Read for Long<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = usize_from((buf.len() as u64).min(self.len.saturating_sub(self.pos)));
            for byte in &mut buf[..n] {
                *byte = self.front.get(usize_from(self.pos)).copied().unwrap_or(0);
                self.pos += 1;
            }
            self.read += n as u64;
            Ok(n)
        }
    }

    impl Seek for Long<'_> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            let SeekFrom::Start(pos) = to else {
                panic!("{to:?}");
            };
            self.pos = pos;
            Ok(pos)
        }
    }

    fn long(front: &[u8], len: u64) -> Long<'_> {
        Long {
            front,
            len,
            pos: 0,
            read: 0,
        }
    }

    /// The bounds in a file of `front`, and zeros up to `len`.
    fn seek(front: &[u8], len: u64) -> Result<WavBounds> {
        match read_without_audio(&mut long(front, len), len, 1 << 20) {
            Ok(found) => Ok(found.bounds),
            Err(WavReadError::Format(e)) => Err(e),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn seeking_reads_the_tags_on_both_sides_of_the_audio_and_nothing_else() {
        let id3 = crate::fuzz_check::fixtures::id3v24_text_tag(&[("title", "Tag2")]);
        assert_eq!(id3.len() % 2, 1, "it needs a pad byte");
        // Of an even length and of an odd one.
        let [front, odd] = ["Front", "Front!"]
            .map(|title| crate::fuzz_check::fixtures::id3v24_text_tag(&[("title", title)]));
        assert_ne!(front.len() % 2, odd.len() % 2);
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let list = |name| match order {
                ByteOrder::Little => info_payload(&[(b"IART", name)]),
                ByteOrder::Big => info_payload_be(&[(b"IART", name)]),
            };
            let audio = vec![0x5A; 100_001];
            let chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![
                (b"fmt ", fmt_pcm()),
                (b"LIST", list("first")),
                (b"data", audio.clone()),
                (b"junk", vec![1; 50_000]),
                (b"id3 ", id3.clone()),
                (b"LIST", list("later")),
            ];
            let form = match order {
                ByteOrder::Little => wav(&chunks),
                ByteOrder::Big => rifx(&chunks),
            };
            for in_front in [&b""[..], &front, &odd] {
                let file = [in_front, &form].concat();
                let len = file.len() as u64;
                let mut reader = long(&file, len);
                let found = read_without_audio(&mut reader, len, 1 << 20).unwrap();
                assert_eq!(found.bounds, locate_audio(&file).unwrap());
                assert_eq!(found.front, file[..usize_from(found.bounds.audio_offset)]);
                // A whole form of its own, as if the file had no more than that.
                let kept: Vec<_> = (chunks.iter())
                    .filter(|(id, _)| *id != b"junk")
                    .map(|(id, body)| match *id {
                        b"data" => (*id, vec![]),
                        _ => (*id, body.clone()),
                    })
                    .collect();
                let form = match order {
                    ByteOrder::Little => wav(&kept),
                    ByteOrder::Big => rifx(&kept),
                };
                assert_eq!(found.metadata, [in_front, &form].concat());
                let (kept, whole) = (read_metadata(&found.metadata), read_metadata(&file));
                assert_eq!(kept.tags, whole.tags);
                assert_eq!(
                    kept.tags,
                    pairs(&[("title", "Tag2"), ("artist", "later")]),
                    "{order:?}"
                );
                assert!(reader.read < 2_000, "{} bytes read", reader.read);
            }
        }
    }

    #[test]
    fn a_tag_chunk_that_runs_past_the_form_is_read() {
        let list = info_payload(&[(b"IART", "whole")]);
        let mut file = wav(&[(b"fmt ", fmt_pcm()), (b"data", vec![1; 8]), (b"LIST", list)]);
        let len = file.len() as u64;
        // Less its last bytes, and all but the chunk's header.
        for short in [4, 18] {
            let form = u32::try_from(file.len()).unwrap() - 8 - short;
            file[4..8].copy_from_slice(&form.to_le_bytes());
            let found = read_without_audio(&mut long(&file, len), len, 1 << 20).unwrap();
            assert_eq!(read_tags(&found.metadata), pairs(&[("artist", "whole")]));
            assert_eq!(read_tags(&file), read_tags(&found.metadata));
        }
        // Of the file it cannot run out.
        let cut = &file[..file.len() - 3];
        let found = read_without_audio(&mut long(cut, len - 3), len - 3, 1 << 20).unwrap();
        assert_eq!(read_tags(&found.metadata), []);
        assert_eq!(read_tags(cut), []);
    }

    /// What it holds in memory has a limit, wherever it is.
    #[test]
    fn metadata_over_the_cap_is_refused() {
        let id3 = crate::fuzz_check::fixtures::id3v24_text_tag(&[("title", &"x".repeat(900))]);
        let data = (b"data", vec![0x5A; 5_000]);
        let fmt = (b"fmt ", fmt_pcm());
        let tag = (b"id3 ", id3.clone());
        let before = wav(&[fmt.clone(), tag.clone(), data.clone()]);
        let after = wav(&[fmt.clone(), data.clone(), tag]);
        let in_front = [id3, wav(&[fmt, data])].concat();
        for file in [before, after, in_front] {
            let len = file.len() as u64;
            let read = |cap| read_without_audio(&mut long(&file, len), len, cap);
            assert!(matches!(
                read(900),
                Err(WavReadError::MetadataTooLarge { size, cap: 900 }) if size > 900 && size < 1_100
            ));
            assert!(read(1_100).is_ok());
        }
    }

    /// The size it names is that of all it would hold, and the cap may be reached.
    #[test]
    fn the_metadata_cap_is_exact() {
        let id3 = crate::fuzz_check::fixtures::id3v24_text_tag(&[("title", "Front")]);
        // The last is of an odd length, and padded.
        let lists = [info_payload(&[(b"IART", "x")]), b"INFO\0".to_vec()];
        let [even, odd] = lists.clone().map(|list| (b"LIST", list));
        let form = wav(&[(b"fmt ", fmt_pcm()), (b"data", vec![0x5A; 500]), even, odd]);
        let file = [&id3[..], &form].concat();
        let read = |cap| {
            let len = file.len() as u64;
            match read_without_audio(&mut long(&file, len), len, cap) {
                Ok(_) => None,
                Err(WavReadError::MetadataTooLarge { size, cap: named }) => {
                    assert_eq!(named, cap);
                    Some(size)
                }
                Err(e) => panic!("{e}"),
            }
        };
        let front = id3.len() as u64 + 12;
        // The rest of the header, `fmt ` and the header of `data`; then each `LIST` with
        // its header, and the padding of the second.
        assert_eq!(lists.each_ref().map(|list| list.len() % 2), [0, 1]);
        let lists: usize = lists.iter().map(|list| 8 + list.len()).sum();
        let all = front + 8 + 16 + 8 + lists as u64 + 1;
        let len = file.len() as u64;
        let found = read_without_audio(&mut long(&file, len), len, len).unwrap();
        assert_eq!(found.metadata.len() as u64, all);
        assert_eq!(read(front - 1), Some(front));
        for cap in [front, all - 1] {
            assert_eq!(read(cap), Some(all));
        }
        assert_eq!(read(all), None);
    }

    #[test]
    fn a_file_too_short_for_a_form_is_not_a_wav() {
        let id3 = crate::fuzz_check::fixtures::id3v24_text_tag(&[("title", "Front")]);
        let form = wav(&[]);
        for file in [
            &[][..],
            &form[..11],
            &form,
            &id3,
            &[&id3[..], &form[..11]].concat(),
        ] {
            assert_eq!(seek(file, file.len() as u64), Err(FormatError::NotWav));
        }
    }

    /// #860.
    #[test]
    fn a_file_that_leaves_open_which_bytes_are_its_audio_is_damaged() {
        let both = |file: &[u8]| {
            let found = locate_audio(file);
            assert_eq!(seek(file, file.len() as u64), found);
            found
        };
        let (fmt, data) = ((b"fmt ", fmt_pcm()), (b"data", vec![0x5A; 64]));
        let empty = (b"data", vec![]);
        for second in [&data, &empty] {
            let file = wav(&[fmt.clone(), data.clone(), second.clone()]);
            assert_eq!(both(&file), Err(SEVERAL_DATA));
        }
        let list = (b"LIST", info_payload(&[(b"INAM", "x")]));
        let file = wav(&[fmt.clone(), list, empty.clone()]);
        assert_eq!(both(&file).unwrap().audio_length, 0);
        // Whether or not what follows is part of the form.
        assert_eq!(both(&[file, vec![0x5A; 64]].concat()), Err(EMPTY_DATA));
        let file = wav(&[fmt, empty, (b"junk", vec![0x5A; 64])]);
        assert_eq!(both(&file), Err(EMPTY_DATA));
    }

    /// Zeros, with a `data` chunk at one place, that count how much is read of them.
    struct Zeros {
        data: u64,
        pos: u64,
        read: u64,
    }

    impl Read for Zeros {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(0);
            if let Some(at) = self.data.checked_sub(self.pos).map(usize_from)
                && at < buf.len()
            {
                buf[at..at + 4].copy_from_slice(b"data");
            }
            self.pos += buf.len() as u64;
            self.read += buf.len() as u64;
            Ok(buf.len())
        }
    }

    impl Seek for Zeros {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let SeekFrom::Start(pos) = pos else {
                panic!("not from the start")
            };
            self.pos = pos;
            Ok(pos)
        }
    }

    /// A recorder may have made the file as long as the disk allowed.
    #[test]
    fn the_look_past_the_form_ends() {
        let limit = 64 << 20;
        for (data, found) in [(limit - 8, true), (limit, false)] {
            let (pos, read) = (0, 0);
            let mut zeros = Zeros { data, pos, read };
            let seen = data_past_form(&mut zeros, 0, 1 << 40, ByteOrder::Little).unwrap();
            assert_eq!(seen, found, "{data}");
            assert_eq!(zeros.read, limit);
        }
    }

    /// The form's size may leave out a second `data`, which players find all the same.
    #[test]
    fn a_second_data_chunk_past_the_form_is_damage() {
        let both = |file: &[u8]| {
            let found = locate_audio(file);
            assert_eq!(seek(file, file.len() as u64), found);
            found
        };
        let id3 = crate::fuzz_check::fixtures::id3v24_text_tag(&[("title", "Front")]);
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let chunk = |id: &[u8; 4], len: usize| {
                let mut out = id.to_vec();
                let size = u32::try_from(len).unwrap();
                out.extend(match order {
                    ByteOrder::Little => size.to_le_bytes(),
                    ByteOrder::Big => size.to_be_bytes(),
                });
                out.resize(8 + len + len % 2, 0x5A);
                out
            };
            for audio in [64, 63] {
                let data = (b"data", vec![0x5A; audio]);
                let form = match order {
                    ByteOrder::Little => wav(&[(b"fmt ", fmt_pcm()), data]),
                    ByteOrder::Big => rifx(&[(b"fmt ", fmt_pcm_be()), data]),
                };
                for front in [form.clone(), [&id3[..], &form[..]].concat()] {
                    let bounds = both(&front).unwrap();
                    assert_eq!(bounds.audio_length, audio as u64);
                    // A block is read at a time: the header lies in one, across two, and
                    // far past the first.
                    let data = chunk(b"data", 64);
                    for before in [
                        vec![],
                        chunk(b"junk", 5),
                        vec![0; 4080],
                        vec![0; 4088],
                        vec![0; 4096],
                        [vec![0; 24], chunk(b"junk", 4060)].concat(),
                        chunk(b"junk", 100_000),
                    ] {
                        let file = [&front[..], &before, &data].concat();
                        assert_eq!(both(&file), Err(SEVERAL_DATA), "{}", before.len());
                        // Its header is enough, and nothing less is.
                        let end = file.len() - 64;
                        assert_eq!(both(&file[..end]), Err(SEVERAL_DATA));
                        assert_eq!(both(&file[..end - 1]), Ok(bounds.clone()));
                    }
                    // Not one that is inside of another chunk, or that no chunk leads to.
                    let hidden = [chunk(b"junk", 200), chunk(b"id3 ", 7)].concat();
                    let mut hidden = [&front[..], &hidden].concat();
                    hidden[front.len() + 8..][..4].copy_from_slice(b"data");
                    assert_eq!(both(&hidden), Ok(bounds.clone()));
                }
            }
        }
    }

    #[test]
    fn a_file_of_nothing_but_chunk_headers_ends() {
        let filler: Vec<_> = (0..MAX_CHUNKS).map(|_| (b"junk", vec![])).collect();
        let few = [
            vec![(b"fmt ", fmt_pcm()), (b"data", vec![1; 4])],
            filler[..9].to_vec(),
        ];
        assert!(locate_audio(&wav(&few.concat())).is_ok());
        let most = [few[0].clone(), filler[..MAX_CHUNKS - 2].to_vec()].concat();
        assert!(locate_audio(&wav(&most)).is_ok());
        let many = [&most[..], &filler[..1]].concat();
        assert_eq!(locate_audio(&wav(&many)), Err(FormatError::Malformed));
    }

    /// A front-only RIFF/WAVE buffer: `fmt ` (16 bytes) plus a `data` chunk header
    /// declaring `data_len` bytes of payload, with the payload itself absent — the
    /// shape the ceiling probe sees when the audio runs past the read budget. The
    /// `data` payload begins at offset 44.
    fn wav_front(data_len: u64) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"fmt ");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend(std::iter::repeat_n(0u8, 16));
        body.extend_from_slice(b"data");
        body.extend_from_slice(&u32::try_from(data_len).unwrap().to_le_bytes());
        let mut v = b"RIFF".to_vec();
        let riff_size = 36u32 + u32::try_from(data_len).unwrap(); // form: WAVE + fmt + data hdr + payload
        v.extend_from_slice(&riff_size.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(&body);
        v
    }

    #[test]
    fn seeking_trusts_data_header_without_payload() {
        let data_len = 200u64;
        let front = wav_front(data_len);
        let audio_offset = front.len() as u64; // 44
        let file_len = audio_offset + data_len;
        let b = seek(&front, file_len).unwrap();
        assert_eq!(b.audio_offset, audio_offset);
        assert_eq!(b.audio_length, data_len);
    }

    #[test]
    fn seeking_accepts_data_shorter_than_file() {
        // Chunks trailing the payload make the file larger than `off + len`.
        let data_len = 200u64;
        let front = wav_front(data_len);
        let audio_offset = front.len() as u64;
        let file_len = audio_offset + data_len + 64;
        let b = seek(&front, file_len).unwrap();
        assert_eq!(b.audio_offset, audio_offset);
        assert_eq!(b.audio_length, data_len);
    }

    #[test]
    fn seeking_rejects_data_running_past_file() {
        // A header claiming more payload than the file holds is corrupt, not trusted.
        let front = wav_front(1_000);
        let audio_offset = front.len() as u64;
        let file_len = audio_offset + 10;
        assert_eq!(seek(&front, file_len), Err(FormatError::Malformed));
    }

    #[test]
    fn seeking_requires_fmt_chunk() {
        // `data` present but no `fmt `: not a usable WAV, must be rejected.
        let mut body = Vec::new();
        body.extend_from_slice(b"data");
        body.extend_from_slice(&200u32.to_le_bytes());
        let mut front = b"RIFF".to_vec();
        front.extend_from_slice(&0u32.to_le_bytes());
        front.extend_from_slice(b"WAVE");
        front.extend_from_slice(&body);
        let file_len = front.len() as u64 + 200;
        assert_eq!(seek(&front, file_len), Err(FormatError::NotWav));
    }

    #[test]
    fn locate_audio_rejects_form_end_before_data() {
        // The `data` header is in-form (so it is walked), but its payload spills past
        // the declared form: data spans 36..52 while form_end = 48. Reject on the
        // `data_end > form_end` check.
        let mut buf = wav(&[(b"fmt ", fmt_pcm()), (b"data", vec![0x11; 8])]);
        buf[4..8].copy_from_slice(&40u32.to_le_bytes()); // form_end = 48, inside the data payload
        assert_eq!(locate_audio(&buf), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_rejects_form_end_past_file() {
        let mut buf = wav(&[(b"fmt ", fmt_pcm()), (b"data", vec![0x11; 8])]);
        let huge = u32::try_from(buf.len()).unwrap() + 100;
        buf[4..8].copy_from_slice(&huge.to_le_bytes()); // form_end > physical file
        assert_eq!(locate_audio(&buf), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_accepts_valid_form_with_odd_chunk_and_trailing_metadata() {
        // Odd-size chunk before data (word-padded) + a LIST chunk trailing data, all
        // inside a correctly-sized RIFF form. Must still parse.
        let buf = wav(&[
            (b"fmt ", fmt_pcm()),
            (b"data", vec![0x22; 7]), // odd payload -> 1 pad byte
            (b"LIST", vec![0x33; 4]),
        ]);
        let b = locate_audio(&buf).unwrap();
        assert_eq!(b.audio_length, 7);
    }

    #[test]
    fn seeking_rejects_form_end_before_data() {
        // Ceiling path: the `data` header is in-form but its payload spills past the
        // declared form (data 36..52, form_end = 48) while still fitting the physical
        // file. Must reject on the `data_end > form_end` check.
        let mut buf = wav(&[(b"fmt ", fmt_pcm()), (b"data", vec![0x11; 8])]);
        let file_len = buf.len() as u64;
        buf[4..8].copy_from_slice(&40u32.to_le_bytes()); // form_end = 48, inside the data payload
        assert_eq!(seek(&buf, file_len), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_rejects_fmt_outside_declared_form() {
        // `data` first (in-form), then a `fmt ` chunk located past `form_end`.
        // `walk_chunks` clamps to the form, so the out-of-form `fmt ` is invisible:
        // the file has no in-form `fmt ` and is skipped as NotWav. (data spans
        // 12..28 == form_end; fmt spans 28..52, entirely outside the form.)
        let mut buf = wav(&[(b"data", vec![0x11; 8]), (b"fmt ", fmt_pcm())]);
        buf[4..8].copy_from_slice(&20u32.to_le_bytes()); // form_end = 28: covers data, not fmt
        assert_eq!(locate_audio(&buf), Err(FormatError::NotWav));
    }

    #[test]
    fn seeking_rejects_fmt_outside_declared_form() {
        let mut buf = wav(&[(b"data", vec![0x11; 8]), (b"fmt ", fmt_pcm())]);
        let file_len = buf.len() as u64;
        buf[4..8].copy_from_slice(&20u32.to_le_bytes()); // form_end = 28: covers data, not fmt
        assert_eq!(seek(&buf, file_len), Err(FormatError::NotWav));
    }

    #[test]
    fn wav_read_binary_tags_extracts_id3_chunk_frames() {
        use id3::frame::{Content, Unknown};
        use id3::{Frame, Tag, TagLike, Version};
        let mut tag = Tag::new();
        tag.add_frame(Frame::with_content(
            "PRIV",
            Content::Unknown(Unknown {
                data: vec![5, 6, 7],
                version: Version::Id3v24,
            }),
        ));
        let mut id3 = Vec::new();
        id3::Encoder::new()
            .version(Version::Id3v24)
            .encode(&tag, &mut id3)
            .unwrap();
        let wav = wav(&[(b"id3 ", id3)]);

        let (opaque, _promoted) = super::read_binary_tags(&wav);
        let priv_tag = opaque
            .iter()
            .find(|e| e.key == "PRIV")
            .expect("PRIV preserved");
        assert_eq!(priv_tag.payload, vec![5, 6, 7]);
    }

    // Documented EQUIVALENT mutants in this file (no test targets them; each was
    // confirmed by hand-apply — the relevant test stays green under the mutation):
    //  * synthesize_layout:186  `audio_length > u32::MAX` (both `==` and `>=`).
    //    `body_len >= audio_length`, so whenever this would fire, `riff_size`
    //    overflows and the :227 guard returns the identical TooLarge.
    //  * synthesize_layout:227  `> → >=` only. Every synthesized chunk is
    //    word-aligned, so `riff_size` is always even; `riff_size == u32::MAX` (odd)
    //    is unreachable, the only point where `>` and `>=` differ.

    fn info_list(pairs: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut p = b"INFO".to_vec();
        for (id, v) in pairs {
            p.extend_from_slice(*id);
            p.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            p.extend_from_slice(v);
            p.extend(std::iter::repeat_n(0, v.len() % 2));
        }
        p
    }

    fn wav_of(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = b"WAVE".to_vec();
        for (id, v) in chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            body.extend_from_slice(v);
            body.extend(std::iter::repeat_n(0, v.len() % 2));
        }
        let len = u32::try_from(body.len()).unwrap().to_le_bytes();
        [&b"RIFF"[..], &len, &body].concat()
    }

    fn pairs(tags: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |&(k, v): &(&str, &str)| (k.to_string(), v.to_string());
        tags.iter().map(owned).collect()
    }

    /// #818: a `fmt ` that the front-only structure read could not find is refused by
    /// every probe, not first when the file is opened.
    #[test]
    fn a_format_after_the_data_is_refused() {
        let fmt = fmt_pcm();
        let after = wav_of(&[(b"data", &[7; 64]), (b"fmt ", &fmt)]);
        assert_eq!(locate_audio(&after), Err(FormatError::WavFormatAfterData));
        assert_eq!(
            seek(&after, after.len() as u64),
            Err(FormatError::WavFormatAfterData)
        );
        // A second one there is no matter.
        let both = wav_of(&[(b"fmt ", &fmt), (b"data", &[7; 64]), (b"fmt ", &fmt)]);
        assert!(locate_audio(&both).is_ok());
    }

    /// #820.
    #[test]
    fn info_text_is_decoded_as_what_it_is() {
        let read = |cset: Option<u16>, text: &[u8]| {
            let list = info_list(&[(b"INAM", text), (b"IART", b"plain")]);
            let page = cset.map(|p| [&p.to_le_bytes()[..], &[0; 6]].concat());
            let mut chunks: Vec<(&[u8; 4], &[u8])> = vec![(b"LIST", &list)];
            chunks.extend(page.iter().map(|p| (b"CSET", &p[..])));
            let metadata = read_metadata(&wav_of(&chunks));
            let title = metadata.tags.iter().find(|(k, _)| k == "title");
            assert!(metadata.tags.contains(&("artist".into(), "plain".into())));
            (title.map(|(_, v)| v.clone()), metadata.skipped.all())
        };
        let is = |s: &str| (Some(s.to_string()), vec![]);
        for page in [None, Some(0), Some(1252), Some(28591), Some(65001)] {
            assert_eq!(read(page, b"Bj\xF6rk \x80\x9F\xA0"), is("Björk €Ÿ\u{A0}"));
            assert_eq!(read(page, "Björk".as_bytes()), is("Björk"));
        }
        // UTF-8 whatever it says; another code page's own is not guessed at.
        assert_eq!(read(Some(932), "Björk".as_bytes()), is("Björk"));
        let refused = vec!["INAM: it is in code page 932".to_string()];
        assert_eq!(read(Some(932), b"\x83\x41"), (None, refused));
        // Nor does an earlier list's value stand in for it.
        let old = info_list(&[(b"INAM", b"old"), (b"IGNR", b"kept")]);
        let new = info_list(&[(b"INAM", b"\x83\x41")]);
        let page = [&932u16.to_le_bytes()[..], &[0; 6]].concat();
        let both = wav_of(&[(b"LIST", &old), (b"LIST", &new), (b"CSET", &page)]);
        assert_eq!(read_tags(&both), [("genre".into(), "kept".into())]);
        // It ends at its first NUL.
        assert_eq!(read(None, b"one\0two\0"), is("one"));
        assert_eq!(read(None, b"\0two"), (None, vec![]));
    }

    #[test]
    fn a_code_page_is_in_the_byte_order_of_the_file() {
        for (raw, order) in [([0xA4, 3], ByteOrder::Little), ([3, 0xA4], ByteOrder::Big)] {
            let chunks = [
                Chunk {
                    id: *b"LIST",
                    offset: 0,
                    len: 0,
                    list: None,
                },
                Chunk {
                    id: *b"CSET",
                    offset: 0,
                    len: 2,
                    list: None,
                },
            ];
            assert_eq!(info_code_page(&raw, &chunks, order), 932);
            assert_eq!(info_code_page(&raw, &chunks[..1], order), 0);
        }
    }

    #[test]
    fn info_copyright_and_part_are_read() {
        let read = |fields| read_tags(&wav_of(&[(b"LIST", &info_list(fields))]));
        assert_eq!(
            read(&[(b"ICOP", b"(c) A")]),
            pairs(&[("copyright", "(c) A")])
        );
        assert_eq!(read(&[(b"IPRT", b"7")]), pairs(&[("tracknumber", "7")]));
        // One number, the more usual of the two, in either order.
        let one = pairs(&[("tracknumber", "3")]);
        assert_eq!(read(&[(b"IPRT", b"7"), (b"ITRK", b"3")]), one);
        assert_eq!(read(&[(b"ITRK", b"3"), (b"IPRT", b"7")]), one);
        assert_eq!(info_fourcc("copyright"), Some(b"ICOP"));
    }

    /// One read gives all that the separate ones do.
    #[test]
    fn everything_in_the_id3_chunk_is_read_at_once() {
        // `POPM` and `PRIV`, and a frame that cannot be read.
        let frames = b"POPM\0\0\0\x02\0\0\0\x80PRIV\0\0\0\x02\0\0o\0TIT2\0\0\0\x02\0\x40xx";
        let size = u8::try_from(frames.len()).unwrap();
        let id3 = [&b"ID3\x03\0\0\0\0\0"[..], &[size], frames].concat();
        let list = info_list(&[(b"INAM", b"from info")]);
        let wav = wav_of(&[(b"id3 ", &id3), (b"LIST", &list)]);
        let metadata = read_metadata(&wav);
        let tags = pairs(&[("rating", "128"), ("title", "from info")]);
        assert_eq!(metadata.tags, tags);
        assert_eq!(read_tags(&wav), tags);
        assert_eq!(metadata.binary_tags, read_binary_tags(&wav).0);
        assert_eq!(metadata.binary_tags.len(), 1);
        assert_eq!(metadata.skipped, ["TIT2: it is encrypted"]);
    }
}
