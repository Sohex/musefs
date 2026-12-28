//! `revalidate`: what is stored of each file is what it is now, tracks go with files that were
//! renamed, and a prune deletes those whose files are gone. A preview of that is the same pass
//! without a writer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use musefs_db::{Db, Format, Track};

use super::library::{File, Reach, Scope, Target, TargetNo, Targets, Walk, files_of};
use super::moves::{self, Chain, Hidden, Open};
use super::plan::{Makes, OfFile, OfTrack, Plan};
use super::whose::Looks;
#[cfg(test)]
use super::{
    AFTER_KNOWN_HOOK, AFTER_MOVES_HOOK, BEFORE_DELETE_HOOK, BEFORE_PRUNE_REFUSED_HOOK, fire_hook,
};
use super::{
    ChecksumTier, FailureTally, FolderState, InodeKeeping, Kept, MovedTrack, PruneNeeds,
    PruneReason, PrunedTrack, Refused, RevalidateStats, ScanOptions, ScanProgress, ScanStats, Seen,
    SkipReason, ToRead, WritePolicy, changed_since, cut_short_at_the_ceiling, is_dotted, is_gone,
    is_there, linked_folder, log_failure_summaries, refuse_if_all_gone, run_pipeline,
    still_as_probed, unsettled, vanished_folder,
};
use crate::error::{CoreError, Result};
use crate::freshness::BackingStamp;

/// What the skip pass needs to know about one stored row.
#[derive(Clone, Copy)]
struct Stored {
    stamp: BackingStamp,
    id: i64,
    content_version: i64,
    format: Format,
    has_fingerprint: bool,
    has_content_hash: bool,
    /// Where the stored audio region ends: `audio_offset + audio_length`.
    audio_end: u64,
}

impl Stored {
    fn of(track: &Track) -> Stored {
        Stored {
            stamp: BackingStamp::from_track(track),
            id: track.id,
            content_version: track.content_version,
            format: track.format,
            has_fingerprint: track.fingerprint.is_some(),
            has_content_hash: track.content_hash.is_some(),
            audio_end: (track.bounds.audio_offset()).saturating_add(track.bounds.audio_length()),
        }
    }
}

/// What is to be done for one target. No two have the same file, track or move.
#[derive(Default)]
struct Share {
    changed: Vec<(PathBuf, BackingStamp)>,
    /// The chains, by their number.
    chains: Vec<usize>,
    unchanged: u64,
    skip_failed: u64,
}

/// What comes of the pass over one target: also the tracks pruned.
pub(super) type Outcome = Result<(RevalidateStats, Vec<PrunedTrack>)>;

/// All that is found before anything is written, for all targets.
struct Command<'a, M> {
    db: &'a Db<M>,
    scope: Scope<'a>,
    /// None for a preview.
    writer: Option<&'a Db>,
    opts: &'a ScanOptions,
    inodes: &'a Arc<InodeKeeping>,
    /// The tracks as the command began.
    existing: HashMap<PathBuf, Stored>,
    /// Those whose store is read by the path, since all targets are files.
    is_single: bool,
    plan: Plan,
    hidden: Hidden,
    /// Of the tracks that go with their files, whether they have by now, or did not after all.
    made: HashMap<i64, bool>,
    has_pruned: bool,
}

/// Whether a track is the one that the command began with. Someone may have tagged it since, and it is
/// their tags that a prune would take with it, or another scan may have found its file. This is asked
/// of each track before it is deleted, for whatever reason. A new ctime alone does not count as a new
/// `content_version`.
fn is_as_begun(existing: &HashMap<PathBuf, Stored>, track: &Track) -> bool {
    let now = Stored::of(track);
    let is = (existing.get(&track.backing_path)).is_some_and(|read| {
        (read.id, read.content_version, read.stamp) == (now.id, now.content_version, now.stamp)
    });
    if !is {
        log::info!(
            "kept {}: its track has changed meanwhile",
            track.backing_path.display()
        );
    }
    is
}

/// Where the file of a track is, by the plan and what has come of it.
enum Place<'a> {
    AtItsPath,
    /// It is stored there by now, or will be.
    At(&'a PathBuf),
    /// It is there, but the track does not get there.
    Held(&'a PathBuf),
    /// Its track is deleted along with a move.
    Displaced,
}

fn leads_elsewhere(target: &Target) -> std::io::Result<()> {
    let nested = |path: &&PathBuf| {
        // One that is gone is seen to by the prune.
        std::fs::canonicalize(path).is_ok_and(|leads_to| leads_to != **path)
    };
    let of_root = std::fs::canonicalize(&target.path)?;
    let moved = (of_root != target.path).then_some(&target.path);
    let Some(path) = moved.or_else(|| target.nested.iter().find(nested)) else {
        return Ok(());
    };
    Err(std::io::Error::other(format!(
        "{} has come to lead to {} meanwhile; nothing was done there",
        path.display(),
        std::fs::canonicalize(path)?.display()
    )))
}

/// Revalidate all targets as one command, writing through `writer`, or preview that without one,
/// and say of each what came of it, in their order. It ends at an error that is not
/// [`CoreError::LibraryMissing`]: one unmounted drive says nothing about the others.
pub(super) fn revalidate_all_in<M>(
    db: &Db<M>,
    writer: Option<&Db>,
    targets: &Targets,
    opts: &ScanOptions,
    inodes: &Arc<InodeKeeping>,
    each: &mut dyn FnMut(usize, Outcome),
) -> Result<()> {
    // All of them first. What it takes to know which files are whose is known before a write.
    for (n, target) in targets.iter() {
        let paths = std::iter::once(&target.path).chain(&target.nested);
        let refused = paths
            .map(|path| opts.exclude.check_target(path, &target.path))
            .find_map(std::result::Result::err);
        let refused = refused.or_else(|| Some(leads_elsewhere(target).err()?.into()));
        if let Some(e) = refused {
            each(n.0, Err(e));
            return Ok(());
        }
    }
    // Before the walk, which can take long: the prune keeps what has changed since this. A
    // file target reads its one row, as in a scan.
    let is_single = targets.iter().all(|(_, target)| target.path.is_file());
    let rows = if is_single {
        let rows = targets.iter().map(|(_, t)| db.get_track_by_path(&t.path));
        rows.filter_map(std::result::Result::transpose)
            .collect::<musefs_db::Result<Vec<_>>>()?
    } else {
        db.list_tracks()?
    };
    let mut walks = Vec::new();
    for (n, target) in targets.iter() {
        match Walk::of(target, opts) {
            Ok(walk) => walks.push(walk),
            Err(e) => {
                each(n.0, Err(e));
                return Ok(());
            }
        }
    }
    let files = files_of(targets, &mut walks, &opts.exclude);
    if let Some(writer) = writer {
        writer.apply_bulk_pragmas_self()?;
    }
    let existing = (rows.iter())
        .map(|track| (track.backing_path.clone(), Stored::of(track)))
        .collect();
    let mut hidden = Hidden::default();
    for walk in &walks {
        hidden.left_out.extend(walk.left_out.iter().cloned());
        let unseen = walk.unseen.iter().map(|path| (path.clone(), None));
        hidden.unreadable.extend(unseen);
    }
    let mut command = Command {
        db,
        scope: Scope::new(targets, &files, opts),
        writer,
        opts,
        inodes,
        existing,
        is_single,
        plan: Plan::default(),
        hidden,
        made: HashMap::new(),
        has_pruned: false,
    };
    #[cfg(test)]
    fire_hook(&AFTER_KNOWN_HOOK);
    let shares = command.settle(&walks, &files, rows)?;
    for (((n, target), walk), share) in targets.iter().zip(&walks).zip(shares) {
        let outcome = command.pass(n, target, walk, share);
        let is_over = matches!(&outcome, Err(e) if !matches!(e, CoreError::LibraryMissing { .. }));
        each(n.0, outcome);
        if is_over {
            break;
        }
    }
    // That goes through all pictures and links. A plugin gives each file of a query as a
    // target of its own, so for files it is done only if there can be something new.
    if let Some(writer) = writer
        && opts.prune
        && (!is_single || command.has_pruned)
    {
        writer.gc_orphan_art()?;
    }
    Ok(())
}

impl<M> Command<'_, M> {
    /// Look at each file, make the plan, and share all of it out to the targets.
    fn settle(&mut self, walks: &[Walk], files: &[File], rows: Vec<Track>) -> Result<Vec<Share>> {
        let (opts, inodes) = (self.opts, self.inodes);
        // Legacy backfill (spec §1): FLAC tracks scanned under V1 have no structural
        // blocks. Re-scan them even when the backing file is unchanged so the V2
        // structural store + binary tags get populated by the ingest path.
        let have_structural = if self.is_single {
            let mut have = HashSet::new();
            for row in self.existing.values() {
                if self.db.has_structural_blocks(row.id)? {
                    have.insert(row.id);
                }
            }
            have
        } else {
            self.db.track_ids_with_structural_blocks()?
        };
        let mut shares: Vec<Share> = walks.iter().map(|_| Share::default()).collect();
        let mut stamps: Vec<(PathBuf, BackingStamp)> = Vec::new();
        let mut is_open = false;
        for (path, target) in files.iter().flat_map(|file| &file.names) {
            opts.looked();
            let share = &mut shares[target.0];
            let meta = match std::fs::metadata(path) {
                Ok(meta) => meta,
                Err(e) => {
                    walks[target.0].failures.record(
                        SkipReason::Io,
                        format_args!("skipping {}: {e}", path.display()),
                    );
                    share.skip_failed += 1;
                    self.hidden.unreadable.push((path.clone(), None));
                    continue;
                }
            };
            let seen = BackingStamp::from_metadata(&meta);
            stamps.push((path.clone(), seen));
            // The walk yields canonical paths, followed or not (#766), so the walked
            // path is the stored `backing_path` it is looked up under.
            let Some(row) = self.existing.get(path).copied() else {
                is_open = true;
                continue;
            };
            let stamp = row.stamp;
            let needs_backfill = row.format == Format::Flac && !have_structural.contains(&row.id);
            let needs_checksum = match opts.checksum {
                ChecksumTier::None => false,
                ChecksumTier::Fingerprint => !row.has_fingerprint,
                ChecksumTier::Full => !row.has_fingerprint || !row.has_content_hash,
            };
            // A row with no recorded inode is one this build cannot fully
            // validate (#674): `matches_live` has to ignore the field, so the
            // stamp passes on three columns where it should pass on four. That
            // is exactly what revalidate is for, so it re-probes rather than
            // skipping — which makes this the complete repopulation path for a
            // store migrated into V4, alongside the structural and checksum
            // backfills it already covered.
            //
            // Not where the filesystem's inode numbers are not recorded (#757):
            // there a re-probe records none either, so re-probing would never
            // converge, and would rewrite the row — moving its served mtime —
            // on every pass. The filesystem is asked live rather than the
            // answer stored, so the model needs no third state for "cannot be
            // known": the answer belongs to the filesystem and cannot go stale.
            // A stat that supplies no inode at all still re-probes each pass;
            // that is slower, never wrong, and only reachable on a filesystem
            // whose stat is malformed.
            let needs_ino = stamp.ino.is_none() && inodes.at_path(path, &meta);
            let needs_bounds = cut_short_at_the_ceiling(row.format, stamp.size, row.audio_end);
            if stamp.matches_live(&seen)
                && !needs_backfill
                && !needs_checksum
                && !needs_ino
                && !needs_bounds
            {
                share.unchanged += 1;
            } else {
                share.changed.push((path.clone(), seen));
                is_open = true;
            }
        }
        // Those that the walk has come to are there.
        is_open = is_open
            || (self.existing.keys()).any(|path| {
                self.scope.of_file(path).is_none()
                    && matches!(self.scope.of_track(path), Reach::Of(_))
                    && is_gone(path)
            });
        if is_open {
            let rows = if self.is_single {
                self.db.list_tracks()?
            } else {
                rows
            };
            // No others have been added so far.
            let is_one_unseen = !self.hidden.unreadable.is_empty();
            let (scope, existing, hidden) = (&self.scope, &self.existing, &mut self.hidden);
            // The rows can have been read anew just now, and so be newer than what this began with.
            let may_go = &mut |track: &Track| {
                matches!(scope.of_track(&track.backing_path), Reach::Of(_))
                    && is_as_begun(existing, track)
                    && hidden.doubt(track, None, opts).is_none()
            };
            let open = Open {
                files: stamps,
                is_one_unseen,
            };
            self.plan = Plan::make(rows, open, scope, Makes::All, opts, inodes, may_go);
            let unread = self.plan.unreadable.iter();
            let unread = unread.map(|(path, size)| (path.clone(), Some(*size)));
            self.hidden.unreadable.extend(unread);
        }
        // A chain is for the first target that one of its files is in.
        for (n, chain) in self.plan.chains.iter().enumerate() {
            let of = (chain.moves()).filter_map(|m| self.scope.of_file(&m.to.path));
            if let Some(target) = of.map(|target| target.0).min() {
                shares[target].chains.push(n);
            }
        }
        for (share, walk) in shares.iter_mut().zip(walks) {
            let changed = std::mem::take(&mut share.changed);
            for (path, seen) in changed {
                match self.plan.files.get(&path) {
                    None | Some(OfFile::Has | OfFile::New | OfFile::Unserved) => {
                        share.changed.push((path, seen));
                    }
                    Some(OfFile::Gets(_)) => {}
                    Some(OfFile::Left(left)) => {
                        unsettled(&walk.failures, &path, &left.why);
                        share.skip_failed += 1;
                    }
                    Some(OfFile::Freed) => log::warn!(
                        "{} is another file now, which has no track; `musefs scan` adds it",
                        path.display()
                    ),
                    Some(OfFile::Undecided { .. }) => log::warn!(
                        "{} can be that of several tracks, and gets none",
                        path.display()
                    ),
                }
            }
        }
        Ok(shares)
    }

    fn place(&self, track: i64) -> Place<'_> {
        match self.plan.track(track) {
            OfTrack::Goes(to) if self.made.get(&track) == Some(&false) => Place::Held(to),
            OfTrack::Goes(to) => Place::At(to),
            OfTrack::Held(at) | OfTrack::Waits(at) => Place::Held(at),
            OfTrack::Displaced => Place::Displaced,
            OfTrack::Stays | OfTrack::Missing | OfTrack::Perhaps(_) | OfTrack::Guess(_) => {
                Place::AtItsPath
            }
        }
    }

    /// The file that can be that of the track.
    fn perhaps(&self, track: i64) -> Option<&PathBuf> {
        match (self.plan.track(track), self.place(track)) {
            (OfTrack::Perhaps(at) | OfTrack::Guess(at), _) | (_, Place::Held(at)) => Some(at),
            _ => None,
        }
    }

    /// See [`Hidden::doubt`].
    fn doubt(&mut self, track: &Track) -> Option<(PathBuf, PruneNeeds)> {
        let perhaps = self.perhaps(track.id).cloned();
        self.hidden.doubt(track, perhaps.as_ref(), self.opts)
    }

    /// Do the share of one target.
    fn pass(&mut self, n: TargetNo, target: &Target, walk: &Walk, share: Share) -> Outcome {
        let (opts, failures) = (self.opts, &walk.failures);
        let root = target.path.as_path();
        if let Some(p) = &opts.progress {
            p.emit(ScanProgress::Walked {
                total: share.changed.len() as u64,
            });
        }
        let unsupported: Arc<std::sync::Mutex<Vec<Refused>>> = Arc::default();
        let to_read = (share.changed.into_iter()).map(|(path, seen)| ToRead {
            path,
            seen: Seen::As(seen),
        });
        let mut scan = run_pipeline(
            self.writer,
            to_read.collect(),
            opts,
            WritePolicy::StructuralOnly,
            failures,
            &unsupported,
            self.inodes,
        )?;
        let mut pruned = Vec::new();
        let moved = self.make_moves(n, root, &share.chains, failures, &mut scan, &mut pruned)?;
        let mut refused = std::mem::take(
            &mut *unsupported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // With links followed the walk leads out of the targets, and a prune does not (#840).
        refused.retain(|refused| self.is_for(n, &refused.path));

        #[cfg(test)]
        fire_hook(&AFTER_MOVES_HOOK);
        let mut kept = Kept::default();
        if opts.prune {
            self.prune(n, target, refused, &mut pruned, &mut kept)?;
        } else if !refused.is_empty() {
            log::warn!(
                "{} stored track(s) are in a form this version refuses to serve and fail every \
                 revalidate; `musefs revalidate --prune` removes them",
                refused.len()
            );
        }
        self.has_pruned |= !pruned.is_empty();

        for line in kept.report() {
            log::warn!("{line}");
        }
        log_failure_summaries(failures);
        let stats = RevalidateStats {
            updated: scan.scanned,
            unchanged: share.unchanged,
            pruned: pruned.len() as u64,
            kept: kept.tracks(),
            failed: scan.failed + share.skip_failed,
            raced: scan.raced,
            unread: failures.unread(),
            moved,
        };
        Ok((stats, pruned))
    }

    /// Whether the track of `path` is for the pass over this target.
    fn is_for(&self, target: TargetNo, path: &Path) -> bool {
        self.scope.of_track(path) == Reach::Of(target)
    }

    /// Make the moves of these chains. A preview says that all are made.
    fn make_moves(
        &mut self,
        n: TargetNo,
        root: &Path,
        chains: &[usize],
        failures: &FailureTally,
        scan: &mut ScanStats,
        pruned: &mut Vec<PrunedTrack>,
    ) -> Result<Vec<MovedTrack>> {
        let opts = self.opts;
        // An unmounted drive: see `prune`. Whoever is told that nothing was deleted is to find it
        // so.
        if opts.prune && !opts.prune_confirmed && !chains.is_empty() {
            let paths =
                (self.existing.iter()).filter_map(|(path, read)| match self.place(read.id) {
                    Place::Displaced => None,
                    Place::At(to) => Some(to),
                    Place::AtItsPath | Place::Held(_) => Some(path),
                });
            let refused = refuse_if_all_gone(root, paths.filter(|p| self.is_for(n, p)));
            if let Err(refused) = refused {
                for m in chains.iter().flat_map(|n| self.plan.chains[*n].moves()) {
                    self.made.insert(m.track.id, false);
                }
                return Err(refused);
            }
        }
        let chains: Vec<&Chain> = chains.iter().map(|n| &self.plan.chains[*n]).collect();
        let made = match self.writer {
            Some(writer) => moves::make(writer, &chains, opts, self.inodes)?,
            None => vec![true; chains.len()],
        };
        let mut moved = Vec::new();
        for (chain, made) in chains.into_iter().zip(made) {
            for m in chain.moves() {
                // If not, whatever has become of it, that was its file a moment ago.
                self.made.insert(m.track.id, made);
                if made {
                    moved.push(MovedTrack {
                        from: m.track.backing_path.clone(),
                        to: m.to.path.clone(),
                    });
                } else {
                    changed_since(failures, &m.to.path);
                    scan.raced += 1;
                }
            }
            if let Some(track) = chain.displaced().filter(|_| made) {
                let reason = PruneReason::Displaced(chain.last().track.backing_path.clone());
                if self.writer.is_some() {
                    log::info!("pruned {}: {reason}", track.backing_path.display());
                }
                pruned.push(PrunedTrack {
                    path: track.backing_path.clone(),
                    reason,
                });
            }
        }
        Ok(moved)
    }

    /// Delete the tracks below `target` whose files are gone or not served, but for those that
    /// `kept` then has.
    fn prune(
        &mut self,
        n: TargetNo,
        target: &Target,
        refused: Vec<Refused>,
        pruned: &mut Vec<PrunedTrack>,
        kept: &mut Kept,
    ) -> Result<()> {
        let opts = self.opts;
        let root = target.path.as_path();
        // One row for a file target here too.
        let rows = if root.is_file() || self.is_single {
            self.db.get_track_by_path(root)?.into_iter().collect()
        } else {
            self.db.list_tracks()?
        };
        let mut stored = 0u64;
        let mut there = 0u64;
        let mut gone = Vec::new();
        // Each target inside this one, with how many of the tracks below it have a file.
        // One that is a file has none below it. The disk is not asked which it is: a drive
        // can have gone since and taken the folder with it.
        let mut nested: BTreeMap<&Path, u64> = (target.nested.iter())
            .map(|target| (target.as_path(), 0))
            .collect();
        let mut dotted = HashSet::new();
        let mut links = HashMap::new();
        for mut track in rows {
            // One that is displaced has gone with its move, or does so in the pass that makes it.
            let to = match self.place(track.id) {
                Place::Displaced => continue,
                Place::At(to) => Some(to.clone()),
                Place::AtItsPath | Place::Held(_) => None,
            };
            if let Some(to) = to {
                track.backing_path = to;
            }
            let path = &track.backing_path;
            if !self.is_for(n, path) {
                continue;
            }
            stored += 1;
            opts.looked();
            // What is out of reach, or has something else in its place, is neither. That is
            // no sign that it was deleted, and none that the storage is there.
            if is_there(path, &mut links) {
                there += 1;
                for dir in path.ancestors() {
                    if let Some(there) = nested.get_mut(dir) {
                        *there += 1;
                    }
                    if dir.file_name().is_some_and(is_dotted) {
                        dotted.insert(dir.to_path_buf());
                    }
                }
            } else if is_gone(path) {
                gone.push(track);
            }
        }
        // An unmounted drive leaves its empty mount point behind, and every file
        // under it reads as deleted. Before anything is.
        if !gone.is_empty() && there == 0 && !opts.prune_confirmed && !pruned.is_empty() {
            // It was there a moment ago. What has gone with a move is gone, but no more is.
            nested.insert(root, 0);
        } else if !gone.is_empty() && there == 0 && !opts.prune_confirmed {
            return Err(crate::error::CoreError::LibraryMissing {
                root: root.to_path_buf(),
                tracks: stored,
            });
        }

        // One of several drives leaves an empty folder too, or none, so only a file
        // whose folder still has something in it is known to have been deleted. The
        // files were all looked at first, and are again after their folder: a drive
        // that comes or goes meanwhile then shows in one or the other.
        let mut seen = HashMap::new();
        gone.retain(|track| {
            opts.looked();
            let path = &track.backing_path;
            // The refusal above, for a target that shares this pass with one around it.
            let all_gone = path
                .ancestors()
                .skip(1)
                .filter(|dir| nested.get(dir) == Some(&0));
            let unproven = (all_gone.last().map(|dir| (dir, FolderState::AllGone)))
                .or_else(|| Some((linked_folder(path, &mut links)?, FolderState::Link)));
            if let Some((dir, folder)) = unproven
                && !opts.prune_confirmed
            {
                let needs = PruneNeeds {
                    recursive: path.parent().is_some_and(is_gone),
                    folder,
                };
                kept.add(dir.to_path_buf(), needs);
                return false;
            }
            if let Some((folder, needs)) = vanished_folder(path, root, &dotted, &mut seen)
                && !needs.met_by(opts)
            {
                kept.add(folder, needs);
                return false;
            }
            if let Some((place, needs)) = self.doubt(track) {
                kept.add(place, needs);
                return false;
            }
            is_gone(path) && is_as_begun(&self.existing, track)
        });

        // A stored file this build refuses to serve — a chained Ogg an older
        // binary accepted (#722) — can be neither re-probed nor rescanned into a
        // row, so it failed every revalidate for as long as it existed (#747).
        // Only that refusal counts, never a file that failed to parse or could
        // not be read, and only while the file still carries the stamp the
        // refusing probe saw: one rewritten since deserves the next pass.
        #[cfg(test)]
        fire_hook(&BEFORE_PRUNE_REFUSED_HOOK);
        for Refused { path, stamp, why } in refused {
            let Some(track) = self.db.get_track_by_path(&path)? else {
                continue;
            };
            let is_going = matches!(self.place(track.id), Place::At(_) | Place::Displaced);
            if !is_as_begun(&self.existing, &track) || is_going {
                continue;
            }
            // Its own file, that this version does not serve, or one that has come in the place
            // of that, which may be elsewhere.
            let looks = Looks::of(&BackingStamp::from_track(&track), &stamp);
            if !looks.has_what_it_had()
                && let Some((place, needs)) = self.doubt(&track)
            {
                kept.add(place, needs);
                continue;
            }
            self.delete(pruned, track, PruneReason::Unsupported(why), &|path| {
                still_as_probed(path, stamp) && is_there(path, &mut HashMap::new())
            })?;
        }
        #[cfg(test)]
        fire_hook(&BEFORE_DELETE_HOOK);
        for track in gone {
            opts.looked();
            // The folders too: one can have been replaced by a link since.
            self.delete(pruned, track, PruneReason::Gone, &|path| {
                is_gone(path)
                    && (opts.prune_confirmed || linked_folder(path, &mut HashMap::new()).is_none())
            })?;
        }
        Ok(())
    }

    /// Delete one track, or say so. `still` is why it goes, and is asked again once nothing else
    /// can write.
    fn delete(
        &self,
        pruned: &mut Vec<PrunedTrack>,
        track: Track,
        reason: PruneReason,
        still: &dyn Fn(&Path) -> bool,
    ) -> Result<()> {
        let path = &track.backing_path;
        // Whatever the reason, and whatever was confirmed: its file is there.
        if let Place::Held(there) = self.place(track.id) {
            log::warn!(
                "kept the track of {}: its file is {} now",
                path.display(),
                there.display()
            );
            return Ok(());
        }
        if let Some(writer) = self.writer {
            if !writer.delete_track_if(&track, || still(path))? {
                log::info!(
                    "kept {}: its file or its track has changed meanwhile",
                    path.display()
                );
                return Ok(());
            }
            log::info!("pruned {}: {reason}", path.display());
        } else if !still(path) {
            return Ok(());
        }
        pruned.push(PrunedTrack {
            path: track.backing_path,
            reason,
        });
        Ok(())
    }
}
