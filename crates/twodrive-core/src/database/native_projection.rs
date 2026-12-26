//! Publication claims precede filesystem changes. A prepared claim alone never
//! authorizes hydration; completion binds its exact version to a physical file.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeProjection {
    pub local_id: String,
    pub root_binding: String,
    pub tag: Vec<u8>,
    pub cloud_id: String,
    pub path: String,
    pub etag: String,
    pub size: u64,
    pub modified_unix: i64,
    pub directory: bool,
    pub state: String,
    pub volume_serial: Option<u32>,
    pub native_file_id: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeFileIdentity {
    pub volume_serial: u32,
    pub file_id: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeCaptureBinding {
    pub generation: i64,
    pub physical: NativeFileIdentity,
}
pub(super) fn init(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS local_native_source_imports(sequence INTEGER PRIMARY KEY AUTOINCREMENT,local_id TEXT NOT NULL,root_binding TEXT NOT NULL,payload TEXT NOT NULL,state TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_native_source_import_pending ON local_native_source_imports(local_id) WHERE state IN ('verified','data_ready');")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS local_native_projections(
        local_id TEXT PRIMARY KEY,root_binding TEXT NOT NULL,tag BLOB NOT NULL UNIQUE,
        cloud_id TEXT NOT NULL,path TEXT NOT NULL,etag TEXT NOT NULL,size INTEGER NOT NULL,
        modified_unix INTEGER NOT NULL,directory INTEGER NOT NULL,state TEXT NOT NULL,
        volume_serial INTEGER,native_file_id TEXT);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_native_projection_file
            ON local_native_projections(root_binding,volume_serial,native_file_id)
            WHERE native_file_id IS NOT NULL;
        CREATE TABLE IF NOT EXISTS local_native_captures(local_id TEXT PRIMARY KEY,generation INTEGER NOT NULL,volume_serial INTEGER NOT NULL,file_id TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS local_native_directory_transfers(local_id TEXT PRIMARY KEY,parent_id TEXT NOT NULL,state TEXT NOT NULL,receipt TEXT);
        CREATE TABLE IF NOT EXISTS local_native_moves(local_id TEXT PRIMARY KEY,root_binding TEXT NOT NULL,source_path TEXT NOT NULL,intent TEXT NOT NULL,state TEXT NOT NULL,receipt TEXT);
        CREATE TABLE IF NOT EXISTS local_native_deletes(local_id TEXT PRIMARY KEY,root_binding TEXT NOT NULL,intent TEXT NOT NULL,state TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_native_pending_delete ON local_native_deletes(local_id) WHERE state NOT IN ('applied','cancelled');
        CREATE INDEX IF NOT EXISTS idx_native_delete_tag ON local_native_deletes(root_binding,json_extract(intent,'$.publication.tag'));
        CREATE TABLE IF NOT EXISTS local_native_deleted_archives(archive_id TEXT PRIMARY KEY,local_id TEXT NOT NULL,root_binding TEXT NOT NULL,record_json TEXT NOT NULL,cache_path TEXT,deleted_unix INTEGER NOT NULL);",
    )?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS local_native_backup_copies(sequence INTEGER PRIMARY KEY AUTOINCREMENT,root_binding TEXT NOT NULL,volume_serial INTEGER NOT NULL,file_id TEXT NOT NULL,payload TEXT NOT NULL,state TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_native_pending_backup ON local_native_backup_copies(root_binding,volume_serial,file_id) WHERE state='prepared';")?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS local_native_remote_updates(sequence INTEGER PRIMARY KEY AUTOINCREMENT,local_id TEXT NOT NULL,root_binding TEXT NOT NULL,payload TEXT NOT NULL,state TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_native_remote_pending ON local_native_remote_updates(local_id) WHERE state='prepared';")?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS local_native_remote_removals(sequence INTEGER PRIMARY KEY AUTOINCREMENT,local_id TEXT NOT NULL,root_binding TEXT NOT NULL,payload TEXT NOT NULL,state TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_native_remote_remove_pending ON local_native_remote_removals(local_id) WHERE state='prepared';")?;
    Ok(())
}
pub(super) fn record_capture(
    conn: &rusqlite::Connection,
    id: &str,
    generation: i64,
    expected: &NativeProjection,
    physical: NativeFileIdentity,
) -> anyhow::Result<()> {
    ensure!(
        physical.file_id != 0
            && expected.volume_serial == Some(physical.volume_serial)
            && get(conn, id)?.as_ref() == Some(expected)
            && expected.state == "published",
        "native capture publication changed"
    );
    ensure!(conn.query_row("SELECT EXISTS(SELECT 1 FROM files WHERE remote_id=?1 AND cloud_remote_id=?2 AND path=?3)",params![id,expected.cloud_id,expected.path],|row|row.get::<_,bool>(0))?,"native capture target changed");
    conn.execute("INSERT INTO local_native_captures(local_id,generation,volume_serial,file_id) VALUES(?1,?2,?3,?4)
        ON CONFLICT(local_id) DO UPDATE SET generation=excluded.generation,volume_serial=excluded.volume_serial,file_id=excluded.file_id",params![id,generation,physical.volume_serial,format!("{:016x}",physical.file_id)])?;
    Ok(())
}
pub(super) fn capture(
    conn: &rusqlite::Connection,
    id: &str,
) -> anyhow::Result<Option<NativeCaptureBinding>> {
    let row = conn
        .query_row(
            "SELECT generation,volume_serial,file_id FROM local_native_captures WHERE local_id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(generation, volume_serial, file_id)| {
        Ok(NativeCaptureBinding {
            generation,
            physical: NativeFileIdentity {
                volume_serial,
                file_id: u64::from_str_radix(&file_id, 16)?,
            },
        })
    })
    .transpose()
}
fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NativeProjection> {
    Ok(NativeProjection {
        local_id: row.get(0)?,
        root_binding: row.get(1)?,
        tag: row.get(2)?,
        cloud_id: row.get(3)?,
        path: row.get(4)?,
        etag: row.get(5)?,
        size: row.get(6)?,
        modified_unix: row.get(7)?,
        directory: row.get(8)?,
        state: row.get(9)?,
        volume_serial: row.get(10)?,
        native_file_id: row.get(11)?,
    })
}
const COLUMNS: &str = "local_id,root_binding,tag,cloud_id,path,etag,size,modified_unix,directory,state,volume_serial,native_file_id";
pub(super) fn get(
    conn: &rusqlite::Connection,
    id: &str,
) -> anyhow::Result<Option<NativeProjection>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM local_native_projections WHERE local_id=?1"),
            [id],
            row,
        )
        .optional()?)
}
fn baseline_valid(conn: &rusqlite::Connection, id: &str) -> anyhow::Result<bool> {
    // Keep the normally empty operation queue outermost; allowing SQLite to
    // reorder this join scans every file on each publication even with no work.
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM files f JOIN local_native_projections p ON p.local_id=f.remote_id
        WHERE p.local_id=?1 AND f.cloud_remote_id=p.cloud_id AND f.path=p.path AND f.etag=p.etag
        AND f.size=p.size AND f.modified_unix=p.modified_unix AND f.is_dir=p.directory
        AND f.cache_path IS NULL AND f.state='online_only' AND f.release_pending=0
        AND NOT EXISTS(SELECT 1 FROM local_cache_journal WHERE local_id=f.remote_id)
        AND NOT EXISTS(SELECT 1 FROM local_native_dirty WHERE cloud_id=f.remote_id OR cloud_id=f.cloud_remote_id)
        AND NOT EXISTS(SELECT 1 FROM pending_deletes WHERE local_id=f.remote_id OR remote_id=f.remote_id OR cloud_remote_id=f.cloud_remote_id OR path=f.path)
        AND NOT EXISTS(SELECT 1 FROM pending_metadata_operations op CROSS JOIN files parent WHERE parent.remote_id=op.local_id AND (f.path=parent.path OR substr(f.path,1,length(parent.path)+1)=parent.path||'/'))
        AND NOT EXISTS(SELECT 1 FROM native_event_log WHERE binding=p.root_binding))",[id],|row|row.get(0))?)
}
impl CacheJournal {
    /// Metadata-only fast inventory eligibility, never a data acknowledgement.
    pub fn native_publications_clean(&self, root: &str) -> anyhow::Result<bool> {
        if self.native_work_pending()? {
            return Ok(false);
        }
        Ok(journal_connection(&self.0.db)?.query_row("SELECT NOT EXISTS(SELECT 1 FROM files f LEFT JOIN local_native_projections p ON p.local_id=f.remote_id
            WHERE f.path<>'/' AND (p.local_id IS NULL OR p.root_binding<>?1 OR p.state<>'published' OR p.cloud_id IS NOT f.cloud_remote_id OR p.path<>f.path OR p.etag<>f.etag OR p.size<>f.size OR p.modified_unix<>f.modified_unix OR p.directory<>f.is_dir
                OR (f.cache_path IS NOT NULL AND NOT EXISTS(SELECT 1 FROM local_cache_journal j WHERE j.local_id=f.remote_id))))
            AND NOT EXISTS(SELECT 1 FROM local_native_projections p LEFT JOIN files f ON f.remote_id=p.local_id WHERE p.root_binding=?1 AND f.remote_id IS NULL)
            AND NOT EXISTS(SELECT 1 FROM native_event_log WHERE binding=?1)",[root],|r|r.get(0))?)
    }
    pub fn native_work_ids(&self) -> anyhow::Result<Vec<String>> {
        let conn = journal_connection(&self.0.db)?;
        let mut stmt=conn.prepare("SELECT f.remote_id FROM files f WHERE f.state IN ('dirty','writing','incomplete','uploading','conflict','error','hydrating')
            OR EXISTS(SELECT 1 FROM local_native_dirty n WHERE n.cloud_id=f.remote_id OR n.cloud_id=f.cloud_remote_id)
            OR EXISTS(SELECT 1 FROM local_native_captures c WHERE c.local_id=f.remote_id)
            OR EXISTS(SELECT 1 FROM local_cache_journal j WHERE j.local_id=f.remote_id AND (j.dirty_intent=1 OR j.recovery_required=1 OR j.uncertain_upload=1 OR j.upload_generation IS NOT NULL OR j.writers>0 OR j.generation<>j.acknowledged_generation OR j.base_etag<>f.etag OR j.cloud_path<>f.path OR j.cloud_id IS NOT f.cloud_remote_id OR j.cache_path IS NOT f.cache_path))")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }
    pub fn native_work_pending(&self) -> anyhow::Result<bool> {
        if !self.native_work_ids()?.is_empty() {
            return Ok(true);
        }
        Ok(journal_connection(&self.0.db)?.query_row("SELECT EXISTS(SELECT 1 FROM local_native_moves WHERE state<>'applied')
            OR EXISTS(SELECT 1 FROM local_native_backup_copies WHERE state='prepared')
            OR EXISTS(SELECT 1 FROM local_native_remote_updates WHERE state='prepared')
            OR EXISTS(SELECT 1 FROM local_native_remote_removals WHERE state='prepared')
            OR EXISTS(SELECT 1 FROM local_native_source_imports WHERE state IN ('verified','data_ready'))
            OR EXISTS(SELECT 1 FROM local_native_deletes WHERE state NOT IN ('applied','cancelled'))
            OR EXISTS(SELECT 1 FROM pending_metadata_operations) OR EXISTS(SELECT 1 FROM pending_deletes)
            OR EXISTS(SELECT 1 FROM local_native_projections WHERE state<>'published')
            OR EXISTS(SELECT 1 FROM local_native_creations c WHERE NOT EXISTS(SELECT 1 FROM local_native_projections p WHERE p.local_id=c.local_id AND p.state='published'))",[],|r|r.get(0))?)
    }
    /// Publish a newly created native file only after its create receipt and
    /// retained native/private full-byte verification agree on this generation.
    pub fn with_created_projection_ack(
        &self,
        id: &str,
        generation: i64,
        root: &str,
        creation_receipt: &str,
        physical: NativeFileIdentity,
        action: impl FnOnce(&mut File, &str) -> anyhow::Result<bool>,
    ) -> anyhow::Result<Option<bool>> {
        ensure!(
            id.starts_with("local-upload-") && physical.file_id != 0 && !root.is_empty(),
            "invalid native creation publication"
        );
        let receipt: serde_json::Value = serde_json::from_str(creation_receipt)?;
        let identity = receipt["identity"]
            .as_array()
            .context("creation root identity missing")?
            .iter()
            .map(|v| {
                v.as_u64()
                    .filter(|v| *v <= 255)
                    .map(|v| v as u8)
                    .context("invalid creation root byte")
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        ensure!(
            identity == root.as_bytes()
                && receipt["volume_serial"].as_u64() == Some(physical.volume_serial as u64),
            "creation root binding changed"
        );
        let _guard = self
            .0
            .gate
            .lock()
            .map_err(|_| anyhow::anyhow!("cache gate poisoned"))?;
        let mut conn = journal_connection(&self.0.db)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = snapshot(&tx, id)?;
        if state.generation != generation || !state.sync_confirmed() || !state.resident {
            return Ok(None);
        }
        let record = self.record(id)?;
        let cloud = record
            .cloud_remote_id
            .as_deref()
            .context("native creation has no cloud receipt")?;
        ensure!(get(&tx,id)?.is_none() && tx.query_row("SELECT EXISTS(SELECT 1 FROM local_native_creations WHERE local_id=?1 AND path=?2 AND root_binding=?3 AND cloud_id=?4 AND state='bound')",params![id,record.metadata.path,creation_receipt,cloud],|row|row.get::<_,bool>(0))?,"native creation receipt changed before publication");
        let mut file = self.file(&record, false)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let confirmed = action(&mut file, &state.acknowledged_digest)?;
        if confirmed {
            tx.execute("INSERT INTO local_native_projections(local_id,root_binding,tag,cloud_id,path,etag,size,modified_unix,directory,state,volume_serial,native_file_id)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,'published',?9,?10)",params![id,root,id.as_bytes(),cloud,record.metadata.path,record.metadata.etag,i64::try_from(record.metadata.size)?,record.metadata.modified_unix,physical.volume_serial,format!("{:016x}",physical.file_id)])?;
            tx.execute(
                "UPDATE local_native_creations SET native_binding=?2 WHERE local_id=?1",
                params![
                    id,
                    format!("{:08x}:{:016x}", physical.volume_serial, physical.file_id)
                ],
            )?;
        }
        tx.commit()?;
        Ok(Some(confirmed))
    }
    /// Advance only after the callback verifies the current native bytes and
    /// acknowledges them while retaining its physical native lease.
    pub fn with_native_projection_ack(
        &self,
        id: &str,
        generation: i64,
        expected: &NativeProjection,
        action: impl FnOnce(&mut File, &str) -> anyhow::Result<bool>,
    ) -> anyhow::Result<Option<bool>> {
        let _guard = self
            .0
            .gate
            .lock()
            .map_err(|_| anyhow::anyhow!("cache gate poisoned"))?;
        let mut conn = journal_connection(&self.0.db)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = snapshot(&tx, id)?;
        if state.generation != generation || !state.sync_confirmed() || !state.resident {
            return Ok(None);
        }
        ensure!(
            get(&tx, id)?.as_ref() == Some(expected)
                && expected.state == "published"
                && !expected.directory,
            "native projection changed before acknowledgement"
        );
        let record = self.record(id)?;
        ensure!(
            record.cloud_remote_id.as_deref() == Some(expected.cloud_id.as_str())
                && record.metadata.path == expected.path,
            "native acknowledgement target changed"
        );
        let mut file = self.file(&record, false)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let captured = capture(&tx, id)?;
        ensure!(
            captured.is_none_or(|binding| binding.generation == generation),
            "native capture generation changed before acknowledgement"
        );
        let confirmed = action(&mut file, &state.acknowledged_digest)?;
        if confirmed {
            let volume = captured
                .map(|c| c.physical.volume_serial)
                .or(expected.volume_serial)
                .context("native publication volume missing")?;
            let file_id = captured
                .map(|c| format!("{:016x}", c.physical.file_id))
                .or_else(|| expected.native_file_id.clone())
                .context("native publication file identity missing")?;
            ensure!(tx.execute("UPDATE local_native_projections SET etag=?2,size=?3,modified_unix=?4,volume_serial=?5,native_file_id=?6 WHERE local_id=?1 AND state='published'",params![id,record.metadata.etag,i64::try_from(record.metadata.size)?,record.metadata.modified_unix,volume,file_id])?==1,"native projection acknowledgement rejected");
            tx.execute("DELETE FROM local_native_captures WHERE local_id=?1", [id])?;
        }
        tx.commit()?;
        Ok(Some(confirmed))
    }
    /// Idempotent only for the same private publication tag and root. Tags must
    /// be unique per publication; do not reuse cloud IDs as registration tags.
    pub fn prepare_native_projection(
        &self,
        id: &str,
        root: &str,
        tag: &[u8],
    ) -> anyhow::Result<NativeProjection> {
        ensure!(
            !root.is_empty() && root.len() <= 16384 && (16..=4096).contains(&tag.len()),
            "invalid native publication claim"
        );
        let _guard = self
            .0
            .gate
            .lock()
            .map_err(|_| anyhow::anyhow!("cache gate poisoned"))?;
        let mut conn = journal_connection(&self.0.db)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = get(&tx, id)? {
            ensure!(
                existing.root_binding == root && existing.tag == tag && baseline_valid(&tx, id)?,
                "native publication claim changed or needs recovery"
            );
            return Ok(existing);
        }
        ensure!(tx.execute("INSERT INTO local_native_projections(local_id,root_binding,tag,cloud_id,path,etag,size,modified_unix,directory,state)
            SELECT remote_id,?2,?3,cloud_remote_id,path,etag,size,modified_unix,is_dir,'preparing' FROM files
            WHERE remote_id=?1 AND path<>'/' AND cloud_remote_id IS NOT NULL AND etag<>''",params![id,root,tag])?==1,"native publication metadata unavailable");
        ensure!(
            baseline_valid(&tx, id)?,
            "native publication baseline is not clean"
        );
        let projection = get(&tx, id)?.context("native publication claim disappeared")?;
        tx.commit()?;
        Ok(projection)
    }

    /// Supply the physical binding only while holding the owned native metadata
    /// lease. This commit does not replace a later edit, rename or cloud version.
    pub fn complete_native_projection(
        &self,
        id: &str,
        root: &str,
        tag: &[u8],
        volume: u32,
        file_id: u64,
    ) -> anyhow::Result<()> {
        ensure!(file_id != 0, "native file identity missing");
        let _guard = self
            .0
            .gate
            .lock()
            .map_err(|_| anyhow::anyhow!("cache gate poisoned"))?;
        let mut conn = journal_connection(&self.0.db)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = get(&tx, id)?.context("no durable native publication claim")?;
        ensure!(
            existing.root_binding == root && existing.tag == tag && baseline_valid(&tx, id)?,
            "native publication changed before completion"
        );
        let file_id = format!("{file_id:016x}");
        if existing.state == "published" {
            ensure!(
                existing.volume_serial == Some(volume)
                    && existing.native_file_id.as_deref() == Some(file_id.as_str()),
                "native publication physical identity changed"
            );
            return Ok(());
        }
        ensure!(
            existing.state == "preparing",
            "native publication needs explicit recovery"
        );
        ensure!(tx.execute("UPDATE local_native_projections SET state='published',volume_serial=?2,native_file_id=?3 WHERE local_id=?1 AND state='preparing'",params![id,volume,file_id])?==1,"native publication completion rejected");
        tx.commit()?;
        Ok(())
    }

    pub fn native_projections(&self, root: &str) -> anyhow::Result<Vec<NativeProjection>> {
        let conn = journal_connection(&self.0.db)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM local_native_projections WHERE root_binding=?1 ORDER BY local_id"
        ))?;
        Ok(stmt.query_map([root], row)?.collect::<Result<_, _>>()?)
    }
    pub fn native_projection(
        &self,
        root: &str,
        tag: &[u8],
    ) -> anyhow::Result<Option<NativeProjection>> {
        Ok(journal_connection(&self.0.db)?.query_row(&format!("SELECT {COLUMNS} FROM local_native_projections WHERE root_binding=?1 AND tag=?2"),params![root,tag],row).optional()?)
    }
    pub fn native_projection_for_id(&self, id: &str) -> anyhow::Result<Option<NativeProjection>> {
        get(&journal_connection(&self.0.db)?, id)
    }
    pub fn native_capture_binding(&self, id: &str) -> anyhow::Result<Option<NativeCaptureBinding>> {
        capture(&journal_connection(&self.0.db)?, id)
    }
}

#[cfg(test)]
mod performance_tests {
    use super::*;
    #[test]
    fn owned_journal_retains_committed_wal_and_reopens_same_publication() {
        let private = tempfile::tempdir().unwrap();
        let path = private.path().join("catalog.sqlite3");
        let db = Database::new(&path);
        db.init().unwrap();
        db.upsert_metadata(&MetadataEntry::new_file("leaf", "/leaf", 1, 0, "v1"))
            .unwrap();
        let cache = private.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        let journal = CacheJournal::open(db.clone(), &cache, &"a".repeat(64)).unwrap();
        journal
            .prepare_native_projection("leaf", "generated-root", &[7; 32])
            .unwrap();
        journal
            .complete_native_projection("leaf", "generated-root", &[7; 32], 7, 42)
            .unwrap();
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        assert!(
            wal.is_file(),
            "a live owner should retain its committed WAL between short operations"
        );
        {
            let conn = journal_connection(&db).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                2
            );
            assert_eq!(
                get(&conn, "leaf")
                    .unwrap()
                    .unwrap()
                    .native_file_id
                    .as_deref(),
                Some("000000000000002a")
            );
        }
        drop(journal);
        let reopened = CacheJournal::open(db, &cache, &"a".repeat(64)).unwrap();
        let projection = reopened.native_projection_for_id("leaf").unwrap().unwrap();
        assert_eq!(projection.state, "published");
        assert_eq!(projection.volume_serial, Some(7));
        assert_eq!(
            projection.native_file_id.as_deref(),
            Some("000000000000002a")
        );
        assert!(!reopened.native_work_pending().unwrap());
    }
    #[test]
    fn large_catalogue_publication_budget_preserves_pending_parent_guards() {
        let private = tempfile::tempdir().unwrap();
        let db = Database::new(private.path().join("catalog.sqlite3"));
        db.init().unwrap();
        let mut metadata = (0..20_000)
            .map(|i| {
                MetadataEntry::new_file(
                    format!("generated-{i}"),
                    format!("/Other/file-{i}"),
                    1,
                    0,
                    "v1",
                )
            })
            .collect::<Vec<_>>();
        metadata.extend([
            MetadataEntry::new_dir("parent", "/Parent", 0, "v1"),
            MetadataEntry::new_dir("other", "/ParentLike", 0, "v1"),
            MetadataEntry::new_file("leaf", "/Parent/leaf", 1, 0, "v1"),
        ]);
        db.upsert_metadata_batch(&metadata).unwrap();
        let cache = private.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        let journal = CacheJournal::open(db.clone(), &cache, &"a".repeat(64)).unwrap();
        journal
            .prepare_native_projection("leaf", "generated-root", &[7; 32])
            .unwrap();
        let conn = db.connect().unwrap();
        let ticks = std::cell::Cell::new(0usize);
        extern "C" fn budget(data: *mut std::ffi::c_void) -> std::ffi::c_int {
            // SQLite invokes this synchronously on this connection's test thread.
            let ticks = unsafe { &*(data as *const std::cell::Cell<usize>) };
            ticks.set(ticks.get() + 1);
            i32::from(ticks.get() >= 10)
        }
        // Bound VM work, not elapsed wall time: unrelated catalogue size must
        // not turn an empty pending-operation guard into a full table scan.
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(
                conn.handle(),
                1000,
                Some(budget),
                (&ticks as *const std::cell::Cell<usize>).cast_mut().cast(),
            );
        }
        let clean = baseline_valid(&conn, "leaf");
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(conn.handle(), 0, None, std::ptr::null_mut());
        }
        assert!(
            clean.is_ok(),
            "publication exceeded 10,000 VM steps: {clean:?}"
        );
        assert!(clean.unwrap());
        conn.execute("INSERT INTO pending_metadata_operations(local_id,kind,path,queued_unix) VALUES('parent','rename','/New',0)",[]).unwrap();
        assert!(
            !baseline_valid(&conn, "leaf").unwrap(),
            "ancestor work remains a veto"
        );
        conn.execute("DELETE FROM pending_metadata_operations", [])
            .unwrap();
        conn.execute("INSERT INTO pending_metadata_operations(local_id,kind,path,queued_unix) VALUES('other','rename','/Else',0)",[]).unwrap();
        assert!(
            baseline_valid(&conn, "leaf").unwrap(),
            "sibling prefixes are distinct"
        );
        conn.execute("INSERT INTO pending_metadata_operations(local_id,kind,path,queued_unix) VALUES('leaf','rename','/Else/leaf',0)",[]).unwrap();
        assert!(
            !baseline_valid(&conn, "leaf").unwrap(),
            "same-file work remains a veto"
        );
    }
}
