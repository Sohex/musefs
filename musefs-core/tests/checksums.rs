mod common;
use common::{make_flac, streaminfo_body, vorbis_comment_body};
use musefs_core::{ChecksumTier, MatchStrictness, ScanOptions, scan_directory_with};
use musefs_db::Db;

fn opts(tier: ChecksumTier) -> ScanOptions {
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = tier;
    options
}

#[test]
fn full_tier_populates_both_columns_fingerprint_tier_only_one_none_neither() {
    for (tier, want_fp, want_ch) in [
        (ChecksumTier::None, false, false),
        (ChecksumTier::Fingerprint, true, false),
        (ChecksumTier::Full, true, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let flac = make_flac(
            &[
                (0, streaminfo_body()),
                (4, vorbis_comment_body("v", &["TITLE=A"])),
            ],
            &[0xAB; 32],
        );
        std::fs::write(dir.path().join("a.flac"), flac).unwrap();
        let db = Db::open_in_memory().unwrap();
        scan_directory_with(&db, dir.path(), &opts(tier)).unwrap();
        let t = &db.list_tracks().unwrap()[0];
        assert_eq!(
            t.fingerprint.is_some(),
            want_fp,
            "tier {tier:?} fingerprint"
        );
        assert_eq!(
            t.content_hash.is_some(),
            want_ch,
            "tier {tier:?} content_hash"
        );
        if want_ch {
            assert_eq!(t.content_hash.as_ref().unwrap().len(), 64);
        }
    }
}

fn full_opts(strictness: MatchStrictness) -> ScanOptions {
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Full;
    options.strictness = strictness;
    options
}

fn write_a_flac(dir: &std::path::Path, name: &str, audio: &[u8]) -> std::path::PathBuf {
    let p = dir.join(name);
    let flac = make_flac(
        &[
            (0, streaminfo_body()),
            (4, vorbis_comment_body("v", &["TITLE=A"])),
        ],
        audio,
    );
    std::fs::write(&p, flac).unwrap();
    p
}

#[test]
fn pure_move_retargets_keeping_id_and_tags() {
    let dir = tempfile::tempdir().unwrap();
    let old = write_a_flac(dir.path(), "old.flac", &[0xAB; 64]);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();
    let id = db.list_tracks().unwrap()[0].id;

    // Move the file and rescan the directory.
    let new = dir.path().join("new.flac");
    std::fs::rename(&old, &new).unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "moved file must not create a second row");
    assert_eq!(tracks[0].id, id, "retarget keeps the id");
    assert!(tracks[0].backing_path.ends_with("new.flac"));
}

#[test]
fn copy_with_original_present_inserts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let orig = write_a_flac(dir.path(), "orig.flac", &[0xAB; 64]);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    std::fs::copy(&orig, dir.path().join("copy.flac")).unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    assert_eq!(
        db.list_tracks().unwrap().len(),
        2,
        "copy must not steal identity"
    );
}

#[test]
fn strict_refuses_when_candidate_has_no_content_hash() {
    let dir = tempfile::tempdir().unwrap();
    let old = write_a_flac(dir.path(), "old.flac", &[0xCD; 64]);
    let db = Db::open_in_memory().unwrap();
    // Seed at fingerprint tier => candidate has fingerprint but no content_hash.
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Fingerprint;
    scan_directory_with(&db, dir.path(), &options).unwrap();
    let id = db.list_tracks().unwrap()[0].id;

    std::fs::rename(&old, dir.path().join("new.flac")).unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Strict)).unwrap();

    let tracks = db.list_tracks().unwrap();
    // Strict cannot confirm (no candidate content_hash) => fresh insert, old orphaned.
    assert!(
        tracks
            .iter()
            .any(|t| t.id != id && t.backing_path.ends_with("new.flac"))
    );
}

/// Bytes per sampled audio window in the cheap fingerprint, mirrored from
/// `scan::AUDIO_SAMPLE_BYTES`. If that constant grows past a third of
/// `colliding_audio`'s region the collision stops being one, and the two tests
/// built on it fail loudly rather than quietly testing nothing.
const AUDIO_SAMPLE_BYTES: usize = 8 << 10;

/// Audio bytes that fingerprint identically but hash differently.
///
/// The fingerprint samples the start, middle and end of the audio region, so a
/// deliberate collision puts `marker` in the gap between the first and middle
/// windows — sampled by neither, covered by the full-file hash. Constructing it
/// on purpose is what keeps the two tests below about *strictness*: before
/// audio sampling, any two same-length files with the same tags collided for
/// free (#691), and these fixtures were accidentally relying on that.
fn colliding_audio(marker: u8) -> Vec<u8> {
    let mut audio = vec![0x11u8; 10 * AUDIO_SAMPLE_BYTES];
    audio[AUDIO_SAMPLE_BYTES + 16] = marker;
    audio
}

#[test]
fn fast_retargets_despite_content_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_a_flac(dir.path(), "a.flac", &colliding_audio(0xAA));
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Fast)).unwrap();
    let seeded = db.list_tracks().unwrap()[0].clone();

    // Delete A; create B sharing its fingerprint but not its content hash.
    std::fs::remove_file(&a).unwrap();
    write_a_flac(dir.path(), "b.flac", &colliding_audio(0xBB));
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Fast)).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "Fast retargets despite content mismatch");
    assert_eq!(tracks[0].id, seeded.id, "retarget keeps the id");
    assert!(tracks[0].backing_path.ends_with("b.flac"));
    assert_eq!(
        tracks[0].fingerprint, seeded.fingerprint,
        "the fixture's collision is what Fast retargeted on"
    );
    // #689: the row must not keep A's hash now that it describes B.
    let hash = tracks[0]
        .content_hash
        .as_deref()
        .expect("full tier hashes B");
    assert_ne!(Some(hash), seeded.content_hash.as_deref());
}

/// The same collision under `--match=fast` at the fingerprint tier, where no hash for
/// the arriving file exists: the retarget still happens, but the candidate's
/// stored hash describes the file that left, so it must be dropped (#689).
#[test]
fn fast_retarget_without_a_new_hash_clears_the_stale_one() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_a_flac(dir.path(), "a.flac", &colliding_audio(0xAA));
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Fast)).unwrap();
    assert!(db.list_tracks().unwrap()[0].content_hash.is_some());

    std::fs::remove_file(&a).unwrap();
    write_a_flac(dir.path(), "b.flac", &colliding_audio(0xBB));
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Fingerprint;
    options.strictness = MatchStrictness::Fast;
    scan_directory_with(&db, dir.path(), &options).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "Fast still retargets");
    assert!(tracks[0].backing_path.ends_with("b.flac"));
    assert_eq!(
        tracks[0].content_hash, None,
        "an unconfirmed retarget must not inherit the departed file's hash"
    );
}

#[test]
fn auto_rejects_forged_fingerprint_match() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_a_flac(dir.path(), "a.flac", &colliding_audio(0xAA));
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();
    let id = db.list_tracks().unwrap()[0].id;

    // Delete A; create B with the same fingerprint but different content.
    std::fs::remove_file(&a).unwrap();
    write_a_flac(dir.path(), "b.flac", &colliding_audio(0xBB));
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    // A carries a content_hash (Full seed) => Auto full-hashes B, mismatch => fresh insert.
    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 2, "Auto refuses a forged fingerprint match");
    let b = tracks
        .iter()
        .find(|t| t.backing_path.ends_with("b.flac"))
        .expect("b.flac inserted fresh");
    assert_ne!(b.id, id, "fresh insert gets a new id");
}

#[test]
fn ambiguous_fingerprint_match_inserts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // Two files with identical content + tags => they share a fingerprint.
    let a1 = write_a_flac(dir.path(), "a1.flac", &[0xAA; 64]);
    let a2 = write_a_flac(dir.path(), "a2.flac", &[0xAA; 64]);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    // Delete both; create b.flac with the same content => matches TWO missing candidates.
    // It is made while they are there: ext4 gives the number of a deleted file to the next new
    // one, which would then be taken for the file itself.
    write_a_flac(dir.path(), "b.flac", &[0xAA; 64]);
    std::fs::remove_file(&a1).unwrap();
    std::fs::remove_file(&a2).unwrap();
    let stats = scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    // With a track of its own, the next prune would take the two for deleted.
    let tracks = db.list_tracks().unwrap();
    assert_eq!((tracks.len(), stats.failed), (2, 1));
    assert!(!tracks.iter().any(|t| t.backing_path.ends_with("b.flac")));
}

use musefs_core::revalidate_with;

#[test]
fn revalidate_backfills_fingerprint_on_unchanged_files() {
    let dir = tempfile::tempdir().unwrap();
    write_a_flac(dir.path(), "a.flac", &[0xAB; 64]);
    let db = Db::open_in_memory().unwrap();
    // Initial scan with no checksums.
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::None;
    scan_directory_with(&db, dir.path(), &options).unwrap();
    assert!(db.list_tracks().unwrap()[0].fingerprint.is_none());

    // Revalidate at the fingerprint tier: the file is unchanged but missing the
    // fingerprint, so it must be re-processed (backfilled), not skipped.
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Fingerprint;
    let stats = revalidate_with(&db, dir.path(), &options).unwrap();
    assert!(
        db.list_tracks().unwrap()[0].fingerprint.is_some(),
        "backfilled"
    );
    assert_eq!(stats.updated, 1);
}

#[test]
fn revalidate_full_backfills_content_hash_on_fingerprint_tier_row() {
    let dir = tempfile::tempdir().unwrap();
    write_a_flac(dir.path(), "a.flac", &[0xAB; 64]);
    let db = Db::open_in_memory().unwrap();
    // Seed at the fingerprint tier: fingerprint set, content_hash NULL.
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Fingerprint;
    scan_directory_with(&db, dir.path(), &options).unwrap();
    let seeded = &db.list_tracks().unwrap()[0];
    assert!(seeded.fingerprint.is_some(), "fingerprint seeded");
    assert!(seeded.content_hash.is_none(), "content_hash not yet set");

    // Revalidate at the Full tier WITHOUT touching the file: the
    // `!has_fingerprint || !has_content_hash` gate must re-process the row to
    // backfill content_hash (kills the `||`->`&&` and the two `delete !` mutants
    // — any of which would leave the fp-present/ch-absent track skipped).
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Full;
    let stats = revalidate_with(&db, dir.path(), &options).unwrap();
    assert_eq!(stats.updated, 1, "the fp-only row must be re-processed");
    assert!(
        db.list_tracks().unwrap()[0].content_hash.is_some(),
        "content_hash backfilled at Full tier"
    );
}

#[test]
fn revalidate_full_reprocesses_row_missing_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    write_a_flac(dir.path(), "a.flac", &[0xAB; 64]);
    let db = Db::open_in_memory().unwrap();
    // Seed with no checksums, then force a row that has a content_hash but NO
    // fingerprint — the case that exercises the Full arm's `!has_fingerprint`
    // half of `!has_fingerprint || !has_content_hash`.
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::None;
    scan_directory_with(&db, dir.path(), &options).unwrap();
    let id = db.list_tracks().unwrap()[0].id;
    db.set_track_checksums(
        id,
        musefs_db::ChecksumWrite::Keep,
        musefs_db::ChecksumWrite::Set(&"d".repeat(64)),
    )
    .unwrap();
    let seeded = &db.list_tracks().unwrap()[0];
    assert!(seeded.fingerprint.is_none(), "fingerprint absent");
    assert!(seeded.content_hash.is_some(), "content_hash present");

    // Full tier must re-process the row to backfill the missing fingerprint
    // (kills the Full-arm `delete !` on `!has_fingerprint` — dropping it would
    // leave this row skipped because content_hash is already present).
    let mut options = ScanOptions::default();
    options.jobs = 1;
    options.checksum = ChecksumTier::Full;
    let stats = revalidate_with(&db, dir.path(), &options).unwrap();
    assert_eq!(
        stats.updated, 1,
        "row missing a fingerprint must be re-processed"
    );
    assert!(
        db.list_tracks().unwrap()[0].fingerprint.is_some(),
        "backfilled"
    );
}

#[test]
fn two_new_files_matching_one_orphan_retarget_one_insert_one() {
    let dir = tempfile::tempdir().unwrap();
    // Scan a single file so it gets a DB row.
    let a = write_a_flac(dir.path(), "a.flac", &[0xAA; 64]);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();
    let id_a = db.list_tracks().unwrap()[0].id;

    // Delete a.flac, then create two new files with the identical content
    // (same tags, same audio) so both share a.flac's fingerprint + content_hash.
    std::fs::remove_file(&a).unwrap();
    write_a_flac(dir.path(), "b.flac", &[0xAA; 64]);
    write_a_flac(dir.path(), "c.flac", &[0xAA; 64]);
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    let tracks = db.list_tracks().unwrap();
    // Exactly 2 rows: the orphan was retargeted by one new file, the other was
    // inserted fresh — no double-claim, no third row.
    assert_eq!(tracks.len(), 2, "one retarget + one fresh insert = 2 rows");
    let retargeted: Vec<_> = tracks.iter().filter(|t| t.id == id_a).collect();
    assert_eq!(retargeted.len(), 1, "exactly one row keeps id_a");
    // Both b.flac and c.flac must appear across the two rows.
    let paths: Vec<_> = tracks.iter().map(|t| t.backing_path.as_path()).collect();
    assert!(paths.iter().any(|p| p.ends_with("b.flac")));
    assert!(paths.iter().any(|p| p.ends_with("c.flac")));
    // The non-retargeted row has a new id.
    let fresh: Vec<_> = tracks.iter().filter(|t| t.id != id_a).collect();
    assert_eq!(fresh.len(), 1, "exactly one fresh row");
}

/// Seed one FLAC at the `full` tier and hand back its row.
fn seed_at_full(dir: &std::path::Path, audio: &[u8]) -> (Db, musefs_db::Track) {
    write_a_flac(dir, "a.flac", audio);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir, &full_opts(MatchStrictness::Auto)).unwrap();
    let row = db.list_tracks().unwrap()[0].clone();
    assert!(row.content_hash.is_some(), "full tier seeds a hash");
    (db, row)
}

/// #689: a pass at a tier below `full` must not leave the previous bytes'
/// `content_hash` on a row whose file was rewritten in place. The column is the
/// documented forensic identity of the *current* backing file, and a stale one
/// also poisons move recovery, because a later move is then refused on a hash
/// comparison it can never satisfy.
///
/// Both in-place paths reach this: `scan --force`, which re-ingests a known
/// path, and `revalidate`, which refreshes only the structural columns.
#[test]
fn in_place_rewrite_at_fingerprint_tier_clears_the_stale_content_hash() {
    for revalidating in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (db, seeded) = seed_at_full(dir.path(), &[0xAA; 64]);
        let stale = seeded.content_hash.clone().unwrap();

        // Rewrite the same path with different bytes, then re-probe it at the
        // default tier, which computes no full hash for it.
        write_a_flac(dir.path(), "a.flac", &[0xBB; 96]);
        let mut reprobe = opts(ChecksumTier::Fingerprint);
        reprobe.force = true;
        if revalidating {
            musefs_core::revalidate_with(&db, dir.path(), &reprobe).unwrap();
        } else {
            scan_directory_with(&db, dir.path(), &reprobe).unwrap();
        }

        let t = &db.list_tracks().unwrap()[0];
        assert_eq!(t.id, seeded.id, "same row, rewritten in place");
        assert_ne!(
            t.fingerprint, seeded.fingerprint,
            "sanity: the rewrite really did change the content (revalidating={revalidating})"
        );
        assert_eq!(
            t.content_hash, None,
            "a hash of the old bytes must be cleared, not preserved (was {stale})"
        );
    }
}

/// The user-visible half of #689: after an in-place rewrite, a later move of
/// that file still retargets its row. With the stale hash left in place, Auto
/// full-hashes the moved file, compares it against the *old* bytes' hash,
/// refuses, and orphans the curated tags and art.
#[test]
fn a_rewritten_file_can_still_be_move_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let (db, seeded) = seed_at_full(dir.path(), &[0xAA; 64]);
    let path = write_a_flac(dir.path(), "a.flac", &[0xBB; 96]);
    let mut options = opts(ChecksumTier::Fingerprint);
    options.force = true;
    scan_directory_with(&db, dir.path(), &options).unwrap();

    std::fs::rename(&path, dir.path().join("moved.flac")).unwrap();
    scan_directory_with(&db, dir.path(), &full_opts(MatchStrictness::Auto)).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "moved file must not orphan its row");
    assert_eq!(tracks[0].id, seeded.id);
    assert!(tracks[0].backing_path.ends_with("moved.flac"));
}

/// An unchanged file re-probed at a lower tier keeps the hash it already has:
/// `Clear` is driven by an observed content change, not by the pass's tier, so
/// the tier-preservation property the old `COALESCE` protected survives (#689).
#[test]
fn unchanged_file_at_fingerprint_tier_keeps_its_content_hash() {
    let dir = tempfile::tempdir().unwrap();
    let (db, seeded) = seed_at_full(dir.path(), &[0xAA; 64]);

    let mut options = opts(ChecksumTier::Fingerprint);
    options.force = true;
    scan_directory_with(&db, dir.path(), &options).unwrap();
    assert_eq!(
        db.list_tracks().unwrap()[0].content_hash,
        seeded.content_hash,
        "an untouched file's hash is still true of it"
    );
}

/// #691, end to end on a non-FLAC format: two different files agreeing on tags
/// and audio length must not be confused for each other. WAV (like MP3, M4A and
/// Ogg) preserves no structural block, so before the fingerprint sampled audio
/// this pair shared one fingerprint and the second file silently retargeted the
/// first's curated row.
#[test]
fn distinct_wavs_with_equal_tags_and_length_do_not_retarget_onto_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.wav");
    common::write_wav(&a, &[0xAA; 4096]);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();
    let seeded = db.list_tracks().unwrap()[0].clone();

    // A carries no content_hash (fingerprint tier), so the default Auto
    // strictness has nothing to arbitrate with: the fingerprint alone decides.
    std::fs::remove_file(&a).unwrap();
    common::write_wav(&dir.path().join("b.wav"), &[0xBB; 4096]);
    scan_directory_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();

    let tracks = db.list_tracks().unwrap();
    let b = tracks
        .iter()
        .find(|t| t.backing_path.ends_with("b.wav"))
        .expect("b.wav ingested");
    assert_ne!(
        b.id, seeded.id,
        "different audio must not claim the other file's row"
    );
    assert_ne!(b.fingerprint, seeded.fingerprint);
}

/// The other side of the same coin: a genuine move of a non-FLAC file still
/// retargets, so the sampling did not buy discrimination by breaking move
/// recovery.
#[test]
fn moved_wav_still_retargets_at_fingerprint_tier() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.wav");
    common::write_wav(&a, &[0xAA; 4096]);
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();
    let id = db.list_tracks().unwrap()[0].id;

    std::fs::rename(&a, dir.path().join("moved.wav")).unwrap();
    scan_directory_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "moved file must not create a second row");
    assert_eq!(tracks[0].id, id);
    assert!(tracks[0].backing_path.ends_with("moved.wav"));
}

/// The `fingerprint`-tier move of a file whose row already carries a
/// `content_hash`: Auto escalates, re-reads the moved file, confirms it against
/// the stored hash, and persists the value so the next scan need not re-read.
/// The confirm is the one hash computed outside the probe, and it now refuses to
/// answer unless the file still matches the stamp the probe committed to (#690).
#[test]
fn fingerprint_tier_move_confirms_against_the_stored_hash() {
    let dir = tempfile::tempdir().unwrap();
    let (db, seeded) = seed_at_full(dir.path(), &[0xAA; 64]);

    std::fs::rename(dir.path().join("a.flac"), dir.path().join("moved.flac")).unwrap();
    scan_directory_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();

    let tracks = db.list_tracks().unwrap();
    assert_eq!(tracks.len(), 1, "the confirmed move must retarget in place");
    assert_eq!(tracks[0].id, seeded.id);
    assert!(tracks[0].backing_path.ends_with("moved.flac"));
    assert_eq!(
        tracks[0].content_hash, seeded.content_hash,
        "the confirm's hash is persisted, so the next scan need not re-read"
    );
}

/// The state a pre-#689 musefs could leave behind, as a V4 upgrade hands it on:
/// a row whose stamp and geometry describe the file on disk, but whose
/// `content_hash` is some other bytes' hash, and whose inode is unrecorded. A
/// default (fingerprint-tier) revalidate re-probes it to record the inode. It
/// must not keep that hash on the strength of a stamp whose inode wildcard proves
/// nothing about the bytes the hash was computed over.
///
/// All of that holds where the filesystem keeps inode numbers musefs records.
/// Where it keeps none, nothing about the row asks for a re-probe and none is
/// made, so the row is left as it is — a state no store reaches there in
/// practice, since the V4 upgrade clears every content hash. The expectation
/// is derived from this test's own tempdir, so it says which case it checked.
#[test]
fn revalidate_does_not_keep_a_content_hash_an_unrecorded_inode_cannot_vouch_for() {
    let dir = tempfile::tempdir().unwrap();
    write_a_flac(dir.path(), "a.flac", &[0xAB; 64]);
    let keeps = musefs_core::freshness::filesystem_keeps_inodes_for_test(dir.path());
    let db = Db::open_in_memory().unwrap();
    scan_directory_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();
    let track = db.list_tracks().unwrap().remove(0);

    db.upsert_track(&musefs_db::NewTrack {
        backing_path: track.backing_path.clone(),
        format: track.format,
        audio_offset: track.bounds.audio_offset(),
        audio_length: track.bounds.audio_length(),
        backing_size: track.backing_size,
        backing_mtime_ns: track.backing_mtime_ns,
        backing_ctime_ns: track.backing_ctime_ns,
        backing_ino: None,
    })
    .unwrap();
    let stale = "e".repeat(64);
    db.set_track_checksums(
        track.id,
        musefs_db::ChecksumWrite::Keep,
        musefs_db::ChecksumWrite::Set(&stale),
    )
    .unwrap();
    let planted = db.get_track(track.id).unwrap().unwrap();
    assert_eq!(planted.content_hash.as_deref(), Some(stale.as_str()));
    assert_eq!(planted.backing_ino, None);

    let stats =
        musefs_core::revalidate_with(&db, dir.path(), &opts(ChecksumTier::Fingerprint)).unwrap();
    assert_eq!(
        stats.updated,
        u64::from(keeps),
        "an unrecorded inode forces the re-probe exactly where one can be recorded"
    );

    let after = db.get_track(track.id).unwrap().unwrap();
    assert_eq!(
        after.backing_ino.is_some(),
        keeps,
        "the inode is recorded now where the filesystem keeps inode numbers"
    );
    if keeps {
        assert_eq!(
            after.content_hash, None,
            "a hash the stamp cannot vouch for is cleared, not carried"
        );
    } else {
        assert_eq!(
            after.content_hash.as_deref(),
            Some(stale.as_str()),
            "a row nothing re-probes is left exactly as it was"
        );
    }
}

/// #837: what a rewrite can leave unchanged, and what must happen all the same.
mod rewrites_the_stamp_or_the_samples_miss {
    use super::*;
    use musefs_db::Track;
    use std::path::{Path, PathBuf};

    struct Lib {
        _dir: tempfile::TempDir,
        file: PathBuf,
        db_path: PathBuf,
        db: Db,
    }

    fn scanned(name: &str, tier: ChecksumTier, write: impl FnOnce(&Path)) -> Lib {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::canonicalize(dir.path()).unwrap().join(name);
        write(&file);
        let db_path = dir.path().join("m.db");
        let db = Db::open(&db_path).unwrap();
        scan_directory_with(&db, &file, &opts(tier)).unwrap();
        Lib {
            _dir: dir,
            file,
            db_path,
            db,
        }
    }

    impl Lib {
        fn row(&self) -> Track {
            self.db.list_tracks().unwrap().remove(0)
        }

        /// Flip the byte at `at` and put mtime back: only ctime says anything.
        fn rewrite(&self, at: usize) {
            let modified = std::fs::metadata(&self.file).unwrap().modified().unwrap();
            // Past the filesystem's timestamp granularity.
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut bytes = std::fs::read(&self.file).unwrap();
            bytes[at] ^= 0xFF;
            std::fs::write(&self.file, bytes).unwrap();
            let f = std::fs::File::options()
                .write(true)
                .open(&self.file)
                .unwrap();
            f.set_modified(modified).unwrap();
        }

        /// Give the row the file's ctime, as a clock too coarse to see the rewrite would.
        fn hide_the_rewrite(&self) {
            rusqlite::Connection::open(&self.db_path)
                .unwrap()
                .execute(
                    "UPDATE tracks SET backing_ctime_ns = ?1",
                    [common::real_ctime_ns(&self.file)],
                )
                .unwrap();
        }
    }

    /// Case 1: the samples miss the rewrite, and the full hash does not.
    #[test]
    fn a_full_hash_that_differs_outranks_an_equal_fingerprint() {
        let lib = scanned("a.flac", ChecksumTier::Full, |p| {
            common::write_flac(p, &["TITLE=T"], &colliding_audio(0xAA));
        });
        let before = lib.row();
        let marker =
            usize::try_from(before.bounds.audio_offset()).unwrap() + AUDIO_SAMPLE_BYTES + 16;
        lib.rewrite(marker);
        revalidate_with(&lib.db, &lib.file, &opts(ChecksumTier::Full)).unwrap();
        let after = lib.row();
        assert_eq!(after.fingerprint, before.fingerprint, "the samples miss it");
        assert_ne!(after.content_hash, before.content_hash);
        assert_eq!(after.content_version, before.content_version + 1);
    }

    /// The same where the row never had a full hash. The first one has nothing to differ
    /// from, and the fingerprint, which is the same, does not say what the file was.
    #[test]
    fn a_first_full_hash_finds_what_the_fingerprint_misses() {
        let lib = scanned("a.flac", ChecksumTier::Fingerprint, |p| {
            common::write_flac(p, &["TITLE=T"], &colliding_audio(0xAA));
        });
        let before = lib.row();
        let marker =
            usize::try_from(before.bounds.audio_offset()).unwrap() + AUDIO_SAMPLE_BYTES + 16;
        lib.rewrite(marker);
        revalidate_with(&lib.db, &lib.file, &opts(ChecksumTier::Full)).unwrap();
        let after = lib.row();
        assert_eq!(after.fingerprint, before.fingerprint, "the samples miss it");
        assert_eq!(after.content_version, before.content_version + 1);

        // One for a file that has not changed since is not news.
        let quiet = scanned("b.flac", ChecksumTier::Fingerprint, |p| {
            common::write_flac(p, &["TITLE=T"], &colliding_audio(0xAA));
        });
        let before = quiet.row().content_version;
        revalidate_with(&quiet.db, &quiet.file, &opts(ChecksumTier::Full)).unwrap();
        assert!(quiet.row().content_hash.is_some());
        assert_eq!(quiet.row().content_version, before);
    }

    /// Case 1 below the full tier: the pass cannot tell, and the row knew better before
    /// it, so it does not get to say that nothing changed.
    #[test]
    fn a_fingerprint_does_not_vouch_for_a_row_that_had_a_full_hash() {
        let lib = scanned("a.flac", ChecksumTier::Full, |p| {
            common::write_flac(p, &["TITLE=T"], &colliding_audio(0xAA));
        });
        let before = lib.row();
        let marker =
            usize::try_from(before.bounds.audio_offset()).unwrap() + AUDIO_SAMPLE_BYTES + 16;
        lib.rewrite(marker);
        revalidate_with(&lib.db, &lib.file, &opts(ChecksumTier::Fingerprint)).unwrap();
        let after = lib.row();
        assert_eq!(after.fingerprint, before.fingerprint);
        assert_eq!(after.content_hash, None);
        assert_eq!(after.content_version, before.content_version + 1);
        // Once, and not on every pass after it.
        revalidate_with(&lib.db, &lib.file, &opts(ChecksumTier::Fingerprint)).unwrap();
        assert_eq!(lib.row().content_version, after.content_version);
    }

    /// Case 2: the stamp misses the rewrite. The full hash the row had is not of these
    /// bytes, and kept beside the new fingerprint it was never computed again.
    #[test]
    fn a_fingerprint_that_differs_outranks_an_equal_stamp() {
        let lib = scanned("a.flac", ChecksumTier::Full, |p| {
            common::write_flac(p, &["TITLE=T"], &colliding_audio(0xAA));
        });
        lib.rewrite(usize::try_from(lib.row().backing_size).unwrap() - 1);
        lib.hide_the_rewrite();
        let before = lib.row();
        let mut forced = opts(ChecksumTier::Fingerprint);
        forced.force = true;
        scan_directory_with(&lib.db, &lib.file, &forced).unwrap();
        let after = lib.row();
        assert_ne!(after.fingerprint, before.fingerprint);
        assert_eq!(after.content_hash, None, "it was the old file's");
        assert!(after.content_version > before.content_version);

        revalidate_with(&lib.db, &lib.file, &opts(ChecksumTier::Full)).unwrap();
        assert!(lib.row().content_hash.is_some(), "and it is computed again");
    }

    /// What a served header copies from the file's own is in the fingerprint, so a file
    /// given another sample rate is another file even when nothing else says so.
    #[test]
    fn a_header_that_is_copied_when_serving_is_in_the_fingerprint() {
        type Write = fn(&Path);
        let cases: [(&str, Write, &[u8], usize); 3] = [
            // The sample rate, 4 bytes into the chunk's payload.
            (
                "a.wav",
                |p| _ = common::write_wav(p, &[7; 4000]),
                b"fmt ",
                12,
            ),
            // In the movie header, which is no tag.
            (
                "a.m4a",
                |p| _ = common::write_m4a(p, &[7; 4000]),
                b"mvhd",
                7,
            ),
            // The input sample rate in the head packet.
            (
                "a.opus",
                |p| _ = common::write_ogg(p, &[7; 4000]),
                b"OpusHead",
                12,
            ),
        ];
        for (name, write, marker, past) in cases {
            let lib = scanned(name, ChecksumTier::Fingerprint, write);
            let before = lib.row();
            let bytes = std::fs::read(&lib.file).unwrap();
            let at = bytes
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap_or_else(|| panic!("{name} has no {marker:?}"));
            assert!(at + past < usize::try_from(before.bounds.audio_offset()).unwrap());
            lib.rewrite(at + past);
            revalidate_with(&lib.db, &lib.file, &opts(ChecksumTier::Fingerprint)).unwrap();
            let after = lib.row();
            assert_ne!(
                after.backing_ctime_ns, before.backing_ctime_ns,
                "{name} was probed"
            );
            assert_ne!(after.fingerprint, before.fingerprint, "{name}");
            assert_eq!(after.content_version, before.content_version + 1, "{name}");
        }
    }
}
