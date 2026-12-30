# MP3

**In short:** the served file has one ID3v2.4 tag with everything from the store, in front of the audio as it is. Tags in
other places, such as APE or ID3v1, are not served. If a file has several
ID3v2 tags, each one [updates or replaces](#which-tag-wins) what came before it.

How musefs scans and synthesizes MP3 files (`.mp3`) and their ID3v2 metadata.
For the segment model these layouts plug into, see
[the segment model](../architecture/serving.md#the-segment-model). The ID3v2 builder
described here is shared with WAV's embedded `id3 ` chunk — see
[WAV](wav.md).

## What round-trips

- **Canonical text tags** (`title`, `artist`, `albumartist`, `date`,
  `tracknumber`, …) map to their standard ID3v2 text frames (`TIT2`, `TPE1`,
  `TPE2`, `TDRC`, `TRCK`, …) via the shared vocabulary
  (`musefs-format/src/tagmap.rs`). NUL-separated multi-value frames yield one
  tag row per value and are re-emitted NUL-separated in a single frame.
- **Totals**: a `tracktotal` or `disctotal`, which the plugins write as a tag of its own, is
  served with its number, as `3/9` in `TRCK` or `TPOS`, if that has no total yet. Scanned
  again, it is part of the number.
- **Vocabulary `TXXX` keys** (ReplayGain fields, MusicBrainz ids, `releasetype`, the album
  type, `catalognumber`, `barcode` and others) round-trip through `TXXX` frames with their fixed, exact-case
  descriptions (e.g. `MusicBrainz Album Id`).
- **Unmapped standard text frames** round-trip keyed by their own frame id: a
  `TSSE` comes back as the same frame inside the synthesized tag.
- **Dates of older versions** ([#814](https://github.com/Sohex/musefs/issues/814)). ID3v2.4 replaced v2.3's date
  frames, so `TYER`, `TDAT` and `TIME` (v2.2's `TYE`, `TDA`, `TIM`) are read as the
  one `TDRC` they amount to, `1999-12-25T15:30`, and stored under `date`. `TORY`
  becomes `TDOR`. A day without a year, or one that is no day, is left out. Where a
  tag has both forms, v2.4's wins. A store that an earlier version scanned holds
  `TYER` rows: they are served as `TDRC` too, unless the track has a `date`.
- **Genres** ([#824](https://github.com/Sohex/musefs/issues/824)). A reference to an ID3v1 genre is read as its name:
  `(17)`, or a bare `17`, is `Rock`, `(4)Eurodisco` is `Disco` and `Eurodisco`, and
  `RX` and `CR` are `Remix` and `Cover`. A number no genre has is kept as text.
- **Credits**: `TIPL` and `TMCL`, lists of who did what, are stored as text tags and built
  again, [as below](#credits). v2.3's `IPLS` becomes the `TIPL` that replaced it.
- **Chapters**: `CHAP` and `CTOC` frames are kept, with the frames inside them
  rewritten for v2.4. A chapter's byte positions are marked "not given", since the
  file they counted is laid out differently; its times stay.
- **Other user-defined keys** round-trip as `TXXX` frames keyed by their own
  description, original casing preserved. A `TXXX` with no description is keyed
  `id3:TXXX:`.
- **Several values under one key** share one frame, NUL-separated, whatever the
  frame: ID3 allows one `TXXX` per description and one `COMM`/`USLT` per language
  and descriptor. They are read the same way, as Picard writes a track's several
  `MusicBrainz Artist Id`s.
- **Values a built-in frame cannot hold** go to a `TXXX` under the same key
  rather than being dropped. `POPM` holds one rating (0–255) with one play count,
  and `UFID` one MusicBrainz id: each takes the first value that fits, so a
  second rating, a `rating` of `5 stars`, or a `playcount` with no rating is
  served as a `TXXX`. The scan stores a built-in frame's value ahead of a `TXXX`
  sharing its key, so both return where they came from.
- **One value in two frames** of the same field is served once: beets writes the label to
  `TPUB` and to a `TXXX` named `LABEL`, and both are the `label`.
- **Comments and lyrics** (`COMM`/`USLT`): one tag row per value. A frame with a
  placeholder language (`XXX`/`und`/blank or NUL) and no descriptor folds to the shared
  `comment`/`lyrics` key; one carrying a real language or descriptor is keyed
  `id3:COMM:<lang>:<desc>` / `id3:USLT:<lang>:<desc>` so per-language or
  description-keyed frames stay distinct, and both fields are restored on
  synthesis.
- **Ratings and play counts**: a `POPM` frame is promoted at scan time to
  `rating` (the raw 0–255 byte) and `playcount` (omitted when 0) text tags,
  and rebuilt as a `POPM` frame on synthesis.
- **MusicBrainz track id**: a `UFID` frame with the `http://musicbrainz.org`
  owner is promoted to `musicbrainz_trackid` and rebuilt with the same owner. A `TXXX`
  named `MUSICBRAINZ_TRACKID`, which ffmpeg writes when it converts a FLAC, stays the
  custom tag it is: beets and Picard do not take the id from there, in the original or in
  the mount. If you would rather have musefs serve it as the `UFID`,
  [open an issue](https://github.com/Sohex/musefs/issues), and this will be looked at again.
- **Opaque binary frames, byte-exact**: `PRIV`, `GEOB`, `SYLT`, `MCDI`,
  URL (`W***`) frames, non-MusicBrainz `UFID`s, and unknown frames are
  captured verbatim (frame id + raw body) and re-emitted streamed from the DB
  (`BinaryTag` segments) — never held in memory. The exception is a frame musefs does
  not know whose flags say to discard it when the tag is changed: it is left out.
- **Embedded pictures** (`APIC`): MIME type, picture type, and description
  round-trip; image bytes are stored content-addressed and streamed.

### Credits

The arranger, producer, engineer, mixer and DJ mixer in `TIPL` are stored as `arranger`, `producer`,
`engineer`, `mixer` and `djmixer`. Every other credit, in `TIPL` or `TMCL`, is a `performer`: `Ann (guitar)`,
or `Ann` if it has no role. These are the names that Picard has, so an edit in beets or Picard replaces the
credit ([#937](https://github.com/Sohex/musefs/issues/937)), and a path template can use them.

When the file is served, the five are in `TIPL` and the performers in `TMCL`. So a role that is not one of the
five moves from `TIPL` to `TMCL`. The five are spelled as Picard spells them, and the order is kept within a
role only. A `performer` that ends in brackets is served with what is in them as the role, also if a plugin
wrote `Foo (UK)` and meant a name.

A `TXXX` with such a name in another spelling, like the `PRODUCER` that ffmpeg writes, is a custom tag and stays
one. A tag `producer` in lower case goes to `TIPL`, wherever it is from.

Both frames are kept whole, byte for byte, if

- text cannot hold them: a credit has no name, a performer without a role has a name that ends in brackets, or
  the frame is not a list of pairs;
- the file also has a `TXXX` with one of the six names in lower case, or with the name of one of the frames,
  since the store could not tell the two apart;
- the credits as text would take the file over [a limit](../architecture/store.md#what-one-track-can-hold).

They are also whole in a store that an earlier version scanned, until a `scan --force`, which replaces the
tags you edited ([the steps](../release-notes.md#credits-in-mp3-and-wav-files)). As long as a track has a whole
frame, its credits in text tags are served as `TXXX`, so an edited one does not replace the old one.

## Where the tags are

ID3v2.4 lets a tag be prepended to the audio, appended after it, or both
([ID3v2.4.0 structure §5](https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.4.0-structure.html)).
musefs finds
the tags at both ends of the file, and none of their bytes is served as audio
([#767](https://github.com/Sohex/musefs/issues/767),
[#768](https://github.com/Sohex/musefs/issues/768)):

- **Prepended tags**: the whole run of consecutive ID3v2 tags at the start of
  the file. Each is stepped over by its declared size, plus the footer when a
  v2.4 header declares one, whatever its version: the header has the same
  shape in every version, and the spec's rule for a version you do not
  understand is to ignore the tag. A run of more than 64 tags is refused as
  malformed.
- **APE tags and NUL padding in front of the audio**
  ([#808](https://github.com/Sohex/musefs/issues/808)): stepped over unread, in any order
  with ID3v2 tags, up to 1 MiB of padding in all. An APE tag needs a header and a
  footer that agree on its length. Two bytes of frame sync prove little after a
  search, so a file with either is only taken for an MP3 if a whole frame follows,
  with another of the same version, layer and sample rate after it or the end of
  the audio. (A free-format stream does not state its frames' length, and is
  refused there.)
- **Appended tags**: an appended tag is required to end in a 10-byte `3DI`
  footer (§3.4), so the locator looks for one at the end of the file and walks
  backwards from it. A footer counts only if every field agrees: the `3DI`
  magic, version `$04`, a revision other than `$FF`, the footer flag set and no
  undefined flag bits (`%abcd0000`), a synchsafe size, and an `ID3` header at
  the offset that size gives, whose version, flags and size bytes match the
  footer's. Consecutive appended tags are walked the same way, up to the same
  64-tag ceiling.
- **An ID3v1 trailer**: 128 bytes beginning `TAG`. It may follow the appended
  tags, which is where §5 puts "tags from other tagging systems", or precede
  them, as a writer that appends at end of file produces. At most one is
  recognised.

Audio can happen to hold what a tag begins with. So musefs looks at the frames too
([#857](https://github.com/Sohex/musefs/issues/857)): if a run of two or more goes from before the
supposed tag to just where that ends, there is no tag. An appended tag of 12 KiB or more is taken
for one without that look, as nothing that long comes about by chance. At low bitrates a frame is shorter than
an ID3v1 tag, so several may lie in what looks like one. This goes for free-format files as well. They do not state the length of a frame, but all of theirs are
of one.

Padding can follow the last frame. So there is no ID3v1 tag either if a run ends within the
supposed one, and only one byte, repeated, comes after. An ID3v1 tag is told by three bytes
alone. If no run of frames ends where it starts, its title, artist, album, year and comment
have to read as text too: no control characters before the first NUL of each.

An appended tag has to begin after the audio's frame sync. A footer whose tag
would start inside the prepended tags, or on the sync itself, describes bytes
that are not after the audio, so it is not taken as an appended tag.

The scan reads the file's last 138 bytes, enough for an ID3v1 trailer and the
footer in front of it. When a footer declares a tag it reads the extent the footer
declares, and for a tag that a frame could run through the last 12 KiB before its end,
rather than the MPEG payload. That read is held to
the same 64 MiB probe ceiling as the front of the file: a file whose appended
tags reach further back than that fails the scan as unparseable.

Three things at the end of a file are not recognised:

- **The `SEEK` frame** (frames §4.29) is not followed. It points at a further
  tag within the stream, and musefs looks for tags only at the two ends of the
  file. The layout the frame exists for, a prepended tag plus an appended one,
  is found by the footer search regardless. §5 requires the prepended tag of
  that layout to have a `SEEK` frame, but its suggested search ends by looking
  for a footer from the back of the file, and that step is the one musefs takes.
- **APEv2 tags.** An APEv2 tag at the end of an MP3 is not read and stays inside
  the audio region, and so does an appended ID3v2 tag in front of it, because the
  footer search starts at the end of the file and stops at the APE footer. An ID3v1
  trailer after an APEv2 tag is still excluded. (One in front of the audio is not
  read either, but is not served.)
- **Lyrics3 tags**, which stand in front of an ID3v1 trailer, stay inside the audio
  region in the same way.

## What is taken for an MP3

The audio has to open with an MPEG frame header in which no field holds a value the
standard reserves: the version, layer, bitrate and sample rate
([#826](https://github.com/Sohex/musefs/issues/826)). MPEG-1, 2 and 2.5 of layers I to III are all
served, and so is a free-format stream.

AAC in ADTS frames sometimes goes by the name `.mp3`. Its header is much like an
MPEG one, and versions before 2.0.0 took it for an MP3. AAC outside an M4A is not a
format musefs serves, so it is refused as **unsupported**, by name.
`revalidate --prune` removes a row stored for one.

## Which tag wins

When a file carries more than one ID3v2 tag, their contents are merged in file
order: the prepended run first, then the appended tags. The first tag starts the
merge. Each tag after it either **updates** what has been merged so far or
**replaces** it, and which of the two is decided by that tag's own version:

- **A v2.3 tag updates.** ID3v2.3 has no update flag. Its extended header
  defines only a CRC flag (§3.2), and instead
  [ID3v2.3.0 §4.19](https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.3.0.html)
  makes every later tag an update:

  > Every tag that is picked up after the initial/first tag is to be
  > considered as an update of the previous one. E.g. if there is a "TIT2"
  > frame in the first received tag and one in the second tag, then the first
  > should be 'replaced' with the second.

- **A v2.2 tag updates too.** The
  [ID3v2.2 document](https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.2.html)
  (`id3v2-00`) says nothing about a file or stream carrying more than one tag,
  so musefs applies the rule of v2.3, its successor.
- **A v2.4 tag updates only when it carries the update flag, and otherwise
  replaces everything merged before it.**
  [ID3v2.4.0 structure §5](https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.4.0-structure.html):

  > For every new tag that is found, the old tag should be discarded unless the
  > update flag in the extended header (section 3.2) is set.

  Replacing also fits §5's own prepend-and-append layout, in which the
  prepended tag holds "all vital information" for streaming and the appended
  tag is the one a reader that reaches the end is meant to keep.
- **Only the later tag's version counts, not the versions before it.** A v2.4
  tag without the flag after a v2.3 tag replaces it; a v2.3 tag after a v2.4
  tag updates it.

An update overrides only what it carries. §3.2 of the v2.4 structure document
defines the flag as "the present tag is an update of a tag found earlier in the
present file or stream. If frames defined as unique are found in the present
tag, they are to override any corresponding ones found in the earlier tag."
Which frames are unique, and by what, each frames document states frame by
frame: §4 of the v2.3 document, and the
[ID3v2.4.0 frames](https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.4.0-frames.html)
document. The two agree except where noted below. musefs applies them at the
grain the store keeps:

- a text frame overrides by its id, a `TXXX` by its description, and a
  `COMM`/`USLT` by its language and descriptor, compared case-insensitively. A
  blank frame overrides too, leaving no value;
- only a frame of the same kind overrides. A `TXXX` named `rating` leaves an
  earlier `POPM`, and one named `title` an earlier `TIT2`: both values are kept,
  as they are when one tag holds both frames;
- a `POPM` overrides an earlier one's rating and play count together. Both
  versions allow one `POPM` per email address, but the store does not keep the
  address;
- an `APIC` overrides the pictures with the same description;
- `UFID`, `AENC`, `RVA2` and `EQU2` override by their owner or identification
  string;
- `CHAP` and `CTOC` override by their element id;
- the frames allowed once per tag override by frame id: `MCDI`, `ETCO`, `MLLT`,
  `SYTC`, `RVRB`, `PCNT`, `POSS`, `OWNE`, `TIPL` (and `IPLS`), `TMCL`, and every URL
  frame but `WXXX`, `WCOM` and `WOAR`;
- `USER` depends on the version. v2.3 says "There may only be one "USER" frame
  in a tag", so a v2.3 update's `USER` overrides every earlier one. v2.4 allows
  one per language, which musefs does not decode, so a v2.4 update's `USER` is
  treated like the frames below;
- any other binary frame is kept from both tags, with byte-identical copies
  collapsed. That includes the frames unique by a descriptor musefs does not
  decode (`GEOB`, `WXXX`, `SYLT`, `ENCR`, `GRID`), which can consequently
  appear twice;
- a v2.2 tag's binary frames are not extracted but for its people list (see below),
  so a v2.2 update overrides text keys, pictures and that.

Three more points about the order and the tags merged:

- **Position decides which tag is later.** §5 finds a prepended tag first and
  appended tags by scanning backwards, but §3.2 defines an update against a tag
  "found earlier in the present file or stream", and in a stream, the case the
  flag was designed for, tags arrive in file order. So several appended tags are
  merged front to back, the same as a prepended run.
- **A prepended run follows the same rule, as musefs reads the specs.** The
  v2.4 document does not address several prepended tags back to back: §5
  describes one prepended tag, one appended tag, or one of each. Merging such a
  run in file order is musefs's reading. v2.3's §4.19 speaks of tags picked up
  one after another in a stream, whatever their position. A player that reads
  only the first tag will show that tag's metadata for such a file.
- **A tag musefs cannot read whole discards nothing.** A tag of which any part
  could not be read (see below) contributes the rest, and only updates what came
  before it: replacing readable metadata with less would lose information the file
  does carry.

## Lossy edges

- The synthesized tag is always **ID3v2.4**, regardless of the source tag's
  version (v2.2/v2.3 tags are parsed but never re-emitted as such). It is a
  single prepended tag: the backing file's own tags, at either end, are never
  carried through.
- A `COMM`/`USLT` frame folded to the shared `comment`/`lyrics` key (placeholder
  language, no descriptor) is re-emitted with language `XXX` and an empty
  descriptor, so a source `und` placeholder comes back as `XXX`. Frames carrying
  a real language or descriptor are preserved (see above). A key whose language
  does not fit the frame's three bytes, which only an external writer makes, is
  served as a `TXXX` of that name.
- `POPM`: the owner ("email to user") field is dropped by design. One `POPM` is
  written; a second one's rating and play count become `TXXX` frames.
- A lone `TXXX` named exactly `rating`, `playcount` or `musicbrainz_trackid`, in
  lowercase, whose value the built-in frame can hold comes back as that frame: the
  store does not record which frame a value came from. A `rating` meant on a scale
  of 100 is then read on `POPM`'s scale of 255. Other spellings, such as the
  `RATING` ffmpeg writes, stay `TXXX`.
- Of several `TXXX` frames with one description, or `COMM`/`USLT` frames with one
  language and descriptor, only the last is scanned. ID3 forbids the repeat; a
  file should carry one frame with several values.
- A control character in a `TXXX` description or a comment's descriptor, such as a
  line break, is stored as a space. The same goes for the other formats' custom tag
  names.
- Many readers show only the first of several values in a comment or lyrics frame.
- **ID3v1 is not read.** A file whose only tag is ID3v1 scans with no tags
  (populate the DB via beets/Picard instead). Its trailer is excluded from the
  audio region all the same, so the synthesized file does not carry it.
- The audio locator refuses only a prepended header that fails the spec's
  detection pattern (a `$FF` version byte, or a synchsafe size byte with the
  high bit set), with a controlled `Malformed` error rather than mask-decoding
  an invalid offset.
- **A frame that cannot be read is left out by itself**
  ([#815](https://github.com/Sohex/musefs/issues/815)), and the file is stored with the rest. That is a frame which is
  compressed or encrypted, has a flag ID3 does not define, holds text or a picture
  that does not decode, or is longer than its tag, which hides every frame after it.
  Whole tags are left out when their version is not 2–4, their extended header is
  malformed, or they are v2.2 tags marked as compressed. Of a tag with more than
  4,096 frames the first 4,096 are read. The scan logs one line for such a file, saying
  what is missing (see [Scanning](../guide/scanning.md#scan)).
- **Unsynchronisation, extended headers, and frames with a grouping byte or data
  length** are read, and undone: the served tag uses none of them. So are v2.4 frame
  sizes written as plain numbers, as old versions of iTunes wrote them.
- **Frames that describe the file they were in are dropped**: `ASPI`, `SEEK` and
  `RBUF` count its bytes, and `TSIZ` is its size. So are the v2.3 frames for which
  v2.4 has no counterpart laid out alike: `RVAD`, `EQUA` and `TRDA`.
- The gain that LAME writes into the first audio frame is part of the audio, and is
  served as it is, whatever ReplayGain tags the store holds.
- ID3v2.2 binary frames are not extracted, but for the people list, `IPL` (3-char
  ids; text and art still parse). `APIC` width/height are not recorded at scan time.
- An `APIC` picture type outside the standard `0`–`20` range (the `id3`
  crate's `Undefined(u8)` variant can exceed 20) is clamped to `0` (`Other`)
  at scan time, matching the store's `track_art.picture_type` `CHECK`.

## How synthesis works

`mp3::synthesize_layout` (`musefs-format/src/mp3.rs`) emits a fresh ID3v2.4
tag followed by the untouched audio:

```text
 offset 0
 ┌──────────────────────────────────────────────┐ ┐
 │ █ ID3v2.4 header (10 bytes)          (Inline) │ │
 │ █ text / TXXX / COMM / USLT frames   (Inline) │ │ generated
 │ █ rebuilt POPM / UFID frames         (Inline) │ │ ID3v2.4
 │ █ frame header + ▒ opaque body    (BinaryTag) │ │ tag
 │ █ APIC framing + ▒ image bytes     (ArtImage) │ │
 ├──────────────────────────────────────────────┤ ┘
 │ ░ MPEG audio incl. Xing/LAME,  (BackingAudio) │
 │ ░ verbatim                                    │
 └──────────────────────────────────────────────┘
 EOF     █ inline-generated   ▒ DB-streamed   ░ untouched backing
```

1. `Inline` — the 10-byte tag header, all text/`TXXX`/`COMM`/`USLT` frames,
   and the rebuilt `POPM`/`UFID` frames. Frame sizes are synchsafe-bounded;
   oversized frames fail synthesis rather than emit a corrupt tag.
2. Per opaque binary frame: an inline frame header + a `BinaryTag` segment
   streaming the body from the DB (empty payloads are skipped — they would
   fail layout validation).
3. Per picture: inline `APIC` framing + an `ArtImage` segment streaming the
   image bytes.
4. `BackingAudio` — the audio region located at scan time: everything after
   the run of prepended ID3v2 tags and before the first trailing tag, whether
   that is an appended ID3v2 tag or an ID3v1 trailer (see
   [Where the tags are](#where-the-tags-are)), anchored by an MPEG frame-sync
   check. The Xing/LAME info frame is an MPEG frame, so it travels with the
   audio untouched.

## Quirks & invariants

- **musefs walks the frames itself** (`mp3/walk.rs`). The `id3` parser crate
  allocates a frame's declared size up front (v2.3 sizes are plain 32-bit, up to
  4 GiB), and gives up a whole tag for one bad frame. So every frame is bounded by
  the tag that holds it, stripped of what its flags added, and handed to the crate
  by itself. The `mp3` fuzz target found the first and holds it.
- Byte-identical audio and tag round-trip stability are asserted by
  `musefs-format/tests/proptest_mp3.rs` and the mutagen interop suite
  (`musefs-core/tests/interop_emit.rs`), which includes a backing file with
  tags at both ends.
