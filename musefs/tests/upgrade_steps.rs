//! The steps that the release notes give for credits in the old form, run as they stand there.
//! `scan --force` replaces edited tags, so they may reach no other file.
#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::process::Command;

use common::{make_flac, musefs};
use rusqlite::Connection;

/// The commands in the section on credits, one for each block.
fn commands() -> Vec<String> {
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/src/release-notes.md");
    let page = std::fs::read_to_string(page).unwrap();
    let (_, section) = page
        .split_once("#### Credits in MP3 and WAV files")
        .unwrap();
    let (section, _) = section
        .split_once("**Credits that 1.3.0 dropped.**")
        .unwrap();
    let blocks = section.split("```bash\n").skip(1);
    blocks
        .map(|b| b.split_once("```").unwrap().0.trim().to_string())
        .collect()
}

fn mp3() -> Vec<u8> {
    let people = b"\0producer\0Ann\0";
    let mut frame = b"IPLS\0\0\0".to_vec();
    frame.push(u8::try_from(people.len()).unwrap());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(people);
    let mut file = b"ID3\x03\0\0\0\0\0".to_vec();
    file.push(u8::try_from(frame.len()).unwrap());
    file.extend_from_slice(&frame);
    // Four frames of 128 kbit/s at 44.1 kHz.
    for _ in 0..4 {
        file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0]);
        file.resize(file.len() + 413, 0);
    }
    file
}

#[test]
fn the_steps_for_old_credits_reach_only_the_files_that_have_them() {
    let missing = |tool: &&str| Command::new(tool).arg("--version").output().is_err();
    if let Some(tool) = ["sqlite3", "perl", "xargs"].iter().find(|t| missing(t)) {
        assert!(std::env::var_os("CI").is_none(), "{tool} is not installed");
        eprintln!("skipped: {tool} is not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let music = dir.path().canonicalize().unwrap().join("music");
    // The first line of the MP3's name is a folder, and so is the path of a song that was there.
    for folder in ["album", "song.mp3", "later.mp3"] {
        std::fs::create_dir_all(music.join(folder)).unwrap();
        let name = music.join(folder).join("in it.flac");
        std::fs::write(name, make_flac(&["TITLE=t"], &[1; 64])).unwrap();
    }
    std::fs::write(music.join("other.flac"), make_flac(&["TMCL=x"], &[2; 64])).unwrap();
    for name in ["album\npart.mp3", "it's \"b\".mp3", "new.mp3"] {
        std::fs::write(music.join(name), mp3()).unwrap();
    }
    let db = dir.path().join("library.db");
    let scan = musefs()
        .args(["scan", "--db"])
        .arg(&db)
        .arg(&music)
        .output()
        .unwrap();
    assert!(scan.status.success(), "{scan:?}");

    // This one is a song when the list is made, and a folder again after that.
    let (later, aside) = (music.join("later.mp3"), dir.path().join("aside"));
    std::fs::rename(&later, &aside).unwrap();
    std::fs::write(&later, mp3()).unwrap();
    let scan = musefs()
        .args(["scan", "--db"])
        .arg(&db)
        .arg(&later)
        .output()
        .unwrap();
    assert!(scan.status.success(), "{scan:?}");

    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "DELETE FROM tags WHERE key = 'producer' AND track_id NOT IN
             (SELECT id FROM tracks WHERE CAST(backing_path AS TEXT) LIKE '%new.mp3');
         INSERT INTO tags (track_id, key, value, value_blob, ordinal)
             SELECT id, 'IPLS', '', X'0070726F647563657200416E6E00', 0 FROM tracks
             WHERE format = 'mp3' AND CAST(backing_path AS TEXT) NOT LIKE '%new.mp3';
         INSERT INTO tags (track_id, key, value, ordinal) SELECT id, 'edited', 'x', 0 FROM tracks;",
    )
    .unwrap();
    // A track whose file a folder has replaced since.
    let gone = music.join("song.mp3");
    let gone = gone.to_str().unwrap().as_bytes();
    let moved = conn
        .execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, backing_size,
                 backing_mtime_ns, backing_ctime_ns, updated_at)
             SELECT ?1, format, audio_offset, audio_length, backing_size, backing_mtime_ns,
                 backing_ctime_ns, updated_at FROM tracks WHERE format = 'mp3' LIMIT 1",
            [gone],
        )
        .unwrap();
    assert_eq!(moved, 1);
    conn.execute(
        "INSERT INTO tags (track_id, key, value, value_blob, ordinal)
             SELECT id, 'IPLS', '', X'0070726F647563657200416E6E00', 0 FROM tracks
             WHERE backing_path = ?1",
        [gone],
    )
    .unwrap();

    let commands = commands();
    assert_eq!(commands.len(), 3, "{commands:?}");
    let bin = Path::new(env!("CARGO_BIN_EXE_musefs")).parent().unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for (at, command) in commands.iter().enumerate() {
        if at == 2 {
            std::fs::remove_file(&later).unwrap();
            std::fs::rename(&aside, &later).unwrap();
        }
        let out = Command::new("sh")
            .args(["-c", command])
            .current_dir(dir.path())
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}: {out:?}");
        if at == 1 {
            let listed = String::from_utf8(out.stdout).unwrap();
            assert!(listed.contains("later.mp3\n"), "{listed}");
            assert!(!listed.contains("song.mp3"), "{listed}");
        }
    }

    let names = |sql: &str| -> Vec<String> {
        let mut rows = conn.prepare(sql).unwrap();
        let names = rows.query_map([], |r| r.get::<_, String>(0)).unwrap();
        let prefix = format!("{}/", music.display());
        names.map(|n| n.unwrap().replace(&prefix, "")).collect()
    };
    assert_eq!(
        names(
            "SELECT CAST(backing_path AS TEXT) FROM tracks JOIN tags ON track_id = tracks.id
             WHERE key = 'edited' ORDER BY 1"
        ),
        [
            "album/in it.flac",
            "later.mp3",
            "later.mp3/in it.flac",
            "new.mp3",
            "other.flac",
            "song.mp3/in it.flac"
        ]
    );
    assert_eq!(
        names(
            "SELECT CAST(backing_path AS TEXT) FROM tracks JOIN tags ON track_id = tracks.id
             WHERE key = 'producer' AND value = 'Ann' ORDER BY 1"
        ),
        ["album\npart.mp3", "it's \"b\".mp3", "new.mp3"]
    );
}
