//! Real files, damaged or made ambiguous, through decoders that know nothing of musefs
//! (#857, #858, #859, #860): what one of them plays of the source, it has to play of the
//! served file too, or the scan has to refuse the file.
//!
//! A byte comparison cannot tell this. Where the audio lies is musefs's own reading of the
//! file, and here that reading is what may be wrong.
//!
//! Needs `ffmpeg`, `lame`, `flac`, `mpg123`, `sox`, `faad` and `opusdec`, so it is ignored
//! by default. `MUSEFS_DECODERS_SEED` takes the seeds to run, and
//! `MUSEFS_DECODERS_KEEP` a directory for the files of each failure.

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use musefs_core::{HeaderCache, Mode, read_at, scan_directory};
use musefs_db::{Db, Tag};
use musefs_format::fuzz_check::fixtures::{id3v1_trailer, id3v24_text_tag, with_id3v24_footer};

/// Each source: its name, extension, and how it is encoded.
const SOURCES: &[(&str, &str, &str)] = &[
    (
        "mp3 cbr",
        "mp3",
        "-c:a libmp3lame -b:a 128k -id3v2_version 0",
    ),
    ("mp3 vbr", "mp3", "-c:a libmp3lame -q:a 4 -id3v2_version 0"),
    (
        "mp3 without Xing",
        "mp3",
        "-c:a libmp3lame -b:a 96k -write_xing 0 -id3v2_version 0",
    ),
    ("mpeg layer 2", "mp3", "-c:a mp2 -b:a 160k -f mp2"),
    ("mp3 free format", "mp3", "lame"),
    ("flac", "flac", "-c:a flac"),
    ("ogg flac", "oga", "-c:a flac -f ogg"),
    ("vorbis", "ogg", "-c:a libvorbis"),
    ("opus", "opus", "-c:a libopus"),
    ("aac", "m4a", "-c:a aac"),
    ("aac faststart", "m4a", "-c:a aac -movflags +faststart"),
    ("aac chapters", "m4a", "chapters"),
    ("alac", "m4a", "-c:a alac"),
    ("wav 16", "wav", "-c:a pcm_s16le"),
    ("wav 24", "wav", "-c:a pcm_s24le"),
    ("wav float", "wav", "-c:a pcm_f32le"),
];

/// SplitMix64: the same damage for the same seed, everywhere.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

fn run(program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"))
}

/// One and a half seconds of noise and tones, encoded as each source.
fn sources(dir: &Path) -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let at = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let pcm = at("in.wav");
    let tone = "aevalsrc=0.3*sin(440*2*PI*t)+0.2*random(0)|0.3*sin(554*2*PI*t)+0.1*random(1):s=44100:d=1.5";
    let made = run(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            tone,
            "-c:a",
            "pcm_s16le",
            &pcm,
        ],
    );
    assert!(made.status.success(), "{made:?}");
    let chapters = at("chapters");
    let mut listed = ";FFMETADATA1\n".to_owned();
    for n in 0..3 {
        let (start, end) = (n * 500, n * 500 + 500);
        writeln!(
            listed,
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={end}\ntitle=c{n}"
        )
        .unwrap();
    }
    std::fs::write(&chapters, listed).unwrap();

    SOURCES
        .iter()
        .enumerate()
        .map(|(n, &(name, ext, how))| {
            let out = at(&format!("{n}.{ext}"));
            let made = match how {
                "lame" => run(
                    "lame",
                    &["--quiet", "--freeformat", "-b", "200", &pcm, &out],
                ),
                "chapters" => run(
                    "ffmpeg",
                    &[
                        "-v",
                        "error",
                        "-i",
                        &pcm,
                        "-i",
                        &chapters,
                        "-map_metadata",
                        "1",
                        "-c:a",
                        "aac",
                        &out,
                    ],
                ),
                _ => {
                    let mut args = vec!["-v", "error", "-i", &pcm];
                    args.extend(how.split(' '));
                    args.push(&out);
                    run("ffmpeg", &args)
                }
            };
            assert!(made.status.success(), "{name}: {made:?}");
            (name, ext, std::fs::read(&out).unwrap())
        })
        .collect()
}

/// Where `needle` first is in `file`.
fn find(file: &[u8], needle: &[u8]) -> usize {
    let at = file.windows(needle.len()).position(|w| w == needle);
    at.unwrap_or_else(|| panic!("no {:?}", String::from_utf8_lossy(needle)))
}

fn put(file: &mut [u8], at: usize, bytes: &[u8]) {
    file[at..at + bytes.len()].copy_from_slice(bytes);
}

fn le(file: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(file[at..at + 4].try_into().unwrap())
}

fn be(file: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(file[at..at + 4].try_into().unwrap())
}

/// The checksum of an Ogg page (RFC 3533 §6), whose own field is zero.
fn ogg_crc(page: &[u8]) -> u32 {
    page.iter().fold(0, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte) << 24, |crc, _| {
            crc << 1 ^ if crc >> 31 == 1 { 0x04C1_1DB7 } else { 0 }
        })
    })
}

/// What can be done to a file: a name, whether the scan may refuse it then, and how. One
/// that does not fit the format leaves the file as it is.
type Damage = (&'static str, bool, fn(&mut Vec<u8>, &str, &mut Rng));

const DAMAGES: &[Damage] = &[
    ("nothing", false, |_, _, _| {}),
    ("the audio spells TAG", false, |f, ext, _| {
        // Of an M4A, the audio ends where `mdat` does.
        let end = if ext == "m4a" {
            let mdat = find(f, b"mdat") - 4;
            mdat + be(f, mdat) as usize
        } else {
            f.len()
        };
        put(f, end - 128, b"TAG");
    }),
    (
        "an ID3v2 tag in front, and the audio spells TAG",
        false,
        |f, ext, _| {
            if ext != "m4a" {
                let at = f.len() - 128;
                put(f, at, b"TAG");
                f.splice(0..0, id3v24_text_tag(&[("title", "Old")]));
            }
        },
    ),
    (
        "an ID3v2 tag in front, and an ID3v1 tag",
        false,
        |f, ext, _| {
            if ext != "m4a" {
                f.splice(0..0, id3v24_text_tag(&[("title", "Old")]));
            }
            f.extend(id3v1_trailer());
        },
    ),
    ("tags of three kinds at the end", false, |f, _, _| {
        f.extend(with_id3v24_footer(&id3v24_text_tag(&[("title", "Old")])));
        f.extend(id3v1_trailer());
    }),
    ("the end is missing", true, |f, _, rng| {
        let gone = 1 + rng.below(3000);
        f.truncate(f.len() - gone);
    }),
    ("junk at the end", true, |f, _, rng| {
        let len = 1 + rng.below(400);
        f.extend((0..len).map(|_| rng.byte()));
    }),
    ("zeros at the end", true, |f, _, rng| {
        let len = f.len() + 1 + rng.below(5000);
        f.resize(len, 0);
    }),
    ("a wrong byte near the front", true, |f, _, rng| {
        let at = rng.below(600);
        f[at] = rng.byte();
    }),
    ("a wrong byte near the end", true, |f, _, rng| {
        let at = f.len() - 1 - rng.below(600);
        f[at] = rng.byte();
    }),
    ("a wrong byte somewhere", true, |f, _, rng| {
        let at = rng.below(f.len());
        f[at] = rng.byte();
    }),
    ("a wrong length", true, |f, ext, rng| match ext {
        "wav" => {
            let at = find(f, b"data") + 4;
            let len = le(f, at);
            let wrong = [0, 1, len / 2, len - 3, len + 1, len + 5000, u32::MAX];
            let wrong = wrong[rng.below(wrong.len())];
            put(f, at, &wrong.to_le_bytes());
            if rng.below(2) == 0 {
                put(f, 4, &wrong.saturating_add(36).to_le_bytes());
            }
        }
        "m4a" => {
            // What `mdat` loses goes to a box of its own, so that the rest can be read.
            let at = find(f, b"mdat") - 4;
            let len = be(f, at);
            let gone = 8 + u32::try_from(rng.below(len as usize - 16)).unwrap();
            let split = at + (len - gone) as usize;
            put(f, at, &(len - gone).to_be_bytes());
            let head = [&gone.to_be_bytes()[..], b"free"].concat();
            put(f, split, &head);
        }
        "oga" => {
            put(
                f,
                28 + 7,
                &u16::try_from(rng.below(9)).unwrap().to_be_bytes(),
            );
            put(f, 22, &[0; 4]);
            let page = 28 + usize::from(f[27]);
            let crc = ogg_crc(&f[..page]);
            put(f, 22, &crc.to_le_bytes());
        }
        _ => {}
    }),
    (
        "two of what there should be one of",
        true,
        |f, ext, rng| match ext {
            "wav" => {
                let samples = u32::try_from(2 + 6 * rng.below(5000)).unwrap();
                let chunk = |len: u32| {
                    let body = (0..len).map(|n| (n * 7).to_le_bytes()[0]);
                    [&b"data"[..], &len.to_le_bytes()]
                        .concat()
                        .into_iter()
                        .chain(body)
                };
                let at = if rng.below(2) == 0 {
                    f.len()
                } else {
                    find(f, b"data")
                };
                f.splice(at..at, chunk(samples));
                let form = u32::try_from(f.len() - 8).unwrap();
                put(f, 4, &form.to_le_bytes());
            }
            "m4a" => {
                let extra = [&12u32.to_be_bytes()[..], b"mdat", b"more"].concat();
                f.extend(extra);
            }
            _ => {}
        },
    ),
    ("a wrong number in a sample table", true, |f, ext, rng| {
        if ext == "m4a" {
            let table: &[u8; 4] = [b"stco", b"stsz", b"stsc"][rng.below(3)];
            let at = find(f, table) + 12 + rng.below(16);
            let old = f[at];
            f[at] = old ^ (1 << rng.below(8));
        }
    }),
];

/// What `decoder` makes of the file at `path`: how much, and a digest of it. `None` if it
/// does not play it.
fn decode(decoder: &str, path: &str) -> Option<(usize, u64)> {
    use std::hash::{DefaultHasher, Hasher};
    let out = match decoder {
        "ffmpeg" => run(
            "ffmpeg",
            &[
                "-v", "quiet", "-i", path, "-map", "0:a:0", "-f", "s32le", "-",
            ],
        ),
        "ffmpeg packets" => run(
            "ffmpeg",
            &[
                "-v", "quiet", "-i", path, "-map", "0:a:0", "-c", "copy", "-f", "data", "-",
            ],
        ),
        "mpg123" => run("mpg123", &["-q", "-s", path]),
        "flac" => run(
            "flac",
            &[
                "-d",
                "-c",
                "-s",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                path,
            ],
        ),
        "sox" => run("sox", &["-V1", "-D", path, "-t", "raw", "-"]),
        "faad" => run("faad", &["-q", "-w", "-f", "2", path]),
        "opusdec" => run("opusdec", &["--quiet", "--no-dither", path, "-"]),
        _ => unreachable!("{decoder}"),
    };
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    let mut digest = DefaultHasher::new();
    digest.write(&out.stdout);
    Some((out.stdout.len(), digest.finish()))
}

/// The decoders to ask about `file`.
///
/// Not every one tells the end of the audio from a tag. What ffmpeg calls the packets of
/// an MP3 or a FLAC has the tags at its end, and `sox` plays the last frame of an MP3 only
/// if more bytes follow it, and a WAV with a tag in front as an MP3. Samples in floating
/// point it scales otherwise if 5 to 7 stray bytes follow them. And of a WAV with zeros
/// after its form, version 14.7.0.9 plays other bytes than its `data` chunk holds.
fn decoders(name: &str, ext: &str, file: &[u8]) -> Vec<&'static str> {
    let mut decoders = vec!["ffmpeg"];
    decoders.extend(match ext {
        "mp3" => &["mpg123"][..],
        "flac" => &["flac", "sox"],
        "oga" => &["ffmpeg packets", "flac"],
        "wav" if !file.starts_with(b"RIFF") || name == "wav float" => &["ffmpeg packets"],
        "wav" if file.ends_with(&[0; 8]) => &["ffmpeg packets"],
        "ogg" | "wav" => &["ffmpeg packets", "sox"],
        "opus" => &["ffmpeg packets", "opusdec"],
        _ if name == "alac" => &["ffmpeg packets"],
        _ => &["ffmpeg packets", "faad"],
    });
    decoders
}

/// The file as musefs serves it with new tags, or `None` if the scan refuses it.
fn served(dir: &Path) -> Option<Vec<u8>> {
    let db = Db::open_in_memory().unwrap();
    scan_directory(&db, dir).unwrap();
    let tracks = db.list_tracks().unwrap();
    let id = tracks.first()?.id;
    db.replace_tags(id, &[Tag::new("title", "New title", 0)])
        .unwrap();
    let resolved = HeaderCache::new(Mode::Synthesis).resolve(&db, id).unwrap();
    Some(read_at(&resolved, &db, 0, resolved.total_len).unwrap())
}

/// Copy files that something is wrong with to `MUSEFS_DECODERS_KEEP`, if that is set, and
/// tell under which name.
fn keep(dir: &Path, ext: &str, files: &[(&Path, &str)]) -> String {
    let Some(to) = std::env::var_os("MUSEFS_DECODERS_KEEP") else {
        return String::new();
    };
    std::fs::create_dir_all(&to).unwrap();
    // Without the dot that hides it.
    let name = dir.file_name().unwrap().to_str().unwrap();
    let stem = name.trim_start_matches('.');
    for (from, what) in files {
        std::fs::copy(from, Path::new(&to).join(format!("{stem}.{what}.{ext}"))).unwrap();
    }
    format!(" ({stem})")
}

/// What is wrong, if anything is, and whether the scan took the file.
fn check(name: &str, ext: &str, file: &[u8], may_refuse: bool) -> (Vec<String>, bool) {
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().join("music");
    std::fs::create_dir(&music).unwrap();
    let source = music.join(format!("a.{ext}"));
    std::fs::write(&source, file).unwrap();
    let Some(bytes) = served(&music) else {
        if may_refuse {
            return (vec![], false);
        }
        let kept = keep(dir.path(), ext, &[(&source, "source")]);
        return (vec![format!("refused{kept}")], false);
    };
    let out = dir.path().join(format!("served.{ext}"));
    std::fs::write(&out, bytes).unwrap();
    let wrong = decoders(name, ext, file).into_iter().filter_map(|decoder| {
        let was = decode(decoder, source.to_str().unwrap())?;
        let now = decode(decoder, out.to_str().unwrap());
        (now != Some(was)).then(|| {
            let now = now.map_or(0, |(len, _)| len);
            format!(
                "{decoder} plays {} bytes of the source and {now} of the served",
                was.0
            )
        })
    });
    let mut wrong: Vec<String> = wrong.collect();
    if !wrong.is_empty() {
        let kept = keep(dir.path(), ext, &[(&source, "source"), (&out, "served")]);
        for w in &mut wrong {
            w.push_str(&kept);
        }
    }
    (wrong, true)
}

#[test]
#[ignore = "needs ffmpeg, lame, flac, mpg123, sox, faad and opusdec"]
fn every_decoder_plays_the_served_file_as_it_plays_the_source() {
    let seeds: Vec<u64> = std::env::var("MUSEFS_DECODERS_SEED")
        .unwrap_or_else(|_| "0 1 3 11".to_owned())
        .split_whitespace()
        .map(|seed| seed.parse().unwrap())
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let sources = sources(dir.path());
    let mut cases = Vec::new();
    for &seed in &seeds {
        for (s, (name, ext, file)) in sources.iter().enumerate() {
            for (d, &(what, may_refuse, damage)) in DAMAGES.iter().enumerate() {
                let mut rng = Rng(seed * 1000 + (s * DAMAGES.len() + d) as u64);
                let mut damaged = file.clone();
                damage(&mut damaged, ext, &mut rng);
                // Once is enough of what no seed changes.
                if (damaged == *file && d > 0) || (!may_refuse && seed != seeds[0]) {
                    continue;
                }
                cases.push((
                    format!("{name}, {what}, seed {seed}"),
                    *name,
                    *ext,
                    damaged,
                    may_refuse,
                ));
            }
        }
    }
    let (next, taken) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some((what, name, ext, file, may_refuse)) =
                    cases.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let (wrong, accepted) = check(name, ext, file, *may_refuse);
                    taken.fetch_add(usize::from(accepted), Ordering::Relaxed);
                    for wrong in wrong {
                        failures.lock().unwrap().push(format!("{what}: {wrong}"));
                    }
                }
            });
        }
    });
    let taken = taken.into_inner();
    eprintln!("{} files, of which the scan took {taken}", cases.len());
    // A scan that refused everything would pass too.
    assert!(taken * 2 > cases.len());
    let mut failures = failures.into_inner().unwrap();
    failures.sort();
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
