# Supported formats

A served file has new metadata, made from the store, and the audio of the original, byte for byte. Each format has a page
that begins with what it keeps and loses, and then says how the file is put together.

musefs goes by the extension of the original. The scan names the files with one of these that it
refuses ([which ones](../guide/scanning.md#files-musefs-does-not-serve)). A few limits show only when a file is opened,
such as [the size of a served WAV](wav.md#riff-form-size-enforcement).

| Format | Extensions | What is synthesized |
| ------ | ---------- | ------------------- |
| [FLAC](flac.md) | `.flac` | Regenerates the metadata blocks; preserves `STREAMINFO`/`SEEKTABLE` bit-exact |
| [MP3](mp3.md) | `.mp3` | Regenerates the ID3v2.4 tag; audio frames (incl. Xing/LAME) untouched |
| [M4A](m4a.md) | `.m4a`, `.m4b` | Rebuilds the `moov` atom, patching chunk offsets across every track; `mdat` served verbatim; chapters preserved |
| [Ogg](ogg.md) | `.ogg`, `.oga`, `.opus` | Regenerates header pages; audio pages verbatim, only page seq/CRC patched in place |
| [WAV](wav.md) | `.wav` | Regenerates the RIFF front (`LIST`/`INFO` + embedded ID3v2), big-endian for a RIFX source; `data` payload verbatim |
