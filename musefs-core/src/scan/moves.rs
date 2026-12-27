//! Whose file is whose, once files have been renamed (#889, #890, #893).
//!
//! A track goes with what is in its file, not with the name. So a file with the fingerprint
//! of a track other than the one at its path is that track's, if its own path has another
//! file by now, or none. What is found is settled for all of them together, before any is
//! written: one that moves can need the name of another that moves too.
//!
//! Where that is not clear, the tracks stay as they are, and the mount goes on refusing the
//! files, since they are not the ones that it has the sizes and times of.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use musefs_db::{ChecksumWrite, Db, Track};

use super::{
    ChecksumTier, FolderState, InodeKeeping, MatchStrictness, ProbeOutcome, ScanOptions, Unit,
    effective_jobs, hash_confirm, is_gone, is_supported_audio, linked_folder, probe_file_caught,
    refresh_structural_into, still_as_probed,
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
/// two files with the same bytes apart, where the filesystem keeps inode numbers.
pub(super) fn is_same_file(track: &Track, has: BackingStamp) -> bool {
    let had = BackingStamp::from_track(track);
    had.ino.is_some() && (had.ino, had.size, had.mtime_ns) == (has.ino, has.size, has.mtime_ns)
}

fn is_behind_link(path: &Path) -> bool {
    linked_folder(path, &mut HashMap::new()).is_some()
}

/// The files, each with its size, that are not known to be those of their tracks.
pub(super) fn with_sizes(paths: Vec<PathBuf>) -> impl Iterator<Item = (PathBuf, u64)> {
    paths.into_iter().filter_map(|path| {
        let size = std::fs::metadata(&path).ok()?.len();
        Some((path, size))
    })
}

/// Where the file of a track is, as far as its own path says.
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
    /// Files that could not be read, with their size.
    pub(super) unreadable: Vec<(PathBuf, u64)>,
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
        _ => None,
    }
}

/// Whether a prune deletes a track whose file is not found, if another one's has its name.
type MayGo<'a, M> = dyn FnMut(&Search<'_, M>, &Track) -> Result<bool> + 'a;

type Claims = BTreeMap<PathBuf, (Option<Track>, Vec<(Track, At)>)>;

/// Looks at files until it is known whose each of them is.
pub(super) struct Search<'a, M> {
    db: &'a Db<M>,
    root: &'a Path,
    opts: &'a ScanOptions,
    inodes: &'a InodeKeeping,
    /// Tracks that are not where the store has them: a preview has moved or deleted them.
    aside: &'a dyn Fn(&Track) -> bool,
    /// The files of a size that this pass has not read, and that a track can have gone to.
    loose: &'a dyn Fn(u64) -> Result<Rc<Vec<PathBuf>>>,
    /// The sizes that this was asked for.
    wanted: HashSet<u64>,
    /// What each path has. `None` if that is not to be told.
    looked: HashMap<PathBuf, Option<Found>>,
    /// The paths of `looked` that are not in `claims` yet.
    open: Vec<PathBuf>,
    claims: Claims,
    /// Files that could not be read, with their size.
    pub(super) unreadable: Vec<(PathBuf, u64)>,
}

impl<'a, M> Search<'a, M> {
    pub(super) fn new(
        db: &'a Db<M>,
        root: &'a Path,
        opts: &'a ScanOptions,
        inodes: &'a InodeKeeping,
        aside: &'a dyn Fn(&Track) -> bool,
        loose: &'a dyn Fn(u64) -> Result<Rc<Vec<PathBuf>>>,
    ) -> Self {
        Search {
            db,
            root,
            opts,
            inodes,
            aside,
            loose,
            wanted: HashSet::new(),
            looked: HashMap::new(),
            open: Vec::new(),
            claims: Claims::new(),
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

    /// Look at the files that one of this size can be, renamed.
    pub(super) fn want(&mut self, size: u64) -> Result<()> {
        if self.wanted.insert(size) {
            let mut paths = Vec::clone(&*(self.loose)(size)?);
            paths.retain(|path| !self.looked.contains_key(path));
            self.look(&paths);
        }
        Ok(())
    }

    /// Read what each of these is, several at a time.
    pub(super) fn look(&mut self, paths: &[PathBuf]) {
        let next = AtomicUsize::new(0);
        let jobs = effective_jobs(self.opts.jobs).min(paths.len());
        let (window, inodes) = (self.opts.window, self.inodes);
        let (send, receive) = std::sync::mpsc::channel();
        let one = |send: std::sync::mpsc::Sender<_>| {
            while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                let _ = send.send((path.clone(), look_at(path, window, inodes)));
            }
        };
        let found: Vec<_> = std::thread::scope(|scope| {
            for _ in 0..jobs {
                let send = send.clone();
                scope.spawn(|| one(send));
            }
            drop(send);
            receive.iter().inspect(|_| self.opts.looked()).collect()
        });
        let unread = found.iter().filter(|(_, found)| found.is_none());
        let unread = unread.map(|(path, _)| path.clone()).collect();
        self.unreadable.extend(with_sizes(unread));
        self.open.extend(found.iter().map(|(path, _)| path.clone()));
        self.looked.extend(found);
    }

    fn track_at(&self, path: &Path) -> Result<Option<Track>> {
        let track = self.db.get_track_by_path(path)?;
        Ok(track.filter(|track| !(self.aside)(track)))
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
            if self.claims.contains_key(&path) {
                continue;
            }
            let own = self.track_at(&path)?;
            let mut claimants = Vec::new();
            // One with the same bytes as its own track had can still be another file.
            let is_own = own.as_ref().is_some_and(|own| {
                own.fingerprint.as_ref() == Some(fingerprint)
                    && (own.backing_ino.is_none() || is_same_file(own, found.stamp))
            });
            if !is_own {
                if let Some(own) = &own {
                    self.want(own.backing_size)?;
                }
                for track in self.db.tracks_by_fingerprint(fingerprint)? {
                    if !(self.aside)(&track) && track.backing_path != path {
                        let at = self.whereabouts(&track);
                        // This may be a copy, and the file itself another one.
                        if matches!(at, At::Elsewhere) && !is_same_file(&track, found.stamp) {
                            self.want(track.backing_size)?;
                        }
                        claimants.push((track, at));
                    }
                }
            }
            self.claims.insert(path, (own, claimants));
        }
        Ok(())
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

    /// Say whose each file is.
    pub(super) fn settle(mut self, may_go: &mut MayGo<'_, M>) -> Result<Plan> {
        self.explore()?;
        let mut plan = Plan::default();
        let mut moves: BTreeMap<i64, Move> = BTreeMap::new();
        let mut claims = std::mem::take(&mut self.claims);
        for (path, (_, claimants)) in &mut claims {
            let found = self.looked[path].as_ref().expect("a claim is for a file");
            for (track, at) in claimants {
                // Its own path has another file with the same bytes.
                if matches!(at, At::Home)
                    && is_same_file(track, found.stamp)
                    && let Some(Some(there)) = self.looked.get(&track.backing_path)
                    && !is_same_file(track, there.stamp)
                {
                    *at = At::Elsewhere;
                }
            }
        }
        // Of files with the same bytes, each goes to the track that had it, before any goes to
        // one that it could be as well.
        let mut sure: HashMap<&PathBuf, i64> = HashMap::new();
        let mut taken: HashSet<i64> = HashSet::new();
        for (path, (_, claimants)) in &claims {
            let found = self.looked[path].as_ref().expect("a claim is for a file");
            let its_own = claimants.iter().find(|(track, at)| {
                matches!(at, At::Elsewhere)
                    && is_same_file(track, found.stamp)
                    && taken.insert(track.id)
            });
            sure.extend(its_own.map(|(track, _)| (path, track.id)));
        }
        // A name that no track has goes first: then no other track is in the way.
        let mut order: Vec<_> = claims.iter().collect();
        order.sort_by_key(|(path, (own, _))| (own.is_some(), *path));
        for (path, (own, claimants)) in order {
            let sure = sure.get(path);
            let own_bytes = own.as_ref().is_some_and(|own| {
                self.looked[path]
                    .as_ref()
                    .is_some_and(|f| f.fingerprint == own.fingerprint)
            });
            if own_bytes && sure.is_none() {
                continue;
            }
            let unsure = sure.is_none() && claimants.iter().any(|(_, at)| matches!(at, At::Unsure));
            let elsewhere: Vec<&Track> = claimants
                .iter()
                .filter(|(track, at)| matches!(at, At::Elsewhere) && !moves.contains_key(&track.id))
                .filter(|(track, _)| match sure {
                    Some(id) => track.id == *id,
                    None => !taken.contains(&track.id),
                })
                .map(|(track, _)| track)
                .collect();
            if elsewhere.is_empty() && !(unsure && own.is_some()) {
                continue;
            }
            let found = self.looked[path].as_ref().expect("a claim is for a file");
            let why = match elsewhere[..] {
                [track] if !unsure => {
                    if let Ok(content_hash) = self.confirm(track, found) {
                        let there = self.looked.get(&track.backing_path);
                        let to = Move {
                            track: track.clone(),
                            left_behind: there.and_then(|f| f.as_ref()).map(|f| f.stamp),
                            to: found.clone(),
                            content_hash,
                        };
                        moves.insert(track.id, to);
                        continue;
                    }
                    format!(
                        "it may be {}, renamed, but its full hash does not show that",
                        track.backing_path.display()
                    )
                }
                _ => "it can be that of more than one other track, or of one that cannot be \
                      looked at"
                    .to_owned(),
            };
            for track in elsewhere {
                plan.unsure.insert(track.id, path.clone());
            }
            if own.is_some() {
                plan.left.insert(path.clone(), why);
            } else {
                log::warn!("{} gets no track of another: {why}", path.display());
            }
        }
        let mut plan = self.unblock(&claims, moves, plan, may_go)?;
        plan.unreadable = self.unreadable;
        Ok(plan)
    }

    /// Take out the moves to a path whose own track has nowhere to go, unless a prune
    /// deletes that. What was to go to the path of one that is taken out is next.
    fn unblock(
        &self,
        claims: &Claims,
        mut moves: BTreeMap<i64, Move>,
        mut plan: Plan,
        may_go: &mut MayGo<'_, M>,
    ) -> Result<Plan> {
        let own = |to: &Found| claims[&to.path].0.as_ref();
        let mut goes: HashSet<i64> = HashSet::new();
        loop {
            let mut blocked = None;
            for (id, m) in &moves {
                let Some(own) = own(&m.to) else { continue };
                if moves.contains_key(&own.id) || goes.contains(&own.id) {
                    continue;
                }
                if !plan.unsure.contains_key(&own.id) && may_go(self, own)? {
                    goes.insert(own.id);
                } else {
                    blocked = Some(*id);
                    break;
                }
            }
            let Some(m) = blocked.and_then(|id| moves.remove(&id)) else {
                break;
            };
            // It is as good as the one that its own track had.
            if own(&m.to).is_some_and(|own| own.fingerprint == m.to.fingerprint) {
                plan.unsure.insert(m.track.id, m.to.path);
                continue;
            }
            let why = format!(
                "its file is the one that was {}, and its own is not to be found; `musefs \
                 revalidate --prune{}` deletes its track, for the other to take its place",
                m.track.backing_path.display(),
                if self.opts.prune { " --confirm" } else { "" }
            );
            plan.left.insert(m.to.path.clone(), why);
            plan.unsure.insert(m.track.id, m.to.path);
        }
        let taken: HashSet<&Path> = moves.values().map(|m| m.to.path.as_path()).collect();
        for m in moves.values() {
            let path = &m.track.backing_path;
            if m.left_behind.is_some() && !taken.contains(path.as_path()) {
                plan.left.remove(path);
                plan.freed.push(path.clone());
            }
        }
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
    /// Files that could not be read, with their size.
    pub(super) unreadable: Vec<(PathBuf, u64)>,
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
        if let Some((path, _)) = self.unreadable.iter().find(|(_, s)| *s == size) {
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
