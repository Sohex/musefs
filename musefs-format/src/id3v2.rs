//! Shared ID3v2 tag-boundary arithmetic.
//!
//! MP3 carries a leading ID3v2 tag by design. FLAC, Ogg and WAV do not, but files
//! that prepend one (or several) exist in the wild (#602, #809), and an M4A may have
//! one appended (#807), so all need the same question answered: where does the tag
//! end? The header decode lives here so the callers cannot drift apart.
//!
//! Nothing here parses frames; see `mp3::read_tags` / `mp3::read_pictures` for
//! the contents.

use crate::error::{FormatError, Result};
use crate::probe::Extent;

/// Decode a 4-byte synchsafe integer (28 bits, high bit clear in every byte) —
/// the encoding ID3v2 uses for its tag size and for v2.4 frame sizes.
pub(crate) fn synchsafe_decode(b: &[u8]) -> u32 {
    u32::from(b[0] & 0x7F) << 21
        | u32::from(b[1] & 0x7F) << 14
        | u32::from(b[2] & 0x7F) << 7
        | u32::from(b[3] & 0x7F)
}

/// Bytes in an ID3v2 header: `"ID3"`, 2 version bytes, flags, and a 4-byte size.
pub(crate) const HEADER_LEN: usize = 10;

/// Bytes in the optional ID3v2.4 footer, present when header flag bit 4 is set.
const FOOTER_LEN: usize = 10;

/// Ceiling on how many stacked leading tags the walk will step over. Real files
/// carry one, occasionally a handful; a longer run is a malformed file. Bounding
/// the walk also keeps it structurally terminating rather than relying on
/// `total_len` always reporting at least `HEADER_LEN` of progress.
pub(crate) const MAX_LEADING_TAGS: usize = 64;

/// Does `data` begin with the `ID3` magic? A cheap pre-check for callers that
/// want to skip work (an extra read, a fallback parse) on the common case of no
/// tag at all; it does not validate the header.
#[must_use]
pub fn starts_with_tag(data: &[u8]) -> bool {
    data.len() >= 3 && &data[0..3] == b"ID3"
}

/// End of the ID3v2 tag *body* at the front of `data` — `HEADER_LEN` plus the
/// declared size, excluding any v2.4 footer. `None` when `data` does not start
/// with a tag header (or is too short to hold one).
///
/// This is the bound for walking the tag's frames. Use [`total_len`] to find
/// where the next thing in the file begins.
pub(crate) fn body_end(data: &[u8]) -> Result<Option<usize>> {
    if data.len() < HEADER_LEN || &data[0..3] != b"ID3" {
        return Ok(None);
    }
    // The spec's own detection pattern is `$49 44 33 yy yy xx zz zz zz zz`,
    // where neither version byte is $FF and every size byte is below $80. Bytes
    // that fail it are not an ID3v2 tag of *any* version, so there is no
    // declared length here worth trusting.
    if data[3] == 0xFF || data[4] == 0xFF {
        return Err(FormatError::Malformed);
    }
    // A well-formed synchsafe size has the high bit clear in every byte; reject
    // if any size byte has it set (the id3 crate may not mask those bits).
    if data[6..HEADER_LEN].iter().any(|&b| b & 0x80 != 0) {
        return Err(FormatError::Malformed);
    }
    // Deliberately no check that the version is one we can parse: the header is
    // laid out the same way in every version, so its size is enough to step
    // *over* the tag. Stepping *into* it needs the frame layout, which is what
    // [`frames_are_parseable`] gates.
    Ok(Some(
        HEADER_LEN + synchsafe_decode(&data[6..HEADER_LEN]) as usize,
    ))
}

/// Is this tag's major version one whose frame layout the crate knows? Callers
/// that parse frame contents must gate on this; callers that only need to know
/// where the tag ends must not, or they reject a tag the spec says to skip.
///
/// The ID3v2 rule for a version you do not understand is to ignore the tag —
/// which means stepping over it by its declared size, not refusing the file.
pub(crate) fn frames_are_parseable(data: &[u8]) -> bool {
    data.len() >= HEADER_LEN && matches!(data[3], 2..=4)
}

/// Total on-disk length of the ID3v2 tag at the front of `data`: header, body,
/// and the v2.4 footer when the header flags declare one. `None` when `data`
/// does not start with a tag header.
pub(crate) fn total_len(data: &[u8]) -> Result<Option<usize>> {
    let Some(end) = body_end(data)? else {
        return Ok(None);
    };
    let footer = if has_footer(data) { FOOTER_LEN } else { 0 };
    Ok(Some(end + footer))
}

/// Does `header` say that its tag ends in a footer? Only ID3v2.4 defines one, so only
/// there does that flag bit mean it. In an unknown version the flags are not ours to
/// interpret.
pub(crate) fn has_footer(header: &[u8]) -> bool {
    header[3] == 4 && header[5] & 0x10 != 0
}

/// Combined length of the run of consecutive ID3v2 tags at the front of `data`,
/// i.e. the offset at which the real stream begins. `0` when there is no tag.
///
/// `NeedMore { up_to }` when a tag's declared length runs past `data`: the
/// bytes needed to step over it are not present, so a bounded caller must widen
/// its window to `up_to` and retry. A run longer than [`MAX_LEADING_TAGS`] is
/// `Malformed`.
pub(crate) fn leading_tags_len(data: &[u8]) -> Result<Extent<usize>> {
    let mut off = 0usize;
    // The last turn only sees that no tag follows as many as there may be.
    for _ in 0..=MAX_LEADING_TAGS {
        let rest = &data[off..];
        if !starts_with_tag(rest) {
            return Ok(Extent::Complete(off));
        }
        if rest.len() < HEADER_LEN {
            // The magic is there but the header is cut short by the window.
            return Ok(Extent::NeedMore {
                up_to: (off + HEADER_LEN) as u64,
            });
        }
        let Some(len) = total_len(rest)? else {
            return Ok(Extent::Complete(off));
        };
        // A 28-bit synchsafe size cannot overflow usize on any supported target.
        off += len;
        if off > data.len() {
            return Ok(Extent::NeedMore { up_to: off as u64 });
        }
    }
    Err(FormatError::Malformed)
}

/// Ceiling on how many appended tags the backwards walk steps over: the same
/// bound as a prepended run, for the same reasons.
pub(crate) const MAX_APPENDED_TAGS: usize = MAX_LEADING_TAGS;

/// Where the appended ID3v2.4 tag ending at file offset `end` begins, as its
/// footer declares.
///
/// `window` is the file from offset `window_start` to its end. The footer is "a
/// copy of the header, but with a different identifier" (ID3v2.4.0 structure
/// §3.4): it must hold the `3DI` identifier, version `$04` with a revision the
/// §3.1 detection pattern allows, flags `%abcd0000` with the footer bit set, and
/// a synchsafe size. The header it copies must then sit where that size puts it,
/// matching the footer in every byte after the identifier. Anything else means
/// no tag ends at `end`: `Complete(None)`.
///
/// `NeedMore { up_to }` counts back from the end of the file, as the window does.
pub(crate) fn appended_tag_start(
    window: &[u8],
    window_start: u64,
    end: u64,
) -> Extent<Option<u64>> {
    let file_len = window_start + window.len() as u64;
    let Some(footer_start) = end.checked_sub(FOOTER_LEN as u64) else {
        return Extent::Complete(None);
    };
    let Some(footer) = window_bytes(window, window_start, footer_start, FOOTER_LEN) else {
        return Extent::NeedMore {
            up_to: file_len - footer_start,
        };
    };
    let Some(tag_len) = len_from_footer(footer) else {
        return Extent::Complete(None);
    };
    let Some(start) = end.checked_sub(tag_len) else {
        return Extent::Complete(None);
    };
    let Some(header) = window_bytes(window, window_start, start, HEADER_LEN) else {
        return Extent::NeedMore {
            up_to: file_len - start,
        };
    };
    Extent::Complete(are_a_pair(header, footer).then_some(start))
}

/// The length of the tag whose 10-byte footer is `footer`, both ends included.
pub(crate) fn len_from_footer(footer: &[u8]) -> Option<u64> {
    let both_ends = (HEADER_LEN + FOOTER_LEN) as u64;
    is_footer(footer).then(|| both_ends + u64::from(synchsafe_decode(&footer[6..])))
}

/// Are these 10-byte blocks the two ends of one tag? The footer is a copy of the
/// header, all but the identifier.
pub(crate) fn are_a_pair(header: &[u8], footer: &[u8]) -> bool {
    is_footer(footer) && &header[..3] == b"ID3" && header[3..] == footer[3..]
}

/// A footer's own fields, per §3.4: the `3DI` identifier, version `$04` and a
/// revision other than `$FF`, flags `%abcd0000` with bit 4 (footer present) set,
/// and a synchsafe size.
fn is_footer(footer: &[u8]) -> bool {
    &footer[..3] == b"3DI"
        && footer[3] == 4
        && footer[4] != 0xFF
        && footer[5] & 0x1F == 0x10
        && footer[6..].iter().all(|&b| b & 0x80 == 0)
}

/// `len` bytes of the file at offset `at`, out of a window holding the file from
/// `window_start` to its end; `None` when they begin before the window does.
fn window_bytes(window: &[u8], window_start: u64, at: u64, len: usize) -> Option<&[u8]> {
    let offset = usize::try_from(at.checked_sub(window_start)?).ok()?;
    window.get(offset..offset + len)
}

/// Length of the ID3v2.4 extended header (structure §3.2) that `tag`'s header
/// flags declare, when it is well-formed: a synchsafe size counting the whole
/// extended header, at least its own 6 fixed bytes, and no further than
/// `body_end`; then the one flag byte v2.4 defines (`$01`). `None` for any
/// other version, whose extended header is laid out differently.
pub(crate) fn extended_header_len(tag: &[u8], body_end: usize) -> Option<usize> {
    if tag[3] != 4 {
        return None;
    }
    let ext = tag.get(HEADER_LEN..HEADER_LEN + 6)?;
    if ext[..4].iter().any(|&b| b & 0x80 != 0) || ext[4] != 1 {
        return None;
    }
    let len = synchsafe_decode(&ext[..4]) as usize;
    (len >= 6 && HEADER_LEN + len <= body_end).then_some(len)
}

/// Does this ID3v2.4 tag declare itself an update? That is extended-header flag
/// b: "the present tag is an update of a tag found earlier in the present file
/// or stream" (structure §3.2).
pub(crate) fn is_update(tag: &[u8]) -> bool {
    tag[3] == 4
        && tag[5] & 0x40 != 0
        && extended_header_len(tag, tag.len()).is_some()
        && matches!(
            tag.get(HEADER_LEN + 4..HEADER_LEN + 6),
            Some(&[1, flags]) if flags & 0x40 != 0
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Its size is synchsafe, and it has one byte of flags. Either alone is not enough.
    #[test]
    fn an_extended_header_needs_a_good_size_and_one_flag_byte() {
        let len = |size: [u8; 4], flag_bytes: u8| {
            let mut tag = b"ID3\x04\0\x40\0\0\0\x20".to_vec();
            tag.extend(size);
            tag.extend([flag_bytes, 0]);
            tag.resize(HEADER_LEN + 0x20, 0);
            extended_header_len(&tag, tag.len())
        };
        assert_eq!(len([0, 0, 0, 6], 1), Some(6));
        assert_eq!(len([0, 0, 0, 0x86], 1), None);
        assert_eq!(len([0, 0, 0, 6], 2), None);
    }

    /// A minimal ID3v2.4 tag header declaring `body` bytes of (absent) frames.
    fn header(body_len: u32, flags: u8) -> Vec<u8> {
        let ss = [
            ((body_len >> 21) & 0x7F) as u8,
            ((body_len >> 14) & 0x7F) as u8,
            ((body_len >> 7) & 0x7F) as u8,
            (body_len & 0x7F) as u8,
        ];
        let mut v = vec![b'I', b'D', b'3', 4, 0, flags];
        v.extend_from_slice(&ss);
        v
    }

    fn tag(body_len: u32, flags: u8) -> Vec<u8> {
        let mut v = header(body_len, flags);
        v.extend(std::iter::repeat_n(0u8, body_len as usize));
        if flags & 0x10 != 0 {
            v.extend_from_slice(&[b'3', b'D', b'I', 4, 0, flags, 0, 0, 0, 0]);
        }
        v
    }

    #[test]
    fn no_tag_is_zero_length() {
        assert_eq!(
            leading_tags_len(b"fLaC\x80\x00\x00\x22").unwrap(),
            Extent::Complete(0)
        );
        assert!(!starts_with_tag(b"fLaC"));
    }

    #[test]
    fn single_tag_reports_header_plus_body() {
        let mut f = tag(20, 0);
        let tag_len = f.len();
        f.extend_from_slice(b"fLaC");
        assert_eq!(leading_tags_len(&f).unwrap(), Extent::Complete(tag_len));
        assert_eq!(tag_len, HEADER_LEN + 20);
    }

    #[test]
    fn footer_flag_adds_ten_bytes() {
        let f = tag(20, 0x10);
        assert_eq!(total_len(&f).unwrap(), Some(HEADER_LEN + 20 + FOOTER_LEN));
        // body_end stays footer-free: it bounds the frame walk, not the file.
        assert_eq!(body_end(&f).unwrap(), Some(HEADER_LEN + 20));
    }

    #[test]
    fn consecutive_tags_accumulate() {
        let mut f = tag(8, 0);
        f.extend(tag(12, 0));
        f.extend_from_slice(b"fLaC");
        assert_eq!(
            leading_tags_len(&f).unwrap(),
            Extent::Complete(2 * HEADER_LEN + 8 + 12)
        );
    }

    #[test]
    fn body_running_past_the_window_needs_more() {
        let mut f = header(4096, 0);
        f.extend_from_slice(b"only a few body bytes");
        assert_eq!(
            leading_tags_len(&f).unwrap(),
            Extent::NeedMore {
                up_to: (HEADER_LEN + 4096) as u64
            }
        );
    }

    #[test]
    fn truncated_header_needs_more() {
        assert_eq!(
            leading_tags_len(b"ID3\x04").unwrap(),
            Extent::NeedMore {
                up_to: HEADER_LEN as u64
            }
        );
    }

    #[test]
    fn a_version_we_cannot_parse_is_still_stepped_over() {
        // The header layout does not vary by version, so an unknown one still
        // says how long it is. The spec's rule for a version you do not
        // understand is to ignore the tag, and ignoring it means skipping it.
        let mut unknown = tag(20, 0);
        unknown[3] = 9;
        assert_eq!(
            leading_tags_len(&unknown).unwrap(),
            Extent::Complete(HEADER_LEN + 20)
        );
        assert!(!frames_are_parseable(&unknown), "but not parsed");
    }

    #[test]
    fn bytes_outside_the_detection_pattern_are_malformed() {
        // `$49 44 33 yy yy xx zz zz zz zz`, yy < $FF and zz < $80. Fail that and
        // this is not an ID3v2 tag of any version, so its "size" means nothing.
        let mut bad_major = header(4, 0);
        bad_major[3] = 0xFF;
        assert!(leading_tags_len(&bad_major).is_err());

        let mut bad_revision = header(4, 0);
        bad_revision[4] = 0xFF;
        assert!(leading_tags_len(&bad_revision).is_err());

        let mut bad_size = header(4, 0);
        bad_size[7] = 0x80; // high bit set in a synchsafe byte
        assert!(leading_tags_len(&bad_size).is_err());
    }

    #[test]
    fn only_v2_4_has_a_footer() {
        // Bit 4 of the flags means "footer present" in ID3v2.4 and nothing at
        // all elsewhere, so it must not add ten bytes to a v2.3 tag's length.
        let mut v23 = header(20, 0x10);
        v23[3] = 3;
        assert_eq!(total_len(&v23).unwrap(), Some(HEADER_LEN + 20));
    }

    #[test]
    fn a_run_longer_than_the_cap_is_malformed() {
        let mut f = Vec::new();
        for _ in 0..=MAX_LEADING_TAGS {
            f.extend(tag(0, 0));
        }
        f.extend_from_slice(b"fLaC");
        assert_eq!(leading_tags_len(&f).unwrap_err(), FormatError::Malformed);

        // At the cap, the walk still sees the whole run.
        let mut ok = Vec::new();
        for _ in 0..MAX_LEADING_TAGS {
            ok.extend(tag(0, 0));
        }
        ok.extend_from_slice(b"fLaC");
        assert_eq!(
            leading_tags_len(&ok).unwrap(),
            Extent::Complete(MAX_LEADING_TAGS * HEADER_LEN)
        );
    }

    #[test]
    fn zero_length_tags_still_terminate() {
        let mut f = tag(0, 0);
        f.extend(tag(0, 0));
        f.extend_from_slice(b"fLaC");
        assert_eq!(
            leading_tags_len(&f).unwrap(),
            Extent::Complete(2 * HEADER_LEN)
        );
    }
}
