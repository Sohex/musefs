//! Whose file is whose, once files have been renamed (#889, #890, #893).
//!
//! A track goes with what is in its file, not with the name. So a file with the fingerprint
//! of a track other than the one at its path is that track's, if its own path has another
//! file by now, or none. What is found is settled for all of them together, before any is
//! written: one that moves can need the name of another that moves too.
//!
//! Where that is not clear, the tracks stay as they are, and the mount goes on refusing the
//! files, since they are not the ones that it has the sizes and times of.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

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
    pub(super) fingerprint: Option<String>,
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

/// The files that a pipeline does not write, for the plan to say first whose they are.
pub(super) struct Aside<'a> {
    when: &'a dyn Fn(&Unit) -> Result<bool>,
    pub(super) found: Vec<Found>,
}

impl<'a> Aside<'a> {
    pub(super) fn new(when: &'a dyn Fn(&Unit) -> Result<bool>) -> Self {
        Aside {
            when,
            found: Vec::new(),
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

impl Move {
    pub(super) fn new(
        track: Track,
        left_behind: Option<BackingStamp>,
        to: Found,
        content_hash: Option<String>,
    ) -> Move {
        Move {
            track,
            left_behind,
            to,
            content_hash,
        }
    }
}

/// Moves that can only be made together, since each but the last is to the path of the next.
#[derive(Debug)]
pub(super) struct Chain {
    pub(super) moves: Vec<Move>,
    /// The track that has the path of the last one, if none of these does. Its file is gone,
    /// and a prune deletes it.
    pub(super) displaced: Option<Track>,
}

impl Chain {
    /// Whether they only change places, and none goes to a name that is new.
    pub(super) fn is_ring(&self) -> bool {
        match (self.moves.first(), self.moves.last()) {
            (Some(first), Some(last)) => first.track.backing_path == last.to.path,
            _ => false,
        }
    }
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

/// What each of these files is, read several at a time. `None` if that is not to be told.
pub(super) fn look_at_all(
    paths: &[PathBuf],
    opts: &ScanOptions,
    inodes: &InodeKeeping,
) -> HashMap<PathBuf, Option<Found>> {
    let next = AtomicUsize::new(0);
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..effective_jobs(opts.jobs).min(paths.len()) {
            let (send, next, window) = (send.clone(), &next, opts.window);
            scope.spawn(move || {
                while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _ = send.send((path.clone(), look_at(path, window, inodes)));
                }
            });
        }
        drop(send);
        receive.iter().inspect(|_| opts.looked()).collect()
    })
}

/// What [`is_same_file`] goes by.
pub(super) type Identity = (u64, u64);

pub(super) fn identity(stamp: BackingStamp) -> Option<Identity> {
    Some((stamp.ino?, stamp.size))
}

/// Why a file is not taken for the one of a track, whose fingerprint it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// By `--match`, it is another file.
    Another,
    /// It could not be read, or is not for this command to write to.
    Unknown,
}

/// The full hash of the file if that took reading, or why it is not known to be the
/// one of `track`.
pub(super) fn confirm(
    track: &Track,
    found: &Found,
    opts: &ScanOptions,
) -> std::result::Result<Option<String>, Refusal> {
    let stored = match (opts.strictness, &track.content_hash) {
        (MatchStrictness::Fast, _) | (MatchStrictness::Auto, None) => {
            return Ok(found.content_hash.clone());
        }
        (MatchStrictness::Strict, None) => return Err(Refusal::Another),
        (_, Some(stored)) => stored,
    };
    opts.looked();
    let hash = match &found.content_hash {
        Some(hash) => Some(hash.clone()),
        None => hash_confirm(&found.path, found.stamp).unwrap_or(None),
    };
    match &hash {
        Some(has) if has == stored => Ok(hash),
        Some(_) => Err(Refusal::Another),
        None => Err(Refusal::Unknown),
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
    #[cfg(test)]
    super::fire_hook(&super::BEFORE_MOVE_HOOK);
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
    #[cfg(test)]
    super::fire_hook(&super::DURING_INGEST_HOOK);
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
