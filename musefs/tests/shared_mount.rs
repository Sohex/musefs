//! A mount that others use: an ordinary account mounts, and other accounts read.
//!
//! The judges are `cat`, run as each account, and the bytes that the test wrote.
//!
//! It needs `sudo` to become other accounts. Everything runs in namespaces of its own, with a
//! `/etc/fuse.conf` that allows such a mount, so the machine's stays as it is, and the mount goes
//! when the script ends.
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

use common::{make_flac, musefs};

/// Mounts as the account `$2`:`$3`, then reads the song as that account, as root and as `nobody`.
/// What each gets goes to files in `$1`. The rest is the command that mounts.
const SCRIPT: &str = r#"
set -eu
dir=$1 uid=$2 gid=$3
shift 3
mount --bind "$dir/fuse.conf" /etc/fuse.conf
as() { setpriv --reuid="$1" --regid="$2" --clear-groups "${@:3}"; }
as "$uid" "$gid" "$@" 2> "$dir/musefs.err" &
for _ in $(seq 600); do
  as "$uid" "$gid" test -e "$dir/mnt/Song.flac" && break
  kill -0 $! || { cat "$dir/musefs.err" >&2; exit 1; }
  sleep 0.1
done
read_as() {
  as "$2" "$3" ls "$dir/mnt" > "$dir/$1.names" 2> "$dir/$1.err" || true
  as "$2" "$3" cat "$dir/mnt/Song.flac" > "$dir/$1.song" 2>> "$dir/$1.err" || true
}
read_as owner "$uid" "$gid"
read_as root 0 0
read_as nobody "$(id -u nobody)" "$(id -g nobody)"
"#;

/// Who can list the mount and read the song, when it is mounted with `flags`. Whoever cannot has to
/// be denied both.
fn let_in(flags: &[&str]) -> Vec<&'static str> {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    // Other accounts have to get as far as the mount.
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o755)).unwrap();
    let me = dir.path().metadata().unwrap();
    assert_ne!(me.uid(), 0, "an ordinary account has to run this");

    let audio: Vec<u8> = (0..50_000_u32).map(|i| i.to_le_bytes()[0]).collect();
    for folder in ["music", "mnt"] {
        std::fs::create_dir(path(folder)).unwrap();
    }
    let song = make_flac(&["TITLE=Song"], &audio);
    std::fs::write(path("music/1.flac"), song).unwrap();
    std::fs::write(path("fuse.conf"), "user_allow_other\n").unwrap();
    let scan = musefs()
        .arg("scan")
        .arg(path("music"))
        .arg("--db")
        .arg(path("store.db"))
        .output()
        .unwrap();
    assert!(scan.status.success(), "{scan:?}");

    let ran = Command::new("sudo")
        .args(["-n", "unshare", "--mount", "--pid", "--fork"])
        .args(["--mount-proc", "env", "LC_ALL=C"])
        .args(["bash", "-c", SCRIPT, "bash"])
        .arg(dir.path())
        .args([me.uid().to_string(), me.gid().to_string()])
        .args([env!("CARGO_BIN_EXE_musefs"), "mount"])
        .arg(path("mnt"))
        .arg("--db")
        .arg(path("store.db"))
        .args(["--template", "$title"])
        .args(flags)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{flags:?}: {said}");

    let read = |path: &Path| std::fs::read(path).unwrap();
    let mut let_in = Vec::new();
    for who in ["owner", "root", "nobody"] {
        let names = read(&path(&format!("{who}.names")));
        let song = read(&path(&format!("{who}.song")));
        let err = String::from_utf8(read(&path(&format!("{who}.err")))).unwrap();
        if err.is_empty() {
            assert_eq!(names, b"Song.flac\n", "{flags:?}: {who}");
            assert!(song.ends_with(&audio), "{flags:?}: {who}: other audio");
            let_in.push(who);
        } else {
            let denied = err.matches("Permission denied").count();
            assert_eq!(denied, 2, "{flags:?}: {who}: {err}");
            assert!(names.is_empty() && song.is_empty(), "{flags:?}: {who}");
        }
    }
    let_in
}

#[test]
#[ignore = "requires sudo and /dev/fuse; run with: cargo test -p musefs --test shared_mount -- --ignored"]
fn other_accounts_get_in_as_far_as_the_modes_let_them() {
    let restricted = ["--allow-other", "--file-mode", "440", "--dir-mode", "550"];
    assert_eq!(let_in(&[]), ["owner"]);
    assert_eq!(let_in(&["--allow-other"]), ["owner", "root", "nobody"]);
    assert_eq!(let_in(&restricted), ["owner", "root"]);
}
