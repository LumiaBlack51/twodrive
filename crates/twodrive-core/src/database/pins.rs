use super::Database;
use anyhow::Context;
use rusqlite::{TransactionBehavior, params};
use std::collections::HashMap;

use crate::paths::parent_cloud_path;

// Keep the repair pass for legacy or interrupted policy changes. Only rows
// whose effective state differs need an UPDATE (and any associated triggers).
struct PinRow {
    id: String,
    path: String,
    explicit: bool,
    blocked: bool,
    origin: Option<String>,
    pending_release: bool,
    state: String,
    directory: bool,
    cached: bool,
}

impl Database {
    pub fn mark_pinned(&self, remote_id: &str) -> anyhow::Result<()> {
        self.set_explicit_pin(remote_id, true)
    }

    pub fn mark_unpinned(&self, remote_id: &str) -> anyhow::Result<()> {
        self.set_explicit_pin(remote_id, false)
    }

    pub fn set_explicit_pin(&self, remote_id: &str, pinned: bool) -> anyhow::Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = self.query_record(
            &tx,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
            params![remote_id],
        )?;
        let Some(record) = record else {
            anyhow::bail!("cannot change pin policy for unknown item {remote_id}");
        };
        let changed = tx.execute(
            r#"
            UPDATE files
            SET pin_explicit = ?1,
                pin_inheritance_blocked = CASE WHEN ?1 = 1 THEN 0 ELSE 1 END
            WHERE remote_id = ?2
            "#,
            params![pinned as i64, remote_id],
        )?;
        if changed == 0 {
            anyhow::bail!("cannot change pin policy for unknown item {remote_id}");
        }
        if pinned && record.metadata.is_dir {
            tx.execute(
                r#"
                UPDATE files
                SET pin_inheritance_blocked = 0
                WHERE substr(path, 1, length(?1) + 1) = ?1 || '/'
                "#,
                params![record.metadata.path],
            )?;
        }
        let native:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='local_native_projections')",[],|r|r.get(0))?;
        recompute_in(&tx, native)?;
        tx.commit()?;
        Ok(())
    }

    pub fn recompute_pin_inheritance(&self) -> anyhow::Result<()> {
        let native:bool=self.connect()?.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='local_native_projections')",[],|r|r.get(0))?;
        self.recompute_pin_inheritance_mode(native)
    }
    fn recompute_pin_inheritance_mode(&self, native: bool) -> anyhow::Result<()> {
        let mut conn = self
            .connect()
            .context("pin inheritance: opening connection")?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("pin inheritance: beginning write transaction")?;
        recompute_in(&tx, native)?;
        tx.commit()
            .context("pin inheritance: committing write transaction")?;
        Ok(())
    }

    pub fn allow_pin_inheritance(&self, remote_id: &str) -> anyhow::Result<()> {
        let conn = self.connect()?;
        let record = self.query_record(
            &conn,
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state, cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id, pin_inheritance_blocked, cloud_remote_id, local_mode FROM files WHERE remote_id = ?1",
            params![remote_id],
        )?;
        let Some(record) = record else {
            anyhow::bail!("cannot change pin inheritance for unknown item {remote_id}");
        };
        conn.execute(
            r#"
            UPDATE files
            SET pin_inheritance_blocked = 0
            WHERE remote_id = ?1
               OR substr(path, 1, length(?2) + 1) = ?2 || '/'
            "#,
            params![remote_id, record.metadata.path],
        )?;
        drop(conn);
        self.recompute_pin_inheritance()
    }
}

// Use the caller's write transaction when pin flags and derived state must
// become durable together. Normal Linux and native claim semantics stay distinct.
pub(super) fn recompute_in(conn: &rusqlite::Connection, native: bool) -> anyhow::Result<()> {
    // No explicit or inherited pins, and every clean record already has its
    // unpinned state. Avoid sorting and rewriting the whole account after each
    // shallow refresh. Check under the caller's writer transaction, never
    // cache this decision across commits. Uncertain states take the full path.
    let needs_work: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM files
         WHERE pin_explicit <> 0 OR pin_origin_remote_id IS NOT NULL
            OR (state NOT IN ('local_only', 'writing', 'incomplete', 'dirty', 'uploading', 'conflict', 'error')
                AND state <> CASE WHEN cache_path IS NULL THEN 'online_only' ELSE 'cached' END))",
        [],
        |row| row.get(0),
    )?;
    if !needs_work {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT remote_id, path, pin_explicit, pin_inheritance_blocked,
                pin_origin_remote_id, release_pending, state, is_dir, cache_path IS NOT NULL
         FROM files",
        )
        .context("pin inheritance: preparing records")?;
    let records = stmt
        .query_map([], |row| {
            Ok(PinRow {
                id: row.get(0)?,
                path: row.get(1)?,
                explicit: row.get(2)?,
                blocked: row.get(3)?,
                origin: row.get(4)?,
                pending_release: row.get(5)?,
                state: row.get(6)?,
                directory: row.get(7)?,
                cached: row.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()
        .context("pin inheritance: reading records")?;
    drop(stmt);

    // Consult the whole policy set, independent of traversal order. A nearer
    // explicit pin wins even below a cancelled ancestor.
    let policies = records
        .iter()
        .filter(|r| r.explicit || r.blocked)
        .map(|r| (r.path.as_str(), r.explicit.then_some(r.id.as_str())))
        .collect::<HashMap<_, _>>();
    let mut update = conn.prepare(
        "UPDATE files SET pin_origin_remote_id=?1, release_pending=?2, state=?3
         WHERE remote_id=?4",
    )?;
    for r in &records {
        let mut origin = None;
        if !r.explicit && !r.blocked && !policies.is_empty() {
            let mut ancestor = parent_cloud_path(&r.path);
            loop {
                if let Some(policy) = policies.get(ancestor.as_str()) {
                    origin = *policy;
                    break;
                }
                if ancestor == "/" {
                    break;
                }
                ancestor = parent_cloud_path(&ancestor);
            }
        }
        let effective = r.explicit || origin.is_some();
        let release = r.pending_release && !effective;
        let state = match r.state.as_str() {
            protected @ ("local_only" | "writing" | "incomplete" | "dirty" | "uploading"
            | "conflict" | "error") => protected,
            "hydrating" if native => "hydrating",
            _ if effective && (r.directory || r.cached) => "pinned",
            _ if effective && !native => "hydrating",
            _ if r.cached => "cached",
            _ => "online_only",
        };
        if origin != r.origin.as_deref() || release != r.pending_release || state != r.state {
            update
                .execute(params![origin, release, state, r.id])
                .context("pin inheritance: updating record")?;
        }
    }
    Ok(())
}
