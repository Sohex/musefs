//! Tags appended to a file whose own format has no place for them (#807).

use std::io::{self, Read, Seek, SeekFrom};

use crate::ape;
use crate::convert::usize_from;
use crate::id3v2;

/// Bytes in an `ID3v1` tag, which opens with `TAG`.
pub(crate) const ID3V1_LEN: u64 = 128;

const APE_BLOCK_LEN: u64 = ape::BLOCK_LEN as u64;

/// Ceiling on how many tags the walk steps over.
const MAX_TAGS: usize = 64;

/// Is `r` from `start` to `end` nothing but `ID3v2`, `APE` and `ID3v1` tags, each whole
/// and the last ending at `end`?
///
/// Every byte has to be accounted for, so that a file cut short, or with something
/// else after it, is not taken for one with a tag appended. A tag is stepped over from
/// its front, or from its end where only that shows it: an `APE` tag need not have a
/// header.
pub(crate) fn only_tags<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> io::Result<bool> {
    let (mut start, mut end) = (start, end);
    for _ in 0..MAX_TAGS {
        if start == end {
            return Ok(true);
        }
        if let Some(len) = opening_tag(r, start, end - start)? {
            start += len;
        } else if let Some(len) = closing_tag(r, end, end - start)? {
            end -= len;
        } else {
            return Ok(false);
        }
    }
    Ok(start == end)
}

/// The length of the tag that opens at `start`, if one of at most `left` bytes does.
fn opening_tag<R: Read + Seek>(r: &mut R, start: u64, left: u64) -> io::Result<Option<u64>> {
    let head = read_at(r, start, left.min(APE_BLOCK_LEN))?;
    let ape = ape::len_from_header(&head);
    let len = if head.starts_with(b"TAG") {
        Some(ID3V1_LEN)
    } else {
        ape.or_else(|| id3v2::total_len(&head).ok().flatten().map(|len| len as u64))
    };
    let len = len.filter(|&len| len <= left);
    if let (Some(_), Some(len)) = (ape, len) {
        let foot = read_at(r, start + len - APE_BLOCK_LEN, APE_BLOCK_LEN)?;
        return Ok((ape::len_from_footer(&foot) == Some(len)).then_some(len));
    }
    Ok(len)
}

/// The length of the tag that closes at `end`, if one of at most `left` bytes does.
fn closing_tag<R: Read + Seek>(r: &mut R, end: u64, left: u64) -> io::Result<Option<u64>> {
    let last = left.min(ID3V1_LEN);
    let last = read_at(r, end - last, last)?;
    if let Some((_, foot)) = last.split_last_chunk::<{ ape::BLOCK_LEN }>()
        && let Some(len) = ape::len_from_footer(foot).filter(|&len| len <= left)
    {
        let head = read_at(r, end - len, APE_BLOCK_LEN)?;
        let whole = !ape::footer_has_header(foot) || ape::len_from_header(&head) == Some(len);
        return Ok(whole.then_some(len));
    }
    if let Some((_, foot)) = last.split_last_chunk::<10>()
        && let Some(len) = id3v2::len_from_footer(foot).filter(|&len| len <= left)
    {
        let head = read_at(r, end - len, foot.len() as u64)?;
        return Ok(id3v2::is_copied_by(&head, foot).then_some(len));
    }
    let id3v1 = last.len() as u64 == ID3V1_LEN && last.starts_with(b"TAG");
    Ok(id3v1.then_some(ID3V1_LEN))
}

fn read_at<R: Read + Seek>(r: &mut R, at: u64, len: u64) -> io::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(at))?;
    let mut buf = vec![0u8; usize_from(len)];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz_check::fixtures::{
        ape_tag, ape_tag_without_header, id3v1_trailer, id3v24_text_tag, with_id3v24_footer,
    };

    fn check(bytes: &[u8]) -> bool {
        let mut file = b"front".to_vec();
        file.extend_from_slice(bytes);
        let end = file.len() as u64;
        only_tags(&mut io::Cursor::new(file), 5, end).unwrap()
    }

    #[test]
    fn every_kind_of_tag_is_stepped_over_alone_and_in_runs() {
        let id3v2 = id3v24_text_tag(&[("title", "Stale")]);
        let tags = [
            id3v2.clone(),
            with_id3v24_footer(&id3v2),
            ape_tag("Title", "Stale"),
            id3v1_trailer(),
        ];
        assert!(check(&[]));
        // An APE tag of no items, which is a bare footer.
        let mut empty = ape_tag_without_header("", "");
        empty.drain(..empty.len() - ape::BLOCK_LEN);
        empty[12] = 32;
        assert!(check(&empty));
        for a in &tags {
            assert!(check(a));
            for b in &tags {
                assert!(check(&[a.clone(), b.clone()].concat()));
            }
            let bare = ape_tag_without_header("Title", "Stale");
            assert!(check(&[a.clone(), bare.clone()].concat()));
            // Behind one with no header, only the tags' own ends show them.
            for last in [
                id3v1_trailer(),
                ape_tag("Title", "Stale"),
                with_id3v24_footer(&id3v2),
                [with_id3v24_footer(&id3v2), bare.clone(), id3v1_trailer()].concat(),
            ] {
                assert!(check(&[a.clone(), bare.clone(), last].concat()));
            }
        }
    }

    /// Both ends of a tag that has two are checked, whichever is come to first.
    #[test]
    fn a_tag_whose_ends_disagree_is_refused() {
        let ape = ape_tag("Title", "Stale");
        let id3v2 = with_id3v24_footer(&id3v24_text_tag(&[("title", "Stale")]));
        let bare = ape_tag_without_header("Title", "Stale");
        let spoil = |tag: &[u8], at: usize| {
            let mut tag = tag.to_vec();
            tag[at] ^= 1;
            tag
        };
        let last = ape.len() - 1;
        for bad in [
            spoil(&ape, 0),
            spoil(&ape, 12),
            spoil(&ape, last),
            spoil(&ape, last - 19),
        ] {
            assert!(!check(&bad));
            assert!(!check(&[bare.clone(), bad].concat()));
        }
        for at in [0, 4, 9, id3v2.len() - 10, id3v2.len() - 1] {
            assert!(!check(&[bare.clone(), spoil(&id3v2, at)].concat()), "{at}");
        }
        // One longer than what is left, by its last byte.
        for tag in [&bare, &id3v2, &ape] {
            assert!(!check(&tag[1..]));
        }
    }

    #[test]
    fn anything_not_wholly_tags_is_refused() {
        let tags = [
            id3v24_text_tag(&[("title", "Stale")]),
            ape_tag("Title", "Stale"),
            ape_tag_without_header("Title", "Stale"),
            id3v1_trailer(),
        ];
        for tag in &tags {
            assert!(!check(&tag[..tag.len() - 1]), "cut short");
            assert!(!check(&[tag.as_slice(), b"x"].concat()), "junk after");
            assert!(!check(&[b"x", tag.as_slice()].concat()), "junk before");
        }
        assert!(!check(b"x"));
        assert!(!check(b"TAG, cut short"));
        assert!(!check(&[0; 31]));
        assert!(!check(&[0; 32]));
        assert!(!check(&[0; 200]));
    }

    #[test]
    fn the_walk_is_bounded() {
        assert!(check(&id3v1_trailer().repeat(MAX_TAGS)));
        assert!(!check(&id3v1_trailer().repeat(MAX_TAGS + 1)));
    }
}
