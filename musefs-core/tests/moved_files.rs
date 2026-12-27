//! A track goes with its file, whatever name that has by now (#889, #890, #893).
//!
//! Files get a title of someone's own. Then they are renamed, swapped, renumbered, deleted,
//! copied, added and locked at random, and scans, revalidates and prunes run in between. What
//! is judged is the title that the store has for each file, which is known by its inode. That
//! does not ask musefs which file is which.
//!
//! `MUSEFS_MOVES_SEEDS` is how many worlds to try, and `MUSEFS_MOVES_SEED` the first.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use musefs_core::{
    ChecksumTier, Exclusions, MatchStrictness, Previewed, RevalidateStats, ScanOptions, Targets,
    preview_prune, revalidate_with, scan_directory_with,
};
use musefs_db::{Db, Tag};

/// xorshift64*, so that a seed gives the same run everywhere.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let n = u64::try_from(n).unwrap();
        usize::try_from((self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) % n).unwrap()
    }
}

/// A WAV of nothing but the number of its song. Some are as long as others.
fn write_song(path: &Path, song: u32) {
    let mut data = song.to_le_bytes().repeat(64 + song as usize % 3);
    data.truncate(data.len() / 4 * 4);
    let len = u32::try_from(data.len()).unwrap();
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + len).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(44_100u32.to_le_bytes());
    wav.extend(88_200u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(len.to_le_bytes());
    wav.extend(data);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, wav).unwrap();
}

fn song_at(path: &Path) -> u32 {
    let bytes = std::fs::read(path).unwrap();
    u32::from_le_bytes(bytes[44..48].try_into().unwrap())
}

/// The same, if it can be read.
fn world_song(path: &Path) -> Option<u32> {
    std::fs::File::open(path).ok().map(|_| song_at(path))
}

fn title(db: &Db, id: i64) -> Option<String> {
    let tags = db.get_tags(id).unwrap();
    tags.into_iter()
        .find(|t| t.key == "title")
        .map(|t| t.value.clone())
}

fn title_of(song: u32) -> String {
    format!("Song {song}")
}

struct World {
    dir: tempfile::TempDir,
    db: Db,
    songs: u32,
    /// The title of each file that was given one, by its inode, and the song that it is.
    titles: BTreeMap<u64, (String, u32)>,
    /// Which song each title was given to.
    of_song: BTreeMap<String, u32>,
    /// The titles of files that are deleted.
    lost: BTreeSet<String>,
    /// Those of tracks that have lost their fingerprint. Nothing is said of these.
    unknown: BTreeSet<String>,
    locked: Option<PathBuf>,
}

fn inode(path: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap())
}

fn set_mode(path: &Path, mode: u32) {
    let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
    std::fs::set_permissions(path, mode).unwrap();
}

impl World {
    fn new(songs: u32) -> World {
        let mut world = World {
            dir: tempfile::tempdir().unwrap(),
            db: Db::open_in_memory().unwrap(),
            songs: 0,
            titles: BTreeMap::new(),
            of_song: BTreeMap::new(),
            lost: BTreeSet::new(),
            unknown: BTreeSet::new(),
            locked: None,
        };
        for n in 0..songs {
            world.add(&format!("{}/{:02}.wav", n % 2, n / 2));
        }
        world.scan();
        world.title_all();
        world
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    fn add(&mut self, name: &str) -> u32 {
        self.songs += 1;
        write_song(&self.at(name), self.songs);
        self.songs
    }

    fn scan(&self) {
        scan_directory_with(&self.db, &self.root(), &ScanOptions::default()).unwrap();
    }

    fn options(change: impl FnOnce(&mut ScanOptions)) -> ScanOptions {
        let mut opts = ScanOptions::default();
        change(&mut opts);
        opts
    }

    fn revalidate(&self, prune: bool) -> RevalidateStats {
        revalidate_with(&self.db, &self.root(), &Self::options(|o| o.prune = prune)).unwrap()
    }

    /// A prune of these targets, as one command, after a dry run that has to say the same.
    fn prune(&self, targets: &[PathBuf], checksum: ChecksumTier) {
        prune_each(self, targets, |o| o.checksum = checksum);
    }

    /// Give each file that has a track and no title yet one of its own.
    fn title_all(&mut self) {
        for track in self.db.list_tracks().unwrap() {
            if title(&self.db, track.id).is_none() && serves(&track) {
                let song = song_at(&track.backing_path);
                let name = if self.titles.values().any(|(_, s)| *s == song) {
                    format!("Song {song}, a copy, {}", track.id)
                } else {
                    title_of(song)
                };
                let tag = Tag::new("title", &name, 0);
                self.db.replace_tags(track.id, &[tag]).unwrap();
                self.of_song.insert(name.clone(), song);
                let file = inode(&track.backing_path);
                if let Some((own, _)) = self.titles.insert(file, (name, song)) {
                    self.lost.insert(own);
                }
            }
        }
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for folder in std::fs::read_dir(self.root()).unwrap() {
            for file in std::fs::read_dir(folder.unwrap().path()).unwrap() {
                found.push(file.unwrap().path());
            }
        }
        found.sort();
        found
    }

    fn remove(&mut self, path: &Path) {
        if let Some((title, _)) = self.titles.remove(&inode(path)) {
            self.lost.insert(title);
        }
        std::fs::remove_file(path).unwrap();
    }

    /// For the report of a failure: each file with its song and the title it was given, and
    /// each track with its title and whether it is served.
    fn describe(&self) -> String {
        let root = self.root();
        let name = |path: &Path| path.strip_prefix(&root).unwrap().display().to_string();
        let files = self.files().into_iter().map(|path| {
            let given = self.titles.get(&inode(&path));
            format!("  file {}: {given:?}\n", name(&path))
        });
        let tracks = self.db.list_tracks().unwrap().into_iter().map(|t| {
            let (title, served) = (title(&self.db, t.id), serves(&t));
            {
                let known = if t.fingerprint.is_some() {
                    ""
                } else {
                    ", unknown"
                };
                format!(
                    "  track {}: {title:?}, served: {served}{known}\n",
                    name(&t.backing_path)
                )
            }
        });
        files.chain(tracks).collect()
    }

    /// The titles of the tracks that have no fingerprint.
    fn note_unknown(&mut self) {
        for track in self.db.list_tracks().unwrap() {
            if track.fingerprint.is_none() {
                self.unknown.extend(title(&self.db, track.id));
            }
        }
    }

    /// What is played under each title, by the mount's own rule of when a file is a track's.
    fn check(&mut self, settled: bool, scanned: bool) {
        let mut played = BTreeSet::new();
        for track in self.db.list_tracks().unwrap() {
            let Some(title) = title(&self.db, track.id).filter(|_| serves(&track)) else {
                continue;
            };
            played.insert(title.clone());
            let file = inode(&track.backing_path);
            if self.titles.get(&file).is_some_and(|(t, _)| *t == title) {
                continue;
            }
            let song = song_at(&track.backing_path);
            let had = self.titles.iter().find(|(_, (t, _))| *t == title);
            let had = had.map(|(file, _)| *file);
            let own = self.titles.get(&file);
            let known = own.is_none_or(|(own, _)| !self.unknown.contains(own));
            if known && !self.unknown.contains(&title) {
                // A file that nobody has seen before takes the name of one that is nowhere any
                // more. That is what a better copy of the same song looks like, which keeps it.
                // And one that is the same to the byte is as good as the one that was named.
                // A scan does not look at all that it knows, and can miss which of several that
                // are the same is the one that was named.
                let twin = || {
                    let same = |path: &PathBuf| world_song(path) == Some(song);
                    self.files().iter().filter(|path| same(path)).count() > 1
                };
                assert!(
                    self.of_song.get(&title) == Some(&song)
                        || (!self.titles.contains_key(&file) && self.lost.contains(&title))
                        || (scanned && twin()),
                    "song {song} under {title:?}"
                );
            }
            self.lost.remove(&title);
            self.of_song.insert(title.clone(), song);
            if let Some(had) = had {
                self.titles.remove(&had);
            }
            // The one that had this file is of none that is there, or of one that is the same.
            if let Some((own, _)) = self.titles.insert(file, (title, song)) {
                self.lost.insert(own);
            }
        }
        let titles: BTreeSet<String> = (self.db.list_tracks().unwrap().iter())
            .filter_map(|track| title(&self.db, track.id))
            .collect();
        // Nothing moves to where one of two is that are the same, and that can hold up others.
        let mut songs = BTreeSet::new();
        let songs = self.titles.values().map(|(_, song)| songs.insert(*song));
        let twice = songs.filter(|new| !new).count() > 0;
        // So can a track that musefs knows nothing of.
        let held_up = !self.unknown.is_disjoint(&titles);
        for (title, _) in self.titles.values() {
            if self.unknown.contains(title) {
                continue;
            }
            assert!(
                titles.contains(title),
                "{title} is not in the store any more"
            );
            assert!(
                !settled || twice || held_up || played.contains(title),
                "{title} is not served"
            );
        }
    }
}

fn serves(track: &musefs_db::Track) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(&track.backing_path).is_ok_and(|meta| {
        let ns = |s: i64, ns: i64| s * 1_000_000_000 + ns;
        meta.len() == track.backing_size
            && ns(meta.mtime(), meta.mtime_nsec()) == track.backing_mtime_ns
            && ns(meta.ctime(), meta.ctime_nsec()) == track.backing_ctime_ns
            && track.backing_ino.is_none_or(|ino| ino == meta.ino())
    })
}

/// Rename each of the first to the second, all at once.
fn rename_all(pairs: &[(PathBuf, PathBuf)]) {
    let parked = |n: usize| pairs[0].0.with_file_name(format!("parked-{n}"));
    for (n, (from, _)) in pairs.iter().enumerate() {
        std::fs::rename(from, parked(n)).unwrap();
    }
    for (n, (_, to)) in pairs.iter().enumerate() {
        std::fs::rename(parked(n), to).unwrap();
    }
}

fn change(world: &mut World, rng: &mut Rng) -> String {
    let files = world.files();
    let one = files[rng.below(files.len())].clone();
    let what = rng.below(9);
    match what {
        0 => {
            let to = world.at(&format!("{}/n{}.wav", rng.below(2), rng.below(1 << 30)));
            rename_all(&[(one, to)]);
        }
        1 | 2 => {
            // Any of them take each other's names: a swap, or a round of several.
            let mut all = files.clone();
            let some = (2 + rng.below(3)).min(all.len());
            let some: Vec<PathBuf> = (0..some)
                .map(|_| all.swap_remove(rng.below(all.len())))
                .collect();
            let mut to = some.clone();
            to.rotate_left(1);
            rename_all(&some.into_iter().zip(to).collect::<Vec<_>>());
        }
        3 | 4 => {
            // Each takes the name of the next, and the last a new one. Sometimes a new
            // song takes the first.
            let folder = one.parent().unwrap();
            let all: Vec<PathBuf> = (files.iter())
                .filter(|file| file.parent() == Some(folder))
                .cloned()
                .collect();
            let mut to = all[1..].to_vec();
            to.push(folder.join(format!("z{}.wav", rng.below(1 << 30))));
            let first = all[0].clone();
            rename_all(&all.into_iter().zip(to).collect::<Vec<_>>());
            if what == 3 {
                world.songs += 1;
                write_song(&first, world.songs);
            }
        }
        5 if files.len() > 5 => {
            // One is deleted, and those behind it move up.
            let folder = one.parent().unwrap();
            let behind: Vec<PathBuf> = (files.iter())
                .filter(|file| file.parent() == Some(folder) && **file > one)
                .cloned()
                .collect();
            world.remove(&one);
            let to = std::iter::once(one).chain(behind.clone());
            let pairs: Vec<_> = behind.clone().into_iter().zip(to).collect();
            if !pairs.is_empty() {
                rename_all(&pairs);
            }
        }
        6 => {
            let copy = world.at(&format!("{}/c{}.wav", rng.below(2), rng.below(1 << 30)));
            write_song(&copy, song_at(&one));
        }
        7 if world.locked.is_none() => {
            set_mode(&one, 0);
            world.locked = Some(one);
        }
        _ => {
            world.add(&format!("{}/a{}.wav", rng.below(2), rng.below(1 << 30)));
        }
    }
    format!("change {what}")
}

fn number(name: &str, otherwise: u64) -> u64 {
    std::env::var(name).map_or(otherwise, |n| n.parse().unwrap())
}

#[test]
fn a_track_goes_with_its_file() {
    let first = number("MUSEFS_MOVES_SEED", 0);
    let worlds = number("MUSEFS_MOVES_SEEDS", 60);
    let next = AtomicU64::new(first);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= first + worlds {
                        break;
                    }
                    if one_world(seed).is_err() {
                        failed.lock().unwrap().push(seed);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(
        failed.is_empty(),
        "{} of {worlds} failed: {failed:?}",
        failed.len()
    );
}

fn one_world(seed: u64) -> std::thread::Result<()> {
    std::panic::catch_unwind(|| {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut world = World::new(8);
        let mut done = Vec::new();
        for _ in 0..12 {
            // One that is locked cannot be read by the changes either, and is the last.
            for _ in 0..=rng.below(2) {
                if world.locked.is_none() {
                    done.push(change(&mut world, &mut rng));
                }
            }
            let command = rng.below(7);
            done.push(format!("command {command}"));
            world.note_unknown();
            let before = world.describe();
            let folders = ["0", "1"].map(|name| world.at(name));
            let files = world.files();
            let run = std::panic::AssertUnwindSafe(|| match command {
                0 => world.scan(),
                1 => drop(world.revalidate(false)),
                2 => world.prune(&[world.root()], ChecksumTier::Fingerprint),
                3 => world.prune(&folders, ChecksumTier::Fingerprint),
                4 => world.prune(&files, ChecksumTier::Fingerprint),
                5 => world.prune(&[world.root()], ChecksumTier::None),
                _ => {
                    world.scan();
                    world.revalidate(true);
                }
            });
            let run = std::panic::catch_unwind(run);
            if let Err(why) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run.unwrap_or_else(|why| std::panic::resume_unwind(why));
                let settled = matches!(command, 2 | 5 | 6) && world.locked.is_none();
                world.check(settled, matches!(command, 0 | 6));
            })) {
                eprintln!("seed {seed}: {}", done.join(", "));
                eprintln!("before:\n{before}after:\n{}", world.describe());
                std::panic::resume_unwind(why);
            }
            if let Some(path) = world.locked.take() {
                set_mode(&path, 0o644);
            }
            world.title_all();
        }
    })
}

/// A library of one folder with these songs, each with its title.
fn library(songs: &[(&str, u32)]) -> World {
    let mut world = World::new(0);
    for (name, song) in songs {
        write_song(&world.at(name), *song);
    }
    world.scan();
    world.title_all();
    world
}

/// What each path of the store has: the song that is played there, or none if it is not
/// served, and the title.
fn stored(world: &World) -> BTreeMap<String, (Option<u32>, Option<String>)> {
    let tracks = world.db.list_tracks().unwrap();
    let each = tracks.into_iter().map(|track| {
        let name = track.backing_path.strip_prefix(world.root()).unwrap();
        let song = serves(&track).then(|| song_at(&track.backing_path));
        let name = name.to_str().unwrap().to_owned();
        (name, (song, title(&world.db, track.id)))
    });
    each.collect()
}

fn titled(songs: &[(&str, u32)]) -> BTreeMap<String, (Option<u32>, Option<String>)> {
    let each = songs.iter();
    each.map(|(name, song)| ((*name).to_owned(), (Some(*song), Some(title_of(*song)))))
        .collect()
}

fn pruning(change: impl FnOnce(&mut ScanOptions)) -> ScanOptions {
    World::options(|o| {
        o.prune = true;
        change(o);
    })
}

#[test]
fn a_prune_finds_a_renamed_file() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6)]);
    std::fs::rename(world.at("a/01.wav"), world.at("a/new.wav")).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.moved.len(), stats.pruned, stats.failed), (1, 0, 0));
    assert_eq!(stored(&world), titled(&[("a/new.wav", 3), ("a/02.wav", 6)]));
}

/// The folder of an album is renamed: its old one is gone too, for which a prune keeps the
/// tracks. Here they are found.
#[test]
fn a_prune_finds_the_files_of_a_renamed_folder() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("b/01.wav", 9)]);
    std::fs::rename(world.at("a"), world.at("c")).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.moved.len(), stats.kept), (2, 0));
    let now = [("c/01.wav", 3), ("c/02.wav", 6), ("b/01.wav", 9)];
    assert_eq!(stored(&world), titled(&now));
}

#[test]
fn a_scan_follows_files_that_were_renumbered() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("a/03.wav", 9)]);
    for (from, to) in [
        ("a/03.wav", "a/04.wav"),
        ("a/02.wav", "a/03.wav"),
        ("a/01.wav", "a/02.wav"),
    ] {
        std::fs::rename(world.at(from), world.at(to)).unwrap();
    }
    write_song(&world.at("a/01.wav"), 12);
    world.scan();
    let mut now = titled(&[("a/02.wav", 3), ("a/03.wav", 6), ("a/04.wav", 9)]);
    now.insert("a/01.wav".to_owned(), (Some(12), None));
    assert_eq!(stored(&world), now);
}

#[test]
fn a_revalidate_follows_files_that_were_swapped() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6)]);
    let (one, two) = (world.at("a/01.wav"), world.at("a/02.wav"));
    rename_all(&[(one.clone(), two.clone()), (two, one)]);
    let stats = world.revalidate(false);
    assert_eq!((stats.moved.len(), stats.updated, stats.failed), (2, 0, 0));
    assert_eq!(stored(&world), titled(&[("a/02.wav", 3), ("a/01.wav", 6)]));
}

/// One is deleted, and the next takes its name. Without a prune there is no saying that the
/// first is gone for good, and then neither is served.
#[test]
fn a_name_that_was_taken_over_waits_for_a_prune() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("a/03.wav", 9)]);
    std::fs::rename(world.at("a/02.wav"), world.at("a/01.wav")).unwrap();
    let before = stored(&world);
    let stats = world.revalidate(false);
    assert_eq!((stats.failed, stats.updated, stats.moved.len()), (1, 0, 0));
    assert_eq!(stored(&world), before);
    let mut opts = pruning(|_| {});
    let mut nothing = Previewed::default();
    let (_, pruned) = preview_prune(&world.db, &world.root(), &opts, &mut nothing).unwrap();
    assert_eq!(pruned.len(), 1);
    let why = format!(
        "the file is gone, and {} has its name now",
        world.at("a/02.wav").display()
    );
    assert_eq!(pruned[0].reason.to_string(), why);
    opts.jobs = 1;
    let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.pruned, stats.moved.len(), stats.failed), (1, 1, 0));
    assert_eq!(stored(&world), titled(&[("a/01.wav", 6), ("a/03.wav", 9)]));
}

/// Two songs of the same bytes and one file left: there is no telling whose it is.
#[test]
fn a_file_that_can_be_either_of_two_is_given_to_none() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 3), ("a/03.wav", 9)]);
    let one = world
        .db
        .get_track_by_path(&world.at("a/01.wav"))
        .unwrap()
        .unwrap()
        .id;
    world
        .db
        .replace_tags(one, &[Tag::new("title", "The other", 0)])
        .unwrap();
    // By way of another disk, so that its inode does not tell.
    std::fs::copy(world.at("a/01.wav"), world.at("a/new.wav")).unwrap();
    std::fs::remove_file(world.at("a/01.wav")).unwrap();
    std::fs::remove_file(world.at("a/02.wav")).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned, stats.moved.len()), (2, 0, 0));
    let opts = pruning(|o| o.prune_confirmed = true);
    let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.kept, stats.pruned), (0, 2));
}

/// The full hash of a track says that a file is another one, though its fingerprint is the
/// same. That file may still be the one that is gone, retouched, so its track stays.
#[test]
fn a_full_hash_that_differs_moves_nothing_and_deletes_nothing() {
    let world = World::new(0);
    write_song(&world.at("a/01.wav"), 3);
    write_song(&world.at("a/02.wav"), 6);
    let full = pruning(|o| o.checksum = ChecksumTier::Full);
    scan_directory_with(&world.db, &world.root(), &full).unwrap();
    let track = world.db.list_tracks().unwrap()[0].clone();
    let other = "0".repeat(64);
    let keep = musefs_db::ChecksumWrite::Keep;
    world
        .db
        .set_track_checksums(track.id, keep, musefs_db::ChecksumWrite::Set(&other))
        .unwrap();
    let new = world.at("a/new.wav");
    std::fs::rename(&track.backing_path, &new).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned, stats.moved.len()), (1, 0, 0));
    let opts = pruning(|o| o.strictness = MatchStrictness::Fast);
    let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.kept, stats.pruned, stats.moved.len()), (0, 0, 1));
}

#[test]
fn a_full_hash_that_agrees_moves_the_track_and_stays() {
    let world = World::new(0);
    write_song(&world.at("a/01.wav"), 3);
    write_song(&world.at("a/02.wav"), 6);
    let full = pruning(|o| o.checksum = ChecksumTier::Full);
    scan_directory_with(&world.db, &world.root(), &full).unwrap();
    let (one, two) = (world.at("a/01.wav"), world.at("a/02.wav"));
    let hash = world
        .db
        .get_track_by_path(&one)
        .unwrap()
        .unwrap()
        .content_hash;
    rename_all(&[(one.clone(), two.clone()), (two.clone(), one)]);
    for strictness in [MatchStrictness::Auto, MatchStrictness::Strict] {
        let opts = pruning(|o| o.strictness = strictness);
        revalidate_with(&world.db, &world.root(), &opts).unwrap();
        let track = world.db.get_track_by_path(&two).unwrap().unwrap();
        assert_eq!((&track.content_hash, hash.is_some()), (&hash, true));
    }
}

/// What a prune was told to leave out can have what is gone, if something in it is as large.
#[test]
fn a_track_whose_file_may_be_in_an_excluded_folder_is_kept() {
    for (moved, kept) in [(true, 1), (false, 0)] {
        let world = library(&[("a/01.wav", 3), ("a/02.wav", 6)]);
        write_song(&world.at("incoming/deep/other.wav"), 4);
        if moved {
            std::fs::rename(world.at("a/01.wav"), world.at("incoming/deep/01.wav")).unwrap();
        } else {
            std::fs::remove_file(world.at("a/01.wav")).unwrap();
        }
        let exclude = Exclusions::new(&[PathBuf::from("incoming")]).unwrap();
        let mut opts = pruning(|o| o.exclude = exclude);
        let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
        assert_eq!((stats.kept, stats.pruned), (kept, 1 - kept));
        opts.prune_confirmed = true;
        let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
        assert_eq!((stats.kept, stats.pruned), (0, kept));
    }
}

/// The same if the file would have to make room for the one that has its name now.
#[test]
fn a_name_is_not_taken_from_a_track_that_may_be_in_an_excluded_folder() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("a/03.wav", 9)]);
    std::fs::create_dir(world.at("incoming")).unwrap();
    std::fs::rename(world.at("a/01.wav"), world.at("incoming/01.wav")).unwrap();
    std::fs::rename(world.at("a/02.wav"), world.at("a/01.wav")).unwrap();
    let before = stored(&world);
    let exclude = Exclusions::new(&[PathBuf::from("incoming")]).unwrap();
    let opts = pruning(|o| o.exclude = exclude);
    let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.pruned, stats.failed, stats.kept), (0, 1, 1));
    assert_eq!(stored(&world), before);
}

/// A file without a track that cannot be read is as good as an excluded one.
#[test]
fn a_track_whose_file_may_be_one_that_cannot_be_read_is_kept() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6)]);
    let new = world.at("a/new.wav");
    std::fs::rename(world.at("a/01.wav"), &new).unwrap();
    let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
    std::fs::set_permissions(&new, mode(0)).unwrap();
    if std::fs::File::open(&new).is_ok() {
        return; // root reads everything
    }
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned), (1, 0));
    std::fs::set_permissions(&new, mode(0o644)).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.moved.len()), (0, 1));
}

/// A copy of a song in the place of another is a new version of that other one, as long as
/// the first is where it was.
#[test]
fn a_copy_over_another_file_moves_nothing() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6)]);
    std::fs::copy(world.at("a/01.wav"), world.at("a/02.wav")).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.updated, stats.pruned, stats.moved.len()), (1, 0, 0));
    let two = (Some(3), Some(title_of(6)));
    assert_eq!(stored(&world)["a/02.wav"], two);
}

/// A file that only looks touched is still its track's, and a copy of it a new one.
#[test]
fn a_copy_of_a_file_that_was_touched_gets_a_track_of_its_own() {
    let world = library(&[("a/01.wav", 3)]);
    let one = world.at("a/01.wav");
    std::fs::copy(&one, world.at("a/copy.wav")).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o600);
    std::fs::set_permissions(&one, mode).unwrap();
    world.scan();
    let now = stored(&world);
    assert_eq!(now["a/copy.wav"], (Some(3), None));
    assert_eq!(now["a/01.wav"].1, Some(title_of(3)));
}

/// A store from before 2.0.0 has no fingerprints until each file was read once more. What is
/// renamed before that cannot be recognised, but there is a new file as large.
#[test]
fn a_track_without_a_fingerprint_is_kept_if_a_new_file_is_as_large() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("a/03.wav", 9)]);
    for track in world.db.list_tracks().unwrap() {
        let clear = musefs_db::ChecksumWrite::Clear;
        world
            .db
            .set_track_checksums(track.id, clear, clear)
            .unwrap();
    }
    std::fs::rename(world.at("a/01.wav"), world.at("a/new.wav")).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned, stats.moved.len()), (1, 0, 0));
    std::fs::remove_file(world.at("a/new.wav")).unwrap();
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned), (0, 1));
}

/// 3 has a new name, but not the full hash that it had, and 2 has its old one. So 2 cannot
/// go there, and what is there is not 3.
#[test]
fn a_scan_that_leaves_a_file_to_nobody_fails() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("a/03.wav", 9)]);
    let three = world
        .db
        .get_track_by_path(&world.at("a/03.wav"))
        .unwrap()
        .unwrap();
    let keep = musefs_db::ChecksumWrite::Keep;
    let other = "0".repeat(64);
    let other = musefs_db::ChecksumWrite::Set(&other);
    world.db.set_track_checksums(three.id, keep, other).unwrap();
    for (from, to) in [("a/03.wav", "a/new.wav"), ("a/02.wav", "a/03.wav")] {
        std::fs::rename(world.at(from), world.at(to)).unwrap();
    }
    let opts = World::options(|_| {});
    let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 1));
    let now = stored(&world);
    assert_eq!(now["a/new.wav"], (Some(9), None));
    assert_eq!(now["a/03.wav"], (None, Some(title_of(9))));
    assert_eq!(now["a/02.wav"].1, Some(title_of(6)));
}

/// A prune of these targets, as one command, after a dry run that has to say the same.
/// Returns what each of them came to.
fn prune_each(world: &World, targets: &[PathBuf], change: impl Fn(&mut ScanOptions)) -> Vec<Pass> {
    let options = || {
        pruning(|o| {
            o.targets = Targets::new(targets.iter().map(|t| (t.clone(), Vec::new())).collect());
            change(o);
        })
    };
    let (opts, mut before) = (options(), Previewed::default());
    let foreseen: Vec<Pass> = (targets.iter())
        .map(|target| {
            let pass = preview_prune(&world.db, target, &opts, &mut before);
            pass.map(|(stats, _)| stats).map_err(|e| e.to_string())
        })
        .collect();
    let opts = options();
    let done: Vec<Pass> = (targets.iter())
        .map(|target| revalidate_with(&world.db, target, &opts).map_err(|e| e.to_string()))
        .collect();
    for (target, (foreseen, done)) in targets.iter().zip(foreseen.iter().zip(&done)) {
        assert_eq!(foreseen, done, "{}", target.display());
    }
    done
}

type Pass = Result<RevalidateStats, String>;

fn rename(world: &World, renames: &[(&str, &str)]) {
    for (from, to) in renames {
        std::fs::create_dir_all(world.at(to).parent().unwrap()).unwrap();
        std::fs::rename(world.at(from), world.at(to)).unwrap();
    }
}

#[test]
fn targets_that_are_files_know_of_each_other() {
    for turned in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 6), ("c.wav", 9)]);
        rename(&world, &[("a.wav", "new.wav"), ("b.wav", "a.wav")]);
        let mut targets = ["a.wav", "new.wav"].map(|name| world.at(name));
        if turned {
            targets.reverse();
        }
        prune_each(&world, &targets, |_| {});
        let now = [("new.wav", 3), ("a.wav", 6), ("c.wav", 9)];
        assert_eq!(stored(&world), titled(&now));
    }
}

/// The new name is the only target. The track is of a file that is not among them.
#[test]
fn a_target_that_is_a_renamed_file_gets_its_track() {
    let world = library(&[("a.wav", 3), ("b.wav", 6)]);
    rename(&world, &[("a.wav", "new.wav")]);
    revalidate_with(&world.db, &world.at("new.wav"), &ScanOptions::default()).unwrap();
    assert_eq!(stored(&world), titled(&[("new.wav", 3), ("b.wav", 6)]));
}

fn without_fingerprint(world: &World, name: &str) {
    let id = world
        .db
        .get_track_by_path(&world.at(name))
        .unwrap()
        .unwrap()
        .id;
    let clear = musefs_db::ChecksumWrite::Clear;
    world.db.set_track_checksums(id, clear, clear).unwrap();
}

/// The one that is there tells whose it is, also where nothing is known of the one before.
#[test]
fn a_file_over_one_without_a_fingerprint_keeps_its_track() {
    let world = library(&[("a.wav", 3), ("b.wav", 6), ("c.wav", 9)]);
    without_fingerprint(&world, "b.wav");
    rename(&world, &[("a.wav", "b.wav")]);
    let stats = world.revalidate(true);
    assert_eq!((stats.moved.len(), stats.pruned, stats.failed), (1, 1, 0));
    assert_eq!(stored(&world), titled(&[("b.wav", 3), ("c.wav", 9)]));
}

/// The one in the way may be a new file, by its size.
#[test]
fn a_track_without_a_fingerprint_is_not_displaced_if_a_new_file_is_as_large() {
    let world = library(&[("a.wav", 3), ("b.wav", 6), ("c.wav", 9)]);
    without_fingerprint(&world, "b.wav");
    rename(&world, &[("b.wav", "new.wav"), ("a.wav", "b.wav")]);
    let before = stored(&world);
    let stats = world.revalidate(true);
    assert_eq!((stats.moved.len(), stats.pruned, stats.failed), (0, 0, 1));
    assert_eq!(stored(&world), before);
    let opts = pruning(|o| o.prune_confirmed = true);
    revalidate_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!(stored(&world), titled(&[("b.wav", 3), ("c.wav", 9)]));
}

#[test]
fn files_are_followed_without_checksums_too() {
    let world = library(&[("a.wav", 3), ("b.wav", 6), ("c.wav", 9)]);
    rename(&world, &[("a.wav", "b.wav")]);
    let opts = pruning(|o| o.checksum = ChecksumTier::None);
    let stats = revalidate_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.moved.len(), stats.pruned), (1, 1));
    assert_eq!(stored(&world), titled(&[("b.wav", 3), ("c.wav", 9)]));
}

/// A file that has a track, and cannot be read, may be the one that is gone too.
#[test]
fn a_track_whose_file_may_be_an_unreadable_one_with_a_track_is_kept() {
    let world = library(&[("a.wav", 3), ("b.wav", 6), ("c.wav", 9)]);
    rename(&world, &[("a.wav", "b.wav")]);
    let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
    std::fs::set_permissions(world.at("b.wav"), mode(0)).unwrap();
    if std::fs::File::open(world.at("b.wav")).is_ok() {
        return; // root reads everything
    }
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned, stats.failed), (1, 0, 1));
    std::fs::set_permissions(world.at("b.wav"), mode(0o644)).unwrap();
    world.revalidate(true);
    assert_eq!(stored(&world), titled(&[("b.wav", 3), ("c.wav", 9)]));
}

/// Two files of the same bytes, each with a title. One is deleted, and then either could be
/// the one with a new name.
#[test]
fn a_scan_gives_a_file_that_can_be_either_of_two_to_none() {
    let world = library(&[("a.wav", 3), ("b.wav", 3)]);
    for name in ["a.wav", "b.wav"] {
        let id = world
            .db
            .get_track_by_path(&world.at(name))
            .unwrap()
            .unwrap()
            .id;
        world
            .db
            .replace_tags(id, &[Tag::new("title", name, 0)])
            .unwrap();
    }
    std::fs::copy(world.at("b.wav"), world.at("c.wav")).unwrap();
    std::fs::remove_file(world.at("a.wav")).unwrap();
    std::fs::remove_file(world.at("b.wav")).unwrap();
    write_song(&world.at("b.wav"), 9);
    world.scan();
    let now = stored(&world);
    assert_eq!(now["c.wav"], (Some(3), None));
    assert_eq!(now["a.wav"].1.as_deref(), Some("a.wav"));
    assert_eq!(now["b.wav"].1.as_deref(), Some("b.wav"));
}

/// What a link leads to is not what the folder had that was in its place. It may be: people
/// move a folder to another drive and leave a link. So nothing is said of its tracks, and no
/// track gets a path with a link in it.
#[test]
fn a_folder_that_became_a_link_is_not_looked_through() {
    for revalidate in [false, true] {
        let world = library(&[("music/old/a.wav", 3), ("music/b.wav", 6)]);
        rename(&world, &[("music/old/a.wav", "music/new.wav")]);
        write_song(&world.at("other/a.wav"), 9);
        std::fs::remove_dir(world.at("music/old")).unwrap();
        std::os::unix::fs::symlink(world.at("other"), world.at("music/old")).unwrap();
        let (music, opts) = (world.at("music"), ScanOptions::default());
        if revalidate {
            revalidate_with(&world.db, &music, &pruning(|_| {})).unwrap();
        } else {
            scan_directory_with(&world.db, &music, &opts).unwrap();
        }
        let tracks = world.db.list_tracks().unwrap();
        let old = tracks
            .iter()
            .find(|t| t.backing_path == world.at("music/old/a.wav"));
        let old = old.expect("the track stays");
        assert_eq!(title(&world.db, old.id), Some(title_of(3)));
        assert!(!serves(old));
        assert_eq!(tracks.len(), if revalidate { 2 } else { 3 });
    }
}

/// A target that another one does not get to has files too.
#[test]
fn a_file_that_went_to_a_target_behind_a_locked_folder_keeps_its_track() {
    let world = library(&[("one/a.wav", 3), ("one/b.wav", 6), ("two/c.wav", 9)]);
    rename(&world, &[("one/a.wav", "two/locked/deep/a.wav")]);
    let locked = world.at("two/locked");
    let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
    std::fs::set_permissions(&locked, mode(0o311)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        return; // root reads everything
    }
    let deep = vec![locked.join("deep")];
    let targets = [
        (world.at("one"), Vec::new()),
        (world.at("two"), deep.clone()),
    ];
    let opts = pruning(|o| o.targets = Targets::new(targets.to_vec()));
    revalidate_with(&world.db, &targets[0].0, &opts).unwrap();
    let opts = pruning(|o| {
        o.targets = opts.targets.clone();
        o.nested = deep;
    });
    revalidate_with(&world.db, &targets[1].0, &opts).unwrap();
    std::fs::set_permissions(&locked, mode(0o755)).unwrap();
    let now = [
        ("one/b.wav", 6),
        ("two/c.wav", 9),
        ("two/locked/deep/a.wav", 3),
    ];
    assert_eq!(stored(&world), titled(&now));
}

/// It says that nothing was deleted, so nothing is, and none was moved.
#[test]
fn a_prune_that_is_refused_has_done_nothing() {
    let world = library(&[
        ("one/a.wav", 3),
        ("one/b.wav", 6),
        ("two/c.wav", 9),
        ("two/d.wav", 12),
    ]);
    rename(&world, &[("one/a.wav", "two/c.wav")]);
    std::fs::remove_file(world.at("one/b.wav")).unwrap();
    let before = stored(&world);
    let one = [world.at("one")];
    let refused = prune_each(&world, &one, |o| {
        o.targets = Targets::new(
            ["one", "two"]
                .map(|name| (world.at(name), Vec::new()))
                .to_vec(),
        );
    });
    assert!(refused[0].is_err());
    assert_eq!(stored(&world), before);
    let passes = prune_each(&world, &[world.at("one"), world.at("two")], |_| {});
    assert!(passes[0].is_err());
    let two = passes[1].as_ref().unwrap();
    assert_eq!((two.moved.len(), two.pruned), (1, 1));
    let mut now = titled(&[("two/c.wav", 3), ("two/d.wav", 12)]);
    now.insert("one/b.wav".to_owned(), (None, Some(title_of(6))));
    assert_eq!(stored(&world), now);
}

/// Their inodes tell them apart, where the filesystem keeps those.
#[test]
fn files_with_the_same_bytes_each_keep_their_track() {
    for command in 0..3 {
        let world = library(&[("a.wav", 3), ("b.wav", 3), ("c.wav", 6)]);
        let ids = ["a.wav", "b.wav"].map(|name| {
            let track = world
                .db
                .get_track_by_path(&world.at(name))
                .unwrap()
                .unwrap();
            (world
                .db
                .replace_tags(track.id, &[Tag::new("title", name, 0)]))
            .unwrap();
            track.id
        });
        let track = world.db.get_track(ids[0]).unwrap().unwrap();
        if track.backing_ino.is_none() {
            return; // nothing tells them apart here
        }
        rename(&world, &[("a.wav", "z.wav"), ("b.wav", "a.wav")]);
        match command {
            0 => world.scan(),
            1 => drop(world.revalidate(false)),
            _ => drop(world.revalidate(true)),
        }
        if command == 0 {
            // It begins at the new path, and `a.wav` is as it was to it.
            world.revalidate(true);
        }
        let now = stored(&world);
        assert_eq!(now["z.wav"].1.as_deref(), Some("a.wav"), "{command}");
        assert_eq!(now["a.wav"].1.as_deref(), Some("b.wav"), "{command}");
        assert_eq!(now.len(), 3);
    }
}

/// A new copy is not the file that was moved, whichever is seen first.
#[test]
fn a_copy_of_a_moved_file_does_not_get_its_track() {
    for copy in ["0.wav", "zz.wav"] {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        rename(&world, &[("a.wav", "m.wav")]);
        std::fs::copy(world.at("m.wav"), world.at(copy)).unwrap();
        world.revalidate(true);
        assert_eq!(stored(&world), titled(&[("m.wav", 3), ("b.wav", 6)]));
    }
}
