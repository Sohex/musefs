//! The musefs integration layer: scanning a library into the store
//! ([`scan_directory_with`]), the virtual tree of re-tagged paths ([`VirtualTree`]),
//! and serving any byte range of a synthesized file ([`read_at`]), behind the
//! [`Musefs`] facade the FUSE adapter drives.

mod byte_budget;
mod db_pool;
mod error;
mod exclude;
mod facade;
pub mod freshness;
mod lock;
mod mapping;
pub mod metrics;
mod ogg_index;
mod readahead;
mod reader;
mod refresh_diff;
mod scan;
mod telemetry;
mod template;
mod tree;
pub mod warn_limit;

pub use db_pool::DbPool;
pub use error::{CoreError, Result};
pub use exclude::Exclusions;
pub use facade::{
    Attr, DetachedHandle, Fh, Invalidation, Mode, MountConfig, Musefs, PassthroughFd, TreeSnapshot,
    VirtualMtime,
};
pub use musefs_db::convert;
pub use readahead::{BackingReader, ReadAhead, ReadAheadPool};
pub use reader::{HeaderCache, HeldBytes, ResolvedFile, read_at, read_at_with_file};
pub use scan::{
    ChecksumTier, MatchStrictness, MovedTrack, OfTarget, ProgressSink, PruneReason, PrunedTrack,
    RevalidateStats, ScanOptions, ScanProgress, ScanStats, preview_prune, preview_prune_all,
    revalidate_all, revalidate_with, scan_all, scan_directory_with,
};
#[cfg(any(test, feature = "test-support"))]
pub use scan::{revalidate, scan_directory, scan_directory_full_oracle};
pub use telemetry::{
    AllocatorStats, CoreTelemetry, FuseTelemetry, PassthroughTelemetry, ProcessStats,
    process_stats, render_prometheus,
};
pub use template::{Template, TemplateError};
pub use tree::{
    InodeAllocator, METRICS_DIR_NAME, Node, NodeKind, RESERVED_ROOT_NAMES, SPOTLIGHT_MARKER_NAME,
    VirtualTree,
};

#[cfg(test)]
mod cross_layer_caps {
    #[test]
    fn structural_body_cap_matches_flac_block_limit() {
        assert_eq!(
            u64::try_from(musefs_db::limits::MAX_STRUCTURAL_BODY_LEN).unwrap(),
            musefs_format::flac::MAX_BLOCK_BODY,
            "db structural body cap must equal FLAC's 24-bit block limit",
        );
    }

    /// `python-musefs` gets these from the store's crate, which cannot see the formats.
    #[test]
    fn whole_tag_caps_match_the_formats() {
        assert_eq!(
            u64::try_from(musefs_db::limits::MAX_FLAC_COMMENT_BYTES).unwrap(),
            musefs_format::flac::MAX_BLOCK_BODY,
        );
        assert_eq!(
            u64::try_from(musefs_db::limits::MAX_ID3_TAG_BYTES).unwrap(),
            musefs_format::mp3::MAX_TAG_BODY,
        );
    }

    /// The scanner fails a file whose art or binary tag is over these caps, so that
    /// the store's `CHECK` never has to refuse the row. Each layer writes its own.
    #[test]
    fn scan_payload_caps_match_the_store() {
        assert_eq!(
            i64::try_from(crate::scan::MAX_ART_BYTES).unwrap(),
            musefs_db::limits::MAX_ART_BYTES,
        );
        assert_eq!(
            i64::try_from(crate::scan::MAX_BINARY_TAG_BYTES).unwrap(),
            musefs_db::limits::MAX_BINARY_TAG_BYTES,
        );
    }

    /// #644 put the `tags.value` cap *at* FLAC's block ceiling rather than below
    /// it, and that equality is load-bearing twice over. It is why the cap can
    /// be described as inherited from the format rather than invented, and it is
    /// what makes an over-cap tag structurally unreachable through a legal FLAC:
    /// the whole `VORBIS_COMMENT` body is length-prefixed with 24 bits, so no
    /// comment inside it can exceed the cap. Drop the cap below this and the
    /// crash class #644 reported becomes reachable again for stock FLAC files.
    #[test]
    fn tag_value_cap_is_not_below_the_flac_block_limit() {
        assert!(
            u64::try_from(musefs_db::limits::MAX_TAG_VALUE_LEN).unwrap()
                >= musefs_format::flac::MAX_BLOCK_BODY,
            "a legal FLAC comment must never be too large for the store to hold",
        );
    }
}
