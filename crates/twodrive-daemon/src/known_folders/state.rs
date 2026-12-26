use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use twodrive_core::now_unix;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct KnownFolderRoot {
    pub(super) local: PathBuf,
    pub(super) remote: String,
}

#[derive(Debug, Clone)]
pub(super) struct KnownFolderUploadJob {
    pub(super) local_path: PathBuf,
    pub(super) remote_path: String,
    pub(super) snapshot: FileSnapshot,
}

// A redirected job and a paused job can refer to the same local file.
pub(super) type UploadKey = (String, String);

impl KnownFolderUploadJob {
    pub(super) fn key(&self) -> UploadKey {
        (
            self.local_path.to_string_lossy().into_owned(),
            self.remote_path.clone(),
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct KnownFolderState {
    // A missed initial baseline retains its original Unix nanosecond cutoff.
    // Ordinary scans use None and must enqueue newly discovered files.
    pub(super) scan_errors: HashMap<(KnownFolderRoot, PathBuf), Option<i64>>,
    pub(super) watch_repairs: HashSet<(KnownFolderRoot, PathBuf)>,
    pub(super) scan_errors_changed: bool,
    pub(super) adopted: HashSet<UploadKey>,
    pub(super) rate_deferred: bool,
    pub(super) paused_count: usize,
    pub(super) rate: std::sync::Arc<std::sync::Mutex<super::rate::UploadRate>>,
    pub(super) storage: Option<rusqlite::Connection>,
    pub(super) baseline_initialized: bool,
    pub(super) files: HashMap<UploadKey, FileSnapshot>,
    pub(super) pending: HashMap<UploadKey, FileSnapshot>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct LegacyState {
    pub(super) baseline_initialized: bool,
    pub(super) files: HashMap<String, FileSnapshot>,
    pub(super) pending: HashMap<String, PendingKnownFolderUpload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PendingKnownFolderUpload {
    pub(super) remote_path: String,
    pub(super) snapshot: FileSnapshot,
}

impl KnownFolderState {
    pub(super) fn remove_path(&mut self, root: &KnownFolderRoot, path: &Path) {
        // A deletion in one mapping must not consume a different paused job.
        let keep = |(local, remote): &UploadKey, _: &mut FileSnapshot| {
            let local = Path::new(local);
            !local.starts_with(path)
                || !super::scan::remote_path_for(root, local).is_ok_and(|target| &target == remote)
        };
        self.files.retain(keep);
        self.pending.retain(keep);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileSnapshot {
    pub(super) size: u64,
    pub(super) modified_unix: i64,
    #[serde(default = "unknown_nanos")]
    pub(super) modified_nanos: u32,
    // Legacy rows did not capture identity. Keep NULL distinct from a genuine
    // all-zero timestamp and do not assume a signed SQLite integer fits an inode.
    #[serde(default)]
    pub(super) change_stamp: Option<String>,
}

// Reserve a value outside the subsecond range. Zero is a real timestamp,
// and a source may still be offline when importing a seconds-only JSON file.
pub(super) const UNKNOWN_NANOS: u32 = 1_000_000_000;
fn unknown_nanos() -> u32 {
    UNKNOWN_NANOS
}

impl FileSnapshot {
    pub(super) fn matches_legacy(&self, current: &Self) -> bool {
        self.change_stamp.is_none()
            && self.size == current.size
            && self.modified_unix == current.modified_unix
            && (self.modified_nanos == UNKNOWN_NANOS
                || self.modified_nanos == current.modified_nanos)
    }

    pub(super) fn from_metadata(metadata: &fs::Metadata) -> Self {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        #[cfg(unix)]
        let change_stamp = {
            use std::os::unix::fs::MetadataExt;
            Some(format!(
                "{}:{}:{}:{}",
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec()
            ))
        };
        #[cfg(not(unix))]
        let change_stamp = None;
        Self {
            change_stamp,
            size: metadata.len(),
            modified_unix: modified
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or_else(now_unix),
            modified_nanos: modified
                .map(|duration| duration.subsec_nanos())
                .unwrap_or(0),
        }
    }
}
