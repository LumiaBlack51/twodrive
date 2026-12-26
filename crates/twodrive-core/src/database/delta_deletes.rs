//! Incoming deletion notices are not outgoing unlink requests. Keep a
//! contested notice on its local owner until a later sync can recheck it.
use super::{Database, row_to_record};
use crate::{FileRecord, FileState};
use rusqlite::{TransactionBehavior, params};

// Only a settled generation can be detached. A directory with live children
// must wait for their own moves/deletes, including later delta pages.
const SETTLED: &str = "
    state IN ('online_only','hydrating','cached','pinned')
    AND upload_path IS NULL AND upload_cache_path IS NULL AND upload_target_id IS NULL
    AND NOT EXISTS (
        SELECT 1 FROM pending_metadata_operations op JOIN files parent ON parent.remote_id = op.local_id
        WHERE op.local_id = files.remote_id
            OR substr(files.path, 1, length(parent.path) + 1) = parent.path || '/'
    )
    AND (is_dir = 0 OR NOT EXISTS (
        SELECT 1 FROM files child WHERE child.parent_path = files.path
    ))";

enum Notice {
    Delta,
    ConfirmedMissing,
    ConfirmedPresent,
}

impl Database {
    /// Only recheck a deferred event once the protected local operation has
    /// finished. A changed cloud binding never inherits a former owner's event.
    pub fn settled_delta_deletions(&self) -> anyhow::Result<Vec<FileRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT remote_id, path, parent_path, name, is_dir, size, modified_unix, etag, state,
                cache_path, cache_accessed_unix, pin_explicit, pin_origin_remote_id,
                pin_inheritance_blocked, cloud_remote_id, local_mode
             FROM files WHERE pending_delta_delete_id IS NOT NULL
                AND pending_delta_delete_id = cloud_remote_id AND {SETTLED}"
        ))?;
        Ok(stmt
            .query_map([], row_to_record)?
            .collect::<Result<_, _>>()?)
    }

    /// A new delta event must not bypass an outstanding verification on replay.
    pub fn apply_delta_deletion(&self, observed: &FileRecord) -> anyhow::Result<()> {
        self.update_delta_deletion(observed, Notice::Delta)
    }

    /// A positive lookup supersedes the old deletion, including a successful
    /// local save. Absence still requires the exact version inspected before I/O.
    pub fn resolve_delta_deletion(
        &self,
        observed: &FileRecord,
        present: bool,
    ) -> anyhow::Result<()> {
        let notice = if present {
            Notice::ConfirmedPresent
        } else {
            Notice::ConfirmedMissing
        };
        self.update_delta_deletion(observed, notice)
    }

    fn update_delta_deletion(&self, observed: &FileRecord, notice: Notice) -> anyhow::Result<()> {
        let meta = &observed.metadata;
        let cloud = observed
            .cloud_remote_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("delta deletion has no cloud identity"))?;
        let replay = !matches!(notice, Notice::Delta);
        let action = match notice {
            Notice::ConfirmedPresent => "UPDATE files SET pending_delta_delete_id = NULL",
            Notice::ConfirmedMissing | Notice::Delta => "DELETE FROM files",
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let leased = super::local_journal::has_journal_record(&tx, &meta.remote_id)?;
        let changed = if leased {
            0
        } else {
            tx.execute(
                &format!(
                    "{action}
                 WHERE remote_id = ?1 AND cloud_remote_id = ?2 AND path = ?3
                   AND etag = ?4 AND size = ?5 AND modified_unix = ?6 AND is_dir = ?7
                   AND cache_path IS ?8 AND state = ?9
                   AND (pending_delta_delete_id IS ?2) = ?10 AND {SETTLED}"
                ),
                params![
                    meta.remote_id,
                    cloud,
                    meta.path,
                    meta.etag,
                    meta.size,
                    meta.modified_unix,
                    meta.is_dir,
                    observed
                        .cache_path
                        .as_ref()
                        .map(|path| path.to_string_lossy()),
                    observed.state.as_str(),
                    replay
                ],
            )?
        };
        // The conditional delete checked this exact path, state, size and
        // cloud binding. Never retire a deferred or cancelled notice.
        if changed == 1
            && !matches!(notice, Notice::ConfirmedPresent)
            && !meta.is_dir
            && matches!(observed.state, FileState::Cached | FileState::Pinned)
            && let Some(path) = &observed.cache_path
        {
            super::metadata::retire_clean_cache(&tx, path, meta.size)?;
        }
        if changed == 0 && !replay {
            // Keep the notice durable before advancing the cursor. An explicit
            // unlink, conflict recovery or rebind may already have retired it.
            tx.execute(
                "UPDATE files SET pending_delta_delete_id = ?2
                 WHERE remote_id = ?1 AND cloud_remote_id = ?2",
                params![meta.remote_id, cloud],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
