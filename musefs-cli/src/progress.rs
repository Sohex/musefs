use std::io::IsTerminal;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use musefs_core::{ProgressSink, ScanProgress};

const STEP: u64 = 5;

/// How long a run that is not on a terminal goes without a line while it is getting on. The
/// plugins stop a run that has been silent for much longer (`musefs_common.run_scan`).
const ALIVE: Duration = Duration::from_secs(10);

/// The process-wide stderr draw target.
///
/// Both the scan bar and the global log sink write to stderr, so they have to
/// share one target for [`suspend`] to be able to lift the bar out of the way
/// of a log record (#648). The logger is installed once at startup while a bar
/// lives only for the duration of a `run_scan`, so the target — not the bar —
/// is what outlives both.
///
/// Off a terminal it is [`ProgressDrawTarget::hidden`], which makes [`suspend`]
/// an unconditional no-op: the `Plain` and `Quiet` paths write nothing through
/// it and are unaffected.
static DRAW: LazyLock<MultiProgress> = LazyLock::new(|| {
    if std::io::stderr().is_terminal() {
        MultiProgress::new()
    } else {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    }
});

/// Run `f` with any live progress bar cleared from the terminal, redrawing it
/// afterwards. Used by the log sink so records never land mid-frame.
pub(crate) fn suspend<R>(f: impl FnOnce() -> R) -> R {
    DRAW.suspend(f)
}

pub(crate) fn next_milestone(prev_done: u64, done: u64, total: u64) -> Option<u64> {
    if total == 0 || done <= prev_done {
        return None;
    }
    if done >= total {
        return Some(100);
    }
    let bucket = done * 100 / total / STEP;
    let prev_bucket = prev_done * 100 / total / STEP;
    if bucket > prev_bucket {
        Some(bucket * STEP)
    } else {
        None
    }
}

enum Mode {
    Quiet,
    Tty(ProgressBar),
    Plain,
}

struct Renderer {
    mode: Mode,
    prev_done: AtomicU64,
    started: Instant,
    /// When the last line was printed, in milliseconds since `started`.
    last_line: AtomicU64,
}

impl Renderer {
    /// Whether [`ALIVE`] has passed since the last line, at `now` since the start. If so,
    /// or if `printing` a line anyway, it counts from here again.
    fn is_due(&self, now: Duration, printing: bool) -> bool {
        let now = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
        let since = now.saturating_sub(self.last_line.load(Ordering::Relaxed));
        let due = printing || u128::from(since) >= ALIVE.as_millis();
        if due {
            self.last_line.store(now, Ordering::Relaxed);
        }
        due
    }

    fn handle(&self, ev: ScanProgress<'_>) {
        match (&self.mode, ev) {
            (Mode::Tty(bar), ScanProgress::Discovered { found }) => {
                bar.set_message(format!("discovering files… {found} found"));
            }
            (Mode::Tty(bar), ScanProgress::Walked { total }) => {
                bar.set_style(
                    ProgressStyle::with_template(
                        "{spinner} [{elapsed_precise}] [{bar:30}] {pos}/{len} ({percent}%) {wide_msg}",
                    )
                    .expect("static template")
                    .progress_chars("##-"),
                );
                bar.set_length(total);
                bar.set_position(0);
            }
            (Mode::Tty(bar), ScanProgress::Ingested { done, path, .. }) => {
                bar.set_position(done);
                bar.set_message(basename(path));
            }
            // A failed file advances the bar but leaves the message on the last
            // file actually ingested: the failure is already named in a `warn`
            // line, and blanking the message would make the bar flicker between
            // a name and nothing on a run with many failures (#655).
            (
                Mode::Tty(bar),
                ScanProgress::Failed { done, .. } | ScanProgress::Left { done, .. },
            ) => {
                bar.set_position(done);
            }
            (Mode::Plain, ev) => {
                if let Some(line) = self.plain_line(&ev, self.started.elapsed()) {
                    eprintln!("{line}");
                }
            }
            _ => {}
        }
    }

    /// What to print for `ev`, at `now` since the start, when not on a terminal.
    fn plain_line(&self, ev: &ScanProgress<'_>, now: Duration) -> Option<String> {
        match *ev {
            ScanProgress::Ingested { done, total, .. }
            | ScanProgress::Failed { done, total }
            | ScanProgress::Left { done, total } => {
                let prev = self.prev_done.load(Ordering::Relaxed);
                if let Some(pct) = next_milestone(prev, done, total) {
                    // "processed", not "ingested": `done` counts every file the
                    // pipeline finished with, failures included, because that is
                    // what has to reach `total` (#655). Calling 12 failures
                    // "ingested" to make the line hit 100% would trade one
                    // inaccuracy for a worse one.
                    self.prev_done.store(done, Ordering::Relaxed);
                    self.is_due(now, true);
                    Some(format!("processed {done}/{total} ({pct}%)"))
                } else {
                    self.is_due(now, false).then(|| {
                        format!("processed {done}/{total} ({}%)", done * 100 / total.max(1))
                    })
                }
            }
            // Whatever else it is. A target that is one file the store has already gives only
            // a `Walked`.
            _ => self.is_due(now, false).then(|| "still working".to_owned()),
        }
    }
}

/// The progress bar's label, and one of the few places a path is genuinely
/// rendered for a human — so the lossy conversion belongs here (#680).
fn basename(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(crate) struct ScanReporter {
    inner: Arc<Renderer>,
}

impl ScanReporter {
    pub(crate) fn new(quiet: bool) -> Self {
        let mode = if quiet {
            Mode::Quiet
        } else if std::io::stderr().is_terminal() {
            // Draw through the shared target so log records can suspend the bar.
            let bar = DRAW.add(ProgressBar::new_spinner());
            bar.enable_steady_tick(Duration::from_millis(120));
            bar.set_message("discovering files…");
            Mode::Tty(bar)
        } else {
            Mode::Plain
        };
        ScanReporter {
            inner: Arc::new(Renderer {
                mode,
                prev_done: AtomicU64::new(0),
                started: Instant::now(),
                last_line: AtomicU64::new(0),
            }),
        }
    }

    pub(crate) fn sink(&self) -> Option<ProgressSink> {
        if matches!(self.inner.mode, Mode::Quiet) {
            return None;
        }
        let inner = Arc::clone(&self.inner);
        Some(ProgressSink::new(move |ev| inner.handle(ev)))
    }

    /// Show that the run goes on, where there is nothing to count.
    pub(crate) fn looked(&self) {
        self.inner.handle(ScanProgress::Looked);
    }

    pub(crate) fn start_target(&self) {
        self.inner.prev_done.store(0, Ordering::Relaxed);
        if let Mode::Tty(bar) = &self.inner.mode {
            bar.set_style(ProgressStyle::default_spinner());
            bar.set_position(0);
            bar.set_message("discovering files…");
        }
    }

    pub(crate) fn finish(&self) {
        if let Mode::Tty(bar) = &self.inner.mode {
            bar.finish_and_clear();
            // Drop it from the shared target too; the target outlives the scan.
            DRAW.remove(bar);
        }
    }
}

#[cfg(test)]
mod milestone_tests {
    use super::*;

    #[test]
    fn a_line_is_due_ten_seconds_after_the_last() {
        let renderer = Renderer {
            mode: Mode::Plain,
            prev_done: AtomicU64::new(0),
            started: Instant::now(),
            last_line: AtomicU64::new(0),
        };
        let due = |ms, printing| renderer.is_due(Duration::from_millis(ms), printing);
        assert!(!due(9_999, false));
        assert!(due(10_000, false));
        assert!(!due(19_999, false), "counted from the last line");
        assert!(due(20_001, false));
        assert!(due(25_000, true));
        assert!(!due(34_999, false), "from any line");
        assert!(due(35_000, false));
    }

    /// Among them the one event of a target that is a file the store has already: a plugin
    /// gives thousands, and stops a run that is silent.
    #[test]
    fn every_event_shows_that_the_run_goes_on() {
        let path = Path::new("a.flac");
        let (done, total) = (1, 1000);
        for ev in [
            ScanProgress::Looked,
            ScanProgress::Discovered { found: 1 },
            ScanProgress::Walked { total: 0 },
            ScanProgress::Ingested { done, total, path },
            ScanProgress::Failed { done, total },
            ScanProgress::Left { done, total },
        ] {
            let renderer = Renderer {
                mode: Mode::Plain,
                prev_done: AtomicU64::new(0),
                started: Instant::now(),
                last_line: AtomicU64::new(0),
            };
            let line = |secs| renderer.plain_line(&ev, Duration::from_secs(secs));
            assert_eq!(line(9), None);
            let first = line(10).expect("a line after ten seconds");
            assert!(first == "still working" || first == "processed 1/1000 (0%)");
            assert_eq!(line(19), None);
            assert_eq!(line(20), Some(first));
        }
    }

    fn renderer(mode: Mode) -> Renderer {
        Renderer {
            mode,
            prev_done: AtomicU64::new(0),
            started: Instant::now(),
            last_line: AtomicU64::new(0),
        }
    }

    /// A milestone gives a line at once, also for a file that failed or was left.
    #[test]
    fn a_milestone_is_told_without_waiting() {
        let (done, total) = (1, 4);
        let path = Path::new("a.flac");
        for ev in [
            ScanProgress::Ingested { done, total, path },
            ScanProgress::Failed { done, total },
            ScanProgress::Left { done, total },
        ] {
            let plain = renderer(Mode::Plain);
            let line = plain.plain_line(&ev, Duration::ZERO);
            assert_eq!(line.as_deref(), Some("processed 1/4 (25%)"));
            assert_eq!(plain.plain_line(&ev, Duration::ZERO), None, "only once");
        }
    }

    #[test]
    fn the_bar_follows_the_scan() {
        let bar = ProgressBar::hidden();
        let shown = renderer(Mode::Tty(bar.clone()));
        let now = || (bar.position(), bar.length(), bar.message());

        shown.handle(ScanProgress::Discovered { found: 7 });
        assert_eq!(bar.message(), "discovering files… 7 found");
        bar.set_position(5);
        shown.handle(ScanProgress::Walked { total: 3 });
        assert_eq!((bar.position(), bar.length()), (0, Some(3)));
        let path = Path::new("/lib/album/a.flac");
        let total = 3;
        shown.handle(ScanProgress::Ingested {
            done: 1,
            total,
            path,
        });
        assert_eq!(now(), (1, Some(3), "a.flac".to_owned()));
        // Neither blanks the name of the last file that was stored (#655).
        shown.handle(ScanProgress::Failed { done: 2, total });
        assert_eq!(now(), (2, Some(3), "a.flac".to_owned()));
        shown.handle(ScanProgress::Left { done: 3, total });
        assert_eq!(now(), (3, Some(3), "a.flac".to_owned()));
    }

    #[test]
    fn the_bar_goes_when_the_scan_ends() {
        let bar = ProgressBar::hidden();
        let reporter = ScanReporter {
            inner: Arc::new(renderer(Mode::Tty(bar.clone()))),
        };
        assert!(!bar.is_finished());
        reporter.finish();
        assert!(bar.is_finished());
    }

    #[test]
    fn a_new_target_starts_from_nothing() {
        let bar = ProgressBar::hidden();
        let reporter = ScanReporter {
            inner: Arc::new(renderer(Mode::Tty(bar.clone()))),
        };
        reporter.inner.prev_done.store(3, Ordering::Relaxed);
        bar.set_position(3);
        bar.set_message("a.flac");
        reporter.start_target();
        assert_eq!(reporter.inner.prev_done.load(Ordering::Relaxed), 0);
        assert_eq!(
            (bar.position(), bar.message()),
            (0, "discovering files…".to_owned())
        );
    }

    /// A line was due already, and `looked` is what gives it.
    #[test]
    fn a_look_at_a_target_shows_that_the_run_goes_on() {
        let mut plain = renderer(Mode::Plain);
        plain.started = Instant::now().checked_sub(ALIVE * 2).unwrap();
        let reporter = ScanReporter {
            inner: Arc::new(plain),
        };
        reporter.looked();
        assert!(reporter.inner.last_line.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn the_end_is_told_once() {
        assert_eq!(next_milestone(3, 3, 3), None);
        assert_eq!(next_milestone(0, 1, 0), None, "of nothing");
    }

    #[test]
    fn zero_total_is_none() {
        assert_eq!(next_milestone(0, 0, 0), None);
    }

    #[test]
    fn no_advance_is_none() {
        assert_eq!(next_milestone(3, 3, 100), None);
    }

    #[test]
    fn single_file_is_hundred() {
        assert_eq!(next_milestone(0, 1, 1), Some(100));
    }

    #[test]
    fn final_step_below_granularity_still_fires() {
        assert_eq!(next_milestone(29, 30, 30), Some(100));
    }

    #[test]
    fn crossing_first_five_percent() {
        assert_eq!(next_milestone(0, 1, 20), Some(5));
    }

    #[test]
    fn within_a_bucket_is_none() {
        assert_eq!(next_milestone(5, 6, 100), None);
    }

    #[test]
    fn crossing_into_ten_percent() {
        assert_eq!(next_milestone(9, 10, 100), Some(10));
    }
}
