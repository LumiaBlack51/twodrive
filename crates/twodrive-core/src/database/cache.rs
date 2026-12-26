use super::Database;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::fs;
use std::path::Path;

use crate::paths::normalize_cloud_path;
use crate::{FileRecord, FileState, now_unix};

impl Database {
    /// Count from one committed snapshot. Do not reopen SQLite per ID, sort
    /// the queue, or allocate every operation for the desktop's numeric badge.
    /// Keep validation equivalent to the worker's decoder: a malformed row
    /// must still make the cache unavailable rather than look synchronized.
    pub fn pending_metadata_count(&self) -> anyhow::Result<usize> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare("SELECT local_id, kind, path, queued_unix FROM pending_metadata_operations")?;
        let mut rows = stmt.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            row.get_ref(0)?.as_str()?;
            let kind = row.get_ref(1)?.as_str()?;
            if kind != crate::PendingMetadataKind::CreateFolder.as_str()
                && kind != crate::PendingMetadataKind::Move.as_str()
            {
                return Err(rusqlite::Error::InvalidQuery.into());
            }
            row.get_ref(2)?.as_str()?;
            row.get_ref(3)?.as_i64()?;
            count += 1;
        }
        Ok(count)
    }

    /// A later sync or close only confirms the bytes that did reach the cache.
    /// Bind the failure to this cache, never to an open but replaced inode.
    pub fn mark_incomplete_write(
        &self,
        id: &str,
        cache: &Path,
        size: Option<u64>,
    ) -> anyhow::Result<()> {
        if let Err(err) = self.store_incomplete_write(id, cache, size) {
            // A rejected publication may be a lost cache binding. Do not
            // leave a path-only marker for a different owner. If SQLite
            // cannot even confirm ownership, retain the fail-closed fallback.
            if let Ok(row) = self.get_by_remote_id(id)
                && row.as_ref().and_then(|r| r.cache_path.as_deref()) != Some(cache)
            {
                return Err(err);
            }
            // SQLite can also be out of space. An empty file on the cache
            // volume normally needs no data blocks. Fail closed on the marker
            // until SQLite records the error at close or startup.
            let marker = cache.with_added_extension("twodrive-incomplete");
            match fs::File::create_new(marker) {
                Ok(file) => {
                    file.sync_all()?;
                    #[cfg(unix)]
                    if let Some(parent) = cache.parent() {
                        fs::File::open(parent)?.sync_all()?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(err.context(format!("cannot preserve failed write marker: {e}")));
                }
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn write_failure_pending(cache: &Path) -> anyhow::Result<bool> {
        match fs::symlink_metadata(cache.with_added_extension("twodrive-incomplete")) {
            Ok(m) => {
                anyhow::ensure!(m.is_file() && m.len() == 0, "unexpected failure marker");
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn recover_write_failure(&self, id: &str, cache: &Path) -> anyhow::Result<bool> {
        if !Self::write_failure_pending(cache)? {
            return Ok(false);
        }
        let size = cache.metadata().ok().map(|m| m.len());
        self.store_incomplete_write(id, cache, size)?;
        fs::remove_file(cache.with_added_extension("twodrive-incomplete"))?;
        Ok(true)
    }

    fn store_incomplete_write(
        &self,
        id: &str,
        cache: &Path,
        size: Option<u64>,
    ) -> anyhow::Result<()> {
        let changed = self.connect()?.execute(
            "UPDATE files SET state='incomplete', size=COALESCE(?3,size), modified_unix=?4,
             cache_accessed_unix=?4 WHERE remote_id=?1 AND cache_path=?2 AND is_dir=0",
            params![id, cache.to_string_lossy(), size, now_unix()],
        )?;
        anyhow::ensure!(
            changed == 1,
            "failed write cache no longer belongs to the file"
        );
        Ok(())
    }

    /// An explicit zero-length truncate discards all bytes from the failed
    /// generation. Never lift the block on open, before truncate succeeds.
    pub fn reset_incomplete_write(&self, id: &str, path: &str, cache: &Path) -> anyhow::Result<()> {
        self.recover_write_failure(id, cache)?;
        let state = if self.excludes_file_name(&crate::paths::cloud_name(path)) {
            "local_only"
        } else {
            "writing"
        };
        self.connect()?.execute(
            "UPDATE files SET state=?3, size=0, modified_unix=?4
             WHERE remote_id=?1 AND cache_path=?2 AND state='incomplete' AND path=?5",
            params![id, cache.to_string_lossy(), state, now_unix(), path],
        )?;
        Ok(())
    }

    /// Claim the inspected cache/remote baseline before a delayed first write.
    /// A concurrent delta or upload completion must not supply a newer ETag
    /// for bytes that were opened from an older cached version.
    /// A worker merely starting this same dirty generation does not change
    /// that baseline; its later acknowledgement must leave Writing intact.
    pub fn begin_cached_write(&self, record: &FileRecord) -> anyhow::Result<bool> {
        self.claim_write(record, record.cache_path.as_deref())
    }

    /// An explicit truncate to zero can install a fresh, empty cache without
    /// downloading the old content. Other resizes must keep the inspected file.
    pub fn begin_path_resize(
        &self,
        record: &FileRecord,
        cache: &Path,
        size: u64,
    ) -> anyhow::Result<bool> {
        if record.cache_path.as_deref() != Some(cache)
            && !(size == 0 && record.cache_path.is_none())
        {
            return Ok(false);
        }
        self.claim_write(record, Some(cache))
    }

    fn claim_write(&self, record: &FileRecord, cache: Option<&Path>) -> anyhow::Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE files SET state = CASE WHEN state='incomplete' THEN state ELSE ?8 END, cache_path = ?9
             WHERE remote_id = ?1 AND cache_path IS ?2 AND cloud_remote_id IS ?3
               AND etag = ?4 AND (state = ?5 OR (?5 = 'dirty' AND state = 'uploading'))
               AND size = ?6 AND modified_unix = ?7 AND path = ?10 AND is_dir = 0",
            params![
                record.metadata.remote_id,
                record
                    .cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
                record.cloud_remote_id,
                record.metadata.etag,
                record.state.as_str(),
                record.metadata.size as i64,
                record.metadata.modified_unix,
                if self.excludes_upload(record) {
                    "local_only"
                } else {
                    "writing"
                },
                cache.map(|path| path.to_string_lossy()),
                record.metadata.path,
            ],
        )? == 1)
    }

    /// Restore the inspected generation only when set_len failed without
    /// changing its bytes. Respect pin/release decisions made during the claim.
    pub fn cancel_path_resize(&self, record: &FileRecord, cache: &Path) -> anyhow::Result<()> {
        let changed = self.connect()?.execute(
            "UPDATE files SET cache_path = ?1,
                state = CASE
                    WHEN ?2 IN ('cached', 'pinned', 'online_only', 'hydrating') THEN
                        CASE WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL
                             THEN CASE WHEN ?1 IS NULL THEN 'hydrating' ELSE 'pinned' END
                             WHEN ?1 IS NULL THEN 'online_only' ELSE 'cached' END
                    ELSE ?2 END
             WHERE remote_id = ?3 AND path = ?4 AND cache_path = ?5 AND state = ?6
               AND cloud_remote_id IS ?7 AND etag = ?8 AND size = ?9 AND modified_unix = ?10",
            params![
                record
                    .cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
                record.state.as_str(),
                record.metadata.remote_id,
                record.metadata.path,
                cache.to_string_lossy(),
                if record.state == FileState::Incomplete {
                    "incomplete"
                } else if self.excludes_upload(record) {
                    "local_only"
                } else {
                    "writing"
                },
                record.cloud_remote_id,
                record.metadata.etag,
                record.metadata.size as i64,
                record.metadata.modified_unix,
            ],
        )?;
        anyhow::ensure!(changed == 1, "truncate target changed before rollback");
        Ok(())
    }

    /// Publish only the claim made before set_len. Never expose the modified
    /// bytes as clean, even between transactions or after an interrupted sync.
    pub fn finish_path_resize(
        &self,
        record: &FileRecord,
        cache: &Path,
        size: u64,
        writer_open: bool,
    ) -> anyhow::Result<()> {
        let excluded = self.excludes_upload(record);
        let state = if record.state == FileState::Incomplete && size != 0 {
            FileState::Incomplete
        } else if excluded {
            FileState::LocalOnly
        } else if writer_open {
            FileState::Writing
        } else {
            FileState::Dirty
        };
        let changed = self.connect()?.execute(
            "UPDATE files SET state = ?1, size = ?2, modified_unix = ?3, cache_accessed_unix = ?3
             WHERE remote_id = ?4 AND path = ?5 AND cache_path = ?6 AND state = ?7
               AND cloud_remote_id IS ?8 AND etag = ?9 AND size = ?10 AND modified_unix = ?11",
            params![
                state.as_str(),
                i64::try_from(size)?,
                now_unix(),
                record.metadata.remote_id,
                record.metadata.path,
                cache.to_string_lossy(),
                if record.state == FileState::Incomplete {
                    "incomplete"
                } else if excluded {
                    "local_only"
                } else {
                    "writing"
                },
                record.cloud_remote_id,
                record.metadata.etag,
                record.metadata.size as i64,
                record.metadata.modified_unix,
            ],
        )?;
        anyhow::ensure!(changed == 1, "truncate target changed before publication");
        Ok(())
    }

    /// Claim a truncating open before touching cache bytes. Publish its zero
    /// size as Writing, never as an uploadable handle-less generation.
    pub fn begin_truncated_write(&self, record: &FileRecord, cache: &Path) -> anyhow::Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE files SET state = CASE WHEN state='incomplete' THEN state ELSE ?1 END, size = CASE WHEN state='incomplete' THEN size ELSE 0 END,
            cache_path = ?2, cache_accessed_unix = ?3, modified_unix = ?3
            WHERE remote_id = ?4 AND state = ?5 AND cache_path IS ?6
                AND cloud_remote_id IS ?7 AND etag = ?8 AND size = ?9 AND modified_unix = ?10",
            params![
                if self.excludes_upload(record) {
                    "local_only"
                } else {
                    "writing"
                },
                cache.to_string_lossy(),
                now_unix(),
                record.metadata.remote_id,
                record.state.as_str(),
                record.cache_path.as_ref().map(|p| p.to_string_lossy()),
                record.cloud_remote_id,
                record.metadata.etag,
                record.metadata.size as i64,
                record.metadata.modified_unix
            ],
        )? == 1)
    }

    /// Do not let a failed, older upload turn a reopened/new generation into a
    /// conflict. The successful claim must still describe the same snapshot.
    pub fn mark_upload_conflict(&self, record: &FileRecord) -> anyhow::Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE files SET state = 'conflict'
             WHERE remote_id = ?1 AND state = 'uploading' AND path = ?2
               AND cache_path IS ?3 AND cloud_remote_id IS ?4
               AND size = ?5 AND modified_unix = ?6 AND etag = ?7",
            params![
                record.metadata.remote_id,
                record.metadata.path,
                record.cache_path.as_ref().map(|p| p.to_string_lossy()),
                record.cloud_remote_id,
                record.metadata.size as i64,
                record.metadata.modified_unix,
                record.metadata.etag
            ],
        )? == 1)
    }

    /// The backend call has returned an error. A known target cannot become an
    /// orphan; keep its old ETag so an uncertain server commit still conflicts.
    /// Unknown create claims and deletion tombstones retain their uncertainty.
    pub fn retire_failed_known_upload_claim(&self, record: &FileRecord) -> anyhow::Result<()> {
        if record.cloud_remote_id.is_none() {
            return Ok(());
        }
        self.connect()?.execute(
            "UPDATE files SET upload_path = NULL, upload_target_id = NULL,
            upload_cache_path = NULL WHERE remote_id = ?1 AND cloud_remote_id IS ?2
                AND upload_target_id IS ?2 AND upload_path = ?3 AND upload_cache_path IS ?4",
            params![
                record.metadata.remote_id,
                record.cloud_remote_id,
                record.metadata.path,
                record.cache_path.as_ref().map(|p| p.to_string_lossy())
            ],
        )?;
        Ok(())
    }

    /// Startup only, before workers exist. Preserve unbound/unknown create
    /// claims and all tombstones; known targets retain their version baseline.
    pub fn retire_interrupted_known_upload_claims(&self) -> anyhow::Result<()> {
        self.connect()?.execute(
            "UPDATE files SET upload_path = NULL, upload_target_id = NULL,
            upload_cache_path = NULL WHERE upload_target_id IS NOT NULL
                AND cloud_remote_id = upload_target_id",
            [],
        )?;
        Ok(())
    }

    pub fn finish_failed_upload(
        &self,
        record: &FileRecord,
        state: FileState,
    ) -> anyhow::Result<()> {
        self.connect()?.execute(
            "UPDATE files SET state = ?1
            WHERE remote_id = ?2 AND state = 'uploading' AND path = ?3
                AND cache_path IS ?4 AND etag = ?5",
            params![
                state.as_str(),
                record.metadata.remote_id,
                record.metadata.path,
                record.cache_path.as_ref().map(|p| p.to_string_lossy()),
                record.metadata.etag
            ],
        )?;
        Ok(())
    }

    pub fn mark_state(&self, remote_id: &str, state: FileState) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE files SET state = ?1 WHERE remote_id = ?2",
            params![state.as_str(), remote_id],
        )?;
        Ok(())
    }

    /// A backup-style save can leave the original cloud identity on an excluded
    /// local backup. Hand it to the new original without accepting a newer
    /// remote version as the user's baseline or uploading the backup itself.
    pub fn adopt_excluded_backup_identity(
        &self,
        record: &FileRecord,
        remote: &crate::MetadataEntry,
    ) -> anyhow::Result<Option<FileRecord>> {
        if record.cloud_remote_id.is_some()
            || self.excludes_upload(record)
            || record.metadata.path != remote.path
            || record.state != FileState::Dirty
        {
            return Ok(None);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<(String, String)> = tx
            .query_row(
                "SELECT remote_id, etag FROM files WHERE cloud_remote_id = ?1
                AND remote_id <> ?2 AND state = 'local_only' AND is_dir = 0
                AND cache_path IS NOT NULL AND etag <> '' AND upload_path IS NULL
                AND NOT EXISTS (SELECT 1 FROM pending_metadata_operations WHERE local_id = files.remote_id)",
                params![remote.remote_id, record.metadata.remote_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((owner_id, baseline_etag)) = owner else {
            return Ok(None);
        };
        let deleting: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_deletes
            WHERE cloud_remote_id = ?1 OR remote_id = ?1 OR local_id IN (?2, ?3))",
            params![remote.remote_id, owner_id, record.metadata.remote_id],
            |row| row.get(0),
        )?;
        if deleting {
            return Ok(None);
        }
        tx.execute(
            "UPDATE files SET cloud_remote_id = NULL, etag = '' WHERE remote_id = ?1",
            params![owner_id],
        )?;
        let claimed = tx.execute(
            "UPDATE files SET cloud_remote_id = ?1, etag = ?2
            WHERE remote_id = ?3 AND cloud_remote_id IS NULL AND state = 'dirty'
                AND path = ?4 AND cache_path IS ?5 AND size = ?6 AND modified_unix = ?7
                AND etag = ?8 AND upload_path IS NULL",
            params![
                remote.remote_id,
                baseline_etag,
                record.metadata.remote_id,
                record.metadata.path,
                record.cache_path.as_ref().map(|p| p.to_string_lossy()),
                record.metadata.size as i64,
                record.metadata.modified_unix,
                record.metadata.etag
            ],
        )?;
        if claimed != 1 {
            return Ok(None);
        } // Roll back the detach too.
        tx.execute(
            "DELETE FROM pending_metadata_operations WHERE local_id = ?1",
            params![owner_id],
        )?;
        tx.commit()?;
        self.get_by_remote_id(&record.metadata.remote_id)
    }

    /// A path lookup alone never proves ownership. Persist the digest of the
    /// exact create request before sending, including during tombstone replay.
    pub fn record_create_intent(
        &self,
        local_id: &str,
        path: &str,
        cache: &Path,
        sha256: &str,
        deleting: bool,
    ) -> anyhow::Result<()> {
        let sql = if deleting {
            "UPDATE pending_deletes SET upload_create_sha256=?4
             WHERE local_id=?1 AND upload_path=?2 AND upload_cache_path=?3 AND upload_target_id IS NULL"
        } else {
            "UPDATE files SET upload_create_sha256=?4
             WHERE remote_id=?1 AND upload_path=?2 AND upload_cache_path=?3 AND upload_target_id IS NULL
             AND state IN ('uploading','conflict') AND cache_path=?3"
        };
        anyhow::ensure!(
            self.connect()?.execute(
                sql,
                params![local_id, path, cache.to_string_lossy(), sha256]
            )? == 1,
            "create claim changed before sending"
        );
        Ok(())
    }

    // An unlink can transfer the in-flight intent to a tombstone.
    pub fn reject_create_intent(
        &self,
        local_id: &str,
        path: &str,
        cache: &Path,
        sha256: &str,
    ) -> anyhow::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cache = cache.to_string_lossy();
        let values = params![local_id, path, cache, sha256];
        tx.execute("UPDATE files SET upload_create_sha256=NULL
             WHERE remote_id=?1 AND upload_path=?2 AND upload_cache_path=?3 AND upload_create_sha256=?4",values)?;
        tx.execute("UPDATE pending_deletes SET upload_create_sha256=NULL
             WHERE local_id=?1 AND upload_path=?2 AND upload_cache_path=?3 AND upload_create_sha256=?4",values)?;
        tx.commit()?;
        Ok(())
    }

    pub fn has_create_intent(
        &self,
        local_id: &str,
        path: &str,
        cache: &Path,
        sha256: &str,
        deleting: bool,
    ) -> anyhow::Result<bool> {
        let sql = if deleting {
            "SELECT EXISTS(SELECT 1 FROM pending_deletes WHERE local_id=?1 AND upload_path=?2
             AND upload_cache_path=?3 AND upload_create_sha256=?4 AND upload_target_id IS NULL)"
        } else {
            "SELECT EXISTS(SELECT 1 FROM files WHERE remote_id=?1 AND upload_path=?2
             AND upload_cache_path=?3 AND upload_create_sha256=?4 AND upload_target_id IS NULL
             AND state IN ('uploading','conflict') AND cache_path=?3)"
        };
        Ok(self.connect()?.query_row(
            sql,
            params![local_id, path, cache.to_string_lossy(), sha256],
            |r| r.get(0),
        )?)
    }

    /// Claim only the snapshot inspected by the worker. Network preflight can
    /// overlap a rename/replacement or a reopen on the FUSE thread.
    pub fn begin_upload(&self, record: &FileRecord) -> anyhow::Result<bool> {
        if self.excludes_upload(record)
            || !matches!(record.state, FileState::Dirty | FileState::Uploading)
        {
            return Ok(false);
        }
        if let Some(cache) = &record.cache_path
            && Self::write_failure_pending(cache)?
        {
            return Ok(false);
        }
        let changed = self.connect()?.execute(
            "UPDATE files SET state = 'uploading', upload_path = path,
                upload_create_sha256 = CASE WHEN upload_path = path AND upload_cache_path IS cache_path
                    AND upload_target_id IS NULL AND cloud_remote_id IS NULL THEN upload_create_sha256 END,
                upload_target_id = cloud_remote_id, upload_cache_path = cache_path
             WHERE remote_id = ?1 AND path = ?2 AND cache_path IS ?3
               AND state = ?4 AND size = ?5 AND modified_unix = ?6
               AND etag = ?7 AND cloud_remote_id IS ?8
               AND NOT EXISTS (SELECT 1 FROM pending_deletes WHERE path = ?2 OR upload_path = ?2 OR uploaded_path = ?2)
               AND NOT EXISTS (SELECT 1 FROM pending_metadata_operations op
                   JOIN files parent ON parent.remote_id = op.local_id
                   WHERE ?2 = parent.path
                      OR substr(?2, 1, length(parent.path) + 1) = parent.path || '/')",
            params![
                record.metadata.remote_id,
                record.metadata.path,
                record
                    .cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
                record.state.as_str(),
                i64::try_from(record.metadata.size).unwrap_or(i64::MAX),
                record.metadata.modified_unix,
                record.metadata.etag,
                record.cloud_remote_id,
            ],
        )?;
        Ok(changed == 1)
    }

    pub fn mark_dirty_with_size(&self, remote_id: &str, size: u64) -> anyhow::Result<()> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE files SET state = CASE WHEN state IN ('local_only','incomplete') THEN state ELSE ?1 END, size = ?2, modified_unix = ?3 WHERE remote_id = ?4",
            params![
                FileState::Dirty.as_str(),
                i64::try_from(size).unwrap_or(i64::MAX),
                now_unix(),
                remote_id
            ],
        )?;
        if changed == 0 {
            anyhow::bail!("cannot mark unknown item {remote_id} dirty");
        }
        Ok(())
    }

    pub fn download_generation(&self, remote_id: &str) -> anyhow::Result<i64> {
        Ok(self.connect()?.query_row(
            "SELECT download_generation FROM files WHERE remote_id = ?1",
            params![remote_id],
            |row| row.get(0),
        )?)
    }

    /// Detach an inconsistent clean cache without deleting recovery material or
    /// touching a local write that started after the caller inspected it.
    pub fn invalidate_cached_snapshot(&self, record: &FileRecord) -> anyhow::Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE files SET cache_path = NULL, cache_accessed_unix = NULL,
                state = CASE WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL
                    THEN 'hydrating' ELSE 'online_only' END,
                download_generation = download_generation + 1
             WHERE remote_id = ?1 AND cache_path IS ?2 AND etag = ?3 AND size = ?4
               AND state IN ('cached', 'pinned') AND cloud_remote_id IS NOT NULL",
            params![
                record.metadata.remote_id,
                record
                    .cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
                record.metadata.etag,
                record.metadata.size as i64
            ],
        )? == 1)
    }

    /// Reclaim only an explicitly retired cache, never arbitrary files found
    /// in the cache directory. Old untracked files can be recovery material.
    pub fn prune_retired_cache(&self, cache_dir: &Path) -> anyhow::Result<usize> {
        let paths = self
            .connect()?
            .prepare("SELECT cache_path FROM retired_cache")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut removed = 0;
        for path in paths {
            let path = Path::new(&path);
            if path.parent() == Some(cache_dir) && self.remove_unreferenced_cache(path)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// The write transaction protects all durable references; file locks also
    /// protect readers, writers and uploads after their database path changes.
    pub fn remove_unreferenced_cache(&self, path: &Path) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let referenced: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE cache_path = ?1 OR upload_cache_path = ?1)
                OR EXISTS(SELECT 1 FROM pending_deletes WHERE cache_path = ?1 OR upload_cache_path = ?1)",
            params![path.to_string_lossy()], |row| row.get(0))?;
        let native_table: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='local_cache_journal')",
            [], |row| row.get(0))?;
        let native_reference = native_table
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_cache_journal WHERE cache_path=?1)",
                params![path.to_string_lossy()],
                |row| row.get::<_, bool>(0),
            )?;
        // A native lease journal is an independent durable owner. A stale or
        // invalidated ordinary files row cannot authorize deleting its bytes.
        if referenced || native_reference {
            return Ok(false);
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => Some(metadata),
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let file = if metadata.is_some() {
            Some(fs::File::open(path)?)
        } else {
            None
        };
        if let Some(file) = &file {
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
                Err(err) => return Err(err.into()),
            }
            fs::remove_file(path)?;
        }
        tx.execute(
            "DELETE FROM retired_cache WHERE cache_path = ?1",
            params![path.to_string_lossy()],
        )?;
        tx.commit()?;
        Ok(file.is_some())
    }

    pub fn begin_hydration(&self, remote_id: &str, generation: i64) -> anyhow::Result<bool> {
        self.claim_download(remote_id, generation, false)
    }

    pub fn claim_download(
        &self,
        remote_id: &str,
        generation: i64,
        require_pin: bool,
    ) -> anyhow::Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE files SET state = CASE WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL THEN 'pinned' ELSE 'hydrating' END, cache_path = NULL, cache_accessed_unix = NULL
             WHERE remote_id = ?1 AND download_generation = ?2 AND release_pending = 0
             AND state IN ('online_only', 'hydrating', 'pinned', 'cached', 'error') AND cloud_remote_id IS NOT NULL AND (?3=0 OR pin_explicit=1 OR pin_origin_remote_id IS NOT NULL)",
            params![remote_id, generation, require_pin])? == 1)
    }

    pub fn finish_hydration(
        &self,
        remote_id: &str,
        generation: i64,
        temporary: &Path,
        cache: &Path,
    ) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let eligible: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE remote_id = ?1 AND download_generation = ?2
             AND release_pending = 0 AND state IN ('online_only', 'hydrating', 'pinned'))",
            params![remote_id, generation],
            |row| row.get(0),
        )?;
        if !eligible {
            return Ok(false);
        }
        let expected_size: u64 = tx.query_row(
            "SELECT size FROM files WHERE remote_id = ?1",
            params![remote_id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            fs::metadata(temporary)?.len() == expected_size,
            "download length does not match the current metadata"
        );
        // Serialize publication with release and local writes, including the final-byte race.
        fs::rename(temporary, cache)?;
        tx.execute("UPDATE files SET state = CASE WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL THEN 'pinned' ELSE 'cached' END,
            cache_path = ?2, cache_accessed_unix = ?3 WHERE remote_id = ?1",
            params![remote_id, cache.to_string_lossy(), now_unix()])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn fail_hydration(&self, remote_id: &str, generation: i64) -> anyhow::Result<()> {
        self.connect()?.execute(
            "UPDATE files SET state = 'online_only' WHERE remote_id = ?1
            AND download_generation = ?2 AND state = 'hydrating' AND cache_path IS NULL",
            params![remote_id, generation],
        )?;
        Ok(())
    }

    pub fn mark_cached(&self, remote_id: &str, cache_path: &Path) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            r#"
            UPDATE files
            SET state = CASE
                    WHEN state = 'local_only' THEN state
                    WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL THEN 'pinned'
                    ELSE ?1
                END,
                cache_path = ?2,
                cache_accessed_unix = ?3
            WHERE remote_id = ?4
            "#,
            params![
                FileState::Cached.as_str(),
                cache_path.to_string_lossy(),
                now_unix(),
                remote_id
            ],
        )?;
        Ok(())
    }

    pub fn mark_online_only(&self, remote_id: &str) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            r#"
            UPDATE files
            SET state = CASE
                    WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL THEN 'hydrating'
                    ELSE ?1
                END,
                cache_path = NULL,
                cache_accessed_unix = NULL,
                upload_path = NULL, upload_target_id = NULL, upload_cache_path = NULL
            WHERE remote_id = ?2
            "#,
            params![FileState::OnlineOnly.as_str(), remote_id],
        )?;
        Ok(())
    }

    pub fn mark_cache_accessed(&self, remote_id: &str) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE files SET cache_accessed_unix = ?1 WHERE remote_id = ?2",
            params![now_unix(), remote_id],
        )?;
        Ok(())
    }

    /// A retained reader of an older generation must not extend the retention
    /// of a replacement cache that it has never read.
    pub fn mark_cache_path_accessed(&self, cache_path: &Path) -> anyhow::Result<()> {
        self.connect()?.execute(
            "UPDATE files SET cache_accessed_unix=?1 WHERE cache_path=?2",
            params![now_unix(), cache_path.to_string_lossy()],
        )?;
        Ok(())
    }

    pub fn release_record(&self, record: &FileRecord) -> anyhow::Result<bool> {
        self.release_cached_record(record, None, false)
    }

    fn release_cached_record(
        &self,
        record: &FileRecord,
        cutoff: Option<i64>,
        pending_only: bool,
    ) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = self.query_record(&tx,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1 AND (?2 = 0 OR release_pending = 1)",
            params![record.metadata.remote_id, pending_only])?;
        let Some(record) = current else {
            return Ok(false);
        };
        // A native cache requires its durable generation/lease gate and an OS
        // adapter oplock. The legacy FUSE/prune path owns neither of these.
        if super::local_journal::has_journal_record(&tx, &record.metadata.remote_id)? {
            return Ok(false);
        }
        if record.metadata.is_dir
            || record.effective_pinned()
            || !matches!(record.state, FileState::Cached)
            || record.cloud_remote_id.is_none()
            || cutoff.is_some_and(|cutoff| {
                // A file can move into the trash after the retention scan.
                // Check its current path under the same lock as cache removal.
                is_mount_trash_path(&record.metadata.path)
                    || record
                        .cache_accessed_unix
                        .is_some_and(|accessed| accessed > cutoff)
            })
        {
            return Ok(false);
        }
        if let Some(path) = &record.cache_path {
            let protected: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE upload_cache_path=?1 OR (remote_id<>?2 AND cache_path=?1))
                 OR EXISTS(SELECT 1 FROM pending_deletes WHERE cache_path=?1 OR upload_cache_path=?1)",
                params![path.to_string_lossy(), record.metadata.remote_id], |row| row.get(0))?;
            if protected {
                return Ok(false);
            }
        }
        let cache_file = match record.cache_path.as_ref().map(fs::File::open).transpose() {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        if let Some(file) = &cache_file {
            match file.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
                Err(err) => return Err(err.into()),
            }
        }
        if let Some(cache_path) = &record.cache_path {
            match fs::remove_file(cache_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        tx.execute(
            "UPDATE files SET state = 'online_only', cache_path = NULL, cache_accessed_unix = NULL, release_pending = 0 WHERE remote_id = ?1",
            params![record.metadata.remote_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn finish_pending_releases(&self) -> anyhow::Result<usize> {
        let conn = self.connect()?;
        let ids = conn
            .prepare("SELECT remote_id FROM files WHERE release_pending = 1")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(conn);
        let mut count = 0;
        for id in ids {
            if let Some(record) = self.get_by_remote_id(&id)? {
                count += usize::from(self.release_cached_record(&record, None, true)?);
            }
        }
        Ok(count)
    }

    pub fn pending_release_count(&self, path: &str) -> anyhow::Result<usize> {
        let path = normalize_cloud_path(path);
        Ok(self.connect()?.query_row(
            "SELECT count(*) FROM files WHERE release_pending = 1 AND (path = ?1 OR ?1 = '/' OR substr(path, 1, length(?1) + 1) = ?1 || '/')",
            params![path], |row| row.get(0))?)
    }

    pub fn release_path(&self, path: &str) -> anyhow::Result<usize> {
        let Some(record) = self.get_by_path(path)? else {
            anyhow::bail!(
                "path is not in twodrive metadata: {}",
                normalize_cloud_path(path)
            );
        };
        self.release_selected(record)
    }

    pub fn release_selected(&self, record: FileRecord) -> anyhow::Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        anyhow::ensure!(
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE remote_id=?1 AND path=?2)",
                params![record.metadata.remote_id, record.metadata.path],
                |row| row.get::<_, bool>(0)
            )?,
            "release target changed"
        );
        // An explicit release overrides Always Keep for exactly this subtree.
        // Change policy in the same transaction as download cancellation so a
        // concurrent pin/download cannot observe an unpinned but active transfer.
        tx.execute(
            "UPDATE files SET pin_explicit = 0, pin_origin_remote_id = NULL,
             pin_inheritance_blocked = 1,
             state = CASE WHEN state = 'pinned' THEN
                 CASE WHEN is_dir = 1 THEN 'online_only'
                      WHEN cache_path IS NOT NULL THEN 'cached' ELSE 'hydrating' END
                 ELSE state END
             WHERE path = ?1 OR ?1 = '/' OR substr(path, 1, length(?1) + 1) = ?1 || '/'",
            params![record.metadata.path],
        )?;
        let cancelled: usize = tx.query_row(
            "SELECT count(*) FROM files WHERE is_dir = 0 AND pin_explicit = 0 AND pin_origin_remote_id IS NULL
             AND state = 'hydrating' AND cache_path IS NULL
             AND (path = ?1 OR ?1 = '/' OR substr(path, 1, length(?1) + 1) = ?1 || '/')",
            params![record.metadata.path], |row| row.get(0))?;
        tx.execute(
            "UPDATE files SET download_generation = download_generation + 1,
             release_pending = CASE WHEN state = 'local_only' OR state = 'online_only' OR (state = 'hydrating' AND cache_path IS NULL) THEN 0 ELSE 1 END,
             state = CASE WHEN state = 'hydrating' AND cache_path IS NULL THEN 'online_only' ELSE state END
             WHERE is_dir = 0 AND pin_explicit = 0 AND pin_origin_remote_id IS NULL
             AND (path = ?1 OR ?1 = '/' OR substr(path, 1, length(?1) + 1) = ?1 || '/')",
            params![record.metadata.path],
        )?;
        tx.commit()?;
        drop(conn);
        let records = if record.metadata.is_dir {
            self.list_descendants(&record.metadata.path)?
        } else {
            vec![record]
        };
        let mut released = cancelled;
        for record in records {
            released += usize::from(self.release_cached_record(&record, None, true)?);
        }
        Ok(released)
    }

    /// Expire ordinary cache while leaving on-mount trash to explicit actions.
    pub fn prune_cache(&self, older_than_seconds: i64) -> anyhow::Result<usize> {
        let cutoff = now_unix().saturating_sub(older_than_seconds);
        let records = self
            .all_records()?
            .into_iter()
            .filter(|record| {
                record.state == FileState::Cached
                    && !record.effective_pinned()
                    && !is_mount_trash_path(&record.metadata.path)
                    && record
                        .cache_accessed_unix
                        .map(|accessed| accessed <= cutoff)
                        .unwrap_or(true)
            })
            .collect::<Vec<_>>();

        let mut pruned = 0;
        for record in records {
            if self.release_cached_record(&record, Some(cutoff), false)? {
                pruned += 1;
            }
        }
        Ok(pruned)
    }
}

fn is_mount_trash_path(path: &str) -> bool {
    // freedesktop trash lives at the mount root, in .Trash-$uid or .Trash/$uid.
    // Protect the whole subtree (info, payloads and temporary recovery files),
    // without treating every .trashinfo file or similarly named folder as trash.
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    let mut components = relative.split('/');
    let root = components.next().unwrap_or_default();
    let uid = if root == ".Trash" {
        components.next().unwrap_or_default()
    } else if let Some(uid) = root.strip_prefix(".Trash-") {
        uid
    } else {
        return false;
    };
    !uid.is_empty() && uid.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod metadata_count_tests {
    use super::*;

    #[test]
    fn pending_metadata_count_sees_only_committed_changes_and_rejects_bad_rows()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::new(temp.path().join("mount.sqlite3"));
        db.init()?;
        let display = Database::for_cache_status(db.path());
        let mut writer = db.connect()?;
        assert_eq!(display.pending_metadata_count()?, 0);
        writer.execute_batch(
            "INSERT INTO pending_metadata_operations(local_id, kind, path, queued_unix)
                VALUES ('a', 'move', '/new', 8), ('b', 'create_folder', '/folder', 2);",
        )?;
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM pending_metadata_operations WHERE local_id='a'",
            [],
        )?;
        assert_eq!(display.pending_metadata_count()?, 2);
        assert_eq!(display.pending_metadata_operations()?.len(), 2);
        tx.commit()?;
        assert_eq!(display.pending_metadata_count()?, 1);
        for invalid in [
            "kind='unknown'",
            "path=CAST(x'ff' AS TEXT)",
            "queued_unix='bad'",
        ] {
            let tx = writer.transaction()?;
            tx.execute(
                &format!("UPDATE pending_metadata_operations SET {invalid}"),
                [],
            )?;
            assert!(db.pending_metadata_operations().is_ok());
            tx.commit()?;
            assert!(display.pending_metadata_count().is_err());
            assert!(display.pending_metadata_operations().is_err());
            writer.execute("UPDATE pending_metadata_operations SET kind='create_folder', path='/folder', queued_unix=2", [])?;
        }
        assert_eq!(display.pending_metadata_count()?, 1);
        Ok(())
    }
}

#[cfg(test)]
mod write_claim_tests {
    use super::*;
    use crate::NameExclusions;

    #[test]
    fn promoted_backup_first_write_survives_an_upload_claim() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"))
            .with_name_exclusions(NameExclusions::new(vec![r"\.bak$".into()]).unwrap());
        db.init().unwrap();
        let cache = root.path().join("cache");
        fs::write(&cache, b"old backup").unwrap();
        db.create_local_file("backup", "/report.bak", &cache)
            .unwrap();
        db.mark_dirty_with_size("backup", 10).unwrap();
        db.move_subtree_and_queue("backup", "/promoted.txt")
            .unwrap();
        let inspected = db.get_by_remote_id("backup").unwrap().unwrap();
        assert_eq!(inspected.state, FileState::Dirty);
        // The worker wins after the FUSE thread inspected the first-write
        // baseline, but has not changed either the bytes or remote version.
        assert!(db.begin_upload(&inspected).unwrap());
        assert!(db.begin_cached_write(&inspected).unwrap());
        fs::write(&cache, b"new backup").unwrap();
        let old_ack = crate::MetadataEntry::new_file("cloud-backup", "/promoted.txt", 10, 1, "v1");
        let current = db
            .commit_uploaded("backup", "/promoted.txt", &old_ack, &cache)
            .unwrap();
        assert_eq!(current.state, FileState::Writing);
        assert_eq!(fs::read(&cache).unwrap(), b"new backup");
        db.mark_dirty_with_size("backup", 10).unwrap();
        let next = db.get_by_remote_id("backup").unwrap().unwrap();
        assert_eq!(next.cloud_remote_id.as_deref(), Some("cloud-backup"));
        assert_eq!(next.metadata.etag, "v1");
        assert!(db.begin_upload(&next).unwrap());
        let new_ack = crate::MetadataEntry::new_file("cloud-backup", "/promoted.txt", 10, 2, "v2");
        let saved = db
            .commit_uploaded("backup", "/promoted.txt", &new_ack, &cache)
            .unwrap();
        assert_eq!(saved.state, FileState::Cached);
        assert_eq!(saved.metadata.etag, "v2");
    }

    #[test]
    fn upload_claim_does_not_allow_a_changed_first_write_baseline() {
        for change in [
            "etag = 'external-v2'",
            "cloud_remote_id = 'replacement'",
            "cache_path = 'replacement-cache'",
            "size = size + 1",
            "modified_unix = modified_unix + 1",
            "state = 'conflict'",
        ] {
            let root = tempfile::tempdir().unwrap();
            let db = Database::new(root.path().join("db"));
            db.init().unwrap();
            let cache = root.path().join("cache");
            fs::write(&cache, b"original").unwrap();
            db.upsert_metadata(&crate::MetadataEntry::new_file(
                "file",
                "/report.txt",
                8,
                1,
                "v1",
            ))
            .unwrap();
            db.mark_cached("file", &cache).unwrap();
            db.mark_dirty_with_size("file", 8).unwrap();
            let inspected = db.get_by_remote_id("file").unwrap().unwrap();
            assert!(db.begin_upload(&inspected).unwrap());
            db.connect()
                .unwrap()
                .execute(
                    &format!("UPDATE files SET {change} WHERE remote_id = 'file'"),
                    [],
                )
                .unwrap();
            assert!(!db.begin_cached_write(&inspected).unwrap(), "{change}");
            assert_ne!(
                db.get_by_remote_id("file").unwrap().unwrap().state,
                FileState::Writing
            );
            assert_eq!(fs::read(&cache).unwrap(), b"original");
        }
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;
    use crate::MetadataEntry;

    #[test]
    fn retention_keeps_trash_info_and_payloads_without_pinning() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"));
        db.init().unwrap();
        let paths = [
            ("/.Trash-1000/info/report.trashinfo", true),
            ("/.Trash-1000/info/report.trashinfo.ABC123", true),
            ("/.Trash-1000/files/report", true),
            ("/.Trash-1000/files/project/nested/file", true),
            ("/.Trash/1001/info/report.trashinfo", true),
            ("/.Trash/1001/files/project/nested/file", true),
            ("/.Trash-0/expunged/report", true),
            ("/.Trash-1000/directorysizes", true),
            ("/Documents/report.trashinfo", false),
            ("/Documents/.Trash-1000/files/report", false),
            ("/.Trash-notes/files/report", false),
            ("/.Trash-1000-backup/files/report", false),
            ("/.Trash-/files/report", false),
            ("/.Trash/notes/files/report", false),
            ("/.Trash-backup/1000/files/report", false),
            ("/.trash-1000/files/report", false),
        ];
        for (index, (path, _)) in paths.iter().enumerate() {
            let id = format!("file-{index}");
            let cache = root.path().join(&id);
            fs::write(&cache, b"data").unwrap();
            db.upsert_metadata(&MetadataEntry::new_file(&id, *path, 4, 1, "etag"))
                .unwrap();
            db.mark_cached(&id, &cache).unwrap();
        }
        db.upsert_metadata(&MetadataEntry::new_file(
            "cloud-only",
            "/.Trash-1000/files/never-downloaded",
            4,
            1,
            "etag",
        ))
        .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE files SET cache_accessed_unix=1", [])
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE files SET cache_accessed_unix=NULL WHERE remote_id='file-0'",
                [],
            )
            .unwrap();
        let restarted = Database::new(db.path());
        restarted.init().unwrap();
        assert_eq!(
            restarted.prune_cache(30 * 24 * 60 * 60).unwrap(),
            paths.iter().filter(|(_, keep)| !keep).count()
        );
        // An aggressive prune uses the same exemption without changing pin policy.
        assert_eq!(restarted.prune_cache(0).unwrap(), 0);
        for (index, (path, keep)) in paths.iter().enumerate() {
            let record = restarted.get_by_path(path).unwrap().unwrap();
            assert!(!record.effective_pinned(), "{path}");
            assert_eq!(record.cache_path.is_some(), *keep, "{path}");
            let cache = root.path().join(format!("file-{index}"));
            assert_eq!(cache.exists(), *keep, "{path}");
            if *keep {
                assert_eq!(record.state, FileState::Cached, "{path}");
                assert_eq!(fs::read(cache).unwrap(), b"data");
            } else {
                assert_eq!(record.state, FileState::OnlineOnly, "{path}");
            }
        }
        let cloud_only = restarted.get_by_remote_id("cloud-only").unwrap().unwrap();
        assert_eq!(cloud_only.state, FileState::OnlineOnly);
        assert!(cloud_only.cache_path.is_none());
    }

    #[test]
    fn retention_rechecks_trash_moves_before_releasing_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"));
        db.init().unwrap();
        let cache = root.path().join("cache");
        fs::write(&cache, b"data").unwrap();
        db.upsert_metadata(&MetadataEntry::new_file("file", "/report", 4, 1, "etag"))
            .unwrap();
        db.mark_cached("file", &cache).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE files SET cache_accessed_unix=1", [])
            .unwrap();
        let scanned = db.get_by_path("/report").unwrap().unwrap();
        db.move_subtree_and_queue("file", "/.Trash-1000/files/report")
            .unwrap();
        assert!(
            !db.release_cached_record(&scanned, Some(now_unix() - 60), false)
                .unwrap()
        );
        assert_eq!(fs::read(&cache).unwrap(), b"data");
        db.move_subtree_and_queue("file", "/restored-report")
            .unwrap();
        assert_eq!(db.prune_cache(60).unwrap(), 1);
        assert!(!cache.exists());
        assert_eq!(
            db.get_by_path("/restored-report").unwrap().unwrap().state,
            FileState::OnlineOnly
        );
    }

    #[test]
    fn explicit_release_can_still_free_trash_cache() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"));
        db.init().unwrap();
        let cache = root.path().join("cache");
        fs::write(&cache, b"data").unwrap();
        let path = "/.Trash-1000/files/report";
        db.upsert_metadata(&MetadataEntry::new_file("file", path, 4, 1, "etag"))
            .unwrap();
        db.mark_cached("file", &cache).unwrap();
        assert_eq!(db.prune_cache(0).unwrap(), 0);
        assert_eq!(db.release_path(path).unwrap(), 1);
        assert!(!cache.exists());
        let record = db.get_by_path(path).unwrap().unwrap();
        assert_eq!(record.state, FileState::OnlineOnly);
        assert!(record.cache_path.is_none());
    }

    #[test]
    fn retention_rechecks_recent_access_and_durable_upload_claims() {
        let root = std::env::temp_dir().join(format!(
            "twodrive-retention-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = Database::new(root.join("db"));
        db.init().unwrap();
        let cache = root.join("cache");
        fs::write(&cache, b"data").unwrap();
        db.upsert_metadata(&MetadataEntry::new_file("file", "/file", 4, 1, "etag"))
            .unwrap();
        db.mark_cached("file", &cache).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE files SET cache_accessed_unix=1", [])
            .unwrap();
        let stale = db.get_by_path("/file").unwrap().unwrap();
        db.mark_cache_accessed("file").unwrap();
        assert!(
            !db.release_cached_record(&stale, Some(now_unix() - 60), false)
                .unwrap()
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE files SET cache_accessed_unix=1, upload_cache_path=cache_path",
                [],
            )
            .unwrap();
        assert_eq!(db.prune_cache(60).unwrap(), 0);
        db.connect()
            .unwrap()
            .execute("UPDATE files SET upload_cache_path=NULL", [])
            .unwrap();
        assert_eq!(db.prune_cache(60).unwrap(), 1);
        assert!(!cache.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
