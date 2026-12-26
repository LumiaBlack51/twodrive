//! The first version of an editable file survives background refreshes and
//! dirty restarts. Only acknowledged local mutations may replace that version.
use super::Version;
use crate::{model::MetadataEntry, state::State};
use anyhow::ensure;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};
use std::{collections::HashMap, path::Path};

const DATABASE: &str = "observed.sqlite3";
const LEGACY: &str = "observed.json";
const LIMIT: usize = 100_000;

pub(super) struct Observations {
    db: Connection,
    // Only protects reads already in flight in this process. Advance under
    // the same mutex as the confirmed mutation, even if its flush must retry.
    pub(super) generation: u64,
    committed: HashMap<String, Version>,
    // Keep exact first versions on an I/O error. A later lookup must retry
    // this batch before accepting any new observations or authorizing a write.
    pending: HashMap<String, Option<Version>>,
}

fn upsert<'a>(
    tx: &Transaction<'_>,
    versions: impl IntoIterator<Item = (&'a String, &'a Version)>,
) -> anyhow::Result<()> {
    let mut write = tx.prepare(
        "INSERT INTO versions(path, id, etag, directory) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(path) DO UPDATE SET
           id = excluded.id, etag = excluded.etag, directory = excluded.directory",
    )?;
    for (path, v) in versions {
        write.execute(params![path, v.id, v.etag, v.directory])?;
    }
    Ok(())
}

impl Observations {
    pub(super) fn open(state: &State) -> anyhow::Result<Self> {
        let path = state.dir.join(DATABASE);
        let mut db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        db.pragma_update(None, "synchronous", "FULL")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? {
            0 => {
                tx.execute_batch(
                    "CREATE TABLE versions(
                        path TEXT PRIMARY KEY, id TEXT NOT NULL, etag TEXT NOT NULL,
                        directory INTEGER NOT NULL CHECK(directory IN (0,1))
                     ) WITHOUT ROWID;",
                )?;
                if state.dir.join(LEGACY).try_exists()? {
                    let old: HashMap<String, Version> = state.read(LEGACY)?;
                    upsert(&tx, &old)?;
                }
                // The marker and imported rows commit together. A restart must
                // never re-import legacy rows removed by a successful mutation.
                tx.pragma_update(None, "user_version", 1)?;
            }
            1 => {}
            _ => anyhow::bail!("未知的挂载版本记录格式"),
        }
        tx.commit()?;
        let committed = db
            .prepare("SELECT path, id, etag, directory FROM versions")?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Version {
                        id: row.get(1)?,
                        etag: row.get(2)?,
                        directory: row.get(3)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            db,
            generation: 0,
            committed,
            pending: HashMap::new(),
        })
    }

    pub(super) fn get(&mut self, path: &str) -> anyhow::Result<Option<Version>> {
        self.flush()?;
        Ok(self.committed.get(path).cloned())
    }

    pub(super) fn observe<'a>(
        &mut self,
        entries: impl IntoIterator<Item = &'a MetadataEntry>,
    ) -> anyhow::Result<()> {
        self.flush()?;
        for entry in entries {
            if entry.path != "/" && !self.committed.contains_key(&entry.path) {
                self.pending
                    .entry(entry.path.clone())
                    .or_insert_with(|| Some(Version::from(entry)));
                if self.committed.len() + self.pending.len() > LIMIT {
                    self.pending.clear();
                    anyhow::bail!("挂载版本记录超过预算");
                }
            }
        }
        self.flush()
    }

    pub(super) fn change(
        &mut self,
        changes: impl IntoIterator<Item = (String, Option<Version>)>,
    ) -> anyhow::Result<()> {
        self.generation = self.generation.wrapping_add(1);
        self.pending.extend(changes);
        self.flush()
    }

    pub(super) fn rename(&mut self, from: &str, to: &str, next: Version) -> anyhow::Result<()> {
        self.flush()?;
        let prefix = format!("{from}/");
        for path in self.committed.keys() {
            if path == from || path.starts_with(&prefix) {
                self.pending.insert(path.clone(), None);
            }
        }
        self.change([(to.into(), Some(next))])
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        {
            let mut remove = tx.prepare("DELETE FROM versions WHERE path = ?1")?;
            for (path, version) in &self.pending {
                if version.is_none() {
                    remove.execute([path])?;
                }
            }
        }
        upsert(
            &tx,
            self.pending
                .iter()
                .filter_map(|(path, v)| v.as_ref().map(|v| (path, v))),
        )?;
        tx.commit()?;
        for (path, version) in std::mem::take(&mut self.pending) {
            match version {
                Some(v) => self.committed.insert(path, v),
                None => self.committed.remove(&path),
            };
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn changes(&self) -> u64 {
        self.db.total_changes()
    }
}

/// Called by the mount worker under its run lock, after the VFS cache was
/// checked for dirty files. Recovery payloads and Office jobs also need the
/// original versions even if the external cache is already clean.
pub fn reset_clean_observations(directory: &Path) -> anyhow::Result<()> {
    if !directory.try_exists()? {
        return Ok(());
    }
    let state = State::new(directory.to_owned())?;
    let status = super::recovery_status(&state.dir)?;
    if status["files"] != 0 || status["editor_pending"] != 0 {
        return Ok(());
    }
    if state.dir.join(DATABASE).try_exists()? {
        let db = Connection::open_with_flags(
            state.dir.join(DATABASE),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(matches!(version, 0 | 1), "未知的挂载版本记录格式");
        if version == 1 {
            db.execute("DELETE FROM versions", [])?;
        }
    }
    if state.dir.join(LEGACY).try_exists()? {
        std::fs::remove_file(state.dir.join(LEGACY))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(id: &str, directory: bool) -> Version {
        Version {
            id: id.into(),
            etag: format!("etag-{id}"),
            directory,
        }
    }

    #[test]
    fn legacy_observations_migrate_once_and_keep_exact_paths_across_mutations() {
        let root = tempfile::tempdir().unwrap();
        let state = State::new(root.path().join("recovery")).unwrap();
        let legacy = [
            ("/100%_", version("folder", true)),
            ("/100%_/file", version("child", false)),
            ("/100%_sibling", version("sibling", false)),
            ("/parent", version("old", true)),
        ];
        state.save(LEGACY, &HashMap::from(legacy)).unwrap();
        let mut seen = Observations::open(&state).unwrap();
        assert_eq!(seen.get("/100%_/file").unwrap().unwrap().etag, "etag-child");
        seen.rename("/100%_", "/新目录", version("moved", true))
            .unwrap();
        seen.change([("/parent".into(), Some(version("new", true)))])
            .unwrap();
        drop(seen);

        // The legacy snapshot still has the source subtree. A second import
        // would resurrect it and roll back the parent's confirmed version.
        let mut seen = Observations::open(&state).unwrap();
        assert!(seen.get("/100%_").unwrap().is_none());
        assert!(seen.get("/100%_/file").unwrap().is_none());
        assert_eq!(seen.get("/100%_sibling").unwrap().unwrap().id, "sibling");
        assert!(seen.get("/新目录").unwrap().unwrap().directory);
        assert_eq!(seen.get("/parent").unwrap().unwrap().etag, "etag-new");
        seen.change([("/新目录".into(), None)]).unwrap();
        drop(seen);

        let mut seen = Observations::open(&state).unwrap();
        assert!(seen.get("/新目录").unwrap().is_none());
    }

    #[test]
    fn failed_migration_retries_without_resetting_recovery_versions() {
        let root = tempfile::tempdir().unwrap();
        let state = State::new(root.path().join("recovery")).unwrap();
        state.write_bytes(LEGACY, b"{").unwrap();
        assert!(Observations::open(&state).is_err());
        assert_eq!(std::fs::read(state.dir.join(LEGACY)).unwrap(), b"{");
        state
            .save(LEGACY, &HashMap::from([("/file", version("first", false))]))
            .unwrap();
        let mut seen = Observations::open(&state).unwrap();
        assert_eq!(seen.get("/file").unwrap().unwrap().id, "first");
        drop(seen);

        state.write_bytes("pending.content", b"local edit").unwrap();
        reset_clean_observations(&state.dir).unwrap();
        let mut seen = Observations::open(&state).unwrap();
        assert_eq!(seen.get("/file").unwrap().unwrap().id, "first");
        drop(seen);
        std::fs::remove_file(state.dir.join("pending.content")).unwrap();
        reset_clean_observations(&state.dir).unwrap();
        let mut seen = Observations::open(&state).unwrap();
        assert!(seen.get("/file").unwrap().is_none());
        assert!(!state.dir.join(LEGACY).exists());
    }
}
