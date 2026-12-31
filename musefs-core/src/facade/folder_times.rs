use std::time::{Duration, SystemTime};

use imbl::HashMap;

use crate::tree::VirtualTree;

/// When the entries of each folder last changed, which is the time that the mount reports
/// for it. An NFS client goes by that to tell whether the list it has is still good (#944).
#[derive(Clone)]
pub(super) struct FolderTimes {
    /// The time of every folder that is not in `changed`.
    pub mounted: SystemTime,
    changed: HashMap<u64, SystemTime>,
    /// The latest one given.
    last: SystemTime,
}

impl FolderTimes {
    pub fn new(mounted: SystemTime) -> FolderTimes {
        FolderTimes {
            mounted,
            changed: HashMap::new(),
            last: mounted,
        }
    }

    pub fn of(&self, inode: u64) -> SystemTime {
        self.changed.get(&inode).copied().unwrap_or(self.mounted)
    }

    /// The times once `tree` is out, in which the entries of `folders` have changed.
    ///
    /// They get one that is later than every one before, also if the clock says the same
    /// `now` as last time, or has been set back.
    pub fn after_change(
        &self,
        folders: &[u64],
        tree: &VirtualTree,
        now: SystemTime,
    ) -> FolderTimes {
        let mut next = self.clone();
        if folders.is_empty() {
            return next;
        }
        next.last = now.max(self.last + Duration::from_nanos(1));
        for &folder in folders {
            if tree.is_dir(folder) {
                next.changed.insert(folder, next.last);
            } else {
                next.changed.remove(&folder);
            }
        }
        next
    }

    /// How many folders have a time of their own.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.changed.len()
    }
}
