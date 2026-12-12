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
        let state = if self.excludes_upload(record) {
            FileState::LocalOnly
        } else {
            FileState::Writing
        };
        // A prior periodic checkpoint may already have been acknowledged.
        // Recovery must never treat this new write as that clean checkpoint.
        let m = &record.metadata;
        let uploading = self
            .connect()?
            .query_row(
                "UPDATE files SET state=?1, cache_path=?2, cache_accessed_unix=?3,
                periodic_open=0, upload_retry_seconds=0, upload_after=NULL,
                office_backup_from=NULL, office_replacement_id=NULL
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
        Ok(PathResize {
            db: self,
            record,
            cache,
            size,
            state,
            uploading,
        })
    }
}

impl PathResize<'_> {
    /// Publish only the claimed generation. An older in-flight upload can
    /// advance its ETag (or bind its first cloud ID) while the file is synced.
    pub fn finish(self, writer_open: bool) -> anyhow::Result<()> {
        let m = &self.record.metadata;
        let now = now_unix();
        let closed = !writer_open && self.state == FileState::Writing;
        let changed = self.db.connect()?.execute(
            "UPDATE files SET size=?1, modified_unix=?2, upload_after=?3,
                state=CASE WHEN ?4 THEN 'dirty' ELSE state END,
                first_unpublished_write=CASE WHEN ?5 AND state='writing'
                    THEN COALESCE(first_unpublished_write,?2) END
             WHERE remote_id=?6 AND path=?7 AND cache_path=?8 AND state=?9
                AND size=?10 AND modified_unix=?11 AND periodic_open=0
                AND ((cloud_remote_id IS ?12 AND etag=?13) OR
                    (?14 AND upload_cache_path IS NULL AND upload_path IS NULL AND
                        ((?12 IS NOT NULL AND cloud_remote_id=?12) OR
                         (?12 IS NULL AND cloud_remote_id IS NOT NULL AND first_local_ack=etag))))",
            params![
                i64::try_from(self.size)?,
                now,
                if closed {
                    super::periodic::office_upload_after(&m.path, self.size, now)
                } else {
                    None
                },
                closed,
                writer_open,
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
        )?;
        anyhow::ensure!(changed == 1, "truncate target changed before publication");
        Ok(())
    }
}
