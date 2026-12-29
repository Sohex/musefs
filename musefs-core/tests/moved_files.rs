//! A track goes with its file, whatever name that has by now (#889, #890, #893).
//!
//! Files get a title of someone's own. Then they are renamed, swapped, renumbered, deleted,
//! copied, linked, touched, added and locked at random, and scans, revalidates and prunes run in between. What
//! is judged is the title that the store has for each file, which is known by its inode. That
//! does not ask musefs which file is which.
//!
//! `MUSEFS_MOVES_SEEDS` is how many worlds to try, and `MUSEFS_MOVES_SEED` the first.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use musefs_core::{
    ChecksumTier, Exclusions, MatchStrictness, MovedTrack, OfTarget, ProgressSink, PrunedTrack,
    RevalidateStats, ScanOptions, ScanStats, preview_prune, preview_prune_all, revalidate_all,
    revalidate_with, scan_all, scan_directory_with,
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
    write_wav(path, &data);
}

fn write_wav(path: &Path, data: &[u8]) {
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

/// The same in a form that musefs refuses.
fn write_unsupported(path: &Path, song: u32) {
    write_song(path, song);
    let mut bytes = std::fs::read(path).unwrap();
    bytes[..4].copy_from_slice(b"RF64");
    std::fs::write(path, bytes).unwrap();
}

fn song_at(path: &Path) -> u32 {
    let bytes = std::fs::read(path).unwrap();
    u32::from_le_bytes(bytes[44..48].try_into().unwrap())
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

type Foreseen = (BTreeSet<(PathBuf, u64)>, BTreeSet<PathBuf>);

type Scanned = (u64, BTreeMap<PathBuf, (Option<String>, bool)>);

struct World {
    dir: tempfile::TempDir,
    db: Db,
    songs: u32,
    /// The titles that each file was given, by its inode, and the song that it is. That is one
    /// for each of its names, if it has several.
    titles: BTreeMap<u64, Vec<(String, u32)>>,
    /// Which song each title was given to.
    of_song: BTreeMap<String, u32>,
    /// The titles of files that are deleted.
    lost: BTreeSet<String>,
    /// Those of tracks that have lost their fingerprint or inode number. Nothing is said of these.
    unknown: BTreeSet<String>,
    /// The titles of a file of which a hard link was removed. One of them at least is of a name
    /// that is there.
    one_of: BTreeMap<u64, Vec<String>>,
    /// The files that have had several names.
    linked: BTreeSet<u64>,
    /// The inode numbers that several tracks had before the last command, with the ids of these.
    shared: BTreeMap<u64, Vec<i64>>,
    /// Whether before the last command two tracks had the same bytes, or one had no fingerprint. Such
    /// a one is kept while any file that can be its own is unsettled.
    are_some_alike: bool,
    /// The files that had a name outside the target of the last prune, and no track there. A prune
    /// does not find these.
    out_of_sight: BTreeSet<u64>,
    /// Those that had no name in the targets of the last command at all, if these were a part of
    /// the library. A copy there is as good.
    outside: BTreeSet<u64>,
    locked: Option<PathBuf>,
    /// Whether the commands follow links.
    follow: bool,
    /// See [`World::delete`].
    held: std::cell::RefCell<Vec<std::fs::File>>,
}

fn names(path: &Path) -> usize {
    let links = std::os::unix::fs::MetadataExt::nlink(&std::fs::metadata(path).unwrap());
    usize::try_from(links).unwrap()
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
            one_of: BTreeMap::new(),
            linked: BTreeSet::new(),
            shared: BTreeMap::new(),
            are_some_alike: false,
            out_of_sight: BTreeSet::new(),
            outside: BTreeSet::new(),
            locked: None,
            follow: false,
            held: std::cell::RefCell::default(),
        };
        for n in 0..songs {
            world.add(&format!("{}/{:02}.wav", n % 2, n / 2));
        }
        world.scan();
        world.title_all();
        world
    }

    /// One in which most files are the same as others: copies, and hard links.
    fn of_same() -> World {
        let mut world = World::new(4);
        for (n, name) in ["0/c.wav", "1/c.wav"].into_iter().enumerate() {
            write_song(&world.at(name), 1 + u32::try_from(n).unwrap());
        }
        for (of, name) in [("0/00.wav", "1/l.wav"), ("1/c.wav", "0/l.wav")] {
            std::fs::hard_link(world.at(of), world.at(name)).unwrap();
        }
        world.scan();
        world.revalidate(false); // the links gave the files a new ctime
        world.title_all();
        world
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    /// Delete a file, and hold it open. ext4 gives the inode number of a deleted file to the next new
    /// one, and tmpfs does not, so a test would do one thing here and another there. The random
    /// libraries take what they get.
    fn delete(&self, name: &str) {
        self.hold(&self.at(name));
        std::fs::remove_file(self.at(name)).unwrap();
    }

    /// The same for a file that has the new name already.
    fn rename(&self, from: &str, to: &str) {
        self.hold(&self.at(to));
        std::fs::rename(self.at(from), self.at(to)).unwrap();
    }

    fn hold(&self, path: &Path) {
        self.held.borrow_mut().extend(std::fs::File::open(path));
    }

    fn add(&mut self, name: &str) -> u32 {
        self.songs += 1;
        write_song(&self.at(name), self.songs);
        self.songs
    }

    fn scan(&self) {
        let opts = Self::options(|o| o.follow_symlinks = self.follow);
        scan_directory_with(&self.db, &self.root(), &opts).unwrap();
    }

    /// A scan of these targets, as one command.
    fn scan_each(&self, targets: &[PathBuf]) {
        let opts = Self::options(|o| {
            o.follow_symlinks = self.follow;
        });
        scan_each(&self.db, targets, &opts);
    }

    fn options(change: impl FnOnce(&mut ScanOptions)) -> ScanOptions {
        let mut opts = ScanOptions::default();
        change(&mut opts);
        opts
    }

    fn revalidate(&self, prune: bool) -> RevalidateStats {
        let opts = Self::options(|o| (o.prune, o.follow_symlinks) = (prune, self.follow));
        revalidate_with(&self.db, &self.root(), &opts).unwrap()
    }

    /// A prune of these targets, as one command, after a dry run that has to say the same.
    fn prune(&self, targets: &[PathBuf], checksum: ChecksumTier) {
        prune_each(self, targets, |o| {
            (o.checksum, o.follow_symlinks) = (checksum, self.follow);
        });
    }

    fn prune_confirmed(&self) {
        prune_each(self, &[self.root()], |o| {
            (o.prune_confirmed, o.follow_symlinks) = (true, self.follow);
        });
    }

    /// What is done is not to turn on which target comes first, nor on how many there are.
    fn targets_in_any_order(&self) {
        // Without a fingerprint a track is kept while any file as large is unsettled, which one
        // that an earlier pass has seen to is not. With `--confirm` that is no matter.
        let tracks = self.db.list_tracks().unwrap();
        let all_known = tracks.iter().all(|track| track.fingerprint.is_some());
        let linked = self.files().iter().any(|path| names(path) > 1);
        let folders = ["0", "1"].map(|name| self.at(name));
        let turned = [folders[1].clone(), folders[0].clone()];
        for confirmed in [false, true] {
            if !confirmed && !all_known {
                continue;
            }
            let whole = self.foreseen(&[self.root()], confirmed);
            // A folder with none of its files left is refused, if it is a target of its own.
            for targets in [&folders, &turned] {
                let each = self.foreseen(targets, confirmed);
                // Without `--confirm` a track can find the name of one link taken, and have
                // that of another by the next pass.
                let is_held_up = |each: &Foreseen, whole: &Foreseen| linked && each.1 == whole.1;
                let is_as_good = match (&each, &whole) {
                    (None, _) => true,
                    (Some(each), Some(whole)) => is_held_up(each, whole),
                    _ => false,
                };
                assert!(
                    each == whole || !confirmed && is_as_good,
                    "{targets:?} {confirmed}: {each:?} and not {whole:?}"
                );
            }
        }
        let mut files = self.files();
        let one = self.foreseen(&files, true);
        files.reverse();
        assert_eq!(self.foreseen(&files, true), one, "the files, turned around");
    }

    /// Break off a command over all of the library after some steps, as when it is killed. What is
    /// in the store then has to be as true as after a whole one.
    fn broken_off(&mut self, command: usize, steps: usize) {
        let left = AtomicU64::new(steps.try_into().unwrap());
        let opts = Self::options(|o| {
            o.follow_symlinks = self.follow;
            o.prune = command != 0;
            o.prune_recursive = o.prune;
            o.prune_confirmed = command == 7;
            o.jobs = 1;
            o.batch_bytes = 1; // each by itself
            o.progress = Some(ProgressSink::new(move |_| {
                // Without a message, unlike `panic!`.
                if left.fetch_sub(1, Ordering::Relaxed) == 0 {
                    std::panic::resume_unwind(Box::new("broken off"));
                }
            }));
        });
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if command == 0 {
                drop(scan_directory_with(&self.db, &self.root(), &opts));
            } else {
                drop(revalidate_with(&self.db, &self.root(), &opts));
            }
        }));
        self.check(false, command == 7);
        self.title_all();
        self.note_unknown();
    }

    /// The same command once more finds nothing to do. Only if some tracks had the same bytes, or
    /// nothing is known of what one had, can the first run settle more for the next. That comes to
    /// an end, and costs no title. Then each song is served, of these files too.
    fn is_done(&mut self, command: usize) {
        let had_links = !self.shared.is_empty() || self.files().iter().any(|path| names(path) > 1);
        let mut runs = if had_links || self.are_some_alike {
            4
        } else {
            0
        };
        loop {
            let left = if command == 0 {
                let opts = Self::options(|o| o.follow_symlinks = self.follow);
                let stats = scan_directory_with(&self.db, &self.root(), &opts).unwrap();
                (stats.scanned > 0).then(|| format!("{stats:?}"))
            } else {
                let more = self.foreseen(&[self.root()], command == 7);
                more.filter(|more| *more != Foreseen::default())
                    .map(|more| format!("{more:?}"))
            };
            let Some(left) = left else {
                self.shared.clear();
                self.check(command != 0 && self.locked.is_none(), command == 7);
                return;
            };
            assert!(runs > 0, "one more run still does this: {left}");
            runs -= 1;
            match command {
                0 => {}
                7 => self.prune_confirmed(),
                _ => self.prune(&[self.root()], ChecksumTier::Fingerprint),
            }
            self.check(false, command == 7);
        }
    }

    /// The next command is for this target alone.
    fn only(&mut self, target: &Path) {
        let (within, outside): (Vec<_>, Vec<_>) =
            (self.files().into_iter()).partition(|path| path.starts_with(target));
        let within: BTreeSet<u64> = within.iter().map(|path| inode(path)).collect();
        self.outside = (outside.iter().map(|path| inode(path)))
            .filter(|file| !within.contains(file))
            .collect();
    }

    /// Neither is what a scan does to turn on it. A file cannot be found to have changed, since
    /// nobody changes one. A forced scan leaves no file that musefs can read without a track.
    fn scan_in_any_order(&self) {
        let folders = ["0", "1"].map(|name| self.at(name));
        let turned = [folders[1].clone(), folders[0].clone()];
        let (files, mut files_turned) = (self.files(), self.files());
        files_turned.reverse();
        let own_name = PathBuf::from(self.root().file_name().unwrap());
        let mut plain = None;
        for (force, exclude) in [
            (false, None),
            // It is above the targets, and so makes no difference.
            (false, Some(own_name)),
            (false, Some(PathBuf::from("c*"))),
            (true, None),
        ] {
            let of_files = (&files[..], &files_turned[..]);
            for (one, other) in [(&folders[..], &turned[..]), of_files] {
                if exclude.is_some() && one.len() != 2 {
                    continue; // an excluded target is refused
                }
                let excluded = exclude.as_ref();
                let [one, other] = [one, other].map(|t| self.scanned(t, force, excluded));
                assert_eq!(one, other, "a scan, turned around: {force} {exclude:?}");
                match (&plain, &exclude) {
                    (None, _) => plain = Some(one),
                    (Some(plain), Some(name)) if name != Path::new("c*") => {
                        assert_eq!(*plain, one, "{} is above the targets", name.display());
                    }
                    _ => {}
                }
            }
        }
    }

    /// What a scan of these makes of a copy of the store: how many files failed, and the title
    /// of each track, with whether its file is served.
    fn scanned(&self, targets: &[PathBuf], force: bool, exclude: Option<&PathBuf>) -> Scanned {
        let dir = tempfile::tempdir().unwrap();
        let db = (self.db)
            .copy_for_test(&dir.path().join("copy.db"))
            .unwrap();
        let opts = Self::options(|o| {
            o.follow_symlinks = self.follow;
            o.force = force;
            o.exclude = Exclusions::new(exclude.map_or(&[], std::slice::from_ref)).unwrap();
        });
        let mut failed = 0;
        for (stats, target) in scan_each(&db, targets, &opts).iter().zip(targets) {
            assert_eq!(stats.raced, 0, "{force} {exclude:?} {}", target.display());
            failed += stats.failed;
        }
        let tracks = db.list_tracks().unwrap();
        if force {
            let served: BTreeSet<&PathBuf> = (tracks.iter())
                .filter(|track| serves(track))
                .map(|track| &track.backing_path)
                .collect();
            // Of several names for one file, one will do where links are followed.
            let inodes: BTreeSet<u64> = served.iter().map(|path| inode(path)).collect();
            for path in self.files() {
                let is_served =
                    served.contains(&path) || self.follow && inodes.contains(&inode(&path));
                let bytes = std::fs::read(&path);
                assert!(
                    is_served || !bytes.is_ok_and(|bytes| bytes.starts_with(b"RIFF")),
                    "{} is not served after a forced scan",
                    path.display()
                );
            }
        }
        // A track that is new is that of a file that had none, by any of its names.
        let had: BTreeSet<i64> = (self.db.list_tracks().unwrap().iter())
            .map(|track| track.id)
            .collect();
        let is_asked_for = |path: &Path| {
            let is_left_out = exclude == Some(&PathBuf::from("c*"))
                && path
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes()[0] == b'c');
            targets.iter().any(|folder| path.starts_with(folder)) && !is_left_out
        };
        let of_files: Vec<_> = (tracks.iter())
            .filter(|track| {
                let path = &track.backing_path;
                is_asked_for(path) && !path.is_symlink() && path.is_file()
            })
            .map(|track| (track, inode(&track.backing_path), &track.backing_path))
            .collect();
        // One that is of another file, and cannot go there yet, is not the one of this.
        let is_its_own =
            |track: &musefs_db::Track, file: u64| serves(track) || track.backing_ino == Some(file);
        for (new, file, path) in of_files.iter().filter(|_| self.follow) {
            let mut others = of_files.iter().filter(|(other, ..)| other.id != new.id);
            assert!(
                had.contains(&new.id)
                    || others.all(|(track, other, _)| other != file || !is_its_own(track, *file)),
                "{} is a file with a track",
                path.display()
            );
        }
        // What gets no track is said.
        for path in self
            .files()
            .iter()
            .filter(|path| failed == 0 && is_asked_for(path))
        {
            let mut all = of_files.iter();
            let has_track =
                all.any(|(_, file, at)| *at == path || self.follow && *file == inode(path));
            assert!(
                has_track,
                "{} has no track, and nothing says so",
                path.display()
            );
        }
        let tracks = tracks.into_iter().map(|track| {
            let (title, is_served) = (title(&db, track.id), serves(&track));
            (track.backing_path, (title, is_served))
        });
        let scanned = (failed, tracks.collect());
        if !force {
            self.costs_nothing(&db, &format!("{targets:?} without {exclude:?}"));
        }
        scanned
    }

    /// A scan of a part of the library, or in some order, is never why a later scan and prune of all
    /// of it delete the title of a file that is there.
    fn costs_nothing(&self, after: &Db, what: &str) {
        let dir = tempfile::tempdir().unwrap();
        let plain = (self.db)
            .copy_for_test(&dir.path().join("copy.db"))
            .unwrap();
        let [kept, wanted] = [after, &plain].map(|db| {
            let opts = Self::options(|o| o.follow_symlinks = self.follow);
            scan_directory_with(db, &self.root(), &opts).unwrap();
            // One that would delete all is refused, and deletes nothing.
            let _ = revalidate_with(
                db,
                &self.root(),
                &pruning(|o| o.follow_symlinks = self.follow),
            );
            let tracks = db.list_tracks().unwrap();
            tracks
                .iter()
                .filter_map(|t| title(db, t.id))
                .collect::<BTreeSet<_>>()
        });
        let of_files = self.titles.values().flatten().map(|(title, _)| title);
        for title in
            of_files.filter(|title| wanted.contains(*title) && !self.unknown.contains(*title))
        {
            assert!(kept.contains(title), "{title} is lost by a scan of {what}");
        }
    }

    /// A scan, of whatever, is never why a prune deletes a track that it would have kept. This goes for
    /// tracks of which nothing is known as well. And no prune without `--confirm` deletes the one track
    /// that had a file which is there, wherever that is and whatever the command may look at.
    fn scan_first(&self) {
        let one = [PathBuf::from("1")];
        let had = self.db.list_tracks().unwrap();
        let there: BTreeSet<u64> = self.files().iter().map(|path| inode(path)).collect();
        let is_its_only = |track: &musefs_db::Track| {
            let same = |other: &&musefs_db::Track| other.backing_ino == track.backing_ino;
            // One without the number can have it as well.
            let has_it = |other: &musefs_db::Track| {
                other.id != track.id
                    && serves(other)
                    && Some(inode(&other.backing_path)) == track.backing_ino
            };
            // The number of a deleted file can be that of a new one by now.
            let was_given = |ino| {
                let given = self.titles.get(&ino).into_iter().flatten();
                let title = title(&self.db, track.id);
                there.contains(&ino)
                    && given
                        .into_iter()
                        .any(|(its, _)| Some(its) == title.as_ref())
            };
            track.backing_ino.is_some_and(was_given)
                && had.iter().filter(same).count() == 1
                && !had.iter().any(has_it)
        };
        // By what the judge knows: its file is not there, and each that is the same is another's.
        let is_nowhere = |track: &musefs_db::Track| {
            let Some(title) = title(&self.db, track.id) else {
                return false;
            };
            let Some(song) = self.of_song.get(&title) else {
                return false;
            };
            self.files().into_iter().all(|path| {
                let given = self.titles.get(&inode(&path));
                let is_of_another = given.is_some_and(|given| {
                    !given.is_empty() && given.iter().all(|(other, _)| *other != title)
                });
                std::fs::read(&path).is_ok()
                    && (Some(inode(&path)) != track.backing_ino || song_at(&path) != *song)
                    && (song_at(&path) != *song || is_of_another)
            })
        };
        // A new song has the number of its file, as ext4 gives them out. A prune cannot know that it is
        // not the file itself, tagged anew. To a scan such a one is new.
        let is_reused = |track: &musefs_db::Track| {
            let song = title(&self.db, track.id).and_then(|title| self.of_song.get(&title));
            (self.files().iter())
                .filter(|path| Some(inode(path)) == track.backing_ino)
                .any(|path| std::fs::read(path).is_ok() && Some(&song_at(path)) != song)
        };
        let run = |scan: Option<(&PathBuf, &ScanOptions)>, prune: &ScanOptions, times: usize| {
            let dir = tempfile::tempdir().unwrap();
            let db = (self.db)
                .copy_for_test(&dir.path().join("copy.db"))
                .unwrap();
            if let Some((target, opts)) = scan {
                scan_directory_with(&db, target, opts).unwrap();
            }
            for _ in 0..times {
                // One that would delete all is refused, and deletes nothing.
                let _ = revalidate_with(&db, &self.root(), prune);
            }
            let tracks = db.list_tracks().unwrap();
            tracks.iter().map(|track| track.id).collect::<BTreeSet<_>>()
        };
        let excluding = |excluded: bool, checksum| {
            Self::options(|o| {
                (o.checksum, o.follow_symlinks) = (checksum, self.follow);
                o.exclude = Exclusions::new(if excluded { &one } else { &[] }).unwrap();
            })
        };
        let [plain, excluded, bare] = [
            excluding(false, ChecksumTier::Fingerprint),
            excluding(true, ChecksumTier::Fingerprint),
            excluding(false, ChecksumTier::None),
        ];
        for (how, opts) in [("", &plain), (" --exclude 1", &excluded)] {
            let mut prune = opts.clone();
            (prune.prune, prune.prune_recursive) = (true, true);
            // What one prune settles can settle more for the next, scan or no scan.
            let direct = run(None, &prune, 4);
            for track in &had {
                assert!(
                    direct.contains(&track.id) || !is_its_only(track),
                    "prune{how} deletes the track of {}, whose file is there",
                    track.backing_path.display()
                );
            }
            let [all, zero] = [self.root(), self.at("0")];
            for (target, scan) in [
                (&all, &plain),
                (&all, &excluded),
                (&all, &bare),
                (&zero, &plain),
            ] {
                let after = run(Some((target, scan)), &prune, 1);
                // One that has looked where the prune may not can tell that a file is gone.
                let saw_more = !how.is_empty() && !std::ptr::eq(scan, &raw const excluded);
                for track in had.iter().filter(|track| direct.contains(&track.id)) {
                    assert!(
                        after.contains(&track.id)
                            || (saw_more || is_reused(track)) && is_nowhere(track),
                        "prune{how} deletes the track of {} after a scan of {} with --checksum {:?} --exclude {:?}",
                        track.backing_path.display(),
                        target.display(),
                        scan.checksum,
                        scan.exclude
                    );
                }
            }
        }
    }

    /// The moves, with the inode that each is to, and the deletions of a prune of these targets. `None` if one is refused.
    fn foreseen(&self, targets: &[PathBuf], confirmed: bool) -> Option<Foreseen> {
        let opts = pruning(|o| {
            (o.prune_confirmed, o.follow_symlinks) = (confirmed, self.follow);
        });
        let mut all = Foreseen::default();
        for pass in preview_each(&self.db, targets, &opts) {
            let (stats, pruned) = pass.ok()?;
            for MovedTrack { from, to, .. } in stats.moved {
                // Which of two links it is, is no matter. Nor is it whether a track goes to its
                // file, or stays with a copy that has its place.
                if std::fs::read(&from).is_err() || song_at(&from) != song_at(&to) {
                    all.0.insert((from, inode(&to)));
                }
            }
            all.1.extend(pruned.into_iter().map(|track| track.path));
        }
        Some(all)
    }

    /// A file got a title. If it has more by now than names, one is of a name that is gone.
    fn give(&mut self, path: &Path, title: String, song: u32) {
        let titles = self.titles.entry(inode(path)).or_default();
        if names(path) == 1 {
            self.lost.extend(titles.drain(..).map(|(title, _)| title));
        } else if titles.len() == names(path) {
            // Nobody can say which.
            self.unknown
                .extend(titles.drain(..).map(|(title, _)| title));
        }
        titles.push((title, song));
    }

    /// Give each file that has a track and no title yet one of its own.
    fn title_all(&mut self) {
        for track in self.db.list_tracks().unwrap() {
            if title(&self.db, track.id).is_none() && serves(&track) {
                let song = song_at(&track.backing_path);
                let name = if self.of_song.contains_key(&title_of(song)) {
                    format!("Song {song}, a copy, {}", track.id)
                } else {
                    title_of(song)
                };
                let tag = Tag::new("title", &name, 0);
                self.db.replace_tags(track.id, &[tag]).unwrap();
                self.of_song.insert(name.clone(), song);
                self.give(&track.backing_path, name, song);
            }
        }
    }

    fn files(&self) -> Vec<PathBuf> {
        self.listed(false)
    }

    /// The symlinks, each in the place of a file that it led to at first.
    fn links(&self) -> Vec<PathBuf> {
        self.listed(true)
    }

    fn listed(&self, links: bool) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for folder in std::fs::read_dir(self.root()).unwrap() {
            for file in std::fs::read_dir(folder.unwrap().path()).unwrap() {
                let file = file.unwrap();
                if file.file_type().unwrap().is_symlink() == links {
                    found.push(file.path());
                }
            }
        }
        found.sort();
        found
    }

    fn remove(&mut self, path: &Path) {
        let titles = self.titles.remove(&inode(path)).unwrap_or_default();
        if names(path) == 1 {
            self.one_of.remove(&inode(path));
        } else if titles.len() == names(path)
            && !titles.iter().any(|(title, _)| self.unknown.contains(title))
        {
            let titles = titles.iter().map(|(title, _)| title.clone());
            self.one_of.insert(inode(path), titles.collect());
        }
        let titles = titles.into_iter().map(|(title, _)| title);
        if names(path) == 1 {
            self.lost.extend(titles);
        } else {
            self.unknown.extend(titles);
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
            let song = std::fs::read(&path).map(|_| song_at(&path)).ok();
            format!("  file {}: song {song:?}, {given:?}\n", name(&path))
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

    fn note_linked(&mut self) {
        let linked = self.files().into_iter().filter(|path| names(path) > 1);
        self.linked.extend(linked.map(|path| inode(&path)));
    }

    /// The titles of the tracks that have no fingerprint, or no inode number.
    fn note_unknown(&mut self) {
        self.note_linked();
        self.shared.clear();
        self.are_some_alike = false;
        let mut bytes = BTreeSet::new();
        for track in self.db.list_tracks().unwrap() {
            if let Some(ino) = track.backing_ino {
                self.shared.entry(ino).or_default().push(track.id);
            }
            self.are_some_alike |= track.fingerprint.is_none() || !bytes.insert(track.fingerprint);
        }
        self.shared.retain(|_, tracks| tracks.len() > 1);
        for track in self.db.list_tracks().unwrap() {
            if track.fingerprint.is_none() || track.backing_ino.is_none() {
                let title = title(&self.db, track.id);
                self.one_of
                    .retain(|_, titles| title.as_ref().is_none_or(|t| !titles.contains(t)));
                self.unknown.extend(title);
            }
        }
    }

    /// What is played under each title, by the mount's own rule of when a file is a track's.
    fn check(&mut self, settled: bool, confirmed: bool) {
        let mut played = BTreeSet::new();
        let linked = self.linked.clone();
        let titled = self.db.list_tracks().unwrap().into_iter();
        let before: Vec<(String, PathBuf)> = titled
            .filter_map(|track| Some((title(&self.db, track.id)?, track.backing_path)))
            .collect();
        for track in self.db.list_tracks().unwrap() {
            let Some(title) = title(&self.db, track.id).filter(|_| serves(&track)) else {
                continue;
            };
            played.insert(title.clone());
            let file = inode(&track.backing_path);
            let is_it = |titles: &[(String, u32)]| titles.iter().any(|(t, _)| *t == title);
            if self.titles.get(&file).is_some_and(|titles| is_it(titles)) {
                continue;
            }
            let song = song_at(&track.backing_path);
            let had = self.titles.iter().find(|(_, titles)| is_it(titles));
            let had = had.map(|(file, _)| *file);
            let own = self.titles.get(&file);
            // One of its names at least has had no title.
            let is_new = own.is_none_or(|titles| titles.len() < names(&track.backing_path));
            // Or each title that it had is with a file that is the same, so this is one more copy.
            let has_copy = |(title, _): &(String, u32)| {
                before.iter().any(|(of, path)| {
                    of == title
                        && *path != track.backing_path
                        && std::fs::read(path).is_ok()
                        && song_at(path) == song
                })
            };
            let is_new = is_new || own.is_some_and(|titles| titles.iter().all(has_copy));
            let known = |titles: &Vec<(String, u32)>| {
                !titles.iter().any(|(own, _)| self.unknown.contains(own))
            };
            let known = own.is_none_or(known);
            if known && !self.unknown.contains(&title) {
                // A file that nobody has seen before takes the name of one that is nowhere any
                // more. That is what a better copy of the same song looks like, which keeps it.
                // And one that is the same to the byte is as good as the one that was named.
                // Until the file that was named is gone, though, its name is for that one alone.
                // Of hard links nothing says which was which, so there it can be either.
                let linked = had
                    .is_some_and(|file| linked.contains(&file) || self.shared.contains_key(&file));
                // Of two titles for a file with one name, one has lost its link.
                let lost_its_link = had.is_some_and(|file| {
                    let links = self.files().into_iter().filter(|path| inode(path) == file);
                    self.titles[&file].len() > links.count()
                });
                let same_song = self.of_song.get(&title) == Some(&song);
                assert!(
                    (same_song && (had.is_none_or(|file| self.outside.contains(&file)) || linked))
                        || (is_new
                            && (self.lost.contains(&title)
                                || lost_its_link
                                || had.is_some_and(|file| self.out_of_sight.contains(&file)))),
                    "song {song} under {title:?}"
                );
            }
            self.lost.remove(&title);
            self.of_song.insert(title.clone(), song);
            if let Some(had) = had {
                self.titles
                    .get_mut(&had)
                    .unwrap()
                    .retain(|(t, _)| *t != title);
            }
            // The one that had this file is of none that is there, or of one that is the same.
            self.give(&track.backing_path, title, song);
        }
        let titles: BTreeSet<String> = (self.db.list_tracks().unwrap().iter())
            .filter_map(|track| title(&self.db, track.id))
            .collect();
        for (file, given) in &mut self.titles {
            if self.out_of_sight.contains(file) {
                given.retain(|(title, _)| {
                    let stays = titles.contains(title);
                    if !stays {
                        self.lost.insert(title.clone());
                    }
                    stays
                });
            }
        }
        (self.one_of).retain(|file, _| !self.out_of_sight.contains(file));
        let out_of_sight = std::mem::take(&mut self.out_of_sight);
        self.outside.clear();
        // Nothing moves to where one of two is that are the same, and that can hold up others.
        let mut songs = BTreeMap::new();
        for (_, song) in self.titles.values().flatten() {
            *songs.entry(*song).or_insert(0) += 1;
        }
        let twice = songs.values().any(|n| *n > 1);
        if confirmed {
            self.one_of.clear();
        }
        // Unless each name that is left has got another title.
        for path in self.files() {
            let given = self.titles.get(&inode(&path)).map_or(0, Vec::len);
            if given >= names(&path) {
                self.one_of.remove(&inode(&path));
            }
        }
        for of_one in self.one_of.values() {
            assert!(
                of_one.iter().any(|title| titles.contains(title)),
                "none of {of_one:?} is in the store any more"
            );
        }
        if confirmed {
            // The user has said that these may go: any that can be of more than one file, or
            // whose file cannot be read. All others were found.
            let locked = self.locked.as_deref().map(inode);
            let files = self
                .files()
                .into_iter()
                .filter(|path| locked != Some(inode(path)));
            let mut same = BTreeMap::new();
            for path in files {
                *same.entry(song_at(&path)).or_insert(0) += 1;
            }
            for (file, given) in &mut self.titles {
                // Another that had the same file can have lost its link, and then has no file here.
                let shared = |song: &u32| {
                    let mut unknown = self.unknown.iter();
                    unknown.any(|title| self.of_song.get(title) == Some(song))
                };
                let in_doubt =
                    |song: &u32| songs[song] > 1 || same.get(song) != Some(&1) || shared(song);
                given.retain(|(title, song)| {
                    let stays = titles.contains(title) || Some(*file) != locked && !in_doubt(song);
                    if !stays {
                        self.lost.insert(title.clone());
                    }
                    stays
                });
            }
        }
        // So can a track that musefs knows nothing of.
        // And one whose file was replaced by a copy, which has the name of another track by now:
        // that is not sure enough to delete the other for it.
        let files = self.files();
        let inodes: BTreeSet<u64> = files.iter().map(|path| inode(path)).collect();
        let tracks = self.db.list_tracks().unwrap();
        let has_moved_copy = tracks.iter().any(|track| {
            let song = title(&self.db, track.id).and_then(|title| self.of_song.get(&title));
            !track.backing_ino.is_some_and(|ino| inodes.contains(&ino))
                && files.iter().any(|path| {
                    let is_of_another = |t: &musefs_db::Track| t.backing_path == **path;
                    **path != track.backing_path
                        && std::fs::read(path).is_ok()
                        && Some(&song_at(path)) == song
                        && tracks.iter().any(is_of_another)
                })
        });
        // Or a link has the path of one, which may be all that there is to see of its file.
        let is_linked = tracks.iter().any(|track| track.backing_path.is_symlink());
        let held_up = has_moved_copy || is_linked || !self.unknown.is_disjoint(&titles);
        // As many as it has names, if several had it: the link of each other one is gone.
        for (file, had) in &self.titles {
            let links = files.iter().filter(|path| inode(path) == *file).count();
            let kept = had.iter().filter(|(title, _)| titles.contains(title));
            assert!(
                had.len() <= links || kept.count() >= links,
                "of {had:?} fewer than {links} are in the store"
            );
        }
        let links_of = |file: &u64| files.iter().filter(|path| inode(path) == *file).count();
        // By the tracks that had it too: of those without a fingerprint nothing is said by title.
        let had_by = |file: &u64| self.shared.get(file).map_or(0, Vec::len);
        for (file, had) in &self.shared {
            if confirmed || out_of_sight.contains(file) {
                continue;
            }
            let kept = tracks.iter().filter(|track| had.contains(&track.id));
            assert!(
                kept.count() >= links_of(file).min(had.len()),
                "too few tracks of file {file}"
            );
        }
        let surplus =
            |file: &u64, had: &[(String, u32)]| had.len().max(had_by(file)) > links_of(file);
        let all = self.titles.iter();
        for (file, title, is_one_of) in
            all.flat_map(|(file, had)| had.iter().map(move |(t, _)| (file, t, surplus(file, had))))
        {
            // Another track had the same file, and was in doubt with it until this command.
            let held_up = held_up || self.shared.contains_key(file);
            if self.unknown.contains(title) || is_one_of && !titles.contains(title) {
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

fn touch(path: &Path, seconds: usize) {
    let seconds = std::time::Duration::from_secs(seconds.try_into().unwrap());
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + seconds).unwrap();
}

fn change(world: &mut World, rng: &mut Rng) -> String {
    world.note_linked();
    let files = world.files();
    let one = files[rng.below(files.len())].clone();
    let what = rng.below(20);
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
        9 => {
            let link = world.at(&format!("{}/l{}.wav", rng.below(2), rng.below(1 << 30)));
            std::fs::hard_link(&one, link).unwrap();
        }
        8 => {
            // One that musefs does not serve takes the name.
            let to = world.at(&format!("{}/u{}.wav", rng.below(2), rng.below(1 << 30)));
            std::fs::rename(&one, to).unwrap();
            world.songs += 1;
            write_unsupported(&one, world.songs);
        }
        // Many have the same time.
        11 => touch(&one, rng.below(1 << 30) * rng.below(2)),
        16 => {
            // A track is as an older version has left it.
            if world.db.get_track_by_path(&one).unwrap().is_some() {
                let name = one.strip_prefix(world.root()).unwrap().to_owned();
                let what = rng.below(3);
                if what != 0 {
                    without_inode(world, name.to_str().unwrap());
                }
                if what != 1 {
                    without_fingerprint(world, name.to_str().unwrap());
                }
            }
        }
        17 => {
            // One takes the name of another, and each name that it had has a copy.
            let other = files[rng.below(files.len())].clone();
            if inode(&other) != inode(&one) {
                let had = files.iter().filter(|file| inode(file) == inode(&one));
                let had: Vec<PathBuf> = had.cloned().collect();
                world.remove(&other);
                let song = song_at(&one);
                std::fs::rename(&one, other).unwrap();
                for name in had {
                    let copy = name.with_extension("new");
                    write_song(&copy, song);
                    std::fs::rename(copy, name).unwrap();
                }
            }
        }
        12 if files.len() > 5 => {
            // One takes the name of another, which is gone then. If one is the same, of that,
            // and sometimes another of its own names is gone too.
            let others = files.iter().filter(|file| inode(file) != inode(&one));
            let (same, others): (Vec<_>, Vec<_>) =
                others.partition(|file| song_at(file) == song_at(&one));
            let others = if same.is_empty() { others } else { same };
            if let Some(link) = (files.iter())
                .find(|file| **file != one && inode(file) == inode(&one))
                .filter(|_| rng.below(2) == 0)
            {
                world.remove(link);
            }
            if !others.is_empty() {
                let other = others[rng.below(others.len())];
                world.remove(other);
                std::fs::rename(one, other).unwrap();
            }
        }
        13 => {
            // A new file with the bytes of one takes the name of another.
            let other = files[rng.below(files.len())].clone();
            let song = song_at(&one);
            let copy = other.with_extension("new");
            write_song(&copy, song);
            world.remove(&other);
            std::fs::rename(copy, other).unwrap();
        }
        14 => {
            // A hard link of one takes the name of another.
            let other = files[rng.below(files.len())].clone();
            if inode(&other) != inode(&one) {
                world.remove(&other);
                std::fs::hard_link(one, other).unwrap();
            }
        }
        15 => {
            // All that are the same take each other's names.
            let song = song_at(&one);
            let same = files.into_iter().filter(|file| song_at(file) == song);
            let same: Vec<PathBuf> = same.collect();
            let mut to = same.clone();
            to.rotate_left(1);
            rename_all(&same.into_iter().zip(to).collect::<Vec<_>>());
        }
        18 => {
            // One goes elsewhere, and a link in its place leads there.
            let to = world.at(&format!("{}/s{}.wav", rng.below(2), rng.below(1 << 30)));
            std::fs::rename(&one, &to).unwrap();
            std::os::unix::fs::symlink(to, one).unwrap();
        }
        19 => {
            for link in world.links() {
                std::fs::remove_file(link).unwrap();
            }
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
        let mut world = if seed.is_multiple_of(2) {
            World::new(8)
        } else {
            World::of_same()
        };
        let mut done = Vec::new();
        for _ in 0..12 {
            // One that is locked cannot be read by the changes either, and is the last.
            for _ in 0..=rng.below(2) {
                if world.locked.is_none() {
                    done.push(change(&mut world, &mut rng));
                }
            }
            let command = rng.below(13);
            world.follow = rng.below(3) == 0;
            done.push(format!(
                "command {command}{}",
                if world.follow { " -L" } else { "" }
            ));
            world.note_unknown();
            let before = world.describe();
            let folders = ["0", "1"].map(|name| world.at(name));
            let files = world.files();
            let in_any_order = rng.below(4) == 0; // which takes ten dry runs
            let run = std::panic::AssertUnwindSafe(|| {
                if in_any_order {
                    world.targets_in_any_order();
                    world.scan_in_any_order();
                    world.scan_first();
                }
            });
            if let Err(why) = std::panic::catch_unwind(run) {
                eprintln!("seed {seed}: {}", done.join(", "));
                eprintln!("before:\n{before}");
                std::panic::resume_unwind(why);
            }
            let steps = (rng.below(3) == 0).then(|| rng.below(60));
            if let Some(steps) = steps.filter(|_| matches!(command, 0 | 2 | 7)) {
                done.push(format!("broken off after {steps}"));
                let run = std::panic::AssertUnwindSafe(|| world.broken_off(command, steps));
                if let Err(why) = std::panic::catch_unwind(run) {
                    eprintln!("seed {seed}: {}", done.join(", "));
                    eprintln!("before:\n{before}after:\n{}", world.describe());
                    std::panic::resume_unwind(why);
                }
            }
            let run = std::panic::AssertUnwindSafe(|| match command {
                0 => world.scan(),
                1 => drop(world.revalidate(false)),
                2 => world.prune(&[world.root()], ChecksumTier::Fingerprint),
                3 => world.prune(&folders, ChecksumTier::Fingerprint),
                4 => world.prune(&files, ChecksumTier::Fingerprint),
                5 => world.prune(&[world.root()], ChecksumTier::None),
                7 => world.prune_confirmed(),
                8 => world.scan_each(&folders),
                9 => world.scan_each(&files),
                // Only a part of the library, which files can have come from or gone to.
                10 => {
                    world.only(&folders[0]);
                    world.scan_each(&folders[..1]);
                }
                11 => {
                    let tracks = world.db.list_tracks().unwrap();
                    let of_store: BTreeSet<_> = tracks.iter().map(|t| &t.backing_path).collect();
                    world.out_of_sight = (files.iter())
                        .filter(|path| !path.starts_with(&folders[0]) && !of_store.contains(path))
                        .map(|path| inode(path))
                        .collect();
                    world.only(&folders[0]);
                    world.prune(&folders[..1], ChecksumTier::Fingerprint);
                }
                12 => {
                    if let Some(file) = files.first() {
                        world.only(file);
                        world.scan_each(&files[..1]);
                    }
                }
                _ => {
                    world.scan();
                    world.revalidate(true);
                }
            });
            let run = std::panic::catch_unwind(run);
            if let Err(why) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run.unwrap_or_else(|why| std::panic::resume_unwind(why));
                let settled = matches!(command, 2 | 5 | 6 | 7) && world.locked.is_none();
                world.check(settled, command == 7);
                if matches!(command, 0 | 2 | 7) {
                    world.is_done(command);
                }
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
    world.rename("a/01.wav", "a/new.wav");
    let stats = world.revalidate(true);
    assert_eq!((stats.moved.len(), stats.pruned, stats.failed), (1, 0, 0));
    assert_eq!(stored(&world), titled(&[("a/new.wav", 3), ("a/02.wav", 6)]));
}

/// The folder of an album is renamed: its old one is gone too, for which a prune keeps the
/// tracks. Here they are found.
#[test]
fn a_prune_finds_the_files_of_a_renamed_folder() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("b/01.wav", 9)]);
    world.rename("a", "c");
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
        world.rename(from, to);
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
    world.rename("a/02.wav", "a/01.wav");
    let before = stored(&world);
    let stats = world.revalidate(false);
    assert_eq!((stats.failed, stats.updated, stats.moved.len()), (1, 0, 0));
    assert_eq!(stored(&world), before);
    let mut opts = pruning(|_| {});
    let (_, pruned) = preview_prune(&world.db, &world.root(), &opts).unwrap();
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
    world.delete("a/01.wav");
    world.delete("a/02.wav");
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
            world.rename("a/01.wav", "incoming/deep/01.wav");
        } else {
            world.delete("a/01.wav");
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
    world.rename("a/01.wav", "incoming/01.wav");
    world.rename("a/02.wav", "a/01.wav");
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

/// A store from before 2.0.0 has no fingerprints and no inode numbers until each file was read once more. What is
/// renamed before that cannot be recognised, but there is a new file as large.
#[test]
fn a_track_without_a_fingerprint_is_kept_if_a_new_file_is_as_large() {
    let world = library(&[("a/01.wav", 3), ("a/02.wav", 6), ("a/03.wav", 9)]);
    for name in ["a/01.wav", "a/02.wav", "a/03.wav"] {
        without_fingerprint(&world, name);
        without_inode(&world, name);
    }
    world.rename("a/01.wav", "a/new.wav");
    let stats = world.revalidate(true);
    assert_eq!((stats.kept, stats.pruned, stats.moved.len()), (1, 0, 0));
    world.delete("a/new.wav");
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
        world.rename(from, to);
    }
    let opts = World::options(|_| {});
    let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
    // Which makes `new.wav` a file like any other, and leaves the other two.
    assert_eq!((stats.scanned, stats.failed), (1, 1));
    let now = stored(&world);
    assert_eq!(now["a/new.wav"], (Some(9), None));
    assert_eq!(now["a/03.wav"], (None, Some(title_of(9))));
    assert_eq!(now["a/02.wav"].1, Some(title_of(6)));
}

/// A prune of these targets, as one command, after a dry run that has to say the same.
/// Returns what each of them came to.
fn prune_each(
    world: &World,
    targets: &[PathBuf],
    change: impl FnOnce(&mut ScanOptions),
) -> Vec<Pass> {
    let opts = pruning(change);
    let foreseen: Vec<Pass> = (preview_each(&world.db, targets, &opts).into_iter())
        .map(|pass| pass.map(|(stats, _)| stats).map_err(|e| e.to_string()))
        .collect();
    let done: Vec<Pass> = (revalidate_each(&world.db, targets, &opts).into_iter())
        .map(|pass| pass.map_err(|e| e.to_string()))
        .collect();
    assert_eq!(foreseen, done, "{targets:?}");
    done
}

/// What a scan of these says of each, in their order.
fn scan_each(db: &Db, targets: &[PathBuf], opts: &ScanOptions) -> Vec<ScanStats> {
    let mut all = Vec::new();
    scan_all(db, targets, opts, &mut |n, stats| {
        assert_eq!(n, all.len());
        all.push(stats.unwrap());
    })
    .unwrap();
    assert_eq!(all.len(), targets.len());
    all
}

fn over<T>(all: &mut Vec<musefs_core::Result<T>>, of: OfTarget<T>) {
    match of {
        OfTarget::Over(pass) => all.push(pass),
        OfTarget::CoveredBy(_) => {}
    }
}

/// The same of a revalidate, but for those that are in another one.
fn revalidate_each(
    db: &Db,
    targets: &[PathBuf],
    opts: &ScanOptions,
) -> Vec<musefs_core::Result<RevalidateStats>> {
    let mut all = Vec::new();
    revalidate_all(db, targets, opts, &mut |_, of| over(&mut all, of)).unwrap();
    all
}

type Preview = (RevalidateStats, Vec<PrunedTrack>);

fn preview_each(
    db: &Db,
    targets: &[PathBuf],
    opts: &ScanOptions,
) -> Vec<musefs_core::Result<Preview>> {
    let mut all = Vec::new();
    preview_prune_all(db, targets, opts, &mut |_, of| over(&mut all, of)).unwrap();
    all
}

type Pass = Result<RevalidateStats, String>;

fn rename(world: &World, renames: &[(&str, &str)]) {
    for (from, to) in renames {
        std::fs::create_dir_all(world.at(to).parent().unwrap()).unwrap();
        world.rename(from, to);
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
    without_inode(&world, "b.wav");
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
    world.delete("a.wav");
    world.delete("b.wav");
    write_song(&world.at("b.wav"), 9);
    world.scan();
    let now = stored(&world);
    assert!(
        !now.contains_key("c.wav"),
        "a prune would then take the two for deleted"
    );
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
        assert_eq!(tracks.len(), 2, "it can be that of the new file");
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
    let targets = [world.at("one"), world.at("two"), locked.join("deep")];
    for pass in revalidate_each(&world.db, &targets, &pruning(|_| {})) {
        pass.unwrap();
    }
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
    world.delete("one/b.wav");
    let before = stored(&world);
    let refused = prune_each(&world, &[world.at("one")], |_| {});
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

/// Two files with the same bytes, each with a title of its own, and one other. `None` where
/// the filesystem's inode numbers are not gone by.
fn twins() -> Option<World> {
    let world = library(&[("a.wav", 3), ("b.wav", 3), ("c.wav", 6)]);
    for name in ["a.wav", "b.wav"] {
        let track = world
            .db
            .get_track_by_path(&world.at(name))
            .unwrap()
            .unwrap();
        (world
            .db
            .replace_tags(track.id, &[Tag::new("title", name, 0)]))
        .unwrap();
        track.backing_ino?;
    }
    Some(world)
}

fn titles(world: &World) -> BTreeMap<String, String> {
    let named = |(path, (_, title)): (String, (_, Option<String>))| (path, title.unwrap());
    stored(world).into_iter().map(named).collect()
}

fn pairs(of: &[(&str, &str)]) -> BTreeMap<String, String> {
    of.iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

#[test]
fn a_file_that_is_not_supported_in_the_place_of_a_renamed_one_does_not_cost_its_track() {
    for command in 0..3 {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        rename(&world, &[("a.wav", "new.wav")]);
        write_unsupported(&world.at("a.wav"), 9);
        match command {
            0 => drop(world.revalidate(false)),
            1 => drop(world.revalidate(true)),
            _ => world.prune(
                &["a.wav", "b.wav", "new.wav"].map(|name| world.at(name)),
                ChecksumTier::Fingerprint,
            ),
        }
        assert_eq!(
            stored(&world),
            titled(&[("new.wav", 3), ("b.wav", 6)]),
            "{command}"
        );
    }
}

/// With nothing to say where the file went, the one in its place is what there is.
#[test]
fn a_file_that_is_not_supported_costs_the_track_of_one_that_is_nowhere() {
    let world = library(&[("a.wav", 3), ("b.wav", 6)]);
    write_unsupported(&world.at("a.wav"), 9);
    world.revalidate(true);
    assert_eq!(stored(&world), titled(&[("b.wav", 6)]));
}

#[test]
fn a_revalidate_leaves_a_prune_what_it_takes_to_tell_files_apart() {
    for first in [false, true] {
        let Some(world) = twins() else { return };
        rename(&world, &[("b.wav", "a.wav")]);
        if first {
            let stats = world.revalidate(false);
            assert_eq!(stats.failed, 1, "it says that it could not settle this");
            assert_eq!(titles(&world).len(), 3);
        }
        world.revalidate(true);
        let want = pairs(&[("a.wav", "b.wav"), ("c.wav", "Song 6")]);
        assert_eq!(titles(&world), want, "{first}");
    }
}

#[test]
fn a_displaced_track_goes_to_a_file_that_is_the_same() {
    for renamed in [false, true] {
        let Some(world) = twins() else { return };
        if renamed {
            rename(&world, &[("a.wav", "z.wav")]);
            let file = std::fs::File::options()
                .write(true)
                .open(world.at("z.wav"))
                .unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
        } else {
            std::fs::copy(world.at("a.wav"), world.at("z.wav")).unwrap();
        }
        rename(&world, &[("b.wav", "a.wav")]);
        world.revalidate(true);
        let want = [("a.wav", "b.wav"), ("z.wav", "a.wav"), ("c.wav", "Song 6")];
        assert_eq!(titles(&world), pairs(&want), "{renamed}");
    }
}

/// Hard links have one inode, so it does not tell which of them was renamed.
#[test]
fn a_hard_link_is_given_to_neither_of_two_tracks_that_it_can_be_of() {
    // Each of the two stays, is renamed, or is removed.
    for (a, b) in (0..9).map(|n| (n / 3, n % 3)) {
        let world = library(&[("a.wav", 3), ("c.wav", 6)]);
        std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
        world.scan();
        world.revalidate(false); // the link gave the file a new ctime
        for name in ["a.wav", "b.wav"] {
            let track = world
                .db
                .get_track_by_path(&world.at(name))
                .unwrap()
                .unwrap();
            (world
                .db
                .replace_tags(track.id, &[Tag::new("title", name, 0)]))
            .unwrap();
            if track.backing_ino.is_none() {
                return;
            }
        }
        for (name, what) in [("a.wav", a), ("b.wav", b)] {
            match what {
                0 => {}
                1 => world.rename(name, &format!("z{name}")),
                _ => world.delete(name),
            }
        }
        world.revalidate(true);
        let want: &[(&str, &str)] = match (a, b) {
            (0, 0) => &[("a.wav", "a.wav"), ("b.wav", "b.wav")],
            (0, 1) => &[("a.wav", "a.wav"), ("zb.wav", "b.wav")],
            (1, 0) => &[("za.wav", "a.wav"), ("b.wav", "b.wav")],
            (0, _) => &[("a.wav", "a.wav")],
            (2, 0) => &[("b.wav", "b.wav")],
            (2, 2) => &[],
            // One file, so it is no matter which has which.
            (1, 1) => &[("za.wav", "a.wav"), ("zb.wav", "b.wav")],
            // Nobody can say, so both are kept as they were.
            _ => &[("a.wav", "a.wav"), ("b.wav", "b.wav")],
        };
        let mut want = pairs(want);
        want.insert("c.wav".to_owned(), "Song 6".to_owned());
        assert_eq!(titles(&world), want, "{a} {b}");
    }
}

/// The file itself can be told by its inode, though not be read, and the copy is not it.
#[test]
fn a_copy_does_not_get_the_track_of_a_file_that_cannot_be_read() {
    for scan_first in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 7), ("c.wav", 6)]);
        let track = world
            .db
            .get_track_by_path(&world.at("b.wav"))
            .unwrap()
            .unwrap();
        if track.backing_ino.is_none() {
            return;
        }
        std::fs::copy(world.at("b.wav"), world.at("copy.wav")).unwrap();
        rename(&world, &[("b.wav", "a.wav")]);
        set_mode(&world.at("a.wav"), 0);
        if std::fs::File::open(world.at("a.wav")).is_ok() {
            return; // root reads anything
        }
        if scan_first {
            world.scan();
        }
        world.revalidate(true);
        let kept = titles_or_none(&world);
        assert_eq!(kept["b.wav"].as_deref(), Some("Song 7"), "{scan_first}");
        set_mode(&world.at("a.wav"), 0o644);
        world.revalidate(true);
        let now = stored(&world);
        assert_eq!(now["a.wav"], (Some(7), Some(title_of(7))), "{scan_first}");
    }
}

fn titles_or_none(world: &World) -> BTreeMap<String, Option<String>> {
    let each = stored(world).into_iter();
    each.map(|(path, (_, title))| (path, title)).collect()
}

/// What a prune would keep is not to be lost by a scan that comes before it, however often.
#[test]
fn a_scan_leaves_a_prune_to_say_whose_a_file_can_be() {
    for linked in [false, true] {
        let world = library(&[("a.wav", 3), ("c.wav", 6)]);
        if linked {
            std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
        } else {
            std::fs::copy(world.at("a.wav"), world.at("b.wav")).unwrap();
        }
        world.scan();
        world.revalidate(false);
        for name in ["a.wav", "b.wav"] {
            let track = world
                .db
                .get_track_by_path(&world.at(name))
                .unwrap()
                .unwrap();
            (world
                .db
                .replace_tags(track.id, &[Tag::new("title", name, 0)]))
            .unwrap();
        }
        if linked {
            std::fs::hard_link(world.at("a.wav"), world.at("z.wav")).unwrap();
        } else {
            std::fs::copy(world.at("a.wav"), world.at("z.wav")).unwrap();
        }
        world.delete("a.wav");
        world.delete("b.wav");
        let want = [("a.wav", "a.wav"), ("b.wav", "b.wav"), ("c.wav", "Song 6")];
        for _ in 0..2 {
            let opts = ScanOptions::default();
            let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
            assert_eq!((stats.scanned, stats.failed), (0, 1), "{linked}");
            world.revalidate(true);
            assert_eq!(titles(&world), pairs(&want), "{linked}");
        }
        // As the message says.
        let opts = pruning(|o| o.prune_confirmed = true);
        revalidate_with(&world.db, &world.root(), &opts).unwrap();
        world.scan();
        let now = titles_or_none(&world);
        assert_eq!(
            now.keys().collect::<Vec<_>>(),
            ["c.wav", "z.wav"],
            "{linked}"
        );
    }
}

#[test]
fn a_hard_link_that_was_renamed_is_found_when_links_are_followed() {
    // The walk comes to either name first.
    for to in ["0.wav", "z.wav"] {
        for by_file in [false, true] {
            let world = library(&[("a.wav", 3), ("c.wav", 6)]);
            std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
            world.scan();
            world.revalidate(false);
            for name in ["a.wav", "b.wav"] {
                let track = world
                    .db
                    .get_track_by_path(&world.at(name))
                    .unwrap()
                    .unwrap();
                (world
                    .db
                    .replace_tags(track.id, &[Tag::new("title", name, 0)]))
                .unwrap();
            }
            rename(&world, &[("b.wav", to)]);
            let root = [world.root()];
            let files = ["a.wav", "c.wav", to].map(|name| world.at(name));
            let targets: &[PathBuf] = if by_file { &files } else { &root };
            prune_each(&world, targets, |o| o.follow_symlinks = true);
            let mut want = pairs(&[("a.wav", "a.wav"), ("c.wav", "Song 6")]);
            want.insert(to.to_owned(), "b.wav".to_owned());
            assert_eq!(titles(&world), want, "{to} {by_file}");
        }
    }
}

/// The scan comes to the copy first, or to the file itself.
#[test]
fn a_scan_does_not_take_a_copy_for_the_file_that_was_renamed() {
    for copy in ["0.wav", "z.wav"] {
        for onto in ["m.wav", "b.wav"] {
            let world = library(&[("a.wav", 3), ("b.wav", 7)]);
            let track = world
                .db
                .get_track_by_path(&world.at("a.wav"))
                .unwrap()
                .unwrap();
            if track.backing_ino.is_none() {
                return;
            }
            std::fs::copy(world.at("a.wav"), world.at(copy)).unwrap();
            rename(&world, &[("a.wav", onto)]);
            world.scan();
            world.revalidate(true);
            let now = stored(&world);
            assert_eq!(now[onto], (Some(3), Some(title_of(3))), "{copy} {onto}");
            assert_eq!(now[copy], (Some(3), None), "{copy} {onto}");
        }
    }
}

#[test]
fn a_scan_of_a_copy_knows_of_the_file_itself_in_a_later_target() {
    for folders in [false, true] {
        let world = library(&[("a/a.wav", 3), ("b/b.wav", 7)]);
        let track = world
            .db
            .get_track_by_path(&world.at("a/a.wav"))
            .unwrap()
            .unwrap();
        if track.backing_ino.is_none() {
            return;
        }
        std::fs::copy(world.at("a/a.wav"), world.at("a/copy.wav")).unwrap();
        world.rename("a/a.wav", "b/new.wav");
        let targets = if folders {
            ["a", "b"]
        } else {
            ["a/copy.wav", "b/new.wav"]
        };
        let targets = targets.map(|name| world.at(name));
        let opts = ScanOptions::default();
        scan_each(&world.db, &targets, &opts);
        world.revalidate(true);
        let mut want = titled(&[("b/new.wav", 3), ("b/b.wav", 7)]);
        want.insert("a/copy.wav".to_owned(), (Some(3), None));
        assert_eq!(stored(&world), want, "{folders}");
    }
}

/// The name of another file is free by the time that the scan is done, but what has it by then
/// can be that of either of two.
#[test]
fn a_file_at_a_freed_path_that_can_be_either_of_two_gets_no_track() {
    let world = twins();
    let Some(world) = world else { return };
    rename(&world, &[("c.wav", "d.wav")]);
    std::fs::copy(world.at("b.wav"), world.at("c.wav")).unwrap();
    world.delete("a.wav");
    world.delete("b.wav");
    let want = [("a.wav", "a.wav"), ("b.wav", "b.wav"), ("d.wav", "Song 6")];
    for _ in 0..2 {
        world.scan();
        world.revalidate(true);
        assert_eq!(titles(&world), pairs(&want));
    }
}

/// With `--confirm` the track goes whose file may be any, and not the one whose file is found.
#[test]
fn a_track_whose_file_is_found_outlasts_a_confirmed_prune() {
    for copied in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 7), ("c.wav", 6)]);
        if copied {
            std::fs::copy(world.at("a.wav"), world.at("copy.wav")).unwrap();
        }
        rename(&world, &[("a.wav", "z.wav"), ("b.wav", "a.wav")]);
        set_mode(&world.at("z.wav"), 0);
        if std::fs::File::open(world.at("z.wav")).is_ok() {
            return; // root reads anything
        }
        world.prune_confirmed();
        let now = stored(&world);
        assert_eq!(now["a.wav"], (Some(7), Some(title_of(7))), "{copied}");
        assert_eq!(now["c.wav"], (Some(6), Some(title_of(6))), "{copied}");
    }
}

#[test]
fn a_scan_that_follows_links_does_not_take_a_copy_for_a_hard_link_that_was_renamed() {
    for (to, copy) in [("m.wav", "0.wav"), ("m.wav", "z.wav"), ("0.wav", "z.wav")] {
        let world = library(&[("a.wav", 3), ("c.wav", 6)]);
        std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
        world.scan();
        world.revalidate(false);
        for name in ["a.wav", "b.wav"] {
            let track = world
                .db
                .get_track_by_path(&world.at(name))
                .unwrap()
                .unwrap();
            (world
                .db
                .replace_tags(track.id, &[Tag::new("title", name, 0)]))
            .unwrap();
            if track.backing_ino.is_none() {
                return;
            }
        }
        rename(&world, &[("b.wav", to)]);
        std::fs::copy(world.at(to), world.at(copy)).unwrap();
        let opts = World::options(|o| o.follow_symlinks = true);
        scan_directory_with(&world.db, &world.root(), &opts).unwrap();
        let opts = pruning(|o| o.follow_symlinks = true);
        revalidate_with(&world.db, &world.root(), &opts).unwrap();
        let now = titles_or_none(&world);
        assert_eq!(now[to].as_deref(), Some("b.wav"), "{to} {copy}");
        assert_eq!(now[copy], None, "{to} {copy}");
        assert_eq!(now["a.wav"].as_deref(), Some("a.wav"), "{to} {copy}");
    }
}

/// The path of the one has a file with the same bytes, but its own is at a path that the scan
/// knows, and passes by.
#[test]
fn a_scan_looks_for_a_file_whose_path_has_one_that_is_the_same() {
    let world = library(&[("a.wav", 3), ("b.wav", 3), ("c.wav", 6)]);
    for name in ["a.wav", "b.wav"] {
        let track = world
            .db
            .get_track_by_path(&world.at(name))
            .unwrap()
            .unwrap();
        (world
            .db
            .replace_tags(track.id, &[Tag::new("title", name, 0)]))
        .unwrap();
        if track.backing_ino.is_none() {
            return;
        }
    }
    rename(
        &world,
        &[("c.wav", "d.wav"), ("a.wav", "c.wav"), ("b.wav", "a.wav")],
    );
    std::fs::copy(world.at("c.wav"), world.at("0.wav")).unwrap();
    world.scan();
    world.revalidate(true);
    let now = titles_or_none(&world);
    assert_eq!(now["c.wav"].as_deref(), Some("a.wav"));
    assert_eq!(now["a.wav"].as_deref(), Some("b.wav"));
    assert_eq!(now["d.wav"].as_deref(), Some("Song 6"));
    assert_eq!(now["0.wav"], None);
}

/// Nothing tells two links apart, but neither is the copy.
#[test]
fn a_hard_link_goes_before_a_copy() {
    let world = library(&[("a.wav", 3), ("c.wav", 6)]);
    std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
    world.scan();
    world.revalidate(false);
    for name in ["a.wav", "b.wav"] {
        let track = world
            .db
            .get_track_by_path(&world.at(name))
            .unwrap()
            .unwrap();
        (world
            .db
            .replace_tags(track.id, &[Tag::new("title", name, 0)]))
        .unwrap();
        if track.backing_ino.is_none() {
            return;
        }
    }
    rename(&world, &[("a.wav", "x.wav"), ("b.wav", "y.wav")]);
    for copy in ["0.wav", "b.wav"] {
        std::fs::copy(world.at("x.wav"), world.at(copy)).unwrap();
    }
    world.revalidate(true);
    let now = titles_or_none(&world);
    assert_eq!(now["x.wav"].as_deref(), Some("a.wav"));
    assert_eq!(now["y.wav"].as_deref(), Some("b.wav"));
    assert!(!now.contains_key("b.wav"));
    assert!(!now.contains_key("0.wav"));
}

/// Both links are renamed, one to the name of a song that is deleted, and an old name of theirs
/// has a copy. The link is not a new version of that song.
#[test]
fn a_hard_link_does_not_get_the_title_of_a_song_that_is_deleted() {
    let world = library(&[("a.wav", 3), ("c.wav", 6), ("d.wav", 7)]);
    std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
    world.scan();
    world.revalidate(false);
    for name in ["a.wav", "b.wav"] {
        let track = world
            .db
            .get_track_by_path(&world.at(name))
            .unwrap()
            .unwrap();
        (world
            .db
            .replace_tags(track.id, &[Tag::new("title", name, 0)]))
        .unwrap();
        if track.backing_ino.is_none() {
            return;
        }
    }
    rename(&world, &[("a.wav", "x.wav"), ("b.wav", "c.wav")]);
    std::fs::copy(world.at("x.wav"), world.at("b.wav")).unwrap();
    world.revalidate(true);
    let want = [("x.wav", "a.wav"), ("c.wav", "b.wav"), ("d.wav", "Song 7")];
    assert_eq!(titles(&world), pairs(&want));
}

/// Give each of these a title that is its name. Whether inode numbers are gone by here.
fn title_by_name(world: &World, names: &[&str]) -> bool {
    names.iter().all(|name| {
        let track = world.db.get_track_by_path(&world.at(name)).unwrap();
        let track = track.unwrap();
        let tag = Tag::new("title", name, 0);
        world.db.replace_tags(track.id, &[tag]).unwrap();
        track.backing_ino.is_some()
    })
}

/// Two that are the same swap names, and the one is another file by then, or looks like it.
#[test]
fn files_with_the_same_bytes_that_swap_names_keep_their_tracks_whatever_else_changed() {
    for copied in [false, true] {
        for prune in [false, true] {
            let Some(world) = twins() else { return };
            let [a, b] = ["a.wav", "b.wav"].map(|name| world.at(name));
            rename_all(&[(a.clone(), b.clone()), (b, a)]);
            if copied {
                std::fs::copy(world.at("b.wav"), world.at("new")).unwrap();
                world.rename("new", "b.wav");
            } else {
                touch(&world.at("b.wav"), 1);
            }
            world.revalidate(prune);
            let want = [("a.wav", "b.wav"), ("b.wav", "a.wav"), ("c.wav", "Song 6")];
            assert_eq!(titles(&world), pairs(&want), "{copied} {prune}");
        }
    }
}

/// A new time alone does not make it another file.
#[test]
fn a_file_that_was_renamed_onto_one_that_is_the_same_and_touched_keeps_its_track() {
    let Some(world) = twins() else { return };
    world.rename("a.wav", "b.wav");
    touch(&world.at("b.wav"), 1);
    world.revalidate(true);
    let want = [("b.wav", "a.wav"), ("c.wav", "Song 6")];
    assert_eq!(titles(&world), pairs(&want));
}

/// Of two hard links one is left, under the name of a file that is the same. It is known to be
/// of one of those two, and not which.
#[test]
fn a_hard_link_over_a_file_that_is_the_same_costs_neither_track() {
    let targets: [&[&str]; 4] = [
        &[""],
        &["0", "1"],
        &["1", "0"],
        &["0/a.wav", "0/b.wav", "1/c.wav"],
    ];
    for targets in targets {
        for scan_first in [false, true] {
            let world = library(&[
                ("0/a.wav", 3),
                ("1/c.wav", 3),
                ("0/d.wav", 6),
                ("1/e.wav", 7),
            ]);
            std::fs::hard_link(world.at("0/a.wav"), world.at("0/b.wav")).unwrap();
            world.scan();
            world.revalidate(false);
            let names = ["0/a.wav", "0/b.wav", "1/c.wav", "0/d.wav", "1/e.wav"];
            if !title_by_name(&world, &names) {
                return;
            }
            world.rename("0/a.wav", "1/c.wav");
            world.delete("0/b.wav");
            if scan_first {
                world.scan();
            }
            let there: Vec<PathBuf> = (targets.iter().map(|name| world.at(name)))
                .filter(|path| path.exists())
                .collect();
            for _ in 0..2 {
                prune_each(&world, &there, |_| {});
                assert_eq!(titles(&world), pairs(&names.map(|n| (n, n))), "{targets:?}");
            }
            let c = world.db.get_track_by_path(&world.at("1/c.wav"));
            assert!(!serves(&c.unwrap().unwrap()), "{targets:?}");
        }
    }
}

/// Every one of the names has to be known to see that there is one for each track.
#[test]
fn a_scan_finds_all_of_several_hard_links_that_were_renamed() {
    for case in 0..3 {
        let world = library(&[("a.wav", 3), ("c.wav", 6)]);
        std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
        world.scan();
        world.revalidate(false);
        if !title_by_name(&world, &["a.wav", "b.wav"]) {
            return;
        }
        rename(&world, &[("a.wav", "x.wav"), ("b.wav", "y.wav")]);
        let targets = match case {
            0 => ["x.wav", "y.wav"].map(|name| world.at(name)).to_vec(),
            _ => vec![world.root()],
        };
        let opts = World::options(|o| {
            o.follow_symlinks = case == 2;
        });
        for stats in scan_each(&world.db, &targets, &opts) {
            assert_eq!(stats.failed, 0, "{case}");
        }
        let want = [("x.wav", "a.wav"), ("y.wav", "b.wav"), ("c.wav", "Song 6")];
        assert_eq!(titles(&world), pairs(&want), "{case}");
    }
}

/// Each of the two tracks that the link can be of has a copy at its path, so none is without a
/// file, and the track whose name the link took stays there.
#[test]
fn a_hard_link_whose_tracks_all_have_a_copy_changes_nothing() {
    let world = library(&[("a.wav", 3), ("c.wav", 3), ("d.wav", 6)]);
    std::fs::hard_link(world.at("a.wav"), world.at("b.wav")).unwrap();
    world.scan();
    world.revalidate(false);
    let names = ["a.wav", "b.wav", "c.wav", "d.wav"];
    if !title_by_name(&world, &names) {
        return;
    }
    for name in ["a.new", "b.new", "z.wav"] {
        std::fs::copy(world.at("c.wav"), world.at(name)).unwrap();
    }
    world.rename("a.wav", "c.wav");
    for name in ["a", "b"] {
        world.rename(&format!("{name}.new"), &format!("{name}.wav"));
    }
    let stats = world.revalidate(true);
    assert_eq!(stats.failed, 0);
    assert_eq!(titles(&world), pairs(&names.map(|n| (n, n))));
}

/// The new inode is of no track, so it is a copy, and not the other file that is gone.
#[test]
fn a_copy_in_the_place_of_a_file_keeps_its_track() {
    let Some(world) = twins() else { return };
    std::fs::copy(world.at("b.wav"), world.at("new")).unwrap();
    world.rename("new", "b.wav");
    world.delete("a.wav");
    let stats = world.revalidate(true);
    assert_eq!(stats.failed, 0);
    let want = [("b.wav", "b.wav"), ("c.wav", "Song 6")];
    assert_eq!(titles(&world), pairs(&want));
}

/// `to` is a hard link to `of` then, whatever was there.
fn link_over(world: &World, of: &str, to: &str) {
    std::fs::hard_link(world.at(of), world.at("link")).unwrap();
    world.rename("link", to);
}

/// The dry run of [`prune_each`] has to say the same, though the file of the hard link was
/// updated by the pass before.
#[test]
fn a_dry_run_and_a_prune_agree_on_a_file_that_has_a_new_hard_link() {
    let world = library(&[("b.wav", 3), ("f.wav", 3), ("l.wav", 6)]);
    if !title_by_name(&world, &["b.wav", "f.wav", "l.wav"]) {
        return;
    }
    std::fs::copy(world.at("b.wav"), world.at("x.wav")).unwrap();
    world.delete("b.wav");
    write_song(&world.at("b.wav"), 9);
    link_over(&world, "f.wav", "l.wav");
    let targets = ["f.wav", "b.wav", "x.wav", "l.wav"].map(|name| world.at(name));
    prune_each(&world, &targets, |_| {});
    let want = [("x.wav", "b.wav"), ("f.wav", "f.wav"), ("l.wav", "l.wav")];
    assert_eq!(titles(&world), pairs(&want));
}

/// The names of both links have other files, that are the same and go there from elsewhere.
#[test]
fn a_hard_link_costs_neither_track_if_their_names_are_used_again() {
    let songs = [("a.wav", 3), ("c.wav", 3), ("d.wav", 3), ("e.wav", 3)];
    let world = library(&songs);
    link_over(&world, "a.wav", "b.wav");
    world.scan();
    world.revalidate(false);
    let names = ["a.wav", "b.wav", "c.wav", "d.wav", "e.wav"];
    if !title_by_name(&world, &names) {
        return;
    }
    for (from, to) in [("a.wav", "e.wav"), ("c.wav", "a.wav"), ("d.wav", "b.wav")] {
        world.rename(from, to);
    }
    prune_each(&world, &[world.root()], |_| {});
    assert_eq!(titles(&world), pairs(&names.map(|name| (name, name))));
    // They go only with this, and then those whose files are known have their names.
    prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
    let want = [("a.wav", "c.wav"), ("b.wav", "d.wav"), ("e.wav", "e.wav")];
    assert_eq!(titles(&world), pairs(&want));
}

#[test]
fn a_confirmed_prune_does_the_same_in_any_order_of_targets() {
    let orders: [&[&str]; 3] = [&["x", "y"], &["y", "x"], &[""]];
    for targets in orders {
        for third in [true, false] {
            let world = library(&[
                ("x/a.wav", 3),
                ("x/z.wav", 6),
                ("y/c.wav", 3),
                ("y/d.wav", 7),
            ]);
            std::fs::hard_link(world.at("x/a.wav"), world.at("y/b.wav")).unwrap();
            world.scan();
            world.revalidate(false);
            let names = ["x/a.wav", "x/z.wav", "y/b.wav", "y/c.wav", "y/d.wav"];
            if !title_by_name(&world, &names) {
                return;
            }
            let to = if third { "y/c.wav" } else { "y/new.wav" };
            world.rename("x/a.wav", to);
            world.delete("y/b.wav");
            let targets: Vec<PathBuf> = targets.iter().map(|name| world.at(name)).collect();
            prune_each(&world, &targets, |o| o.prune_confirmed = true);
            let want = ["x/z.wav", "y/c.wav", "y/d.wav"].map(|name| (name, name));
            assert_eq!(titles(&world), pairs(&want), "{targets:?} {third}");
        }
    }
}

/// Its file is where it was, though musefs does not know what was in it.
#[test]
fn a_track_without_a_fingerprint_whose_file_is_in_its_place_is_not_displaced() {
    let world = library(&[("a.wav", 3), ("b.wav", 3), ("c.wav", 6)]);
    if !title_by_name(&world, &["a.wav", "b.wav", "c.wav"]) {
        return;
    }
    without_fingerprint(&world, "b.wav");
    world.delete("a.wav");
    prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
    let want = [("b.wav", "b.wav"), ("c.wav", "c.wav")];
    assert_eq!(titles(&world), pairs(&want));
}

/// The one link goes to the track that has nothing. The other has a copy at its path.
#[test]
fn a_hard_link_goes_to_the_track_that_has_no_copy() {
    let orders: [&[&str]; 3] = [&["x", "y"], &["y", "x"], &[""]];
    for targets in orders {
        let world = library(&[("x/a.wav", 3), ("x/z.wav", 6), ("y/z.wav", 7)]);
        for name in ["y/b.wav", "y/c.wav"] {
            link_over(&world, "x/a.wav", name);
        }
        world.scan();
        world.revalidate(false);
        let names = ["x/a.wav", "x/z.wav", "y/b.wav", "y/c.wav", "y/z.wav"];
        if !title_by_name(&world, &names) {
            return;
        }
        for (from, to) in [("x/a.wav", "x/new.wav"), ("y/b.wav", "y/new.wav")] {
            world.rename(from, to);
        }
        std::fs::copy(world.at("x/new.wav"), world.at("copy")).unwrap();
        world.rename("copy", "y/c.wav");
        let targets: Vec<PathBuf> = targets.iter().map(|name| world.at(name)).collect();
        prune_each(&world, &targets, |_| {});
        let now = titles(&world);
        assert_eq!(now.len(), 5, "{targets:?}");
        assert_eq!(now["y/c.wav"], "y/c.wav", "{targets:?}");
        let links = ["x/new.wav", "y/new.wav"].map(|name| now[name].as_str());
        assert_eq!(
            BTreeSet::from(links),
            BTreeSet::from(["x/a.wav", "y/b.wav"])
        );
    }
}

/// Both had the same bytes, and the file of the one may be in a folder that is left out. So a
/// file that turns up can be of either, whether another track has its path or not.
#[test]
fn a_file_is_given_to_none_while_the_one_of_another_track_may_be_out_of_reach() {
    for onto in ["x/new.wav", "x/d.wav"] {
        for other_gone in [true, false] {
            let world = library(&[
                ("x/a.wav", 3),
                ("out/b.wav", 3),
                ("x/d.wav", 6),
                ("x/e.wav", 7),
            ]);
            let names = ["out/b.wav", "x/a.wav", "x/d.wav", "x/e.wav"];
            title_by_name(&world, &names);
            std::fs::copy(world.at("x/a.wav"), world.at("copy")).unwrap();
            world.rename("copy", onto);
            world.delete("out/b.wav");
            if other_gone {
                world.delete("x/a.wav");
            }
            let exclude = Exclusions::new(&[PathBuf::from("out")]).unwrap();
            let failed = prune_each(&world, &[world.root()], |o| o.exclude = exclude.clone());
            let failed = failed[0].as_ref().unwrap().failed;
            assert_eq!(
                titles(&world),
                pairs(&names.map(|n| (n, n))),
                "{onto} {other_gone}"
            );
            // The one with a title of its own is not to be played under that of another.
            let has_track = onto == "x/d.wav";
            assert_eq!(failed, u64::from(has_track), "{onto} {other_gone}");
        }
    }
}

/// Where the inode number is not known, a file that cannot be read may be the one that was
/// renamed, and the other a copy.
#[test]
fn a_file_is_not_given_to_a_track_without_an_inode_while_one_cannot_be_read() {
    for locked in [true, false] {
        let world = library(&[("a.wav", 3), ("c.wav", 6)]);
        title_by_name(&world, &["a.wav", "c.wav"]);
        without_inode(&world, "a.wav");
        std::fs::copy(world.at("a.wav"), world.at("copy.wav")).unwrap();
        if locked {
            world.rename("a.wav", "new.wav");
            set_mode(&world.at("new.wav"), 0);
            if std::fs::File::open(world.at("new.wav")).is_ok() {
                return; // root reads anything
            }
        } else {
            world.delete("a.wav");
        }
        world.revalidate(true);
        let there = if locked { "a.wav" } else { "copy.wav" };
        let want = [(there, "a.wav"), ("c.wav", "c.wav")];
        assert_eq!(titles(&world), pairs(&want), "{locked}");
    }
}

fn without_inode(world: &World, name: &str) {
    let had = world.db.get_track_by_path(&world.at(name)).unwrap();
    let had = had.unwrap();
    let without = musefs_db::NewTrack {
        backing_path: had.backing_path.clone(),
        format: had.format,
        audio_offset: had.bounds.audio_offset(),
        audio_length: had.bounds.audio_length(),
        backing_size: had.backing_size,
        backing_mtime_ns: had.backing_mtime_ns,
        backing_ctime_ns: had.backing_ctime_ns,
        backing_ino: None,
    };
    world.db.upsert_track(&without).unwrap();
}

/// What a pass gives a track another file for is not forgotten by the next: the link was of two.
#[test]
fn a_link_that_two_tracks_had_is_of_neither_whichever_target_is_first() {
    let orders: [&[&str]; 4] = [
        &["x", "y"],
        &["y", "x"],
        &[""],
        &["x/a.wav", "y/b.wav", "y/c.wav"],
    ];
    for targets in orders {
        for confirmed in [false, true] {
            let world = library(&[("x/a.wav", 3), ("y/c.wav", 6), ("x/z.wav", 7)]);
            link_over(&world, "x/a.wav", "y/b.wav");
            world.scan();
            world.revalidate(false);
            let names = ["x/a.wav", "x/z.wav", "y/b.wav", "y/c.wav"];
            if !title_by_name(&world, &names) {
                return;
            }
            world.rename("x/a.wav", "y/c.wav");
            for name in ["x/a.wav", "y/b.wav"] {
                std::fs::copy(world.at("y/c.wav"), world.at("copy")).unwrap();
                world.rename("copy", name);
            }
            let targets: Vec<PathBuf> = targets.iter().map(|name| world.at(name)).collect();
            prune_each(&world, &targets, |o| o.prune_confirmed = confirmed);
            let want = pairs(&names.map(|name| (name, name)));
            assert_eq!(titles(&world), want, "{targets:?} {confirmed}");
        }
    }
}

/// As a store of an older version has them: there is no fingerprint and no inode of `b.wav`,
/// and its size and time are those of the other as well. That one is known by its inode.
#[test]
fn a_track_of_an_older_store_does_not_hide_whose_a_file_is() {
    // Each with whether the store has a fingerprint of `b.wav`.
    for (linked, known) in [(false, false), (true, false), (true, true)] {
        for locked in [false, true] {
            let world = library(&[("a.wav", 3), ("b.wav", 6), ("c.wav", 7)]);
            if linked {
                link_over(&world, "a.wav", "b.wav");
                world.revalidate(false);
            } else {
                touch(&world.at("a.wav"), 5);
                touch(&world.at("b.wav"), 5);
                world.revalidate(false);
            }
            let names = ["a.wav", "b.wav", "c.wav"];
            if !title_by_name(&world, &names) {
                return;
            }
            without_inode(&world, "b.wav");
            if !known {
                without_fingerprint(&world, "b.wav");
            }
            if linked {
                world.delete("a.wav");
            } else {
                world.rename("a.wav", "b.wav");
            }
            if locked {
                std::fs::copy(world.at("b.wav"), world.at("copy.wav")).unwrap();
                set_mode(&world.at("b.wav"), 0);
                if std::fs::File::open(world.at("b.wav")).is_ok() {
                    return; // root reads anything
                }
            }
            // Both are kept, and nothing is played under the title of the other.
            let done = prune_each(&world, &[world.root()], |_| {});
            assert!(done[0].as_ref().unwrap().failed > 0, "{linked} {locked}");
            assert_eq!(titles(&world), pairs(&names.map(|name| (name, name))));
            let b = world.db.get_track_by_path(&world.at("b.wav")).unwrap();
            assert!(!serves(&b.unwrap()), "{linked} {locked}");
            if locked {
                continue;
            }
            prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
            let want = [("b.wav", "a.wav"), ("c.wav", "c.wav")];
            assert_eq!(titles(&world), pairs(&want), "{linked}");
        }
    }
}

/// Nobody has touched it since, so it is the one that it was.
#[test]
fn a_track_of_an_older_store_keeps_the_file_that_nobody_has_touched() {
    let world = library(&[("a.wav", 3), ("b.wav", 3), ("c.wav", 7)]);
    title_by_name(&world, &["a.wav", "b.wav", "c.wav"]);
    without_inode(&world, "b.wav");
    without_fingerprint(&world, "b.wav");
    world.delete("a.wav");
    prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
    let want = [("b.wav", "b.wav"), ("c.wav", "c.wav")];
    assert_eq!(titles(&world), pairs(&want));
}

/// A song is copied, and then its tags are changed in the file, which makes that larger. The
/// copy has the bytes that the track had, but the file is still where it was.
#[test]
fn a_file_that_was_changed_in_its_place_keeps_its_track_whatever_copy_there_is() {
    for scan in [true, false] {
        let world = library(&[("a.wav", 3), ("c.wav", 7)]);
        if !title_by_name(&world, &["a.wav", "c.wav"]) {
            return;
        }
        std::fs::copy(world.at("a.wav"), world.at("copy.wav")).unwrap();
        let mut bytes = std::fs::read(world.at("a.wav")).unwrap();
        bytes.extend(b"LIST\x04\0\0\0INFO");
        let riff = u32::try_from(bytes.len() - 8).unwrap();
        bytes[4..8].copy_from_slice(&riff.to_le_bytes());
        std::fs::write(world.at("a.wav"), bytes).unwrap();
        if scan {
            world.scan();
        }
        prune_each(&world, &[world.root()], |_| {});
        let track = world.db.get_track_by_path(&world.at("a.wav")).unwrap();
        let track = track.expect("it is where it was");
        assert_eq!(title(&world.db, track.id).as_deref(), Some("a.wav"));
        assert!(serves(&track), "{scan}");
        let copy = world.db.get_track_by_path(&world.at("copy.wav")).unwrap();
        assert_eq!(copy.is_some(), scan);
        assert_eq!(copy.and_then(|copy| title(&world.db, copy.id)), None);
    }
}

/// An excluded name counts below a target, and not above it, whichever target is first.
#[test]
fn a_target_below_an_excluded_name_is_not_excluded_for_the_others() {
    for targets in [["out/x", "in/y"], ["in/y", "out/x"]] {
        let songs = [("out/x/a.wav", 3), ("out/x/b.wav", 6), ("in/y/c.wav", 7)];
        let world = library(&songs);
        world.rename("out/x/a.wav", "in/y/a.wav");
        let exclude = Exclusions::new(&[PathBuf::from("out")]).unwrap();
        prune_each(&world, &targets.map(|name| world.at(name)), |o| {
            o.exclude = exclude.clone();
        });
        let want = [("out/x/b.wav", 6), ("in/y/a.wav", 3), ("in/y/c.wav", 7)];
        assert_eq!(stored(&world), titled(&want), "{targets:?}");
    }
}

/// The only file of a target went to another. So there is nothing left to lose in the first,
/// which a dry run is not to take for a drive that is away.
#[test]
fn a_target_whose_files_all_went_to_another_is_not_refused() {
    for targets in [["x", "y"], ["y", "x"]] {
        let world = library(&[("x/a.wav", 3), ("y/b.wav", 6)]);
        world.rename("x/a.wav", "y/a.wav");
        let done = prune_each(&world, &targets.map(|name| world.at(name)), |_| {});
        assert!(done.iter().all(Result::is_ok), "{done:?}");
        let want = [("y/a.wav", 3), ("y/b.wav", 6)];
        assert_eq!(stored(&world), titled(&want), "{targets:?}");
    }
}

fn rename_each(world: &World, names: &[(&str, &str)]) {
    for (from, to) in names {
        world.rename(from, to);
    }
}

/// A file goes to the folder that is scanned, and others of other sizes take its old name, one
/// after the other. What has it now is not a new file, though the scan was not asked for it.
#[test]
fn a_scan_of_one_folder_makes_no_new_track_for_a_file_renamed_in_another() {
    let world = library(&[("old/a.wav", 3), ("old/b.wav", 4), ("old/c.wav", 5)]);
    std::fs::create_dir(world.at("new")).unwrap();
    rename_each(
        &world,
        &[
            ("old/a.wav", "new/a.wav"),
            ("old/b.wav", "old/a.wav"),
            ("old/c.wav", "old/b.wav"),
        ],
    );
    world.scan_each(&[world.at("new")]);
    let now = stored(&world);
    assert_eq!(now["new/a.wav"], (Some(3), Some(title_of(3))));
    assert!(!now.contains_key("old/a.wav"), "{now:?}");
    prune_each(&world, &[world.root()], |_| {});
    let want = [("new/a.wav", 3), ("old/a.wav", 4), ("old/b.wav", 5)];
    assert_eq!(stored(&world), titled(&want));
}

/// The file of a track is at the path of another, that is in no target and was of another size.
#[test]
fn a_prune_keeps_a_track_whose_file_took_a_name_outside_the_target() {
    let world = library(&[("x/a.wav", 3), ("x/b.wav", 6), ("y/c.wav", 4)]);
    rename_each(&world, &[("x/a.wav", "y/c.wav")]);
    let done = prune_each(&world, &[world.at("x")], |_| {});
    let stats = done[0].as_ref().unwrap();
    assert_eq!((stats.pruned, stats.kept), (0, 1));
    let kept = stored(&world);
    assert_eq!(kept["x/a.wav"].1, Some(title_of(3)));
    assert_eq!(kept["y/c.wav"], (None, Some(title_of(4))));
}

/// What a scan does of files that it knows does not turn on whether there is a new one, nor on
/// which target has it.
#[test]
fn a_scan_leaves_files_that_changed_places_whatever_else_is_new() {
    for swapped in [true, false] {
        for targets in [["x", "y"], ["y", "x"]] {
            let world = library(&[("x/a.wav", 3), ("y/b.wav", 6), ("y/c.wav", 9)]);
            rename_each(&world, &[("x/a.wav", "x/n.wav")]);
            std::fs::copy(world.at("x/n.wav"), world.at("y/n.wav")).unwrap();
            if swapped {
                rename_each(
                    &world,
                    &[("y/b.wav", "t"), ("y/c.wav", "y/b.wav"), ("t", "y/c.wav")],
                );
            } else {
                rename_each(&world, &[("y/c.wav", "y/b.wav")]);
            }
            let targets = targets.map(|name| world.at(name));
            let opts = ScanOptions::default();
            for stats in scan_each(&world.db, &targets, &opts) {
                assert_eq!((stats.scanned, stats.failed), (1, 0), "{targets:?}");
            }
            let now = stored(&world);
            assert_eq!(now["x/n.wav"], (Some(3), Some(title_of(3))));
            assert_eq!(now["y/n.wav"], (Some(3), None));
            assert_eq!(now["y/b.wav"], (None, Some(title_of(6))));
            assert_eq!(now["y/c.wav"], (None, Some(title_of(9))));
        }
    }
}

/// Of two copies in two targets it is the same one that gets the track.
#[test]
fn which_of_two_copies_a_scan_takes_does_not_turn_on_the_order_of_the_targets() {
    for targets in [["x", "y"], ["y", "x"]] {
        let world = library(&[("a/a.wav", 3), ("x/b.wav", 6), ("y/c.wav", 9)]);
        for copy in ["x/n.wav", "y/n.wav"] {
            std::fs::copy(world.at("a/a.wav"), world.at(copy)).unwrap();
        }
        world.delete("a/a.wav");
        world.scan_each(&targets.map(|name| world.at(name)));
        let now = stored(&world);
        assert_eq!(now["x/n.wav"], (Some(3), Some(title_of(3))), "{targets:?}");
        assert_eq!(now["y/n.wav"], (Some(3), None), "{targets:?}");
    }
}

/// `--match strict` takes no file for that of a track without a full hash. So it is a new one,
/// each copy of it, whether the old path has another file by now or none.
#[test]
fn a_file_that_the_match_refuses_is_a_new_one() {
    for reused in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        rename_each(&world, &[("a.wav", "c.wav")]);
        std::fs::copy(world.at("c.wav"), world.at("copy.wav")).unwrap();
        if reused {
            write_song(&world.at("a.wav"), 7);
        }
        let opts = World::options(|o| o.strictness = musefs_core::MatchStrictness::Strict);
        let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
        assert_eq!((stats.scanned, stats.failed), (2, 0), "{reused}");
        let now = stored(&world);
        assert_eq!(now["a.wav"], (None, Some(title_of(3))));
        assert_eq!(now["c.wav"], (Some(3), None));
        assert_eq!(now["copy.wav"], (Some(3), None));
    }
}

/// The same with a new song at the old path, which is not to get the title.
#[test]
fn a_new_file_gets_no_title_of_a_track_whose_file_took_a_name_outside_the_target() {
    let world = library(&[("x/a.wav", 3), ("x/b.wav", 6), ("y/c.wav", 4)]);
    rename_each(&world, &[("x/a.wav", "y/c.wav")]);
    write_song(&world.at("x/a.wav"), 5);
    let done = prune_each(&world, &[world.at("x")], |_| {});
    assert_eq!(done[0].as_ref().unwrap().failed, 1);
    assert_eq!(stored(&world)["x/a.wav"], (None, Some(title_of(3))));
    prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
    assert_eq!(stored(&world)["y/c.wav"], (Some(3), Some(title_of(3))));
}

/// A track goes from the path of a file that musefs does not serve. That fails once, whichever
/// target comes first. One that leaves nothing there does not.
#[test]
fn a_file_at_a_path_that_a_track_leaves_is_counted_once() {
    for targets in [["x", "y"], ["y", "x"]] {
        let world = library(&[("x/a.wav", 3), ("x/b.wav", 6), ("y/c.wav", 9)]);
        rename_each(&world, &[("x/a.wav", "y/a.wav"), ("x/b.wav", "x/a.wav")]);
        std::fs::write(world.at("x/b.wav"), b"RF64\0\0\0\0WAVE").unwrap();
        let targets = targets.map(|name| world.at(name));
        let opts = ScanOptions::default();
        let all = scan_each(&world.db, &targets, &opts);
        let all = all.iter().map(|stats| (stats.scanned, stats.failed));
        let all = all.fold((0, 0), |sum, each| (sum.0 + each.0, sum.1 + each.1));
        assert_eq!(all, (2, 1), "{targets:?}");
        let want = [("x/a.wav", 6), ("y/a.wav", 3), ("y/c.wav", 9)];
        assert_eq!(stored(&world), titled(&want));
    }
}

/// It would lose the tags that it has there, by the next prune.
#[test]
fn a_file_from_an_excluded_folder_waits_for_a_scan_that_can_tell() {
    let world = library(&[("in/a.wav", 3), ("x/b.wav", 6)]);
    rename_each(&world, &[("in/a.wav", "x/a.wav")]);
    let exclude = Exclusions::new(&[PathBuf::from("in")]).unwrap();
    let opts = World::options(|o| o.exclude = exclude.clone());
    let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
    assert_eq!((stats.scanned, stats.failed), (0, 1));
    assert!(!stored(&world).contains_key("x/a.wav"));
    world.scan();
    assert_eq!(stored(&world), titled(&[("x/a.wav", 3), ("x/b.wav", 6)]));
}

/// It is asked for by its path, so it gets the tags that are in it.
#[test]
fn a_forced_scan_adds_a_file_from_an_excluded_folder() {
    let world = library(&[("in/a.wav", 3), ("x/b.wav", 6)]);
    rename_each(&world, &[("in/a.wav", "x/a.wav")]);
    let opts = World::options(|o| {
        o.exclude = Exclusions::new(&[PathBuf::from("in")]).unwrap();
        o.force = true;
    });
    let stats = scan_directory_with(&world.db, &world.at("x/a.wav"), &opts).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    let now = stored(&world);
    assert_eq!(now["x/a.wav"], (Some(3), None));
    assert_eq!(now["in/a.wav"], (None, Some(title_of(3))));
}

/// The path of a track that is under a file by now, and so out of reach, is not known to have
/// none. So the track is not one whose file has moved, and a copy is a new file.
#[test]
fn a_track_out_of_reach_does_not_move() {
    let world = library(&[("x/a.wav", 3), ("b.wav", 6)]);
    world.rename("x/a.wav", "new.wav");
    std::fs::remove_dir(world.at("x")).unwrap();
    std::fs::write(world.at("x"), b"a file").unwrap();
    let found = scan_directory_with(&world.db, &world.root(), &World::options(|_| {})).unwrap();
    let now = stored(&world);
    assert_eq!(now["x/a.wav"].1, Some(title_of(3)), "{found:?}");
    assert_ne!(
        now.get("new.wav").and_then(|new| new.1.clone()),
        Some(title_of(3))
    );
}

/// A forced scan reads the tags of each file anew, but one that was only renamed has a track.
/// It adds what a plain scan would leave to nobody.
#[test]
fn a_forced_scan_follows_a_file_and_adds_one_that_is_unclear() {
    for unclear in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        if unclear {
            std::fs::copy(world.at("a.wav"), world.at("two.wav")).unwrap();
            world.scan();
            world.delete("two.wav");
            // A copy, so that nothing says which of the two it is.
            std::fs::copy(world.at("a.wav"), world.at("new.wav")).unwrap();
            world.delete("a.wav");
        } else {
            rename_each(&world, &[("a.wav", "new.wav")]);
        }
        let opts = World::options(|o| o.force = true);
        let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
        assert_eq!((stats.scanned, stats.failed), (2, 0), "{unclear}");
        let now = stored(&world);
        let title = (!unclear).then(|| title_of(3));
        assert_eq!(now["new.wav"], (Some(3), title), "{unclear}");
        assert_eq!(now.contains_key("a.wav"), unclear);
    }
}

/// Whether a track is excluded is one answer for the whole command. The name is above one of the
/// targets, and does not count there, whichever pass asks.
#[test]
fn an_excluded_name_above_a_target_hides_no_move_from_it() {
    for targets in [["out/x", "in/y"], ["in/y", "out/x"]] {
        let world = library(&[("out/x/a.wav", 3), ("out/x/b.wav", 6), ("in/y/c.wav", 9)]);
        rename_each(&world, &[("out/x/a.wav", "in/y/a.wav")]);
        std::fs::copy(world.at("in/y/a.wav"), world.at("out/x/copy.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let exclude = Exclusions::new(&[PathBuf::from("out")]).unwrap();
        let opts = World::options(|o| {
            o.exclude = exclude.clone();
        });
        for stats in scan_each(&world.db, &targets, &opts) {
            assert_eq!((stats.scanned, stats.failed, stats.raced), (1, 0, 0));
        }
        prune_each(&world, &targets, |o| o.exclude = exclude.clone());
        let now = stored(&world);
        assert_eq!(now["in/y/a.wav"], (Some(3), Some(title_of(3))));
        assert_eq!(now["out/x/copy.wav"], (Some(3), None));
        assert!(!now.contains_key("out/x/a.wav"));
    }
}

/// As the message for such a file says.
#[test]
fn a_forced_scan_takes_up_a_file_that_is_left_with_the_track_of_another() {
    let world = library(&[("a.wav", 3), ("b.wav", 6)]);
    rename_each(&world, &[("a.wav", "b.wav")]);
    assert_eq!(world.revalidate(false).failed, 1);
    let opts = World::options(|o| o.force = true);
    let stats = scan_directory_with(&world.db, &world.at("b.wav"), &opts).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    let now = stored(&world);
    assert_eq!(now["b.wav"], (Some(3), None));
    assert_eq!(now["a.wav"], (None, Some(title_of(3))));
}

/// One target has a file to follow, and another a file whose track has another one by now. That
/// is given its own tags, and is not moved as well.
#[test]
fn a_forced_scan_of_several_targets_moves_no_track_that_it_reads_anew() {
    for targets in [["x", "y"], ["y", "x"]] {
        let world = library(&[("x/a.wav", 3), ("y/b.wav", 6), ("y/c.wav", 9)]);
        rename_each(&world, &[("x/a.wav", "x/n.wav"), ("y/b.wav", "y/n.wav")]);
        write_song(&world.at("y/b.wav"), 7);
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.force = true;
        });
        for stats in scan_each(&world.db, &targets, &opts) {
            assert_eq!((stats.failed, stats.raced), (0, 0), "{targets:?}");
        }
        let now = stored(&world);
        assert_eq!(now["x/n.wav"], (Some(3), Some(title_of(3))));
        assert_eq!(now["y/n.wav"], (Some(6), None));
        assert_eq!(now["y/b.wav"], (Some(7), None));
    }
}

/// A new song has the old path of a file that went to the folder that is scanned. It is outside
/// of that, and for a scan of its own folder to add.
#[test]
fn a_scan_adds_nothing_outside_its_target() {
    let world = library(&[("old/a.wav", 3), ("old/b.wav", 6)]);
    std::fs::create_dir(world.at("new")).unwrap();
    rename_each(&world, &[("old/a.wav", "new/a.wav")]);
    write_song(&world.at("old/a.wav"), 7);
    let opts = World::options(|_| {});
    let stats = scan_directory_with(&world.db, &world.at("new"), &opts).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    let mut want = titled(&[("new/a.wav", 3), ("old/b.wav", 6)]);
    assert_eq!(stored(&world), want);
    world.scan();
    want.insert("old/a.wav".to_owned(), (Some(7), None));
    assert_eq!(stored(&world), want);
}

/// A song in an excluded folder has its file, so a copy of it is a new file and in no doubt,
/// also while other files are renamed.
#[test]
fn a_copy_of_an_excluded_song_that_is_there_is_a_new_file() {
    for targets in [["0", "1"], ["1", "0"]] {
        let world = library(&[("0/a.wav", 3), ("0/b.wav", 6), ("1/c/x.wav", 9)]);
        rename_each(&world, &[("0/a.wav", "0/n.wav")]);
        std::fs::copy(world.at("1/c/x.wav"), world.at("1/copy.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let exclude = Exclusions::new(&[PathBuf::from("c")]).unwrap();
        let opts = World::options(|o| {
            o.exclude = exclude.clone();
        });
        for stats in scan_each(&world.db, &targets, &opts) {
            assert_eq!((stats.scanned, stats.failed), (1, 0), "{targets:?}");
        }
        let mut want = titled(&[("0/n.wav", 3), ("0/b.wav", 6), ("1/c/x.wav", 9)]);
        want.insert("1/copy.wav".to_owned(), (Some(9), None));
        assert_eq!(stored(&world), want, "{targets:?}");
    }
}

/// The same with a track of the song that is renamed as well.
#[test]
fn a_copy_of_an_excluded_song_is_new_whatever_becomes_of_another_copy() {
    for targets in [["0", "1"], ["1", "0"]] {
        let world = library(&[("0/a.wav", 3), ("0/b.wav", 6), ("1/c/x.wav", 3)]);
        let before = stored(&world);
        rename_each(&world, &[("0/b.wav", "0/n.wav"), ("0/a.wav", "0/b.wav")]);
        std::fs::copy(world.at("1/c/x.wav"), world.at("1/copy.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.exclude = Exclusions::new(&[PathBuf::from("c")]).unwrap();
        });
        for stats in scan_each(&world.db, &targets, &opts) {
            assert_eq!(stats.failed, 0, "{targets:?}");
        }
        let now = stored(&world);
        assert_eq!(now["0/n.wav"], (Some(6), Some(title_of(6))));
        assert_eq!(now["0/b.wav"], before["0/a.wav"]);
        assert_eq!(now["1/c/x.wav"], before["1/c/x.wav"]);
        assert_eq!(now["1/copy.wav"], (Some(3), None));
    }
}

/// In whatever order, and whatever else the command has to look into. So with one track that can
/// have had the file, and with two.
#[test]
fn a_file_that_an_excluded_track_can_have_had_costs_that_nothing() {
    for (targets, twice) in [
        (["0", "1"], false),
        (["1", "0"], false),
        (["0", "1"], true),
        (["1", "0"], true),
    ] {
        let mut world = library(&[("1/c/x.wav", 9), ("0/a.wav", 3), ("0/b.wav", 6)]);
        if twice {
            std::fs::hard_link(world.at("1/c/x.wav"), world.at("1/c/y.wav")).unwrap();
            world.scan();
            world.title_all();
            world.revalidate(false);
        }
        write_song(&world.at("1/c/stays.wav"), 12);
        let before = stored(&world);
        rename_each(&world, &[("1/c/x.wav", "1/x.wav"), ("0/a.wav", "0/n.wav")]);
        world.hold(&world.at("1/c/y.wav"));
        let _ = std::fs::remove_file(world.at("1/c/y.wav"));
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.exclude = Exclusions::new(&[PathBuf::from("c")]).unwrap();
        });
        let failed: u64 = scan_each(&world.db, &targets, &opts)
            .iter()
            .map(|s| s.failed)
            .sum();
        assert_eq!(failed, 1, "{targets:?}");
        world.scan();
        world.revalidate(true);
        let titles = |stored: &BTreeMap<String, (Option<u32>, Option<String>)>| {
            stored
                .values()
                .filter_map(|(_, title)| title.clone())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            titles(&stored(&world)),
            titles(&before),
            "{targets:?} {twice}"
        );
    }
}

/// A link in the place of a file says nothing of it, unless it leads to it. That is as unclear
/// before there is a plan as after.
#[test]
fn a_file_that_can_be_of_a_track_behind_a_link_is_left_in_any_order() {
    for targets in [["0", "1"], ["1", "0"]] {
        let world = library(&[("0/a.wav", 3), ("1/b.wav", 6), ("1/stay.wav", 9)]);
        rename_each(&world, &[("0/a.wav", "0/n.wav"), ("1/b.wav", "1/new.wav")]);
        std::os::unix::fs::symlink("stay.wav", world.at("1/b.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        world.scan_each(&targets);
        assert!(!stored(&world).contains_key("1/new.wav"), "{targets:?}");
        world.delete("1/b.wav");
        prune_each(&world, &[world.root()], |_| {});
        let now = [("0/n.wav", 3), ("1/new.wav", 6), ("1/stay.wav", 9)];
        assert_eq!(stored(&world), titled(&now), "{targets:?}");
    }
}

/// People move a folder to another drive, where its files are copies, and leave a link.
#[test]
fn a_track_goes_where_the_link_in_its_place_leads() {
    for (follow, is_file, revalidate) in [
        (false, false, false),
        (true, false, false),
        (true, false, true),
        (true, true, false),
    ] {
        let world = library(&[
            ("music/al/a.wav", 3),
            ("music/al/b.wav", 6),
            ("music/k.wav", 9),
        ]);
        std::fs::create_dir_all(world.at("big/al")).unwrap();
        for name in ["a.wav", "b.wav"] {
            let [from, to] = ["music/al", "big/al"].map(|dir| world.at(dir).join(name));
            std::fs::copy(&from, &to).unwrap();
            world.hold(&from);
            std::fs::remove_file(&from).unwrap();
            if is_file {
                std::os::unix::fs::symlink(to, from).unwrap();
            }
        }
        if !is_file {
            std::fs::remove_dir(world.at("music/al")).unwrap();
            std::os::unix::fs::symlink(world.at("big/al"), world.at("music/al")).unwrap();
        }
        let target = if follow {
            world.at("music")
        } else {
            world.at("big")
        };
        let opts = World::options(|o| (o.follow_symlinks, o.prune) = (follow, revalidate));
        if revalidate {
            let stats = revalidate_with(&world.db, &target, &opts).unwrap();
            assert_eq!((stats.moved.len(), stats.failed), (2, 0));
        } else {
            let stats = scan_directory_with(&world.db, &target, &opts).unwrap();
            assert_eq!((stats.scanned, stats.failed), (2, 0));
        }
        let now = [("big/al/a.wav", 3), ("big/al/b.wav", 6), ("music/k.wav", 9)];
        assert_eq!(stored(&world), titled(&now), "{follow} {is_file}");
    }
}

/// Whichever name the folder lists first, and whichever a track goes to.
#[test]
fn a_renamed_file_with_a_new_hard_link_gets_no_second_track() {
    for names in [["b", "z"], ["z", "b"], ["m", "l"], ["l", "m"]] {
        let world = library(&[("a.wav", 3), ("k.wav", 6)]);
        let [one, other] = names.map(|name| format!("{name}.wav"));
        rename_each(&world, &[("a.wav", &one)]);
        std::fs::hard_link(world.at(&one), world.at(&other)).unwrap();
        let opts = World::options(|o| o.follow_symlinks = true);
        let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
        assert_eq!((stats.scanned, stats.failed), (1, 0));
        let first = names.iter().min().unwrap();
        let now = titled(&[(&format!("{first}.wav"), 3), ("k.wav", 6)]);
        assert_eq!(stored(&world), now, "{names:?}");
    }
}

/// A file with two names is one file where links are followed. A pass over another target may have
/// said already that it is unclear whose it is, by the name that it had a track under.
#[test]
fn a_file_with_two_names_that_is_unclear_is_counted_once() {
    for targets in [["0", "1"], ["1", "0"]] {
        // Two tracks have lost the song that is copied.
        let world = library(&[("0/c/x.wav", 9), ("0/k.wav", 9), ("0/l.wav", 3)]);
        std::fs::create_dir(world.at("1")).unwrap();
        rename_each(&world, &[("0/l.wav", "1/l.wav")]);
        std::fs::copy(world.at("0/k.wav"), world.at("0/l.wav")).unwrap();
        std::fs::hard_link(world.at("0/l.wav"), world.at("0/z.wav")).unwrap();
        world.delete("0/k.wav");
        world.delete("0/c/x.wav");
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.exclude = Exclusions::new(&[PathBuf::from("c")]).unwrap();
            o.follow_symlinks = true;
        });
        let failed: u64 = scan_each(&world.db, &targets, &opts)
            .iter()
            .map(|s| s.failed)
            .sum();
        assert_eq!(failed, 1, "{targets:?}");
        assert_eq!(stored(&world)["1/l.wav"], (Some(3), Some(title_of(3))));
    }
}

/// A link leads to a copy of the file, which is there itself by a new name. A dry run says what is
/// done.
#[test]
fn a_track_goes_to_its_own_file_before_the_copy_that_a_link_leads_to() {
    let world = library(&[("a.wav", 3), ("k.wav", 6)]);
    rename_each(&world, &[("a.wav", "z.wav")]);
    write_song(&world.at("b.wav"), 3);
    std::os::unix::fs::symlink("b.wav", world.at("a.wav")).unwrap();
    prune_each(&world, &[world.root()], |_| {});
    assert_eq!(stored(&world), titled(&[("k.wav", 6), ("z.wav", 3)]));
}

/// A file that a forced scan has followed keeps its tags, though another target has it too: by a
/// link, or because it is inside that one.
#[test]
fn a_command_does_a_file_once_whatever_its_targets_have_in_common() {
    for (targets, linked) in [
        (["0", "1"], true),
        (["1", "0"], true),
        (["", "0"], false),
        (["0", ""], false),
    ] {
        let world = library(&[("0/a.wav", 3), ("1/k.wav", 6)]);
        rename_each(&world, &[("0/a.wav", "0/n.wav")]);
        if linked {
            std::os::unix::fs::symlink(world.at("0/n.wav"), world.at("1/link.wav")).unwrap();
        }
        let targets = targets.map(|name| world.at(name).canonicalize().unwrap());
        let opts = World::options(|o| {
            (o.follow_symlinks, o.force) = (true, true);
        });
        let scanned: u64 = scan_each(&world.db, &targets, &opts)
            .iter()
            .map(|s| s.scanned)
            .sum();
        assert_eq!(scanned, 2, "{targets:?}");
        assert_eq!(stored(&world)["0/n.wav"], (Some(3), Some(title_of(3))));
    }
}

/// The options of a scan can be for the next as well.
#[test]
fn a_scan_knows_nothing_of_the_one_before_with_the_same_options() {
    let world = library(&[("a.wav", 3), ("k.wav", 6)]);
    let opts = World::options(|o| o.follow_symlinks = true);
    let scan = || {
        scan_directory_with(&world.db, &world.root(), &opts)
            .unwrap()
            .scanned
    };
    rename_each(&world, &[("a.wav", "b.wav")]);
    assert_eq!(scan(), 1);
    // The same path has another file with two names by now.
    world.delete("b.wav");
    let track = world.db.get_track_by_path(&world.at("b.wav")).unwrap();
    world.db.delete_track(track.unwrap().id).unwrap();
    write_song(&world.at("b.wav"), 9);
    std::fs::hard_link(world.at("b.wav"), world.at("c.wav")).unwrap();
    assert_eq!(scan(), 1);
    assert_eq!(stored(&world)["b.wav"], (Some(9), None));
}

/// The old path of a track is in another target than the new one, and the file there has a track
/// by another name.
#[test]
fn a_freed_path_gets_no_second_track_for_a_file_of_another_target() {
    for targets in [["0", "1"], ["1", "0"]] {
        let world = library(&[("0/a.wav", 3), ("0/b.wav", 6), ("1/k.wav", 9)]);
        rename_each(&world, &[("0/a.wav", "1/n.wav")]);
        std::fs::hard_link(world.at("0/b.wav"), world.at("0/a.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.follow_symlinks = true;
        });
        scan_each(&world.db, &targets, &opts);
        let now = stored(&world);
        assert_eq!(
            now.keys().collect::<Vec<_>>(),
            ["0/b.wav", "1/k.wav", "1/n.wav"]
        );
        assert_eq!(now["1/n.wav"], (Some(3), Some(title_of(3))));
    }
}

/// A link in one target leads to a file that has another name in the other target. It is one file,
/// and gets one track, by the first of its names, whichever target is first.
#[test]
fn a_new_file_with_names_in_two_targets_that_a_link_joins_gets_one_track() {
    for targets in [["0", "1"], ["1", "0"]] {
        let world = library(&[("0/k.wav", 6), ("1/l.wav", 9)]);
        write_song(&world.at("1/new.wav"), 3);
        std::fs::hard_link(world.at("1/new.wav"), world.at("0/new.wav")).unwrap();
        std::os::unix::fs::symlink(world.at("1/new.wav"), world.at("0/link.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.follow_symlinks = true;
        });
        let scanned: u64 = scan_each(&world.db, &targets, &opts)
            .iter()
            .map(|s| s.scanned)
            .sum();
        assert_eq!(scanned, 1, "{targets:?}");
        let now = stored(&world);
        assert_eq!(
            now.keys().collect::<Vec<_>>(),
            ["0/k.wav", "0/new.wav", "1/l.wav"]
        );
    }
}

/// What one pass of a forced scan has read anew is no reason for the next to see it otherwise.
#[test]
fn a_forced_scan_does_the_same_whichever_target_is_first() {
    let done = [["0", "1"], ["1", "0"]].map(|targets| {
        let world = library(&[("0/a.wav", 3), ("0/b.wav", 6), ("1/k.wav", 9)]);
        // The song of a file that has a new version by now is found elsewhere too.
        std::fs::copy(world.at("0/a.wav"), world.at("1/new.wav")).unwrap();
        write_song(&world.at("0/a.wav"), 12);
        // That alone is no reason to look for this one, which is a second name of a file here.
        rename_each(&world, &[("0/b.wav", "1/l.wav")]);
        world.delete("1/k.wav");
        std::fs::hard_link(world.at("1/l.wav"), world.at("1/k.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            (o.follow_symlinks, o.force) = (true, true);
        });
        scan_each(&world.db, &targets, &opts);
        stored(&world)
    });
    assert_eq!(done[0], done[1]);
}

/// A file is a target, and so is the folder that has it by another name as well.
#[test]
fn a_file_that_is_a_target_next_to_its_folder_gets_one_track() {
    for targets in [["0", "0/b.wav"], ["0/b.wav", "0"]] {
        let world = library(&[("0/k.wav", 6)]);
        write_song(&world.at("0/b.wav"), 3);
        std::fs::hard_link(world.at("0/b.wav"), world.at("0/a.wav")).unwrap();
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.follow_symlinks = true;
        });
        scan_each(&world.db, &targets, &opts);
        let now = stored(&world);
        assert_eq!(
            now.keys().collect::<Vec<_>>(),
            ["0/a.wav", "0/k.wav"],
            "{targets:?}"
        );
    }
}

/// A name of a file in one target, and another in the other. Neither folder has two of them.
#[test]
fn a_file_with_a_name_in_each_target_gets_one_track() {
    for targets in [["0", "1"], ["1", "0"]] {
        for has_track in [false, true] {
            let mut songs = vec![("0/k.wav", 6), ("1/l.wav", 9)];
            songs.extend(has_track.then_some(("0/z.wav", 3)));
            let world = library(&songs);
            if !has_track {
                write_song(&world.at("0/z.wav"), 3);
            }
            std::fs::hard_link(world.at("0/z.wav"), world.at("1/a.wav")).unwrap();
            let targets = targets.map(|name| world.at(name));
            let opts = World::options(|o| {
                o.follow_symlinks = true;
            });
            scan_each(&world.db, &targets, &opts);
            let now = stored(&world);
            assert_eq!(now.len(), 3, "{targets:?}");
            assert!(now.contains_key("0/z.wav"));
            // So the track is there to go to the name that is left.
            world.delete("0/z.wav");
            revalidate_with(
                &world.db,
                &world.root(),
                &pruning(|o| o.follow_symlinks = true),
            )
            .unwrap();
            let now = stored(&world);
            assert_eq!(
                now.keys().collect::<Vec<_>>(),
                ["0/k.wav", "1/a.wav", "1/l.wav"]
            );
            assert_eq!(now["1/a.wav"].1.is_some(), has_track);
        }
    }
}

/// A file with two names has taken that of a track which goes elsewhere. The other name comes
/// first, or last, or is in another target.
#[test]
fn a_file_that_takes_a_freed_name_and_has_another_gets_a_track() {
    for other in ["0/a.wav", "0/zz.wav", "1/a.wav"] {
        for targets in [["0", "1"], ["1", "0"]] {
            let world = library(&[("0/k.wav", 6), ("1/l.wav", 9), ("0/z.wav", 3)]);
            rename_each(&world, &[("0/z.wav", "0/moved.wav")]);
            write_song(&world.at(other), 12);
            std::fs::hard_link(world.at(other), world.at("0/z.wav")).unwrap();
            let targets = targets.map(|name| world.at(name));
            let opts = World::options(|o| {
                o.follow_symlinks = true;
            });
            let scanned: u64 = scan_each(&world.db, &targets, &opts)
                .iter()
                .map(|s| s.scanned)
                .sum();
            assert_eq!(scanned, 2, "{other} {targets:?}");
            let now = stored(&world);
            assert_eq!(now.len(), 4);
            assert_eq!(now["0/moved.wav"].1, Some(title_of(3)));
            assert!(
                now.contains_key(other.min("0/z.wav")),
                "{other} {targets:?}"
            );
        }
    }
}

/// `--match strict` wants a full hash, and a track without one says nothing against a file.
#[test]
fn a_strict_scan_leaves_a_file_that_an_excluded_track_can_have_had() {
    for (tier, song, is_added) in [
        (ChecksumTier::Fingerprint, 3, false),
        (ChecksumTier::Full, 3, false),
        // Another song that is known to be one.
        (ChecksumTier::Full, 12, true),
    ] {
        let world = library(&[("0/k.wav", 6), ("1/a.wav", 3)]);
        let full = World::options(|o| o.checksum = tier);
        revalidate_with(&world.db, &world.root(), &full).unwrap();
        world.delete("1/a.wav");
        write_song(&world.at("0/a.wav"), song);
        let excluding = World::options(|o| {
            o.strictness = MatchStrictness::Strict;
            o.exclude = Exclusions::new(&["1".into()]).unwrap();
        });
        let stats = scan_directory_with(&world.db, &world.root(), &excluding).unwrap();
        let added = u64::from(is_added);
        assert_eq!(
            (stats.scanned, stats.failed),
            (added, 1 - added),
            "{tier:?}"
        );
        scan_directory_with(&world.db, &world.root(), &World::options(|_| {})).unwrap();
        let now = stored(&world);
        let (at, len) = if is_added {
            ("1/a.wav", 3)
        } else {
            ("0/a.wav", 2)
        };
        assert_eq!((&now[at].1, now.len()), (&Some(title_of(3)), len));
    }
}

/// A file that musefs does not serve has two names, and a track is at one of them that goes
/// elsewhere, or stays since it is not known whose file is whose. That the file gets none is said
/// once, whichever target is first.
#[test]
fn a_file_with_two_names_that_is_not_served_is_said_once() {
    for (other, stays) in [
        ("0/a.wav", false),
        ("0/zz.wav", false),
        ("1/a.wav", false),
        ("0/a.wav", true),
        ("0/zz.wav", true),
        ("1/a.wav", true),
    ] {
        for targets in [["0", "1"], ["1", "0"]] {
            let songs = [
                ("0/k.wav", 6),
                ("1/l.wav", 9),
                ("0/m.wav", 3),
                ("1/n.wav", 3),
            ];
            let world = library(&songs[..if stays { 4 } else { 3 }]);
            if stays {
                world.delete("1/n.wav");
                world.delete("0/m.wav");
                write_song(&world.at("0/moved.wav"), 3);
            } else {
                rename_each(&world, &[("0/m.wav", "0/moved.wav")]);
            }
            write_unsupported(&world.at(other), 12);
            std::fs::hard_link(world.at(other), world.at("0/m.wav")).unwrap();
            let targets = targets.map(|name| world.at(name));
            let opts = World::options(|o| {
                o.follow_symlinks = true;
            });
            let failed: u64 = scan_each(&world.db, &targets, &opts)
                .iter()
                .map(|s| s.failed)
                .sum();
            // It is not known either whose the moved one is.
            let wanted = if stays { 2 } else { 1 };
            assert_eq!(failed, wanted, "{other} {stays} {targets:?}");
        }
    }
}

/// A track from before an upgrade has only a size to go by, and the file at its path has another
/// name. That a new file elsewhere is as large does not make it one that has no track.
#[test]
fn a_file_with_a_track_without_a_fingerprint_gets_no_second_one() {
    for targets in [["0", "1"], ["1", "0"]] {
        let world = library(&[("0/k.wav", 6), ("1/c.wav", 3)]);
        without_fingerprint(&world, "1/c.wav");
        let size = std::fs::metadata(world.at("1/c.wav")).unwrap().len();
        // Another version, which is longer, and a new song that is not.
        let mut longer = std::fs::read(world.at("1/c.wav")).unwrap();
        longer.extend(b"junk\x04\0\0\0abcd");
        std::fs::write(world.at("1/l.wav"), longer).unwrap();
        world.delete("1/c.wav");
        std::fs::hard_link(world.at("1/l.wav"), world.at("1/c.wav")).unwrap();
        write_song(&world.at("0/new.wav"), 12);
        assert_eq!(
            std::fs::metadata(world.at("0/new.wav")).unwrap().len(),
            size
        );
        let targets = targets.map(|name| world.at(name));
        let opts = World::options(|o| {
            o.follow_symlinks = true;
        });
        scan_each(&world.db, &targets, &opts);
        let now = stored(&world);
        assert_eq!(
            now.keys().collect::<Vec<_>>(),
            ["0/k.wav", "0/new.wav", "1/c.wav"]
        );
    }
}

/// A file whose name is all that there is to know of it can be that of any track.
#[test]
fn a_file_that_cannot_be_looked_at_keeps_the_tracks_that_have_none() {
    let world = library(&[("0/a.wav", 3), ("0/b.wav", 6)]);
    rename(&world, &[("0/a.wav", "1/new.wav")]);
    // Its folder can be listed, and not entered.
    set_mode(&world.at("1"), 0o400);
    if std::fs::metadata(world.at("1/new.wav")).is_ok() {
        set_mode(&world.at("1"), 0o700);
        return; // root can
    }
    let done = prune_each(&world, &[world.root()], |_| {});
    let stats = done[0].as_ref().unwrap();
    assert_eq!((stats.pruned, stats.kept, stats.failed), (0, 1, 1));
    set_mode(&world.at("1"), 0o700);
    prune_each(&world, &[world.root()], |_| {});
    assert_eq!(
        titles(&world),
        pairs(&[("0/b.wav", "Song 6"), ("1/new.wav", "Song 3")])
    );
}

/// With `--checksum none` there is still the inode number, with the size and time, to know a file by.
#[test]
fn a_renamed_file_without_a_fingerprint_keeps_its_track() {
    for scan_first in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        without_fingerprint(&world, "a.wav");
        rename(&world, &[("a.wav", "new.wav")]);
        if scan_first {
            world.scan();
        }
        prune_each(&world, &[world.root()], |_| {});
        assert_eq!(
            titles(&world),
            pairs(&[("b.wav", "Song 6"), ("new.wav", "Song 3")]),
            "{scan_first}"
        );
    }
}

/// If the size is all there is to go by, a scan does not settle what a prune would be in doubt of:
/// with a track for the file, the old one would look as if its file were gone.
#[test]
fn a_scan_costs_no_track_of_which_nothing_is_known() {
    let world = library(&[("a.wav", 3), ("b.wav", 6)]);
    without_fingerprint(&world, "a.wav");
    without_inode(&world, "a.wav");
    rename(&world, &[("a.wav", "new.wav")]);
    for _ in 0..2 {
        let stats = scan_directory_with(&world.db, &world.root(), &ScanOptions::default()).unwrap();
        assert_eq!((stats.scanned, stats.failed), (0, 1));
        let done = prune_each(&world, &[world.root()], |_| {});
        assert_eq!(done[0].as_ref().unwrap().pruned, 0);
    }
    prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
    world.scan();
    let paths: Vec<String> = stored(&world).into_keys().collect();
    assert_eq!(paths, ["b.wav", "new.wav"]);
}

/// Nor if the name of that one has another song by now, whose track waits for it.
#[test]
fn a_scan_costs_no_unknown_track_whose_name_was_taken() {
    for (inode_too, scan_first) in [(false, false), (false, true), (true, false), (true, true)] {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        for name in ["a.wav", "b.wav"] {
            without_fingerprint(&world, name);
        }
        if inode_too {
            without_inode(&world, "b.wav");
        }
        std::fs::copy(world.at("b.wav"), world.at("new.wav")).unwrap();
        rename(&world, &[("a.wav", "b.wav")]);
        if scan_first {
            let stats =
                scan_directory_with(&world.db, &world.root(), &ScanOptions::default()).unwrap();
            assert_eq!((stats.scanned, stats.failed), (0, 1));
        }
        prune_each(&world, &[world.root()], |_| {});
        assert_eq!(
            titles(&world),
            pairs(&[("a.wav", "Song 3"), ("b.wav", "Song 6")]),
            "{inode_too} {scan_first}"
        );
    }
}

/// The folder that is left out can be listed, and not entered. So what is in it is known by name.
#[test]
fn a_file_in_an_excluded_folder_that_cannot_be_looked_at_keeps_the_tracks_that_have_none() {
    for exclude in ["old", "new.wav"] {
        let world = library(&[("0/a.wav", 3), ("0/b.wav", 6)]);
        rename(&world, &[("0/a.wav", "old/new.wav")]);
        set_mode(&world.at("old"), 0o400);
        if std::fs::metadata(world.at("old/new.wav")).is_ok() {
            set_mode(&world.at("old"), 0o700);
            return; // root can
        }
        let done = prune_each(&world, &[world.root()], |o| {
            o.exclude = Exclusions::new(&[PathBuf::from(exclude)]).unwrap();
        });
        let stats = done[0].as_ref().unwrap();
        assert_eq!((stats.pruned, stats.kept), (0, 1), "{exclude}");
        set_mode(&world.at("old"), 0o700);
    }
}

/// That a file is not the one of a track with a full hash says nothing of another track, of which
/// nothing is known.
#[test]
fn a_file_that_is_not_of_one_track_can_be_of_another() {
    for exclude in [true, false] {
        let world = library(&[("old/k.wav", 9), ("k.wav", 12)]);
        // The same but for a byte that the fingerprint does not see.
        for (name, byte) in [("old/a.wav", 1), ("old/b.wav", 2)] {
            let mut data = vec![0; 200_000];
            data[70_000] = byte;
            write_wav(&world.at(name), &data);
        }
        let full = World::options(|o| o.checksum = ChecksumTier::Full);
        scan_directory_with(&world.db, &world.root(), &full).unwrap();
        without_fingerprint(&world, "old/a.wav");
        let tracks = world.db.list_tracks().unwrap();
        let id = |name: &str| {
            let mut tracks = tracks.iter();
            tracks
                .find(|t| t.backing_path == world.at(name))
                .unwrap()
                .id
        };
        let (a, b) = (id("old/a.wav"), id("old/b.wav"));
        assert!(
            world
                .db
                .get_track(b)
                .unwrap()
                .unwrap()
                .content_hash
                .is_some()
        );
        rename(&world, &[("old/a.wav", "new.wav")]);
        world.delete("old/b.wav");
        let opts = World::options(|o| {
            let old = [PathBuf::from("old")];
            o.exclude = Exclusions::new(if exclude { &old } else { &[] }).unwrap();
        });
        let stats = scan_directory_with(&world.db, &world.root(), &opts).unwrap();
        let wanted = if exclude { (0, 1) } else { (1, 0) };
        assert_eq!((stats.scanned, stats.failed), wanted, "{exclude}");
        prune_each(&world, &[world.root()], |_| {});
        let track = world.db.get_track(a).unwrap().unwrap();
        assert_eq!(track.backing_path, world.at("new.wav"), "{exclude}");
    }
}

/// The inode number, size and time tell that a link leads to the file of a track, if the store has no
/// more of it.
#[test]
fn a_track_without_a_fingerprint_goes_where_the_link_in_its_place_leads() {
    for revalidate in [false, true] {
        let world = library(&[("x/a.wav", 3), ("b.wav", 6)]);
        without_fingerprint(&world, "x/a.wav");
        world.rename("x", "y");
        std::os::unix::fs::symlink("y", world.at("x")).unwrap();
        if revalidate {
            prune_each(&world, &[world.root()], |_| {});
        } else {
            world.scan();
        }
        assert_eq!(
            titles(&world),
            pairs(&[("b.wav", "Song 6"), ("y/a.wav", "Song 3")]),
            "{revalidate}"
        );
    }
}

/// What a target leaves out is left out by whatever way the command comes to it, and so is what it
/// comes to outside of all targets.
#[test]
fn a_link_leads_to_nothing_that_is_excluded() {
    for targets in [&["x", "y"][..], &["y", "x"], &["x"]] {
        for (force, to_folder) in [(false, false), (true, false), (true, true)] {
            let world = library(&[("x/k.wav", 9), ("y/k.wav", 12), ("y/old/deep/song.wav", 3)]);
            let to = if to_folder {
                "y/old/deep"
            } else {
                "y/old/deep/song.wav"
            };
            std::os::unix::fs::symlink(world.at(to), world.at("x/link.wav")).unwrap();
            write_song(&world.at("y/old/deep/new.wav"), 15);
            let targets: Vec<PathBuf> = targets.iter().map(|name| world.at(name)).collect();
            let opts = World::options(|o| {
                (o.follow_symlinks, o.force) = (true, force);
                o.exclude = Exclusions::new(&[PathBuf::from("old")]).unwrap();
            });
            let done = scan_each(&world.db, &targets, &opts);
            assert!(done.iter().all(|stats| stats.failed == 0));
            let now = stored(&world);
            let kept = &now["y/old/deep/song.wav"];
            assert_eq!(*kept, (Some(3), Some(title_of(3))), "{targets:?} {force}");
            assert!(
                !now.contains_key("y/old/deep/new.wav"),
                "{targets:?} {force}"
            );
        }
    }
}

/// Nor if what is at its path is of no use, which takes a look into it to know.
#[test]
fn a_scan_costs_no_unknown_track_that_has_an_unsupported_file_in_its_place() {
    for scan_first in [false, true] {
        let world = library(&[("a.wav", 3), ("b.wav", 6)]);
        without_fingerprint(&world, "a.wav");
        without_inode(&world, "a.wav");
        rename(&world, &[("a.wav", "new.wav")]);
        write_unsupported(&world.at("a.wav"), 10);
        let size = |name: &str| std::fs::metadata(world.at(name)).unwrap().len();
        assert_ne!(size("a.wav"), size("new.wav"));
        if scan_first {
            world.scan();
        }
        prune_each(&world, &[world.root()], |_| {});
        let kept = titles(&world);
        assert_eq!(
            kept,
            pairs(&[("a.wav", "Song 3"), ("b.wav", "Song 6")]),
            "{scan_first}"
        );
    }
}

#[test]
fn a_preview_is_of_a_prune_whether_or_not_the_options_say_so() {
    let world = library(&[("a.wav", 3), ("b.wav", 6)]);
    world.delete("a.wav");
    let done = preview_each(&world.db, &[world.root()], &ScanOptions::default());
    let (stats, pruned) = done.into_iter().next().unwrap().unwrap();
    assert_eq!((stats.pruned, &pruned[0].path), (1, &world.at("a.wav")));
}

/// A target that fails ends the command. One after it that is not there is not come to.
#[test]
fn only_the_first_target_that_fails_is_said() {
    let world = library(&[("0/a.wav", 3), ("old/b.wav", 6)]);
    std::os::unix::fs::symlink("old", world.at("link")).unwrap();
    let opts = World::options(|o| o.exclude = Exclusions::new(&[PathBuf::from("old")]).unwrap());
    let targets = ["0", "link", "gone"].map(|name| world.at(name));
    let failed = |targets: &[PathBuf]| {
        let done = revalidate_each(&world.db, targets, &opts);
        done.iter()
            .map(std::result::Result::is_err)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        failed(&[targets[0].clone(), targets[2].clone()]),
        [false, true]
    );
    assert_eq!(failed(&targets), [true]);
}

/// It may be the file itself, for which a copy would then get the tags.
#[test]
fn a_copy_gets_no_track_while_a_file_cannot_be_looked_at() {
    for revalidate in [false, true] {
        let world = library(&[("0/a.wav", 3), ("0/b.wav", 6)]);
        without_inode(&world, "0/a.wav");
        write_song(&world.at("0/copy.wav"), 3);
        rename(&world, &[("0/a.wav", "1/new.wav")]);
        set_mode(&world.at("1"), 0o400);
        if std::fs::metadata(world.at("1/new.wav")).is_ok() {
            set_mode(&world.at("1"), 0o700);
            return; // root can
        }
        if revalidate {
            prune_each(&world, &[world.root()], |_| {});
        } else {
            let stats =
                scan_directory_with(&world.db, &world.root(), &ScanOptions::default()).unwrap();
            // Neither that nor the copy.
            assert_eq!((stats.scanned, stats.failed), (0, 2));
        }
        set_mode(&world.at("1"), 0o700);
        assert_eq!(
            titles(&world),
            pairs(&[("0/a.wav", "Song 3"), ("0/b.wav", "Song 6")]),
            "{revalidate}"
        );
    }
}

/// Two tracks had the same song. A forced scan gives one the tags of what is at its path now, so the
/// song that has a new name can only be that of the other.
#[test]
fn a_forced_scan_does_not_count_a_track_that_it_reads_anew() {
    let world = library(&[("a.wav", 3), ("b.wav", 3), ("k.wav", 6)]);
    let of_b = world.db.get_track_by_path(&world.at("b.wav")).unwrap();
    write_song(&world.at("new"), 9);
    world.rename("new", "a.wav");
    std::fs::copy(world.at("b.wav"), world.at("n.wav")).unwrap();
    world.delete("b.wav");
    let forced = World::options(|o| o.force = true);
    scan_directory_with(&world.db, &world.root(), &forced).unwrap();
    let at_n = world.db.get_track_by_path(&world.at("n.wav")).unwrap();
    assert_eq!(at_n.map(|t| t.id), of_b.map(|t| t.id));
    assert_eq!(world.db.list_tracks().unwrap().len(), 3);
}

/// A forced scan takes no track from a path that has a file, though that is outside its target.
#[test]
fn a_forced_scan_leaves_no_file_without_a_track() {
    for force in [false, true] {
        let world = library(&[("in/k.wav", 6), ("out/a.wav", 3)]);
        world.rename("out/a.wav", "in/n.wav");
        write_song(&world.at("out/a.wav"), 9);
        let opts = World::options(|o| o.force = force);
        scan_directory_with(&world.db, &world.at("in"), &opts).unwrap();
        let has_moved = !stored(&world).contains_key("out/a.wav");
        assert_eq!(has_moved, !force);
        assert!(stored(&world).contains_key("in/n.wav"));
    }
}

/// What is at an excluded path is not there for a scan, so it does not count among the files that a
/// track can go to, even if its track had another.
#[test]
fn a_file_over_an_excluded_one_does_not_keep_a_track_from_a_copy() {
    let world = library(&[("ex/x.wav", 3), ("b.wav", 6), ("k.wav", 9)]);
    world.rename("b.wav", "ex/x.wav");
    std::fs::copy(world.at("ex/x.wav"), world.at("n.wav")).unwrap();
    let excluding = World::options(|o| o.exclude = Exclusions::new(&["ex".into()]).unwrap());
    let stats = scan_directory_with(&world.db, &world.root(), &excluding).unwrap();
    assert_eq!((stats.scanned, stats.failed), (1, 0));
    assert_eq!(stored(&world)["n.wav"], (Some(6), Some(title_of(6))));
}

/// The file of a track went over another one, of another size. A copy of it is not it.
#[test]
fn a_file_that_went_over_one_of_another_size_is_found_there() {
    // 3 and 6 are as large, and 4 is larger.
    let world = library(&[("a.wav", 3), ("b.wav", 4), ("k.wav", 6)]);
    world.rename("a.wav", "b.wav");
    std::fs::copy(world.at("b.wav"), world.at("n.wav")).unwrap();
    world.scan();
    let now = stored(&world);
    assert_eq!(now["a.wav"].1, Some(title_of(3)));
    assert_ne!(
        now.get("n.wav").and_then(|n| n.1.clone()),
        Some(title_of(3))
    );
}

/// With links followed a file goes by all of its names. One that is no song's is none of them.
#[test]
fn a_hard_link_with_another_ending_gets_no_track() {
    let mut world = World::new(0);
    // Whichever of the two a folder has first.
    for n in 0..8 {
        let [song, other] = [format!("s{n}.wav"), format!("a{n}.txt")];
        let [first, second] = if n % 2 == 0 {
            [&song, &other]
        } else {
            [&other, &song]
        };
        write_song(&world.at(first), 3 * n + 3);
        std::fs::hard_link(world.at(first), world.at(second)).unwrap();
    }
    world.follow = true;
    let follow = World::options(|o| o.follow_symlinks = true);
    scan_directory_with(&world.db, &world.root(), &follow).unwrap();
    let names: Vec<String> = stored(&world).into_keys().collect();
    let songs: Vec<String> = (0..8).map(|n| format!("s{n}.wav")).collect();
    assert_eq!(names, songs);
}

/// All that is left of a target is where a link leads out of it, which says nothing of the drive that
/// the target is on. So no track goes there with a prune that is refused.
#[test]
fn a_prune_that_is_refused_moves_nothing_out_of_its_target() {
    let refused = |prune: bool, confirmed: bool| {
        let world = library(&[("in/a.wav", 3), ("in/b.wav", 6), ("in/c.wav", 9)]);
        rename(&world, &[("in/a.wav", "out/a.wav")]);
        world.delete("in/b.wav");
        world.delete("in/c.wav");
        std::os::unix::fs::symlink("../out", world.at("in/link")).unwrap();
        let before = stored(&world);
        let opts = World::options(|o| {
            (o.prune, o.prune_confirmed, o.follow_symlinks) = (prune, confirmed, true);
        });
        let done = revalidate_with(&world.db, &world.at("in"), &opts);
        let has_moved = stored(&world).contains_key("out/a.wav");
        assert_eq!(stored(&world) == before, !has_moved);
        assert_eq!(done.is_err(), !has_moved, "{done:?}");
        !has_moved
    };
    assert!(refused(true, false));
    assert!(!refused(true, true));
    assert!(!refused(false, false));
}

/// The file of the track can be one that cannot be read, so it stays as it is. Once that is confirmed
/// to be no matter, what is at its path is its file.
#[test]
fn a_confirmed_prune_takes_what_is_in_the_place_of_a_file() {
    let world = library(&[("a.wav", 3), ("k.wav", 6)]);
    world.rename("a.wav", "x.wav");
    write_song(&world.at("a.wav"), 9);
    // Not by its inode number, which would tell.
    std::fs::copy(world.at("x.wav"), world.at("n.wav")).unwrap();
    world.delete("x.wav");
    set_mode(&world.at("n.wav"), 0);
    if std::fs::File::open(world.at("n.wav")).is_ok() {
        return; // root
    }
    prune_each(&world, &[world.root()], |_| {});
    assert_eq!(stored(&world)["a.wav"], (None, Some(title_of(3))));
    prune_each(&world, &[world.root()], |o| o.prune_confirmed = true);
    assert_eq!(stored(&world)["a.wav"], (Some(9), Some(title_of(3))));
}

/// The full hash says that it is another file, though it looks the same. So it is a new one, also if
/// the track that it is not of is excluded.
#[test]
fn a_file_that_the_match_refuses_for_an_excluded_track_is_a_new_one() {
    for (differs, scanned) in [(false, 0), (true, 1)] {
        let world = library(&[("ex/a.wav", 3), ("k.wav", 6)]);
        let full = World::options(|o| o.checksum = ChecksumTier::Full);
        revalidate_with(&world.db, &world.root(), &full).unwrap();
        if differs {
            let track = world.db.get_track_by_path(&world.at("ex/a.wav")).unwrap();
            let hash = "0".repeat(64);
            let keep = musefs_db::ChecksumWrite::Keep;
            let other = musefs_db::ChecksumWrite::Set(&hash);
            (world.db)
                .set_track_checksums(track.unwrap().id, keep, other)
                .unwrap();
        }
        std::fs::copy(world.at("ex/a.wav"), world.at("n.wav")).unwrap();
        world.delete("ex/a.wav");
        let excluding = World::options(|o| o.exclude = Exclusions::new(&["ex".into()]).unwrap());
        let stats = scan_directory_with(&world.db, &world.root(), &excluding).unwrap();
        assert_eq!((stats.scanned, stats.failed), (scanned, 1 - scanned));
    }
}

/// A file that is no song is not that of a track, also if it is a target next to its folder.
#[test]
fn a_target_that_is_no_song_keeps_no_track() {
    let world = library(&[("a.wav", 3), ("b.wav", 6)]);
    world.rename("b.wav", "b.txt");
    set_mode(&world.at("b.txt"), 0);
    let done = prune_each(&world, &[world.root(), world.at("b.txt")], |_| {});
    let done = done[0].as_ref().unwrap();
    assert_eq!((done.pruned, done.kept, done.failed), (1, 0, 0));
    assert_eq!(stored(&world), titled(&[("a.wav", 3)]));
}
