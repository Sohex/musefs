//! Per-request Ogg audio serving via backwards-scan and algebraic CRC patching.
//! Replaces the eager whole-region `build_index` with a stateless strategy:
//! `find_page_start` locates the containing page via a ~65 KB backwards read;
//! `serve_ogg_window` patches headers algebraically and serves payload slices
//! via exact positioned reads — no in-memory index, no first-read scan cost.

use std::os::unix::fs::FileExt;

use musefs_format::ogg::{PageCrcs, patch_page_header_algebraic, verify_page_crc};

use musefs_db::convert::usize_from;

use crate::error::Result;

/// A one-entry memo of the most-recently-served page: `(page offset within the
/// audio region, page total length, patched header bytes)`. Lives on the resolved
/// file so consecutive reads (a) reuse the patched header for the page straddling a
/// chunk boundary, and (b) short-circuit `find_page_start` — skipping its backward
/// scan AND the full-page entry CRC guard — when the next request lands inside this
/// already-located page. Trusting it does not weaken the determinism guarantee: the
/// page descended from a CRC-validated entry within the same resolved file, whose
/// backing bytes are immutable for its life (a content change rebuilds the file and
/// yields a fresh, empty memo). Bounded to a single ~282-byte header.
///
/// A read that ended in bytes that are no page leaves an entry of length zero: where
/// the next is to look for a page from.
pub type LastPageMemo = std::sync::Mutex<Option<(u64, u64, Vec<u8>)>>;

/// Maximum Ogg page size in bytes: 27 fixed header + 255 seg-table + 255×255 payload.
const MAX_OGG_PAGE_BYTES: u64 = 65_307;
/// Maximum Ogg page header size: 27 fixed + 255 seg-table.
const MAX_OGG_HEADER_BYTES: usize = 282;
/// How much of a page [`opens_page`] judges: the capture, the version and the flags.
const PAGE_OPENING_BYTES: usize = 6;
/// How far past a page's start it can reach, with the opening of the one after it.
const PAGE_REACH: u64 = 65_313;

/// Positioned read that records serve-path pread metrics (count + bytes).
/// Counts on the attempt, like `on_open` — a failed read is still a round-trip.
fn read_counted(f: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    crate::metrics::on_pread(buf.len() as u64);
    f.read_exact_at(buf, offset)
}

/// A stretch of the file, for judging whatever in it may be the start of a page.
///
/// Audio can hold bytes that pass for the opening of a page, a crafted file one every
/// six bytes, and a healthy one that many too. So that they need not be rationed, none
/// of them costs a read or a CRC of its own (#619, #812): a window is read once and its
/// CRCs worked out once, and a search moves on by a page's length at least before it
/// reads another.
struct Pages<'a> {
    backing: &'a std::fs::File,
    audio_end: u64,
    /// The pages that start in here are held whole, with what follows them.
    starts: std::ops::Range<u64>,
    /// The file from `starts.start`, as far as it goes.
    bytes: Vec<u8>,
    crcs: Option<PageCrcs>,
}

impl<'a> Pages<'a> {
    fn new(backing: &'a std::fs::File, audio_end: u64) -> Self {
        Self {
            backing,
            audio_end,
            starts: 0..0,
            bytes: Vec::new(),
            crcs: None,
        }
    }

    /// Hold every page that starts in `starts`.
    fn hold(&mut self, starts: std::ops::Range<u64>) -> Result<()> {
        // A page may run past the audio, which shows that the bounds are wrong. In a file
        // that has lost some of the audio, one cut short would pass for damage.
        let file_end = self.backing.metadata()?.len();
        if file_end < self.audio_end {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        let end = file_end.min(starts.end.saturating_add(PAGE_REACH));
        self.crcs = None;
        self.bytes.resize(usize_from(end - starts.start), 0);
        read_counted(self.backing, &mut self.bytes, starts.start)?;
        self.starts = starts;
        Ok(())
    }

    /// Where in `bytes` the page at `start` is, or would be.
    fn index(&mut self, start: u64) -> Result<usize> {
        if self.starts.contains(&start) {
            return Ok(usize_from(start - self.starts.start));
        }
        self.hold(start..start.saturating_add(MAX_OGG_PAGE_BYTES))?;
        Ok(0)
    }

    /// [`opens_page`], of what is at `start`.
    fn open_at(&mut self, start: u64) -> Result<bool> {
        let at = self.index(start)?;
        Ok(self.bytes.get(at..).is_some_and(opens_page))
    }

    /// Is there a whole page at `start`, with a valid CRC?
    fn crc_ok(&mut self, start: u64) -> Result<bool> {
        let at = self.index(start)?;
        let crcs = self.crcs.get_or_insert_with(|| PageCrcs::new(&self.bytes));
        Ok(crcs.page_ok(&self.bytes, at))
    }

    /// Where the page at `start` ends, if there is one with a valid CRC.
    fn valid_page_end(&mut self, start: u64) -> Result<Option<u64>> {
        if !self.crc_ok(start)? {
            return Ok(None);
        }
        let at = self.index(start)?;
        Ok(page_lengths(&self.bytes[at..])
            .map(|(header_len, payload_len)| start + (header_len + payload_len) as u64))
    }

    /// Does the page at `start` end at another, or at the end of the audio? One that
    /// does is served as a page though its CRC is wrong, and every search must reckon
    /// with that, or what is served would depend on where a read starts.
    ///
    /// One limit is accepted. A page that lost exactly as many bytes as the pages after
    /// it are long ends well too, as does one whose end falls on bytes in a later page's
    /// payload that pass for the opening of one, and a walk that comes through it serves
    /// those as its payload, where a read starting in one finds it by its CRC. Only the
    /// CRC of every page walked would tell, which would read each in full however little
    /// is asked for.
    fn ends_well(&mut self, start: u64) -> Result<bool> {
        let at = self.index(start)?;
        let audio = usize_from(self.audio_end - self.starts.start).min(self.bytes.len());
        let audio = &self.bytes[..audio];
        let Some((header_len, payload_len)) = audio.get(at..).and_then(page_lengths) else {
            return Ok(false);
        };
        let end = at + header_len + payload_len;
        Ok(audio
            .get(end..)
            .is_some_and(|after| after.is_empty() || opens_page(after)))
    }
}

/// Find the absolute file offset of the Ogg page whose region contains or
/// immediately precedes `abs_target` within `[audio_offset, audio_offset + ?)`.
///
/// Special case: `abs_target == audio_offset` returns `audio_offset` immediately
/// (the first audio page always starts there, validated at scan time).
///
/// Where no valid page starts within a page's length before `abs_target`, the page
/// is the one at `audio_offset` if that is in reach. If not, but some damaged page in
/// reach [ends well](Pages::ends_well), the walk may have come through it, and nothing
/// proves that it did: this errors `Malformed` rather than guess. `None` when there is
/// none of those either, as in a long tag appended to the file.
///
/// General case: reads the window `[max(audio_offset, abs_target−65307), abs_target]`,
/// with what a capture at its end needs, in one `pread`, and takes the last page in it
/// with a valid CRC that is not inside another. The page `abs_target` is in starts in
/// the window, and what else is in there is in the pages before it or in its own
/// payload: a coincidental `OggS`, whose CRC is wrong, or even a whole page, which only
/// the page around it shows to be audio. That one may start before the window, so where
/// there is a doubt the pages are followed from a page's length further back. So a read
/// of an undamaged stream serves the same bytes wherever it starts. Two things are
/// beyond telling: a whole page inside a damaged page, which is taken for a page, and
/// pages inside one another's payloads whose CRCs were made to match bytes of the page
/// after, two or more in a row. No encoder or accident comes to that.
///
/// This per-seek cost — one bounded backward `pread` (≤ `MAX_OGG_PAGE_BYTES`) plus
/// a byte scan and a full-page CRC — is paid only on non-sequential reads;
/// sequential playback rides the memo fast path below. It is accepted as-is (#437)
/// rather than reintroducing the page index this stateless design deliberately
/// removed. The last candidate is nearly always the page. If it is not, or may be inside
/// another, one more `pread` of three pages' length settles them all, however many there are (see [`Pages`]).
///
/// Fast path: if `memo` holds a page whose `[start, start+total_len)` region
/// contains `abs_target`, return that start directly — skipping both the backward
/// scan and the full-page CRC guard. That page was already located within this
/// resolved file (whose backing bytes are immutable for its life), so reusing it is
/// as sound as the forward page-length walk `serve_ogg_window` already trusts.
fn find_page_start(
    pages: &mut Pages,
    audio_offset: u64,
    abs_target: u64,
    memo: Option<&LastPageMemo>,
) -> Result<Option<u64>> {
    // The first audio page always starts at `audio_offset` (validated at scan time),
    // so there is nothing to search. A target just past it, closer than a capture is
    // long, comes to the same answer below (#537).
    if abs_target == audio_offset {
        return Ok(Some(audio_offset));
    }
    if let Some(m) = memo {
        let guard = crate::lock::lock_or_clear(m, "ogg last-page memo");
        if let Some((rel, total_len, _)) = guard.as_ref() {
            // `audio_offset` is DB-derived and semi-trusted, so fail closed on
            // the offset arithmetic rather than wrap/panic (matching the bound
            // serve_ogg_window applies on the same value).
            let start = audio_offset
                .checked_add(*rel)
                .ok_or(musefs_format::FormatError::Malformed)?;
            let end = start
                .checked_add(*total_len)
                .ok_or(musefs_format::FormatError::Malformed)?;
            // At its end too: a read that carries on from the last one walks on from
            // where that stopped, and need not search for it. An empty one is no page.
            if start <= abs_target && abs_target <= end {
                return Ok((*total_len != 0).then_some(start));
            }
        }
    }
    let scan_start = abs_target
        .saturating_sub(MAX_OGG_PAGE_BYTES)
        .max(audio_offset);
    let window_end = pages.audio_end.min(abs_target.saturating_add(4));
    let window_len = usize_from(window_end - scan_start);
    let mut window = vec![0u8; window_len];
    read_counted(pages.backing, &mut window, scan_start)?;

    let candidates: Vec<usize> = (0..window_len)
        .filter(|&i| opens_page(&window[i..]))
        .collect();
    if let Some((&last, before)) = candidates.split_last() {
        let start = scan_start + last as u64;
        // Nearly always the page, and in no other.
        let may_hold_it = |&i: &usize| may_take_in(&window[i..], last - i);
        if page_crc_ok(pages.backing, start)? && !before.iter().any(may_hold_it) {
            return Ok(Some(start));
        }
    }
    // The first page is where it is, damaged or not, and the walk from it is what every
    // other search has to agree with.
    if scan_start == audio_offset {
        return Ok(Some(audio_offset));
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    // Whatever page the first of them may be in starts within a page's length of it.
    let settle_from = scan_start
        .saturating_sub(MAX_OGG_PAGE_BYTES)
        .max(audio_offset);
    pages.hold(settle_from..window_end)?;
    let mut found = None;
    let mut found_end = settle_from;
    let mut damaged = false;
    for start in settle_from..=abs_target {
        if start < found_end || !pages.open_at(start)? {
            continue;
        }
        if let Some(end) = pages.valid_page_end(start)? {
            found = Some(start);
            found_end = end;
        } else {
            damaged |= start >= scan_start && pages.ends_well(start)?;
        }
    }
    match found.filter(|&start| start >= scan_start) {
        None if damaged => Err(musefs_format::FormatError::Malformed.into()),
        found => Ok(found),
    }
}

/// Could a page start with `bytes`? Judged on as much of the header as they hold:
/// a missing byte passes, since a window may end inside a true page's header, and
/// [`page_crc_ok`] reads the whole page and is authoritative.
fn opens_page(bytes: &[u8]) -> bool {
    bytes.starts_with(b"OggS")
        && bytes.get(4).is_none_or(|&version| version == 0)
        && bytes.get(5).is_none_or(|&flags| flags & 0xF8 == 0)
}

/// The first page in `[from, until)`, or `until`: one with a valid CRC, or one that
/// is damaged and still [ends well](Pages::ends_well).
fn next_page_start(pages: &mut Pages, from: u64, until: u64) -> Result<u64> {
    for start in from..until {
        if pages.open_at(start)? && (pages.crc_ok(start)? || pages.ends_well(start)?) {
            return Ok(start);
        }
    }
    Ok(until)
}

/// Does what follows a page's declared end, at `end`, agree that it ends there:
/// another page? The caller has ruled out the end of the audio.
fn page_ends_at(backing: &std::fs::File, end: u64, audio_end: u64) -> Result<bool> {
    let mut capture = [0u8; PAGE_OPENING_BYTES];
    let capture = &mut capture[..usize_from(audio_end - end).min(PAGE_OPENING_BYTES)];
    read_counted(backing, capture, end)?;
    Ok(opens_page(capture))
}

/// How many bytes of the next page's capture a payload read up to `read_end` can
/// bring with it: none unless it reaches `page_end`, nor past the audio.
fn capture_after(read_end: u64, page_end: u64, audio_length: u64) -> usize {
    if read_end == page_end {
        usize_from(audio_length - page_end).min(PAGE_OPENING_BYTES)
    } else {
        0
    }
}

/// The header and payload lengths of the page `header` opens, or `None` when it
/// does not open one or does not hold its whole header.
fn page_lengths(header: &[u8]) -> Option<(usize, usize)> {
    let header_len = 27 + *header.get(26)? as usize;
    let segments = header.get(27..header_len)?;
    let payload_len = segments.iter().map(|&b| b as usize).sum();
    opens_page(header).then_some((header_len, payload_len))
}

/// Could the page `header` opens take in what is `distance` past its start? One whose
/// header is cut short could.
fn may_take_in(header: &[u8], distance: usize) -> bool {
    page_lengths(header).is_none_or(|(header_len, payload_len)| header_len + payload_len > distance)
}

/// Read the full page at `page_start` and verify its stored CRC. Returns
/// `Ok(false)` (not an error) on a CRC mismatch, a too-short header, or EOF: the
/// candidate is then a false positive.
fn page_crc_ok(backing: &std::fs::File, page_start: u64) -> Result<bool> {
    // Read up to the max header (tolerating a short read at EOF) to learn the
    // page length without a second round trip.
    let mut head = vec![0u8; MAX_OGG_HEADER_BYTES];
    crate::metrics::on_pread(head.len() as u64);
    let n = backing.read_at(&mut head, page_start)?;
    head.truncate(n);
    if head.len() < 27 {
        return Ok(false);
    }
    let seg_count = head[26] as usize;
    let header_len = 27 + seg_count;
    if head.len() < header_len {
        return Ok(false);
    }
    let payload_len: usize = head[27..header_len].iter().map(|&b| b as usize).sum();
    let total = header_len + payload_len;
    let mut page = vec![0u8; total];
    if read_counted(backing, &mut page, page_start).is_err() {
        return Ok(false); // page runs past EOF → not a real page here
    }
    Ok(verify_page_crc(&page).unwrap_or(false))
}

/// Serve bytes `[rstart, rend)` (relative to the audio region start) into `out`.
///
/// Locates the containing page via a backwards scan, then walks pages forward,
/// patching each header algebraically (`patch_page_header_algebraic`) and serving
/// payload slices via exact positioned reads — no full-page I/O and no in-memory
/// page index.
///
/// Bytes that are in no page are served as they are, up to the next page with a
/// valid CRC: a tag appended to the file, a page a truncated download cut short, or
/// damage. A read that starts where only damaged pages are in reach errors, as
/// [`find_page_start`] says; one that carries on from the last does not. Players skip them in the original and find the same bytes here. Pages
/// after them are renumbered as ever. A page whose payload is damaged and that still ends
/// where it says is renumbered with them; it fails its CRC either way, so a decoder
/// discards it.
///
/// Integrity guard: errors (`FormatError::Malformed`) if a valid page overruns
/// `audio_offset + audio_length`, which means the stored bounds are wrong.
///
/// Second guard: a valid page whose serial is not `serial` belongs to another logical
/// bitstream, so `seq_delta` — the shift derived from *this* stream's header page
/// count — does not apply to it. Patching it anyway renumbered a chained file's
/// second stream into self-consistent nonsense, CRC and all (#722). Scanning now
/// rejects chained files, but a row written by an older binary (or an external
/// writer) still carries the bad bounds until a rescan, so the serve path fails
/// closed rather than trusting them.
#[allow(clippy::too_many_arguments)] // serve geometry + memo; bundling adds no clarity
pub fn serve_ogg_window(
    backing: &crate::readahead::BackingReader,
    audio_offset: u64,
    audio_length: u64,
    seq_delta: i64,
    serial: u32,
    rstart: u64,
    rend: u64,
    out: &mut Vec<u8>,
    memo: Option<&LastPageMemo>,
) -> Result<()> {
    if rstart >= rend {
        return Ok(());
    }
    // `audio_offset` is DB-derived and semi-trusted (a buggy or hostile store
    // writer can set it arbitrarily), so fail closed on the offset arithmetic
    // rather than wrap (release) or panic (debug) — mirroring read_front's
    // pre-allocation bound on the header path.
    let audio_end = audio_offset
        .checked_add(audio_length)
        .ok_or(musefs_format::FormatError::Malformed)?;
    let abs_rstart = audio_offset
        .checked_add(rstart)
        .ok_or(musefs_format::FormatError::Malformed)?;
    let abs_rend = audio_end.min(audio_offset.saturating_add(rend));
    let mut pages = Pages::new(backing.file(), audio_end);
    let entry = find_page_start(&mut pages, audio_offset, abs_rstart, memo)?;
    let mut pos = entry.unwrap_or(abs_rstart);
    // Set while `pos` is in no page: where to look for the next one. Past `pos` when
    // what is there was refused, so that the walk always advances.
    let mut search_from = entry.is_none().then_some(pos);

    // Reused across pages — refilled per page, never exceeds MAX_OGG_HEADER_BYTES.
    let mut hdr_buf: Vec<u8> = Vec::new();
    // Snapshot the memoized patched header ONCE up front: it can be reused for the
    // single page it was recorded against (the boundary-straddling page a sequential
    // read re-touches). The loop then collects the last page in `last_entry` and
    // writes the memo ONCE after the walk — instead of locking the per-file memo
    // twice per page and cloning the header on every hit (#528).
    let mut carried: Option<(u64, Vec<u8>)> = memo.and_then(|m| {
        crate::lock::lock_or_clear(m, "ogg last-page memo")
            .as_ref()
            .filter(|(_, total_len, _)| *total_len != 0)
            .map(|(rel, _, h)| (*rel, h.clone()))
    });
    let mut last_entry: Option<(u64, u64, Vec<u8>)> = None;
    while pos < abs_rend {
        if let Some(search) = search_from.take() {
            let next = next_page_start(&mut pages, search, abs_rend)?;
            let from = pos.max(abs_rstart);
            backing.read_append(out, usize_from(next.saturating_sub(from)), from)?;
            pos = next;
            // Where the next read is to look from, if this one ends here.
            last_entry = Some((pos - audio_offset, 0, Vec::new()));
            continue;
        }
        let page_rel = pos - audio_offset;
        // One pread for the full header (27 + up to 255 seg-table bytes).
        // Clamped to the declared audio region end.
        let read_len = MAX_OGG_HEADER_BYTES.min(usize_from(audio_end - pos));
        hdr_buf.resize(read_len, 0);
        backing.read_exact_at(&mut hdr_buf, pos)?;
        let page = page_lengths(&hdr_buf).filter(|&(header_len, payload_len)| {
            let serial_here = &hdr_buf[14..18];
            (header_len + payload_len) as u64 <= audio_end - pos
                && serial_here == serial.to_le_bytes()
                // A beginning-of-stream page starts a logical bitstream, and this
                // one began in the header region, so one here starts another —
                // under the same serial, in a chain whose links all share one
                // (concatenated `ffmpeg -fflags +bitexact` output, out of spec but
                // real). The serial cannot show it, and nor can the scan's
                // final-page check, while `seq_delta` is just as wrong for it.
                && hdr_buf[5] & musefs_format::ogg::FLAG_BOS == 0
        });
        let Some((header_len, payload_len)) = page else {
            // A real page that fails those is another stream's, or the bounds cut it
            // short. Anything else is no page.
            if opens_page(&hdr_buf) && pages.crc_ok(pos)? {
                return Err(musefs_format::FormatError::Malformed.into());
            }
            search_from = Some(
                pos.checked_add(1)
                    .ok_or(musefs_format::FormatError::Malformed)?,
            );
            continue;
        };

        // Reuse the snapshotted patched header for the one page it was memoized
        // against (the boundary-straddling page sequential reads re-touch); every
        // other page is freshly patched. The header for a given page_rel is
        // deterministic for the life of the resolved file (immutable backing + fixed
        // seq_delta), so reusing it is always correct.
        let reused = carried.take_if(|(rel, _)| *rel == page_rel);
        let memoized = reused.is_some();
        let patched_hdr = if let Some((_, h)) = reused {
            h
        } else {
            let old_seq = u32::from_le_bytes(hdr_buf[18..22].try_into().unwrap());
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let new_seq = old_seq.wrapping_add(seq_delta as u32);
            patch_page_header_algebraic(&hdr_buf[..header_len], new_seq)?
        };

        // Fail closed on the offset arithmetic (DB-derived bounds are semi-trusted):
        // checked_add rather than wrap/panic, matching the bounds above.
        let header_len_u64 = header_len as u64;
        let payload_len_u64 = payload_len as u64;
        let hdr_end = page_rel
            .checked_add(header_len_u64)
            .ok_or(musefs_format::FormatError::Malformed)?;
        let page_end = hdr_end
            .checked_add(payload_len_u64)
            .ok_or(musefs_format::FormatError::Malformed)?;

        // The memo holds only pages whose end has been seen to be one.
        let mut ends = memoized || page_end == audio_length;
        let out_before = out.len();

        // Header overlap.
        let hs = rstart.max(page_rel);
        let he = rend.min(hdr_end);
        if hs < he {
            let a = usize_from(hs - page_rel);
            let b = usize_from(he - page_rel);
            out.extend_from_slice(&patched_hdr[a..b]);
        }

        // Payload overlap — exactly the bytes requested, no full-page read.
        let ps = rstart.max(hdr_end);
        let pe = rend.min(page_end);
        if ps < pe {
            let within = ps - hdr_end;
            let n = usize_from(pe - ps);
            // The capture that should follow comes along with a payload read to its
            // end, which spares it a read of its own.
            let capture = if ends {
                0
            } else {
                capture_after(pe, page_end, audio_length)
            };
            backing.read_append(out, n + capture, pos + header_len_u64 + within)?;
            if capture != 0 {
                let payload_end = out.len() - capture;
                ends = opens_page(&out[payload_end..]);
                out.truncate(payload_end);
            }
        }
        // A page that lost bytes declares a length reaching into the next page, which
        // would be served as its payload: what follows is then no page, and its CRC
        // is wrong. It is passed over like any other damage.
        if !ends
            && !page_ends_at(backing.file(), audio_offset + page_end, audio_end)?
            && !pages.crc_ok(pos)?
        {
            out.truncate(out_before);
            search_from = Some(
                pos.checked_add(1)
                    .ok_or(musefs_format::FormatError::Malformed)?,
            );
            continue;
        }

        let total_len = header_len_u64
            .checked_add(payload_len_u64)
            .ok_or(musefs_format::FormatError::Malformed)?;
        let next_pos = pos
            .checked_add(total_len)
            .ok_or(musefs_format::FormatError::Malformed)?;

        // The memo entry to write once after the loop (the patched header is moved
        // in, not cloned).
        last_entry = Some((page_rel, total_len, patched_hdr));
        pos = next_pos;
    }

    if let Some((m, e)) = memo.zip(last_entry) {
        *crate::lock::lock_or_clear(m, "ogg last-page memo") = Some(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use musefs_format::ogg::page_test_support::lace_packet_pub;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// The page the search finds; every fixture that expects one has one.
    fn find_page_start(
        backing: &std::fs::File,
        audio_offset: u64,
        abs_target: u64,
        memo: Option<&LastPageMemo>,
    ) -> Result<u64> {
        let mut pages = Pages::new(backing, backing.metadata()?.len());
        super::find_page_start(&mut pages, audio_offset, abs_target, memo)
            .map(|start| start.expect("a page"))
    }

    struct TestBr {
        pool: crate::readahead::ReadAheadPool,
        buf: Arc<Mutex<crate::readahead::ReadAhead>>,
        epoch: std::sync::atomic::AtomicU64,
    }
    impl TestBr {
        fn new() -> Self {
            TestBr {
                pool: crate::readahead::ReadAheadPool::new(0),
                buf: Arc::new(Mutex::new(crate::readahead::ReadAhead::new(0))),
                epoch: std::sync::atomic::AtomicU64::new(0),
            }
        }
        fn reader<'a>(
            &'a self,
            f: &'a std::fs::File,
            len: u64,
        ) -> crate::readahead::BackingReader<'a> {
            crate::readahead::BackingReader::new(f, &self.buf, &self.pool, 0, len, &self.epoch)
        }
    }

    /// CRC-32/Ogg: poly 0x04C11DB7, init 0, no reflection, no xorout. Independent
    /// of musefs-format::ogg::crc (different table, from the `crc` crate).
    const CRC_32_OGG: crc::Algorithm<u32> = crc::Algorithm {
        width: 32,
        poly: 0x04c1_1db7,
        init: 0x0000_0000,
        refin: false,
        refout: false,
        xorout: 0x0000_0000,
        check: 0x0000_0000,
        residue: 0x0000_0000,
    };

    /// Assert `stream` is a clean single Ogg bitstream: the `ogg` crate reassembles
    /// every packet without error (it validates page CRCs), and an independent CRC
    /// (the `crc` crate) matches every page's stored CRC while seq numbers run
    /// 0,1,2,... contiguously.
    fn assert_clean_bitstream(stream: &[u8]) {
        use musefs_format::ogg::parse_page;
        // (a) third-party structural decode (validates CRC during reassembly).
        let mut rdr = ogg::PacketReader::new(std::io::Cursor::new(stream.to_vec()));
        let mut packets = 0usize;
        while rdr.read_packet().expect("ogg decode error").is_some() {
            packets += 1;
        }
        assert!(packets > 0, "no packets decoded");
        // (b) independent per-page CRC + contiguous seq.
        let alg = crc::Crc::<u32>::new(&CRC_32_OGG);
        let mut pos = 0usize;
        let mut expect_seq = 0u32;
        while pos < stream.len() {
            let h = parse_page(stream, pos).unwrap();
            let mut page = stream[pos..pos + h.total_len()].to_vec();
            page[22..26].copy_from_slice(&0u32.to_le_bytes());
            assert_eq!(alg.checksum(&page), h.crc, "page CRC mismatch at {pos}");
            assert_eq!(h.seq, expect_seq, "seq not contiguous at {pos}");
            expect_seq += 1;
            pos += h.total_len();
        }
    }

    /// Materialize the synthesized header region (Inline segments only; these
    /// fixtures embed no art) up to the OggAudio segment, returning
    /// (header_bytes, audio_offset, audio_length, seq_delta, serial).
    fn materialize_header_and_audio_params(
        layout: &musefs_format::RegionLayout,
    ) -> (Vec<u8>, u64, u64, i64, u32) {
        use musefs_format::Segment;
        let mut header = Vec::new();
        let mut params = None;
        for seg in layout.segments() {
            match seg {
                Segment::Inline(b) => header.extend_from_slice(b),
                Segment::OggAudio {
                    offset,
                    len,
                    seq_delta,
                    serial,
                } => {
                    params = Some((*offset, *len, *seq_delta, *serial));
                }
                other => panic!("unexpected segment in no-art header: {other:?}"),
            }
        }
        let (offset, len, delta, serial) = params.expect("OggAudio segment present");
        (header, offset, len, delta, serial)
    }

    /// Build a complete synthetic Ogg file: `header_packets` laced as header pages
    /// (BOS on the first), then `audio_packets` laced as audio pages continuing the
    /// sequence numbers, all sharing `serial`.
    fn build_codec_file(serial: u32, header_packets: &[&[u8]], audio_packets: &[&[u8]]) -> Vec<u8> {
        use musefs_format::ogg::page_test_support::{build_header_pub, lace_packet_pub};
        let (mut bytes, header_pages) = build_header_pub(serial, header_packets);
        let mut seq = header_pages;
        for pkt in audio_packets {
            let (b, used) = lace_packet_pub(serial, seq, false, 1000, pkt);
            bytes.extend_from_slice(&b);
            seq += used;
        }
        bytes
    }

    fn oracle_roundtrip_new(file: &[u8]) {
        use musefs_format::ogg::{locate_audio, read_header, synthesize_layout};
        let scan = locate_audio(file).unwrap();
        let header = read_header(file).unwrap();
        let layout = synthesize_layout(
            &header,
            scan.audio_offset,
            scan.audio_length,
            &[],
            &[],
            &musefs_format::ogg::MapArtSource::default(),
        )
        .unwrap();
        let (hdr_bytes, ao, alen, delta, serial) = materialize_header_and_audio_params(&layout);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(file)
            .unwrap();

        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let mut audio = Vec::new();
        serve_ogg_window(&br, ao, alen, delta, serial, 0, alen, &mut audio, None).unwrap();

        let mut full = hdr_bytes;
        full.extend_from_slice(&audio);
        assert_clean_bitstream(&full);
    }

    #[test]
    fn oracle_new_opus_stream_is_clean() {
        let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".as_slice();
        let tags = b"OpusTags\x06\x00\x00\x00musefs\x00\x00\x00\x00".as_slice();
        let audio0 = vec![0xA1u8; 4000];
        let audio1 = vec![0xA2u8; 80_000];
        let file = build_codec_file(0x1234, &[head, tags], &[&audio0, &audio1]);
        oracle_roundtrip_new(&file);
    }

    #[test]
    fn oracle_new_vorbis_stream_is_clean() {
        // Vorbis I §4.2.1 identification header: magic, version, channels, sample
        // rate, the three bitrates, packed block sizes, framing bit — 30 bytes.
        let id = b"\x01vorbis\x00\x00\x00\x00\x02\x44\xac\x00\x00\x00\x00\x00\x00\x00\xee\x02\x00\x00\x00\x00\x00\xb8\x01".as_slice();
        assert_eq!(id.len(), 30, "a short id header is silently accepted here");
        let comment = b"\x03vorbis\x06\x00\x00\x00musefs\x00\x00\x00\x00\x01".as_slice();
        let setup = b"\x05vorbis-setup-stub".as_slice();
        let audio0 = vec![0xB1u8; 5000];
        let file = build_codec_file(0x2222, &[id, comment, setup], &[&audio0]);
        oracle_roundtrip_new(&file);
    }

    #[test]
    fn oracle_new_oggflac_stream_is_clean() {
        let mut p0 = Vec::new();
        p0.extend_from_slice(b"\x7FFLAC");
        p0.extend_from_slice(&[1, 0]);
        p0.extend_from_slice(&1u16.to_be_bytes());
        p0.extend_from_slice(b"fLaC");
        p0.push(0);
        p0.extend_from_slice(&[0, 0, 34]);
        p0.extend_from_slice(&[0u8; 34]);
        let mut comment = Vec::new();
        comment.push(0x84);
        let vc = b"\x06\x00\x00\x00musefs\x00\x00\x00\x00";
        comment.extend_from_slice(&[0, 0, u8::try_from(vc.len()).unwrap()]);
        comment.extend_from_slice(vc);
        let audio0 = vec![0xC1u8; 6000];
        let file = build_codec_file(0x3333, &[&p0, &comment], &[&audio0]);
        oracle_roundtrip_new(&file);
    }

    // ── helpers for the new serve_ogg_window API ──────────────────────────────

    /// Synthetic fixture: 16-byte prefix, then two packets (300 B at seq 5,
    /// 70 000 B at seq 6 spanning 2 pages). Returns (TempDir, path,
    /// audio_offset=16, audio_length).
    fn new_serve_fixture() -> (tempfile::TempDir, std::path::PathBuf, u64, u64) {
        let (mut audio, _) = lace_packet_pub(0xABCD, 5, false, 100, &vec![1u8; 300]);
        let (b2, _) = lace_packet_pub(0xABCD, 6, false, 200, &vec![2u8; 70_000]);
        audio.extend_from_slice(&b2);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.ogg");
        let mut file = vec![0u8; 16];
        file.extend_from_slice(&audio);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&file)
            .unwrap();
        let audio_length = audio.len() as u64;
        (dir, path, 16, audio_length)
    }

    /// Build the reference served bytes for seq_delta=2 by applying the full-page
    /// oracle (patch_page_header) to every page and concatenating header+payload.
    fn new_reference_region(path: &std::path::Path, ao: u64, alen: u64) -> Vec<u8> {
        use musefs_format::ogg::{parse_page, patch_page_header};
        let backing = std::fs::File::open(path).unwrap();
        let mut full = vec![0u8; usize_from(alen)];
        backing.read_exact_at(&mut full, ao).unwrap();
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < full.len() {
            let h = parse_page(&full, pos).unwrap();
            let new_seq = h.seq.wrapping_add(2);
            let patched = patch_page_header(&full[pos..pos + h.total_len()], new_seq).unwrap();
            out.extend_from_slice(&patched);
            out.extend_from_slice(&full[pos + h.header_len..pos + h.total_len()]);
            pos += h.total_len();
        }
        out
    }

    fn new_serve_range(path: &std::path::Path, ao: u64, alen: u64, a: u64, b: u64) -> Vec<u8> {
        let backing = std::fs::File::open(path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let mut out = Vec::new();
        serve_ogg_window(&br, ao, alen, 2, 0xABCD, a, b, &mut out, None).unwrap();
        out
    }

    // ── find_page_start tests ─────────────────────────────────────────────────

    /// A complete 27-byte fake page header: OggS | ver(1)=0 | htype(1)=0 |
    /// granule(8)=0 | serial(4) | seq(4) | crc(4)=garbage | seg_count(1)=0. It clears
    /// `find_page_start`'s cheap pre-filter (version 0, header_type 0) so every copy
    /// costs a full `page_crc_ok` round trip, then fails the CRC and is rejected.
    const FAKE_PAGE_HEADER: &[u8; 27] =
        b"OggS\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x9a\x9a\x9a\x9a\x11\x22\x33\x44\xde\xad\xbe\xef\x01";

    /// Write `[16 pad bytes][one real Ogg page][`fakes` × `FAKE_PAGE_HEADER`]` and
    /// return `(dir, path, audio_offset, end_of_file)`. Scanning backwards from
    /// end-of-file hits every fake — one CRC validation each — before reaching the
    /// real page start at `audio_offset`.
    fn packed_false_oggs_fixture(
        fakes: usize,
    ) -> (tempfile::TempDir, std::path::PathBuf, u64, u64) {
        let (audio, _) = lace_packet_pub(0xABCD, 5, false, 100, &[0u8; 64]);
        let mut file = vec![0u8; 16];
        file.extend_from_slice(&audio);
        for _ in 0..fakes {
            file.extend_from_slice(FAKE_PAGE_HEADER);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("packed.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&file)
            .unwrap();
        let end = file.len() as u64;
        (dir, path, 16, end)
    }

    #[test]
    fn find_page_start_at_audio_offset_returns_immediately() {
        let (_d, path, ao, _alen) = new_serve_fixture();
        let backing = std::fs::File::open(&path).unwrap();
        // abs_target == audio_offset → special-case, no backward read.
        assert_eq!(find_page_start(&backing, ao, ao, None).unwrap(), ao);
    }

    #[test]
    fn find_page_start_mid_page_returns_page_start() {
        let (_d, path, ao, _alen) = new_serve_fixture();
        let backing = std::fs::File::open(&path).unwrap();
        // Parse the first page header to know its length.
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        // Target 10 bytes into the payload of page 0.
        let target = ao + h.header_len as u64 + 10;
        let found = find_page_start(&backing, ao, target, None).unwrap();
        assert_eq!(
            found, ao,
            "mid-payload target should resolve to page 0's start"
        );
    }

    #[test]
    fn find_page_start_within_first_capture_returns_first_page() {
        let (_d, path, ao, _alen) = new_serve_fixture();
        let backing = std::fs::File::open(&path).unwrap();
        // A cold read (no memo) landing 1–3 bytes into the audio region: the
        // backward-scan window `[ao, target)` is shorter than the 4-byte `OggS`
        // capture, but the first page provably starts at `ao` (#537).
        for delta in 1..4u64 {
            let found = find_page_start(&backing, ao, ao + delta, None).unwrap();
            assert_eq!(
                found, ao,
                "target {delta} bytes into the audio region must resolve to the first page start"
            );
        }
    }

    #[test]
    fn find_page_start_at_page_boundary_returns_the_page_there() {
        let (_d, path, ao, _alen) = new_serve_fixture();
        let backing = std::fs::File::open(&path).unwrap();
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        // Exactly at the boundary between page 0 and page 1: the window takes in the
        // capture there, so the walk need not come through page 0.
        let page1_abs = ao + h.total_len() as u64;
        let found = find_page_start(&backing, ao, page1_abs, None).unwrap();
        assert_eq!(found, page1_abs);
    }

    #[test]
    fn find_page_start_skips_false_oggs_in_payload() {
        // A single real page whose payload embeds a coincidental "OggS" + a plausible
        // (version 0, header_type 0, seg_count 0) header but a garbage CRC field. The
        // backward scan finds this fake first (it is to the right of the real start),
        // must reject it via the CRC guard, and return the real page start.
        let mut payload = vec![0u8; 600];
        let fake = FAKE_PAGE_HEADER;
        payload[100..100 + fake.len()].copy_from_slice(fake);
        let (audio, _) = lace_packet_pub(0xABCD, 5, false, 100, &payload);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake.ogg");
        let mut file = vec![0u8; 16];
        file.extend_from_slice(&audio);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&file)
            .unwrap();
        let ao = 16u64;
        let backing = std::fs::File::open(&path).unwrap();
        // Target near the end of the real page; the fake OggS at payload+100 sits
        // between the real start and the target, so it is the rightmost candidate.
        let abs_target = ao + audio.len() as u64 - 1;
        let found = find_page_start(&backing, ao, abs_target, None).unwrap();
        assert_eq!(
            found, ao,
            "must reject the CRC-invalid fake OggS and return the real start"
        );
    }

    /// Healthy audio may hold as many lookalikes as a crafted file, and the page they
    /// are in is still found (#812).
    #[test]
    fn find_page_start_passes_over_any_number_of_false_oggs() {
        for fakes in [1, 2, 63, 64, 65, 2_000] {
            let (_d, path, ao, target) = packed_false_oggs_fixture(fakes);
            let backing = std::fs::File::open(&path).unwrap();
            let found = find_page_start(&backing, ao, target, None).unwrap();
            assert_eq!(found, ao, "{fakes} false candidates");
        }
    }

    // ── serve_ogg_window tests ────────────────────────────────────────────────

    #[test]
    fn serve_ogg_window_whole_region_matches_reference() {
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        assert_eq!(new_serve_range(&path, ao, alen, 0, alen), want);
    }

    #[test]
    fn serve_ogg_window_header_only_read() {
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        // Parse the first page to get header_len.
        let backing = std::fs::File::open(&path).unwrap();
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        let hlen = h.header_len as u64;
        // First 10 bytes of header.
        assert_eq!(new_serve_range(&path, ao, alen, 0, 10), want[..10]);
        // Exactly the whole header of page 0.
        assert_eq!(
            new_serve_range(&path, ao, alen, 0, hlen),
            want[..usize_from(hlen)]
        );
    }

    #[test]
    fn serve_ogg_window_payload_mid_start() {
        // Serve starting 10 bytes into page 0's payload.
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        let backing = std::fs::File::open(&path).unwrap();
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        let hlen = h.header_len as u64;
        let start = hlen + 10;
        let end = hlen + 60;
        assert_eq!(
            new_serve_range(&path, ao, alen, start, end),
            want[usize_from(start)..usize_from(end)]
        );
    }

    #[test]
    fn serve_ogg_window_spanning_header_and_payload() {
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        let backing = std::fs::File::open(&path).unwrap();
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        let hlen = h.header_len as u64;
        let r = (hlen - 5)..(hlen + 20);
        assert_eq!(
            new_serve_range(&path, ao, alen, r.start, r.end),
            want[usize_from(r.start)..usize_from(r.end)]
        );
    }

    #[test]
    fn serve_ogg_window_crossing_page_boundary() {
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        let backing = std::fs::File::open(&path).unwrap();
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        let p0_end = h.total_len() as u64;
        let r = (p0_end - 30)..(p0_end + 40);
        assert_eq!(
            new_serve_range(&path, ao, alen, r.start, r.end),
            want[usize_from(r.start)..usize_from(r.end)]
        );
    }

    #[test]
    fn serve_ogg_window_empty_and_past_end() {
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        // Empty range.
        assert!(new_serve_range(&path, ao, alen, 100, 100).is_empty());
        // Entirely past end.
        assert!(new_serve_range(&path, ao, alen, alen, alen + 50).is_empty());
        // rend clamped to region end.
        assert_eq!(
            new_serve_range(&path, ao, alen, alen - 25, alen + 1000),
            want[usize_from(alen - 25)..]
        );
    }

    #[test]
    fn serve_ogg_window_errors_on_misaligned_audio_length() {
        // audio_length not on a page boundary triggers the integrity guard: the
        // single page's declared total_len pushes `pos` past audio_end → Malformed.
        // Mirrors the removed build_index consumed != audio_length check.
        let (bytes, _) = lace_packet_pub(0xABCD, 0, false, 0, &vec![7u8; 300]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        let audio_length = bytes.len() as u64 - 5;
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let mut out = Vec::new();
        let r = serve_ogg_window(
            &br,
            0,
            audio_length,
            0,
            0xABCD,
            0,
            audio_length,
            &mut out,
            None,
        );
        assert!(r.is_err(), "misaligned audio_length must error");
    }

    #[test]
    fn serve_ogg_window_rejects_overflowing_audio_offset() {
        // A buggy or hostile DB row can store an `audio_offset` near u64::MAX. The
        // serve path must fail closed (Malformed) on the offset arithmetic rather
        // than wrap (release) or panic (debug), mirroring read_front's
        // pre-allocation bound on the header path.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"OggS")
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);

        // audio_offset + audio_length overflows u64.
        let mut out = Vec::new();
        let r = serve_ogg_window(&br, u64::MAX, 10, 0, 0, 0, 5, &mut out, None);
        assert!(
            r.is_err(),
            "overflowing audio_offset + audio_length must error"
        );

        // audio_offset + rstart overflows u64 (audio_end stays in range).
        let mut out2 = Vec::new();
        let r2 = serve_ogg_window(&br, u64::MAX - 1, 1, 0, 0, 5, 10, &mut out2, None);
        assert!(r2.is_err(), "overflowing audio_offset + rstart must error");
    }

    #[test]
    fn serve_ogg_window_memo_reuse_is_byte_identical() {
        // Serve the whole region in small adjacent chunks (< page size, so chunks
        // straddle page boundaries) reusing ONE memo, the way sequential reads do.
        // The page straddling each boundary is re-touched, hitting the memo. Output
        // must be byte-identical to the no-memo reference, and the memo must fill.
        let (_d, path, ao, alen) = new_serve_fixture();
        let want = new_reference_region(&path, ao, alen);
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let memo: LastPageMemo = std::sync::Mutex::new(None);
        let mut out = Vec::new();
        let mut off = 0u64;
        let chunk = 20_000u64;
        while off < alen {
            let end = (off + chunk).min(alen);
            serve_ogg_window(&br, ao, alen, 2, 0xABCD, off, end, &mut out, Some(&memo)).unwrap();
            off = end;
        }
        assert_eq!(out, want, "memo-served bytes must match the reference");
        assert!(
            memo.lock().unwrap().is_some(),
            "memo should hold the last patched page"
        );
    }

    #[test]
    fn find_page_start_short_circuits_within_memoized_page() {
        let (_d, path, ao, _alen) = new_serve_fixture();
        let backing = std::fs::File::open(&path).unwrap();
        let mut hdr = vec![0u8; MAX_OGG_HEADER_BYTES];
        backing.read_exact_at(&mut hdr, ao).unwrap();
        let h = musefs_format::ogg::parse_page(&hdr, 0).unwrap();
        // Prime the memo with page 0's geometry (header bytes unused by the lookup).
        let memo: LastPageMemo =
            std::sync::Mutex::new(Some((0u64, h.total_len() as u64, Vec::new())));
        // A target inside page 0 short-circuits to page 0's start (no scan/CRC).
        let inside = ao + h.header_len as u64 + 50;
        assert_eq!(
            find_page_start(&backing, ao, inside, Some(&memo)).unwrap(),
            ao
        );
        // A target past page 0 misses the memo and falls through to the scan,
        // returning page 1's start — proving the short-circuit is range-gated.
        let beyond = ao + h.total_len() as u64 + 10;
        assert_eq!(
            find_page_start(&backing, ao, beyond, Some(&memo)).unwrap(),
            ao + h.total_len() as u64
        );
    }

    #[test]
    fn find_page_start_memo_range_boundaries_are_exact() {
        // Backing with NO valid Ogg page → the scan path never finds one, so
        // find_page_start returns a page ONLY when the memo short-circuit fires. That
        // makes the range gate `start <= abs_target < start + total_len` observable
        // at both boundaries (kills the <=/< boundary mutations on that line).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zeros.bin");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&vec![0u8; 80_000])
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let ao = 100u64;
        // Past a page's length from the start, which is itself a page start.
        // start = ao + 70_000; validated range [70_100, 71_100).
        let memo: LastPageMemo = std::sync::Mutex::new(Some((70_000u64, 1000u64, Vec::new())));
        // Strictly inside → short-circuit (kills `<=`->`>` on `start <= abs_target`
        // and `<`->`==` on `abs_target < start+total_len`, both of which would drop
        // to the empty scan here).
        assert_eq!(
            find_page_start(&backing, ao, 70_500, Some(&memo)).unwrap(),
            70_100
        );
        // One byte below the end → still inside.
        assert_eq!(
            find_page_start(&backing, ao, 71_099, Some(&memo)).unwrap(),
            70_100
        );
        // At the end, where a sequential read carries on, → still its page. One byte
        // further → scan → none.
        let found = |target, memo| {
            super::find_page_start(&mut Pages::new(&backing, 80_000), ao, target, memo).unwrap()
        };
        assert_eq!(found(71_100, Some(&memo)), Some(70_100));
        assert_eq!(found(71_101, Some(&memo)), None);
        // Without the memo, not even an inside target has one.
        assert_eq!(found(70_500, None), None);
    }

    #[test]
    fn find_page_start_rejects_valid_crc_page_with_bad_header_type() {
        // `parse_page` (hence `page_crc_ok`) does NOT check header_type, so a page
        // with a high header_type bit set but a correctly recomputed CRC would pass
        // the CRC guard. Only the cheap-filter's `header_type & 0xF8 == 0` test
        // rejects it — so the `&&` joining the version and header_type checks is
        // load-bearing. The backward scan must skip this bad page and return the
        // real first page; an `&&`->`||` would instead accept the bad page.
        let (mut real, _) = lace_packet_pub(0xABCD, 5, false, 100, &[3u8; 200]);
        let (mut bad, _) = lace_packet_pub(0xABCD, 6, false, 200, &[4u8; 200]);
        bad[5] = 0x80; // header_type high bit -> fails (ht & 0xF8 != 0), version stays 0
        bad[22..26].copy_from_slice(&0u32.to_le_bytes());
        let crc = crc::Crc::<u32>::new(&CRC_32_OGG).checksum(&bad);
        bad[22..26].copy_from_slice(&crc.to_le_bytes());
        let real_len = real.len() as u64;
        real.extend_from_slice(&bad);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("badht.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&real)
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        // Target inside the bad page → it is the rightmost cheap candidate. The scan
        // must reject it (bad header_type) and fall back to the real page at 0.
        let abs_target = real_len + 10;
        assert_eq!(find_page_start(&backing, 0, abs_target, None).unwrap(), 0);
    }

    /// A valid 0-segment Ogg page: 27 bytes, no payload, correct CRC.
    fn empty_page(serial: u32, seq: u32) -> Vec<u8> {
        let mut p = vec![0u8; 27];
        p[..4].copy_from_slice(b"OggS"); // capture; version/header_type/granule = 0
        p[14..18].copy_from_slice(&serial.to_le_bytes());
        p[18..22].copy_from_slice(&seq.to_le_bytes()); // p[26] = seg_count 0
        let crc = crc::Crc::<u32>::new(&CRC_32_OGG).checksum(&p);
        p[22..26].copy_from_slice(&crc.to_le_bytes());
        p
    }

    #[test]
    fn serve_ogg_window_serves_valid_27_byte_trailing_page() {
        // A real page followed by a valid 0-segment (exactly 27-byte) page. Serving
        // the whole region makes serve_ogg_window read that trailing page with
        // read_len == 27, exercising its `hdr_buf.len() < 27` guard at the boundary:
        // a valid 27-byte page must NOT be rejected. `<`->`==`/`<=` would Err here.
        let (mut data, _) = lace_packet_pub(0xABCD, 5, false, 100, &[9u8; 200]);
        data.extend_from_slice(&empty_page(0xABCD, 6));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("emptytail.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let alen = data.len() as u64;
        let mut out = Vec::new();
        // seq_delta 0 → patched headers equal the originals, so output == input.
        serve_ogg_window(&br, 0, alen, 0, 0xABCD, 0, alen, &mut out, None).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn find_page_start_accepts_valid_27_byte_page_at_eof() {
        // A valid 0-segment page whose 27 bytes are exactly all that remain at EOF.
        // page_crc_ok reads exactly 27 bytes; `head.len() < 27` -> `<=` would reject
        // the valid page and return the earlier one instead.
        let (mut data, _) = lace_packet_pub(0xABCD, 5, false, 100, &[8u8; 200]);
        let empty_start = data.len() as u64;
        data.extend_from_slice(&empty_page(0xABCD, 6));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("emptyeof.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        // A few bytes past the empty page's start so its "OggS" is fully in the scan
        // window; page_crc_ok then reads the full 27-byte page from the file.
        assert_eq!(
            find_page_start(&backing, 0, empty_start + 4, None).unwrap(),
            empty_start
        );
    }

    #[test]
    fn find_page_start_skips_sub_27_byte_oggs_tail() {
        // A bare "OggS" + a few bytes (< 27 total) at EOF. The backward scan hits it
        // first; page_crc_ok must treat the short read as "not a page" (Ok(false))
        // and continue to the real page. `head.len() < 27` -> `==` would index past
        // the short buffer (panic) instead of bailing out.
        let (mut data, _) = lace_packet_pub(0xABCD, 5, false, 100, &[7u8; 200]);
        data.extend_from_slice(b"OggS\x00\x00\x00\x00\x00\x00"); // 10 bytes < 27
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shorttail.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        assert_eq!(
            find_page_start(&backing, 0, data.len() as u64, None).unwrap(),
            0
        );
    }

    #[test]
    fn serve_ogg_window_refuses_a_page_from_another_bitstream() {
        // A row written before the scan-time chain check — or by an external
        // writer — can declare an audio region that runs into a second logical
        // bitstream. Renumbering those pages by this stream's delta produced
        // self-consistent corruption that passed a page-level integrity check
        // (#722), so the serve path fails closed on the serial instead.
        let (mut data, _) = lace_packet_pub(0xABCD, 5, false, 100, &[9u8; 200]);
        let first_len = data.len() as u64;
        let (foreign, _) = lace_packet_pub(0x5678, 0, true, 0, &[7u8; 50]);
        data.extend_from_slice(&foreign);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chained.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let alen = data.len() as u64;

        let mut out = Vec::new();
        let r = serve_ogg_window(&br, 0, alen, 1, 0xABCD, 0, alen, &mut out, None);
        assert!(r.is_err(), "a foreign serial must not be renumbered");

        // The first stream's own pages still serve.
        let mut ok = Vec::new();
        serve_ogg_window(&br, 0, alen, 0, 0xABCD, 0, first_len, &mut ok, None).unwrap();
        assert_eq!(ok, data[..usize_from(first_len)]);
    }

    #[test]
    fn serve_ogg_window_refuses_a_second_stream_under_the_same_serial() {
        // A chain whose links share one serial — concatenated `ffmpeg -fflags
        // +bitexact` output — passes the serial check above and the scan's
        // final-page check. RFC 7845 forbids it, but it exists, and the second
        // link restarts its page sequence at a beginning-of-stream page, which
        // no single logical bitstream carries past its first page. Renumbering
        // that link by the first one's delta is the same corruption #722 was.
        let (mut data, _) = lace_packet_pub(0xABCD, 5, false, 100, &[9u8; 200]);
        let first_len = data.len() as u64;
        let (restart, _) = lace_packet_pub(0xABCD, 0, true, 0, &[7u8; 50]);
        data.extend_from_slice(&restart);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same-serial-chain.ogg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let alen = data.len() as u64;

        let mut out = Vec::new();
        let r = serve_ogg_window(&br, 0, alen, 1, 0xABCD, 0, alen, &mut out, None);
        assert!(
            r.is_err(),
            "a second stream's BOS page must not be renumbered"
        );

        // A read that starts on the restart page is refused too, not only one
        // that walks into it.
        let mut out = Vec::new();
        let r = serve_ogg_window(&br, 0, alen, 1, 0xABCD, first_len, alen, &mut out, None);
        assert!(r.is_err(), "reading the BOS page directly is refused");

        // The first link's own pages still serve.
        let mut ok = Vec::new();
        serve_ogg_window(&br, 0, alen, 0, 0xABCD, 0, first_len, &mut ok, None).unwrap();
        assert_eq!(ok, data[..usize_from(first_len)]);
    }

    #[test]
    fn serve_ogg_window_wraps_seq_past_u32_max() {
        use musefs_format::ogg::{parse_page, patch_page_header};
        // A single audio page whose sequence number is u32::MAX. With seq_delta = +1
        // the patched sequence must wrap to 0, not fail the read.
        let payload = vec![0x5Au8; 300];
        let (page, _) = lace_packet_pub(0x1234, u32::MAX, false, 0, &payload);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wrap.ogg");
        let mut file = vec![0u8; 16];
        file.extend_from_slice(&page);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&file)
            .unwrap();

        let ao = 16u64;
        let alen = page.len() as u64;
        let backing = std::fs::File::open(&path).unwrap();
        let test_br = TestBr::new();
        let br = test_br.reader(&backing, u64::MAX);
        let mut out = Vec::new();
        serve_ogg_window(&br, ao, alen, 1, 0x1234, 0, alen, &mut out, None).unwrap();

        // The served region must be the page with its sequence wrapped (u32::MAX + 1 == 0):
        // patched header followed by the original payload bytes.
        let h = parse_page(&page, 0).unwrap();
        let mut want = patch_page_header(&page[..h.total_len()], 0).unwrap();
        want.extend_from_slice(&page[h.header_len..h.total_len()]);
        assert_eq!(out, want);
    }

    /// Serve `file` whole, then every `step` bytes: from there, up to there, and the
    /// step itself, which must all agree with it.
    fn serve_damaged(file: &[u8], step: u64) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, file).unwrap();
        let len = file.len() as u64;
        let whole = new_serve_range(&path, 0, len, 0, len);
        assert_eq!(whole.len(), file.len());
        for at in (0..len).step_by(usize_from(step)) {
            for (from, to) in [(0, at), (at, len), (at, (at + step).min(len))] {
                assert!(
                    new_serve_range(&path, 0, len, from, to)
                        == whole[usize_from(from)..usize_from(to)],
                    "{from}..{to} of {len}"
                );
            }
        }
        whole
    }

    /// `pages` pages numbered from 5, as stored and as served (shifted by 2).
    fn stored_and_served(pages: u32, payload: usize) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let page = |seq| lace_packet_pub(0xABCD, seq, false, 0, &vec![7u8; payload]).0;
        let pages = 5..5 + pages;
        (
            pages.clone().map(page).collect(),
            pages.map(|seq| page(seq + 2)).collect(),
        )
    }

    /// A tag appended to the file, here longer than any page, and a last page cut
    /// short are served as they are.
    #[test]
    fn serve_ogg_window_serves_a_tail_that_is_no_page() {
        let (stored, served) = stored_and_served(3, 300);
        let mut tag = b"TAG".to_vec();
        tag.extend(std::iter::repeat_n(b"OggS", 3).flatten());
        tag.resize(150_000, 0x55);
        for tail in [&tag[..], b"TAG", &stored[0][..200], &stored[0][..20]] {
            let got = serve_damaged(&[&stored.concat(), tail].concat(), 1_001);
            assert_eq!(got, [&served.concat(), tail].concat());
        }
    }

    /// Damage between two pages leaves the ones after it renumbered.
    #[test]
    fn serve_ogg_window_resumes_after_damage() {
        let (stored, served) = stored_and_served(3, 300);
        let long = vec![0x55u8; 90_000];
        for junk in [b"U", &long[..], b"OggS", FAKE_PAGE_HEADER] {
            let file = [&stored[0], junk, &stored[1], &stored[2]].concat();
            let want = [&served[0], junk, &served[1], &served[2]].concat();
            assert_eq!(
                serve_damaged(&file, junk.len() as u64 / 90 + 1),
                want,
                "{} bytes",
                junk.len()
            );
        }
        // A flipped bit in a page's own capture, version, flags or serial.
        for at in [0, 4, 5, 14] {
            let mut broken = stored[1].clone();
            broken[at] ^= 0x10;
            let file = [&stored[0][..], &broken, &stored[2]].concat();
            let want = [&served[0][..], &broken, &served[2]].concat();
            assert_eq!(serve_damaged(&file, 1), want, "byte {at}");
        }
    }

    /// A page whose payload is damaged still ends where it says, so it is renumbered
    /// as its neighbours are, wherever the read starts or stops and whichever it is.
    #[test]
    fn serve_ogg_window_renumbers_a_page_with_a_damaged_payload() {
        let (stored, served) = stored_and_served(3, 300);
        for broken in 0..3 {
            let flip = |pages: &[Vec<u8>]| {
                let mut pages = pages.to_vec();
                pages[broken][200] ^= 0x10;
                pages.concat()
            };
            assert_eq!(serve_damaged(&flip(&stored), 1), flip(&served), "{broken}");
        }
    }

    /// A page that lost bytes declares a length that runs over the next one, which is
    /// served as the page it is wherever the read starts.
    #[test]
    fn serve_ogg_window_finds_the_page_after_one_cut_short() {
        let (stored, served) = stored_and_served(4, 300);
        for lost in [1, 40, 250, 299] {
            let cut = &stored[1][..stored[1].len() - lost];
            let file = [&stored[0][..], cut, &stored[2], &stored[3]].concat();
            let want = [&served[0][..], cut, &served[2], &served[3]].concat();
            assert_eq!(serve_damaged(&file, 1), want, "{lost} bytes");
        }
    }

    /// A capture on the edge of a search window is still found.
    #[test]
    fn next_page_start_sees_across_its_windows() {
        let (stored, _) = stored_and_served(1, 300);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        for before in MAX_OGG_PAGE_BYTES - 5..=MAX_OGG_PAGE_BYTES + 1 {
            let mut file = vec![0u8; usize_from(before)];
            file.extend_from_slice(&stored[0]);
            std::fs::write(&path, &file).unwrap();
            let backing = std::fs::File::open(&path).unwrap();
            let find = |until| {
                let mut pages = Pages::new(&backing, file.len() as u64);
                next_page_start(&mut pages, 0, until).unwrap()
            };
            assert_eq!(find(file.len() as u64), before);
            assert_eq!(find(before), before, "none before it");
            assert_eq!(find(before - 1), before - 1);
        }
    }

    /// So does the walk, in bytes that are in no page.
    #[test]
    fn serve_ogg_window_passes_over_any_number_of_false_oggs() {
        let (stored, served) = stored_and_served(2, 300);
        let cut = &stored[0][..stored[0].len() - 10];
        for fakes in [1, 64, 65, 6_000] {
            let fakes = FAKE_PAGE_HEADER.repeat(fakes);
            for before in [&stored[0][..], cut] {
                let file = [before, &fakes, &stored[1]].concat();
                let kept = if before == cut { cut } else { &served[0] };
                let want = [kept, &fakes, &served[1]].concat();
                assert_eq!(serve_damaged(&file, file.len() as u64), want);
            }
        }
    }

    /// An undamaged stream whose pages are full of page headers reads the same from
    /// anywhere (#812).
    #[test]
    fn a_healthy_stream_full_of_page_headers_can_be_read_from_anywhere() {
        let payload = FAKE_PAGE_HEADER.repeat(200);
        let page = |seq| lace_packet_pub(0xABCD, seq, false, 0, &payload).0;
        let served: Vec<u8> = (0..30).flat_map(|seq| page(seq + 2)).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, (0..30).flat_map(page).collect::<Vec<u8>>()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let len = served.len() as u64;
        for from in (0..len).step_by(1_009) {
            let to = (from + 700).min(len);
            let got = cold_read(&file, from, to).unwrap();
            assert_eq!(got, served[usize_from(from)..usize_from(to)], "at {from}");
        }
    }

    /// `file` served for `[from, to)` by a cold read, which may refuse.
    fn cold_read(file: &std::fs::File, from: u64, to: u64) -> Result<Vec<u8>> {
        let test_br = TestBr::new();
        let br = test_br.reader(file, u64::MAX);
        let len = file.metadata()?.len();
        let mut out = Vec::new();
        serve_ogg_window(&br, 0, len, 2, 0xABCD, from, to, &mut out, None)?;
        Ok(out)
    }

    /// The audio at `start` in `file` served in steps of `step`, each carrying on from
    /// the last.
    fn sequential_read(file: &std::fs::File, start: u64, step: usize) -> Vec<u8> {
        let test_br = TestBr::new();
        let br = test_br.reader(file, u64::MAX);
        let len = file.metadata().unwrap().len() - start;
        let memo: LastPageMemo = std::sync::Mutex::new(None);
        let mut out = Vec::new();
        for from in (0..len).step_by(step) {
            let to = (from + step as u64).min(len);
            serve_ogg_window(&br, start, len, 2, 0xABCD, from, to, &mut out, Some(&memo)).unwrap();
        }
        out
    }

    /// A read that starts in a damaged page with no valid one in reach cannot tell
    /// that it is one, and errors rather than guess. Any other agrees with the whole.
    #[test]
    fn a_read_with_only_damaged_pages_in_reach_is_refused() {
        let page = |seq, len: usize| lace_packet_pub(0xABCD, seq, false, 0, &vec![7u8; len]).0;
        let pages = |shift: u32| {
            [
                page(5 + shift, 65_000),
                page(6 + shift, 600),
                page(7 + shift, 300),
            ]
        };
        let [mut stored, mut served] = [0u32, 2].map(pages);
        for pages in [&mut stored, &mut served] {
            pages[1][200] ^= 0x10;
        }
        let second = stored[0].len() as u64;
        let third = second + stored[1].len() as u64;
        assert!((65_250..MAX_OGG_PAGE_BYTES).contains(&second), "{second}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, stored.concat()).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let (want, len) = (served.concat(), stored.concat().len() as u64);
        for at in second..len {
            match cold_read(&file, at, len) {
                Ok(got) => assert!(got == want[usize_from(at)..], "{at} of {len}"),
                Err(e) => assert!(
                    (MAX_OGG_PAGE_BYTES + 1..third).contains(&at),
                    "{at} of {len}: {e}"
                ),
            }
        }
        assert!(cold_read(&file, MAX_OGG_PAGE_BYTES + 1, len).is_err());
        // Carrying on from the last read is never refused, wherever that ended.
        for step in [usize_from(second), usize_from(third), 4_096, 333] {
            assert!(sequential_read(&file, 0, step) == want, "{step}");
        }
    }

    /// A read that carries on through a long stretch in no page is not refused for the
    /// damaged page before it, where a cold one is.
    #[test]
    fn carrying_on_through_a_long_gap_is_not_refused() {
        let page = |seq, len: usize| lace_packet_pub(0xABCD, seq, false, 0, &vec![7u8; len]).0;
        // The first damaged page ends at the second, which ends at nothing and so is
        // served as it is.
        let file_of = |shift: u32| {
            let [mut ends_well, mut cut_off] = [page(6 + shift, 600), page(7, 20)];
            ends_well[200] ^= 0x10;
            cut_off[40] ^= 0x10;
            let gap = vec![0x55; 90_000];
            [
                page(5 + shift, 40_000),
                ends_well,
                cut_off,
                gap,
                page(8 + shift, 300),
            ]
            .concat()
        };
        let [stored, want] = [0u32, 2].map(file_of);
        let damaged = page(5, 40_000).len();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, &stored).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let len = stored.len() as u64;
        assert!(cold_read(&file, 0, len).unwrap() == want, "other bytes");
        // In the gap, with the damaged page in reach and the valid one not.
        let at = damaged as u64 + MAX_OGG_PAGE_BYTES;
        assert!(cold_read(&file, at, len).is_err());
        // The last page's start too, for a read that ends as the gap does.
        let last = stored.len() - page(8, 300).len();
        // And with the audio behind a header, as it always is.
        let path = dir.path().join("b.ogg");
        std::fs::write(&path, [vec![0u8; 50], stored].concat()).unwrap();
        let behind_header = std::fs::File::open(&path).unwrap();
        for step in [usize_from(at), last, 4_096, 333] {
            assert!(sequential_read(&file, 0, step) == want, "{step}");
            assert!(sequential_read(&behind_header, 50, step) == want, "{step}");
        }
    }

    /// A page that lost bytes ends inside the next, on a capture with the wrong version
    /// or flags after it. That is no page, however the read comes to it.
    #[test]
    fn a_false_capture_does_not_end_a_damaged_page() {
        for (false_opening, name) in [(b"OggS\xff\x00", "version"), (b"OggS\x00\xff", "flags")] {
            let mut payload = [7u8; 300];
            payload[100..106].copy_from_slice(false_opening);
            let page = |seq, payload: &[u8]| lace_packet_pub(0xABCD, seq, false, 0, payload).0;
            let next = page(6, &payload);
            let lost = next.len() - payload.len() + 100;
            let mut cut = page(5, &[7u8; 400]);
            cut.drain(200..200 + lost);
            let first = page(4, &[7u8; 50]);
            let stored = [first, cut.clone(), next, page(7, &[7u8; 60])].concat();
            // The cut page is served as it is, and the others renumbered.
            let want = [
                page(6, &[7u8; 50]),
                cut,
                page(8, &payload),
                page(9, &[7u8; 60]),
            ]
            .concat();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.ogg");
            std::fs::write(&path, &stored).unwrap();
            let file = std::fs::File::open(&path).unwrap();
            let len = stored.len() as u64;
            for at in 0..len {
                let [from, to] = [at, at + 1].map(usize_from);
                let name = format!("{name}, at {at}");
                assert!(cold_read(&file, at, len).unwrap() == want[from..], "{name}");
                assert!(cold_read(&file, 0, at + 1).unwrap() == want[..to], "{name}");
            }
        }
    }

    /// A header embedded in a page's payload, its length made to end where the audio
    /// does, passes for a damaged page. It must not be walked from.
    #[test]
    fn a_header_embedded_in_a_page_is_not_walked_from() {
        let mut second = lace_packet_pub(0xABCD, 6, false, 0, &[7u8; 10]).0;
        second[30] ^= 0x10;
        let mut payload = vec![7u8; 65_024];
        let first_len = lace_packet_pub(0xABCD, 5, false, 0, &payload).0.len();
        let at = 1_000;
        let mut declared = first_len + second.len() - at - 279;
        let mut fake = vec![0u8; 279];
        fake[..4].copy_from_slice(b"OggS");
        fake[14..18].copy_from_slice(&0xABCDu32.to_le_bytes());
        fake[26] = 252;
        for segment in &mut fake[27..] {
            *segment = u8::try_from(declared.min(255)).unwrap();
            declared -= usize::from(*segment);
        }
        assert_eq!(declared, 0);
        let header_len = first_len - payload.len();
        payload[at - header_len..][..279].copy_from_slice(&fake);
        let stored = [lace_packet_pub(0xABCD, 5, false, 0, &payload).0, second].concat();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, &stored).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let sequence = first_len as u64 + 18;
        let whole = cold_read(&file, 0, stored.len() as u64).unwrap();
        assert_eq!(whole[usize_from(sequence)], 8);
        assert!(cold_read(&file, sequence, sequence + 4).is_err());
    }

    /// Whole pages in a page's payload are audio, though their CRCs are right.
    #[test]
    fn a_page_embedded_in_a_page_is_not_walked_from() {
        let page = |seq, payload: &[u8]| lace_packet_pub(0xABCD, seq, false, 0, payload).0;
        let other_stream = lace_packet_pub(1, 0, true, 0, &[7u8; 50]).0;
        let inner = [page(40, &[7u8; 50]), page(41, &[7u8; 90]), other_stream].concat();
        // Two deep, in a page of the greatest length, and up against both its ends.
        let nested = page(42, &inner);
        let mut payload = [&nested[..], &inner].concat().repeat(200);
        payload.truncate(65_025 - inner.len());
        payload.extend_from_slice(&inner);
        let payloads = [&inner, &payload, &inner, &payload];
        let stream = |from| -> Vec<u8> {
            let pages = (from..).zip(payloads);
            pages.flat_map(|(seq, p)| page(seq, p)).collect()
        };
        let (stored, served) = (stream(5), stream(7));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, &stored).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        for at in (0..stored.len()).step_by(211) {
            let to = stored.len().min(at + 300);
            let got = cold_read(&file, at as u64, to as u64).unwrap();
            assert!(got == served[at..to], "at {at}");
        }
    }

    /// Nor is a page that starts in a page's payload and runs on into the next one,
    /// whether or not it stops where that does. The page it starts in may itself start
    /// out of reach of the read.
    #[test]
    fn a_page_made_to_cross_into_the_next_does_not_hide_it() {
        let page = |seq, payload: &[u8]| lace_packet_pub(0xABCD, seq, false, 0, payload).0;
        let next = page(9, &[7u8; 600]);
        for before in [0, 3] {
            for taken in [200, next.len()] {
                // A page of the greatest length whose payload ends with some of the
                // next: as much as is not that is laid in the payload of the one before.
                let body = [&vec![7u8; 64_000 - taken][..], &next[..taken]].concat();
                let crossing = page(8, &body);
                let laid = &crossing[..crossing.len() - taken];
                let filler = vec![7u8; 65_024 - laid.len()];
                let around = page(8, &[&filler, laid].concat());
                assert!(parsed_whole(&around) && parsed_whole(&crossing));

                let lead: Vec<u8> = (5..5 + before)
                    .flat_map(|seq| page(seq, &vec![7u8; 60_000]))
                    .collect();
                let stored = [&lead[..], &around, &next, &page(10, &[7u8; 900])].concat();
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("a.ogg");
                std::fs::write(&path, &stored).unwrap();
                let file = std::fs::File::open(&path).unwrap();
                let len = stored.len() as u64;
                let whole = cold_read(&file, 0, len).unwrap();
                let sequence = lead.len() + around.len() + 18;
                assert_eq!(whole[sequence], 11);
                for from in (sequence - 400..stored.len()).step_by(7) {
                    let got = cold_read(&file, from as u64, len).unwrap();
                    assert!(
                        got == whole[from..],
                        "{before} before, {taken} taken, at {from}"
                    );
                }
            }
        }
    }

    /// Far from any page, what only looks like one is no reason to refuse a read.
    #[test]
    fn a_false_capture_out_of_reach_of_any_page_is_served() {
        let (stored, served) = stored_and_served(1, 300);
        let junk = vec![0x55; 70_000];
        // Damaged, but it ends well. It is within two pages' length of the read.
        let mut damaged = stored[0].clone();
        damaged[100] ^= 1;
        let open = [
            &junk[..],
            &damaged,
            &stored[0],
            &junk,
            FAKE_PAGE_HEADER,
            &junk[..99],
        ]
        .concat();
        let file = [&stored[0][..], &open].concat();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, &file).unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let whole = cold_read(&backing, 0, file.len() as u64).unwrap();
        assert!(whole.starts_with(&served[0]));
        let from = file.len() - 50;
        let got = cold_read(&backing, from as u64, file.len() as u64).unwrap();
        assert_eq!(got, whole[from..]);
        assert_eq!(got, file[from..]);
    }

    /// Is `bytes` one valid page, start to end?
    fn parsed_whole(bytes: &[u8]) -> bool {
        page_lengths(bytes).is_some_and(|(header, payload)| header + payload == bytes.len())
            && verify_page_crc(bytes).unwrap()
    }

    /// A page cut short by the file losing its end is not taken for damaged audio.
    #[test]
    fn a_file_shorter_than_its_audio_is_refused() {
        let (stored, _) = stored_and_served(3, 300);
        let file = stored.concat();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, &file[..file.len() - 1]).unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let start = (stored[0].len() + stored[1].len()) as u64;
        let find =
            |audio_end| next_page_start(&mut Pages::new(&backing, audio_end), start, start + 1);
        assert!(find(file.len() as u64).is_err());
        // Cut off before the scan, it is damage like any other.
        assert_eq!(find(file.len() as u64 - 1).unwrap(), start + 1);
    }

    /// A page that ends where the next starts does not take it in, or every seek would
    /// read as much again to settle which is inside which.
    #[test]
    fn a_page_takes_in_what_is_before_its_end() {
        let page = lace_packet_pub(0xABCD, 5, false, 0, &[7u8; 600]).0;
        assert!(may_take_in(&page, page.len() - 1));
        assert!(!may_take_in(&page, page.len()));
        assert!(may_take_in(&page[..28], page.len()), "a header cut short");
    }

    /// The longest page is judged along with what follows it, from the last place in a
    /// window that one can start at.
    #[test]
    fn a_window_reaches_past_the_longest_page() {
        assert_eq!(PAGE_REACH, MAX_OGG_PAGE_BYTES + PAGE_OPENING_BYTES as u64);
        let mut page = lace_packet_pub(0xABCD, 5, false, 0, &vec![7u8; 65_025]).0;
        page.truncate(usize_from(MAX_OGG_PAGE_BYTES));
        page[5_000] ^= 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        for (after, ends_well) in [(&b"OggS\0\0tail"[..], true), (b"OggS\0\xfftail", false)] {
            let file = [&[0u8; 9][..], &page, after].concat();
            std::fs::write(&path, &file).unwrap();
            let backing = std::fs::File::open(&path).unwrap();
            let mut pages = Pages::new(&backing, file.len() as u64);
            pages.hold(0..10).unwrap();
            assert_eq!(pages.ends_well(9).unwrap(), ends_well);
            // The audio may end before the file does, and then the page ends with it.
            let mut pages = Pages::new(&backing, 9 + page.len() as u64);
            pages.hold(5..10).unwrap();
            assert!(pages.ends_well(9).unwrap());
        }
    }

    /// Nor is it a page if its CRC is right but its flags are none a page can have.
    #[test]
    fn next_page_start_passes_over_a_page_with_unknown_flags() {
        let (stored, _) = stored_and_served(2, 300);
        let mut odd = stored[0].clone();
        odd[5] = 0x08;
        let sequence = u32::from_le_bytes(odd[18..22].try_into().unwrap());
        let odd = musefs_format::ogg::patch_page_header(&odd, sequence)
            .map(|header| [&header[..], &odd[header.len()..]].concat())
            .unwrap();
        assert!(verify_page_crc(&odd).unwrap());
        // Something after it that is no page, so that only its CRC speaks for it.
        let file = [&odd[..], b"junk", &stored[1]].concat();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ogg");
        std::fs::write(&path, &file).unwrap();
        let backing = std::fs::File::open(&path).unwrap();
        let mut pages = Pages::new(&backing, file.len() as u64);
        let found = next_page_start(&mut pages, 0, file.len() as u64).unwrap();
        assert_eq!(found, (odd.len() + 4) as u64);
    }

    /// One piece of a damaged stream: a page of `len` payload bytes, then what was
    /// done to it.
    type Piece = (usize, u8, usize, usize);

    /// The stream `pieces` describe, or `None` for one with a page that lost exactly
    /// the length of what follows it, the limit [`Pages::ends_well`] accepts.
    fn damaged_stream(pieces: &[Piece]) -> Option<Vec<u8>> {
        let mut file = lace_packet_pub(0xABCD, 5, false, 0, &[7u8; 100]).0;
        let mut starts = Vec::new();
        for (seq, &(len, damage, at, by)) in (6u32..).zip(pieces) {
            let mut page = lace_packet_pub(0xABCD, seq, false, 0, &vec![7u8; len]).0;
            let at = at % page.len();
            let end = (at + by).min(page.len());
            match damage {
                1 => page[at] ^= 0x10,
                2 => drop(page.drain(at..end)),
                3 => drop(page.splice(at..at, vec![0x55; by])),
                4 => page[at..end].fill(0),
                5 => page.extend(vec![0x55; by]),
                _ => {}
            }
            starts.push(file.len());
            file.extend(page);
        }
        starts.push(file.len());
        let swallows = |own: &[usize]| {
            page_lengths(&file[own[0]..]).is_some_and(|(header_len, payload_len)| {
                let end = own[0] + header_len + payload_len;
                end > own[1] && starts.contains(&end)
            })
        };
        let found = starts.windows(2).any(swallows);
        (!found).then_some(file)
    }

    proptest::proptest! {
        // Shrinking a failure without a bound outlasts a mutant's timeout.
        #![proptest_config(proptest::test_runner::Config {
            max_shrink_iters: 64,
            ..proptest::test_runner::Config::default()
        })]

        /// What a read serves depends on the bytes it asks for and nothing else. One
        /// that cannot tell is refused, and only out of reach of the first page.
        #[test]
        fn any_read_of_a_damaged_stream_agrees_with_the_whole(
            pieces in proptest::collection::vec(
                (
                    proptest::prop_oneof![1usize..700, 30_000usize..65_000],
                    0u8..8,
                    proptest::prop_oneof![0usize..40, 0usize..65_300],
                    proptest::prop_oneof![1usize..60, 1usize..70_000],
                ),
                1..7,
            ),
            // Near a page's own start more often than not.
            reads in proptest::collection::vec((0usize..8, 0usize..40, 0usize..400_000, 1usize..90_000), 24),
            step in 500usize..140_000,
        ) {
            let Some(file) = damaged_stream(&pieces) else {
                return Err(proptest::test_runner::TestCaseError::reject("a swallowed page"));
            };
            let starts: Vec<usize> = file
                .windows(4)
                .enumerate()
                .filter(|(_, w)| w == b"OggS")
                .map(|(i, _)| i)
                .collect();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.ogg");
            std::fs::write(&path, &file).unwrap();
            let len = file.len() as u64;
            let whole = new_serve_range(&path, 0, len, 0, len);
            assert_eq!(whole.len(), file.len());
            let backing = std::fs::File::open(&path).unwrap();
            for (page, into, anywhere, n) in reads {
                let from = starts.get(page).map_or(anywhere, |s| s + into).min(file.len());
                let to = (from + n).min(file.len());
                match cold_read(&backing, from as u64, to as u64) {
                    Ok(got) => assert!(
                        got == whole[from..to],
                        "{from}..{to} of {len}, pages at {starts:?}"
                    ),
                    Err(e) => assert!(from as u64 > MAX_OGG_PAGE_BYTES, "{from}..{to}: {e}"),
                }
            }
            assert!(sequential_read(&backing, 0, step) == whole, "in steps of {step}");
        }
    }
}
