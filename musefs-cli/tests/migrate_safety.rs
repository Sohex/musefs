//! `musefs migrate` on stores of every shape it can be given: whatever happens, there is
//! afterwards a store that opens, with all in it that could be kept, or the store as it was.
//!
//! Each seed makes a store of an older version, does a few things to it that an old
//! musefs or another writer could have done, and works out by itself what must come of
//! it. What came of it is read with plain SQL, not with the code under test.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use musefs_cli::{Cli, Command, run_migrate};
use musefs_db::{Db, LATEST_VERSION};
use rusqlite::types::Value;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap()
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Picture {
    description: String,
    mime: String,
    size: (Option<i64>, Option<i64>),
    data: Vec<u8>,
}

/// What a user has in a store, whatever its version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Content {
    tracks: BTreeMap<i64, Vec<u8>>,
    /// Track, key, whether it is binary, ordinal, and value.
    tags: BTreeSet<(i64, String, bool, i64, Vec<u8>)>,
    pictures: BTreeMap<(i64, i64), Picture>,
}

impl Content {
    fn read(path: &Path) -> Content {
        let conn = Connection::open(path).unwrap();
        let version = user_version(path);
        let mut content = Content::default();
        let mut rows = conn
            .prepare("SELECT id, CAST(backing_path AS BLOB) FROM tracks")
            .unwrap();
        for row in rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap() {
            let (id, path) = row.unwrap();
            content.tracks.insert(id, path);
        }
        let sql = "SELECT track_id, key, value_blob IS NOT NULL, ordinal,
                          coalesce(value_blob, CAST(value AS BLOB)) FROM tags";
        let mut rows = conn.prepare(sql).unwrap();
        content.tags = rows
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let of = if version < 4 { "art" } else { "track_art" };
        let sql = format!(
            "SELECT track_id, ordinal, description, {of}.mime, {of}.width, {of}.height, data
             FROM track_art JOIN art ON art.id = art_id"
        );
        let mut rows = conn.prepare(&sql).unwrap();
        content.pictures = rows
            .query_map([], |r| {
                let picture = Picture {
                    description: r.get(2)?,
                    mime: r.get(3)?,
                    size: (r.get(4)?, r.get(5)?),
                    data: r.get(6)?,
                };
                Ok(((r.get(0)?, r.get(1)?), picture))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        content
    }
}

/// Every row of every table, and the schema: equal for a store nothing was done to.
fn dump(path: &Path) -> Vec<(String, Vec<Vec<Value>>)> {
    let conn = Connection::open(path).unwrap();
    let mut names = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let names: Vec<String> = names
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let rows = |sql: &str| -> Vec<Vec<Value>> {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |r| (0..columns).map(|c| r.get(c)).collect())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let schema = "SELECT type, name, sql FROM sqlite_master ORDER BY type, name";
    let mut all = vec![
        ("version".to_owned(), rows("PRAGMA user_version")),
        ("schema".to_owned(), rows(schema)),
    ];
    for name in names {
        let found = rows(&format!("SELECT rowid, * FROM \"{name}\" ORDER BY rowid"));
        all.push((name, found));
    }
    all
}

/// Whether the store is as it is, down to how it keeps its journal.
fn journal_mode(path: &Path) -> String {
    let conn = Connection::open(path).unwrap();
    conn.pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap()
}

fn user_version(path: &Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

fn digest(data: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::new();
    for byte in Sha256::digest(data) {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fate {
    Upgrades,
    NeedsRepair,
    /// The upgrade cannot be done, or not without someone deciding something.
    Refused,
}

struct Store {
    conn: Connection,
    version: i64,
    /// What must be there after the upgrade.
    kept: Content,
    fate: Fate,
    did: Vec<&'static str>,
    pictures: u8,
    /// Tracks whose version is to be the largest there is.
    full: Vec<i64>,
    /// Deleting a tag moves no version.
    silent: bool,
}

impl Store {
    fn new(path: &Path, version: i64) -> Store {
        musefs_db::seed_store_at_version(path, version).unwrap();
        let conn = Connection::open(path).unwrap();
        // As a writer that switched them off left it.
        conn.execute_batch("PRAGMA ignore_check_constraints = ON; PRAGMA foreign_keys = OFF")
            .unwrap();
        Store {
            conn,
            version,
            kept: Content::default(),
            fate: Fate::Upgrades,
            did: Vec::new(),
            pictures: 0,
            full: Vec::new(),
            silent: false,
        }
    }

    fn did(&mut self, what: &'static str, fate: Fate) {
        self.did.push(what);
        self.fate = self.fate.max(fate);
    }

    fn sql(&self, sql: &str, values: &[&dyn rusqlite::ToSql]) -> i64 {
        self.conn.execute(sql, values).unwrap();
        self.conn.last_insert_rowid()
    }

    fn track(&mut self) -> i64 {
        let path = format!("/lib/{}.flac", self.kept.tracks.len());
        let id = self.sql(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length,
                 backing_size, backing_mtime_ns, updated_at)
             VALUES (?1, 'flac', 0, 9, 9, 5, 5)",
            &[&path],
        );
        self.kept.tracks.insert(id, path.into_bytes());
        id
    }

    fn tag(&mut self, track: i64, key: &str, value: &str) {
        let at = i64::try_from(self.kept.tags.len()).unwrap();
        self.sql(
            "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?1, ?2, ?3, ?4)",
            params![track, key, value, at],
        );
        let tag = (track, key.to_owned(), false, at, value.into());
        self.kept.tags.insert(tag);
    }

    fn picture_bytes(&mut self) -> Vec<u8> {
        self.pictures += 1;
        vec![self.pictures; 3000]
    }

    fn art(&self, sha: &str, picture: &Picture) -> i64 {
        self.sql(
            "INSERT INTO art (sha256, mime, width, height, byte_len, data)
             VALUES (?1, ?2, ?3, ?4, length(?5), ?5)",
            params![
                sha,
                picture.mime,
                picture.size.0,
                picture.size.1,
                picture.data
            ],
        )
    }

    fn link(&mut self, track: i64, art: i64, picture: Picture) {
        let at = (0..1000)
            .find(|at| {
                let count = "SELECT count(*) FROM track_art WHERE track_id = ?1 AND ordinal = ?2";
                self.conn
                    .query_row(count, [track, *at], |r| r.get::<_, i64>(0))
                    .unwrap()
                    == 0
            })
            .unwrap();
        self.sql(
            "INSERT INTO track_art (track_id, art_id, description, ordinal)
             VALUES (?1, ?2, ?3, ?4)",
            params![track, art, picture.description, at],
        );
        self.kept.pictures.insert((track, at), picture);
    }

    /// One thing that can have happened to a store.
    fn mishap(&mut self, rng: &mut Rng) {
        let tracks: Vec<i64> = self.kept.tracks.keys().copied().collect();
        let track = tracks[rng.below(tracks.len())];
        let picture = |data: Vec<u8>, mime: &str, size: i64| Picture {
            description: "cover".into(),
            mime: mime.into(),
            size: (Some(size), Some(size)),
            data,
        };
        match rng.below(12) {
            0 => {
                let key = format!("bad\0{}", self.did.len());
                self.sql(
                    "INSERT INTO tags (track_id, key, value) VALUES (?1, ?2, 'v')",
                    params![track, key],
                );
                self.did("a tag with a NUL in its name", Fate::NeedsRepair);
            }
            1 => {
                let key = format!("orphan{}", self.did.len());
                self.sql(
                    "INSERT INTO tags (track_id, key, value) VALUES (999, ?1, 'v')",
                    params![key],
                );
                self.did("a tag of no track", Fate::NeedsRepair);
            }
            2 => {
                let own = picture(self.picture_bytes(), "image/png", 333);
                // Of a picture that is in the store, or in none.
                let sha = digest(&[&own.data[..], b"before it was resized"].concat());
                let art = self.art(&sha, &own);
                self.link(track, art, own);
                self.did("a picture under the digest of another", Fate::Upgrades);
            }
            3 => {
                let own = picture(self.picture_bytes(), "image/png", 333);
                let sha = match rng.below(3) {
                    0 => digest(&own.data).to_uppercase(),
                    1 => format!("{:z>64}", self.pictures),
                    _ => format!("short{}", self.pictures),
                };
                let art = self.art(&sha, &own);
                self.link(track, art, own);
                self.did("a picture filed wrongly", Fate::NeedsRepair);
            }
            4 | 5 => {
                let own = picture(self.picture_bytes(), "image/png", 333);
                let mut other = picture(own.data.clone(), "image/jpeg", 1);
                let sha = digest(&own.data);
                if rng.one_in(2) {
                    other.size = (None, None);
                }
                self.art(&sha, &other);
                let spelling = ["A", "Z"][rng.below(2)].to_owned() + &sha.to_uppercase()[1..];
                let art = self.art(&spelling, &own);
                self.link(track, art, own);
                self.did("a picture filed twice", Fate::NeedsRepair);
            }
            6 => {
                let own = picture(self.picture_bytes(), "image/png", 333);
                let mut other = own.clone();
                let sha = digest(&own.data);
                other.size.0 = Some(5_000_000_000);
                self.art(&sha, &other);
                let art = self.art(&sha.to_uppercase(), &own);
                self.link(track, art, own);
                let twice = "a picture filed twice, once with a width out of range";
                self.did(twice, Fate::NeedsRepair);
            }
            7 => {
                let own = picture(self.picture_bytes(), "image/png", 333);
                let art = self.art(&digest(&own.data), &own);
                let trigger =
                    "SELECT sql FROM sqlite_master WHERE name = 'art_reject_content_update'";
                let trigger: String = self.conn.query_row(trigger, [], |r| r.get(0)).unwrap();
                self.conn
                    .execute_batch("DROP TRIGGER art_reject_content_update")
                    .unwrap();
                self.sql("UPDATE art SET byte_len = 7 WHERE id = ?1", &[&art]);
                self.link(track, art, own);
                self.conn.execute_batch(&trigger).unwrap();
                self.did("a picture with a wrong length", Fate::NeedsRepair);
            }
            8 => {
                let sql = "INSERT INTO tracks (backing_path, format, audio_offset, audio_length,
                               backing_size, backing_mtime_ns, updated_at)
                           VALUES (?1, 'flac', 0, 9, 9, 5, 5)";
                let twin = self.kept.tracks[&track].clone();
                let count = "SELECT count(*) FROM tracks WHERE CAST(backing_path AS BLOB) = ?1";
                let there: i64 = (self.conn).query_row(count, [&twin], |r| r.get(0)).unwrap();
                if there > 1 {
                    return;
                }
                let id = self.sql(sql, &[&twin]);
                let curated = rng.one_in(3);
                if curated {
                    self.sql(
                        "INSERT INTO tags (track_id, key, value) VALUES (?1, 'x', 'v')",
                        &[&id],
                    );
                    self.did("a path stored twice, both tagged", Fate::Refused);
                } else {
                    self.did("a path stored twice", Fate::NeedsRepair);
                }
                self.tag(track, "keeps", "the path");
            }
            9 => {
                let extra = [
                    ("CREATE TABLE extra (a)", Fate::Refused),
                    ("CREATE VIEW extra AS SELECT 1", Fate::Refused),
                    // The upgrade makes the tables anew, and these would go with the old.
                    ("CREATE INDEX extra ON tracks(format)", Fate::Refused),
                    ("ALTER TABLE tracks ADD COLUMN rating", Fate::Refused),
                    (
                        "CREATE TABLE sqliteMetadata (id INTEGER REFERENCES tracks(id)
                             ON DELETE CASCADE, note);
                         INSERT INTO sqliteMetadata SELECT id, 'mine' FROM tracks",
                        Fate::Refused,
                    ),
                    // It acts on what a repair does.
                    (
                        "CREATE TRIGGER extra AFTER UPDATE OF sha256 ON art
                         BEGIN DELETE FROM track_art WHERE art_id = NEW.id; END",
                        Fate::Refused,
                    ),
                    (
                        "DROP TRIGGER art_ad;
                         CREATE TRIGGER art_ad AFTER DELETE ON art BEGIN SELECT 1; END",
                        Fate::Refused,
                    ),
                    // This one a step makes anew that a store of version 3 is past.
                    (
                        "DROP TRIGGER tags_ad",
                        [Fate::Upgrades, Fate::Refused][usize::from(self.version == 3)],
                    ),
                ];
                if self.did.contains(&"a schema that is not musefs's") {
                    return;
                }
                let (sql, fate) = extra[rng.below(extra.len())];
                self.conn.execute_batch(sql).unwrap();
                self.silent = sql.contains("tags_ad");
                self.did("a schema that is not musefs's", fate);
            }
            10 => {
                self.sql(
                    "UPDATE tracks SET backing_mtime_ns = -7 WHERE id = ?1",
                    &[&track],
                );
                // The step to version 2 checks the rows against version 1 again.
                let fate = [Fate::Upgrades, Fate::Refused][usize::from(self.version == 1)];
                self.did("a file from before 1970", fate);
            }
            _ => {
                let key = format!("full\0{}", self.did.len());
                self.sql(
                    "INSERT INTO tags (track_id, key, value) VALUES (?1, ?2, 'v')",
                    params![track, key],
                );
                self.full.push(track);
                let what = "a refused tag of a track whose version cannot go up";
                self.did(what, Fate::NeedsRepair);
            }
        }
    }
}

fn migrate(db: &Path, extra: &[&str]) -> Result<u64, String> {
    let mut argv = vec!["musefs", "migrate", "--db", db.to_str().unwrap(), "--yes"];
    argv.extend(["--jobs", "1", "--vacuum=false", "--revalidate=false"]);
    argv.extend(extra);
    let Command::Migrate(args) = common::parse_from::<Cli>(argv).unwrap().command else {
        panic!("expected migrate");
    };
    run_migrate(&args).map_err(|e| format!("{e:#}"))
}

/// The files of a folder with what is in them, but for the store's own.
fn bystanders(dir: &Path, store: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let own = store.file_name().unwrap().to_str().unwrap();
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            !["", "-wal", "-shm", "-journal"]
                .iter()
                .any(|side| name == format!("{own}{side}"))
        })
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn one_store(seed: u64) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    // The third is what an interrupted snapshot to `s` would be called.
    let name = ["library.db", "s.db", "s.partial-2026-12-24"][rng.below(3)];
    let db = dir.join(name);
    let version = 1 + i64::try_from(rng.below(3)).unwrap();

    let mut store = Store::new(&db, version);
    for n in 0..=rng.below(4) {
        let track = store.track();
        store.tag(track, "title", &format!("t{n}"));
        if rng.one_in(2) {
            let data = store.picture_bytes();
            let cover = Picture {
                description: String::new(),
                mime: "image/jpeg".into(),
                size: (Some(500), None),
                data,
            };
            let art = store.art(&digest(&cover.data), &cover);
            store.link(track, art, cover);
        }
    }
    for _ in 0..rng.below(4) {
        store.mishap(&mut rng);
    }
    if !store.full.is_empty() && !store.silent {
        store.fate = Fate::Refused;
    }
    for track in &store.full {
        store.sql(
            "UPDATE tracks SET content_version = ?1 WHERE id = ?2",
            &[&i64::MAX, track],
        );
    }
    let Store {
        conn,
        kept,
        fate,
        did,
        ..
    } = store;
    drop(conn);

    let default = format!("{name}.v{version}.bak");
    let snapshot = match rng.below(8) {
        0 => "s".to_owned(),
        1 => format!("{name}-journal"),
        2 => format!("{name}-wal"),
        // SQLite would delete it with the next write to that one.
        3 => "other.db-journal".to_owned(),
        4 => "later.db-WAL".to_owned(),
        _ => default.clone(),
    };
    let of_a_database = snapshot.starts_with(&format!("{name}-"))
        || snapshot.starts_with("other")
        || snapshot.starts_with("later");
    if snapshot.starts_with("other") {
        let other = Connection::open(dir.join("other.db")).unwrap();
        other.execute_batch("CREATE TABLE t (a)").unwrap();
    }
    let leftover = format!("{snapshot}.partial-4242-0-17");
    if rng.one_in(3) {
        std::fs::write(dir.join(&leftover), b"half a database").unwrap();
        std::fs::write(dir.join(format!("{leftover}-journal")), b"half").unwrap();
    }
    let side_file = rng.one_in(5);
    if side_file && !of_a_database {
        let side = ["-wal", "-shm", "-journal"][rng.below(3)];
        std::fs::write(dir.join(format!("{snapshot}{side}")), b"another store's").unwrap();
    }
    let bad_name = of_a_database || side_file;

    let before = dump(&db);
    let mode = journal_mode(&db);
    let beside = bystanders(&dir, &db);
    let to = dir.join(&snapshot);
    let what = format!("seed {seed}: version {version}, {name} to {snapshot}, {did:?}");
    let mut args = vec!["--snapshot", to.to_str().unwrap()];
    if snapshot == default && rng.one_in(2) {
        args.clear();
    }

    for repair in [rng.one_in(4), true] {
        let mut args = args.clone();
        if repair {
            args.push("--repair");
        }
        let ran = migrate(&db, &args);
        let what = format!("{what}, repair {repair}: {ran:?}");
        let upgrades = fate == Fate::Upgrades || (repair && fate == Fate::NeedsRepair);
        assert_eq!(ran.is_ok(), upgrades && !bad_name, "{what}");
        if ran.is_err() {
            assert_eq!(dump(&db), before, "{what}");
            assert_eq!(journal_mode(&db), mode, "{what}");
            assert_eq!(bystanders(&dir, &db), beside, "{what}");
            continue;
        }
        Db::open(&db).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(user_version(&db), LATEST_VERSION, "{what}");
        assert_eq!(Content::read(&db), kept, "{what}");
        if repair {
            let conn = Connection::open(&db).unwrap();
            let mut art = conn.prepare("SELECT sha256, data FROM art").unwrap();
            let art = art.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            for row in art {
                let (sha, data): (String, Vec<u8>) = row.unwrap();
                assert_eq!(sha, digest(&data), "{what}");
            }
        }
        let mut now = bystanders(&dir, &db);
        assert!(now.remove(&to).is_some(), "{what}: no snapshot");
        assert_eq!(now, beside, "{what}");
        assert_eq!(dump(&to), before, "{what}: the snapshot");
        assert!(migrate(&db, &[]).is_ok(), "{what}: the second run");
        break;
    }
}

#[test]
fn a_store_is_upgraded_whole_or_left_as_it_was() {
    let number = |name| std::env::var(name).ok().map(|n| n.parse::<u64>().unwrap());
    let first = number("MUSEFS_MIGRATE_SEED");
    // One seed by itself is one that failed.
    let stores = number("MUSEFS_MIGRATE_STORES").unwrap_or(if first.is_some() { 1 } else { 300 });
    let first = first.unwrap_or(0);
    let seeds: Vec<u64> = (first..first + stores).collect();
    let failed = std::sync::Mutex::new(Vec::new());
    let failures = &failed;
    std::thread::scope(|scope| {
        for part in seeds.chunks(seeds.len().div_ceil(4)) {
            scope.spawn(move || {
                for &seed in part {
                    if let Err(panic) = std::panic::catch_unwind(|| one_store(seed)) {
                        let text = panic
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()));
                        let text = text.unwrap_or_default();
                        failures
                            .lock()
                            .unwrap()
                            .push(format!("seed {seed}: {text}"));
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}
