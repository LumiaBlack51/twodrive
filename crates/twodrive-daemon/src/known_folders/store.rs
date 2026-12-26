use super::scan::{matching_root, remote_path_for, source_metadata};
use super::state::UNKNOWN_NANOS;
use super::state::{
    FileSnapshot, KnownFolderRoot, KnownFolderState, KnownFolderUploadJob, LegacyState, UploadKey,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{fs, io::ErrorKind, path::Path, time::Duration};

fn open(data_dir: &Path) -> anyhow::Result<Connection> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("known-folders-state.sqlite3");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    drop(options.open(&path)?);
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA synchronous=FULL;")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 0 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS files (
                 local TEXT PRIMARY KEY, size INTEGER NOT NULL, modified INTEGER NOT NULL, nanos INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS pending (
                 local TEXT PRIMARY KEY, remote TEXT NOT NULL, size INTEGER NOT NULL,
                 modified INTEGER NOT NULL, nanos INTEGER NOT NULL);
             ALTER TABLE files RENAME TO old_files;
             ALTER TABLE pending RENAME TO old_pending;
             CREATE TABLE files (
                 local TEXT NOT NULL, remote TEXT NOT NULL, size INTEGER NOT NULL,
                 modified INTEGER NOT NULL, nanos INTEGER NOT NULL, PRIMARY KEY(local,remote));
             CREATE TABLE pending (
                 local TEXT NOT NULL, remote TEXT NOT NULL, size INTEGER NOT NULL,
                 modified INTEGER NOT NULL, nanos INTEGER NOT NULL, PRIMARY KEY(local,remote));
             INSERT INTO files SELECT f.local, COALESCE(p.remote,''), f.size, f.modified, f.nanos
                 FROM old_files f LEFT JOIN old_pending p ON p.local=f.local;
             INSERT INTO pending SELECT local, remote, size, modified, nanos FROM old_pending;
             DROP TABLE old_files;
             DROP TABLE old_pending;
             PRAGMA user_version=1;",
        )?;
    } else {
        anyhow::ensure!(version == 1, "unknown known-folder database version");
    }
    tx.commit()?;
    Ok(conn)
}

fn read_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<(UploadKey, FileSnapshot)> {
    Ok((
        (row.get(0)?, row.get(1)?),
        FileSnapshot {
            size: row.get(2)?,
            modified_unix: row.get(3)?,
            modified_nanos: row.get(4)?,
        },
    ))
}

impl KnownFolderState {
    pub(super) fn load(data_dir: &Path, roots: &[KnownFolderRoot]) -> anyhow::Result<Self> {
        let conn = open(data_dir)?;
        let initialized: Option<bool> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'baseline'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let mut state = Self {
            storage: Some(conn),
            ..Self::default()
        };
        if let Some(initialized) = initialized {
            state.baseline_initialized = initialized;
            let conn = state.storage.as_ref().unwrap();
            state.files = conn
                .prepare("SELECT local,remote,size,modified,nanos FROM files")?
                .query_map([], read_snapshot)?
                .collect::<Result<_, _>>()?;
            state.pending = conn
                .prepare("SELECT local,remote,size,modified,nanos FROM pending")?
                .query_map([], read_snapshot)?
                .collect::<Result<_, _>>()?;
        } else {
            // Keep the JSON intact. A missing baseline marker means an interrupted
            // import can be repeated without consuming a partially written queue.
            let legacy: LegacyState = match fs::read(data_dir.join("known-folders-state.json")) {
                Ok(data) => serde_json::from_slice(&data)?,
                Err(err) if err.kind() == ErrorKind::NotFound => LegacyState::default(),
                Err(err) => return Err(err.into()),
            };
            state.baseline_initialized = legacy.baseline_initialized;
            for (local, snapshot) in legacy.files {
                let remote = legacy
                    .pending
                    .get(&local)
                    .map(|p| p.remote_path.clone())
                    .unwrap_or_default();
                state.files.insert((local, remote), snapshot);
            }
            for (local, pending) in legacy.pending {
                state
                    .pending
                    .insert((local, pending.remote_path), pending.snapshot);
            }
        }
        // Old baselines had no destination. Adopt the first ready mapping once
        // to avoid re-uploading the whole local history on upgrade. A saved job
        // takes precedence, including when its mapping is no longer active.
        let mut changed = initialized.is_none();
        let mut bindings = Vec::new();
        for (local, remote) in state.files.keys() {
            if remote.is_empty()
                && let Some(target) = roots
                    .iter()
                    .find_map(|root| remote_path_for(root, Path::new(local)).ok())
            {
                bindings.push((local.clone(), target));
            }
        }
        for (local, target) in bindings {
            let snapshot = state.files.remove(&(local.clone(), String::new())).unwrap();
            state.files.entry((local, target)).or_insert(snapshot);
            changed = true;
        }
        // Defer second-only precision migration for disconnected mappings.
        // Never read the metadata of a retired source to upgrade its signature.
        for ((local, remote), snapshot) in &mut state.files {
            if snapshot.modified_nanos == UNKNOWN_NANOS
                && let Some(root) = matching_root(roots, Path::new(local), remote)
                && let Ok(Some(metadata)) = source_metadata(root, Path::new(local))
            {
                let current = FileSnapshot::from_metadata(&metadata);
                if (current.size, current.modified_unix) == (snapshot.size, snapshot.modified_unix)
                {
                    snapshot.modified_nanos = current.modified_nanos;
                    changed = true;
                }
            }
        }
        if changed {
            state.save(data_dir)?;
        }
        Ok(state)
    }

    pub(super) fn save(&mut self, data_dir: &Path) -> anyhow::Result<()> {
        if self.storage.is_none() {
            self.storage = Some(open(data_dir)?);
        }
        let tx = self.storage.as_mut().unwrap().transaction()?;
        tx.execute_batch("DELETE FROM files; DELETE FROM pending;")?;
        for (statement, snapshots) in [
            ("INSERT INTO files VALUES (?1,?2,?3,?4,?5)", &self.files),
            ("INSERT INTO pending VALUES (?1,?2,?3,?4,?5)", &self.pending),
        ] {
            let mut stmt = tx.prepare(statement)?;
            for ((local, remote), file) in snapshots {
                stmt.execute(params![
                    local,
                    remote,
                    file.size,
                    file.modified_unix,
                    file.modified_nanos
                ])?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO settings VALUES ('baseline', ?1)",
            [self.baseline_initialized],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn queue_uploads(
        &mut self,
        data_dir: &Path,
        jobs: &[KnownFolderUploadJob],
    ) -> anyhow::Result<()> {
        if self.storage.is_none() {
            self.save(data_dir)?;
        }
        let tx = self.storage.as_mut().unwrap().transaction()?;
        {
            let mut stmt =
                tx.prepare("INSERT OR REPLACE INTO pending VALUES (?1, ?2, ?3, ?4, ?5)")?;
            for job in jobs {
                stmt.execute(params![
                    job.local_path.to_string_lossy(),
                    job.remote_path,
                    job.snapshot.size,
                    job.snapshot.modified_unix,
                    job.snapshot.modified_nanos
                ])?;
            }
        }
        tx.commit()?;
        for job in jobs {
            self.pending.insert(job.key(), job.snapshot.clone());
        }
        Ok(())
    }

    pub(super) fn complete_upload(
        &mut self,
        key: UploadKey,
        snapshot: FileSnapshot,
    ) -> anyhow::Result<()> {
        let tx = self
            .storage
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("upload was not persisted"))?
            .transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO files VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                key.0,
                key.1,
                snapshot.size,
                snapshot.modified_unix,
                snapshot.modified_nanos
            ],
        )?;
        tx.execute(
            "DELETE FROM pending WHERE local=?1 AND remote=?2",
            params![key.0, key.1],
        )?;
        tx.commit()?;
        self.pending.remove(&key);
        self.files.insert(key, snapshot);
        Ok(())
    }
}
