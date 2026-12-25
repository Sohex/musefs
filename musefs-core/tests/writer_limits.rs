//! What a writer accepts, the mount can open (#870).
//!
//! `data/limit_cases.json` says of rows at each limit whether a file with them opens. The
//! mount is held to it here, and so is `python-musefs` in
//! `contrib/python-musefs/tests/test_limit_cases.py`. The scan makes its rows from a file,
//! so it is held to the mount directly: what it stores has to open.

mod common;

use std::path::Path;

use common::{
    make_flac, picture_block_body, streaminfo_body, vorbis_comment_body, write_flac, write_m4a,
    write_mp3, write_ogg, write_oggflac_with_art, write_wav,
};
use musefs_core::{HeaderCache, Mode, read_at, scan_directory};
use musefs_db::Db;
use musefs_format::fuzz_check::fixtures::MP3_FIXTURE_AUDIO;
use rusqlite::{Connection, params};
use serde_json::Value;

/// Whether the one track of the store opens, and a reason if it does not.
fn opens(db: &Db) -> Result<(), String> {
    let id = db.list_tracks().unwrap()[0].id;
    let resolved =
        (HeaderCache::new(Mode::Synthesis).resolve(db, id)).map_err(|e| e.to_string())?;
    let end = resolved.total_len;
    for at in [0, end - 1] {
        let read = read_at(&resolved, db, at, 1).map_err(|e| e.to_string())?;
        assert_eq!(read.len(), 1);
    }
    Ok(())
}

fn write_file(dir: &Path, format: &str) {
    let audio = [0x11; 64];
    let picture = picture_block_body(b"picture");
    match format {
        "flac" => write_flac(&dir.join("a.flac"), &[], &audio),
        "mp3" => write_mp3(&dir.join("a.mp3"), MP3_FIXTURE_AUDIO),
        "m4a" => write_m4a(&dir.join("a.m4a"), &audio),
        "opus" => write_ogg(&dir.join("a.opus"), &audio),
        "oggflac" => write_oggflac_with_art(&dir.join("a.oga"), &[], &picture, &audio),
        "wav" => write_wav(&dir.join("a.wav"), &audio),
        other => panic!("no such format: {other}"),
    };
}

fn number(value: &Value) -> usize {
    usize::try_from(value.as_u64().unwrap()).unwrap()
}

fn add_rows(conn: &Connection, case: &Value) {
    let each = |kind: &str| case[kind].as_array().cloned().unwrap_or_default();
    conn.execute_batch("BEGIN; DELETE FROM tags; DELETE FROM track_art")
        .unwrap();
    let mut tag = conn
        .prepare("INSERT INTO tags (track_id, key, value, value_blob, ordinal) VALUES (1, ?1, ?2, ?3, ?4)")
        .unwrap();
    for row in each("text") {
        let value = "v".repeat(number(&row[1]));
        for ordinal in 0..number(&row[2]) {
            let key = row[0].as_str().unwrap();
            tag.execute(params![key, value, None::<Vec<u8>>, ordinal as u64])
                .unwrap();
        }
    }
    for row in each("binary") {
        let value = vec![7u8; number(&row[1])];
        for ordinal in 0..number(&row[2]) {
            let key = row[0].as_str().unwrap();
            tag.execute(params![key, "", value, ordinal as u64])
                .unwrap();
        }
    }
    for (nth, row) in each("art").iter().enumerate() {
        let len = number(&row[0]);
        conn.execute(
            "INSERT INTO art (id, sha256, byte_len, data) VALUES (100 + ?1, printf('%064x', ?1), ?2, zeroblob(?2))",
            params![nth as u64, len as u64],
        )
        .unwrap();
        for ordinal in 0..number(&row[2]) {
            conn.execute(
                "INSERT INTO track_art (track_id, art_id, mime, description, ordinal) VALUES (1, 100 + ?1, 'image/png', ?2, ?3)",
                params![nth as u64, "d".repeat(number(&row[1])), ordinal as u64],
            )
            .unwrap();
        }
    }
    conn.execute_batch("COMMIT").unwrap();
}

#[test]
fn the_mount_opens_what_the_shared_table_says() {
    let table = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/limit_cases.json");
    let table: Value = serde_json::from_slice(&std::fs::read(table).unwrap()).unwrap();
    let mut wrong = Vec::new();
    for case in table["cases"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        std::fs::create_dir(&music).unwrap();
        write_file(&music, case["format"].as_str().unwrap());
        let db = Db::open(dir.path().join("s.db")).unwrap();
        let stats = scan_directory(&db, &music).unwrap();
        assert_eq!((stats.scanned, stats.failed), (1, 0), "{}", case["name"]);
        add_rows(&Connection::open(dir.path().join("s.db")).unwrap(), case);
        let found = opens(&db);
        if found.is_ok() != case["opens"].as_bool().unwrap() {
            wrong.push(format!("{}: {found:?}", case["name"]));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Files with ever more in them: the scan either names one as failed, or stores what opens.
#[test]
fn what_a_scan_stores_opens() {
    let audio = [0x11; 64];
    let flac = |tags: usize, pictures: usize, first: &str| {
        let mut comments: Vec<String> = (0..tags).map(|n| format!("K{}=v", n % 9)).collect();
        if !first.is_empty() {
            comments.push(first.to_owned());
        }
        let comments: Vec<&str> = comments.iter().map(String::as_str).collect();
        let mut blocks = vec![
            (0, streaminfo_body()),
            (4, vorbis_comment_body("", &comments)),
        ];
        let picture = picture_block_body(b"p");
        blocks.extend((0..pictures).map(|_| (6, picture.clone())));
        make_flac(&blocks, &audio)
    };
    // With an empty vendor string, the file has room for more than the one musefs makes.
    let room = 0x00FF_FFFF - 8 - 4 - "LYRICS=".len();
    let lyrics = |len: usize| format!("LYRICS={}", "v".repeat(len));
    let application = |count: usize| {
        let mut blocks = vec![(0, streaminfo_body())];
        blocks.extend((0..count).map(|_| (2, b"musfdata".to_vec())));
        make_flac(&blocks, &audio)
    };
    let mut wrong = Vec::new();
    for (name, file, fits) in [
        ("4096 tags", flac(4096, 0, ""), true),
        ("4097 tags", flac(4097, 0, ""), false),
        ("4096 pictures", flac(0, 4096, ""), true),
        ("4097 pictures", flac(0, 4097, ""), false),
        ("4096 binary tags", application(4096), true),
        ("4097 binary tags", application(4097), false),
        ("lyrics that just fit", flac(0, 0, &lyrics(room - 6)), true),
        ("lyrics too long", flac(0, 0, &lyrics(room - 5)), false),
        ("the longest lyrics", flac(0, 0, &lyrics(room)), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.flac"), file).unwrap();
        let db = Db::open_in_memory().unwrap();
        let stats = scan_directory(&db, dir.path()).unwrap();
        let stored = db.list_tracks().unwrap().len();
        let result = match (stats.failed, stored) {
            (1, 0) => "refused".to_owned(),
            (0, 1) => {
                opens(&db).map_or_else(|e| format!("does not open: {e}"), |()| "opens".into())
            }
            other => format!("{other:?}"),
        };
        if result != if fits { "opens" } else { "refused" } {
            wrong.push(format!("{name}: {result}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
