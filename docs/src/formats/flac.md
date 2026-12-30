# FLAC

**In short:** tags and pictures are kept, but for damaged ones, tags whose name a FLAC cannot have, and an ID3v1 tag at the
end ([the exceptions](#lossy-edges)). The audio is served as it is.

How musefs scans and synthesizes native FLAC files (`.flac`). FLAC inside an
Ogg container is a different beast — see [Ogg](ogg.md). For the segment
model these layouts plug into, see
[the segment model](../architecture/serving.md#the-segment-model).

## What round-trips

- **All text tags.** Canonical keys (`title`, `artist`, `albumartist`,
  `date`, `tracknumber`, …) map to their conventional Vorbis field names via
  the shared vocabulary (`musefs-format/src/tagmap.rs`); any other field
  round-trips verbatim by its own name. Multi-value fields keep their order.
  User-defined keys that are not legal FLAC field names (empty, containing `=`,
  control characters, or non-ASCII bytes — i.e. outside ASCII `0x20`–`0x7E` minus
  `=`) are dropped on synthesis and logged; they cannot round-trip by name. (FLAC
  allows `~`, which Ogg Vorbis and Opus do not: RFC 9639 §8.6,
  [#825](https://github.com/Sohex/musefs/issues/825).)
- **Binary metadata blocks.** `APPLICATION` and `CUESHEET` blocks are
  captured at scan time as binary tags (an `APPLICATION` payload includes its
  4-byte application id) and re-emitted on synthesis, streamed from the DB
  rather than held in memory.
- **Embedded pictures.** Each `PICTURE` block round-trips with its MIME type,
  picture type, description, dimensions, colour depth, and indexed-colour
  count (the last two since 2.0.0,
  [#716](https://github.com/Sohex/musefs/issues/716)). These per-file values
  live on the `track_art` link; the image bytes are stored content-addressed in
  `art` and streamed at read time.
- **Structural blocks.** `STREAMINFO` and `SEEKTABLE` are preserved
  bit-exact. They are captured into the read-only `structural_blocks` store
  at scan time (external tools must not edit them) and re-emitted on
  synthesis.

## Leading ID3 tags

FLAC does not define an ID3 tag, but files that put one (or several) in front
of the `fLaC` marker exist in the wild — usually a blank header left behind by
a converter. musefs scans them rather than skipping them:

- The tag run is stepped over to find the `fLaC` marker, and the recorded audio
  offset counts it, so the audio segment still reads the right range out of the
  backing file. A tag is stepped over by its **declared size**, whatever its
  version: the ID3v2 header has the same shape in every version, and the spec's
  own rule for a version a reader does not understand is to ignore the tag. A
  header musefs cannot parse the *frames* of is therefore still skipped
  correctly — only its contents go unread. What is required is that the header
  matches the spec's detection pattern (`$49 44 33 yy yy xx zz zz zz zz`, both
  version bytes below `$FF`, every size byte below `$80`) and that its declared
  length lands where the next thing in the file starts — the following ID3v2
  header, or the `fLaC` marker for the last tag in the run. A header that fails
  either test contradicts the file it is in, and the file is skipped rather than
  guessed at.
- The tag's **text frames and `APIC` pictures are ingested as a fallback**: the
  FLAC's own `VORBIS_COMMENT` / `PICTURE` blocks win, and the ID3 tag only
  supplies keys the FLAC does not define. The rule is all-or-nothing per key, so
  a multi-value field never mixes values from both sources. A file whose tags
  live *only* in the ID3 header is therefore still ingested with its tags.
  Several leading tags are merged first, by
  [the rule MP3 uses](mp3.md#which-tag-wins). An ID3 comment or lyrics
  frame with no descriptor is the FLAC's `comment`/`lyrics` whatever its
  language; one with a descriptor (`iTunNORM`) keeps its `id3:COMM:…` key.
- A 128-byte trailing ID3v1 tag is trimmed from the audio length, so it is not
  served as audio. This check runs only for files that carry a leading ID3v2
  tag: a stock FLAC pays no extra read. An audio frame has to end right where the
  tag starts, by the frame's own checksums, and none where the file does
  ([#857](https://github.com/Sohex/musefs/issues/857)): audio can happen to spell `TAG`
  128 bytes from the end, and none of it is dropped. A tag stays, and is served as part
  of the audio, behind a last frame that is damaged, or longer than 2 MiB or so (more
  than any frame stored uncompressed), and by chance in one file of 65,536.
- Neither tag survives into the synthesized file, but for an ID3v1 tag that stays with the
  audio as above. See the lossy edges below.

## Lossy edges

- A leading ID3v2 tag is **not preserved**: it is metadata, and the synthesized
  file is regenerated metadata in front of untouched audio. Its contents are
  ingested first (above), so they come back as Vorbis comments and `PICTURE`
  blocks — the served file is a stock FLAC that starts at `fLaC`. This matches
  how MP3's original ID3v2 tag is treated.
- A trailing ID3v1 tag that is told from the audio (above) is **dropped without being
  read**. Unlike the leading
  tag, its fields are never parsed into tags — it is only excluded from the
  audio length so its 128 bytes are not served as audio. This mirrors MP3, where
  ID3v1 is likewise not read; populate those tags through the store instead.
- **A comment that is not UTF-8, or a malformed `PICTURE` block, is left out by
  itself** ([#816](https://github.com/Sohex/musefs/issues/816)). The rest of the file's tags and pictures are stored,
  and the scan logs what is missing. Before 2.0.0 one of them cost the file all its
  tags, or all its pictures.
- `PADDING` blocks are dropped — the synthesized file carries no padding.
- Metadata blocks of unknown/reserved types are dropped at scan time.
- A `PICTURE` block whose picture type falls outside the standard `0`–`20`
  range is clamped to `0` (`Other`) at scan time, matching the store's
  `track_art.picture_type` `CHECK`. This shared `PICTURE` parser also serves
  FLAC-in-Ogg, so the same clamp applies there.
- The `VORBIS_COMMENT` vendor string is replaced with musefs's own.
- Vorbis field names are case-insensitive by spec; musefs re-emits canonical
  keys under their conventional uppercase names and upper-cases unknown
  field names. A field stored as `MixedCase` comes back as `MIXEDCASE` —
  same field to a conforming reader, different bytes.

## How synthesis works

`flac::synthesize_layout` (`musefs-format/src/flac.rs`) builds the layout in
this order — an inline metadata region, DB-streamed payloads, then the
untouched audio:

```text
 offset 0
 ┌──────────────────────────────────────────────┐ ┐
 │ █ "fLaC" marker                      (Inline) │ │
 │ █ STREAMINFO / SEEKTABLE, bit-exact  (Inline) │ │ generated
 │ █ VORBIS_COMMENT rebuilt from DB     (Inline) │ │ metadata
 │ ▒ APPLICATION / CUESHEET bodies   (BinaryTag) │ │ region
 │ █ PICTURE framing + ▒ image bytes  (ArtImage) │ │
 ├──────────────────────────────────────────────┤ ┘
 │ ░ audio frames, verbatim       (BackingAudio) │
 └──────────────────────────────────────────────┘
 EOF     █ inline-generated   ▒ DB-streamed   ░ untouched backing
```

1. `Inline` — the `fLaC` marker plus the preserved structural blocks
   (`STREAMINFO`, `SEEKTABLE`, sorted by block type) and a `VORBIS_COMMENT`
   block regenerated entirely from the DB tag rows.
2. `BinaryTag` — one segment per stored `APPLICATION`/`CUESHEET` block,
   streamed from the DB at read time.
3. `ArtImage` — one `PICTURE` block per linked art row; the block framing is
   inline, the image bytes stream from the blob store.
4. `BackingAudio` — the original audio frames, served by positioned reads at
   the stored `audio_offset`/`audio_length`.

Structural blocks normally come from the `structural_blocks` store. A
database scanned before that store existed has no rows there; synthesis then
falls back to re-reading the file's front for every preserved block
(carrying `APPLICATION`/`CUESHEET` inline and suppressing the streamed
binary tags so nothing is emitted twice). `musefs revalidate` upgrades the
track to the streamed path: it re-probes a FLAC track with no structural rows
even when the file is unchanged, and keeps the track's curated tags and art. A
plain `scan` leaves an already-tracked file alone, and `scan --force` would
replace its curated tags with the file's own.

## Quirks & invariants

- The audio frames are never touched: the backing segment starts exactly at
  the scanned audio offset, and the byte-identical-audio property is asserted
  by `musefs-format/tests/proptest_flac.rs` and the mutagen interop suite
  (`musefs-core/tests/interop_emit.rs`).
- Synthesis re-parses its own inline output in tests
  (`flac_tag_roundtrip_is_stable`): the regenerated front must be a valid
  FLAC metadata region whose computed audio boundary equals the layout's
  header length.
- Block-body sizes are bounded at parse time (`MAX_BLOCK_BODY`); a crafted
  file cannot force a huge allocation.
- The parser now rejects (at scan and synthesis) any FLAC whose metadata does
  not begin with exactly one 34-byte STREAMINFO block; a crafted store
  providing malformed structural rows fails synthesis with a controlled error
  rather than emitting decoder-rejected output.
