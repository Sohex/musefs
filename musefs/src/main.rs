use musefs_cli::run;

// Not on FreeBSD, whose own allocator is jemalloc. A second one takes over the
// `_malloc_thread_cleanup` that its thread library calls, so the first keeps what it had for
// threads that are gone, and a later thread crashes on that as it starts.
#[cfg(all(feature = "jemalloc", not(target_os = "freebsd")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Enable jemalloc's background purge thread so an idle daemon returns dirty
/// pages to the OS (the RSS-creep fix in #360). Best-effort: unsupported on some
/// platforms (notably macOS), where it logs at debug and continues — jemalloc
/// stays active and still purges on allocation activity.
#[cfg(all(feature = "jemalloc", not(target_os = "freebsd")))]
fn enable_jemalloc_background_thread() {
    if let Err(e) = tikv_jemalloc_ctl::background_thread::write(true) {
        log::debug!("jemalloc background_thread unavailable: {e}");
    }
}

/// Allocator-stats probe for the `.musefs-metrics` surface (#394). Lives here
/// because reading jemalloc stats requires linking `tikv-jemalloc-ctl`, and only
/// this binary installs jemalloc as the `#[global_allocator]`; `musefs-fuse`
/// stays allocator-agnostic and receives this via `set_alloc_probe`. Best-effort:
/// any ctl failure maps to `None` rather than panicking.
#[cfg(all(feature = "jemalloc", not(target_os = "freebsd")))]
fn jemalloc_stats() -> Option<musefs_fuse::AllocatorStats> {
    use tikv_jemalloc_ctl::{epoch, stats};
    epoch::advance().ok()?;
    Some(musefs_fuse::AllocatorStats {
        allocated: stats::allocated::read().ok()? as u64,
        resident: stats::resident::read().ok()? as u64,
        active: stats::active::read().ok()? as u64,
        retained: stats::retained::read().ok()? as u64,
    })
}

fn main() -> std::process::ExitCode {
    // Not `Cli::parse()`: `musefs_cli::parse` reads a boolean flag's variable set
    // to the empty string as unset, the way a unit file blanks one.
    let cli = musefs_cli::parse();
    // The library crates report serve-path failures through the `log` facade;
    // without a sink they vanish. Default to `warn` so they surface on stderr;
    // `-v`/`-vv`/`-vvv` raise the floor, and an explicit RUST_LOG overrides both.
    let default_level = match cli.verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    // Built rather than `.init()`ed: `musefs_cli` installs it wrapped so records
    // are emitted with the scan progress bar suspended instead of shredding it
    // (#648). The verbosity policy above still belongs to the binary.
    let logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_level))
            .build();
    let level = logger.filter();
    musefs_cli::install_logger(Box::new(logger), level);
    #[cfg(all(feature = "jemalloc", not(target_os = "freebsd")))]
    {
        enable_jemalloc_background_thread();
        musefs_fuse::set_alloc_probe(jemalloc_stats);
    }
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("musefs: {e:#}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(all(test, target_os = "freebsd"))]
mod freebsd_tests {
    /// With a second jemalloc in the program this ends in a crash.
    #[test]
    fn threads_can_start_after_others_have_ended() {
        for _ in 0..500 {
            std::thread::scope(|scope| {
                for n in 1..9 {
                    scope.spawn(move || std::hint::black_box(vec![0u8; n * 100]));
                }
            });
        }
    }
}

#[cfg(all(test, feature = "jemalloc", not(target_os = "freebsd")))]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn background_thread_enables_on_linux() {
        super::enable_jemalloc_background_thread();
        assert!(
            tikv_jemalloc_ctl::background_thread::read().unwrap(),
            "background_thread should be on after enable() on linux"
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn enable_background_thread_does_not_panic_off_linux() {
        // jemalloc lacks background-thread support on some platforms (macOS);
        // the helper must swallow the error rather than panic.
        super::enable_jemalloc_background_thread();
    }

    #[test]
    fn jemalloc_is_the_global_allocator() {
        let buf: Vec<u8> = vec![0u8; 4 * 1024 * 1024];
        std::hint::black_box(&buf);
        tikv_jemalloc_ctl::epoch::advance().unwrap();
        let allocated = tikv_jemalloc_ctl::stats::allocated::read().unwrap();
        assert!(
            allocated >= 1 << 20,
            "jemalloc reports {allocated} bytes allocated; not wired as #[global_allocator]"
        );
        drop(buf);
    }
}
