//! Per-handle backing read-ahead: an adaptive window over raw backing-file
//! bytes, a global byte budget with eviction, and the `BackingReader` shim that
//! every backing read flows through. See
//! `docs/superpowers/specs/2026-06-14-read-ahead-overlap-design.md`.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64 as Epoch, Ordering as O};
use std::sync::{Arc, Mutex, MutexGuard};

/// Floor window size: a fresh or just-seeked stream still reads this much ahead.
pub const WINDOW_FLOOR: u64 = 512 * 1024;
/// Absolute per-stream window cap, independent of the global budget.
pub const WINDOW_ABS_CAP: u64 = 8 * 1024 * 1024;

/// No single stream may hold more than `budget / PER_STREAM_DIVISOR`.
const PER_STREAM_DIVISOR: u64 = 4;

struct StreamEntry {
    buf: Arc<Mutex<ReadAhead>>,
    last_served: u64,
}

/// The process-wide read-ahead allocator: one byte budget shared by all active
/// streams, with `try_lock` LRU eviction. Deadlock-free by construction — the
/// budget is a lock-free atomic, the registry lock is a leaf (released before any
/// buffer mutex), and eviction never blocks on a buffer mutex (`try_lock` + skip).
pub struct ReadAheadPool {
    /// Total RAM envelope; `0` means read-ahead is disabled.
    budget: u64,
    /// Currently charged bytes (sum of registered buffers' lengths).
    charged: Epoch,
    /// Active streaming handles keyed by slab key. Only sequential streams register.
    streams: Mutex<HashMap<usize, StreamEntry>>,
    /// Monotonic source for `last_served` stamps (LRU ordering).
    clock: Epoch,
}

impl ReadAheadPool {
    pub fn new(budget: u64) -> Self {
        ReadAheadPool {
            budget,
            charged: Epoch::new(0),
            streams: Mutex::new(HashMap::new()),
            clock: Epoch::new(0),
        }
    }

    pub fn enabled(&self) -> bool {
        self.budget > 0
    }

    /// Per-stream window cap derived from the budget.
    pub fn per_stream_cap(&self) -> u64 {
        if self.budget == 0 {
            return 0;
        }
        (self.budget / PER_STREAM_DIVISOR).clamp(WINDOW_FLOOR, WINDOW_ABS_CAP)
    }

    /// Lazily register a handle's buffer once sequential access is detected.
    pub fn register(&self, key: usize, buf: Arc<Mutex<ReadAhead>>) {
        let last_served = self.clock.fetch_add(1, O::Relaxed);
        self.streams().insert(key, StreamEntry { buf, last_served });
    }

    fn streams(&self) -> MutexGuard<'_, HashMap<usize, StreamEntry>> {
        crate::lock::lock_recover(&self.streams, "read-ahead streams")
    }

    /// Deregister on release; uncharges the buffer's bytes. Drops the `streams`
    /// lock BEFORE locking the buffer: a concurrent read holds its buffer mutex
    /// and then blocking-acquires `streams` (via `permitted_window`), so holding
    /// `streams` while locking the buffer here would invert that order and
    /// deadlock. Keeping `streams` a leaf (released before any buffer mutex)
    /// preserves the pool's deadlock-free invariant.
    pub fn deregister(&self, key: usize) {
        let entry = self.streams().remove(&key);
        // Clear under the buffer lock rather than merely reading `len`: clearing is
        // what makes the buffer length the authoritative "already uncharged"
        // signal, so a racing eviction holding a stale `Arc` to this buffer reads
        // `len 0` and uncharges nothing — neither side double-counts nor leaks
        // (#536).
        let freed = match entry {
            Some(e) => lock_buf_or_clear(&e.buf, self).clear(),
            None => 0,
        };
        if freed > 0 {
            self.charged.fetch_sub(freed, O::Relaxed);
        }
    }

    /// Mark `key` as most-recently-served (LRU bump). No-op if unregistered.
    ///
    /// Best-effort: a `try_lock` that SKIPS rather than blocks on contention. It
    /// runs at the end of every backing pread, on every stream, so a blocking
    /// `lock` here serializes all concurrent playback on this one registry mutex
    /// (#519). A skipped bump only leaves a stamp slightly stale, at worst evicting
    /// a marginally-warmer stream — and eviction is already best-effort
    /// (`try_lock` + skip), so the LRU order was never exact to begin with.
    pub fn touch(&self, key: usize) {
        let stamp = self.clock.fetch_add(1, O::Relaxed);
        if let Ok(mut g) = self.streams.try_lock()
            && let Some(e) = g.get_mut(&key)
        {
            e.last_served = stamp;
        }
    }

    /// Decide the largest window (≤ `desired`, ≤ per-stream cap) a stream may grow
    /// to right now, given a current size of `old_len`. Evicts colder OTHER
    /// streams as needed to make room for the `(window - old_len)` delta, but does
    /// NOT charge — charging happens in `reconcile` against the ACTUAL bytes read.
    /// Never blocks on a buffer mutex (`try_lock` + skip). Call only on a miss.
    pub fn permitted_window(&self, key: usize, old_len: u64, desired: u64) -> u64 {
        if self.budget == 0 {
            return 0;
        }
        let desired = desired.min(self.per_stream_cap()).max(old_len);
        let need = desired - old_len;
        loop {
            let cur = self.charged.load(O::Relaxed);
            let room = self.budget.saturating_sub(cur);
            if room >= need {
                return desired;
            }
            // Try to evict the coldest OTHER stream to free room.
            match self.evict_one_coldest(key) {
                Some(_) => {}
                None => {
                    // Nothing evictable: permit only what fits now.
                    return old_len + room;
                }
            }
        }
    }

    /// Charge the budget by the ACTUAL window-size change `(old_len → new_len)`.
    /// Keeps the invariant `charged == Σ(registered buffers' bytes.len())`.
    pub fn reconcile(&self, old_len: u64, new_len: u64) {
        if new_len > old_len {
            self.charged.fetch_add(new_len - old_len, O::Relaxed);
        } else if new_len < old_len {
            self.charged.fetch_sub(old_len - new_len, O::Relaxed);
        }
    }

    /// Best-effort check that `need` bytes of *free* (uncharged) budget exist.
    /// Speculative prefetch uses this rather than evicting live streams: under
    /// memory pressure it simply declines to prefetch. Racy by design — the
    /// caller still `reconcile`s the actual stored delta, so the
    /// `charged == Σ bytes` invariant holds regardless; this only bounds overshoot.
    pub fn has_room_for(&self, need: u64) -> bool {
        self.budget > 0 && self.budget.saturating_sub(self.charged.load(O::Relaxed)) >= need
    }

    /// Bytes currently held across all registered read-ahead buffers (telemetry
    /// `musefs_readahead_charged_bytes`; #394).
    pub fn charged(&self) -> u64 {
        self.charged.load(O::Relaxed)
    }

    /// Total read-ahead RAM envelope; `0` when read-ahead is disabled (telemetry
    /// `musefs_readahead_budget_bytes`; #394).
    pub fn budget(&self) -> u64 {
        self.budget
    }

    /// Find and clear the coldest registered buffer other than `except`, using
    /// `try_lock` so eviction never blocks on an in-progress read. Returns the
    /// freed byte count, or `None` if nothing was evictable this pass.
    fn evict_one_coldest(&self, except: usize) -> Option<u64> {
        // Snapshot the candidates under the `streams` lock, then sort by warmth
        // *after* releasing it — the ordering work no longer blocks registration
        // or deregistration of other streams.
        let mut candidates: Vec<(usize, u64, Arc<Mutex<ReadAhead>>)> = {
            let g = self.streams();
            g.iter()
                .filter(|(k, _)| **k != except)
                .map(|(k, e)| (*k, e.last_served, Arc::clone(&e.buf)))
                .collect()
        };
        candidates.sort_by_key(|(_, ls, _)| *ls); // coldest (smallest stamp) first
        for (_, _, buf) in candidates {
            if let Ok(mut ra) = buf.try_lock() {
                // Uncharging is tied to physically clearing the buffer under its
                // own lock: the clearer uncharges exactly the bytes it removed, and
                // a racing `deregister`/eviction holding a stale `Arc` to the same
                // buffer then reads `len 0` and uncharges nothing. That makes the
                // buffer length the single coordination point — re-checking the
                // registry instead raced `deregister` and leaked `freed` whenever
                // the deregister landed after this clear (#536).
                let freed = ra.clear();
                drop(ra);
                if freed > 0 {
                    self.charged.fetch_sub(freed, O::Relaxed);
                    return Some(freed);
                }
            }
        }
        None
    }
}

struct Window {
    start: u64,
    bytes: Vec<u8>,
}

pub struct ReadAhead {
    windows: Vec<Window>,
    /// Running sum of `windows[*].bytes.len()`, maintained on every insert,
    /// eviction and clear so `len()` is O(1) on the read hot path instead of
    /// re-summing every window under the per-handle lock.
    cached_bytes: u64,
    next_expected: u64,
    window: u64,
    cap: u64,
    max_windows: usize,
}

impl ReadAhead {
    pub fn new(cap: u64) -> Self {
        ReadAhead {
            windows: Vec::new(),
            cached_bytes: 0,
            next_expected: u64::MAX,
            window: WINDOW_FLOOR,
            cap,
            max_windows: 1,
        }
    }
    pub fn set_max_windows(&mut self, n: usize) {
        self.max_windows = n.max(1);
    }
    pub fn next_expected(&self) -> u64 {
        self.next_expected
    }
    /// The current adaptive window size (grows geometrically on sequential
    /// access, resets to the floor on seek). Drives prefetch depth.
    pub fn window(&self) -> u64 {
        self.window
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        self.cached_bytes
    }
    pub fn clear(&mut self) -> u64 {
        let freed = self.cached_bytes;
        self.windows.clear();
        self.cached_bytes = 0;
        self.window = WINDOW_FLOOR.min(self.cap);
        self.next_expected = u64::MAX;
        freed
    }
    pub fn set_cap(&mut self, cap: u64) {
        self.cap = cap;
        if self.window > self.cap {
            self.window = self.cap;
        }
    }

    pub fn covers(&self, off: u64, len: usize) -> bool {
        let end = off.saturating_add(len as u64);
        self.windows
            .iter()
            .any(|w| off >= w.start && end <= w.start + w.bytes.len() as u64)
    }

    fn window_containing(&self, off: u64, len: usize) -> Option<&Window> {
        let end = off.saturating_add(len as u64);
        self.windows
            .iter()
            .find(|w| off >= w.start && end <= w.start + w.bytes.len() as u64)
    }

    fn insert_window(&mut self, w: Window) {
        let w_bytes = w.bytes.len() as u64;
        // `windows` is kept sorted by `start`, so storing a window is a binary
        // search + positional insert rather than a full re-sort on every miss
        // and every completed prefetch.
        match self.windows.binary_search_by_key(&w.start, |x| x.start) {
            Ok(i) => {
                self.cached_bytes -= self.windows[i].bytes.len() as u64;
                self.cached_bytes += w_bytes;
                self.windows[i] = w;
            }
            Err(i) => {
                self.cached_bytes += w_bytes;
                self.windows.insert(i, w);
            }
        }
        while self.windows.len() > self.max_windows {
            let idx = self.evict_victim();
            self.cached_bytes -= self.windows[idx].bytes.len() as u64;
            self.windows.remove(idx);
        }
    }

    /// Pick the window to drop when the ring is over `max_windows`. Never the
    /// window the reader is currently inside (#671): `next_expected` is the end
    /// of the last *served read*, not the end of the window that served it, so a
    /// window only becomes "fully behind" once the reader has consumed all of
    /// it. Falling back to index 0 (the lowest start) therefore evicted exactly
    /// the window serving the frontier whenever the ring saturated, and every
    /// subsequent read missed and refilled it synchronously.
    ///
    /// Preference order: a window already fully consumed, then the
    /// furthest-future window the reader is not inside — the most speculative
    /// bytes resident, and the cheapest to re-dispatch because prefetch is still
    /// running ahead of the reader.
    fn evict_victim(&self) -> usize {
        let frontier = self.next_expected;
        // Sorted by `start`, so the first window lying fully behind the read
        // frontier is also the lowest-start such window — the victim the
        // previous min-by-start scan picked.
        if let Some(i) = self
            .windows
            .iter()
            .position(|w| w.start + w.bytes.len() as u64 <= frontier)
        {
            return i;
        }
        // Nothing consumed yet: drop from the far end instead. Every remaining
        // window either contains the frontier or starts strictly ahead of it —
        // one that started behind and ended before it would have been fully
        // consumed, which the branch above already took — so `start > frontier`
        // is exactly "the reader is not inside this one", and scanning down from
        // the highest start finds the furthest-future such window.
        if let Some(i) = self.windows.iter().rposition(|w| w.start > frontier) {
            return i;
        }
        // Every window covers the frontier (overlapping refills after a seek).
        // Keep the one reaching furthest forward; drop the shortest reach.
        self.windows
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| w.start + w.bytes.len() as u64)
            .map_or(0, |(i, _)| i)
    }

    pub fn store_window(&mut self, start: u64, bytes: Vec<u8>) -> (u64, u64) {
        let old = self.len();
        self.insert_window(Window { start, bytes });
        (old, self.len())
    }

    pub fn read_into(
        &mut self,
        dst: &mut [u8],
        off: u64,
        backing_len: u64,
        mut fill: impl FnMut(&mut [u8], u64) -> io::Result<()>,
    ) -> io::Result<(u64, u64)> {
        self.serve_with(
            off,
            dst.len(),
            backing_len,
            |want, at| {
                let mut window = vec![0u8; want];
                fill(&mut window, at)?;
                Ok(window)
            },
            |bytes| dst.copy_from_slice(bytes),
        )
    }

    /// The window logic behind every read: serve `len` bytes at `off` from a
    /// cached window when one covers them; otherwise grow or reset the adaptive
    /// window, build a fresh one with `fill_window(want, off)` — which returns
    /// exactly `want` bytes — and cache it. `take` receives the requested bytes.
    ///
    /// Taking the window from `fill_window` rather than handing it a buffer is
    /// what lets the serve path fill one without zero-filling it first (#670):
    /// the buffer is moved into the cache as the window, so it cannot be a
    /// reused scratch buffer, and zeroing a fresh one cost ~69 µs per 8 MiB.
    fn serve_with(
        &mut self,
        off: u64,
        len: usize,
        backing_len: u64,
        fill_window: impl FnOnce(usize, u64) -> io::Result<Vec<u8>>,
        take: impl FnOnce(&[u8]),
    ) -> io::Result<(u64, u64)> {
        if len == 0 {
            let n = self.len();
            return Ok((n, n));
        }
        if let Some(w) = self.window_containing(off, len) {
            #[expect(clippy::cast_possible_truncation)]
            let lo = (off - w.start) as usize;
            take(&w.bytes[lo..lo + len]);
            self.next_expected = off + len as u64;
            let n = self.len();
            return Ok((n, n));
        }
        let old = self.len();
        if off == self.next_expected {
            self.window = self.window.saturating_mul(2).min(self.cap);
        } else {
            self.window = WINDOW_FLOOR.min(self.cap);
        }
        // A read straddling EOF (`off + len > backing_len`) would clamp `want`
        // below `len` and panic on `buf[..len]` below. The serve path never
        // requests past the backing length, but this is a `pub` method, so fail
        // closed with `read_exact` semantics rather than panic in release.
        if off >= backing_len || off.saturating_add(len as u64) > backing_len {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        let want = self
            .window
            .max(len as u64)
            .min(self.cap.max(len as u64))
            .min(backing_len.saturating_sub(off));
        #[expect(clippy::cast_possible_truncation)]
        let buf = fill_window(want as usize, off)?;
        take(&buf[..len]);
        // Advance the frontier BEFORE inserting (#671): the insert may trim the
        // ring, and the trim must see where the reader now is. A stale frontier
        // still points into the window this read seeked away FROM, so the freshly
        // filled window — the one serving this very read — looks like the most
        // speculative thing in the ring and gets dropped immediately.
        self.next_expected = off + len as u64;
        self.insert_window(Window {
            start: off,
            bytes: buf,
        });
        Ok((old, self.len()))
    }
}

/// Lock a per-handle read-ahead buffer, recovering from a poisoned mutex rather
/// than panicking. A poison means a prior reader — a foreground read or a
/// prefetch worker — panicked mid-mutation while holding this lock, so the
/// buffer may be partially updated; reset it to the known-good empty state (the
/// next read cold-fills) instead of letting `unwrap()` propagate the poison into
/// a panic on every subsequent read of this handle. Mirrors `lock::lock_or_clear`
/// but also uncharges the cleared bytes, which a bare clear would leave
/// over-counted against the global budget.
fn lock_buf_or_clear<'a>(
    buf: &'a Mutex<ReadAhead>,
    pool: &ReadAheadPool,
) -> MutexGuard<'a, ReadAhead> {
    match buf.lock() {
        Ok(g) => g,
        Err(e) => {
            log::error!("cleared poisoned read-ahead buffer lock");
            buf.clear_poison();
            let mut g = e.into_inner();
            let freed = g.clear();
            pool.reconcile(freed, 0);
            g
        }
    }
}

/// Store a prefetched window into `buf` iff the handle's epoch is unchanged, and
/// charge the global budget by the resulting size delta so the
/// `charged == Σ(registered buffers' bytes.len())` invariant is preserved. A
/// stale epoch (seek/release/refresh since dispatch) drops the window untouched.
pub fn try_store_prefetch(
    pool: &ReadAheadPool,
    buf: &Arc<Mutex<ReadAhead>>,
    epoch: &Epoch,
    dispatched_epoch: u64,
    start: u64,
    bytes: Vec<u8>,
) -> bool {
    let mut ra = lock_buf_or_clear(buf, pool);
    if epoch.load(O::Acquire) != dispatched_epoch {
        return false;
    }
    let (old, new) = ra.store_window(start, bytes);
    drop(ra);
    pool.reconcile(old, new);
    true
}

/// How many `window`-sized next-windows to keep in flight for a sequential
/// stream: enough that their combined size is about one per-stream budget share
/// (`cap`), clamped to a small thread fan-out. Decreases as the adaptive window
/// grows toward `cap` (fewer, larger chunks) and rises again after a seek resets
/// the window to the floor. Always ≥ 1 and never `cap / cap == 1` regardless of
/// `window`.
pub fn prefetch_depth(cap: u64, window: u64) -> u64 {
    (cap / window.max(1)).clamp(1, 4)
}

/// Plan which next-windows to enqueue, deduplicating against `prefetched_upto`
/// (the offset through which jobs were already dispatched for this stream).
///
/// Anchoring dispatch to the moving `next_expected` made every read re-request
/// the same forward windows at shifted offsets — a pile of overlapping preads.
/// Instead we fetch contiguous `window`-sized blocks from the watermark up to
/// the horizon (`start + depth*window`), so a sequential reader enqueues only
/// the freshly-exposed tail (≈ one window per window consumed). A seek — the
/// reader landing before the watermark, or the watermark sitting beyond the new
/// horizon — restarts dispatch from `start`. Returns the window-aligned start
/// offsets and the new watermark.
pub fn plan_prefetch(
    prefetched_upto: u64,
    start: u64,
    window: u64,
    depth: u64,
    backing_len: u64,
) -> (Vec<u64>, u64) {
    if window == 0 || start >= backing_len {
        return (Vec::new(), prefetched_upto);
    }
    let horizon = start
        .saturating_add(depth.saturating_mul(window))
        .min(backing_len);
    let mut s = prefetched_upto;
    // A dispatch stops at the first window boundary at or past the horizon, so
    // the watermark legitimately sits up to one window BEYOND it. Treating that
    // overshoot as a seek (the old `s > horizon` reset) re-dispatched the whole
    // horizon from the reader's position on the very next read, re-reading
    // windows already in flight — ~2.5 windows of speculative backing I/O per
    // served read once the adaptive window outgrew the read size (#671). Only a
    // watermark the reader has passed, or one further than a full window beyond
    // the horizon (a genuine backward seek), restarts dispatch.
    if !(start..horizon.saturating_add(window)).contains(&s) {
        s = start;
    }
    let mut starts = Vec::new();
    while s < horizon {
        starts.push(s);
        s += window;
    }
    (starts, s.min(backing_len))
}

use std::cell::Cell;

/// The per-dispatch inputs shared by every window planned from one read: the
/// same file/buffer/pool/epoch at the same dispatched epoch. Held once behind an
/// `Arc` so each `PrefetchJob` bumps a single refcount instead of re-cloning the
/// four Arcs per window (#431).
pub struct PrefetchContext {
    pub file: Arc<std::fs::File>,
    pub buf: Arc<Mutex<ReadAhead>>,
    pub pool: Arc<ReadAheadPool>,
    pub epoch: Arc<Epoch>,
    pub dispatched_epoch: u64,
    pub len: u64,
    pub backing_len: u64,
}

pub struct PrefetchJob {
    pub ctx: Arc<PrefetchContext>,
    pub start: u64,
}

pub struct PrefetchWorkers {
    tx: crossbeam_channel::Sender<PrefetchJob>,
    /// Jobs accepted by `request` and not yet finished (queued or running).
    /// Only [`Self::drain`] reads it; the serve path never waits on prefetch.
    inflight: Arc<std::sync::atomic::AtomicUsize>,
}

impl PrefetchWorkers {
    pub fn new(threads: usize) -> Self {
        // A multi-consumer channel: every worker owns its own `Receiver` clone and
        // blocks in `recv` independently, so job hand-off and wake-ups fan out
        // across all threads instead of serializing behind one shared lock (#430).
        let (tx, rx) = crossbeam_channel::bounded::<PrefetchJob>(threads * 4);
        let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..threads {
            let rx = rx.clone();
            let inflight = Arc::clone(&inflight);
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    // Isolate each job: a panic in `run_job` (e.g. a parser bug on
                    // a hostile backing file) must not kill this worker, which
                    // would silently drain the pool and disable prefetch. The
                    // foreground read path recovers any buffer lock the job
                    // poisoned via `lock_buf_or_clear`.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::run_job(job);
                    }));
                    // After `run_job` returns, so the job's `Arc<File>` is already
                    // released: a drained pool holds no backing handles.
                    inflight.fetch_sub(1, O::AcqRel);
                }
            });
        }
        PrefetchWorkers { tx, inflight }
    }

    /// Block until every accepted job has finished, or `timeout` elapses;
    /// reports whether the pool reached idle. Nothing on the serve path calls
    /// this — prefetch is fire-and-forget there. It exists for callers that must
    /// observe the pool's effects or outlive it: sampling the prefetch counters
    /// without missing reads still in flight, and tearing down a backing
    /// filesystem that lives in this process (the latency-injecting mount the
    /// read benches use), which otherwise can vanish under a worker mid-read and
    /// park that thread in uninterruptible sleep. Compiled with
    /// `Musefs::drain_prefetch`, its one caller, for tests only (#710).
    #[cfg(any(test, feature = "test-support"))]
    pub fn drain(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.inflight.load(O::Acquire) == 0 {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn run_job(job: PrefetchJob) {
        let ctx = &job.ctx;
        if ctx.epoch.load(std::sync::atomic::Ordering::Acquire) != ctx.dispatched_epoch {
            return;
        }
        let want = ctx.len.min(ctx.backing_len.saturating_sub(job.start));
        if want == 0 {
            return;
        }
        // Speculative: only prefetch into free budget, never evicting a live
        // stream. Under pressure we skip rather than thrash real reads.
        if !ctx.pool.has_room_for(want) {
            return;
        }
        // Into a fresh buffer's spare capacity rather than over zeroes (#670),
        // as the foreground fill does: the window is moved into the cache, so
        // it cannot be a reused scratch buffer.
        #[expect(clippy::cast_possible_truncation)]
        let window = want as usize;
        let mut bytes = Vec::with_capacity(window);
        if pread_append(&ctx.file, &mut bytes, window, job.start).is_err() {
            return;
        }
        crate::metrics::on_prefetch_read(want);
        let _ = try_store_prefetch(
            &ctx.pool,
            &ctx.buf,
            &ctx.epoch,
            ctx.dispatched_epoch,
            job.start,
            bytes,
        );
    }

    pub fn request(&self, job: PrefetchJob) {
        // Count before the send and uncount a rejected one, so `inflight` is
        // never below the truth: a `drain` racing a `request` must not report
        // idle while a job is on its way to a worker.
        self.inflight.fetch_add(1, O::AcqRel);
        if self.tx.try_send(job).is_err() {
            self.inflight.fetch_sub(1, O::AcqRel);
        }
    }
}

/// Append exactly `n` bytes of `file`, read at `offset`, to `out` — into its
/// spare capacity, without zero-filling them first (#670). On error `out` is
/// left as it was.
///
/// Forming a `&mut [u8]` over uninitialized memory is undefined behaviour
/// whether or not a read then fills it, so the read targets the spare capacity
/// as `MaybeUninit` and only the bytes `pread` reports as initialized are
/// committed to the length.
pub(crate) fn pread_append(
    file: &std::fs::File,
    out: &mut Vec<u8>,
    n: usize,
    offset: u64,
) -> io::Result<()> {
    let start = out.len();
    let result = pread_append_unwound(file, out, n, offset);
    if result.is_err() {
        out.truncate(start);
    }
    result
}

// Caps each `pread` below, so a test can make a regular file return the short
// reads a network filesystem can; nothing else reaches the resume path. A cap
// of zero makes every read come back empty, as one past a truncation does.
#[cfg(test)]
thread_local! {
    pub(crate) static PREAD_CAP: std::cell::Cell<usize> =
        const { std::cell::Cell::new(usize::MAX) };
}

fn pread_append_unwound(
    file: &std::fs::File,
    out: &mut Vec<u8>,
    n: usize,
    offset: u64,
) -> io::Result<()> {
    out.reserve(n);
    let end = out.len() + n;
    let mut at = offset;
    while out.len() < end {
        let remaining = end - out.len();
        #[cfg(test)]
        let remaining = remaining.min(PREAD_CAP.with(std::cell::Cell::get));
        let spare = &mut out.spare_capacity_mut()[..remaining];
        let read = match rustix::io::pread(file, spare, at) {
            Ok((init, _)) => init.len(),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        };
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        // SAFETY: `pread` initialized the first `read` bytes of the spare
        // capacity it was handed, and that slice ends at `end`, inside the
        // capacity reserved above — so every byte this commits is initialized.
        #[expect(
            unsafe_code,
            reason = "commits bytes `pread` initialized in spare capacity instead of \
                      zero-filling them first (#670)"
        )]
        unsafe {
            out.set_len(out.len() + read);
        }
        at += read as u64;
    }
    Ok(())
}

/// Where a backing read's bytes go: into a caller's slice, or appended to a
/// `Vec` without being zero-filled first (#670).
enum Dest<'a> {
    Slice(&'a mut [u8]),
    Append { out: &'a mut Vec<u8>, len: usize },
}

impl Dest<'_> {
    fn len(&self) -> usize {
        match self {
            Dest::Slice(dst) => dst.len(),
            Dest::Append { len, .. } => *len,
        }
    }

    /// Read straight from the backing file, with read-ahead disabled.
    fn read_direct(&mut self, file: &std::fs::File, offset: u64) -> io::Result<()> {
        match self {
            Dest::Slice(dst) => crate::metrics::backing_read_exact_at(file, dst, offset),
            Dest::Append { out, len } => {
                crate::metrics::backing_read_append(file, out, *len, offset)
            }
        }
    }

    fn take(&mut self, bytes: &[u8]) {
        match self {
            Dest::Slice(dst) => dst.copy_from_slice(bytes),
            Dest::Append { out, .. } => out.extend_from_slice(bytes),
        }
    }
}

pub struct BackingReader<'a> {
    file: &'a std::fs::File,
    buf: &'a Arc<Mutex<ReadAhead>>,
    pool: &'a ReadAheadPool,
    key: usize,
    backing_len: u64,
    fills: Cell<u64>,
    epoch: &'a std::sync::atomic::AtomicU64,
    /// When set, each backing read sizes the eviction ring and stashes the
    /// post-read frontier/window below, so the caller can plan prefetch without
    /// re-acquiring the per-handle lock (#429). Off by default.
    prefetch: bool,
    planned_next_expected: Cell<u64>,
    planned_window: Cell<u64>,
}

impl<'a> BackingReader<'a> {
    pub fn new(
        file: &'a std::fs::File,
        buf: &'a Arc<Mutex<ReadAhead>>,
        pool: &'a ReadAheadPool,
        key: usize,
        backing_len: u64,
        epoch: &'a std::sync::atomic::AtomicU64,
    ) -> Self {
        BackingReader {
            file,
            buf,
            pool,
            key,
            backing_len,
            fills: Cell::new(0),
            epoch,
            prefetch: false,
            planned_next_expected: Cell::new(u64::MAX),
            planned_window: Cell::new(0),
        }
    }

    /// Opt into prefetch-plan capture: every backing read sizes the eviction
    /// ring and records the post-read `next_expected`/`window` under the read
    /// lock, so the caller reads them via [`Self::prefetch_plan`] without a
    /// second lock acquisition (#429).
    #[must_use]
    pub fn with_prefetch_planning(mut self) -> Self {
        self.prefetch = true;
        self
    }

    /// The `(next_expected, window)` captured by the most recent backing read,
    /// or `(u64::MAX, 0)` if no backing read occurred. Only meaningful when
    /// constructed via [`Self::with_prefetch_planning`].
    pub fn prefetch_plan(&self) -> (u64, u64) {
        (self.planned_next_expected.get(), self.planned_window.get())
    }

    #[cfg(test)]
    pub(crate) fn fills(&self) -> u64 {
        self.fills.get()
    }

    pub fn file(&self) -> &std::fs::File {
        self.file
    }

    pub fn read_exact_at(&self, dst: &mut [u8], abs_offset: u64) -> std::io::Result<()> {
        self.serve(Dest::Slice(dst), abs_offset)
    }

    /// Append `len` backing bytes at `abs_offset` to `out` — the serve path's
    /// form. The bytes are read into `out`'s spare capacity or copied out of a
    /// cached window, rather than written over a zero-filled region reserved
    /// for them first (#670). On error `out` is left as it was.
    pub fn read_append(
        &self,
        out: &mut Vec<u8>,
        len: usize,
        abs_offset: u64,
    ) -> std::io::Result<()> {
        self.serve(Dest::Append { out, len }, abs_offset)
    }

    fn serve(&self, mut dest: Dest<'_>, abs_offset: u64) -> std::io::Result<()> {
        let len = dest.len();
        if !self.pool.enabled() {
            self.fills.set(self.fills.get() + 1);
            crate::metrics::on_readahead_miss();
            crate::metrics::on_pread(len as u64);
            return dest.read_direct(self.file, abs_offset);
        }
        let mut ra = lock_buf_or_clear(self.buf, self.pool);
        if ra.covers(abs_offset, len) {
            crate::metrics::on_readahead_hit();
        } else {
            crate::metrics::on_readahead_miss();
            if abs_offset != ra.next_expected() {
                self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
            let cap = self
                .pool
                .permitted_window(self.key, ra.len(), self.pool.per_stream_cap());
            ra.set_cap(cap);
        }
        let file = self.file;
        let fills = &self.fills;
        let (old_len, new_len) = ra.serve_with(
            abs_offset,
            len,
            self.backing_len,
            |want, at| {
                fills.set(fills.get() + 1);
                crate::metrics::on_pread(want as u64);
                let mut window = Vec::with_capacity(want);
                crate::metrics::backing_read_append(file, &mut window, want, at)?;
                Ok(window)
            },
            |bytes| dest.take(bytes),
        )?;
        if self.prefetch {
            // Size the eviction ring and capture the post-read frontier/window
            // under the lock we already hold, so the caller plans prefetch
            // without re-locking this per-handle mutex (#429).
            let window = ra.window();
            let depth = prefetch_depth(self.pool.per_stream_cap(), window);
            ra.set_max_windows(usize::try_from(depth).unwrap_or(4) + 1);
            self.planned_next_expected.set(ra.next_expected());
            self.planned_window.set(window);
        }
        self.pool.reconcile(old_len, new_len);
        drop(ra);
        self.pool.touch(self.key);
        Ok(())
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    /// A fake backing file: `data` is the whole file; `fill` copies from it and
    /// records each (offset, len) actually read so tests can assert pread counts.
    struct Fake {
        data: Vec<u8>,
        reads: Vec<(u64, usize)>,
    }
    impl Fake {
        fn new(len: usize) -> Self {
            #[expect(clippy::cast_possible_truncation)]
            let data = (0..len).map(|i| (i % 251) as u8).collect();
            Fake {
                data,
                reads: Vec::new(),
            }
        }
        #[expect(clippy::unnecessary_wraps)]
        fn fill(&mut self, buf: &mut [u8], off: u64) -> io::Result<()> {
            self.reads.push((off, buf.len()));
            #[expect(clippy::cast_possible_truncation)]
            let o = off as usize;
            buf.copy_from_slice(&self.data[o..o + buf.len()]);
            Ok(())
        }
    }

    fn serve(ra: &mut ReadAhead, fake: &mut Fake, off: u64, len: usize) -> Vec<u8> {
        let mut dst = vec![0u8; len];
        let backing_len = fake.data.len() as u64;
        ra.read_into(&mut dst, off, backing_len, |b, o| fake.fill(b, o))
            .unwrap();
        dst
    }

    #[test]
    fn first_read_misses_then_sequential_reads_hit() {
        let mut fake = Fake::new(4 * 1024 * 1024);
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        // First 64 KiB read: a miss, fills a floor-sized window.
        let a = serve(&mut ra, &mut fake, 0, 64 * 1024);
        assert_eq!(a, fake.data[0..64 * 1024]);
        assert_eq!(fake.reads.len(), 1, "first read must fill once");
        // Next sequential 64 KiB: fully inside the window → no new pread.
        let b = serve(&mut ra, &mut fake, 64 * 1024, 64 * 1024);
        assert_eq!(b, fake.data[64 * 1024..128 * 1024]);
        assert_eq!(fake.reads.len(), 1, "sequential hit must not pread");
    }

    #[test]
    fn sequential_miss_grows_window_geometrically() {
        let mut fake = Fake::new(16 * 1024 * 1024);
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        // Read the full floor window, forcing a sequential miss at its end each time.
        #[expect(clippy::cast_possible_truncation)]
        let floor = WINDOW_FLOOR as usize;
        serve(&mut ra, &mut fake, 0, floor); // miss, window stays floor (first fill)
        serve(&mut ra, &mut fake, WINDOW_FLOOR, floor); // seq miss → window doubles
        // The second fill must have requested > floor bytes (geometric growth).
        let second_fill_len = fake.reads[1].1 as u64;
        assert!(
            second_fill_len > WINDOW_FLOOR,
            "window must grow on sequential miss"
        );
        assert!(second_fill_len <= WINDOW_ABS_CAP, "window capped");
    }

    #[test]
    fn seek_resets_window_to_floor() {
        let mut fake = Fake::new(16 * 1024 * 1024);
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        #[expect(clippy::cast_possible_truncation)]
        serve(&mut ra, &mut fake, 0, WINDOW_FLOOR as usize);
        #[expect(clippy::cast_possible_truncation)]
        serve(&mut ra, &mut fake, WINDOW_FLOOR, WINDOW_FLOOR as usize); // grow
        // Seek far away → next fill is floor-sized again.
        serve(&mut ra, &mut fake, 12 * 1024 * 1024, 4096);
        let seek_fill_len = fake.reads.last().unwrap().1 as u64;
        assert_eq!(seek_fill_len, WINDOW_FLOOR, "seek resets to floor");
    }

    #[test]
    fn window_clamps_to_backing_len_at_eof() {
        let mut fake = Fake::new(700 * 1024); // smaller than abs cap
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        // Read near EOF: requested range valid, but a full window would overrun.
        let out = serve(&mut ra, &mut fake, 680 * 1024, 20 * 1024);
        assert_eq!(out, fake.data[680 * 1024..700 * 1024]);
        let (off, len) = fake.reads[0];
        assert!(
            off + len as u64 <= 700 * 1024,
            "fill must not read past EOF"
        );
    }

    #[test]
    fn read_straddling_eof_errors_not_panics() {
        let mut fake = Fake::new(1000);
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        let backing_len = fake.data.len() as u64;
        // Range ends past EOF: off=990, len=20 → 1010 > 1000.
        let mut dst = vec![0u8; 20];
        let err = ra
            .read_into(&mut dst, 990, backing_len, |b, o| fake.fill(b, o))
            .expect_err("a read past EOF must fail, not panic");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        // A read ending exactly at EOF is still valid.
        let ok = ra.read_into(&mut dst, 980, backing_len, |b, o| fake.fill(b, o));
        assert!(ok.is_ok(), "off+len == backing_len is in range");
    }
}

#[cfg(test)]
mod pool_budget_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn disabled_pool_grants_nothing_and_reports_disabled() {
        let pool = ReadAheadPool::new(0);
        assert!(!pool.enabled());
        assert_eq!(pool.per_stream_cap(), 0);
    }

    #[test]
    fn per_stream_cap_is_budget_over_divisor_capped_by_abs() {
        // 16 MiB budget / 4 = 4 MiB, below the 8 MiB abs cap.
        let pool = ReadAheadPool::new(16 * 1024 * 1024);
        assert_eq!(pool.per_stream_cap(), 4 * 1024 * 1024);
        // Huge budget → abs cap wins.
        let big = ReadAheadPool::new(1024 * 1024 * 1024);
        assert_eq!(big.per_stream_cap(), WINDOW_ABS_CAP);
    }

    #[test]
    fn poisoned_buffer_lock_recovers_and_uncharges() {
        let pool = ReadAheadPool::new(WINDOW_ABS_CAP);
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let (old, new) = buf.lock().unwrap().store_window(0, vec![0u8; 4096]);
        pool.reconcile(old, new);
        assert_eq!(pool.charged(), 4096);

        // Poison the buffer mutex from a panicking thread, mirroring a reader that
        // panicked mid-mutation while holding the lock.
        let b2 = Arc::clone(&buf);
        let _ = std::thread::spawn(move || {
            let _g = b2.lock().unwrap();
            panic!("poison the read-ahead buffer");
        })
        .join();
        assert!(buf.is_poisoned());

        // Recovery resets the buffer to empty and uncharges its bytes instead of
        // panicking; poison is cleared so normal locking resumes.
        assert_eq!(lock_buf_or_clear(&buf, &pool).len(), 0);
        assert!(!buf.is_poisoned(), "poison cleared after recovery");
        assert_eq!(pool.charged(), 0, "cleared bytes uncharged from the budget");
    }

    /// A file is closed on the thread that takes the kernel's requests, so a panic there
    /// would end the mount.
    #[test]
    fn releasing_a_poisoned_buffer_uncharges_it() {
        let pool = ReadAheadPool::new(WINDOW_ABS_CAP);
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(1, Arc::clone(&buf));
        let (old, new) = buf.lock().unwrap().store_window(0, vec![0u8; 4096]);
        pool.reconcile(old, new);

        let b2 = Arc::clone(&buf);
        let _ = std::thread::spawn(move || {
            let _g = b2.lock().unwrap();
            panic!("poison the read-ahead buffer");
        })
        .join();
        assert!(buf.is_poisoned());

        pool.deregister(1);
        assert_eq!(pool.charged(), 0, "uncharged once, and only once");
        assert!(pool.streams.lock().unwrap().is_empty());
    }

    #[test]
    fn permitted_window_grants_up_to_budget_then_clamps() {
        let pool = ReadAheadPool::new(4 * 1024 * 1024);
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(1, Arc::clone(&buf));
        // Grow from 0 → 1 MiB: permitted fully, then charge the actual delta.
        assert_eq!(pool.permitted_window(1, 0, 1024 * 1024), 1024 * 1024);
        pool.reconcile(0, 1024 * 1024);
        // charged is now 1 MiB; the per-stream cap is budget/4 = 1 MiB, so a
        // request for 8 MiB is first capped to 1 MiB (== old_len) → no growth.
        assert_eq!(
            pool.permitted_window(1, 1024 * 1024, 8 * 1024 * 1024),
            1024 * 1024
        );
    }
}

#[cfg(test)]
mod eviction_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Build a buffer holding exactly `bytes` real backing bytes and register it
    /// with the pool, charging the pool for those bytes (mirrors what a real miss
    /// does via permitted_window + reconcile). `bytes` must be >= WINDOW_FLOOR for
    /// the stored window to equal `bytes`.
    fn register_filled(pool: &ReadAheadPool, key: usize, bytes: usize) -> Arc<Mutex<ReadAhead>> {
        let arc = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let data = vec![7u8; bytes * 2];
        let mut dst = vec![0u8; bytes];
        let (old, new) = arc
            .lock()
            .unwrap()
            .read_into(&mut dst, 0, (bytes * 2) as u64, |b, _| {
                b.copy_from_slice(&data[..b.len()]);
                Ok(())
            })
            .unwrap();
        pool.register(key, Arc::clone(&arc));
        pool.reconcile(old, new);
        arc
    }

    #[test]
    fn poisoned_registry_keeps_its_streams_and_goes_on() {
        let pool = Arc::new(ReadAheadPool::new(1024 * 1024));
        let poison = || {
            let p2 = Arc::clone(&pool);
            let _ = std::thread::spawn(move || {
                let _g = p2.streams.lock().unwrap();
                panic!("poison the stream registry");
            })
            .join();
            assert!(pool.streams.is_poisoned());
        };
        let cold = register_filled(&pool, 1, 4096);

        poison();
        let warm = register_filled(&pool, 2, 4096);
        assert!(!pool.streams.is_poisoned(), "poison cleared after recovery");

        poison();
        let held = cold.lock().unwrap().len();
        assert_eq!(pool.evict_one_coldest(2), Some(held));
        assert_eq!(cold.lock().unwrap().len(), 0, "the first stream was kept");

        poison();
        pool.deregister(2);
        assert_eq!(warm.lock().unwrap().len(), 0);
        assert_eq!(pool.charged(), 0);
    }

    #[test]
    fn permitted_window_evicts_coldest_other_stream_under_pressure() {
        // Budget 4 MiB, per-stream cap 1 MiB. Fill the budget with four 1 MiB
        // streams (registered keys 1..4, so key 1 is coldest), then a fifth stream
        // wants to grow → must evict the coldest (key 1).
        let pool = ReadAheadPool::new(4 * 1024 * 1024);
        let mib = 1024 * 1024usize;
        let cold = register_filled(&pool, 1, mib);
        register_filled(&pool, 2, mib);
        register_filled(&pool, 3, mib);
        register_filled(&pool, 4, mib);
        // Budget is now full (4 x 1 MiB). A fresh hot stream wants 1 MiB.
        let hot = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(5, Arc::clone(&hot));
        let granted = pool.permitted_window(5, 0, pool.per_stream_cap());
        assert_eq!(granted, mib as u64, "eviction frees room for the full cap");
        assert_eq!(cold.lock().unwrap().len(), 0, "coldest stream was evicted");
    }

    /// A stream that holds nothing has nothing to give, so the next one is asked.
    #[test]
    fn eviction_passes_over_a_stream_that_holds_nothing() {
        let pool = ReadAheadPool::new(4 * 1024 * 1024);
        let mib = 1024 * 1024usize;
        pool.register(
            1,
            Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap()))),
        );
        let holds = register_filled(&pool, 2, mib);
        assert_eq!(pool.evict_one_coldest(3), Some(mib as u64));
        assert_eq!(holds.lock().unwrap().len(), 0);
        assert_eq!(pool.charged(), 0);
        assert_eq!(pool.evict_one_coldest(3), None, "both are empty now");
    }

    #[test]
    fn locked_victim_is_skipped_not_blocked() {
        let pool = ReadAheadPool::new(4 * 1024 * 1024);
        let mib = 1024 * 1024;
        let victim = register_filled(&pool, 1, mib);
        register_filled(&pool, 2, mib);
        register_filled(&pool, 3, mib);
        register_filled(&pool, 4, mib);
        // Hold the coldest victim's lock: eviction must skip it (try_lock), not hang.
        let _held = victim.lock().unwrap();
        let hot = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(5, Arc::clone(&hot));
        // Returns promptly: evicts the next-coldest unlocked victim instead.
        let granted = pool.permitted_window(5, 0, pool.per_stream_cap());
        assert!(granted > 0 && granted <= pool.per_stream_cap());
    }

    #[cfg(test)]
    mod backing_reader_tests {
        use super::*;
        use std::io::Write;
        use std::os::unix::fs::FileExt;
        use std::sync::{Arc, Mutex};

        #[expect(clippy::cast_possible_truncation)]
        fn temp_file(len: usize) -> (tempfile::TempDir, std::fs::File, Vec<u8>) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("backing.bin");
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            std::fs::File::create(&path)
                .unwrap()
                .write_all(&data)
                .unwrap();
            let f = std::fs::File::open(&path).unwrap();
            (dir, f, data)
        }

        /// The ring holds the window that is read and all that are fetched ahead of it.
        #[test]
        fn a_planned_read_makes_room_for_its_window_and_those_ahead() {
            let (_d, file, data) = temp_file(1024 * 1024);
            let pool = ReadAheadPool::new(64 * 1024 * 1024);
            let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
            pool.register(1, Arc::clone(&buf));
            let epoch = std::sync::atomic::AtomicU64::new(0);
            let br = BackingReader::new(&file, &buf, &pool, 1, data.len() as u64, &epoch)
                .with_prefetch_planning();
            br.read_exact_at(&mut vec![0u8; 4096], 0).unwrap();
            let (_, window) = br.prefetch_plan();
            assert_eq!(prefetch_depth(pool.per_stream_cap(), window), 4);
            assert_eq!(buf.lock().unwrap().max_windows, 5);
        }

        #[test]
        fn sequential_reads_collapse_to_one_pread_per_window() {
            let (_d, file, data) = temp_file(4 * 1024 * 1024);
            let pool = ReadAheadPool::new(64 * 1024 * 1024);
            let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
            pool.register(1, Arc::clone(&buf));
            let backing_len = data.len() as u64;
            let epoch = std::sync::atomic::AtomicU64::new(0);
            let br = BackingReader::new(&file, &buf, &pool, 1, backing_len, &epoch);
            let mut out = vec![0u8; 64 * 1024];
            #[expect(clippy::cast_possible_truncation)]
            for chunk in 0..16u64 {
                br.read_exact_at(&mut out, chunk * 64 * 1024).unwrap();
                assert_eq!(out, data[(chunk * 64 * 1024) as usize..][..64 * 1024]);
            }
            assert!(
                br.fills() < 16,
                "read-ahead must collapse preads, got {}",
                br.fills()
            );
        }

        #[test]
        fn bytes_match_direct_pread_for_random_access() {
            let (_d, file, data) = temp_file(2 * 1024 * 1024);
            let pool = ReadAheadPool::new(64 * 1024 * 1024);
            let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
            pool.register(1, Arc::clone(&buf));
            let epoch = std::sync::atomic::AtomicU64::new(0);
            let br = BackingReader::new(&file, &buf, &pool, 1, data.len() as u64, &epoch);
            for &(off, len) in &[
                (0u64, 100usize),
                (1_000_000, 4096),
                (5000, 700),
                (2_097_000, 152),
            ] {
                let mut a = vec![0u8; len];
                br.read_exact_at(&mut a, off).unwrap();
                let mut b = vec![0u8; len];
                file.read_exact_at(&mut b, off).unwrap();
                assert_eq!(a, b, "read-ahead byte mismatch at {off}+{len}");
            }
        }

        /// #670: the appending read serves exactly the bytes the slice read does,
        /// with read-ahead on and off, after whatever `out` already held.
        #[test]
        fn read_append_matches_the_file_with_and_without_read_ahead() {
            let (_d, file, data) = temp_file(2 * 1024 * 1024);
            for budget in [64 * 1024 * 1024, 0] {
                let pool = ReadAheadPool::new(budget);
                let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
                pool.register(1, Arc::clone(&buf));
                let epoch = std::sync::atomic::AtomicU64::new(0);
                let br = BackingReader::new(&file, &buf, &pool, 1, data.len() as u64, &epoch);
                for &(off, len) in &[
                    (0u64, 100usize),
                    (1_000_000, 4096),
                    (5000, 700),
                    (2_097_000, 152),
                ] {
                    let mut out = b"prefix".to_vec();
                    br.read_append(&mut out, len, off).unwrap();
                    #[expect(clippy::cast_possible_truncation)]
                    let o = off as usize;
                    assert_eq!(&out[..6], b"prefix", "budget {budget}: existing bytes kept");
                    assert_eq!(out[6..], data[o..o + len], "budget {budget}: {off}+{len}");
                }
            }
        }
    }
}

#[cfg(test)]
mod pread_append_tests {
    use super::pread_append;
    use std::io::Write;

    fn file_holding(bytes: &[u8]) -> (tempfile::NamedTempFile, std::fs::File) {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(bytes).unwrap();
        let file = std::fs::File::open(tmp.path()).unwrap();
        (tmp, file)
    }

    #[test]
    fn appends_exactly_the_requested_bytes_after_existing_contents() {
        let (_tmp, file) = file_holding(b"0123456789");
        let mut out = b"ab".to_vec();
        pread_append(&file, &mut out, 4, 3).unwrap();
        assert_eq!(out, b"ab3456");
        pread_append(&file, &mut out, 0, 9).unwrap();
        assert_eq!(out, b"ab3456", "a zero-length append changes nothing");
    }

    /// A `pread` may return fewer bytes than asked — a network filesystem's can —
    /// and the next one has to resume at the offset just past them, or the
    /// append splices the wrong bytes in.
    #[test]
    fn short_reads_resume_where_the_last_one_ended() {
        let (_tmp, file) = file_holding(b"0123456789abcdef");
        super::PREAD_CAP.with(|cap| cap.set(3));
        let mut out = b"ab".to_vec();
        let result = pread_append(&file, &mut out, 10, 2);
        super::PREAD_CAP.with(|cap| cap.set(usize::MAX));
        result.unwrap();
        assert_eq!(out, b"ab23456789ab");
    }

    /// A read that runs out of file part-way must not leave the bytes it did get
    /// behind: callers splice `out`, and a half-filled segment is wrong bytes.
    #[test]
    fn a_read_past_the_end_fails_and_leaves_out_as_it_was() {
        let (_tmp, file) = file_holding(b"0123456789");
        let mut out = b"ab".to_vec();
        let err = pread_append(&file, &mut out, 8, 6).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(out, b"ab");
    }

    #[test]
    fn a_failing_read_reports_its_error_and_leaves_out_as_it_was() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let write_only = std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.path())
            .unwrap();
        let mut out = b"ab".to_vec();
        let err = pread_append(&write_only, &mut out, 4, 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        assert_eq!(out, b"ab");
    }
}

#[cfg(test)]
mod ring_tests {
    use super::*;

    #[test]
    fn default_ring_holds_one_window_like_phase1() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        let data = (0..2 * 1024 * 1024u64)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<u8>>();
        let blen = data.len() as u64;
        let mut dst = vec![0u8; 4096];
        ra.read_into(&mut dst, 0, blen, |b, o| {
            #[expect(clippy::cast_possible_truncation)]
            let o = o as usize;
            b.copy_from_slice(&data[o..][..b.len()]);
            Ok(())
        })
        .unwrap();
        ra.read_into(&mut dst, 1_000_000, blen, |b, o| {
            #[expect(clippy::cast_possible_truncation)]
            let o = o as usize;
            b.copy_from_slice(&data[o..][..b.len()]);
            Ok(())
        })
        .unwrap();
        assert!(
            !ra.covers(0, 4096),
            "single-window ring evicts the old window"
        );
        assert!(ra.covers(1_000_000, 4096));
    }

    #[test]
    fn ring_of_two_keeps_current_and_prefetched_window() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_max_windows(2);
        ra.store_window(1024 * 1024, vec![9u8; 512 * 1024]);
        let mut dst = vec![0u8; 4096];
        ra.read_into(&mut dst, 0, 4 * 1024 * 1024, |b, _| {
            b.fill(1u8);
            Ok(())
        })
        .unwrap();
        assert!(ra.covers(0, 4096), "current window present");
        assert!(
            ra.covers(1024 * 1024, 4096),
            "prefetched window NOT clobbered"
        );
    }

    /// Regression for the `cap / cap == 1` tautology: depth must track the live
    /// adaptive window, fanning out when the window is small and collapsing to 1
    /// as it grows to `cap` — and the in-flight prefetch (`depth * window`) must
    /// stay within one per-stream budget share.
    #[test]
    fn prefetch_depth_tracks_window_and_bounds_inflight() {
        let cap = 8 * 1024 * 1024;
        // Fresh / just-seeked: floor-sized window → fan out (16 → clamp 4),
        // NOT 1 (which the old cap/cap formula always produced).
        assert_eq!(prefetch_depth(cap, WINDOW_FLOOR), 4);
        assert_eq!(prefetch_depth(cap, 2 * 1024 * 1024), 4);
        assert_eq!(prefetch_depth(cap, 4 * 1024 * 1024), 2);
        // Window grown to the cap → a single next-window suffices.
        assert_eq!(prefetch_depth(cap, cap), 1);
        // Degenerate inputs never panic or return 0.
        assert_eq!(prefetch_depth(cap, 0), 4);
        assert_eq!(prefetch_depth(cap, cap * 2), 1);
        // In-flight bytes stay within one budget share across the growth curve.
        for w in [WINDOW_FLOOR, 1 << 20, 2 << 20, 4 << 20, cap] {
            assert!(prefetch_depth(cap, w) * w <= cap, "overshoot at window {w}");
        }
    }

    /// A sequential stream must not re-request windows it already dispatched:
    /// after the initial fan-out, each subsequent read enqueues only the newly
    /// exposed tail (no overlapping preads).
    #[test]
    fn plan_prefetch_dedups_sequential_dispatch() {
        let win = WINDOW_FLOOR;
        let cap = 8 * 1024 * 1024;
        let depth = prefetch_depth(cap, win); // 4
        let blen = 100 * 1024 * 1024;
        // First read ends at `win`; fan out `depth` windows ahead.
        let (s1, w1) = plan_prefetch(0, win, win, depth, blen);
        assert_eq!(s1, vec![win, 2 * win, 3 * win, 4 * win]);
        assert_eq!(w1, 5 * win);
        // Reader advanced ~half a window. The already-requested windows are
        // skipped — only the single newly-exposed window is enqueued.
        let start2 = win + win / 2;
        let (s2, w2) = plan_prefetch(w1, start2, win, depth, blen);
        assert_eq!(s2, vec![5 * win], "must not re-dispatch buffered windows");
        assert_eq!(w2, 6 * win);
    }

    /// Regression (#671): a dispatch stops at the first window boundary at or
    /// past the horizon, so the watermark normally ends up BEYOND it. The old
    /// reset condition read that overshoot as a seek and re-dispatched the whole
    /// horizon from the reader's position on the next read, so a stream whose
    /// adaptive window had outgrown the read size re-read the file several times
    /// over. Drives a sequential reader end to end and asserts each window is
    /// dispatched at most once.
    #[test]
    fn plan_prefetch_overshoot_is_not_a_seek() {
        let win = 1024 * 1024;
        let cap = WINDOW_ABS_CAP;
        let depth = prefetch_depth(cap, win);
        let blen = 64 * 1024 * 1024;
        let read = 256 * 1024; // the FUSE read size: smaller than the window
        let mut upto = 0;
        let mut seen = std::collections::HashMap::new();
        let mut off = read;
        while off < blen {
            let (starts, w) = plan_prefetch(upto, off, win, depth, blen);
            upto = w;
            for s in starts {
                *seen.entry(s).or_insert(0u32) += 1;
            }
            off += read;
        }
        let repeats: Vec<_> = seen.iter().filter(|&(_, &n)| n > 1).collect();
        assert!(
            repeats.is_empty(),
            "sequential dispatch must not re-request windows: {repeats:?}"
        );
        let dispatched = seen.len() as u64 * win;
        assert!(
            dispatched <= blen + depth * win,
            "dispatched {dispatched} bytes for a {blen}-byte file"
        );
    }

    #[test]
    fn plan_prefetch_seek_resets_watermark() {
        let win = WINDOW_FLOOR;
        let depth = 4;
        let blen = 100 * 1024 * 1024;
        let (_s, w) = plan_prefetch(0, 10 * win, win, depth, blen);
        // Seek backward, well before the watermark: dispatch restarts at `start`.
        let (s2, w2) = plan_prefetch(w, 2 * win, win, depth, blen);
        assert_eq!(s2.first(), Some(&(2 * win)));
        assert_eq!(w2, 6 * win);
    }

    #[test]
    fn plan_prefetch_clamps_to_backing_len() {
        let win = WINDOW_FLOOR;
        let blen = 3 * win + 100;
        let (s, w) = plan_prefetch(0, win, win, 4, blen);
        assert!(s.iter().all(|&x| x < blen), "no job starts past EOF");
        assert!(w <= blen, "watermark clamped to EOF");
    }

    /// Regression (#671): with the ring saturated by Phase-2 prefetch, a
    /// sequential reader must keep hitting the window it is *inside*. The ring
    /// trim used to fall back to index 0 — the lowest start, i.e. the window
    /// serving the frontier — whenever nothing was fully consumed yet, so every
    /// completed prefetch evicted the reader's own window. The reader then
    /// missed, refilled synchronously at the (still doubling) window size, and
    /// read ~63x the bytes the client asked for.
    ///
    /// Drives the real `ReadAhead` with the real `prefetch_depth` /
    /// `plan_prefetch` / `set_max_windows` bookkeeping that `BackingReader` and
    /// `serve_backing` perform, storing each planned window synchronously in
    /// place of the worker threads. Asserts the *fill count over the whole
    /// drive loop*, which is what the bug moved; asserting the victim index of
    /// one `insert_window` call would not have caught it.
    #[test]
    fn saturated_ring_keeps_the_window_the_reader_is_reading() {
        let cap = WINDOW_ABS_CAP;
        let backing_len = 256 * 1024 * 1024;
        let read_len = 128 * 1024usize;
        let reads = 400u32;

        let mut ra = ReadAhead::new(cap);
        let mut dst = vec![0u8; read_len];
        let mut fills = 0u64;
        let mut sync_bytes = 0u64;
        let mut prefetched_upto = 0u64;
        let mut off = 0u64;

        for _ in 0..reads {
            ra.read_into(&mut dst, off, backing_len, |b, _| {
                fills += 1;
                sync_bytes += b.len() as u64;
                b.fill(7);
                Ok(())
            })
            .unwrap();
            // Mirrors BackingReader::read_exact_at's prefetch-planning tail.
            let window = ra.window();
            let depth = prefetch_depth(cap, window);
            ra.set_max_windows(usize::try_from(depth).unwrap() + 1);
            let (starts, upto) = plan_prefetch(
                prefetched_upto,
                ra.next_expected(),
                window,
                depth,
                backing_len,
            );
            prefetched_upto = upto;
            for s in starts {
                let want = window.min(backing_len - s);
                #[expect(clippy::cast_possible_truncation)]
                ra.store_window(s, vec![0u8; want as usize]);
            }
            off += read_len as u64;
        }

        let asked = u64::from(reads) * read_len as u64;
        assert!(
            fills <= 8,
            "sequential reads must be served from the ring, not refilled: \
             {fills} foreground fills over {reads} reads"
        );
        assert!(
            sync_bytes <= asked,
            "foreground read amplification: {sync_bytes} bytes synchronously \
             read for {asked} bytes asked"
        );
    }

    #[test]
    fn len_sums_all_windows_and_clear_drops_all() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_max_windows(3);
        ra.store_window(0, vec![0u8; 100]);
        ra.store_window(1000, vec![0u8; 200]);
        assert_eq!(ra.len(), 300);
        assert_eq!(ra.clear(), 300);
        assert_eq!(ra.len(), 0);
    }
}

#[cfg(test)]
mod prefetch_store_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn store_with_stale_epoch_is_discarded() {
        let pool = ReadAheadPool::new(64 * 1024 * 1024);
        let ra = Arc::new(Mutex::new(ReadAhead::new(WINDOW_ABS_CAP)));
        let epoch = AtomicU64::new(0);
        epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        assert!(!try_store_prefetch(&pool, &ra, &epoch, 0, 0, vec![1, 2, 3]));
        assert_eq!(ra.lock().unwrap().len(), 0);
    }

    #[test]
    fn store_with_current_epoch_is_accepted_and_charges_budget() {
        let pool = ReadAheadPool::new(64 * 1024 * 1024);
        let ra = Arc::new(Mutex::new(ReadAhead::new(WINDOW_ABS_CAP)));
        ra.lock().unwrap().set_max_windows(2);
        let epoch = AtomicU64::new(5);
        assert!(try_store_prefetch(
            &pool,
            &ra,
            &epoch,
            5,
            1000,
            vec![0u8; 4096]
        ));
        assert!(ra.lock().unwrap().covers(1000, 4096));
        // The stored window is charged against the global budget.
        assert_eq!(pool.charged(), 4096);
    }

    #[test]
    fn pool_reports_its_budget() {
        assert_eq!(ReadAheadPool::new(64 * 1024).budget(), 64 * 1024);
        assert_eq!(ReadAheadPool::new(0).budget(), 0);
        assert_eq!(ReadAheadPool::new(0).charged(), 0);
    }

    /// Regression: a prefetched window must charge the budget so that the
    /// subsequent uncharge on eviction/release cannot drive `charged` negative
    /// (an underflow that silently disabled read-ahead process-wide).
    #[test]
    #[expect(clippy::cast_possible_truncation)]
    fn prefetch_charge_survives_release_without_underflow() {
        let pool = ReadAheadPool::new(2 * 1024 * 1024); // per-stream cap 512K
        let cap = pool.per_stream_cap();
        let buf = Arc::new(Mutex::new(ReadAhead::new(cap)));
        buf.lock().unwrap().set_max_windows(2);
        pool.register(1, Arc::clone(&buf));
        // Sync read fills + charges one cap-sized window at offset 0.
        let mut dst = vec![0u8; cap as usize];
        let (o, n) = buf
            .lock()
            .unwrap()
            .read_into(&mut dst, 0, 8 * 1024 * 1024, |b, _| {
                b.fill(1);
                Ok(())
            })
            .unwrap();
        pool.reconcile(o, n);
        // Prefetch a second cap-sized window — now charged via try_store_prefetch.
        let epoch = Epoch::new(0);
        assert!(try_store_prefetch(
            &pool,
            &buf,
            &epoch,
            0,
            cap,
            vec![2u8; cap as usize]
        ));
        assert_eq!(pool.charged(), 2 * cap);
        pool.deregister(1);
        assert_eq!(pool.charged(), 0, "release must not underflow");
        // A fresh stream still gets its full grant — read-ahead is not disabled.
        let hot = Arc::new(Mutex::new(ReadAhead::new(cap)));
        pool.register(2, Arc::clone(&hot));
        assert_eq!(pool.permitted_window(2, 0, cap), cap);
    }

    /// Under budget pressure, prefetch declines (no free room) rather than
    /// evicting a live stream or overshooting the budget.
    #[test]
    fn prefetch_declines_when_budget_full() {
        let pool = ReadAheadPool::new(1024 * 1024);
        assert!(pool.has_room_for(512 * 1024));
        pool.reconcile(0, 1024 * 1024); // fill the budget
        assert!(!pool.has_room_for(1));
    }
}

#[cfg(test)]
mod prefetch_worker_tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[test]
    fn prefetch_fills_next_window_for_a_sequential_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.bin");
        let data: Vec<u8> = (0u64..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());

        let pool = Arc::new(ReadAheadPool::new(64 * 1024 * 1024));
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf));

        PrefetchWorkers::run_job(PrefetchJob {
            ctx: Arc::new(PrefetchContext {
                file: Arc::clone(&file),
                buf: Arc::clone(&buf),
                pool: Arc::clone(&pool),
                epoch: Arc::clone(&epoch),
                dispatched_epoch: 0,
                len: 1024 * 1024,
                backing_len: data.len() as u64,
            }),
            start: 1024 * 1024,
        });
        let mut out = vec![0u8; 4096];
        let mut ra = buf.lock().unwrap();
        let mut fills = 0;
        ra.read_into(&mut out, 1024 * 1024, data.len() as u64, |_, _| {
            fills += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(fills, 0, "prefetched window should serve without a pread");
        assert_eq!(out, data[1024 * 1024..1024 * 1024 + 4096]);
    }

    /// #670 reaches the worker too: its window, like the foreground's, is
    /// moved into the cache and so cannot be a reused scratch buffer, and it
    /// reads into a fresh one's spare capacity through `pread_append` rather
    /// than over zeroes. `PREAD_CAP` reaches only that read, so short reads
    /// must still assemble the right window, and reads that come back empty
    /// must store none.
    #[test]
    fn prefetch_job_reads_its_window_into_spare_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.bin");
        let data: Vec<u8> = (0u64..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());
        let job = |pool: &Arc<ReadAheadPool>, buf: &Arc<Mutex<ReadAhead>>| PrefetchJob {
            ctx: Arc::new(PrefetchContext {
                file: Arc::clone(&file),
                buf: Arc::clone(buf),
                pool: Arc::clone(pool),
                epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                dispatched_epoch: 0,
                len: 1024 * 1024,
                backing_len: data.len() as u64,
            }),
            start: 1024 * 1024,
        };
        let fresh = || {
            let pool = Arc::new(ReadAheadPool::new(64 * 1024 * 1024));
            let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
            pool.register(1, Arc::clone(&buf));
            (pool, buf)
        };

        let (pool, buf) = fresh();
        super::PREAD_CAP.with(|cap| cap.set(0));
        PrefetchWorkers::run_job(job(&pool, &buf));
        super::PREAD_CAP.with(|cap| cap.set(usize::MAX));
        assert_eq!(pool.charged(), 0, "an empty read stores no window");
        assert_eq!(buf.lock().unwrap().len(), 0);

        let (pool, buf) = fresh();
        super::PREAD_CAP.with(|cap| cap.set(4096 - 7));
        PrefetchWorkers::run_job(job(&pool, &buf));
        super::PREAD_CAP.with(|cap| cap.set(usize::MAX));
        assert_eq!(
            pool.charged(),
            1024 * 1024,
            "short reads resume into one window"
        );
        let mut out = vec![0u8; 1024 * 1024];
        let mut fills = 0;
        buf.lock()
            .unwrap()
            .read_into(&mut out, 1024 * 1024, data.len() as u64, |_, _| {
                fills += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(fills, 0, "the window serves without a pread");
        assert_eq!(out, data[1024 * 1024..2 * 1024 * 1024]);
    }

    /// A job whose target buffer lock is already poisoned must not panic the
    /// worker thread (which would silently drain the pool). `run_job` recovers
    /// the poison via `lock_buf_or_clear` and still stores the window.
    #[test]
    fn run_job_recovers_a_poisoned_buffer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.bin");
        let data: Vec<u8> = (0u64..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());

        let pool = Arc::new(ReadAheadPool::new(64 * 1024 * 1024));
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf));

        let b2 = Arc::clone(&buf);
        let _ = std::thread::spawn(move || {
            let _g = b2.lock().unwrap();
            panic!("poison the read-ahead buffer");
        })
        .join();
        assert!(buf.is_poisoned());

        // Previously `buf.lock().unwrap()` in `try_store_prefetch` would panic here.
        PrefetchWorkers::run_job(PrefetchJob {
            ctx: Arc::new(PrefetchContext {
                file: Arc::clone(&file),
                buf: Arc::clone(&buf),
                pool: Arc::clone(&pool),
                epoch: Arc::clone(&epoch),
                dispatched_epoch: 0,
                len: 1024 * 1024,
                backing_len: data.len() as u64,
            }),
            start: 1024 * 1024,
        });
        assert!(!buf.is_poisoned(), "poison cleared by the recovering lock");
        assert!(pool.charged() > 0, "window stored after recovery");
    }

    /// `drain` is a barrier, not a hint: while a job is still outstanding it
    /// must report the pool busy rather than idle. A helper thread holds the
    /// buffer lock the worker needs to store its window, so the job stays
    /// outstanding for a fixed window rather than for however long a read
    /// happens to take. The helper releases on its own timer, so a `drain` that
    /// wrongly keeps waiting still finishes the test instead of deadlocking.
    #[test]
    fn drain_reports_busy_until_the_pool_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.bin");
        let data = vec![7u8; 1024 * 1024];
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());

        let pool = Arc::new(ReadAheadPool::new(64 * 1024 * 1024));
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf));

        let workers = PrefetchWorkers::new(1);
        // An idle pool is idle immediately, whatever the timeout.
        assert!(workers.drain(std::time::Duration::ZERO), "idle pool");

        // Hold the buffer the job must store into, from a thread that releases
        // on its own timer; `rx` makes sure the lock is held before the job is
        // even queued.
        let (tx, rx) = std::sync::mpsc::channel();
        let gate_buf = Arc::clone(&buf);
        let gate = std::thread::spawn(move || {
            let held = gate_buf.lock().unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(500));
            drop(held);
        });
        rx.recv().unwrap();

        workers.request(PrefetchJob {
            ctx: Arc::new(PrefetchContext {
                file: Arc::clone(&file),
                buf: Arc::clone(&buf),
                pool: Arc::clone(&pool),
                epoch: Arc::clone(&epoch),
                dispatched_epoch: 0,
                len: data.len() as u64,
                backing_len: data.len() as u64,
            }),
            start: 0,
        });
        assert!(
            !workers.drain(std::time::Duration::ZERO),
            "a pool with an outstanding job is not idle"
        );
        gate.join().unwrap();
        assert!(
            workers.drain(std::time::Duration::from_secs(30)),
            "pool must go idle once the job finishes"
        );
        assert!(pool.charged() > 0, "the drained job stored its window");
    }

    /// The worker-pool path the single-stream test skips: a job pushed through
    /// `request` must reach one of the recv-ing worker threads and run, storing
    /// the window. Guards the crossbeam hand-off (#430).
    #[test]
    fn dispatched_job_reaches_a_worker_and_fills_the_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.bin");
        let data: Vec<u8> = (0u64..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());

        let pool = Arc::new(ReadAheadPool::new(64 * 1024 * 1024));
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf));

        let workers = PrefetchWorkers::new(2);
        workers.request(PrefetchJob {
            ctx: Arc::new(PrefetchContext {
                file: Arc::clone(&file),
                buf: Arc::clone(&buf),
                pool: Arc::clone(&pool),
                epoch: Arc::clone(&epoch),
                dispatched_epoch: 0,
                len: 1024 * 1024,
                backing_len: data.len() as u64,
            }),
            start: 1024 * 1024,
        });

        // Hand-off is asynchronous; `drain` is the barrier. Bounded so a broken
        // hand-off fails fast rather than hanging.
        assert!(
            workers.drain(std::time::Duration::from_secs(5)),
            "pool never went idle"
        );
        assert!(pool.charged() > 0, "dispatched job never reached a worker");

        let mut out = vec![0u8; 4096];
        let mut ra = buf.lock().unwrap();
        let mut fills = 0;
        ra.read_into(&mut out, 1024 * 1024, data.len() as u64, |_, _| {
            fills += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fills, 0,
            "worker-prefetched window should serve without a pread"
        );
        assert_eq!(out, data[1024 * 1024..1024 * 1024 + 4096]);
    }
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;

    #[test]
    fn concurrent_reads_same_handle_match_oracle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.bin");
        #[expect(clippy::cast_sign_loss)]
        let data: Vec<u8> = (0..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());

        let pool = Arc::new(ReadAheadPool::new(64 * 1024 * 1024));
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf));

        let backing_len = data.len() as u64;
        let num_threads: u64 = 8;
        let reads_per_thread = 200;

        std::thread::scope(|s| {
            for tid in 0..num_threads {
                let file = Arc::clone(&file);
                let buf = Arc::clone(&buf);
                let pool = Arc::clone(&pool);
                let epoch = Arc::clone(&epoch);
                s.spawn(move || {
                    let br = BackingReader::new(&file, &buf, &pool, 1, backing_len, &epoch);
                    let mut rng_state: u64 = tid * 7919;
                    for _ in 0..reads_per_thread {
                        rng_state = rng_state
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1);
                        let off = rng_state % (backing_len.saturating_sub(4096).max(1));
                        #[expect(clippy::cast_possible_truncation)]
                        let len = 4096usize.min((backing_len - off) as usize);
                        let mut got = vec![0u8; len];
                        br.read_exact_at(&mut got, off).unwrap();
                        let mut expected = vec![0u8; len];
                        file.read_exact_at(&mut expected, off).unwrap();
                        assert_eq!(
                            got, expected,
                            "mismatch at off={off} len={len} from thread {tid}"
                        );
                    }
                });
            }
        });
    }

    /// Stress the Phase-2 surface single-stream tests miss: worker-side
    /// `run_job` (store + budget `reconcile`) racing reads, while a second
    /// contended stream forces cross-buffer `try_lock` eviction — all hammering
    /// the shared `charged` budget. Asserts byte-correctness; run under TSan for
    /// race detection.
    #[test]
    #[expect(clippy::cast_possible_truncation)]
    fn workers_and_eviction_race_reads_without_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("race.bin");
        let data: Vec<u8> = (0u64..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());
        let backing_len = data.len() as u64;

        // Small budget: the worker's has_room_for gate bites and stream 2's
        // misses must evict stream 1 to make room.
        let pool = Arc::new(ReadAheadPool::new(2 * 1024 * 1024));
        let window = pool.per_stream_cap();
        let buf1 = Arc::new(Mutex::new(ReadAhead::new(window)));
        buf1.lock().unwrap().set_max_windows(4);
        let buf2 = Arc::new(Mutex::new(ReadAhead::new(window)));
        let epoch1 = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let epoch2 = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf1));
        pool.register(2, Arc::clone(&buf2));

        std::thread::scope(|s| {
            // Stream 1: one sequential reader (epoch stays stable, so the
            // prefetched windows actually store + reconcile).
            {
                let (file, buf1, pool, epoch1, data) = (&file, &buf1, &pool, &epoch1, &data);
                s.spawn(move || {
                    let br = BackingReader::new(file, buf1, pool, 1, backing_len, epoch1);
                    let mut off = 0u64;
                    while off < backing_len {
                        let len = (64 * 1024).min((backing_len - off) as usize);
                        let mut got = vec![0u8; len];
                        br.read_exact_at(&mut got, off).unwrap();
                        assert_eq!(got, data[off as usize..off as usize + len]);
                        off += len as u64;
                    }
                });
            }
            // Two prefetchers driving real `run_job` (store + reconcile) for
            // stream 1, concurrent with its reader.
            for _ in 0..2 {
                let (file, buf1, pool, epoch1) = (&file, &buf1, &pool, &epoch1);
                s.spawn(move || {
                    for _ in 0..4 {
                        let mut start = 0u64;
                        while start < backing_len {
                            let ctx = Arc::new(PrefetchContext {
                                file: Arc::clone(file),
                                buf: Arc::clone(buf1),
                                pool: Arc::clone(pool),
                                epoch: Arc::clone(epoch1),
                                dispatched_epoch: epoch1.load(std::sync::atomic::Ordering::Acquire),
                                len: window,
                                backing_len,
                            });
                            PrefetchWorkers::run_job(PrefetchJob { ctx, start });
                            start += window;
                        }
                    }
                });
            }
            // Stream 2: random-offset readers → misses → permitted_window →
            // cross-buffer eviction of stream 1 (try_lock), churning `charged`.
            for tid in 0..4u64 {
                let (file, buf2, pool, epoch2, data) = (&file, &buf2, &pool, &epoch2, &data);
                s.spawn(move || {
                    let br = BackingReader::new(file, buf2, pool, 2, backing_len, epoch2);
                    let mut rng: u64 = tid * 7919 + 1;
                    for _ in 0..300 {
                        rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        let off = rng % backing_len.saturating_sub(4096).max(1);
                        let len = 4096usize.min((backing_len - off) as usize);
                        let mut got = vec![0u8; len];
                        br.read_exact_at(&mut got, off).unwrap();
                        assert_eq!(got, data[off as usize..off as usize + len]);
                    }
                });
            }
        });
    }

    /// Regression for the deregister deadlock: `deregister` takes `streams` then
    /// the buffer mutex, while a read holds the buffer mutex then blocking-locks
    /// `streams` via `permitted_window` → eviction. Racing them on the same key
    /// would deadlock if `deregister` held `streams` across the buffer lock.
    /// Asserts bytes stay correct and the run completes; the tsan job's
    /// deadlock detector flags a regression even without an actual hang.
    #[test]
    #[expect(clippy::cast_possible_truncation)]
    fn deregister_races_reads_without_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dereg.bin");
        let data: Vec<u8> = (0u64..2 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let file = Arc::new(std::fs::File::open(&path).unwrap());
        let backing_len = data.len() as u64;

        // Small budget so reads miss and run permitted_window → eviction, which
        // blocking-locks `streams` while the read holds the buffer mutex.
        let pool = Arc::new(ReadAheadPool::new(1024 * 1024));
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        pool.register(1, Arc::clone(&buf));
        // A second registered stream gives eviction a candidate to walk.
        let buf2 = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(2, Arc::clone(&buf2));

        std::thread::scope(|s| {
            for tid in 0..4u64 {
                let (file, buf, pool, epoch, data) = (&file, &buf, &pool, &epoch, &data);
                s.spawn(move || {
                    let br = BackingReader::new(file, buf, pool, 1, backing_len, epoch);
                    let mut rng = tid * 7919 + 1;
                    for _ in 0..300 {
                        rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        let off = rng % backing_len.saturating_sub(4096).max(1);
                        let len = 4096usize.min((backing_len - off) as usize);
                        let mut got = vec![0u8; len];
                        br.read_exact_at(&mut got, off).unwrap();
                        assert_eq!(got, data[off as usize..off as usize + len]);
                    }
                });
            }
            // Churn registration of the SAME key the readers use — the path that
            // takes `streams` and then the buffer mutex.
            {
                let (pool, buf) = (&pool, &buf);
                s.spawn(move || {
                    for _ in 0..2000 {
                        pool.deregister(1);
                        pool.register(1, Arc::clone(buf));
                    }
                });
            }
        });
    }

    /// Regression for the eviction/deregister budget leak (#536): `evict_one_coldest`
    /// clears a victim buffer and drops its lock BEFORE re-checking the registry to
    /// decide whether to uncharge. A `deregister` landing in that window removes the
    /// stream, then reads the already-cleared buffer's `len() == 0` and uncharges
    /// nothing — so the freed bytes are uncharged by neither side and leak from
    /// `charged` permanently. Each cycle here charges then uncharges N bytes, so
    /// absent the race `charged` returns to 0; a single leaked race never recovers.
    #[test]
    #[expect(clippy::cast_possible_truncation)]
    fn eviction_racing_deregister_does_not_leak_charged() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        const N: u64 = 64 * 1024;
        let pool = Arc::new(ReadAheadPool::new(8 * 1024 * 1024));
        let victim_key = 2usize;
        let stop = Arc::new(AtomicBool::new(false));
        let cycles = Arc::new(AtomicU64::new(0));

        std::thread::scope(|s| {
            // Churn: install a buffer holding N charged bytes under `victim_key`,
            // then deregister it. Charge-then-uncharge nets 0 absent a racing evict.
            {
                let (pool, stop, cycles) = (&pool, &stop, &cycles);
                s.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
                        buf.lock().unwrap().store_window(0, vec![0u8; N as usize]);
                        pool.reconcile(0, N);
                        pool.register(victim_key, Arc::clone(&buf));
                        pool.deregister(victim_key);
                        cycles.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            // Two evictors hammering the victim, racing the churn's deregister.
            for _ in 0..2 {
                let (pool, stop, cycles) = (&pool, &stop, &cycles);
                s.spawn(move || {
                    while cycles.load(Ordering::Relaxed) < 200_000 {
                        pool.evict_one_coldest(1);
                    }
                    stop.store(true, Ordering::Relaxed);
                });
            }
        });

        // The victim is deregistered at the end of every cycle, so nothing is
        // registered now and `charged` must be exactly 0.
        assert_eq!(
            pool.charged(),
            0,
            "eviction racing deregister leaked charged budget"
        );
    }
}

/// Focused unit tests that pin the read-ahead pool/buffer arithmetic and
/// accounting against the mutation gate (#255): each asserts an EXACT observable
/// (charged bytes, grant size, window size, fill/epoch counts) rather than a
/// loose range, so an operator/return mutation flips the assertion.
#[cfg(test)]
mod mutation_guard_tests {
    use super::*;
    use std::sync::atomic::Ordering as AO;
    use std::sync::{Arc, Mutex};

    #[expect(clippy::unnecessary_wraps)]
    fn fillb(b: &mut [u8], _o: u64) -> io::Result<()> {
        b.fill(7);
        Ok(())
    }

    #[expect(clippy::cast_possible_truncation)]
    fn bk_temp(len: usize) -> (tempfile::TempDir, std::fs::File) {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bk.bin");
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        (dir, std::fs::File::open(&path).unwrap())
    }

    #[test]
    fn next_expected_equals_consumed_tail() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        let mut dst = vec![0u8; 4096];
        ra.read_into(&mut dst, 1000, 8 << 20, fillb).unwrap();
        assert_eq!(ra.next_expected(), 1000 + 4096); // miss path: off + len
        let mut d2 = vec![0u8; 100];
        ra.read_into(&mut d2, 5096, 8 << 20, fillb).unwrap();
        assert_eq!(ra.next_expected(), 5096 + 100); // hit path: off + len
    }

    #[test]
    fn window_doubles_on_sequential_miss_and_floors_on_seek() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        let blen = 16 << 20;
        #[expect(clippy::cast_possible_truncation)]
        let mut dst = vec![0u8; WINDOW_FLOOR as usize];
        ra.read_into(&mut dst, 0, blen, fillb).unwrap();
        assert_eq!(ra.window(), WINDOW_FLOOR); // first miss
        ra.read_into(&mut dst, WINDOW_FLOOR, blen, fillb).unwrap();
        assert_eq!(ra.window(), WINDOW_FLOOR * 2); // sequential miss doubles
        ra.read_into(&mut dst, 12 << 20, blen, fillb).unwrap();
        assert_eq!(ra.window(), WINDOW_FLOOR); // seek resets to floor
    }

    #[test]
    fn set_cap_clamps_window_down_only() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_cap(WINDOW_FLOOR / 2);
        assert_eq!(ra.window(), WINDOW_FLOOR / 2); // window > cap → clamped
        ra.set_cap(WINDOW_ABS_CAP);
        assert_eq!(ra.window(), WINDOW_FLOOR / 2); // window < cap → untouched
    }

    #[test]
    fn reconcile_charges_growth_and_uncharges_shrink() {
        let pool = ReadAheadPool::new(64 << 20);
        pool.reconcile(0, 1000);
        assert_eq!(pool.charged(), 1000);
        pool.reconcile(1000, 250); // shrink must uncharge by old-new
        assert_eq!(pool.charged(), 250);
        pool.reconcile(250, 250); // equal: no change
        assert_eq!(pool.charged(), 250);
    }

    #[test]
    fn has_room_for_zero_need_is_false_when_disabled() {
        assert!(!ReadAheadPool::new(0).has_room_for(0)); // budget==0 guard
        let p = ReadAheadPool::new(1 << 20);
        p.reconcile(0, 1 << 20);
        assert!(!p.has_room_for(1));
    }

    #[test]
    fn permitted_window_need_is_relative_to_old_len() {
        // budget 2 MiB → cap 512K. Charge all but one cap (nothing registered, so
        // nothing is evictable), leaving room == cap. A stream at old_len = cap/4
        // asks for cap: need = cap − cap/4 = 384K ≤ room → full grant. If `need`
        // were `cap + cap/4` (640K > room) it would fall through to the clamp and
        // return old_len + room (640K) instead.
        let pool = ReadAheadPool::new(2 << 20);
        let cap = pool.per_stream_cap();
        pool.reconcile(0, (2 << 20) - cap); // room == cap
        assert_eq!(pool.permitted_window(2, cap / 4, cap), cap);
    }

    #[test]
    fn permitted_window_clamps_to_room_when_nothing_evictable() {
        // budget 2 MiB → cap 512K. Charge to leave room == 256K. A stream at
        // old_len = 128K asks for cap: need = 384K > room, nothing evictable, so
        // the grant clamps to old_len + room = 384K. `old_len − room` underflows.
        let pool = ReadAheadPool::new(2 << 20);
        let cap = pool.per_stream_cap();
        pool.reconcile(0, (2 << 20) - 256 * 1024); // room == 256K
        assert_eq!(
            pool.permitted_window(2, 128 * 1024, cap),
            128 * 1024 + 256 * 1024
        );
    }

    #[test]
    #[expect(clippy::cast_possible_truncation)]
    fn touch_keeps_a_stream_off_the_eviction_block() {
        let pool = ReadAheadPool::new(2 << 20); // cap 512K, holds 4 streams
        let cap = pool.per_stream_cap();
        let mk = |key: usize| {
            let arc = Arc::new(Mutex::new(ReadAhead::new(cap)));
            let mut d = vec![0u8; cap as usize];
            let (o, n) = arc
                .lock()
                .unwrap()
                .read_into(&mut d, 0, cap * 4, fillb)
                .unwrap();
            pool.register(key, Arc::clone(&arc));
            pool.reconcile(o, n);
            arc
        };
        let s1 = mk(1);
        let s2 = mk(2);
        let _s3 = mk(3);
        let _s4 = mk(4); // budget full (4×cap)
        pool.touch(1); // stream 1 now most-recent → stream 2 is coldest
        let hot = Arc::new(Mutex::new(ReadAhead::new(cap)));
        pool.register(5, Arc::clone(&hot));
        pool.permitted_window(5, 0, cap); // must evict the coldest OTHER (stream 2)
        assert_eq!(s2.lock().unwrap().len(), 0, "coldest stream evicted");
        assert!(s1.lock().unwrap().len() > 0, "touched stream survives");
    }

    #[test]
    fn fills_count_is_exact() {
        let (_d, file) = bk_temp(256 * 1024);
        let mut d = vec![0u8; 4096];
        // Disabled pool: every read is one physical fill.
        let pool0 = ReadAheadPool::new(0);
        let buf0 = Arc::new(Mutex::new(ReadAhead::new(0)));
        let ep0 = std::sync::atomic::AtomicU64::new(0);
        let br0 = BackingReader::new(&file, &buf0, &pool0, 0, 256 * 1024, &ep0);
        br0.read_exact_at(&mut d, 0).unwrap();
        br0.read_exact_at(&mut d, 100_000).unwrap();
        assert_eq!(br0.fills(), 2);
        // Enabled pool: a cold read is one amplified fill; the next sequential
        // read hits the window and adds no fill.
        let pool = ReadAheadPool::new(64 << 20);
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(1, Arc::clone(&buf));
        let ep = std::sync::atomic::AtomicU64::new(0);
        let br = BackingReader::new(&file, &buf, &pool, 1, 256 * 1024, &ep);
        br.read_exact_at(&mut d, 0).unwrap();
        assert_eq!(br.fills(), 1);
        br.read_exact_at(&mut d, 4096).unwrap();
        assert_eq!(br.fills(), 1);
    }

    #[test]
    fn epoch_bumps_on_seek_not_on_sequential() {
        let (_d, file) = bk_temp(1 << 20);
        let pool = ReadAheadPool::new(64 << 20);
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(1, Arc::clone(&buf));
        let ep = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let br = BackingReader::new(&file, &buf, &pool, 1, 1 << 20, &ep);
        let mut d = vec![0u8; 4096];
        br.read_exact_at(&mut d, 0).unwrap(); // first read: a "seek" off MAX
        let base = ep.load(AO::Relaxed);
        br.read_exact_at(&mut d, 4096).unwrap(); // sequential hit
        assert_eq!(ep.load(AO::Relaxed), base, "sequential must not bump epoch");
        br.read_exact_at(&mut d, 900_000).unwrap(); // genuine seek (miss, off != next)
        assert_eq!(ep.load(AO::Relaxed), base + 1, "seek bumps epoch");
    }

    #[test]
    fn ring_trim_evicts_window_fully_behind_the_reader() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_max_windows(2);
        ra.store_window(0, vec![0u8; 1000]); // [0, 1000)
        ra.store_window(1000, vec![0u8; 1000]); // [1000, 2000)
        // Advance the reader to 2000 so both windows are fully behind it.
        let mut dst = vec![0u8; 10];
        ra.read_into(&mut dst, 1990, 1 << 20, fillb).unwrap(); // hit → next_expected = 2000
        // A third window forces a trim: the victim is the fully-behind window with
        // the smallest start ([0,1000)) — NOT the just-stored ahead window. The
        // `<=` filter (`start+len <= frontier`) selects which windows are behind.
        ra.store_window(2000, vec![0u8; 1000]); // [2000, 3000)
        assert!(!ra.covers(0, 10), "fully-behind window evicted");
        assert!(ra.covers(1000, 10), "nearer behind window kept");
        assert!(ra.covers(2000, 10), "just-stored ahead window kept");
    }

    /// A window starting exactly AT the frontier is the next thing the reader
    /// needs, not speculation: the victim search must exclude it (`start >
    /// frontier`, not `>=`). Here it is also the highest-start window, which is
    /// where the two differ — otherwise a window further ahead absorbs the
    /// eviction and both behave alike.
    #[test]
    fn ring_trim_keeps_the_window_starting_at_the_frontier() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_max_windows(2);
        ra.store_window(0, vec![0u8; 1500]); // [0, 1500)
        let mut dst = vec![0u8; 10];
        ra.read_into(&mut dst, 990, 1 << 20, fillb).unwrap(); // hit → frontier 1000
        ra.store_window(1000, vec![0u8; 1000]); // [1000, 2000), starts at the frontier
        // Trim to one: neither window is fully consumed, and none starts ahead of
        // the frontier, so the shortest-reaching one goes and the reader keeps
        // the bytes it is about to ask for.
        ra.set_max_windows(1);
        ra.store_window(1000, vec![0u8; 1000]);
        assert!(
            ra.covers(1900, 10),
            "the window the reader is about to enter must survive"
        );
    }

    /// The degenerate eviction case: a refill after a backward seek can leave
    /// overlapping windows that ALL contain the read frontier, so neither
    /// "fully consumed" nor "not the window the reader is in" picks a victim.
    /// The window reaching furthest forward is the one worth keeping.
    #[test]
    fn ring_trim_keeps_the_furthest_reaching_window_when_all_cover_the_reader() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_max_windows(3);
        ra.store_window(0, vec![0u8; 4000]); // [0, 4000)
        ra.store_window(1000, vec![0u8; 1000]); // [1000, 2000) — shortest reach
        ra.store_window(1200, vec![0u8; 2000]); // [1200, 3200)
        let mut dst = vec![0u8; 10];
        ra.read_into(&mut dst, 1490, 1 << 20, fillb).unwrap(); // hit → frontier 1500
        // Every window contains 1500. Trimming to one must leave [0, 4000): it
        // covers the most of what the reader has yet to read.
        ra.set_max_windows(1);
        ra.store_window(0, vec![0u8; 4000]);
        assert_eq!(ra.len(), 4000, "exactly one window survives");
        assert!(ra.covers(3990, 10), "the furthest-reaching window is kept");
    }

    #[test]
    fn plan_prefetch_no_jobs_when_watermark_at_horizon() {
        // Watermark already at the horizon (start + depth*window): nothing new to
        // dispatch. The `s > horizon` reset guard must NOT fire at s == horizon
        // (`>=` would reset to start and re-queue the whole horizon).
        let win = WINDOW_FLOOR;
        let depth = 4;
        let start = 10 * win;
        let horizon = start + depth * win;
        let (starts, upto) = plan_prefetch(horizon, start, win, depth, 100 << 20);
        assert!(starts.is_empty(), "caught up to horizon → no jobs");
        assert_eq!(upto, horizon);
    }

    #[test]
    fn plan_prefetch_window_zero_leaves_watermark_unchanged() {
        // window == 0 short-circuits via the `||` early-out, returning the
        // watermark UNCHANGED. With `&&` it would fall through and return `start`.
        let (starts, upto) = plan_prefetch(500, 1000, 0, 4, 1 << 20);
        assert!(starts.is_empty());
        assert_eq!(upto, 500);
    }

    #[test]
    fn cached_len_replaces_same_start_window() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.store_window(100, vec![0u8; 1000]);
        assert_eq!(ra.len(), 1000);
        // Re-storing at the same start must subtract the old window's bytes and
        // add the new ones — not sum them, scale either, or leave the count
        // stale. A single window of 2500 bytes remains.
        ra.store_window(100, vec![0u8; 2500]);
        assert_eq!(ra.len(), 2500);
    }

    #[test]
    fn cached_len_drops_evicted_window_bytes() {
        let mut ra = ReadAhead::new(WINDOW_ABS_CAP);
        ra.set_max_windows(2);
        ra.store_window(0, vec![0u8; 1000]);
        ra.store_window(1000, vec![0u8; 1000]);
        assert_eq!(ra.len(), 2000);
        let mut dst = vec![0u8; 10];
        ra.read_into(&mut dst, 1990, 1 << 20, fillb).unwrap(); // hit → next_expected = 2000
        // The third window trims one fully-behind window; len() must drop exactly
        // the evicted window's bytes (3000 stored − 1000 evicted == 2000).
        ra.store_window(2000, vec![0u8; 1000]);
        assert_eq!(ra.len(), 2000);
    }

    #[test]
    fn prefetch_plan_reports_captured_frontier_and_window() {
        let (_d, file) = bk_temp(256 * 1024);
        let pool = ReadAheadPool::new(64 << 20);
        let buf = Arc::new(Mutex::new(ReadAhead::new(pool.per_stream_cap())));
        pool.register(1, Arc::clone(&buf));
        let ep = std::sync::atomic::AtomicU64::new(0);
        let br =
            BackingReader::new(&file, &buf, &pool, 1, 256 * 1024, &ep).with_prefetch_planning();
        let mut d = vec![0u8; 4096];
        br.read_exact_at(&mut d, 0).unwrap();
        // The read above captured the post-read frontier (off + len) and the
        // first-miss window (the floor); `prefetch_plan` must return those exact
        // values, not a constant placeholder.
        assert_eq!(br.prefetch_plan(), (4096, WINDOW_FLOOR));
    }
}
