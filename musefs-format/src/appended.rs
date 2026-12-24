//! Tags appended to a file whose own format has no place for them (#807).

use std::io::{self, Read, Seek, SeekFrom};

use crate::ape;
use crate::convert::usize_from;
use crate::id3v2;

/// Bytes in an `ID3v1` tag, which opens with `TAG`.
pub(crate) const ID3V1_LEN: u64 = 128;

/// Ceiling on how many tags the walk steps over.
const MAX_TAGS: usize = 64;

/// Is `r` from `start` to `end` nothing but `ID3v2`, `APE` and `ID3v1` tags, each whole
/// and the last ending at `end`?
///
/// Every byte has to be accounted for, so that a file cut short, or with something
/// else after it, is not taken for one with a tag appended.
pub(crate) fn only_tags<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> io::Result<bool> {
    let (mut start, mut end) = (start, end);
    for _ in 0..MAX_TAGS {
        let left = end - start;
        if left == 0 {
            return Ok(true);
        }
        let head = read_at(r, start, left.min(ape::BLOCK_LEN as u64))?;
        if let Some(len) = opening_tag(&head).filter(|&len| len <= left) {
            start += len;
            continue;
        }
        // Only its footer shows an APE tag with no header, and an ID3v1 tag may
        // follow that.
        let last = left.min(ID3V1_LEN);
        let last = read_at(r, end - last, last)?;
        if let Some((_, foot)) = last.split_last_chunk::<{ ape::BLOCK_LEN }>()
            && let Some(len) = ape::len_from_footer(foot)
        {
            return Ok(len == left);
        }
        if (last.len() as u64) < ID3V1_LEN || !last.starts_with(b"TAG") {
            return Ok(false);
        }
        end -= ID3V1_LEN;
    }
    Ok(false)
}

/// The length of the tag `head` opens, by its own account.
fn opening_tag(head: &[u8]) -> Option<u64> {
    if head.starts_with(b"TAG") {
        return Some(ID3V1_LEN);
    }
    let id3v2 = id3v2::total_len(head).ok().flatten();
    id3v2
        .map(|len| len as u64)
        .or_else(|| ape::len_from_header(head))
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
            assert!(check(&[a.clone(), bare, id3v1_trailer()].concat()));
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
        assert!(check(&id3v1_trailer().repeat(MAX_TAGS - 1)));
        assert!(!check(&id3v1_trailer().repeat(MAX_TAGS + 1)));
    }
}
