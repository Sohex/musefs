use std::collections::HashMap;
use std::sync::Arc;

use musefs_db::RenderKey;

/// Per-track state persisted between refreshes so unchanged tracks need no
/// re-render. `(content_version, extension)` is the render key (the only track-level
/// inputs to `Template::render`); `path` is the last rendered path, reused verbatim for
/// unchanged tracks. See SP2 Component 1/2.
///
/// `path` is refcounted because the entries a tree is built from hold it too, for as
/// long as the build takes. `Arc<str>` compares by value, so the equality this derives,
/// and through it the incremental-vs-fresh equivalence oracle, is unaffected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackRenderState {
    pub content_version: i64,
    pub extension: &'static str,
    pub path: Arc<str>,
}

/// The result of partitioning a changelog read against the previous snapshot.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ChangeSet {
    /// In both, render key differs (must re-render).
    pub changed: Vec<i64>,
    /// New ids (must render).
    pub added: Vec<i64>,
    /// Ids gone from the scan (must drop).
    pub removed: Vec<i64>,
}

/// Partition a changelog read against the previous snapshot. `prev_states` holds
/// the prior states of just the changelog ids (the caller extracts them under a
/// short snapshot lock); `keys` are the live render keys for those ids (absent =
/// no longer in `tracks`). An id that is neither live nor previously known —
/// added and deleted between polls — is pure churn and lands nowhere.
pub(crate) fn partition_changelog(
    prev_states: &HashMap<i64, TrackRenderState>,
    changelog_ids: &[i64],
    keys: &[RenderKey],
) -> ChangeSet {
    let live: HashMap<i64, (i64, &str)> =
        keys.iter().map(|&(id, cv, ext)| (id, (cv, ext))).collect();
    let mut cs = ChangeSet::default();
    for &id in changelog_ids {
        match (live.get(&id), prev_states.get(&id)) {
            (Some(&(cv, ext)), Some(s)) if s.content_version != cv || s.extension != ext => {
                cs.changed.push(id);
            }
            (Some(_), None) => cs.added.push(id),
            (None, Some(_)) => cs.removed.push(id),
            _ => {} // no-op (unchanged) or churn (added+removed between polls)
        }
    }
    cs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changelog_partition_classifies_changed_added_removed_and_churn() {
        let state = |cv: i64| TrackRenderState {
            content_version: cv,
            extension: "flac",
            path: "p".into(),
        };
        // prev knows 1 (cv 5), 2 (cv 1), 3 (cv 9).
        let prev_states: HashMap<i64, TrackRenderState> =
            [(1, state(5)), (2, state(1)), (3, state(9))].into();
        // Changelog mentioned 1,2,3,4,5. Live keys: 1 unchanged, 2 bumped, 4 new.
        // 3 is gone (removed); 5 was added+deleted between polls (pure churn).
        let changelog_ids = vec![1, 2, 3, 4, 5];
        let keys = vec![(1, 5, "flac"), (2, 2, "flac"), (4, 0, "flac")];
        let cs = partition_changelog(&prev_states, &changelog_ids, &keys);
        assert_eq!(cs.changed, vec![2]);
        assert_eq!(cs.added, vec![4]);
        assert_eq!(cs.removed, vec![3]); // churn id 5 is in neither output
    }
}
