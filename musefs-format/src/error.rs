use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum FormatError {
    #[error("not a FLAC stream (missing fLaC marker)")]
    NotFlac,
    #[error("not an MP3 stream (no MPEG frame sync at the audio offset)")]
    NotMp3,
    #[error("truncated or malformed metadata")]
    Malformed,
    #[error("synthesized metadata exceeds the format's size limit")]
    TooLarge,
    #[error("not a supported MP4/M4A file")]
    NotMp4,
    /// The `moov` holds a track layout musefs cannot serve. Distinct from
    /// [`FormatError::NotMp4`] so the scan log names the handler types found
    /// rather than reporting a bare "unparseable" (#672).
    #[error("unsupported MP4 track layout: {0}")]
    Mp4Tracks(String),
    /// A track of the `moov` has no chunk-offset table, or one longer than its box.
    /// Synthesis moves the audio, so it could not say where. Distinct from
    /// [`FormatError::Malformed`] so that `revalidate --prune` can remove a track
    /// stored for such a file.
    #[error("unsupported MP4: a track's chunk-offset table is missing or incomplete")]
    Mp4ChunkOffsets,
    #[error("not a supported WAV/RIFF file")]
    NotWav,
    /// The WAVE waveform is a `LIST('wavl')` of `data`/`slnt` chunks instead of
    /// one top-level `data` chunk. Legal RIFF, but no mainstream decoder plays
    /// it, so it is refused by name rather than as "not a WAV" (#769).
    #[error("unsupported WAV layout: waveform stored as LIST('wavl')")]
    WavWaveList,
    #[error("synthesized region layout violates producer invariants: {0}")]
    InvalidLayout(#[from] crate::layout::LayoutError),
    #[error("producer invariant violated: {0}")]
    ProducerBug(&'static str),
    #[error("failed to read art {art_id} bytes for synthesis")]
    ArtRead { art_id: i64 },
    #[error("DB-sourced {field} contains an embedded NUL byte (crafted or corrupt DB)")]
    EmbeddedNul { field: &'static str },
}

pub type Result<T> = std::result::Result<T, FormatError>;

#[cfg(test)]
mod tests {
    use super::FormatError;
    use crate::layout::LayoutError;

    #[test]
    fn invalid_layout_carries_inner_layout_error() {
        let e: FormatError = LayoutError::EmptySegment.into();
        assert!(matches!(
            e,
            FormatError::InvalidLayout(LayoutError::EmptySegment)
        ));
        // Display includes the inner reason, not just a generic string.
        assert!(e.to_string().contains("zero length"));
    }

    #[test]
    fn producer_bug_carries_reason() {
        let e = FormatError::ProducerBug("no leading Inline");
        assert!(e.to_string().contains("no leading Inline"));
    }
}
