//! Which of an MP3's ID3v2 tags wins when it carries more than one (#767, #768).
//!
//! The tags are merged in file order. Each tag after the first either updates
//! the merge or replaces it, as the document for that tag's own version says:
//!
//! - ID3v2.3.0 §4.19
//!   (<https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.3.0.html>):
//!   "Every tag that is picked up after the initial/first tag is to be
//!   considered as an update of the previous one." v2.3 has no update flag; its
//!   extended header defines only a CRC flag (§3.2). The ID3v2.2 document
//!   (<https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.2.html>) says
//!   nothing about several tags, so a v2.2 tag follows the rule of v2.3, its
//!   successor.
//! - ID3v2.4.0 structure §5
//!   (<https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.4.0-structure.html>):
//!   "For every new tag that is found, the old tag should be discarded unless
//!   the update flag in the extended header (section 3.2) is set." §3.2 defines
//!   the flag: "If this flag is set, the present tag is an update of a tag found
//!   earlier in the present file or stream. If frames defined as unique are
//!   found in the present tag, they are to override any corresponding ones found
//!   in the earlier tag."
//!
//! Which frames are unique, and by what, each frames document sets out frame by
//! frame: §4 of the v2.3 document, and the v2.4 frames document
//! (<https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.4.0-frames.html>).
//!
//! "Earlier" is file order: §5's search finds appended tags scanning backwards,
//! but §3.2 speaks of a tag "earlier in the present file or stream", and in a
//! stream, the case both documents' rules were written for, tags arrive in file
//! order. The v2.4 document does not address several prepended tags back to
//! back; merging such a run in file order is musefs's reading.

use std::collections::HashSet;
use std::ops::Range;

use super::{
    Mp3Bounds, TextFrame, binary_frames, id3v2_alloc_safe, parse_tag, pictures_of, rows_of,
    text_frames,
};
use crate::id3v2;
use crate::input::{EmbeddedBinaryTag, EmbeddedPicture};

/// What the scan ingests from an MP3's ID3v2 tags, merged across all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mp3Metadata {
    /// Text tags, including the `POPM` and MusicBrainz `UFID` promotions.
    pub tags: Vec<(String, String)>,
    pub pictures: Vec<EmbeddedPicture>,
    pub binary_tags: Vec<EmbeddedBinaryTag>,
}

/// Read every ID3v2 tag `bounds` located, and merge them in file order.
///
/// `front` holds the file from offset 0, and `tail` the last `tail.len()` bytes
/// of a file `file_len` long; one buffer may serve as both. Each tag is read out
/// of whichever holds it whole, sliced to exactly its own extent so the parser
/// cannot reach past its end. A tag neither holds whole is skipped.
///
/// - A v2.2 or v2.3 tag, or a v2.4 tag with the update flag, overrides only its
///   unique frames (see `Merge::update_with`).
/// - A v2.4 tag without the update flag replaces everything merged before it.
/// - A tag that cannot be read replaces nothing: discarding tags that could be
///   read for one that cannot would lose metadata the file does carry. One the
///   allocation guard refuses contributes nothing either. One with a frame that
///   will not decode still gives its binary frames, as an update.
///
/// Only the later tag's own version decides between the first two, so a v2.3 tag
/// updates a v2.4 tag before it, and an unflagged v2.4 tag replaces a v2.3 one.
/// The first tag readable starts the merge either way.
pub fn read_metadata(front: &[u8], tail: &[u8], file_len: u64, bounds: &Mp3Bounds) -> Mp3Metadata {
    let tail_start = file_len.saturating_sub(tail.len() as u64);
    let mut merged = Merge::default();
    for extent in &bounds.id3v2_tags {
        let Some(tag) = within(front, 0, extent).or_else(|| within(tail, tail_start, extent))
        else {
            continue;
        };
        if !id3v2_alloc_safe(tag) {
            continue;
        }
        let parsed = parse_tag(tag);
        let (binary_tags, mut text) = binary_frames(tag);
        text.extend(parsed.iter().flat_map(text_frames));
        let contents = Merge {
            text,
            pictures: parsed.iter().flat_map(pictures_of).collect(),
            binary_tags,
        };
        // A tag that did not decode lacks its text and pictures: what is merged so
        // far must outlive it.
        if updates_earlier(tag) || parsed.is_none() {
            merged.update_with(contents, tag[3]);
        } else {
            merged = contents;
        }
    }
    merged.into_metadata()
}

/// Merge the run of ID3v2 tags at the front of `data`, which a WAV carries (#809),
/// as [`read_metadata`] does an MP3's. A WAV has an `id3 ` chunk to serve all of it
/// from, binary frames included.
pub fn read_leading(data: &[u8]) -> Mp3Metadata {
    let bounds = Mp3Bounds {
        audio_offset: 0,
        audio_length: 0,
        id3v2_tags: super::prepended_extents(data),
    };
    read_metadata(data, &[], data.len() as u64, &bounds)
}

/// Merge the run of ID3v2 tags at the front of `data`, which another container
/// carries: a FLAC's leading run (#773), or an Ogg file's (#809). The rules are
/// [`read_metadata`]'s.
///
/// Text and pictures only. `binary_tags` is empty and nothing is promoted into
/// `tags`: neither format takes either from an ID3 tag. A tag that cannot be read is
/// therefore skipped whole.
pub fn read_leading_text(data: &[u8]) -> Mp3Metadata {
    let mut merged = Merge::default();
    for extent in super::prepended_extents(data) {
        let Some(tag) = within(data, 0, &extent) else {
            continue;
        };
        if let Some(parsed) = parse_tag(tag) {
            let contents = Merge {
                text: text_frames(&parsed),
                pictures: pictures_of(&parsed),
                binary_tags: Vec::new(),
            };
            if updates_earlier(tag) {
                merged.update_with(contents, tag[3]);
            } else {
                merged = contents;
            }
        }
    }
    merged.into_metadata()
}

/// Does `tag` update the tags found before it, rather than discard them? A v2.2
/// or v2.3 tag always does (ID3v2.3.0 §4.19); a v2.4 tag only with the update
/// flag (ID3v2.4.0 structure §5). `tag` has passed the allocation guard, so its
/// major version is 2, 3 or 4.
fn updates_earlier(tag: &[u8]) -> bool {
    matches!(tag[3], 2 | 3) || id3v2::is_update(tag)
}

/// The file's bytes in `extent`, out of a buffer holding the file from `start`.
fn within<'a>(buf: &'a [u8], start: u64, extent: &Range<u64>) -> Option<&'a [u8]> {
    let from = usize::try_from(extent.start.checked_sub(start)?).ok()?;
    let to = usize::try_from(extent.end.checked_sub(start)?).ok()?;
    buf.get(from..to)
}

/// One tag's contents, or several merged. Text stays in frames until the end: a
/// frame replaces its own kind, while two kinds may give rows of one key (a `POPM`
/// and a `TXXX` can both be `rating`) and a blank frame gives none.
#[derive(Default)]
struct Merge {
    text: Vec<TextFrame>,
    pictures: Vec<EmbeddedPicture>,
    binary_tags: Vec<EmbeddedBinaryTag>,
}

impl Merge {
    fn into_metadata(self) -> Mp3Metadata {
        Mp3Metadata {
            tags: rows_of(self.text),
            pictures: self.pictures,
            binary_tags: self.binary_tags,
        }
    }

    /// Fold in `later`, the contents of a tag of major version `version` that
    /// updates the tags before it. Each of its frames overrides the corresponding
    /// frames merged so far, where "corresponding" follows the frames documents,
    /// which v2.3 and v2.4 state alike for all but the binary frames
    /// [`unique_by`] singles out, at the grain the store keeps:
    ///
    /// - a text frame by its id, one "of its kind"; one `TXXX` "with the same
    ///   description", one `COMM`/`USLT` "with the same language and content
    ///   descriptor", compared case-insensitively. A blank frame overrides as any
    ///   other does;
    /// - a `POPM` whole, rating and play count, and a MusicBrainz `UFID`;
    /// - an `APIC` by description, "only one with the same content descriptor";
    /// - binary frames by key and [`unique_by`].
    ///
    /// Everything `later` does not override stays.
    fn update_with(&mut self, later: Self, version: u8) {
        let replaced: HashSet<&(String, String)> = later.text.iter().map(|f| &f.identity).collect();
        self.text.retain(|f| !replaced.contains(&f.identity));
        self.text.extend(later.text);

        let replaced: HashSet<&str> = later
            .pictures
            .iter()
            .map(|p| p.description.as_str())
            .collect();
        self.pictures
            .retain(|p| !replaced.contains(p.description.as_str()));
        self.pictures.extend(later.pictures);

        let replaced: HashSet<(&str, &[u8])> = later
            .binary_tags
            .iter()
            .map(|b| (b.key.as_str(), unique_by(b, version)))
            .collect();
        self.binary_tags
            .retain(|b| !replaced.contains(&(b.key.as_str(), unique_by(b, version))));
        self.binary_tags.extend(later.binary_tags);
    }
}

/// The part of a binary frame that, with its key, an update tag of major version
/// `version` may carry once: a later frame overrides an earlier one when both
/// match. Empty for a frame unique by key alone. Frames are kept byte-exact; the
/// uniqueness rules quoted are the frames documents'. Only v2.3 and v2.4 tags have
/// their binary frames extracted.
fn unique_by(frame: &EmbeddedBinaryTag, version: u8) -> &[u8] {
    match frame.key.as_str() {
        // "There may only be one ... frame in each tag." IPLS, RVAD and EQUA are
        // v2.3's alone: the v2.4 frames document does not define them.
        "MCDI" | "ETCO" | "MLLT" | "SYTC" | "RVRB" | "PCNT" | "RBUF" | "POSS" | "OWNE" | "SEEK"
        | "ASPI" | "IPLS" | "RVAD" | "EQUA" => &[],
        // v2.3: "There may only be one "USER" frame in a tag." v2.4 allows one
        // "with the same 'Language'", a descriptor left to the catch-all below.
        "USER" if version == 3 => &[],
        // "Only one with the same 'Owner identifier'" (UFID, AENC), "only one
        // with the same identification string" (RVA2, EQU2): a NUL-terminated
        // first field.
        "UFID" | "AENC" | "RVA2" | "EQU2" => first_field(&frame.payload),
        // "There may only be one URL link frame of its kind in an tag, except
        // when stated otherwise": WXXX is one per description, and WCOM and WOAR
        // may repeat, "but not with the same content".
        "WXXX" | "WCOM" | "WOAR" => &frame.payload,
        id if id.starts_with('W') => &[],
        // Unique by their whole contents (PRIV, LINK, COMR, SIGN), or by a
        // descriptor musefs does not decode (GEOB, SYLT, USER, ENCR, GRID): an
        // identical frame is the one duplicate recognised.
        _ => &frame.payload,
    }
}

/// A frame body's first field, up to its NUL terminator.
fn first_field(body: &[u8]) -> &[u8] {
    body.split(|&b| b == 0).next().unwrap_or(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ss(n: usize) -> [u8; 4] {
        let n = u32::try_from(n).unwrap();
        [
            ((n >> 21) & 0x7F) as u8,
            ((n >> 14) & 0x7F) as u8,
            ((n >> 7) & 0x7F) as u8,
            (n & 0x7F) as u8,
        ]
    }

    /// A v2.4 tag of `frames`, with an extended header carrying the update flag
    /// (structure §3.2) when `update`.
    fn tag(frames: &[(&[u8; 4], Vec<u8>)], update: bool) -> Vec<u8> {
        let mut body = Vec::new();
        if update {
            body.extend_from_slice(&[0, 0, 0, 6, 0x01, 0x40]);
        }
        for (id, frame) in frames {
            body.extend_from_slice(*id);
            body.extend_from_slice(&ss(frame.len()));
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(frame);
        }
        let mut out = vec![b'I', b'D', b'3', 4, 0, if update { 0x40 } else { 0 }];
        out.extend_from_slice(&ss(body.len()));
        out.extend(body);
        out
    }

    fn text(value: &str) -> Vec<u8> {
        let mut v = vec![3];
        v.extend_from_slice(value.as_bytes());
        v
    }

    fn txxx(description: &str, value: &str) -> Vec<u8> {
        let mut v = text(description);
        v.push(0);
        v.extend_from_slice(value.as_bytes());
        v
    }

    fn apic(picture_type: u8, description: &str, data: &[u8]) -> Vec<u8> {
        let mut v = b"\0image/png\0".to_vec();
        v.push(picture_type);
        v.extend_from_slice(description.as_bytes());
        v.push(0);
        v.extend_from_slice(data);
        v
    }

    /// A v2.3 tag of `frames`: plain 32-bit frame sizes, and no extended header.
    fn tag_v23(frames: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, frame) in frames {
            body.extend_from_slice(*id);
            body.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_be_bytes());
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(frame);
        }
        let mut out = vec![b'I', b'D', b'3', 3, 0, 0];
        out.extend_from_slice(&ss(body.len()));
        out.extend(body);
        out
    }

    /// A v2.2 tag of `frames`: three-character ids and 24-bit frame sizes.
    fn tag_v22(frames: &[(&[u8; 3], Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, frame) in frames {
            body.extend_from_slice(*id);
            body.extend_from_slice(&u32::try_from(frame.len()).unwrap().to_be_bytes()[1..]);
            body.extend_from_slice(frame);
        }
        let mut out = vec![b'I', b'D', b'3', 2, 0, 0];
        out.extend_from_slice(&ss(body.len()));
        out.extend(body);
        out
    }

    /// A text frame body in ISO-8859-1, the encoding every version defines.
    fn latin1(value: &str) -> Vec<u8> {
        let mut v = vec![0];
        v.extend_from_slice(value.as_bytes());
        v
    }

    fn txxx_latin1(description: &str, value: &str) -> Vec<u8> {
        let mut v = latin1(description);
        v.push(0);
        v.extend_from_slice(value.as_bytes());
        v
    }

    /// A `USER` (terms of use) frame body: encoding, language, text.
    fn user(lang: &[u8; 3], text: &str) -> Vec<u8> {
        let mut v = vec![0];
        v.extend_from_slice(lang);
        v.extend_from_slice(text.as_bytes());
        v
    }

    fn binary_of(m: &Mp3Metadata) -> Vec<(&str, &[u8])> {
        m.binary_tags
            .iter()
            .map(|b| (b.key.as_str(), b.payload.as_slice()))
            .collect()
    }

    /// Merge `tags`, laid end to end as a file's prepended run.
    fn merge(tags: &[Vec<u8>]) -> Mp3Metadata {
        let mut file = Vec::new();
        let mut extents = Vec::new();
        for t in tags {
            extents.push(file.len() as u64..(file.len() + t.len()) as u64);
            file.extend_from_slice(t);
        }
        let bounds = Mp3Bounds {
            audio_offset: file.len() as u64,
            audio_length: 0,
            id3v2_tags: extents,
        };
        read_metadata(&file, &[], file.len() as u64, &bounds)
    }

    fn sorted(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v: Vec<_> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        v.sort();
        v
    }

    fn tags_of(m: &Mp3Metadata) -> Vec<(String, String)> {
        let mut v = m.tags.clone();
        v.sort();
        v
    }

    #[test]
    fn a_later_tag_replaces_everything_before_it() {
        let m = merge(&[
            tag(
                &[
                    (b"TIT2", text("One")),
                    (b"TPE1", text("Artist")),
                    (b"APIC", apic(3, "cover", b"one")),
                    (b"PRIV", b"owner\0one".to_vec()),
                ],
                false,
            ),
            tag(&[(b"TIT2", text("Two"))], false),
        ]);
        assert_eq!(tags_of(&m), sorted(&[("title", "Two")]));
        assert!(m.pictures.is_empty(), "{:?}", m.pictures);
        assert!(m.binary_tags.is_empty(), "{:?}", m.binary_tags);
    }

    #[test]
    fn an_update_overrides_only_the_text_keys_it_carries() {
        let m = merge(&[
            tag(
                &[
                    (b"TIT2", text("One")),
                    (b"TPE1", text("Artist")),
                    (b"TXXX", txxx("Flavour", "calm")),
                ],
                false,
            ),
            tag(
                &[(b"TIT2", text("Two")), (b"TXXX", txxx("FLAVOUR", "loud"))],
                true,
            ),
        ]);
        assert_eq!(
            tags_of(&m),
            sorted(&[("FLAVOUR", "loud"), ("artist", "Artist"), ("title", "Two")])
        );
    }

    #[test]
    fn an_update_popm_overrides_rating_and_playcount_together() {
        let m = merge(&[
            tag(&[(b"POPM", vec![0, 10, 0, 0, 0, 5])], false),
            tag(&[(b"POPM", vec![0, 20])], true),
        ]);
        assert_eq!(tags_of(&m), sorted(&[("rating", "20")]));
    }

    #[test]
    fn an_update_picture_overrides_the_picture_with_its_description() {
        let m = merge(&[
            tag(
                &[
                    (b"APIC", apic(3, "front", b"old front")),
                    (b"APIC", apic(4, "back", b"old back")),
                ],
                false,
            ),
            tag(&[(b"APIC", apic(3, "front", b"new front"))], true),
        ]);
        let got: Vec<(&str, &[u8])> = m
            .pictures
            .iter()
            .map(|p| (p.description.as_str(), p.data.as_slice()))
            .collect();
        assert_eq!(
            got,
            vec![("back", &b"old back"[..]), ("front", &b"new front"[..])]
        );
    }

    #[test]
    fn update_binary_frames_override_by_their_uniqueness_rule() {
        let m = merge(&[
            tag(
                &[
                    (b"MCDI", b"old toc".to_vec()),
                    (b"UFID", b"one.example\0old".to_vec()),
                    (b"UFID", b"two.example\0kept".to_vec()),
                    (b"WOAF", b"http://old".to_vec()),
                    (b"WCOM", b"http://shop-one".to_vec()),
                    (b"PRIV", b"owner\0same".to_vec()),
                    (b"GEOB", b"\0mime\0file\0desc\0old".to_vec()),
                ],
                false,
            ),
            tag(
                &[
                    (b"MCDI", b"new toc".to_vec()),
                    (b"UFID", b"one.example\0new".to_vec()),
                    (b"WOAF", b"http://new".to_vec()),
                    (b"WCOM", b"http://shop-two".to_vec()),
                    (b"PRIV", b"owner\0same".to_vec()),
                    (b"GEOB", b"\0mime\0file\0desc\0new".to_vec()),
                ],
                true,
            ),
        ]);
        let got: Vec<(&str, &[u8])> = m
            .binary_tags
            .iter()
            .map(|b| (b.key.as_str(), b.payload.as_slice()))
            .collect();
        assert_eq!(
            got,
            vec![
                // Kept from the earlier tag: nothing in the update corresponds.
                ("UFID", &b"two.example\0kept"[..]),
                ("WCOM", b"http://shop-one"),
                ("GEOB", b"\0mime\0file\0desc\0old"),
                // The update's own frames. Its PRIV is identical to the earlier
                // one, which it therefore replaces rather than repeats.
                ("MCDI", b"new toc"),
                ("UFID", b"one.example\0new"),
                ("WOAF", b"http://new"),
                ("WCOM", b"http://shop-two"),
                ("PRIV", b"owner\0same"),
                ("GEOB", b"\0mime\0file\0desc\0new"),
            ]
        );
    }

    #[test]
    fn a_later_v2_3_tag_updates_rather_than_replaces() {
        let m = merge(&[
            tag_v23(&[
                (b"TIT2", latin1("One")),
                (b"TPE1", latin1("Artist")),
                (b"TXXX", txxx_latin1("Flavour", "calm")),
                (b"APIC", apic(3, "front", b"old front")),
                (b"APIC", apic(4, "back", b"old back")),
                (b"PRIV", b"owner\0one".to_vec()),
            ]),
            tag_v23(&[
                (b"TIT2", latin1("Two")),
                (b"TXXX", txxx_latin1("FLAVOUR", "loud")),
                (b"APIC", apic(3, "front", b"new front")),
                (b"PRIV", b"owner\0two".to_vec()),
            ]),
        ]);
        assert_eq!(
            tags_of(&m),
            sorted(&[("FLAVOUR", "loud"), ("artist", "Artist"), ("title", "Two")])
        );
        let pictures: Vec<(&str, &[u8])> = m
            .pictures
            .iter()
            .map(|p| (p.description.as_str(), p.data.as_slice()))
            .collect();
        assert_eq!(
            pictures,
            vec![("back", &b"old back"[..]), ("front", &b"new front"[..])]
        );
        assert_eq!(
            binary_of(&m),
            vec![("PRIV", &b"owner\0one"[..]), ("PRIV", b"owner\0two")]
        );
    }

    #[test]
    fn a_later_v2_2_tag_updates_rather_than_replaces() {
        let m = merge(&[
            tag_v22(&[(b"TT2", latin1("One")), (b"TP1", latin1("Artist"))]),
            tag_v22(&[(b"TT2", latin1("Two"))]),
        ]);
        assert_eq!(
            tags_of(&m),
            sorted(&[("artist", "Artist"), ("title", "Two")])
        );
    }

    #[test]
    fn the_later_tags_own_version_decides_between_update_and_replace() {
        let older = || tag_v23(&[(b"TIT2", latin1("One")), (b"TPE1", latin1("Artist"))]);
        let newer = || tag(&[(b"TIT2", text("One")), (b"TPE1", text("Artist"))], false);
        // A v2.4 tag without the flag discards a v2.3 tag before it (v2.4 §5).
        let m = merge(&[older(), tag(&[(b"TIT2", text("Two"))], false)]);
        assert_eq!(tags_of(&m), sorted(&[("title", "Two")]));
        // A flagged one updates it.
        let m = merge(&[older(), tag(&[(b"TIT2", text("Two"))], true)]);
        assert_eq!(
            tags_of(&m),
            sorted(&[("artist", "Artist"), ("title", "Two")])
        );
        // A v2.3 tag updates a v2.4 tag before it (v2.3 §4.19), and so does v2.2.
        let m = merge(&[newer(), tag_v23(&[(b"TIT2", latin1("Two"))])]);
        assert_eq!(
            tags_of(&m),
            sorted(&[("artist", "Artist"), ("title", "Two")])
        );
        let m = merge(&[newer(), tag_v22(&[(b"TT2", latin1("Two"))])]);
        assert_eq!(
            tags_of(&m),
            sorted(&[("artist", "Artist"), ("title", "Two")])
        );
        // What matters is the tag's version, not the run's: a v2.4 tag without the
        // flag, after a v2.3 update, still replaces the lot.
        let m = merge(&[
            newer(),
            tag_v23(&[(b"TCON", latin1("Genre"))]),
            tag(&[(b"TIT2", text("Three"))], false),
        ]);
        assert_eq!(tags_of(&m), sorted(&[("title", "Three")]));
    }

    #[test]
    fn a_v2_3_update_overrides_the_frames_v2_3_allows_once_per_tag() {
        let m = merge(&[
            tag_v23(&[
                (b"IPLS", latin1("old people")),
                (b"RVAD", b"old volume".to_vec()),
                (b"EQUA", b"old curve".to_vec()),
                (b"USER", user(b"eng", "old terms")),
                (b"PRIV", b"owner\0kept".to_vec()),
            ]),
            tag_v23(&[
                (b"IPLS", latin1("new people")),
                (b"RVAD", b"new volume".to_vec()),
                (b"EQUA", b"new curve".to_vec()),
                (b"USER", user(b"fra", "new terms")),
            ]),
        ]);
        assert_eq!(
            binary_of(&m),
            vec![
                ("PRIV", &b"owner\0kept"[..]),
                ("IPLS", b"\0new people"),
                ("RVAD", b"new volume"),
                ("EQUA", b"new curve"),
                ("USER", b"\0franew terms"),
            ]
        );
    }

    #[test]
    fn a_v2_4_update_keeps_a_user_frame_in_another_language() {
        // v2.4 allows one USER per language, v2.3 one per tag; and the frames
        // only v2.3 defines keep v2.3's rule in whichever tag they turn up.
        let m = merge(&[
            tag(
                &[
                    (b"USER", user(b"eng", "english terms")),
                    (b"RVAD", b"old volume".to_vec()),
                ],
                false,
            ),
            tag(
                &[
                    (b"USER", user(b"fra", "french terms")),
                    (b"RVAD", b"new volume".to_vec()),
                ],
                true,
            ),
        ]);
        assert_eq!(
            binary_of(&m),
            vec![
                ("USER", &b"\0engenglish terms"[..]),
                ("USER", b"\0frafrench terms"),
                ("RVAD", b"new volume"),
            ]
        );
    }

    #[test]
    fn a_tag_that_cannot_be_read_replaces_nothing() {
        let mut unreadable = tag(&[(b"TIT2", text("Two"))], false);
        unreadable[5] = 0x80; // unsynchronisation: the guard refuses the tag
        let m = merge(&[tag(&[(b"TIT2", text("One"))], false), unreadable]);
        assert_eq!(tags_of(&m), sorted(&[("title", "One")]));
    }

    #[test]
    fn each_tag_is_read_from_whichever_buffer_holds_it_whole() {
        let front_tag = tag(&[(b"TIT2", text("Front"))], false);
        let back_tag = tag(&[(b"TPE1", text("Back"))], true);
        let mut file = front_tag.clone();
        file.extend_from_slice(&[0xFF, 0xFB]);
        let back_start = file.len();
        file.extend_from_slice(&back_tag);
        let len = file.len() as u64;
        let bounds = Mp3Bounds {
            audio_offset: front_tag.len() as u64,
            audio_length: 2,
            id3v2_tags: vec![0..front_tag.len() as u64, back_start as u64..len],
        };
        let front = &file[..front_tag.len()];
        let m = read_metadata(front, &file[back_start..], len, &bounds);
        assert_eq!(
            tags_of(&m),
            sorted(&[("artist", "Back"), ("title", "Front")])
        );
        // A tail one byte short of the appended tag holds it nowhere whole: it is
        // skipped rather than read from a partial slice.
        let m = read_metadata(front, &file[back_start + 1..], len, &bounds);
        assert_eq!(tags_of(&m), sorted(&[("title", "Front")]));
    }

    #[test]
    fn the_update_flag_is_extended_header_flag_b_of_a_v2_4_tag() {
        let update = tag(&[(b"TIT2", text("x"))], true);
        assert!(id3v2::is_update(&update));
        let not_update = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut t = update.clone();
            f(&mut t);
            assert!(!id3v2::is_update(&t), "{t:02x?}");
        };
        not_update(&|t| t[15] = 0x00); // an extended header, flag b clear
        not_update(&|t| t[15] = 0x20); // only flag c, the CRC
        not_update(&|t| t[14] = 2); // not v2.4's single flag byte
        not_update(&|t| t[3] = 3); // v2.3 has no update flag
        not_update(&|t| t[5] = 0); // the header declares no extended header
        assert!(!id3v2::is_update(&tag(&[(b"TIT2", text("x"))], false)));
    }

    #[test]
    fn the_guard_reads_a_well_formed_v2_4_extended_header_and_nothing_else() {
        let update = tag(&[(b"PRIV", b"o\0data".to_vec())], true);
        assert!(id3v2_alloc_safe(&update));
        // The frames behind the extended header are the ones walked and ingested.
        let (opaque, _) = binary_frames(&update);
        let got: Vec<(&str, &[u8])> = opaque
            .iter()
            .map(|b| (b.key.as_str(), b.payload.as_slice()))
            .collect();
        assert_eq!(got, vec![("PRIV", &b"o\0data"[..])]);
        // An extended header filling the whole tag body is well-formed too.
        assert!(id3v2_alloc_safe(&tag(&[], true)));

        let refused = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut t = update.clone();
            f(&mut t);
            assert!(!id3v2_alloc_safe(&t), "{t:02x?}");
        };
        refused(&|t| t[3] = 3); // v2.3 lays its extended header out differently
        refused(&|t| t[13] |= 0x80); // an extended-header size byte, high bit set
        refused(&|t| t[14] = 2); // not v2.4's single flag byte
        refused(&|t| t[13] = 5); // shorter than its own fixed part
        refused(&|t| t[13] = 0x7F); // longer than the tag body
        refused(&|t| t[20] = 0x7F); // the frame behind it claims more than the body
    }

    /// A rating in a `TXXX` says nothing of the play count, which only a `POPM`
    /// carries, so an earlier play count stays in an MP3 and ahead of a FLAC.
    #[test]
    fn an_update_txxx_rating_leaves_the_play_count() {
        let update = tag_v23(&[(b"TXXX", txxx_latin1("rating", "5 stars"))]);
        let counted = tag(&[(b"TXXX", txxx("playcount", "7"))], false);
        let expected = sorted(&[("playcount", "7"), ("rating", "5 stars")]);
        let run = [counted, update.clone()];
        assert_eq!(tags_of(&merge(&run)), expected);
        assert_eq!(tags_of(&read_leading_text(&run.concat())), expected);

        // The `POPM` keeps its own rating too: a `TXXX` is another frame.
        let popm = tag(&[(b"POPM", vec![0, 10, 0, 0, 0, 7])], false);
        assert_eq!(
            merge(&[popm, update]).tags,
            [("rating", "10"), ("playcount", "7"), ("rating", "5 stars")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    /// One `UFID` "with the same 'Owner identifier'", so a later MusicBrainz one
    /// replaces an earlier, with a NUL in either identifier or neither.
    #[test]
    fn an_update_musicbrainz_ufid_overrides_the_earlier_one() {
        let ufid = |id: &[u8]| {
            let body = [super::super::MUSICBRAINZ_UFID_OWNER.as_bytes(), b"\0", id].concat();
            tag_v23(&[(b"UFID", body)])
        };
        let key = "musicbrainz_trackid";
        let m = merge(&[ufid(b"old\0id"), ufid(b"new")]);
        assert_eq!(tags_of(&m), sorted(&[(key, "new")]));
        assert!(m.binary_tags.is_empty());
        let m = merge(&[ufid(b"old"), ufid(b"new\0id")]);
        assert_eq!(tags_of(&m), sorted(&[(key, "id"), (key, "new")]));
        assert!(m.binary_tags.is_empty());
    }

    /// The guard passes a tag whose frames are well laid out; one may still not
    /// decode, here for its text encoding. Unflagged v2.4, it would otherwise
    /// replace the tag before it with nothing.
    #[test]
    fn a_tag_that_does_not_decode_replaces_nothing() {
        let first = tag(
            &[(b"TIT2", text("One")), (b"APIC", apic(3, "d", b"i"))],
            false,
        );
        let broken = tag(
            &[
                (b"TPE1", b"\x09Artist".to_vec()),
                (b"PRIV", b"owner\0x".to_vec()),
                (b"POPM", vec![0, 200]),
            ],
            false,
        );
        assert!(id3v2_alloc_safe(&broken) && parse_tag(&broken).is_none());

        let leading = read_leading_text(&[&first[..], &broken].concat());
        assert_eq!(leading, read_leading_text(&first));
        assert_eq!(leading.pictures.len(), 1);

        // Its binary frames are read without decoding the rest.
        let m = merge(&[first, broken]);
        assert_eq!(tags_of(&m), sorted(&[("rating", "200"), ("title", "One")]));
        assert_eq!(m.pictures.len(), 1);
        assert_eq!(m.binary_tags.len(), 1);
    }

    /// #773: a FLAC's leading run is merged by the same rule, text and pictures
    /// only. A run cut short yields the whole tags before the cut, and a tag that
    /// cannot be parsed replaces nothing.
    #[test]
    fn leading_text_merges_the_run_without_binary_or_promoted_frames() {
        let first = tag(
            &[
                (b"TIT2", text("One")),
                (b"TPE1", text("Artist")),
                (b"POPM", b"\0\xC8".to_vec()),
                (b"PRIV", b"owner\0x".to_vec()),
            ],
            false,
        );
        let second = tag(
            &[(b"TIT2", text("Two")), (b"APIC", apic(3, "d", b"img"))],
            true,
        );
        let run = [first.clone(), second.clone()].concat();
        let got = read_leading_text(&[&run[..], b"fLaC"].concat());
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(got.tags, [pair("artist", "Artist"), pair("title", "Two")]);
        assert_eq!(got.pictures.len(), 1);
        assert!(got.binary_tags.is_empty());

        let cut = read_leading_text(&run[..run.len() - 1]);
        assert_eq!(cut, read_leading_text(&first));
        assert_eq!(cut.tags, [pair("title", "One"), pair("artist", "Artist")]);

        // Unsynchronisation, which the allocation guard refuses.
        let mut unread = tag(&[(b"TIT2", text("Three"))], false);
        unread[5] |= 0x80;
        assert_eq!(read_leading_text(&[run, unread].concat()), got);
        assert_eq!(read_leading_text(b"fLaC"), Mp3Metadata::default());
    }

    /// Outside ID3 a comment or lyrics is the file's one such field in any
    /// language, unless a descriptor says it is something else.
    #[test]
    fn qualified_comments_fold_outside_id3() {
        for (key, folded) in [
            ("id3:COMM:eng:", "comment"),
            ("id3:USLT:deu:", "lyrics"),
            ("id3:COMM:eng:iTunNORM", "id3:COMM:eng:iTunNORM"),
            ("id3:USLT:eng:Chorus", "id3:USLT:eng:Chorus"),
            ("comment", "comment"),
            ("LABEL", "LABEL"),
        ] {
            assert_eq!(crate::mp3::key_outside_id3(key.to_string()), folded);
        }
    }

    /// What a scan of the tag served for `tags` reads.
    fn rescanned(tags: &[(String, String)]) -> Vec<(String, String)> {
        let inputs: Vec<_> = tags
            .iter()
            .map(|(k, v)| crate::input::TagInput::new(k, v))
            .collect();
        let (segments, _) = crate::mp3::build_id3v2_segments(&inputs, &[], &[]).unwrap();
        let served = segments.iter().flat_map(|segment| match segment {
            crate::layout::Segment::Inline(bytes) => bytes.clone(),
            other => panic!("text tags are served inline, not from {other:?}"),
        });
        tags_of(&merge(&[served.collect()]))
    }

    /// Every kind of text-bearing frame followed, in an update tag, by every kind
    /// in every form a value takes. A frame replaces one of its own kind, blank or
    /// not, and leaves any other, though both give rows of the same key. What is
    /// left is served and scanned back whole.
    #[test]
    fn a_frame_replaces_its_own_kind_and_no_other() {
        type Frame = (String, [u8; 4], Vec<u8>);
        let frames = |values: &[&str], popm: [Vec<u8>; 2]| -> Vec<Frame> {
            let mut out: Vec<Frame> = Vec::new();
            for v in values {
                let mut add = |kind: &str, id: &[u8; 4], prefix: &[u8]| {
                    out.push((kind.to_string(), *id, [prefix, v.as_bytes()].concat()));
                };
                add("TIT2", b"TIT2", b"\0");
                add("TSSE", b"TSSE", b"\0");
                add("COMM", b"COMM", b"\0eng\0");
                add("COMM of note", b"COMM", b"\0engnote\0");
                add("COMM of no language", b"COMM", b"\0XXX\0");
                add("COMM undetermined", b"COMM", b"\0und\0");
                add("USLT", b"USLT", b"\0eng\0");
                add("USLT of no language", b"USLT", b"\0XXX\0");
                add("USLT undetermined", b"USLT", b"\0und\0");
                add("UFID", b"UFID", b"http://musicbrainz.org\0");
                add("TXXX", b"TXXX", b"\0\0");
                for d in [
                    "title",
                    "comment",
                    "rating",
                    "playcount",
                    "musicbrainz_trackid",
                    "musicbrainz_artistid",
                    "MusicBrainz Artist Id",
                ] {
                    add(&format!("TXXX {d}"), b"TXXX", format!("\0{d}\0").as_bytes());
                }
                add("TXXX rating", b"TXXX", b"\0RATING\0");
            }
            out.extend(popm.map(|body| ("POPM".to_string(), *b"POPM", body)));
            out
        };
        let earlier = frames(&["old"], [vec![0, 10], vec![0, 10, 0, 0, 0, 1]]);
        let later = frames(
            &["", "\0", "\0\0", "new", "new\0two"],
            [vec![0, 20], vec![0, 20, 0, 0, 0, 2]],
        );
        for (kind, id, body) in &earlier {
            let one = tag_v23(&[(id, body.clone())]);
            for (later_kind, id, body) in &later {
                let two = tag_v23(&[(id, body.clone())]);
                let mut expected = tags_of(&merge(std::slice::from_ref(&two)));
                if kind != later_kind {
                    expected.extend(tags_of(&merge(std::slice::from_ref(&one))));
                    expected.sort();
                }
                let got = merge(&[one.clone(), two]);
                let case = format!("{kind}, then {later_kind} {body:?}");
                assert_eq!(tags_of(&got), expected, "{case}");
                // A blank beside a value of the same key is not written back.
                let valued = |mut rows: Vec<(String, String)>| {
                    rows.retain(|(_, v)| !v.is_empty());
                    rows
                };
                assert_eq!(
                    valued(rescanned(&got.tags)),
                    valued(expected),
                    "{case}, rescanned"
                );
            }
        }
    }
}
