use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use musefs_db::Db;

use crate::error::{CoreError, Result};
use crate::mapping::tags_to_fields;
use crate::refresh_diff::{TrackRenderState, partition_changelog};
use crate::template::Template;
use crate::tree::{InodeAllocator, VirtualTree};

use super::{Invalidation, MountConfig, Musefs};

/// Resets a single-flight flag on drop, so a panic (or early return) during a
/// rebuild can't leave `refreshing` stuck `true` and permanently disable refresh.
struct RefreshGuard<'a>(&'a AtomicBool);

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Raises the rebuild request again on drop, unless the rebuild it was taken for is done.
struct RebuildRequest<'a> {
    flag: &'a AtomicBool,
    pending: bool,
}

impl Drop for RebuildRequest<'_> {
    fn drop(&mut self) {
        // Only one that was there: a concurrent one has raised the flag itself.
        if self.pending {
            self.flag.store(true, Ordering::Release);
        }
    }
}

/// An invalidation that is being passed on. It goes back in the queue if that is cut
/// short: at the end, so that one which cannot be passed on keeps back no other.
struct Delivery<'a> {
    queue: &'a Mutex<VecDeque<Invalidation>>,
    what: Option<Invalidation>,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        if let Some(what) = self.what.take() {
            crate::lock::lock_recover(self.queue, "undelivered").push_back(what);
        }
    }
}

pub(crate) fn retry_backoff_for(poll_interval: std::time::Duration) -> std::time::Duration {
    if poll_interval.is_zero() {
        std::time::Duration::ZERO
    } else {
        poll_interval
            .min(std::time::Duration::from_secs(1))
            .max(std::time::Duration::from_millis(100))
    }
}

/// How and when a look for edits ended, the refresh that it led to included.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LastLook {
    pub(super) ended: Instant,
    pub(super) failed: bool,
}

impl LastLook {
    pub(crate) fn now(failed: bool) -> LastLook {
        LastLook {
            ended: Instant::now(),
            failed,
        }
    }
}

/// Records a look that failed when it is dropped, unless it is disarmed. So one that a panic
/// ended counts as well, and is not tried again at once, over and over.
struct FailedLook<'a> {
    last: &'a Mutex<LastLook>,
    armed: bool,
}

impl Drop for FailedLook<'_> {
    fn drop(&mut self) {
        if self.armed {
            *crate::lock::lock_recover(self.last, "last_look") = LastLook::now(true);
        }
    }
}

/// How often an idle mount looks if the poll interval is zero, and the longest it waits
/// after a look that failed.
const ONE_SECOND: Duration = Duration::from_secs(1);

/// How often a mount looks for edits while nobody uses it. An interval of zero means that
/// every request may look; a timer that did the same would never rest.
fn idle_look_interval(poll_interval: Duration) -> Duration {
    if poll_interval.is_zero() {
        ONE_SECOND
    } else {
        poll_interval
    }
}

/// How long from `now` until an idle mount looks for edits again (#990).
///
/// After a failure this is a schedule of its own: when a request may try again is up to
/// `poll_debounced`, which some failures get past (#996).
pub(super) fn until_next_look(poll_interval: Duration, last: LastLook, now: Instant) -> Duration {
    let interval = idle_look_interval(poll_interval);
    let pause = if last.failed {
        interval.clamp(Duration::from_millis(100), ONE_SECOND)
    } else {
        interval
    };
    pause.saturating_sub(now.saturating_duration_since(last.ended))
}

/// What a mount shows, as [`Musefs::render_entries`] reads it from the store.
pub(crate) struct Rendered {
    /// `(track id, path)` in the order the tree is built in.
    pub entries: Vec<(i64, Arc<str>)>,
    pub snapshot: Snapshot,
}

/// What the last refresh found in the store, for the next one to compare with.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// The tracks in the tree.
    pub shown: HashMap<i64, TrackRenderState>,
    /// The tracks left out for want of a tag the template asks for (`skip_on_missing`),
    /// and their `content_version`. A file can be open from before its track was hidden,
    /// so what happens to one is still reported.
    pub hidden: HashMap<i64, i64>,
}

impl Snapshot {
    /// The version of a track's bytes, or `None` for a track that is not in the store.
    fn version(&self, id: i64) -> Option<i64> {
        (self.shown.get(&id).map(|s| s.content_version)).or_else(|| self.hidden.get(&id).copied())
    }

    fn ids(&self) -> impl Iterator<Item = i64> {
        self.shown.keys().chain(self.hidden.keys()).copied()
    }
}

/// Outcome of a successful changelog-driven incremental refresh: everything
/// `poll_refresh_notify` needs to notify and stamp without an O(N) pass.
struct IncrementalOutcome {
    /// Tracks that nothing can look up any more: gone from the tree, or from the store.
    removed: Vec<i64>,
    /// Did the changelog name any track at all? Strictly wider than "something was
    /// changed, added or removed": a row rewritten in place without a render-key or
    /// content change — a retarget onto a moved file — logs an id but produces
    /// no `ChangeSet` entry, and open handles still have to re-resolve (#679).
    any_logged: bool,
    new_seq: i64,
}

impl Musefs {
    /// Render a single track's path from its tags + extension. The one place
    /// `Template::render` is called, shared by full and incremental rebuilds.
    /// Returns `None` when `skip_on_missing` is set and a top-level template
    /// field is unresolved — the caller drops the track from the mount.
    fn render_one(
        template: &Template,
        config: &MountConfig,
        extension: &str,
        tags: &[musefs_db::Tag],
    ) -> Option<String> {
        let fields = tags_to_fields(tags);
        if config.skip_on_missing {
            template.render_checked(&fields, &config.fallbacks, extension)
        } else {
            Some(template.render(
                &fields,
                &config.fallbacks,
                &config.default_fallback,
                extension,
            ))
        }
    }

    /// DB read + path render with no allocator: the lock-free phase shared by
    /// `build_full` and `rebuild_full`. Confining all `Db` access here is what
    /// lets `rebuild_full` hold `inodes` only across the pure-CPU `build_with`.
    ///
    /// The returned entries are ordered by `order_entries` (ascending by track
    /// `id`), which is what makes both full-rebuild paths establish disambiguation
    /// order locally rather than inheriting it from `list_render_keys`'s `ORDER BY id`
    /// (#188): the build path's insertion order decides which member of a colliding
    /// path keeps the bare name, and that must match the incremental path's min-id
    /// rule regardless of the source query's ordering.
    ///
    /// Tracks that `render_one` drops (`skip_on_missing` + an unresolved top-level
    /// field) are not in `entries`, so they never materialize, and are in the snapshot
    /// as hidden.
    pub(crate) fn render_entries<M>(
        db: &Db<M>,
        template: &Template,
        config: &MountConfig,
    ) -> Result<Rendered> {
        // The projection this loop actually reads: a full `list_tracks` would
        // materialize every row's path and checksum strings unused (#621).
        let tracks = db.list_render_keys()?;
        let field_names = template.referenced_fields();
        let keys: Vec<&str> = field_names.iter().map(String::as_str).collect();
        let mut tags_by_track = db.tags_grouped_for_keys(&keys)?;
        let mut entries = Vec::with_capacity(tracks.len());
        let mut snapshot = Snapshot {
            shown: HashMap::with_capacity(tracks.len()),
            hidden: HashMap::new(),
        };
        for &(id, content_version, extension) in &tracks {
            let tags = tags_by_track.remove(&id).unwrap_or_default();
            let Some(path) = Self::render_one(template, config, extension, &tags) else {
                snapshot.hidden.insert(id, content_version);
                continue;
            };
            // One allocation per rendered path, shared by the snapshot entry and the
            // build's entry list.
            let path: Arc<str> = Arc::from(path);
            snapshot.shown.insert(
                id,
                TrackRenderState {
                    content_version,
                    extension,
                    path: Arc::clone(&path),
                },
            );
            entries.push((id, path));
        }
        Ok(Rendered {
            entries: Self::order_entries(entries),
            snapshot,
        })
    }

    /// Establish the canonical full-rebuild order: ascending by track `id`. This
    /// is the single point that fixes which member of a colliding rendered path
    /// keeps the bare name in `build_with_ci`'s insertion order (#188); it must NOT
    /// move into the build primitive, whose `tree.rs` tests feed it id-unordered
    /// entries on purpose. Kept as a pure helper so its sort is observable (and
    /// mutation-testable) independent of `list_render_keys`'s incidental `ORDER BY id`.
    pub(crate) fn order_entries(mut entries: Vec<(i64, Arc<str>)>) -> Vec<(i64, Arc<str>)> {
        entries.sort_by_key(|(id, _)| *id);
        entries
    }

    /// Full rebuild: render every track and build the tree from scratch. Used by
    /// `open`, forced `refresh`, and the Stage B fallback. Returns the tree and the
    /// fresh snapshot.
    pub(crate) fn build_full<M>(
        db: &Db<M>,
        template: &Template,
        config: &MountConfig,
        alloc: &mut InodeAllocator,
    ) -> Result<(VirtualTree, Snapshot)> {
        let Rendered { entries, snapshot } = Self::render_entries(db, template, config)?;
        Ok((
            VirtualTree::build_with_ci(&entries, alloc, config.case_insensitive),
            snapshot,
        ))
    }

    /// Force an unconditional rebuild of the tree from the current DB contents.
    /// Test-only: production code refreshes via `poll_refresh`.
    ///
    /// Serialized against `poll_refresh` (and itself) through the same `refreshing`
    /// single-flight gate the production path uses, so overlapping rebuilds can't
    /// publish a stale tree or race the `content_version` snapshot the change-diff
    /// relies on. Unlike `poll_refresh`, it blocks until it owns the gate rather than
    /// bailing out, so the forced rebuild always happens.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refresh_for_test(&self) -> Result<()> {
        while self
            .refreshing
            .compare_exchange_weak(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            std::hint::spin_loop();
        }
        let _guard = RefreshGuard(&self.refreshing);
        self.rebuild_full(false)
    }

    /// Rebuild and publish the tree via a full render, and queue what a kernel may have
    /// cached of the one before that is no longer so. Mirrors `rebuild_incremental`'s
    /// ordering: read + render under the pool connection, then lock `snapshot` and `inodes`
    /// only across the pure-CPU part (#90). That leaves the read→publish window
    /// uncovered by any lock, so overlapping calls could publish a stale tree:
    /// callers must be serialized, which they are — the production path runs inside
    /// `poll_refresh_notify`'s `refreshing` CAS, and `refresh_for_test` in the same.
    ///
    /// With `healing`, a refresh was cut short, and may have entered changes in the
    /// snapshot that it never queued, so every track counts as changed.
    fn rebuild_full(&self, healing: bool) -> Result<()> {
        if self.force_rebuild_error.load(Ordering::Acquire) {
            return Err(CoreError::DerivedStateStale(
                "forced refresh failure".to_string(),
            ));
        }
        let Rendered { entries, snapshot } = self
            .pool
            .with(|db| Self::render_entries(db, &self.template, &self.config))?;
        let mut snap = crate::lock::lock_or_flag(&self.snapshot, &self.needs_rebuild, "snapshot");
        let mut alloc = crate::lock::lock_or_flag(&self.inodes, &self.needs_rebuild, "inodes");
        let tree = VirtualTree::build_with_ci(&entries, &mut alloc, self.config.case_insensitive);
        let old_tree = self.tree.load_full();
        // The old tree has a say too: what a refresh that was cut short took out of the
        // snapshot is still in there.
        let mut shown = old_tree.track_ids();
        let stale: Vec<i64> = (snap.ids().chain(snapshot.ids()))
            .chain(shown.iter().copied())
            .filter(|&id| healing || snap.version(id) != snapshot.version(id))
            .collect();
        shown.extend(tree.track_ids());
        let shown: Vec<i64> = shown.into_iter().collect();
        let changed_folders = self.queue_invalidations(&old_tree, &tree, &alloc, stale, &shown);
        *snap = snapshot;
        alloc.prune_retired(&tree);
        self.publish_tree(tree, &changed_folders);
        Ok(())
    }

    /// Put in the queue what a kernel may have cached that is not so once `new` is out: the
    /// pages and attributes of the `stale` tracks, the names that led to a `moved` one
    /// and no longer do, and the attributes of the folders that changed. Returns the folders whose entries are not the same in both trees.
    ///
    /// `moved` has to name every track that has another place in `new`, or none, and also
    /// those that are only in `new`: a folder to which a song was added has lost no name.
    ///
    /// To be called before `new` is published, and under the locks that the snapshot is
    /// changed under. Once either is done, comparing again finds nothing, so a refresh that
    /// was cut short after that could never say what it had changed. The queue can.
    fn queue_invalidations(
        &self,
        old: &VirtualTree,
        new: &VirtualTree,
        alloc: &InodeAllocator,
        mut stale: Vec<i64>,
        moved: &[i64],
    ) -> Vec<u64> {
        let gone = old.names_gone_from(new, moved.iter().copied());
        let came = new.names_gone_from(old, moved.iter().copied());
        let mut changed_folders: Vec<u64> = (gone.iter().chain(&came))
            .map(|&(parent, _)| parent)
            .collect();
        changed_folders.sort_unstable();
        changed_folders.dedup();
        let names = (gone.into_iter()).map(|(parent, name)| Invalidation::Name { parent, name });
        stale.sort_unstable();
        stale.dedup();
        // From the allocator, since a hidden track is in neither tree.
        let files = (stale.into_iter())
            .filter_map(|id| alloc.inode_of(id))
            .map(|inode| Invalidation::File { inode });
        // Not one that is new, or gone.
        let folders = (changed_folders.iter())
            .filter(|&&inode| old.is_dir(inode) && new.is_dir(inode))
            .map(|&inode| Invalidation::Folder { inode });
        crate::lock::lock_recover(&self.undelivered, "undelivered")
            .extend(names.chain(files).chain(folders));
        changed_folders
    }

    /// Full rebuild used to self-heal after a poisoned VFS-state lock: rebuild
    /// from the DB, publish the tree, diff for cache invalidation, and clear the
    /// flag. Bypasses the poll gates (the caller checks `needs_rebuild`).
    pub(crate) fn force_full_rebuild(
        &self,
        on_changed: &mut impl FnMut(Invalidation),
    ) -> Result<bool> {
        // Read data_version before rebuilding so a successful self-heal also advances
        // the poll stamp: a write that commits mid-rebuild then leaves a newer version
        // for the next poll (one extra rebuild, never a skipped change), rather than
        // forcing an unconditional rebuild on every subsequent poll.
        let version = self.pool.with_poll(|db| Ok(db.data_version()?))?;
        let new_seq = self
            .pool
            .with_poll(|db| Ok(db.changelog_since(i64::MAX)?.max_seq))?;
        // Consume the rebuild request before touching VFS state: a re-poison that
        // re-raises `needs_rebuild` while the rebuild below runs then survives for
        // the next poll instead of being clobbered by a trailing unconditional clear
        // (#369). On success we never clear again, so a concurrent re-raise persists.
        let mut request = RebuildRequest {
            flag: &self.needs_rebuild,
            pending: self.needs_rebuild.swap(false, Ordering::AcqRel),
        };
        self.rebuild_full(request.pending)?;
        request.pending = false;
        self.tell_of_full_rebuild(on_changed);
        self.last_seq.store(new_seq, Ordering::Release);
        self.last_data_version.store(version, Ordering::Release);
        self.refresh_gen.fetch_add(1, Ordering::AcqRel);
        self.stamp_successful_poll();
        Ok(true)
    }

    /// Drop the cached layouts of tracks that a full rebuild found gone, and pass on what it
    /// changed.
    fn tell_of_full_rebuild(&self, on_changed: &mut impl FnMut(Invalidation)) {
        let live = self.tree.load().track_ids();
        self.cache.retain(&live);
        self.size_cache.retain(|k, _| live.contains(k));
        self.retire_and_notify(on_changed);
    }

    /// Changelog-driven incremental rebuild (#69): read only the changelog rows past
    /// `last_seq`, render only changed/added tracks, mutate the snapshot in place,
    /// and apply the delta to the tree. `Ok(None)` = the ring pruned past our
    /// watermark (or was externally truncated); the caller falls back to the full
    /// scan path. The tree is published here on success.
    fn rebuild_incremental(&self) -> Result<Option<IncrementalOutcome>> {
        if self.force_rebuild_error.load(Ordering::Acquire) {
            return Err(CoreError::DerivedStateStale(
                "forced refresh failure".to_string(),
            ));
        }
        let last_seq = self.last_seq.load(Ordering::Acquire);

        // Phase 1 (DB, no VFS locks): changelog + live render keys.
        let (log, keys) = self.pool.with(|db| {
            let log = db.changelog_since(last_seq)?;
            let keys = db.render_keys_for(&log.changed_ids)?;
            Ok::<_, CoreError>((log, keys))
        })?;
        // Gap iff changes may have been pruned past the watermark: an empty ring,
        // since something was committed and it does not say what, or a retained window
        // that no longer reaches back to the watermark (min_seq > last_seq + 1; equality
        // is an adjacent — contiguous — read, not a gap). musefs never empties a ring
        // that has filled, so an empty one was emptied from outside, or belongs to a
        // store that is new or just migrated, where a rebuild is cheap or due. It is a
        // gap whatever the watermark says: the rebuild that follows one sets it to 0, and
        // a ring emptied a second time was then taken for no change. A row naming no readable
        // track is one too (#760): whatever it recorded is lost to this read, and
        // the full rebuild is what recovers it without re-reading the row forever.
        let gap = log.malformed || log.max_seq == 0 || log.min_seq > last_seq + 1;
        if gap {
            return Ok(None);
        }
        let new_seq = log.max_seq.max(last_seq);

        // Phase 2 (short snapshot lock): prior states of just the changelog ids.
        let prev_states: std::collections::HashMap<i64, TrackRenderState> = {
            let snap = crate::lock::lock_or_flag(&self.snapshot, &self.needs_rebuild, "snapshot");
            log.changed_ids
                .iter()
                .filter_map(|id| snap.shown.get(id).map(|s| (*id, s.clone())))
                .collect()
        };
        let mut change = partition_changelog(&prev_states, &log.changed_ids, &keys);

        // Phase 3 (DB, no VFS locks): render changed ∪ added.
        let mut to_render: Vec<i64> = change.changed.clone();
        to_render.extend(change.added.iter().copied());
        let key_of: std::collections::HashMap<i64, (i64, &'static str)> =
            keys.iter().map(|&(id, cv, ext)| (id, (cv, ext))).collect();
        let new_states: std::collections::HashMap<i64, TrackRenderState> = if to_render.is_empty() {
            std::collections::HashMap::new()
        } else {
            let mut tags_by_track = self.pool.with(|db| Ok(db.tags_for_tracks(&to_render)?))?;
            to_render
                .iter()
                .filter_map(|&id| {
                    let (cv, extension) = key_of[&id];
                    let tags = tags_by_track.remove(&id).unwrap_or_default();
                    Self::render_one(&self.template, &self.config, extension, &tags).map(|path| {
                        (
                            id,
                            TrackRenderState {
                                content_version: cv,
                                extension,
                                path: Arc::from(path),
                            },
                        )
                    })
                })
                .collect()
        };

        // Reconcile `skip_on_missing` drops: a `changed`/`added` id that rendered
        // nothing (`render_one` -> None) produced no `new_states` entry. A changed
        // id was materialized before, so it becomes a removal; an added id never
        // was, so it just disappears from the change set. Keeps the change set and
        // `new_states` agreeing for `apply_changes` and the snapshot mutation below.
        //
        // An id that was not in the tree before is stale as well: it may be one that was
        // hidden, and is still being read through a handle from before that.
        let mut stale = change.added.clone();
        let mut vanished = Vec::new();
        change.changed.retain(|id| {
            if new_states.contains_key(id) {
                true
            } else {
                vanished.push(*id);
                false
            }
        });
        change.added.retain(|id| new_states.contains_key(id));
        change.removed.extend(vanished);

        // Phase 4 (snapshot + inodes locks, pure CPU): mutate in place, apply delta.
        let mut snap = crate::lock::lock_or_flag(&self.snapshot, &self.needs_rebuild, "snapshot");
        for id in &change.removed {
            snap.shown.remove(id);
        }
        for (&id, state) in &new_states {
            let old = snap.shown.insert(id, state.clone());
            if old.is_some_and(|old| old.content_version != state.content_version) {
                stale.push(id);
            }
        }
        stale.extend(&change.removed);
        // A track that was hidden and is now deleted is in neither the tree nor the
        // store, so the change set has nothing on it. So every deleted one is added here.
        // One that the change set does have is then named twice, which does no harm.
        let mut removed = change.removed.clone();
        for id in &log.changed_ids {
            snap.hidden.remove(id);
            if !key_of.contains_key(id) {
                stale.push(*id);
                removed.push(*id);
            }
        }
        for (&id, &(content_version, _)) in &key_of {
            if !snap.shown.contains_key(&id) {
                snap.hidden.insert(id, content_version);
            }
        }

        let mut alloc = crate::lock::lock_or_flag(&self.inodes, &self.needs_rebuild, "inodes");
        let old_tree = self.tree.load_full();
        let mut tree = old_tree.tree.clone(); // O(1) im clone
        let mut moved: Vec<i64> = change
            .changed
            .iter()
            .chain(&change.removed)
            .copied()
            .collect();
        let applied = if self.force_apply_fail.swap(false, Ordering::AcqRel) {
            Err(crate::tree::RebuildError::TestInjected) // test injection
        } else {
            tree.apply_changes_reinserting(
                &snap.shown,
                &change.changed,
                &change.added,
                &change.removed,
                &mut alloc,
                &mut moved,
            )
        };
        #[allow(clippy::single_match_else)]
        let (tree, moved) = match applied {
            Ok(_) => {
                #[cfg(debug_assertions)]
                {
                    let mut ref_alloc = alloc.clone();
                    let mut entries: Vec<(i64, Arc<str>)> = snap
                        .shown
                        .iter()
                        .map(|(&id, s)| (id, Arc::clone(&s.path)))
                        .collect();
                    entries.sort_by_key(|(id, _)| *id);
                    let reference = VirtualTree::build_with_ci(
                        &entries,
                        &mut ref_alloc,
                        self.config.case_insensitive,
                    );
                    debug_assert!(
                        tree.equiv(&reference),
                        "incremental tree diverged from build_with"
                    );
                }
                (tree, moved)
            }
            Err(reason) => {
                crate::refresh_warn!(
                    "incremental tree mutation failed ({reason:?}); falling back to full rebuild"
                );
                let mut entries: Vec<(i64, Arc<str>)> = snap
                    .shown
                    .iter()
                    .map(|(&id, s)| (id, Arc::clone(&s.path)))
                    .collect();
                entries.sort_by_key(|(id, _)| *id);
                let tree =
                    VirtualTree::build_with_ci(&entries, &mut alloc, self.config.case_insensitive);
                // Every track has to be checked, not only those that were to move.
                let mut shown = old_tree.track_ids();
                shown.extend(tree.track_ids());
                (tree, shown.into_iter().collect())
            }
        };
        let changed_folders = self.queue_invalidations(&old_tree, &tree, &alloc, stale, &moved);
        alloc.prune_retired(&tree);
        self.publish_tree(tree, &changed_folders);
        drop(alloc);
        drop(snap);
        Ok(Some(IncrementalOutcome {
            removed,
            any_logged: !log.changed_ids.is_empty(),
            new_seq,
        }))
    }

    // Lock order: acquire a DbPool connection (`pool.with`/`with_poll`) FIRST, then
    // any in-memory lock (`inodes`, the header cache's shards). Both rebuild paths
    // (`rebuild_full`, `rebuild_incremental`) release the pool connection before
    // locking `inodes`, so the order is uniform: a pool connection is never held
    // around an in-memory lock. `handles` is a lock-free
    // `sharded_slab::Slab`: its `get` guard is cloned-from and dropped before any
    // pool call, so it never participates in lock ordering. Slab keys are
    // generation-encoded, so a reused slot produces a different key; a stale `fh`
    // therefore returns `None` from `get` and falls back to inode resolution rather
    // than aliasing a recycled handle (ABA-safe). `size_cache` is a `DashMap`
    // whose per-shard guards are taken and released per op (the `*e` copy drops
    // the read guard before the `insert`; `retain` is never called while a `Ref`
    // is held), so it imposes no problematic lock ordering / no cross-lock cycle.

    /// The shared debounce/backoff gate: `true` when a `data_version` poll
    /// should be skipped because the poll interval hasn't elapsed since the last
    /// poll, or the retry backoff hasn't elapsed since the last failed refresh.
    /// The single source for both `poll_due` (the advisory dispatch-thread
    /// pre-check) and `poll_refresh_notify` (the authoritative gate), so the two
    /// can't drift out of sync (#89). Advisory-cheap: lock + `Instant::elapsed`,
    /// no DB access.
    fn poll_debounced(&self) -> bool {
        if !self.poll_interval.is_zero()
            && crate::lock::lock_recover(&self.last_poll, "last_poll").elapsed()
                < self.poll_interval
        {
            return true;
        }
        if let Some(last_failed) =
            *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh")
            && last_failed.elapsed() < self.refresh_retry_backoff
        {
            return true;
        }
        false
    }

    /// Cheap, synchronous "is a `data_version` poll worth dispatching?" predicate
    /// for the FUSE dispatch thread to gate `fire_poll_refresh` on, so a
    /// metadata-op storm doesn't flood the worker pool with no-op poll tasks (#89).
    /// Shares the `poll_debounced` gate with `poll_refresh_notify`. Advisory only:
    /// no DB access, no `data_version` read, no rebuild. A stale `true` costs at
    /// most one task the inner gate short-circuits, and `needs_rebuild` is checked
    /// first so a self-heal is never debounced away.
    pub fn poll_due(&self) -> bool {
        if self.needs_rebuild.load(Ordering::Acquire) {
            return true;
        }
        !self.poll_debounced()
    }

    /// How long until a mount that nobody uses should look for edits: zero if it is due.
    /// It counts from the end of the last look, whoever started that one.
    pub fn until_next_look(&self) -> Duration {
        let last = *crate::lock::lock_recover(&self.last_look, "last_look");
        until_next_look(self.poll_interval, last, Instant::now())
    }

    /// How long to leave a look that was just started before asking
    /// [`until_next_look`](Self::until_next_look) again, which does not know of it until it
    /// has ended. Never zero.
    pub fn look_again_after(&self) -> Duration {
        idle_look_interval(self.poll_interval).min(ONE_SECOND)
    }

    /// See `poll_refresh_notify`; this is the no-callback form.
    pub fn poll_refresh(&self) -> Result<bool> {
        self.poll_refresh_notify(|_: Invalidation| {})
    }

    /// Cheap check for external DB commits via `PRAGMA data_version`. On a change,
    /// rebuild the tree, prune cached resolutions to the live track set, invoke
    /// `on_changed` for everything a kernel may have cached that is no longer so (see
    /// [`Invalidation`]), then return `true`. The version stamp is committed only after
    /// a successful rebuild.
    ///
    /// Single-flighted: if a rebuild is already in progress, concurrent callers
    /// return `Ok(false)` immediately.
    pub fn poll_refresh_notify(&self, on_changed: impl FnMut(Invalidation)) -> Result<bool> {
        let mut failed = FailedLook {
            last: &self.last_look,
            armed: true,
        };
        let refreshed = self.refresh_if_edited(on_changed);
        failed.armed = refreshed.is_err();
        refreshed
    }

    fn refresh_if_edited(&self, mut on_changed: impl FnMut(Invalidation)) -> Result<bool> {
        // The debounce / backoff gate is shared with the cheap `poll_due`
        // pre-check the FUSE layer runs on the dispatch thread (#89).
        // A poisoned VFS-state lock scheduled a full rebuild: do it now,
        // bypassing the debounce / backoff / data_version gates (#96).
        if self.needs_rebuild.load(Ordering::Acquire) {
            // Single-flight with the same flag the normal path uses.
            if self
                .refreshing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Ok(false);
            }
            let _guard = RefreshGuard(&self.refreshing);
            self.finish_an_interrupted_refresh(&mut on_changed);
            return self.force_full_rebuild(&mut on_changed);
        }

        if self.poll_debounced() {
            return Ok(false);
        }
        // Stamp the failure on a broken data_version read too: it propagates before
        // the `refreshing` CAS, so without this stamp a persistently broken poll
        // connection re-dispatches a fast-failing poll on every metadata op, never
        // arming the backoff the rebuild-error paths below rely on (#369).
        let version_read = if self.force_poll_read_error.load(Ordering::Acquire) {
            Err(CoreError::DerivedStateStale(
                "forced poll-read failure".to_string(),
            ))
        } else {
            self.pool.with_poll(|db| Ok(db.data_version()?))
        };
        let version = match version_read {
            Ok(v) => v,
            Err(err) => {
                *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh") =
                    Some(std::time::Instant::now());
                return Err(err);
            }
        };
        if version == self.last_data_version.load(Ordering::Acquire) {
            self.stamp_successful_poll();
            return Ok(false);
        }
        // Single-flight: only the caller that flips the flag false->true rebuilds;
        // concurrent callers see it's being handled and return without duplicating
        // the O(library) work.
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }
        // The guard clears `refreshing` on every exit path (incl. panic).
        let _guard = RefreshGuard(&self.refreshing);
        self.finish_an_interrupted_refresh(&mut on_changed);

        // A folded tree can't use the incremental path (it navigates by exact
        // rendered name, which a merged/folded tree mismatches), so always
        // full-rebuild. This is intentional — NOT a changelog gap — so route
        // through force_full_rebuild to keep the gap counter and the "changelog
        // gap" diagnostics meaningful (the O(changed) fast path stays
        // case-sensitive-only).
        if self.config.case_insensitive {
            return self.force_full_rebuild(&mut on_changed);
        }

        match self.rebuild_incremental() {
            Ok(Some(out)) => {
                // O(changed) cache maintenance: drop exactly the removed tracks. No other
                // puts one back: see `uncache_if_gone`.
                for &id in &out.removed {
                    self.cache.remove(id);
                    self.size_cache.remove(&id);
                }
                // Any logged id, not just a ChangeSet entry: an open handle
                // caches its resolved layout — path and backing stamp included —
                // until the generation moves, and a retarget rewrites exactly
                // those while leaving the render key and content_version alone
                // (#679). Re-resolving is a cheap cache hit when nothing moved.
                if out.any_logged {
                    self.retire_and_notify(&mut on_changed);
                }
                self.last_seq.store(out.new_seq, Ordering::Release);
                self.last_data_version.store(version, Ordering::Release);
                if out.any_logged {
                    self.refresh_gen.fetch_add(1, Ordering::AcqRel);
                }
                self.stamp_successful_poll();
                Ok(true)
            }
            Ok(None) => {
                // Ring gap: the mount slept past CHANGELOG_CAP changes (or the ring
                // was truncated). Take the retained full path — correct by
                // construction, and a bulk change wants a full rebuild anyway.
                log::info!("changelog gap; falling back to full refresh");
                self.gap_fallbacks.fetch_add(1, Ordering::AcqRel);
                let new_seq = self
                    .pool
                    .with(|db| Ok(db.changelog_since(i64::MAX)?.max_seq))?;
                if let Err(err) = self.rebuild_full(false) {
                    *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh") =
                        Some(std::time::Instant::now());
                    return Err(err);
                }
                self.tell_of_full_rebuild(&mut on_changed);
                self.last_seq.store(new_seq, Ordering::Release);
                self.last_data_version.store(version, Ordering::Release);
                self.refresh_gen.fetch_add(1, Ordering::AcqRel);
                self.stamp_successful_poll();
                Ok(true)
            }
            Err(err) => {
                *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh") =
                    Some(std::time::Instant::now());
                Err(err)
            }
        }
    }

    /// Make open handles take up the new layouts, then have the kernel drop what it
    /// cached of the old: everything in the queue.
    ///
    /// The order is what keeps the old bytes from coming back (#838). A page that is
    /// dropped can be read again at once, and until the generation moves an open handle
    /// answers from its old layout; nothing would drop that page a second time. So the
    /// generation goes first, and any read that reaches musefs from then on is served
    /// the new layout. One that arrived before it is still waiting for its reply, with
    /// its pages locked, and the kernel waits for those before it drops them.
    ///
    /// The new tree is out before either, so what replaces a dropped name is new too.
    fn retire_and_notify(&self, on_changed: &mut impl FnMut(Invalidation)) {
        self.layout_gen.fetch_add(1, Ordering::AcqRel);
        // No lock is held while `on_changed` runs: it can wait for the kernel, and the
        // kernel for a read.
        let next = || crate::lock::lock_recover(&self.undelivered, "undelivered").pop_front();
        while let Some(what) = next() {
            let mut delivery = Delivery {
                queue: &self.undelivered,
                what: Some(what.clone()),
            };
            on_changed(what);
            delivery.what = None;
        }
    }

    /// Pass on what a refresh left in the queue because a panic cut it short. Neither the
    /// snapshot nor the tree has it any more, so no refresh after it would find it. This
    /// does not wait for the new refresh to work out: that can fail, again and again, and
    /// the tree that the queue belongs to is being served already.
    fn finish_an_interrupted_refresh(&self, on_changed: &mut impl FnMut(Invalidation)) {
        if !crate::lock::lock_recover(&self.undelivered, "undelivered").is_empty() {
            self.retire_and_notify(on_changed);
        }
    }

    fn stamp_successful_poll(&self) {
        if !self.poll_interval.is_zero() {
            *crate::lock::lock_recover(&self.last_poll, "last_poll") = std::time::Instant::now();
        }
        *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh") = None;
        *crate::lock::lock_recover(&self.last_look, "last_look") = LastLook::now(false);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn force_rebuild_errors_for_test(&self, fail: bool) {
        self.force_rebuild_error.store(fail, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn force_poll_read_errors_for_test(&self, fail: bool) {
        self.force_poll_read_error.store(fail, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn force_apply_failure_for_test(&self, on: bool) {
        self.force_apply_fail.store(on, Ordering::Release);
    }

    /// Force the next `count` binary-tag `content_version` guard checks in
    /// `read_into` to report a stale layout, as if a writer re-tagged this track
    /// between every retry. Used to exercise the retry-exhaustion bound.
    #[cfg(test)]
    pub(crate) fn force_version_mismatches_for_test(&self, count: u64) {
        self.force_version_mismatch.store(count, Ordering::Release);
    }

    /// How many polls took the changelog-gap full-rebuild path. Test-only
    /// observability: the gap and incremental paths produce identical trees, so
    /// only this counter distinguishes them.
    #[cfg(any(test, feature = "test-support"))]
    pub fn gap_fallbacks_for_test(&self) -> u64 {
        self.gap_fallbacks.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_needs_rebuild_for_test(&self) {
        self.needs_rebuild
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn needs_rebuild_is_set_for_test(&self) -> bool {
        self.needs_rebuild
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether a refresh is under way. It is from before the new tree is published
    /// until every notification has been sent, so a caller that sees its change in
    /// the tree and then `false` here knows that the refresh is over.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refresh_in_progress_for_test(&self) -> bool {
        self.refreshing.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn lookup_track_inode_for_test(&self, track_id: i64) -> Option<u64> {
        self.tree.load().inode_of_track(track_id)
    }

    /// When the last look for edits ended, if it failed. A test that sees this move has seen
    /// another try.
    #[cfg(any(test, feature = "test-support"))]
    pub fn last_failed_look_for_test(&self) -> Option<Instant> {
        let last = *crate::lock::lock_recover(&self.last_look, "last_look");
        last.failed.then_some(last.ended)
    }

    /// When the last look for edits ended, whether it failed or not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn last_look_for_test(&self) -> Instant {
        crate::lock::lock_recover(&self.last_look, "last_look").ended
    }

    /// Backdates `last_poll` so the next `poll_refresh` is past the debounce
    /// window, letting tests cross the window deterministically without sleeping.
    #[cfg(any(test, feature = "test-support"))]
    pub fn expire_poll_debounce_for_test(&self) {
        let past = std::time::Instant::now()
            .checked_sub(self.poll_interval)
            .expect("poll_interval exceeds monotonic clock base; cannot backdate last_poll");
        *crate::lock::lock_recover(&self.last_poll, "last_poll") = past;
    }

    /// Stamps a failed-refresh time of "now" so the backoff gate is active, for
    /// tests exercising `poll_due`'s backoff branch without a real failure.
    #[cfg(test)]
    pub(crate) fn fail_refresh_now_for_test(&self) {
        *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh") =
            Some(std::time::Instant::now());
    }

    /// Backdates the failed-refresh stamp past the retry-backoff window so the
    /// backoff gate no longer blocks (companion to `expire_poll_debounce_for_test`).
    #[cfg(test)]
    pub(crate) fn expire_refresh_backoff_for_test(&self) {
        let past = std::time::Instant::now()
            .checked_sub(self.refresh_retry_backoff)
            .expect("refresh_retry_backoff exceeds monotonic clock base");
        *crate::lock::lock_recover(&self.last_failed_refresh, "last_failed_refresh") = Some(past);
    }
}
