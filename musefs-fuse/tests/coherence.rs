//! E2E: after a refresh, everything a mount serves matches what a mount made at
//! that moment would serve, or fails.
//!
//! Each run mounts a small library and takes it through random edits, from a seed:
//! retags of the same length and of another, titles that change hands, folders that
//! move, files rewritten in place and replaced, tracks deleted and added. Files and
//! folders are held open throughout, and threads read them while the refresh runs.
//! After each refresh the mount is compared with a second `Musefs` opened on the
//! same store, which has no kernel cache in front of it.
//!
//! What the harness itself touches matters, because the kernel drops or renews what
//! it has cached when it is asked about it:
//!
//! - The refresh is set off by looking up a name that does not exist. Listing a
//!   folder would do it too, and would renew the attributes of every file in it.
//! - Waiting for the refresh goes through the core, never through the mount.
//! - The entry and attribute lifetime is an hour, so that nothing stale is saved by
//!   its running out.
//! - The checks after a refresh run in a random order, since each one can hide what
//!   the next would have found.
//! - The filler tracks are there to make a refresh take long enough for a read to
//!   land in the middle of it.
//!
//! Run with:
//!   cargo test -p musefs-fuse --test coherence -- --ignored --nocapture
//!
//! `MUSEFS_COHERENCE_SEED` runs one seed of your choice in place of the fixed ones,
//! and `MUSEFS_COHERENCE_STEPS` sets how many refreshes a run goes through. A failure
//! prints both.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use musefs_core::{ChecksumTier, Musefs, ScanOptions, revalidate_with, scan_directory_with};
use musefs_db::{Db, Tag};
use musefs_fuse::FuseConfig;

mod common;
use common::{config, make_flac};

/// Seeds every run goes through, and for how many steps. One that has found a bug stays
/// here, with enough steps to get to it.
const SEEDS: &[(u64, usize)] = &[(1, STEPS), (2, STEPS), (3, STEPS)];
const STEPS: usize = 20;

/// Tracks with enough audio to leave pages, and read-ahead, on either side of a read.
const TRACKS: usize = 8;
const AUDIO_LEN: usize = 400 * 1024;
/// Tracks that only make a refresh longer.
const FILLERS: usize = 400;

/// SplitMix64: a seed is all there is to a run, so nothing else may decide it.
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

    fn pick<'a, T>(&mut self, of: &'a [T]) -> &'a T {
        &of[self.below(of.len())]
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn shuffle<T>(&mut self, of: &mut [T]) {
        for i in (1..of.len()).rev() {
            of.swap(i, self.below(i + 1));
        }
    }
}

/// How one run is mounted.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an option of its own, and any two go together"
)]
struct Setup {
    keep_cache: bool,
    /// Names fold, and every refresh rebuilds the whole tree.
    case_insensitive: bool,
    /// Every refresh finds that the change log no longer reaches back far enough.
    lose_the_log: bool,
    /// A track without an artist is left out (`skip_on_missing`), and the edits take
    /// artists away and give them back.
    hide: bool,
    /// Worker threads; 0 is the default, two per CPU.
    workers: usize,
}

/// Audio that says whose it is, which writing of it, and where in the file.
fn audio(owner: usize, writing: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(AUDIO_LEN);
    let mut at = 0u64;
    while out.len() < AUDIO_LEN {
        out.extend_from_slice(&u32::try_from(owner).unwrap().to_be_bytes());
        out.extend_from_slice(&writing.to_be_bytes());
        out.extend_from_slice(&at.to_be_bytes());
        at += 1;
    }
    out
}

fn flac(owner: usize, writing: u32) -> Vec<u8> {
    make_flac(&["TITLE=scanned"], &audio(owner, writing))
}

/// A track with real audio, as the edits have left it.
struct Track {
    id: i64,
    owner: usize,
    file: PathBuf,
    writing: u32,
    artist: String,
    title: String,
    album: String,
    /// It has no artist tag, for now.
    hidden: bool,
}

struct HeldFile {
    file: File,
    id: i64,
    opened_as: String,
    /// The backing file was replaced or the track deleted since, so a read may fail.
    /// It still may not return anything but the right bytes.
    may_fail: bool,
}

struct HeldDir {
    dir: rustix::fs::Dir,
    path: String,
}

/// What a mount made now would serve.
struct Truth {
    core: Musefs,
    /// The same with nothing left out, for the files of hidden tracks that are open.
    unhidden: Musefs,
    files: BTreeMap<String, u64>,
    dirs: BTreeMap<String, BTreeSet<String>>,
}

impl Truth {
    fn of(db_path: &Path, setup: Setup) -> Truth {
        let open = |setup| Musefs::open(Db::open(db_path).unwrap(), mount_config(setup)).unwrap();
        let core = open(setup);
        let unhidden = open(Setup {
            hide: false,
            ..setup
        });
        let (mut files, mut dirs) = (BTreeMap::new(), BTreeMap::new());
        let mut todo = vec![(String::new(), musefs_core::VirtualTree::ROOT)];
        while let Some((path, ino)) = todo.pop() {
            let mut names = BTreeSet::new();
            for (name, child, is_dir) in core.readdir(ino).unwrap() {
                let full = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}/{name}")
                };
                names.insert(name);
                if is_dir {
                    todo.push((full, child));
                } else {
                    files.insert(full, child);
                }
            }
            dirs.insert(path, names);
        }
        Truth {
            core,
            unhidden,
            files,
            dirs,
        }
    }

    fn bytes(&self, ino: u64) -> Result<Vec<u8>, String> {
        bytes_of(&self.core, ino)
    }

    /// What a file that is open on the track serves, hidden or not.
    fn track(&self, id: i64) -> Result<Vec<u8>, String> {
        let ino = (self.unhidden.lookup_track_inode_for_test(id)).ok_or("the track is gone")?;
        bytes_of(&self.unhidden, ino)
    }
}

fn bytes_of(core: &Musefs, ino: u64) -> Result<Vec<u8>, String> {
    let size = core.getattr(ino).map_err(|e| e.to_string())?.size;
    core.read(ino, None, 0, size).map_err(|e| e.to_string())
}

fn mount_config(setup: Setup) -> musefs_core::MountConfig {
    let mut cfg = config();
    cfg.case_insensitive = setup.case_insensitive;
    cfg.skip_on_missing = setup.hide;
    cfg
}

fn read_all(file: &File) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read_at(&mut buf, out.len() as u64)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Where two byte strings part, for a failure message.
fn difference(got: &[u8], want: &[u8]) -> String {
    let at = got.iter().zip(want).position(|(a, b)| a != b);
    match at {
        Some(at) => format!(
            "differs from byte {at} on: {:02x?} where {:02x?} was due",
            &got[at..got.len().min(at + 8)],
            &want[at..want.len().min(at + 8)]
        ),
        None => format!("{} bytes where {} were due", got.len(), want.len()),
    }
}

/// `path` in the other case, which a folding mount finds as well.
fn other_case(path: &str) -> String {
    path.chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

struct World {
    setup: Setup,
    rng: Rng,
    library: PathBuf,
    db_path: PathBuf,
    db: Db,
    core: Arc<Musefs>,
    mount: PathBuf,
    tracks: Vec<Track>,
    fillers: Vec<i64>,
    next_owner: usize,
    unique: usize,
    held: Vec<HeldFile>,
    held_dirs: Vec<HeldDir>,
    /// Every path the mount has shown so far.
    seen: BTreeSet<String>,
    history: String,
    // The mount goes before the folders it is on and reads from.
    _session: fuser::BackgroundSession,
    _home: tempfile::TempDir,
}

fn full() -> ScanOptions {
    let mut opts = ScanOptions::default();
    opts.checksum = ChecksumTier::Full;
    opts
}

impl World {
    fn new(setup: Setup, seed: u64) -> World {
        let home = tempfile::tempdir().unwrap();
        let library = home.path().canonicalize().unwrap().join("library");
        let mount = home.path().join("mount");
        std::fs::create_dir(&library).unwrap();
        std::fs::create_dir(&mount).unwrap();
        for owner in 0..TRACKS {
            std::fs::write(library.join(format!("t{owner}.flac")), flac(owner, 0)).unwrap();
        }
        for n in 0..FILLERS {
            let bytes = make_flac(&["TITLE=filler"], &u32::try_from(n).unwrap().to_be_bytes());
            std::fs::write(library.join(format!("filler{n}.flac")), bytes).unwrap();
        }
        let db_path = home.path().join("m.db");
        let db = Db::open(&db_path).unwrap();
        // One by one, so that the ids are the same on every run.
        for owner in 0..TRACKS {
            scan_directory_with(&db, &library.join(format!("t{owner}.flac")), &full()).unwrap();
        }
        scan_directory_with(&db, &library, &full()).unwrap();

        let mut world_tracks = Vec::new();
        for owner in 0..TRACKS {
            let file = library.join(format!("t{owner}.flac"));
            let id = db.get_track_by_path(&file).unwrap().unwrap().id;
            world_tracks.push(Track {
                id,
                owner,
                file,
                writing: 0,
                artist: format!("Artist {}", owner % 3),
                title: format!("Title {owner}"),
                album: "Album 0000".into(),
                hidden: false,
            });
        }
        let fillers: Vec<i64> = (0..FILLERS)
            .map(|n| {
                let file = library.join(format!("filler{n}.flac"));
                db.get_track_by_path(&file).unwrap().unwrap().id
            })
            .collect();
        for t in &world_tracks {
            write_tags(&db, t);
        }
        tag_fillers(&db, &fillers, 0);

        let core =
            Arc::new(Musefs::open(Db::open(&db_path).unwrap(), mount_config(setup)).unwrap());
        let mut cfg = FuseConfig::default();
        cfg.keep_cache = setup.keep_cache;
        cfg.workers = setup.workers;
        cfg.ttl = Duration::from_secs(3600);
        let session =
            musefs_fuse::spawn_shared(Arc::clone(&core), &mount, "musefs-coherence", cfg).unwrap();
        World {
            setup,
            rng: Rng(seed),
            library,
            db_path,
            db,
            core,
            mount,
            tracks: world_tracks,
            fillers,
            next_owner: TRACKS,
            unique: 0,
            held: Vec::new(),
            held_dirs: Vec::new(),
            seen: BTreeSet::new(),
            history: String::new(),
            _session: session,
            _home: home,
        }
    }

    fn note(&mut self, what: &str) {
        let _ = writeln!(self.history, "  {what}");
    }

    fn fresh(&mut self, what: &str) -> String {
        self.unique += 1;
        format!("{what} {:04}", self.unique)
    }

    /// One random edit, committed.
    fn edit(&mut self) {
        let n = self.rng.below(self.tracks.len());
        let label = format!("track {} ({})", self.tracks[n].id, self.tracks[n].title);
        let kinds = if self.setup.hide { 19 } else { 13 };
        match self.rng.below(kinds) {
            0 | 1 => {
                self.note(&format!("{label}: new album, same length"));
                self.tracks[n].album = self.fresh("Album");
            }
            2 => {
                self.note(&format!("{label}: new album, other length"));
                let pad = "x".repeat(1 + self.rng.below(9000));
                self.tracks[n].album = self.fresh("Album") + &pad;
            }
            3 => {
                self.note(&format!("{label}: new title"));
                self.tracks[n].title = self.fresh("Title");
            }
            4 | 5 => {
                let m = self.rng.below(self.tracks.len());
                self.note(&format!("{label}: trades names with {}", self.tracks[m].id));
                let (artist, title) = (self.tracks[m].artist.clone(), self.tracks[m].title.clone());
                let old = std::mem::replace(&mut self.tracks[n].title, title);
                self.tracks[m].title = old;
                let old = std::mem::replace(&mut self.tracks[n].artist, artist);
                self.tracks[m].artist = old;
                write_tags(&self.db, &self.tracks[m]);
            }
            6 => {
                let m = self.rng.below(self.tracks.len());
                self.note(&format!("{label}: takes the name of {}", self.tracks[m].id));
                let title = self.tracks[m].title.clone();
                self.tracks[n].title = title;
                let artist = self.tracks[m].artist.clone();
                self.tracks[n].artist = artist;
            }
            7 => {
                self.note(&format!("{label}: new artist"));
                self.tracks[n].artist = self.fresh("Artist");
            }
            8 => {
                let m = self.rng.below(self.tracks.len());
                self.note(&format!(
                    "{label}: the artist of {}, in the other case",
                    self.tracks[m].id
                ));
                self.tracks[n].artist = other_case(&self.tracks[m].artist);
            }
            9 => return self.rewrite_in_place(n, &label),
            10 => return self.rewrite_between_the_samples(n, &label),
            11 => return self.replace_file(n, &label),
            12 => return self.delete_and_add(n, &label),
            13 | 14 => {
                // One that is hidden and open, if there is one: nothing but its inode is
                // left to report it by.
                let open = |t: &Track| t.hidden && self.held.iter().any(|h| h.id == t.id);
                let n = self.tracks.iter().position(open).unwrap_or(n);
                let label = format!("track {} ({})", self.tracks[n].id, self.tracks[n].title);
                return self.delete_and_add(n, &label);
            }
            _ => {
                // Some stay, so that there is something to open.
                let shown = self.tracks.iter().filter(|t| !t.hidden).count();
                let hidden = !self.tracks[n].hidden && shown > 2;
                self.note(&format!("{label}: hidden: {hidden}"));
                self.tracks[n].hidden = hidden;
            }
        }
        write_tags(&self.db, &self.tracks[n]);
    }

    fn revalidate(&self) {
        revalidate_with(&self.db, &self.library, &full()).unwrap();
    }

    fn rewrite_in_place(&mut self, n: usize, label: &str) {
        self.note(&format!("{label}: rewritten in place"));
        let t = &mut self.tracks[n];
        t.writing += 1;
        let bytes = flac(t.owner, t.writing);
        let file = File::options().write(true).open(&t.file).unwrap();
        file.write_all_at(&bytes, 0).unwrap();
        self.revalidate();
    }

    /// Bytes no fingerprint looks at, with the old mtime put back: only the full hash
    /// can tell.
    fn rewrite_between_the_samples(&mut self, n: usize, label: &str) {
        self.note(&format!("{label}: rewritten between the samples"));
        let tag = self.rng.next().to_be_bytes();
        let t = &self.tracks[n];
        let file = File::options()
            .read(true)
            .write(true)
            .open(&t.file)
            .unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        file.write_all_at(&tag, (AUDIO_LEN / 4) as u64).unwrap();
        file.set_modified(mtime).unwrap();
        self.revalidate();
    }

    fn replace_file(&mut self, n: usize, label: &str) {
        self.note(&format!("{label}: replaced by another file"));
        let t = &mut self.tracks[n];
        t.writing += 1;
        let beside = t.file.with_extension("new");
        std::fs::write(&beside, flac(t.owner, t.writing)).unwrap();
        std::fs::rename(&beside, &t.file).unwrap();
        let id = t.id;
        self.revalidate();
        self.allow_failure(id);
    }

    fn delete_and_add(&mut self, n: usize, label: &str) {
        self.note(&format!("{label}: deleted, and another track added"));
        let gone = self.tracks[n].id;
        std::fs::remove_file(&self.tracks[n].file).unwrap();
        self.db.delete_track(gone).unwrap();
        self.allow_failure(gone);
        let owner = self.next_owner;
        self.next_owner += 1;
        let file = self.library.join(format!("t{owner}.flac"));
        std::fs::write(&file, flac(owner, 0)).unwrap();
        scan_directory_with(&self.db, &self.library, &full()).unwrap();
        let t = &mut self.tracks[n];
        t.id = self.db.get_track_by_path(&file).unwrap().unwrap().id;
        t.owner = owner;
        t.file = file;
        t.writing = 0;
        t.hidden = false;
        // Half the time under the name of the one that went.
        if self.rng.one_in(2) {
            self.tracks[n].title = self.fresh("Title");
        }
        write_tags(&self.db, &self.tracks[n]);
    }

    fn allow_failure(&mut self, id: i64) {
        for held in self.held.iter_mut().filter(|h| h.id == id) {
            held.may_fail = true;
        }
    }

    /// Commit some edits and see the refresh through, with readers running all along.
    fn change_and_refresh(&mut self, step: usize) {
        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for held in &self.held {
            let file = held.file.try_clone().unwrap();
            let stop = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                // The header, and audio before and after the middle.
                let at = [0, AUDIO_LEN as u64 / 4, AUDIO_LEN as u64 * 3 / 4];
                for n in (0..3).cycle() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = file.read_at(&mut buf, at[n]);
                }
            }));
        }
        // Opens race the refresh too, on names that may be about to change hands. Not
        // always, since every lookup is also what sets a refresh off.
        if self.rng.one_in(2) {
            let paths: Vec<PathBuf> = (self.tracks.iter())
                .map(|t| self.mount.join(format!("{}/{}.flac", t.artist, t.title)))
                .collect();
            let stop = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                for path in paths.iter().cycle() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(file) = File::open(path) {
                        let _ = file.read_at(&mut buf, 0);
                        let _ = file.read_at(&mut buf, AUDIO_LEN as u64 / 4);
                    }
                }
            }));
        }

        for _ in 0..=self.rng.below(3) {
            self.edit();
        }
        // The last edit of the step, so the refresh that shows it shows them all.
        tag_fillers(&self.db, &self.fillers, step + 1);
        let rebuilds = self.core.gap_fallbacks_for_test();
        if self.setup.lose_the_log {
            // After the edits, so that the log is empty at the end of every step, and the
            // refresh that finds it so comes on top of any that a reader set off before.
            self.db.delete_changelog_through_for_test(i64::MAX).unwrap();
        }
        self.await_refresh(step + 1, rebuilds);
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
    }

    /// Wait until a refresh has shown `mark`, and, if the log is lost, until one has had
    /// to rebuild the tree for it, which `rebuilds` have before.
    fn await_refresh(&self, mark: usize, rebuilds: u64) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let shown = || {
            let dir = self.core.lookup(musefs_core::VirtualTree::ROOT, "Filler")?;
            self.core.lookup(dir, &format!("mark {mark}.flac"))
        };
        loop {
            // In this order: once the mark is there, a refresh that is still under way is
            // the one that put it there, or a later one.
            let rebuilt = !self.setup.lose_the_log || self.core.gap_fallbacks_for_test() > rebuilds;
            if rebuilt && shown().is_some() && !self.core.refresh_in_progress_for_test() {
                return;
            }
            assert!(Instant::now() < deadline, "the refresh never came");
            let _ = std::fs::metadata(self.mount.join("no such name"));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn check(&mut self) -> Result<(), String> {
        let truth = Truth::of(&self.db_path, self.setup);
        let mut order = [0, 1, 2, 3, 4];
        self.rng.shuffle(&mut order);
        self.note(&format!("checks in the order {order:?}"));
        for what in order {
            match what {
                0 => self.check_held_files(&truth)?,
                1 => self.check_files(&truth)?,
                2 => self.check_gone(&truth)?,
                3 => self.check_dirs(&truth)?,
                _ => self.reread_held_dirs(),
            }
        }
        self.seen.extend(truth.files.keys().cloned());
        self.seen.extend(truth.dirs.keys().cloned());
        self.seen.remove("");
        self.reopen_some(&truth);
        Ok(())
    }

    fn check_held_files(&mut self, truth: &Truth) -> Result<(), String> {
        for held in &self.held {
            let who = format!(
                "the handle on track {}, opened as {}",
                held.id, held.opened_as
            );
            let want = truth.track(held.id);
            let at = self.rng.next() % (AUDIO_LEN as u64);
            let mut part = vec![0u8; 5000];
            let first = held.file.read_at(&mut part, at).map(|n| part[..n].to_vec());
            // Each by itself: whatever a read returns must be right, also when another fails.
            for (from, whole, got) in [(at, false, first), (0, true, read_all(&held.file))] {
                match (&want, got) {
                    (Ok(want), Ok(got)) => {
                        let from = usize::try_from(from).unwrap();
                        if got.is_empty() && from < want.len() {
                            return Err(format!("{who}, at {from}: nothing, before the end"));
                        }
                        let to = if whole {
                            want.len()
                        } else {
                            want.len().min(from + got.len())
                        };
                        let due = &want[from..to];
                        if got != due {
                            return Err(format!("{who}, at {from}: {}", difference(&got, due)));
                        }
                    }
                    (Ok(_), Err(_)) if held.may_fail => {}
                    (Ok(_), Err(e)) => return Err(format!("{who}, at {from}: {e}")),
                    (Err(_), Ok(got)) if !got.is_empty() => {
                        return Err(format!("{who}: still served, though the track is gone"));
                    }
                    (Err(_), _) => {}
                }
            }
            if let Ok(want) = &want {
                let size = held
                    .file
                    .metadata()
                    .map_err(|e| format!("{who}: {e}"))?
                    .len();
                if size != want.len() as u64 {
                    return Err(format!("{who}: size {size}, not {}", want.len()));
                }
            }
        }
        Ok(())
    }

    fn check_files(&mut self, truth: &Truth) -> Result<(), String> {
        let mut files: Vec<(&String, &u64)> = truth
            .files
            .iter()
            .filter(|(path, _)| !path.starts_with("Filler/"))
            .collect();
        self.rng.shuffle(&mut files);
        for (path, &ino) in files {
            let want = truth.bytes(ino)?;
            let mut names = vec![path.clone()];
            if self.setup.case_insensitive {
                names.push(other_case(path));
                self.rng.shuffle(&mut names);
            }
            for name in names {
                let at = self.mount.join(&name);
                let meta = std::fs::metadata(&at).map_err(|e| format!("{name}: {e}"))?;
                let read = || File::open(&at).and_then(|f| read_all(&f));
                let mut got = read();
                // On FreeBSD a process that has the file open gets that same handle
                // again, which must fail if the backing file was replaced. It has to be
                // over once the old handle is closed.
                if cfg!(target_os = "freebsd") && got.is_err() {
                    let of_it = |held: &HeldFile| {
                        held.may_fail
                            && truth.core.lookup_track_inode_for_test(held.id) == Some(ino)
                    };
                    if self.held.iter().any(of_it) {
                        self.held.retain(|held| !of_it(held));
                        got = read();
                    }
                }
                let got = got.map_err(|e| format!("{name}: {e}"))?;
                if got != want {
                    return Err(format!("{name}: {}", difference(&got, &want)));
                }
                if meta.len() != want.len() as u64 {
                    return Err(format!("{name}: size {}, not {}", meta.len(), want.len()));
                }
                let mtime = truth.core.getattr(ino).unwrap().mtime.unwrap();
                if (meta.mtime(), meta.mtime_nsec()) != (mtime.secs, i64::from(mtime.nanos())) {
                    return Err(format!(
                        "{name}: mtime {}.{:09}, not {}.{:09}",
                        meta.mtime(),
                        meta.mtime_nsec(),
                        mtime.secs,
                        mtime.nanos()
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_gone(&mut self, truth: &Truth) -> Result<(), String> {
        let there = |name: &str| {
            let same = |other: &String| {
                other == name || (self.setup.case_insensitive && other.eq_ignore_ascii_case(name))
            };
            truth.files.keys().any(same) || truth.dirs.keys().any(same)
        };
        for path in &self.seen {
            for name in [path.clone(), other_case(path)] {
                if there(&name) {
                    continue;
                }
                match std::fs::symlink_metadata(self.mount.join(&name)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("{name}, which is gone: {e}")),
                    Ok(_) => return Err(format!("{name} is gone, and is still there")),
                }
            }
        }
        Ok(())
    }

    fn check_dirs(&self, truth: &Truth) -> Result<(), String> {
        for (path, want) in &truth.dirs {
            let got: BTreeSet<String> = std::fs::read_dir(self.mount.join(path))
                .map_err(|e| format!("listing {path:?}: {e}"))?
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            if got != *want {
                return Err(format!("listing {path:?}: {got:?}, not {want:?}"));
            }
        }
        Ok(())
    }

    /// Read the listings of folders opened before the refresh. They may be old, and
    /// must not make anything else so.
    fn reread_held_dirs(&mut self) {
        for held in &mut self.held_dirs {
            held.dir.rewind();
            let names = std::iter::from_fn(|| held.dir.read()).count();
            assert!(names > 0, "{:?} listed nothing at all", held.path);
        }
    }

    /// Let go of some handles and take others.
    fn reopen_some(&mut self, truth: &Truth) {
        for n in (0..self.held.len()).rev() {
            if self.held[n].may_fail || self.rng.one_in(4) {
                self.held.swap_remove(n);
            }
        }
        let by_ino: BTreeMap<u64, i64> = (self.tracks.iter())
            .filter_map(|t| Some((truth.core.lookup_track_inode_for_test(t.id)?, t.id)))
            .collect();
        let files: Vec<(&String, i64)> = (truth.files.iter())
            .filter_map(|(path, ino)| Some((path, *by_ino.get(ino)?)))
            .collect();
        while self.held.len() < 5 {
            let (path, id) = *self.rng.pick(&files);
            self.held.push(HeldFile {
                file: File::open(self.mount.join(path)).unwrap(),
                id,
                opened_as: path.clone(),
                may_fail: false,
            });
        }
        for n in (0..self.held_dirs.len()).rev() {
            if self.rng.one_in(3) {
                self.held_dirs.swap_remove(n);
            }
        }
        let dirs: Vec<&String> = truth.dirs.keys().filter(|d| *d != "Filler").collect();
        while self.held_dirs.len() < 4 {
            // The root as often as not: its entries are the folders that come and go.
            let path = if self.rng.one_in(2) {
                String::new()
            } else {
                (*self.rng.pick(&dirs)).clone()
            };
            let dir = File::open(self.mount.join(&path)).unwrap();
            self.held_dirs.push(HeldDir {
                dir: rustix::fs::Dir::new(dir).unwrap(),
                path,
            });
        }
    }

    /// A change of permissions, as removing a hard link does: ctime moves, and nothing
    /// that is served does.
    fn move_a_ctime(&mut self) {
        let n = self.rng.below(self.tracks.len());
        let mode = if self.rng.one_in(2) { 0o600 } else { 0o644 };
        let file = &self.tracks[n].file;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
        self.note(&format!("track {}: mode {mode:o}", self.tracks[n].id));
    }
}

fn write_tags(db: &Db, t: &Track) {
    let mut tags = vec![
        Tag::new("title", &t.title, 0),
        Tag::new("album", &t.album, 0),
    ];
    if !t.hidden {
        tags.push(Tag::new("artist", &t.artist, 0));
    }
    db.replace_tags(t.id, &tags).unwrap();
}

/// Retag every filler, and the first of them with a name to wait for, in one commit.
fn tag_fillers(db: &Db, fillers: &[i64], mark: usize) {
    let mut w = db.bulk_writer().unwrap();
    for (n, &id) in fillers.iter().enumerate() {
        let title = if n == 0 {
            format!("mark {mark}")
        } else {
            format!("filler {n}")
        };
        let tags = [
            Tag::new("artist", "Filler", 0),
            Tag::new("title", &title, 0),
            Tag::new("album", &format!("Album {mark}"), 0),
        ];
        w.replace_tags(id, &tags).unwrap();
    }
    w.commit().unwrap();
}

fn run(setup: Setup) {
    let steps = std::env::var("MUSEFS_COHERENCE_STEPS")
        .map(|s| s.parse().expect("MUSEFS_COHERENCE_STEPS: a number"));
    let chosen = std::env::var("MUSEFS_COHERENCE_SEED")
        .map(|s| s.parse().expect("MUSEFS_COHERENCE_SEED: a number"));
    let seeds = chosen.map_or_else(|_| SEEDS.to_vec(), |seed| vec![(seed, STEPS)]);
    let mut failures = Vec::new();
    for (seed, its_steps) in seeds {
        let steps = steps.clone().unwrap_or(its_steps);
        let mut world = World::new(setup, seed);
        world.check().expect("the mount as it starts out");
        for step in 0..steps {
            world.history.clear();
            world.change_and_refresh(step);
            if world.rng.one_in(3) {
                world.move_a_ctime();
            }
            if let Err(what) = world.check() {
                failures.push(format!(
                    "MUSEFS_COHERENCE_SEED={seed}, step {step} of {steps}:\n{what}\n\
                     after\n{}",
                    world.history
                ));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{setup:?}\n\n{}", failures.join("\n"));
}

/// `--keep-cache` as it is by default, since on FreeBSD the promise does not hold with it.
const SETUP: Setup = Setup {
    keep_cache: musefs_fuse::KEEP_CACHE_DEFAULT,
    case_insensitive: false,
    lose_the_log: false,
    hide: false,
    workers: 0,
};

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind() {
    run(SETUP);
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind_without_keep_cache() {
    run(Setup {
        keep_cache: false,
        ..SETUP
    });
}

/// One worker, so that every request waits for the one before it.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind_on_one_worker() {
    run(Setup {
        workers: 1,
        ..SETUP
    });
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind_when_names_fold() {
    run(Setup {
        case_insensitive: true,
        ..SETUP
    });
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind_when_the_change_log_ran_out() {
    run(Setup {
        lose_the_log: true,
        ..SETUP
    });
}

#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind_when_tracks_are_hidden() {
    run(Setup {
        hide: true,
        ..SETUP
    });
}

/// The same with every refresh a full rebuild, which finds what changed another way.
#[test]
#[ignore = "requires /dev/fuse; run with: cargo test -p musefs-fuse -- --ignored"]
fn a_refresh_leaves_nothing_old_behind_when_tracks_are_hidden_and_the_log_ran_out() {
    run(Setup {
        hide: true,
        lose_the_log: true,
        ..SETUP
    });
}
