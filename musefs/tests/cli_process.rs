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
use std::process::Output;

mod common;
use common::{make_flac, musefs};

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
        stdout.contains("1 added, 0 moved, 0 already present"),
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

/// #892: `scan && mount` has to get to the mount in a library that a Mac has written to.
#[test]
fn the_files_that_macos_writes_beside_songs_do_not_fail_a_scan() {
    let (_dir, target, db) = library_with_one_flac();
    let mut sidecar = b"\x00\x05\x16\x07\x00\x02\x00\x00Mac OS X        ".to_vec();
    sidecar.resize(4096, 0);
    let scan = || {
        let mut command = musefs();
        command.arg("scan").arg(&target).arg("--db").arg(&db);
        let out = command.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.code(), said)
    };
    std::fs::write(target.join("._song.flac"), &sidecar).unwrap();
    for _ in 0..2 {
        let (code, said) = scan();
        assert_eq!(code, Some(0), "{said}");
        assert!(said.contains("skipped 1, failed 0"), "{said}");
    }
    // The same contents under the name of a song are a song that was lost.
    std::fs::write(target.join("lost.flac"), &sidecar).unwrap();
    let (code, said) = scan();
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("skipped 1, failed 1"), "{said}");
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
        stdout.contains("1 added, 0 moved, 0 already present"),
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
    for (song, file) in [(1, "a.flac"), (2, "child/b.flac"), (3, "child/c.flac")] {
        std::fs::write(outer.join(file), make_flac(&["TITLE=T"], &[song; 30])).unwrap();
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
        for (song, file) in (1..).zip(files) {
            let bytes = make_flac(&["TITLE=T"], &[song; 30]);
            std::fs::write(dir.path().join(file), bytes).unwrap();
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
    for (song, name) in [(1, "gone.flac"), (2, "kept.flac"), (3, "refused.wav")] {
        let bytes = if name.ends_with("wav") {
            let fmt = [1, 0, 1, 0, 0x44, 0xAC, 0, 0, 0x88, 0x58, 1, 0, 2, 0, 16, 0];
            let mut wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0".to_vec();
            wav.extend(fmt);
            wav.extend(b"data\x04\0\0\0abcd");
            wav
        } else {
            make_flac(&["TITLE=T"], &[song; 30])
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
        let summary = "1 would be updated, 0 unchanged, 0 missing, 2 would be pruned, 1 failed in ";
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
        stdout.contains("1 updated, 0 unchanged, 0 missing, 2 pruned, 1 failed"),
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

/// Two files swapped names. Each title would play the other song, and it said nothing (#890).
#[test]
fn a_revalidate_of_swapped_files_names_them_and_exits_2() {
    let (_dir, library, db) = library_with_one_flac();
    let [a, b, aside] = ["a.flac", "b.flac", "aside"].map(|name| library.join(name));
    std::fs::write(&b, make_flac(&["TITLE=Other"], &[0xCD; 99])).unwrap();
    let run = |args: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(args[0]).arg(&library).arg("--db").arg(&db);
        let out = musefs.args(&args[1..]).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    assert_eq!(run(&["scan"]).0, Some(0));
    for (from, to) in [(&a, &aside), (&b, &a), (&aside, &b)] {
        std::fs::rename(from, to).unwrap();
    }
    for args in [
        &["revalidate"][..],
        &["revalidate", "--prune", "--dry-run"],
        &["revalidate", "--prune"],
    ] {
        let (code, stderr) = run(args);
        assert_eq!(code, Some(2), "{stderr}");
        for (file, other) in [(&a, &b), (&b, &a)] {
            let line = format!(
                "skipping {}: it is now what the track of {} had",
                file.canonicalize().unwrap().display(),
                other.canonicalize().unwrap().display()
            );
            assert!(stderr.contains(&line), "{stderr}");
        }
        assert!(stderr.contains("musefs scan --force"), "{stderr}");
        assert!(stderr.contains("failed 2: another-track=2"), "{stderr}");
    }
    assert_eq!(run(&["scan", "--force"]).0, Some(0));
    assert_eq!(run(&["revalidate"]).0, Some(0));
}

/// It says which file it may be, and does not fail for it, so a prune that runs by itself
/// goes on (#987). To leave the file out lets the track go.
#[test]
fn a_prune_that_keeps_a_track_for_a_file_without_one_says_so_and_exits_0() {
    use std::os::unix::fs::PermissionsExt;
    let files = ["a.flac", "b.flac", "c.flac"];
    let library = Excluding::new(&files);
    library.set_times(&files);
    assert_eq!(library.run(&["scan", "."]).0, Some(0));
    let [a, b, moved] = ["a.flac", "b.flac", "moved.flac"].map(|name| library.root.join(name));
    std::fs::rename(&a, &moved).unwrap();
    std::fs::remove_file(&b).unwrap();
    std::fs::set_permissions(&moved, PermissionsExt::from_mode(0o000)).unwrap();
    let line = format!(
        "kept {}: it may be {} now, which has no track; run `musefs scan`",
        a.display(),
        moved.display()
    );
    let prune = ["revalidate", ".", "--prune"];
    for (extra, counts) in [
        (&["--dry-run"][..], "1 missing, 1 would be pruned"),
        (&[], "1 missing, 1 pruned"),
        (&[], "1 missing, 0 pruned"),
    ] {
        let (code, said) = library.run(&[&prune[..], extra].concat());
        assert_eq!(code, Some(0), "{said}");
        for wanted in [&line, counts, "before you prune again"] {
            assert!(said.contains(wanted), "{wanted}: {said}");
        }
    }
    assert_eq!(library.tracks(), ["a.flac", "c.flac"]);
    let (code, said) = library.run(&[&prune[..], &["--exclude", "moved.flac"]].concat());
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("kept"), "{said}");
    assert_eq!(library.tracks(), ["c.flac"]);
}

/// Both files are named, and what is said of another song is not said of this one (#935).
#[test]
fn a_revalidate_names_the_file_that_it_could_not_read_and_the_track_it_may_have_had() {
    use std::os::unix::fs::PermissionsExt;
    let files = ["a.flac", "b.flac", "c.flac"];
    let library = Excluding::new(&files);
    library.set_times(&files);
    assert_eq!(library.run(&["scan", "."]).0, Some(0));
    let [a, b] = ["a.flac", "b.flac"].map(|name| library.root.join(name));
    std::fs::rename(&a, &b).unwrap();
    std::fs::set_permissions(&b, PermissionsExt::from_mode(0o000)).unwrap();
    // Root reads it all the same.
    if std::fs::File::open(&b).is_ok() {
        return;
    }
    let may_be = |what: &str| {
        format!(
            "{what} {}: what its track had may be {} now, which cannot be read",
            a.display(),
            b.display()
        )
    };
    let (code, said) = library.run(&["revalidate", ".", "--prune"]);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains(&may_be("kept")), "{said}");
    std::fs::write(&a, make_flac(&["TITLE=New"], &[9; 50])).unwrap();
    let (code, said) = library.run(&["revalidate", "."]);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains(&may_be("skipping")), "{said}");
    assert!(said.contains("possibly-moved=1"), "{said}");
    assert!(!said.contains("--force"), "{said}");
}

/// A mistyped path made an empty store there, and said that all was well with it.
#[test]
fn a_revalidate_of_a_store_that_is_not_there_fails_and_makes_none() {
    let (dir, library, _) = library_with_one_flac();
    std::os::unix::fs::symlink("nowhere/scan.db", dir.path().join("dangling.db")).unwrap();
    for name in ["mistyped.db", "dangling.db", "nowhere/scan.db"] {
        let db = dir.path().join(name);
        for flags in [&[][..], &["--prune"], &["--prune", "--dry-run"]] {
            let out = musefs()
                .arg("revalidate")
                .arg(&library)
                .args(flags)
                .arg("--db")
                .arg(&db)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{name} {flags:?}: {stderr}");
            assert!(stderr.contains("database not found"), "{stderr}");
            assert!(stderr.contains(name), "{stderr}");
            assert_eq!(out.stdout, b"");
            assert!(!db.exists());
        }
    }
}

/// Nor does one of an empty file. Only `scan` makes a store.
#[test]
fn nothing_but_a_scan_makes_a_store_of_an_empty_file() {
    let (dir, library, _) = library_with_one_flac();
    let db = dir.path().join("empty.db");
    std::fs::write(&db, "").unwrap();
    let library = library.to_str().unwrap();
    for args in [
        &["revalidate", library][..],
        &["revalidate", library, "--prune"],
        &["revalidate", library, "--prune", "--dry-run"],
        &["vacuum"],
        &["mount", "--dry-run"],
        &["mount", dir.path().to_str().unwrap()],
    ] {
        let out = musefs().args(args).arg("--db").arg(&db).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("no store in it yet"), "{args:?}: {stderr}");
        assert!(stderr.contains("empty.db"), "{args:?}: {stderr}");
        assert_eq!(std::fs::read(&db).unwrap(), b"", "{args:?}");
    }
    let scan = musefs().args(["scan", library, "--db"]).arg(&db).output();
    assert_eq!(scan.unwrap().status.code(), Some(0));
}

/// A target can lie in what another leaves out by way of a link too. Its own pass would
/// read it, and `--force` would write over what is stored of it.
#[test]
fn a_target_in_what_another_leaves_out_is_refused_before_anything_is_written() {
    let library = Excluding::new(&["incoming/album/a.flac", "b.flac"]);
    assert_eq!(library.run(&["scan", "."]).0, Some(0));
    let favorites = library.root.with_file_name("favorites");
    std::os::unix::fs::symlink("music/incoming/album", &favorites).unwrap();
    let favorites = favorites.to_str().unwrap();
    let conn = rusqlite::Connection::open(&library.db).unwrap();
    conn.execute_batch(
        "DELETE FROM tags; INSERT INTO tags (track_id, key, value) \
         SELECT id, 'title', 'Mine' FROM tracks",
    )
    .unwrap();
    for exclude in ["incoming", "./incoming"] {
        for command in [&["scan", "--force"][..], &["scan"], &["revalidate"]] {
            for targets in [[".", favorites], [favorites, "."]] {
                let args = [command, &targets[..], &["--exclude", exclude]].concat();
                let (code, said) = library.run(&args);
                assert_eq!(code, Some(1), "{args:?}: {said}");
                assert!(said.contains("is a target, but"), "{args:?}: {said}");
                let sql = "SELECT count(*) FROM tags WHERE value = 'Mine'";
                let mine: i64 = conn.query_row(sql, [], |r| r.get(0)).unwrap();
                assert_eq!(mine, 2, "{args:?}");
            }
        }
    }
    // What is left out can itself be a link, and what is in it then lies elsewhere.
    let (more, drive) = (
        library.root.join("more"),
        library.root.with_file_name("drive"),
    );
    std::fs::create_dir(&more).unwrap();
    std::fs::rename(library.root.join("incoming"), &drive).unwrap();
    std::os::unix::fs::symlink(&drive, more.join("incoming")).unwrap();
    let behind = "more/incoming/album";
    assert_eq!(library.run(&["scan", behind]).0, Some(0));
    conn.execute_batch("UPDATE tags SET value = 'Mine'")
        .unwrap();
    for command in [&["scan", "--force"][..], &["revalidate"]] {
        let targets = [".", behind, "--follow-symlinks", "--exclude", "incoming"];
        let args = [command, &targets[..]].concat();
        let (code, said) = library.run(&args);
        assert_eq!(code, Some(1), "{args:?}: {said}");
        assert!(said.contains("is a target, but"), "{args:?}: {said}");
        let sql = "SELECT count(*) FROM tags WHERE value <> 'Mine'";
        let others: i64 = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        assert_eq!(others, 0, "{args:?}");
    }
    std::fs::rename(&drive, library.root.join("incoming")).unwrap();
    // What none of them leaves out can be in both.
    let args = ["scan", ".", favorites, "--exclude", "other"];
    assert_eq!(library.run(&args).0, Some(0));
}

/// The new schema takes a digest that is another picture's, so it is up to `--repair`.
#[test]
fn migrate_tells_of_a_picture_under_the_digest_of_another() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    conn.execute(
        "INSERT INTO art (sha256, mime, byte_len, data) VALUES (?1, 'image/png', 1, X'01')",
        ["c".repeat(64)],
    )
    .unwrap();
    drop(conn);
    let copy = dir.path().join("copy.db");
    std::fs::copy(&db, &copy).unwrap();
    let digests = |db: &Path| -> Vec<String> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn.prepare("SELECT sha256 FROM art ORDER BY id").unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    // Of that one byte.
    let own = "4bf5122f344554c53bde2ebb8cd2b7e3d1600ad631c385a5d7cce23c7785459a";
    for (db, extra, digest) in [
        (&db, &[][..], "c".repeat(64)),
        (&copy, &["--repair"], own.to_owned()),
    ] {
        let out = migrate(db, extra);
        let said = String::from_utf8(out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(0), "{extra:?}: {said}");
        assert!(
            said.contains("1 picture(s) in this store are filed under a digest that is not"),
            "{said}"
        );
        assert!(!said.contains("not valid under"), "{said}");
        assert_eq!(said.contains("repaired: "), !extra.is_empty(), "{said}");
        assert_eq!(digests(db)[1], digest, "{extra:?}");
    }
}

/// As `touch` leaves one, or a program that opened it and was stopped.
#[test]
fn migrate_says_that_an_empty_store_is_empty() {
    let (dir, library, _) = library_with_one_flac();
    let db = dir.path().join("empty.db");
    std::fs::write(&db, "").unwrap();
    let out = musefs()
        .args(["migrate", "--yes", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("empty.db is empty"), "{stderr}");
    assert!(stderr.contains("musefs scan"), "{stderr}");
    assert_eq!(out.stdout, b"");
    assert_eq!(std::fs::read(&db).unwrap(), b"");
    assert_eq!(std::fs::read_dir(db.parent().unwrap()).unwrap().count(), 2);
    // As it says, a scan makes it a store.
    let out = musefs()
        .arg("scan")
        .arg(&library)
        .arg("--db")
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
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
        // The digest of that one byte.
        "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d"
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

/// All that a repair does is said before anyone is asked, or a run without `--repair` ends:
/// that it corrects a picture is no promise that it deletes nothing.
#[test]
fn migrate_says_all_that_a_repair_does_before_it_asks() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("library.db");
    musefs_db::seed_store_at_version(&db, 2).unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;
         INSERT INTO art (sha256, mime, byte_len, data) VALUES ('short', 'image/png', 3, x'010203');
         INSERT INTO tags (track_id, key, value) VALUES (999, 'orphan', 'v');",
    )
    .unwrap();
    drop(conn);
    let all =
        "In all, --repair deletes 1 row(s), corrects 1 picture(s) and moves 0 picture link(s).";
    let asking = |args: &[&str]| {
        let out = musefs()
            .args(["migrate", "--db"])
            .arg(&db)
            .args(args)
            .output();
        let out = out.unwrap();
        assert_eq!(out.status.code(), Some(1));
        String::from_utf8(out.stdout).unwrap()
    };
    // The second gets as far as the question, which nobody is there to answer.
    for said in [asking(&[]), asking(&["--repair"])] {
        assert!(said.contains(all), "{said}");
        assert!(!said.contains("deletes nothing"), "{said}");
    }
    let done = migrate(&db, &["--repair"]);
    assert_eq!(done.status.code(), Some(0), "{done:?}");
    assert_eq!((count(&db, "tags"), count(&db, "art")), (0, 1));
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
            "  1 picture link(s) point at a wrongly filed art row with a correctly filed copy of \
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
        "--repair: 2 row(s) will be deleted as part of the upgrade, \
         and 1 picture link(s) moved onto a correctly filed copy of the same image; if the \
         upgrade fails, they are kept.",
    );
    let migrated = position("migrated ");
    let done = position(
        "repaired: deleted 2 row(s), and 1 picture link(s) moved onto \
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

/// A trigger that a step takes away, and that is not there, is not a row that the check
/// could name. The upgrade is tried on a copy, so it is refused before there is
/// a snapshot to be in the way of the next run (#853).
#[test]
fn an_upgrade_that_would_fail_is_refused_before_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    conn.pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    conn.execute(
        "INSERT INTO tags (track_id, key, value, ordinal) VALUES (1, ?1, 'v', 1)",
        [format!("k{}junk", '\0')],
    )
    .unwrap();
    conn.execute_batch("DROP TRIGGER tags_ad").unwrap();
    drop(conn);
    let before = user_version(&db);

    let out = migrate(&db, &["--repair"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("was tried on a copy first. Nothing has been changed"),
        "{stderr}"
    );
    assert!(stderr.contains("no such trigger: tags_ad"), "{stderr}");
    assert!(stderr.len() < 600, "it does not quote the SQL: {stderr}");
    assert_eq!(user_version(&db), before);
    assert_eq!(count(&db, "tags"), 2, "the refused tag is there");
    assert!(
        !dir.path()
            .join(format!("library.db.v{before}.bak"))
            .exists()
    );
}

/// What is not musefs's in a store would go with the tables the upgrade makes anew. That it
/// is there is said before anything else, by name.
#[test]
fn an_upgrade_that_would_lose_what_is_not_musefss_is_refused() {
    for (sql, named) in [
        (
            "CREATE TABLE sqliteMetadata (id INTEGER REFERENCES tracks(id) ON DELETE CASCADE);
             INSERT INTO sqliteMetadata SELECT id FROM tracks",
            "table sqliteMetadata (unexpected)",
        ),
        (
            "ALTER TABLE tracks ADD COLUMN rating",
            "table tracks (a column rating is unexpected)",
        ),
        (
            "CREATE TRIGGER extra AFTER DELETE ON tags BEGIN SELECT 1; END",
            "trigger extra (unexpected)",
        ),
        (
            "PRAGMA writable_schema = ON;
             UPDATE sqlite_master SET sql = rtrim(sql, ')') || ', CHECK (ordinal < 9))'
                 WHERE name = 'tags';
             PRAGMA writable_schema = RESET",
            "table tags (altered)",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (db, conn) = store_before_the_upgrade(dir.path());
        conn.execute_batch(sql).unwrap();
        drop(conn);
        let before = user_version(&db);
        for extra in [&["--repair"][..], &["--no-snapshot"]] {
            let out = migrate(&db, extra);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains(named), "{stderr}");
            assert!(stderr.contains("Nothing has been changed"), "{stderr}");
            // A table of musefs's own holds the store's data, whoever altered it.
            let altered = named.ends_with("(altered)");
            assert_eq!(stderr.contains("Do not drop it"), altered, "{stderr}");
            assert_eq!(stderr.contains("drop just that"), !altered, "{stderr}");
            assert_eq!(user_version(&db), before);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }
}

/// A store that is at this version already, and still is not one of musefs's, is an error
/// and not "nothing to migrate" (#851).
#[test]
fn a_current_store_that_cannot_be_opened_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("library.db");
    drop(musefs_db::Db::open(&db).unwrap());
    let conn = rusqlite::Connection::open(&db).unwrap();
    // As a run killed right after its commit leaves it.
    conn.pragma_update(None, "journal_mode", "delete").unwrap();
    let out = migrate(&db, &[]);
    assert!(out.status.success());
    drop(conn);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    conn.execute_batch("CREATE TABLE extra (a)").unwrap();
    drop(conn);
    let out = migrate(&db, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("nothing to migrate"));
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

/// What is in a folder that cannot be read is not in the mount, so the run was not complete.
#[test]
fn a_folder_or_link_that_cannot_be_read_makes_the_exit_code_2() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let (root, db) = (dir.path().join("music"), dir.path().join("m.db"));
    let locked = root.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    let song = make_flac(&["TITLE=T"], &[0xAA; 30]);
    std::fs::write(root.join("a.flac"), &song).unwrap();
    std::fs::write(locked.join("b.flac"), &song).unwrap();
    let codes = |extra: &[&str]| {
        let scan = [&["scan"][..], extra].concat();
        let revalidate = [&["revalidate"][..], extra].concat();
        let prune = [&["revalidate", "--prune"][..], extra].concat();
        let preview = [&["revalidate", "--prune", "--dry-run"][..], extra].concat();
        [scan, revalidate, prune, preview].map(|args| {
            let mut command = musefs();
            command.args(args).arg(&root).arg("--db").arg(&db);
            let out = command.output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            (out.status.code(), said.contains("not readable"))
        })
    };
    let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o000);
    // Root reads it all the same.
    if std::fs::read_dir(&locked).is_err() {
        assert_eq!(codes(&[]), [(Some(2), true); 4]);
    }
    mode(0o755);
    assert_eq!(codes(&[]), [(Some(0), false); 4]);

    let link = root.join("link");
    symlink("nowhere", &link).unwrap();
    assert_eq!(codes(&[]), [(Some(0), false); 4]);
    assert_eq!(codes(&["--follow-symlinks"]), [(Some(2), true); 4]);
    // What it leads to has been read.
    std::fs::remove_file(&link).unwrap();
    symlink(&root, &link).unwrap();
    assert_eq!(codes(&["--follow-symlinks"]), [(Some(0), false); 4]);
}

/// The paths of the tracks in the store, below `root`.
fn tracks_below(db: &Path, root: &Path) -> Vec<String> {
    use std::os::unix::ffi::OsStringExt;
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut rows = conn
        .prepare("SELECT CAST(backing_path AS BLOB) FROM tracks ORDER BY 1")
        .unwrap();
    rows.query_map([], |row| row.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|path| {
            let path = PathBuf::from(std::ffi::OsString::from_vec(path.unwrap()));
            path.strip_prefix(root).unwrap().to_str().unwrap().into()
        })
        .collect()
}

struct Excluding {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: PathBuf,
}

impl Excluding {
    fn new(files: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("music");
        for (n, file) in (0u8..).zip(files) {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, make_flac(&["TITLE=T"], &[n; 30])).unwrap();
        }
        let db = dir.path().join("m.db");
        Self {
            _dir: dir,
            root,
            db,
        }
    }

    /// A time of its own for each of these. They are of one size, and may have been written
    /// within one tick of the clock.
    fn set_times(&self, files: &[&str]) {
        for (n, file) in (1..).zip(files) {
            let file = std::fs::File::options()
                .append(true)
                .open(self.root.join(file));
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(n);
            file.unwrap().set_modified(time).unwrap();
        }
    }

    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        let mut command = musefs();
        command.args(args).arg("--db").arg(&self.db);
        let out = command.current_dir(&self.root).output().unwrap();
        let said = [out.stdout, out.stderr].concat();
        (out.status.code(), String::from_utf8(said).unwrap())
    }

    fn tracks(&self) -> Vec<String> {
        tracks_below(&self.db, &self.root)
    }
}

#[test]
fn what_is_excluded_is_not_scanned() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let files = [
        "a.flac",
        "new/b.flac",
        "x/new/c.flac",
        "x/d.flac",
        "lost+found/e.flac",
    ];
    let library = Excluding::new(&files);
    let locked = library.root.join("lost+found");
    let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o000);
    let all: &[&str] = &["scan", ".", "--exclude", "lost+found", "--exclude"];
    for (exclude, wanted) in [
        ("new", &["a.flac", "x/d.flac"][..]),
        ("./new", &["a.flac", "x/d.flac", "x/new/c.flac"]),
        ("?.flac", &[]),
        ("x/", &["a.flac", "new/b.flac"]),
    ] {
        let (code, said) = library.run(&[all, &[exclude]].concat());
        assert_eq!(code, Some(0), "{exclude}: {said}");
        assert_eq!(library.tracks(), wanted, "{exclude}");
        std::fs::remove_file(&library.db).unwrap();
    }
    mode(0o755);

    // A link by its own name, and by what it leads to.
    symlink(library.root.join("x"), locked.join("link")).unwrap();
    let below = ["scan", "lost+found", "--follow-symlinks", "--exclude"];
    let behind = ["lost+found/e.flac", "x/d.flac", "x/new/c.flac"];
    for (exclude, wanted) in [
        ("nothing", &behind[..]),
        ("new", &behind[..2]),
        ("link", &behind[..1]),
        ("x", &behind[..1]),
        ("./x", &behind[..1]),
    ] {
        let (code, said) = library.run(&[&below[..], &[exclude]].concat());
        assert_eq!(code, Some(0), "{exclude}: {said}");
        assert_eq!(library.tracks(), wanted, "{exclude}");
        std::fs::remove_file(&library.db).unwrap();
    }

    // A target goes by both its names too, and none is read if one is left out.
    symlink(
        library.root.join("x/d.flac"),
        library.root.join("skip.flac"),
    )
    .unwrap();
    symlink(library.root.join("x"), library.root.join("skip")).unwrap();
    let dry_run = &["revalidate", "--prune", "--dry-run"][..];
    for command in [&["scan"][..], &["revalidate"], dry_run] {
        for (target, exclude) in [
            ("skip.flac", "skip.flac"),
            ("skip.flac", "d.flac"),
            ("skip.flac", "./x"),
            ("skip", "skip"),
            ("skip/", "s*p"),
            ("skip", "x"),
        ] {
            let (code, said) =
                library.run(&[command, &[".", target, "--exclude", exclude]].concat());
            assert_eq!(code, Some(1), "{command:?} {target} {exclude}: {said}");
            assert!(said.contains("is a target, but --exclude"), "{said}");
            assert!(
                !library.db.exists() || library.tracks().is_empty(),
                "{said}"
            );
        }
    }

    let (_, said) = library.run(&["-v", "scan", ".", "--exclude", "new", "--exclude", "./gone"]);
    assert!(said.contains("excluded new=2, ./gone=0"), "{said}");
    assert!(said.contains("--exclude ./gone: there is no"), "{said}");
}

/// Whatever became of its files: they are neither looked at nor known to be gone.
#[test]
fn what_is_excluded_is_neither_updated_nor_pruned() {
    for exclude in ["usb", "./usb"] {
        let library = Excluding::new(&["a.flac", "b.flac", "usb/c.flac", "usb/d.flac"]);
        assert_eq!(library.run(&["scan", "."]).0, Some(0));
        std::fs::remove_file(library.root.join("b.flac")).unwrap();
        std::fs::remove_file(library.root.join("usb/c.flac")).unwrap();
        std::fs::write(library.root.join("usb/d.flac"), "no longer a song").unwrap();
        let prune = [
            "revalidate",
            ".",
            "--prune",
            "--recursive",
            "--confirm",
            "--exclude",
            exclude,
        ];
        let dry_run = [&prune[..], &["--dry-run"]].concat();
        let (code, said) = library.run(&dry_run);
        assert_eq!(
            (code, said.matches("would prune ").count()),
            (Some(0), 1),
            "{said}"
        );
        let (code, said) = library.run(&prune);
        assert_eq!(code, Some(0), "{said}");
        assert_eq!(library.tracks(), ["a.flac", "usb/c.flac", "usb/d.flac"]);
        // With the folder gone too, and then with all of the others.
        std::fs::remove_dir_all(library.root.join("usb")).unwrap();
        assert_eq!(library.run(&prune).0, Some(0));
        assert_eq!(library.tracks(), ["a.flac", "usb/c.flac", "usb/d.flac"]);
        std::fs::remove_file(library.root.join("a.flac")).unwrap();
        // What is left out does not show that the rest is there.
        let (code, said) = library.run(&["revalidate", ".", "--prune", "--exclude", exclude]);
        assert_eq!(code, Some(1), "{said}");
        assert_eq!(library.run(&prune).0, Some(0));
        assert_eq!(library.tracks(), ["usb/c.flac", "usb/d.flac"]);
    }
}

/// A link that leads to a drive that is not mounted: the tracks go by where that was.
#[test]
fn a_track_that_is_excluded_by_way_of_a_dangling_link_is_not_pruned() {
    let library = Excluding::new(&["a.flac", "usb/private/b.flac", "usb/c.flac"]);
    assert_eq!(library.run(&["scan", "."]).0, Some(0));
    let link = library.root.with_file_name("link");
    std::os::unix::fs::symlink("music/usb", &link).unwrap();
    std::fs::remove_dir_all(library.root.join("usb")).unwrap();
    let private = link.join("private");
    let exclude = ["--exclude", private.to_str().unwrap()];
    let prune = ["revalidate", ".", "--prune", "--recursive", "--confirm"];
    let (code, said) = library.run(&[&prune[..], &exclude].concat());
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(library.tracks(), ["a.flac", "usb/private/b.flac"]);
}

#[test]
fn an_exclusion_that_cannot_be_meant_changes_nothing() {
    let library = Excluding::new(&["x/a.flac", "b.flac"]);
    for (args, says) in [
        (&["scan", ".", "--exclude", "."][..], "is neither the name"),
        (
            &["revalidate", ".", "--exclude", "/"],
            "is neither the name",
        ),
        (
            &["migrate", "--yes", "--exclude", ".."],
            "is neither the name",
        ),
    ] {
        let (code, said) = library.run(args);
        assert_eq!(code, Some(1), "{args:?}: {said}");
        assert!(said.contains(says), "{args:?}: {said}");
        assert!(!library.db.exists(), "{args:?}");
    }
    let (root, x) = (library.root.to_str().unwrap(), "./x");
    for args in [
        &["scan", x, "--exclude", x][..],
        &["scan", x, "--exclude", root],
        &["revalidate", ".", x, "--exclude", "x"],
        &["scan", ".", x, "--exclude", "x"],
        &["scan", x, ".", "--force", "--exclude", x],
        &["revalidate", "x/a.flac", "--exclude", x],
    ] {
        let (code, said) = library.run(args);
        assert_eq!(code, Some(1), "{args:?}: {said}");
        assert!(said.contains("is a target, but"), "{args:?}: {said}");
    }
    // By its own name too: `scan * --exclude x`, say.
    for args in [
        &["scan", x, "--exclude", "x"][..],
        &["scan", "b.flac", "--exclude", "*.flac"],
        &["revalidate", "b.flac", "--exclude", "b.*"],
    ] {
        let (code, said) = library.run(args);
        assert_eq!(code, Some(1), "{args:?}: {said}");
        assert!(said.contains("is a target, but"), "{args:?}: {said}");
    }
    // But not by that of a folder above it.
    assert_eq!(library.run(&["scan", x, "--exclude", "music"]).0, Some(0));
    assert_eq!(library.tracks(), ["x/a.flac"]);
}

/// A file that is found elsewhere takes its track along, but not one that is left out.
#[test]
fn a_track_that_is_excluded_does_not_move_to_another_file() {
    let moves = ["new/a.flac", "usb/a.flac"];
    let stays = ["new/a.flac"];
    for (target, exclude, wanted) in [
        (".", "usb", &moves[..]),
        (".", "./usb", &moves),
        // Beside the target, so that only a scan of more would read it.
        ("new", "usb", &moves),
        ("new", "./usb", &moves),
        (".", "other", &stays),
        ("new", "music", &stays),
    ] {
        let library = Excluding::new(&["usb/a.flac"]);
        assert_eq!(library.run(&["scan", "."]).0, Some(0));
        std::fs::create_dir(library.root.join("new")).unwrap();
        std::fs::rename(
            library.root.join("usb/a.flac"),
            library.root.join("new/a.flac"),
        )
        .unwrap();
        let (code, said) = library.run(&["scan", target, "--exclude", exclude]);
        assert_eq!(code, Some(0), "{said}");
        assert_eq!(library.tracks(), wanted, "{target} {exclude}: {said}");
        assert_eq!(
            said.contains("the track of that is excluded"),
            wanted.len() == 2,
            "{said}"
        );
    }
}

/// SQLite has names that are none of a file, and `--db` takes a path.
#[test]
fn a_store_is_where_db_says_whatever_its_name() {
    let library = Excluding::new(&["a.flac"]);
    let run = |db: &str| {
        let mut command = musefs();
        command.args(["scan", ".", "--db", db]);
        let out = command.current_dir(&library.root).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    for db in [":memory:", "file:m.db", "file:m.db?mode=memory"] {
        assert_eq!(run(db).0, Some(0), "{db}");
        assert_eq!(
            tracks_below(&library.root.join(db), &library.root),
            ["a.flac"]
        );
        // What SQLite would write over is looked for beside it there as well.
        let side = library.root.join(format!("{db}-wal"));
        std::fs::hard_link(library.root.join("a.flac"), &side).unwrap();
        let (code, said) = run(db);
        assert_eq!(code, Some(1), "{db}");
        assert!(said.contains("would destroy"), "{db}: {said}");
        std::fs::remove_file(side).unwrap();
    }
    assert!(!library.root.join("m.db").exists());
}

#[test]
fn a_snapshot_is_where_it_was_asked_for_whatever_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    drop(conn);
    let before = user_version(&db);
    let mut command = musefs();
    command.args(["migrate", "--yes", "--snapshot", "file:old.db", "--db"]);
    let out = command.arg(&db).current_dir(dir.path()).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(user_version(&dir.path().join("file:old.db")), before);
    assert!(!dir.path().join("old.db").exists());
}

#[test]
#[should_panic(expected = "database does not exist")]
fn a_test_whose_mount_does_not_start_says_why() {
    let dir = tempfile::tempdir().unwrap();
    common::Mounted::new(&dir.path().join("none.db"), &[]);
}

/// The script of each `ExecStart=` of the scan unit, as systemd gives it to the shell: the one that is
/// on, and the one with `--prune`. `None` in the published crate, which does not have the unit.
fn scripts_of_the_scan_unit() -> Option<[String; 2]> {
    let unit = Path::new(env!("CARGO_MANIFEST_DIR")).join("../contrib/systemd/musefs-scan.service");
    let unit = std::fs::read_to_string(unit).ok()?;
    let script = |start: &str| {
        let mut lines = unit.lines().filter_map(|line| line.strip_prefix(start));
        let line = lines.next().unwrap();
        assert_eq!(lines.next(), None);
        line.split('\'').nth(1).unwrap().replace("$$", "$")
    };
    Some([script("ExecStart="), script("#ExecStart=")])
}

#[test]
fn the_scan_unit_keeps_the_tags_of_a_moved_file_and_prunes_only_if_told_to() {
    let Some([plain, pruning]) = scripts_of_the_scan_unit() else {
        return;
    };
    let (_dir, library, db) = library_with_one_flac();
    let other = make_flac(&["ARTIST=Bob", "TITLE=Other"], &[0xCD; 32]);
    std::fs::write(library.join("b.flac"), &other).unwrap();
    let bin = Path::new(env!("CARGO_BIN_EXE_musefs")).parent().unwrap();
    let run = |script: &str| {
        let mut command = std::process::Command::new("/bin/sh");
        command.env_clear().env("PATH", bin).env("MUSEFS_DB", &db);
        let out = command.args(["-c", script, "sh"]).arg(&library).output();
        out.unwrap().status.code()
    };
    let titles = || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let sql = "SELECT value FROM tags WHERE key = 'title' ORDER BY value";
        let mut found = conn.prepare(sql).unwrap();
        let found = found.query_map([], |row| row.get::<_, String>(0)).unwrap();
        found.collect::<Result<Vec<_>, _>>().unwrap()
    };

    assert_eq!(run(&plain), Some(0), "without a store");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("UPDATE tags SET value = 'Mine' WHERE value = 'Song'")
        .unwrap();
    drop(conn);
    std::fs::rename(library.join("a.flac"), library.join("c.flac")).unwrap();
    assert_eq!(run(&pruning), Some(0));
    assert_eq!(titles(), ["Mine", "Other"], "a file was moved");

    // One that cannot be read: the unit fails, but what changed is refreshed. Nothing is pruned.
    std::fs::write(library.join("bad.flac"), b"fLaCxx").unwrap();
    std::fs::remove_file(library.join("b.flac")).unwrap();
    let mut longer = std::fs::read(library.join("c.flac")).unwrap();
    longer.extend([0xAB; 8]);
    std::fs::write(library.join("c.flac"), &longer).unwrap();
    assert_eq!(run(&plain), Some(2));
    let conn = rusqlite::Connection::open(&db).unwrap();
    let sql = "SELECT count(*) FROM tracks WHERE backing_size = ?1";
    let size = i64::try_from(longer.len()).unwrap();
    let refreshed = conn.query_row(sql, [size], |row| row.get::<_, i64>(0));
    assert_eq!(refreshed.unwrap(), 1);
    assert_eq!(run(&pruning), Some(2));
    assert_eq!(titles(), ["Mine", "Other"], "the scan had a failure");

    std::fs::remove_file(library.join("bad.flac")).unwrap();
    assert_eq!(run(&plain), Some(0));
    assert_eq!(titles(), ["Mine", "Other"], "nothing is pruned");
    assert_eq!(run(&pruning), Some(0));
    assert_eq!(titles(), ["Mine"]);
}

/// The case of #954: a song that was moved is told from a new one, whether its track went
/// along or not.
#[test]
fn the_last_line_tells_a_moved_file_from_a_new_one_and_from_a_missing_one() {
    for (checksum, known) in [("none", false), ("fingerprint", true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let music = root.join("music");
        for folder in ["old", "new", "out"] {
            std::fs::create_dir_all(music.join(folder)).unwrap();
        }
        let song = |name: &str, n: u8| {
            let bytes = make_flac(&[&format!("TITLE={n}")], &[n; 40]);
            std::fs::write(music.join(name), bytes).unwrap();
        };
        // The last line, without the target and the time, and all of stderr.
        let run = |args: &[&str]| {
            let mut musefs = musefs();
            musefs.args(args).arg(&music).args(["--db", "m.db"]);
            let out = musefs.current_dir(&root).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let said = String::from_utf8(out.stdout).unwrap();
            let line = said.lines().last().unwrap();
            let line = line.split_once(": ").unwrap().1;
            let line = line.rsplit_once(" in ").unwrap().0.to_string();
            (line, String::from_utf8(out.stderr).unwrap())
        };
        song("old/a.flac", 1);
        song("old/b.flac", 2);
        song("out/c.flac", 3);
        let scan = |more: &[&str]| run(&[&["scan", "-v", "--checksum", checksum], more].concat());
        assert_eq!(
            scan(&[]).0,
            "3 added, 0 moved, 0 already present, skipped 0, failed 0"
        );

        std::fs::rename(music.join("old/a.flac"), music.join("new/a.flac")).unwrap();
        std::fs::remove_file(music.join("out/c.flac")).unwrap();
        song("new/d.flac", 4);
        let (line, log) = scan(&[]);
        let moved = format!(
            "moved {} to {}",
            music.join("old/a.flac").display(),
            music.join("new/a.flac").display()
        );
        assert_eq!(log.contains(&moved), known, "{log}");
        let (now, missing) = if known {
            ("1 added, 1 moved, 1 already present", 1)
        } else {
            ("2 added, 0 moved, 1 already present", 2)
        };
        assert_eq!(line, format!("{now}, skipped 0, failed 0"));

        // What is left out is not looked at, and so not missing.
        let revalidate =
            |more: &[&str]| run(&[&["revalidate", "--checksum", checksum], more].concat()).0;
        let said = |missing: u64, pruned: &str| {
            format!("0 updated, 3 unchanged, {missing} missing, {pruned}, 0 failed")
        };
        assert_eq!(revalidate(&[]), said(missing, "0 pruned"));
        assert_eq!(
            revalidate(&["--exclude", "out"]),
            said(missing - 1, "0 pruned")
        );

        assert_eq!(
            scan(&["--force"]).0,
            "0 added, 0 moved, 3 replaced, skipped 0, failed 0"
        );
    }
}

/// Of the tracks whose file is gone, `missing` counts those that a prune leaves.
#[test]
fn what_a_prune_deletes_is_not_missing_any_more() {
    let dir = tempfile::tempdir().unwrap();
    let music = std::fs::canonicalize(dir.path()).unwrap().join("music");
    let db = dir.path().join("m.db");
    let run = |args: &[&str]| {
        let mut musefs = musefs();
        let out = musefs.args(args).arg(&music).arg("--db").arg(&db).output();
        let out = out.unwrap();
        let said = String::from_utf8(out.stdout).unwrap();
        (out.status.code(), said.lines().last().unwrap().to_string())
    };
    for (n, name) in [
        (1, "a.flac"),
        (2, "b.flac"),
        (3, "drive/c.flac"),
        (4, "drive/d.flac"),
    ] {
        std::fs::create_dir_all(music.join("drive")).unwrap();
        std::fs::write(music.join(name), make_flac(&["TITLE=T"], &[n; 40])).unwrap();
    }
    assert_eq!(run(&["scan"]).0, Some(0));
    std::fs::remove_file(music.join("a.flac")).unwrap();
    std::fs::remove_file(music.join("drive/c.flac")).unwrap();
    std::fs::remove_file(music.join("drive/d.flac")).unwrap();

    for (args, code, counts) in [
        (&["revalidate"][..], 0, "1 unchanged, 3 missing, 0 pruned"),
        (
            &["revalidate", "--prune", "--dry-run"],
            2,
            "1 unchanged, 2 missing, 1 would be pruned",
        ),
        // The empty folder can be a drive that is away: its tracks are kept, and missing.
        (
            &["revalidate", "--prune"],
            2,
            "1 unchanged, 2 missing, 1 pruned",
        ),
        (
            &["revalidate", "--prune", "--confirm"],
            0,
            "1 unchanged, 0 missing, 2 pruned",
        ),
        (&["revalidate"], 0, "1 unchanged, 0 missing, 0 pruned"),
    ] {
        let (found, line) = run(args);
        assert!(line.contains(counts), "{args:?}: {line}");
        assert_eq!(found, Some(code), "{args:?}: {line}");
    }

    // A song that was replaced by a folder is not gone, and one outside the target is not asked for.
    std::fs::remove_file(music.join("b.flac")).unwrap();
    std::fs::create_dir(music.join("b.flac")).unwrap();
    assert!(run(&["revalidate"]).1.contains("0 unchanged, 0 missing"));
    std::fs::remove_dir(music.join("b.flac")).unwrap();
    assert!(run(&["revalidate"]).1.contains("0 unchanged, 1 missing"));
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let mut musefs = musefs();
    let out = musefs
        .arg("revalidate")
        .arg(&elsewhere)
        .arg("--db")
        .arg(&db);
    let said = String::from_utf8(out.output().unwrap().stdout).unwrap();
    assert!(said.contains("0 unchanged, 0 missing"), "{said}");
}

/// With one target there is no next one to go on to, so the refusal itself is the error.
#[test]
fn a_refused_prune_of_the_only_target_says_why() {
    let (_dir, library, db) = library_with_one_flac();
    let run = |args: &[&str]| {
        let mut musefs = musefs();
        musefs.arg(args[0]).arg(&library).arg("--db").arg(&db);
        let out = musefs.args(&args[1..]).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    };
    let (code, stderr) = run(&["scan"]);
    assert_eq!(code, Some(0), "{stderr}");
    // Off a terminal the scan tells of its progress in lines.
    assert!(stderr.contains("processed 1/1 (100%)"), "{stderr}");
    std::fs::remove_file(library.join("a.flac")).unwrap();
    for args in [
        &["revalidate", "--prune"][..],
        &["revalidate", "--prune", "--dry-run"],
    ] {
        let (code, stderr) = run(args);
        assert_eq!(code, Some(1), "{stderr}");
        let context = format!("revalidating {}", library.display());
        assert!(stderr.contains(&context), "{stderr}");
        assert!(!stderr.contains("of 1 targets"), "{stderr}");
    }
}

/// The sample ends at thirty paths, and what it leaves out is counted.
#[test]
fn a_mount_dry_run_lists_thirty_paths_and_counts_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library");
    std::fs::create_dir(&library).unwrap();
    let db = dir.path().join("library.db");
    let dry_run = |songs: std::ops::Range<usize>| {
        for n in songs {
            let flac = make_flac(&[&format!("TITLE=Song {n:02}")], &vec![0xAB; 32 + n]);
            std::fs::write(library.join(format!("{n}.flac")), flac).unwrap();
        }
        let scan = musefs()
            .arg("scan")
            .arg(&library)
            .arg("--db")
            .arg(&db)
            .output();
        assert!(scan.unwrap().status.success());
        let mut mount = musefs();
        mount.args(["mount", "--dry-run", "--template", "$title", "--db"]);
        String::from_utf8(mount.arg(&db).output().unwrap().stdout).unwrap()
    };
    let said = dry_run(0..30);
    assert_eq!(said.matches("  Song ").count(), 30, "{said}");
    assert!(!said.contains("more"), "{said}");
    let said = dry_run(30..32);
    assert_eq!(said.matches("  Song ").count(), 30, "{said}");
    assert!(said.contains("  Song 29.flac\n  ... and 2 more"), "{said}");
    assert!(said.contains("32 files across 0 directories"), "{said}");
    let mut mount = musefs();
    mount.args([
        "mount",
        "--dry-run",
        "--template",
        "all/$title/song",
        "--db",
    ]);
    let said = String::from_utf8(mount.arg(&db).output().unwrap().stdout).unwrap();
    assert!(said.contains("32 files across 33 directories"), "{said}");
}

/// What `migrate` says to a store that needs no repair, and which folder each need is about.
#[test]
fn migrate_tells_of_no_repair_where_none_is_needed() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    drop(conn);
    let out = musefs()
        .args([
            "migrate",
            "--yes",
            "--vacuum=false",
            "--revalidate=false",
            "--db",
        ])
        .arg(&db)
        .env("SQLITE_TMPDIR", dir.path())
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(!said.contains("under a digest"), "{said}");
    assert!(!said.contains("repaired"), "{said}");
    let needs = format!(
        "  {} (the store, the snapshot, SQLite's temporary files): about ",
        dir.path().canonicalize().unwrap().display()
    );
    assert!(said.contains(&needs), "{said}");
}

/// A repair tells of rows in the snapshot if it deleted some, and of corrected pictures if
/// there were some.
#[test]
fn migrate_tells_only_of_the_repairs_it_made() {
    const PICTURE: &str = "INSERT INTO art (sha256, mime, byte_len, data)
        VALUES ('short', 'image/png', 3, x'010203');";
    const ORPHAN: &str = "INSERT INTO tags (track_id, key, value) VALUES (999, 'orphan', 'v');";
    for (rows, picture, deleted) in [(PICTURE, true, false), (ORPHAN, false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (db, conn) = store_before_the_upgrade(dir.path());
        conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;")
            .unwrap();
        conn.execute_batch(rows).unwrap();
        drop(conn);
        let out = migrate(&db, &["--repair"]);
        let said = String::from_utf8(out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(0), "{said}");
        let corrects = "art row(s) hold a picture under a digest or length";
        assert_eq!(said.contains(corrects), picture, "{said}");
        let kept = "they are in the snapshot at";
        assert_eq!(said.contains(kept), deleted, "{said}");
        assert!(!said.contains("picture link(s) point at"), "{said}");
    }
}

/// Enough of them that the upgrade's copy of the table does not fit in what is free already.
const MANY_TAGS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n
    WHERE i < 5000) INSERT INTO tags (track_id, key, value, ordinal)
    SELECT 1, 'genre', 'genre ' || i, i FROM n;";

/// `migrate` says that the store grew, and how to compact it, only if it did.
#[test]
fn migrate_offers_a_vacuum_only_to_a_store_that_grew() {
    for (rows, grows) in [("", false), (MANY_TAGS, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (db, conn) = store_before_the_upgrade(dir.path());
        conn.execute_batch(rows).unwrap();
        drop(conn);
        let size = || std::fs::metadata(&db).unwrap().len();
        let before = size();
        let out = migrate(&db, &[]);
        let said = String::from_utf8(out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(0), "{said}");
        if grows {
            assert!(size() > before, "{} from {before}: {said}", size());
        }
        assert_eq!(said.contains("the store grew from"), grows, "{said}");
        assert_eq!(said.contains("run later: musefs vacuum"), grows, "{said}");
    }
}

/// The revalidate after an upgrade says what it left undone, and nothing if that is nothing.
#[test]
fn migrate_says_what_the_revalidate_left_undone() {
    let (_dir, library, db) = library_with_one_flac();
    let scan = || {
        let out = musefs()
            .arg("scan")
            .arg(&library)
            .arg("--db")
            .arg(&db)
            .output();
        assert!(out.unwrap().status.success());
    };
    scan();
    let song = library.join("a.flac");
    let good = std::fs::read(&song).unwrap();
    let other = library.join("b.flac");
    std::fs::write(&other, make_flac(&["TITLE=Other"], &[0xCD; 99])).unwrap();
    scan();
    // As an upgrade leaves a row that no probe has read since.
    let owe = "UPDATE tracks SET fingerprint = NULL, backing_ino = 0
        WHERE CAST(backing_path AS TEXT) LIKE '%/a.flac'";
    let run = || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(conn.execute(owe, []).unwrap(), 1);
        drop(conn);
        let mut musefs = musefs();
        musefs.args(["migrate", "--yes", "--vacuum=false", "--revalidate", "--db"]);
        let out = musefs.arg(&db).output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let left = "the revalidate left";
    let (code, said) = run();
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains(left), "{said}");
    // The one it owes is read, and another fails.
    std::fs::write(&other, "not a flac at all").unwrap();
    let (code, said) = run();
    assert_eq!(code, Some(2), "{said}");
    let failed = "left 1 file(s) or folder(s) undone and 0 track(s) not re-probed";
    assert!(said.contains(failed), "{said}");
    // The one it owes is gone, and nothing fails.
    std::fs::write(&other, make_flac(&["TITLE=Other"], &[0xCD; 99])).unwrap();
    std::fs::remove_file(&song).unwrap();
    let (code, said) = run();
    assert_eq!(code, Some(2), "{said}");
    let owed = "left 0 file(s) or folder(s) undone and 1 track(s) not re-probed";
    assert!(said.contains(owed), "{said}");
    std::fs::write(&song, good).unwrap();
}

/// A pseudo-terminal: our end, and the one a program gets.
fn terminal() -> (std::fs::File, std::fs::File) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use std::os::unix::ffi::OsStrExt;
    let ours = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&ours).unwrap();
    unlockpt(&ours).unwrap();
    let name = ptsname(&ours, Vec::new()).unwrap();
    let theirs = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(std::ffi::OsStr::from_bytes(name.as_bytes()))
        .unwrap();
    (ours.into(), theirs)
}

/// `musefs` with `args` at a terminal, giving each answer once its question is there.
/// Returns what the terminal showed.
fn at_a_terminal(args: &[&std::ffi::OsStr], answers: &[(&str, &str)]) -> (Option<i32>, String) {
    let (ours, theirs) = terminal();
    let mut musefs = musefs();
    musefs.args(args).env("TERM", "xterm");
    musefs.stdin(theirs.try_clone().unwrap());
    musefs.stdout(theirs.try_clone().unwrap()).stderr(theirs);
    converse(musefs, ours, answers)
}

/// The same for a `musefs` that has some of its ends at the terminal `ours` belongs to. It
/// is read while the program runs: FreeBSD drops what is unread once the program has ended.
fn converse(
    mut musefs: std::process::Command,
    mut ours: std::fs::File,
    answers: &[(&str, &str)],
) -> (Option<i32>, String) {
    use std::io::{Read, Write};
    let mut child = musefs.spawn().unwrap();
    // It holds the terminal open.
    drop(musefs);
    let (send, screen) = std::sync::mpsc::channel();
    let mut reads = ours.try_clone().unwrap();
    std::thread::spawn(move || {
        let mut some = [0; 4096];
        // Linux fails the read once the program has ended, and others return nothing.
        while let Ok(n @ 1..) = reads.read(&mut some) {
            if send.send(some[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut shown = Vec::new();
    let mut answers = answers.iter().peekable();
    loop {
        match screen.recv_timeout(std::time::Duration::from_secs(60)) {
            Ok(some) => shown.extend(some),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("it waits: {}", String::from_utf8_lossy(&shown));
            }
        }
        let text = String::from_utf8_lossy(&shown);
        if let Some((_, answer)) = answers.next_if(|(question, _)| text.contains(question)) {
            ours.write_all(answer.as_bytes()).unwrap();
        }
    }
    let code = child.wait().unwrap().code();
    let shown = String::from_utf8_lossy(&shown).into_owned();
    assert!(
        answers.peek().is_none(),
        "a question was not asked: {shown}"
    );
    (code, shown)
}

/// At a terminal the upgrade waits for a yes, and each offer has its own default: Enter
/// compacts a store that grew, and does not revalidate.
#[test]
fn migrate_asks_at_a_terminal_and_does_as_it_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    conn.execute_batch(MANY_TAGS).unwrap();
    drop(conn);
    let args = ["migrate".as_ref(), "--db".as_ref(), db.as_os_str()];
    let question = "Upgrade ";

    let (code, shown) = at_a_terminal(&args, &[(question, "n")]);
    assert_eq!(code, Some(0), "{shown}");
    assert_eq!(user_version(&db), musefs_db::LATEST_VERSION - 1, "{shown}");

    let compact = "Compact the store now?";
    let revalidate = "Revalidate /lib now?";
    let (code, shown) = at_a_terminal(
        &args,
        &[(question, "y"), (compact, "\r"), (revalidate, "\r")],
    );
    assert_eq!(code, Some(0), "{shown}");
    assert_eq!(user_version(&db), musefs_db::LATEST_VERSION, "{shown}");
    let conn = rusqlite::Connection::open(&db).unwrap();
    let free: i64 = conn
        .pragma_query_value(None, "freelist_count", |r| r.get(0))
        .unwrap();
    assert_eq!(free, 0, "Enter compacts it: {shown}");
    assert!(
        shown.contains("run later: musefs revalidate /lib"),
        "{shown}"
    );
}

/// A question needs both ends: with nobody to answer, a terminal to show it on is no use.
#[test]
fn migrate_does_not_ask_where_it_can_only_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let (db, conn) = store_before_the_upgrade(dir.path());
    drop(conn);
    let (ours, theirs) = terminal();
    let mut musefs = musefs();
    musefs.args(["migrate", "--db"]).arg(&db);
    musefs.stdin(std::process::Stdio::null()).stderr(theirs);
    musefs.stdout(std::process::Stdio::null());
    let (code, shown) = converse(musefs, ours, &[]);
    assert_eq!(code, Some(1), "{shown}");
    assert!(shown.contains("--yes"), "{shown}");
}
