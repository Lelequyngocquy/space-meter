use crate::model::{Frn, RawUsnRecord};
use crate::ntfs::usn::reasons;
use std::collections::HashMap;

/// Coalesced per-FRN mutation summary computed from a batch of raw USN records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoalescedFrnChange {
    pub frn: Frn,
    pub initial_parent: Option<Frn>,
    pub latest_parent: Frn,
    pub latest_name: String,
    pub is_dir: bool,
    pub is_reparse_point: bool,
    pub created: bool,
    pub deleted: bool,
    pub closed: bool,
    pub data_mutated: bool,
    pub renamed: bool,
    pub hardlink_changed: bool,
    pub last_timestamp: i64,
}

impl CoalescedFrnChange {
    /// Returns true if the file was mutated while staying open without a matching close event.
    pub const fn is_dirty_open(&self) -> bool {
        self.data_mutated && !self.closed && !self.deleted && !self.is_dir
    }
}

/// Coalesces raw USN records by FRN and cancels transient CREATE+DELETE pairs in-memory.
pub fn coalesce_usn_records(records: &[RawUsnRecord]) -> (Vec<CoalescedFrnChange>, usize) {
    let mut map: HashMap<Frn, CoalescedFrnChange> = HashMap::new();
    for rec in records {
        let is_dir = (rec.file_attributes & reasons::ATTR_DIRECTORY) != 0;
        let is_reparse = (rec.file_attributes & reasons::ATTR_REPARSE_POINT) != 0;
        let entry = map.entry(rec.frn).or_insert_with(|| CoalescedFrnChange {
            frn: rec.frn,
            initial_parent: None,
            latest_parent: rec.parent_frn,
            latest_name: rec.file_name.clone(),
            is_dir,
            is_reparse_point: is_reparse,
            created: false,
            deleted: false,
            closed: false,
            data_mutated: false,
            renamed: false,
            hardlink_changed: false,
            last_timestamp: rec.timestamp_unix,
        });
        if (rec.reason & reasons::RENAME_OLD_NAME) != 0 && entry.initial_parent.is_none() {
            entry.initial_parent = Some(rec.parent_frn);
            entry.renamed = true;
        }
        if (rec.reason & reasons::RENAME_NEW_NAME) != 0 {
            entry.renamed = true;
            entry.latest_parent = rec.parent_frn;
            entry.latest_name = rec.file_name.clone();
        } else if (rec.reason & reasons::RENAME_OLD_NAME) == 0 {
            entry.latest_parent = rec.parent_frn;
            if !rec.file_name.is_empty() {
                entry.latest_name = rec.file_name.clone();
            }
        }
        if (rec.reason & reasons::FILE_CREATE) != 0 {
            entry.created = true;
        }
        if (rec.reason & reasons::FILE_DELETE) != 0 {
            entry.deleted = true;
        }
        if (rec.reason & reasons::CLOSE) != 0 {
            entry.closed = true;
        }
        if (rec.reason & reasons::SIZE_MUTATION_MASK) != 0 {
            entry.data_mutated = true;
        }
        if (rec.reason & reasons::HARD_LINK_CHANGE) != 0 {
            entry.hardlink_changed = true;
        }
        entry.is_dir = is_dir;
        entry.is_reparse_point = is_reparse;
        entry.last_timestamp = entry.last_timestamp.max(rec.timestamp_unix);
    }
    let mut coalesced = Vec::with_capacity(map.len());
    let mut cancelled_transient = 0usize;
    for (_, change) in map {
        if change.is_dir && change.is_reparse_point {
            continue;
        }
        if change.created && change.deleted {
            cancelled_transient += 1;
            continue;
        }
        coalesced.push(change);
    }
    (coalesced, cancelled_transient)
}

/// Returns true if a filename matches always-probed long-lived system or virtual-disk files.
pub fn is_watched_long_lived_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    matches!(lower.as_str(), "pagefile.sys" | "hiberfil.sys" | "swapfile.sys") || lower.ends_with(".vhdx") || lower.ends_with(".vmdk")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(frn: u64, parent: u64, name: &str, reason: u32, attrs: u32) -> RawUsnRecord {
        RawUsnRecord { usn: 100, timestamp_unix: 1000, frn: Frn(frn), parent_frn: Frn(parent), reason, file_attributes: attrs, file_name: name.to_string() }
    }

    #[test]
    fn cancels_transient_create_delete_and_flags_dirty_open_files() {
        let records = vec![
            mk(10, 5, "temp.obj", reasons::FILE_CREATE, 0x20),
            mk(10, 5, "temp.obj", reasons::DATA_EXTEND, 0x20),
            mk(10, 5, "temp.obj", reasons::FILE_DELETE | reasons::CLOSE, 0x20),
            mk(20, 6, "ext4.vhdx", reasons::DATA_EXTEND, 0x20),
            mk(30, 5, "MyLink", reasons::FILE_CREATE, reasons::ATTR_DIRECTORY | reasons::ATTR_REPARSE_POINT),
        ];
        let (changes, cancelled) = coalesce_usn_records(&records);
        assert_eq!(cancelled, 1);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].frn, Frn(20));
        assert!(changes[0].is_dirty_open());
        assert!(is_watched_long_lived_file("ext4.vhdx"));
        assert!(is_watched_long_lived_file("PAGEFILE.SYS"));
    }

    #[test]
    fn preserves_old_and_new_parent_on_move_rename() {
        let records = vec![
            mk(50, 100, "movie.mkv", reasons::RENAME_OLD_NAME, 0x20),
            mk(50, 200, "movie_renamed.mkv", reasons::RENAME_NEW_NAME | reasons::CLOSE, 0x20),
        ];
        let (changes, _) = coalesce_usn_records(&records);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].initial_parent, Some(Frn(100)));
        assert_eq!(changes[0].latest_parent, Frn(200));
        assert_eq!(changes[0].latest_name, "movie_renamed.mkv");
        assert!(changes[0].renamed);
    }
}
