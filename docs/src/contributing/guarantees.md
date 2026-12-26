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
  kernel's cache from before, while the rest are read anew. The refresh follows the first lookup or listing that reaches musefs once
  `--poll-interval-ms` has passed.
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
  FreeBSD too. On macOS nothing tests it on a real mount.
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
  takes the track with it ([Copies](../guide/scanning.md#content-checksums-and-move-re-identification)).
- A prune takes a renamed file for a deleted one, if no `scan` has come before it
  ([#889](https://github.com/Sohex/musefs/issues/889)).
- The tags stay with the name when a file takes the name of another one that has a track, as
  after renumbering an album ([#890](https://github.com/Sohex/musefs/issues/890)).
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

- `musefs-core/src/scan/second_writer_tests.rs::a_title_survives_whatever_scans_and_prunes_run_beside_it`:
  one program scans, revalidates and prunes without pause while another moves files and
  sets titles.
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

## Not written up yet

These are promised too, and move up as their tests are written
([#874](https://github.com/Sohex/musefs/issues/874)):

- The audio served is the source's, or the file is refused.
- A plugin removes only what it wrote.
- After `musefs migrate`, there is always a store or a snapshot that opens.
- What a writer accepts, the mount can open.
- One slow file or disk does not hold up the rest of the mount.
- Memory stays within a stated limit, however long the mount runs.
- A command that we tell people to run finishes on a large library, in a time that we
  state.
- What musefs cannot do right, it refuses, with a reason, and a failure is never reported
  as success.
