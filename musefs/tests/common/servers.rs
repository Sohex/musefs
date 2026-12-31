//! What the tests that mount as root, or start a file server, share.

use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Run `program` as root.
pub fn sudo(program: &str) -> Command {
    let mut command = Command::new("sudo");
    command.args(["-n", program]);
    command
}

pub fn run(command: &mut Command) {
    let out = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(
        out.status.success(),
        "{command:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A Samba of its own, on a spare port. It ends when it is dropped.
pub struct Samba {
    child: Child,
    pid_file: PathBuf,
    pub port: u16,
}

impl Samba {
    /// Share `folder` as `music` with anyone on this machine. All else it writes is in `dir`.
    /// `option` is one more for the whole server.
    pub fn new(dir: &Path, folder: &Path, option: &str) -> Samba {
        let state = dir.join("samba");
        std::fs::create_dir(&state).unwrap();
        let user = Command::new("id").arg("-un").output().unwrap().stdout;
        let user = String::from_utf8(user).unwrap();
        // Free now. Should another program take it meanwhile, Samba does not start.
        let port = {
            let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            free.local_addr().unwrap().port()
        };
        let [state_at, folder] = [&state, folder].map(|p| p.display());
        let config = format!(
            "[global]
            interfaces = lo
            bind interfaces only = yes
            smb ports = {port}
            map to guest = Bad User
            load printers = no
            disable spoolss = yes
            private dir = {state_at}
            lock directory = {state_at}
            state directory = {state_at}
            cache directory = {state_at}
            pid directory = {state_at}
            ncalrpc dir = {state_at}/ncalrpc
            log file = {state_at}/log
            {option}
            [music]
            path = {folder}
            guest ok = yes
            read only = no
            force user = {user}"
        );
        let config_file = state.join("smb.conf");
        std::fs::write(&config_file, config).unwrap();
        // In a process group of its own, as is its default: when it ends, it ends the group.
        let child = sudo("smbd")
            .args(["--foreground", "--configfile"])
            .arg(&config_file)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut samba = Samba {
            child,
            pid_file: state.join("smbd.pid"),
            port,
        };
        let start = Instant::now();
        while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            let ended = samba.child.try_wait().unwrap();
            assert!(
                ended.is_none() && start.elapsed() < Duration::from_secs(60),
                "no Samba, {ended:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        samba
    }
}

impl Drop for Samba {
    fn drop(&mut self) {
        let state = self.pid_file.parent().unwrap();
        let start = Instant::now();
        // It is root's, and `sudo` ends along with it.
        while !matches!(self.child.try_wait(), Ok(Some(_))) {
            if start.elapsed() < Duration::from_secs(10) {
                // The file is not there yet if Samba is slow to start.
                let _ = sudo("pkill").arg("-F").arg(&self.pid_file).output();
            } else if start.elapsed() < Duration::from_secs(20) {
                // By its command line. The brackets keep this from finding itself.
                let command = format!("{}/smb[.]conf", state.display());
                let _ = sudo("pkill").args(["-KILL", "-f", &command]).output();
            } else {
                eprintln!("Samba does not end: {}", self.child.id());
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Root's too, so the test could not remove its folder.
        let _ = sudo("rm").arg("-rf").arg(state).output();
    }
}
