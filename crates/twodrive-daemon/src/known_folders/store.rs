use super::scan::remote_path_for;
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
        anyhow::ensure!(
            matches!(version, 1 | 2),
            "unknown known-folder database version"
        );
    }
    if version < 2 {
        tx.execute_batch(
            "ALTER TABLE files ADD COLUMN change_stamp TEXT;
             ALTER TABLE pending ADD COLUMN change_stamp TEXT;
             CREATE TABLE scan_errors (
                 source TEXT NOT NULL, remote TEXT NOT NULL, path BLOB NOT NULL,
                 baseline_ns INTEGER, PRIMARY KEY(source, remote, path));
             PRAGMA user_version=2;",
        )?;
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
            change_stamp: row.get(5)?,
        },
    ))
}

fn save_scan_errors(
    tx: &rusqlite::Transaction<'_>,
    errors: &std::collections::HashMap<(KnownFolderRoot, std::path::PathBuf), Option<i64>>,
    initialized: bool,
) -> anyhow::Result<()> {
    tx.execute("DELETE FROM scan_errors", [])?;
    let mut stmt = tx.prepare("INSERT INTO scan_errors VALUES (?1,?2,?3,?4)")?;
    for ((root, path), baseline) in errors {
        // Distinct non-UTF-8 directory names must not collide on restart.
        #[cfg(unix)]
        let path = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
        #[cfg(not(unix))]
        let path = path.to_string_lossy();
        stmt.execute(params![
            root.local.to_string_lossy(),
            root.remote,
            path,
            baseline
        ])?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO settings VALUES ('baseline', ?1)",
        [initialized],
    )?;
    Ok(())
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
            state.scan_errors = conn
                .prepare("SELECT source,remote,path,baseline_ns FROM scan_errors")?
                .query_map([], |row| {
                    let root = KnownFolderRoot {
                        local: row.get::<_, String>(0)?.into(),
                        remote: row.get(1)?,
                    };
                    #[cfg(unix)]
                    let path = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
                        row.get(2)?,
                    );
                    #[cfg(not(unix))]
                    let path: String = row.get(2)?;
                    Ok(((root, path.into()), row.get(3)?))
                })?
                .collect::<Result<_, _>>()?;
            state.files = conn
                .prepare("SELECT local,remote,size,modified,nanos,change_stamp FROM files")?
                .query_map([], read_snapshot)?
                .collect::<Result<_, _>>()?;
            state.pending = conn
                .prepare("SELECT local,remote,size,modified,nanos,change_stamp FROM pending")?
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
        // Fill in missing precision and change stamps on the first actual
        // scan of a ready mapping. Opening the database never walks old paths.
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
            ("INSERT INTO files VALUES (?1,?2,?3,?4,?5,?6)", &self.files),
            (
                "INSERT INTO pending VALUES (?1,?2,?3,?4,?5,?6)",
                &self.pending,
            ),
        ] {
            let mut stmt = tx.prepare(statement)?;
            for ((local, remote), file) in snapshots {
                stmt.execute(params![
                    local,
                    remote,
                    file.size,
                    file.modified_unix,
                    file.modified_nanos,
                    file.change_stamp
                ])?;
            }
        }
        save_scan_errors(&tx, &self.scan_errors, self.baseline_initialized)?;
        tx.commit()?;
        self.scan_errors_changed = false;
        self.adopted.clear();
        Ok(())
    }

    // A failed subtree or a migrated snapshot must not turn every event into
    // a full rewrite of the successful history and outstanding uploads.
    pub(super) fn save_scan_progress(&mut self, data_dir: &Path) -> anyhow::Result<()> {
        if !self.scan_errors_changed && self.adopted.is_empty() {
            return Ok(());
        }
        let Some(storage) = &mut self.storage else {
            return self.save(data_dir);
        };
        let tx = storage.transaction()?;
        if self.scan_errors_changed {
            save_scan_errors(&tx, &self.scan_errors, self.baseline_initialized)?;
        }
        {
            let mut stmt = tx.prepare("INSERT OR REPLACE INTO files VALUES (?1,?2,?3,?4,?5,?6)")?;
            for key in &self.adopted {
                if let Some(file) = self.files.get(key) {
                    stmt.execute(params![
                        key.0,
                        key.1,
                        file.size,
                        file.modified_unix,
                        file.modified_nanos,
                        file.change_stamp
                    ])?;
                }
            }
        }
        tx.commit()?;
        self.scan_errors_changed = false;
        self.adopted.clear();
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
                tx.prepare("INSERT OR REPLACE INTO pending VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
            for job in jobs {
                stmt.execute(params![
                    job.local_path.to_string_lossy(),
                    job.remote_path,
                    job.snapshot.size,
                    job.snapshot.modified_unix,
                    job.snapshot.modified_nanos,
                    job.snapshot.change_stamp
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
            "INSERT OR REPLACE INTO files VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                key.0,
                key.1,
                snapshot.size,
                snapshot.modified_unix,
                snapshot.modified_nanos,
                snapshot.change_stamp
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
