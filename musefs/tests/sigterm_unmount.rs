//! End-to-end: the `musefs` binary unmounts cleanly when sent SIGTERM, via the
//! CLI's fusermount3-based stop-signal handler. Ignored by default (needs
//! /dev/fuse + fusermount3), like the other FUSE e2e tests.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

// --- minimal proven FLAC fixture (mirrors musefs-fuse/tests/mount.rs) ---

fn flac_block(block_type: u8, body: &[u8], is_last: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.push((if is_last { 0x80 } else { 0 }) | (block_type & 0x7F));
    let len = body.len();
    out.push(u8::try_from((len >> 16) & 0xFF).unwrap());
    out.push(u8::try_from((len >> 8) & 0xFF).unwrap());
    out.push(u8::try_from(len & 0xFF).unwrap());
    out.extend_from_slice(body);
    out
}

fn streaminfo_body() -> Vec<u8> {
    let mut b = vec![
        0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0A, 0xC4, 0x42, 0xF0, 0x00,
        0x00, 0x00, 0x00,
    ];
    b.extend_from_slice(&[0u8; 16]);
    b
}

fn vorbis_comment_body(vendor: &str, comments: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&u32::try_from(vendor.len()).unwrap().to_le_bytes());
    out.extend_from_slice(vendor.as_bytes());
    out.extend_from_slice(&u32::try_from(comments.len()).unwrap().to_le_bytes());
    for c in comments {
        out.extend_from_slice(&u32::try_from(c.len()).unwrap().to_le_bytes());
        out.extend_from_slice(c.as_bytes());
    }
    out
}

fn make_flac(comments: &[&str], audio: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    out.extend_from_slice(&flac_block(0, &streaminfo_body(), false));
    out.extend_from_slice(&flac_block(4, &vorbis_comment_body("orig", comments), true));
    out.extend_from_slice(audio);
    out
}

fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    cond()
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        match child.try_wait().unwrap() {
            Some(status) => return Some(status),
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    None
}

#[test]
#[ignore = "requires /dev/fuse + fusermount3; run with: cargo test -p musefs -- --ignored"]
fn sigterm_unmounts_cleanly() {
    let bin = env!("CARGO_BIN_EXE_musefs");

    // Backing dir + on-disk DB scanned via the real binary.
    let backing = tempfile::tempdir().unwrap();
    std::fs::write(
        backing.path().join("a.flac"),
        make_flac(&["ARTIST=Alice", "TITLE=Song"], &[0xAB; 64]),
    )
    .unwrap();
    let dbfile = tempfile::NamedTempFile::new().unwrap();
    let db = dbfile.path().to_str().unwrap();
    let scan = Command::new(bin)
        .args(["scan", backing.path().to_str().unwrap(), "--db", db])
        .status()
        .unwrap();
    assert!(scan.success(), "scan failed");

    // Mount as a child process.
    let mp = tempfile::tempdir().unwrap();
    let mut child = Command::new(bin)
        .args([
            "mount",
            mp.path().to_str().unwrap(),
            "--db",
            db,
            "--template",
            "$artist/$title",
        ])
        .spawn()
        .unwrap();

    let song = mp.path().join("Alice").join("Song.flac");
    assert!(
        wait_until(|| song.exists(), Duration::from_secs(15)),
        "mount did not come up"
    );

    // Send SIGTERM and assert a clean exit + unmounted mountpoint.
    let pid = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();

    // After five seconds (`GRACE`) it forces its exit, so only a clean unmount is faster.
    let status = wait_exit(&mut child, Duration::from_secs(5))
        .unwrap_or_else(|| panic!("daemon did not unmount cleanly after SIGTERM"));
    assert!(status.success(), "daemon exited non-zero: {status:?}");
    assert!(
        !song.exists(),
        "mount still present after SIGTERM (stale endpoint)"
    );
}

#[test]
#[ignore = "requires /dev/fuse + fusermount3; run with: cargo test -p musefs -- --ignored"]
fn sigterm_exits_bounded_when_mount_is_busy() {
    let bin = env!("CARGO_BIN_EXE_musefs");

    // Backing dir + on-disk DB scanned via the real binary.
    let backing = tempfile::tempdir().unwrap();
    std::fs::write(
        backing.path().join("a.flac"),
        make_flac(&["ARTIST=Alice", "TITLE=Song"], &[0xAB; 64]),
    )
    .unwrap();
    let dbfile = tempfile::NamedTempFile::new().unwrap();
    let db = dbfile.path().to_str().unwrap();
    let scan = Command::new(bin)
        .args(["scan", backing.path().to_str().unwrap(), "--db", db])
        .status()
        .unwrap();
    assert!(scan.success(), "scan failed");

    // Mount as a child process.
    let mp = tempfile::tempdir().unwrap();
    let mut child = Command::new(bin)
        .args([
            "mount",
            mp.path().to_str().unwrap(),
            "--db",
            db,
            "--template",
            "$artist/$title",
        ])
        .spawn()
        .unwrap();

    let song = mp.path().join("Alice").join("Song.flac");
    assert!(
        wait_until(|| song.exists(), Duration::from_secs(15)),
        "mount did not come up"
    );

    // Hold an open fd on a file inside the mount: a non-lazy `fusermount3 -u`
    // now fails EBUSY, so the daemon's normal unmount can't free the FUSE
    // channel and it must fall back to lazy-detach + forced exit. This stands in
    // — deterministically — for the real-world "in-flight read against a wedged
    // backing store at SIGTERM" case, which is the same code path (unmount can't
    // let the blocking mount return).
    let busy = std::fs::File::open(&song).unwrap();

    let pid = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();

    // The daemon must still exit within a bound (the handler's GRACE is 5s)
    // rather than hanging until the init system's SIGKILL.
    let status = wait_exit(&mut child, Duration::from_secs(20))
        .unwrap_or_else(|| panic!("daemon hung on SIGTERM with the mount busy"));
    assert!(status.success(), "daemon exited non-zero: {status:?}");

    // The mountpoint is free again, although the file is still open. A dead mount there
    // gives an error, or is another device than the folder it is in.
    let device = |path: &std::path::Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map(|meta| meta.dev())
    };
    let left = device(mp.path());
    let free = left.as_ref().ok() == device(mp.path().parent().unwrap()).as_ref().ok();
    drop(busy);
    if !free {
        let _ = Command::new("fusermount3")
            .args(["-u", "-z", mp.path().to_str().unwrap()])
            .status();
    }
    assert!(free, "still mounted after the exit: {left:?}");
}

/// Listing, stat-ing and copying are what every client does, so none may reach a
/// handler fuser answers with a `[Not Implemented]` warning: it lands in the same
/// default log as the serve failures an operator has to see (#364, #624).
#[test]
#[ignore = "requires /dev/fuse + fusermount3; run with: cargo test -p musefs -- --ignored"]
fn ordinary_reads_log_no_unimplemented_requests() {
    let bin = env!("CARGO_BIN_EXE_musefs");
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    for sub in ["backing", "mnt"] {
        std::fs::create_dir(at(sub)).unwrap();
    }
    std::fs::write(
        at("backing").join("a.flac"),
        make_flac(&["ARTIST=Alice", "TITLE=Song"], &[0xAB; 64]),
    )
    .unwrap();
    let scan = Command::new(bin)
        .arg("scan")
        .arg(at("backing"))
        .arg("--db")
        .arg(at("m.db"))
        .status()
        .unwrap();
    assert!(scan.success(), "scan failed");

    let mut child = Command::new(bin)
        .arg("mount")
        .arg(at("mnt"))
        .arg("--db")
        .arg(at("m.db"))
        .args(["--template", "$artist/$title"])
        .env_remove("RUST_LOG")
        .stderr(std::fs::File::create(at("log")).unwrap())
        .spawn()
        .unwrap();
    let song = at("mnt").join("Alice").join("Song.flac");
    let up = wait_until(|| song.exists(), Duration::from_secs(15));
    let client = |program: &str, args: &[&std::path::Path]| {
        let out = Command::new(program).args(args).output().unwrap();
        out.status.success()
    };
    let read = up
        && client("ls", &["-lR".as_ref(), &at("mnt")])
        && client("stat", &[&song])
        && client("cp", &["-p".as_ref(), &song, &at("copy.flac")]);

    let pid = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    wait_exit(&mut child, Duration::from_secs(15)).expect("daemon exits on SIGTERM");
    let log = std::fs::read_to_string(at("log")).unwrap();
    assert!(read, "mounted: {up}, but a client failed; log:\n{log}");
    assert!(!log.contains("Not Implemented"), "{log}");
}
