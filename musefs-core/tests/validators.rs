//! Whether the files that musefs serves are built as they should be: their boxes, sizes and
//! checksums (#920). Players forgive a lot of that, so the decoders cannot tell.
//!
//! What a validator says of the served file, it has to say of the source too. The files are
//! those of the decoder test, undamaged. FLAC is not here, since that test runs `flac`.
//!
//! No tool sees everything, and a new version may see less, or word it in a way that is not
//! recognized here. So a second test damages served files, and the tools have to notice.
//!
//! Needs `ffmpeg` and `lame` for the files, and `ogginfo`, `opusinfo`, `mp3val`, `mediainfo`
//! and `exiftool`, so it is ignored by default. ExifTool reads no big-endian WAV (RIFX).

mod common;

use std::path::Path;

use common::encoded::{run, sources};
use musefs_core::{HeaderCache, Mode, read_at, scan_directory};
use musefs_db::{Db, NewArt, Tag, TrackArt};

/// The tools to ask about a file with that extension.
fn tools(ext: &str) -> &'static [&'static str] {
    match ext {
        "ogg" | "oga" => &["ogginfo"],
        "opus" => &["ogginfo", "opusinfo"],
        "mp3" => &["mp3val"],
        "m4a" => &["mediainfo", "exiftool"],
        "wav" => &["exiftool"],
        _ => &[],
    }
}

/// `line` with `#` for each word that has a digit in it: sizes and offsets differ between
/// two files with the same fault.
fn without_numbers(line: &str) -> String {
    let mut out = String::new();
    for part in line.split_inclusive(|c: char| !c.is_alphanumeric()) {
        let word = part.trim_end_matches(|c: char| !c.is_alphanumeric());
        if word.contains(|c: char| c.is_ascii_digit()) {
            out.push('#');
            out.push_str(&part[word.len()..]);
        } else {
            out.push_str(part);
        }
    }
    out
}

/// What `tool` has to say against the file at `path`.
fn complaints(tool: &str, path: &Path) -> Vec<String> {
    let args: &[&str] = match tool {
        "mediainfo" => &["--Full"],
        "exiftool" => &["-a", "-validate", "-warning", "-error"],
        _ => &[],
    };
    let path = path.to_str().unwrap();
    let out = run(tool, &[args, &[path]].concat());
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said).replace(path, "FILE");
    assert!(!said.trim().is_empty(), "{tool} says nothing of {path}");
    let mut found: Vec<String> = said
        .lines()
        .filter(|line| match tool {
            "mediainfo" => {
                let field = line.split(" : ").next().unwrap().to_lowercase();
                ["compliance", "conformance", "errors", "truncated"]
                    .iter()
                    .any(|word| field.contains(word))
            }
            // It misses the zeros behind the last frame of an ID3 tag in a WAV, if that is a
            // cover. They are padding, which a tag need not have.
            "exiftool" => {
                (line.starts_with("Warning") || line.starts_with("Error"))
                    && !line.ends_with("[minor] Missing ID3 terminating frame")
            }
            _ => line.contains("WARNING") || line.contains("ERROR"),
        })
        .map(|line| without_numbers(line.trim()))
        .collect();
    // `mp3val` always says 0. A crash has no code at all.
    if out.status.code() != Some(0) {
        found.push(format!("{}", out.status));
    }
    found
}

/// What `now` has that `before` does not. A fault that is there twice counts as two.
fn new_ones(before: &[String], now: Vec<String>) -> Vec<String> {
    let mut before = before.to_vec();
    now.into_iter()
        .filter(|said| match before.iter().position(|b| b == said) {
            Some(at) => {
                before.swap_remove(at);
                false
            }
            None => true,
        })
        .collect()
}

/// The one file in `dir` as musefs serves it: before any edit, with other tags, and with a
/// cover as well.
fn served(dir: &Path, cover: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let db = Db::open_in_memory().unwrap();
    scan_directory(&db, dir).unwrap();
    let id = db.list_tracks().unwrap().first().expect("refused").id;
    let serve = || {
        let resolved = HeaderCache::new(Mode::Synthesis).resolve(&db, id).unwrap();
        read_at(&resolved, &db, 0, resolved.total_len).unwrap()
    };
    let mut out = vec![("unedited", serve())];
    // Of odd and even length, for what is padded.
    db.replace_tags(
        id,
        &[
            Tag::new("title", "New title", 0),
            Tag::new("artist", "Björk", 0),
            Tag::new("artist", "Another", 1),
            Tag::new("comment", "A comment", 0),
            Tag::new("a_tag_of_ones_own", "value", 0),
        ],
    )
    .unwrap();
    out.push(("with other tags", serve()));
    let art_id = db
        .upsert_art(&NewArt {
            data: cover.to_vec(),
        })
        .unwrap();
    db.set_track_art(
        id,
        &[TrackArt {
            art_id,
            picture_type: 3,
            description: "Front".to_owned(),
            mime: "image/png".to_owned(),
            width: Some(300),
            height: Some(300),
            depth: 24,
            colors: 0,
            ordinal: 0,
        }],
    )
    .unwrap();
    out.push(("with a cover", serve()));
    out
}

struct Case {
    name: &'static str,
    ext: &'static str,
    source: Vec<u8>,
    served: Vec<(&'static str, Vec<u8>)>,
}

/// Every source that a tool here can look at, and what is served for it.
fn cases() -> Vec<Case> {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("cover.png");
    // Noise, so that it takes more than one page of an Ogg.
    let args = "-v error -f lavfi -i color=gray:s=300x300,format=rgb24,noise=alls=100 -frames:v 1";
    let mut args: Vec<&str> = args.split(' ').collect();
    args.push(png.to_str().unwrap());
    let made = run("ffmpeg", &args);
    assert!(made.status.success(), "{made:?}");
    let cover = std::fs::read(&png).unwrap();
    assert!(cover.len() > 65_536, "{}", cover.len());
    sources(dir.path())
        .into_iter()
        .filter(|(_, ext, _)| !tools(ext).is_empty())
        .map(|(name, ext, source)| {
            let music = tempfile::tempdir().unwrap();
            std::fs::write(music.path().join(format!("a.{ext}")), &source).unwrap();
            let served = served(music.path(), &cover);
            Case {
                name,
                ext,
                source,
                served,
            }
        })
        .collect()
}

/// What each tool says of `file`.
fn ask(ext: &str, file: &[u8]) -> Vec<(&'static str, Vec<String>)> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("a.{ext}"));
    std::fs::write(&path, file).unwrap();
    tools(ext)
        .iter()
        .map(|tool| (*tool, complaints(tool, &path)))
        .collect()
}

#[test]
#[ignore = "needs ffmpeg, lame, ogginfo, opusinfo, mp3val, mediainfo and exiftool"]
fn no_validator_finds_more_wrong_with_the_served_file_than_with_the_source() {
    let cases = cases();
    let mut failures: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = cases
            .iter()
            .map(|case| {
                scope.spawn(move || {
                    let mut before = ask(case.ext, &case.source);
                    if case.name == "mp3 free format" {
                        // `mp3val` does not know that for an MP3. With a tag in front it takes
                        // it for a broken one, whoever wrote the tag. So it has no part in this.
                        let said = before.pop().unwrap().1;
                        assert!(said[0].contains("Unknown file format"), "{said:?}");
                    }
                    let mut wrong = Vec::new();
                    for (how, file) in &case.served {
                        for ((tool, now), (_, before)) in
                            ask(case.ext, file).into_iter().zip(&before)
                        {
                            for new in new_ones(before, now) {
                                wrong.push(format!("{}, {how}: {tool}: {new}", case.name));
                            }
                        }
                    }
                    wrong
                })
            })
            .collect();
        running
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    failures.sort();
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Where `needle` is in `file`, the first time.
fn find(file: &[u8], needle: &[u8]) -> usize {
    let at = file.windows(needle.len()).position(|w| w == needle);
    at.unwrap_or_else(|| panic!("no {:?}", String::from_utf8_lossy(needle)))
}

/// Where each page of an Ogg starts.
fn pages(file: &[u8]) -> Vec<usize> {
    let starts = file.windows(4).enumerate().filter(|(_, w)| w == b"OggS");
    starts.map(|(at, _)| at).collect()
}

type Damage = fn(&mut Vec<u8>);

/// The kind of file, what is done to it, and which tools have to notice.
const DAMAGES: &[(&str, &str, Damage, &[&str])] = &[
    (
        "ogg oga opus",
        "a wrong checksum",
        |f| {
            let at = pages(f)[1] + 22;
            f[at] ^= 1;
        },
        &["ogginfo", "opusinfo"],
    ),
    (
        "ogg oga opus",
        "a page that is missing",
        |f| {
            let pages = pages(f);
            f.drain(pages[2]..pages[3]);
        },
        &["ogginfo", "opusinfo"],
    ),
    (
        "mp3",
        "a tag that is a byte longer than it says",
        |f| f[9] -= 1,
        &["mp3val"],
    ),
    (
        "mp3",
        "a second tag",
        |f| {
            let size = f[6..10].iter().fold(0, |n, b| n << 7 | usize::from(*b));
            let tag = f[..10 + size].to_vec();
            f.splice(0..0, tag);
        },
        &["mp3val"],
    ),
    (
        "m4a",
        "an ilst that is longer than its parent",
        |f| {
            let at = find(f, b"ilst") - 1;
            f[at] += 4;
        },
        &["mediainfo", "exiftool"],
    ),
    (
        "m4a",
        "a moov that is there twice",
        |f| {
            let at = find(f, b"moov") - 4;
            let size = u32::from_be_bytes(f[at..at + 4].try_into().unwrap()) as usize;
            f.extend_from_within(at..at + size);
        },
        &["exiftool"],
    ),
    (
        "wav",
        "a RIFF that is two bytes too long",
        |f| {
            let size = u32::from_le_bytes(f[4..8].try_into().unwrap()) + 2;
            f[4..8].copy_from_slice(&size.to_le_bytes());
        },
        &["exiftool"],
    ),
    (
        "wav",
        "a tag that is two bytes longer than it is",
        |f| {
            let at = find(f, b"id3 ") + 4;
            let size = u32::from_le_bytes(f[at..at + 4].try_into().unwrap()) + 2;
            f[at..at + 4].copy_from_slice(&size.to_le_bytes());
        },
        &["exiftool"],
    ),
];

#[test]
#[ignore = "needs ffmpeg, lame, ogginfo, opusinfo, mp3val, mediainfo and exiftool"]
fn the_validators_notice_damage() {
    let cases = cases();
    let mut missed: Vec<String> = std::thread::scope(|scope| {
        let running: Vec<_> = DAMAGES
            .iter()
            .map(|&(exts, what, damage, noticed_by)| {
                let cases = &cases;
                scope.spawn(move || {
                    let mut missed = Vec::new();
                    for ext in exts.split(' ') {
                        let case = cases.iter().find(|case| case.ext == ext).unwrap();
                        let (_, file) = &case.served[1];
                        let mut damaged = file.clone();
                        damage(&mut damaged);
                        let before = ask(ext, file);
                        for ((tool, now), (_, before)) in
                            ask(ext, &damaged).into_iter().zip(&before)
                        {
                            if noticed_by.contains(&tool) && new_ones(before, now).is_empty() {
                                missed.push(format!("{}, {what}: {tool}", case.name));
                            }
                        }
                    }
                    missed
                })
            })
            .collect();
        running
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    missed.sort();
    assert!(missed.is_empty(), "not noticed:\n{}", missed.join("\n"));
}
