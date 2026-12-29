//! Files from real encoders, for the tests that ask other programs about them.

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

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
    // Frames shorter than an ID3v1 tag, of 104 and 72 bytes. The second is so small a file
    // that with a tag ffmpeg takes a Xing header for wrong, and plays the padding too.
    (
        "mp3 32k",
        "mp3",
        "-c:a libmp3lame -b:a 32k -id3v2_version 0",
    ),
    (
        "mp3 8k",
        "mp3",
        "-ar 8000 -ac 1 -c:a libmp3lame -b:a 8k -write_xing 0 -id3v2_version 0",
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

/// Run it to its end. That it is missing fails the test.
pub fn run(program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"))
}

/// One and a half seconds of noise and tones, encoded as each source.
pub fn sources(dir: &Path) -> Vec<(&'static str, &'static str, Vec<u8>)> {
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
