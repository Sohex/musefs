//! Where an MP3's audio begins: past the tags and padding in front of it.

use std::ops::Range;

use super::frame;
use crate::ape;
use crate::convert::usize_from;
use crate::error::{FormatError, Result};
use crate::id3v2;
use crate::probe::Extent;

/// Most NUL padding stepped over in front of the audio, in all. Far more than a
/// tag writer leaves, and it stops a file of zeros from being read to the probe's
/// ceiling.
const MAX_PADDING: u64 = 1 << 20;

/// Ceiling on how many times the walk goes on past padding or an `APE` tag.
const MAX_STEPS: usize = 64;

/// What lies in front of an MP3's audio.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Front {
    pub(super) audio_offset: u64,
    /// The extents of the `ID3v2` tags, in file order.
    pub(super) id3v2_tags: Vec<Range<u64>>,
    /// Was anything but `ID3v2` tags stepped over? Then a frame sync alone does not
    /// show that this is an MP3: see [`opens_a_stream`].
    pub(super) searched: bool,
}

/// Step over the runs of `ID3v2` tags, the `APE` tags and the NUL padding at the
/// front of a file `file_len` long, of which `prefix` is the start (#767, #808).
///
/// `NeedMore` when `prefix` stops short of deciding what comes next.
pub(super) fn locate(prefix: &[u8], file_len: u64) -> Result<Extent<Front>> {
    let mut at = 0;
    let mut id3v2_tags = Vec::new();
    let mut padding = 0;
    let mut searched = false;
    // The last turn only sees the audio behind as many steps as there may be.
    for _ in 0..=MAX_STEPS {
        let run = match id3v2::leading_tags_len(&prefix[at..])? {
            Extent::Complete(run) => run,
            Extent::NeedMore { up_to } if at as u64 + up_to > file_len => {
                return Err(FormatError::Malformed);
            }
            Extent::NeedMore { up_to } => {
                return Ok(Extent::NeedMore {
                    up_to: at as u64 + up_to,
                });
            }
        };
        let base = at as u64;
        id3v2_tags.extend(
            super::prepended_extents(&prefix[at..at + run])
                .into_iter()
                .map(|t| base + t.start..base + t.end),
        );
        at += run;

        // A run of tags ends at the first three bytes that are not `ID3`. A window
        // that stops short of them has not seen it end, however unlike a tag the
        // bytes it does hold look.
        let decided = (at as u64 + 3).min(file_len);
        if (prefix.len() as u64) < decided {
            return Ok(Extent::NeedMore { up_to: decided });
        }
        let rest = &prefix[at..];
        let step = match rest.first() {
            Some(0) => {
                let nuls = rest.iter().take_while(|&&b| b == 0).count();
                padding += nuls as u64;
                if padding > MAX_PADDING {
                    return Err(FormatError::NotMp3);
                }
                if nuls == rest.len() && (prefix.len() as u64) < file_len {
                    return Ok(Extent::NeedMore {
                        up_to: prefix.len() as u64 + 1,
                    });
                }
                nuls
            }
            Some(b'A') => match ape_tag(rest, file_len - at as u64)? {
                Extent::Complete(len) => len,
                Extent::NeedMore { up_to } => {
                    return Ok(Extent::NeedMore {
                        up_to: at as u64 + up_to,
                    });
                }
            },
            _ => {
                return Ok(Extent::Complete(Front {
                    audio_offset: at as u64,
                    id3v2_tags,
                    searched,
                }));
            }
        };
        at += step;
        searched = true;
    }
    Err(FormatError::Malformed)
}

/// The length of the `APE` tag at the front of `rest`, the start of the file's last
/// `left` bytes. Its header and footer must agree; anything else there is not
/// an MP3.
fn ape_tag(rest: &[u8], left: u64) -> Result<Extent<usize>> {
    let block = ape::BLOCK_LEN;
    if rest.len() < block {
        return if rest.len() as u64 == left {
            Err(FormatError::NotMp3)
        } else {
            Ok(Extent::NeedMore {
                up_to: left.min(block as u64),
            })
        };
    }
    let len = ape::len_from_header(rest)
        .filter(|&len| len <= left)
        .ok_or(FormatError::NotMp3)?;
    let Some(tag) = rest.get(..usize_from(len)) else {
        return Ok(Extent::NeedMore { up_to: len });
    };
    if !ape::are_a_pair(tag, &tag[tag.len() - block..]) {
        return Err(FormatError::NotMp3);
    }
    Ok(Extent::Complete(tag.len()))
}

/// Does an MPEG audio stream open at `start`, whose audio ends at `audio_end`? A
/// whole frame has to be there, with one of the same kind right after it or the end
/// of the audio.
///
/// Asked only where the front was searched for the audio. A free-format frame does
/// not state its length, so a file of those is refused there.
pub(super) fn opens_a_stream(prefix: &[u8], start: u64, audio_end: u64) -> Extent<bool> {
    let header = |at: u64| -> Extent<Option<frame::Header>> {
        if at + frame::HEADER_LEN as u64 > audio_end {
            return Extent::Complete(None);
        }
        let end = at + frame::HEADER_LEN as u64;
        match prefix.get(usize_from(at)..usize_from(end)) {
            Some(bytes) => Extent::Complete(frame::parse(bytes)),
            None => Extent::NeedMore { up_to: end },
        }
    };
    let first = match header(start) {
        Extent::Complete(Some(first)) => first,
        Extent::Complete(None) => return Extent::Complete(false),
        Extent::NeedMore { up_to } => return Extent::NeedMore { up_to },
    };
    let next = start + first.frame_len;
    if next == audio_end {
        return Extent::Complete(true);
    }
    match header(next) {
        Extent::Complete(second) => {
            Extent::Complete(second.is_some_and(|second| second.stream == first.stream))
        }
        Extent::NeedMore { up_to } => Extent::NeedMore { up_to },
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Mp3Bounds, locate_audio, locate_audio_bounded, locate_trailer};
    use super::*;
    use crate::fuzz_check::fixtures::{
        ape_tag, ape_tag_without_header, id3v1_trailer, id3v24_text_tag,
    };

    fn id3() -> Vec<u8> {
        id3v24_text_tag(&[("title", "Stale")])
    }

    fn ape() -> Vec<u8> {
        ape_tag("Title", "Stale")
    }

    /// `n` 417-byte MPEG-1 layer III frames.
    fn frames(n: usize) -> Vec<u8> {
        [&[0xFF, 0xFB, 0x90, 0x00][..], &[0xAB; 413]]
            .concat()
            .repeat(n)
    }

    /// The bounds of a whole file, once a window of any first size, widened by just
    /// what each `NeedMore` asks for, has found the same.
    fn locate_every_way(file: &[u8]) -> Result<Mp3Bounds> {
        let len = file.len() as u64;
        let whole = locate_audio(file);
        let Extent::Complete(trailer) = locate_trailer(file, len).unwrap() else {
            panic!("a whole file asked for more");
        };
        for first in 0..file.len().min(1_500) {
            let mut window = first;
            let windowed = loop {
                match locate_audio_bounded(&file[..window], len, &trailer) {
                    Ok(Extent::Complete(bounds)) => break Ok(bounds),
                    Ok(Extent::NeedMore { up_to }) => {
                        assert!(up_to > window as u64 && up_to <= len, "{window}: {up_to}");
                        window = usize_from(up_to);
                    }
                    Err(e) => break Err(e),
                }
            };
            assert_eq!(windowed, whole, "from a window of {first}");
        }
        whole
    }

    #[test]
    fn padding_and_tags_in_any_order_are_stepped_over() {
        for parts in [
            vec![vec![0]],
            vec![vec![0; 30]],
            vec![ape()],
            vec![ape(), ape()],
            vec![id3(), vec![0; 5], ape(), id3(), id3(), vec![0; 2]],
            vec![vec![0; 2], id3()],
        ] {
            let front = parts.concat();
            let file = [front.clone(), frames(2), id3v1_trailer()].concat();
            let found = locate_every_way(&file).unwrap();
            assert_eq!(found.audio_offset, front.len() as u64);
            assert_eq!(found.audio_length, 834);
            let mut at = 0;
            let mut tags = Vec::new();
            for part in &parts {
                if part.starts_with(b"ID3") {
                    tags.push(at..at + part.len() as u64);
                }
                at += part.len() as u64;
            }
            assert_eq!(found.id3v2_tags, tags);
        }
    }

    #[test]
    fn a_search_that_does_not_end_at_a_stream_is_refused() {
        let other = [&[0xFF, 0xFB, 0x94, 0x00][..], &[0xAB; 380]].concat();
        for (audio, accepted) in [
            (frames(1), true),
            (frames(3), true),
            ([frames(1), vec![0xFF, 0xFB, 0x90, 0x00]].concat(), true),
            (frames(1)[..416].to_vec(), false),
            ([frames(1), vec![0xFF, 0xFB, 0x90]].concat(), false),
            ([frames(1), vec![0xAB; 4]].concat(), false),
            ([frames(1), other].concat(), false),
            (vec![0xFF, 0xFB], false),
            (vec![0xFF], false),
            (vec![], false),
            (vec![0xFF, 0xFB, 0x90], false),
        ] {
            let found = locate_every_way(&[vec![0; 3], audio.clone()].concat());
            if accepted {
                assert_eq!(found.unwrap().audio_offset, 3);
            } else {
                assert_eq!(found, Err(FormatError::NotMp3), "{} bytes", audio.len());
            }
        }
        // ADTS is refused by name (#817), here as behind a tag.
        let adts = [vec![0; 3], vec![0xFF, 0xF1, 0x50, 0x80, 0, 0]].concat();
        assert_eq!(locate_every_way(&adts), Err(FormatError::Adts));
        // A frame sync is still all that is asked of an MP3 with neither.
        assert!(locate_every_way(&[id3(), vec![0xFF, 0xFB]].concat()).is_ok());
    }

    #[test]
    fn an_ape_tag_has_to_be_whole() {
        let tag = ape();
        let mut disagrees = tag.clone();
        disagrees[tag.len() - 20] += 1;
        // One that gives the same length, and says there is no header to count.
        let mut denies = tag.clone();
        denies[tag.len() - 20] += 32;
        denies[tag.len() - 9] = 0;
        for front in [
            disagrees,
            denies,
            ape_tag_without_header("Title", "Stale"),
            b"APETAGEX".to_vec(),
            b"A".to_vec(),
        ] {
            let file = [front, frames(2)].concat();
            assert_eq!(locate_every_way(&file), Err(FormatError::NotMp3));
        }
        // Cut short by the end of the file, and ending there.
        for cut in [1, 8, 31, 32, 33, tag.len() - 1, tag.len()] {
            for padding in [0, 40] {
                let file = [&vec![0; padding], &tag[..cut]].concat();
                let found = locate_every_way(&file);
                assert_eq!(found, Err(FormatError::NotMp3), "{padding} and {cut}");
            }
        }
    }

    #[test]
    fn a_tag_past_the_end_of_the_file_is_malformed_wherever_it_is() {
        let tag = id3();
        for front in [vec![], vec![0; 4], ape()] {
            let file = [front.as_slice(), &tag[..tag.len() - 1]].concat();
            assert_eq!(locate_every_way(&file), Err(FormatError::Malformed));
        }
    }

    #[test]
    fn padding_is_bounded_in_all() {
        let most = usize_from(MAX_PADDING);
        let half = vec![0; most / 2];
        let fits = [half.clone(), id3(), half.clone(), frames(2)].concat();
        assert!(locate_audio(&fits).is_ok());
        let over = [half.clone(), id3(), half, vec![0], frames(2)].concat();
        assert_eq!(locate_audio(&over), Err(FormatError::NotMp3));
        // Refused from the window alone, with no more of the file read.
        let len = 1 << 40;
        assert_eq!(locate(&vec![0; most + 1], len), Err(FormatError::NotMp3));
        assert_eq!(
            locate(&vec![0; most], len),
            Ok(Extent::NeedMore {
                up_to: MAX_PADDING + 1
            })
        );
    }

    #[test]
    fn the_steps_are_bounded() {
        let file = |steps| [ape().repeat(steps), frames(2)].concat();
        assert!(locate_audio(&file(MAX_STEPS)).is_ok());
        let over = locate_audio(&file(MAX_STEPS + 1));
        assert_eq!(over, Err(FormatError::Malformed));
    }
}
