use std::borrow::Cow;
use std::ops::Range;

use crate::convert::usize_from;
use crate::error::{FormatError, Result};
use crate::id3v2;
use crate::input::{
    ArtInput, BinaryTagInput, EmbeddedBinaryTag, EmbeddedPicture, PictureType, TagInput,
};
use crate::layout::{RegionLayout, Segment};
use crate::probe::Extent;
use crate::size;

mod frame;
mod front;
mod merge;
mod trailer;

pub use merge::{Mp3Metadata, read_leading, read_leading_text, read_metadata};
pub use trailer::{Mp3Trailer, locate_trailer};

/// Where an MP3's audio frames begin and end, and where its ID3v2 tags are.
/// Unlike FLAC there is no preserved structural metadata: every ID3v2 tag is
/// regenerated from the DB as one prepended tag, and the Xing/LAME info frame
/// lives inside the first audio frame, carried by the backing-audio segment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mp3Bounds {
    pub audio_offset: u64,
    pub audio_length: u64,
    /// The extent of every ID3v2 tag in the file, prepended and appended, in
    /// file order: what [`read_metadata`] merges.
    pub id3v2_tags: Vec<Range<u64>>,
}

/// Decode an ID3v2 frame's 4-byte size field. ID3v2.4 sizes are syncsafe (a 28-bit
/// value with the high bit of each byte cleared); v2.3 and earlier use a plain
/// big-endian `u32`. `major_version` is the tag header's version byte (ID3v2
/// offset 3). The write path emits v2.4 syncsafe sizes via [`syncsafe`]; keeping
/// the version-dependent rule named here keeps read decode and write encode from
/// silently drifting apart.
fn decode_frame_size(major_version: u8, raw: &[u8]) -> u32 {
    if major_version == 3 {
        u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]])
    } else {
        id3v2::synchsafe_decode(raw)
    }
}

/// Locate the audio region of a whole file in memory: [`locate_trailer`] and
/// [`locate_audio_bounded`] over the entire buffer, so the windowed probe and
/// this one cannot disagree about any file both can see.
pub fn locate_audio(data: &[u8]) -> Result<Mp3Bounds> {
    let len = data.len() as u64;
    // Over the whole file, neither step can run short of bytes.
    let Extent::Complete(trailer) = locate_trailer(data, len)? else {
        return Err(FormatError::Malformed);
    };
    match locate_audio_bounded(data, len, &trailer)? {
        Extent::Complete(bounds) => Ok(bounds),
        Extent::NeedMore { .. } => Err(FormatError::Malformed),
    }
}

/// Locate the audio region from `prefix`, a window on the front of a file
/// `file_len` long, and the tags [`locate_trailer`] found at its end.
///
/// The audio starts after the whole run of prepended ID3v2 tags (#767), and
/// must open with an MPEG frame sync; the synthesized file prepends one fresh
/// tag in their place. APE tags and NUL padding are stepped over too (#808), and
/// then a whole frame has to follow, with another of its kind or the end of the
/// audio after it, since two bytes prove little about where a search ended up.
///
/// The audio ends where the trailing tags begin (#768), counting only tags that
/// start after that frame sync: a footer whose tag would begin inside the prepended
/// run, or on the sync, is describing bytes that do not follow the audio.
///
/// `Malformed` when a prepended tag declares more than the file holds, `NotMp3`
/// when no frame sync follows the run, and `NeedMore` when the run, the three
/// bytes that show it has ended, or the frames that prove a search lie past
/// `prefix`.
pub fn locate_audio_bounded(
    prefix: &[u8],
    file_len: u64,
    trailer: &Mp3Trailer,
) -> Result<Extent<Mp3Bounds>> {
    let front = match front::locate(prefix, file_len)? {
        Extent::Complete(front) => front,
        Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
    };
    let audio_offset = front.audio_offset;
    // The frame sync, two bytes, must fit in the file. Without this a tag that
    // ends at EOF would ask for bytes past it on every retry, instead of failing.
    if audio_offset + 2 > file_len {
        return Err(FormatError::NotMp3);
    }
    let sync = usize_from(audio_offset);
    if prefix[sync] != 0xFF || (prefix[sync + 1] & 0xE0) != 0xE0 {
        return Err(FormatError::NotMp3);
    }

    let mut id3v2_tags = front.id3v2_tags;
    let prepended = id3v2_tags.len();
    let mut audio_end = file_len;
    for tag in trailer
        .tags
        .iter()
        .take_while(|t| t.start >= audio_offset + 2)
    {
        audio_end = tag.start;
        if tag.id3v2 {
            id3v2_tags.push(tag.start..tag.end);
        }
    }
    // The trailer lists its tags nearest the end first.
    id3v2_tags[prepended..].reverse();

    if front.searched {
        match front::opens_a_stream(prefix, audio_offset, audio_end) {
            Extent::Complete(true) => {}
            Extent::Complete(false) => return Err(FormatError::NotMp3),
            Extent::NeedMore { up_to } => return Ok(Extent::NeedMore { up_to }),
        }
    }

    Ok(Extent::Complete(Mp3Bounds {
        audio_offset,
        audio_length: audio_end - audio_offset,
        id3v2_tags,
    }))
}

/// The extent of each tag in `run`, a run of prepended tags that
/// [`id3v2::leading_tags_len`] has already walked end to end.
fn prepended_extents(run: &[u8]) -> Vec<Range<u64>> {
    let mut extents = Vec::new();
    let mut rest = run;
    let mut start = 0u64;
    // Bounded for its own sake, though the walk that found the run was too: a length
    // of zero here would add to the list for ever.
    for _ in 0..id3v2::MAX_LEADING_TAGS {
        let Ok(Some(len)) = id3v2::total_len(rest) else {
            break;
        };
        let Some(next) = rest.get(len..) else {
            break;
        };
        extents.push(start..start + len as u64);
        start += len as u64;
        rest = next;
    }
    extents
}

const ENC_UTF8: u8 = 0x03;

fn syncsafe(n: u32) -> [u8; 4] {
    [
        ((n >> 21) & 0x7F) as u8,
        ((n >> 14) & 0x7F) as u8,
        ((n >> 7) & 0x7F) as u8,
        (n & 0x7F) as u8,
    ]
}

/// Inclusive maximum of a 28-bit ID3v2.4 syncsafe size field.
const SYNCHSAFE_MAX: u32 = 0x0FFF_FFFF;

fn push_frame_header(out: &mut Vec<u8>, id: &[u8; 4], data_len: usize) -> Result<()> {
    // ID3v2.4 frame sizes are a 28-bit syncsafe field; guard so an oversized frame
    // is a hard error rather than a silently-truncated (corrupt) tag.
    let data_len_u32 = u32::try_from(data_len)
        .ok()
        .filter(|&v| v <= SYNCHSAFE_MAX)
        .ok_or(FormatError::TooLarge)?;
    out.extend_from_slice(id);
    out.extend_from_slice(&syncsafe(data_len_u32));
    out.extend_from_slice(&[0x00, 0x00]); // frame flags
    Ok(())
}

fn text_frame_data(value: &str) -> Vec<u8> {
    let mut d = vec![ENC_UTF8];
    d.extend_from_slice(value.as_bytes());
    d
}

fn txxx_frame_data(desc: &str, value: &str) -> Vec<u8> {
    let mut d = vec![ENC_UTF8];
    d.extend_from_slice(desc.as_bytes());
    d.push(0x00);
    d.extend_from_slice(value.as_bytes());
    d
}

/// COMM/USLT share a body layout: `[enc][lang(3)][descriptor NUL][text]`. The
/// language is written as exactly three bytes (padded with `X` when the supplied
/// value is shorter); `lang`/`description` come from the tag key (see
/// [`comm_like_key`]), defaulting to `XXX` / empty for the shared `comment` /
/// `lyrics` key.
fn comm_like_frame_data(lang: &str, description: &str, value: &str) -> Vec<u8> {
    let mut d = vec![ENC_UTF8];
    d.extend_from_slice(&lang_field(lang).unwrap_or(*b"XXX"));
    d.extend_from_slice(description.as_bytes());
    d.push(0x00); // content descriptor terminator
    d.extend_from_slice(value.as_bytes());
    d
}

/// ID3 languages treated as "no specific language": a COMM/USLT frame with one
/// of these and an empty descriptor folds to the shared `comment`/`lyrics` key.
fn is_placeholder_lang(lang: &str) -> bool {
    matches!(
        lang.trim().to_ascii_lowercase().as_str(),
        "" | "xxx" | "und"
    )
}

/// The three-byte field for `lang`, `XXX` when it is empty, or `None` when it does
/// not fit one. A shorter one is NUL-padded, as the taggers that write one do.
fn lang_field(lang: &str) -> Option<[u8; 3]> {
    if lang.is_empty() {
        return Some(*b"XXX");
    }
    let mut field = [0; 3];
    for (i, c) in lang.chars().enumerate() {
        *field.get_mut(i)? = u8::try_from(c).ok()?;
    }
    Some(field)
}

/// Canonical key for a COMM/USLT frame. The common case (placeholder language,
/// empty descriptor) folds to `default_key` (`comment`/`lyrics`), shared with
/// MP4/Vorbis. A frame carrying a real language or descriptor keeps both under
/// `id3:<FRAME>:<lang>:<descriptor>` so per-language / description-keyed frames
/// stay distinct across a round-trip; only MP3/WAV re-emit that key.
fn comm_like_key(frame: &str, lang: &str, description: &str, default_key: &str) -> String {
    // Some taggers leave the language NUL. The store takes no control character in
    // a key, so with one the frame would be lost.
    let lang = lang.replace(|c: char| c.is_ascii_control(), "");
    if description.is_empty() && is_placeholder_lang(&lang) {
        default_key.to_string()
    } else if lang.is_empty() {
        // As it is written, so that it is the key of a frame that says so.
        format!("id3:{frame}:XXX:{description}")
    } else {
        format!("id3:{frame}:{lang}:{description}")
    }
}

/// The key an ID3 tag's `key` takes in a container that is not ID3, which has one
/// comment and one lyrics field and nowhere to put a language: a `COMM`/`USLT`
/// with no descriptor is that field, whatever its language. One with a
/// descriptor is not the file's comment (`iTunNORM` is the usual case) and keeps
/// its qualified key, as does every other key.
#[must_use]
pub fn key_outside_id3(key: String) -> String {
    match parse_comm_like_key(&key) {
        Some((b"COMM", _, "")) => "comment".to_string(),
        Some((b"USLT", _, "")) => "lyrics".to_string(),
        _ => key,
    }
}

/// Key for a `TXXX` with an empty description, which the store cannot take as a
/// key. Spelled as the qualified `COMM`/`USLT` keys are.
const UNNAMED_TXXX: &str = "id3:TXXX:";

/// Inverse of [`comm_like_key`]: parse `id3:COMM:<lang>:<desc>` /
/// `id3:USLT:<lang>:<desc>` into `(frame_id, lang, descriptor)`; the descriptor
/// may itself contain `:`. None for any other key, and for a language that does
/// not fit the frame, whose key is then served as a `TXXX` like any custom one.
fn parse_comm_like_key(key: &str) -> Option<(&'static [u8; 4], &str, &str)> {
    let rest = key.strip_prefix("id3:")?;
    let (frame, langdesc) = rest.split_once(':')?;
    let frame_id: &'static [u8; 4] = match frame {
        "COMM" => b"COMM",
        "USLT" => b"USLT",
        _ => return None,
    };
    let (lang, desc) = langdesc.split_once(':')?;
    lang_field(lang)?;
    Some((frame_id, lang, desc))
}

/// The key a scan gives the frame that `key` is written to. Keys that share it
/// (`title` and `TIT2`, `comment` and `id3:COMM:XXX:`) share the frame.
pub(crate) fn frame_key(key: &str) -> Cow<'_, str> {
    if is_id3_text_frame_id(key) {
        return crate::tagmap::id3_text_to_key(key).unwrap_or(key).into();
    }
    match parse_comm_like_key(key) {
        Some((b"COMM", lang, "")) if is_placeholder_lang(lang) => "comment".into(),
        Some((b"USLT", lang, "")) if is_placeholder_lang(lang) => "lyrics".into(),
        // An empty language is written as `XXX`.
        Some((b"COMM", "", desc)) => format!("id3:COMM:XXX:{desc}").into(),
        Some((b"USLT", "", desc)) => format!("id3:USLT:XXX:{desc}").into(),
        _ => crate::tagmap::id3_txxx_to_key(key).unwrap_or(key).into(),
    }
}

/// True if `key` is shaped like an ID3v2 text frame id (`T` + 3 upper/digit),
/// excluding `TXXX` itself. Used to round-trip unmapped standard text frames.
fn is_id3_text_frame_id(key: &str) -> bool {
    key.len() == 4
        && key != "TXXX"
        && key.starts_with('T')
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Reject a DB-sourced string with an embedded NUL before it is spliced into an
/// ID3 frame. ID3 uses NUL as a field terminator/separator — the mime and
/// description terminators in APIC, the value separator between multi-value text
/// frames — so a NUL in the payload desyncs a downstream parser (#506).
/// Length-prefixed formats (FLAC/Vorbis/MP4) are unaffected, so this guard is
/// ID3-specific.
fn reject_embedded_nul(field: &'static str, s: &str) -> Result<()> {
    if s.as_bytes().contains(&0) {
        return Err(FormatError::EmbeddedNul { field });
    }
    Ok(())
}

/// APIC frame data up to (but excluding) the image bytes:
/// `[encoding][mime\0][picture type][description\0]`.
fn apic_framing(art: &ArtInput) -> Vec<u8> {
    let mut d = vec![ENC_UTF8];
    d.extend_from_slice(art.mime.as_bytes());
    d.push(0x00);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "ID3 APIC type is one byte; valid picture types are 0..=20"
    )]
    d.push(art.picture_type.get() as u8);
    d.extend_from_slice(art.description.as_bytes());
    d.push(0x00);
    d
}

/// POPM body: `<owner>\0<rating:u8>[<counter: 4-byte big-endian>]`. Owner is empty
/// by design (spec §5 — the original tagger identity is dropped).
fn popm_frame_data(rating: u8, playcount: Option<u32>) -> Vec<u8> {
    let mut d = Vec::new();
    d.push(0x00); // empty owner, NUL-terminated
    d.push(rating);
    if let Some(count) = playcount {
        d.extend_from_slice(&count.to_be_bytes());
    }
    d
}

/// UFID body: `<owner>\0<identifier bytes>`.
fn ufid_frame_data(owner: &str, identifier: &[u8]) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(owner.as_bytes());
    d.push(0x00);
    d.extend_from_slice(identifier);
    d
}

/// The values that go into the frames holding only one: a `POPM` with a one-byte
/// rating and a counter, and a MusicBrainz `UFID`.
#[derive(Default)]
struct Promoted<'a> {
    rating: Option<u8>,
    /// Counts that do not fit the four-byte counter, or are zero (which `POPM`
    /// spells by leaving the counter out), are not promoted.
    playcount: Option<u32>,
    track_id: Option<&'a str>,
}

/// Split `tags` into the values the promoted frames hold and the rest. Each frame
/// takes the first value that fits it. Every other value stays in the rest, which
/// serves it as a `TXXX` under its own key, so none is dropped (#774). A play
/// count has no frame to ride in without a rating.
fn split_promoted(tags: &[TagInput]) -> (Promoted<'_>, Vec<&TagInput>) {
    let mut promoted = Promoted::default();
    let rated = tags
        .iter()
        .any(|t| t.key == "rating" && t.value.parse::<u8>().is_ok());
    let rest = tags.iter().filter(|t| {
        let taken = match t.key.as_str() {
            "rating" if promoted.rating.is_none() => {
                promoted.rating = t.value.parse().ok();
                promoted.rating.is_some()
            }
            "playcount" if rated && promoted.playcount.is_none() => {
                promoted.playcount = t.value.parse().ok().filter(|&n| n > 0);
                promoted.playcount.is_some()
            }
            "musicbrainz_trackid" if promoted.track_id.is_none() => {
                promoted.track_id = Some(&t.value);
                true
            }
            _ => false,
        };
        !taken
    });
    let rest = rest.collect();
    (promoted, rest)
}

/// Build the ID3v2.4 tag region for `tags`/`arts`: an inline 10-byte header
/// followed by text/`TXXX` frames and `APIC` frames whose image bytes are
/// streamed as `ArtImage` segments. Returns the segments (no backing audio) and
/// the total tag length (`10 + frames_len`). Shared by MP3 synthesis and the WAV
/// `id3 ` chunk.
pub fn build_id3v2_segments(
    tags: &[TagInput],
    binary_tags: &[BinaryTagInput],
    arts: &[ArtInput],
) -> Result<(Vec<Segment>, u64)> {
    // ID3 splices these DB-sourced strings between NUL terminators/separators,
    // so a NUL in any of them would corrupt the frame; reject up front (#506).
    // The key is checked too: an unmapped key is serialized as a TXXX
    // description (`txxx_frame_data(key, value)`), and the `tags.key` CHECK
    // rejects control chars 1..=31 but not NUL.
    for t in tags {
        reject_embedded_nul("tag key", &t.key)?;
    }
    // A NUL inside a value separates values, as it does in the frames. Stores
    // scanned before the reader split `TXXX` and `COMM` text hold such rows.
    let split: Vec<TagInput>;
    let tags = if tags.iter().any(|t| t.value.contains('\0')) {
        split = tags
            .iter()
            .flat_map(|t| split_values(&t.value).map(|v| TagInput::new(&t.key, v)))
            .collect();
        &split[..]
    } else {
        tags
    };
    for art in arts {
        reject_embedded_nul("art mime", &art.mime)?;
        reject_embedded_nul("art description", &art.description)?;
    }

    let (promoted, rest) = split_promoted(tags);
    let groups = crate::tagmap::group_by_field(rest, frame_key);

    let mut segments: Vec<Segment> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut frames_len: u64 = 0;

    for (key, tags) in &groups {
        // One frame per key with its values NUL-separated. ID3 allows no second
        // `TXXX` of a description, nor a second `COMM`/`USLT` of a language and
        // descriptor, and readers keep one of them.
        let values: Vec<&str> = tags.iter().map(|t| t.value.as_str()).collect();
        let joined = values.join("\0");
        match crate::tagmap::key_to_id3(key) {
            Some(crate::tagmap::Id3Slot::Text(id)) => {
                let data = text_frame_data(&joined);
                push_frame_header(&mut buf, id, data.len())?;
                buf.extend_from_slice(&data);
                frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
            }
            Some(crate::tagmap::Id3Slot::Txxx(desc)) => {
                let data = txxx_frame_data(desc, &joined);
                push_frame_header(&mut buf, b"TXXX", data.len())?;
                buf.extend_from_slice(&data);
                frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
            }
            Some(crate::tagmap::Id3Slot::Comment) => {
                let data = comm_like_frame_data("XXX", "", &joined);
                push_frame_header(&mut buf, b"COMM", data.len())?;
                buf.extend_from_slice(&data);
                frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
            }
            Some(crate::tagmap::Id3Slot::Lyrics) => {
                let data = comm_like_frame_data("XXX", "", &joined);
                push_frame_header(&mut buf, b"USLT", data.len())?;
                buf.extend_from_slice(&data);
                frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
            }
            None if is_id3_text_frame_id(key) => {
                // safe: is_id3_text_frame_id guarantees key is exactly 4 bytes
                let id: [u8; 4] = key.as_bytes().try_into().unwrap();
                let data = text_frame_data(&joined);
                push_frame_header(&mut buf, &id, data.len())?;
                buf.extend_from_slice(&data);
                frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
            }
            None => {
                let (frame_id, data) = match parse_comm_like_key(key) {
                    Some((id, lang, desc)) => (id, comm_like_frame_data(lang, desc, &joined)),
                    None if *key == UNNAMED_TXXX => (b"TXXX", txxx_frame_data("", &joined)),
                    None => (b"TXXX", txxx_frame_data(key, &joined)),
                };
                push_frame_header(&mut buf, frame_id, data.len())?;
                buf.extend_from_slice(&data);
                frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
            }
        }
    }

    // Rebuilt promoted frames (POPM from rating/playcount, UFID from MBID).
    if let Some(rating) = promoted.rating {
        let data = popm_frame_data(rating, promoted.playcount);
        push_frame_header(&mut buf, b"POPM", data.len())?;
        buf.extend_from_slice(&data);
        frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
    }
    if let Some(id) = promoted.track_id {
        let data = ufid_frame_data(MUSICBRAINZ_UFID_OWNER, id.as_bytes());
        push_frame_header(&mut buf, b"UFID", data.len())?;
        buf.extend_from_slice(&data);
        frames_len = size::checked_add(frames_len, 10 + data.len() as u64)?;
    }

    // Opaque binary frames: header (inline) + streamed body (BinaryTag segment).
    for bt in binary_tags {
        // Defensive: ID3 opaque keys are 4-byte frame ids.
        let Ok(id): std::result::Result<[u8; 4], _> = bt.key.as_bytes().try_into() else {
            continue;
        };
        push_frame_header(&mut buf, &id, usize_from(bt.len.get()))?;
        segments.push(Segment::Inline(std::mem::take(&mut buf)));
        segments.push(Segment::BinaryTag {
            payload_id: bt.payload_id,
            len: bt.len,
        });
        frames_len = size::checked_add(frames_len, size::checked_add(10, bt.len.get())?)?;
    }

    for art in arts {
        let framing = apic_framing(art);
        let data_len = size::checked_add(framing.len() as u64, art.data_len.get())?;
        push_frame_header(&mut buf, b"APIC", usize_from(data_len))?;
        buf.extend_from_slice(&framing);
        segments.push(Segment::Inline(std::mem::take(&mut buf)));
        segments.push(Segment::ArtImage {
            art_id: art.art_id,
            len: art.data_len,
        });
        frames_len = size::checked_add(frames_len, size::checked_add(10, data_len)?)?;
    }

    if !buf.is_empty() {
        segments.push(Segment::Inline(std::mem::take(&mut buf)));
    }

    // Prepend the 10-byte ID3v2.4 header now that the total frame length is known.
    let mut header = Vec::with_capacity(10);
    header.extend_from_slice(b"ID3");
    header.extend_from_slice(&[0x04, 0x00]); // version 2.4.0
    header.push(0x00); // flags: no unsync / extended header / footer

    // The total tag size is a 28-bit syncsafe field. Ingestion caps each art well
    // under this, but guard at the format boundary so an oversized tag (e.g. many
    // large pictures summing past the limit) is a hard error, not a truncated file.
    let frames_len_ss = u32::try_from(frames_len)
        .ok()
        .filter(|&v| v <= SYNCHSAFE_MAX)
        .ok_or(FormatError::TooLarge)?;
    header.extend_from_slice(&syncsafe(frames_len_ss));
    segments.insert(0, Segment::Inline(header));

    Ok((segments, size::checked_add(10, frames_len)?))
}

/// Build the synthesized region for an MP3: a fresh ID3v2.4 tag (text frames +
/// APIC frames, with image bytes streamed as `ArtImage` segments) followed by the
/// backing audio.
pub fn synthesize_layout(
    audio_offset: u64,
    audio_length: u64,
    tags: &[TagInput],
    binary_tags: &[BinaryTagInput],
    arts: &[ArtInput],
) -> Result<RegionLayout> {
    let (mut segments, _tag_len) = build_id3v2_segments(tags, binary_tags, arts)?;
    segments.push(Segment::BackingAudio {
        offset: audio_offset,
        len: audio_length,
    });
    Ok(RegionLayout::validated(segments)?)
}

/// The most frames a tag may hold and still be parsed. The `id3` crate compares
/// each frame it reads with all those before it: 40,000 of them, under 1 MiB, take
/// it 17 seconds. Real tags hold tens.
const MAX_FRAMES: usize = 4096;

/// Returns false when `data` begins with an ID3v2 tag whose declared frame sizes
/// could drive an unbounded allocation in the `id3` crate (which eagerly
/// `with_capacity`s a frame's declared size — and ID3v2.3 frame sizes are plain
/// 32-bit, up to 4 GiB). When false, callers skip ID3 parsing (yielding no tags
/// for that file) rather than risk an OOM. Conservative: tags using
/// unsynchronisation, an extended header other than a well-formed ID3v2.4 one
/// (see [`frames_start`]), a malformed synchsafe body/frame-size field (any
/// byte with high bit set), or an unrecognised major version are skipped
/// (those files lose scan-time tag extraction, but cannot OOM the scanner).
/// So are tags of more than [`MAX_FRAMES`] frames, which would stall it.
fn id3v2_alloc_safe(data: &[u8]) -> bool {
    // id3::Tag::read_from2 scans forward to locate a tag, so handing it any
    // buffer that is not a validated ID3v2 tag at offset 0 risks the unbounded
    // allocation we are guarding against. Only parse when an ID3v2 header is at
    // offset 0 (and its frames validate, below). Trade-off: scan-time tag
    // extraction for ID3v1-only files (no leading ID3v2 header) is skipped;
    // ID3v1 is legacy/fixed-size and tags can be populated via the DB
    // (beets/picard) regardless.
    let Ok(Some(tag_end)) = id3v2::body_end(data) else {
        // Not an ID3v2 tag at offset 0, or a malformed header: skip parsing.
        return false;
    };
    // `body_end` admits any version the spec's detection pattern allows, since
    // stepping over a tag needs only its size. Walking its frames does not: an
    // unrecognised major version has no frame layout we can validate, so the
    // bounds below would be guesses and the allocation guard meaningless.
    if !id3v2::frames_are_parseable(data) {
        return false;
    }
    // Unsynchronisation (0x80) rewrites the bytes the frame bounds below are read
    // from; skip rather than risk mis-validating.
    if data[5] & 0x80 != 0 {
        return false;
    }
    if tag_end > data.len() {
        return false;
    }
    let Some(frames_start) = frames_start(data, tag_end) else {
        return false;
    };
    let major = data[3];
    let header_len = if major == 2 { 6 } else { 10 };
    // Walk frames over the entire remaining buffer (not just [10, tag_end)):
    // the id3 crate does not consistently stop at the declared tag body and
    // can walk and allocate from bytes beyond tag_end.  Any incomplete frame
    // header visible in data (i.e. pos + header_len <= data.len()) is also
    // validated.  We still reject if a frame's declared size exceeds tag_end.
    let scan_end = data.len();
    let mut pos = frames_start;
    let mut frames = 0;
    while pos + header_len <= scan_end {
        // A zero first id byte marks the start of the padding region.
        if data[pos] == 0 {
            break;
        }
        frames += 1;
        if frames > MAX_FRAMES {
            return false;
        }
        // CHAP and CTOC frames contain embedded sub-frames; the id3 crate
        // allocates based on those sub-frame sizes, creating a recursive OOM
        // vector.  Reject tags containing either frame type (v2.3/v2.4 only;
        // v2.2 uses 3-byte frame ids and never defines chapter frames).
        if major != 2 && (&data[pos..pos + 4] == b"CHAP" || &data[pos..pos + 4] == b"CTOC") {
            return false;
        }
        let size = if major == 2 {
            u32::from_be_bytes([0, data[pos + 3], data[pos + 4], data[pos + 5]]) as usize
        } else if major == 3 {
            // ID3v2.3: plain 32-bit big-endian frame size.
            // Frame flags at pos+8..pos+10: reject any non-zero flags.  The id3
            // crate handles COMPRESSION (0x0080) by subtracting 4 from the size
            // (panicking if size < 4), and ENCRYPTION/GROUPING_IDENTITY by
            // returning errors; rejecting all non-zero frame flags avoids those
            // paths entirely.
            if data[pos + 8] != 0 || data[pos + 9] != 0 {
                return false;
            }
            u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize
        } else {
            // ID3v2.4: synchsafe frame size.  Reject if any byte has its high
            // bit set (malformed synchsafe), for the same reason as the body.
            // Also reject non-zero frame flags for the same reasons as v2.3.
            if data[pos + 4] | data[pos + 5] | data[pos + 6] | data[pos + 7] >= 0x80 {
                return false;
            }
            if data[pos + 8] != 0 || data[pos + 9] != 0 {
                return false;
            }
            id3v2::synchsafe_decode(&data[pos + 4..pos + 8]) as usize
        };
        let data_start = pos + header_len;
        // Reject if the frame header itself extends past the declared tag body,
        // or if the frame payload claims more bytes than the remaining body.
        // The id3 crate would otherwise attempt to subtract or allocate with
        // an invalid size, causing a panic or OOM.
        if data_start > tag_end || size > tag_end - data_start {
            return false;
        }
        pos = data_start + size;
        // Stop once we have walked past the declared tag body: any subsequent
        // bytes are audio or trailing tags, not ID3v2 frames.
        if pos >= tag_end {
            break;
        }
    }
    true
}

/// Where a tag's frames begin: straight after its 10-byte header, or past the
/// extended header its flags declare (0x40). Only a well-formed ID3v2.4 extended
/// header is stepped over. v2.3 lays its own out differently, with a size that
/// leaves itself out, and the `id3` crate reads every version's as if it were
/// v2.4's, so any other is `None`.
fn frames_start(data: &[u8], tag_end: usize) -> Option<usize> {
    if data[5] & 0x40 == 0 {
        return Some(id3v2::HEADER_LEN);
    }
    id3v2::extended_header_len(data, tag_end).map(|len| id3v2::HEADER_LEN + len)
}

/// Parse the ID3v2 tag at the front of `data`. `None` when the allocation guard
/// refuses it or a frame will not decode.
fn parse_tag(data: &[u8]) -> Option<id3::Tag> {
    if !id3v2_alloc_safe(data) {
        return None;
    }
    id3::Tag::read_from2(std::io::Cursor::new(data)).ok()
}

/// Extract all APIC pictures from an MP3's ID3v2 tag as embedded pictures, for
/// scan-time art ingestion. Returns empty if there is no tag or no pictures.
pub fn read_pictures(data: &[u8]) -> Vec<EmbeddedPicture> {
    parse_tag(data).map_or_else(Vec::new, |tag| pictures_of(&tag))
}

fn pictures_of(tag: &id3::Tag) -> Vec<EmbeddedPicture> {
    tag.pictures()
        .map(|p| EmbeddedPicture {
            mime: p.mime_type.clone(),
            // The id3 crate's PictureType has an `Undefined(u8)` variant that can
            // exceed 20; clamp out-of-range to 0, matching the FLAC parser and
            // scan's prior policy.
            picture_type: PictureType::new(u8::from(p.picture_type).into())
                .unwrap_or(PictureType::ZERO),
            description: p.description.clone(),
            // `APIC` carries no geometry at all -- not the dimensions and not
            // the depth or colour count -- so every one of these is the
            // format's own "not stated".
            width: 0,
            height: 0,
            depth: 0,
            colors: 0,
            data: p.data.clone(),
        })
        .collect()
}

/// The values of a `TXXX`, `COMM`, `USLT` or MusicBrainz `UFID` frame. A NUL
/// separates values there as it does in a text frame: Picard writes a track's
/// several `MusicBrainz Artist Id`s so. Text with none is one value, empty or not.
fn frame_values(text: &str) -> impl Iterator<Item = &str> {
    text.split('\0')
        .filter(move |v| !v.is_empty() || text.is_empty())
}

/// The values of a NUL-separated list, without the empty ones a leading, doubled
/// or trailing NUL leaves.
fn split_values(text: &str) -> impl Iterator<Item = &str> {
    text.split('\0').filter(|v| !v.is_empty())
}

/// Read an existing ID3v2 tag and fold it into canonical `(key, value)` pairs.
/// Text frames map via the vocabulary (NUL-separated multi-value yields one pair
/// per value, in `TXXX`/`COMM`/`USLT` too); unmapped text frames pass through keyed
/// by their frame id; `TXXX` frames key on their description (folded to canonical
/// when known), and come after every built-in frame, so that the built-in field's
/// value is a shared key's first and synthesis returns it there; `COMM`/`USLT` yield
/// `comment`/`lyrics` (text only). Other/binary frames are skipped.
/// Multiple `COMM` or `USLT` frames (e.g. one per language) each emit a separate
/// pair; their language and description fields are not preserved.
pub fn read_tags(data: &[u8]) -> Vec<(String, String)> {
    parse_tag(data).map_or_else(Vec::new, |tag| rows_of(text_frames(&tag)))
}

/// A frame that the store keeps as text, with the rows it gives, if any.
struct TextFrame {
    /// The frame id, and what tells apart frames of one id that a tag may hold
    /// several of. A frame in an update tag replaces the frames of its identity,
    /// and a blank one does too (see `merge`), so this cannot be read off `rows`.
    identity: (String, String),
    rows: Vec<(String, String)>,
}

impl TextFrame {
    /// A frame a tag holds one of, giving a row of `key` for each of `values`.
    fn new<'a>(id: &str, key: &str, values: impl IntoIterator<Item = &'a str>) -> Self {
        let rows = values.into_iter().map(|v| (key.to_string(), v.to_string()));
        Self {
            identity: (id.to_string(), String::new()),
            rows: rows.collect(),
        }
    }

    /// A frame a tag holds one of per `descriptor`, compared case-insensitively.
    fn described(id: &str, descriptor: &str, key: &str, text: &str) -> Self {
        let mut frame = Self::new(id, key, frame_values(text));
        frame.identity.1 = descriptor.to_ascii_lowercase();
        frame
    }

    fn is_custom(&self) -> bool {
        self.identity.0 == "TXXX"
    }
}

/// The rows of `frames`, those of `TXXX` frames last: see [`read_tags`].
fn rows_of(mut frames: Vec<TextFrame>) -> Vec<(String, String)> {
    frames.sort_by_key(TextFrame::is_custom);
    frames.into_iter().flat_map(|frame| frame.rows).collect()
}

fn text_frames(tag: &id3::Tag) -> Vec<TextFrame> {
    let frame = |frame: &id3::Frame| {
        let content = frame.content();
        if let Some(et) = content.extended_text() {
            let description = et.description.as_str();
            let key = match description {
                "" => UNNAMED_TXXX,
                _ => crate::tagmap::id3_txxx_to_key(description).unwrap_or(description),
            };
            // By description: two may share a key, as `MusicBrainz Artist Id` and
            // `musicbrainz_artistid` do.
            Some(TextFrame::described("TXXX", description, key, &et.value))
        } else if let Some(c) = content.comment() {
            let key = comm_like_key("COMM", &c.lang, &c.description, "comment");
            // Not by key: `XXX` and `und` share one.
            let by = format!("{}:{}", c.lang, c.description);
            Some(TextFrame::described("COMM", &by, &key, &c.text))
        } else if let Some(l) = content.lyrics() {
            let key = comm_like_key("USLT", &l.lang, &l.description, "lyrics");
            let by = format!("{}:{}", l.lang, l.description);
            Some(TextFrame::described("USLT", &by, &key, &l.text))
        } else {
            let text = content.text()?;
            let id = frame.id();
            let key = crate::tagmap::id3_text_to_key(id).unwrap_or(id);
            Some(TextFrame::new(id, key, split_values(text)))
        }
    };
    tag.frames().filter_map(frame).collect()
}

pub(crate) const MUSICBRAINZ_UFID_OWNER: &str = "http://musicbrainz.org";

/// Extract an ID3v2.3/2.4 tag's binary frames. Returns `(opaque, promoted)`:
/// - `opaque`: frames preserved **byte-exact** — `(frame-id, raw post-header body)`.
///   `PRIV`/`GEOB`/`SYLT`/`MCDI`/unknown frames and any non-MusicBrainz `UFID`.
/// - `promoted`: `(key, value)` text pairs — `POPM` → `rating` (raw 0–255) + `playcount`
///   (counter, omitted when 0); MusicBrainz `UFID` → `musicbrainz_trackid`. Promoted
///   frames are NOT in `opaque`.
///
/// Text (`T***`), `COMM`, `USLT`, `APIC` are handled by `read_tags`/`read_pictures`
/// and skipped. Gated by `id3v2_alloc_safe`, so the tag is well-formed, has no
/// unsynchronisation or frame flags and at most a well-formed v2.4 extended
/// header, and bodies are sliced verbatim.
/// v2.2 (3-char ids) is not processed (rare; text/art still parse via the crate).
pub fn read_binary_tags(data: &[u8]) -> (Vec<EmbeddedBinaryTag>, Vec<(String, String)>) {
    let (opaque, promoted) = binary_frames(data);
    (opaque, rows_of(promoted))
}

fn binary_frames(data: &[u8]) -> (Vec<EmbeddedBinaryTag>, Vec<TextFrame>) {
    let mut opaque = Vec::new();
    let mut promoted = Vec::new();
    if !id3v2_alloc_safe(data) || data[3] < 3 {
        return (opaque, promoted);
    }
    let tag_end = 10 + id3v2::synchsafe_decode(&data[6..10]) as usize;
    let Some(mut pos) = frames_start(data, tag_end) else {
        return (opaque, promoted);
    };
    while pos + 10 <= tag_end {
        if data[pos] == 0 {
            break;
        }
        let id = &data[pos..pos + 4];
        let size = decode_frame_size(data[3], &data[pos + 4..pos + 8]) as usize;
        let body_start = pos + 10;
        if body_start + size > tag_end {
            break;
        }
        classify_binary_frame(
            id,
            &data[body_start..body_start + size],
            &mut opaque,
            &mut promoted,
        );
        pos = body_start + size;
    }
    (opaque, promoted)
}

/// Classify one ID3v2 frame body into opaque-passthrough or promoted-text.
fn classify_binary_frame(
    id: &[u8],
    body: &[u8],
    opaque: &mut Vec<EmbeddedBinaryTag>,
    promoted: &mut Vec<TextFrame>,
) {
    // Handled by read_tags/read_pictures: text frames (T***), COMM, USLT, APIC.
    if id[0] == b'T' || id == b"COMM" || id == b"USLT" || id == b"APIC" {
        return;
    }
    match id {
        b"POPM" => {
            // <owner>\0<rating:u8>[<counter: big-endian>]
            if let Some(nul) = body.iter().position(|&b| b == 0)
                && let Some((&rating, counter)) = body[nul + 1..].split_first()
            {
                let mut popm = TextFrame::new("POPM", "rating", [&*rating.to_string()]);
                let c = counter
                    .iter()
                    .take(8)
                    .fold(0u64, |a, &b| (a << 8) | u64::from(b));
                if c > 0 {
                    popm.rows.push(("playcount".to_string(), c.to_string()));
                }
                promoted.push(popm);
            }
        }
        b"UFID" => {
            // <owner>\0<identifier>. MusicBrainz owner promotes; others opaque.
            // Always promoted, so that one field never has two forms: a NUL
            // separates values here as in text, though ID3 gives it no meaning.
            let identifier = body
                .strip_prefix(MUSICBRAINZ_UFID_OWNER.as_bytes())
                .and_then(|rest| rest.strip_prefix(b"\0"));
            if let Some(identifier) = identifier {
                let identifier = String::from_utf8_lossy(identifier);
                promoted.push(TextFrame::new(
                    "UFID",
                    "musicbrainz_trackid",
                    frame_values(&identifier),
                ));
            } else {
                opaque.push(EmbeddedBinaryTag {
                    key: "UFID".to_string(),
                    payload: body.to_vec(),
                });
            }
        }
        _ => {
            // Opaque verbatim: PRIV, GEOB, SYLT, MCDI, W***, unknown, … (4-byte ids).
            if id.iter().all(u8::is_ascii_graphic) {
                opaque.push(EmbeddedBinaryTag {
                    key: String::from_utf8_lossy(id).into_owned(),
                    payload: body.to_vec(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{BlobLen, PictureType};

    /// Build a minimal ID3v2.3 tag with a single frame whose declared size
    /// overflows the tag bounds, and assert the guard rejects it.
    #[test]
    fn id3v2_guard_rejects_oversized_v23_frame() {
        // Tag header: b"ID3" major=3 rev=0 flags=0
        // Synchsafe body size encoding 10 (= one 10-byte frame header, no payload):
        //   syncsafe(10) = [0, 0, 0, 0x0A]
        // Frame: id=TIT2 (4 bytes), size=0xFFFF_FFFF (4 bytes, plain BE), flags=0x00 0x00
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(b"ID3");
        bytes.push(0x03); // major version 2.3
        bytes.push(0x00); // revision
        bytes.push(0x00); // flags: no extended header, no unsync
        // synchsafe body = 10 (covers exactly one 10-byte frame header)
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x0A]);
        // Frame header: id "TIT2", size 0xFFFF_FFFF (big-endian, plain 32-bit)
        bytes.extend_from_slice(b"TIT2");
        bytes.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        bytes.extend_from_slice(&[0x00, 0x00]); // frame flags

        assert!(
            !id3v2_alloc_safe(&bytes),
            "guard should reject frame claiming more bytes than the tag holds"
        );
        // Must return quickly without OOM and produce no tags.
        assert!(
            read_tags(&bytes).is_empty(),
            "read_tags must return empty for unsafe tag"
        );
    }

    /// Minimal ID3v2.4 tag: header + one frame header whose 4-byte synchsafe size
    /// is `frame_size`. The declared tag-body size is 10 (just the frame header),
    /// so the frame walk reaches the size validation with the buffer ending right
    /// after the 4 size bytes. All size bytes are 0x00/0x80, so the decoded size
    /// (low 7 bits) is 0 — only the high-bit guard at line 514 can reject.
    fn v24_tag_one_frame(frame_size: [u8; 4]) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(b"ID3");
        t.extend_from_slice(&[4, 0, 0]); // v2.4, no flags
        t.extend_from_slice(&[0, 0, 0, 10]); // synchsafe tag-body size = 10
        t.extend_from_slice(b"TIT2"); // frame id (non-zero, not CHAP/CTOC)
        t.extend_from_slice(&frame_size); // the guarded size bytes
        t.extend_from_slice(&[0, 0]); // frame flags = 0
        t
    }

    #[test]
    fn alloc_safe_rejects_v24_frame_with_nonsynchsafe_size() {
        // The v2.4 guard, `b4 | b5 | b6 | b7 >= 0x80`, must reject a frame whose
        // synchsafe size has the high bit set in ANY byte (a non-synchsafe size the
        // id3 crate could OOM on). Replacing a `|` with `&`/`^` reshapes the chain
        // (both bind tighter than `|`, so `b4 | b5 & b6 | b7` is `b4 | (b5 & b6) | b7`),
        // letting an even/dominated high-bit pattern slip through. Each input below
        // pins one such weakening at a distinct position.
        for size in [
            [0x80, 0x00, 0x00, 0x00], // b4 high
            [0x00, 0x80, 0x00, 0x00], // b5 high
            [0x00, 0x00, 0x80, 0x00], // b6 high
            [0x00, 0x80, 0x80, 0x00], // b5,b6 high
            [0x00, 0x00, 0x80, 0x80], // b6,b7 high
        ] {
            assert!(
                !id3v2_alloc_safe(&v24_tag_one_frame(size)),
                "v2.4 frame size {size:02x?} has a high bit set and must be rejected"
            );
        }
    }

    /// A buffer that does not start with "ID3" must be rejected by the guard.
    /// id3::Tag::read_from2 scans forward to locate a tag, so any non-ID3-prefixed
    /// buffer is unsafe regardless of what bytes appear later.
    #[test]
    fn id3v2_guard_rejects_non_id3_prefixed() {
        // Plain non-ID3 bytes.
        assert!(
            !id3v2_alloc_safe(b"RIFF....just not an id3 tag...."),
            "guard must reject buffer not starting with ID3"
        );
        assert!(
            read_tags(b"RIFF....just not an id3 tag....").is_empty(),
            "read_tags must return empty for non-ID3-prefixed buffer"
        );

        // The WAV crash vector: "RIFF..." body whose bytes do not start with "ID3"
        // but contain a nested ID3v2.3 tag with a TDA frame declaring ~4 GiB.
        // Extracted from fuzz/artifacts/wav/oom-4a21767820d5f05328f01d975fb6d3314f3fb902:
        // the ID3 chunk body starts at offset 0x18 and begins with "RIFF".
        const RIFF_BODY: &[u8] = &[
            0x52, 0x49, 0x46, 0x46, 0x32, 0x00, 0x00, 0x00, // "RIFF2..."
            0x57, 0x41, 0x56, 0x45, // "WAVE"
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4c, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x49, 0x44, 0x33, 0x20, // nested "ID3 " fourcc
            0x15, 0x00, 0x00, 0x00, // chunk size = 21
            0x49, 0x44, 0x33, // "ID3" — nested tag starts here
            0x03, 0x00, 0x00, 0x00, 0xf7, 0x00, 0x00, 0x54, 0x44, 0x41, 0x03, 0xf6, 0x00, 0x00,
            0x00, // TDA frame size = 0xF600_0000 (~4 GiB)
        ];
        assert!(
            !id3v2_alloc_safe(RIFF_BODY),
            "guard must reject RIFF-prefixed buffer (WAV crash vector)"
        );
        assert!(
            read_tags(RIFF_BODY).is_empty(),
            "read_tags must return empty for RIFF-prefixed buffer"
        );
    }

    /// Write a real ID3v2.4 tag via the id3 crate and confirm the guard allows it
    /// and that read_tags extracts the expected values.
    #[test]
    fn id3v2_guard_allows_valid_tag() {
        use id3::{Tag, TagLike, Version};

        let mut tag = Tag::new();
        tag.set_text("TIT2", "Hello");
        tag.set_text("TPE1", "Artist");
        let mut buf = Vec::new();
        tag.write_to(&mut buf, Version::Id3v24).unwrap();

        assert!(
            id3v2_alloc_safe(&buf),
            "guard should allow a well-formed tag written by the id3 crate"
        );
        let tags = read_tags(&buf);
        assert!(
            tags.contains(&("title".to_string(), "Hello".to_string())),
            "missing title in {tags:?}"
        );
        assert!(
            tags.contains(&("artist".to_string(), "Artist".to_string())),
            "missing artist in {tags:?}"
        );
    }

    /// Replay fuzz-discovered crash artifacts: tags that would OOM the id3 crate.
    /// The guard must reject all of them and return empty without allocating.
    #[test]
    fn read_tags_handles_oom_crash_input_safely() {
        // Artifact 1 (oom-a9b766b...): 30-byte ID3v2.3 tag with flags=0xf0
        // (extended header + unsync bits set).  Guard rejects via flags & 0xC0.
        // xxd fuzz/artifacts/mp3/oom-a9b766b841c2a964e72b01f31c174f25bf11b2d2
        const CRASH1: &[u8] = &[
            0x49, 0x44, 0x33, // "ID3"
            0x03, 0xf0, // major=3, flags=0xf0 (extended header + unsync)
            0x00, 0x00, 0xf9, 0x2d, // synchsafe body size
            0x49, 0x50, 0x4c, 0x53, // frame id "IPLS"
            0x00, 0xf9, 0x3d, 0x02, // frame size (big-endian)
            0x00, 0x2d, 0x01, 0x00, // frame flags + data
            0x00, 0x03, 0x00, 0x49, 0x07, 0x10, 0xff, 0x07, 0xfe,
        ];
        // Artifact 2 (oom-54f1f5e1...): 26-byte ID3v2.3 tag with a malformed
        // synchsafe body field (data[9]=0x80, high bit set).  The id3 crate
        // treated the raw value as 128, walked the oversized IPLS frame, and
        // OOMed.  Guard rejects via the high-bit check on body bytes.
        // xxd fuzz/artifacts/mp3/oom-54f1f5e197c4aa191f4aac77bc263939a4e4ee83
        const CRASH2: &[u8] = &[
            0x49, 0x44, 0x33, // "ID3"
            0x03, 0x00, // major=3, flags=0 (no extended header / unsync)
            0x00, 0x00, 0x00, 0x80, // body bytes: data[9]=0x80 — malformed synchsafe
            0x0a, 0x27, 0x2f, 0x00, // frame id (partial)
            0xff, 0xee, 0x01, 0x00, // frame size declares ~4 GB
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x2f,
        ];
        for (i, crash) in [CRASH1, CRASH2].iter().enumerate() {
            assert!(
                read_tags(crash).is_empty(),
                "read_tags must be safe on crash artifact {i}"
            );
        }
    }

    #[test]
    fn read_tags_captures_txxx_comm_uslt_and_unmapped_text() {
        use id3::frame::{Comment, ExtendedText, Lyrics};
        use id3::{Tag, TagLike, Version}; // TagLike brings set_text/add_frame into scope

        let mut tag = Tag::new();
        tag.set_text("TIT2", "Song");
        tag.set_text("TKEY", "120"); // standard frame, not in vocabulary
        tag.add_frame(ExtendedText {
            description: "MOOD".into(),
            value: "happy".into(),
        });
        tag.add_frame(ExtendedText {
            description: "REPLAYGAIN_TRACK_GAIN".into(),
            value: "-6.5 dB".into(),
        });
        tag.add_frame(Comment {
            lang: "XXX".into(),
            description: String::new(),
            text: "nice".into(),
        });
        tag.add_frame(Lyrics {
            lang: "XXX".into(),
            description: String::new(),
            text: "la la".into(),
        });

        let mut buf = Vec::new();
        tag.write_to(&mut buf, Version::Id3v24).unwrap();

        let tags = read_tags(&buf);
        assert!(tags.contains(&("title".to_string(), "Song".to_string())));
        assert!(tags.contains(&("TKEY".to_string(), "120".to_string())));
        assert!(tags.contains(&("MOOD".to_string(), "happy".to_string())));
        assert!(tags.contains(&("replaygain_track_gain".to_string(), "-6.5 dB".to_string())));
        assert!(tags.contains(&("comment".to_string(), "nice".to_string())));
        assert!(tags.contains(&("lyrics".to_string(), "la la".to_string())));
    }

    #[test]
    fn synthesize_round_trips_arbitrary_id3_tags() {
        let tags = vec![
            TagInput::new("title", "Song"),
            TagInput::new("TKEY", "120"),     // unmapped standard frame
            TagInput::new("MyRating", "5"),   // user-defined -> TXXX
            TagInput::new("comment", "nice"), // -> COMM
            TagInput::new("lyrics", "la la"), // -> USLT
            TagInput::new("replaygain_track_gain", "-3.21 dB"), // -> TXXX (fixed desc)
        ];
        let (segments, _len) = build_id3v2_segments(&tags, &[], &[]).unwrap();
        let mut buf = Vec::new();
        for seg in &segments {
            if let Segment::Inline(bytes) = seg {
                buf.extend_from_slice(bytes);
            }
        }
        let read = read_tags(&buf);
        for expected in [
            ("title", "Song"),
            ("TKEY", "120"),
            ("MyRating", "5"),
            ("comment", "nice"),
            ("lyrics", "la la"),
            ("replaygain_track_gain", "-3.21 dB"),
        ] {
            assert!(
                read.contains(&(expected.0.to_string(), expected.1.to_string())),
                "missing {expected:?} in {read:?}"
            );
        }
    }

    #[test]
    fn read_tags_preserves_comm_uslt_language_and_descriptor() {
        use id3::frame::{Comment, Lyrics};
        use id3::{Tag, TagLike, Version};

        let mut tag = Tag::new();
        // Placeholder language + empty descriptor folds to the shared key.
        tag.add_frame(Comment {
            lang: "XXX".into(),
            description: String::new(),
            text: "plain".into(),
        });
        // A real language is preserved under a format-specific key.
        tag.add_frame(Comment {
            lang: "deu".into(),
            description: String::new(),
            text: "hallo".into(),
        });
        // A descriptor is preserved too (e.g. an iTunes-keyed comment).
        tag.add_frame(Comment {
            lang: "eng".into(),
            description: "note".into(),
            text: "see liner".into(),
        });
        // Per-language lyrics stay distinct rather than colliding under `lyrics`.
        tag.add_frame(Lyrics {
            lang: "eng".into(),
            description: String::new(),
            text: "verse".into(),
        });
        tag.add_frame(Lyrics {
            lang: "deu".into(),
            description: String::new(),
            text: "strophe".into(),
        });

        let mut buf = Vec::new();
        tag.write_to(&mut buf, Version::Id3v24).unwrap();
        let tags = read_tags(&buf);

        assert!(
            tags.contains(&("comment".into(), "plain".into())),
            "got {tags:?}"
        );
        assert!(
            tags.contains(&("id3:COMM:deu:".into(), "hallo".into())),
            "got {tags:?}"
        );
        assert!(
            tags.contains(&("id3:COMM:eng:note".into(), "see liner".into())),
            "got {tags:?}"
        );
        assert!(
            tags.contains(&("id3:USLT:eng:".into(), "verse".into())),
            "got {tags:?}"
        );
        assert!(
            tags.contains(&("id3:USLT:deu:".into(), "strophe".into())),
            "got {tags:?}"
        );
    }

    #[test]
    fn synthesize_round_trips_comm_uslt_language_and_descriptor() {
        let tags = vec![
            TagInput::new("comment", "plain"),
            TagInput::new("id3:COMM:deu:", "hallo"),
            TagInput::new("id3:COMM:eng:note", "see liner"),
            TagInput::new("id3:USLT:eng:Chorus", "la la"),
        ];
        let (segments, len) = build_id3v2_segments(&tags, &[], &[]).unwrap();
        let mut buf = Vec::new();
        for seg in &segments {
            if let Segment::Inline(bytes) = seg {
                buf.extend_from_slice(bytes);
            }
        }
        // No streamed segments here, so the reported length is the whole tag:
        // pins each frame's `10 + data.len()` accounting (kills `+` -> `*`).
        assert_eq!(len, buf.len() as u64);
        // Assert real COMM/USLT frames (with the right lang/descriptor) are emitted,
        // not generic TXXX frames that would happen to round-trip the key/value.
        let tag = id3::Tag::read_from2(std::io::Cursor::new(&buf)).unwrap();
        assert!(
            tag.comments()
                .any(|c| c.text == "plain" && c.description.is_empty()),
            "plain COMM missing"
        );
        assert!(
            tag.comments()
                .any(|c| c.lang == "deu" && c.description.is_empty() && c.text == "hallo"),
            "deu COMM missing"
        );
        assert!(
            tag.comments()
                .any(|c| c.lang == "eng" && c.description == "note" && c.text == "see liner"),
            "descriptor-keyed COMM missing"
        );
        assert!(
            tag.lyrics()
                .any(|l| l.lang == "eng" && l.description == "Chorus" && l.text == "la la"),
            "USLT missing"
        );
    }

    #[test]
    fn synchsafe_decode_assembles_7bit_groups() {
        // (1<<21)|(2<<14)|(3<<7)|4
        assert_eq!(
            id3v2::synchsafe_decode(&[0x01, 0x02, 0x03, 0x04]),
            0x0020_8184
        );
        // high bit of each byte masked (& 0x7F): 0xFF -> 0x7F per group.
        assert_eq!(
            id3v2::synchsafe_decode(&[0xFF, 0xFF, 0xFF, 0xFF]),
            0x0FFF_FFFF
        );
        // only the top group set -> pins the `<<21` (kills `<<21 -> >>21`).
        assert_eq!(
            id3v2::synchsafe_decode(&[0x7F, 0x00, 0x00, 0x00]),
            0x0FE0_0000
        );
        // only the second group set -> pins the `<<14` (kills `<<14 -> >>14`).
        assert_eq!(
            id3v2::synchsafe_decode(&[0x00, 0x7F, 0x00, 0x00]),
            0x001F_C000
        );
    }

    #[test]
    fn syncsafe_encodes_and_round_trips() {
        // pins the `>>21` and `>>14` group extraction.
        assert_eq!(syncsafe(0x0FE0_0000), [0x7F, 0x00, 0x00, 0x00]);
        assert_eq!(syncsafe(0x001F_C000), [0x00, 0x7F, 0x00, 0x00]);
        // round-trip over the full 28-bit range pins every group boundary.
        for n in [0u32, 1, 127, 128, 0x0123_4567, 0x0FFF_FFFF] {
            assert_eq!(id3v2::synchsafe_decode(&syncsafe(n)), n);
        }
    }

    #[test]
    fn locate_audio_no_id3_starts_at_zero() {
        // >=10 bytes, not "ID3": original skips the ID3 block (audio at 0). The
        // `&& -> ||` mutant enters the block, decodes garbage, and returns Err — so
        // this unwrap kills it. Frame sync 0xFF 0xFB at offset 0.
        let data = [0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0, 0, 0];
        let b = locate_audio(&data).unwrap();
        assert_eq!(b.audio_offset, 0);
        assert_eq!(b.audio_length, 10);
    }

    #[test]
    fn locate_audio_skips_id3v2_then_finds_sync() {
        // "ID3" v2.4, flags=0, synchsafe body=4 -> tag_len=14. Sync at offset 14.
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3");
        data.extend_from_slice(&[0x04, 0x00, 0x00]); // major, rev, flags
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x04]); // synchsafe body=4
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // 4 body bytes
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]); // audio sync at 14
        let b = locate_audio(&data).unwrap();
        assert_eq!(b.audio_offset, 14);
        assert_eq!(b.audio_length, 4);
    }

    #[test]
    fn locate_audio_honors_footer_flag() {
        // footer flag (0x10) adds 10 to tag_len. body=0 -> tag_len = 10+0+10 = 20.
        // Sync at offset 20. The `+= -> -=`/`*=` mutant computes the wrong tag_len
        // and the sync check lands on the wrong byte -> Err (kills the `+=`).
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3");
        data.extend_from_slice(&[0x04, 0x00, 0x10]); // flags: footer present
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // synchsafe body=0
        data.extend_from_slice(&[0u8; 10]); // 10-byte footer region
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]); // sync at offset 20
        let b = locate_audio(&data).unwrap();
        assert_eq!(b.audio_offset, 20);
    }

    #[test]
    fn locate_audio_requires_frame_sync() {
        // data[0]=0xFF but data[1] lacks the 0xE0 sync bits: original rejects
        // (NotMp3). The `|| -> &&` mutant accepts (only rejects if ALL conditions
        // hold). The `+ -> *` on data[audio_offset+1] would read data[0] instead of
        // data[1]; with distinct bytes the sync decision flips.
        let data = [0xFF, 0x00, 0x00, 0x00, 0, 0, 0, 0, 0, 0];
        assert_eq!(locate_audio(&data), Err(FormatError::NotMp3));
        // 1-byte buffer: original NotMp3 (audio_offset+1 >= len). The `+ -> *`
        // mutant computes 0*1=0 >= 1 = false, falls through, and panics on data[1].
        assert_eq!(locate_audio(&[0xFF]), Err(FormatError::NotMp3));
    }

    #[test]
    fn push_frame_header_size_boundary_is_inclusive() {
        // ID3v2.4 frame size is a 28-bit syncsafe field; the guard rejects
        // data_len > 0x0FFF_FFFF. 0x0FFF_FFFF is the inclusive max (Ok); +1 errors.
        let mut out = Vec::new();
        assert!(push_frame_header(&mut out, b"TIT2", 0x0FFF_FFFF).is_ok());
        let mut over = Vec::new();
        assert_eq!(
            push_frame_header(&mut over, b"TIT2", 0x1000_0000),
            Err(FormatError::TooLarge)
        );
    }

    #[test]
    fn is_id3_text_frame_id_classifies_text_frames() {
        assert!(is_id3_text_frame_id("TPE1")); // T + 3 upper/digit, not TXXX
        assert!(is_id3_text_frame_id("TIT2"));
        assert!(!is_id3_text_frame_id("TXXX")); // excluded (kills `!= -> ==`)
        assert!(!is_id3_text_frame_id("COMM")); // not T-prefixed
        assert!(!is_id3_text_frame_id("TPE")); // wrong length
        assert!(!is_id3_text_frame_id("Txx1")); // lowercase -> false
    }

    #[test]
    fn build_id3v2_segments_emits_standard_text_frame_as_itself() {
        // A 4-char T-frame key (TPE1) must round-trip as a TPE1 frame, not TXXX.
        // The `is_id3_text_frame_id` match-guard `-> false` mutant would route it to
        // the TXXX branch, so read_tags would surface it under a different key.
        let tags = vec![TagInput::new("TPE1", "Band")];
        let (segments, _len) = build_id3v2_segments(&tags, &[], &[]).unwrap();
        let mut buf = Vec::new();
        for seg in &segments {
            if let Segment::Inline(b) = seg {
                buf.extend_from_slice(b);
            }
        }
        // The literal frame id "TPE1" must appear in the emitted tag bytes.
        assert!(
            buf.windows(4).any(|w| w == b"TPE1"),
            "TPE1 frame not emitted: routed elsewhere"
        );
        // And it round-trips to the mapped key (artist), not a TXXX user field.
        let read = read_tags(&buf);
        assert!(
            read.contains(&("artist".to_string(), "Band".to_string())),
            "got {read:?}"
        );
    }

    #[test]
    fn build_id3v2_segments_rejects_oversized_total_tag() {
        // The total-tag guard rejects frames_len > 0x0FFF_FFFF. An APIC art whose
        // data_len (a count, not allocated) pushes the total just over the limit
        // must error; one byte under must succeed.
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
            build_id3v2_segments(&[], &[], &[mk(0x1000_0000)]).err(),
            Some(FormatError::TooLarge)
        );
        assert!(build_id3v2_segments(&[], &[], &[mk(16)]).is_ok());
        // Exact boundary: compute the APIC framing overhead, then place
        // frames_len exactly on 0x0FFF_FFFF (one byte under must succeed) and
        // 0x1_0000_0000 (must error). This pins the `> -> >=` mutation. The
        // baseline art uses data_len=1 (not 0) because zero-byte art is skipped.
        let (_, total_at_one) = build_id3v2_segments(&[], &[], &[mk(1)]).unwrap();
        let overhead = total_at_one - 10 - 1; // frames_len = overhead + data_len
        let boundary_data_len = 0x0FFF_FFFF - overhead;
        assert!(
            build_id3v2_segments(&[], &[], &[mk(boundary_data_len)]).is_ok(),
            "exact boundary (frames_len == 0x0FFF_FFFF) should be accepted"
        );
        assert_eq!(
            build_id3v2_segments(&[], &[], &[mk(boundary_data_len + 1)]).err(),
            Some(FormatError::TooLarge),
            "one byte past boundary must be rejected"
        );
    }

    #[test]
    fn build_id3v2_segments_rejects_embedded_nul() {
        // Regression for #506: a NUL in any DB-sourced text field would desync an
        // ID3 frame's terminators/separators, so synthesis must reject it. In a
        // value it is a separator: see `a_nul_in_a_value_separates_values`.
        let nul_key = build_id3v2_segments(&[TagInput::new("bad\0key", "ok")], &[], &[]);
        assert_eq!(
            nul_key.err(),
            Some(FormatError::EmbeddedNul { field: "tag key" })
        );

        let art = |mime: &str, desc: &str| ArtInput {
            art_id: 1,
            mime: mime.to_string(),
            description: desc.to_string(),
            picture_type: PictureType::new(3).unwrap(),
            width: 0,
            height: 0,
            depth: 0,
            colors: 0,
            data_len: BlobLen::new(16).unwrap(),
        };
        assert_eq!(
            build_id3v2_segments(&[], &[], &[art("image/png\0junk", "")]).err(),
            Some(FormatError::EmbeddedNul { field: "art mime" })
        );
        assert_eq!(
            build_id3v2_segments(&[], &[], &[art("image/png", "front\0cover")]).err(),
            Some(FormatError::EmbeddedNul {
                field: "art description"
            })
        );

        // A clean tag/art with no NUL still synthesizes.
        assert!(
            build_id3v2_segments(
                &[TagInput::new("TIT2", "ok")],
                &[],
                &[art("image/png", "front")]
            )
            .is_ok()
        );
    }

    #[test]
    fn build_id3v2_segments_emits_art_segment_with_correct_id_and_len() {
        // Feed a single art entry and verify the emitted ArtImage segment carries
        // the correct art_id and data length.
        let mk = |art_id: i64, data_len: u64| ArtInput {
            art_id,
            mime: "image/png".to_string(),
            description: String::new(),
            picture_type: PictureType::new(3).unwrap(),
            width: 0,
            height: 0,
            depth: 0,
            colors: 0,
            data_len: BlobLen::new(data_len).unwrap(),
        };
        let (segments, _len) = build_id3v2_segments(&[], &[], &[mk(2, 16)]).unwrap();
        let art_segs: Vec<_> = segments
            .iter()
            .filter_map(|s| match s {
                Segment::ArtImage { art_id, len } => Some((*art_id, len.get())),
                _ => None,
            })
            .collect();
        assert_eq!(
            art_segs,
            vec![(2_i64, 16_u64)],
            "only the non-empty art should be emitted"
        );
    }

    /// Independent synchsafe encoder for fixtures (does NOT call `syncsafe`, so a
    /// mutation there cannot mask a fixture).
    fn ss(n: u32) -> [u8; 4] {
        [
            ((n >> 21) & 0x7F) as u8,
            ((n >> 14) & 0x7F) as u8,
            ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]
    }

    /// Build an ID3v2 tag: "ID3", `major`, rev=0, `flags`, synchsafe `body` size,
    /// then the raw `frames` bytes.
    fn id3v2(major: u8, flags: u8, body: u32, frames: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"ID3");
        v.push(major);
        v.push(0x00);
        v.push(flags);
        v.extend_from_slice(&ss(body));
        v.extend_from_slice(frames);
        v
    }

    #[test]
    fn alloc_safe_accepts_minimal_valid_header() {
        // 10-byte v2.4 header, body=0, no frames -> safe. This is exactly the
        // len==10 boundary, so the `< -> <=` mutant (10<=10 -> reject) flips it.
        let tag = id3v2(0x04, 0x00, 0, &[]);
        assert_eq!(tag.len(), 10);
        assert!(id3v2_alloc_safe(&tag));
    }

    #[test]
    fn alloc_safe_rejects_short_and_non_id3() {
        // "ID3" + 2 bytes (len 5, marker correct): original returns false (len<10).
        // `< -> ==` (5==10 false) and `|| -> &&` (true && false) both fall through
        // and panic reading data[5]. Asserting `!safe` kills them.
        assert!(!id3v2_alloc_safe(b"ID3xx"));
        // Right length, wrong marker -> false.
        assert!(!id3v2_alloc_safe(b"XXX\x04\x00\x00\x00\x00\x00\x00"));
    }

    #[test]
    fn alloc_safe_rejects_bad_version_and_header_flags() {
        // major outside 2..=4 -> false (kills the `matches!(major, 2..=4)` mutations).
        assert!(!id3v2_alloc_safe(&id3v2(0x05, 0x00, 0, &[])));
        assert!(!id3v2_alloc_safe(&id3v2(0x01, 0x00, 0, &[])));
        // extended-header (0x40) or unsync (0x80) -> false (kills `& 0xC0` mutations).
        assert!(!id3v2_alloc_safe(&id3v2(0x04, 0x40, 0, &[])));
        assert!(!id3v2_alloc_safe(&id3v2(0x04, 0x80, 0, &[])));
    }

    #[test]
    fn alloc_safe_rejects_high_bit_in_body_size() {
        // Two body-size bytes with the high bit set: OR = 0x80 (reject). The
        // `| -> ^` mutant gives 0x80^0x80 = 0 (accept); `| -> &` gives 0x80&0x80&0&0
        // = 0 (accept). Built by hand because `ss()` would clear the high bits.
        let tag = vec![b'I', b'D', b'3', 0x04, 0x00, 0x00, 0x80, 0x80, 0x00, 0x00];
        assert!(!id3v2_alloc_safe(&tag));
        // Single high-bit byte still rejected (pins the `>= 0x80` comparison).
        let tag1 = vec![b'I', b'D', b'3', 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80];
        assert!(!id3v2_alloc_safe(&tag1));
    }

    #[test]
    fn alloc_safe_rejects_high_bit_in_v24_frame_size() {
        // v2.4 frame size is synchsafe; two size bytes with the high bit set must be
        // rejected (whole-byte OR check on data[pos+4..pos+8]). The frame is 10 bytes
        // (4 id + 4 size + 2 flags), so body=10 makes tag_end == len (20): the walk
        // is entered (NOT short-circuited by `tag_end > data.len()`) and the high-bit
        // check fires.
        let mut frame = b"TIT2".to_vec();
        frame.extend_from_slice(&[0x80, 0x80, 0x00, 0x00]); // size bytes, two high bits
        frame.extend_from_slice(&[0x00, 0x00]); // frame flags
        let tag = id3v2(0x04, 0x00, 10, &frame);
        assert!(!id3v2_alloc_safe(&tag));
    }

    /// A valid ID3v2.3 frame: 4-byte id, 4-byte plain big-endian size, 2 flag bytes,
    /// then `payload`.
    fn v23_frame(id: &[u8; 4], size: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&size.to_be_bytes());
        v.extend_from_slice(&[0x00, 0x00]);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn alloc_safe_v22_24bit_size_decode() {
        // v2.2 frame header is 6 bytes: 3-byte id + 3-byte 24-bit big-endian size.
        // Declare a size that the *correct* decode puts out of bounds (reject), so a
        // decode that drops a size byte would wrongly accept.
        // size bytes [0x00,0x01,0x00] = 256, body = 6 (header only, no room) -> reject.
        let mut f_mid = b"TT2".to_vec();
        f_mid.extend_from_slice(&[0x00, 0x01, 0x00]); // 24-bit size = 256
        assert!(!id3v2_alloc_safe(&id3v2(0x02, 0x00, 6, &f_mid))); // pins the mid byte
        // size bytes [0x01,0x00,0x00] = 65536 -> reject; pins the high byte.
        let mut f_hi = b"TT2".to_vec();
        f_hi.extend_from_slice(&[0x01, 0x00, 0x00]);
        assert!(!id3v2_alloc_safe(&id3v2(0x02, 0x00, 6, &f_hi)));
        // size bytes [0x00,0x00,0x10] = 16, body = 6, tag_end = 16,
        // data_start = 16. 16 > 16 - 16 = 0 -> reject. Pins the low byte:
        // reading the flags byte (0x00) instead gives size 0 -> wrongly accept.
        let mut f_lo = b"TT2".to_vec();
        f_lo.extend_from_slice(&[0x00, 0x00, 0x10]); // 24-bit size = 16
        assert!(!id3v2_alloc_safe(&id3v2(0x02, 0x00, 6, &f_lo)));
        // A valid in-bounds v2.2 frame is accepted: size 4, body = 6+4 = 10.
        let mut f_ok = b"TT2".to_vec();
        f_ok.extend_from_slice(&[0x00, 0x00, 0x04]);
        f_ok.extend_from_slice(&[1, 2, 3, 4]);
        assert!(id3v2_alloc_safe(&id3v2(0x02, 0x00, 10, &f_ok)));
    }

    #[test]
    fn alloc_safe_rejects_nonzero_frame_flags() {
        // v2.3: non-zero frame flags -> reject (the v2.3 flag check).
        let mut f3 = b"TIT2".to_vec();
        f3.extend_from_slice(&4u32.to_be_bytes()); // plain size 4
        f3.extend_from_slice(&[0x00, 0x01]); // non-zero frame flags
        f3.extend_from_slice(&[1, 2, 3, 4]);
        assert!(!id3v2_alloc_safe(&id3v2(0x03, 0x00, 14, &f3)));

        // v2.4: non-zero frame flags -> reject. This is a SEPARATE code path (the
        // v2.4 `else` branch) from the v2.3 check, so it needs its own fixture.
        let mut f4 = b"TIT2".to_vec();
        f4.extend_from_slice(&ss(4)); // valid synchsafe size 4
        f4.extend_from_slice(&[0x00, 0x01]); // non-zero frame flags
        f4.extend_from_slice(&[1, 2, 3, 4]);
        assert!(!id3v2_alloc_safe(&id3v2(0x04, 0x00, 14, &f4)));
    }

    #[test]
    fn alloc_safe_bounds_the_frame_count() {
        let tag = |frames: usize| {
            let body = v23_frame(b"TIT2", 2, b"\x00a").repeat(frames);
            id3v2(0x03, 0x00, u32::try_from(body.len()).unwrap(), &body)
        };
        assert!(id3v2_alloc_safe(&tag(MAX_FRAMES)));
        assert!(!id3v2_alloc_safe(&tag(MAX_FRAMES + 1)));
    }

    #[test]
    fn alloc_safe_rejects_chap_and_ctoc() {
        // CHAP/CTOC carry sub-frames -> recursive OOM vector -> reject (v2.3/2.4).
        let chap = v23_frame(b"CHAP", 4, &[1, 2, 3, 4]);
        assert!(!id3v2_alloc_safe(&id3v2(0x03, 0x00, 14, &chap)));
        let ctoc = v23_frame(b"CTOC", 4, &[1, 2, 3, 4]);
        assert!(!id3v2_alloc_safe(&id3v2(0x03, 0x00, 14, &ctoc)));
    }

    #[test]
    fn alloc_safe_frame_size_bounds() {
        // Frame exactly filling the body -> accept (size 4, body = 10+4 = 14).
        // data_start = 10+10 = 20, tag_end = 24, rem = 4, size 4 -> 4 > 4 is false.
        // Kills A `+ -> *` (data_start=100 -> 100>24 -> reject) and C `> -> >=`
        // (4 >= 4 -> reject).
        let ok = v23_frame(b"TIT2", 4, &[1, 2, 3, 4]);
        assert!(id3v2_alloc_safe(&id3v2(0x03, 0x00, 14, &ok)));
        // size one byte past the remainder -> reject (size 5: 5 > 24-20=4). Kills C
        // `> -> ==` (5==4 false -> accept), C `- -> +` (rem=44 -> 5>44 false ->
        // accept), D `|| -> &&` (false && true -> accept), and A `+ -> -`
        // (data_start=0 -> 5 > 24-0=24 false -> accept).
        let over = v23_frame(b"TIT2", 5, &[1, 2, 3, 4]);
        assert!(!id3v2_alloc_safe(&id3v2(0x03, 0x00, 14, &over)));
    }

    #[test]
    fn alloc_safe_data_start_equal_to_tag_end_is_ok() {
        // A size-0 frame: data_start (20) == tag_end (20). Original: `20 > 20` is
        // false -> accept. Kills B `> -> ==` (20==20 -> reject) and `> -> >=`.
        let zero = v23_frame(b"TIT2", 0, &[]);
        assert!(id3v2_alloc_safe(&id3v2(0x03, 0x00, 10, &zero)));
    }

    #[test]
    fn alloc_safe_rejects_bad_second_frame_in_body() {
        // Valid frame1 (size 2) then an out-of-bounds frame2 (size 100), both inside
        // the declared body (body=26, tag_end=36). Original walks to frame2 and
        // rejects. Kills E `+ -> *` (pos = 20*2 = 40 >= 36 -> break -> accept,
        // skipping frame2) and E `+ -> -` (pos = 20-2 = 18 -> data[18]==0 padding
        // break -> accept).
        let mut frames = v23_frame(b"TIT2", 2, &[0xAA, 0xBB]); // 12 bytes, 10..22
        frames.extend_from_slice(&v23_frame(b"TPE1", 100, &[1, 2, 3, 4])); // 14, 22..36
        assert!(!id3v2_alloc_safe(&id3v2(0x03, 0x00, 26, &frames)));
    }

    #[test]
    fn alloc_safe_stops_at_tag_body_end() {
        // A size-0 frame fills the body (tag_end=20), then a bad trailing frame
        // beyond tag_end but within the buffer. Original breaks at `pos >= tag_end`
        // (20 >= 20) and accepts without walking the trailing garbage. Kills F
        // `>= -> <` (20 < 20 false -> no break -> walks the bad frame -> reject).
        let mut frames = v23_frame(b"TIT2", 0, &[]); // 10 bytes, 10..20
        frames.extend_from_slice(&v23_frame(b"TPE1", 100, &[1, 2, 3, 4])); // 14, 20..34
        assert!(id3v2_alloc_safe(&id3v2(0x03, 0x00, 10, &frames)));
    }

    #[test]
    fn alloc_safe_walks_two_frames_and_stops_at_padding() {
        // Two valid frames (24 bytes, 10..34) then 10 padding zero bytes (34..44).
        // body=25 -> tag_end=35, so after frame2 (pos=34) `34 >= 35` is false (no
        // tag-end break); the next iteration enters (`34+10=44 <= 44`) and
        // `data[34] == 0` triggers the PADDING break. Kills I `== -> !=` (no break ->
        // walks zero bytes -> data_start past tag_end -> reject) and exercises the
        // multi-frame walk (E) and the while guard (G).
        let mut frames = v23_frame(b"TIT2", 2, &[0xAA, 0xBB]);
        frames.extend_from_slice(&v23_frame(b"TPE1", 2, &[0xCC, 0xDD]));
        frames.extend_from_slice(&[0u8; 10]); // >= header_len of padding so the walk re-enters
        assert!(id3v2_alloc_safe(&id3v2(0x03, 0x00, 25, &frames)));
    }

    #[test]
    fn alloc_safe_rejects_frame_size_exceeding_tag_end() {
        // Single frame claiming size 100 in a 14-byte body -> reject before any
        // allocation. Reinforces C.
        let huge = v23_frame(b"TIT2", 100, &[1, 2, 3, 4]);
        assert!(!id3v2_alloc_safe(&id3v2(0x03, 0x00, 14, &huge)));
    }

    /// ID3v2 header declaring `body` bytes of tag, then a frame-sync byte pair,
    /// then `audio`. Returns (full, audio_offset).
    fn mp3_with_id3v2(body_len: usize, audio: &[u8]) -> (Vec<u8>, u64) {
        let mut v = b"ID3\x04\x00\x00".to_vec(); // version 2.4, no flags
        v.extend_from_slice(&syncsafe(u32::try_from(body_len).unwrap()));
        v.extend(std::iter::repeat_n(0u8, body_len)); // tag body
        let audio_offset = v.len() as u64;
        v.extend_from_slice(&[0xFF, 0xFB]); // MPEG frame sync
        v.extend_from_slice(audio);
        (v, audio_offset)
    }

    /// A trailer with no tags in it, for a file that ends in audio.
    fn no_trailer() -> Mp3Trailer {
        Mp3Trailer { tags: Vec::new() }
    }

    /// The tags trailing a whole file.
    fn trailer_of(file: &[u8]) -> Mp3Trailer {
        match locate_trailer(file, file.len() as u64).unwrap() {
            Extent::Complete(t) => t,
            Extent::NeedMore { up_to } => panic!("a whole file asked for {up_to} bytes"),
        }
    }

    #[test]
    fn locate_audio_bounded_complete_with_no_id3v1() {
        let (full, audio_offset) = mp3_with_id3v2(8, b"frames");
        // The tag, the sync, and the third byte that shows no tag follows.
        let prefix = &full[..usize_from(audio_offset) + 3];
        let file_len = full.len() as u64;
        match locate_audio_bounded(prefix, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, audio_offset);
                assert_eq!(b.audio_length, file_len - audio_offset);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn locate_audio_bounded_needmore_when_tag_exceeds_prefix() {
        let (full, _audio_offset) = mp3_with_id3v2(4096, b"frames");
        let prefix = &full[..32]; // only the 10-byte header is present
        let file_len = full.len() as u64;
        match locate_audio_bounded(prefix, file_len, &no_trailer()).unwrap() {
            Extent::NeedMore { up_to } => assert_eq!(up_to, 10 + 4096),
            other @ Extent::Complete(_) => panic!("expected NeedMore, got {other:?}"),
        }
    }

    #[test]
    fn locate_audio_bounded_strips_id3v1_tail() {
        let (mut full, audio_offset) = mp3_with_id3v2(8, b"frames");
        let body_end = full.len();
        full.extend_from_slice(b"TAG"); // ID3v1 marker
        full.extend(std::iter::repeat_n(0u8, 125)); // 128-byte tag total
        let file_len = full.len() as u64;
        let prefix = &full[..usize_from(audio_offset) + 3];
        match locate_audio_bounded(prefix, file_len, &trailer_of(&full)).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, audio_offset);
                assert_eq!(b.audio_length, body_end as u64 - audio_offset);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn locate_audio_bounded_rejects_audio_start_past_eof() {
        // An ID3v2 tag whose declared length leaves no room for the frame sync
        // (audio_offset == file_len). The bounded prober must fail fast with
        // `NotMp3` rather than loop on `NeedMore { up_to > file_len }`.
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(8));
        full.extend(std::iter::repeat_n(0u8, 8)); // tag body; file ends here
        let file_len = full.len() as u64; // == tag end == audio_offset
        match locate_audio_bounded(&full, file_len, &no_trailer()) {
            Err(FormatError::NotMp3) => {}
            other => panic!("expected Err(NotMp3), got {other:?}"),
        }
    }

    // kills mp3 L75 (`prefix.len() >= 10 && &prefix[0..3] == b"ID3"`: `&&`->`||`).
    // A long (>=10) prefix that is NOT "ID3" and starts with a valid frame sync.
    // Correct (`&&`): the ID3 branch is skipped -> audio_offset stays 0 -> Complete
    // at offset 0. Under `||`: `len>=10 || "ID3"==..` is true, so it parses an ID3
    // header out of the non-ID3 bytes, computing a bogus tag_len and a wrong
    // audio_offset (or Malformed). Asserting audio_offset==0 kills it.
    #[test]
    fn locate_audio_bounded_plain_mp3_no_id3_starts_at_zero() {
        // 0xFF 0xFB frame sync at offset 0, then payload. len 12 (>= 10).
        let data = [0xFF, 0xFB, 0x90, 0x00, 1, 2, 3, 4, 5, 6, 7, 8];
        let file_len = data.len() as u64;
        match locate_audio_bounded(&data, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, 0);
                assert_eq!(b.audio_length, file_len);
            }
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete at offset 0, got {other:?}")
            }
        }
    }

    // Reinforces L75 with a short non-ID3 prefix below the ID3-header length.
    // A 5-byte prefix that is not "ID3", file_len < 10. Correct (`&&`): the ID3
    // branch is false (len 5 < 10) AND the else-if at L86 is `len<10 && file_len>=10`
    // = `true && false` = false, so it proceeds; the frame sync at offset 0 is in
    // the prefix -> Complete. Under L75 `||`: `5>=10 || "ID3"==prefix[0..3]` ->
    // false || false is still false here, BUT the point is the `&&`->`||` mutant on
    // a len>=10 non-ID3 prefix (covered above). This case pins that a short non-ID3
    // prefix with a valid sync resolves to Complete (no panic indexing prefix[5..]).
    #[test]
    fn locate_audio_bounded_short_non_id3_with_small_file() {
        // 0xFF 0xFB sync at offset 0; file_len 5 (< 10).
        let data = [0xFF, 0xFB, 0x90, 0x00, 0x00];
        let file_len = data.len() as u64; // 5
        match locate_audio_bounded(&data, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, 0);
                assert_eq!(b.audio_length, 5);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    // kills mp3 L80 (footer `tag_len += 10`: `+=`->`-=`,`*=`).
    // ID3v2.4 tag WITH the footer flag (0x10) and a known body. tag_len must be
    // 10 (header) + body + 10 (footer). With body=6, audio_offset must be 26.
    // `-=` gives 10+6-10 = 6; `*=` gives (10+6)*10 = 160 (> file_len -> Malformed).
    // Frame sync is placed at offset 26 so the correct path returns Complete.
    #[test]
    fn locate_audio_bounded_footer_flag_adds_ten() {
        let body = 6usize;
        let mut full = b"ID3\x04\x00".to_vec();
        full.push(0x10); // flags: footer present
        full.extend_from_slice(&syncsafe(u32::try_from(body).unwrap()));
        full.extend(std::iter::repeat_n(0u8, body)); // tag body
        full.extend(std::iter::repeat_n(0u8, 10)); // footer region
        let expected_offset = full.len() as u64; // 10 + 6 + 10 = 26
        full.extend_from_slice(&[0xFF, 0xFB]); // frame sync at offset 26
        full.extend_from_slice(b"audio");
        let file_len = full.len() as u64;
        match locate_audio_bounded(&full, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, 26);
                assert_eq!(b.audio_offset, expected_offset);
                assert_eq!(b.audio_length, file_len - 26);
            }
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete at offset 26, got {other:?}")
            }
        }
    }

    // kills mp3 L82 (`tag_len as u64 > file_len`: `>`->`==`,`>=`).
    // Construct a tag where tag_len == file_len EXACTLY (no room for audio).
    // Correct (`>`): `tag_len > file_len` is false -> proceeds; then the L96
    // `audio_offset + 2 > file_len` check fires (audio_offset == file_len) ->
    // Err(NotMp3). Under `==`/`>=`: `tag_len == file_len` true -> early
    // Err(Malformed). Asserting NotMp3 (not Malformed) kills both.
    #[test]
    fn locate_audio_bounded_tag_len_equals_file_len_is_notmp3_not_malformed() {
        let body = 8usize;
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(u32::try_from(body).unwrap()));
        full.extend(std::iter::repeat_n(0u8, body)); // file ends exactly at tag end
        let file_len = full.len() as u64; // == tag_len == audio_offset (18)
        match locate_audio_bounded(&full, file_len, &no_trailer()) {
            Err(FormatError::NotMp3) => {}
            other => panic!("expected Err(NotMp3) for tag_len==file_len, got {other:?}"),
        }
    }

    // kills mp3 L82 true branch (`>`): a tag declaring more than the file holds
    // must be Malformed. Pins that the `>` branch is reachable and returns
    // Malformed (so the `>`->`==`/`>=` mutants, which change WHICH side is taken,
    // are distinguished from the equals case above).
    #[test]
    fn locate_audio_bounded_tag_len_exceeds_file_len_is_malformed() {
        // Declare body=100 but provide a tiny file. tag_len = 110 > file_len.
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(100));
        full.extend_from_slice(&[0xFF, 0xFB]); // some bytes, but file is short
        let file_len = full.len() as u64; // 12, << 110
        match locate_audio_bounded(&full, file_len, &no_trailer()) {
            Err(FormatError::Malformed) => {}
            other => panic!("expected Err(Malformed), got {other:?}"),
        }
    }

    /// A window that stops inside the three bytes after a tag cannot tell whether
    /// the run of prepended tags ends there: `ID` may be the start of `ID3`. It
    /// asks for the third byte, and for a second tag's whole header once it can
    /// see one begin. A file too short to hold three more bytes decides on the
    /// bytes it has (#767).
    #[test]
    fn locate_audio_bounded_needs_three_bytes_to_see_the_run_end() {
        let (full, audio_offset) = mp3_with_id3v2(8, b"frames");
        let tag = &full[..usize_from(audio_offset)];
        let file_len = 64u64;
        for cut in 0..3 {
            let mut prefix = tag.to_vec();
            prefix.extend_from_slice(&b"ID3"[..cut]);
            match locate_audio_bounded(&prefix, file_len, &no_trailer()).unwrap() {
                Extent::NeedMore { up_to } => assert_eq!(up_to, audio_offset + 3, "cut {cut}"),
                other @ Extent::Complete(_) => {
                    panic!("cut {cut}: expected NeedMore, got {other:?}")
                }
            }
        }
        let mut prefix = tag.to_vec();
        prefix.extend_from_slice(b"ID3\x04");
        match locate_audio_bounded(&prefix, file_len, &no_trailer()).unwrap() {
            Extent::NeedMore { up_to } => assert_eq!(up_to, audio_offset + 10),
            other @ Extent::Complete(_) => panic!("expected NeedMore, got {other:?}"),
        }
        let sync_only = &full[..usize_from(audio_offset) + 2];
        match locate_audio_bounded(sync_only, audio_offset + 2, &no_trailer()).unwrap() {
            Extent::Complete(b) => assert_eq!((b.audio_offset, b.audio_length), (audio_offset, 2)),
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    // kills mp3 L86 `<`->`<=` (and `<`->`==`): boundary prefix.len()==10.
    // A 10-byte non-ID3 prefix with file_len >= 10. Correct (`<`): `10 < 10` is
    // false -> does NOT take the NeedMore-header branch -> proceeds. The first two
    // prefix bytes are a valid frame sync, so audio at offset 0 resolves Complete.
    // Under `<=`: `10 <= 10` true -> wrongly NeedMore{up_to:10}. Under `==`:
    // `10 == 10` true -> wrongly NeedMore. Asserting Complete kills both.
    #[test]
    fn locate_audio_bounded_prefix_len_exactly_ten_proceeds() {
        // 10 bytes, not "ID3", frame sync at offset 0.
        let prefix = [0xFF, 0xFB, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let file_len = 64u64; // >= 10, audio extends to file_len
        match locate_audio_bounded(&prefix, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, 0);
                assert_eq!(b.audio_length, file_len);
            }
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete (10<10 false), got {other:?}")
            }
        }
    }

    // kills mp3 L86 `>=`->`<` on file_len (and helps `&&`->`||`). Short non-ID3
    // prefix (len 5) with file_len < 10 (file_len=8). Correct (`>=`): `5 < 10 &&
    // 8 >= 10` = `true && false` = false -> does NOT NeedMore -> proceeds; sync at
    // offset 0 is in the prefix -> Complete with audio_length 8. Under `>=`->`<`:
    // `8 < 10` true -> `true && true` -> wrongly NeedMore{up_to:10}. Under `&&`->
    // `||`: `true || false` -> true -> wrongly NeedMore. Asserting Complete kills
    // both the `>=`->`<` and the `&&`->`||` mutants.
    #[test]
    fn locate_audio_bounded_short_prefix_small_file_proceeds() {
        let data = [0xFF, 0xFB, 0x90, 0x00, 0x00]; // len 5, file_len 8 -> but prefix==file here
        // Make file_len 8 with the same 5-byte prefix window; the sync pair (2 bytes)
        // is inside the prefix, so it resolves without needing more.
        let file_len = 8u64;
        match locate_audio_bounded(&data, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, 0);
                assert_eq!(b.audio_length, 8);
            }
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete (file_len<10), got {other:?}")
            }
        }
    }

    // kills mp3 L96 (`audio_offset as u64 + 2 > file_len`: `+`->`-`).
    // Build a real ID3v2 tag so audio_offset > 0, with the audio start placed
    // JUST past EOF: audio_offset + 2 == file_len + 1 (i.e. audio_offset ==
    // file_len - 1). Correct (`+`): `audio_offset + 2 > file_len` -> true ->
    // Err(NotMp3). Under `-`: `audio_offset - 2 > file_len` -> false (since
    // audio_offset < file_len) -> proceeds -> would read past EOF / wrong answer.
    #[test]
    fn locate_audio_bounded_sync_one_byte_past_eof_is_notmp3() {
        let body = 4usize;
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(u32::try_from(body).unwrap()));
        full.extend(std::iter::repeat_n(0u8, body)); // tag end at offset 14
        let audio_offset = full.len() as u64; // 14
        full.push(0xFF); // a single sync byte present (so prefix has audio_offset+1)
        // file_len = audio_offset + 1, so audio_offset + 2 == file_len + 1 (just past).
        let file_len = audio_offset + 1; // 15
        match locate_audio_bounded(&full, file_len, &no_trailer()) {
            Err(FormatError::NotMp3) => {}
            other => panic!("expected Err(NotMp3) (sync past EOF), got {other:?}"),
        }
    }

    // Complement to L96: audio_offset + 2 <= file_len must proceed (not reject).
    // Pins that the `>` comparison's false branch is reachable; with `+`->`-` the
    // earlier case flips, so this guards the true semantics of "+2 fits".
    #[test]
    fn locate_audio_bounded_sync_fits_in_file_proceeds() {
        let (full, audio_offset) = mp3_with_id3v2(4, b"frames");
        let file_len = full.len() as u64; // audio_offset + 2 + 6
        match locate_audio_bounded(&full, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => assert_eq!(b.audio_offset, audio_offset),
            other @ Extent::NeedMore { .. } => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn locate_audio_bounded_sync_exactly_at_eof_proceeds() {
        // Boundary: audio_offset + 2 == file_len exactly (audio is just the 2-byte
        // frame sync). `audio_offset + 2 > file_len` is false -> Complete. The
        // `>`->`>=` mutant makes `16 >= 16` true -> wrongly Err(NotMp3). Mirrors the
        // unbounded reject `audio_offset + 1 >= len` (accepts when +2 <= len).
        let body = 4usize;
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(u32::try_from(body).unwrap()));
        full.extend(std::iter::repeat_n(0u8, body)); // tag end at offset 14
        let audio_offset = full.len() as u64; // 14
        full.push(0xFF); // frame sync pair, and nothing after
        full.push(0xFB);
        let file_len = full.len() as u64; // 16 == audio_offset + 2
        // kills mp3 L96 `>`->`>=`: equal-fit audio must be accepted, not rejected.
        match locate_audio_bounded(&full, file_len, &no_trailer()).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, audio_offset);
                assert_eq!(b.audio_length, 2);
            }
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete (exact fit), got {other:?}")
            }
        }
    }

    // kills mp3 L107 (`prefix[audio_offset] != 0xFF || (prefix[audio_offset+1] &
    // 0xE0) != 0xE0`): `||`->`&&` and `+`->`*`.
    // Frame-sync byte 0 is 0xFF but byte 1 lacks the 0xE0 sync bits. Correct
    // (`||`): first operand false, second true -> reject NotMp3. Under `&&`:
    // `false && true` -> accept (wrong) -> would return Complete. The `+`->`*` on
    // `audio_offset + 1`: with audio_offset==0, `0*1 == 0` reads byte 0 (0xFF)
    // instead of byte 1, so `(0xFF & 0xE0) != 0xE0` is false -> with `||` short of
    // first-operand-false the decision changes; pairing distinct bytes makes the
    // sync verdict observable.
    #[test]
    fn locate_audio_bounded_rejects_bad_second_sync_byte() {
        // byte0 = 0xFF (passes first half), byte1 = 0x00 (fails the 0xE0 check).
        let data = [
            0xFF, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let file_len = data.len() as u64;
        match locate_audio_bounded(&data, file_len, &no_trailer()) {
            Err(FormatError::NotMp3) => {}
            other => panic!("expected Err(NotMp3) (bad sync byte 1), got {other:?}"),
        }
    }

    // Reinforces L107 `+`->`*` at a NON-zero audio_offset so `audio_offset + 1`
    // and `audio_offset * 1` differ. With an ID3 tag pushing audio_offset to 14:
    // byte[14] = 0xFF (good), byte[15] = 0x00 (bad second byte). Correct reads
    // byte[15] -> reject NotMp3. Under `+`->`*`: `14 * 1 == 14` reads byte[14]
    // (0xFF) again -> `(0xFF & 0xE0)==0xE0` so the second test passes -> accept
    // (wrong). Asserting NotMp3 kills `+`->`*`.
    #[test]
    fn locate_audio_bounded_rejects_bad_second_sync_byte_after_id3() {
        let body = 4usize;
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(u32::try_from(body).unwrap()));
        full.extend(std::iter::repeat_n(0u8, body)); // audio_offset = 14
        full.extend_from_slice(&[0xFF, 0x00]); // byte14=0xFF good, byte15=0x00 bad
        full.extend_from_slice(b"tail");
        let file_len = full.len() as u64;
        match locate_audio_bounded(&full, file_len, &no_trailer()) {
            Err(FormatError::NotMp3) => {}
            other => panic!("expected Err(NotMp3) (bad sync at 15), got {other:?}"),
        }
    }

    // kills mp3 L101 frame-sync NeedMore (`audio_offset + 2 > prefix.len()`).
    // A tag whose audio_offset is inside file_len, but the prefix is shorter than
    // audio_offset + 2 (the sync pair is past the prefix window). Correct: returns
    // NeedMore{up_to: audio_offset + 2}. A `+`->`*` (audio_offset*2) or a flipped
    // comparison changes up_to. Here audio_offset=14, so up_to must be 16; prefix
    // is only 15 bytes (one short of the sync pair).
    #[test]
    fn locate_audio_bounded_needmore_for_sync_past_prefix() {
        let body = 4usize;
        let mut full = b"ID3\x04\x00\x00".to_vec();
        full.extend_from_slice(&syncsafe(u32::try_from(body).unwrap()));
        full.extend(std::iter::repeat_n(0u8, body)); // audio_offset = 14
        full.extend_from_slice(&[0xFF, 0xFB]); // sync at 14..16
        full.extend_from_slice(b"more audio bytes here");
        let file_len = full.len() as u64; // plenty of room
        let prefix = &full[..15]; // 14-byte tag + only 1 of the 2 sync bytes
        match locate_audio_bounded(prefix, file_len, &no_trailer()).unwrap() {
            // audio_offset(14) + 3: the sync, and the byte that shows no tag follows.
            Extent::NeedMore { up_to } => assert_eq!(up_to, 17),
            other @ Extent::Complete(_) => panic!("expected NeedMore{{up_to:17}}, got {other:?}"),
        }
    }

    // kills mp3 L113 (`file_len >= audio_offset + 128 && &tail[0..3] == b"TAG"`:
    // `&&`->`||`) — the TRIM case. A valid MP3 with a "TAG"-prefixed tail and
    // file_len >= audio_offset + 128. Correct: trim -> audio_length = file_len -
    // audio_offset - 128. (The complement no-trim case is below; together they pin
    // the `&&`.)
    #[test]
    fn locate_audio_bounded_trims_id3v1_when_tag_and_room() {
        let (mut full, audio_offset) = mp3_with_id3v2(8, b"frames");
        let body_end = full.len();
        full.extend_from_slice(b"TAG");
        full.extend(std::iter::repeat_n(0u8, 125)); // 128-byte ID3v1 trailer
        let file_len = full.len() as u64;
        assert!(file_len >= audio_offset + 128); // both conditions true
        let prefix = &full[..usize_from(audio_offset) + 3];
        match locate_audio_bounded(prefix, file_len, &trailer_of(&full)).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, audio_offset);
                // kills mp3 L113: trimmed length excludes the 128-byte ID3v1 tail.
                assert_eq!(b.audio_length, file_len - audio_offset - 128);
                assert_eq!(b.audio_length, body_end as u64 - audio_offset);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete (trimmed), got {other:?}"),
        }
    }

    // kills mp3 L113 (`&&`->`||`) — the NO-TRIM case. file_len >= audio_offset+128
    // is TRUE, but the tail does NOT start with "TAG". Correct (`&&`): second
    // operand false -> no trim -> audio_length == file_len - audio_offset. Under
    // `||`: first operand true -> trims 128 wrongly -> shorter length. Asserting
    // the un-trimmed length kills the `||` mutant.
    #[test]
    fn locate_audio_bounded_no_trim_when_tail_not_tag() {
        let (mut full, audio_offset) = mp3_with_id3v2(8, b"frames");
        // Pad with enough non-"TAG" trailing bytes so file_len >= audio_offset+128.
        full.extend(std::iter::repeat_n(0u8, 200));
        let file_len = full.len() as u64;
        assert!(file_len >= audio_offset + 128); // first operand TRUE
        let tail: [u8; 128] = full[full.len() - 128..].try_into().unwrap();
        assert_ne!(&tail[0..3], b"TAG"); // second operand FALSE
        let prefix = &full[..usize_from(audio_offset) + 3];
        match locate_audio_bounded(prefix, file_len, &trailer_of(&full)).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, audio_offset);
                // No trim: full audio length from offset to EOF.
                assert_eq!(b.audio_length, file_len - audio_offset);
            }
            other @ Extent::NeedMore { .. } => panic!("expected Complete (no trim), got {other:?}"),
        }
    }

    // Complement to L113 first-operand: tail starts with "TAG" but file_len <
    // audio_offset + 128 (no room for a real ID3v1). Correct (`&&`): first operand
    // false -> no trim. Under `||`: second operand true -> trims 128 even though
    // file_len < audio_offset + 128, which would underflow / shorten wrongly.
    // Asserting the un-trimmed length pins the first operand of the `&&`.
    #[test]
    fn locate_audio_bounded_no_trim_when_no_room_even_with_tag_tail() {
        let (mut full, audio_offset) = mp3_with_id3v2(8, b"frames");
        // Short file: append a "TAG"-prefixed tail but keep file_len < offset+128.
        full.extend_from_slice(b"TAGxx"); // tail-ish marker, but file stays short
        let file_len = full.len() as u64;
        assert!(file_len < audio_offset + 128); // first operand FALSE
        let prefix = &full[..usize_from(audio_offset) + 3];
        match locate_audio_bounded(prefix, file_len, &trailer_of(&full)).unwrap() {
            Extent::Complete(b) => {
                assert_eq!(b.audio_offset, audio_offset);
                assert_eq!(b.audio_length, file_len - audio_offset); // no trim
            }
            other @ Extent::NeedMore { .. } => {
                panic!("expected Complete (no room, no trim), got {other:?}")
            }
        }
    }

    /// Build a minimal ID3v2.4 tag containing the given frames, with header
    /// flags=0 (no unsync, no extended header) and per-frame flags=0 so
    /// `id3v2_alloc_safe` accepts it. Used by `read_binary_tags` tests that
    /// need a tag without going through the `id3` crate's encoder (which would
    /// re-encode `Unknown` bodies and defeat the byte-exact property).
    fn build_v24_tag(frames: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let total_body: usize = frames.iter().map(|(_, b)| 10 + b.len()).sum();
        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.extend_from_slice(&[0x04, 0x00, 0x00]); // v2.4.0, no flags
        out.extend_from_slice(&ss(u32::try_from(total_body).unwrap()));
        for (id, body) in frames {
            out.extend_from_slice(*id);
            out.extend_from_slice(&ss(u32::try_from(body.len()).unwrap()));
            out.extend_from_slice(&[0x00, 0x00]); // frame flags
            out.extend_from_slice(body);
        }
        out
    }

    /// Like `build_v24_tag` but emits an ID3v2.3 tag: frame sizes are plain
    /// 32-bit big-endian (not synchsafe). Exercises the `data[3] == 3` size-decode
    /// branch of `read_binary_tags`, which no v2.4 fixture can reach.
    fn build_v23_tag(frames: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let total_body: usize = frames.iter().map(|(_, b)| 10 + b.len()).sum();
        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.extend_from_slice(&[0x03, 0x00, 0x00]); // v2.3.0, no flags
        out.extend_from_slice(&ss(u32::try_from(total_body).unwrap())); // tag size is synchsafe in every version
        for (id, body) in frames {
            out.extend_from_slice(*id);
            out.extend_from_slice(&(u32::try_from(body.len()).unwrap()).to_be_bytes()); // v2.3: plain u32 frame size
            out.extend_from_slice(&[0x00, 0x00]); // frame flags
            out.extend_from_slice(body);
        }
        out
    }

    // Documented EQUIVALENT mutant (no test can kill it):
    //  * classify_binary_frame counter fold `(a << 8) | b` -> `(a << 8) ^ b`.
    //    The accumulator is left-shifted by 8 before each combine, so its low
    //    byte is always zero where `b` lands; OR and XOR are bit-for-bit identical
    //    for every input. Confirmed by hand; left as-is.

    #[test]
    fn read_binary_tags_v23_plain_u32_frame_size() {
        // Two v2.3 frames: a non-zero filler followed by a >=128-byte PRIV. The
        // filler's trailing bytes sit just before the PRIV header, so every byte of
        // the plain-u32 size field (data[pos+4..pos+8], the `data[3] == 3` branch)
        // reads a distinct non-zero value — a wrong size-byte offset (e.g. `pos + 4`
        // -> `pos - 4`) then decodes a bogus size and drops/corrupts the PRIV, and a
        // synchsafe misdecode (the `== 3` branch flipped) truncates it. Both frames
        // must survive byte-exact.
        let filler = vec![0xAAu8; 8];
        let body: Vec<u8> = (0..200u32)
            .map(|i| u8::try_from(i % 250 + 1).unwrap())
            .collect();
        let tag = build_v23_tag(&[(b"GEOB", &filler), (b"PRIV", &body)]);
        let (opaque, _promoted) = super::read_binary_tags(&tag);
        let geob = opaque
            .iter()
            .find(|e| e.key == "GEOB")
            .expect("v2.3 GEOB preserved");
        assert_eq!(
            geob.payload, filler,
            "v2.3 first frame must survive byte-exact"
        );
        let priv_frame = opaque
            .iter()
            .find(|e| e.key == "PRIV")
            .expect("v2.3 PRIV preserved");
        assert_eq!(
            priv_frame.payload, body,
            "v2.3 plain-u32 frame body must survive byte-exact"
        );
    }

    #[test]
    fn read_binary_tags_skips_unsafe_tag() {
        // A well-formed v2.4 PRIV tag with the unsynchronisation flag forced on:
        // id3v2_alloc_safe rejects it, so read_binary_tags must yield nothing. The
        // major version stays >= 3, so the `!alloc_safe || major<3` guard hinges on
        // the `||` (an `&&` mutant would parse the rejected tag).
        let mut tag = build_v24_tag(&[(b"PRIV", &[1, 2, 3])]);
        tag[5] = 0x80; // unsynchronisation flag
        let (opaque, promoted) = super::read_binary_tags(&tag);
        assert!(
            opaque.is_empty() && promoted.is_empty(),
            "an alloc-unsafe tag must yield no binary frames"
        );
    }

    #[test]
    fn read_binary_tags_skips_text_comm_uslt_apic() {
        // T***/COMM/USLT/APIC are handled by read_tags/read_pictures and must NOT
        // be captured as opaque binary frames; only PRIV is.
        let tag = build_v24_tag(&[
            (b"TIT2", &[0x00, b'x']),
            (b"COMM", &[0x00]),
            (b"USLT", &[0x00]),
            (b"APIC", &[0x00]),
            (b"PRIV", &[9, 9, 9]),
        ]);
        let (opaque, _promoted) = super::read_binary_tags(&tag);
        let keys: Vec<&str> = opaque.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["PRIV"],
            "only PRIV is opaque; T***/COMM/USLT/APIC are handled elsewhere: {keys:?}"
        );
    }

    #[test]
    fn read_binary_tags_decodes_popm_counter_big_endian_and_zero() {
        // Multi-byte counter must decode big-endian (0x0102 == 258), pinning the
        // `<< 8` shift in the fold.
        let tag = build_v24_tag(&[(b"POPM", &[0x00, 200, 0x01, 0x02])]);
        let (_opaque, promoted) = super::read_binary_tags(&tag);
        assert!(
            promoted.contains(&("rating".to_string(), "200".to_string())),
            "rating: {promoted:?}"
        );
        assert!(
            promoted.contains(&("playcount".to_string(), "258".to_string())),
            "counter must decode big-endian: {promoted:?}"
        );

        // A zero counter must NOT promote a playcount (pins `c > 0`).
        let tag0 = build_v24_tag(&[(b"POPM", &[0x00, 128, 0x00])]);
        let (_o0, promoted0) = super::read_binary_tags(&tag0);
        assert!(
            promoted0.contains(&("rating".to_string(), "128".to_string())),
            "rating: {promoted0:?}"
        );
        assert!(
            !promoted0.iter().any(|(k, _)| k == "playcount"),
            "a zero POPM counter must not promote playcount: {promoted0:?}"
        );
    }

    #[test]
    fn popm_frame_data_emits_counter_only_when_positive() {
        // playcount == 0: owner-nul + rating, no counter.
        assert_eq!(
            super::popm_frame_data(200, None),
            vec![0x00, 200],
            "playcount 0 must omit the counter"
        );
        // playcount > 0: 4-byte big-endian counter appended.
        assert_eq!(
            super::popm_frame_data(200, Some(5)),
            vec![0x00, 200, 0x00, 0x00, 0x00, 0x05],
            "playcount > 0 must append a 4-byte counter"
        );
    }

    #[test]
    fn build_id3v2_segments_accounts_playcount_and_opaque_len() {
        use crate::{BinaryTagInput, TagInput};

        // playcount text tag must rebuild into the POPM counter (pins the
        // `"playcount"` match arm).
        let tags = vec![
            TagInput::new("rating", "100"),
            TagInput::new("playcount", "42"),
        ];
        let (segments, _len) = build_id3v2_segments(&tags, &[], &[]).unwrap();
        let inline: Vec<u8> = segments
            .iter()
            .flat_map(|s| match s {
                Segment::Inline(b) => b.clone(),
                _ => Vec::new(),
            })
            .collect();
        let (_opaque, promoted) = super::read_binary_tags(&inline);
        assert!(
            promoted.contains(&("playcount".to_string(), "42".to_string())),
            "playcount must rebuild into the POPM counter: {promoted:?}"
        );

        // Opaque-frame length accounting: total == ID3 header (10) + frame header
        // (10) + body. Pins `frames_len += 10 + bt.len`.
        let bin = vec![BinaryTagInput {
            key: "PRIV".into(),
            payload_id: 1,
            len: BlobLen::new(7).unwrap(),
        }];
        let (_segs, total) = build_id3v2_segments(&[], &bin, &[]).unwrap();
        assert_eq!(total, 10 + 10 + 7, "opaque binary frame length accounting");
    }

    #[test]
    fn read_binary_tags_promotes_popm_and_mbid_and_passes_through_priv() {
        use id3::frame::{Content, Popularimeter, UniqueFileIdentifier, Unknown};
        use id3::{Encoder, Frame, Tag, TagLike, Version};

        let mut tag = Tag::new();
        tag.add_frame(Popularimeter {
            user: "a@b.c".into(),
            rating: 200,
            counter: 7,
        });
        tag.add_frame(UniqueFileIdentifier {
            owner_identifier: "http://musicbrainz.org".into(),
            identifier: b"mbid-123".to_vec(),
        });
        tag.add_frame(UniqueFileIdentifier {
            owner_identifier: "http://other.example".into(),
            identifier: b"other".to_vec(),
        });
        tag.add_frame(Frame::with_content(
            "PRIV",
            Content::Unknown(Unknown {
                data: vec![9, 8, 7],
                version: Version::Id3v24,
            }),
        ));
        let mut buf = Vec::new();
        Encoder::new()
            .version(Version::Id3v24)
            .encode(&tag, &mut buf)
            .unwrap();

        let (opaque, promoted) = super::read_binary_tags(&buf);
        assert!(promoted.contains(&("rating".to_string(), "200".to_string())));
        assert!(promoted.contains(&("playcount".to_string(), "7".to_string())));
        assert!(promoted.contains(&("musicbrainz_trackid".to_string(), "mbid-123".to_string())));
        let keys: Vec<&str> = opaque.iter().map(|e| e.key.as_str()).collect();
        assert!(keys.contains(&"PRIV"));
        // Non-MusicBrainz UFID is opaque (raw body, owner + identifier); exactly one UFID.
        assert_eq!(keys.iter().filter(|k| **k == "UFID").count(), 1);
        assert_eq!(
            opaque.iter().find(|e| e.key == "PRIV").unwrap().payload,
            vec![9, 8, 7]
        );
    }

    #[test]
    fn read_binary_tags_preserves_geob_body_byte_exact() {
        // A GEOB body with a Latin1 (encoding 0x00) description — the exact case
        // the crate's to_unknown() would re-encode to UTF-8. Build a minimal v2.4
        // tag by hand so the bytes on the wire are guaranteed to match the
        // asserted body.
        let geob_body: Vec<u8> = {
            let mut b = vec![0x00]; // text encoding: ISO-8859-1
            b.extend_from_slice(b"application/octet-stream\0"); // mime
            b.extend_from_slice(b"Serato Overview\0"); // filename (latin1)
            b.extend_from_slice(b"\0"); // description (empty, terminator only)
            b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // object data
            b
        };
        let tag = build_v24_tag(&[(b"GEOB", &geob_body)]);

        let (opaque, _promoted) = super::read_binary_tags(&tag);
        let geob = opaque
            .iter()
            .find(|e| e.key == "GEOB")
            .expect("GEOB preserved");
        assert_eq!(
            geob.payload, geob_body,
            "GEOB body must survive byte-identical"
        );
    }

    #[test]
    fn build_id3v2_segments_rebuilds_popm_ufid_and_streams_opaque() {
        use crate::BinaryTagInput;
        let tags = vec![
            TagInput::new("artist", "A"),
            TagInput::new("rating", "200"),
            TagInput::new("playcount", "7"),
            TagInput::new("musicbrainz_trackid", "mbid-123"),
        ];
        let bin = vec![BinaryTagInput {
            key: "PRIV".into(),
            payload_id: 42,
            len: BlobLen::new(3).unwrap(),
        }];
        let (segments, _len) = super::build_id3v2_segments(&tags, &bin, &[]).unwrap();

        assert!(
            segments.iter().any(|s| matches!(
                s,
                Segment::BinaryTag {
                    payload_id: 42,
                    len,
                    ..
                } if len.get() == 3
            )),
            "opaque PRIV must stream as Segment::BinaryTag"
        );

        let inline: Vec<u8> = segments
            .iter()
            .flat_map(|s| match s {
                Segment::Inline(b) => b.clone(),
                _ => Vec::new(),
            })
            .collect();
        assert!(find_sub(&inline, b"POPM"), "POPM not rebuilt");
        assert!(find_sub(&inline, b"UFID"), "UFID not rebuilt");
        assert!(
            find_sub(&inline, b"http://musicbrainz.org"),
            "UFID owner missing"
        );
        assert!(!find_sub(&inline, b"rating"), "promoted key leaked as TXXX");
        assert!(
            !find_sub(&inline, b"musicbrainz_trackid"),
            "promoted key leaked as TXXX"
        );
    }

    fn inline_bytes(tags: &[TagInput]) -> Vec<u8> {
        let (segments, _len) = build_id3v2_segments(tags, &[], &[]).unwrap();
        segments
            .iter()
            .flat_map(|s| match s {
                Segment::Inline(b) => b.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// Each `(key, value)` in, then what the promoted frames and the text frames
    /// of the synthesized tag hold.
    fn assert_served(tags: &[(&str, &str)], promoted: &[(&str, &str)], text: &[(&str, &str)]) {
        let own = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        let inputs: Vec<TagInput> = tags.iter().map(|(k, v)| TagInput::new(k, v)).collect();
        let tag = inline_bytes(&inputs);
        assert_eq!(
            read_binary_tags(&tag).1,
            own(promoted),
            "promoted: {tags:?}"
        );
        assert_eq!(read_tags(&tag), own(text), "text: {tags:?}");
    }

    /// #774: a frame that holds one value takes the first that fits it, and every
    /// other value is served as a `TXXX` under its own key.
    #[test]
    fn values_a_promoted_frame_cannot_hold_are_served_as_txxx() {
        assert_served(
            &[
                ("musicbrainz_trackid", "first"),
                ("musicbrainz_trackid", "second"),
                ("playcount", "often"),
                ("playcount", "7"),
                ("playcount", "8"),
                ("rating", "5 stars"),
                ("rating", "200"),
                ("rating", "100"),
            ],
            &[
                ("rating", "200"),
                ("playcount", "7"),
                ("musicbrainz_trackid", "first"),
            ],
            &[
                ("musicbrainz_trackid", "second"),
                ("playcount", "often"),
                ("playcount", "8"),
                ("rating", "5 stars"),
                ("rating", "100"),
            ],
        );
        // One past the rating byte, and one past the four-byte counter.
        assert_served(
            &[("playcount", "4294967296"), ("rating", "256")],
            &[],
            &[("playcount", "4294967296"), ("rating", "256")],
        );
        assert_served(
            &[("playcount", "4294967296"), ("rating", "255")],
            &[("rating", "255")],
            &[("playcount", "4294967296")],
        );
        assert_served(
            &[("playcount", "4294967295"), ("rating", "255")],
            &[("rating", "255"), ("playcount", "4294967295")],
            &[],
        );
        // A counter with no rating to ride beside, and one `POPM` leaves out.
        assert_served(&[("playcount", "7")], &[], &[("playcount", "7")]);
        assert_served(
            &[("playcount", "0"), ("rating", "9")],
            &[("rating", "9")],
            &[("playcount", "0")],
        );
        // Another spelling is another key, as the store keeps it.
        assert_served(&[("RATING", "80")], &[], &[("RATING", "80")]);
    }

    /// Keys written to the same frame share it, the canonical key's values first,
    /// and each is scanned back under that key.
    #[test]
    fn keys_of_one_frame_share_it() {
        for (key, other, id) in [
            ("title", "TIT2", b"TIT2"),
            ("date", "TDRC", b"TDRC"),
            ("comment", "id3:COMM:XXX:", b"COMM"),
            ("comment", "id3:COMM:und:", b"COMM"),
            ("lyrics", "id3:USLT:XXX:", b"USLT"),
            ("musicbrainz_albumid", "MusicBrainz Album Id", b"TXXX"),
        ] {
            let tags = [(other, "two"), (key, "one")];
            assert_served(&tags, &[], &[(key, "one"), (key, "two")]);
            let tag = inline_bytes(&tags.map(|(k, v)| TagInput::new(k, v)));
            assert_eq!(tag.windows(4).filter(|w| w == id).count(), 1, "{other}");
        }
        // Another language or a descriptor is another frame.
        let apart = [
            ("comment", "one"),
            ("id3:COMM:eng:", "two"),
            ("id3:COMM:XXX:note", "three"),
        ];
        assert_served(&apart, &[], &apart);
    }

    /// A language that is not three characters. One too long for the field has no
    /// frame to go in, and is served as the custom tag its key names.
    #[test]
    fn a_language_of_another_length_is_kept() {
        for tags in [
            &[("id3:COMM:eng:x", "one"), ("id3:COMM:english:x", "two")][..],
            &[("comment", "one"), ("id3:COMM:XXXY:", "two")],
            &[("id3:USLT:en:", "one")],
            &[("id3:COMM:\u{e9}ng:", "one")],
            &[("id3:COMM:\u{4e2d}:", "one")],
        ] {
            assert_served(tags, &[], tags);
        }
    }

    /// Some taggers write NULs for the language. The store refuses a key with one.
    #[test]
    fn a_language_of_nuls_is_none() {
        use id3::TagLike;
        for (lang, comment, lyrics) in [
            ("\0\0\0", "comment", "lyrics"),
            ("   ", "comment", "lyrics"),
            ("en\0", "id3:COMM:en:", "id3:USLT:en:"),
        ] {
            let mut tag = id3::Tag::new();
            tag.add_frame(id3::frame::Comment {
                lang: lang.into(),
                description: String::new(),
                text: "one".into(),
            });
            tag.add_frame(id3::frame::Lyrics {
                lang: lang.into(),
                description: String::new(),
                text: "two".into(),
            });
            let mut buf = Vec::new();
            tag.write_to(&mut buf, id3::Version::Id3v24).unwrap();
            let read = read_tags(&buf);
            let want = [(comment, "one"), (lyrics, "two")];
            assert_eq!(
                read,
                want.map(|(k, v)| (k.to_string(), v.to_string())),
                "{lang:?}"
            );
        }
    }

    /// ID3 allows one `TXXX` per description and one `COMM` per language and
    /// descriptor, so several values share one frame.
    #[test]
    fn several_values_share_one_frame() {
        for (key, id) in [
            ("LABEL", b"TXXX"),
            ("musicbrainz_artistid", b"TXXX"),
            ("id3:TXXX:", b"TXXX"),
            ("comment", b"COMM"),
            ("id3:COMM:eng:note", b"COMM"),
            ("lyrics", b"USLT"),
            ("id3:USLT:deu:", b"USLT"),
            ("artist", b"TPE1"),
            ("TSSE", b"TSSE"),
        ] {
            let pairs = [(key, "one"), (key, "two")];
            assert_served(&pairs, &[], &pairs);
            let tag = inline_bytes(&pairs.map(|(k, v)| TagInput::new(k, v)));
            let frames = tag.windows(4).filter(|w| w == id).count();
            assert_eq!(frames, 1, "{key}");
        }
    }

    /// Stores scanned before the reader split `TXXX` and `COMM` text hold rows
    /// with the separator still inside; such a track could not be served.
    #[test]
    fn a_nul_in_a_value_separates_values() {
        assert_served(
            &[
                ("musicbrainz_artistid", "one\0two"),
                ("musicbrainz_trackid", "mbid\0"),
                ("title", "\0a\0\0b\0"),
            ],
            &[("musicbrainz_trackid", "mbid")],
            &[
                ("title", "a"),
                ("title", "b"),
                ("musicbrainz_artistid", "one"),
                ("musicbrainz_artistid", "two"),
            ],
        );
    }

    /// A MusicBrainz `UFID` is promoted whatever its identifier holds. Kept opaque,
    /// it would be served beside the one rebuilt from an edited row.
    #[test]
    fn a_musicbrainz_ufid_is_always_promoted() {
        let classify = |identifier: &[u8]| {
            let body = [MUSICBRAINZ_UFID_OWNER.as_bytes(), b"\0", identifier].concat();
            let (mut opaque, mut promoted) = (Vec::new(), Vec::new());
            classify_binary_frame(b"UFID", &body, &mut opaque, &mut promoted);
            assert!(opaque.is_empty());
            let rows = rows_of(promoted);
            assert!(rows.iter().all(|(k, _)| k == "musicbrainz_trackid"));
            rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>()
        };
        assert_eq!(classify(b"mbid"), ["mbid"]);
        assert_eq!(classify(b"mbid\0\0"), ["mbid"]);
        assert_eq!(classify(b"mb\0id"), ["mb", "id"]);
    }

    /// An empty language is written as `XXX`, so its key shares the frame of the one
    /// that says so, and a scan gives a NUL language that key.
    #[test]
    fn an_empty_language_shares_the_frame_it_is_written_as() {
        for (frame, default) in [("COMM", "comment"), ("USLT", "lyrics")] {
            let named = format!("id3:{frame}:XXX:note");
            assert_eq!(comm_like_key(frame, "\0\0\0", "note", default), named);
            assert_eq!(frame_key(&format!("id3:{frame}::note")), named);
            assert_eq!(frame_key(&named), named);
            let other = format!("id3:{frame}:eng:note");
            assert_eq!(frame_key(&other), other);
        }
    }

    /// A vocabulary key in two spellings is one field, so one frame, with the
    /// canonical spelling's value first.
    #[test]
    fn spellings_of_a_vocabulary_key_share_one_frame() {
        assert_served(
            &[("TITLE", "Other"), ("title", "Real")],
            &[],
            &[("title", "Real"), ("title", "Other")],
        );
    }

    /// A `TXXX` without a description has a key to be stored under, and comes back
    /// without one.
    #[test]
    fn an_undescribed_txxx_round_trips() {
        assert_served(&[("id3:TXXX:", "v")], &[], &[("id3:TXXX:", "v")]);
        let tag = inline_bytes(&[TagInput::new("id3:TXXX:", "v")]);
        assert!(find_sub(&tag, b"\x03\0v"), "empty description: {tag:?}");
    }

    /// A built-in frame's value comes before a `TXXX`'s under the same key,
    /// whichever stands first in the tag.
    #[test]
    fn built_in_frames_are_read_before_txxx() {
        let frame = |id: &[u8; 4], body: &[u8]| {
            let mut f = Vec::new();
            push_frame_header(&mut f, id, body.len()).unwrap();
            f.extend_from_slice(body);
            f
        };
        let frames = [
            frame(b"TXXX", b"\x03title\0Custom"),
            frame(b"TIT2", b"\x03Real"),
        ]
        .concat();
        let mut tag = b"ID3\x04\0\0".to_vec();
        tag.extend_from_slice(&syncsafe(u32::try_from(frames.len()).unwrap()));
        tag.extend(frames);
        let values: Vec<String> = read_tags(&tag).into_iter().map(|(_, v)| v).collect();
        assert_eq!(values, ["Real", "Custom"]);
    }

    #[test]
    fn build_id3v2_segments_checked_art_len_rejects_overflow() {
        // A hostile art data_len near u64::MAX must fail closed with TooLarge at
        // the checked add, not panic (debug) / wrap (release).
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
            build_id3v2_segments(&[], &[], &[mk(u64::MAX)]).err(),
            Some(FormatError::TooLarge)
        );
    }

    fn find_sub(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// `locate_audio` over a whole buffer, and the probe the scan runs through
    /// windows (a one-byte tail and a one-byte prefix, each widened on
    /// `NeedMore`), must agree: same accept/reject, same `Mp3Bounds`. Every
    /// `NeedMore` must also make progress without leaving the file. This pins the
    /// equivalence the #212 fuzz oracle relies on.
    fn assert_mp3_bounded_matches_full(data: &[u8]) {
        let len = data.len() as u64;
        let windowed = || -> Result<Mp3Bounds> {
            let mut tail_len = data.len().min(1);
            let trailer = loop {
                match locate_trailer(&data[data.len() - tail_len..], len)? {
                    Extent::Complete(t) => break t,
                    Extent::NeedMore { up_to } => {
                        assert!(up_to > tail_len as u64 && up_to <= len, "tail {up_to}");
                        tail_len = usize_from(up_to);
                    }
                }
            };
            let mut want = data.len().min(1);
            loop {
                match locate_audio_bounded(&data[..want], len, &trailer)? {
                    Extent::Complete(b) => return Ok(b),
                    Extent::NeedMore { up_to } => {
                        assert!(up_to > want as u64 && up_to <= len, "prefix {up_to}");
                        want = usize_from(up_to);
                    }
                }
            }
        };
        match (locate_audio(data), windowed()) {
            (Ok(full), Ok(bounded)) => assert_eq!(full, bounded),
            (Err(_), Err(_)) => {}
            (full, bounded) => {
                panic!("mp3 bounded/full divergence: full={full:?} bounded={bounded:?}")
            }
        }
    }

    #[test]
    fn mp3_bounded_matches_full_across_multi_tag_layouts() {
        use crate::fuzz_check::fixtures::{
            MP3_FIXTURE_AUDIO, id3v1_trailer, id3v24_text_tag, mp3_with_front_and_back_tags,
            mp3_with_leading_tag_run, with_id3v24_footer,
        };
        assert_mp3_bounded_matches_full(&mp3_with_leading_tag_run());
        assert_mp3_bounded_matches_full(&mp3_with_front_and_back_tags());
        let mut id3v1_first = MP3_FIXTURE_AUDIO.to_vec();
        id3v1_first.extend(id3v1_trailer());
        id3v1_first.extend(with_id3v24_footer(&id3v24_text_tag(&[("title", "x")])));
        assert_mp3_bounded_matches_full(&id3v1_first);
        let mut lying = id3v24_text_tag(&[("title", "x")]);
        lying[9] = 0x7F; // declares more than the file holds
        lying.extend_from_slice(MP3_FIXTURE_AUDIO);
        assert_mp3_bounded_matches_full(&lying);
    }

    /// `id3v2_tags` lists every ID3v2 tag's extent in file order: the prepended
    /// run, then the appended tags, with an ID3v1 trailer in their midst left out.
    #[test]
    fn bounds_list_every_id3v2_tag_in_file_order() {
        use crate::fuzz_check::fixtures::{
            MP3_FIXTURE_AUDIO, id3v1_trailer, id3v24_text_tag, with_id3v24_footer,
        };
        let front = id3v24_text_tag(&[("title", "a")]);
        let second = with_id3v24_footer(&id3v24_text_tag(&[("title", "bb")]));
        let back = with_id3v24_footer(&id3v24_text_tag(&[("title", "ccc")]));
        let last = with_id3v24_footer(&id3v24_text_tag(&[("title", "dddd")]));
        let mut file = front.clone();
        file.extend(&second);
        file.extend_from_slice(MP3_FIXTURE_AUDIO);
        file.extend(&back);
        file.extend(id3v1_trailer());
        file.extend(&last);

        let b = locate_audio(&file).unwrap();
        let span = |start: usize, len: usize| start as u64..(start + len) as u64;
        let audio_start = front.len() + second.len();
        let back_start = audio_start + MP3_FIXTURE_AUDIO.len();
        let last_start = back_start + back.len() + 128;
        assert_eq!(
            b.id3v2_tags,
            vec![
                span(0, front.len()),
                span(front.len(), second.len()),
                span(back_start, back.len()),
                span(last_start, last.len()),
            ]
        );
        assert_eq!(
            (b.audio_offset, b.audio_length),
            (audio_start as u64, MP3_FIXTURE_AUDIO.len() as u64)
        );
    }

    /// A prepended tag that declares more than the file holds is `Malformed`,
    /// wherever in the run it sits. A window that merely stops short of its
    /// declared end, in a file long enough to hold it, widens instead.
    #[test]
    fn a_prepended_tag_past_the_end_of_the_file_is_malformed() {
        use crate::fuzz_check::fixtures::{MP3_FIXTURE_AUDIO, id3v24_text_tag};
        let mut file = id3v24_text_tag(&[("title", "a")]);
        let first = file.len();
        file.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x01\x00"); // a 128-byte body
        file.extend_from_slice(MP3_FIXTURE_AUDIO);
        assert_eq!(locate_audio(&file), Err(FormatError::Malformed));

        let window = &file[..first + 10];
        let declared_end = (first + 10 + 128) as u64;
        assert_eq!(
            locate_audio_bounded(window, declared_end - 1, &no_trailer()),
            Err(FormatError::Malformed)
        );
        for file_len in [declared_end, declared_end + 1000] {
            match locate_audio_bounded(window, file_len, &no_trailer()).unwrap() {
                Extent::NeedMore { up_to } => assert_eq!(up_to, declared_end),
                other @ Extent::Complete(_) => panic!("expected NeedMore, got {other:?}"),
            }
        }
    }

    #[test]
    fn locate_audio_rejects_high_bit_size_byte() {
        // Malformed synchsafe size (last byte 0x80) that masks to body=0, with a valid
        // frame sync at offset 10. Must reject rather than serve audio from offset 10.
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3");
        data.extend_from_slice(&[0x04, 0x00, 0x00]); // major, rev, flags
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x80]); // high bit set -> malformed
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]); // valid sync at offset 10
        assert_eq!(locate_audio(&data), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_steps_over_an_unsupported_major_version() {
        // A version we cannot parse still declares its own length, and the spec
        // says to ignore such a tag — so the audio behind it is located rather
        // than the file rejected. Its frames stay unparsed (`id3v2_alloc_safe`).
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3");
        data.extend_from_slice(&[0x05, 0x00, 0x00]); // major 5 (unsupported)
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        let bounds = locate_audio(&data).expect("the tag is skippable");
        assert_eq!(bounds.audio_offset, 10);
        assert!(!id3v2_alloc_safe(&data), "frames are not walked");
        assert!(read_tags(&data).is_empty());
    }

    #[test]
    fn locate_audio_rejects_a_version_byte_of_ff() {
        // $FF is excluded by the spec's own detection pattern: these bytes are
        // not an ID3v2 header, so there is no length here to step over.
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3");
        data.extend_from_slice(&[0xFF, 0x00, 0x00]);
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        assert_eq!(locate_audio(&data), Err(FormatError::Malformed));
    }

    #[test]
    fn locate_audio_bounded_rejects_high_bit_size_byte() {
        let mut data = Vec::new();
        data.extend_from_slice(b"ID3");
        data.extend_from_slice(&[0x04, 0x00, 0x00]);
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x80]);
        data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        let file_len = data.len() as u64;
        assert_eq!(
            locate_audio_bounded(&data, file_len, &no_trailer()),
            Err(FormatError::Malformed)
        );
    }

    #[test]
    fn mp3_bounded_matches_full_on_whole_buffer() {
        // Plain ID3v2.4 + frame sync (no trailer, < 128 bytes -> tail None).
        assert_mp3_bounded_matches_full(&crate::fuzz_check::fixtures::mp3());
        // Carries a GEOB frame; longer file.
        assert_mp3_bounded_matches_full(&crate::fuzz_check::fixtures::mp3_with_binary_frame());

        // A >=128-byte MP3 with a trailing ID3v1 "TAG" block, so the tail-strip
        // path is exercised and the tail argument is Some.
        let mut with_trailer = crate::fuzz_check::fixtures::mp3();
        with_trailer.resize(200, 0x00);
        with_trailer.extend_from_slice(b"TAG");
        with_trailer.resize(with_trailer.len() + 125, 0x00); // pad ID3v1 to 128 bytes
        assert_mp3_bounded_matches_full(&with_trailer);
    }
}
