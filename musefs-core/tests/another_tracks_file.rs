//! A track whose file turns out to be another song is not given that file (#890).
//!
//! The judge plays each track, as a mount would, and looks at the end of what it gets: each
//! song has its number there, in the audio, and in the title that was edited in the store.
mod common;

use musefs_core::{
    ChecksumTier, HeaderCache, Mode, Previewed, RevalidateStats, ScanOptions, preview_prune,
    read_at, revalidate_with, scan_directory_with,
};
use musefs_db::{Db, Tag};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

struct Library {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: Db,
    /// How many files were written: each gets a time of its own. Files that are written
    /// within one tick of the clock share theirs.
    written: std::cell::Cell<u64>,
}

fn options() -> ScanOptions {
    let mut opts = ScanOptions::default();
    opts.jobs = 2;
    opts
}

fn pruning() -> ScanOptions {
    let mut opts = options();
    opts.prune = true;
    opts.prune_recursive = true;
    opts.prune_confirmed = true;
    opts
}

impl Library {
    /// The songs 1, 2 and so on, under those names, each with an edited title.
    fn with(songs: u32) -> Library {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let lib = Library {
            _dir: dir,
            root,
            db: Db::open_in_memory().unwrap(),
            written: std::cell::Cell::default(),
        };
        for song in 1..=songs {
            lib.write(&song.to_string(), song);
        }
        lib.scan();
        lib
    }

    /// Of a FLAC, or of a file by its whole name.
    fn path(&self, name: &str) -> PathBuf {
        if name.contains('.') {
            return self.root.join(name);
        }
        self.root.join(format!("{name}.flac"))
    }

    /// Three sizes, so that a size alone tells few of them apart.
    fn write(&self, name: &str, song: u32) {
        let mut audio = song.to_be_bytes().repeat(8_000 + 100 * (song as usize % 3));
        audio[..2].copy_from_slice(&[0xFF, 0xF8]);
        common::write_flac(&self.path(name), &[&format!("TITLE=file {song}")], &audio);
        self.written.set(self.written.get() + 1);
        let time = Duration::from_secs(1_000_000_000 + self.written.get());
        self.set_time(name, SystemTime::UNIX_EPOCH + time);
    }

    fn rename(&self, from: &str, to: &str) {
        std::fs::rename(self.path(from), self.path(to)).unwrap();
    }

    fn swap(&self, a: &str, b: &str) {
        self.rename(a, "aside");
        self.rename(b, a);
        self.rename("aside", b);
    }

    /// A scan, after which someone edits the titles of what it added.
    fn scan(&self) {
        scan_directory_with(&self.db, &self.root, &options()).unwrap();
        for track in self.db.list_tracks().unwrap() {
            if let Some(song) = self.title(track.id).strip_prefix("file ") {
                let tag = Tag::new("title", &format!("mine {song}"), 0);
                self.db.replace_tags(track.id, &[tag]).unwrap();
            }
        }
    }

    fn force(&self) {
        let mut opts = options();
        opts.force = true;
        scan_directory_with(&self.db, &self.root, &opts).unwrap();
    }

    /// Also asks a preview first, which has to say the same.
    fn revalidate(&self, opts: &ScanOptions) -> RevalidateStats {
        let told = opts
            .prune
            .then(|| preview_prune(&self.db, &self.root, opts, &mut Previewed::default()).unwrap());
        let before = self.names();
        let stats = revalidate_with(&self.db, &self.root, opts).unwrap();
        if let Some((told, pruned)) = told {
            assert_eq!(told, stats);
            let after = self.names();
            let mut gone: Vec<String> = pruned.iter().map(|t| name_of(&t.path)).collect();
            gone.sort();
            let deleted: Vec<String> = before
                .into_iter()
                .filter(|name| !after.contains(name))
                .collect();
            assert_eq!(gone, deleted);
        }
        stats
    }

    fn remove(&self, name: &str) {
        std::fs::remove_file(self.path(name)).unwrap();
    }

    fn mode(&self, name: &str, mode: u32) {
        std::fs::set_permissions(self.path(name), PermissionsExt::from_mode(mode)).unwrap();
    }

    /// Nobody can read the file from now on. False for root, who can all the same.
    fn lock(&self, name: &str) -> bool {
        self.mode(name, 0o000);
        std::fs::File::open(self.path(name)).is_err()
    }

    fn unlock(&self, name: &str) {
        self.mode(name, 0o644);
    }

    fn time(&self, name: &str) -> SystemTime {
        let meta = std::fs::metadata(self.path(name)).unwrap();
        meta.modified().unwrap()
    }

    fn set_time(&self, name: &str, time: SystemTime) {
        let file = std::fs::File::options()
            .append(true)
            .open(self.path(name))
            .unwrap();
        file.set_modified(time).unwrap();
    }

    /// Three songs, and a WAV without a title.
    fn with_wav() -> Library {
        let lib = Library::with(3);
        common::write_wav(&lib.path("a.wav"), &[1; 400]);
        scan_directory_with(&lib.db, &lib.root, &options()).unwrap();
        assert_eq!(lib.names(), ["1", "2", "3", "a"]);
        lib
    }

    /// Something that is no song that musefs serves, as large as `like` and with its time.
    fn write_other(&self, name: &str, start: &[u8], like: &str) {
        let size = std::fs::metadata(self.path(like)).unwrap().len();
        let time = self.time(like);
        let mut bytes = start.to_vec();
        bytes.resize(usize::try_from(size).unwrap(), 0);
        std::fs::write(self.path(name), bytes).unwrap();
        self.set_time(name, time);
    }

    fn title(&self, id: i64) -> String {
        let tags = self.db.get_tags(id).unwrap();
        let title = tags
            .into_iter()
            .find(|t| t.key.eq_ignore_ascii_case("title"));
        title.unwrap().value
    }

    fn names(&self) -> Vec<String> {
        let tracks = self.db.list_tracks().unwrap();
        let mut names: Vec<String> = tracks.iter().map(|t| name_of(&t.backing_path)).collect();
        names.sort();
        names
    }

    /// The title of the track at `name`, and the song it plays, if it does.
    fn plays(&self, name: &str) -> (String, Option<u32>) {
        let track = self.db.get_track_by_path(&self.path(name)).unwrap();
        self.play(track.unwrap().id)
    }

    fn play(&self, id: i64) -> (String, Option<u32>) {
        let song = HeaderCache::new(Mode::Synthesis)
            .resolve(&self.db, id)
            .ok()
            .map(|file| {
                let end = read_at(&file, &self.db, file.total_len - 4, 4).unwrap();
                u32::from_be_bytes(end.try_into().unwrap())
            });
        (self.title(id), song)
    }

    #[track_caller]
    fn no_title_plays_another_song(&self, when: &str) {
        for track in self.db.list_tracks().unwrap() {
            let (title, song) = self.play(track.id);
            if let Some(song) = song {
                let number = title.split(' ').nth(1).unwrap();
                assert_eq!(number, song.to_string(), "{when}: {title} plays {song}");
            }
        }
    }
}

fn name_of(path: &Path) -> String {
    path.file_stem().unwrap().to_str().unwrap().to_owned()
}

fn mine(song: u32, plays: Option<u32>) -> (String, Option<u32>) {
    (format!("mine {song}"), plays)
}

#[track_caller]
fn did(stats: &RevalidateStats, updated: u64, unchanged: u64, failed: u64) {
    let found = (stats.updated, stats.unchanged, stats.failed, stats.raced);
    assert_eq!(found, (updated, unchanged, failed, 0));
}

#[test]
fn two_files_that_swapped_names_are_refused_until_they_are_back() {
    for tier in [
        ChecksumTier::None,
        ChecksumTier::Fingerprint,
        ChecksumTier::Full,
    ] {
        let lib = Library::with(3);
        lib.swap("1", "2");
        let mut opts = pruning();
        opts.checksum = tier;
        for _ in 0..2 {
            let stats = lib.revalidate(&opts);
            assert_eq!((stats.failed, stats.pruned), (2, 0), "{tier:?}");
            assert_eq!(lib.plays("1"), mine(1, None));
            assert_eq!(lib.plays("2"), mine(2, None));
            assert_eq!(lib.plays("3"), mine(3, Some(3)));
        }
        lib.swap("1", "2");
        did(&lib.revalidate(&options()), 2, 1, 0);
        assert_eq!(lib.plays("1"), mine(1, Some(1)));
        assert_eq!(lib.plays("2"), mine(2, Some(2)));
    }
}

#[test]
fn a_forced_scan_settles_it_with_the_tags_of_the_files() {
    let lib = Library::with(2);
    lib.swap("1", "2");
    did(&lib.revalidate(&options()), 0, 0, 2);
    lib.force();
    assert_eq!(lib.plays("1"), ("file 2".into(), Some(2)));
    assert_eq!(lib.plays("2"), ("file 1".into(), Some(1)));
    did(&lib.revalidate(&options()), 0, 2, 0);
}

/// What the guide says to do to keep the edits: to another folder and back, a scan each time.
#[test]
fn files_that_go_aside_and_back_keep_their_edited_titles() {
    let lib = Library::with(2);
    lib.rename("2", "3");
    lib.rename("1", "2");
    assert_eq!(lib.revalidate(&options()).failed, 1);
    let aside = lib.root.join("aside");
    std::fs::create_dir(&aside).unwrap();
    for name in ["2", "3"] {
        std::fs::rename(lib.path(name), aside.join(format!("{name}.flac"))).unwrap();
    }
    lib.scan();
    for name in ["2", "3"] {
        std::fs::rename(aside.join(format!("{name}.flac")), lib.path(name)).unwrap();
    }
    lib.scan();
    did(&lib.revalidate(&pruning()), 0, 2, 0);
    assert_eq!(lib.plays("2"), mine(1, Some(1)));
    assert_eq!(lib.plays("3"), mine(2, Some(2)));
}

/// An album is renumbered, for a first song that was missing or without one, and whether or
/// not a scan has added the last song under its new name.
#[test]
fn a_renumbered_album_does_not_play_under_the_wrong_titles() {
    for (new_first, scanned) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("new first: {new_first}, scanned: {scanned}");
        let lib = Library::with(3);
        for (from, to) in [("3", "4"), ("2", "3"), ("1", "2")] {
            lib.rename(from, to);
        }
        if new_first {
            lib.write("1", 9);
        }
        if scanned {
            lib.scan();
            assert_eq!(lib.plays("4"), mine(3, Some(3)), "{case}");
        }
        // The track of 1 is kept also if there is no file: it shows that 2 is another song.
        for _ in 0..2 {
            let stats = lib.revalidate(&pruning());
            assert_eq!(stats.failed, 2 + u64::from(new_first), "{case}");
            assert_eq!((stats.updated, stats.pruned), (0, 0), "{case}");
            lib.no_title_plays_another_song(&case);
            for song in 1..=3 {
                assert_eq!(lib.plays(&song.to_string()), mine(song, None), "{case}");
            }
        }
    }
}

/// Only the new name of the old file shows that this is no new version of it.
#[test]
fn a_new_song_under_the_name_of_one_that_was_renamed_is_refused() {
    let lib = Library::with(2);
    lib.rename("2", "3");
    lib.write("2", 9);
    lib.scan();
    did(&lib.revalidate(&pruning()), 0, 2, 1);
    assert_eq!(lib.plays("2"), mine(2, None));
    assert_eq!(lib.plays("3"), mine(2, Some(2)));
}

/// One file at a time, as the plugins do it.
#[test]
fn a_target_that_is_a_file_is_held_to_the_store() {
    let lib = Library::with(2);
    lib.swap("1", "2");
    for name in ["1", "2"] {
        let stats = revalidate_with(&lib.db, &lib.path(name), &options()).unwrap();
        did(&stats, 0, 0, 1);
    }
    lib.write("1", 1);
    let stats = revalidate_with(&lib.db, &lib.path("1"), &options()).unwrap();
    did(&stats, 1, 0, 0);
}

#[test]
fn a_new_version_of_a_song_is_accepted() {
    let lib = Library::with(4);
    // Of a size that no file has, and of the size that others have.
    common::write_flac(&lib.path("1"), &["TITLE=encoded again"], &[1; 777]);
    lib.write("2", 5);
    did(&lib.revalidate(&pruning()), 2, 2, 0);
    assert_eq!(lib.plays("2"), mine(2, Some(5)));
}

/// Of a file that is there twice, each track keeps its own tags, and nothing is refused
/// until one of the two is another file.
#[test]
fn identical_files_are_refused_only_once_one_is_another() {
    let lib = Library::with(2);
    std::fs::copy(lib.path("1"), lib.path("copy")).unwrap();
    lib.scan();
    let copy = lib
        .db
        .get_track_by_path(&lib.path("copy"))
        .unwrap()
        .unwrap();
    let tag = Tag::new("title", "live 1", 0);
    lib.db.replace_tags(copy.id, &[tag]).unwrap();
    let both = |plays| {
        assert_eq!(lib.plays("1"), mine(1, Some(1)));
        assert_eq!(lib.plays("copy"), ("live 1".into(), plays));
    };
    did(&lib.revalidate(&pruning()), 0, 3, 0);
    both(Some(1));

    // Another ctime, as after a `chmod`, and all else new as well, as on another drive.
    for names in [&["1"][..], &["copy"], &["1", "copy", "2"]] {
        for name in names {
            let (path, aside) = (lib.path(name), lib.path("aside"));
            std::fs::copy(&path, &aside).unwrap();
            std::fs::rename(&aside, &path).unwrap();
        }
        let count = names.len() as u64;
        did(&lib.revalidate(&pruning()), count, 3 - count, 0);
        both(Some(1));
    }

    lib.write("copy", 9);
    did(&lib.revalidate(&pruning()), 0, 2, 1);
    both(None);
}

/// Two copies that are given the same new tags, and a file with two names. No other file has
/// what they had. As targets of their own each is refused: the store says that the other has it.
#[test]
fn identical_files_that_change_alike_are_accepted() {
    for (linked, one_by_one) in [(false, false), (false, true), (true, false), (true, true)] {
        let lib = Library::with(2);
        if linked {
            std::fs::hard_link(lib.path("1"), lib.path("copy")).unwrap();
        } else {
            std::fs::copy(lib.path("1"), lib.path("copy")).unwrap();
        }
        lib.scan();
        for name in ["1", "copy"] {
            let audio = 1u32.to_be_bytes().repeat(9_000);
            common::write_flac(&lib.path(name), &["TITLE=retagged"], &audio);
        }
        if one_by_one {
            let first = revalidate_with(&lib.db, &lib.path("1"), &options()).unwrap();
            did(&first, 0, 0, 1);
            let second = revalidate_with(&lib.db, &lib.path("copy"), &options()).unwrap();
            did(&second, 0, 0, 1);
        }
        did(&lib.revalidate(&pruning()), 2, 1, 0);
        assert_eq!(lib.plays("1"), mine(1, Some(1)), "{linked} {one_by_one}");
    }
}

/// The size of a file is not in its fingerprint: a trailer after the audio changes the one and
/// not the other.
#[test]
fn a_song_of_another_size_than_it_had_is_still_known() {
    let lib = Library::with(0);
    let [a, b] = ["a.mp3", "b.mp3"].map(|name| lib.root.join(name));
    common::write_mp3(&a, &[&[0xFF, 0xFB, 0x90, 0x00][..], &[1; 5_000]].concat());
    common::write_mp3(&b, &[&[0xFF, 0xFB, 0x90, 0x00][..], &[2; 9_000]].concat());
    scan_directory_with(&lib.db, &lib.root, &options()).unwrap();
    let before = lib.db.list_tracks().unwrap();
    std::fs::rename(&a, &b).unwrap();
    let mut bytes = std::fs::read(&b).unwrap();
    bytes.extend([&b"TAG"[..], &[0; 125]].concat());
    std::fs::write(&b, bytes).unwrap();
    let stats = lib.revalidate(&pruning());
    assert_eq!((stats.updated, stats.pruned, stats.failed), (0, 0, 1));
    assert_eq!(lib.db.list_tracks().unwrap(), before);
}

/// The store says that the copy is the song that the track had. A `chmod` of the copy, which
/// this pass does not look at, takes nothing from that.
#[test]
fn a_copy_outside_the_target_counts_after_a_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let lib = Library::with(1);
    std::fs::copy(lib.path("1"), lib.path("copy")).unwrap();
    lib.scan();
    lib.write("1", 9);
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::set_permissions(lib.path("copy"), PermissionsExt::from_mode(0o600)).unwrap();
    let stats = revalidate_with(&lib.db, &lib.path("1"), &options()).unwrap();
    did(&stats, 0, 0, 1);
}

/// A copy of a song that is still there, over another one.
#[test]
fn a_file_replaced_by_a_copy_of_another_is_refused() {
    let lib = Library::with(2);
    std::fs::copy(lib.path("1"), lib.path("2")).unwrap();
    did(&lib.revalidate(&pruning()), 0, 1, 1);
    assert_eq!(lib.plays("1"), mine(1, Some(1)));
    assert_eq!(lib.plays("2"), mine(2, None));
}

/// The full hash finds what the fingerprint, which samples the audio, does not. That says
/// nothing of another track.
#[test]
fn a_full_hash_that_differs_alone_refuses_nothing() {
    let lib = Library::with(2);
    let mut full = options();
    full.checksum = ChecksumTier::Full;
    lib.revalidate(&full);
    let twin = std::fs::read(lib.path("1")).unwrap();
    std::fs::write(lib.path("twin"), &twin).unwrap();
    lib.scan();
    let mut bytes = twin;
    let between = bytes.len() * 2 / 3;
    bytes[between] ^= 0xFF;
    std::fs::write(lib.path("1"), bytes).unwrap();
    let row = |lib: &Library| lib.db.get_track_by_path(&lib.path("1")).unwrap().unwrap();
    let before = row(&lib);
    assert_eq!(lib.revalidate(&full).failed, 0);
    let after = row(&lib);
    assert_eq!(
        after.fingerprint, before.fingerprint,
        "not between the samples"
    );
    assert_ne!(after.content_hash, before.content_hash);
}

/// A track without a fingerprint has nothing to go by, and gets its first one.
#[test]
fn a_track_without_a_fingerprint_is_updated_as_before() {
    let lib = Library::with(2);
    for track in lib.db.list_tracks().unwrap() {
        let clear = musefs_db::ChecksumWrite::Clear;
        lib.db.set_track_checksums(track.id, clear, clear).unwrap();
    }
    lib.swap("1", "2");
    did(&lib.revalidate(&options()), 2, 0, 0);
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % sides as u64).unwrap()
    }
}

/// Files are renamed at random, over each other's names and to new ones, and new songs come
/// in, with scans, revalidates and prunes in between. Nothing is deleted, so there is
/// evidence for all of it.
#[test]
fn no_title_plays_another_song_whatever_is_renamed() {
    let (mut refused, mut updated, mut pruned) = (0, 0, 0);
    for seed in 1..=60u64 {
        let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let lib = Library::with(5);
        let mut songs = 5;
        for step in 0..12 {
            let mut names: Vec<String> = std::fs::read_dir(&lib.root)
                .unwrap()
                .map(|entry| name_of(&entry.unwrap().path()))
                .collect();
            names.sort();
            // A few of them go round, the last to a name that may be free.
            for _ in 0..dice.roll(4) {
                let from = &names[dice.roll(names.len())];
                let to = (1 + dice.roll(8)).to_string();
                if *from == to || !lib.path(from).exists() {
                    continue;
                }
                if lib.path(&to).exists() {
                    lib.swap(from, &to);
                } else {
                    lib.rename(from, &to);
                }
            }
            let name = (1 + dice.roll(8)).to_string();
            if songs < 8 && !lib.path(&name).exists() {
                songs += 1;
                lib.write(&name, songs);
            }
            let when = format!("seed {seed}, step {step}");
            lib.scan();
            lib.no_title_plays_another_song(&format!("{when}, scan"));
            let opts = if dice.roll(2) == 0 {
                pruning()
            } else {
                options()
            };
            let stats = lib.revalidate(&opts);
            refused += stats.failed;
            updated += stats.updated;
            pruned += stats.pruned;
            lib.no_title_plays_another_song(&when);
            if dice.roll(3) == 0 {
                lib.force();
                lib.no_title_plays_another_song(&format!("{when}, forced"));
                lib.scan();
            }
        }
    }
    assert!(
        refused > 100 && updated > 50 && pruned > 10,
        "{refused} {updated} {pruned}"
    );
}

const RF64: &[u8] = b"RF64\xFF\xFF\xFF\xFFWAVEds64";

/// A file is renamed over another song and cannot be read (#935). What tells it is the
/// track that it had, which stays until it can be read.
#[test]
fn a_file_that_cannot_be_read_keeps_the_track_it_had() {
    for (replaced, opts) in [
        (false, options()),
        (false, pruning()),
        (true, options()),
        (true, pruning()),
    ] {
        let lib = Library::with(3);
        lib.rename("1", "2");
        if replaced {
            lib.write("1", 5);
        }
        if !lib.lock("2") {
            return;
        }
        let failed = 1 + u64::from(replaced);
        for _ in 0..2 {
            let stats = lib.revalidate(&opts);
            did(&stats, 0, 1, failed);
            assert_eq!((stats.pruned, stats.missing), (0, u64::from(!replaced)));
            assert_eq!(lib.plays("1"), mine(1, None));
        }
        lib.unlock("2");
        for _ in 0..2 {
            let stats = lib.revalidate(&opts);
            did(&stats, 0, 1, failed);
            assert_eq!(stats.pruned, 0);
            assert_eq!(lib.plays("1"), mine(1, None));
            assert_eq!(lib.plays("2"), mine(2, None));
        }
        lib.rename("2", "1");
        lib.write("2", 2);
        did(&lib.revalidate(&opts), 2, 1, 0);
        for song in 1..=3 {
            assert_eq!(lib.plays(&song.to_string()), mine(song, Some(song)));
        }
    }
}

/// A file that nobody can read, and that is still its own track's, holds back nothing.
#[test]
fn a_chmod_holds_nothing_back() {
    let lib = Library::with(4);
    for name in ["1", "2", "3", "4"] {
        lib.mode(name, 0o600);
    }
    did(&lib.revalidate(&pruning()), 4, 0, 0);
    lib.remove("4");
    lib.write("1", 1);
    if !lib.lock("2") {
        return;
    }
    let stats = lib.revalidate(&pruning());
    did(&stats, 1, 1, 1);
    assert_eq!(stats.pruned, 1);
    lib.remove("1");
    lib.lock("3");
    let stats = lib.revalidate(&pruning());
    did(&stats, 0, 0, 2);
    assert_eq!(stats.pruned, 1);
}

/// It delays the other track, and nothing is lost by that.
#[test]
fn an_unrelated_file_with_the_same_size_and_time_only_delays_a_track() {
    let lib = Library::with(4);
    let time = lib.time("1");
    let audio = [&[0xFF, 0xF8, 0, 1][..], &1u32.to_be_bytes().repeat(9_000)].concat();
    common::write_flac(&lib.path("1"), &["TITLE=a new version"], &audio);
    // Another file than it was, or its inode would say that it is its own track's.
    lib.write("aside", 4);
    lib.set_time("aside", time);
    lib.rename("aside", "4");
    if !lib.lock("4") {
        return;
    }
    did(&lib.revalidate(&pruning()), 0, 2, 2);
    lib.unlock("4");
    did(&lib.revalidate(&pruning()), 2, 2, 0);
    for song in 1..=4 {
        assert_eq!(lib.plays(&song.to_string()), mine(song, Some(song)));
    }
}

/// The inode still tells it, where the store has one, unless its size is another one too.
#[test]
fn a_file_that_was_touched_after_its_rename_is_known_by_its_inode() {
    for grown in [false, true] {
        let lib = Library::with(3);
        let track = lib.db.get_track_by_path(&lib.path("1")).unwrap().unwrap();
        if track.backing_ino.is_none() {
            return;
        }
        lib.rename("1", "2");
        if grown {
            use std::io::Write;
            let file = std::fs::File::options().append(true).open(lib.path("2"));
            file.unwrap().write_all(&[0; 7]).unwrap();
        }
        lib.set_time("2", SystemTime::UNIX_EPOCH);
        if !lib.lock("2") {
            return;
        }
        assert_eq!(lib.revalidate(&pruning()).pruned, u64::from(grown));
        lib.unlock("2");
        let refused = lib.revalidate(&pruning());
        did(&refused, u64::from(grown), 1, u64::from(!grown));
    }
}

/// A limit: such a file passes for the one its own track had, whatever its inode says.
#[test]
fn a_file_with_the_size_and_time_of_the_song_it_replaced_is_not_known() {
    let lib = Library::with(4);
    lib.set_time("4", lib.time("1"));
    did(&lib.revalidate(&options()), 1, 3, 0);
    lib.rename("1", "4");
    if !lib.lock("4") {
        return;
    }
    assert_eq!(lib.revalidate(&pruning()).pruned, 1);
    lib.unlock("4");
    did(&lib.revalidate(&pruning()), 1, 2, 0);
    assert_eq!(lib.plays("4"), mine(4, Some(1)));
}

/// An update without checksums can clear the fingerprint of a file that still has it.
#[test]
fn an_update_without_checksums_does_not_clear_what_may_be_needed() {
    for (tier, updated) in [(ChecksumTier::None, 0), (ChecksumTier::Fingerprint, 1)] {
        let lib = Library::with(3);
        let time = lib.time("1");
        std::fs::copy(lib.path("1"), lib.path("2")).unwrap();
        lib.set_time("2", time);
        lib.mode("1", 0o600);
        if !lib.lock("2") {
            return;
        }
        let mut opts = options();
        opts.checksum = tier;
        did(&lib.revalidate(&opts), updated, 1, 2 - updated);
        lib.unlock("2");
        did(&lib.revalidate(&options()), 1 - updated, 1 + updated, 1);
        assert_eq!(lib.plays("1"), mine(1, Some(1)));
        assert_eq!(lib.plays("2"), mine(2, None));
    }
}

#[test]
fn a_missing_track_without_a_fingerprint_is_kept_too() {
    let lib = Library::with(3);
    lib.mode("1", 0o600);
    let mut opts = options();
    opts.checksum = ChecksumTier::None;
    did(&lib.revalidate(&opts), 1, 2, 0);
    let track = lib.db.get_track_by_path(&lib.path("1")).unwrap().unwrap();
    assert_eq!(track.fingerprint, None);
    lib.rename("1", "2");
    if !lib.lock("2") {
        return;
    }
    assert_eq!(lib.revalidate(&pruning()).pruned, 0);
}

/// One that was read is known not to be a song, so it keeps no other track. A prune goes on
/// deleting the track of one that musefs does not serve.
#[test]
fn a_file_that_was_read_and_is_no_song_holds_nothing_back() {
    for (start, own) in [(&b"garbage"[..], 0), (RF64, 1)] {
        let lib = Library::with_wav();
        lib.write_other("a.wav", start, "1");
        lib.remove("1");
        let stats = lib.revalidate(&pruning());
        did(&stats, 0, 2, 1);
        assert_eq!(stats.pruned, 1 + own);
    }
}

/// What a file that cannot be read may have had stays, also if a file that musefs does not
/// serve has taken its place.
#[test]
fn the_track_of_an_unsupported_file_is_kept_for_one_that_cannot_be_read() {
    let lib = Library::with_wav();
    lib.rename("a.wav", "2");
    lib.write_other("a.wav", RF64, "3");
    if !lib.lock("2") {
        return;
    }
    let stats = lib.revalidate(&pruning());
    did(&stats, 0, 2, 2);
    assert_eq!(stats.pruned, 0);
}

/// The scan could not read a file under its new name (#987). The other tracks go.
#[test]
fn a_prune_keeps_the_track_of_a_moved_file_that_no_scan_could_read() {
    let lib = Library::with(4);
    lib.rename("1", "9");
    lib.remove("3");
    if !lib.lock("9") {
        return;
    }
    lib.scan();
    let stats = lib.revalidate(&pruning());
    did(&stats, 0, 2, 0);
    assert_eq!((stats.pruned, stats.missing, stats.kept), (1, 1, 0));
    assert_eq!(lib.names(), ["1", "2", "4"]);
    lib.unlock("9");
    lib.scan();
    assert_eq!(lib.plays("9"), mine(1, Some(1)));
    assert_eq!(lib.revalidate(&pruning()).pruned, 0);
    assert_eq!(lib.names(), ["2", "4", "9"]);
}

/// It lasts until the file has a track, also if that is a new one.
#[test]
fn a_prune_keeps_the_track_of_a_moved_file_until_a_scan() {
    for tier in [ChecksumTier::Fingerprint, ChecksumTier::None] {
        let lib = Library::with(2);
        lib.rename("1", "9");
        for _ in 0..2 {
            let stats = lib.revalidate(&pruning());
            assert_eq!((stats.pruned, stats.missing), (0, 1));
        }
        let mut opts = options();
        opts.checksum = tier;
        scan_directory_with(&lib.db, &lib.root, &opts).unwrap();
        let moved = tier == ChecksumTier::Fingerprint;
        assert_eq!(lib.revalidate(&pruning()).pruned, u64::from(!moved));
        assert_eq!(lib.names(), ["2", "9"]);
        let title = if moved { "mine 1" } else { "file 1" };
        assert_eq!(lib.plays("9"), (title.to_owned(), Some(1)));
    }
}

/// With links followed, a file with several names is taken for one, and the name that no track
/// has is left out of the pass. It counts all the same, whichever name comes first.
#[test]
fn a_prune_that_follows_links_keeps_the_track_of_a_renamed_hard_link() {
    // Some filesystems list names by a hash, and some by age. So there are several names, and
    // either of the two is the newer one.
    let names = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    for (renamed, newer) in names
        .iter()
        .flat_map(|name| [(*name, true), (*name, false)])
    {
        let lib = Library::with(0);
        lib.write("a", 1);
        std::fs::hard_link(lib.path("a"), lib.path("b")).unwrap();
        lib.scan();
        assert_eq!(lib.names(), ["a", "b"]);
        lib.rename("a", renamed);
        if !newer {
            lib.remove("b");
            std::fs::hard_link(lib.path(renamed), lib.path("b")).unwrap();
        }
        let mut opts = pruning();
        opts.follow_symlinks = true;
        let stats = lib.revalidate(&opts);
        assert_eq!((stats.pruned, stats.missing), (0, 1), "{renamed}");
        lib.scan();
        assert_eq!(lib.plays(renamed), mine(1, Some(1)));
        assert_eq!(lib.revalidate(&opts).pruned, 0);
        assert_eq!(lib.names(), [renamed, "b"]);
        // One that is deleted goes, though the file is there under the other name.
        lib.remove(renamed);
        assert_eq!(lib.revalidate(&opts).pruned, 1);
    }
}

/// A limit: a file outside the target keeps no track, also if a link leads there.
#[test]
fn a_file_that_a_link_leads_to_outside_the_target_keeps_no_track() {
    let lib = Library::with(2);
    let outside = tempfile::tempdir().unwrap();
    let elsewhere = outside.path().join("9.flac");
    let time = lib.time("1");
    std::fs::copy(lib.path("1"), &elsewhere).unwrap();
    let file = std::fs::File::options().append(true).open(&elsewhere);
    file.unwrap().set_modified(time).unwrap();
    lib.remove("1");
    std::os::unix::fs::symlink(&elsewhere, lib.path("9")).unwrap();
    let mut opts = pruning();
    opts.follow_symlinks = true;
    assert_eq!(lib.revalidate(&opts).pruned, 1);
}

/// It takes the same size and the same time, and a scan lets the track go.
#[test]
fn an_unrelated_file_without_a_track_keeps_one_only_until_a_scan() {
    for (song, kept) in [(4, 1), (5, 0)] {
        let lib = Library::with(2);
        lib.write("9", song);
        lib.set_time("9", lib.time("1"));
        lib.remove("1");
        let stats = lib.revalidate(&pruning());
        assert_eq!((stats.pruned, stats.missing), (1 - kept, kept), "{song}");
        lib.scan();
        assert_eq!(lib.revalidate(&pruning()).pruned, kept);
        assert_eq!(lib.names(), ["2", "9"]);
    }
}

/// No scan gives such a file a track. The one that it keeps is that of a missing file, not of
/// one that musefs does not serve.
#[test]
fn a_file_that_no_scan_takes_keeps_a_missing_track_for_good() {
    let lib = Library::with_wav();
    lib.write_other("b.wav", RF64, "1");
    lib.remove("1");
    scan_directory_with(&lib.db, &lib.root, &options()).unwrap();
    assert_eq!(lib.revalidate(&pruning()).pruned, 0);
    lib.write_other("c.wav", b"garbage", "a.wav");
    lib.write_other("a.wav", RF64, "3");
    assert_eq!(lib.revalidate(&pruning()).pruned, 1);
    assert_eq!(lib.names(), ["1", "2", "3"]);
    lib.remove("b.wav");
    assert_eq!(lib.revalidate(&pruning()).pruned, 1);
    assert_eq!(lib.names(), ["2", "3"]);
}

/// A file without a track does not show that the storage is there.
#[test]
fn a_file_that_may_have_moved_is_no_sign_that_the_library_is_there() {
    let lib = Library::with(3);
    lib.rename("1", "9");
    lib.remove("2");
    lib.remove("3");
    let mut opts = pruning();
    opts.prune_confirmed = false;
    let refused = revalidate_with(&lib.db, &lib.root, &opts);
    assert!(matches!(
        refused,
        Err(musefs_core::CoreError::LibraryMissing { tracks: 3, .. })
    ));
    assert_eq!(lib.names(), ["1", "2", "3"]);
    assert_eq!(lib.revalidate(&pruning()).pruned, 2);
    assert_eq!(lib.names(), ["1"]);
}
