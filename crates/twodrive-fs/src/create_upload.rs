//! Reconcile an uncertain first upload without turning a name lookup into a PUT.
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;
use twodrive_backend::CloudBackend;
use twodrive_core::{Database, FileRecord, FileState, MetadataEntry};

// Preserve the timestamp used for resumable uploads. Close the writer and
// keep the temporary name scoped to this attempt, including provider errors.
fn freeze_snapshot(
    snapshot: tempfile::NamedTempFile,
    modified: std::time::SystemTime,
) -> anyhow::Result<tempfile::TempPath> {
    snapshot.as_file().set_modified(modified)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        snapshot
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o400))?;
    }
    Ok(snapshot.into_temp_path())
}

pub(crate) fn overwrite_still_claimed(db: &Database, record: &FileRecord) -> anyhow::Result<bool> {
    Ok(db
        .get_by_remote_id(&record.metadata.remote_id)?
        .is_some_and(|current| {
            current.state == FileState::Uploading
                && current.cloud_remote_id == record.cloud_remote_id
                && current.cache_path == record.cache_path
                && current.metadata == record.metadata
        }))
}

/// A provider may open the source only after a token refresh or a retry.
/// An editor can reopen this same cache while the older upload is in flight.
pub(crate) fn overwrite_snapshot(
    db: &Database,
    record: &FileRecord,
    cache: &Path,
    mut source: &File,
) -> anyhow::Result<tempfile::TempPath> {
    let parent = cache
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing cache directory"))?;
    let mut snapshot = tempfile::NamedTempFile::new_in(parent)?;
    let before = source.metadata()?;
    source.rewind()?;
    // No create digest is needed for a versioned overwrite. File-to-file
    // copy lets the OS offload the copy on supporting filesystems.
    let copied = std::io::copy(&mut source, snapshot.as_file_mut())?;
    let after = source.metadata()?;
    anyhow::ensure!(
        before.len() == copied
            && after.len() == copied
            && before.modified()? == after.modified()?,
        "source changed during overwrite snapshot"
    );
    // The per-item worker lock excludes other upload claims. A writer must
    // have left Uploading before changing bytes, even for same-size saves.
    anyhow::ensure!(
        overwrite_still_claimed(db, record)?,
        "overwrite claim changed before sending"
    );
    freeze_snapshot(snapshot, before.modified()?)
}

#[derive(Debug)]
pub(crate) struct NameCollision;
impl std::fmt::Display for NameCollision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another cloud item already occupies the create destination")
    }
}
impl std::error::Error for NameCollision {}

/// Matching bytes can settle a live local edit. Only a response to a write
/// can identify a remote object for destructive cleanup.
pub(crate) enum UploadReceipt {
    Provider(MetadataEntry),
    Reconciled(MetadataEntry),
}

impl UploadReceipt {
    pub fn into_parts(self) -> (MetadataEntry, bool) {
        match self {
            Self::Provider(entry) => (entry, true),
            Self::Reconciled(entry) => (entry, false),
        }
    }
}

pub(crate) struct CreateClaim<'a> {
    pub db: &'a Database,
    pub local_id: &'a str,
    pub path: &'a str,
    pub cache: &'a Path,
    pub deleting: bool,
}

impl CreateClaim<'_> {
    pub fn upload<B: CloudBackend>(
        &self,
        backend: &B,
        mut source: &File,
        occupied: Option<MetadataEntry>,
        send: impl FnOnce(&Path) -> anyhow::Result<MetadataEntry>,
    ) -> anyhow::Result<UploadReceipt> {
        anyhow::ensure!(
            !self.deleting || occupied.is_none(),
            "unconfirmed create at deletion target; retaining pending deletion"
        );
        // The provider accepts a path and can reopen it after the intent is
        // durable. Stage the exact bytes fed into the hash, not a second read.
        let mut snapshot = if occupied.is_none() {
            let parent = self
                .cache
                .parent()
                .ok_or_else(|| anyhow::anyhow!("missing cache directory"))?;
            Some(tempfile::NamedTempFile::new_in(parent)?)
        } else {
            None
        };
        let before = source.metadata()?;
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 128 * 1024];
        let mut size = 0u64;
        source.rewind()?;
        loop {
            let read = source.read(&mut buf)?;
            if read == 0 {
                break;
            }
            if let Some(snapshot) = &mut snapshot {
                snapshot.write_all(&buf[..read])?;
            }
            hash.update(&buf[..read]);
            size += read as u64;
        }
        let after = source.metadata()?;
        anyhow::ensure!(
            before.len() == size
                && after.len() == size
                && before.modified()? == after.modified()?,
            "source changed during create snapshot"
        );
        let digest = format!("{:x}", hash.finalize());
        let remote = if let Some(remote) = occupied {
            remote
        } else {
            let snapshot = snapshot.ok_or_else(|| anyhow::anyhow!("missing create snapshot"))?;
            let snapshot = freeze_snapshot(snapshot, before.modified()?)?;
            self.db.record_create_intent(
                self.local_id,
                self.path,
                self.cache,
                &digest,
                self.deleting,
            )?;
            let result = send(&snapshot);
            if result
                .as_ref()
                .is_err_and(|err| backend.is_conflict_error(err))
            {
                // This request was rejected. Even matching bytes at that
                // name do not constitute a receipt for the rejected create.
                self.db
                    .reject_create_intent(self.local_id, self.path, self.cache, &digest)?;
            }
            return result.map(UploadReceipt::Provider);
        };
        if remote.is_dir
            || remote.size != size
            || remote.etag.trim().is_empty()
            || remote.path != self.path
            || !self.db.has_create_intent(
                self.local_id,
                self.path,
                self.cache,
                &digest,
                self.deleting,
            )?
        {
            return Err(NameCollision.into());
        }
        // Never infer ownership from a name, length, or timestamp. Recheck
        // the version after streaming the remote bytes and before binding.
        let mut cloud_hash = Sha256::new();
        let downloaded =
            backend.download_to(&remote.remote_id, &mut cloud_hash, &mut |_| Ok(()))?;
        if downloaded != size || format!("{:x}", cloud_hash.finalize()) != digest {
            return Err(NameCollision.into());
        }
        anyhow::ensure!(
            backend
                .get_metadata_by_path(self.path)?
                .is_some_and(|entry| !entry.is_dir
                    && entry.remote_id == remote.remote_id
                    && entry.etag == remote.etag
                    && entry.size == size)
                && self.db.has_create_intent(
                    self.local_id,
                    self.path,
                    self.cache,
                    &digest,
                    self.deleting
                )?,
            "uncertain upload changed during reconciliation"
        );
        Ok(UploadReceipt::Reconciled(remote))
    }

    pub fn upload_cache<B: CloudBackend>(
        &self,
        backend: &B,
        progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<UploadReceipt> {
        let occupied = backend.get_metadata_by_path(self.path)?;
        let source = File::open(self.cache)?;
        self.upload(backend, &source, occupied, |snapshot| {
            backend.upload_file_with_version(self.path, snapshot, None, None, progress)
        })
    }
}
