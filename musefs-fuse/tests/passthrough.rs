#![cfg(feature = "metrics")]
//! StructureOnly passthrough: after `open`, the kernel must serve reads
//! directly from the registered backing fd — byte-identical content with ZERO
//! daemon preads. The Synthesis control test proves the pread counter
//! observable is live (a broken counter would make the zero-assert vacuous).
//!
//! Run with:
//!   cargo test -p musefs-fuse --features metrics --test passthrough -- --ignored --nocapture --test-threads=1

use std::io::Read;

use musefs_core::{Mode, Musefs, metrics, scan_directory};

mod common;
use common::{config_with_mode, make_flac};

/// FUSE passthrough landed in mainline 6.9.
fn kernel_supports_passthrough() -> bool {
    let rel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let mut parts = rel.trim().split(|c: char| !c.is_ascii_digit());
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor) >= (6, 9)
}

/// Scan one ~2 MiB FLAC into a fresh on-disk DB and mount it. Returns the
/// backing bytes, the virtual path, the session, the backing TempDir guard,
/// and the (deliberately leaked, mirrors concurrency.rs) mountpoint path.
fn mount_one_track(
    mode: Mode,
) -> (
    Vec<u8>,
    std::path::PathBuf,
    fuser::BackgroundSession,
    tempfile::TempDir,
    std::path::PathBuf,
) {
    let backing = tempfile::tempdir().unwrap();
    let audio = vec![0xABu8; 2 * 1024 * 1024];
    let flac = make_flac(&["ARTIST=Alpha", "TITLE=Track"], &audio);
    std::fs::write(backing.path().join("a.flac"), &flac).unwrap();

    // On-disk DB so musefs_db uses the PerThread pool (mirrors tests/concurrency.rs).
    let db_path = backing.path().join("m.db");
    let db = musefs_db::Db::open(&db_path).unwrap();
    scan_directory(&db, backing.path()).unwrap();

    let fs = Musefs::open(db, config_with_mode(mode)).unwrap();
    let mountpoint = tempfile::tempdir().unwrap();
    let mut fuse_config = musefs_fuse::FuseConfig::default();
    fuse_config.expose_metrics = true;
    let name = "musefs-passthrough-test";
    let session = musefs_fuse::spawn_with(fs, mountpoint.path(), name, fuse_config).unwrap();
    let mnt = mountpoint.keep(); // keep mount alive for the test's duration
    let virt = mnt.join("Alpha").join("Track.flac");
    (flac, virt, session, backing, mnt)
}

/// The backing-open ioctl is CAP_SYS_ADMIN-gated; without it passthrough
/// falls back to daemon reads and the zero-pread assert cannot hold.
/// Mirrors the daemon's `cap_eff_has_sys_admin` (src/convert.rs) — keep the two
/// predicates in sync.
fn have_cap_sys_admin() -> bool {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << 21) != 0)
}

/// Report why the passthrough test cannot run, and skip it — unless
/// `MUSEFS_REQUIRE_PASSTHROUGH` is set, which turns the skip into a failure.
/// CI's `e2e` job sets it when it runs this test as root: there the whole point
/// is to reach kernel passthrough, and a skip would pass without testing it.
fn skip_unless_required(reason: &str) {
    assert!(
        std::env::var_os("MUSEFS_REQUIRE_PASSTHROUGH").is_none(),
        "MUSEFS_REQUIRE_PASSTHROUGH is set, but {reason}"
    );
    eprintln!("{reason}; skipping");
}

#[test]
#[ignore = "real mount; needs /dev/fuse + kernel >= 6.9 + CAP_SYS_ADMIN — build as user, run test binary via sudo"]
fn structure_only_reads_are_kernel_passthrough() {
    if !kernel_supports_passthrough() {
        skip_unless_required("kernel < 6.9: no FUSE passthrough");
        return;
    }
    if !have_cap_sys_admin() {
        skip_unless_required(
            "no CAP_SYS_ADMIN: backing-open ioctl would EPERM (run the test binary via sudo)",
        );
        return;
    }
    let (backing_bytes, virt, session, _backing, _mnt) = mount_one_track(Mode::StructureOnly);

    // Sequencing matters: FUSE `open` fires here (on_open and warmup counters
    // land), THEN reset, THEN read — so the pread assertion has a clean
    // baseline and covers exactly the reads of this fd.
    let mut f = std::fs::File::open(&virt).expect("open through mount");
    metrics::reset();
    let mut served = Vec::new();
    f.read_to_end(&mut served).expect("read through mount");

    assert_eq!(
        served, backing_bytes,
        "StructureOnly must serve backing bytes verbatim"
    );
    let snap = metrics::snapshot();
    assert_eq!(
        snap.preads, 0,
        "daemon served {} preads — kernel passthrough did not engage",
        snap.preads
    );

    // Close + unmount exercise the BackingId release path (release drops the
    // map entry; session drop tears down the channel) — a regression there
    // manifests as a hang here.
    drop(f);
    drop(session);
}

/// How many files the kernel reads by itself, by the metrics.
fn passed_through(mnt: &std::path::Path) -> u64 {
    let text = std::fs::read_to_string(mnt.join(".musefs-metrics/metrics")).unwrap();
    let name = "musefs_passthrough_active ";
    let value = text.lines().find_map(|line| line.strip_prefix(name));
    value.unwrap().parse().unwrap()
}

/// What is registered with the kernel keeps the file open, so it goes with the handle.
#[test]
#[ignore = "real mount; needs /dev/fuse + kernel >= 6.9 + CAP_SYS_ADMIN — build as user, run test binary via sudo"]
fn a_file_that_the_kernel_reads_is_let_go_when_it_is_closed() {
    if !kernel_supports_passthrough() {
        skip_unless_required("kernel < 6.9: no FUSE passthrough");
        return;
    }
    if !have_cap_sys_admin() {
        skip_unless_required("no CAP_SYS_ADMIN (run the test binary via sudo)");
        return;
    }
    let (_bytes, virt, session, _backing, mnt) = mount_one_track(Mode::StructureOnly);
    assert_eq!(passed_through(&mnt), 0);
    let file = std::fs::File::open(&virt).unwrap();
    assert_eq!(passed_through(&mnt), 1);
    drop(file);
    // The kernel tells of a close without waiting for it to be done.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while passed_through(&mnt) != 0 {
        assert!(std::time::Instant::now() < end, "it is still registered");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(session);
}

#[test]
#[ignore = "real mount; needs /dev/fuse — run with: cargo test -p musefs-fuse --features metrics --test passthrough -- --ignored --nocapture --test-threads=1"]
fn synthesis_reads_still_go_through_the_daemon() {
    let (_backing_bytes, virt, session, _backing, _mnt) = mount_one_track(Mode::Synthesis);

    let mut f = std::fs::File::open(&virt).expect("open through mount");
    metrics::reset();
    let mut served = Vec::new();
    f.read_to_end(&mut served).expect("read through mount");

    // Synthesis splices a fresh header; the read MUST hit the daemon. This
    // proves the pread counter observable is live, so the passthrough test's
    // zero-assert cannot pass vacuously.
    let snap = metrics::snapshot();
    assert!(
        snap.preads > 0,
        "expected daemon preads on a Synthesis mount; the metrics observable is broken"
    );
    drop(f);
    drop(session);
}
