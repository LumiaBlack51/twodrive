use super::Database;
use rusqlite::{Connection, OptionalExtension};
use std::fs;
use std::sync::{Mutex, OnceLock};

impl Database {
    pub fn init(&self) -> anyhow::Result<()> {
        let _migration_guard = database_init_lock()
            .lock()
            .map_err(|_| anyhow::anyhow!("database initialization lock is poisoned"))?;
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = self.connect()?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS files (
                remote_id TEXT PRIMARY KEY,
                cloud_remote_id TEXT,
                path TEXT NOT NULL UNIQUE,
                parent_path TEXT NOT NULL,
                name TEXT NOT NULL,
                is_dir INTEGER NOT NULL,
                size INTEGER NOT NULL,
                modified_unix INTEGER NOT NULL,
                etag TEXT NOT NULL,
                state TEXT NOT NULL,
                cache_path TEXT,
                cache_accessed_unix INTEGER,
                pin_explicit INTEGER NOT NULL DEFAULT 0,
                pin_origin_remote_id TEXT,
                pin_inheritance_blocked INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_files_parent_path ON files(parent_path);
            CREATE TABLE IF NOT EXISTS app_state (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending_deletes (
                remote_id TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                cache_path TEXT,
                queued_unix INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending_metadata_operations (
                local_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                path TEXT NOT NULL,
                queued_unix INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS retired_cache (
                cache_path TEXT PRIMARY KEY
            );
            "#,
        )?;
        ensure_column(
            &conn,
            "files",
            "cloud_remote_id",
            "ALTER TABLE files ADD COLUMN cloud_remote_id TEXT",
        )?;
        // Only legacy rows need this backfill. A later ownership handoff may
        // intentionally detach a former cloud ID from a local backup forever.
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             UPDATE files SET cloud_remote_id = remote_id
             WHERE cloud_remote_id IS NULL AND remote_id NOT LIKE 'local-upload-%'
                 AND state <> 'local_only'
                 AND NOT EXISTS (SELECT 1 FROM app_state WHERE key = 'cloud_identity_v1_migrated');
             INSERT OR IGNORE INTO app_state(key, value) VALUES ('cloud_identity_v1_migrated', '1');
             COMMIT;",
        )?;
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_files_cloud_remote_id ON files(cloud_remote_id) WHERE cloud_remote_id IS NOT NULL",
            [],
        )?;
        ensure_column(
            &conn,
            "files",
            "cache_accessed_unix",
            "ALTER TABLE files ADD COLUMN cache_accessed_unix INTEGER",
        )?;
        ensure_column(
            &conn,
            "files",
            "pin_explicit",
            "ALTER TABLE files ADD COLUMN pin_explicit INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "pin_origin_remote_id",
            "ALTER TABLE files ADD COLUMN pin_origin_remote_id TEXT",
        )?;
        ensure_column(
            &conn,
            "files",
            "pin_inheritance_blocked",
            "ALTER TABLE files ADD COLUMN pin_inheritance_blocked INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "pending_delta_delete_id",
            "ALTER TABLE files ADD COLUMN pending_delta_delete_id TEXT",
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_pending_delta_delete ON files(pending_delta_delete_id)
             WHERE pending_delta_delete_id IS NOT NULL",
        )?;
        ensure_column(
            &conn,
            "files",
            "release_pending",
            "ALTER TABLE files ADD COLUMN release_pending INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "download_generation",
            "ALTER TABLE files ADD COLUMN download_generation INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "local_mode",
            "ALTER TABLE files ADD COLUMN local_mode INTEGER",
        )?;
        for (table, column) in [
            ("files", "upload_create_sha256"),
            ("pending_deletes", "upload_create_sha256"),
            ("files", "upload_path"),
            ("files", "upload_target_id"),
            ("files", "upload_cache_path"),
            ("pending_deletes", "local_id"),
            ("pending_deletes", "cloud_remote_id"),
            ("pending_deletes", "upload_path"),
            ("pending_deletes", "upload_target_id"),
            ("pending_deletes", "upload_cache_path"),
            ("pending_deletes", "uploaded_path"),
        ] {
            ensure_column(
                &conn,
                table,
                column,
                &format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"),
            )?;
        }
        // Old databases acquire local_id in the migration immediately above.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_pending_deletes_local
             ON pending_deletes(local_id, queued_unix, path) WHERE local_id IS NOT NULL",
            [],
        )?;
        conn.execute(
            "UPDATE pending_deletes SET cloud_remote_id = remote_id
             WHERE local_id IS NULL AND cloud_remote_id IS NULL AND remote_id NOT LIKE 'local-upload-%'",
            [],
        )?;
        for (column, sql) in [
            (
                "attempt_count",
                "ALTER TABLE pending_deletes ADD COLUMN attempt_count INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "next_retry_unix",
                "ALTER TABLE pending_deletes ADD COLUMN next_retry_unix INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "last_status",
                "ALTER TABLE pending_deletes ADD COLUMN last_status INTEGER",
            ),
            (
                "failure_kind",
                "ALTER TABLE pending_deletes ADD COLUMN failure_kind TEXT",
            ),
        ] {
            ensure_column(&conn, "pending_deletes", column, sql)?;
        }
        let migrated = conn
            .query_row(
                "SELECT value FROM app_state WHERE key = 'pin_policy_v1_migrated'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        if !migrated {
            conn.execute_batch(
                r#"
                UPDATE files AS child
                SET pin_explicit = 1
                WHERE child.state = 'pinned'
                  AND NOT EXISTS (
                    SELECT 1
                    FROM files AS parent
                    WHERE parent.path = child.parent_path
                      AND parent.state = 'pinned'
                  );
                INSERT INTO app_state(key, value)
                VALUES ('pin_policy_v1_migrated', '1')
                ON CONFLICT(key) DO UPDATE SET value = excluded.value;
                "#,
            )?;
        }
        ensure_column(
            &conn,
            "files",
            "first_unpublished_write",
            "ALTER TABLE files ADD COLUMN first_unpublished_write INTEGER",
        )?;
        ensure_column(
            &conn,
            "files",
            "last_upload_secs",
            "ALTER TABLE files ADD COLUMN last_upload_secs INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "periodic_open",
            "ALTER TABLE files ADD COLUMN periodic_open INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "first_local_ack",
            "ALTER TABLE files ADD COLUMN first_local_ack TEXT",
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_open_write_timer ON files(first_unpublished_write)
            WHERE first_unpublished_write IS NOT NULL AND state='writing'",
        )?;
        ensure_column(
            &conn,
            "files",
            "upload_after",
            "ALTER TABLE files ADD COLUMN upload_after INTEGER",
        )?;
        ensure_column(
            &conn,
            "files",
            "upload_retry_seconds",
            "ALTER TABLE files ADD COLUMN upload_retry_seconds INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "files",
            "office_backup_from",
            "ALTER TABLE files ADD COLUMN office_backup_from TEXT",
        )?;
        ensure_column(
            &conn,
            "files",
            "office_replacement_id",
            "ALTER TABLE files ADD COLUMN office_replacement_id TEXT",
        )?;
        conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_closed_upload_timer ON files(upload_after) WHERE upload_after IS NOT NULL")?;
        drop(conn);
        if !migrated {
            self.recompute_pin_inheritance()?;
        }
        Ok(())
    }
}
fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    alter_sql: &str,
) -> anyhow::Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == column)
        && let Err(err) = conn.execute_batch(alter_sql)
    {
        let mut retry = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let now_exists = retry
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .any(|name| name == column);
        if !now_exists {
            return Err(err.into());
        }
    }
    Ok(())
}

fn database_init_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}
