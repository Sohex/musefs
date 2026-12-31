mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use musefs_core::{
    ChecksumTier, MountConfig, Musefs, ScanOptions, revalidate_with, scan_directory,
};
use musefs_db::{ChecksumWrite, Db, Tag};

use common::corpus::{CorpusParams, Format, Target, prepare};
use proptest::prelude::*;

/// A small single-album FLAC corpus with `n` tracks. The returned `Target` owns
/// the tempdir — keep it alive for the whole test.
fn small_corpus(n: usize) -> Target {
    prepare(&CorpusParams::single(Format::Flac, 1, n))
}

/// Let the kernel's coarse clock tick past `path`'s current ctime, so the change
/// a test makes next is one ctime can record, and return the ctime it had. ctime
/// is stamped from a coarse clock (a few milliseconds), so a change landing in
/// the same tick as the last write leaves it where it was, and a test that needs
/// ctime to move would then decide nothing.
fn after_a_ctime_tick(path: &std::path::Path) -> i64 {
    let before = common::real_ctime_ns(path);
    std::thread::sleep(Duration::from_millis(25));
    before
}

/// Scan a one-file WAV library and return its directory, the file, the store and
/// the track id. WAV, because it carries no structural blocks whose rewrite would
/// bump `content_version` on its own and hide whether the ctime rule fired.
fn scanned_wav(fill: u8) -> (tempfile::TempDir, std::path::PathBuf, Db, i64) {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("a.wav");
    common::write_wav(&wav, &[fill; 4096]);
    let db = Db::open_in_memory().unwrap();
    scan_directory(&db, dir.path()).unwrap();
    let id = db.list_tracks().unwrap()[0].id;
    (dir, wav, db, id)
}

fn at_tier(checksum: ChecksumTier) -> ScanOptions {
    let mut opts = ScanOptions::default();
    opts.checksum = checksum;
    opts
}

/// A same-size rewrite that puts its old mtime back changes ctime and nothing
/// else the stamp records. The store bumps `content_version` for that unless a
/// checksum written in the same statement proves the bytes unchanged, and a
/// revalidate's re-probe is what writes one. While the scanner wrote the stamp
/// and its checksums in two statements, the trigger saw the stamp without them:
/// the row kept its old `content_version`, so the served mtime held still while
/// a kernel page cache kept the old pages.
#[test]
fn a_ctime_only_rewrite_that_revalidate_reprobes_bumps_content_version() {
    for (what, checksum, forget_fingerprint) in [
        (
            "the re-derived fingerprint differs",
            ChecksumTier::Fingerprint,
            false,
        ),
        (
            "no fingerprint was stored to compare",
            ChecksumTier::Fingerprint,
            true,
        ),
        (
            "a none-tier pass computes nothing",
            ChecksumTier::None,
            false,
        ),
    ] {
        let (dir, wav, db, id) = scanned_wav(0xAB);
        if forget_fingerprint {
            db.set_track_checksums(id, ChecksumWrite::Clear, ChecksumWrite::Clear)
                .unwrap();
        }
        let before = db.track_content_version(id).unwrap();
        let row = db.get_track(id).unwrap().unwrap();

        let old_ctime = after_a_ctime_tick(&wav);
        let mtime = row.backing_mtime_ns;
        common::write_wav(&wav, &[0xCD; 4096]);
        common::set_mtime(
            &wav,
            mtime.div_euclid(1_000_000_000),
            mtime.rem_euclid(1_000_000_000),
        );
        assert_eq!(
            std::fs::metadata(&wav).unwrap().len(),
            row.backing_size,
            "{what}: the rewrite keeps the size"
        );
        assert_eq!(
            common::real_mtime_ns(&wav),
            mtime,
            "{what}: the old mtime is back"
        );
        assert_ne!(
            common::real_ctime_ns(&wav),
            old_ctime,
            "{what}: the rewrite must move ctime, or this test decides nothing"
        );

        let stats = revalidate_with(&db, dir.path(), &at_tier(checksum)).unwrap();
        assert_eq!(stats.updated, 1, "{what}: the moved ctime is re-probed");
        assert_eq!(
            db.track_content_version(id).unwrap(),
            before + 1,
            "{what}: new bytes nothing vouches for move content_version"
        );
    }
}

/// A chmod moves ctime exactly as a same-size rewrite does, which is why ctime
/// alone must not bump: the re-probe derives the fingerprint the row already
/// holds and writes it with the stamp, which vouches for the bytes. Bumping here
/// is the served-mtime churn #757 removed.
#[test]
fn a_chmod_only_change_that_revalidate_reprobes_does_not_bump() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, wav, db, id) = scanned_wav(0xAB);
    let before = db.track_content_version(id).unwrap();

    let old_ctime = after_a_ctime_tick(&wav);
    let mut perms = std::fs::metadata(&wav).unwrap().permissions();
    perms.set_mode(perms.mode() ^ 0o010);
    std::fs::set_permissions(&wav, perms).unwrap();
    assert_ne!(
        common::real_ctime_ns(&wav),
        old_ctime,
        "the chmod must move ctime, or this test decides nothing"
    );

    let stats = revalidate_with(&db, dir.path(), &ScanOptions::default()).unwrap();
    assert_eq!(stats.updated, 1, "the moved ctime is re-probed");
    assert_eq!(
        db.track_content_version(id).unwrap(),
        before,
        "an unchanged fingerprint vouches for the bytes"
    );
}

/// A moved file keeps its row through a retarget, which writes the fingerprint
/// it was matched on in the same statement as the new stamp. The served bytes
/// are the ones the row already described, so nothing bumps.
#[test]
fn a_retarget_does_not_bump_content_version() {
    let (dir, wav, db, id) = scanned_wav(0xAB);
    let before = db.track_content_version(id).unwrap();

    after_a_ctime_tick(&wav);
    let moved = dir.path().join("moved.wav");
    std::fs::rename(&wav, &moved).unwrap();
    scan_directory(&db, dir.path()).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "the row followed the file");
    assert_eq!(tracks[0].id, id);
    assert!(tracks[0].backing_path.ends_with("moved.wav"));
    assert_eq!(db.track_content_version(id).unwrap(), before);
}

fn config() -> MountConfig {
    let mut config = MountConfig::default();
    config.template = "$artist/$album/$title".into();
    config.poll_interval = Duration::ZERO;
    config.case_insensitive = false;
    config
}

fn config_ci() -> MountConfig {
    let mut new_config = config();
    new_config.case_insensitive = true;
    new_config.read_ahead_budget = 64 * 1024 * 1024;
    new_config.read_ahead_prefetch = false;
    new_config.skip_on_missing = false;
    new_config.trust_backing_mtime = false;
    new_config
}

fn config_skip() -> MountConfig {
    let mut new_config = config();
    new_config.skip_on_missing = true;
    new_config.trust_backing_mtime = false;
    new_config
}

/// (rendered tree path -> inode) for every FILE, walking from root. Tests compare
/// only the PATH KEYS across two independent Musefs instances: their inode-allocator
/// histories differ, so inode numbers legitimately differ between instances. (Inode
/// stability within one instance across refreshes is gated by the Stage B B5 debug_assert.)
fn tree_fingerprint(fs: &Musefs) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(1u64, String::new())];
    while let Some((ino, prefix)) = stack.pop() {
        for (name, child, is_dir) in fs.readdir(ino).unwrap() {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if is_dir {
                stack.push((child, path));
            } else {
                out.insert(path, child);
            }
        }
    }
    out
}

#[test]
fn incremental_refresh_matches_full_rebuild_over_edits() {
    let target = small_corpus(8);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();

    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();

    writer
        .replace_tags(
            ids[0],
            &[Tag::new("ARTIST", "Zed", 0), Tag::new("TITLE", "moved", 0)],
        )
        .unwrap();
    fs.poll_refresh().unwrap();
    writer
        .replace_tags(ids[1], &[Tag::new("ALBUM", "NewAlbum", 0)])
        .unwrap();
    fs.poll_refresh().unwrap();
    writer.delete_track(ids[2]).unwrap();
    fs.poll_refresh().unwrap();

    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    assert_eq!(
        tree_fingerprint(&fs).keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).keys().collect::<Vec<_>>(),
        "incremental and full-rebuild paths must match"
    );
}

#[test]
fn incremental_skip_on_missing_matches_full_rebuild_over_key_loss_and_gain() {
    let target = small_corpus(4);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();

    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config_skip()).unwrap();

    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();

    let full = |label: &str, fs: &Musefs| {
        let reference = Musefs::open(Db::open(&db_path).unwrap(), config_skip()).unwrap();
        let inc = tree_fingerprint(fs);
        assert_eq!(
            inc.keys().collect::<Vec<_>>(),
            tree_fingerprint(&reference).keys().collect::<Vec<_>>(),
            "{label}: incremental must match full rebuild"
        );
        inc.len()
    };

    assert_eq!(full("baseline", &fs), 4);

    // Key loss: drop TITLE (a top-level template field) from ids[0]. Full rebuild
    // skips it, so the incremental path must drop it too.
    writer
        .replace_tags(
            ids[0],
            &[Tag::new("ARTIST", "Zed", 0), Tag::new("ALBUM", "Al", 0)],
        )
        .unwrap();
    fs.poll_refresh().unwrap();
    assert_eq!(full("key loss", &fs), 3);

    // Key gain: restore TITLE; the track must reappear.
    writer
        .replace_tags(
            ids[0],
            &[
                Tag::new("ARTIST", "Zed", 0),
                Tag::new("ALBUM", "Al", 0),
                Tag::new("TITLE", "Back", 0),
            ],
        )
        .unwrap();
    fs.poll_refresh().unwrap();
    assert_eq!(full("key gain", &fs), 4);
}

#[test]
fn case_insensitive_refresh_merges_and_matches_full_rebuild() {
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();

    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();

    // Make the two tracks' artists differ only by case (same album so they share
    // a parent): under folding the artist dir must MERGE.
    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();
    writer
        .replace_tags(
            ids[0],
            &[
                Tag::new("ARTIST", "Foo", 0),
                Tag::new("ALBUM", "Al", 0),
                Tag::new("TITLE", "One", 0),
            ],
        )
        .unwrap();
    writer
        .replace_tags(
            ids[1],
            &[
                Tag::new("ARTIST", "foo", 0),
                Tag::new("ALBUM", "Al", 0),
                Tag::new("TITLE", "Two", 0),
            ],
        )
        .unwrap();

    let fs = Musefs::open(Db::open(&db_path).unwrap(), config_ci()).unwrap();

    // Exactly one top-level artist directory (the merged "Foo"/"foo").
    let fp = tree_fingerprint(&fs);
    let top_dirs: std::collections::BTreeSet<String> = fp
        .keys()
        .map(|p| p.split('/').next().unwrap().to_string())
        .collect();
    assert_eq!(
        top_dirs.len(),
        1,
        "case-variant artists must merge into one dir"
    );

    // An external edit is still picked up - incremental is bypassed, so this goes
    // through a full folded rebuild - and the result matches a fresh folded build.
    writer
        .replace_tags(
            ids[1],
            &[
                Tag::new("ARTIST", "foo", 0),
                Tag::new("ALBUM", "Al", 0),
                Tag::new("TITLE", "Renamed", 0),
            ],
        )
        .unwrap();
    fs.poll_refresh().unwrap();

    let reference = Musefs::open(Db::open(&db_path).unwrap(), config_ci()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).keys().collect::<Vec<_>>(),
        "case-insensitive refresh (full rebuild) must match a fresh folded build"
    );
}

#[test]
fn non_render_column_edit_is_noop_refresh() {
    // Re-running scan_directory over an unchanged corpus changes no rendered
    // path, so the tree must be identical before and after.
    let target = small_corpus(4);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    // Re-scan: no rendered path changes.
    let db2 = Db::open(&db_path).unwrap();
    scan_directory(&db2, &corpus).unwrap();

    let before = tree_fingerprint(&fs);
    let rebuilt = fs.poll_refresh().unwrap();
    let after = tree_fingerprint(&fs);
    assert_eq!(before, after, "non-render edit must not change the tree");
    let _ = rebuilt; // tree-equality is the gate, not the bool
}

#[test]
fn format_only_change_notifies_the_file_and_its_old_name() {
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    let writer = Db::open(&db_path).unwrap();
    let id = writer.list_tracks().unwrap()[0].id;
    let old_ino = fs.lookup_track_inode_for_test(id).unwrap();

    // Force a format change directly (no tags trigger), bumping data_version.
    writer
        .set_format_for_test(id, musefs_db::Format::Mp3)
        .unwrap();

    let mut notified = Vec::new();
    fs.poll_refresh_notify(|ino| notified.push(ino)).unwrap();

    assert!(
        notified.contains(&musefs_core::Invalidation::File { inode: old_ino }),
        "a format change must have the file's cache dropped"
    );
    let gone = notified
        .iter()
        .filter(|n| matches!(n, musefs_core::Invalidation::Name { .. }));
    assert_eq!(
        gone.count(),
        1,
        "the extension changed, so the old name is gone"
    );
}

#[derive(Clone, Debug)]
enum Op {
    Retag(usize, String, String), // retag the i-th LIVE track (forces collisions -> moves)
    Delete(usize),                // delete the i-th LIVE track (remove-cascade + prune)
    Add(String, String),          // add a brand-new DB track row (added-side propagation)
}

#[test]
fn apply_failure_falls_back_to_full_rebuild() {
    let target = small_corpus(4);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    let writer = Db::open(&db_path).unwrap();
    let id = writer.list_tracks().unwrap()[0].id;
    writer
        .replace_tags(id, &[Tag::new("TITLE", "moved", 0)])
        .unwrap();

    fs.force_apply_failure_for_test(true);
    fs.poll_refresh().unwrap();

    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    // `tree_fingerprint` is a BTreeMap, so `into_keys` already yields sorted keys.
    let fs_keys: Vec<String> = tree_fingerprint(&fs).into_keys().collect();
    let ref_keys: Vec<String> = tree_fingerprint(&reference).into_keys().collect();
    assert_eq!(
        fs_keys, ref_keys,
        "fallback full rebuild must produce a tree identical to a fresh open"
    );
}

#[test]
fn changelog_gap_falls_back_to_full_rebuild() {
    let target = small_corpus(4);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();
    writer
        .replace_tags(ids[0], &[Tag::new("TITLE", "moved-by-gap", 0)])
        .unwrap();
    // Simulate the ring having pruned past the mount's watermark: drop every
    // retained row. The next poll must detect the gap and full-rebuild.
    let max_seq = writer.changelog_since(0).unwrap().max_seq;
    writer.delete_changelog_through_for_test(max_seq).unwrap();

    assert!(fs.poll_refresh().unwrap());
    assert_eq!(
        fs.gap_fallbacks_for_test(),
        1,
        "a fully truncated ring must be detected as a gap"
    );
    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).into_keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).into_keys().collect::<Vec<_>>(),
        "gap fallback must produce a tree identical to a fresh open"
    );
}

#[test]
fn removed_track_is_pruned_and_refresh_recovers_after_gap() {
    // After a gap-driven full rebuild, subsequent incremental refreshes still
    // work: the watermark re-anchors to the ring and deletes propagate.
    let target = small_corpus(4);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();

    let max_seq = writer.changelog_since(0).unwrap().max_seq;
    writer.delete_changelog_through_for_test(max_seq).unwrap();
    writer.delete_track(ids[0]).unwrap();
    assert!(fs.poll_refresh().unwrap());
    // Truncation-then-edit leaves min_seq == last_seq + 1: contiguous, NOT a
    // gap. Both polls must stay on the incremental path (and the second one
    // starts from a retained, mutated-in-place snapshot).
    assert_eq!(
        fs.gap_fallbacks_for_test(),
        0,
        "an adjacent (min_seq == last_seq + 1) ring read is not a gap"
    );

    writer.delete_track(ids[1]).unwrap();
    assert!(fs.poll_refresh().unwrap());
    assert_eq!(fs.gap_fallbacks_for_test(), 0);

    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).into_keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).into_keys().collect::<Vec<_>>()
    );
}

#[test]
fn pruned_ring_prefix_is_a_gap_and_full_rebuild_recovers_lost_change() {
    // A TRUE prune gap: the ring still holds rows, but its window starts past
    // the watermark + 1. The pruned prefix held a real change; only the gap
    // path (full rebuild) can recover it.
    let target = small_corpus(4);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();

    let last_seq = writer.changelog_since(0).unwrap().max_seq; // == fs watermark
    writer
        .replace_tags(ids[0], &[Tag::new("TITLE", "lost-in-pruned-prefix", 0)])
        .unwrap();
    let x_rows = writer.changelog_since(last_seq).unwrap().max_seq;
    writer
        .replace_tags(ids[1], &[Tag::new("TITLE", "still-in-ring", 0)])
        .unwrap();
    // Prune exactly X's rows: the ring now starts at last_seq + (x_rows-last_seq) + 1
    // > last_seq + 1, and X's change is no longer derivable from it.
    writer.delete_changelog_through_for_test(x_rows).unwrap();

    assert!(fs.poll_refresh().unwrap());
    assert_eq!(
        fs.gap_fallbacks_for_test(),
        1,
        "a pruned-prefix ring (min_seq > last_seq + 1) must be detected as a gap"
    );
    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).into_keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).into_keys().collect::<Vec<_>>(),
        "the gap rebuild must recover the change lost from the pruned prefix"
    );
}

/// Track-id reuse (#678). Without `AUTOINCREMENT`, SQLite hands out
/// `max(rowid) + 1`, so deleting the highest-numbered track and ingesting another
/// file gave the newcomer the freed id, and the incremental refresh, already
/// holding that id, could keep serving the old file under it. The DB layer pins
/// that no id is reused. This pins the substitution where it bit, with the
/// delete and the ingest both landing between two polls.
#[test]
fn a_freed_id_is_not_handed_to_the_next_track_between_polls() {
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    let tracks = db.list_tracks().unwrap();
    let freed = tracks.iter().map(|t| t.id).max().unwrap();
    let old_path = tracks
        .iter()
        .find(|t| t.id == freed)
        .unwrap()
        .backing_path
        .clone();

    // The substitute is the same bytes under a new name, so only the id and the
    // path tell the two rows apart: exactly what a reused id hid.
    db.delete_track(freed).unwrap();
    let new_path = old_path.with_file_name("substitute.flac");
    std::fs::rename(&old_path, &new_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let newcomer = db
        .list_tracks()
        .unwrap()
        .into_iter()
        .find(|t| t.backing_path.ends_with("substitute.flac"))
        .expect("the substitute was ingested");
    assert!(
        newcomer.id > freed,
        "id {} reused the freed {freed}",
        newcomer.id
    );

    assert!(fs.poll_refresh().unwrap());
    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    let live = tree_fingerprint(&fs);
    assert_eq!(
        live.keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).keys().collect::<Vec<_>>(),
        "the substitution must reach the live tree"
    );
    // Every file the live tree lists must serve: an entry still resolving to the
    // renamed-away path fails its read.
    for &ino in live.values() {
        let size = fs.getattr(ino).unwrap().size;
        let served = fs.read(ino, None, 0, size).unwrap();
        assert_eq!(served.len() as u64, size);
    }
}

/// A track id rewritten in place must leave the live tree the way a fresh open
/// would see it (#762). The schema refuses the rekey, so this drops the refusal
/// for the one statement — the shape a `writable_schema` writer produces — and
/// checks that the changelog alone still carries the refresh to the right tree.
/// Before it logged `OLD.id`, the incremental path saw the new id as an addition
/// and never saw the old one leave, so the mount listed both.
#[test]
fn a_rekeyed_track_leaves_no_ghost_in_the_live_tree() {
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    let ids: Vec<i64> = db.list_tracks().unwrap().iter().map(|t| t.id).collect();

    // Childless first: with foreign keys enforced, a track that still has
    // children cannot be rekeyed at all.
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.pragma_update(None, "foreign_keys", true).unwrap();
    for table in ["tags", "track_art", "structural_blocks"] {
        raw.execute(
            &format!("DELETE FROM {table} WHERE track_id = ?1"),
            [ids[0]],
        )
        .unwrap();
    }
    assert!(fs.poll_refresh().unwrap());

    let refusal: Vec<String> = raw
        .prepare("SELECT sql FROM sqlite_master WHERE name = 'tracks_reject_rekey'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    raw.execute_batch("DROP TRIGGER IF EXISTS tracks_reject_rekey")
        .unwrap();
    raw.execute(
        "UPDATE tracks SET id = (SELECT max(id) FROM tracks) + 100 WHERE id = ?1",
        [ids[0]],
    )
    .unwrap();
    // Restored verbatim, so the reference open below passes schema identity.
    for sql in &refusal {
        raw.execute_batch(sql).unwrap();
    }

    assert!(fs.poll_refresh().unwrap());
    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).into_keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).into_keys().collect::<Vec<_>>(),
        "the old id must leave the tree when the row is rekeyed"
    );
}

/// `INSERT OR REPLACE` gives the row a new id and fires no delete trigger for the
/// old one, which stayed in the tree beside it.
#[test]
fn a_replaced_track_leaves_no_ghost_in_the_live_tree() {
    const COLS: &str = "backing_path, format, audio_offset, audio_length, backing_size, \
                        backing_mtime_ns, backing_ctime_ns, updated_at";
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.pragma_update(None, "foreign_keys", true).unwrap();
    raw.execute(
        &format!(
            "INSERT OR REPLACE INTO tracks ({COLS}) \
             SELECT {COLS} FROM tracks ORDER BY id LIMIT 1"
        ),
        [],
    )
    .unwrap();

    assert!(fs.poll_refresh().unwrap());
    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).into_keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).into_keys().collect::<Vec<_>>(),
    );
}

/// A changelog row whose `track_id` is not an integer (#760), from a store
/// written with its constraints off. It used to be a conversion error, and an
/// error moves no watermark, so every later poll re-read the same window and
/// failed on the same row: the mount stopped picking up external edits. The
/// refresh cannot tell which track the row named, so it treats it as a gap.
#[test]
fn a_malformed_changelog_row_falls_back_instead_of_stalling() {
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let corpus = target.corpus_dir.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &corpus).unwrap();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    let writer = Db::open(&db_path).unwrap();
    let ids: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    raw.execute(
        "INSERT INTO track_changes (track_id) VALUES ('not an id')",
        [],
    )
    .unwrap();
    writer
        .replace_tags(ids[0], &[Tag::new("TITLE", "past-the-bad-row", 0)])
        .unwrap();

    assert!(
        fs.poll_refresh().unwrap(),
        "the poll must refresh, not fail"
    );
    assert_eq!(fs.gap_fallbacks_for_test(), 1, "an unreadable row is a gap");

    // Not stuck: the watermark moved past the bad row, so the next edit is an
    // ordinary incremental refresh.
    writer
        .replace_tags(ids[1], &[Tag::new("TITLE", "after-the-gap", 0)])
        .unwrap();
    assert!(fs.poll_refresh().unwrap());
    assert_eq!(fs.gap_fallbacks_for_test(), 1);

    let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
    assert_eq!(
        tree_fingerprint(&fs).into_keys().collect::<Vec<_>>(),
        tree_fingerprint(&reference).into_keys().collect::<Vec<_>>(),
    );
}

/// An empty ring says nothing about a commit, and a watermark of 0 is no proof that
/// nothing was logged: it is what a mount holds that opened on an empty ring, or rebuilt
/// over one. A change logged and emptied out again since then was never picked up.
#[test]
fn an_empty_ring_is_a_gap_whatever_the_watermark() {
    let target = small_corpus(2);
    let db_path = target.db_path.clone();
    let db = Db::open(&db_path).unwrap();
    scan_directory(&db, &target.corpus_dir).unwrap();
    let empty_the_ring = || {
        let max_seq = db.changelog_since(0).unwrap().max_seq;
        db.delete_changelog_through_for_test(max_seq).unwrap();
    };
    empty_the_ring();
    let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();

    let id = db.list_tracks().unwrap()[0].id;
    for (n, title) in ["Once", "Twice"].into_iter().enumerate() {
        db.replace_tags(id, &[Tag::new("title", title, 0)]).unwrap();
        empty_the_ring();
        assert!(fs.poll_refresh().unwrap());
        assert_eq!(fs.gap_fallbacks_for_test(), n as u64 + 1);
        let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
        assert_eq!(
            tree_fingerprint(&fs),
            tree_fingerprint(&reference),
            "{title}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn incremental_equivalent_to_full_under_random_edits(
        ops in proptest::collection::vec(
            prop_oneof![
                (0usize..8, "[AB]( \\(2\\))?", "[xy]( \\([23]\\))?").prop_map(|(i, a, t)| Op::Retag(i, a, t)),
                (0usize..8).prop_map(Op::Delete),
                ("[AB]( \\(2\\))?", "[xy]( \\([23]\\))?").prop_map(|(a, t)| Op::Add(a, t)),
            ], 0..24)
    ) {
        let target = small_corpus(6);
        let db_path = target.db_path.clone();
        let corpus = target.corpus_dir.clone();
        let db = Db::open(&db_path).unwrap();
        scan_directory(&db, &corpus).unwrap();
        let fs = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
        let writer = Db::open(&db_path).unwrap();
        let mut add_seq = 0u32;

        for op in ops {
            // Re-query the live id set each step (deletes/adds change it).
            let live: Vec<i64> = writer.list_tracks().unwrap().iter().map(|t| t.id).collect();
            // ARTIST is fixed to "X" throughout; album/title carry the random
            // variation. Artist-level collisions are out of scope here — the
            // album+title space already drives disambiguation and path moves.
            match op {
                Op::Retag(i, album, title) if !live.is_empty() => {
                    writer.replace_tags(live[i % live.len()], &[
                        Tag::new("ARTIST", "X", 0),
                        Tag::new("ALBUM", &album, 0),
                        Tag::new("TITLE", &title, 0),
                    ]).unwrap();
                }
                Op::Delete(i) if !live.is_empty() => {
                    writer.delete_track(live[i % live.len()]).unwrap();
                }
                Op::Add(album, title) => {
                    add_seq += 1;
                    // DB-only track: tree-building never reads the backing file, and
                    // both fs and reference read the same DB, so equivalence holds.
                    let new = musefs_db::NewTrack {
                        backing_path: std::path::PathBuf::from(format!(
                            "/virt/added-{add_seq}.flac"
                        )),
                        format: musefs_db::Format::Flac,
                        audio_offset: 0, audio_length: 1, backing_size: 1, backing_mtime_ns: 0, backing_ctime_ns: 0,
                        backing_ino: None,
};
                    // Surface DB errors instead of vacuously skipping the op.
                    let id = writer.upsert_track(&new).unwrap();
                    writer
                        .replace_tags(
                            id,
                            &[
                                Tag::new("ARTIST", "X", 0),
                                Tag::new("ALBUM", &album, 0),
                                Tag::new("TITLE", &title, 0),
                            ],
                        )
                        .unwrap();
                }
                _ => {}
            }
            fs.poll_refresh().unwrap();
            let reference = Musefs::open(Db::open(&db_path).unwrap(), config()).unwrap();
            let incr_keys: Vec<String> = tree_fingerprint(&fs).into_keys().collect();
            let full_keys: Vec<String> = tree_fingerprint(&reference).into_keys().collect();
            prop_assert_eq!(incr_keys, full_keys);
        }
    }
}

// A ctime-only change (mtime forged back after an in-place same-size rewrite)
// must NOT be skipped as "unchanged": revalidate re-probes it.
#[test]
fn revalidate_reprobes_on_ctime_only_change() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.flac");
    common::write_flac(&src, &["TITLE=Old"], &[0xAB; 4096]);
    let db_path = dir.path().join("m.db");
    {
        let db = Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let original_modified = std::fs::metadata(&src).unwrap().modified().unwrap();

    // Rewrite in place (same size, new tag), then forge mtime back. ctime moved.
    common::write_flac(&src, &["TITLE=New"], &[0xCD; 4096]);
    let f = std::fs::OpenOptions::new().write(true).open(&src).unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(original_modified))
        .unwrap();
    drop(f);

    let db = Db::open(&db_path).unwrap();
    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();
    assert_eq!(stats.updated, 1, "ctime-only change must be re-probed");
}

/// #674's repopulation path. A store migrated into V4 has no recorded inode on
/// any row, and `matches_live` has to ignore the field for those — so the stamp
/// passes on three columns where it should pass on four. Revalidate is what
/// closes that gap, alongside the structural and checksum backfills it already
/// covered, so it must re-probe a row whose inode is missing even though every
/// other field says the file is unchanged.
///
/// Only where the filesystem keeps inode numbers musefs records, though: where
/// it keeps none, no re-probe could fill the field in, so none is attempted.
/// The expectation is derived from the filesystem this test's tempdir is on,
/// the same way a scan decides it, so the test states what it expects on ext4
/// and in a container's overlayfs alike.
#[test]
fn revalidate_reprobes_a_row_with_no_recorded_inode() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.flac");
    common::write_flac(&src, &["TITLE=T"], &[0xAB; 4096]);
    let db_path = dir.path().join("m.db");
    {
        let db = Db::open(&db_path).unwrap();
        scan_directory(&db, dir.path()).unwrap();
    }
    let keeps = musefs_core::freshness::filesystem_keeps_inodes_for_test(dir.path());

    let db = Db::open(&db_path).unwrap();
    let id = db.list_tracks().unwrap()[0].id;
    assert_eq!(
        db.get_track(id).unwrap().unwrap().backing_ino.is_some(),
        keeps,
        "a fresh scan records the inode exactly where the filesystem keeps inode numbers"
    );

    // Rewind the column to the sentinel by upserting the row as a build older
    // than #674 would have written it — which is the shape V4 leaves every
    // existing row in, reached through the public writer rather than by
    // standing up a migrated store.
    let before = db.get_track(id).unwrap().unwrap();
    db.upsert_track(&musefs_db::NewTrack {
        backing_path: before.backing_path.clone(),
        format: before.format,
        audio_offset: before.bounds.audio_offset(),
        audio_length: before.bounds.audio_length(),
        backing_size: before.backing_size,
        backing_mtime_ns: before.backing_mtime_ns,
        backing_ctime_ns: before.backing_ctime_ns,
        backing_ino: None,
    })
    .unwrap();
    assert_eq!(db.get_track(id).unwrap().unwrap().backing_ino, None);

    // Nothing about the file changed, so only the missing inode can make this
    // re-probe — and only where one could be recorded.
    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();
    assert_eq!(
        stats.updated,
        u64::from(keeps),
        "a row with no inode is re-probed exactly where the filesystem keeps them"
    );
    assert_eq!(
        db.get_track(id).unwrap().unwrap().backing_ino.is_some(),
        keeps,
        "and where it is re-probed, the re-probe fills the inode in"
    );

    // Idempotent: with the inode recorded, the same file is skipped again.
    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();
    assert_eq!(stats.updated, 0, "a complete row is unchanged");
}

#[test]
fn revalidate_changed_file_refreshes_layer_a_preserves_layer_b() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let path = dir.path().join("a.flac");
    common::write_flac(&path, &["TITLE=A"], &[0xAA; 30]);
    scan_directory(&db, dir.path()).unwrap();
    let id = db.list_tracks().unwrap()[0].id;
    db.replace_tags(id, &[Tag::new("title", "Curated", 0)])
        .unwrap();

    common::write_flac(&path, &["TITLE=B-on-disk"], &[0xBB; 40]);
    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();

    assert_eq!(stats.updated, 1);
    assert_eq!(stats.pruned, 0);
    let tags = db.get_tags(id).unwrap();
    assert_eq!(tags[0].value, "Curated");
}

#[test]
fn revalidate_ignores_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    common::write_flac(&dir.path().join("a.flac"), &["TITLE=A"], &[0xAA; 30]);
    scan_directory(&db, dir.path()).unwrap();

    common::write_flac(&dir.path().join("b.flac"), &["TITLE=B"], &[0xBB; 40]);
    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();

    assert_eq!(stats.updated, 0);
    assert_eq!(db.list_tracks().unwrap().len(), 1);
}

#[test]
fn revalidate_prunes_only_with_flag() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let path = dir.path().join("a.flac");
    common::write_flac(&path, &["TITLE=A"], &[0xAA; 30]);
    scan_directory(&db, dir.path()).unwrap();
    std::fs::remove_file(&path).unwrap();

    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();
    assert_eq!(stats.pruned, 0);
    assert_eq!(db.list_tracks().unwrap().len(), 1);

    // An unmounted drive looks the same, so this takes the second flag too.
    let mut opts = musefs_core::ScanOptions::default();
    opts.prune = true;
    let err = musefs_core::revalidate_with(&db, dir.path(), &opts).unwrap_err();
    assert!(
        matches!(
            err,
            musefs_core::CoreError::LibraryMissing { tracks: 1, .. }
        ),
        "{err}"
    );
    assert_eq!(db.list_tracks().unwrap().len(), 1);

    opts.prune_confirmed = true;
    let stats = musefs_core::revalidate_with(&db, dir.path(), &opts).unwrap();
    assert_eq!(stats.pruned, 1);
    assert_eq!(db.list_tracks().unwrap().len(), 0);
}

/// What is stored elsewhere says nothing about a root, and a root with nothing
/// stored under it has nothing to lose.
#[test]
fn a_prune_judges_only_the_tracks_under_its_root() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let [here, there, empty] = ["here", "there", "empty"].map(|name| dir.path().join(name));
    for root in [&here, &there, &empty] {
        std::fs::create_dir(root).unwrap();
    }
    for file in [
        here.join("a.flac"),
        there.join("b.flac"),
        there.join("c.flac"),
    ] {
        common::write_flac(&file, &["TITLE=A"], &[0xAA; 30]);
    }
    scan_directory(&db, dir.path()).unwrap();
    std::fs::remove_file(there.join("b.flac")).unwrap();
    std::fs::remove_file(here.join("a.flac")).unwrap();

    let mut opts = musefs_core::ScanOptions::default();
    opts.prune = true;
    let prune = |root: &std::path::Path| musefs_core::revalidate_with(&db, root, &opts);
    assert!(prune(&here).is_err(), "c.flac is not under it");
    assert_eq!(prune(&empty).unwrap().pruned, 0);
    assert_eq!(prune(&there).unwrap().pruned, 1);

    // From above, `here` is one folder with nothing left in it.
    let stats = prune(dir.path()).unwrap();
    assert_eq!((stats.pruned, stats.kept), (0, 1));
}

/// One drive of several is offline: its folder is empty, or gone. Only a file missing
/// from a folder that still has something in it is known to have been deleted.
#[test]
fn a_prune_keeps_the_tracks_of_a_folder_that_vanished() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let db = Db::open_in_memory().unwrap();
    let files = [
        "online/album/deleted.flac",
        "online/album/there.flac",
        "unmounted/artist/one/a.flac",
        "unmounted/artist/two/b.flac",
        "ejected/c.flac",
    ]
    .map(|name| root.join(name));
    for file in &files {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        common::write_flac(file, &["TITLE=A"], &[0xAA; 30]);
    }
    scan_directory(&db, &root).unwrap();
    std::fs::remove_file(&files[0]).unwrap();
    std::fs::remove_dir_all(root.join("unmounted/artist")).unwrap();
    std::fs::remove_dir_all(root.join("ejected")).unwrap();

    let mut opts = musefs_core::ScanOptions::default();
    let stats = musefs_core::revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!(
        (stats.pruned, stats.kept),
        (0, 0),
        "no prune, nothing to keep"
    );

    opts.prune = true;
    let (stats, listed) =
        musefs_core::preview_prune(&db, &root, &opts, &mut musefs_core::Previewed::default())
            .unwrap();
    assert_eq!((stats.pruned, stats.kept), (1, 3));
    assert_eq!(listed[0].path, files[0]);

    let stats = musefs_core::revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.kept), (1, 3));
    let mut left: Vec<_> = db
        .list_tracks()
        .unwrap()
        .into_iter()
        .map(|t| t.backing_path)
        .collect();
    left.sort();
    let mut expected = files[1..].to_vec();
    expected.sort();
    assert_eq!(left, expected);

    // The empty mount point takes both, and a folder deleted whole only the one.
    opts.prune_confirmed = true;
    let stats = musefs_core::revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.kept), (0, 3));
    opts.prune_confirmed = false;
    opts.prune_recursive = true;
    let stats = musefs_core::revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.kept), (1, 2));
    opts.prune_confirmed = true;
    let stats = musefs_core::revalidate_with(&db, &root, &opts).unwrap();
    assert_eq!((stats.pruned, stats.kept), (2, 0));
    assert_eq!(db.list_tracks().unwrap().len(), 1);
}

#[test]
fn revalidate_backfill_does_not_clobber_tags() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let path = dir.path().join("a.flac");
    common::write_flac(&path, &["TITLE=OnDisk"], &[0xAA; 30]);
    scan_directory(&db, dir.path()).unwrap();
    let id = db.list_tracks().unwrap()[0].id;
    db.replace_tags(id, &[Tag::new("title", "Curated", 0)])
        .unwrap();
    db.set_structural_blocks(id, &[]).unwrap();

    let stats = musefs_core::revalidate(&db, dir.path()).unwrap();
    assert_eq!(stats.updated, 1);
    let tags = db.get_tags(id).unwrap();
    assert_eq!(tags[0].value, "Curated");
    assert!(!db.get_structural_blocks(id).unwrap().is_empty());
}
