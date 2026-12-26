use super::{Database, row_to_record};
use rusqlite::{OptionalExtension, params};

use crate::FileRecord;
use crate::paths::normalize_cloud_path;

const CACHE_STATUS_RECORDS_SQL: &str = r#"
    SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode
    FROM files
    WHERE cache_path IS NOT NULL
       OR state IN ('writing', 'incomplete', 'dirty', 'uploading', 'conflict', 'error')
    ORDER BY path
"#;

impl Database {
    /// Records that contribute cache bytes or pending content to desktop status.
    /// Cloud-only entries are excluded before decoding and sorting their metadata.
    /// This is a display query; synchronization and recovery still use all_records.
    pub fn cache_status_records(&self) -> anyhow::Result<Vec<FileRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(CACHE_STATUS_RECORDS_SQL)?;
        let records = stmt
            .query_map([], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(records)
    }

    pub fn get_by_path(&self, path: &str) -> anyhow::Result<Option<FileRecord>> {
        let conn = self.connect()?;
        let normalized = normalize_cloud_path(path);
        self.query_record(
            &conn,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE path = ?1",
            params![normalized],
        )
    }

    pub fn get_by_remote_id(&self, remote_id: &str) -> anyhow::Result<Option<FileRecord>> {
        let conn = self.connect()?;
        self.query_record(
            &conn,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
            params![remote_id],
        )
    }

    pub fn get_by_cloud_remote_id(
        &self,
        cloud_remote_id: &str,
    ) -> anyhow::Result<Option<FileRecord>> {
        let conn = self.connect()?;
        self.query_record(
            &conn,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE cloud_remote_id = ?1",
            params![cloud_remote_id],
        )
    }

    pub fn list_children(&self, parent_path: &str) -> anyhow::Result<Vec<FileRecord>> {
        let conn = self.connect()?;
        let normalized = normalize_cloud_path(parent_path);
        let mut stmt = conn.prepare(
            r#"
            SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode
            FROM files
            WHERE parent_path = ?1
            ORDER BY is_dir DESC, lower(name), name
            "#,
        )?;
        let records = stmt
            .query_map(params![normalized], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(records)
    }

    pub fn list_descendants(&self, path: &str) -> anyhow::Result<Vec<FileRecord>> {
        let normalized = normalize_cloud_path(path);
        // Bound the BINARY path index to the exact slash-delimited prefix.
        // The root's prefix is "/" itself, but the root is not its own child.
        let stem = normalized.trim_end_matches('/');
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode
            FROM files
            WHERE path >= ?1 AND path < ?2 AND path <> '/'
            ORDER BY path
            "#,
        )?;
        let records = stmt
            .query_map(
                params![format!("{stem}/"), format!("{stem}0")],
                row_to_record,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(records)
    }

    pub fn pin_download_candidates(&self) -> anyhow::Result<Vec<FileRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare("SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode
            FROM files WHERE is_dir=0 AND (pin_explicit=1 OR pin_origin_remote_id IS NOT NULL)
            AND release_pending=0 AND cloud_remote_id IS NOT NULL
            AND state IN ('online_only','hydrating','pinned','cached') ORDER BY path")?;
        Ok(stmt
            .query_map([], row_to_record)?
            .collect::<Result<_, _>>()?)
    }

    pub fn all_records(&self) -> anyhow::Result<Vec<FileRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode
            FROM files
            ORDER BY path
            "#,
        )?;
        let records = stmt
            .query_map([], row_to_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(records)
    }

    pub fn get_state_value(&self, key: &str) -> anyhow::Result<Option<String>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                "SELECT value FROM app_state WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_state_value(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute(
            r#"
            INSERT INTO app_state(key, value)
            VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value
            "#,
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delta_link(&self) -> anyhow::Result<Option<String>> {
        self.get_state_value("onedrive_delta_link")
    }

    pub fn set_delta_link(&self, value: &str) -> anyhow::Result<()> {
        self.set_state_value("onedrive_delta_link", value)
    }
}

#[cfg(test)]
mod cache_status_tests {
    use super::*;

    #[test]
    fn cache_status_reads_committed_data_while_a_writer_holds_the_database() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::new(temp.path().join("mount.sqlite3"));
        db.init()?;
        db.queue_remote_delete("retained", "/committed")?;
        let mut writer = db.connect()?;
        let transaction =
            writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute("UPDATE pending_deletes SET path = '/uncommitted'", [])?;

        let status = Database::for_cache_status(db.path());
        assert_eq!(status.pending_deletes()?[0].path, "/committed");
        assert!(status.pending_metadata_operations()?.is_empty());
        assert!(status.cache_status_records()?.is_empty());
        transaction.rollback()?;
        assert!(status.queue_remote_delete("display", "/display").is_err());
        assert_eq!(db.pending_deletes()?.len(), 1);
        Ok(())
    }

    #[test]
    fn cache_status_retains_cached_content_and_every_pending_state() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::new(temp.path().join("mount.sqlite3"));
        db.init()?;
        let conn = db.connect()?;
        for (id, state, cached) in [
            ("cloud", "online_only", false),
            ("cached", "cached", true),
            ("pinned", "pinned", true),
            ("hydrating", "hydrating", false),
            ("hydrating_cached", "hydrating", true),
            ("writing", "writing", false),
            ("incomplete", "incomplete", false),
            ("dirty", "dirty", false),
            ("uploading", "uploading", false),
            ("conflict", "conflict", false),
            ("error", "error", false),
        ] {
            conn.execute(
                "INSERT INTO files(remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path) VALUES (?1, ?2, '/', ?1, 0, 0, 0, 'etag', ?3, ?4)",
                params![id, format!("/{id}"), state, cached.then_some("missing-cache-file")],
            )?;
        }
        let ids: Vec<_> = db
            .cache_status_records()?
            .into_iter()
            .map(|record| record.metadata.remote_id)
            .collect();
        assert_eq!(
            ids,
            [
                "cached",
                "conflict",
                "dirty",
                "error",
                "hydrating_cached",
                "incomplete",
                "pinned",
                "uploading",
                "writing"
            ]
        );
        // The new display filter must not change the full recovery inventory.
        assert_eq!(db.all_records()?.len(), 11);
        Ok(())
    }

    #[test]
    fn cache_status_uses_partial_index_instead_of_cloud_inventory_scan() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::new(temp.path().join("mount.sqlite3"));
        db.init()?;
        let conn = db.connect()?;
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {CACHE_STATUS_RECORDS_SQL}"))?;
        let details = stmt
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("idx_files_cache_status_v2")),
            "{details:?}"
        );
        Ok(())
    }
}
