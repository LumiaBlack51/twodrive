use super::Database;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::path::Path;

use crate::paths::{cloud_name, normalize_cloud_path, parent_cloud_path};
use crate::{FileRecord, FileState, MetadataEntry, now_unix};

// With files.path's BINARY collation, '/' is immediately followed by '0'.
// This half-open range covers descendants only, including literal %, _ and
// non-ASCII names. Keep the sparse operation queue outermost in the last
// check, so an empty queue never walks the full files index for each child.
const SUBTREE_PROTECTED: &str = "
    SELECT EXISTS(SELECT 1 FROM files f WHERE
        (f.path=?1 OR (f.path>=?1||'/' AND f.path<?1||'0'))
        AND (f.state IN ('local_only','writing','incomplete','dirty','uploading','conflict','error')
            OR f.upload_path IS NOT NULL OR f.upload_cache_path IS NOT NULL
            OR f.upload_target_id IS NOT NULL OR f.pending_delta_delete_id = f.cloud_remote_id
            OR EXISTS(SELECT 1 FROM pending_metadata_operations op WHERE op.local_id=f.remote_id)))
    OR EXISTS(SELECT 1 FROM pending_deletes d WHERE d.path=?1 OR substr(d.path,1,length(?1)+1)=?1||'/')
    OR EXISTS(SELECT 1 FROM pending_metadata_operations op CROSS JOIN files f ON f.remote_id=op.local_id
        WHERE ?1=f.path OR substr(?1,1,length(f.path)+1)=f.path||'/')";

// A shallow listing can prune a whole subtree. Fence every request that was
// issued before publication, including those for the file's ancestors. Do not
// mark the directory as fetched or prevent a later genuine removal.
fn supersede_pending_listings(tx: &rusqlite::Transaction<'_>, path: &str) -> anyhow::Result<()> {
    let mut parent = parent_cloud_path(path);
    loop {
        tx.execute(
            "INSERT INTO app_state(key,value)
             SELECT ?1,value FROM app_state WHERE key=?2
             ON CONFLICT(key) DO UPDATE SET value=excluded.value
             WHERE CAST(excluded.value AS INTEGER) > CAST(app_state.value AS INTEGER)",
            params![
                format!("directory-committed:{parent}"),
                format!("directory-request:{parent}"),
            ],
        )?;
        if parent == "/" {
            return Ok(());
        }
        parent = parent_cloud_path(&parent);
    }
}

/// A move can also invalidate requests inside the moved directory. Restrict
/// the search to the exact key and its BINARY prefix range in the primary key.
pub(super) fn supersede_namespace_listings(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    directory: bool,
) -> anyhow::Result<()> {
    supersede_pending_listings(tx, path)?;
    if directory {
        tx.execute(
            "INSERT INTO app_state(key,value)
             SELECT 'directory-committed:' || substr(key,length('directory-request:')+1),value
             FROM app_state WHERE key=?1 OR (key>=?1||'/' AND key<?1||'0')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value
             WHERE CAST(excluded.value AS INTEGER) > CAST(app_state.value AS INTEGER)",
            [format!("directory-request:{path}")],
        )?;
    }
    Ok(())
}

// Call only for a detached, synced file in the transaction removing its
// reference. Leave unexpected bytes for recovery, never scan the cache.
pub(super) fn retire_clean_cache(
    tx: &rusqlite::Transaction<'_>,
    path: &Path,
    size: u64,
) -> anyhow::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size) {
        tx.execute(
            "INSERT OR IGNORE INTO retired_cache(cache_path) VALUES (?1)",
            [path.to_string_lossy()],
        )?;
    }
    Ok(())
}

impl Database {
    /// Publish the acknowledged recovery copy before retiring only the exact
    /// conflicted generation. A concurrent new save/move must remain pending.
    pub fn complete_missing_conflict_upload(
        &self,
        original: &FileRecord,
        uploaded: &MetadataEntry,
        cache_path: &Path,
    ) -> anyhow::Result<bool> {
        self.complete_conflict_upload(original, uploaded, cache_path, None)
    }

    /// Complete the copy and release its original cache in one writer
    /// transaction. A bound winner keeps the original local identity.
    pub fn complete_conflict_upload(
        &self,
        original: &FileRecord,
        uploaded: &MetadataEntry,
        cache_path: &Path,
        winner: Option<&MetadataEntry>,
    ) -> anyhow::Result<bool> {
        self.complete_conflict_upload_with_identity(
            original,
            uploaded,
            cache_path,
            winner,
            |old, new| old == new,
        )
    }

    /// A snapshot provider may return a new opaque ID when looking up an
    /// existing file by its stable identity. Verify it before updating the
    /// original baseline. The identity check must be local and side-effect free.
    pub fn complete_conflict_upload_with_identity(
        &self,
        original: &FileRecord,
        uploaded: &MetadataEntry,
        cache_path: &Path,
        winner: Option<&MetadataEntry>,
        same_file: impl FnOnce(&str, &str) -> bool,
    ) -> anyhow::Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let present = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE remote_id = ?1)
             AND NOT EXISTS(SELECT 1 FROM pending_deletes WHERE local_id = ?1)",
            params![original.metadata.remote_id],
            |row| row.get::<_, bool>(0),
        )?;
        if !present {
            return Ok(false);
        }
        let copy_id = tx
            .query_row(
                "SELECT remote_id FROM files WHERE cloud_remote_id = ?1",
                params![uploaded.remote_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| uploaded.remote_id.clone());
        anyhow::ensure!(
            copy_id != original.metadata.remote_id,
            "recovery copy reused the missing identity"
        );
        // The acknowledgement may arrive after a same-size rewrite, an
        // atomic save or a rename. Check the claimed generation while holding
        // the same write transaction that will hand off the cache.
        let current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files f WHERE remote_id = ?1 AND state = 'conflict'
               AND cache_path IS ?2 AND cloud_remote_id IS ?3
               AND size = ?4 AND modified_unix = ?5 AND etag = ?6
               AND upload_path = ?7 AND upload_cache_path IS ?2 AND upload_target_id IS NULL
               AND NOT EXISTS(SELECT 1 FROM pending_metadata_operations WHERE local_id = ?1)
               AND (path = ?8 OR EXISTS(SELECT 1 FROM pending_metadata_operations op
                   JOIN files parent ON parent.remote_id = op.local_id
                   WHERE parent.is_dir = 1 AND substr(f.path,1,length(parent.path)+1) = parent.path || '/')))",
            params![original.metadata.remote_id, cache_path.to_string_lossy(), original.cloud_remote_id,
                original.metadata.size as i64, original.metadata.modified_unix, original.metadata.etag,
                uploaded.path, original.metadata.path],
            |row| row.get(0),
        )?;
        let retained: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE (cache_path=?1 AND (remote_id<>?2 OR NOT ?3))
               OR (upload_cache_path=?1 AND remote_id<>?2))
               OR EXISTS(SELECT 1 FROM pending_deletes WHERE cache_path=?1 OR upload_cache_path=?1)",
            params![cache_path.to_string_lossy(), original.metadata.remote_id, current],
            |row| row.get(0),
        )?;
        let copy_delete: Option<String> = tx.query_row(
            "SELECT remote_id FROM pending_deletes WHERE cloud_remote_id=?1 OR remote_id=?1 LIMIT 1",
            params![uploaded.remote_id], |row| row.get(0)).optional()?;
        let already_deleted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM completed_cloud_deletes WHERE cloud_remote_id=?1)",
            params![uploaded.remote_id],
            |row| row.get(0),
        )?;
        if retained {
            anyhow::ensure!(!current, "conflict cache has a second live owner");
            // This name now points at newer bytes. A cloud receipt must not
            // let pruning or deleting the copy remove another file's cache.
            let published = tx.execute(
                "INSERT OR IGNORE INTO files(remote_id, cloud_remote_id, path, parent_path, name,
                    is_dir, size, modified_unix, etag, state, local_mode)
                 SELECT ?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, 'online_only', ?9
                 WHERE NOT EXISTS(SELECT 1 FROM pending_deletes WHERE cloud_remote_id=?2 OR remote_id=?2) AND NOT EXISTS(
                       SELECT 1 FROM completed_cloud_deletes WHERE cloud_remote_id=?2)",
                params![copy_id, uploaded.remote_id, uploaded.path, uploaded.parent_path,
                    uploaded.name, uploaded.size as i64, uploaded.modified_unix, uploaded.etag, original.local_mode],
            )?;
            if published == 1 {
                supersede_pending_listings(&tx, &uploaded.path)?;
            }
        } else if let Some(deleted_id) = copy_delete {
            // This is the COPY's deletion intent, not the original's. Never
            // recreate it or clear an unrelated newer upload on its tombstone.
            let settled = tx.execute(
                "UPDATE pending_deletes SET cache_path=COALESCE(cache_path,?2),
                uploaded_path=COALESCE(uploaded_path,?3) WHERE remote_id=?1",
                params![deleted_id, cache_path.to_string_lossy(), uploaded.path],
            )?;
            anyhow::ensure!(settled == 1, "recovery copy deletion settlement rejected");
        } else if !already_deleted {
            let existing = self.query_record(&tx,
                "SELECT remote_id,path,parent_path,name,is_dir,size,modified_unix,etag,state,cache_path,cache_accessed_unix,pin_explicit,pin_origin_remote_id,pin_inheritance_blocked,cloud_remote_id,local_mode FROM files WHERE remote_id=?1",
                params![copy_id])?;
            if let Some(copy) = &existing {
                anyhow::ensure!(
                    !copy.metadata.is_dir
                        && copy.cloud_remote_id.as_deref() == Some(uploaded.remote_id.as_str()),
                    "recovery copy identity changed"
                );
                anyhow::ensure!(
                    matches!(
                        copy.state,
                        FileState::OnlineOnly
                            | FileState::Cached
                            | FileState::Pinned
                            | FileState::Hydrating
                    ),
                    "recovery copy has a protected local generation"
                );
            }
            let same_version = existing.as_ref().is_none_or(|copy| {
                copy.metadata.etag == uploaded.etag && copy.metadata.size == uploaded.size
            });
            if same_version {
                tx.execute(
                    "INSERT OR IGNORE INTO retired_cache(cache_path)
                     SELECT cache_path FROM files WHERE remote_id=?1
                       AND cache_path IS NOT NULL AND cache_path<>?2",
                    params![copy_id, cache_path.to_string_lossy()],
                )?;
                let published = tx.execute(
                    "INSERT INTO files(remote_id,cloud_remote_id,path,parent_path,name,
                        is_dir,size,modified_unix,etag,state,cache_path,cache_accessed_unix,local_mode)
                     VALUES(?1,?2,?3,?4,?5,0,?6,?7,?8,'cached',?9,?10,?11)
                     ON CONFLICT(remote_id) DO UPDATE SET
                        state=CASE WHEN files.pin_explicit=1 OR files.pin_origin_remote_id IS NOT NULL
                            THEN 'pinned' ELSE 'cached' END,
                        cache_path=excluded.cache_path,cache_accessed_unix=excluded.cache_accessed_unix,
                        download_generation=files.download_generation+1",
                    params![copy_id,uploaded.remote_id,uploaded.path,uploaded.parent_path,
                        uploaded.name,uploaded.size as i64,original.metadata.modified_unix,
                        uploaded.etag,cache_path.to_string_lossy(),now_unix(),original.local_mode])?;
                anyhow::ensure!(published == 1, "recovery copy publication rejected");
                supersede_pending_listings(&tx, &uploaded.path)?;
            }
            // A different observed version is opaque, not permission to roll it
            // back. Preserve its metadata/cache and retire only the acknowledged
            // original claim below. The unattached old cache remains recoverable.
        }
        if current {
            if let Some(winner) = winner {
                anyhow::ensure!(
                    !winner.is_dir
                        && original
                            .cloud_remote_id
                            .as_deref()
                            .is_some_and(|id| same_file(id, &winner.remote_id)),
                    "conflict winner identity changed"
                );
                let changed = tx.execute(
                    "UPDATE files SET state = CASE WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL
                         THEN 'hydrating' ELSE 'online_only' END,
                         cache_path=NULL, cache_accessed_unix=NULL, download_generation=download_generation+1,
                         size=?2, modified_unix=?3, etag=?4, cloud_remote_id=?5 WHERE remote_id=?1",
                    params![original.metadata.remote_id, winner.size as i64, winner.modified_unix, winner.etag, winner.remote_id],
                )?;
                anyhow::ensure!(changed == 1, "conflict winner update rejected");
            } else {
                let removed = tx.execute(
                    "DELETE FROM files WHERE remote_id=?1",
                    [&original.metadata.remote_id],
                )?;
                anyhow::ensure!(removed == 1, "conflict retirement rejected");
            }
        }
        // If a newer local generation kept this row, retire just the failed
        // generation's acknowledged claim, never its newer cache or state.
        tx.execute(
            "UPDATE files SET upload_path = NULL, upload_target_id = NULL, upload_cache_path = NULL, upload_create_sha256 = NULL
             WHERE remote_id = ?1 AND upload_path = ?2 AND upload_cache_path IS ?3
               AND upload_target_id IS NULL",
            params![
                original.metadata.remote_id,
                uploaded.path,
                cache_path.to_string_lossy()
            ],
        )?;
        tx.commit()?;
        self.recompute_pin_inheritance()?;
        if current
            && let Some(winner) = winner
            && winner.path != original.metadata.path
        {
            // Let normal metadata import handle a simultaneous cloud move.
            self.upsert_metadata(winner)?;
        }
        Ok(true)
    }

    pub fn upsert_metadata(&self, entry: &MetadataEntry) -> anyhow::Result<()> {
        self.upsert_metadata_entries([entry], false, None)
            .map(|_| ())
    }

    pub fn upsert_metadata_batch<'a>(
        &self,
        entries: impl IntoIterator<Item = &'a MetadataEntry>,
    ) -> anyhow::Result<()> {
        self.upsert_metadata_entries(entries, true, None)
            .map(|_| ())
    }

    pub fn has_directory_metadata(&self, path: &str) -> anyhow::Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM app_state WHERE key=?1)",
            params![format!("directory:{}", normalize_cloud_path(path))],
            |row| row.get(0),
        )?)
    }

    /// Reserve an ordered fetch generation before starting cloud IO. SQLite,
    /// rather than an in-process gate, coordinates desktop and FUSE owners.
    pub fn begin_directory_refresh(&self, path: &str) -> anyhow::Result<i64> {
        let key = format!("directory-request:{}", normalize_cloud_path(path));
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT value FROM app_state WHERE key=?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        let generation = previous
            .map(|v| v.parse::<i64>())
            .transpose()?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("directory generation exhausted"))?;
        tx.execute(
            "INSERT INTO app_state(key,value) VALUES(?1,?2)
            ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, generation.to_string()],
        )?;
        tx.commit()?;
        Ok(generation)
    }

    /// Commit a complete shallow listing while preserving local work and tombstones.
    pub fn reconcile_directory_metadata(
        &self,
        path: &str,
        entries: &[MetadataEntry],
        generation: i64,
    ) -> anyhow::Result<bool> {
        let path = normalize_cloud_path(path);
        let mut paths = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for entry in entries {
            anyhow::ensure!(
                entry.path != path
                    && parent_cloud_path(&entry.path) == path
                    && !entry.remote_id.is_empty()
                    && entry.parent_path == path
                    && entry.name == cloud_name(&entry.path)
                    && normalize_cloud_path(&entry.path) == entry.path
                    && paths.insert(entry.path.clone())
                    && ids.insert(entry.remote_id.clone()),
                "invalid or duplicate shallow directory entry"
            );
        }
        self.upsert_metadata_entries(entries, true, Some((&path, &paths, generation)))
    }

    fn upsert_metadata_entries<'a>(
        &self,
        entries: impl IntoIterator<Item = &'a MetadataEntry>,
        block_new_pin_inheritance: bool,
        directory: Option<(&str, &std::collections::HashSet<String>, i64)>,
    ) -> anyhow::Result<bool> {
        // Keep identity resolution, local-generation protection and cache
        // invalidation in one writer transaction for both import paths.
        let _writer = self
            .metadata_write_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("metadata write lock is poisoned"))?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((parent, _, generation)) = directory {
            anyhow::ensure!(generation > 0, "invalid directory generation");
            let committed: Option<String> = tx
                .query_row(
                    "SELECT value FROM app_state WHERE key=?1",
                    params![format!("directory-committed:{parent}")],
                    |row| row.get(0),
                )
                .optional()?;
            if committed
                .map(|v| v.parse::<i64>())
                .transpose()?
                .unwrap_or(0)
                >= generation
            {
                return Ok(false);
            }
        }
        for entry in entries {
            let pending_delete = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_deletes WHERE remote_id = ?1 OR cloud_remote_id = ?1 OR path = ?2 OR upload_path = ?2 OR uploaded_path = ?2)",
                params![entry.remote_id, normalize_cloud_path(&entry.path)],
                |row| row.get::<_, bool>(0),
            )?;
            if pending_delete {
                continue;
            }

            let local_id = tx
                .query_row(
                    "SELECT remote_id FROM files WHERE cloud_remote_id = ?1",
                    params![entry.remote_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let local_id = match local_id {
                Some(id) => id,
                None if directory.is_some() => tx
                    .query_row(
                        "SELECT remote_id FROM files WHERE path=?1",
                        params![entry.path],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .unwrap_or_else(|| entry.remote_id.clone()),
                None => entry.remote_id.clone(),
            };
            let pending_metadata = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_metadata_operations op
                 JOIN files ancestor ON ancestor.remote_id = op.local_id
                 WHERE op.local_id = ?1
                    OR ?2 = ancestor.path
                    OR substr(?2, 1, length(ancestor.path) + 1) = ancestor.path || '/'
                    OR EXISTS(SELECT 1 FROM files current WHERE current.remote_id = ?1
                        AND substr(current.path, 1, length(ancestor.path) + 1) = ancestor.path || '/'))",
                params![local_id, entry.path],
                |row| row.get::<_, bool>(0),
            )?;
            if pending_metadata {
                continue;
            }

            let protected_path = tx.query_row(
                r#"
                SELECT EXISTS(
                    SELECT 1 FROM files
                    WHERE path = ?1
                      AND remote_id <> ?2
                      AND (state IN ('local_only', 'writing', 'incomplete', 'dirty', 'uploading', 'conflict', 'error')
                           OR upload_path IS NOT NULL OR upload_cache_path IS NOT NULL
                           OR upload_target_id IS NOT NULL
                           OR pending_delta_delete_id = cloud_remote_id)
                )
                "#,
                params![entry.path, local_id],
                |row| row.get::<_, bool>(0),
            )?;
            let protected_id = tx.query_row(
                r#"
                SELECT EXISTS(
                    SELECT 1 FROM files
                    WHERE remote_id = ?1
                      AND (state IN ('local_only', 'writing', 'incomplete', 'dirty', 'uploading', 'conflict', 'error')
                           OR (?2 AND (upload_path IS NOT NULL OR upload_cache_path IS NOT NULL
                                      OR upload_target_id IS NOT NULL))
                           OR pending_delta_delete_id = cloud_remote_id)
                )
                "#,
                params![local_id, directory.is_some()],
                |row| row.get::<_, bool>(0),
            )?;
            if protected_path || protected_id {
                continue;
            }

            // Detach and retire the old version atomically. Reclamation waits
            // for every durable reference and locked reader/upload to finish.
            {
                // An incoming move may both replace the destination and
                // invalidate a previous body of its own. Retire both owners.
                let mut stmt = tx.prepare(
                    "SELECT cache_path, size FROM files
                     WHERE is_dir = 0 AND cache_path IS NOT NULL AND state IN ('cached', 'pinned')
                       AND ((remote_id = ?1 AND (etag <> ?2 OR size <> ?3 OR is_dir <> ?4))
                         OR (path = ?5 AND remote_id <> ?1 AND cloud_remote_id IS NOT NULL))",
                )?;
                let obsolete = stmt.query_map(
                    params![
                        local_id,
                        entry.etag,
                        entry.size as i64,
                        entry.is_dir as i64,
                        entry.path
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
                )?;
                for row in obsolete {
                    let (path, size) = row?;
                    retire_clean_cache(&tx, Path::new(&path), size)?;
                }
            }
            tx.execute(
                "UPDATE files SET cache_path = NULL, cache_accessed_unix = NULL,
                    state = 'online_only', download_generation = download_generation + 1
                 WHERE remote_id = ?1 AND is_dir = 0
                   AND (etag <> ?2 OR size <> ?3 OR is_dir <> ?4)",
                params![local_id, entry.etag, entry.size as i64, entry.is_dir as i64],
            )?;
            let old_path = tx
                .query_row(
                    "SELECT path FROM files WHERE remote_id = ?1",
                    params![local_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            tx.execute(
                "DELETE FROM files WHERE path = ?1 AND remote_id <> ?2",
                params![entry.path, local_id],
            )?;
            tx.execute(
                r#"
                INSERT INTO files (
                    remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state,
                    cloud_remote_id,
                    pin_inheritance_blocked
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ON CONFLICT(remote_id) DO UPDATE SET
                    path = excluded.path,
                    parent_path = excluded.parent_path,
                    name = excluded.name,
                    is_dir = excluded.is_dir,
                    size = excluded.size,
                    modified_unix = CASE
                        WHEN files.is_dir = 0 AND files.etag <> ''
                             AND files.etag = excluded.etag AND files.size = excluded.size
                        THEN files.modified_unix
                        ELSE excluded.modified_unix
                    END,
                    etag = excluded.etag,
                    cloud_remote_id = excluded.cloud_remote_id
                "#,
                params![
                    local_id,
                    entry.path,
                    entry.parent_path,
                    entry.name,
                    entry.is_dir as i64,
                    entry.size as i64,
                    entry.modified_unix,
                    entry.etag,
                    FileState::OnlineOnly.as_str(),
                    (!entry.remote_id.starts_with("local-upload-")).then_some(&entry.remote_id),
                    block_new_pin_inheritance as i64,
                ],
            )?;

            if let Some(old_path) = old_path.filter(|old_path| old_path != &entry.path) {
                let descendants = {
                    let mut stmt = tx.prepare(
                        r#"
                        SELECT remote_id, path FROM files
                        WHERE (
                            ?1 = '/' AND path <> '/' AND substr(path, 1, 1) = '/'
                        ) OR (
                            ?1 <> '/' AND substr(path, 1, length(?1) + 1) = ?1 || '/'
                        )
                        ORDER BY path
                        "#,
                    )?;
                    stmt.query_map(params![old_path], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
                };
                for (remote_id, old_descendant_path) in descendants {
                    let suffix = old_descendant_path
                        .strip_prefix(&old_path)
                        .ok_or_else(|| anyhow::anyhow!("descendant path lost its parent prefix"))?;
                    let path = normalize_cloud_path(&format!("{}{suffix}", entry.path));
                    tx.execute(
                        "UPDATE files SET path = ?1, parent_path = ?2, name = ?3 WHERE remote_id = ?4",
                        params![path, parent_cloud_path(&path), cloud_name(&path), remote_id],
                    )?;
                }
            }
        }
        if let Some((parent, present, generation)) = directory {
            tx.execute("INSERT INTO app_state(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("directory:{parent}"), now_unix().to_string()])?;
            tx.execute("INSERT INTO app_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("directory-committed:{parent}"),generation.to_string()])?;
            let children = {
                let mut stmt =
                    tx.prepare("SELECT remote_id, path FROM files WHERE parent_path=?1")?;
                stmt.query_map(params![parent], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
            };
            let mut protected = tx.prepare(SUBTREE_PROTECTED)?;
            let mut retire = tx.prepare(
                "SELECT cache_path, size FROM files
                 WHERE (path=?1 OR (path>=?1||'/' AND path<?1||'0'))
                   AND is_dir=0 AND cache_path IS NOT NULL AND state IN ('cached','pinned')",
            )?;
            let mut remove = tx.prepare(
                "DELETE FROM files WHERE remote_id=?1 OR (path>=?2||'/' AND path<?2||'0')",
            )?;
            for (id, path) in children {
                if present.contains(&path) {
                    continue;
                }
                // Preserve the whole absent subtree if any local generation or
                // durable namespace operation still needs it. SQL runs under
                // the same writer transaction as metadata import.
                if protected.query_row(params![path], |row| row.get::<_, bool>(0))? {
                    continue;
                }
                for row in retire.query_map(params![path], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
                })? {
                    let (cache, size) = row?;
                    retire_clean_cache(&tx, Path::new(&cache), size)?;
                }
                remove.execute(params![id, path])?;
            }
        }
        tx.commit()?;
        self.recompute_pin_inheritance()?;
        Ok(true)
    }

    pub fn bind_cloud_identity(
        &self,
        local_id: &str,
        cloud_remote_id: &str,
        etag: &str,
    ) -> anyhow::Result<()> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE files SET cloud_remote_id = ?1, etag = ?2 WHERE remote_id = ?3",
            params![cloud_remote_id, etag, local_id],
        )?;
        if changed == 0 {
            anyhow::bail!("cannot bind cloud identity for unknown item {local_id}");
        }
        Ok(())
    }

    pub fn commit_uploaded(
        &self,
        local_id: &str,
        requested_path: &str,
        uploaded: &MetadataEntry,
        cache_path: &Path,
    ) -> anyhow::Result<FileRecord> {
        self.commit_upload_receipt(local_id, requested_path, uploaded, cache_path, None)
    }

    /// Settle only the upload this worker claimed. A reopened file can have
    /// newer local bytes while still depending on the same cloud baseline.
    pub fn commit_claimed_upload(
        &self,
        original: &FileRecord,
        uploaded: &MetadataEntry,
        cache_path: &Path,
    ) -> anyhow::Result<FileRecord> {
        self.commit_upload_receipt(
            &original.metadata.remote_id,
            &original.metadata.path,
            uploaded,
            cache_path,
            Some(original),
        )
    }

    fn commit_upload_receipt(
        &self,
        local_id: &str,
        requested_path: &str,
        uploaded: &MetadataEntry,
        cache_path: &Path,
        original: Option<&FileRecord>,
    ) -> anyhow::Result<FileRecord> {
        // Upload acknowledgement changes the cloud version, not the local
        // content's mtime. Readers such as Poppler reject saves if that mtime
        // changes after open. Matching delta echoes must preserve it as well.
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = self
            .query_record(
                &tx,
                "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
                params![local_id],
            )?
            .ok_or_else(|| anyhow::anyhow!("uploaded local item disappeared: {local_id}"))?;
        let (has_claim, owns_claim): (bool, bool) = tx.query_row(
            "SELECT upload_path IS NOT NULL,
                upload_path IS ?2 AND upload_cache_path IS ?3 AND upload_target_id IS cloud_remote_id
             FROM files WHERE remote_id=?1",
            params![local_id, requested_path, cache_path.to_string_lossy()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if (has_claim && !owns_claim)
            || original.is_some_and(|snapshot| {
                !owns_claim
                    || current.cloud_remote_id != snapshot.cloud_remote_id
                    || current.metadata.etag != snapshot.metadata.etag
                    || (current.state == FileState::Uploading
                        && (current.metadata.size != snapshot.metadata.size
                            || current.metadata.modified_unix != snapshot.metadata.modified_unix))
            })
        {
            // Another operation owns the baseline or upload claim now.
            return Ok(current);
        }
        // Snapshot-based adapters return a different opaque ID for the same
        // object after a write. Advance the pair only for the exact target.
        if current
            .cloud_remote_id
            .as_ref()
            .is_some_and(|id| id != &uploaded.remote_id)
            && (!owns_claim
                || uploaded.path != requested_path
                || uploaded.is_dir
                || uploaded.etag.is_empty()
                || current.metadata.etag.is_empty())
        {
            return Ok(current);
        }
        let is_current_generation = current.metadata.path == normalize_cloud_path(requested_path)
            && current.state == FileState::Uploading
            && current.cache_path.as_deref() == Some(cache_path);
        let needs_cloud_move = current.metadata.path != normalize_cloud_path(requested_path)
            && current.cloud_remote_id.is_none();
        if current.cloud_remote_id.is_none() {
            // A first PUT can be visible to delta before its acknowledgement.
            // If the user has already renamed the unbound local record, delta
            // may import a clean alias at the old name. Coalesce only an exact
            // server echo, never another edited/pinned/moving local identity.
            let alias: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT remote_id, cache_path FROM files
                 WHERE cloud_remote_id = ?1 AND remote_id <> ?2 AND path = ?3
                   AND etag = ?4 AND size = ?5 AND is_dir = 0 AND pin_explicit = 0
                   AND state IN ('online_only', 'cached', 'pinned', 'hydrating')
                   AND NOT EXISTS(SELECT 1 FROM pending_metadata_operations op
                       WHERE op.local_id = files.remote_id)",
                    params![
                        uploaded.remote_id,
                        local_id,
                        normalize_cloud_path(requested_path),
                        uploaded.etag,
                        uploaded.size as i64
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((alias_id, cache)) = alias {
                if let Some(cache) = cache {
                    tx.execute(
                        "INSERT OR IGNORE INTO retired_cache(cache_path) VALUES (?1)",
                        params![cache],
                    )?;
                }
                tx.execute("DELETE FROM files WHERE remote_id = ?1", params![alias_id])?;
            }
        }
        tx.execute(
            r#"
            UPDATE files
            SET upload_path = NULL, upload_target_id = NULL, upload_cache_path = NULL, upload_create_sha256 = NULL,
                cloud_remote_id = ?1, etag = ?2,
                modified_unix = CASE WHEN ?3 = 1 THEN ?4 ELSE modified_unix END,
                size = CASE WHEN ?3 = 1 THEN ?5 ELSE size END,
                state = CASE
                    WHEN ?3 = 0 THEN state
                    WHEN pin_explicit = 1 OR pin_origin_remote_id IS NOT NULL THEN 'pinned'
                    ELSE 'cached'
                END,
                cache_path = CASE WHEN ?3 = 1 THEN ?6 ELSE cache_path END,
                cache_accessed_unix = CASE WHEN ?3 = 1 THEN ?7 ELSE cache_accessed_unix END
            WHERE remote_id = ?8
            "#,
            params![
                uploaded.remote_id,
                uploaded.etag,
                is_current_generation as i64,
                current.metadata.modified_unix,
                i64::try_from(uploaded.size).unwrap_or(i64::MAX),
                cache_path.to_string_lossy(),
                now_unix(),
                local_id,
            ],
        )?;
        supersede_pending_listings(&tx, &current.metadata.path)?;
        if current.metadata.path != requested_path {
            supersede_pending_listings(&tx, requested_path)?;
        }
        if needs_cloud_move {
            tx.execute(
                r#"
                INSERT INTO pending_metadata_operations(local_id, kind, path, queued_unix, source_path)
                VALUES (?1, 'move', ?2, ?3, ?4)
                ON CONFLICT(local_id) DO UPDATE SET
                    kind = 'move',
                    path = excluded.path,
                    source_path = excluded.source_path,
                    queued_unix = excluded.queued_unix
                "#,
                params![local_id, current.metadata.path, now_unix(), requested_path],
            )?;
        }
        tx.commit()?;
        self.get_by_remote_id(local_id)?
            .ok_or_else(|| anyhow::anyhow!("committed upload disappeared: {local_id}"))
    }
}
