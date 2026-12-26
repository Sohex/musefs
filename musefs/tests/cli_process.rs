//! Process-boundary coverage for the packaged `musefs` binary: clap dispatch,
//! exit codes, stderr, `--version`, `scan`/`revalidate` wiring, and the
//! `MUSEFS_*` environment-variable contract (clap's `env` feature). The
//! library-level `musefs-cli` tests call `run_scan` directly and never exercise
//! `main`'s arg-parse → error-format → exit-status contract; these do, by
//! spawning the real binary (`CARGO_BIN_EXE_musefs`). CLI flags and env vars are
//! two triggers for the same contract, so they share one spawn fixture here.
//!
//! `env_clear()` is deliberate: it guarantees no ambient `MUSEFS_*` leaks in from
//! the developer's shell, keeping the cases parallel-safe. It is safe — the
//! binary is launched by absolute path (`CARGO_BIN_EXE_musefs`), and the
//! assertions key on stderr that `main` emits via anyhow/eprintln, not through
//! env_logger, so a cleared `RUST_LOG` does not suppress it. All cases are
//! non-FUSE, so they run in the default suite without `/dev/fuse`: the children
//! fail fast at arg-parse (exit 2) or at the mount runtime's missing-db guard
//! (exit 1), never reaching a mount.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn musefs() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_musefs"));
    // No MUSEFS_* should leak in from the developer's shell.
    cmd.env_clear();
    cmd
}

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

fn vorbis_comment_body(comments: &[&str]) -> Vec<u8> {
    let vendor = "orig";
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
    out.extend_from_slice(&flac_block(4, &vorbis_comment_body(comments), true));
    out.extend_from_slice(audio);
    out
}

/// A directory holding one ingestible FLAC, plus the DB path to scan it into.
fn library_with_one_flac() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("library");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(
        target.join("a.flac"),
        make_flac(&["ARTIST=Alice", "TITLE=Song"], &[0xAB; 32]),
    )
    .unwrap();
    let db = dir.path().join("library.db");
    (dir, target, db)
}

/// A DB path that does not exist (its parent directory is absent too), so the
/// mount runtime's missing-db guard rejects it deterministically — proving we
/// got *past* arg parsing into mount execution.
fn unopenable_db(dir: &Path, name: &str) -> PathBuf {
    dir.join("missing").join(name)
}

#[test]
fn version_flag_reports_the_package_version() {
    for flag in ["--version", "-V"] {
        let out = musefs().arg(flag).output().unwrap();
        assert!(
            out.status.success(),
            "`musefs {flag}` should exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "`musefs {flag}` should print {}, stdout: {stdout}",
            env!("CARGO_PKG_VERSION")
        );
    }
}

#[test]
fn version_flag_propagates_to_subcommands() {
    // propagate_version: `musefs scan --version` reports the same version rather
    // than erroring on an unexpected argument.
    let out = musefs().args(["scan", "--version"]).output().unwrap();
    assert!(
        out.status.success(),
        "`musefs scan --version` should exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(env!("CARGO_PKG_VERSION")),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn scan_succeeds_and_ingests_through_the_binary() {
    let (_dir, target, db) = library_with_one_flac();
    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "scan should exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The DB landed at the --db path (db-path wiring) ...
    assert!(db.exists(), "scan should create the DB at --db");
    // ... and the library target was actually walked and ingested (the summary
    // reports one scanned file).
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("1 file(s)"),
        "expected one ingested file in the summary, stdout: {stdout}"
    );
}

#[test]
fn scan_with_a_failing_file_exits_two() {
    // A per-file ingest failure does not abort the batch, but it must surface as a
    // non-zero exit so a pipeline like `scan && mount` can detect partial/total
    // ingest failure. Exit 2 is the chosen signal (#554).
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("library");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(
        target.join("good.flac"),
        make_flac(&["TITLE=Good"], &[0xAB; 32]),
    )
    .unwrap();
    std::fs::write(target.join("bad.flac"), b"not a flac at all").unwrap();
    let db = dir.path().join("library.db");

    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "a scan with a failing file should exit 2, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The good file still ingested; the failure is a signal, not a rollback.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("failed 1"),
        "expected the summary to report one failure, stdout: {stdout}"
    );
}

#[test]
fn scan_with_checksum_full_exits_zero() {
    let (_dir, target, db) = library_with_one_flac();
    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .arg("--checksum")
        .arg("full")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "scan --checksum full should exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(db.exists(), "scan should create the DB at --db");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("1 file(s)"),
        "expected one ingested file in the summary, stdout: {stdout}"
    );
}

/// #707: the alias deprecated in 1.2.0 is gone, and asking for it is a usage
/// error like any other unknown flag — not a scan that quietly ran instead.
#[test]
fn scan_revalidate_flag_is_a_usage_error() {
    let (_dir, target, db) = library_with_one_flac();
    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .arg("--revalidate")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("--revalidate"), "stderr: {stderr}");
    assert!(
        !db.exists(),
        "a refused scan must not have created the store"
    );
}

/// #707: clap never reads a variable no flag declares, so the retired one is
/// refused explicitly. Ignoring it would turn a unit file's revalidate into a
/// full scan without a word.
#[test]
fn retired_revalidate_env_is_refused() {
    let (_dir, target, db) = library_with_one_flac();
    // Any non-empty value, `false` and `0` included: the refusal is about the
    // variable still being set, not about what it asks for. Reading `false` as
    // "off" would carry on silently for exactly the unit files that most need
    // telling that the variable no longer does anything.
    for value in ["true", "false", "0"] {
        let out = musefs()
            .arg("scan")
            .arg(&target)
            .arg("--db")
            .arg(&db)
            .env("MUSEFS_REVALIDATE", value)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "MUSEFS_REVALIDATE={value}, stderr: {stderr}"
        );
        assert!(
            stderr.contains("MUSEFS_REVALIDATE") && stderr.contains("`revalidate` subcommand"),
            "MUSEFS_REVALIDATE={value}: the refusal should name the variable and its \
             replacement, stderr: {stderr}"
        );
        assert!(
            !db.exists(),
            "MUSEFS_REVALIDATE={value}: a refused scan must not have created the store"
        );
    }

    // Empty is unset, as it is for every variable clap reads.
    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .env("MUSEFS_REVALIDATE", "")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What `mount`, `scan` and `revalidate` print while a track awaits the
/// revalidate an upgrade left owed.
const OWED_REVALIDATE: &str = "have not been re-probed since the store was upgraded";

/// Run `musefs` with `args` and hand back its stderr, having checked it
/// succeeded.
fn stderr_of_success(args: &[&std::ffi::OsStr]) -> String {
    let out = musefs().args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "musefs {args:?}, stderr: {stderr}");
    stderr
}

/// #705: while any track awaits its re-probe, each of the three commands that
/// open the store for ordinary work says so on stderr — `migrate`'s one report
/// scrolls away and the gap does not. Once a revalidate has re-probed the track,
/// none of them does.
///
/// `mount` is reached through `--dry-run`, which opens the store and warns
/// exactly as a mount does and stops before FUSE, so this needs no `/dev/fuse`.
/// `scan` and `revalidate` are pointed at an empty directory, so they leave the
/// owed row as it is.
#[test]
fn every_store_command_warns_of_an_owed_revalidate_until_it_has_run() {
    let (dir, library, db) = library_with_one_flac();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    // The row an upgrade leaves: neither a fingerprint nor an inode. Canonical,
    // as a scan stores it, so a revalidate of `library` reaches it.
    let track = std::fs::canonicalize(library.join("a.flac")).unwrap();
    musefs_db::Db::open(&db)
        .unwrap()
        .upsert_track(&musefs_db::NewTrack {
            backing_path: track,
            format: musefs_db::Format::Flac,
            audio_offset: 0,
            audio_length: 1,
            backing_size: 1,
            backing_mtime_ns: 0,
            backing_ctime_ns: 0,
            backing_ino: None,
        })
        .unwrap();

    let (db, elsewhere, library) = (db.as_os_str(), elsewhere.as_os_str(), library.as_os_str());
    let commands: [(&str, Vec<&std::ffi::OsStr>); 3] = [
        (
            "mount",
            vec!["mount".as_ref(), "--db".as_ref(), db, "--dry-run".as_ref()],
        ),
        (
            "scan",
            vec!["scan".as_ref(), elsewhere, "--db".as_ref(), db],
        ),
        (
            "revalidate",
            vec!["revalidate".as_ref(), elsewhere, "--db".as_ref(), db],
        ),
    ];

    for (name, args) in &commands {
        let stderr = stderr_of_success(args);
        assert!(
            stderr.contains(OWED_REVALIDATE) && stderr.contains("1 track(s)"),
            "`{name}` must warn while a revalidate is owed, stderr: {stderr}"
        );
    }

    // The revalidate that re-probes the track does not warn about it afterwards.
    let stderr = stderr_of_success(&["revalidate".as_ref(), library, "--db".as_ref(), db]);
    assert!(
        !stderr.contains(OWED_REVALIDATE),
        "the revalidate that re-probed every track must not warn, stderr: {stderr}"
    );
    for (name, args) in &commands {
        let stderr = stderr_of_success(args);
        assert!(
            !stderr.contains(OWED_REVALIDATE),
            "`{name}` must not warn once every track is re-probed, stderr: {stderr}"
        );
    }
}

#[test]
fn scan_prune_and_revalidate_force_are_usage_errors() {
    let (_dir, target, db) = library_with_one_flac();
    for argv in [
        [
            "scan",
            target.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--prune",
        ],
        [
            "revalidate",
            target.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--force",
        ],
    ] {
        let out = musefs().args(argv).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "usage error should exit 2, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A folder whose files are all gone may be a drive that is not mounted when it is a
/// target. It is that beside the library around it too, in either order, and in the dry
/// run as well. When only the library is named it is one of its folders.
#[test]
fn a_folder_that_is_a_target_is_judged_as_one_beside_the_library_too() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let root = dir.path().join("music");
    let inner = root.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    for file in [root.join("kept.flac"), inner.join("gone.flac")] {
        std::fs::write(file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    }
    let run = |command: &str, targets: &[&Path], extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(command).args(targets).arg("--db").arg(&db);
        let out = musefs.args(extra).output().unwrap();
        (
            out.status.code(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    assert_eq!(run("scan", &[&root], &[]).0, Some(0));
    std::fs::remove_file(inner.join("gone.flac")).unwrap();
    std::fs::write(inner.join("cover.jpg"), b"x").unwrap();

    let dry = ["--prune", "--dry-run"];
    assert_eq!(run("revalidate", &[&inner], &dry).0, Some(1));
    for targets in [[&*inner, &*root], [&*root, &*inner]] {
        for extra in [&dry[..], &["--prune"]] {
            let (code, stdout, stderr) = run("revalidate", &targets, extra);
            assert_eq!(code, Some(2), "{stderr}");
            assert!(!stdout.contains("would prune "), "{stdout}");
            assert_eq!(count(&db, "tracks"), 2);
        }
    }
    let (code, stdout, stderr) = run("revalidate", &[&root], &dry);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout.matches("would prune ").count(), 1, "{stdout}");
    assert_eq!(stdout.matches("1 would be pruned").count(), 1, "{stdout}");
    let (code, _, stderr) = run("revalidate", &[&root], &["--prune"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(count(&db, "tracks"), 1);
}

/// The dry run makes no store of an empty file.
#[test]
fn a_prune_dry_run_leaves_a_file_that_is_no_store_alone() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    std::fs::write(&db, b"").unwrap();
    let mut musefs = musefs();
    musefs
        .arg("revalidate")
        .arg(dir.path())
        .arg("--db")
        .arg(&db);
    let out = musefs.args(["--prune", "--dry-run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(std::fs::read(&db).unwrap(), b"");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// A drive that is not mounted does not hold up the targets after it.
#[test]
fn a_refused_prune_goes_on_to_the_next_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let roots = ["away", "here"].map(|name| dir.path().join(name));
    for root in &roots {
        std::fs::create_dir(root).unwrap();
        for file in ["a.flac", "b.flac"] {
            std::fs::write(root.join(file), make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
        }
    }
    let run = |command: &str, targets: &[PathBuf], extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(command).args(targets).arg("--db").arg(&db);
        let out = musefs.args(extra).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(run("scan", &roots, &[]).0, Some(0));
    std::fs::remove_file(roots[0].join("a.flac")).unwrap();
    std::fs::remove_file(roots[0].join("b.flac")).unwrap();
    std::fs::remove_file(roots[1].join("a.flac")).unwrap();

    let (code, stderr) = run("revalidate", &roots, &["--prune", "--dry-run"]);
    assert_eq!(code, Some(1), "{stderr}");
    let refusal = "would refuse to prune 1 of 2 targets";
    assert!(stderr.contains(refusal), "{stderr}");
    let (code, stderr) = run("revalidate", &roots, &["--prune"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("refused to prune 1 of 2 targets"),
        "{stderr}"
    );
    assert_eq!(count(&db, "tracks"), 3, "only the one gone from `here`");

    let (code, stderr) = run("revalidate", &roots, &["--prune", "--confirm"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(count(&db, "tracks"), 1);
}

/// A target inside another is covered by that one: nothing is refused for it and then
/// deleted after all, and a dry run counts each file once (#854).
#[test]
fn a_target_inside_another_is_covered_by_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let (outer, inner) = (dir.path().join("p"), dir.path().join("p/child"));
    std::fs::create_dir_all(&inner).unwrap();
    for file in ["a.flac", "child/b.flac", "child/c.flac"].map(|file| outer.join(file)) {
        std::fs::write(file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    }
    std::fs::write(inner.join("cover.jpg"), b"jpeg").unwrap();
    let run = |command: &str, targets: &[&PathBuf], extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(command).args(targets).arg("--db").arg(&db);
        let out = musefs.args(extra).output().unwrap();
        let text = [&out.stdout[..], &out.stderr].concat();
        (out.status.code(), String::from_utf8(text).unwrap())
    };
    assert_eq!(run("scan", &[&outer], &[]).0, Some(0));
    std::fs::remove_file(inner.join("b.flac")).unwrap();
    std::fs::write(outer.join("a.flac"), make_flac(&["TITLE=T"], &[0xBB; 40])).unwrap();

    let covered = format!("{} is covered by {}", inner.display(), outer.display());
    for targets in [[&inner, &outer, &outer], [&outer, &inner, &outer]] {
        let (code, said) = run("revalidate", &targets, &["--prune", "--dry-run"]);
        assert_eq!(code, Some(0), "{said}");
        assert!(said.contains(&covered), "{said}");
        assert_eq!(said.matches("dry run of").count(), 1, "{said}");
        assert!(said.contains("1 would be updated"), "{said}");
        assert_eq!(said.matches("would prune ").count(), 1, "{said}");
    }
    let (code, said) = run("revalidate", &[&inner, &outer], &["--prune"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains(&covered), "{said}");
    assert!(!said.contains("refused"), "{said}");
    assert_eq!(count(&db, "tracks"), 2);

    // Without any of its files it may be a drive that is not there. Its tracks stay, as they
    // would if it were the only target, and the run does not pass for a clean one.
    std::fs::remove_file(inner.join("c.flac")).unwrap();
    for (targets, extra) in [
        ([&inner, &outer], &["--prune", "--dry-run"][..]),
        ([&inner, &outer], &["--prune"]),
        ([&outer, &inner], &["--prune"]),
    ] {
        let (code, said) = run("revalidate", &targets, extra);
        assert_eq!(code, Some(2), "{said}");
        let kept = format!(
            "kept 1 track(s) whose files are gone, because {} is without any of its stored files",
            inner.canonicalize().unwrap().display()
        );
        assert!(said.contains(&kept), "{said}");
        assert!(said.contains("add --confirm"), "{said}");
        assert_eq!(count(&db, "tracks"), 2);
    }
    let (code, said) = run("revalidate", &[&inner, &outer], &["--prune", "--confirm"]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(count(&db, "tracks"), 1);
}

/// A drive that was named and is not there stops a prune before it begins, wherever it is
/// named. The library around it would otherwise be pruned without knowing of it.
#[test]
fn a_prune_does_nothing_while_a_target_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let (music, usb, link) = (
        dir.path().join("music"),
        dir.path().join("music/usb"),
        dir.path().join("link"),
    );
    std::fs::create_dir_all(&usb).unwrap();
    std::os::unix::fs::symlink(&usb, &link).unwrap();
    for file in ["a.flac", "b.flac", "usb/c.flac"].map(|file| music.join(file)) {
        std::fs::write(file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    }
    let run = |command: &str, targets: &[&PathBuf], extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(command).args(targets).arg("--db").arg(&db);
        let out = musefs.args(extra).output().unwrap();
        let text = [&out.stdout[..], &out.stderr].concat();
        (out.status.code(), String::from_utf8(text).unwrap())
    };
    assert_eq!(run("scan", &[&music], &[]).0, Some(0));
    std::fs::remove_dir_all(&usb).unwrap();
    std::fs::remove_file(music.join("b.flac")).unwrap();
    for (missing, extra) in [
        (&usb, &["--prune", "--recursive"][..]),
        (&usb, &["--prune", "--recursive", "--dry-run"]),
        (&usb, &["--prune", "--recursive", "--confirm"]),
        (&link, &["--prune", "--recursive"]),
    ] {
        for targets in [[&music, missing], [missing, &music]] {
            let (code, said) = run("revalidate", &targets, extra);
            assert_eq!(code, Some(1), "{said}");
            assert!(said.contains(&missing.display().to_string()), "{said}");
            assert!(said.contains("nothing was deleted"), "{said}");
            assert!(!said.contains("would prune"), "{said}");
            assert_eq!(count(&db, "tracks"), 3);
        }
    }
    // Without `--prune` there is nothing to lose, and what comes before it is refreshed.
    let (code, said) = run("revalidate", &[&music, &usb], &[]);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("revalidated"), "{said}");
    // The library by itself is as it was.
    let (code, said) = run("revalidate", &[&music], &["--prune", "--recursive"]);
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(count(&db, "tracks"), 1);
}

/// A target is where it was when the prune began. A link that has come to lead to another
/// place since would take the prune there, and past the protection of what was named. So it
/// goes on where the link led.
#[test]
fn a_prune_does_not_follow_a_target_that_is_led_elsewhere() {
    use std::io::BufRead;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let db = root.join("m.db");
    for file in [
        "first/in/a.flac",
        "music/b.flac",
        "music/usb/c.flac",
        "other/d.flac",
        "other/e.flac",
    ] {
        let file = root.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    }
    let scan = (musefs().arg("scan").arg(&root).arg("--db").arg(&db))
        .output()
        .unwrap();
    assert!(scan.status.success());
    let link = root.join("link");
    std::os::unix::fs::symlink(root.join("other"), &link).unwrap();
    std::fs::remove_file(root.join("other/e.flac")).unwrap();
    // Gone, with something left in its folder.
    std::fs::rename(
        root.join("music/usb/c.flac"),
        root.join("music/usb/left.txt"),
    )
    .unwrap();
    std::fs::write(
        root.join("first/in/a.flac"),
        make_flac(&["TITLE=T"], &[0xBB; 40]),
    )
    .unwrap();

    // The first pass has something to write, and waits for this.
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut prune = musefs();
    prune.arg("revalidate").arg("--prune").arg("--db").arg(&db);
    for target in ["first", "first/in", "link", "music/usb"] {
        prune.arg(root.join(target));
    }
    let mut child = prune
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = String::new();
    let mut lines = std::io::BufReader::new(child.stderr.take().unwrap());
    lines.read_line(&mut said).unwrap();
    // By then it has looked where all of them are.
    assert!(said.contains("is covered by"), "{said}");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(root.join("music"), &link).unwrap();
    writer.execute_batch("COMMIT").unwrap();
    std::io::Read::read_to_string(&mut lines, &mut said).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(1), "{said}");
    // That is for the drive, which has none of its files.
    let refused = format!(
        "refusing to prune {}: none of",
        root.join("music/usb").display()
    );
    assert!(said.contains(&refused), "{said}");
    assert!(said.contains("refused to prune 1 of 3 targets"), "{said}");
    let store = musefs_db::Db::open(&db).unwrap();
    let left = [
        "first/in/a.flac",
        "music/b.flac",
        "music/usb/c.flac",
        "other/d.flac",
    ];
    for file in left {
        let track = store.get_track_by_path(&root.join(file)).unwrap();
        assert!(track.is_some(), "{file}: {said}");
    }
    assert_eq!(count(&db, "tracks"), 4, "{said}");
}

/// What is no file is not opened, though a track is stored for it and it is asked for by
/// name: a FIFO never answers.
#[test]
fn a_target_inside_another_that_is_no_file_is_not_opened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let (root, song) = (dir.path().join("p"), dir.path().join("p/a.flac"));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(&song, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    let revalidate = |extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg("revalidate").args([&root, &song]).args(extra);
        let mut child = (musefs.arg("--db").arg(&db))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..600 {
            if let Some(status) = child.try_wait().unwrap() {
                return status.code();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("{extra:?}: it hangs");
    };
    let mut scan = musefs();
    scan.args(["scan".as_ref(), root.as_os_str()]);
    assert!(scan.arg("--db").arg(&db).status().unwrap().success());
    std::fs::remove_file(&song).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&song).status();
    assert!(made.unwrap().success());
    for extra in [&[][..], &["--prune", "--dry-run"], &["--prune"]] {
        assert_eq!(revalidate(extra), Some(0), "{extra:?}");
    }
    assert_eq!(count(&db, "tracks"), 1);
}

/// With links followed two targets can lead to one track. The second pass finds it as the
/// first one left it, and so does the second dry run.
#[test]
fn a_dry_run_over_linked_targets_counts_what_the_prune_does() {
    for first in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.db");
        let roots = ["a", "b"].map(|name| dir.path().join(name));
        for root in &roots {
            std::fs::create_dir(root).unwrap();
        }
        let files = ["b/one.flac", "b/two.flac", "b/gone.flac", "a/own.flac"];
        for file in files.map(|file| dir.path().join(file)) {
            std::fs::write(file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
        }
        // A form that is refused, with a track from before it was.
        let chunk = |id: &[u8], body: &[u8]| {
            let len = u32::try_from(body.len()).unwrap().to_le_bytes();
            [id, &len, body].concat()
        };
        let fmt = chunk(
            b"fmt ",
            b"\x01\0\x01\0\x44\xAC\0\0\x88\x58\x01\0\x02\0\x10\0",
        );
        let body = [&b"WAVE"[..], &fmt, &chunk(b"data", &[7; 64])].concat();
        let wav = dir.path().join("b/odd.wav");
        std::fs::write(&wav, chunk(b"RIFF", &body)).unwrap();
        std::os::unix::fs::symlink(&roots[1], roots[0].join("link")).unwrap();
        let run = |command: &str, extra: &[&str]| {
            let mut musefs = musefs();
            let targets = [&roots[first], &roots[1 - first]];
            musefs.arg(command).args(targets).arg("--db").arg(&db);
            let out = musefs
                .arg("--follow-symlinks")
                .args(extra)
                .output()
                .unwrap();
            (
                out.status.code(),
                String::from_utf8(out.stdout).unwrap(),
                String::from_utf8(out.stderr).unwrap(),
            )
        };
        assert_eq!(run("scan", &[]).0, Some(0));
        std::fs::write(&wav, chunk(b"RF64", &body)).unwrap();
        std::fs::remove_file(dir.path().join("b/gone.flac")).unwrap();
        std::fs::write(
            dir.path().join("b/one.flac"),
            make_flac(&["TITLE=T"], &[0xBB; 40]),
        )
        .unwrap();
        // The four counts of each target's line.
        let counts = |out: &str| -> Vec<Vec<u32>> {
            (out.lines())
                .filter_map(|line| line.split_once(" updated, ").map(|_| line))
                .map(|line| {
                    let counts = line.rsplit_once(": ").unwrap().1;
                    let counts = counts.split_once(" failed").unwrap().0;
                    (counts.split([' ', ',']))
                        .filter_map(|word| word.parse().ok())
                        .collect()
                })
                .collect()
        };
        let (would, dry, _) = run("revalidate", &["--prune", "--dry-run"]);
        let (did, real, said) = run("revalidate", &["--prune"]);
        assert_eq!(
            counts(&dry),
            counts(&real),
            "{first}: {dry}\n{real}\n{said}"
        );
        assert_eq!(counts(&real).len(), 2);
        let updated: u32 = counts(&real).iter().map(|counts| counts[0]).sum();
        assert_eq!(updated, 1, "{real}");
        assert_eq!(would, did);
    }
}

/// A walk does not get past a folder that cannot be listed, but a target below it may
/// still be reached by its name: a folder, or a file.
#[test]
fn a_target_behind_a_folder_that_cannot_be_listed_is_updated_with_the_outer_one() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let (outer, locked) = (dir.path().join("p"), dir.path().join("p/locked"));
    let inner = locked.join("album");
    std::fs::create_dir_all(&inner).unwrap();
    let file = inner.join("a.flac");
    std::fs::write(&file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode)).unwrap();
    let run = |command: &str, targets: &[&PathBuf], extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(command).args(targets).arg("--db").arg(&db);
        let out = musefs.args(extra).output().unwrap();
        String::from_utf8([out.stdout, out.stderr].concat()).unwrap()
    };
    run("scan", &[&inner], &[]);
    std::fs::write(&file, make_flac(&["TITLE=T"], &[0xBB; 40])).unwrap();
    mode(0o100);
    let as_root = std::fs::read_dir(&locked).is_ok();
    let dry = [&inner, &file]
        .map(|target| run("revalidate", &[target, &outer], &["--prune", "--dry-run"]));
    let real = run("revalidate", &[&file, &outer], &[]);
    mode(0o700);
    if !as_root {
        for dry in dry {
            assert!(dry.contains("is covered by"), "{dry}");
            assert!(dry.contains("1 would be updated"), "{dry}");
        }
        assert!(real.contains("1 updated"), "{real}");
    }
}

/// What is stored under both of two targets is pruned once, with the outer one: a refusal
/// for the inner one was followed by the outer one deleting its tracks. The dry run says
/// the same, and so does the other order.
#[test]
fn a_target_behind_a_folder_that_cannot_be_listed_is_pruned_once() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (outer, locked) = (dir.path().join("p"), dir.path().join("p/locked"));
    let inner = locked.join("album");
    std::fs::create_dir_all(&inner).unwrap();
    let files = [
        "here.flac",
        "locked/album/gone.flac",
        "locked/album/there.flac",
    ];
    let files = files.map(|file| outer.join(file));
    for file in &files {
        std::fs::write(file, make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    }
    std::fs::write(inner.join("cover.jpg"), b"jpeg").unwrap();
    let run = |db: &PathBuf, command: &str, targets: &[&PathBuf], extra: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(command).args(targets).arg("--db").arg(db);
        let out = musefs.args(extra).output().unwrap();
        let text = [&out.stdout[..], &out.stderr].concat();
        (out.status.code(), String::from_utf8(text).unwrap())
    };
    let stores = ["1.db", "2.db"].map(|name| dir.path().join(name));
    for db in &stores {
        assert_eq!(run(db, "scan", &[&outer], &[]).0, Some(0));
    }
    std::fs::remove_file(&files[1]).unwrap();
    let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o100);
    let mut said = Vec::new();
    for (db, targets) in stores.iter().zip([[&inner, &outer], [&outer, &inner]]) {
        said.push(run(db, "revalidate", &targets, &["--prune", "--dry-run"]));
        said.push(run(db, "revalidate", &targets, &["--prune"]));
    }
    mode(0o700);
    let said_first = said[0].0;
    for (n, (code, said)) in said.iter().enumerate() {
        assert_eq!(*code, said_first, "{n}: {said}");
        assert!(!said.contains("refuse"), "{n}: {said}");
        assert!(!said.contains("Nothing was deleted"), "{n}: {said}");
        let would = ["1 would be pruned", "1 pruned"][n % 2];
        assert_eq!(said.matches(would).count(), 1, "{n}: {said}");
    }
    for db in &stores {
        assert_eq!(count(db, "tracks"), 2);
    }
}

/// One of a target's drives is offline: its tracks stay, the run says which folders and
/// how to go on, and does not pass for a clean one.
#[test]
fn a_prune_reports_the_folders_it_kept_and_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.db");
    let root = dir.path().join("music");
    let albums: Vec<PathBuf> = (0..12).map(|n| root.join(format!("album{n:02}"))).collect();
    for album in &albums {
        std::fs::create_dir_all(album).unwrap();
        std::fs::write(album.join("a.flac"), make_flac(&["TITLE=T"], &[0xAA; 30])).unwrap();
    }
    let run = |args: &[&str]| {
        let mut musefs = musefs();
        let out = musefs
            .args([args[0].as_ref(), root.as_os_str()])
            .args(&args[1..])
            .arg("--db")
            .arg(&db)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(run(&["scan"]).0, Some(0));
    std::fs::remove_file(albums[0].join("a.flac")).unwrap();
    for album in &albums[1..11] {
        std::fs::remove_dir_all(album).unwrap();
    }
    for args in [
        &["revalidate", "--prune", "--dry-run"][..],
        &["revalidate", "--prune", "--quiet"],
    ] {
        let (code, stderr) = run(args);
        assert_eq!(code, Some(2), "{stderr}");
        assert_eq!(stderr.matches("kept 1 track(s)").count(), 10, "{stderr}");
        assert!(stderr.contains("album00 is empty, as when"), "{stderr}");
        assert!(stderr.contains("album01 is gone too"), "{stderr}");
        assert!(stderr.contains("and in 1 more folder(s)"), "{stderr}");
        assert!(stderr.contains("add --confirm"), "{stderr}");
        assert!(stderr.contains("add --recursive"), "{stderr}");
        assert_eq!(count(&db, "tracks"), 12);
    }
    std::fs::create_dir(&albums[1]).unwrap();
    std::fs::write(albums[1].join("cover.jpg"), b"x").unwrap();
    let (code, stderr) = run(&["revalidate", "--prune"]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(!stderr.contains("more folder(s)"), "{stderr}");
    assert_eq!(
        count(&db, "tracks"),
        11,
        "album01 is there, without its track"
    );

    let (code, stderr) = run(&["revalidate", "--prune", "--recursive", "--confirm"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(count(&db, "tracks"), 1);
}

/// The list a dry run prints is what the prune then deletes, and it writes nothing: not
/// the refresh of a changed file, nor a store that is not there.
#[test]
fn a_prune_dry_run_lists_what_the_prune_deletes_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap().join("music");
    let db = dir.path().join("m.db");
    std::fs::create_dir(&root).unwrap();
    let file = |name: &str| root.join(name);
    for name in ["gone.flac", "kept.flac", "refused.wav"] {
        let bytes = if name.ends_with("wav") {
            let fmt = [1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0];
            let mut wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0".to_vec();
            wav.extend(fmt);
            wav.extend(b"data\x04\0\0\0abcd");
            wav
        } else {
            make_flac(&["TITLE=T"], &[0xAA; 30])
        };
        std::fs::write(file(name), bytes).unwrap();
    }
    let run = |db: &Path, args: &[&str], env: Option<&str>| {
        let mut musefs = musefs();
        // Named twice, as overlapping targets are: a track is listed once.
        musefs.args([args[0].as_ref(), root.as_os_str(), root.as_os_str()]);
        musefs.arg("--db").arg(db).args(&args[1..]);
        if let Some(value) = env {
            musefs.env("MUSEFS_PRUNE", value);
        }
        let out = musefs.output().unwrap();
        (
            out.status.code(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    assert_eq!(run(&db, &["scan"], None).0, Some(0));
    std::fs::remove_file(file("gone.flac")).unwrap();
    std::fs::write(file("kept.flac"), make_flac(&["TITLE=T"], &[0xAA; 60])).unwrap();
    let mut rf64 = std::fs::read(file("refused.wav")).unwrap();
    rf64[..4].copy_from_slice(b"RF64");
    rf64.extend([0; 8]);
    std::fs::write(file("refused.wav"), rf64).unwrap();

    let stored = || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let mut rows = conn
            .prepare("SELECT CAST(backing_path AS TEXT), audio_length, updated_at FROM tracks ORDER BY 1")
            .unwrap();
        rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<(String, i64, i64)>, _>>()
            .unwrap()
    };
    let before = stored();
    // `MUSEFS_PRUNE=false` satisfies what clap asks of `--dry-run`, and still
    // nothing is written.
    for (args, env) in [
        (&["revalidate", "--prune", "--dry-run"][..], None),
        (&["revalidate", "--dry-run"], Some("false")),
        (&["revalidate", "--prune", "--dry-run", "--quiet"], None),
    ] {
        let (code, stdout, stderr) = run(&db, args, env);
        // The refused file fails, as it does in the prune.
        assert_eq!(code, Some(2), "{stderr}");
        let listed: Vec<&str> = stdout.lines().filter(|l| l.starts_with("would")).collect();
        assert_eq!(listed.len(), 2, "{stdout}");
        assert!(
            listed[0].contains("refused.wav: unsupported ") && listed[0].contains("RF64"),
            "{stdout}"
        );
        assert!(
            listed[1].ends_with("gone.flac: the file is gone"),
            "{stdout}"
        );
        let summary = "1 would be updated, 0 unchanged, 2 would be pruned, 1 failed in ";
        assert_eq!(
            stdout.contains(summary),
            !args.contains(&"--quiet"),
            "{stdout}"
        );
        assert_eq!(stored(), before);
    }

    let (code, stdout, stderr) = run(&db, &["revalidate", "--prune", "-v"], None);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stdout.contains("1 updated, 0 unchanged, 2 pruned, 1 failed"),
        "{stdout}"
    );
    assert!(stderr.contains("gone.flac: the file is gone"), "{stderr}");
    let after = stored();
    assert_eq!(after.len(), 1);
    assert!(after[0].0.ends_with("kept.flac"));

    // What stops the prune stops the dry run.
    std::fs::remove_file(file("kept.flac")).unwrap();
    let (code, stdout, stderr) = run(&db, &["revalidate", "--prune", "--dry-run"], None);
    assert_eq!((code, &*stdout), (Some(1), ""), "{stderr}");
    assert!(stderr.contains("refusing to prune"), "{stderr}");
    let all = ["revalidate", "--prune", "--confirm", "--dry-run"];
    let (code, stdout, stderr) = run(&db, &all, None);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("kept.flac: the file is gone"), "{stdout}");
    assert_eq!(stored(), after);

    let missing = dir.path().join("missing.db");
    let (code, _, stderr) = run(&missing, &["revalidate", "--prune", "--dry-run"], None);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(!missing.exists());
}

#[test]
fn scan_missing_target_fails_with_nonzero_exit_and_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scan.db");
    let missing = dir.path().join("does-not-exist");
    let out = musefs()
        .arg("scan")
        .arg(&missing)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    // A runtime failure (not a usage error) exits 1 and explains itself on
    // stderr via `main`'s `musefs: {e:#}` formatting.
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("musefs:"), "stderr: {stderr}");
    assert!(
        stderr.contains(&missing.display().to_string()),
        "stderr should name the failing target, stderr: {stderr}"
    );
}

#[test]
fn scan_without_targets_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("scan.db");
    let out = musefs().arg("scan").arg("--db").arg(&db).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "missing required targets should be a usage error, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !db.exists(),
        "a usage error must not create the DB, it never reached run_scan"
    );
}

#[test]
fn unknown_subcommand_is_a_usage_error() {
    let out = musefs().arg("frobnicate").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(
        stderr.contains("unrecognized") || stderr.contains("unexpected"),
        "stderr: {stderr}"
    );
}

#[test]
fn env_satisfies_required_mount_args() {
    let dir = tempfile::tempdir().unwrap();
    let db = unopenable_db(dir.path(), "env.db");
    let out: Output = musefs()
        .arg("mount")
        .env("MUSEFS_MOUNTPOINT", dir.path())
        .env("MUSEFS_DB", &db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Not a usage error: env satisfied the required mountpoint and --db.
    assert_ne!(out.status.code(), Some(2), "stderr: {stderr}");
    // We reached the mount runtime's missing-db guard, which rejects the
    // non-existent path before any FUSE setup.
    assert!(
        stderr.contains("database does not exist"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains(&db.display().to_string()),
        "stderr: {stderr}"
    );
}

#[test]
fn missing_required_mount_args_is_usage_error() {
    let out = musefs().arg("mount").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(
        stderr.contains("--db") || stderr.contains("required"),
        "stderr: {stderr}"
    );
}

#[test]
fn explicit_db_flag_overrides_env_db() {
    let dir = tempfile::tempdir().unwrap();
    let env_db = unopenable_db(dir.path(), "env.db");
    let flag_db = unopenable_db(dir.path(), "flag.db");
    let out = musefs()
        .arg("mount")
        .arg(dir.path()) // positional mountpoint
        .arg("--db")
        .arg(&flag_db)
        .env("MUSEFS_DB", &env_db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&flag_db.display().to_string()),
        "expected flag db to win, stderr: {stderr}"
    );
    assert!(
        !stderr.contains(&env_db.display().to_string()),
        "env db should have been overridden, stderr: {stderr}"
    );
}

// Precedence on a value-bearing, non-required flag (the spec's --mode example).
// A bogus MUSEFS_MODE alone is rejected at parse (proves env is read); the same
// bogus env with an explicit --mode is accepted (proves the flag wins and env is
// not consulted). Observable purely via exit codes — no mount needed.
#[test]
fn invalid_mode_env_is_rejected_but_flag_overrides_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = unopenable_db(dir.path(), "env.db");

    let env_only = musefs()
        .arg("mount")
        .arg(dir.path())
        .arg("--db")
        .arg(&db)
        .env("MUSEFS_MODE", "bogus")
        .output()
        .unwrap();
    assert_eq!(
        env_only.status.code(),
        Some(2),
        "bogus MUSEFS_MODE should be a usage error, stderr: {}",
        String::from_utf8_lossy(&env_only.stderr)
    );

    let flag_wins = musefs()
        .arg("mount")
        .arg(dir.path())
        .arg("--db")
        .arg(&db)
        .arg("--mode")
        .arg("synthesis")
        .env("MUSEFS_MODE", "bogus")
        .output()
        .unwrap();
    // --mode on the CLI wins; the bogus env is never parsed. We fall through to
    // the mount runtime's missing-db guard (exit 1), not a usage error.
    let stderr = String::from_utf8_lossy(&flag_wins.stderr);
    assert_ne!(flag_wins.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("database does not exist"),
        "stderr: {stderr}"
    );
}

// Locks the per-flag env wiring: clap's `env` feature renders `[env: NAME=]` in
// help for annotated args. Catches a dropped `env=` that the precedence tests
// might miss, and confirms the list-valued carve-out (--fallback) has no env.
#[test]
fn mount_help_lists_env_vars() {
    let out = musefs().args(["mount", "--help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("MUSEFS_DB"), "stdout: {stdout}");
    assert!(stdout.contains("MUSEFS_MODE"), "stdout: {stdout}");
    assert!(stdout.contains("MUSEFS_MOUNTPOINT"), "stdout: {stdout}");
    assert!(
        !stdout.contains("MUSEFS_FALLBACK"),
        "--fallback is flag-only and must not advertise an env var, stdout: {stdout}"
    );
}

/// `MUSEFS_YES` reads like every other boolean variable: `0`/`1`, `no`/`yes`,
/// `off`/`on`, `false`/`true`. It confirms `migrate`'s one-way upgrade, and a
/// unit file writing `0` for "ask me" used to be a usage error instead. Each
/// value must parse and reach the command, which then refuses the missing store;
/// a non-boolean value is still a usage error.
#[test]
fn migrate_yes_env_takes_boolish_values() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent.db");
    for value in ["0", "no", "off", "false", "1", "yes", "on", "true"] {
        let out = musefs()
            .arg("migrate")
            .arg("--db")
            .arg(&missing)
            .env("MUSEFS_YES", value)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "MUSEFS_YES={value} must parse; stderr: {stderr}"
        );
        assert!(
            stderr.contains("database not found"),
            "MUSEFS_YES={value}: {stderr}"
        );
    }
    let out = musefs()
        .arg("migrate")
        .arg("--db")
        .arg(&missing)
        .env("MUSEFS_YES", "enabled")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "a non-boolean MUSEFS_YES is a usage error; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A store 1.x left behind, at the schema version before the gated upgrade: one
/// clean track `/lib/a.flac` with a tag, a correctly filed picture and a link to
/// it. Returned open, for the caller to plant what it needs.
fn store_before_the_upgrade(dir: &Path) -> (PathBuf, rusqlite::Connection) {
    let path = dir.join("library.db");
    musefs_db::seed_store_at_version(&path, musefs_db::LATEST_VERSION - 1).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
           backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
         VALUES ('/lib/a.flac', 'flac', 0, 0, 0, 0, 0, 0); \
         INSERT INTO tags (track_id, key, value, ordinal) VALUES (1, 'artist', 'A', 0); \
         INSERT INTO art (sha256, mime, width, height, byte_len, data) \
         VALUES ('{}', 'image/png', 1, 1, 1, X'00'); \
         INSERT INTO track_art (track_id, art_id, picture_type, description, ordinal) \
         VALUES (1, 1, 3, 'cover', 0);",
        "a".repeat(64)
    ))
    .unwrap();
    (path, conn)
}

fn user_version(path: &Path) -> i64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

fn count(path: &Path, table: &str) -> i64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// `musefs migrate` over `db` with `extra`, confirmed and declining both offers.
fn migrate(db: &Path, extra: &[&str]) -> Output {
    musefs()
        .args([
            "migrate",
            "--yes",
            "--vacuum=false",
            "--revalidate=false",
            "--db",
        ])
        .arg(db)
        .args(extra)
        .output()
        .unwrap()
}

/// Without `--yes` and without a terminal to ask on, `migrate` refuses, names the
/// flag, and leaves the store and its directory as they were.
/// A store already upgraded is not compacted by a rerun, which has to say so.
#[test]
fn migrate_says_when_an_explicit_vacuum_was_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("library.db");
    musefs_db::Db::open(&db).unwrap();
    let run = |vacuum| {
        let out = musefs()
            .args(["migrate", vacuum, "--db"])
            .arg(&db)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(run("--vacuum").contains("--vacuum was not run"));
    assert!(!run("--vacuum=false").contains("--vacuum was not run"));
}

#[test]
fn migrate_without_yes_or_a_terminal_refuses_and_names_the_flag() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    drop(conn);
    let out = musefs()
        .args(["migrate", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("--yes"), "must name the flag: {stderr}");
    assert_eq!(user_version(&db), musefs_db::LATEST_VERSION - 1);
    let snapshot = dir
        .path()
        .join(format!("library.db.v{}.bak", musefs_db::LATEST_VERSION - 1));
    assert!(!snapshot.exists(), "refused before the snapshot");
}

/// Off a terminal, an offer nobody answered declines itself and names the command
/// to run later, rather than block on an answer nobody is there to give.
/// `output()` gives the child no terminal on any stream, wherever the test runs.
#[test]
fn migrate_declines_unanswered_offers_off_a_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    drop(conn);
    let out = musefs()
        .args(["migrate", "--yes", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(user_version(&db), musefs_db::LATEST_VERSION);
    assert!(stdout.contains("musefs revalidate /lib"), "{stdout}");
    assert_eq!(
        count(&db, "tracks WHERE fingerprint IS NULL"),
        1,
        "{stdout}"
    );
}

/// The pre-flight names what `--repair` decides rather than deletes: a path
/// stored twice, with both track ids and the one kept, and the picture links it
/// moves onto an identical, correctly filed copy. With `--repair`, it says the
/// rows will be deleted as part of the upgrade, and only once the upgrade has
/// run does it say they were.
#[test]
fn migrate_reports_duplicates_and_relinks_then_what_the_repair_did() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    // The same path as bytes: a second track row the old schema never compared.
    conn.execute_batch(&format!(
        "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
           backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
         VALUES (CAST('/lib/a.flac' AS BLOB), 'flac', 0, 0, 0, 0, 0, 0); \
         INSERT INTO art (sha256, mime, width, height, byte_len, data) \
         VALUES ('{}', 'image/png', 1, 1, 1, X'00'); \
         INSERT INTO track_art (track_id, art_id, picture_type, description, ordinal) \
         VALUES (1, 2, 4, 'back', 1);",
        "A".repeat(64)
    ))
    .unwrap();
    drop(conn);

    let out = migrate(&db, &[]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert!(
        stdout.contains(
            "  /lib/a.flac is stored twice, as tracks 1 and 2: --repair keeps track 1 and \
             deletes track 2"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "  1 picture link(s) point at a refused art row with a correctly filed copy of \
             the same image"
        ),
        "{stdout}"
    );
    assert!(stderr.contains("Pass --repair"), "{stderr}");

    let out = migrate(&db, &["--repair"]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "stdout: {stdout} stderr: {stderr}");
    let position = |needle: &str| {
        stdout
            .find(needle)
            .unwrap_or_else(|| panic!("no {needle:?} in: {stdout}"))
    };
    let planned = position(
        "--repair: 2 row(s) the new schema refuses will be deleted as part of the upgrade, \
         and 1 picture link(s) moved onto a correctly filed copy of the same image; if the \
         upgrade fails, they are kept.",
    );
    let migrated = position("migrated ");
    let done = position(
        "repaired: deleted 2 row(s) the new schema refused, and 1 picture link(s) moved onto \
         a correctly filed copy of the same image",
    );
    assert!(planned < migrated && migrated < done, "{stdout}");
    assert_eq!(user_version(&db), musefs_db::LATEST_VERSION);
    assert_eq!(count(&db, "tracks"), 1, "the duplicate row went");
    assert_eq!(count(&db, "track_art"), 2, "and both pictures stayed");
}

/// Both rows of a path stored twice carry curated data, so there is nothing
/// `--repair` can safely keep. It refuses before the snapshot, naming the path,
/// both track ids and the decision to make, and changes nothing.
#[test]
fn migrate_refuses_to_choose_between_two_curated_rows_for_one_path() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    conn.execute_batch(
        "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, \
           backing_size, backing_mtime_ns, backing_ctime_ns, updated_at) \
         VALUES (CAST('/lib/a.flac' AS BLOB), 'flac', 0, 0, 0, 0, 0, 0); \
         INSERT INTO tags (track_id, key, value, ordinal) VALUES (2, 'artist', 'B', 0);",
    )
    .unwrap();
    drop(conn);
    let before = user_version(&db);

    let out = migrate(&db, &["--repair"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "/lib/a.flac is stored twice, as tracks 1 and 2, and both carry tags or picture \
             links, so --repair cannot choose which to keep"
        ) && stderr.contains("delete the other yourself"),
        "{stderr}"
    );
    assert_eq!(user_version(&db), before, "nothing was upgraded");
    assert_eq!(count(&db, "tracks"), 2, "nothing was deleted");
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        !names.iter().any(|n| n.contains(".bak")),
        "refused before any snapshot was written: {names:?}"
    );
}

/// An upgrade that fails after `--repair` rolls the repair back with it, and
/// the error says so and names the snapshot. The failure is a table of the name
/// the upgrade builds its first holding table under, which nothing in the
/// pre-flight looks at.
#[test]
fn a_failed_upgrade_after_a_repair_says_it_rolled_back_and_names_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    conn.pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    conn.execute(
        "INSERT INTO tags (track_id, key, value, ordinal) VALUES (1, ?1, 'v', 1)",
        [format!("k{}junk", '\0')],
    )
    .unwrap();
    conn.execute_batch("CREATE TABLE tracks_hold_v4 (x)")
        .unwrap();
    drop(conn);
    let before = user_version(&db);
    let snapshot = dir.path().join(format!("library.db.v{before}.bak"));

    let out = migrate(&db, &["--repair"]);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout} stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "failed: the upgrade was rolled back, and the store is unchanged at schema \
             version {before}, the rows --repair was to delete included; the snapshot taken \
             before it is at {}",
            snapshot.display()
        )),
        "{stderr}"
    );
    assert!(!stdout.contains("repaired: deleted"), "{stdout}");
    assert_eq!(user_version(&db), before);
    assert_eq!(count(&db, "tags"), 2, "the refused tag is back");
    assert_eq!(user_version(&snapshot), before, "and the snapshot is there");
}

#[test]
fn invalid_boolean_env_is_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = unopenable_db(dir.path(), "env.db");
    let out = musefs()
        .arg("mount")
        .arg(dir.path())
        .arg("--db")
        .arg(&db)
        .env("MUSEFS_KEEP_CACHE", "enabled") // not a boolish value
        .output()
        .unwrap();
    // Hard error at parse time, not a silent false — and pinned to the boolean
    // parse failure, not any exit-2.
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(
        stderr.contains("keep-cache") || stderr.contains("invalid value"),
        "expected a keep-cache boolean parse error, stderr: {stderr}"
    );
}

#[test]
fn scan_reads_db_from_env() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("library");
    std::fs::create_dir(&target).unwrap();
    let db = dir.path().join("scan-env.db");
    let out = musefs()
        .arg("scan")
        .arg(&target) // targets stay command-line only
        .env("MUSEFS_DB", &db)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        db.exists(),
        "scan should create the DB at the MUSEFS_DB path"
    );
}

#[test]
fn scan_help_lists_env_vars() {
    let out = musefs().args(["scan", "--help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("MUSEFS_DB"), "stdout: {stdout}");
    assert!(stdout.contains("MUSEFS_JOBS"), "stdout: {stdout}");
    assert!(stdout.contains("MUSEFS_CHECKSUM"), "stdout: {stdout}");
    assert!(stdout.contains("MUSEFS_MATCH"), "stdout: {stdout}");
    // #709: the two booleans the value replaced must not still be advertised.
    assert!(!stdout.contains("MUSEFS_FAST"), "stdout: {stdout}");
    assert!(!stdout.contains("MUSEFS_STRICT"), "stdout: {stdout}");
}

// #370: the SetTrue bools parse the full boolish set from env (case-insensitive
// true/false, t/f, yes/no, y/n, on/off, 1/0), not just literal `true`/`false`.
// Each accepted value gets past clap parsing (exit != 2) and reaches the mount
// runtime's missing-db guard. The `"TRUE"` case subsumes a plain `"true"`.
#[test]
fn boolish_boolean_env_values_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let db = unopenable_db(dir.path(), "env.db");
    for val in ["1", "0", "yes", "no", "on", "off", "t", "f", "TRUE", "Off"] {
        let out = musefs()
            .arg("mount")
            .arg(dir.path())
            .arg("--db")
            .arg(&db)
            .env("MUSEFS_KEEP_CACHE", val)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_ne!(
            out.status.code(),
            Some(2),
            "MUSEFS_KEEP_CACHE={val} should parse, stderr: {stderr}"
        );
        assert!(
            stderr.contains("database does not exist"),
            "MUSEFS_KEEP_CACHE={val} should reach the missing-db guard, stderr: {stderr}"
        );
    }
}

// #370: a boolish MUSEFS_QUIET is honoured in every spelling — a true one
// suppresses the summary, a false one keeps it, and the empty value is unset, so
// the default (the summary) applies. The bare-`bool` parser would reject `0`
// outright, so this only passes once BoolishValueParser is attached. A value that
// is not a boolean is still a usage error.
#[test]
fn boolish_quiet_env_toggles_the_summary() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("library");
    std::fs::create_dir(&target).unwrap();
    let db = dir.path().join("quiet.db");
    let scan = |value: &str| {
        musefs()
            .arg("scan")
            .arg(&target)
            .env("MUSEFS_DB", &db)
            .env("MUSEFS_QUIET", value)
            .output()
            .unwrap()
    };

    for (value, quiet) in [
        ("1", true),
        ("true", true),
        ("yes", true),
        ("on", true),
        ("0", false),
        ("false", false),
        ("no", false),
        ("off", false),
        ("", false),
    ] {
        let out = scan(value);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "MUSEFS_QUIET={value:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            stdout.trim().is_empty(),
            quiet,
            "MUSEFS_QUIET={value:?} should {} the summary, stdout: {stdout}",
            if quiet { "suppress" } else { "keep" }
        );
    }

    let out = scan("enabled");
    assert_eq!(
        out.status.code(),
        Some(2),
        "a non-boolean MUSEFS_QUIET is a usage error; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every boolean flag's variable, with the subcommand that reads it.
const BOOLEAN_ENV: &[(&str, &str)] = &[
    ("mount", "MUSEFS_SKIP_ON_MISSING"),
    ("mount", "MUSEFS_READ_AHEAD_PREFETCH"),
    ("mount", "MUSEFS_KEEP_CACHE"),
    ("mount", "MUSEFS_TRUST_BACKING_MTIME"),
    ("mount", "MUSEFS_CASE_INSENSITIVE"),
    ("mount", "MUSEFS_ALLOW_OTHER"),
    ("mount", "MUSEFS_EXPOSE_METRICS"),
    ("scan", "MUSEFS_FORCE"),
    ("scan", "MUSEFS_FOLLOW_SYMLINKS"),
    ("scan", "MUSEFS_QUIET"),
    ("revalidate", "MUSEFS_PRUNE"),
    ("revalidate", "MUSEFS_FOLLOW_SYMLINKS"),
    ("revalidate", "MUSEFS_QUIET"),
    ("migrate", "MUSEFS_YES"),
];

/// A boolean flag's variable set to the empty string — how a systemd unit or an
/// env file blanks one — is unset: the command runs with the flag's default
/// instead of stopping on a usage error. Each is checked on the subcommand that
/// reads it, where the default is observable: the dry-run still lists the track
/// `--skip-on-missing` would drop, the summaries are still printed, nothing is
/// pruned, and `migrate` still asks for its confirmation.
#[test]
fn an_empty_boolean_variable_leaves_the_flag_at_its_default() {
    // Every boolean flag with a variable is covered, so a new one cannot be
    // added without this test naming it.
    let mut declared: Vec<(String, String)> = Vec::new();
    let boolean = clap::builder::ValueParser::bool().type_id();
    for sub in <musefs_cli::Cli as clap::CommandFactory>::command().get_subcommands() {
        for arg in sub.get_arguments() {
            if let Some(env) = arg.get_env()
                && arg.get_value_parser().type_id() == boolean
            {
                declared.push((
                    sub.get_name().to_owned(),
                    env.to_string_lossy().into_owned(),
                ));
            }
        }
    }
    let mut listed: Vec<(String, String)> = BOOLEAN_ENV
        .iter()
        .map(|(sub, var)| ((*sub).to_owned(), (*var).to_owned()))
        .collect();
    declared.sort();
    listed.sort();
    assert_eq!(
        declared, listed,
        "BOOLEAN_ENV must list every boolean variable"
    );

    let (dir, library, db) = library_with_one_flac();
    let scanned = musefs()
        .arg("scan")
        .arg(&library)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert!(scanned.status.success());
    let gated = dir.path().join("gated.db");
    musefs_db::seed_store_at_version(&gated, musefs_db::LATEST_VERSION - 1).unwrap();

    for (sub, var) in BOOLEAN_ENV {
        let mut cmd = musefs();
        cmd.env(var, "");
        match *sub {
            "mount" => cmd.args(["mount", "--dry-run", "--db"]).arg(&db),
            "scan" | "revalidate" => cmd.arg(sub).arg(&library).arg("--db").arg(&db),
            "migrate" => cmd.args(["migrate", "--db"]).arg(&gated),
            other => panic!("no invocation for {other}"),
        };
        let out = cmd.output().unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let context = format!("{var}= on {sub}; stdout: {stdout} stderr: {stderr}");
        assert_ne!(out.status.code(), Some(2), "not a usage error: {context}");
        match *sub {
            "mount" => {
                assert!(out.status.success(), "{context}");
                assert!(stdout.contains("dry run: 1 files"), "{context}");
            }
            "scan" => {
                assert!(out.status.success(), "{context}");
                assert!(stdout.contains("scanned"), "{context}");
            }
            "revalidate" => {
                assert!(out.status.success(), "{context}");
                assert!(stdout.contains(" 0 pruned"), "{context}");
            }
            _ => {
                assert_eq!(out.status.code(), Some(1), "{context}");
                assert!(stderr.contains("pass --yes"), "{context}");
            }
        }
    }
}

/// #709: `--match` is the one way to ask, and it reaches the scan.
#[test]
fn scan_match_takes_a_value_and_rejects_anything_else() {
    let (_dir, target, db) = library_with_one_flac();
    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .args(["--match", "strict"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = musefs()
        .arg("scan")
        .arg(&target)
        .arg("--db")
        .arg(&db)
        .args(["--match", "paranoid"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("auto") && stderr.contains("fast") && stderr.contains("strict"),
        "the usage error should list the accepted values, stderr: {stderr}"
    );
}

/// #709: the flags `--match` replaced are gone, so they are usage errors, and
/// their variables are refused with the value to use. Ignoring
/// `MUSEFS_STRICT=true` would quietly weaken how a moved file is confirmed.
#[test]
fn retired_fast_and_strict_are_refused() {
    let (_dir, target, db) = library_with_one_flac();
    for flag in ["--fast", "--strict"] {
        let out = musefs()
            .arg("scan")
            .arg(&target)
            .arg("--db")
            .arg(&db)
            .arg(flag)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{flag}, stderr: {stderr}");
        assert!(stderr.contains(flag), "{flag}, stderr: {stderr}");
    }
    for (var, value) in [("MUSEFS_FAST", "fast"), ("MUSEFS_STRICT", "strict")] {
        let out = musefs()
            .arg("scan")
            .arg(&target)
            .arg("--db")
            .arg(&db)
            .env(var, "true")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{var}, stderr: {stderr}");
        assert!(
            stderr.contains(var) && stderr.contains(&format!("MUSEFS_MATCH={value}")),
            "the refusal should name {var} and its replacement, stderr: {stderr}"
        );
    }
    assert!(
        !db.exists(),
        "a refused scan must not have created the store"
    );
}
