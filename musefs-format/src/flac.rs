use crate::bytes::read_u32_be;
use crate::error::{FormatError, Result};
use crate::id3v2;
use crate::probe::Extent;
use crate::size;
use crate::skipped::Skipped;
use crate::vorbiscomment::Comments;

mod frame;

pub use frame::FRAME_SEARCH_LEN;
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) use frame::{close as close_frame, close_header as close_frame_header};

pub(crate) const FLAC_MARKER: &[u8; 4] = b"fLaC";

pub(crate) const BLOCK_STREAMINFO: u8 = 0;
pub(crate) const BLOCK_APPLICATION: u8 = 2;
pub(crate) const BLOCK_SEEKTABLE: u8 = 3;
pub(crate) const BLOCK_VORBIS_COMMENT: u8 = 4;
pub(crate) const BLOCK_CUESHEET: u8 = 5;
pub(crate) const BLOCK_PICTURE: u8 = 6;

/// A preserved FLAC metadata block: its type and its body (excluding the 4-byte header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataBlock {
    pub block_type: u8,
    pub body: Vec<u8>,
}

/// Result of scanning a FLAC file: where audio begins/ends and the structural blocks to preserve.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FlacScan {
    pub audio_offset: u64,
    pub audio_length: u64,
    pub preserved: Vec<MetadataBlock>,
}

/// The metadata region of a FLAC file: where audio begins and the structural
/// blocks to carry over. Unlike `FlacScan`, this does not include `audio_length`
/// (which requires the full file size), so it can be computed from the front alone.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FlacMeta {
    pub audio_offset: u64,
    pub preserved: Vec<MetadataBlock>,
}

/// Decoded header fields of one FLAC metadata block.
struct BlockHead {
    /// 0-based position of this block in the metadata sequence.
    index: usize,
    /// The 7-bit block type (`BLOCK_*`).
    block_type: u8,
    /// Declared body length in bytes.
    len: usize,
}

/// One step of a metadata-block walk produced by [`BlockWalker::next_block`].
enum BlockStep<'a> {
    /// A complete block: its decoded header plus an in-bounds view of its body.
    Ready(BlockHead, &'a [u8]),
    /// The header decoded but its declared body runs past the data. `up_to` is the
    /// byte index just past the body — what a bounded reader must widen the window
    /// to before retrying.
    Truncated(BlockHead, u64),
    /// Fewer than the 4 header bytes remain. `up_to` is `pos + 4`.
    NeedHeader(u64),
}

/// Walks the metadata blocks of a FLAC stream after the `fLaC` marker, decoding
/// one block header per [`BlockWalker::next_block`] call. This centralizes the
/// marker check, header decode, 24-bit length, and body-bounds arithmetic shared
/// by the four metadata readers; each caller supplies its own short-body policy
/// (`Malformed` vs `NeedMore`), STREAMINFO validation, and per-block action.
struct BlockWalker<'a> {
    data: &'a [u8],
    pos: usize,
    index: usize,
    done: bool,
}

impl<'a> BlockWalker<'a> {
    /// Validate the `fLaC` marker and position at the first metadata block.
    ///
    /// A prefix window too short to step over a leading ID3v2 tag is `NotFlac`
    /// here; [`BlockWalker::new_bounded`] is the twin that asks for more bytes
    /// instead.
    fn new(data: &'a [u8]) -> Result<Self> {
        match Self::new_bounded(data)? {
            Extent::Complete(walker) => Ok(walker),
            Extent::NeedMore { .. } => Err(FormatError::NotFlac),
        }
    }

    /// Bounded twin of [`BlockWalker::new`]: `NeedMore` when `data` stops inside
    /// a leading ID3v2 tag, so the marker cannot be reached yet.
    ///
    /// FLAC does not define a leading ID3v2 tag, but files carrying one (often a
    /// blank header left by a converter) exist in the wild (#602). Everything
    /// after the tag run is an ordinary FLAC stream, so the walk simply starts
    /// there — offsets stay absolute because `data` is still indexed from the
    /// front of the file, which keeps `audio_offset` correct for the caller.
    fn new_bounded(data: &'a [u8]) -> Result<Extent<Self>> {
        let base = match id3v2::leading_tags_len(data)? {
            Extent::Complete(base) => base,
            Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
        };
        if data.len() < base + 4 {
            // With a tag skipped, a short window is a window problem; with none,
            // the file is simply not FLAC (preserving the unbounded behavior).
            return if base == 0 {
                Err(FormatError::NotFlac)
            } else {
                Ok(Extent::NeedMore {
                    up_to: (base + 4) as u64,
                })
            };
        }
        if &data[base..base + 4] != FLAC_MARKER {
            return Err(FormatError::NotFlac);
        }
        Ok(Extent::Complete(Self {
            data,
            pos: base + 4,
            index: 0,
            done: false,
        }))
    }

    /// Byte offset just past the last fully-walked block. Once the walk has
    /// completed (the `is_last` block was returned as `Ready`), this is the
    /// audio offset.
    fn audio_offset(&self) -> u64 {
        self.pos as u64
    }

    /// Decode the next block header, or `None` once the last block has been
    /// returned or a short/truncated read has been reported.
    fn next_block(&mut self) -> Option<BlockStep<'a>> {
        if self.done {
            return None;
        }
        if self.pos + 4 > self.data.len() {
            // Need at least the 4-byte block header.
            self.done = true;
            return Some(BlockStep::NeedHeader((self.pos + 4) as u64));
        }
        let header = self.data[self.pos];
        let is_last = (header & 0x80) != 0;
        let block_type = header & 0x7F;
        let len = u24_be(
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        );
        let head = BlockHead {
            index: self.index,
            block_type,
            len,
        };
        let body_start = self.pos + 4;
        let body_end = body_start + len;
        if body_end > self.data.len() {
            self.done = true;
            return Some(BlockStep::Truncated(head, body_end as u64));
        }
        self.pos = body_end;
        self.index += 1;
        if is_last {
            self.done = true;
        }
        Some(BlockStep::Ready(head, &self.data[body_start..body_end]))
    }
}

fn parse_blocks(data: &[u8]) -> Result<FlacMeta> {
    let mut walker = BlockWalker::new(data)?;
    let mut preserved = Vec::new();
    while let Some(step) = walker.next_block() {
        match step {
            BlockStep::Ready(head, body) => {
                check_streaminfo_position(head.index, head.block_type, head.len)?;
                if matches!(
                    head.block_type,
                    BLOCK_STREAMINFO | BLOCK_APPLICATION | BLOCK_SEEKTABLE | BLOCK_CUESHEET
                ) {
                    preserved.push(MetadataBlock {
                        block_type: head.block_type,
                        body: body.to_vec(),
                    });
                }
            }
            BlockStep::Truncated(..) | BlockStep::NeedHeader(_) => {
                return Err(FormatError::Malformed);
            }
        }
    }
    Ok(FlacMeta {
        audio_offset: walker.audio_offset(),
        preserved,
    })
}

/// Parse just the FLAC metadata region (the front of the file), recovering the
/// audio boundary and structural blocks. Use when the audio length is already
/// known (e.g. stored in a database) and the full file should not be read.
pub fn read_metadata(data: &[u8]) -> Result<FlacMeta> {
    parse_blocks(data)
}

/// Bounded twin of [`read_metadata`]: walk the metadata blocks present in
/// `prefix` (which may be a front-only window of the file). If a block's declared
/// body runs past the prefix, return `NeedMore { up_to }` with the exact end of
/// that block — the caller widens the window and retries. Otherwise `Complete`.
pub fn read_metadata_bounded(prefix: &[u8]) -> Result<Extent<FlacMeta>> {
    let mut walker = match BlockWalker::new_bounded(prefix)? {
        Extent::Complete(walker) => walker,
        Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
    };
    let mut preserved = Vec::new();
    while let Some(step) = walker.next_block() {
        match step {
            BlockStep::Ready(head, body) => {
                check_streaminfo_position(head.index, head.block_type, head.len)?;
                if matches!(
                    head.block_type,
                    BLOCK_STREAMINFO | BLOCK_APPLICATION | BLOCK_SEEKTABLE | BLOCK_CUESHEET
                ) {
                    preserved.push(MetadataBlock {
                        block_type: head.block_type,
                        body: body.to_vec(),
                    });
                }
            }
            BlockStep::Truncated(head, up_to) => {
                // Header-only validation: fail closed on a bad STREAMINFO header
                // (wrong position/length, or a duplicate) before widening the probe
                // to read a body that can never make the file valid.
                check_streaminfo_position(head.index, head.block_type, head.len)?;
                return Ok(Extent::NeedMore { up_to });
            }
            BlockStep::NeedHeader(up_to) => {
                return Ok(Extent::NeedMore { up_to });
            }
        }
    }
    Ok(Extent::Complete(FlacMeta {
        audio_offset: walker.audio_offset(),
        preserved,
    }))
}

/// Does this file put an ID3v2 tag in front of the `fLaC` marker? Non-standard
/// but present in the wild (#602). Callers use it to decide whether the
/// ID3-specific extra work — a tail read, a fallback tag parse — is worth doing.
#[must_use]
pub fn has_leading_id3(data: &[u8]) -> bool {
    id3v2::starts_with_tag(data)
}

/// Where the audio ends: the file end, less a 128-byte ID3v1 trailer when one is
/// present.
///
/// Gated on a *leading* ID3v2 tag, which is what makes the trailer plausible in
/// the first place: a stock FLAC then pays no tail read at all. An audio frame has to
/// end where the trailer starts, or no audio be there: audio may happen to spell `TAG`
/// 128 bytes from the end, and no byte of it may be dropped. Nor may a frame end where
/// the file does (#857): the start of a frame can happen to pass for a whole one. A real
/// trailer can happen to end one too, once in 65,536 files, and is then served as the
/// audio's end, as it is in the original.
fn audio_end(file_len: u64, audio_offset: u64, has_id3: bool, tail: Option<&[u8]>) -> u64 {
    if has_id3
        && let Some(tail) = tail
        && let Some((before, trailer)) = tail.split_last_chunk::<128>()
        && trailer.starts_with(b"TAG")
        && let Some(audio_len) = file_len.checked_sub(audio_offset + 128)
    {
        let audio_len = usize::try_from(audio_len).unwrap_or(usize::MAX);
        let from = before.len().saturating_sub(audio_len);
        if audio_len == 0
            || frame::ends_in_a_frame(&before[from..]) && !frame::ends_in_a_frame(&tail[from..])
        {
            return file_len - 128;
        }
    }
    file_len
}

/// Parse the FLAC metadata section of a complete file, returning the audio
/// boundary, audio length, and the structural blocks to carry over.
pub fn locate_audio(data: &[u8]) -> Result<FlacScan> {
    let meta = parse_blocks(data)?;
    let end = audio_end(
        data.len() as u64,
        meta.audio_offset,
        has_leading_id3(data),
        Some(data),
    );
    Ok(FlacScan {
        audio_offset: meta.audio_offset,
        audio_length: end - meta.audio_offset,
        preserved: meta.preserved,
    })
}

/// Bounded twin of [`locate_audio`]. `prefix` is a front window, `file_len` the
/// true size, and `tail` the file's last bytes — needed only to spot an ID3v1
/// trailer, so callers may pass `None` when [`has_leading_id3`] is false, or when `TAG`
/// is not 128 bytes from the end. Otherwise it holds [`FRAME_SEARCH_LEN`] bytes in front of
/// that, or the whole file.
pub fn locate_audio_bounded(
    prefix: &[u8],
    file_len: u64,
    tail: Option<&[u8]>,
) -> Result<Extent<FlacScan>> {
    let meta = match read_metadata_bounded(prefix)? {
        Extent::Complete(meta) => meta,
        Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
    };
    // A window is a prefix of the file, so this only trips on a caller passing a
    // `file_len` that disagrees with `prefix`.
    if meta.audio_offset > file_len {
        return Err(FormatError::Malformed);
    }
    let end = audio_end(file_len, meta.audio_offset, has_leading_id3(prefix), tail);
    Ok(Extent::Complete(FlacScan {
        audio_offset: meta.audio_offset,
        audio_length: end - meta.audio_offset,
        preserved: meta.preserved,
    }))
}

use crate::input::{
    ArtInput, BinaryTagInput, EmbeddedBinaryTag, EmbeddedPicture, PictureType, TagInput,
};
use crate::layout::{RegionLayout, Segment};

/// Inclusive maximum body length of a FLAC metadata block (24-bit length field).
pub const MAX_BLOCK_BODY: u64 = 0x00FF_FFFF;

/// The body length of the comment block that synthesis makes of `tags`, given as key and
/// value. A key no FLAC can have is left out, there and here.
pub fn comment_block_len<'a>(tags: impl IntoIterator<Item = (&'a str, &'a str)>) -> u64 {
    let front = 4 + crate::vorbiscomment::VENDOR.len() + 4;
    (tags.into_iter())
        .filter(|(key, _)| crate::vorbiscomment::is_valid_flac_key(key))
        .map(|(key, value)| {
            let key = crate::tagmap::key_to_vorbis(key).unwrap_or(key);
            (4 + key.len() + 1 + value.len()) as u64
        })
        .fold(front as u64, u64::saturating_add)
}

/// FLAC mandates a single STREAMINFO metadata block, first in the sequence, with
/// a fixed 34-byte body.
const STREAMINFO_BODY_LEN: usize = 34;

/// Enforce FLAC's STREAMINFO rule for the metadata block at position `index`:
/// the first block must be STREAMINFO with a 34-byte body, and STREAMINFO must
/// not appear anywhere else (so it appears exactly once). Any violation is
/// `FormatError::Malformed`.
fn check_streaminfo_position(index: usize, block_type: u8, body_len: usize) -> Result<()> {
    let is_streaminfo = block_type == BLOCK_STREAMINFO;
    if index == 0 {
        if !is_streaminfo || body_len != STREAMINFO_BODY_LEN {
            return Err(FormatError::Malformed);
        }
    } else if is_streaminfo {
        return Err(FormatError::Malformed);
    }
    Ok(())
}

pub(crate) fn push_block_header(
    out: &mut Vec<u8>,
    block_type: u8,
    body_len: usize,
    is_last: bool,
) -> Result<()> {
    // A FLAC block length is a 24-bit field; refuse anything larger rather
    // than emit a truncated length.
    let len = u32::try_from(body_len)
        .ok()
        .filter(|&v| u64::from(v) <= MAX_BLOCK_BODY)
        .ok_or(FormatError::TooLarge)?;
    let first = (if is_last { 0x80 } else { 0 }) | (block_type & 0x7F);
    out.push(first);
    out.extend_from_slice(&len.to_be_bytes()[1..]);
    Ok(())
}

/// Map a stored structural-block `kind` string back to its FLAC block type.
/// Only STREAMINFO/SEEKTABLE live in the structural store; everything else
/// returns `None` (APPLICATION/CUESHEET are binary tags, not structural).
pub fn structural_block_type(kind: &str) -> Option<u8> {
    match kind {
        "STREAMINFO" => Some(BLOCK_STREAMINFO),
        "SEEKTABLE" => Some(BLOCK_SEEKTABLE),
        _ => None,
    }
}

/// Split a FLAC file's preserved metadata blocks into the read-only structural
/// store (STREAMINFO/SEEKTABLE, as `(kind, body)` pairs in file order) and the
/// editable binary tags (APPLICATION/CUESHEET, as `EmbeddedBinaryTag`s keyed by
/// block name; `payload` is the full block body, including APPLICATION's 4-byte
/// app id). Blocks of any other type are ignored (PICTURE/VORBIS_COMMENT are
/// handled by their own paths and are never in `preserved`).
pub fn split_preserved(
    blocks: &[MetadataBlock],
) -> (Vec<(String, Vec<u8>)>, Vec<EmbeddedBinaryTag>) {
    let mut structural = Vec::new();
    let mut binary = Vec::new();
    for blk in blocks {
        match blk.block_type {
            BLOCK_STREAMINFO => structural.push(("STREAMINFO".to_string(), blk.body.clone())),
            BLOCK_SEEKTABLE => structural.push(("SEEKTABLE".to_string(), blk.body.clone())),
            BLOCK_APPLICATION => binary.push(EmbeddedBinaryTag {
                key: "APPLICATION".to_string(),
                payload: blk.body.clone(),
            }),
            BLOCK_CUESHEET => binary.push(EmbeddedBinaryTag {
                key: "CUESHEET".to_string(),
                payload: blk.body.clone(),
            }),
            _ => {}
        }
    }
    (structural, binary)
}

/// Serialize a FLAC PICTURE block *body* for `art`: type, mime, description,
/// dimensions, depth, colours, and the declared image-data length.
/// The image bytes themselves are not appended. `description` is taken as a
/// parameter (rather than `art.description`) so the OGG path can pass a
/// space-padded variant for incremental base64 — see [`crate::ogg`].
pub(crate) fn picture_body_framing(art: &ArtInput, description: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(&art.picture_type.get().to_be_bytes());
    out.extend_from_slice(
        &u32::try_from(art.mime.len())
            .map_err(|_| FormatError::TooLarge)?
            .to_be_bytes(),
    );
    out.extend_from_slice(art.mime.as_bytes());
    out.extend_from_slice(
        &u32::try_from(description.len())
            .map_err(|_| FormatError::TooLarge)?
            .to_be_bytes(),
    );
    out.extend_from_slice(description.as_bytes());
    out.extend_from_slice(&art.width.to_be_bytes());
    out.extend_from_slice(&art.height.to_be_bytes());
    // Round-tripped rather than zeroed (#716): the parser reads both, the link
    // stores them, and 0 already means "not stated" to the format — so a file
    // that declared neither is unchanged, and one that declared them keeps them.
    out.extend_from_slice(&art.depth.to_be_bytes());
    out.extend_from_slice(&art.colors.to_be_bytes());
    out.extend_from_slice(
        &u32::try_from(art.data_len.get())
            .map_err(|_| FormatError::TooLarge)?
            .to_be_bytes(),
    ); // picture data length
    Ok(out)
}

/// Build the ordered segment layout for a synthesized FLAC file:
/// `fLaC` + structural blocks (sorted by type) + a regenerated VORBIS_COMMENT +
/// streamed APPLICATION/CUESHEET binary tags + PICTURE blocks (one `ArtImage`
/// segment each) + the backing audio.  Structural blocks must be only
/// STREAMINFO/SEEKTABLE; APPLICATION/CUESHEET ride through `binary_tags`.
pub fn synthesize_layout(
    structural: &[MetadataBlock],
    audio_offset: u64,
    audio_length: u64,
    tags: &[TagInput],
    binary_tags: &[BinaryTagInput],
    arts: &[ArtInput],
) -> Result<RegionLayout> {
    let streaminfo: Vec<&MetadataBlock> = structural
        .iter()
        .filter(|b| b.block_type == BLOCK_STREAMINFO)
        .collect();
    if streaminfo.len() != 1 || streaminfo[0].body.len() != STREAMINFO_BODY_LEN {
        return Err(FormatError::Malformed);
    }

    let mut ordered: Vec<&MetadataBlock> = structural.iter().collect();
    ordered.sort_by_key(|b| b.block_type);

    let valid_binary: Vec<&BinaryTagInput> = binary_tags
        .iter()
        .filter(|bt| matches!(bt.key.as_str(), "APPLICATION" | "CUESHEET"))
        .collect();

    let nonempty_art = arts.len();
    let num_blocks = ordered.len() + 1 + valid_binary.len() + nonempty_art;
    let last_index = num_blocks - 1;

    let mut segments: Vec<Segment> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    buf.extend_from_slice(FLAC_MARKER);
    let mut idx = 0usize;

    for blk in &ordered {
        push_block_header(&mut buf, blk.block_type, blk.body.len(), idx == last_index)?;
        buf.extend_from_slice(&blk.body);
        idx += 1;
    }

    let vc = crate::vorbiscomment::build(tags, crate::vorbiscomment::is_valid_flac_key)?;
    if vc.len() as u64 > MAX_BLOCK_BODY {
        return Err(FormatError::TooLarge);
    }
    push_block_header(&mut buf, BLOCK_VORBIS_COMMENT, vc.len(), idx == last_index)?;
    buf.extend_from_slice(&vc);
    idx += 1;

    for bt in valid_binary {
        let block_type = match bt.key.as_str() {
            "APPLICATION" => BLOCK_APPLICATION,
            "CUESHEET" => BLOCK_CUESHEET,
            _ => continue,
        };
        if bt.len.get() > MAX_BLOCK_BODY {
            return Err(FormatError::TooLarge);
        }
        push_block_header(
            &mut buf,
            block_type,
            crate::convert::usize_from(bt.len.get()),
            idx == last_index,
        )?;
        segments.push(Segment::Inline(std::mem::take(&mut buf)));
        segments.push(Segment::BinaryTag {
            payload_id: bt.payload_id,
            len: bt.len,
        });
        idx += 1;
    }

    for art in arts {
        let framing = picture_body_framing(art, &art.description)?;
        let body_len = size::checked_add(framing.len() as u64, art.data_len.get())?;
        if body_len > MAX_BLOCK_BODY {
            return Err(FormatError::TooLarge);
        }
        push_block_header(
            &mut buf,
            BLOCK_PICTURE,
            crate::convert::usize_from(body_len),
            idx == last_index,
        )?;
        buf.extend_from_slice(&framing);
        segments.push(Segment::Inline(std::mem::take(&mut buf)));
        segments.push(Segment::ArtImage {
            art_id: art.art_id,
            len: art.data_len,
        });
        idx += 1;
    }

    if !buf.is_empty() {
        segments.push(Segment::Inline(buf));
    }
    segments.push(Segment::BackingAudio {
        offset: audio_offset,
        len: audio_length,
    });

    Ok(RegionLayout::validated(segments)?)
}

/// Read the existing VORBIS_COMMENT block from a complete FLAC file, returning
/// `(FIELD, value)` pairs in order. Comments without a `=` are skipped. Returns
/// an empty vec if there is no comment block. Used by the scanner to seed tags.
pub fn read_vorbis_comments(data: &[u8]) -> Result<Vec<(String, String)>> {
    Ok(read_vorbis_comments_reporting(data)?.tags)
}

/// Like [`read_vorbis_comments`], but also reports the comments passed over.
pub fn read_vorbis_comments_reporting(data: &[u8]) -> Result<Comments> {
    let mut walker = BlockWalker::new(data)?;
    while let Some(step) = walker.next_block() {
        match step {
            BlockStep::Ready(head, body) => {
                if head.block_type == BLOCK_VORBIS_COMMENT {
                    return Ok(crate::vorbiscomment::parse(body));
                }
            }
            BlockStep::Truncated(..) | BlockStep::NeedHeader(_) => {
                return Err(FormatError::Malformed);
            }
        }
    }
    Ok(Comments::default())
}

/// Assemble a 24-bit big-endian block length from its three raw bytes.
fn u24_be(b0: u8, b1: u8, b2: u8) -> usize {
    u32::from_be_bytes([0, b0, b1, b2]) as usize
}

pub(crate) fn parse_picture_block(body: &[u8]) -> Result<EmbeddedPicture> {
    let mut pos = 0usize;
    let picture_type = read_u32_be(body, pos)?;
    pos += 4;
    let mime_len = read_u32_be(body, pos)? as usize;
    pos += 4;
    let mime_end = pos + mime_len;
    if mime_end > body.len() {
        return Err(FormatError::Malformed);
    }
    let mime = String::from_utf8_lossy(&body[pos..mime_end]).into_owned();
    pos = mime_end;
    let desc_len = read_u32_be(body, pos)? as usize;
    pos += 4;
    let desc_end = pos + desc_len;
    if desc_end > body.len() {
        return Err(FormatError::Malformed);
    }
    let description = String::from_utf8_lossy(&body[pos..desc_end]).into_owned();
    pos = desc_end;
    let width = read_u32_be(body, pos)?;
    pos += 4;
    let height = read_u32_be(body, pos)?;
    pos += 4;
    let depth = read_u32_be(body, pos)?;
    pos += 4;
    let colors = read_u32_be(body, pos)?;
    pos += 4;
    let data_len = read_u32_be(body, pos)? as usize;
    pos += 4;
    let data_end = pos + data_len;
    if data_end > body.len() {
        return Err(FormatError::Malformed);
    }
    Ok(EmbeddedPicture {
        mime,
        picture_type: PictureType::new(picture_type).unwrap_or(PictureType::ZERO),
        description,
        width,
        height,
        depth,
        colors,
        data: body[pos..data_end].to_vec(),
    })
}

/// Extract all PICTURE blocks from a complete FLAC file as embedded pictures, for
/// scan-time art ingestion. Returns an empty vec if there are none.
pub fn read_pictures(data: &[u8]) -> Result<Vec<EmbeddedPicture>> {
    Ok(read_pictures_reporting(data)?.0)
}

/// Like [`read_pictures`], but also says why each picture that could not be read was
/// passed over: a bad one costs no other (#816).
pub fn read_pictures_reporting(data: &[u8]) -> Result<(Vec<EmbeddedPicture>, Skipped)> {
    let mut skipped = Skipped::default();
    let mut walker = BlockWalker::new(data)?;
    let mut out = Vec::new();
    while let Some(step) = walker.next_block() {
        match step {
            BlockStep::Ready(head, body) => {
                if head.block_type == BLOCK_PICTURE {
                    match parse_picture_block(body) {
                        Ok(picture) => out.push(picture),
                        Err(_) => skipped.add(|| {
                            format!("a picture ({} bytes): its block is malformed", body.len())
                        }),
                    }
                }
            }
            BlockStep::Truncated(..) | BlockStep::NeedHeader(_) => {
                return Err(FormatError::Malformed);
            }
        }
    }
    Ok((out, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{BlobLen, PictureType};
    use crate::probe::Extent;

    /// Build a minimal FLAC: marker + a single last STREAMINFO (type 0, 34-byte
    /// body) + `audio` bytes. Returns (full_bytes, audio_offset).
    fn flac_with_streaminfo(audio: &[u8]) -> (Vec<u8>, u64) {
        let mut v = b"fLaC".to_vec();
        push_block_header(&mut v, BLOCK_STREAMINFO, 34, true).unwrap();
        v.extend(std::iter::repeat_n(0u8, 34));
        let audio_offset = v.len() as u64;
        v.extend_from_slice(audio);
        (v, audio_offset)
    }

    #[test]
    fn read_metadata_bounded_complete_when_prefix_covers_blocks() {
        let (full, audio_offset) = flac_with_streaminfo(b"AUDIOAUDIO");
        // Prefix that includes all metadata but not all audio.
        let prefix = &full[..crate::convert::usize_from(audio_offset) + 2];
        match read_metadata_bounded(prefix).unwrap() {
            Extent::Complete(meta) => assert_eq!(meta.audio_offset, audio_offset),
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn read_metadata_bounded_needmore_when_block_body_truncated() {
        let (full, audio_offset) = flac_with_streaminfo(b"AUDIO");
        // Cut inside the STREAMINFO body (header is 4 bytes after the marker).
        let prefix = &full[..8];
        match read_metadata_bounded(prefix).unwrap() {
            Extent::NeedMore { up_to } => assert_eq!(up_to, audio_offset),
            other @ Extent::Complete(_) => panic!("expected NeedMore, got {other:?}"),
        }
    }

    #[test]
    fn read_u32_be_assembles_big_endian_and_guards_length() {
        let data = [0x11u8, 0x22, 0x33, 0x44, 0x55];
        assert_eq!(read_u32_be(&data, 0).unwrap(), 0x1122_3344);
        // pins :224 (`+` -> `*`): at pos=1 the second byte is data[2]=0x33, not data[1].
        // pins :219 (`>` -> `==`/`>=`): pos+4 == len (5) is valid, so this unwrap must
        // succeed — a mutated bound returns Err here and the unwrap panics.
        assert_eq!(read_u32_be(&data, 1).unwrap(), 0x2233_4455);
        assert_eq!(read_u32_be(&data, 2), Err(FormatError::Malformed));
    }

    #[test]
    fn push_block_header_emits_24bit_length_big_endian() {
        // pins :101 (`>>16` -> `<<16`): high byte 0x12 must land in out[1].
        let mut out = Vec::new();
        push_block_header(&mut out, BLOCK_PICTURE, 0x12_3456, false).unwrap();
        assert_eq!(out, vec![BLOCK_PICTURE, 0x12, 0x34, 0x56]);
        // :99 is equivalent, but exercise the is_last/0x80 path anyway.
        let mut last = Vec::new();
        push_block_header(&mut last, BLOCK_VORBIS_COMMENT, 0, true).unwrap();
        assert_eq!(last, vec![0x80 | BLOCK_VORBIS_COMMENT, 0x00, 0x00, 0x00]);
    }

    /// One FLAC metadata block: 4-byte header (last-flag, type, 24-bit BE length)
    /// + body, built independently of production framing so a mutation in
    ///   `push_block_header` cannot mask a fixture. `len_override` lets a test claim a
    ///   length different from `body.len()`.
    fn raw_block(block_type: u8, body: &[u8], last: bool, len_override: Option<usize>) -> Vec<u8> {
        let n = len_override.unwrap_or(body.len());
        let mut v = vec![(if last { 0x80 } else { 0 }) | (block_type & 0x7F)];
        v.extend_from_slice(&u32::try_from(n).unwrap().to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }

    /// `fLaC` + the given blocks (no audio).
    fn flac_with(blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut f = b"fLaC".to_vec();
        for b in blocks {
            f.extend_from_slice(b);
        }
        f
    }

    /// A structural STREAMINFO block with a valid 34-byte body, for synthesis tests.
    fn valid_streaminfo() -> MetadataBlock {
        MetadataBlock {
            block_type: BLOCK_STREAMINFO,
            body: vec![0u8; 34],
        }
    }

    #[test]
    fn locate_audio_rejects_missing_streaminfo() {
        // First (and only) block is VORBIS_COMMENT, no STREAMINFO at all.
        let file = flac_with(&[raw_block(BLOCK_VORBIS_COMMENT, &[], true, None)]);
        assert_eq!(locate_audio(&file), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_rejects_streaminfo_wrong_body_len() {
        // STREAMINFO present and first, but body is 10 bytes, not 34.
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &[0u8; 10], true, None)]);
        assert_eq!(locate_audio(&file), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_rejects_duplicate_streaminfo() {
        let file = flac_with(&[
            raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None),
            raw_block(BLOCK_STREAMINFO, &[0u8; 34], true, None),
        ]);
        assert_eq!(locate_audio(&file), Err(FormatError::Malformed));
    }

    #[test]
    fn read_metadata_bounded_rejects_duplicate_streaminfo() {
        let file = flac_with(&[
            raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None),
            raw_block(BLOCK_STREAMINFO, &[0u8; 34], true, None),
        ]);
        assert_eq!(read_metadata_bounded(&file), Err(FormatError::Malformed));
    }

    #[test]
    fn bounded_fails_closed_on_bad_first_header_before_widening() {
        // First block header declares STREAMINFO with a non-34 body length, and
        // the body is absent from the prefix. The header alone is invalid, so we
        // must reject with Malformed immediately rather than return NeedMore and
        // drive the prober to widen toward a body that can't make the file valid.
        let mut prefix = b"fLaC".to_vec();
        prefix.push(BLOCK_STREAMINFO | 0x80); // last STREAMINFO
        prefix.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // len = 0xFFFFFF, body absent
        assert_eq!(read_metadata_bounded(&prefix), Err(FormatError::Malformed));
    }

    #[test]
    fn synthesize_layout_rejects_structural_without_streaminfo() {
        // Hostile DB rows: a SEEKTABLE but no STREAMINFO.
        let structural = [MetadataBlock {
            block_type: BLOCK_SEEKTABLE,
            body: vec![0u8; 4],
        }];
        assert_eq!(
            synthesize_layout(&structural, 0, 0, &[], &[], &[]),
            Err(FormatError::Malformed)
        );
    }

    #[test]
    fn parse_blocks_rejects_short_and_wrong_marker() {
        // :37 `< -> ==`: 3-byte input -> original short-circuits NotFlac; the mutant
        // evaluates &data[0..4] on 3 bytes -> panic. Asserting Err(NotFlac) kills it.
        assert_eq!(parse_blocks(b"fLa"), Err(FormatError::NotFlac));
        // :37 `< -> <=`: a 4-byte fLaC-only file. Original proceeds then hits the
        // loop guard -> Malformed; the `<=` mutant short-circuits to NotFlac.
        assert_eq!(parse_blocks(b"fLaC"), Err(FormatError::Malformed));
        assert_eq!(parse_blocks(b"XXXX____"), Err(FormatError::NotFlac));
    }

    #[test]
    fn parse_blocks_guards_truncated_block_header() {
        // 5 bytes: marker + 1 header byte. Original: pos+4=8 > 5 -> Malformed.
        // :43 `+ -> -` (0 > 5 false) and `> -> ==` (8 == 5 false) both fall through
        // and panic reading data[5..8].
        assert_eq!(parse_blocks(b"fLaC\x80"), Err(FormatError::Malformed));
    }

    #[test]
    fn parse_blocks_accepts_header_flush_with_end() {
        // Single last STREAMINFO with a valid 34-byte body, no audio: the final header
        // still flushes at the buffer end (pos+4 == data.len() at the loop guard), so
        // this keeps the :43 `> -> >=` mutant coverage while obeying STREAMINFO rules.
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &[0u8; 34], true, None)]);
        let meta = parse_blocks(&file).unwrap();
        assert_eq!(meta.audio_offset, 42); // 4 marker + 4 header + 34 body
    }

    #[test]
    fn parse_blocks_decodes_24bit_length_high_byte() {
        // STREAMINFO header claims length 0x010000 (high byte set) over an empty body.
        // Pins the high byte of the 24-bit length decode: len = 65536 -> body_end >
        // data.len() -> Malformed; a decode that drops the high byte gets len 0 -> Ok.
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, Some(0x01_0000))]);
        assert_eq!(parse_blocks(&file), Err(FormatError::Malformed));
    }

    #[test]
    fn parse_blocks_preserves_structural_blocks() {
        // Positive decode: a normal STREAMINFO (34-byte body) + audio boundary.
        let si = vec![0xAA; 34];
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &si, true, None)]);
        let meta = parse_blocks(&file).unwrap();
        assert_eq!(meta.audio_offset, 4 + 4 + 34);
        assert_eq!(meta.preserved.len(), 1);
        assert_eq!(meta.preserved[0].block_type, BLOCK_STREAMINFO);
        assert_eq!(meta.preserved[0].body, si);
    }

    /// A VORBIS_COMMENT body: u32-LE vendor length, vendor, u32-LE count, then each
    /// comment as u32-LE length + bytes.
    fn vc_body(vendor: &str, comments: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&u32::try_from(vendor.len()).unwrap().to_le_bytes());
        v.extend_from_slice(vendor.as_bytes());
        v.extend_from_slice(&u32::try_from(comments.len()).unwrap().to_le_bytes());
        for c in comments {
            v.extend_from_slice(&u32::try_from(c.len()).unwrap().to_le_bytes());
            v.extend_from_slice(c.as_bytes());
        }
        v
    }

    #[test]
    fn read_vorbis_comments_returns_pairs_and_guards_marker() {
        // Happy path: VC block is the last block with no audio, so body_end == len.
        // This also pins :204 (`>` -> `==`/`>=`): the mutant would reject (Malformed)
        // and the unwrap below would panic.
        let vc = vc_body("v", &["TITLE=Hi", "ARTIST=Me"]);
        let file = flac_with(&[raw_block(BLOCK_VORBIS_COMMENT, &vc, true, None)]);
        let got = read_vorbis_comments(&file).unwrap();
        assert_eq!(
            got,
            vec![
                ("title".to_string(), "Hi".to_string()),
                ("artist".to_string(), "Me".to_string()),
            ]
        );
        // :188 `< -> ==` and `|| -> &&`: 3-byte input -> original NotFlac via
        // short-circuit; both mutants force &data[0..4] -> panic.
        assert_eq!(read_vorbis_comments(b"fLa"), Err(FormatError::NotFlac));
        // :188 `< -> <=`: 4-byte fLaC -> original Malformed; mutant NotFlac.
        assert_eq!(read_vorbis_comments(b"fLaC"), Err(FormatError::Malformed));
    }

    #[test]
    fn read_vorbis_comments_guards_block_walk() {
        // :193 `+ -> -` and `> -> ==`: truncated header -> original Malformed,
        // mutants fall through and panic.
        assert_eq!(
            read_vorbis_comments(b"fLaC\x80"),
            Err(FormatError::Malformed)
        );
        // :193 `> -> >=`: a non-VC last block flush with end -> original returns the
        // empty vec; the `>=` mutant rejects at the loop guard.
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, None)]);
        assert_eq!(read_vorbis_comments(&file).unwrap(), Vec::new());
    }

    #[test]
    fn read_vorbis_comments_decodes_24bit_length() {
        // High length byte set over a short body: len = 0x10000 -> Malformed. Pins
        // the high byte of the 24-bit length decode (dropping it gets len 0 -> Ok).
        let hi = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, Some(0x01_0000))]);
        assert_eq!(read_vorbis_comments(&hi), Err(FormatError::Malformed));
        // Mid length byte set, high byte 0: len = 0x100 -> Malformed. Pins the mid
        // byte (dropping it gets len 0 -> Ok).
        let mid = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, Some(0x00_0100))]);
        assert_eq!(read_vorbis_comments(&mid), Err(FormatError::Malformed));
    }

    /// A FLAC PICTURE block body (big-endian fields), independent of production.
    fn picture_body(ptype: u32, mime: &str, desc: &str, w: u32, h: u32, data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&ptype.to_be_bytes());
        v.extend_from_slice(&u32::try_from(mime.len()).unwrap().to_be_bytes());
        v.extend_from_slice(mime.as_bytes());
        v.extend_from_slice(&u32::try_from(desc.len()).unwrap().to_be_bytes());
        v.extend_from_slice(desc.as_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes()); // depth
        v.extend_from_slice(&0u32.to_be_bytes()); // colors
        v.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn parse_picture_block_roundtrips_fields() {
        let body = picture_body(3, "image/png", "desc", 4, 5, b"PIXELS");
        let p = parse_picture_block(&body).unwrap();
        assert_eq!(p.picture_type.get(), 3);
        assert_eq!(p.mime, "image/png");
        assert_eq!(p.description, "desc");
        assert_eq!(p.width, 4);
        assert_eq!(p.height, 5);
        assert_eq!(p.data, b"PIXELS");
    }

    #[test]
    fn read_picture_clamps_out_of_range_type() {
        let body = picture_body(99, "png", "", 0, 0, &[0xAB]);
        let pic = parse_picture_block(&body).unwrap();
        assert_eq!(pic.picture_type.get(), 0, "out-of-range type clamps to 0");
    }

    #[test]
    fn parse_picture_block_guards_field_bounds() {
        // :237 `> -> ==` (mime bound): claim mime_len far past the end. Original
        // Malformed; the `==` mutant falls through to slice body[8..8+mime_len] -> panic.
        let mut bad_mime = 3u32.to_be_bytes().to_vec();
        bad_mime.extend_from_slice(&16u32.to_be_bytes()); // mime_len = 16
        bad_mime.extend_from_slice(b"ab"); // only 2 bytes present
        assert_eq!(parse_picture_block(&bad_mime), Err(FormatError::Malformed));

        // :245 `> -> ==` (desc bound): valid mime, then claim desc_len past the end.
        let mut bad_desc = 3u32.to_be_bytes().to_vec();
        bad_desc.extend_from_slice(&3u32.to_be_bytes()); // mime_len = 3
        bad_desc.extend_from_slice(b"png");
        bad_desc.extend_from_slice(&16u32.to_be_bytes()); // desc_len = 16
        bad_desc.extend_from_slice(b"x"); // only 1 byte present
        assert_eq!(parse_picture_block(&bad_desc), Err(FormatError::Malformed));

        // :261 `> -> <` (data bound): a fully valid picture body with TRAILING bytes.
        // Original ignores the trailing byte (data_end < len, not >) and returns Ok;
        // the `<` mutant rejects (data_end < len -> Malformed).
        let mut trailing = picture_body(3, "png", "", 1, 1, b"DA");
        trailing.push(0xFF); // one extra trailing byte
        assert!(parse_picture_block(&trailing).is_ok());
    }

    #[test]
    fn read_pictures_extracts_and_guards_marker() {
        // Happy path: one PICTURE block, last, no audio (body_end == len). Pins :294.
        let pic = picture_body(3, "image/jpeg", "front", 8, 8, b"IMG");
        let file = flac_with(&[raw_block(BLOCK_PICTURE, &pic, true, None)]);
        let pics = read_pictures(&file).unwrap();
        assert_eq!(pics.len(), 1);
        assert_eq!(pics[0].mime, "image/jpeg");
        assert_eq!(pics[0].data, b"IMG");
        // :277 `< -> ==` and `|| -> &&`: 3-byte input -> panic vs NotFlac.
        assert_eq!(read_pictures(b"fLa"), Err(FormatError::NotFlac));
        // :277 `< -> <=`: 4-byte fLaC -> Malformed vs NotFlac.
        assert_eq!(read_pictures(b"fLaC"), Err(FormatError::Malformed));
    }

    #[test]
    fn read_pictures_guards_block_walk_and_length() {
        // :283 `+ -> -`, `> -> ==`: truncated header.
        assert_eq!(read_pictures(b"fLaC\x80"), Err(FormatError::Malformed));
        // :283 `> -> >=`: non-PICTURE last block flush with end -> Ok(empty).
        let none = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, None)]);
        assert_eq!(read_pictures(&none).unwrap(), Vec::new());
        // High length byte over short body: pins the 24-bit decode's high byte.
        let hi = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, Some(0x01_0000))]);
        assert_eq!(read_pictures(&hi), Err(FormatError::Malformed));
        // Mid length byte (high byte 0): pins the 24-bit decode's mid byte.
        let mid = flac_with(&[raw_block(BLOCK_STREAMINFO, &[], true, Some(0x00_0100))]);
        assert_eq!(read_pictures(&mid), Err(FormatError::Malformed));
    }

    // ---- read_metadata_bounded mutant-kill tests (flac.rs:89-133) ----

    #[test]
    fn bounded_rejects_short_and_wrong_marker() {
        // kills flac L90 `<` -> `==`/`<=` and `||` -> `&&`:
        // a 3-byte prefix is too short. Original short-circuits NotFlac; the `==`
        // mutant (len==4 is false for len 3) and the `&&` mutant force evaluation
        // of &prefix[0..4] on 3 bytes -> panic. NotFlac kills both.
        assert_eq!(read_metadata_bounded(b"fLa"), Err(FormatError::NotFlac));
        // kills flac L90 `<` -> `<=`: a 4-byte "fLaC"-only prefix is exactly the
        // marker. Original (len 4 < 4 is false) proceeds; since pos+4=8 > 4 it
        // returns NeedMore{up_to:8}. The `<=` mutant (4 <= 4 true) wrongly returns
        // NotFlac. Asserting NOT NotFlac (and the exact NeedMore) kills it.
        match read_metadata_bounded(b"fLaC").unwrap() {
            Extent::NeedMore { up_to } => assert_eq!(up_to, 8),
            other @ Extent::Complete(_) => panic!("expected NeedMore{{up_to:8}}, got {other:?}"),
        }
        // kills flac L90 marker check: a non-FLAC 4-byte prefix -> NotFlac.
        assert_eq!(read_metadata_bounded(b"XXXX"), Err(FormatError::NotFlac));
    }

    #[test]
    fn bounded_needmore_up_to_is_pos_plus_4_for_truncated_header() {
        // Marker + a non-last STREAMINFO (valid 34-byte body) then truncated: after the
        // first block, pos = 4 + 4 + 34 = 42. The prefix ends exactly there, so the
        // loop guard `pos + 4 > prefix.len()` fires with pos == 42.
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None)]);
        // file is fLaC(4) + header(4) + body(34) = 42 bytes; pos lands at 42 == prefix.len().
        assert_eq!(file.len(), 42);
        match read_metadata_bounded(&file).unwrap() {
            // kills flac L96 `pos + 4 > prefix.len()` `+` -> `-`: with `pos - 4`
            // (42-4=38) the comparison 38 > 42 is false, so it would NOT return NeedMore
            // and instead panic reading prefix[42..]. NeedMore here kills it.
            // kills flac L99 up_to `(pos + 4)` `+` -> `-`/`*`: pos==42 -> correct
            // up_to == 46. `pos - 4` gives 38; `pos * 4` gives 168. Exact 46 kills both.
            Extent::NeedMore { up_to } => assert_eq!(up_to, 46),
            other @ Extent::Complete(_) => panic!("expected NeedMore{{up_to:46}}, got {other:?}"),
        }
    }

    #[test]
    fn bounded_is_last_flag_continues_past_nonlast_block() {
        // First NON-last STREAMINFO (valid 34-byte body), then a LAST SEEKTABLE.
        // audio_offset must span BOTH, proving we walked past the non-last block.
        let b1 = raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None); // 4+34 = 38
        let b2 = raw_block(BLOCK_SEEKTABLE, &[0xBB, 0xBB, 0xBB], true, None); // 4+3 = 7
        let file = flac_with(&[b1, b2]);
        let expected_offset = (4 + 38 + 7) as u64; // marker + block1 + block2
        match read_metadata_bounded(&file).unwrap() {
            Extent::Complete(meta) => {
                // kills flac `header & 0x80` `&` -> `|`: that mutant stops after block 1
                // (audio_offset == 4+38 == 42). Spanning both blocks (49) kills it.
                assert_eq!(meta.audio_offset, expected_offset);
                assert_eq!(meta.preserved.len(), 2);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn bounded_block_type_mask_preserves_streaminfo() {
        // A single last STREAMINFO (type 0) with a known 34-byte body.
        let body = vec![0x5A; 34];
        let file = flac_with(&[raw_block(BLOCK_STREAMINFO, &body, true, None)]);
        match read_metadata_bounded(&file).unwrap() {
            Extent::Complete(meta) => {
                // kills flac L104 `header & 0x7F` `&` -> `|`/`^`: for a last STREAMINFO
                // the header byte is 0x80 (is_last set, type 0). Correct block_type =
                // 0x80 & 0x7F = 0. `0x80 | 0x7F` = 0xFF, `0x80 ^ 0x7F` = 0xFF -> neither
                // matches the STREAMINFO arm -> preserved stays empty. Asserting the
                // block IS preserved with block_type 0 kills both.
                assert_eq!(meta.preserved.len(), 1);
                assert_eq!(meta.preserved[0].block_type, BLOCK_STREAMINFO);
                assert_eq!(meta.preserved[0].body, body);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn bounded_decodes_24bit_length_exactly() {
        // STREAMINFO (valid, non-last) then a LAST SEEKTABLE whose declared length =
        // 0x010203 (bytes 0x01,0x02,0x03), exercising all three length positions.
        // Body is that many bytes so the block fits and we get a Complete with an
        // exact audio_offset.
        let b1 = raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None); // 4+34 = 38
        let len = 0x01_0203usize;
        let body = vec![0u8; len];
        let b2 = raw_block(BLOCK_SEEKTABLE, &body, true, None); // 4+len
        let file = flac_with(&[b1, b2]);
        let expected_offset = (4 + 38 + 4 + len) as u64;
        match read_metadata_bounded(&file).unwrap() {
            Extent::Complete(meta) => {
                // The exact audio_offset pins all three bytes of the 24-bit length
                // decode: losing the high, mid, or low byte shifts body_end and
                // yields a wrong audio_offset.
                assert_eq!(meta.audio_offset, expected_offset);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn bounded_length_decodes_high_and_mid_bytes() {
        // Declare length 0x010100 (high byte 0x01, mid byte 0x01, low 0x00); correct
        // len = 65792. A decode that collapses the high or mid byte asks for a very
        // different body. The length-bearing block must NOT be the first one (the
        // first must be a valid 34-byte STREAMINFO), so exercise it on a SEEKTABLE.
        // Use NeedMore: body is absent, so the correct parse asks for the full body.
        let b1 = raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None); // 4 + 34 = 38
        let b2 = raw_block(BLOCK_SEEKTABLE, &[], true, Some(0x01_0100)); // declares len, body absent
        let file = flac_with(&[b1, b2]);
        match read_metadata_bounded(&file).unwrap() {
            Extent::NeedMore { up_to } => {
                // body_start = 4 + 38 + 4 = 46; up_to = body_end = 46 + 0x010100.
                assert_eq!(up_to, 46 + 0x01_0100);
            }
            other @ Extent::Complete(_) => panic!("expected NeedMore, got {other:?}"),
        }
    }

    #[test]
    fn bounded_body_end_equal_to_prefix_is_complete() {
        // A STREAMINFO (valid 34-byte body, non-last) then a LAST SEEKTABLE whose
        // body ends EXACTLY at the prefix end (no audio). body_end == prefix.len().
        let b1 = raw_block(BLOCK_STREAMINFO, &[0u8; 34], false, None); // 4+34 = 38
        let b2 = raw_block(BLOCK_SEEKTABLE, &[0xCC; 6], true, None); // 4+6 = 10
        let file = flac_with(&[b1, b2]);
        let total = file.len() as u64; // 4 + 38 + 10 == 52
        match read_metadata_bounded(&file).unwrap() {
            // kills flac L110 `body_end > prefix.len()` `>` -> `>=`: with `>=`,
            // body_end == prefix.len() is true -> wrongly returns NeedMore. Original
            // (`>`) proceeds and, since is_last, returns Complete{audio_offset==len}.
            Extent::Complete(meta) => assert_eq!(meta.audio_offset, total),
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete (exact fit), got {other:?}")
            }
        }
    }

    #[test]
    fn bounded_preserves_all_structural_block_types() {
        // kills flac L116 (delete the STREAMINFO|APPLICATION|SEEKTABLE|CUESHEET arm):
        // a prefix containing each preserved type must yield all four in `preserved`.
        // Deleting the arm makes `preserved` empty -> these assertions fail.
        let b_si = raw_block(BLOCK_STREAMINFO, &[0x01; 34], false, None);
        let b_app = raw_block(BLOCK_APPLICATION, &[0x02, 0x02], false, None);
        let b_seek = raw_block(BLOCK_SEEKTABLE, &[0x03, 0x03, 0x03], false, None);
        let b_cue = raw_block(BLOCK_CUESHEET, &[0x04], true, None);
        let file = flac_with(&[b_si, b_app, b_seek, b_cue]);
        match read_metadata_bounded(&file).unwrap() {
            Extent::Complete(meta) => {
                let types: Vec<u8> = meta.preserved.iter().map(|b| b.block_type).collect();
                assert_eq!(
                    types,
                    vec![
                        BLOCK_STREAMINFO,
                        BLOCK_APPLICATION,
                        BLOCK_SEEKTABLE,
                        BLOCK_CUESHEET,
                    ]
                );
                assert_eq!(meta.preserved[0].body, vec![0x01; 34]);
                assert_eq!(meta.preserved[1].body, vec![0x02, 0x02]);
                assert_eq!(meta.preserved[2].body, vec![0x03, 0x03, 0x03]);
                assert_eq!(meta.preserved[3].body, vec![0x04]);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn split_preserved_classifies_structural_and_binary() {
        use super::{MetadataBlock, split_preserved, structural_block_type};
        // STREAMINFO(0), APPLICATION(2), SEEKTABLE(3), CUESHEET(5) in arbitrary order.
        let blocks = vec![
            MetadataBlock {
                block_type: 0,
                body: vec![0xAA],
            },
            MetadataBlock {
                block_type: 2,
                body: b"testDATA".to_vec(),
            },
            MetadataBlock {
                block_type: 3,
                body: vec![0xBB],
            },
            MetadataBlock {
                block_type: 5,
                body: vec![0xCC; 4],
            },
        ];
        let (structural, binary) = split_preserved(&blocks);

        assert_eq!(
            structural,
            vec![
                ("STREAMINFO".to_string(), vec![0xAA]),
                ("SEEKTABLE".to_string(), vec![0xBB]),
            ]
        );
        assert_eq!(binary.len(), 2);
        assert_eq!(binary[0].key, "APPLICATION");
        assert_eq!(binary[0].payload, b"testDATA");
        assert_eq!(binary[1].key, "CUESHEET");
        assert_eq!(binary[1].payload, vec![0xCC; 4]);

        assert_eq!(structural_block_type("STREAMINFO"), Some(0));
        assert_eq!(structural_block_type("SEEKTABLE"), Some(3));
        assert_eq!(structural_block_type("APPLICATION"), None);
        assert_eq!(structural_block_type("bogus"), None);
    }

    #[test]
    fn synthesize_layout_picture_block_size_boundary_is_inclusive() {
        // body_len = picture_body_framing(art).len() + art.data_len. The guard at
        // flac.rs rejects body_len > 0x00FF_FFFF (FLAC's 24-bit block length).
        let mk = |data_len: u64| ArtInput {
            art_id: 1,
            mime: "image/png".to_string(),
            description: String::new(),
            picture_type: PictureType::new(3).unwrap(),
            width: 0,
            height: 0,
            depth: 0,
            colors: 0,
            data_len: BlobLen::new(data_len).unwrap(),
        };
        // Derive the exact framing length from production rather than hardcoding it
        // (it is independent of the data_len *value* — that field is always 4 bytes).
        // This keeps the boundary correct regardless of the framing's field count.
        let art = mk(1);
        let framing_len = picture_body_framing(&art, &art.description).unwrap().len() as u64;
        let at_limit = 0x00FF_FFFF - framing_len; // body_len == 0x00FF_FFFF exactly
        // original `>` accepts the inclusive boundary; the `>=` mutant rejects it.
        // (data_len is only a count; no large allocation occurs.)
        assert!(synthesize_layout(&[valid_streaminfo()], 0, 0, &[], &[], &[mk(at_limit)]).is_ok());
        // one byte over must still error, pinning the high side of the boundary.
        assert_eq!(
            synthesize_layout(&[valid_streaminfo()], 0, 0, &[], &[], &[mk(at_limit + 1)]),
            Err(FormatError::TooLarge)
        );
    }

    #[test]
    fn synthesize_layout_vorbis_comment_block_size_boundary_is_inclusive() {
        // The regenerated VORBIS_COMMENT body must also fit FLAC's 24-bit block
        // length. Derive the non-value overhead from production, then size the
        // value so the body lands exactly on the limit; one more byte errors.
        // Mirrors the PICTURE/binary-tag boundary tests: the `>` accepts the
        // inclusive limit while the `>=` mutant rejects it.
        let overhead = crate::vorbiscomment::build(
            &[TagInput::new("title", "")],
            crate::vorbiscomment::is_valid_key,
        )
        .unwrap()
        .len() as u64;
        let at_limit = "x".repeat(crate::convert::usize_from(MAX_BLOCK_BODY - overhead));
        let tags = [TagInput::new("title", at_limit.as_str())];
        assert!(synthesize_layout(&[valid_streaminfo()], 0, 0, &tags, &[], &[]).is_ok());
        // one byte over must still error, pinning the high side of the boundary.
        let over = format!("{at_limit}x");
        let tags = [TagInput::new("title", over.as_str())];
        assert_eq!(
            synthesize_layout(&[valid_streaminfo()], 0, 0, &tags, &[], &[]),
            Err(FormatError::TooLarge)
        );
    }

    #[test]
    fn synthesize_layout_checked_picture_len_rejects_overflow() {
        // A hostile art data_len near u64::MAX must fail closed with TooLarge at
        // the checked add, not panic (debug) / wrap (release) past the
        // MAX_BLOCK_BODY guard.
        let mk = |data_len: u64| ArtInput {
            art_id: 1,
            mime: "image/png".to_string(),
            description: String::new(),
            picture_type: PictureType::new(3).unwrap(),
            width: 0,
            height: 0,
            depth: 0,
            colors: 0,
            data_len: BlobLen::new(data_len).unwrap(),
        };
        assert_eq!(
            synthesize_layout(&[valid_streaminfo()], 0, 0, &[], &[], &[mk(u64::MAX)]),
            Err(FormatError::TooLarge)
        );
    }

    #[test]
    fn synthesize_layout_binary_tag_block_size_boundary_is_inclusive() {
        // The binary-tag guard rejects bt.len > 0x00FF_FFFF (FLAC's 24-bit block
        // length). `len` is only a count — no payload is allocated — so the exact
        // boundary is cheap to pin. Mirrors the PICTURE boundary test; the `>`
        // accepts the inclusive limit while the `>=` mutant rejects it.
        let mk = |len: u64| BinaryTagInput {
            key: "APPLICATION".to_string(),
            payload_id: 1,
            len: BlobLen::new(len).unwrap(),
        };
        // len == 0x00FF_FFFF exactly must succeed.
        assert!(
            synthesize_layout(&[valid_streaminfo()], 0, 0, &[], &[mk(0x00FF_FFFF)], &[]).is_ok()
        );
        // one byte over must still error, pinning the high side of the boundary.
        assert_eq!(
            synthesize_layout(&[valid_streaminfo()], 0, 0, &[], &[mk(0x0100_0000)], &[]),
            Err(FormatError::TooLarge)
        );
    }

    /// #816.
    #[test]
    fn a_bad_picture_or_comment_does_not_cost_the_others() {
        let good = picture_body(3, "image/png", "front", 1, 1, b"PNG");
        let mut data = b"fLaC".to_vec();
        push_block_header(&mut data, 0, 34, false).unwrap();
        data.extend([0; 34]);
        for body in [&good[..10], &good] {
            push_block_header(&mut data, 6, body.len(), false).unwrap();
            data.extend_from_slice(body);
        }
        let mut comments = vec![0, 0, 0, 0, 2, 0, 0, 0];
        for comment in [&b"ARTIST=\xE9"[..], b"TITLE=x"] {
            comments.extend_from_slice(&u32::try_from(comment.len()).unwrap().to_le_bytes());
            comments.extend_from_slice(comment);
        }
        push_block_header(&mut data, 4, comments.len(), true).unwrap();
        data.extend_from_slice(&comments);

        let (pictures, skipped) = read_pictures_reporting(&data).unwrap();
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].data, b"PNG");
        assert_eq!(skipped, ["a picture (10 bytes): its block is malformed"]);
        assert_eq!(read_pictures(&data).unwrap(), pictures);
        let read = read_vorbis_comments_reporting(&data).unwrap();
        assert_eq!(read.tags, [("title".to_string(), "x".to_string())]);
        assert_eq!(read.skipped, ["ARTIST: it is not UTF-8"]);
    }
}
