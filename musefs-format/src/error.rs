use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum FormatError {
    #[error("not a FLAC stream (missing fLaC marker)")]
    NotFlac,
    #[error("not an MP3 stream (no MPEG frame sync at the audio offset)")]
    NotMp3,
    /// AAC in ADTS frames, which a file named `.mp3` sometimes holds. Its header
    /// begins as an MPEG one does, so musefs used to take it for an MP3 (#826).
    #[error("unsupported audio: AAC (ADTS), not MP3")]
    Adts,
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
    /// A legal MP4 of a kind musefs does not serve, and which.
    #[error("unsupported MP4: {0}")]
    Mp4Unsupported(&'static str),
    #[error("not a supported WAV/RIFF file")]
    NotWav,
    /// The WAVE waveform is a `LIST('wavl')` of `data`/`slnt` chunks instead of
    /// one top-level `data` chunk. Legal RIFF, but no mainstream decoder plays
    /// it, so it is refused by name rather than as "not a WAV" (#769).
    #[error("unsupported WAV layout: waveform stored as LIST('wavl')")]
    WavWaveList,
    /// The `fmt ` chunk comes after `data`. RIFF requires it before the wave data,
    /// and the serve path reads it from there (#818).
    #[error("unsupported WAV layout: `fmt ` chunk after `data`")]
    WavFormatAfterData,
    /// `RF64` or `BW64`: a WAV over 4 GiB, its sizes in a `ds64` chunk.
    #[error("unsupported WAV: RF64/BW64 (64-bit sizes)")]
    Wav64,
    /// The page that ends the headers goes on with audio, which Vorbis, Opus and FLAC
    /// all forbid. musefs replaces header pages whole, so it would lose that audio
    /// (#819).
    #[error("unsupported Ogg: audio begins on the last header page")]
    OggSharedHeaderPage,
    /// The file contradicts itself about where its audio is, and which part of it a
    /// player goes by is anyone's guess. Not one of [`Self::is_unsupported`]'s: a file
    /// that is still being written can look like this.
    #[error("damaged file: {0}")]
    Damaged(&'static str),
    #[error("synthesized region layout violates producer invariants: {0}")]
    InvalidLayout(#[from] crate::layout::LayoutError),
    #[error("producer invariant violated: {0}")]
    ProducerBug(&'static str),
    #[error("failed to read art {art_id} bytes for synthesis")]
    ArtRead { art_id: i64 },
    #[error("DB-sourced {field} contains an embedded NUL byte (crafted or corrupt DB)")]
    EmbeddedNul { field: &'static str },
}

impl FormatError {
    /// Is the file one musefs understands and does not serve, rather than one it
    /// cannot make out? A scan counts the first `unsupported` and the other
    /// `unparseable`, and `revalidate --prune` may remove a track stored for the first.
    #[must_use]
    pub fn is_unsupported(&self) -> bool {
        matches!(
            self,
            Self::Adts
                | Self::Mp4Tracks(_)
                | Self::Mp4Unsupported(_)
                | Self::Mp4ChunkOffsets
                | Self::WavWaveList
                | Self::WavFormatAfterData
                | Self::Wav64
                | Self::OggSharedHeaderPage
        )
    }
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

    /// What `revalidate --prune` may act on: a verdict on what the file is. One that is cut
    /// short does not get it, but an M4A with zeros in its `moov` can, as when it is written
    /// again in place and that is not finished. The guide says so (#910).
    #[test]
    fn only_a_refusal_of_the_files_kind_is_unsupported() {
        use FormatError as E;
        for e in [
            E::Adts,
            E::Mp4Tracks(String::new()),
            E::Mp4ChunkOffsets,
            E::Mp4Unsupported(""),
            E::WavWaveList,
            E::WavFormatAfterData,
            E::Wav64,
            E::OggSharedHeaderPage,
        ] {
            assert!(e.is_unsupported(), "{e:?}");
            // The log line has to say so by itself.
            assert!(e.to_string().starts_with("unsupported "), "{e}");
        }
        for e in [
            E::NotFlac,
            E::NotMp3,
            E::NotMp4,
            E::NotWav,
            E::Malformed,
            E::Damaged(""),
            E::TooLarge,
        ] {
            assert!(!e.is_unsupported(), "{e:?}");
        }
    }
}
