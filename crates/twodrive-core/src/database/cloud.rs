//! Read-only cloud index. Staging never replaces the last committed generation.
use super::Database;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloudIdentity {
    pub account: String,
    pub drive: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(id: &str, parent: Option<&str>, kind: &str) -> IndexedItem {
        IndexedItem {
            id: id.into(),
            parent: parent.map(str::to_owned),
            name: id.into(),
            kind: kind.into(),
            size: 10,
            etag: "v1".into(),
            modified: None,
            deleted: false,
        }
    }
    #[test]
    fn parent_probe_scales_with_rows_not_rows_times_deletions() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::new(tmp.path().join("db"));
        db.init_cloud().unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1024)
            INSERT INTO cloud_items SELECT 'a','d', CAST(i AS TEXT),
                json_object('parent','root','deleted',i<=48) FROM n",
        )
        .unwrap();
        let mut prune = conn.prepare(PRUNE_DELETED).unwrap();
        assert_eq!(prune.execute(["a", "d"]).unwrap(), 48);
        let steps = prune.get_status(rusqlite::StatementStatus::VmStep);
        eprintln!("SQLite VM steps for 1024 entries and 48 deletions: {steps}");
        // A generous operation budget leaves room for planner differences.
        // Re-evaluating each candidate against all 1024 rows exceeds it.
        assert!(steps < 100_000, "deletion took {steps} SQLite VM steps");
    }

    #[test]
    fn parent_probe_upgrades_legacy_json_and_keeps_account_and_drive_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::new(tmp.path().join("db"));
        let a = CloudIdentity {
            account: "a".into(),
            drive: "d".into(),
        };
        let b = CloudIdentity {
            account: "b".into(),
            drive: "d".into(),
        };
        let c = CloudIdentity {
            account: "a".into(),
            drive: "other".into(),
        };
        let conn = db.connect().unwrap();
        // Upgrade a real pre-index table, including an invalid row in a
        // different namespace which must not prevent a healthy drive opening.
        conn.execute_batch(
            "CREATE TABLE cloud_items(account TEXT NOT NULL, drive TEXT NOT NULL,
          id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(account,drive,id));
          INSERT INTO cloud_items VALUES ('a','broken','bad','invalid JSON')",
        )
        .unwrap();
        let parent = item("01", None, "folder");
        let nested = item("文件夹", Some("01"), "folder");
        let leaf = item("1", Some("文件夹"), "file");
        for entry in [&parent, &nested, &leaf] {
            conn.execute(
                "INSERT INTO cloud_items VALUES ('a','d',?1,?2)",
                params![entry.id, serde_json::to_string(entry).unwrap()],
            )
            .unwrap();
        }
        db.init_cloud().unwrap();
        db.init_cloud().unwrap();
        let foreign = item("other-child", Some("01"), "file");
        for other in [&b, &c] {
            db.cloud_stage(other, std::slice::from_ref(&foreign))
                .unwrap();
            db.cloud_commit(other, "other", true).unwrap();
        }
        let mut removals = [parent, nested];
        for row in &mut removals {
            row.deleted = true;
        }
        db.cloud_stage(&a, &removals).unwrap();
        db.cloud_commit(&a, "first", false).unwrap();
        assert_eq!(db.cloud_items(&a).unwrap().len(), 3);
        let mut gone = leaf;
        gone.deleted = true;
        db.cloud_stage(&a, &[gone]).unwrap();
        db.cloud_commit(&a, "second", false).unwrap();
        db.cloud_commit(&a, "second", false).unwrap();
        assert!(db.cloud_items(&a).unwrap().is_empty());
        for other in [&b, &c] {
            assert_eq!(db.cloud_items(other).unwrap(), vec![foreign.clone()]);
            assert_eq!(db.cloud_delta(other).unwrap().as_deref(), Some("other"));
        }
        let broken = CloudIdentity {
            account: "a".into(),
            drive: "broken".into(),
        };
        assert!(db.cloud_commit(&broken, "bad-cursor", false).is_err());
        assert!(db.cloud_delta(&broken).unwrap().is_none());
        db.cloud_commit(&broken, "rebuild", true).unwrap();
        assert!(db.cloud_items(&broken).unwrap().is_empty());
    }

    #[test]
    fn noncanonical_json_cannot_hide_a_live_child_during_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::new(tmp.path().join("db"));
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "CREATE TABLE cloud_items(account TEXT NOT NULL, drive TEXT NOT NULL,
          id TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(account,drive,id))",
        )
        .unwrap();
        let id = CloudIdentity {
            account: "a".into(),
            drive: "d".into(),
        };
        let child = "{parent:'01', deleted:false}";
        let can_read = conn
            .query_row("SELECT json_extract(?1,'$.parent')", [child], |r| {
                r.get::<_, String>(0)
            })
            .is_ok();
        let mut parent = item("01", None, "folder");
        conn.execute(
            "INSERT INTO cloud_items VALUES ('a','d','01',?1),('a','d','child',?2)",
            params![serde_json::to_string(&parent).unwrap(), child],
        )
        .unwrap();
        db.init_cloud().unwrap();
        parent.deleted = true;
        db.cloud_stage(&id, &[parent]).unwrap();
        // Old SQLite rejects the child and rolls back. JSON5-capable versions
        // retain both rows and remember the parent's deletion request.
        assert_eq!(db.cloud_commit(&id, "next", false).is_ok(), can_read);
        assert_eq!(db.cloud_delta(&id).unwrap().is_some(), can_read);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM cloud_items", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn atomic_delta_identity_moves_deletes_and_interrupted_rebuild() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"));
        db.init_cloud().unwrap();
        let identity = CloudIdentity {
            account: "a".into(),
            drive: "d".into(),
        };
        let folder = item("folder", None, "folder");
        let child = item("child", Some("folder"), "file");
        db.cloud_begin(&identity).unwrap();
        db.cloud_stage(&identity, &[folder.clone(), child.clone()])
            .unwrap();
        assert!(db.cloud_items(&identity).unwrap().is_empty());
        assert!(db.cloud_delta(&identity).unwrap().is_none());
        db.cloud_commit(&identity, "cursor1", true).unwrap();
        let mut moved = child.clone();
        moved.parent = None;
        moved.name = "renamed".into();
        moved.etag = "v2".into();
        let mut deleted = folder;
        deleted.deleted = true;
        db.cloud_begin(&identity).unwrap();
        db.cloud_stage(&identity, &[deleted, moved.clone()])
            .unwrap();
        assert_eq!(db.cloud_items(&identity).unwrap().len(), 2);
        db.cloud_commit(&identity, "cursor2", false).unwrap();
        assert_eq!(db.cloud_items(&identity).unwrap(), vec![moved.clone()]);
        db.cloud_begin(&identity).unwrap();
        db.cloud_stage(&identity, &[item("new", None, "file")])
            .unwrap();
        // Simulate process loss after any page: last committed index and cursor remain usable.
        let reopened = Database::new(db.path());
        reopened.init_cloud().unwrap();
        assert_eq!(reopened.cloud_items(&identity).unwrap(), vec![moved]);
        assert_eq!(
            reopened.cloud_delta(&identity).unwrap().as_deref(),
            Some("cursor2")
        );
        reopened.cloud_begin(&identity).unwrap();
        reopened.cloud_stage(&identity, &[child]).unwrap();
        assert!(reopened.cloud_commit(&identity, "", true).is_err());
        assert_eq!(
            reopened.cloud_delta(&identity).unwrap().as_deref(),
            Some("cursor2")
        );
        reopened.cloud_commit(&identity, "cursor3", true).unwrap();
        assert_eq!(reopened.cloud_items(&identity).unwrap()[0].name, "child");
        let other = CloudIdentity {
            account: "other".into(),
            drive: "d".into(),
        };
        assert!(reopened.cloud_items(&other).unwrap().is_empty());
    }
    #[test]
    fn duplicate_delta_last_occurrence_wins_and_nonempty_folder_is_retained() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"));
        db.init_cloud().unwrap();
        let identity = CloudIdentity {
            account: "a".into(),
            drive: "d".into(),
        };
        let folder = item("folder", None, "folder");
        db.cloud_stage(
            &identity,
            &[folder.clone(), item("child", Some("folder"), "file")],
        )
        .unwrap();
        db.cloud_commit(&identity, "one", true).unwrap();
        let mut tombstone = folder;
        tombstone.deleted = true;
        db.cloud_stage(&identity, &[tombstone]).unwrap();
        db.cloud_commit(&identity, "two", false).unwrap();
        assert_eq!(db.cloud_items(&identity).unwrap().len(), 2);
        let mut child = item("child", None, "file");
        child.deleted = true;
        db.cloud_stage(&identity, &[child]).unwrap();
        let restored = item("child", None, "file");
        db.cloud_stage(&identity, std::slice::from_ref(&restored))
            .unwrap();
        db.cloud_commit(&identity, "three", false).unwrap();
        assert!(db.cloud_items(&identity).unwrap().contains(&restored));
        // The retained tombstone must survive a refresh boundary: once the child
        // moves away, the folder disappears even without a repeated folder tombstone.
        assert_eq!(db.cloud_items(&identity).unwrap(), vec![restored]);
    }
    #[test]
    fn cursor_write_failure_rolls_back_corresponding_item_changes() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new(root.path().join("db"));
        db.init_cloud().unwrap();
        let identity = CloudIdentity {
            account: "a".into(),
            drive: "d".into(),
        };
        let original = item("old", None, "file");
        db.cloud_stage(&identity, std::slice::from_ref(&original))
            .unwrap();
        db.cloud_commit(&identity, "old-cursor", true).unwrap();
        db.cloud_stage(&identity, &[item("new", None, "file")])
            .unwrap();
        db.connect().unwrap().execute_batch("CREATE TRIGGER fail_cursor BEFORE INSERT ON cloud_delta BEGIN SELECT RAISE(ABORT,'injected transaction failure'); END;").unwrap();
        assert!(db.cloud_commit(&identity, "new-cursor", true).is_err());
        assert_eq!(db.cloud_items(&identity).unwrap(), vec![original]);
        assert_eq!(
            db.cloud_delta(&identity).unwrap().as_deref(),
            Some("old-cursor")
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexedItem {
    pub id: String,
    pub parent: Option<String>,
    pub name: String,
    pub kind: String,
    pub size: u64,
    pub etag: String,
    pub modified: Option<String>,
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTask {
    pub identity: CloudIdentity,
    pub item: IndexedItem,
    pub state: String,
    pub done: u64,
    pub error: Option<String>,
}

// Keep the indexed expression identical to the child probe. CAST must cover
// the entire CASE so SQLite can match its text affinity to the opaque item ID.
// A malformed row elsewhere must not prevent upgrading a healthy account.
// SQLite may parse JSON5 even when json_valid returns 0. Keep the original
// comparison for that narrow index range, including errors for malformed JSON.
const INDEX_PARENT: &str =
    "CREATE INDEX IF NOT EXISTS idx_cloud_items_parent ON cloud_items(
        account, drive, json_valid(body), CAST(CASE WHEN json_valid(body) THEN json_extract(body,'$.parent') END AS TEXT))";
const PRUNE_DELETED: &str =
    "DELETE FROM cloud_items AS i
     WHERE account=?1 AND drive=?2 AND json_extract(body,'$.deleted')=1
       AND NOT EXISTS (
         SELECT 1 FROM cloud_items AS child
         WHERE child.account=i.account AND child.drive=i.drive
           AND json_valid(child.body)=1
           AND CAST(CASE WHEN json_valid(child.body) THEN json_extract(child.body,'$.parent') END AS TEXT)=i.id
         UNION ALL
         SELECT 1 FROM cloud_items AS legacy
         WHERE legacy.account=i.account AND legacy.drive=i.drive AND json_valid(legacy.body)=0
           AND json_extract(legacy.body,'$.parent')=i.id
       )";

impl Database {
    pub fn init_cloud(&self) -> anyhow::Result<()> {
        let conn = self.connect()?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS cloud_items(account TEXT NOT NULL,drive TEXT NOT NULL,id TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(account,drive,id));
            CREATE TABLE IF NOT EXISTS cloud_stage(account TEXT NOT NULL,drive TEXT NOT NULL,id TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(account,drive,id));
            CREATE TABLE IF NOT EXISTS cloud_delta(account TEXT NOT NULL,drive TEXT NOT NULL,link TEXT NOT NULL,PRIMARY KEY(account,drive));
            CREATE TABLE IF NOT EXISTS cloud_tasks(account TEXT NOT NULL,drive TEXT NOT NULL,id TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(account,drive,id));")?;
        conn.execute(INDEX_PARENT, [])?;
        Ok(())
    }
    pub fn cloud_delta(&self, identity: &CloudIdentity) -> anyhow::Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT link FROM cloud_delta WHERE account=?1 AND drive=?2",
                params![identity.account, identity.drive],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn cloud_begin(&self, identity: &CloudIdentity) -> anyhow::Result<()> {
        self.connect()?.execute(
            "DELETE FROM cloud_stage WHERE account=?1 AND drive=?2",
            params![identity.account, identity.drive],
        )?;
        Ok(())
    }
    pub fn cloud_stage(
        &self,
        identity: &CloudIdentity,
        items: &[IndexedItem],
    ) -> anyhow::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        for item in items {
            tx.execute(
                "INSERT OR REPLACE INTO cloud_stage VALUES(?1,?2,?3,?4)",
                params![
                    identity.account,
                    identity.drive,
                    item.id,
                    serde_json::to_string(item)?
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn cloud_commit(
        &self,
        identity: &CloudIdentity,
        link: &str,
        replace: bool,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!link.is_empty(), "missing_delta_link");
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        if replace {
            tx.execute(
                "DELETE FROM cloud_items WHERE account=?1 AND drive=?2",
                params![identity.account, identity.drive],
            )?;
        }
        tx.execute("INSERT OR REPLACE INTO cloud_items SELECT * FROM cloud_stage WHERE account=?1 AND drive=?2 AND json_extract(body,'$.deleted')=0", params![identity.account,identity.drive])?;
        // Apply all moves first, then delete children before empty folders.
        tx.execute("UPDATE cloud_items SET body=json_set(body,'$.deleted',json('true')) WHERE account=?1 AND drive=?2 AND id IN (SELECT id FROM cloud_stage WHERE account=?1 AND drive=?2 AND json_extract(body,'$.deleted')=1)", params![identity.account,identity.drive])?;
        loop {
            let removed = tx.execute(PRUNE_DELETED, params![identity.account, identity.drive])?;
            if removed == 0 {
                break;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO cloud_delta VALUES(?1,?2,?3)",
            params![identity.account, identity.drive, link],
        )?;
        tx.execute(
            "DELETE FROM cloud_stage WHERE account=?1 AND drive=?2",
            params![identity.account, identity.drive],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn cloud_items(&self, identity: &CloudIdentity) -> anyhow::Result<Vec<IndexedItem>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT body FROM cloud_items WHERE account=?1 AND drive=?2 ORDER BY id")?;
        let rows = stmt.query_map(params![identity.account, identity.drive], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn cloud_task_save(&self, task: &DownloadTask) -> anyhow::Result<()> {
        self.connect()?.execute(
            "INSERT OR REPLACE INTO cloud_tasks VALUES(?1,?2,?3,?4)",
            params![
                task.identity.account,
                task.identity.drive,
                task.item.id,
                serde_json::to_string(task)?
            ],
        )?;
        Ok(())
    }
    pub fn cloud_tasks(&self, identity: &CloudIdentity) -> anyhow::Result<Vec<DownloadTask>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT body FROM cloud_tasks WHERE account=?1 AND drive=?2 ORDER BY id")?;
        let rows = stmt.query_map(params![identity.account, identity.drive], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
}
