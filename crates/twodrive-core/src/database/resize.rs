//! Path-based FUSE truncation has no write handle to own the cache until close.
use super::Database;
use crate::{FileRecord, FileState, now_unix};
use rusqlite::{OptionalExtension, params};
use std::path::Path;

pub struct PathResize<'a> {
    db: &'a Database,
    record: &'a FileRecord,
    cache: &'a Path,
    size: u64,
    state: FileState,
    uploading: bool,
    periodic: bool,
}

impl Database {
    /// Caller holds the cache file and snapshot locks. Persist ownership before
    /// changing any bytes, without advertising the new length until sync.
    pub fn claim_path_resize<'a>(
        &'a self,
        record: &'a FileRecord,
        cache: &'a Path,
        size: u64,
    ) -> anyhow::Result<PathResize<'a>> {
        anyhow::ensure!(size <= i64::MAX as u64, "invalid file size");
        anyhow::ensure!(
            record.cache_path.as_deref() == Some(cache)
                || (size == 0 && record.cache_path.is_none()),
            "truncate requires the inspected cache"
        );
        let state = if record.state == FileState::Incomplete {
            FileState::Incomplete
        } else if self.excludes_upload(record) {
            FileState::LocalOnly
        } else {
            FileState::Writing
        };
        // A prior periodic checkpoint may already have been acknowledged.
        // Recovery must never treat this new write as that clean checkpoint.
        let m = &record.metadata;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let periodic = tx.query_row(
            "SELECT periodic_open FROM files WHERE remote_id=?1",
            [&m.remote_id],
            |row| row.get(0),
        )?;
        // Leave retry and Office scheduling intact until set_len succeeds.
        let uploading = tx
            .query_row(
                "UPDATE files SET state=?1, cache_path=?2, cache_accessed_unix=?3,
                periodic_open=0
             WHERE remote_id=?4 AND path=?5 AND is_dir=0 AND state=?6 AND cache_path IS ?7
                AND cloud_remote_id IS ?8 AND etag=?9 AND size=?10 AND modified_unix=?11
             RETURNING upload_cache_path IS ?2 AND upload_path IS NOT NULL",
                params![
                    state.as_str(),
                    cache.to_string_lossy(),
                    now_unix(),
                    m.remote_id,
                    m.path,
                    record.state.as_str(),
                    record.cache_path.as_ref().map(|p| p.to_string_lossy()),
                    record.cloud_remote_id,
                    m.etag,
                    m.size as i64,
                    m.modified_unix
                ],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("truncate target changed before claim"))?;
        tx.commit()?;
        Ok(PathResize {
            db: self,
            record,
            cache,
            size,
            state,
            uploading,
            periodic,
        })
    }
}

impl PathResize<'_> {
    /// Only when set_len (or the Office transaction) did not change bytes.
    pub fn restore(self) -> anyhow::Result<()> {
        self.complete(false, true)
    }

    /// Publish only the claimed generation. An older in-flight upload can
    /// advance its ETag (or bind its first cloud ID) while the file is synced.
    pub fn finish(&self, writer_open: bool) -> anyhow::Result<()> {
        self.complete(writer_open, false)
    }

    fn complete(&self, writer_open: bool, restore: bool) -> anyhow::Result<()> {
        let m = &self.record.metadata;
        let now = now_unix();
        let reset = self.state == FileState::Incomplete && self.size == 0;
        let local = reset && self.db.excludes_upload(self.record);
        let closed = !writer_open && (self.state == FileState::Writing || reset && !local);
        let mut conn = self.db.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files
             WHERE remote_id=?1 AND path=?2 AND cache_path=?3 AND state=?4
                AND size=?5 AND modified_unix=?6 AND periodic_open=0
                AND ((cloud_remote_id IS ?7 AND etag=?8) OR
                    (?9 AND upload_cache_path IS NULL AND upload_path IS NULL AND
                        ((?7 IS NOT NULL AND cloud_remote_id=?7) OR
                         (?7 IS NULL AND cloud_remote_id IS NOT NULL AND first_local_ack=etag)))))",
            params![
                m.remote_id,
                m.path,
                self.cache.to_string_lossy(),
                self.state.as_str(),
                m.size as i64,
                m.modified_unix,
                self.record.cloud_remote_id,
                m.etag,
                self.uploading
            ],
            |row| row.get(0),
        )?;
        anyhow::ensure!(owned, "truncate target changed before publication");
        let changed = if restore {
            tx.execute(
                "UPDATE files SET state=CASE
                    WHEN ?1 IN ('cached','pinned') AND ?2 IS NOT NULL THEN
                        CASE WHEN pin_explicit=1 OR pin_origin_remote_id IS NOT NULL
                             THEN 'pinned' ELSE 'cached' END
                    WHEN ?1='uploading' AND upload_path IS NULL THEN 'dirty'
                    ELSE ?1 END, cache_path=?2, periodic_open=?3, cache_accessed_unix=?4
                 WHERE remote_id=?5",
                params![
                    self.record.state.as_str(),
                    self.record.cache_path.as_ref().map(|p| p.to_string_lossy()),
                    self.periodic,
                    self.record.cache_accessed_unix,
                    m.remote_id
                ],
            )?
        } else {
            tx.execute(
                "UPDATE files SET size=?1, modified_unix=?2, upload_after=?3, upload_retry_seconds=0,
                    office_backup_from=NULL, office_replacement_id=NULL,
                    state=CASE WHEN ?4 THEN 'dirty' WHEN ?7 THEN 'local_only'
                        WHEN ?8 THEN 'writing' ELSE state END,
                    first_unpublished_write=CASE WHEN ?5 AND state='writing'
                        THEN COALESCE(first_unpublished_write,?2) END
                 WHERE remote_id=?6",
                params![i64::try_from(self.size)?, now,
                    if closed { super::periodic::office_upload_after(&m.path, self.size, now) } else { None },
                    closed, writer_open, m.remote_id, local, reset],
            )?
        };
        anyhow::ensure!(changed == 1, "truncate target was not updated");
        tx.commit()?;
        Ok(())
    }
}
