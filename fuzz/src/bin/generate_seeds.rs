use musefs_format::fuzz_check::fixtures;
use std::fs;
use std::path::Path;

fn write(target: &str, name: &str, bytes: &[u8]) {
    // Root the corpus path at the fuzz crate (CARGO_MANIFEST_DIR) so the
    // generator works regardless of the caller's working directory.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("corpus")
        .join(target);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), bytes).unwrap();
}

fn main() {
    write("flac", "seed0", &fixtures::flac(&[1, 2, 3, 4, 5, 6, 7, 8]));
    // A FLAC behind an ID3v2 tag (#602): the ID3-skip path is only reachable
    // through a valid `ID3` header and synchsafe size, which the fuzzer is
    // unlikely to mutate its way to from seed0.
    write(
        "flac",
        "seed_id3_prefix",
        &fixtures::flac_with_leading_id3(&[1, 2, 3, 4, 5, 6, 7, 8]),
    );
    write("mp3", "seed0", &fixtures::mp3());
    // An MP3 seed that already carries a binary GEOB ID3 frame, so the binary-tag
    // synthesis path gets immediate coverage instead of waiting for the fuzzer to
    // mutate its way to a non-empty arb_binary_tags from the empty-tag seed0.
    write("mp3", "seed_binary", &fixtures::mp3_with_binary_frame());
    // #767/#768: a run of prepended tags, and tags at both ends plus an ID3v1
    // trailer. The leading-run walk and the backwards footer walk then start
    // from valid structures, instead of waiting for the fuzzer to forge a
    // footer whose header copy matches at the offset its size gives.
    write("mp3", "seed_leading_run", &fixtures::mp3_with_leading_tag_run());
    write(
        "mp3",
        "seed_front_and_back",
        &fixtures::mp3_with_front_and_back_tags(),
    );
    // An ID3v1 tag behind a frame that ends where it starts.
    let trailed = [&fixtures::flac_frame(20)[..], &fixtures::id3v1_trailer()].concat();
    write("flac", "seed_id3_both_ends", &fixtures::flac_with_leading_id3(&trailed));
    // Padding and an APE tag in front of the audio, then two whole frames, which a
    // search has to find (#808).
    let frame = [&[0xFFu8, 0xFB, 0x90, 0x00][..], &[0xAB; 413]].concat();
    let ape = fixtures::ape_tag("Title", "Stale");
    write("mp3", "seed_ape_and_padding", &[&[0; 9][..], &ape, &frame, &frame].concat());
    write("mp4", "seed0", &fixtures::m4a(&[9u8; 32]));
    // Tags appended to an M4A (#807), and in front of the formats that have no place
    // for one there (#809).
    let id3 = fixtures::id3v24_text_tag(&[("title", "Stale")]);
    let v1 = fixtures::id3v1_trailer();
    let bare = fixtures::ape_tag_without_header("Title", "Stale");
    write(
        "mp4",
        "seed_appended_tags",
        &[&fixtures::m4a(&[9u8; 32])[..], &id3, &ape, &bare, &v1].concat(),
    );
    write("ogg", "seed_leading_id3", &[&id3[..], &fixtures::ogg_opus(), &v1].concat());
    write("wav", "seed_leading_id3", &[&id3[..], &fixtures::wav(&[0i16, 1, -1, 100])].concat());
    // m4a seed with a larger mdat payload: the extra bytes lengthen `data` so the
    // fuzz target's `Unstructured` yields non-empty arb_binary_tags/arb_arts, while
    // keeping the file well-formed (trailing bytes after `mdat` would make
    // read_structure reject it, skipping synthesize_layout entirely).
    write("mp4", "seed_binary", &fixtures::m4a(&[0x01; 96]));
    // Multi-art seed: a covr atom with two `data` children reaches the
    // read_pictures inner loop from the corpus, not only via mutation.
    write(
        "mp4",
        "seed_two_covers",
        &fixtures::m4a_two_covers(&[9u8; 32]),
    );
    // QuickTime keyed metadata (#771) at the movie, track and media levels: the
    // `keys` table and index-typed `ilst` are unreachable by mutation from seed0,
    // and the trak/mdia rebuild in synthesis only runs when a keyed `meta` exists.
    write("mp4", "seed_keyed", &fixtures::m4a_keyed(&[9u8; 32]));
    write("ogg", "seed0", &fixtures::ogg_opus());
    write("ogg_page", "seed0", &fixtures::ogg_opus());
    write("vorbiscomment", "seed0", &fixtures::ogg_opus());
    write(
        "wav",
        "seed0",
        &fixtures::wav(&[0i16, 1, -1, 100, -100, 32767, -32768]),
    );
    // serve target: one seed per covered format selector. Byte 0 picks the format
    // (int_in_range(0..=6)); the trailing bytes drive tags/art + read windows.
    for (name, sel) in [
        ("seed_flac", 0u8),
        ("seed_wav", 1u8),
        ("seed_mp3", 2u8),
        ("seed_m4a", 3u8),
        ("seed_opus", 6u8),
    ] {
        write(
            "serve",
            name,
            &[sel, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77],
        );
    }
    println!("seeds written under fuzz/corpus/");
}
