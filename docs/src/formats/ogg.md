# Ogg (Opus / Vorbis / FLAC-in-Ogg)

**In short:** tags and pictures are kept, but for damaged ones and tags whose name is not a valid one
([the exceptions](#lossy-edges)). The audio is served as it is, but for page numbers and checksums. A file with several streams, one after the other or mixed, [is not served](#one-bitstream-per-file).

How musefs scans and synthesizes Ogg files (`.ogg`, `.oga`, `.opus`) carrying
an Opus, Vorbis, or FLAC logical bitstream. musefs serves exactly one logical
bitstream per file; multiplexed and chained Ogg are detected at scan time and
counted as `failed` (see [one bitstream per file](#one-bitstream-per-file)). For the segment
model these layouts plug into, see
[the segment model](../architecture/serving.md#the-segment-model). Native FLAC files
are covered by [FLAC](flac.md).

The extension of the served file depends on the codec, not on the name of the original: `.opus`
for Opus, `.ogg` for Vorbis and `.oga` for FLAC.

## The Ogg invariant

Original Ogg **packet payload bytes are preserved** during synthesis; page
sequence numbers and CRCs may be patched intentionally. Synthesis regenerates
the logical bitstream's header pages (to embed fresh tags and art), which
changes the header page count; the audio pages that follow are served
verbatim except that each page header's sequence number is shifted by a
constant delta and its CRC recomputed in place. The served audio byte length
is unchanged — renumbering patches, never recopies.

Verified by `musefs-format/tests/proptest_ogg.rs` (crate feature `fuzzing`),
`read_at` integration tests comparing source and synthesized audio payloads
(`musefs-core/src/reader.rs` test modules), and the mutagen interop suite
(`musefs-core/tests/interop_emit.rs`).

## What round-trips

- **All text tags.** VorbisComments are rebuilt from the DB through the same
  builder as FLAC: canonical keys map to their conventional field names via
  the shared vocabulary (`musefs-format/src/tagmap.rs`); any other field
  round-trips verbatim by its own name, in order, multi-values included.
  User-defined keys outside the Vorbis field-name grammar (empty, containing `=`,
  control characters, or non-ASCII — outside ASCII `0x20`–`0x7D` minus `=`, or
  `0x20`–`0x7E` in FLAC-in-Ogg) are dropped on synthesis and logged.
- **Embedded pictures**, with MIME type, picture type, description,
  dimensions, colour depth, and indexed-colour count — in both art encodings
  (see below). Both are built by FLAC's `PICTURE` parser and
  `picture_body_framing`, so they carry the same fields as native FLAC.
- **Codec headers.** The identification packet (`OpusHead`, Vorbis
  identification, the OggFLAC `STREAMINFO` carrier) and the Vorbis setup
  packet are preserved; only the comment metadata and pictures are
  regenerated. FLAC-in-Ogg keeps its `APPLICATION`, `SEEKTABLE` and
  `CUESHEET` block packets verbatim from the file front (see the lossy edge
  below for the rest), behind the comment packet, which has to come first
  ([#819](https://github.com/Sohex/musefs/issues/819)).
- **Data after the comments in an `OpusTags` packet**, when its first byte says it is
  to be kept (RFC 7845 §5.2). Anything else there is padding, and is dropped.

## Lossy edges

- The VorbisComment vendor string is replaced with musefs's own.
- Vorbis field names are case-insensitive by spec; canonical keys come back
  under their conventional uppercase names and unknown field names are
  upper-cased on synthesis.
- A comment that is not UTF-8 is left out by itself, and the scan logs it
  ([#816](https://github.com/Sohex/musefs/issues/816)). Before 2.0.0 one cost the file all its tags.
- **A file whose audio begins on the page that ends its headers is refused** as
  `unsupported` ([#819](https://github.com/Sohex/musefs/issues/819)). Vorbis, Opus and FLAC all require a new page
  there. musefs replaces header pages whole, and used to serve such a file without
  the audio on that page.
- Opus and Vorbis carry no binary-tag slot: only text comments and pictures
  exist, so there is nothing else to preserve.
- FLAC-in-Ogg keeps only the `APPLICATION`, `SEEKTABLE` and `CUESHEET`
  metadata blocks, re-read verbatim from the file front at synthesis time.
  `PADDING` and blocks of unknown types are dropped, `VORBIS_COMMENT` and
  `PICTURE` blocks are rebuilt from the store, packet 0's following-packet
  count is recomputed, and the `STREAMINFO` last-block flag is cleared, since
  the regenerated comment block always follows it.
- Embedded pictures are parsed through FLAC's `PICTURE` block reader, so a
  picture type outside the standard `0`–`20` range is clamped to `0` (`Other`)
  at scan time, matching the store's `track_art.picture_type` `CHECK`.
- An embedded picture that cannot be decoded is skipped on its own, and the
  drop is logged (a `warn` line on stderr) so it is explained rather than
  silent. The rest of the file's pictures still ingest. Base64 decoding
  tolerates ASCII whitespace, so a `METADATA_BLOCK_PICTURE` wrapped in the
  older 76-column MIME style still decodes — Vorbis comment values are
  length-prefixed, so wrapping is unnecessary, but rejecting it cost the whole
  picture.
- **Embedded picture descriptions are right-padded with up to two trailing
  spaces.** The FLAC PICTURE block is built with its description padded so the
  *prefix* length — `32 + mime.len() + description.len()`, i.e. everything
  before the image bytes — is a multiple of 3 (`picture_prefix`,
  `musefs-format/src/ogg/mod.rs`), which is what makes
  `base64(prefix ++ image) == base64(prefix) ++ base64(image)` and lets the
  image's base64 be served as an independent, incrementally-streamable
  substring (the [art split](#how-synthesis-works) below). Padding the
  description is the safe place to do it — the MIME type must stay a valid
  type. So a synthesized picture's description can differ from the original by
  up to two trailing spaces; this applies to Opus/Vorbis and OggFLAC alike,
  since both build the block body the same way.

- **ID3v2 tags in front of the stream are not served**
  ([#809](https://github.com/Sohex/musefs/issues/809)). Their text and pictures are
  ingested as a fallback, by [the rules for a FLAC](flac.md#leading-id3-tags): the
  stream's own comments win per key, and its pictures as a whole. An ID3v1 tag at
  the end of such a file is dropped without being read, provided a page ends where
  it starts: audio can hold `TAG` in the same place, and none of it is dropped.
  Without an ID3v2 tag in front, or such a page, one is served as part of the audio,
  like any other bytes in no page.

## How synthesis works

`ogg::synthesize_layout` (`musefs-format/src/ogg/mod.rs`) produces:

```text
 offset 0
 ┌──────────────────────────────────────────────┐ ┐
 │ █ identification page, preserved     (Inline) │ │ regenerated
 │ █ comment page(s) rebuilt from DB    (Inline) │ │ header
 │ ▒   art windows, base64/raw    (OggArtSlice)  │ │ pages
 │ █ trailing header pages, preserved   (Inline) │ │ (repaginated)
 ├──────────────────────────────────────────────┤ ┘
 │ ░ audio pages: payload verbatim,   (OggAudio) │
 │ ░ page seq += Δ, CRC repatched in place       │
 └──────────────────────────────────────────────┘
 EOF     █ inline-generated   ▒ DB-streamed
         ░ backing pages (headers patched in place, payload untouched)
         Δ = synthesized header page count − original
```

1. `Inline` — the regenerated header pages: the preserved identification
   packet, a comment packet rebuilt from the DB, and the preserved trailing
   header packets, repaginated with correct CRCs.
2. **The art split.** Opus and Vorbis embed art as base64
   `METADATA_BLOCK_PICTURE` comments (the decoded bytes are a FLAC PICTURE
   block body): each image is an `OggArtSlice` run — a window of
   `base64(image)` encoded **incrementally at read time** from the blob
   store, never materialized whole. Artwork is streamed at synthesis time:
   page CRCs are computed from page-bounded `ArtSource` windows, and the
   full image and its base64 copy are never materialized. FLAC-in-Ogg
   instead carries one native FLAC `PICTURE` block packet per image (raw
   `OggArtSlice` runs, no base64); the last metadata packet's last-block
   flag and packet 0's 16-bit following-packet count are recomputed to
   match, and `STREAMINFO`'s last-block flag is cleared. Art exceeding
   `MAX_ART_BYTES` (16 MiB − 64 KiB) is rejected by the store's `CHECK`, with
   a resolve-time cap backstopping a writer that disables check enforcement.
3. `OggAudio` — one compact segment covering all original audio pages, with
   the page-count delta to apply to every sequence number.

At read time there is **no in-memory page index**: the page containing a
requested offset is found by a bounded backward scan (CRC-validated), then
pages are walked forward with each header patched algebraically and payload
bytes served by exact positioned reads. A one-page memo on the resolved file
short-circuits the scan for sequential reads. A page walk that overruns the
scanned audio bounds is a hard `Malformed` error — corrupt or misaligned
data is refused, not served. Synthesized page sequence numbers wrap modulo
2³² (matching Ogg's `u32` sequence field), so files whose audio pages have
very high sequence numbers serve correctly rather than failing the read.

The forward page-walk reads (`serve_ogg_window`) flow through the shared backing
read-ahead buffer (`BackingReader`, see
[backing read-ahead](../architecture/serving.md#backing-read-ahead)) just like PCM
`BackingAudio` reads, so a sequential Ogg stream amortizes backing latency the
same way. The read-ahead cache holds *raw backing bytes keyed by absolute
offset*, so it is orthogonal to header patching: the algebraic CRC/sequence
rewrite happens on the bytes after they are read, and the cache never sees a
patched page. (The backward `find_page_start` scan and its CRC check stay on the
raw fd — they are short, non-sequential probes that the forward-streaming window
would not help.)

## CRC patching: the linear-CRC trick

This is the neatest thing in the Ogg path. Every Ogg page carries a CRC-32 over
its *entire* contents — header **and** payload, with the 4-byte CRC field
treated as zero during the computation (`musefs-format/src/ogg/crc.rs`).
Renumbering shifts every audio page's sequence number by Δ, which changes 4
header bytes (offsets 18..22). Naively, repairing the CRC means re-checksumming
the whole page — including the up-to-64 KB payload that musefs has gone out of
its way *never* to pull into memory.

It doesn't have to. The Ogg CRC uses init 0, no input/output reflection, and no
final XOR, which makes it **linear over GF(2)**: for two equal-length messages,
`crc32(A ⊕ B) == crc32(A) ⊕ crc32(B)`. Take `A` = the original page and `B` = a
*delta* page the same length as the original but all zeros except bytes 18..22,
which hold `old_seq ⊕ new_seq`. Then `A ⊕ B` is exactly the renumbered page, so:

```text
new_crc = old_crc ⊕ crc32(DELTA)
```

and the payload — identical in `A` and `A ⊕ B` — cancels out entirely. The
patched CRC depends only on the old CRC (already in the header) and the 4-byte
sequence delta. The payload is never read.

Computing `crc32(DELTA)` also avoids walking the page. The 18 leading zero bytes
leave the running CRC at 0 (`TABLE[0] = 0`, so each step is a no-op), so the
computation starts directly from the 4-byte seq delta, then only has to "advance
the CRC over" the trailing zeros (the rest of the header plus the whole payload
length, read straight from the segment table). That advance is `crc_shift_zeros`
— the CRC-32 of *appending n zero bytes*. Appending one zero byte is a fixed
linear map on the 32-bit CRC state, so appending `n` of them is that 32×32 GF(2)
matrix raised to the `n`-th power. The power-of-two matrices are precomputed once
as a `const`, so a shift by `n` costs `n.count_ones()` matrix applies — **O(log
n)** with no per-call setup, at every page size.

The net effect is that `patch_page_header_algebraic`
(`musefs-format/src/ogg/page.rs`) repairs each served audio page's header from
just its `27 + seg_count` header bytes, in work bounded independent of payload
size — and the audio payload stays untouched on disk, spliced in verbatim by
positioned reads. That is what lets the [Ogg invariant](#the-ogg-invariant)
("renumbering patches, never recopies") hold at serve time without a per-page
in-memory index.

## One bitstream per file

A synthesized file renumbers every audio page by one constant — the difference
between the regenerated header's page count and the original's. That constant
belongs to *one* logical bitstream, so a file holding more than one cannot be
served, and the scan refuses it instead: the file counts as `failed`, not
`skipped`. Two shapes, caught two ways:

- **Multiplexed** (streams interleaved, all beginning at the front): within the
  header region every page must share the first page's serial, and only the
  first page may carry beginning-of-stream (`validate_single_bitstream`). The
  header parse fails, so the file counts under `unparseable`.
- **Chained** (complete bitstreams concatenated end to end, which RFC 3533
  allows): the second stream necessarily begins *after* the first one's audio, so
  the header region proves nothing about it. The file's **final page** is the
  discriminator — a chain's last page belongs to its last stream — so the scanner
  reads one page-sized window from the end of the file and rejects a final page
  whose serial is not the header's (`ogg::classify_tail`). One bounded read per
  file, rather than a walk over the whole audio region.

A file whose final page does not end at its last byte — a truncated download, or a
file with an ID3v1 or APE tag appended (but for an ID3v1 tag dropped as above) — proves nothing either way, and still
scans. Bytes that are in no page, there or in a damaged stretch between two pages,
are served as they are: players skip them in the original too. One read there fails
(`EIO`) rather than guess where a page starts: one that seeks to where damaged pages
are in reach (65,307 bytes back) but no valid one is. Playing on through the same
damage does not seek, and works. One
limit is accepted: a page that lost exactly as many bytes as the pages after it are
long, or whose end now falls on bytes that pass for the opening of a page, seems to
end where it should. What it seems to hold is then served with its original sequence
numbers.

Audio may itself hold what looks like the start of a page, any number of times, or even
a whole page with a valid CRC. A page counts only if its CRC is right and it is not
inside another that is, both when a seek looks for the page it lands in and when the
scan looks for the final one. Two things are beyond telling, and a seek may take them
for pages: a whole page inside a *damaged* one, and a run of pages forged so that the
CRC of each covers part of the page after the one it is in. However many candidates there are, a search reads a
stretch of the file once and works out all their CRCs from one pass over it
(`ogg::PageCrcs`), so a crafted file cannot make one read cost thousands.

The serve path carries the same check as a belt: a page whose serial is not the
resolved file's is refused (`EIO`) rather than renumbered. That catches a chain
the tail check could not prove, and it matters for rows written before this
check existed, which keep their too-wide audio bounds. Neither a rescan nor a
revalidate can fix such a row: the scanner refuses the file, so nothing is
written and the row stays, failing every revalidate after it.
`musefs revalidate --prune` removes it
([#747](https://github.com/Sohex/musefs/issues/747)). Of the stored files a
revalidate cannot re-probe, `--prune` removes only one refused as `unsupported`
([the full list](../guide/scanning.md#files-musefs-does-not-serve); a multiplexed
Ogg fails as `unparseable` and keeps its row), and only while the file still carries the stamp the refusing probe
saw. A file
that merely fails to parse or to read keeps its row, since a download still in
progress looks the same.

A chain whose links all share one serial number — concatenated
`ffmpeg -fflags +bitexact` output, which RFC 7845 forbids but which exists —
gets past both scan-time checks, because every page carries the header's serial,
the final page included. What gives it away is the beginning-of-stream page that
each later link opens with, which a single logical bitstream carries only on its
first page. Finding that page at scan time would mean walking the whole audio
region, so the scanner does not look for it. The serve path refuses any page
past the header region that carries the flag (`EIO`), rather than renumbering
the second link by the first link's delta. Reads that stay inside the first link
still serve.

## Quirks & invariants

- Page and header sizes are bounded at parse and serve time
  (`MAX_OGG_PAGE_BYTES`, `MAX_OGG_HEADER_BYTES` in
  `musefs-core/src/ogg_index.rs`); a crafted file cannot force unbounded
  allocation. The `ogg`, `ogg_page`, `b64`, and `vorbiscomment` fuzz targets
  hammer these paths.
- The incremental base64 encoder is windowed by output offset: any byte
  range of the encoded form can be produced from the corresponding slice of
  raw image bytes (`musefs-format/src/ogg/b64.rs`).
- The serve path's determinism does not depend on the memo: a content change
  rebuilds the resolved file and starts with a fresh, empty memo.
- **FLAC-in-Ogg's header-packet count may be unknown.** Packet 0 carries a
  16-bit count of the metadata packets that follow, but the mapping defines
  zero as *unknown*, not *none* — blocks still follow. musefs reads a zero
  count by discovering the run the way the format itself defines it: metadata
  blocks continue until one sets the last-block flag (and a `STREAMINFO` flagged
  last ends the run at packet 0). A *nonzero* count has to be right, as the mapping
  requires: every packet it counts is a metadata block, and the last of them, no other,
  sets the last-block flag, as `flac`, FFmpeg and GStreamer write it. A file where it is
  not is refused as damaged ([#858](https://github.com/Sohex/musefs/issues/858)). Its
  audio would be replaced as metadata, or its metadata played as audio. A row that 1.3.0
  stored of such a file fails to open, and a revalidate cannot correct it. The file has to be
  replaced.

  A row of a file with a *zero* count, scanned before 2.0.0, keeps its wrong `audio_offset`
  until a revalidate re-probes the file, which the first default-tier revalidate
  after the upgrade does. Until then it serves exactly as it did under
  1.3.0: the serve path re-parses only the stored header region, and there a run
  of unknown length may end where the region does, which for such a row is right
  after the mapping packet. A `--checksum=none` revalidate skips an unchanged file
  on a filesystem whose inode numbers musefs does not record (see
  [Freshness](../architecture/tree-scanning.md#freshness-two-version-counters)),
  so the row keeps serving that way rather than failing with `EIO` as it used to;
  run a default-tier revalidate to correct its bounds. Unlike a chained Ogg, the file itself parses, so the
  re-probe corrects the row rather than refusing it. The revalidate fixes only
  the bounds: tags and art that 1.3.0 never read from such a file arrive only
  through `musefs scan --force <file>`, which replaces that file's curated
  tags and art with what it embeds.
