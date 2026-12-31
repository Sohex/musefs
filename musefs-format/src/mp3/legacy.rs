//! Frames that cannot go into the tag musefs writes as they stand: those `ID3v2.4`
//! replaced (`id3v2.4.0-changes` §4), and those that state positions in the file
//! they were in.

use super::{TextFrame, frame_key, push_frame_header, walk};
use crate::input::TagInput;

/// v2.3 text frames that v2.4 has none of. The dates become [`DATES`]; `TRDA`, free
/// text saying when recording went on, and `TSIZ`, the file's size, have no
/// successor.
const RETIRED: [&str; 6] = ["TYER", "TDAT", "TIME", "TRDA", "TORY", "TSIZ"];

/// The v2.4 dates that v2.3 frames give, with the frame each depends on.
const DATES: [(&str, &str); 2] = [("TDRC", "TYER"), ("TDOR", "TORY")];

/// Is this a binary frame that must not be served? `ASPI`, `SEEK` and `RBUF` count
/// bytes in a file laid out differently, and v2.4 does not define the others.
pub(super) fn is_unservable(id: &[u8]) -> bool {
    matches!(id, b"ASPI" | b"SEEK" | b"RBUF" | b"RVAD" | b"EQUA")
}

/// The value of the v2.4 frame `id` out of v2.3's, which `value` looks up.
fn converted<'a>(id: &str, value: impl Fn(&str) -> Option<&'a str>) -> Option<String> {
    if id == "TDOR" {
        return value("TORY").map(str::to_string);
    }
    let year = value("TYER")?.trim();
    Some(recording_time(year, value("TDAT"), value("TIME")))
}

/// `TYER`, `TDAT` (`DDMM`) and `TIME` (`HHMM`) as one `TDRC` timestamp, as precise
/// as those of them that are written as the document says.
fn recording_time(year: &str, date: Option<&str>, time: Option<&str>) -> String {
    let pair = |s: Option<&str>| -> Option<(String, String)> {
        let s = s?.trim();
        let digits = s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| (s[..2].to_string(), s[2..].to_string()))
    };
    let within = |s: &str, low: u8, high: u8| s.parse().is_ok_and(|n| (low..=high).contains(&n));
    let mut stamp = year.to_string();
    if year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && let Some((day, month)) = pair(date)
        && within(&day, 1, 31)
        && within(&month, 1, 12)
    {
        stamp += &["-", &month, "-", &day].concat();
        if let Some((hour, minute)) = pair(time)
            && within(&hour, 0, 23)
            && within(&minute, 0, 59)
        {
            stamp += &["T", &hour, ":", &minute].concat();
        }
    }
    stamp
}

/// Replace a tag's v2.3 dates with v2.4's (#814), which win where the tag has both.
pub(super) fn convert_dates(frames: &mut Vec<TextFrame>) {
    if !frames.iter().any(|f| RETIRED.contains(&f.id())) {
        return;
    }
    let mut dates = Vec::new();
    for (id, from) in DATES {
        let has = |id: &str, blank: bool| {
            let mut of_id = frames.iter().filter(|f| f.id() == id);
            of_id.any(|f| blank || !f.rows.is_empty())
        };
        // A blank frame gives no row, but still replaces an earlier tag's.
        if has(from, true) && !has(id, false) {
            let value = converted(id, |id| {
                let frame = frames.iter().find(|f| f.id() == id)?;
                Some(frame.rows.first()?.1.as_str())
            });
            let key = frame_key(id);
            dates.push(TextFrame::new(id, &key, value.as_deref()));
        }
    }
    frames.retain(|f| !RETIRED.contains(&f.id()) && !dates.iter().any(|d| d.id() == f.id()));
    frames.append(&mut dates);
}

/// `tags` with the rows that hold v2.3 dates, which older versions stored, replaced
/// likewise. `None` where there are none.
pub(super) fn converted_dates(tags: &[TagInput]) -> Option<Vec<TagInput>> {
    if !tags.iter().any(|t| RETIRED.contains(&t.key.as_str())) {
        return None;
    }
    let kept = tags.iter().filter(|t| !RETIRED.contains(&t.key.as_str()));
    let mut out: Vec<TagInput> = kept.cloned().collect();
    for (id, _) in DATES {
        let key = frame_key(id);
        let mut present = tags.iter().map(|t| frame_key(&t.key));
        if !present.any(|k| k.eq_ignore_ascii_case(&key))
            && let Some(value) = converted(id, |id| {
                let tag = tags.iter().find(|t| t.key == id)?;
                Some(tag.value.as_str())
            })
        {
            out.push(TagInput::new(&key, &value));
        }
    }
    Some(out)
}

/// A `CHAP` or `CTOC` body as v2.4 has it: frame sizes in the frames it holds are
/// written differently in v2.3, and a chapter may state its place in the file as
/// well as in time, which is left out (all ones, "use the time instead").
pub(super) fn convert_chapter(major: u8, id: &[u8], body: &[u8]) -> Result<Vec<u8>, String> {
    let short = || "it is cut short".to_string();
    let terminated = |from: usize| {
        let nul = body.get(from..)?.iter().position(|&b| b == 0)?;
        Some(from + nul + 1)
    };
    let mut at = terminated(0).ok_or_else(short)?;
    let mut out = body[..at].to_vec();
    if id == b"CHAP" {
        // Start and end: times, then positions.
        out.extend_from_slice(body.get(at..at + 8).ok_or_else(short)?);
        out.extend_from_slice(&[0xFF; 8]);
        at += 16;
    } else {
        // Flags, a count of entries, and the entries.
        let entries = *body.get(at + 1).ok_or_else(short)?;
        let from = at;
        at += 2;
        for _ in 0..entries {
            at = terminated(at).ok_or_else(short)?;
        }
        out.extend_from_slice(&body[from..at]);
    }
    let frames = body.get(at..).ok_or_else(short)?;
    let skipped = walk::walk_frames(frames, major, false, false, |id, body| {
        let id = id.try_into().map_err(|_| "it has no v2.4 name")?;
        push_frame_header(&mut out, id, body.len()).map_err(|e| e.to_string())?;
        out.extend_from_slice(body);
        Ok(())
    });
    if skipped.is_empty() {
        Ok(out)
    } else {
        Err(format!("in it, {skipped}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn latin1(id: &[u8; 4], text: &str) -> Vec<u8> {
        let size = u32::try_from(text.len() + 1).unwrap().to_be_bytes();
        [&id[..], &size, &[0, 0, 0], text.as_bytes()].concat()
    }

    fn tag(major: u8, frames: &[(&[u8; 4], &str)]) -> Vec<u8> {
        let body: Vec<u8> = frames.iter().flat_map(|(id, t)| latin1(id, t)).collect();
        let size = crate::mp3::syncsafe(u32::try_from(body.len()).unwrap());
        [&b"ID3"[..], &[major, 0, 0], &size, &body].concat()
    }

    fn pairs(tags: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |&(k, v): &(&str, &str)| (k.to_string(), v.to_string());
        tags.iter().map(owned).collect()
    }

    #[test]
    fn a_v2_3_date_is_one_timestamp() {
        for (year, date, time, stamp) in [
            ("1997", None, None, "1997"),
            ("1997", Some("0302"), None, "1997-02-03"),
            ("1997", Some("3112"), Some("2359"), "1997-12-31T23:59"),
            ("1997", Some("0101"), Some("0000"), "1997-01-01T00:00"),
            ("1997", Some(" 0302 "), Some("2460"), "1997-02-03"),
            ("1997", Some("0302"), Some("2360"), "1997-02-03"),
            // A time of an unknown day says nothing.
            ("1997", None, Some("2359"), "1997"),
            ("1997", Some("0013"), Some("2359"), "1997"),
            ("1997", Some("0012"), None, "1997"),
            ("1997", Some("3212"), None, "1997"),
            ("1997", Some("0100"), None, "1997"),
            ("1997", Some("0113"), None, "1997"),
            ("1997", Some("032"), None, "1997"),
            ("1997", Some("+3+2"), None, "1997"),
            ("1997", Some("Mär"), None, "1997"),
            // Kept as it is, and not added to.
            ("97", Some("0302"), None, "97"),
            ("199x", Some("0302"), None, "199x"),
            ("1997-02", Some("0302"), None, "1997-02"),
        ] {
            assert_eq!(recording_time(year, date, time), stamp);
        }
    }

    /// #814.
    #[test]
    fn v2_3_dates_are_read_as_v2_4_ones() {
        let read =
            |major, frames: &[(&[u8; 4], &str)]| super::super::read_tags(&tag(major, frames));
        assert_eq!(
            read(
                3,
                &[
                    (b"TIT2", "t"),
                    (b"TIME", "1530"),
                    (b"TDAT", "0302"),
                    (b"TYER", "1997"),
                    (b"TORY", "1970"),
                    (b"TRDA", "4th-7th June"),
                    (b"TSIZ", "12345"),
                ]
            ),
            pairs(&[
                ("title", "t"),
                ("date", "1997-02-03T15:30"),
                ("originaldate", "1970")
            ])
        );
        // Of both, v2.4's; whatever the tag's version, since taggers mix them.
        for major in [3, 4] {
            for frames in [
                [(b"TDRC", "2001-05"), (b"TYER", "1997")],
                [(b"TYER", "1997"), (b"TDRC", "2001-05")],
            ] {
                assert_eq!(read(major, &frames), pairs(&[("date", "2001-05")]));
            }
            // Unless it is blank.
            let blank = [(b"TDRC", ""), (b"TYER", "1997")];
            assert_eq!(read(major, &blank), pairs(&[("date", "1997")]));
        }
        // A day with no year is no date.
        assert_eq!(read(3, &[(b"TDAT", "0302"), (b"TIME", "1530")]), []);
        assert_eq!(read(3, &[(b"TYER", "")]), []);
    }

    #[test]
    fn v2_2_dates_are_too() {
        let frame = |id: &str, text: &str| {
            let len = u8::try_from(text.len() + 1).unwrap();
            [id.as_bytes(), &[0, 0, len, 0], text.as_bytes()].concat()
        };
        let body = [
            frame("TYE", "1997"),
            frame("TDA", "0302"),
            frame("TIM", "1530"),
            frame("TOR", "1970"),
            frame("TRD", "June"),
            frame("TSI", "12345"),
        ]
        .concat();
        let size = crate::mp3::syncsafe(u32::try_from(body.len()).unwrap());
        let tag = [&b"ID3\x02\0\0"[..], &size, &body].concat();
        let want = pairs(&[("date", "1997-02-03T15:30"), ("originaldate", "1970")]);
        assert_eq!(super::super::read_tags(&tag), want);
    }

    /// In a run of tags a date replaces a date, whichever version writes it.
    #[test]
    fn a_later_date_replaces_an_earlier_one_across_versions() {
        let merged = |tags: &[Vec<u8>]| super::super::read_leading_text(&tags.concat()).tags;
        let (new, old) = (tag(4, &[(b"TDRC", "2001")]), tag(3, &[(b"TYER", "1997")]));
        assert_eq!(merged(&[new.clone(), old]), pairs(&[("date", "1997")]));
        // Blank, it has removed it.
        assert_eq!(merged(&[new, tag(3, &[(b"TYER", "")])]), []);
    }

    /// Rows stored before dates were converted are served converted.
    #[test]
    fn stored_v2_3_dates_are_served_as_v2_4_ones() {
        let served = |rows: &[(&str, &str)]| {
            let rows: Vec<_> = rows.iter().map(|(k, v)| TagInput::new(k, v)).collect();
            let (segments, _) = super::super::build_id3v2_segments(&rows, &[], &[]).unwrap();
            let tag: Vec<u8> = segments
                .iter()
                .flat_map(|s| match s {
                    crate::Segment::Inline(b) => b.clone(),
                    other => panic!("{other:?}"),
                })
                .collect();
            for id in RETIRED {
                assert!(!tag.windows(4).any(|w| w == id.as_bytes()), "{id}");
            }
            let mut tags = super::super::read_tags(&tag);
            tags.sort();
            tags
        };
        let old = [
            ("TYER", "1997"),
            ("TDAT", "0302"),
            ("TORY", "1970"),
            ("TSIZ", "9"),
        ];
        let new = [("date", "1997-02-03"), ("originaldate", "1970")];
        assert_eq!(served(&old), pairs(&new));
        // Not beside, or in place of, a date that a user has set.
        for key in ["date", "Date", "TDRC"] {
            let rows = [("TYER", "1997"), (key, "2020"), ("title", "t")];
            assert_eq!(served(&rows), pairs(&[("date", "2020"), ("title", "t")]));
        }
        assert!(converted_dates(&[TagInput::new("title", "t")]).is_none());
    }

    #[test]
    fn a_chapter_is_rewritten_for_v2_4() {
        let text = "x".repeat(200);
        let times = [0, 0, 0, 1, 0, 0, 0, 2];
        let v23 = [&b"ch\0"[..], &times, &[7; 8], &latin1(b"TIT2", &text)].concat();
        let v24_frame = {
            let mut frame = latin1(b"TIT2", &text);
            frame[4..8].copy_from_slice(&crate::mp3::syncsafe(201));
            frame
        };
        // The times stay; the positions become "not given".
        let want = [&b"ch\0"[..], &times, &[0xFF; 8], &v24_frame].concat();
        assert_eq!(convert_chapter(3, b"CHAP", &v23), Ok(want.clone()));
        assert_eq!(convert_chapter(4, b"CHAP", &want), Ok(want.clone()));
        let bare = &want[..want.len() - v24_frame.len()];
        assert_eq!(convert_chapter(3, b"CHAP", bare).unwrap(), bare);

        let head = b"contents\0\x03\x02ch\0ci\0";
        let v23 = [&head[..], &latin1(b"TIT2", &text)].concat();
        let want = [&head[..], &v24_frame].concat();
        assert_eq!(convert_chapter(3, b"CTOC", &v23), Ok(want));

        for (id, body) in [
            (b"CHAP", &b"ch"[..]),
            (b"CHAP", &b"ch\0\0\0\0\x01"[..]),
            (b"CHAP", &bare[..bare.len() - 1]),
            (b"CTOC", b"toc\0"),
            (b"CTOC", b"toc\0\x03"),
            (b"CTOC", b"toc\0\x03\x02ch\0ci"),
        ] {
            assert_eq!(
                convert_chapter(3, id, body),
                Err("it is cut short".to_string())
            );
        }
        // A frame in it may ask to be dropped too.
        for (major, status) in [(3, 0x80), (4, 0x40)] {
            for (id, kept) in [
                (b"XABC", false),
                (b"WABC", false),
                (b"TABC", false),
                (b"TIT2", true),
                (b"TXXX", true),
                (b"WXXX", true),
            ] {
                let frame = |status| [&id[..], &[0, 0, 0, 1, status, 0, b'x']].concat();
                let read = |status| {
                    let body = [bare, &frame(status)].concat();
                    convert_chapter(major, b"CHAP", &body).unwrap()
                };
                let whole = [bare, &frame(0)].concat();
                assert_eq!(read(0), whole);
                assert_eq!(read(status), if kept { &whole[..] } else { bare });
            }
        }
        // Nothing of it is served if a part would be missing.
        let bad = [bare, b"TIT2\0\0\0\x09\0\0x"].concat();
        let why = convert_chapter(3, b"CHAP", &bad).unwrap_err();
        assert!(why.starts_with("in it, TIT2"), "{why}");
    }

    #[test]
    fn a_scan_converts_chapters_and_leaves_out_what_counts_bytes() {
        let chapter = [&b"ch\0"[..], &[1; 16]].concat();
        let frame = |id: &[u8; 4], body: &[u8]| {
            let size = u32::try_from(body.len()).unwrap().to_be_bytes();
            [&id[..], &size, &[0, 0], body].concat()
        };
        let mut body = frame(b"CHAP", &chapter);
        for id in [b"ASPI", b"SEEK", b"RBUF", b"RVAD", b"EQUA"] {
            body.extend(frame(id, b"data"));
        }
        let size = crate::mp3::syncsafe(u32::try_from(body.len()).unwrap());
        let tag = [&b"ID3\x03\0\0"[..], &size, &body].concat();
        let read = super::super::read_one(&tag);
        assert!(read.skipped.is_empty());
        assert_eq!(read.binary_tags.len(), 1);
        assert_eq!(read.binary_tags[0].key, "CHAP");
        let want = [&b"ch\0"[..], &[1; 8], &[0xFF; 8]].concat();
        assert_eq!(read.binary_tags[0].payload, want);
    }
}
