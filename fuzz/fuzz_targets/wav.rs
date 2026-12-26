#![no_main]
use arbitrary::Unstructured;
use libfuzzer_sys::fuzz_target;
use musefs_format::{fuzz_check::assert_backing_covers_audio, wav};
use musefs_fuzz::{MAX_INPUT, arb_arts, arb_tags};

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }
    let _ = wav::read_tags(data);
    let _ = wav::read_pictures(data);
    let scan = match wav::read_structure(data) {
        Ok(s) => s,
        Err(_) => return,
    };
    let bounds = match wav::locate_audio(data) {
        Ok(b) => b,
        Err(_) => return,
    };
    // Seeking past the audio comes to the same.
    let len = data.len() as u64;
    let found = wav::read_without_audio(&mut std::io::Cursor::new(data), len, u64::MAX)
        .expect("what the whole buffer gave");
    assert_eq!(found.bounds, bounds, "wav bounds differ");
    assert_eq!(wav::read_tags(&found.metadata), wav::read_tags(data));
    assert_eq!(wav::read_pictures(&found.metadata), wav::read_pictures(data));
    let mut u = Unstructured::new(data);
    let tags = arb_tags(&mut u).unwrap_or_default();
    let arts = arb_arts(&mut u).unwrap_or_default();
    if let Ok(layout) = wav::synthesize_layout(
        &scan,
        bounds.audio_offset,
        bounds.audio_length,
        &tags,
        &[],
        &arts,
    ) {
        assert_backing_covers_audio(bounds.audio_offset, bounds.audio_length, &layout);
    }
});
