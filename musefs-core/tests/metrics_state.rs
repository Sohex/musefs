//! The counters and the injected faults themselves. Both are of the whole process, so these
//! tests are not among the unit tests, which read files at the same time: a fault set here
//! failed those, and their reads were counted here.
#![cfg(feature = "metrics")]

use std::sync::Mutex;

use musefs_core::metrics::*;

// The counters/`reset()` and the backing-fault seam are process-global, so
// every test that touches them serializes on this shared lock rather than
// clobbering each other when cargo runs them on parallel threads in this
// binary. The fault tests must hold it for their WHOLE body (not just the
// `set_backing_fault` window) because they also do un-guarded baseline reads
// through the seam. It is distinct from `SEAM_LOCK` (which `set_backing_fault`
// takes internally) so holding it here can't deadlock against that.
static GLOBAL_STATE_LOCK: Mutex<()> = Mutex::new(());

fn lock_global_state() -> std::sync::MutexGuard<'static, ()> {
    GLOBAL_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn counters_accumulate_and_reset() {
    let _lock = lock_global_state();
    reset();
    on_open();
    on_open();
    on_pread(100);
    on_art_chunk();
    on_binary_tag_chunk();
    on_readahead_miss();
    on_prefetch_read(4096);
    let s = snapshot();
    assert_eq!(s.opens, 2);
    assert_eq!(s.preads, 1);
    assert_eq!(s.pread_bytes, 100);
    assert_eq!(s.art_chunks, 1);
    assert_eq!(s.binary_tag_chunks, 1);
    assert_eq!(s.readahead_misses, 1);
    assert_eq!(s.readahead_hits, 0);
    // Prefetch reads are counted apart from the serve path: a speculative
    // read must never inflate `preads`/`pread_bytes`.
    assert_eq!(s.prefetch_reads, 1);
    assert_eq!(s.prefetch_bytes, 4096);
    reset();
    assert_eq!(snapshot(), Snapshot::default());
}

#[test]
fn scan_counters_accumulate_and_reset() {
    let _lock = lock_global_state();
    reset();
    on_scan_open();
    on_scan_read(4096);
    on_scan_read(128);
    let s = snapshot();
    assert_eq!(s.scan_opens, 1);
    assert_eq!(s.scan_preads, 2);
    assert_eq!(s.scan_bytes_read, 4096 + 128);
    reset();
    assert_eq!(snapshot(), Snapshot::default());
}

#[test]
fn backing_fault_injects_eio_then_clears_on_drop() {
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    // Held for the whole test: the baseline (no-fault) reads below run
    // outside the `set_backing_fault` guard, so without this a concurrent
    // fault test could inject a fault into them.
    let _lock = lock_global_state();

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"hello world").unwrap();
    let f = std::fs::File::open(tmp.path()).unwrap();

    // No fault: real read succeeds.
    let mut buf = [0u8; 5];
    backing_read_exact_at(&f, &mut buf, 0).unwrap();
    assert_eq!(&buf, b"hello");

    {
        let _guard = set_backing_fault(BackingFault::Eio);
        let err = backing_read_exact_at(&f, &mut buf, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5), "EIO == 5");
    }

    // Guard dropped: fault cleared, real read works again.
    let mut buf2 = [0u8; 5];
    backing_read_exact_at(&f, &mut buf2, 6).unwrap();
    assert_eq!(&buf2, b"world");

    // Sanity: the std read path still fills the same bytes.
    let mut direct = [0u8; 5];
    f.read_exact_at(&mut direct, 0).unwrap();
    assert_eq!(&direct, b"hello");
}

#[test]
fn backing_fault_short_read_fills_prefix_then_errors() {
    use std::io::Write;
    let _lock = lock_global_state();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"abcdefgh").unwrap();
    let f = std::fs::File::open(tmp.path()).unwrap();

    let mut buf = [0u8; 8];
    let _guard = set_backing_fault(BackingFault::ShortRead { prefix: 3 });
    let err = backing_read_exact_at(&f, &mut buf, 0).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    assert_eq!(
        &buf[..3],
        b"abc",
        "prefix bytes were filled before the fault"
    );
}

/// #670: the appending read honours both injected faults, and leaves `out`
/// exactly as it was when one fires.
#[test]
fn backing_faults_apply_to_the_appending_read() {
    use std::io::Write;
    let _lock = lock_global_state();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"abcdefgh").unwrap();
    let f = std::fs::File::open(tmp.path()).unwrap();

    let mut out = b"x".to_vec();
    backing_read_append(&f, &mut out, 3, 0).unwrap();
    assert_eq!(out, b"xabc");
    {
        let _guard = set_backing_fault(BackingFault::Eio);
        let err = backing_read_append(&f, &mut out, 3, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5), "EIO == 5");
        assert_eq!(out, b"xabc");
    }
    let _guard = set_backing_fault(BackingFault::ShortRead { prefix: 2 });
    let err = backing_read_append(&f, &mut out, 3, 3).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    assert_eq!(out, b"xabc", "the prefix read is discarded with the fault");
}
