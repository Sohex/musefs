//! Whose file is whose, once files have been renamed (#889, #890, #893).
//!
//! A track goes with what is in its file, not with the name. So a file with the fingerprint
//! of a track other than the one at its path is that track's, if its own path has another
//! file by now, or none. What is found is settled for all of them together, before any is
//! written: one that moves can need the name of another that moves too.
//!
//! Where that is not clear, the tracks stay as they are, and the mount goes on refusing the
//! files, since they are not the ones that it has the sizes and times of.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use musefs_db::{ChecksumWrite, Db, Track};

use super::{
    ChecksumTier, Failure, FolderState, InodeKeeping, MatchStrictness, ProbeOutcome, ScanOptions,
    Unit, effective_jobs, hash_confirm, is_gone, is_supported_audio, linked_folder,
    probe_file_caught, refresh_structural_into, still_as_probed,
};
use crate::error::Result;
use crate::freshness::BackingStamp;

/// What a file is, as far as it takes to tell whose.
#[derive(Debug, Clone)]
pub(super) struct Found {
    pub(super) path: PathBuf,
    pub(super) stamp: BackingStamp,
    fingerprint: Option<String>,
    content_hash: Option<String>,
}

impl Found {
    fn of(unit: Unit) -> Found {
        Found {
            path: unit.abs_path,
            stamp: unit.stamp,
            fingerprint: unit.fingerprint,
            content_hash: unit.content_hash,
        }
    }
}

/// The files that a pipeline does not write, for [`Search`] to say first whose they are.
pub(super) struct Aside<'a> {
    when: &'a dyn Fn(&Unit) -> Result<bool>,
    pub(super) found: Vec<Found>,
    /// The files that it could not read. What is in them is not known, so each can be that
    /// of any track.
    pub(super) unread: Arc<Mutex<Vec<PathBuf>>>,
}

impl<'a> Aside<'a> {
    pub(super) fn new(when: &'a dyn Fn(&Unit) -> Result<bool>) -> Self {
        Aside {
            when,
            found: Vec::new(),
            unread: Arc::default(),
        }
    }

    pub(super) fn wants(&self, unit: &Unit) -> Result<bool> {
        (self.when)(unit)
    }

    pub(super) fn take(&mut self, unit: Unit) {
        self.found.push(Found::of(unit));
    }
}

/// Whether the file at the path of `track` is there and not the one that was read, by what
/// a look at it says. One that a link leads to from a folder above is not at that path: it
/// says nothing of the one that was.
pub(super) fn is_replaced(track: &Track) -> bool {
    std::fs::symlink_metadata(&track.backing_path).is_ok_and(|meta| {
        meta.is_file()
            && !BackingStamp::from_track(track).matches_live(&BackingStamp::from_metadata(&meta))
    }) && !is_behind_link(&track.backing_path)
}

/// Whether this is the very file that `track` had, which a rename leaves as it is. It tells
/// two files with the same bytes apart, where the filesystem keeps inode numbers. The time is
/// not asked for: another file gets the number only once this one is gone, and with the same
/// bytes it is as good.
pub(super) fn is_same_file(track: &Track, has: BackingStamp) -> bool {
    let had = identity(BackingStamp::from_track(track));
    had.is_some() && had == identity(has)
}

/// Whether the file at the path of `track` is the one that it had, by a look at it alone.
fn is_in_its_place(track: &Track, has: BackingStamp) -> bool {
    let had = BackingStamp::from_track(track);
    (had.size, had.mtime_ns) == (has.size, has.mtime_ns)
        && (had.ino.is_none() || had.ino == has.ino)
}

fn is_behind_link(path: &Path) -> bool {
    linked_folder(path, &mut HashMap::new()).is_some()
}

/// The files, each with what a look at it says, that are not known to be those of their tracks.
pub(super) fn with_stamps(paths: Vec<PathBuf>) -> impl Iterator<Item = (PathBuf, BackingStamp)> {
    paths.into_iter().filter_map(|path| {
        let stamp = BackingStamp::from_metadata(&std::fs::metadata(&path).ok()?);
        Some((path, stamp))
    })
}

/// Where the file of a track is, as far as its own path says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    /// Not there: nothing is, or another file.
    Elsewhere,
    Home,
    /// Not to be told, or not to be asked.
    Unsure,
}

/// A track that goes to another path.
#[derive(Debug)]
pub(super) struct Move {
    pub(super) track: Track,
    /// The file that is at its old path now, if there is one.
    left_behind: Option<BackingStamp>,
    pub(super) to: Found,
    /// The full hash of the file, if it took that to tell.
    content_hash: Option<String>,
}

/// Moves that can only be made together, since each but the last is to the path of the next.
#[derive(Debug)]
pub(super) struct Chain {
    pub(super) moves: Vec<Move>,
    /// The track that has the path of the last one, if none of these does. Its file is gone,
    /// and a prune deletes it.
    pub(super) displaced: Option<Track>,
}

/// What a [`Search`] came to.
#[derive(Default)]
pub(super) struct Plan {
    pub(super) chains: Vec<Chain>,
    /// The paths with a track that stays as it is, and why.
    pub(super) left: BTreeMap<PathBuf, String>,
    /// The tracks that a file somewhere else may be of, and where.
    pub(super) unsure: HashMap<i64, PathBuf>,
    /// The paths whose tracks go elsewhere, and that have a file no track goes to.
    pub(super) freed: Vec<PathBuf>,
    /// The paths without a track, or whose own goes elsewhere, that have a file which can be that of several tracks.
    pub(super) undecided: BTreeMap<PathBuf, String>,
    /// The tracks whose file is known to be at another path, that they cannot go to.
    pub(super) held: HashMap<i64, PathBuf>,
    /// Files that could not be read.
    pub(super) unreadable: Vec<(PathBuf, BackingStamp)>,
}

fn look_at(path: &Path, window: usize, inodes: &InodeKeeping) -> Option<Found> {
    // The full hash is only read of one that it takes to tell.
    match probe_file_caught(path, window, ChecksumTier::Fingerprint, inodes) {
        Ok(ProbeOutcome::Probed(_, stamp, checksums)) => Some(Found {
            path: path.to_path_buf(),
            stamp,
            fingerprint: checksums.fingerprint,
            content_hash: checksums.content_hash,
        }),
        // That was read, and is no file that a track can have had.
        Ok(ProbeOutcome::Failed(Failure {
            refusal: Some(_),
            stamp: Some(stamp),
            ..
        })) => Some(Found {
            path: path.to_path_buf(),
            stamp,
            fingerprint: None,
            content_hash: None,
        }),
        _ => None,
    }
}

/// Whether a prune deletes a track whose file is not found, if another one's has its name.
type MayGo<'a, M> = dyn FnMut(&Search<'_, M>, &Track) -> Result<bool> + 'a;

/// The files with the same bytes, by their fingerprint, and the tracks that had such a file.
#[derive(Default)]
struct Group {
    tracks: Vec<(Track, At)>,
    /// Those of `tracks` that an earlier pass of the same command has deleted or given another
    /// file. What was unclear with them is not clear for that.
    seen_to: HashSet<i64>,
    /// None that is at home, by all that is known.
    files: Vec<PathBuf>,
}

/// The files of one size that could not be read.
#[derive(Default)]
struct Unread {
    by_inode: HashMap<Identity, PathBuf>,
    /// Whether there are some without an inode number to go by.
    any_without: bool,
}

/// What [`is_same_file`] goes by.
pub(super) type Identity = (u64, u64);

pub(super) fn identity(stamp: BackingStamp) -> Option<Identity> {
    Some((stamp.ino?, stamp.size))
}

/// A path and what it has, or `None` if that is not to be told.
type Looked = (PathBuf, Option<Found>);

/// The files that [`Search`] has looked at, for the other passes of the same command.
pub(super) type Looks = Mutex<HashMap<PathBuf, Found>>;

/// The files of one size in all targets of a command.
#[derive(Debug, Default)]
pub(super) struct OfSize {
    /// Those that can be without a track, or not the one that theirs had. One that proves to
    /// be its track's own is taken out.
    pub(super) files: Vec<(PathBuf, BackingStamp)>,
    /// What they are, once that has been asked.
    looked: Option<Arc<ByFingerprint>>,
}

/// The files of [`OfSize`] by their fingerprint, and those that could not be read.
#[derive(Debug, Default)]
struct ByFingerprint {
    files: HashMap<String, Vec<(PathBuf, BackingStamp)>>,
    unread: Vec<(PathBuf, BackingStamp)>,
}

pub(super) type BySize = Mutex<HashMap<u64, OfSize>>;

/// The files that a pass does not read anyway, and that a track can have gone to: those
/// without a track, and in other targets those that have changed as well.
pub(super) struct Loose<'a, M> {
    pub(super) db: &'a Db<M>,
    pub(super) root: &'a Path,
    /// Those that this pass has come to, by their size.
    pub(super) here: HashMap<u64, BTreeSet<PathBuf>>,
    pub(super) others: Option<&'a BySize>,
    /// Whether a preview has settled what a path has.
    pub(super) is_settled: &'a dyn Fn(&Path) -> bool,
    /// Whether a preview has moved or deleted a track.
    pub(super) is_past: &'a dyn Fn(&Track) -> bool,
    /// The files that a track can have by their inode, for a scan, which passes by those that
    /// it knows.
    pub(super) strays: &'a Strays<'a>,
}

pub(super) type Strays<'a> = dyn Fn(&Track) -> Result<Vec<(PathBuf, BackingStamp)>> + 'a;

impl<M> Loose<'_, M> {
    /// Not those of this pass: its own walk is newer.
    fn is_of_others(&self, path: &Path, size: u64) -> bool {
        !path.starts_with(self.root)
            && !(self.here.get(&size)).is_some_and(|here| here.contains(path))
            && !(self.is_settled)(path)
    }

    fn is_its_own(&self, path: &Path, stamp: &BackingStamp) -> Result<bool> {
        let track = self.db.get_track_by_path(path)?;
        Ok(track.is_some_and(|track| {
            !(self.is_past)(&track) && BackingStamp::from_track(&track).matches_live(stamp)
        }))
    }

    /// One of these that has this size, if there is one.
    pub(super) fn one(
        &self,
        size: u64,
        but_not: &dyn Fn(&PathBuf) -> bool,
    ) -> Result<Option<PathBuf>> {
        let here = self.here.get(&size).into_iter().flatten();
        if let Some(path) = here.into_iter().find(|path| !but_not(path)) {
            return Ok(Some(path.clone()));
        }
        let Some(others) = self.others else {
            return Ok(None);
        };
        let mut others = others.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(all) = others.get_mut(&size) else {
            return Ok(None);
        };
        let mut n = 0;
        while let Some((path, stamp)) = all.files.get(n) {
            if !self.is_of_others(path, size) || but_not(path) {
                n += 1;
            } else if self.is_its_own(path, stamp)? {
                all.files.swap_remove(n);
            } else {
                return Ok(Some(path.clone()));
            }
        }
        Ok(None)
    }

    /// Those of the other targets with this size. `look` is to say what files are.
    fn of_others(
        &self,
        size: u64,
        look: &dyn Fn(&[PathBuf]) -> Vec<Looked>,
    ) -> Result<Option<Arc<ByFingerprint>>> {
        let Some(others) = self.others else {
            return Ok(None);
        };
        let mut others = others.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(all) = others.get_mut(&size) else {
            return Ok(None);
        };
        if let Some(looked) = &all.looked {
            return Ok(Some(Arc::clone(looked)));
        }
        let mut paths = Vec::new();
        for (path, stamp) in &all.files {
            if !self.is_its_own(path, stamp)? {
                paths.push(path.clone());
            }
        }
        let mut by_fingerprint = ByFingerprint::default();
        let mut unread = Vec::new();
        for (path, found) in look(&paths) {
            match found {
                None => unread.push(path),
                Some(Found {
                    fingerprint: Some(fingerprint),
                    stamp,
                    ..
                }) => {
                    let same = by_fingerprint.files.entry(fingerprint).or_default();
                    same.push((path, stamp));
                }
                Some(_) => {}
            }
        }
        by_fingerprint.unread = with_stamps(unread).collect();
        Ok(Some(Arc::clone(
            all.looked.insert(Arc::new(by_fingerprint)),
        )))
    }
}

/// Looks at files until it is known whose each of them is.
pub(super) struct Search<'a, M> {
    db: &'a Db<M>,
    root: &'a Path,
    opts: &'a ScanOptions,
    inodes: &'a InodeKeeping,
    loose: &'a Loose<'a, M>,
    /// The sizes that this was asked for.
    wanted: HashSet<u64>,
    /// What each path has. `None` if that is not to be told.
    looked: HashMap<PathBuf, Option<Found>>,
    /// The paths of `looked` that are not in `own` yet.
    open: Vec<PathBuf>,
    /// The track at each of these paths, if there is one.
    own: BTreeMap<PathBuf, Option<Track>>,
    groups: BTreeMap<String, Group>,
    /// The tracks that may have the file at their path, though it is known as that of another.
    doubtful: HashMap<i64, PathBuf>,
    /// Files that could not be read.
    pub(super) unreadable: Vec<(PathBuf, BackingStamp)>,
}

impl<'a, M> Search<'a, M> {
    pub(super) fn new(
        db: &'a Db<M>,
        root: &'a Path,
        opts: &'a ScanOptions,
        inodes: &'a InodeKeeping,
        loose: &'a Loose<'a, M>,
    ) -> Self {
        Search {
            db,
            root,
            opts,
            inodes,
            loose,
            wanted: HashSet::new(),
            looked: HashMap::new(),
            open: Vec::new(),
            own: BTreeMap::new(),
            groups: BTreeMap::new(),
            doubtful: HashMap::new(),
            unreadable: Vec::new(),
        }
    }

    /// Take in what a pipeline has set aside.
    pub(super) fn begin_with(&mut self, found: Vec<Found>) {
        let mut unread = Vec::new();
        for found in found {
            if found.fingerprint.is_some() {
                self.open.push(found.path.clone());
                self.looked.insert(found.path.clone(), Some(found));
            } else {
                unread.push(found.path);
            }
        }
        self.look(&unread);
    }

    /// Look at the files that one of this size and fingerprint can be, renamed.
    pub(super) fn want(&mut self, size: u64, fingerprint: Option<&str>) -> Result<()> {
        let others = {
            let look = |paths: &[PathBuf]| self.read(paths);
            self.loose.of_others(size, &look)?
        };
        let is_loose = |(path, stamp): &(PathBuf, BackingStamp)| {
            Ok::<_, crate::error::CoreError>(
                self.loose.is_of_others(path, size) && !self.loose.is_its_own(path, stamp)?,
            )
        };
        let (mut paths, mut unread) = (Vec::new(), Vec::new());
        let same = |others: &ByFingerprint| others.files.get(fingerprint?).cloned();
        for file in others.as_deref().and_then(same).unwrap_or_default() {
            if is_loose(&file)? {
                paths.push(file.0);
            }
        }
        if self.wanted.insert(size) {
            for file in others.iter().flat_map(|others| &others.unread) {
                if is_loose(file)? {
                    unread.push(file.clone());
                }
            }
            paths.extend(self.loose.here.get(&size).into_iter().flatten().cloned());
        }
        self.unreadable.extend(unread);
        paths.retain(|path| !self.looked.contains_key(path));
        self.look(&paths);
        Ok(())
    }

    /// Take in files that can be those of tracks by their inode. What is excluded is not read.
    fn look_at_strays(&mut self, strays: Vec<(PathBuf, BackingStamp)>) {
        let (excluded, rest): (Vec<_>, Vec<_>) = strays
            .into_iter()
            .filter(|(path, _)| !self.looked.contains_key(path))
            .partition(|(path, _)| self.opts.exclude.protects(path, self.root));
        self.unreadable.extend(excluded);
        let paths: Vec<PathBuf> = rest.into_iter().map(|(path, _)| path).collect();
        self.look(&paths);
    }

    pub(super) fn look(&mut self, paths: &[PathBuf]) {
        let found = self.read(paths);
        let unread = found.iter().filter(|(_, found)| found.is_none());
        let unread = unread.map(|(path, _)| path.clone()).collect();
        self.unreadable.extend(with_stamps(unread));
        self.open.extend(found.iter().map(|(path, _)| path.clone()));
        self.looked.extend(found);
    }

    /// What each of these is, read several at a time.
    fn read(&self, paths: &[PathBuf]) -> Vec<Looked> {
        let looks = self.opts.targets.looks();
        let known = |path: &PathBuf| {
            let looks = looks?.lock().unwrap_or_else(PoisonError::into_inner);
            let found = looks.get(path)?.clone();
            still_as_probed(path, found.stamp).then_some((path.clone(), Some(found)))
        };
        let mut found: Vec<_> = paths.iter().filter_map(known).collect();
        let done: HashSet<&PathBuf> = found.iter().map(|(path, _)| path).collect();
        let paths: Vec<&PathBuf> = paths.iter().filter(|path| !done.contains(path)).collect();
        let next = AtomicUsize::new(0);
        let jobs = effective_jobs(self.opts.jobs).min(paths.len());
        let (window, inodes) = (self.opts.window, self.inodes);
        let (send, receive) = std::sync::mpsc::channel();
        let one = |send: std::sync::mpsc::Sender<_>| {
            while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                let _ = send.send((PathBuf::clone(path), look_at(path, window, inodes)));
            }
        };
        let new: Vec<_> = std::thread::scope(|scope| {
            for _ in 0..jobs {
                let send = send.clone();
                scope.spawn(|| one(send));
            }
            drop(send);
            receive.iter().inspect(|_| self.opts.looked()).collect()
        });
        if let Some(looks) = looks {
            let new = new
                .iter()
                .filter_map(|(path, found)| Some((path.clone(), found.clone()?)));
            (looks.lock().unwrap_or_else(PoisonError::into_inner)).extend(new);
        }
        found.extend(new);
        found
    }

    fn track_at(&self, path: &Path) -> Result<Option<Track>> {
        let track = self.db.get_track_by_path(path)?;
        Ok(track.filter(|track| !(self.loose.is_past)(track)))
    }

    fn whereabouts(&mut self, track: &Track) -> At {
        let path = &track.backing_path;
        let excluded = self.opts.exclude.protects(path, self.root);
        if !self.looked.contains_key(path) {
            if is_gone(path) {
                return if excluded { At::Unsure } else { At::Elsewhere };
            }
            if !is_replaced(track) {
                // As it was, or out of reach, or something else has its name.
                let there = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file());
                return if there { At::Home } else { At::Unsure };
            }
            // People move a folder to another drive and leave a link, so it may be there.
            if excluded || is_behind_link(path) {
                return At::Unsure;
            }
            self.look(std::slice::from_ref(path));
        }
        match &self.looked[path] {
            Some(found) if found.fingerprint == track.fingerprint => At::Home,
            Some(_) if !excluded => At::Elsewhere,
            _ => At::Unsure,
        }
    }

    /// Find each track that one of the files can be of, and look at what has that one's
    /// path, and so on.
    fn explore(&mut self) -> Result<()> {
        while let Some(path) = self.open.pop() {
            let Some(Some(found)) = self.looked.get(&path) else {
                continue;
            };
            let found = found.clone();
            let Some(fingerprint) = &found.fingerprint else {
                continue;
            };
            if self.own.contains_key(&path) || (self.loose.is_settled)(&path) {
                continue;
            }
            let own = self.track_at(&path)?;
            // One with the same bytes as its own track had can still be another file. If it is
            // not known what bytes that had, there is what a look at the file says.
            let is_own = own.as_ref().is_some_and(|own| match &own.fingerprint {
                Some(had) => {
                    had == fingerprint
                        && (own.backing_ino.is_none() || is_same_file(own, found.stamp))
                }
                None => is_in_its_place(own, found.stamp),
            });
            // Size and time alone are not much to go by, if this is known as the file of another
            // track. The two can have been hard links, or this one is gone.
            let is_doubtful = is_own
                && own.as_ref().is_some_and(|own| {
                    own.backing_ino.is_none()
                        && !BackingStamp::from_track(own).matches_live(&found.stamp)
                })
                && self.is_known_as_that_of_another(fingerprint, found.stamp)?;
            if let Some(own) = own.as_ref().filter(|_| is_doubtful) {
                self.doubtful.insert(own.id, path.clone());
            }
            let is_own = is_own && !is_doubtful;
            if !is_own {
                if let Some(own) = &own {
                    self.want(own.backing_size, own.fingerprint.as_deref())?;
                }
                if !self.groups.contains_key(fingerprint) {
                    let mut group = Group::default();
                    for (track, is_deleted) in self.opts.targets.remembered(fingerprint) {
                        if !is_deleted && self.is_as_it_was(&track)? {
                            continue;
                        }
                        let at = if is_deleted {
                            At::Elsewhere
                        } else {
                            self.whereabouts(&track)
                        };
                        group.seen_to.insert(track.id);
                        group.tracks.push((track, at));
                    }
                    for track in self.db.tracks_by_fingerprint(fingerprint)? {
                        if !(self.loose.is_past)(&track) && !group.seen_to.contains(&track.id) {
                            let at = self.whereabouts(&track);
                            group.tracks.push((track, at));
                        }
                    }
                    // This may be a copy, and the file itself another one.
                    if group.tracks.iter().any(|(_, at)| *at == At::Elsewhere) {
                        self.want(found.stamp.size, Some(fingerprint))?;
                    }
                    let mut had: HashMap<Identity, usize> = HashMap::new();
                    for (track, _) in &group.tracks {
                        if let Some(identity) = identity(BackingStamp::from_track(track)) {
                            *had.entry(identity).or_default() += 1;
                        }
                    }
                    let mut asked = HashSet::new();
                    for (track, at) in &group.tracks {
                        // What is at its path can be the same and still not it.
                        if *at == At::Home && !self.has_another_inode(track) {
                            continue;
                        }
                        // Of hard links it takes all, to know if there is one for each track.
                        let Some(identity) = identity(BackingStamp::from_track(track)) else {
                            continue;
                        };
                        if !asked.insert(identity) {
                            continue;
                        }
                        let is_one_of_several = had[&identity] > 1;
                        if is_one_of_several || !is_same_file(track, found.stamp) {
                            self.look_at_strays((self.loose.strays)(track)?);
                        }
                    }
                    self.groups.insert(fingerprint.clone(), group);
                }
                let group = self.groups.get_mut(fingerprint).expect("it was just made");
                group.files.push(path.clone());
            }
            self.own.insert(path, own);
        }
        Ok(())
    }

    /// Whether no pass has changed this track, which is as an earlier one found it.
    fn is_as_it_was(&self, track: &Track) -> Result<bool> {
        let now = self.db.get_track(track.id)?;
        Ok(now.is_some_and(|now| {
            !(self.loose.is_past)(&now)
                && now.fingerprint == track.fingerprint
                && BackingStamp::from_track(&now) == BackingStamp::from_track(track)
        }))
    }

    /// Whether a track had this very file, and does not have it at its path any more.
    fn is_known_as_that_of_another(&self, fingerprint: &str, has: BackingStamp) -> Result<bool> {
        let tracks = self.db.tracks_by_fingerprint(fingerprint)?.into_iter();
        let tracks = tracks.filter(|track| !(self.loose.is_past)(track));
        let remembered = self.opts.targets.remembered(fingerprint).into_iter();
        Ok(tracks
            .chain(remembered.map(|(track, _)| track))
            .filter(|track| is_same_file(track, has))
            .any(|track| {
                let there = std::fs::symlink_metadata(&track.backing_path);
                !there.is_ok_and(|there| is_same_file(&track, BackingStamp::from_metadata(&there)))
            }))
    }

    /// The full hash of the file if that took reading, or why it is not known to be the
    /// one of `track`.
    fn confirm(&self, track: &Track, found: &Found) -> std::result::Result<Option<String>, ()> {
        let stored = match (self.opts.strictness, &track.content_hash) {
            (MatchStrictness::Fast, _) | (MatchStrictness::Auto, None) => {
                return Ok(found.content_hash.clone());
            }
            (MatchStrictness::Strict, None) => return Err(()),
            (_, Some(stored)) => stored,
        };
        self.opts.looked();
        let hash = match &found.content_hash {
            Some(hash) => Some(hash.clone()),
            None => hash_confirm(&found.path, found.stamp).unwrap_or(None),
        };
        if hash.as_ref() == Some(stored) {
            Ok(hash)
        } else {
            Err(())
        }
    }

    /// Whether the file at the path of `track` is not the one that it had, by its inode. What
    /// is in it says that it could be, or could not be read.
    fn has_another_inode(&self, track: &Track) -> bool {
        let path = &track.backing_path;
        let there = match self.looked.get(path) {
            Some(Some(found)) => Some(found.stamp),
            Some(None) => std::fs::symlink_metadata(path)
                .ok()
                .map(|meta| BackingStamp::from_metadata(&meta)),
            None => None,
        };
        track.backing_ino.is_some()
            && there.is_some_and(|there| !is_same_file(track, there))
            && !self.opts.exclude.protects(path, self.root)
            && !is_behind_link(path)
    }

    /// Say whose each file is.
    pub(super) fn settle(mut self, may_go: &mut MayGo<'_, M>) -> Result<Plan> {
        self.explore()?;
        let mut plan = Plan::default();
        let mut moves: BTreeMap<i64, Move> = BTreeMap::new();
        // Those that can be of another track than the one at their path.
        let mut strays: HashMap<u64, Unread> = HashMap::new();
        for (path, stamp) in &self.unreadable {
            let own = self.track_at(path)?;
            // Without an inode number it can as well be another one.
            if own.is_some_and(|own| own.backing_ino.is_some() && is_in_its_place(&own, *stamp)) {
                continue;
            }
            let same = strays.entry(stamp.size).or_default();
            match identity(*stamp) {
                Some(identity) => {
                    let first = same.by_inode.entry(identity);
                    first.or_insert_with(|| path.clone());
                }
                None => same.any_without = true,
            }
        }
        for group in std::mem::take(&mut self.groups).into_values() {
            self.settle_group(group, &strays, &mut moves, &mut plan);
        }
        plan.unsure.extend(std::mem::take(&mut self.doubtful));
        let mut plan = self.unblock(moves, plan, may_go)?;
        plan.unreadable = self.unreadable;
        Ok(plan)
    }

    fn settle_group(
        &self,
        group: Group,
        strays: &HashMap<u64, Unread>,
        moves: &mut BTreeMap<i64, Move>,
        plan: &mut Plan,
    ) {
        let Group {
            mut tracks,
            seen_to,
            mut files,
        } = group;
        let stamp_of = |path: &PathBuf| self.looked[path].as_ref().map(|found| found.stamp);
        // Each file goes to the track that had it, before any goes to one that it could be as
        // well. Hard links have one inode, so that can be more than one track. If each of them
        // that has no other file can have a link, it is no matter which, since they are one file.
        // If not, nothing says whose they are.
        let mut had: HashMap<Identity, Vec<usize>> = HashMap::new();
        for (n, (track, at)) in tracks.iter().enumerate() {
            if let Some(identity) = identity(BackingStamp::from_track(track))
                && (*at != At::Home || self.has_another_inode(track))
            {
                had.entry(identity).or_default().push(n);
            }
        }
        let number: HashMap<i64, usize> = (tracks.iter().enumerate())
            .map(|(n, (track, _))| (track.id, n))
            .collect();
        // The track at a path, if that had the same bytes.
        let own_of = |path: &PathBuf| number.get(&self.own[path].as_ref()?.id).copied();
        let mut sure: HashMap<PathBuf, usize> = HashMap::new();
        let mut taken: HashSet<usize> = HashSet::new();
        files.sort_by_key(|path| (self.own[path].is_some(), path.clone()));
        let mut links: HashMap<Identity, Vec<&PathBuf>> = HashMap::new();
        for path in &files {
            if let Some(identity) = stamp_of(path).and_then(identity) {
                links.entry(identity).or_default().push(path);
            }
        }
        // Those with the same inode are settled together, and again if one of them has lost the
        // file at its path to another, until nothing changes.
        let mut in_doubt: HashSet<Identity> = HashSet::new();
        let mut given: HashMap<Identity, Vec<usize>> = HashMap::new();
        let mut open: VecDeque<Identity> = had.keys().copied().collect();
        let mut waiting: HashSet<Identity> = open.iter().copied().collect();
        while let Some(inode) = open.pop_front() {
            waiting.remove(&inode);
            let Some(had) = had.get(&inode) else { continue };
            let links = links.get(&inode).map_or(&[][..], |links| &links[..]);
            // One with a copy at its path can do with that, if there are not enough links.
            let is_missing = |n: &usize| tracks[*n].1 != At::Home;
            let to: Vec<usize> = if had.len() <= links.len() {
                had.clone()
            } else {
                had.iter().copied().filter(is_missing).collect()
            };
            let is_away = |n: &usize| {
                let (track, at) = &tracks[*n];
                *at == At::Elsewhere || self.has_another_inode(track)
            };
            // The links that are known to be of these, and not of the track at their own path.
            let theirs = if to.len() <= links.len() && to.iter().all(is_away) {
                let theirs = &links[..to.len()];
                if !to.is_empty() {
                    given.insert(inode, to);
                }
                theirs
            } else {
                in_doubt.insert(inode);
                given.remove(&inode);
                links
            };
            for own in theirs.iter().filter_map(|path| own_of(path)) {
                if tracks[own].1 != At::Elsewhere {
                    tracks[own].1 = At::Elsewhere;
                    if let Some(lost) = identity(BackingStamp::from_track(&tracks[own].0))
                        && waiting.insert(lost)
                    {
                        open.push_back(lost);
                    }
                }
            }
        }
        for (inode, to) in given {
            taken.extend(&to);
            sure.extend(links[&inode].iter().copied().cloned().zip(to));
        }
        let mut unsure = tracks
            .iter()
            .enumerate()
            .any(|(n, (_, at))| *at == At::Unsure && !taken.contains(&n));
        let mut rest: BTreeSet<usize> = (0..tracks.len())
            .filter(|n| tracks[*n].1 == At::Elsewhere && !taken.contains(n))
            .collect();
        // One that cannot be read is its track's by its inode, and then none of these is. If
        // there is no inode to go by, these can be copies of it.
        rest.retain(|n| {
            let track = &tracks[*n].0;
            let Some(strays) = strays.get(&track.backing_size) else {
                return true;
            };
            let its_own = identity(BackingStamp::from_track(track));
            if let Some(path) = its_own.and_then(|its_own| strays.by_inode.get(&its_own)) {
                plan.unsure.insert(track.id, path.clone());
                return false;
            }
            unsure |= track.backing_ino.is_none() || strays.any_without;
            true
        });
        // Those of `rest` that each of the files in doubt can be of.
        let mut one_of: HashMap<Identity, BTreeSet<usize>> = (in_doubt.into_iter())
            .map(|identity| {
                let can_be = had[&identity].iter().copied();
                (identity, can_be.filter(|n| rest.contains(n)).collect())
            })
            .collect();
        let mut may_be_any = false;
        // The files that some of these had go first, before any copy. Then a name that no track
        // has: there no other track is in the way.
        files.sort_by_key(|path| {
            let was_had = stamp_of(path)
                .and_then(identity)
                .is_some_and(|identity| had.contains_key(&identity));
            (!was_had, self.own[path].is_some())
        });
        for path in files {
            let own = self.own[&path].as_ref();
            let found = self.looked[&path].as_ref().expect("a group is of files");
            let can_be = stamp_of(&path)
                .and_then(identity)
                .and_then(|identity| one_of.get(&identity))
                .unwrap_or(&rest);
            let mut can_be = can_be.iter().copied();
            // A copy in the place of its file is as good, unless the track goes elsewhere.
            let stays = own_of(&path)
                .is_some_and(|own| tracks[own].1 != At::Elsewhere && !taken.contains(&own));
            let one = match (sure.get(&path), can_be.next(), can_be.next()) {
                (Some(n), ..) => Some(*n),
                _ if stays => continue,
                (None, None, _) if !unsure || own.is_none() => continue,
                (None, Some(n), None) if !unsure => Some(n),
                _ => None,
            };
            let undecided = one.is_none();
            let why = if let Some(n) = one {
                let track = &tracks[n].0;
                let is_seen_to = seen_to.contains(&track.id);
                if !is_seen_to && let Ok(content_hash) = self.confirm(track, found) {
                    let there = &track.backing_path;
                    let left_behind = match self.looked.get(there) {
                        Some(Some(found)) => Some(found.stamp),
                        Some(None) => std::fs::symlink_metadata(there)
                            .ok()
                            .map(|meta| BackingStamp::from_metadata(&meta)),
                        None => None,
                    };
                    let to = Move {
                        track: track.clone(),
                        left_behind,
                        to: found.clone(),
                        content_hash,
                    };
                    moves.insert(track.id, to);
                    rest.remove(&n);
                    let its_own = identity(BackingStamp::from_track(track));
                    if let Some(one_of) = its_own.and_then(|its_own| one_of.get_mut(&its_own)) {
                        one_of.remove(&n);
                    }
                    continue;
                }
                plan.unsure.insert(track.id, path.clone());
                let was = track.backing_path.display();
                if is_seen_to {
                    format!(
                        "it may be {was}, renamed, and the track of that has gone or has another"
                    )
                } else {
                    format!("it may be {was}, renamed, but its full hash does not show that")
                }
            } else {
                if !may_be_any {
                    let unsure = rest.iter().map(|n| (tracks[*n].0.id, path.clone()));
                    plan.unsure.extend(unsure);
                    may_be_any = true;
                }
                "it can be that of more than one other track, or of one that cannot be looked at"
                    .to_owned()
            };
            if undecided && !rest.is_empty() {
                plan.undecided.insert(path.clone(), why.clone());
            }
            if own.is_some() {
                plan.left.insert(path, why);
            } else {
                log::warn!("{} gets no track of another: {why}", path.display());
            }
        }
    }

    /// Take out the moves to a path whose own track has nowhere to go, unless a prune
    /// deletes that. What was to go to the path of one that is taken out is next.
    fn unblock(
        &self,
        mut moves: BTreeMap<i64, Move>,
        mut plan: Plan,
        may_go: &mut MayGo<'_, M>,
    ) -> Result<Plan> {
        let own = |to: &Found| self.own[&to.path].as_ref();
        // The move to the path of each track. That is next if its track stays.
        let to_that_of: HashMap<i64, i64> = (moves.iter())
            .filter_map(|(id, m)| Some((own(&m.to)?.id, *id)))
            .collect();
        let mut open: Vec<i64> = moves.keys().copied().collect();
        while let Some(id) = open.pop() {
            let Some(own) = moves.get(&id).and_then(|m| own(&m.to)) else {
                continue;
            };
            if moves.contains_key(&own.id) {
                continue;
            }
            // Those that may be elsewhere go with `--confirm`, but not if it is known where.
            let is_free = !plan.held.contains_key(&own.id)
                && (self.opts.prune_confirmed || !plan.unsure.contains_key(&own.id));
            if is_free && may_go(self, own)? {
                continue;
            }
            let Some(m) = moves.remove(&id) else { continue };
            let why = format!(
                "its file is the one that was {}, and its own is not to be found; `musefs \
                 revalidate --prune{}` deletes its track, for the other to take its place",
                m.track.backing_path.display(),
                if self.opts.prune { " --confirm" } else { "" }
            );
            plan.left.insert(m.to.path.clone(), why);
            plan.held.insert(id, m.to.path.clone());
            plan.unsure.insert(id, m.to.path);
            open.extend(to_that_of.get(&id));
        }
        let taken: HashSet<&Path> = moves.values().map(|m| m.to.path.as_path()).collect();
        for m in moves.values() {
            let path = &m.track.backing_path;
            if m.left_behind.is_some() && !taken.contains(path.as_path()) {
                plan.left.remove(path);
                if !plan.undecided.contains_key(path) {
                    plan.freed.push(path.clone());
                }
            }
        }
        // The others keep the track that they have.
        let left = &plan.left;
        plan.undecided.retain(|path, _| !left.contains_key(path));
        // From each to the one that is in its way. A chain has a first, that none is
        // waiting for, but in a ring any will do.
        let next: HashMap<i64, i64> = moves
            .iter()
            .filter_map(|(id, m)| Some((*id, own(&m.to)?.id)))
            .filter(|(_, own)| moves.contains_key(own))
            .collect();
        let waited_for: HashSet<i64> = next.values().copied().collect();
        let (rings, firsts): (Vec<i64>, Vec<i64>) =
            (moves.keys().copied()).partition(|id| waited_for.contains(id));
        for first in firsts.into_iter().chain(rings) {
            let along = std::iter::successors(Some(first), |id| next.get(id).copied());
            let chain: Vec<Move> = along.map_while(|id| moves.remove(&id)).collect();
            let Some(last) = chain.last() else { continue };
            let displaced = own(&last.to)
                .filter(|own| chain.iter().all(|m| m.track.id != own.id))
                .cloned();
            plan.chains.push(Chain {
                moves: chain,
                displaced,
            });
        }
        Ok(plan)
    }
}

/// Make the moves of a chain, and delete the track in their way, all or none. Returns
/// whether that was done: not if a file or a track is another by now.
pub(super) fn make(
    db: &Db,
    chain: &Chain,
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> Result<bool> {
    let tier = match opts.checksum {
        ChecksumTier::None => ChecksumTier::Fingerprint,
        tier => tier,
    };
    let Chain {
        moves: chain,
        displaced,
    } = chain;
    let mut links = HashMap::new();
    let mut is_real = |path: &Path| linked_folder(path, &mut links).is_none();
    // Read before the store is locked. Its pictures and tags are those that it had, by its
    // fingerprint, and all of a long chain would not fit in memory.
    let mut probed = Vec::new();
    for m in chain {
        opts.looked();
        match probe_file_caught(&m.to.path, opts.window, tier, inodes) {
            Ok(ProbeOutcome::Probed(mut file, stamp, checksums))
                if stamp == m.to.stamp
                    && checksums.fingerprint == m.to.fingerprint
                    && is_real(&m.to.path) =>
            {
                file.pictures = Vec::new();
                file.binary_tags = Vec::new();
                file.tags = Vec::new();
                let hash = checksums.content_hash.or_else(|| m.content_hash.clone());
                probed.push((file, hash));
            }
            _ => return Ok(false),
        }
    }
    let mut store = db.bulk_writer()?;
    if let Some(displaced) = displaced
        && !store.delete_track_as_read(displaced)?
    {
        return Ok(false);
    }
    let ids: HashSet<i64> = chain.iter().map(|m| m.track.id).collect();
    for m in chain {
        let path = &m.track.backing_path;
        // Its tags may be others by now, and go with it.
        let same = store.get_track_by_path(path)?.is_some_and(|now| {
            now.id == m.track.id
                && BackingStamp::from_track(&now) == BackingStamp::from_track(&m.track)
        });
        let free = (store.get_track_by_path(&m.to.path)?).is_none_or(|t| ids.contains(&t.id));
        let away = match m.left_behind {
            Some(other) => still_as_probed(path, other),
            None => is_gone(path),
        };
        if !(same && free && away && still_as_probed(&m.to.path, m.to.stamp)) {
            return Ok(false);
        }
    }
    let point = |store: &mut musefs_db::BulkWriter<'_>, m: &Move, to: &Path| {
        let (track, stamp) = (&m.track, BackingStamp::from_track(&m.track));
        store.retarget_track(
            track.id,
            to,
            stamp.size,
            stamp.mtime_ns,
            stamp.ctime_ns,
            stamp.ino,
            track.bounds.audio_offset(),
            track.bounds.audio_length(),
            ChecksumWrite::Keep,
            ChecksumWrite::Keep,
        )
    };
    // No two tracks can have one path, not even for a moment. So until the others are out of
    // its way, each has one that is not canonical, as that of a file always is.
    if chain.len() > 1 {
        for m in chain {
            point(&mut store, m, Path::new(&format!("//{}", m.track.id)))?;
        }
    }
    for (m, (file, hash)) in chain.iter().zip(probed) {
        point(&mut store, m, &m.to.path)?;
        refresh_structural_into(
            &mut store,
            &m.to.path,
            m.to.stamp,
            file,
            ChecksumWrite::from_computed(m.to.fingerprint.as_deref(), false),
            ChecksumWrite::from_computed(hash.as_deref(), false),
        )?;
    }
    store.commit()?;
    for m in chain {
        log::info!(
            "{} is {} now",
            m.track.backing_path.display(),
            m.to.path.display()
        );
    }
    Ok(true)
}

/// Where a file can be that a prune does not find: what it was told to leave out, and what
/// it could not read.
#[derive(Default)]
pub(super) struct Hidden {
    pub(super) left_out: Vec<PathBuf>,
    /// Files that could not be read.
    pub(super) unreadable: Vec<(PathBuf, BackingStamp)>,
    /// What `left_out` has: each of them, with the sizes in it.
    listed: Option<Vec<(PathBuf, HashSet<u64>)>>,
}

impl Hidden {
    /// Where a file of `size` can be. Of what was left out, no file is opened, and it is
    /// listed only when this is asked. One that cannot be listed says nothing: it was left
    /// out for that, perhaps.
    pub(super) fn place_for(
        &mut self,
        size: u64,
        opts: &ScanOptions,
    ) -> Option<(PathBuf, FolderState)> {
        if let Some((path, _)) = self.unreadable.iter().find(|(_, stamp)| stamp.size == size) {
            return Some((path.clone(), FolderState::Unread));
        }
        let left_out = &self.left_out;
        let listed = self.listed.get_or_insert_with(|| {
            let sizes = |path: &PathBuf| {
                let mut sizes = HashSet::new();
                sizes_in(path, &mut sizes, opts);
                (path.clone(), sizes)
            };
            left_out.iter().map(sizes).collect()
        });
        listed
            .iter()
            .find(|(_, sizes)| sizes.contains(&size))
            .map(|(path, _)| (path.clone(), FolderState::LeftOut))
    }
}

fn sizes_in(path: &Path, sizes: &mut HashSet<u64>, opts: &ScanOptions) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_file() && is_supported_audio(path) {
        sizes.insert(meta.len());
    } else if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        opts.looked();
        for entry in entries.flatten() {
            sizes_in(&entry.path(), sizes, opts);
        }
    }
}
