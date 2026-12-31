# Guarantees

What musefs promises, how far each promise goes, and the tests that show it holds. The
rest of the test suite asks whether the code does what it was written to do. These ask
whether what comes out is what was promised, which is how most of the faults found in
the reviews before 2.0.0 had stayed hidden
([#861](https://github.com/Sohex/musefs/issues/861)).

Use this page in two ways:

- **When you change something**, ask which of these it touches, and how else they could
  break. Look for other ways to break the same promise, not only for the same code
  elsewhere.
- **When you add a promise**, to the docs or a flag's help, add it here with a test. The
  test compares with something that does not share the code it checks.

`scripts/check_guarantees.py` runs in CI. It fails when a guarantee has no test, or names
one that does not exist or that no pull request runs.

## The originals

### The files of the library stay as they are

Whatever musefs is told to do, it opens them only to read. No command and no program that
uses the mount changes a file or folder of the library: not its bytes, name, times, mode,
owner or attributes.

**Limits**

- Reading a file moves its access time, on a filesystem that keeps those.
- musefs writes the store where you put it, with SQLite's files beside it, and so does
  `migrate` with its snapshot, which goes beside the store unless `--snapshot` says
  otherwise. If that is a folder of the library, the folder gets those files, and its times
  change. The files that were there do not.
- It is about musefs. The plugins read too, but the programs that they belong to write to
  files as they are set up to ([beets](../integrations/beets.md#never-writing-to-your-backing-audio-files),
  [Lidarr](../integrations/lidarr.md), Picard when you save).
- With hard links, as `musefs-lidarr-import` makes on request, a program that writes to one
  name changes the other. musefs itself writes only to the store, and to the files that
  SQLite keeps beside it, for which SQLite goes by the name alone (`library.db-wal`,
  `-shm` and `-journal`). If a hard link or a symlink has such a name, neither
  musefs nor a plugin opens the store. That can be the store's own, to which a backup has
  made a hard link: it may hold the latest changes, so what they say is to put a copy in its
  place, not to move it away. Nor do they beside any other file that they can tell is
  not SQLite's, by how it begins or, for `-shm`, by its size, since SQLite's locks would be
  lost if they opened it. So a file with no other name can pass for SQLite's: a `-shm` of a
  multiple of 4096 bytes, or a `-wal` or `-journal` that begins with zeros. musefs looks right
  before SQLite opens the store, and `migrate` again after its question. What gets such a name in
  the instant between the look and SQLite is not seen. A program that opens it without them has no such
  check.

**Tests**

- `musefs/tests/originals.rs::whatever_musefs_does_the_originals_stay_as_they_are`: every
  command, every way to serve, and everything that would change a file tried through the
  mount. The filesystem is the judge: the ctime of no file may move.
- `musefs/tests/cli_process.rs::a_store_is_where_db_says_whatever_its_name`
- `musefs/tests/originals.rs::a_song_that_is_linked_where_sqlite_writes_stays_as_it_is`: with
  every command, and `contrib/python-musefs/tests/test_side_files.py::test_a_file_that_is_not_sqlites_is_left_alone`
  for the plugins.
- `musefs-db/src/side_files.rs::however_the_path_is_written_what_is_beside_the_store_is_seen`
- `musefs-db/src/migrate.rs::what_is_put_beside_the_store_after_it_was_opened_is_seen`
- `musefs-db/src/side_files.rs::a_store_whose_log_is_a_hard_link_opens_with_all_in_it_as_the_refusal_says`,
  and `contrib/python-musefs/tests/test_side_files.py::test_a_log_that_is_a_hard_link_keeps_its_changes_as_the_refusal_says`
- `musefs/tests/migrate_killed.rs::a_kill_leaves_a_store_or_a_snapshot_that_is_whole`: what
  SQLite itself leaves there does not keep the store shut.
- `musefs-fuse/tests/read_consistency.rs::write_ops_are_refused_on_read_only_mount`

## The mount

### After a refresh, a read gets the file as the store now describes it, or fails

No read after it mixes the old version of a file with the new. A name leads to the track that has
it now, a name that is gone is gone, and a file that was open before the refresh goes on
being the same track, under whatever name it has, or none if `--skip-on-missing` has
hidden it. That holds for what the kernel had
cached too, with `--keep-cache` and without.

**Limits**

- Between a writer's commit and the end of the refresh that picks it up, a read may get
  either version, and one large read may get part of each: some of its pages can be in the
  kernel's cache from before, while the rest are read anew. The mount checks for edits every
  `--poll-interval-ms`, even when idle, counted from the end of the last successful check. With `0`, an idle mount
  checks once a second. After a failed check it tries again within about a second. A running refresh or a scheduling
  delay can postpone a check.
- It is about changes that the store records. A backing file that is rewritten is
  noticed when musefs next checks it, which is on every read that reaches musefs, but not
  on one that the kernel answers from its cache.
- That check goes by size, mtime, ctime and inode, and by the fingerprint if only ctime
  moved. The fingerprint samples the audio. A rewrite that keeps the size, puts the mtime
  back and falls between the samples is served until a `revalidate --checksum full` finds
  it ([Freshness](../architecture/tree-scanning.md#freshness-two-version-counters)). That
  pass has to be the first one since the rewrite: one that goes by the fingerprint records
  the new ctime, and the file then looks unchanged to the next, which does not read a file
  again whose size, mtime, ctime and inode are the stored ones and that has all its
  checksums.
- With kernel passthrough, a `--mode structure-only` file is checked when it is opened,
  and not again.
- A folder that was opened before the refresh is listed to its end as it was. The names
  that are gone lead nowhere.
- If the kernel refuses to drop what it has cached, it can go on serving that. The log
  says so (`the kernel would not drop …`).
- The order of events that this rests on is that of the Linux kernel. The tests run on
  FreeBSD too.
- On macOS it does not hold. macFUSE cannot be told to drop what it has cached, so a file can stay
  as it was, and nothing tests a mount there ([more](../guide/installation.md#macos)).
- On FreeBSD it does not hold with `--keep-cache`, which is off by default there, nor for a
  file that is mapped into memory. A name or a size can be late by the cache time. A
  program that has a file open while its original is replaced gets an I/O error when it
  opens it again, until it has closed it ([why](../guide/installation.md#freebsd)).

**Tests**

- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind`: random edits,
  with files held open and read during the refresh, compared with a second musefs that has
  no kernel in front of it.
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind_without_keep_cache`
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind_on_one_worker`
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind_when_names_fold`
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind_when_the_change_log_ran_out`
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind_when_tracks_are_hidden`
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind_when_tracks_are_hidden_and_the_log_ran_out`
- `musefs-fuse/tests/idle_mount.rs::the_first_listing_after_an_edit_has_the_new_name`: nothing touches the mount until
  the refresh is over.
- `musefs-fuse/tests/idle_mount.rs::the_first_listing_after_an_edit_has_the_new_name_with_an_interval_of_zero`
- `musefs-fuse/tests/idle_mount.rs::an_idle_mount_looks_as_often_as_it_is_told_to`
- `musefs-fuse/tests/idle_mount.rs::an_idle_mount_tries_a_failed_refresh_again`
- `musefs-fuse/tests/idle_mount.rs::an_idle_mount_that_folds_case_tries_a_failed_refresh_again`
- `musefs-fuse/tests/idle_mount.rs::an_idle_mount_tries_the_rebuild_after_a_poisoned_lock_again`
- `musefs-fuse/tests/held_dir_refresh.rs::a_held_directory_reread_after_a_refresh_cannot_point_a_name_at_another_track`
- `musefs-core/tests/facade.rs::a_handle_is_ahead_of_the_notifications_of_a_refresh`
- `musefs-core/tests/facade.rs::a_handle_is_ahead_of_the_notifications_of_a_full_rebuild`
- `musefs-core/tests/facade.rs::a_change_to_a_hidden_track_is_reported_by_a_refresh`
- `musefs-core/tests/facade.rs::a_change_to_a_hidden_track_is_reported_by_a_full_rebuild`
- `musefs-core/src/facade/tests.rs::an_old_layout_that_is_published_late_is_resolved_again`
- `musefs-core/src/facade/tests.rs::a_rebuild_that_heals_reports_every_track`
- `musefs-core/src/facade/tests.rs::a_handle_fails_once_its_file_is_not_the_one_that_the_row_describes`
- `musefs-core/tests/facade.rs::a_report_of_a_refresh_that_is_cut_short_is_finished`
- `musefs-core/tests/facade.rs::a_report_of_a_full_rebuild_that_is_cut_short_is_finished`
- `musefs-core/tests/facade.rs::a_hidden_track_keeps_its_inode_whatever_its_id`
- `musefs-core/src/tree.rs::edits_among_names_that_look_like_ranks_match_a_new_tree`: random
  changes to the tree, compared with one that is built anew.
- `musefs-core/tests/checksums.rs::a_full_hash_that_differs_outranks_an_equal_fingerprint`
- `musefs-core/tests/checksums.rs::a_first_full_hash_finds_what_the_fingerprint_misses`
- `musefs-core/tests/checksums.rs::a_fingerprint_that_differs_outranks_an_equal_stamp`
- `musefs-core/tests/checksums.rs::a_header_that_is_copied_when_serving_is_in_the_fingerprint`

### A served file's mtime moves when its bytes change, and only then

Programs that compare size and mtime, such as rsync, Syncthing and media servers, see
every change that the store records, and are not sent back to files that did not change.

**Limits**

- It is about `--mode synthesis`. A `structure-only` file has the mtime of its backing
  file.
- The change may show only in the nanoseconds
  ([why](../architecture/serving.md#what-a-synthesized-files-timestamp-promises)). A
  program that drops those can miss one.
- "Only then" allows for doubt: where musefs cannot tell whether the bytes changed, the
  mtime moves. That happens once per file on the first `revalidate` after the upgrade to
  2.0.0, when the ctime of a file with a full hash moved and the next scan computes
  only its fingerprint, and when the ctime moved and the next scan computes the first full
  hash.
- A program that writes a tag or a picture to the store counts as changing it, also when it
  writes what was there.

**Tests**

- `musefs-db/tests/triggers.rs::updated_at_never_moves_without_content_version`
- `musefs-db/tests/triggers.rs::every_column_the_upsert_writes_moves_updated_at_when_it_changes`
- `musefs-db/tests/triggers.rs::a_ctime_only_restamp_bumps_unless_a_checksum_proves_the_bytes_unchanged`
- `musefs-db/tests/triggers.rs::a_differing_checksum_bumps_whatever_the_stamp_says`
- `musefs-core/src/scan/hardening_tests.rs::reprobing_an_unchanged_flac_leaves_its_served_mtime_alone`
- `musefs-fuse/tests/coherence.rs::a_refresh_leaves_nothing_old_behind`: compares the mtime
  of every file after each refresh as well.

### A folder's mtime moves when its entries change, and only then

When a refresh adds, removes or renames something in a folder, or puts another file or folder
under one of its names, the folder gets a time later than any before. So an NFS client that has
listed it notices that its list is out of date. The kernel drops the old time as soon as the
refresh is done, however long `--attr-ttl-ms` lets it keep one.

**Limits**

- A new mount starts every folder at the time that it was opened.
- A retag that changes no name moves the time of the file, in synthesis mode, and not that of its
  folder.
- If the clock is set back, the times of folders that change run ahead of it until it has caught up.
- Two changes in quick succession can be a nanosecond apart. A program that keeps times less
  exactly can take them for one.
- If the kernel refuses to drop what it has cached, the old time can last for `--attr-ttl-ms`. The log
  says so (`the kernel would not drop …`).
- What a client does with the time is up to it. Over SMB, it can go on listing [the old
  names](../guide/mounting.md#over-smb).

**Tests**

- `musefs-core/src/facade/tests.rs::a_folders_time_moves_when_what_it_lists_changes_and_only_then`:
  random edits, with every folder's listing compared before and after.
- `musefs-core/src/facade/tests.rs::a_song_that_is_only_added_moves_the_time_of_its_folder`
- `musefs-core/src/facade/tests.rs::a_retag_that_changes_no_name_leaves_the_time_of_the_folder`
- `musefs-core/src/facade/tests.rs::a_folders_time_is_later_after_each_change_whatever_the_clock_says`
- `musefs-fuse/tests/folder_times.rs::a_new_song_moves_the_time_of_a_folder_that_the_kernel_has_cached`:
  with a cache time of a minute.
- `musefs/tests/network_share.rs::over_nfs_4_2`: a client that had listed the folder sees a retag
  and a new song.
- `musefs/tests/network_share.rs::over_nfs_3`

### A slow disk does not hold up the rest of the mount

While musefs lists, reads or closes files on a disk that takes its time, a file on another
disk plays on, and everything else is answered. A command that writes to the store does not
wait for the files that a scan is reading.

**Limits**

- One worker is always left for reads, but only of two or more. With `--workers 1`, a file
  that takes long to open holds up whatever comes after it.
- A read waits if as many reads as there are workers are waiting for the slow disk. The
  default is two workers for each CPU.
- What is not a read shares the other workers. If all of them wait for the disk, so does
  the next `open` or `stat`, until one is done.
- A scan looks once more, while it has the store locked, at files that may have moved. On a
  busy disk, one look waits for the reads before it, and a writer with it.
- The kernel stops sending requests that a program has not asked for, such as read-ahead,
  while too many are under way (`--max-background`).

**Tests**

- `musefs-fuse/tests/slow_disks.rs::a_listing_on_a_slow_disk_does_not_hold_up_playback`:
  a disk that takes 20 ms for everything, on 1, 4 and 64 workers.
- `musefs-fuse/tests/slow_disks.rs::reads_from_a_slow_disk_do_not_stop_everything_else`
- `musefs-fuse/tests/slow_disks.rs::closing_a_file_on_a_slow_disk_does_not_hold_up_the_mount`
- `musefs-fuse/tests/slow_disks.rs::confirming_moved_files_on_a_slow_disk_does_not_lock_the_store`

### With `--allow-other`, other accounts can use the mount, as far as its modes let them

With `--allow-other`, `--owner` or `--group`, every account of the machine can list and read
what the owner and mode bits that the mount shows allow it. Without them, only the account that
mounted can.

**Limits**

- Root can read everything on such a mount, whatever the modes are.
- The default modes let everyone read. `--file-mode` and `--dir-mode` restrict that.
- An account other than root can only mount so if `/etc/fuse.conf` has `user_allow_other`.
- On macOS it does not hold. macFUSE ignores owners and groups, so the modes cannot reliably restrict
  access to particular users or groups. Without these flags root can read the mount too, and
  other accounts can get at what macFUSE has cached or what another program has open. Only a folder that
  the others cannot enter keeps them out ([how](../guide/installation.md#macos)).
- The test runs on Linux only.

**Tests**

- `musefs/tests/shared_mount.rs::other_accounts_get_in_as_far_as_the_modes_let_them`: an ordinary
  account mounts, and `cat` reads the song as that account, as root and as `nobody`.

### Memory does not grow with how long the mount runs

What musefs keeps depends on how large the library is, and on what is open right now. What
is closed, deleted or replaced goes.

**Limits**

- An open file holds its own header and a read-ahead buffer. An open folder holds its
  listing.
- The paths of folders that are gone stay until they outnumber those that are there, so that
  a folder which comes back has its old inode.
- The allocator and SQLite keep some of what is freed for the next use.
  [Memory footprint](../guide/tuning.md#memory-footprint) has the numbers.

**Tests**

- `musefs-fuse/tests/slow_disks.rs::what_is_in_memory_does_not_grow_over_a_long_run`:
  folders and files that stay open over 30 refreshes, with tracks renamed and deleted.
- `musefs-fuse/tests/slow_disks.rs::a_track_deleted_while_it_is_looked_up_is_not_kept`
- `musefs-core/src/facade/tests.rs::a_large_header_is_kept_and_built_once`
- `musefs-core/src/facade/tests.rs::headers_that_only_open_files_hold_are_counted`

## The store

### Curated tags and tracks go only when someone asked for that

A plain `scan` adds tracks and changes no tags of one that is there. `revalidate` changes
no tags, adds no track, and deletes none without `--prune`. A prune deletes the tracks of
files that are gone, or that musefs does not serve, under its target and nowhere else. All
of this holds while plugins, other scans and prunes write to the same store, and while
files move or drives come back.

**Limits**

- `scan --force` is how to ask for the file's own tags, and replaces the edited ones.
- A copy that is scanned while the original's drive is offline looks like a move, and
  takes the track with it ([Copies](../guide/moving-files.md#copies)).
- A prune takes a renamed file for a deleted one, if no `scan` has come before it
  ([#889](https://github.com/Sohex/musefs/issues/889)) or the scan could not read it. But it keeps the track
  if one of the audio files that it finds under its target has no track and may be the missing one: it has the same
  size, and the same modification time or stored inode ([#987](https://github.com/Sohex/musefs/issues/987)).
  That goes for a file that nobody can read as well. It lasts until the file has a track, whether or not the
  scan moved the old one to it.
- It does not see that of a file that was rewritten as well, that has another modification time and no
  stored inode to go by or is on another filesystem, or that is outside the target, excluded, or in a folder that
  cannot be read. A link that leads out of the target does not change that. Another file that happens to match keeps a
  track too, for good if no scan can take it. That goes for a renamed hard link as well, if every scan is with
  `--follow-symlinks`, which takes all names of a file for one.
- A file that was moved, and rewritten before the next scan, gets a new track, also if it was
  rewritten with the same tags in other bytes. A prune then deletes the old one.
- A later version that finds the start or the end of the audio elsewhere does not recognise the files
  concerned if they were moved since their last scan. If it only reads their tags in another way, it does.
- The tags stay with the name when a file takes the name of another one that has a track, as
  after renumbering an album. Then [it is refused](#a-track-is-not-given-the-file-of-another).
- A drive that is offline and has left files in its folder that are not hidden does not
  look offline, unless the folder is a target by itself.
- A drive that takes its folder with it when it is unplugged looks like a deleted folder
  to `--prune --recursive` ([what a prune keeps](../guide/maintenance.md#what-a-prune-keeps)).
- The last look at a file comes just before its track is deleted or moved. A file that
  comes back in the instant between the two is missed. A scan of it in that instant finds
  the track still there; the next one adds it again.
- Programs that write to the store without `musefs_common` have only the
  [store contract](../architecture/store.md#the-external-writer-contract) to hold them to
  this.

**Tests**

- `musefs-core/tests/fingerprints.rs::a_file_has_the_fingerprint_that_is_written_down`: moved files are
  recognised by it. The values are from a script that shares no code with musefs.
- `musefs-core/src/scan/second_writer_tests.rs::a_title_survives_whatever_scans_and_prunes_run_beside_it`:
  one program scans, revalidates and prunes without pause while another moves files and
  sets titles.
- `musefs-core/tests/another_tracks_file.rs::a_prune_keeps_the_track_of_a_moved_file_that_no_scan_could_read`
- `musefs-core/tests/another_tracks_file.rs::a_prune_keeps_the_track_of_a_moved_file_until_a_scan`
- `musefs-core/tests/another_tracks_file.rs::a_prune_that_follows_links_keeps_the_track_of_a_renamed_hard_link`
- `musefs-core/tests/another_tracks_file.rs::a_file_that_a_link_leads_to_outside_the_target_keeps_no_track`
- `musefs-core/tests/another_tracks_file.rs::an_unrelated_file_without_a_track_keeps_one_only_until_a_scan`
- `musefs-core/tests/another_tracks_file.rs::a_file_that_no_scan_takes_keeps_a_missing_track_for_good`
- `musefs-core/tests/another_tracks_file.rs::a_file_that_may_have_moved_is_no_sign_that_the_library_is_there`
- `musefs/tests/cli_process.rs::a_prune_that_keeps_a_track_for_a_file_without_one_says_so_and_exits_0`
- `musefs/tests/cli_process.rs::what_is_excluded_is_neither_updated_nor_pruned`
- `musefs/tests/cli_process.rs::a_target_in_what_another_leaves_out_is_refused_before_anything_is_written`
- `musefs/tests/cli_process.rs::a_track_that_is_excluded_does_not_move_to_another_file`
- `musefs/tests/cli_process.rs::a_track_that_is_excluded_by_way_of_a_dangling_link_is_not_pruned`
- `musefs-core/src/scan/second_writer_tests.rs::a_prune_deletes_what_the_shared_table_says`:
  a table of cases, with something else writing between the look and the delete.
- `contrib/python-musefs/tests/test_prune_cases.py::test_prune_missing_deletes_what_the_shared_table_says`:
  the same table, for `prune_missing`.
- `musefs-core/src/scan/second_writer_tests.rs::a_plain_scan_keeps_a_track_added_since_it_began`
- `musefs-core/src/scan/second_writer_tests.rs::a_revalidate_does_not_bring_back_a_deleted_track`
- `musefs-core/src/scan/second_writer_tests.rs::a_move_is_not_recognised_once_the_old_file_is_back`
- `musefs-core/src/scan/second_writer_tests.rs::a_prune_does_not_follow_a_link_out_of_its_target`
- `musefs-core/src/scan/second_writer_tests.rs::a_prune_keeps_a_track_that_was_tagged_since_it_began`
- `musefs-core/src/scan/second_writer_tests.rs::a_nested_target_without_any_of_its_files_is_kept`
- `musefs-core/src/scan/second_writer_tests.rs::a_nested_target_that_goes_during_the_prune_is_kept`
- `musefs-core/src/scan/second_writer_tests.rs::a_nested_target_with_only_a_file_out_of_reach_is_kept`
- `musefs-core/src/scan/second_writer_tests.rs::what_was_read_of_a_file_replaced_since_is_not_stored`
- `musefs-core/src/scan/second_writer_tests.rs::a_file_replaced_since_it_was_read_gets_no_track`
- `musefs-core/src/scan/second_writer_tests.rs::a_forced_scan_keeps_the_tags_of_a_file_replaced_since_it_was_read`
- `musefs-db/tests/tracks.rs::delete_track_if_spares_a_row_changed_since`
- `musefs-core/src/scan/ogg_probe_tests.rs::revalidate_prune_spares_a_refused_file_whose_track_was_edited_since`
- `musefs/tests/cli_process.rs::a_target_inside_another_is_covered_by_it`
- `musefs/tests/cli_process.rs::a_prune_does_nothing_while_a_target_is_missing`
- `musefs/tests/cli_process.rs::a_prune_does_not_follow_a_target_that_is_led_elsewhere`
- `musefs/tests/cli_process.rs::a_target_behind_a_folder_that_cannot_be_listed_is_pruned_once`

### A track is not given the file of another

When musefs has evidence that a file is not the song of its track, `revalidate` does not accept
the file for that track ([#890](https://github.com/Sohex/musefs/issues/890)). The evidence
is the fingerprints in the store: a track's file no longer has its stored fingerprint, and has that of
another track, or another track has the one that it had. Both files are logged,
the track counts as failed, and the rest goes on. The track keeps its old freshness stamp, so
[the mount's checks](#after-a-refresh-a-read-gets-the-file-as-the-store-now-describes-it-or-fails)
continue to apply. A prune keeps the track of a missing file while another one is refused for having that
file. A file that could not be read for this, and then can be, is not accepted either, nor is one that
changes in between. Nothing is pruned in such a run.

A changed file that cannot be read at all may be what another track had, if it has the size that the store has for that
track, and the same modification time or stored inode ([#935](https://github.com/Sohex/musefs/issues/935)).
That track is then neither updated nor pruned, so that its fingerprint is still there once the file can be read.
It is updated all the same if that leaves its fingerprint as it is. This only ever holds a track back: it
never gives one a file.

**Limits**

- Without such evidence a changed file is a new version of the same song. That goes for a file
  that was renamed and retagged, and for a song replaced by one that musefs has never seen.
- It goes too for two files that swapped names and were both rewritten with the same tags in other
  bytes. If only one was, both are refused if one pass checks both. As targets of their own, which is how
  the plugins name files, the rewritten one is accepted if it comes first, and then the other one as well.
- A track without a fingerprint gives no evidence: one scanned with `--checksum=none`, or one from
  1.3.0 until the first `revalidate`.
- Only the store and the files that one pass over one target updates are asked. A file that has no
  track yet is not, so `scan` comes first. Nothing is worked out across targets or runs, or with
  other programs that write meanwhile.
- If only the full hash differs, and not the fingerprint, the track is updated.
- A file that cannot be read passes for its own track's if it has the size and modification time of the
  song it replaced, even if its inode says otherwise. Songs of one length whose times were set alike can.
- It is not known for what it was if its size has changed, or its modification time where no inode is stored or it
  is on another filesystem, or if its size and times cannot be seen either.
- If the track that it had has no fingerprint, a prune still keeps that one, but the file is accepted for the
  other track once it can be read.
- If two tracks have identical files and one of the files is replaced, that one is refused too.
  If both are changed, one pass that reads both updates them, since neither has the song any
  more. As targets of their own, which is how the plugins name files, each is refused.

**Tests**

- `musefs-core/tests/another_tracks_file.rs::no_title_plays_another_song_whatever_is_renamed`:
  files are renamed at random between scans, revalidates and prunes. Each track is then played, and
  the number in its audio has to be that in its title.
- `musefs-core/tests/another_tracks_file.rs::two_files_that_swapped_names_are_refused_until_they_are_back`
- `musefs-core/tests/another_tracks_file.rs::a_renumbered_album_does_not_play_under_the_wrong_titles`
- `musefs-core/tests/another_tracks_file.rs::a_new_song_under_the_name_of_one_that_was_renamed_is_refused`
- `musefs-core/tests/another_tracks_file.rs::identical_files_are_refused_only_once_one_is_another`
- `musefs-core/src/scan/second_writer_tests.rs::a_file_replaced_since_it_was_decided_on_is_not_stored`
- `musefs-core/src/scan/second_writer_tests.rs::nothing_is_pruned_if_a_file_changed_since_it_was_decided_on`
- `musefs-core/src/scan/second_writer_tests.rs::nothing_is_pruned_if_a_refused_file_changed_since_it_was_decided_on`
- `musefs-core/src/scan/second_writer_tests.rs::a_file_that_could_not_be_checked_is_not_stored_and_nothing_is_pruned`
- `musefs-core/tests/another_tracks_file.rs::a_file_that_cannot_be_read_keeps_the_track_it_had`
- `musefs-core/tests/another_tracks_file.rs::a_chmod_holds_nothing_back`
- `musefs-core/tests/another_tracks_file.rs::an_unrelated_file_with_the_same_size_and_time_only_delays_a_track`
- `musefs-core/tests/another_tracks_file.rs::a_file_that_was_touched_after_its_rename_is_known_by_its_inode`
- `musefs-core/tests/another_tracks_file.rs::a_file_with_the_size_and_time_of_the_song_it_replaced_is_not_known`:
  the limit above.
- `musefs-core/tests/another_tracks_file.rs::an_update_without_checksums_does_not_clear_what_may_be_needed`
- `musefs-core/tests/another_tracks_file.rs::a_missing_track_without_a_fingerprint_is_kept_too`
- `musefs-core/tests/another_tracks_file.rs::a_file_that_was_read_and_is_no_song_holds_nothing_back`
- `musefs-core/tests/another_tracks_file.rs::the_track_of_an_unsupported_file_is_kept_for_one_that_cannot_be_read`
- `musefs/tests/cli_process.rs::a_revalidate_names_the_file_that_it_could_not_read_and_the_track_it_may_have_had`
- `musefs/tests/cli_process.rs::a_revalidate_of_swapped_files_names_them_and_exits_2`

### After `musefs migrate`, there is always a store or a snapshot that opens

The store is upgraded whole, with every row it had but those that `--repair` said it would
delete, or it is as it was, and the version before still opens it. That holds when the
upgrade fails, when it is killed, and for a store that something other than musefs has
changed. What someone else added to the store, or changed in how its tables are defined, is
never lost with the old tables: the upgrade is refused. A file under the snapshot's name is a whole copy of the store as it was. No file
that `migrate` did not make is changed or deleted. A database that is not a musefs store,
or one of another version, is left as it was by every other command too.

**Limits**

- `--no-snapshot` leaves no way back once the upgrade has succeeded.
- A snapshot of a store that is damaged is damaged too.
- The tests kill the process, not the machine. For a power cut, this relies on SQLite,
  and on the disk keeping what it says it has written.
- `--repair` deletes one row of a path stored twice, and what is wrong with more than how
  it is filed
  ([rows the new schema refuses](../guide/upgrading.md#rows-the-new-schema-refuses)).

**Tests**

- `musefs-cli/tests/migrate_safety.rs::a_store_is_upgraded_whole_or_left_as_it_was`:
  random stores of every older version, with damage, foreign tables, odd snapshot names
  and files that look like leftovers.
- `musefs/tests/migrate_killed.rs::a_kill_leaves_a_store_or_a_snapshot_that_is_whole`
- `musefs/tests/upgrade_from_release.rs::a_store_of_the_last_release_is_upgraded_or_still_opens_with_it`:
  with the released 1.3.0, which makes the store and opens the snapshot.
- `musefs-db/src/migrate.rs::an_upgrade_to_a_schema_that_is_not_ours_is_not_committed`
- `musefs-db/src/schema.rs::what_is_not_musefss_is_named_at_every_version`
- `musefs-db/src/schema.rs::a_store_of_an_older_version_holds_only_what_is_musefss`
- `musefs-db/src/lib.rs::open_leaves_a_database_it_refuses_as_it_was`
- `musefs-db/src/migrate.rs::pictures_with_each_others_digests_both_get_their_own`
- `musefs-db/src/migrate.rs::a_digest_of_other_bytes_is_told_and_repaired`
- `musefs-db/src/lib.rs::open_existing_makes_no_store`
- `musefs/tests/cli_process.rs::nothing_but_a_scan_makes_a_store_of_an_empty_file`

### What a writer accepts, the mount can open

A file that a scan stores can be opened. So can a track that `musefs_common` has written
to, as our plugins do. What would make it impossible is refused when it is written, with
the reason, and the track stays as it was.

**Limits**

- An M4A or a WAV that tags and pictures bring to over 4 GiB is refused when it is opened.
- A program that writes to the store without `musefs_common` has to keep to
  [the limits](../architecture/store.md#what-one-track-can-hold) itself. The store refuses
  what one row can show; the rest makes that track, and no other, fail to open.
- A file that changes after it was scanned is refused until it is scanned again.

**Tests**

- `musefs-core/tests/writer_limits.rs::the_mount_opens_what_the_shared_table_says`:
  `limit_cases.json`, a table of tracks just under and just over each limit.
- `musefs-core/tests/writer_limits.rs::what_a_scan_stores_opens`: files of the same kind.
- `contrib/python-musefs/tests/test_limit_cases.py::test_a_sync_accepts_what_the_shared_table_says_opens`:
  the same table, for `musefs_common`.
- `musefs-core/src/lib.rs::whole_tag_caps_match_the_formats`: the limits given to
  writers are those of the formats.

## The plugins

### The beets plugin changes only the tags that it wrote

A sync writes the fields that beets manages, and removes only tags that an earlier sync
wrote. Every other tag and picture in the store stays, for the tracks being synced and for
all others, whatever is set in the environment.

**Limits**

- `--restore-backing` replaces what the store has for the files being synced with what is
  in them. That is what it is for.
- `--revalidate` removes the tracks of files that are gone, as `musefs revalidate --prune`
  does.
- A tag of the same name as a field that beets manages is the plugin's, whoever wrote it. So is
  one with another name for the same place in the file: the `key` that Picard wrote to an MP3,
  where beets has `initialkey`. In an M4A, `ORIGINAL YEAR` goes with the original date, since
  beets writes both.
- beets art replaces a track's pictures, when the album has any. An M4A or M4B keeps its pictures if the album's
  cover is neither JPEG nor PNG.
- If a file is replaced by a folder with the same name while `--restore-backing` is running, the songs in that folder can be restored too.

**Tests**

- `contrib/beets/tests/test_two_taggers.py::test_beets_and_picard_write_the_same_track`: what
  mutagen reads after each of them wrote, in either order.
- `contrib/beets/tests/test_one_place.py::test_a_sync_replaces_what_is_in_the_same_place_of_the_file`:
  for each name that the plugins know as another of a field, against where mutagen finds it.
- `contrib/beets/tests/test_foreign_tags.py::test_a_sync_leaves_what_others_wrote`:
  random runs of edits, syncs and another tool's tags, with the real `musefs` and beets.
- `contrib/beets/tests/test_e2e.py::test_e2e_a_webp_cover_is_not_given_to_an_m4a` and
  `::test_e2e_an_m4a_keeps_the_synced_jpeg_when_the_cover_becomes_a_webp`: what mutagen reads from the mount.
- `contrib/python-musefs/tests/test_scan.py::test_what_would_delete_or_overwrite_is_not_inherited`
- `contrib/beets/tests/test_managed_state.py::test_read_managed_reads_an_old_list_whole_or_not_at_all`
- `contrib/beets/tests/test_plugin.py::test_a_folder_in_the_place_of_a_file_is_not_a_file`
- `contrib/beets/tests/test_plugin.py::test_only_what_was_restored_forgets_what_is_to_be_deleted`

### A beets sync adds only the files that beets knows

`beet musefs`, and the sync after an import or a `beet modify -w`, add tracks only for the files of beets' items. No other file in beets' `directory` is added.

**Limits**

- A file that beets does not know and that is in the store already stays there.
- If a file is replaced by a folder with the same name during a sync, the songs in that folder can be added too.
- With `autoscan: no`, what is in the store is up to whoever runs `musefs scan`.

**Tests**

- `contrib/beets/tests/test_whole_library.py::test_a_file_that_beets_does_not_know_is_not_added_and_one_that_is_there_stays`
- `contrib/beets/tests/test_whole_library.py::test_files_outside_the_folder_and_behind_links_are_added_and_kept_up_to_date`
- `contrib/beets/tests/test_plugin.py::test_command_autoscan_scans_matched_files`

### A player reads what beets would have written

For a field that beets writes to files, a reader finds the same value in the served file as
in one that beets tagged itself.

**Limits**

- In an MP3 or a WAV whose credits are stored whole, an edited one is in a custom tag, where beets
  does not look. Those are files that were scanned before 2.0.0 and not since, and a few whose
  credits [text cannot hold](../formats/mp3.md#credits).
- Ogg FLAC is not checked, since beets does not read it.

**Tests**

- `contrib/beets/tests/test_read_back.py::test_a_served_file_reads_as_beets_would_have_written_it`:
  `mediafile`, which beets uses, reads both files.
- `contrib/beets/tests/test_credits.py::test_beets_replaces_and_removes_the_arranger_and_leaves_the_rest`:
  over credits that the file has already. mutagen reads what is served.
- `contrib/beets/tests/test_credits.py::test_credits_that_are_stored_whole_are_served_as_they_were`:
  the limit.

### Once Lidarr's syncs are done, its tracks are as Lidarr has them

Each file that Lidarr has is in the store with the tags of its own release, or those that
[another tool](#the-lidarr-plugin-removes-only-what-it-wrote-and-keeps-what-others-wrote) has given it since, and no track
that the plugin wrote is left of a file that Lidarr has replaced, or has deleted along with
its album. That holds however the syncs overlap, `--all` among them, and `--all` goes through
a library in a time proportional to its size. The track of a file that several albums use
stays until none of them does.

**Limits**

- It holds for syncs that succeed. One that fails says so and exits with 1, and
  `musefs-lidarr-sync --all` makes up for it. That does not cover a delete: a track that a
  failed delete left stays until its file is gone and the store is pruned.
- A file that musefs cannot read, or whose tags the store refuses, is named and skipped,
  and the sync still succeeds. `--all` cannot make up for that until the file or its tags
  are changed.
- The track of a replaced file stays if the mount cannot open the new file, or if another
  tool has changed it, or may have, and no single new file can take its tags
  ([below](#the-lidarr-plugin-removes-only-what-it-wrote-and-keeps-what-others-wrote)).
- What changes in Lidarr without an event, as when it refreshes its metadata, gets to the
  store with the next sync of that album.
- A path that two of Lidarr's track files share is not synced, since there is no telling
  whose tags it should have ([Notes](../integrations/lidarr.md#notes)). Which albums use it
  is noted all the same.
- That an album uses the file of another is known from the album's own sync on. If the other
  is upgraded or deleted before that, the track goes, and that sync adds it again. The
  changes of another tool are on the upgraded file by then, or lost with the deleted album.
- The track of a file that several albums used stays if one of them went from Lidarr without
  the sync script being told.
- The syncs have to run on one machine
  ([One sync at a time](../integrations/lidarr.md#one-sync-at-a-time)).

Before a release of the Python packages, `scripts/lidarr-e2e/run-e2e.sh` checks it with a real
Lidarr too: with each event, `--all` with an import while it runs, an album deleted while its
import is synced, and a switch of link mode and back.

**Tests**

- `contrib/lidarr/tests/test_overlap.py::test_the_store_ends_as_lidarr_has_it`: a simulated
  Lidarr that upgrades, renames, deletes and adds again, and changes the names of artists,
  without waiting for its syncs, with the real `musefs`.
- `contrib/lidarr/tests/test_shared.py::test_a_file_stays_as_long_as_an_album_uses_it`: a
  simulated Lidarr whose albums use each other's downloads, with another tool that edits the
  tracks in between, and the real `musefs`. It keeps its own account of who uses what.
- `contrib/lidarr/tests/test_shared.py::test_no_track_is_left_of_a_file_that_was_shared`
- `contrib/lidarr/tests/test_shared.py::test_all_notes_who_uses_a_file_that_it_does_not_give_its_tags`
- `contrib/lidarr/tests/test_shared.py::test_what_goes_with_an_artist_is_not_what_another_uses`
- `contrib/lidarr/tests/test_shared.py::test_an_album_with_another_id_by_now_is_still_the_same`
- `contrib/lidarr/tests/test_cli.py::test_all_deletes_nothing_for_a_file_that_another_artist_has`
- `contrib/lidarr/tests/test_sync.py::test_a_file_whose_row_is_of_something_else_replaces_nothing`
- `contrib/lidarr/tests/test_sync.py::test_a_file_that_two_albums_share_replaces_nothing`
- `contrib/lidarr/tests/test_sync.py::test_a_file_that_another_album_has_now_keeps_its_row`
- `contrib/lidarr/tests/test_lock.py::test_whoever_waits_goes_before_the_one_that_comes_back`
- `contrib/lidarr/tests/test_cli.py::test_another_sync_gets_in_between_two_artists_of_all`
- `contrib/lidarr/tests/test_mapping.py::test_each_path_is_resolved_once`
- `contrib/python-musefs/tests/test_scan.py::test_more_paths_than_fit_on_a_command_line`
- `contrib/python-musefs/tests/test_scan.py::test_a_scan_that_shows_progress_is_not_stuck`
- `musefs-cli/src/progress.rs::every_event_shows_that_the_run_goes_on`

### The Lidarr plugin removes only what it wrote, and keeps what others wrote

A sync deletes no track that the plugin did not write. A tag or picture that another tool
has put on one of its tracks is still there after any sync: on the track, or after an
upgrade or a rename on the one that takes its place. The old file's track goes only once the
mount can open the new one.

**Limits**

- Deleting an album or artist in Lidarr with its files deletes the tracks that the plugin
  wrote for it, with whatever other tools have changed on them.
- With `MUSEFS_LIDARR_TAGS=replace`, Lidarr's tags and pictures take the place of all others.
- A change that leaves the text tags as they are, and the pictures with their types and
  descriptions, is not noticed. That is one of a binary tag, which no sync writes, or of a
  picture's MIME type or dimensions.

Before a release of the Python packages, `scripts/lidarr-e2e/run-e2e.sh` has a real Lidarr
upgrade an album to files of which musefs refuses one. The old track of that one keeps its row
until a good file comes.

**Tests**

- `contrib/lidarr/tests/test_ownership.py::test_what_another_tool_wrote_is_kept`: a simulated
  Lidarr that upgrades, also to files that musefs refuses, renames, deletes and adds again,
  with another tool that edits tags and pictures in between and within a sync, albums that
  have one recording on all their tracks, and the real `musefs`.
- `contrib/lidarr/tests/test_shared.py::test_an_album_that_has_a_file_no_more_does_not_keep_the_edits_from_the_other`
- `contrib/lidarr/tests/test_shared.py::test_what_was_changed_goes_to_one_other_file_only`
- `contrib/lidarr/tests/test_shared.py::test_a_track_without_the_mark_itself_is_not_the_plugins`
- `contrib/lidarr/tests/test_sync.py::test_a_change_right_after_the_scan_is_kept`
- `contrib/lidarr/tests/test_sync.py::test_a_track_is_not_taken_for_another_of_the_same_recording`
- `contrib/lidarr/tests/test_sync.py::test_a_rename_leaves_a_path_that_has_another_track_by_now`
- `contrib/lidarr/tests/test_sync.py::test_a_picture_shows_that_a_row_was_changed`
- `contrib/lidarr/tests/test_sync.py::test_a_row_of_another_inode_is_not_of_the_file`
- `contrib/lidarr/tests/test_sync.py::test_a_replacement_that_the_mount_cannot_open_replaces_nothing`
- `contrib/lidarr/tests/test_sync.py::test_a_rename_keeps_the_row_of_the_old_path`
- `contrib/lidarr/tests/test_sync.py::test_a_row_the_plugin_never_wrote_is_compared_with_a_scan`
- `contrib/lidarr/tests/test_cli.py::test_a_delete_that_keeps_the_files_keeps_their_tracks`

## The files it takes

### The audio served is the source's, or the file is refused

A player that plays the original gets the same sound from the served file. If the original
leaves open which of its bytes are the audio, or points at bytes that the served file does
not have, the scan refuses it, and says why.

**Limits**

- It goes by what players make of a file, and they differ on damaged ones. The test asks
  FFmpeg, and one or two other decoders for most formats.
- A FLAC with an ID3v2 tag in front keeps an ID3v1 tag at its end, by chance, in one file of
  65,536. An MP3 whose last frame is cut short can keep one too. It is served where the
  original has it.
- An MP3 loses its last 128 bytes if they begin with `TAG` by chance, read as text, and the
  frame around them ends before the file does, with more behind it than one byte repeated.
- An M4A that gives each sample a size of 1, as QuickTime does for some old codecs, and does
  not say what they really take, has only the start of each chunk checked.
- FFmpeg plays big-endian WAVs (RIFX) byte-swapped, the original as well as the served one.

**Tests**

- `musefs-core/tests/decoders.rs::every_decoder_plays_the_served_file_as_it_plays_the_source`:
  files from real encoders, damaged or made ambiguous in 16 ways, played by FFmpeg,
  `mpg123`, `flac`, `sox`, `faad` and `opusdec`.
- `musefs-core/tests/lookalike_audio.rs::mp3_audio_that_looks_like_metadata_is_audio`
- `musefs-format/src/mp3/trailer.rs::a_tag_that_a_frame_runs_through_is_audio_whatever_is_behind_the_frame`
- `musefs-format/src/mp4/tests.rs::the_number_of_samples_does_not_say_how_long_pcm_is`
- `musefs-format/src/mp4/tests.rs::nor_how_long_adpcm_is_that_is_counted_by_sample`

### An M4A keeps the tags that musefs has no name for

A tag in an M4A or M4B that musefs has no name for, such as the narrator of an audiobook, is
served as it was in the original until someone edits it.

**Limits**

- A plugin that writes the same thing under another name leaves the old tag beside it:
  Picard's name of the movement does not replace `mp4:©mvn`.
- A custom tag (`----`) whose name is `mp4:` and that of such an atom, such as `mp4:desc`, is
  served as the atom.
- A file that was in the store before 2.0.0 needs a `scan --force`.
- UTF-16 text is served as UTF-8.
- One with a language code is a binary tag, also if it is text: it is served with its code, but
  cannot be edited as text or used in a path template.
- These tags count towards [the limits](../architecture/store.md#what-one-track-can-hold) of a
  file like any other, and a file over them is refused.

**Tests**

- `tests/interop/test_composition.py::test_an_m4a_is_served_with_the_tags_that_musefs_has_no_name_for`:
  mutagen reads the original and the served file.
- `musefs-core/tests/composition.rs::mp4_with_keyed_metadata_and_chapters`: what is served
  scans back to what is in the store, before and after edits.

## The commands

### A command takes in proportion to the library

What we tell people to run takes about as many times as long on as many times the files,
for the plugins as well. So does the mount, until it is there and until it shows what
changed.

**Limits**

- How long that is depends on the disk. For 32,000 files of 3 KB on a fast one, with a
  build that is not optimised, `scan` and `migrate` took about 20 seconds, and the mount
  was there in one.
- `--checksum full` reads every byte, so there the size of the files counts. A scan reads
  the start and the end of each file, and more where the tags are elsewhere.
- The tests allow three times what is in proportion, since other work on the machine
  shows in it.
- They have small files with few tags. One track with thousands of tags or pictures is not
  among them.

**Tests**

- `musefs/tests/at_size.rs::no_command_takes_out_of_proportion_long_on_a_larger_library`:
  1,000 files and 8,000, a quarter of them without tags, which all get one name, and a
  quarter in one folder. Then with names that differ only in case, or in what is cut off.
- `contrib/beets/tests/test_at_size.py::test_no_command_takes_out_of_proportion_long_on_a_larger_library`
- `contrib/lidarr/tests/test_at_size.py::test_no_sync_takes_out_of_proportion_long_on_a_larger_library`:
  and the sync of one album does not grow with the library.
- `contrib/picard/tests/test_at_size.py::test_a_sync_does_not_take_out_of_proportion_long_on_more_files`
- `musefs-cli/tests/docs_commands.rs::every_command_in_the_docs_is_one_that_musefs_accepts`

### A failure is never reported as success

A command that exits with 0 has done all of its work. One that could not says why, and
exits with [another code](../guide/troubleshooting.md#exit-codes). What musefs cannot do
right, it refuses.

**Limits**

- What `--exclude` names is not read, so nothing in it is a failure.
- A `scan` counts files that are no audio as `skipped`, and exits with 0. So it does if a
  file is stored without the tags or pictures that could not be read, and says so.
- One kind of file with the extension of a song is `skipped` as well: the `._01.flac` that
  macOS writes beside `01.flac` on some drives and shares. This is an exception and no
  precedent. It is made because the system writes these files, so there is nothing that the
  user could fix; because the system gives them the extension of music, which is the only reason
  why a scan takes them for songs at all; because a fixed signature says what they are; and
  because no real song has both that name and those first bytes. One that is constructed to
  have them is skipped too. A file that is merely common, a
  nuisance or probably junk stays a failure. Another exception needs a
  sign-off of its own, and meeting these four points does not grant it.
- A refusal is no failure of a plugin's sync as a whole. It says which files it left out.
- The tests fill the disk by limiting how large a file may grow. A disk that says it has
  written what it has not fools musefs too.

**Tests**

- `musefs/tests/failures.rs::success_on_a_disk_that_fills_up_means_that_all_was_done`:
  every command that writes, with a little more room each time until all of it fits.
- `musefs/tests/cli_process.rs::scan_with_a_failing_file_exits_two`
- `musefs/tests/cli_process.rs::the_files_that_macos_writes_beside_songs_do_not_fail_a_scan`
- `musefs-core/src/scan/appledouble_tests.rs::a_scan_skips_nothing_that_only_resembles_such_a_file`
- `musefs/tests/cli_process.rs::a_folder_or_link_that_cannot_be_read_makes_the_exit_code_2`
- `musefs/tests/cli_process.rs::a_prune_reports_the_folders_it_kept_and_exits_2`
- `musefs/tests/cli_process.rs::a_current_store_that_cannot_be_opened_is_an_error`
- `musefs-cli/tests/migrate.rs::an_explicit_revalidate_exits_two_until_no_track_is_owed_one`
- `contrib/lidarr/tests/test_cli.py::test_all_goes_on_after_an_artist_that_fails`
