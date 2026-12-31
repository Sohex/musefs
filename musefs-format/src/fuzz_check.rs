//! Pure assertions and minimal-file fixtures shared by proptest, the fuzz
//! crate, and musefs-core tests. Gated behind `cfg(test)` or the `fuzzing`
//! feature so it never ships in release builds.

use crate::layout::{RegionLayout, Segment};

/// Property A — the synthesized layout serves the backing audio range
/// `[audio_offset, audio_offset + audio_length)` exactly once, contiguously,
/// with no backing-audio run split by a non-audio segment, and the served
/// length is `header_len + audio_length`. Non-audio segments (e.g. a WAV
/// RIFF word-align pad) may precede or follow the contiguous backing run;
/// what is forbidden is a non-audio segment that interrupts the run (which
/// would corrupt the served audio). Holds for every format and any tags/art.
pub fn assert_backing_covers_audio(audio_offset: u64, audio_length: u64, layout: &RegionLayout) {
    let mut expected = audio_offset;
    let mut covered = 0u64;
    let mut seen_backing = false;
    let mut backing_ended = false;
    for seg in layout.segments() {
        match seg {
            Segment::BackingAudio { offset, len } | Segment::OggAudio { offset, len, .. } => {
                assert!(
                    !backing_ended,
                    "backing audio run is split by a non-backing segment"
                );
                assert_eq!(
                    *offset, expected,
                    "backing segment not contiguous at {expected}"
                );
                expected += *len;
                covered += *len;
                seen_backing = true;
            }
            _ => {
                if seen_backing {
                    backing_ended = true;
                }
            }
        }
    }
    assert!(seen_backing, "no backing audio segment present");
    assert_eq!(
        covered, audio_length,
        "backing coverage {covered} != audio length {audio_length}"
    );
    assert_eq!(
        layout.total_len(),
        layout.header_len() + audio_length,
        "total_len != header_len + audio_length",
    );
}

/// Property B, MP4 (#771) — a layout synthesized from tags alone (no streamed
/// art or binary tags) serves one metadata system over untouched audio. Served
/// with backing reads from `backing`, the file re-parses as an accepted MP4, its
/// `mdat` payload is `backing`'s byte for byte, it holds no QuickTime keyed
/// `meta` at any level the scan reads one from, and every track's chunk offsets
/// are the source's shifted by exactly the relocation delta — so stripping a
/// nested `meta`, which resizes `trak`/`mdia`/`moov`, never skews a pointer into
/// the audio.
pub fn assert_mp4_single_metadata_system(
    backing: &[u8],
    scan: &crate::mp4::Mp4Scan,
    layout: &RegionLayout,
) {
    let mut served = Vec::new();
    for seg in layout.segments() {
        match seg {
            Segment::Inline(b) => served.extend_from_slice(b),
            Segment::BackingAudio { offset, len } => {
                let start = crate::convert::usize_from(*offset);
                served.extend_from_slice(&backing[start..start + crate::convert::usize_from(*len)]);
            }
            other => panic!("streamed segment in a tags-only MP4 layout: {other:?}"),
        }
    }
    let out = crate::mp4::read_structure(&served).expect("served MP4 re-parses");
    let audio = |bytes: &[u8], s: &crate::mp4::Mp4Scan| -> Vec<u8> {
        let start = crate::convert::usize_from(s.mdat_payload_offset);
        bytes[start..start + crate::convert::usize_from(s.mdat_payload_len)].to_vec()
    };
    assert_eq!(
        audio(&served, &out),
        audio(backing, scan),
        "served audio differs"
    );
    assert!(
        crate::mp4::keyed_metas(&served).is_empty(),
        "a QuickTime keyed-metadata meta survived synthesis"
    );
    let delta = i128::from(out.mdat_payload_offset) - i128::from(scan.mdat_payload_offset);
    let before = crate::mp4::chunk_offsets(&scan.moov).expect("source chunk offsets");
    let after = crate::mp4::chunk_offsets(&out.moov).expect("served chunk offsets");
    let relocated: Vec<Vec<i128>> = before
        .iter()
        .map(|t| t.iter().map(|&o| i128::from(o) + delta).collect())
        .collect();
    let served_offsets: Vec<Vec<i128>> = after
        .iter()
        .map(|t| t.iter().map(|&o| i128::from(o)).collect())
        .collect();
    assert_eq!(
        served_offsets, relocated,
        "chunk offsets not shifted by the delta"
    );
}

/// Minimal valid files per format, for proptest/fuzz seeds/interop. FLAC and
/// M4A are ported from `musefs-core/tests/common/mod.rs`; WAV is hand-built
/// (RIFF/WAVE with a `fmt ` + `data` chunk); MP3 is a bare MPEG frame sync;
/// Ogg is lifted from `musefs-format/src/ogg/mod.rs`'s `opus_headers` helper.
pub mod fixtures {
    /// Build a FLAC metadata block (4-byte header + body) independently of production code.
    pub fn flac_block(block_type: u8, body: &[u8], is_last: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let first = (if is_last { 0x80 } else { 0 }) | (block_type & 0x7F);
        out.push(first);
        let len = body.len();
        out.push(u8::try_from((len >> 16) & 0xFF).expect("masked to 0xFF"));
        out.push(u8::try_from((len >> 8) & 0xFF).expect("masked to 0xFF"));
        out.push(u8::try_from(len & 0xFF).expect("masked to 0xFF"));
        out.extend_from_slice(body);
        out
    }

    /// A structurally valid STREAMINFO body: 44100 Hz, 2 channels, 16-bit, unknown frame/sample counts.
    pub fn streaminfo_body() -> Vec<u8> {
        let mut b = vec![
            0x10, 0x00, // min block size = 4096
            0x10, 0x00, // max block size = 4096
            0x00, 0x00, 0x00, // min frame size = 0 (unknown)
            0x00, 0x00, 0x00, // max frame size = 0 (unknown)
            0x0A, 0xC4, 0x42,
            0xF0, // sample_rate=44100, channels=2, bps=16, top of total samples
            0x00, 0x00, 0x00, 0x00, // remaining total-samples bits = 0
        ];
        b.extend_from_slice(&[0u8; 16]); // MD5 signature = 0
        b
    }

    /// Minimal VORBIS_COMMENT body with the given already-formatted `KEY=value` comments.
    pub fn vorbis_comment_body(vendor: &str, comments: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&u32::try_from(vendor.len()).unwrap().to_le_bytes());
        out.extend_from_slice(vendor.as_bytes());
        out.extend_from_slice(&u32::try_from(comments.len()).unwrap().to_le_bytes());
        for c in comments {
            out.extend_from_slice(&u32::try_from(c.len()).unwrap().to_le_bytes());
            out.extend_from_slice(c.as_bytes());
        }
        out
    }

    /// Assemble a full FLAC byte stream: marker + blocks (last-flag auto-set on the final block) + audio.
    pub fn make_flac(blocks: &[(u8, Vec<u8>)], audio: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");
        for (i, (bt, body)) in blocks.iter().enumerate() {
            let is_last = i == blocks.len() - 1;
            out.extend_from_slice(&flac_block(*bt, body, is_last));
        }
        out.extend_from_slice(audio);
        out
    }

    /// A FLAC frame whose CRCs hold, around `n` bytes that decode to nothing.
    pub fn flac_frame(n: usize) -> Vec<u8> {
        let header = vec![0xFF, 0xF8, 0xC9, 0x18, 0x00];
        let mut frame = crate::flac::close_frame_header(header);
        frame.extend(vec![0x55; n]);
        crate::flac::close_frame(frame)
    }

    /// `frame`, a FLAC frame less its CRC-16, with that added.
    pub fn close_flac_frame(frame: Vec<u8>) -> Vec<u8> {
        crate::flac::close_frame(frame)
    }

    /// FLAC = `fLaC` + STREAMINFO + VORBIS_COMMENT + `audio`.
    pub fn flac(audio: &[u8]) -> Vec<u8> {
        make_flac(
            &[
                (0, streaminfo_body()),
                (4, vorbis_comment_body("orig", &["TITLE=Orig"])),
            ],
            audio,
        )
    }

    /// A FLAC preceded by an ID3v2.4 tag carrying one `TIT2` text frame — the
    /// non-standard-but-real shape from #602. Gives the ID3-skip path in
    /// `flac::BlockWalker` corpus coverage instead of waiting for the fuzzer to
    /// mutate its way to a valid `ID3` header and synchsafe size.
    pub fn flac_with_leading_id3(audio: &[u8]) -> Vec<u8> {
        /// Encode a 28-bit synchsafe size, as an ID3v2 header does.
        fn syncsafe(n: u32) -> [u8; 4] {
            [
                u8::try_from((n >> 21) & 0x7F).expect("masked to 0x7F"),
                u8::try_from((n >> 14) & 0x7F).expect("masked to 0x7F"),
                u8::try_from((n >> 7) & 0x7F).expect("masked to 0x7F"),
                u8::try_from(n & 0x7F).expect("masked to 0x7F"),
            ]
        }
        let mut frame = b"TIT2".to_vec();
        let content = b"\x03From ID3"; // UTF-8 encoding byte, then the text
        frame.extend_from_slice(&syncsafe(u32::try_from(content.len()).unwrap()));
        frame.extend_from_slice(&[0, 0]); // frame flags
        frame.extend_from_slice(content);

        let mut out = vec![b'I', b'D', b'3', 4, 0, 0];
        out.extend_from_slice(&syncsafe(u32::try_from(frame.len()).unwrap()));
        out.extend_from_slice(&frame);
        out.extend_from_slice(&flac(audio));
        out
    }

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = u32::try_from(8 + payload.len())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(payload);
        v
    }
    fn m4a_data_atom(type_code: u32, value: &[u8]) -> Vec<u8> {
        let mut p = type_code.to_be_bytes().to_vec();
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(value);
        bx(b"data", &p)
    }

    /// Minimal moov-first M4A (ported verbatim from tests/common::minimal_m4a).
    pub fn m4a(mdat_payload: &[u8]) -> Vec<u8> {
        m4a_with_extra_ilst(&[], mdat_payload)
    }

    /// A bare (QuickTime-style) keyed-metadata `meta`: an `mdta` `hdlr`, a `keys`
    /// table in the `mdta` namespace, and an `ilst` whose items are typed by their
    /// 1-based key index, each holding the given `(type code, value)` `data` box.
    fn keyed_meta(items: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"mdta");
        hdlr.extend_from_slice(&[0u8; 13]);
        let mut keys = vec![0u8; 4];
        keys.extend_from_slice(&u32::try_from(items.len()).unwrap().to_be_bytes());
        let mut ilst = Vec::new();
        for (i, (name, type_code, value)) in items.iter().enumerate() {
            keys.extend_from_slice(&u32::try_from(8 + name.len()).unwrap().to_be_bytes());
            keys.extend_from_slice(b"mdta");
            keys.extend_from_slice(name.as_bytes());
            let index = u32::try_from(i + 1).unwrap().to_be_bytes();
            ilst.extend(bx(&index, &m4a_data_atom(*type_code, value)));
        }
        bx(
            b"meta",
            &[bx(b"hdlr", &hdlr), bx(b"keys", &keys), bx(b"ilst", &ilst)].concat(),
        )
    }

    /// An M4A carrying QuickTime keyed metadata (#771) at every level it occurs:
    /// a movie-level `moov/meta` (title, artist, PNG artwork), a `trak/meta`
    /// (`player.movie.audio.mute`, 8-bit unsigned) and a `trak/mdia/meta`
    /// (comment). Its iTunes `ilst` holds only `©nam`, so the keyed title loses
    /// to it and the rest fill in. The `stco` entry is the real payload offset.
    pub fn m4a_keyed(mdat_payload: &[u8]) -> Vec<u8> {
        m4a_keyed_ordered(mdat_payload, true)
    }

    /// [`m4a_keyed`] with `moov` after `mdat`, the faststart-less layout.
    pub fn m4a_keyed_moov_last(mdat_payload: &[u8]) -> Vec<u8> {
        m4a_keyed_ordered(mdat_payload, false)
    }

    fn m4a_keyed_ordered(mdat_payload: &[u8], moov_first: bool) -> Vec<u8> {
        let movie = keyed_meta(&[
            ("com.apple.quicktime.title", 1, b"Keyed Title"),
            ("com.apple.quicktime.artist", 1, b"Keyed Artist"),
            (
                "com.apple.quicktime.artwork",
                14,
                b"\x89PNG\r\n\x1a\nkeyed-artwork",
            ),
        ]);
        let track = keyed_meta(&[("player.movie.audio.mute", 75, &[1])]);
        let media = keyed_meta(&[("com.apple.quicktime.comment", 1, b"Keyed Comment")]);

        let mut meta_hdlr = vec![0u8; 8];
        meta_hdlr.extend_from_slice(b"mdir");
        meta_hdlr.extend_from_slice(b"appl");
        meta_hdlr.extend_from_slice(&[0u8; 9]);
        let mut meta = vec![0u8; 4];
        meta.extend(bx(b"hdlr", &meta_hdlr));
        meta.extend(bx(b"ilst", &bx(b"\xa9nam", &m4a_data_atom(1, b"Orig M4A"))));
        let udta = bx(b"udta", &bx(b"meta", &meta));

        let mut soun_hdlr = vec![0u8; 8];
        soun_hdlr.extend_from_slice(b"soun");
        soun_hdlr.extend_from_slice(&[0u8; 12]);
        let mut stco = vec![0u8; 4];
        stco.extend_from_slice(&1u32.to_be_bytes());
        stco.extend_from_slice(&0u32.to_be_bytes());
        let minf = bx(b"minf", &bx(b"stbl", &bx(b"stco", &stco)));
        let mdia = bx(b"mdia", &[bx(b"hdlr", &soun_hdlr), minf, media].concat());
        let trak = bx(b"trak", &[mdia, track].concat());
        let moov = bx(
            b"moov",
            &[bx(b"mvhd", &[0u8; 8]), trak, udta, movie].concat(),
        );
        let ftyp = bx(b"ftyp", b"M4A isom");
        let mdat = bx(b"mdat", mdat_payload);

        let (out, moov_start, payload_at) = if moov_first {
            let payload_at = ftyp.len() + moov.len() + 8;
            ([ftyp.clone(), moov, mdat].concat(), ftyp.len(), payload_at)
        } else {
            let moov_start = ftyp.len() + mdat.len();
            (
                [ftyp.clone(), mdat, moov].concat(),
                moov_start,
                ftyp.len() + 8,
            )
        };
        let mut out = out;
        // Search only inside `moov`: the payload could hold a false `stco` match.
        let stco_at = moov_start
            + out[moov_start..]
                .windows(4)
                .position(|w| w == b"stco")
                .expect("stco present");
        let entry = stco_at + 12;
        out[entry..entry + 4].copy_from_slice(&u32::try_from(payload_at).unwrap().to_be_bytes());
        out
    }

    /// `m4a` plus a `covr` atom holding two `data` children (jpeg + png) — the
    /// iTunes multiple-artwork convention. Seeds the fuzzers' multi-art read
    /// path; `m4a`'s byte output is unchanged.
    pub fn m4a_two_covers(mdat_payload: &[u8]) -> Vec<u8> {
        let covr = bx(
            b"covr",
            &[
                m4a_data_atom(13, &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]),
                m4a_data_atom(14, &[0x89, b'P', b'N', b'G', 4, 5]),
            ]
            .concat(),
        );
        m4a_with_extra_ilst(&covr, mdat_payload)
    }

    fn m4a_with_extra_ilst(extra_ilst_atoms: &[u8], mdat_payload: &[u8]) -> Vec<u8> {
        let ilst_atoms = [
            bx(b"\xa9nam", &m4a_data_atom(1, b"Orig M4A")),
            bx(b"\xa9ART", &m4a_data_atom(1, b"Orig Artist")),
            extra_ilst_atoms.to_vec(),
        ]
        .concat();
        let ilst = bx(b"ilst", &ilst_atoms);
        let mut meta_hdlr = vec![0u8; 8];
        meta_hdlr.extend_from_slice(b"mdir");
        meta_hdlr.extend_from_slice(b"appl");
        meta_hdlr.extend_from_slice(&[0u8; 9]);
        let mut meta = vec![0u8; 4];
        meta.extend(bx(b"hdlr", &meta_hdlr));
        meta.extend(ilst);
        let udta = bx(b"udta", &bx(b"meta", &meta));
        let mut soun_hdlr = vec![0u8; 8];
        soun_hdlr.extend_from_slice(b"soun");
        soun_hdlr.extend_from_slice(&[0u8; 12]);
        let mut stco = vec![0u8; 4];
        stco.extend_from_slice(&1u32.to_be_bytes());
        stco.extend_from_slice(&0u32.to_be_bytes());
        let minf = bx(b"minf", &bx(b"stbl", &bx(b"stco", &stco)));
        let trak = bx(
            b"trak",
            &bx(b"mdia", &[bx(b"hdlr", &soun_hdlr), minf].concat()),
        );
        let moov = bx(b"moov", &[bx(b"mvhd", &[0u8; 8]), trak, udta].concat());
        let mut out = [bx(b"ftyp", b"M4A isom"), moov, bx(b"mdat", mdat_payload)].concat();
        // Point the single `stco` chunk offset at the real `mdat` payload start. A real
        // M4A's chunk offsets are absolute file positions; leaving it 0 means a retag
        // that shrinks the `moov` patches the offset below zero and synthesis fails
        // (TooLarge). With the true offset, the patched value lands at the new payload
        // position. The first `stco` occurrence is the box type (it precedes `mdat`).
        let mdat_payload_offset = u32::try_from(out.len() - mdat_payload.len()).unwrap();
        let stco = out
            .windows(4)
            .position(|w| w == b"stco")
            .expect("stco present");
        let entry = stco + 4 + 4 + 4; // past "stco" type + version/flags + entry count
        out[entry..entry + 4].copy_from_slice(&mdat_payload_offset.to_be_bytes());
        out
    }

    /// 16-bit PCM mono WAV — hand-built RIFF/WAVE container with a `fmt ` chunk
    /// (PCM, 1 channel, 44100 Hz, 16-bit) and a `data` chunk holding the raw
    /// little-endian sample bytes. Avoids hound (a dev-dep) so the fixture is
    /// usable from the fuzz crate as well as tests.
    pub fn wav(samples: &[i16]) -> Vec<u8> {
        wav_in(samples, crate::wav::ByteOrder::Little)
    }

    /// [`wav`] in either byte order. `Big` builds the `RIFX` twin (#770): the
    /// form size, both chunk sizes, every `fmt ` field and every sample are
    /// big-endian.
    pub fn wav_in(samples: &[i16], order: crate::wav::ByteOrder) -> Vec<u8> {
        use crate::wav::ByteOrder;
        let big = order == ByteOrder::Big;
        let u16_bytes = |v: u16| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let u32_bytes = |v: u32| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };

        // fmt  chunk payload: PCM format (16 bytes)
        let mut fmt = Vec::with_capacity(16);
        fmt.extend_from_slice(&u16_bytes(1)); // wFormatTag = PCM
        fmt.extend_from_slice(&u16_bytes(1)); // nChannels = 1
        fmt.extend_from_slice(&u32_bytes(44_100)); // nSamplesPerSec
        fmt.extend_from_slice(&u32_bytes(88_200)); // nAvgBytesPerSec = 44100*2
        fmt.extend_from_slice(&u16_bytes(2)); // nBlockAlign = 2
        fmt.extend_from_slice(&u16_bytes(16)); // wBitsPerSample

        let mut data_payload: Vec<u8> = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            data_payload.extend_from_slice(&u16_bytes(s.cast_unsigned()));
        }

        // Chunk helpers: 4-byte id + 32-bit size + payload.
        let mut fmt_chunk = b"fmt ".to_vec();
        fmt_chunk.extend_from_slice(&u32_bytes(u32::try_from(fmt.len()).unwrap()));
        fmt_chunk.extend_from_slice(&fmt);

        let mut data_chunk = b"data".to_vec();
        data_chunk.extend_from_slice(&u32_bytes(u32::try_from(data_payload.len()).unwrap()));
        data_chunk.extend_from_slice(&data_payload);

        // RIFF size = 4 ("WAVE") + fmt_chunk.len() + data_chunk.len()
        let riff_size = u32::try_from(4 + fmt_chunk.len() + data_chunk.len()).unwrap();
        let mut out = Vec::with_capacity(12 + fmt_chunk.len() + data_chunk.len());
        out.extend_from_slice(if big { b"RIFX" } else { b"RIFF" });
        out.extend_from_slice(&u32_bytes(riff_size));
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(&fmt_chunk);
        out.extend_from_slice(&data_chunk);
        out
    }

    /// Minimal Ogg Opus stream — ported from `musefs-format::ogg::tests::opus_headers`
    /// + one audio page. Uses the same `page_test_support` helpers used in those tests.
    pub fn ogg_opus() -> Vec<u8> {
        use crate::ogg::page_test_support::{build_header_pub, lace_packet_pub};
        let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00".to_vec();
        let tags = b"OpusTags\x06\x00\x00\x00musefs\x00\x00\x00\x00".to_vec();
        let (mut data, _) = build_header_pub(0x1234, &[&head, &tags]);
        let (audio, _) = lace_packet_pub(0x1234, 2, false, 960, &[0u8; 120]);
        data.extend_from_slice(&audio);
        data
    }

    /// Minimal Ogg **Vorbis**: 3 header packets (identification, comment, setup)
    /// then one audio packet. `detect_codec` keys on the `\x01vorbis` magic of
    /// packet 0; `read_header` reassembles exactly 3 Vorbis header packets. The
    /// comment packet carries an empty (but valid, round-trippable) VorbisComment
    /// body so synthesis can splice tags without erroring.
    pub fn ogg_vorbis() -> Vec<u8> {
        use crate::ogg::page_test_support::{build_header_pub, lace_packet_pub, vorbis_body_empty};
        // Vorbis I §4.2.1 identification header: 2 channels at 44 100 Hz, 256/2048
        // block sizes, framing bit set. musefs carries the packet through verbatim,
        // so the field values never steer it — but an all-zero pad declares zero
        // channels and clears the framing bit, which no decoder would accept.
        let mut id = b"\x01vorbis".to_vec();
        id.extend_from_slice(&0u32.to_le_bytes()); // vorbis_version
        id.push(2); // audio_channels
        id.extend_from_slice(&44_100u32.to_le_bytes()); // audio_sample_rate
        id.extend_from_slice(&0u32.to_le_bytes()); // bitrate_maximum
        id.extend_from_slice(&192_000u32.to_le_bytes()); // bitrate_nominal
        id.extend_from_slice(&0u32.to_le_bytes()); // bitrate_minimum
        id.push(0xb8); // blocksize_0 = 2^8, blocksize_1 = 2^11
        id.push(1); // framing flag
        debug_assert_eq!(id.len(), 30);
        let mut comment = b"\x03vorbis".to_vec();
        comment.extend_from_slice(&vorbis_body_empty());
        let setup = b"\x05vorbis".to_vec();
        let (mut data, pages) = build_header_pub(0x4321, &[&id, &comment, &setup]);
        let (audio, _) = lace_packet_pub(0x4321, pages, false, 960, &[0u8; 120]);
        data.extend_from_slice(&audio);
        data
    }

    /// Minimal **OggFLAC**: mapping header packet 0
    /// (`0x7F "FLAC" major minor count(2 BE) "fLaC" STREAMINFO`) plus one
    /// following VORBIS_COMMENT metadata-block packet (`count = 1`), then one
    /// audio packet. `detect_codec` keys on `\x7FFLAC`; `read_header` reads
    /// `1 + count` header packets. Lengths are computed from the bodies so the
    /// 24-bit metadata-block length is always self-consistent.
    pub fn ogg_flac() -> Vec<u8> {
        use crate::ogg::page_test_support::{build_header_pub, lace_packet_pub, vorbis_body_empty};

        // STREAMINFO metadata block: header (type 0, not-last) + 24-bit len + body.
        let mut streaminfo = vec![0x00u8, 0x00, 0x00, 0x22]; // len 34
        streaminfo.extend_from_slice(&[0u8; 34]);

        let mut p0 = Vec::new();
        p0.push(0x7F);
        p0.extend_from_slice(b"FLAC");
        p0.push(1); // mapping major version
        p0.push(0); // mapping minor version
        p0.extend_from_slice(&1u16.to_be_bytes()); // count: 1 following packet
        p0.extend_from_slice(b"fLaC");
        p0.extend_from_slice(&streaminfo);

        // Following packet: VORBIS_COMMENT block (type 4, last-metadata-block set).
        let vc_body = vorbis_body_empty();
        let mut p1 = Vec::new();
        p1.push(0x84); // 0x80 last-flag | type 4
        let len = u32::try_from(vc_body.len()).expect("empty vorbis body fits in u24");
        p1.extend_from_slice(&len.to_be_bytes()[1..4]); // 24-bit big-endian length
        p1.extend_from_slice(&vc_body);

        let (mut data, pages) = build_header_pub(0x7777, &[&p0, &p1]);
        let (audio, _) = lace_packet_pub(0x7777, pages, false, 960, &[0u8; 120]);
        data.extend_from_slice(&audio);
        data
    }

    /// Minimal MP3 — a hand-crafted ID3v2.4 header (empty tag) followed by a
    /// minimal MPEG frame sync. `locate_audio` requires only `ID3` marker +
    /// syncsafe size + a valid `0xFF 0xE*` sync at the audio start; the "audio"
    /// bytes that follow are never decoded by the synthesizer.
    pub fn mp3() -> Vec<u8> {
        // Minimal ID3v2.4 header: "ID3" + version 2.4.0 + flags(0) + size(0).
        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.push(0x04); // major version 4
        out.push(0x00); // revision 0
        out.push(0x00); // flags
        // Syncsafe size = 0 (no frames).
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        // MPEG frame sync: 0xFF + 0xFB (MPEG1, Layer III, 128kbps, 44100Hz, stereo).
        // Followed by 2 bytes to satisfy the `audio_offset + 1 < len` check.
        out.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        out
    }

    /// The audio region of the multi-tag MP3 fixtures: an MPEG frame sync, then
    /// bytes no locator decodes.
    pub const MP3_FIXTURE_AUDIO: &[u8] = &[
        0xFF, 0xFB, 0x90, 0x00, 0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04,
    ];

    /// An ID3v2.4 tag carrying `tags` as text frames, encoded by the production
    /// ID3v2 builder, so the fixture is exactly what synthesis would emit. Its
    /// header carries no flags.
    pub fn id3v24_text_tag(tags: &[(&str, &str)]) -> Vec<u8> {
        let inputs: Vec<crate::TagInput> = tags
            .iter()
            .map(|(k, v)| crate::TagInput::new(k, v))
            .collect();
        let (segments, _) =
            crate::mp3::build_id3v2_segments(&inputs, &[], &[]).expect("a text-only tag builds");
        segments
            .iter()
            .flat_map(|s| match s {
                crate::Segment::Inline(b) => b.clone(),
                _ => unreachable!("text frames are inline"),
            })
            .collect()
    }

    /// `tag` as an appended ID3v2.4 tag: the header's footer flag set, and the
    /// 10-byte `3DI` footer the spec requires after a tag that follows the audio
    /// (ID3v2.4 structure §3.4), which is a copy of the header under its own
    /// magic. `tag` must carry no header flags, as [`id3v24_text_tag`]'s do not.
    pub fn with_id3v24_footer(tag: &[u8]) -> Vec<u8> {
        let mut out = tag.to_vec();
        debug_assert_eq!(
            out[5], 0,
            "with_id3v24_footer expects a tag with no header flags"
        );
        out[5] = 0x10; // footer present, and nothing else
        let mut footer = b"3DI".to_vec();
        footer.extend_from_slice(&out[3..10]);
        out.extend_from_slice(&footer);
        out
    }

    /// A 128-byte ID3v1 trailer: `TAG` and zeroed fields.
    pub fn id3v1_trailer() -> Vec<u8> {
        let mut out = b"TAG".to_vec();
        out.extend_from_slice(&[0u8; 125]);
        out
    }

    /// An `APEv2` tag of one text item, with a header and a footer.
    pub fn ape_tag(key: &str, value: &str) -> Vec<u8> {
        let mut tag = ape_block(key, value, 0xA000_0000);
        tag.extend(ape_items(key, value));
        tag.extend(ape_block(key, value, 0x8000_0000));
        tag
    }

    /// The same tag with no header, as `APEv1` always has it.
    pub fn ape_tag_without_header(key: &str, value: &str) -> Vec<u8> {
        let mut tag = ape_items(key, value);
        tag.extend(ape_block(key, value, 0));
        tag
    }

    fn ape_items(key: &str, value: &str) -> Vec<u8> {
        let mut item = u32::try_from(value.len()).unwrap().to_le_bytes().to_vec();
        item.extend([0; 4]);
        item.extend(key.as_bytes());
        item.push(0);
        item.extend(value.as_bytes());
        item
    }

    fn ape_block(key: &str, value: &str, flags: u32) -> Vec<u8> {
        let size = u32::try_from(ape_items(key, value).len() + 32).unwrap();
        let mut block = b"APETAGEX".to_vec();
        for field in [2000, size, 1, flags, 0, 0] {
            block.extend(field.to_le_bytes());
        }
        block
    }

    /// `[ID3v2.4][ID3v2.4][MPEG audio]`: a run of two prepended tags (#767).
    pub fn mp3_with_leading_tag_run() -> Vec<u8> {
        let mut out = id3v24_text_tag(&[("title", "First Tag")]);
        out.extend(id3v24_text_tag(&[("title", "Second Tag")]));
        out.extend_from_slice(MP3_FIXTURE_AUDIO);
        out
    }

    /// `[ID3v2.4][MPEG audio][ID3v2.4 + footer][ID3v1]`: ID3v2.4's
    /// prepend-and-append layout (structure §5) ahead of a legacy trailer (#768).
    pub fn mp3_with_front_and_back_tags() -> Vec<u8> {
        let mut out = id3v24_text_tag(&[("title", "Front Title"), ("artist", "Front Artist")]);
        out.extend_from_slice(MP3_FIXTURE_AUDIO);
        out.extend(with_id3v24_footer(&id3v24_text_tag(&[(
            "title",
            "Back Title",
        )])));
        out.extend(id3v1_trailer());
        out
    }

    /// A well-formed ID3v2.4 MP3 carrying one binary `GEOB` frame (General
    /// Encapsulated Object) ahead of the audio. `GEOB` is not a text/`COMM`/
    /// `USLT`/`APIC` frame, so `mp3::read_binary_tags` classifies it as opaque —
    /// exercising the binary-tag synthesis path immediately, without the fuzzer
    /// having to mutate its way there from the empty-tag `mp3()` seed.
    pub fn mp3_with_binary_frame() -> Vec<u8> {
        // ID3v2.4 frame size is synchsafe (7 bits/byte).
        fn synchsafe(v: u32) -> [u8; 4] {
            [
                ((v >> 21) & 0x7F) as u8,
                ((v >> 14) & 0x7F) as u8,
                ((v >> 7) & 0x7F) as u8,
                (v & 0x7F) as u8,
            ]
        }
        // GEOB body: a minimal, structurally-valid General Encapsulated Object
        // (text-encoding byte, empty MIME/filename/description C-strings, payload).
        let mut body = vec![
            0x00, // text encoding: ISO-8859-1
            0x00, // MIME type: empty C-string
            0x00, // filename: empty C-string
            0x00, // content description: empty C-string
        ];
        body.extend_from_slice(b"musefs-fuzz-binary-seed");

        let mut frame = Vec::new();
        frame.extend_from_slice(b"GEOB");
        frame.extend_from_slice(&synchsafe(u32::try_from(body.len()).unwrap())); // v2.4 synchsafe size
        frame.extend_from_slice(&[0x00, 0x00]); // frame flags
        frame.extend_from_slice(&body);

        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.push(0x04); // major version 4
        out.push(0x00); // revision 0
        out.push(0x00); // flags
        out.extend_from_slice(&synchsafe(u32::try_from(frame.len()).unwrap())); // tag body size
        out.extend_from_slice(&frame);
        // MPEG frame sync (matches `mp3()`): 0xFF 0xFB + 2 bytes.
        out.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{RegionLayout, Segment};

    #[test]
    fn accepts_a_faithful_layout() {
        // header (inline) + a single backing run [100, 100+50).
        let layout = RegionLayout::new(vec![
            Segment::Inline(vec![0u8; 12]),
            Segment::BackingAudio {
                offset: 100,
                len: 50,
            },
        ]);
        assert_backing_covers_audio(100, 50, &layout);
    }

    #[test]
    fn accepts_contiguous_ogg_runs() {
        let layout = RegionLayout::new(vec![
            Segment::Inline(vec![0u8; 4]),
            Segment::OggAudio {
                offset: 200,
                len: 30,
                seq_delta: 1,
                serial: 7,
            },
            Segment::OggAudio {
                offset: 230,
                len: 70,
                seq_delta: 1,
                serial: 7,
            },
        ]);
        assert_backing_covers_audio(200, 100, &layout);
    }

    #[test]
    #[should_panic(expected = "backing coverage")]
    fn rejects_dropped_backing_bytes() {
        // Planted bug: layout only covers 40 of the 50 audio bytes.
        let layout = RegionLayout::new(vec![
            Segment::Inline(vec![0u8; 12]),
            Segment::BackingAudio {
                offset: 100,
                len: 40,
            },
        ]);
        assert_backing_covers_audio(100, 50, &layout);
    }

    #[test]
    #[should_panic(expected = "contiguous")]
    fn rejects_shifted_backing_offset() {
        let layout = RegionLayout::new(vec![Segment::BackingAudio {
            offset: 101,
            len: 50,
        }]);
        assert_backing_covers_audio(100, 50, &layout);
    }

    #[test]
    fn accepts_trailing_pad_after_backing() {
        // WAV appends a 1-byte RIFF word-align pad after an odd-sized data chunk.
        let layout = RegionLayout::new(vec![
            Segment::Inline(vec![0u8; 8]),
            Segment::BackingAudio {
                offset: 100,
                len: 1,
            },
            Segment::Inline(vec![0x00]),
        ]);
        assert_backing_covers_audio(100, 1, &layout);
    }

    #[test]
    #[should_panic(expected = "split")]
    fn rejects_backing_split_by_metadata() {
        let layout = RegionLayout::new(vec![
            Segment::BackingAudio {
                offset: 100,
                len: 25,
            },
            Segment::Inline(vec![0xFF]),
            Segment::BackingAudio {
                offset: 125,
                len: 25,
            },
        ]);
        assert_backing_covers_audio(100, 50, &layout);
    }
}

#[cfg(test)]
mod fixtures_tests {
    use super::fixtures;
    use crate::layout::{RegionLayout, Segment};

    #[test]
    fn flac_fixture_parses() {
        let f = fixtures::flac(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let scan = crate::flac::locate_audio(&f).unwrap();
        assert_eq!(scan.audio_length, 8);
    }

    #[test]
    fn flac_block_encodes_24bit_length_big_endian() {
        // Pin all three length bytes of the 24-bit block-length field. The body is
        // sized so each byte is distinct and non-zero (0x030201 = 197_121), which
        // distinguishes `>> 16`/`>> 8` from `<< 16`/`<< 8` (a left shift would zero
        // the high/mid bytes). The header is 4 bytes: type|last, then 3 length bytes.
        let len = 0x03_02_01usize;
        let body = vec![0xABu8; len];
        let block = fixtures::flac_block(4, &body, false);
        assert_eq!(block[0], 4, "block type, last-flag clear");
        assert_eq!(
            &block[1..4],
            &[0x03, 0x02, 0x01],
            "24-bit big-endian length"
        );
        assert_eq!(block.len(), 4 + len);
    }

    #[test]
    fn m4a_fixture_parses() {
        let f = fixtures::m4a(&[9u8; 16]);
        let b = crate::mp4::locate_audio(&f).unwrap();
        assert_eq!(b.audio_length, 16);
    }

    #[test]
    fn m4a_two_covers_fixture_parses_with_both_pictures() {
        let f = fixtures::m4a_two_covers(&[9u8; 16]);
        let b = crate::mp4::locate_audio(&f).unwrap();
        assert_eq!(b.audio_length, 16);
        let pics = crate::mp4::read_pictures(&f, usize::MAX);
        assert_eq!(pics.len(), 2);
        assert_eq!(pics[0].mime, "image/jpeg");
        assert_eq!(pics[0].data, [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]);
        assert_eq!(pics[1].mime, "image/png");
        assert_eq!(pics[1].data, [0x89, b'P', b'N', b'G', 4, 5]);
    }

    #[test]
    fn m4a_stco_offset_points_at_mdat_payload() {
        // The single stco chunk offset must be the absolute file position of the
        // mdat payload, not a placeholder 0 — otherwise a retag that shrinks the
        // moov underflows it and synthesis fails (see fixtures::m4a). Pin both the
        // value (out.len() - payload.len()) and where it is written (stco + 12).
        let payload = b"AUDIOAUDIO";
        let f = fixtures::m4a(payload);
        let expected = u32::try_from(f.len() - payload.len()).unwrap();
        let stco = f
            .windows(4)
            .position(|w| w == b"stco")
            .expect("stco present");
        // [stco][version/flags(4)][entry count(4)][offset(4)]
        let off = u32::from_be_bytes(f[stco + 12..stco + 16].try_into().unwrap());
        assert_eq!(off, expected);
        assert!(off > 0);
    }

    #[test]
    fn m4a_keyed_fixtures_carry_keyed_metadata_at_every_level() {
        // Both box orders: the iTunes title wins, the movie-level artist and
        // artwork, track-level setting and media-level comment fill in, three keyed
        // `meta`s exist, and the `stco` entry is the real payload offset.
        let payload = [1u8, 2, 3, 4, 5, 6, 7, 8];
        for f in [
            fixtures::m4a_keyed(&payload),
            fixtures::m4a_keyed_moov_last(&payload),
        ] {
            let scan = crate::mp4::read_structure(&f).unwrap();
            assert_eq!(
                &f[crate::convert::usize_from(scan.mdat_payload_offset)..][..payload.len()],
                payload
            );
            let mut tags = crate::mp4::read_tags(&f);
            tags.sort();
            let want: Vec<(String, String)> = [
                ("artist", "Keyed Artist"),
                ("comment", "Keyed Comment"),
                ("player.movie.audio.mute", "1"),
                ("title", "Orig M4A"),
            ]
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
            assert_eq!(tags, want);
            let pics = crate::mp4::read_pictures(&f, usize::MAX);
            assert_eq!(pics.len(), 1);
            assert_eq!(pics[0].mime, "image/png");
            assert_eq!(pics[0].data, b"\x89PNG\r\n\x1a\nkeyed-artwork");
            assert_eq!(crate::mp4::keyed_metas(&f).len(), 3);
            assert_eq!(
                crate::mp4::chunk_offsets(&scan.moov).unwrap(),
                vec![vec![scan.mdat_payload_offset]]
            );
        }
    }

    /// The whole file as an unsynthesized layout: everything before the `mdat`
    /// payload inline, then the payload as backing audio starting at `audio_at`.
    fn identity_layout(f: &[u8], audio_at: u64, audio_len: u64) -> RegionLayout {
        let head = f[..crate::convert::usize_from(audio_at)].to_vec();
        RegionLayout::validated(vec![
            Segment::Inline(head),
            Segment::BackingAudio {
                offset: audio_at,
                len: audio_len,
            },
        ])
        .unwrap()
    }

    #[test]
    fn mp4_single_metadata_system_holds_for_a_real_synthesis() {
        let f = fixtures::m4a_keyed(&[9u8; 16]);
        let scan = crate::mp4::read_structure(&f).unwrap();
        let tags = [crate::input::TagInput::new("title", "New")];
        let layout = crate::mp4::synthesize_layout(&scan, &tags, &[], &[]).unwrap();
        super::assert_mp4_single_metadata_system(&f, &scan, &layout);
    }

    #[test]
    #[should_panic(expected = "a QuickTime keyed-metadata meta survived synthesis")]
    fn mp4_single_metadata_system_rejects_surviving_keyed_metadata() {
        let f = fixtures::m4a_keyed(&[9u8; 16]);
        let scan = crate::mp4::read_structure(&f).unwrap();
        let layout = identity_layout(&f, scan.mdat_payload_offset, scan.mdat_payload_len);
        super::assert_mp4_single_metadata_system(&f, &scan, &layout);
    }

    #[test]
    #[should_panic(expected = "chunk offsets not shifted by the delta")]
    fn mp4_single_metadata_system_rejects_a_skewed_chunk_offset() {
        let f = fixtures::m4a(&[9u8; 16]);
        let scan = crate::mp4::read_structure(&f).unwrap();
        let mut skewed = f.clone();
        let entry = skewed.windows(4).position(|w| w == b"stco").unwrap() + 12;
        let v = u32::from_be_bytes(skewed[entry..entry + 4].try_into().unwrap()) + 1;
        skewed[entry..entry + 4].copy_from_slice(&v.to_be_bytes());
        let layout = identity_layout(&skewed, scan.mdat_payload_offset, scan.mdat_payload_len);
        super::assert_mp4_single_metadata_system(&f, &scan, &layout);
    }

    #[test]
    #[should_panic(expected = "served audio differs")]
    fn mp4_single_metadata_system_rejects_shifted_audio() {
        let f = fixtures::m4a(&[1u8, 2, 3, 4]);
        let scan = crate::mp4::read_structure(&f).unwrap();
        let head = f[..crate::convert::usize_from(scan.mdat_payload_offset)].to_vec();
        // One byte early: the served payload starts with the last mdat header byte.
        let layout = RegionLayout::validated(vec![
            Segment::Inline(head),
            Segment::BackingAudio {
                offset: scan.mdat_payload_offset - 1,
                len: scan.mdat_payload_len,
            },
        ])
        .unwrap();
        super::assert_mp4_single_metadata_system(&f, &scan, &layout);
    }

    #[test]
    fn wav_fixture_parses() {
        let f = fixtures::wav(&[0i16, 1, -1, 100, -100]);
        let b = crate::wav::locate_audio(&f).unwrap();
        assert_eq!(b.audio_length, 10);
    }

    #[test]
    fn mp3_fixture_parses() {
        let f = fixtures::mp3();
        crate::mp3::locate_audio(&f).unwrap();
    }

    #[test]
    fn mp3_with_binary_frame_parses_and_carries_binary_tag() {
        let f = fixtures::mp3_with_binary_frame();
        // The file is a well-formed MP3: locate_audio accepts it.
        let bounds = crate::mp3::locate_audio(&f).unwrap();
        assert!(bounds.audio_length >= 1);
        // It carries a binary (non-text, non-APIC) ID3 frame, so read_binary_tags
        // returns a non-empty opaque list — this is the synthesis path the seed
        // is meant to reach immediately.
        let (opaque, _promoted) = crate::mp3::read_binary_tags(&f);
        assert!(!opaque.is_empty(), "expected an opaque binary ID3 frame");
    }

    #[test]
    fn multi_tag_mp3_fixtures_are_the_layouts_they_name() {
        let audio = fixtures::MP3_FIXTURE_AUDIO;
        let run = fixtures::mp3_with_leading_tag_run();
        let b = crate::mp3::locate_audio(&run).unwrap();
        assert_eq!(b.audio_offset, (run.len() - audio.len()) as u64);
        assert_eq!(b.audio_length, audio.len() as u64);
        assert_eq!(b.id3v2_tags.len(), 2);

        let both = fixtures::mp3_with_front_and_back_tags();
        let b = crate::mp3::locate_audio(&both).unwrap();
        let start = usize::try_from(b.audio_offset).unwrap();
        assert_eq!(&both[start..start + audio.len()], audio);
        assert_eq!(b.audio_length, audio.len() as u64);
        assert!(both.ends_with(&fixtures::id3v1_trailer()));
        let back = &b.id3v2_tags[1];
        let back_end = usize::try_from(back.end).unwrap();
        assert_eq!(back_end, both.len() - 128, "the appended tag, before ID3v1");
        assert_eq!(&both[back_end - 10..back_end - 7], b"3DI");
        let tags = crate::mp3::read_metadata(&both, &both, both.len() as u64, &b).tags;
        assert_eq!(tags, vec![("title".to_string(), "Back Title".to_string())]);
    }

    #[test]
    fn ogg_fixture_parses() {
        let f = fixtures::ogg_opus();
        crate::ogg::locate_audio(&f).unwrap();
    }

    #[test]
    fn ogg_vorbis_fixture_is_recognized() {
        let f = fixtures::ogg_vorbis();
        let h = crate::ogg::read_header(&f).unwrap();
        assert_eq!(h.codec, crate::ogg::Codec::Vorbis);
        let scan = crate::ogg::locate_audio(&f).unwrap();
        assert!(scan.audio_length > 0, "audio must be non-empty");
    }

    #[test]
    fn ogg_flac_fixture_is_recognized() {
        let f = fixtures::ogg_flac();
        let h = crate::ogg::read_header(&f).unwrap();
        assert_eq!(h.codec, crate::ogg::Codec::OggFlac);
        let scan = crate::ogg::locate_audio(&f).unwrap();
        assert!(scan.audio_length > 0, "audio must be non-empty");
    }
}
