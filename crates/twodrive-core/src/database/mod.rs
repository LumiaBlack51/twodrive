use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{FileRecord, FileState, MetadataEntry, NameExclusions};

mod cache;
pub mod cloud;
mod delete_retry;
mod delta_deletes;
pub mod local_journal;
mod metadata;
mod mutations;
mod native_events;
pub use native_events::NativeWatchState;
mod pins;
mod queries;
mod schema;

#[derive(Debug, Clone)]
pub struct Database {
    db_path: PathBuf,
    name_exclusions: NameExclusions,
    metadata_write_lock: Arc<Mutex<()>>,
    read_only_status: bool,
}

impl Database {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            name_exclusions: NameExclusions::default(),
            metadata_write_lock: Arc::new(Mutex::new(())),
            read_only_status: false,
        }
    }

    /// Opens an existing mount database for latency-sensitive display queries.
    /// The caller must leave schema initialization to the mount or maintenance path.
    pub fn for_cache_status(db_path: impl Into<PathBuf>) -> Self {
        Self {
            read_only_status: true,
            ..Self::new(db_path)
        }
    }

    pub fn with_name_exclusions(mut self, rules: NameExclusions) -> Self {
        self.name_exclusions = rules;
        self
    }

    pub fn excludes_file_name(&self, name: &str) -> bool {
        self.name_exclusions.matches(name)
    }

    pub fn excludes_upload(&self, record: &FileRecord) -> bool {
        !record.metadata.is_dir
            && (record.state == FileState::LocalOnly
                || self.excludes_file_name(&record.metadata.name))
    }

    pub fn path(&self) -> &Path {
        &self.db_path
    }

    fn connect(&self) -> anyhow::Result<Connection> {
        if self.read_only_status {
            let conn =
                Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_millis(75))?;
            return Ok(conn);
        }
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        Ok(conn)
    }

    fn query_record<P: rusqlite::Params>(
        &self,
        conn: &Connection,
        sql: &str,
        params: P,
    ) -> anyhow::Result<Option<FileRecord>> {
        Ok(conn.query_row(sql, params, row_to_record).optional()?)
    }
}
fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
    let state_value: String = row.get(8)?;
    let cache_path: Option<String> = row.get(9)?;
    Ok(FileRecord {
        metadata: MetadataEntry {
            remote_id: row.get(0)?,
            path: row.get(1)?,
            parent_path: row.get(2)?,
            name: row.get(3)?,
            is_dir: row.get::<_, i64>(4)? != 0,
            size: row.get::<_, i64>(5)? as u64,
            modified_unix: row.get(6)?,
            created_unix: None,
            etag: row.get(7)?,
        },
        cloud_remote_id: row.get(14)?,
        local_mode: row.get(15)?,
        state: FileState::from_str(&state_value).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(err))
        })?,
        cache_path: cache_path.map(PathBuf::from),
        cache_accessed_unix: row.get(10)?,
        pin_explicit: row.get::<_, i64>(11)? != 0,
        pin_origin_remote_id: row.get(12)?,
        pin_inheritance_blocked: row.get::<_, i64>(13)? != 0,
    })
}
