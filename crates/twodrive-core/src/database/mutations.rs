use super::Database;
use super::periodic::OfficeTemp;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::fs::File;
use std::path::{Path, PathBuf};

use crate::paths::{cloud_name, normalize_cloud_path, parent_cloud_path};
use crate::{
    FileRecord, FileState, MetadataEntry, PendingDelete, PendingMetadataKind,
    PendingMetadataOperation, now_unix,
};

// Pin policy and cache access timestamps may change independently of content.
fn same_replacement_version(earlier: &FileRecord, current: &FileRecord) -> bool {
    earlier.metadata.path == current.metadata.path
        && earlier.cloud_remote_id == current.cloud_remote_id
        && earlier.metadata.etag == current.metadata.etag
        && earlier.metadata.size == current.metadata.size
        && earlier.metadata.modified_unix == current.metadata.modified_unix
        && earlier.cache_path == current.cache_path
        && (earlier.state == current.state
            || matches!(
                (earlier.state, current.state),
                (
                    FileState::Dirty | FileState::Uploading,
                    FileState::Dirty | FileState::Uploading
                ) | (
                    FileState::Cached | FileState::Pinned,
                    FileState::Cached | FileState::Pinned
                )
            ))
}

impl Database {
    pub fn move_subtree(&self, remote_id: &str, new_path: &str) -> anyhow::Result<()> {
        let record = self
            .get_by_remote_id(remote_id)?
            .ok_or_else(|| anyhow::anyhow!("cannot move unknown item {remote_id}"))?;
        let new_path = normalize_cloud_path(new_path);
        let entry = if record.metadata.is_dir {
            MetadataEntry::new_dir(
                remote_id,
                &new_path,
                record.metadata.modified_unix,
                &record.metadata.etag,
            )
        } else {
            MetadataEntry::new_file(
                remote_id,
                &new_path,
                record.metadata.size,
                record.metadata.modified_unix,
                &record.metadata.etag,
            )
        };
        self.upsert_metadata(&entry)?;
        self.allow_pin_inheritance(remote_id)
    }

    /// Persist a local create in Writing state before exposing it to workers.
    /// Cloud delta guards must not suppress user writes beneath pending folders.
    pub fn create_local_file(
        &self,
        local_id: &str,
        path: &str,
        cache_path: &Path,
    ) -> anyhow::Result<FileRecord> {
        self.create_local_file_with_mode(local_id, path, cache_path, 0o644)
    }

    pub fn create_local_file_with_mode(
        &self,
        local_id: &str,
        path: &str,
        cache_path: &Path,
        mode: u32,
    ) -> anyhow::Result<FileRecord> {
        let path = normalize_cloud_path(path);
        let conn = self.connect()?;
        conn.execute(
            r#"
            INSERT INTO files(
                remote_id, cloud_remote_id, path, parent_path, name, is_dir, size,
                modified_unix, etag, state, cache_path, cache_accessed_unix,
                pin_inheritance_blocked, local_mode
            ) VALUES (?1, NULL, ?2, ?3, ?4, 0, 0, ?5, '', ?8, ?6, ?5, 1, ?7)
            "#,
            params![
                local_id,
                path,
                parent_cloud_path(&path),
                cloud_name(&path),
                now_unix(),
                cache_path.to_string_lossy(),
                mode & 0o777,
                if self.excludes_file_name(&cloud_name(&path)) {
                    "local_only"
                } else {
                    "writing"
                }
            ],
        )?;
        self.get_by_remote_id(local_id)?
            .ok_or_else(|| anyhow::anyhow!("created local file disappeared"))
    }

    pub fn create_local_directory(&self, local_id: &str, path: &str) -> anyhow::Result<FileRecord> {
        self.create_local_directory_with_mode(local_id, path, 0o755)
    }

    pub fn create_local_directory_with_mode(
        &self,
        local_id: &str,
        path: &str,
        mode: u32,
    ) -> anyhow::Result<FileRecord> {
        let path = normalize_cloud_path(path);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx
            .query_row(
                "SELECT 1 FROM files WHERE path = ?1 LIMIT 1",
                params![path],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            anyhow::bail!("path already exists: {path}");
        }
        tx.execute(
            r#"
            INSERT INTO files(
                remote_id, cloud_remote_id, path, parent_path, name, is_dir, size,
                modified_unix, etag, state, pin_inheritance_blocked, local_mode
            ) VALUES (?1, NULL, ?2, ?3, ?4, 1, 0, ?5, '', 'dirty', 0, ?6)
            "#,
            params![
                local_id,
                path,
                parent_cloud_path(&path),
                cloud_name(&path),
                now_unix(),
                mode & 0o777
            ],
        )?;
        tx.execute(
            "INSERT INTO pending_metadata_operations(local_id, kind, path, queued_unix) VALUES (?1, 'create_folder', ?2, ?3)",
            params![local_id, path, now_unix()],
        )?;
        tx.commit()?;
        self.recompute_pin_inheritance()?;
        self.get_by_remote_id(local_id)?
            .ok_or_else(|| anyhow::anyhow!("created local directory disappeared"))
    }

    /// Changing permissions must not dirty content or enqueue a cloud upload.
    pub fn set_local_mode(&self, local_id: &str, mode: u32) -> anyhow::Result<()> {
        let changed = self.connect()?.execute(
            "UPDATE files SET local_mode = ?1 WHERE remote_id = ?2",
            params![mode & 0o777, local_id],
        )?;
        anyhow::ensure!(changed == 1, "cannot chmod an unknown local item");
        Ok(())
    }

    /// Pending operations on this item or its ancestors must settle before
    /// uploading content at this path. Compare literal path prefixes, not LIKE.
    pub fn has_pending_metadata_at_or_above(&self, path: &str) -> anyhow::Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_metadata_operations op
             JOIN files f ON f.remote_id = op.local_id
             WHERE ?1 = f.path OR substr(?1, 1, length(f.path) + 1) = f.path || '/')",
            params![normalize_cloud_path(path)],
            |row| row.get(0),
        )?)
    }

    pub fn move_subtree_and_queue(&self, local_id: &str, new_path: &str) -> anyhow::Result<()> {
        let record = self
            .get_by_remote_id(local_id)?
            .ok_or_else(|| anyhow::anyhow!("cannot move unknown item {local_id}"))?;
        let old_path = record.metadata.path.clone();
        let new_path = normalize_cloud_path(new_path);
        let descendants = self.list_descendants(&old_path)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let name = cloud_name(&new_path);
        let now = now_unix();
        let same_directory = record.metadata.parent_path == parent_cloud_path(&new_path);
        let mut deadline =
            super::periodic::office_upload_after(&new_path, record.metadata.size, now);
        let can_rotate =
            same_directory && !record.metadata.is_dir && !self.excludes_file_name(&name);
        let backup = can_rotate
            && deadline.is_some()
            && record.cache_path.is_some()
            && OfficeTemp::parse(&name).is_some_and(|temp| temp.backup_for(&record.metadata.name));

        // Pair only a fresh, unclaimed local save with one unambiguous backup.
        // Both rows remember their partner and expire together. Moving either
        // one again invalidates the pair, even if it later returns to this path.
        let mut partner = None;
        if can_rotate
            && OfficeTemp::parse(&record.metadata.name).is_some_and(|temp| temp.save_for(&name))
        {
            let pair: Option<(String, i64)> = tx
                .query_row(
                    "UPDATE files SET office_replacement_id=?1
                 WHERE remote_id=(SELECT min(remote_id) FROM files
                    WHERE parent_path=?2 AND office_backup_from=?3 AND upload_after>?4
                    HAVING count(*)=1)
                 AND office_replacement_id IS NULL
                 AND EXISTS (SELECT 1 FROM files s WHERE s.remote_id=?1 AND s.path=?5
                    AND s.upload_after>?4 AND s.state='dirty' AND s.cache_path IS NOT NULL
                    AND s.cloud_remote_id IS NULL AND s.upload_path IS NULL
                    AND NOT EXISTS (SELECT 1 FROM pending_metadata_operations WHERE local_id=?1))
                 RETURNING remote_id, upload_after",
                    params![
                        local_id,
                        record.metadata.parent_path,
                        new_path,
                        now,
                        old_path
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((id, expires)) = pair {
                partner = Some(id);
                deadline = Some(expires);
            }
        }
        // A move that was already queued might be in flight. Only fold a fresh,
        // fully observed same-directory backup rotation into its original ID.
        tx.execute(
            "UPDATE files SET office_backup_from=CASE WHEN ?7 AND path=?9 AND cache_path IS NOT NULL
                AND (cloud_remote_id IS NULL OR etag<>'') AND NOT EXISTS
                (SELECT 1 FROM pending_metadata_operations WHERE local_id=?4) THEN path END,
                office_replacement_id=?8, upload_retry_seconds=0, upload_after=?6, path = ?1, parent_path = ?2, name = ?3, pin_inheritance_blocked = 0, state = CASE WHEN state = 'incomplete' THEN state WHEN is_dir = 0 AND ?5 AND cache_path IS NOT NULL THEN 'local_only' WHEN state = 'local_only' THEN 'dirty' WHEN state = 'error' AND cloud_remote_id IS NULL AND cache_path IS NOT NULL THEN 'dirty' ELSE state END WHERE remote_id = ?4",
            params![
                new_path,
                parent_cloud_path(&new_path),
                cloud_name(&new_path),
                local_id,
                self.excludes_file_name(&cloud_name(&new_path)),
                deadline, backup, partner, old_path,
            ],
        )?;
        for descendant in descendants {
            let suffix = descendant
                .metadata
                .path
                .strip_prefix(&old_path)
                .ok_or_else(|| anyhow::anyhow!("descendant path lost its parent prefix"))?;
            let descendant_path = normalize_cloud_path(&format!("{new_path}{suffix}"));
            tx.execute(
                "UPDATE files SET path = ?1, parent_path = ?2, name = ?3, pin_inheritance_blocked = 0, state = CASE WHEN state = 'incomplete' THEN state WHEN is_dir = 0 AND ?5 AND cache_path IS NOT NULL THEN 'local_only' WHEN state = 'local_only' THEN 'dirty' WHEN state = 'error' AND cloud_remote_id IS NULL AND cache_path IS NOT NULL THEN 'dirty' ELSE state END WHERE remote_id = ?4",
                params![
                    descendant_path,
                    parent_cloud_path(&descendant_path),
                    cloud_name(&descendant_path),
                    descendant.metadata.remote_id,
                    self.excludes_file_name(&cloud_name(&descendant_path))
                ],
            )?;
        }
        // Descendant creates and moves are durable jobs too: replay them at
        // their new paths after the parent has settled.
        tx.execute(
            "UPDATE pending_metadata_operations SET path =
                (SELECT path FROM files WHERE remote_id = local_id)
             WHERE local_id IN (SELECT remote_id FROM files
                WHERE substr(path, 1, length(?1) + 1) = ?1 || '/')",
            params![new_path],
        )?;
        if record.cloud_remote_id.is_some()
            && (record.metadata.is_dir || !self.excludes_file_name(&cloud_name(&new_path)))
        {
            tx.execute(
                r#"
                INSERT INTO pending_metadata_operations(local_id, kind, path, queued_unix)
                VALUES (?1, 'move', ?2, ?3)
                ON CONFLICT(local_id) DO UPDATE SET
                    kind = CASE
                        WHEN pending_metadata_operations.kind = 'create_folder' THEN 'create_folder'
                        ELSE 'move'
                    END,
                    path = excluded.path,
                    queued_unix = excluded.queued_unix
                "#,
                params![local_id, new_path, now_unix()],
            )?;
        } else if record.metadata.is_dir {
            tx.execute(
                "UPDATE pending_metadata_operations SET path = ?1, queued_unix = ?2 WHERE local_id = ?3",
                params![new_path, now_unix(), local_id],
            )?;
        }
        tx.commit()?;
        self.recompute_pin_inheritance()
    }

    pub fn replace_file_locally(
        &self,
        source_local_id: &str,
        target_local_id: &str,
        new_path: &str,
    ) -> anyhow::Result<FileRecord> {
        let source = self
            .get_by_remote_id(source_local_id)?
            .ok_or_else(|| anyhow::anyhow!("replacement source disappeared"))?;
        let target = self
            .get_by_remote_id(target_local_id)?
            .ok_or_else(|| anyhow::anyhow!("replacement target disappeared"))?;
        anyhow::ensure!(
            target.metadata.path == normalize_cloud_path(new_path),
            "replacement target moved"
        );
        self.replace_file_from_snapshot(&source, &target)
    }

    /// A replacement can retire the source's cloud identity immediately.
    /// Persist and lock the cache before opening the write transaction.
    pub fn replace_file_from_snapshot(
        &self,
        expected_source: &FileRecord,
        expected_target: &FileRecord,
    ) -> anyhow::Result<FileRecord> {
        let source_local_id = &expected_source.metadata.remote_id;
        let target_local_id = &expected_target.metadata.remote_id;
        let new_path = &expected_target.metadata.path;
        if source_local_id == target_local_id {
            anyhow::ensure!(
                !expected_target.metadata.is_dir,
                "cannot replace a directory as a file"
            );
            return Ok(expected_target.clone());
        }
        self.replace_file(expected_source, expected_target, new_path, false)?
            .ok_or_else(|| anyhow::anyhow!("replacement target disappeared"))
    }

    /// Unlink completes Office's three-operation save. Keep the target's
    /// identity and any in-flight claim just as for rename-over-target. Up
    /// to this point the local backup still has its original bytes and inode.
    pub fn finish_office_backup(
        &self,
        backup: &FileRecord,
    ) -> anyhow::Result<Option<(String, FileRecord)>> {
        if !matches!(
            OfficeTemp::parse(&backup.metadata.name),
            Some(OfficeTemp::HexBackup | OfficeTemp::WordBackup)
        ) {
            return Ok(None);
        }
        let pair: Option<(String, String)> = self
            .connect()?
            .query_row(
                "SELECT s.remote_id, b.office_backup_from FROM files b
                 JOIN files s ON s.remote_id=b.office_replacement_id AND s.office_replacement_id=b.remote_id
                 WHERE b.remote_id=?1 AND b.path=?2 AND b.upload_after>?3 AND b.office_backup_from=s.path",
                params![backup.metadata.remote_id, backup.metadata.path, now_unix()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((source, original)) = pair else {
            return Ok(None);
        };
        let Some(saved) = self.get_by_remote_id(&source)? else {
            return Ok(None);
        };
        let result = self.replace_file(&saved, backup, &original, true)?;
        Ok(result.map(|record| (source, record)))
    }

    fn replace_file(
        &self,
        expected_source: &FileRecord,
        expected_target: &FileRecord,
        new_path: &str,
        rotation: bool,
    ) -> anyhow::Result<Option<FileRecord>> {
        let source_local_id = &expected_source.metadata.remote_id;
        let target_local_id = &expected_target.metadata.remote_id;
        let new_path = normalize_cloud_path(new_path);
        let cache = expected_source
            .cache_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("replacement source has no local content"))?;
        let guard = File::open(cache)?;
        guard.try_lock_shared()?;
        #[cfg(unix)]
        {
            guard.sync_all()?;
            File::open(
                cache
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("missing cache directory"))?,
            )?
            .sync_all()?;
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if rotation {
            let eligible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM files b JOIN files s ON s.remote_id=b.office_replacement_id
                 WHERE b.remote_id=?1 AND s.remote_id=?2 AND b.office_backup_from=?3
                 AND b.upload_after>?4 AND b.path=?5 AND s.path=?3 AND s.cloud_remote_id IS NULL
                 AND (b.cloud_remote_id IS NULL OR b.etag<>'')
                 AND s.office_replacement_id=b.remote_id AND s.upload_after=b.upload_after
                 AND s.upload_path IS NULL AND s.state='dirty' AND s.cache_path IS NOT NULL
                 AND b.state IN ('cached','pinned','dirty','uploading') AND b.cache_path IS NOT NULL
                 AND (b.upload_path IS NULL OR b.upload_path=?3)
                 AND NOT EXISTS(SELECT 1 FROM pending_metadata_operations WHERE local_id=s.remote_id))",
                params![target_local_id, source_local_id, new_path, now_unix(), expected_target.metadata.path], |r| r.get(0))?;
            if !eligible {
                return Ok(None);
            }
            tx.execute(
                "DELETE FROM pending_metadata_operations WHERE local_id=?1 AND kind='move'
                       AND path=(SELECT path FROM files WHERE remote_id=?1)",
                [target_local_id],
            )?;
        }
        // Read both identities under the write transaction: a delta or upload
        // acknowledgement must not change the replacement preconditions.
        let source = self
            .query_record(&tx,
                "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
                params![source_local_id])?
            .ok_or_else(|| anyhow::anyhow!("replacement source disappeared"))?;
        let target = self
            .query_record(&tx,
                "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
                params![target_local_id])?
            .ok_or_else(|| anyhow::anyhow!("replacement target disappeared"))?;
        anyhow::ensure!(
            source.state != FileState::Incomplete
                && !source
                    .cache_path
                    .as_deref()
                    .map(Self::write_failure_pending)
                    .transpose()?
                    .unwrap_or(false),
            "cannot replace a file with an incomplete save"
        );
        if source.metadata.is_dir || target.metadata.is_dir {
            anyhow::bail!("cannot replace a directory as a file");
        }
        anyhow::ensure!(
            rotation || target.metadata.path == new_path,
            "replacement target moved"
        );
        if source_local_id == target_local_id {
            return Ok(Some(target));
        }
        {
            anyhow::ensure!(
                same_replacement_version(expected_source, &source)
                    && (rotation || same_replacement_version(expected_target, &target)),
                "replacement changed while preparing its content"
            );
            let cache = source
                .cache_path
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("replacement source lost its cache"))?;
            let named = cache.symlink_metadata()?;
            let locked = guard.metadata()?;
            anyhow::ensure!(
                named.is_file() && locked.is_file(),
                "replacement requires a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                anyhow::ensure!(
                    named.dev() == locked.dev() && named.ino() == locked.ino(),
                    "replacement cache changed while locking"
                );
            }
            // Open writers publish their size on close. All other generations
            // must already describe exactly the bytes being handed to the target.
            anyhow::ensure!(
                source.state == FileState::Writing
                    || crate::cache_content_size(cache)? == source.metadata.size,
                "replacement source has incomplete content"
            );
        }
        // An atomic save replaces the target's bytes, not its cloud identity or
        // destination. Keep its pending rename; only the source job is obsolete.
        tx.execute(
            "DELETE FROM pending_metadata_operations WHERE local_id = ?1",
            params![source_local_id],
        )?;
        if !self.excludes_file_name(&cloud_name(&new_path))
            && let Some(source_cloud_id) = source
                .cloud_remote_id
                .as_deref()
                .filter(|source_id| Some(*source_id) != target.cloud_remote_id.as_deref())
        {
            tx.execute(
                r#"
                INSERT INTO pending_deletes(remote_id, path, cache_path, queued_unix)
                VALUES (?1, ?2, NULL, ?3)
                ON CONFLICT(remote_id) DO UPDATE SET path = excluded.path, queued_unix = excluded.queued_unix
                "#,
                params![source_cloud_id, source.metadata.path, now_unix()],
            )?;
        }
        let removed = tx.execute(
            "DELETE FROM files WHERE remote_id = ?1",
            params![source_local_id],
        )?;
        anyhow::ensure!(removed == 1, "replacement source was not removed");
        if target.cache_path != source.cache_path
            && let Some(path) = &target.cache_path
        {
            tx.execute(
                "INSERT OR IGNORE INTO retired_cache(cache_path) VALUES (?1)",
                params![path.to_string_lossy()],
            )?;
        }
        let updated = tx.execute(
            r#"
            UPDATE files
            SET path = ?1,
                parent_path = ?2,
                name = ?3,
                size = ?4,
                modified_unix = ?5,
                state = CASE WHEN ?11 THEN 'local_only' WHEN ?6 = 'writing' THEN 'writing' ELSE 'dirty' END,
                office_backup_from=NULL, office_replacement_id=NULL, upload_retry_seconds=0, upload_after=?12, periodic_open = 0, first_local_ack=NULL,
                first_unpublished_write = CASE WHEN ?6 = 'writing' AND NOT ?11 THEN ?8 ELSE NULL END,
                -- Delayed readers of the former target must not open the new cache.
                download_generation = download_generation + 1,
                cache_path = ?7,
                cache_accessed_unix = ?8,
                local_mode = ?10
            WHERE remote_id = ?9
            "#,
            params![
                new_path,
                parent_cloud_path(&new_path),
                cloud_name(&new_path),
                i64::try_from(source.metadata.size).unwrap_or(i64::MAX),
                source.metadata.modified_unix,
                source.state.as_str(),
                source
                    .cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
                now_unix(),
                target_local_id,
                source.local_mode,
                self.excludes_file_name(&cloud_name(&new_path)),
                super::periodic::office_upload_after(&new_path, source.metadata.size, now_unix()),
            ],
        )?;
        anyhow::ensure!(updated == 1, "replacement target was not updated");
        tx.commit()?;
        self.recompute_pin_inheritance()?;
        self.get_by_remote_id(target_local_id)
    }

    pub fn pending_metadata_operation(
        &self,
        local_id: &str,
    ) -> anyhow::Result<Option<PendingMetadataOperation>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                "SELECT local_id, kind, path, queued_unix FROM pending_metadata_operations WHERE local_id = ?1",
                params![local_id],
                |row| {
                    let kind: String = row.get(1)?;
                    let kind = match kind.as_str() {
                        "create_folder" => PendingMetadataKind::CreateFolder,
                        "move" => PendingMetadataKind::Move,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    };
                    Ok(PendingMetadataOperation {
                        local_id: row.get(0)?,
                        kind,
                        path: row.get(2)?,
                        queued_unix: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn pending_metadata_operations(&self) -> anyhow::Result<Vec<PendingMetadataOperation>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT local_id FROM pending_metadata_operations ORDER BY queued_unix, local_id",
        )?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        ids.into_iter()
            .filter_map(|local_id| self.pending_metadata_operation(&local_id).transpose())
            .collect()
    }

    pub fn complete_metadata_operation(
        &self,
        local_id: &str,
        expected_path: &str,
        entry: &MetadataEntry,
    ) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_path = tx
            .query_row(
                "SELECT path FROM files WHERE remote_id = ?1",
                params![local_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let still_current = current_path.as_deref() == Some(&normalize_cloud_path(expected_path));
        tx.execute(
            "UPDATE files SET cloud_remote_id = ?1, etag = ?2, modified_unix = CASE WHEN is_dir = 1 THEN ?3 ELSE modified_unix END, state = CASE WHEN ?4 = 1 AND state = 'dirty' THEN 'cached' ELSE state END WHERE remote_id = ?5",
            params![
                entry.remote_id,
                entry.etag,
                entry.modified_unix,
                entry.is_dir as i64,
                local_id
            ],
        )?;
        if still_current {
            tx.execute(
                "DELETE FROM pending_metadata_operations WHERE local_id = ?1 AND path = ?2",
                params![local_id, normalize_cloud_path(expected_path)],
            )?;
        }
        tx.commit()?;
        Ok(still_current)
    }

    // Re-read under a write transaction: the caller's snapshot may predate a save.
    pub fn remove_by_remote_id(&self, remote_id: &str) -> anyhow::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM pending_metadata_operations WHERE local_id = ?1",
            params![remote_id],
        )?;
        tx.execute("DELETE FROM files WHERE remote_id = ?1", params![remote_id])?;
        tx.commit()?;
        self.recompute_pin_inheritance()
    }

    /// Return false when a cloud identity or transfer claim requires a tombstone.
    pub fn remove_local_only_file(&self, local_id: &str) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let safe: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM files
            WHERE remote_id = ?1 AND state = 'local_only' AND cloud_remote_id IS NULL AND upload_path IS NULL)", params![local_id], |row| row.get(0))?;
        if !safe {
            return Ok(false);
        }
        tx.execute(
            "INSERT OR IGNORE INTO retired_cache(cache_path)
            SELECT cache_path FROM files WHERE remote_id = ?1 AND cache_path IS NOT NULL",
            params![local_id],
        )?;
        let changed = tx.execute(
            "DELETE FROM files WHERE remote_id = ?1 AND state = 'local_only'",
            params![local_id],
        )?;
        anyhow::ensure!(changed == 1, "local-only file changed during unlink");
        tx.execute(
            "DELETE FROM pending_metadata_operations WHERE local_id = ?1",
            params![local_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn queue_pending_delete(&self, record: &FileRecord) -> anyhow::Result<PendingDelete> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Upload acknowledgement may have bound a cloud ID since the FUSE snapshot.
        // Claiming an upload and hiding a file must serialize in SQLite as well.
        let record = self.query_record(&tx,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
            params![record.metadata.remote_id])?
            .ok_or_else(|| anyhow::anyhow!("cannot delete an unknown local item"))?;
        let (upload_path, upload_target_id, upload_cache_path): (Option<String>, Option<String>, Option<String>) = tx.query_row(
            "SELECT upload_path, upload_target_id, upload_cache_path FROM files WHERE remote_id = ?1",
            params![record.metadata.remote_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        // Replaying an uncertain create for deletion would send the failed
        // bytes from this cache. Keep the original row until the claim settles.
        anyhow::ensure!(
            upload_path.is_none()
                || upload_target_id.is_some()
                || upload_cache_path
                    .as_deref()
                    .map(Path::new)
                    .is_some_and(|path| Some(path) != record.cache_path.as_deref())
                || (record.state != FileState::Incomplete
                    && !record
                        .cache_path
                        .as_deref()
                        .map(Self::write_failure_pending)
                        .transpose()?
                        .unwrap_or(false)),
            "cannot delete an incomplete save with an unconfirmed create"
        );
        // Legacy interrupted Uploading records predate the durable transfer claim.
        let upload_target_id = if upload_path.is_none() && record.state == FileState::Uploading {
            record.cloud_remote_id.clone()
        } else {
            upload_target_id
        };
        let upload_path = upload_path.or_else(|| {
            (record.state == FileState::Uploading).then(|| record.metadata.path.clone())
        });
        let upload_cache_path = upload_cache_path
            .map(PathBuf::from)
            .or_else(|| upload_path.as_ref().and(record.cache_path.clone()));
        let queued_unix = now_unix();
        tx.execute(
            "DELETE FROM pending_metadata_operations WHERE local_id = ?1",
            params![record.metadata.remote_id],
        )?;
        tx.execute(
            r#"
            INSERT INTO pending_deletes(remote_id, path, cache_path, queued_unix, local_id,
                cloud_remote_id, upload_path, upload_target_id, upload_cache_path, upload_create_sha256)
            VALUES (?1, ?2, ?3, ?4, ?1, ?5, ?6, ?7, ?8,
                (SELECT upload_create_sha256 FROM files WHERE remote_id=?1 AND upload_path=?6 AND upload_cache_path=?8))
            ON CONFLICT(remote_id) DO UPDATE SET
                path = excluded.path,
                cache_path = excluded.cache_path,
                queued_unix = excluded.queued_unix,
                local_id = excluded.local_id,
                cloud_remote_id = excluded.cloud_remote_id,
                upload_path = excluded.upload_path,
                upload_target_id = excluded.upload_target_id,
                upload_cache_path = excluded.upload_cache_path,
                upload_create_sha256 = excluded.upload_create_sha256
            "#,
            params![
                record.metadata.remote_id,
                record.metadata.path,
                record
                    .cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
                queued_unix,
                record.cloud_remote_id,
                upload_path,
                upload_target_id,
                upload_cache_path
                    .as_ref()
                    .map(|path| path.to_string_lossy()),
            ],
        )?;
        if record.metadata.is_dir {
            tx.execute(
                r#"
                DELETE FROM files
                WHERE remote_id = ?1
                   OR path = ?2
                   OR substr(path, 1, length(?2) + 1) = ?2 || '/'
                "#,
                params![record.metadata.remote_id, record.metadata.path],
            )?;
        } else {
            tx.execute(
                "DELETE FROM files WHERE remote_id = ?1",
                params![record.metadata.remote_id],
            )?;
        }
        tx.commit()?;
        self.recompute_pin_inheritance()?;
        Ok(PendingDelete {
            remote_id: record.metadata.remote_id.clone(),
            local_id: Some(record.metadata.remote_id),
            cloud_remote_id: record.cloud_remote_id,
            path: record.metadata.path,
            cache_path: record.cache_path,
            queued_unix,
            upload_path,
            upload_target_id,
            upload_cache_path,
            uploaded_path: None,
            attempt_count: 0,
            next_retry_unix: 0,
            last_status: None,
            failure_kind: None,
        })
    }

    pub fn queue_remote_delete(&self, cloud_remote_id: &str, path: &str) -> anyhow::Result<()> {
        // Cleanup of an obsolete upload acknowledgement is not a user unlink.
        // A live record may already have adopted the returned cloud identity.
        let conn = self.connect()?;
        conn.execute(
            r#"
            INSERT INTO pending_deletes(remote_id, cloud_remote_id, path, cache_path, queued_unix)
            SELECT ?1, ?1, ?2, NULL, ?3
            WHERE NOT EXISTS (SELECT 1 FROM files WHERE cloud_remote_id = ?1)
            ON CONFLICT(remote_id) DO UPDATE SET cloud_remote_id = excluded.cloud_remote_id,
                path = excluded.path, queued_unix = excluded.queued_unix
            "#,
            params![cloud_remote_id, normalize_cloud_path(path), now_unix()],
        )?;
        Ok(())
    }

    pub fn pending_deletes(&self) -> anyhow::Result<Vec<PendingDelete>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{PENDING_DELETE_SELECT} ORDER BY queued_unix, path"
        ))?;
        let rows = stmt
            .query_map([], decode_pending_delete)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Queue IDs are local IDs on current entries, cloud IDs on legacy entries.
    pub fn pending_delete_by_id(&self, id: &str) -> anyhow::Result<Option<PendingDelete>> {
        Ok(self
            .connect()?
            .query_row(
                &format!("{PENDING_DELETE_SELECT} WHERE remote_id=?1"),
                [id],
                decode_pending_delete,
            )
            .optional()?)
    }

    pub fn remove_pending_delete(&self, remote_id: &str) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM pending_deletes WHERE remote_id = ?1",
            params![remote_id],
        )?;
        Ok(())
    }

    pub fn is_pending_delete(&self, remote_id: &str, path: &str) -> anyhow::Result<bool> {
        let conn = self.connect()?;
        let path = normalize_cloud_path(path);
        Ok(conn
            .query_row(
                "SELECT 1 FROM pending_deletes WHERE remote_id = ?1 OR cloud_remote_id = ?1 OR path = ?2 OR upload_path = ?2 OR uploaded_path = ?2 LIMIT 1",
                params![remote_id, path],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn pending_delete_for_local_id(
        &self,
        local_id: &str,
    ) -> anyhow::Result<Option<PendingDelete>> {
        Ok(self
            .connect()?
            .query_row(
                &format!(
                    "{PENDING_DELETE_SELECT} WHERE local_id=?1 ORDER BY queued_unix, path LIMIT 1"
                ),
                [local_id],
                decode_pending_delete,
            )
            .optional()?)
    }

    /// A late acknowledgement belongs to the deleted generation, never to a new
    /// file at the same path. Bind it to the tombstone in a single transaction.
    pub fn complete_deleted_upload(
        &self,
        local_id: &str,
        uploaded: &MetadataEntry,
    ) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cloud_id: Option<Option<String>> = tx
            .query_row(
                "SELECT cloud_remote_id FROM pending_deletes WHERE local_id = ?1",
                params![local_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(cloud_id) = cloud_id else {
            return Ok(false);
        };
        if cloud_id
            .as_deref()
            .is_some_and(|id| id != uploaded.remote_id)
        {
            tx.execute(
                "INSERT INTO pending_deletes(remote_id, cloud_remote_id, path, queued_unix)
                 VALUES (?1, ?1, ?2, ?3) ON CONFLICT(remote_id) DO NOTHING",
                params![uploaded.remote_id, uploaded.path, now_unix()],
            )?;
        } else {
            tx.execute(
                "UPDATE pending_deletes SET cloud_remote_id = ?2 WHERE local_id = ?1",
                params![local_id, uploaded.remote_id],
            )?;
        }
        tx.execute("UPDATE pending_deletes SET upload_path = NULL, upload_target_id = NULL, uploaded_path = ?2 WHERE local_id = ?1",
            params![local_id, uploaded.path])?;
        tx.commit()?;
        Ok(true)
    }

    pub fn begin_conflict_upload(
        &self,
        record: &FileRecord,
        path: &str,
        cache_path: &Path,
    ) -> anyhow::Result<bool> {
        if self.excludes_upload(record) || Self::write_failure_pending(cache_path)? {
            return Ok(false);
        }
        Ok(self.connect()?.execute(
            "UPDATE files SET upload_path = ?2, upload_target_id = NULL, upload_cache_path = ?3,
                upload_create_sha256 = CASE WHEN upload_path=?2 AND upload_cache_path=?3
                    AND upload_target_id IS NULL THEN upload_create_sha256 END
             WHERE remote_id = ?1 AND state = 'conflict' AND path = ?4
                 AND cache_path IS ?3 AND etag = ?5",
            params![
                record.metadata.remote_id,
                path,
                cache_path.to_string_lossy(),
                record.metadata.path,
                record.metadata.etag
            ],
        )? == 1)
    }
}

const PENDING_DELETE_SELECT: &str =
    "SELECT remote_id, path, cache_path, queued_unix, local_id,
    COALESCE(cloud_remote_id, CASE WHEN local_id IS NULL AND remote_id NOT LIKE 'local-upload-%' THEN remote_id END),
    upload_path, upload_target_id, upload_cache_path, uploaded_path,
    attempt_count, next_retry_unix, last_status, failure_kind FROM pending_deletes";

fn decode_pending_delete(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingDelete> {
    Ok(PendingDelete {
        remote_id: row.get(0)?,
        path: row.get(1)?,
        cache_path: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
        queued_unix: row.get(3)?,
        local_id: row.get(4)?,
        cloud_remote_id: row.get(5)?,
        upload_path: row.get(6)?,
        upload_target_id: row.get(7)?,
        upload_cache_path: row.get::<_, Option<String>>(8)?.map(PathBuf::from),
        uploaded_path: row.get(9)?,
        attempt_count: row.get(10)?,
        next_retry_unix: row.get(11)?,
        last_status: row.get(12)?,
        failure_kind: row
            .get::<_, Option<String>>(13)?
            .as_deref()
            .map(crate::DeleteFailureKind::parse),
    })
}
