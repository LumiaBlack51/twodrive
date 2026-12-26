use fuser::{FileAttr, FileType};
use std::collections::{HashMap, HashSet};
use std::fs::{self};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use twodrive_core::{FileRecord, MetadataEntry, normalize_cloud_path};

use crate::cache_io::{current_gid, current_uid};
use crate::filesystem::ROOT_INO;

#[derive(Debug, Clone, Default)]
struct References {
    lookups: u64,
    handles: u64,
}

// A cold lookup must give the kernel a number before the dispatcher runs
// again. Overlapping lookups and directory snapshots share that number,
// but only for the same parent and remote identity.
#[derive(Debug)]
pub(crate) struct LookupReservation {
    pub(crate) ino: u64,
    pub(crate) parent: u64,
    remote_id: OnceLock<String>,
}

impl LookupReservation {
    pub(crate) fn claim(&self, remote_id: &str) -> bool {
        self.remote_id.get_or_init(|| remote_id.to_owned()) == remote_id
    }
}

#[derive(Debug, Clone)]
pub(crate) struct InodeTable {
    next_ino: u64,
    reservations: HashMap<String, Weak<LookupReservation>>,
    pub(crate) revision: u64,
    pub(crate) path_by_ino: HashMap<u64, String>,
    pub(crate) ino_by_path: HashMap<String, u64>,
    pub(crate) record_by_ino: HashMap<u64, FileRecord>,
    // Only linked entries belong to these two indexes. A detached inode may
    // still have a cached record while the kernel or an open handle owns it.
    parent_by_ino: HashMap<u64, u64>,
    children_by_parent_ino: HashMap<u64, HashSet<u64>>,
    references: HashMap<u64, References>,
}

impl InodeTable {
    pub(crate) fn new(records: &[FileRecord]) -> Self {
        let mut table = Self {
            next_ino: ROOT_INO + 1,
            reservations: HashMap::new(),
            revision: 0,
            path_by_ino: HashMap::from([(ROOT_INO, "/".to_string())]),
            ino_by_path: HashMap::from([("/".to_string(), ROOT_INO)]),
            record_by_ino: HashMap::new(),
            parent_by_ino: HashMap::new(),
            children_by_parent_ino: HashMap::new(),
            references: HashMap::new(),
        };
        let mut records = records.to_vec();
        // A directory sorts before its descendants, so parent links can be
        // established while assigning monotonically increasing inode numbers.
        records.sort_by(|left, right| left.metadata.path.cmp(&right.metadata.path));
        for record in records {
            table.insert_or_update(record);
        }
        table
    }

    pub(crate) fn refresh_children(&mut self, parent_path: &str, records: Vec<FileRecord>) {
        let Some(parent) = self.ino_for_path(parent_path) else {
            return;
        };
        let mut previous = self
            .children_by_parent_ino
            .remove(&parent)
            .unwrap_or_default();
        for record in records {
            let ino = self.insert_or_update(record);
            previous.remove(&ino);
        }
        for ino in previous {
            self.remove_ino(ino);
        }
    }

    pub(crate) fn remember_lookup(&mut self, ino: u64) {
        self.references.entry(ino).or_default().lookups += 1;
    }

    pub(crate) fn forget(&mut self, ino: u64, nlookup: u64) {
        if let Some(counts) = self.references.get_mut(&ino) {
            counts.lookups = counts.lookups.saturating_sub(nlookup);
            self.reclaim(ino);
        }
    }

    pub(crate) fn open_handle(&mut self, ino: u64) {
        self.references.entry(ino).or_default().handles += 1;
    }

    pub(crate) fn close_handle(&mut self, ino: u64) {
        if let Some(counts) = self.references.get_mut(&ino) {
            counts.handles -= 1;
            self.reclaim(ino);
        }
    }

    fn reclaim(&mut self, ino: u64) {
        if self
            .references
            .get(&ino)
            .is_some_and(|r| r.lookups != 0 || r.handles != 0)
        {
            return;
        }
        self.references.remove(&ino);
        if ino != ROOT_INO && !self.parent_by_ino.contains_key(&ino) {
            self.path_by_ino.remove(&ino);
            self.record_by_ino.remove(&ino);
        }
    }

    pub(crate) fn path_for_ino(&self, ino: u64) -> Option<&str> {
        // A retained, replaced directory must not authorize lookups or
        // mutations below the new owner's path.
        let path = self.path_by_ino.get(&ino)?;
        (self.ino_by_path.get(path) == Some(&ino)).then_some(path)
    }

    pub(crate) fn ino_for_path(&self, path: &str) -> Option<u64> {
        self.ino_by_path.get(&normalize_cloud_path(path)).copied()
    }

    pub(crate) fn ino_for_remote_id(&self, remote_id: &str) -> Option<u64> {
        self.record_by_ino.iter().find_map(|(ino, record)| {
            (record.metadata.remote_id == remote_id && self.parent_by_ino.contains_key(ino))
                .then_some(*ino)
        })
    }

    pub(crate) fn record_for_ino(&self, ino: u64) -> Option<&FileRecord> {
        self.record_by_ino.get(&ino)
    }

    pub(crate) fn reserve_lookup(&mut self, parent: u64, path: &str) -> Arc<LookupReservation> {
        // Failed lookups and requests cancelled for sleep never send an
        // event. Their weak entries are pruned before the next reservation.
        self.reservations.retain(|_, slot| slot.strong_count() != 0);
        if let Some(slot) = self.reservations.get(path).and_then(Weak::upgrade)
            && slot.parent == parent
        {
            return slot;
        }
        let slot = Arc::new(LookupReservation {
            ino: self.next_ino,
            parent,
            remote_id: OnceLock::new(),
        });
        self.next_ino += 1;
        self.reservations
            .insert(path.to_owned(), Arc::downgrade(&slot));
        slot
    }

    pub(crate) fn insert_or_update(&mut self, record: FileRecord) -> u64 {
        let ino = self
            .ino_for_path(&record.metadata.path)
            .filter(|ino| {
                self.record_by_ino
                    .get(ino)
                    .is_some_and(|cached| cached.metadata.remote_id == record.metadata.remote_id)
            })
            .unwrap_or_else(|| {
                if let Some(slot) = self
                    .reservations
                    .get(&record.metadata.path)
                    .and_then(Weak::upgrade)
                    && self.path_for_ino(slot.parent) == Some(record.metadata.parent_path.as_str())
                    && slot.claim(&record.metadata.remote_id)
                {
                    return slot.ino;
                }
                let ino = self.next_ino;
                self.next_ino += 1;
                ino
            });
        self.bind(ino, record);
        ino
    }

    pub(crate) fn bind_reserved_lookup(&mut self, slot: &LookupReservation, record: FileRecord) {
        let path = &record.metadata.path;
        if self
            .reservations
            .get(path)
            .and_then(Weak::upgrade)
            .is_some_and(|pending| pending.ino == slot.ino)
        {
            self.bind(slot.ino, record);
        }
        // A concurrent snapshot may have bound this number already. Never
        // reattach it after replacement or overwrite a writer's current size.
        if self.parent_by_ino.contains_key(&slot.ino) {
            self.remember_lookup(slot.ino);
        }
    }

    pub(crate) fn replace_ino_record(&mut self, ino: u64, record: FileRecord) {
        // A late update from an old descriptor cannot reattach a retired
        // inode, even when the path has since acquired another owner.
        if self.parent_by_ino.contains_key(&ino) {
            self.bind(ino, record);
        }
    }

    fn bind(&mut self, ino: u64, record: FileRecord) {
        let path = &record.metadata.path;
        self.reservations.remove(path);
        self.revision = self.revision.wrapping_add(1);
        if let Some(&old) = self.ino_by_path.get(path)
            && old != ino
        {
            self.remove_ino(old);
        }
        let parent = parent_ino_for_path(&self.ino_by_path, path);
        if let Some(previous) = self.parent_by_ino.insert(ino, parent)
            && previous != parent
            && let Some(children) = self.children_by_parent_ino.get_mut(&previous)
        {
            children.remove(&ino);
        }
        self.children_by_parent_ino
            .entry(parent)
            .or_default()
            .insert(ino);
        if let Some(previous) = self.path_by_ino.insert(ino, path.clone())
            && previous != *path
            && self.ino_by_path.get(&previous) == Some(&ino)
        {
            self.ino_by_path.remove(&previous);
        }
        self.ino_by_path.insert(path.clone(), ino);
        self.record_by_ino.insert(ino, record);
    }

    pub(crate) fn set_size(&mut self, ino: u64, size: u64) {
        if let Some(record) = self.record_by_ino.get_mut(&ino) {
            record.metadata.size = record.metadata.size.max(size);
        }
    }

    pub(crate) fn replace_size(&mut self, ino: u64, size: u64) {
        if let Some(record) = self.record_by_ino.get_mut(&ino) {
            record.metadata.size = size;
        }
    }

    pub(crate) fn remove_ino(&mut self, ino: u64) {
        // Walk only the detached subtree, without recursing or scanning all
        // other directories for every disappearing child.
        let mut pending = vec![ino];
        while let Some(ino) = pending.pop() {
            let Some(parent) = self.parent_by_ino.remove(&ino) else {
                continue;
            };
            self.revision = self.revision.wrapping_add(1);
            if let Some(children) = self.children_by_parent_ino.get_mut(&parent) {
                children.remove(&ino);
            }
            if let Some(children) = self.children_by_parent_ino.remove(&ino) {
                pending.extend(children);
            }
            if let Some(path) = self.path_by_ino.get(&ino)
                && self.ino_by_path.get(path) == Some(&ino)
            {
                self.ino_by_path.remove(path);
            }
            self.reclaim(ino);
        }
    }

    pub(crate) fn children_for_ino(&self, ino: u64) -> Vec<(u64, FileRecord)> {
        let mut children: Vec<_> = self
            .children_by_parent_ino
            .get(&ino)
            .into_iter()
            .flatten()
            .filter_map(|ino| {
                self.record_by_ino
                    .get(ino)
                    .cloned()
                    .map(|record| (*ino, record))
            })
            .collect();
        // Sort once when building a directory snapshot, never on every file creation.
        sort_child_records(&mut children);
        children
    }

    pub(crate) fn parent_ino(&self, path: &str) -> Option<u64> {
        let path = normalize_cloud_path(path);
        if path == "/" {
            return Some(ROOT_INO);
        }

        let parent = match path.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(index) => path[..index].to_string(),
        };
        self.ino_for_path(&parent)
    }
}

pub(crate) fn parent_ino_for_path(ino_by_path: &HashMap<String, u64>, path: &str) -> u64 {
    let path = normalize_cloud_path(path);
    if path == "/" {
        return ROOT_INO;
    }

    let parent = match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(index) => path[..index].to_string(),
    };
    ino_by_path.get(&parent).copied().unwrap_or(ROOT_INO)
}

pub(crate) fn attr_for_record(ino: u64, record: &FileRecord) -> FileAttr {
    let kind = file_type(&record.metadata);
    let size = if record.metadata.is_dir {
        0
    } else {
        record.metadata.size
    };
    let time = unix_time(record.metadata.modified_unix);

    FileAttr {
        ino,
        size,
        blocks: size.div_ceil(512),
        atime: time,
        mtime: time,
        ctime: time,
        crtime: time,
        kind,
        perm: record
            .local_mode
            .unwrap_or(if record.metadata.is_dir { 0o755 } else { 0o644 }),
        nlink: if record.metadata.is_dir { 2 } else { 1 },
        uid: current_uid(),
        gid: current_gid(),
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

pub(crate) fn unlinked_file_attr(ino: u64, file: &fs::File) -> Option<FileAttr> {
    let metadata = file.metadata().ok()?;
    let mut attr = root_attr();
    attr.ino = ino;
    attr.size = metadata.len();
    attr.blocks = attr.size.div_ceil(512);
    attr.kind = FileType::RegularFile;
    attr.perm = 0o644;
    attr.nlink = 0;
    attr.atime = metadata.accessed().unwrap_or(UNIX_EPOCH);
    attr.mtime = metadata.modified().unwrap_or(UNIX_EPOCH);
    attr.ctime = attr.mtime;
    attr.crtime = metadata.created().unwrap_or(UNIX_EPOCH);
    Some(attr)
}

pub(crate) fn root_attr() -> FileAttr {
    let time = SystemTime::now();
    FileAttr {
        ino: ROOT_INO,
        size: 0,
        blocks: 0,
        atime: time,
        mtime: time,
        ctime: time,
        crtime: time,
        kind: FileType::Directory,
        perm: 0o755,
        nlink: 2,
        uid: current_uid(),
        gid: current_gid(),
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

pub(crate) fn file_type(entry: &MetadataEntry) -> FileType {
    if entry.is_dir {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}

pub(crate) fn unix_time(seconds: i64) -> SystemTime {
    if seconds >= 0 {
        UNIX_EPOCH + Duration::from_secs(seconds as u64)
    } else {
        UNIX_EPOCH
    }
}

pub(crate) fn sort_child_records(children: &mut [(u64, FileRecord)]) {
    children.sort_by(|(_, left), (_, right)| {
        right
            .metadata
            .is_dir
            .cmp(&left.metadata.is_dir)
            .then_with(|| {
                left.metadata
                    .name
                    .to_lowercase()
                    .cmp(&right.metadata.name.to_lowercase())
            })
            .then_with(|| left.metadata.name.cmp(&right.metadata.name))
    });
}
