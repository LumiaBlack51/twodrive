use crate::{recover_dirty_uploads, sync_delta_metadata};
use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use twodrive_backend::{
    CloudBackend, DeltaResult, MockBackend,
    diagnostics::{RequestFailure, RequestOperation},
};
use twodrive_core::{Database, FileState, MetadataEntry};

const LOCAL: &str = "local-upload-edited";
const CLOUD: &str = "file-readme";
const ORIGINAL: &str = "/README-cloud.txt";
const EDIT: &[u8] = b"durable local edit after remote deletion";
type OnAck = Box<dyn FnOnce(MetadataEntry) + Send>;

struct Backend {
    inner: std::sync::Arc<MockBackend>,
    bound_attempts: AtomicUsize,
    copies: AtomicUsize,
    operation: RequestOperation,
    reject_bound: bool,
    inject_create_race: Option<&'static [u8]>,
    fail_metadata: bool,
    metadata_requests: AtomicUsize,
    delete_notice: bool,
    fail_copy: bool,
    rename_requests: Mutex<Vec<String>>,
    on_bound: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_copy: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    last_source: Mutex<Option<PathBuf>>,
    on_ack: Mutex<Option<OnAck>>,
}
impl Backend {
    fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(MockBackend::new()),
            bound_attempts: AtomicUsize::new(0),
            copies: AtomicUsize::new(0),
            operation: RequestOperation::Graph,
            reject_bound: true,
            inject_create_race: None,
            fail_metadata: false,
            metadata_requests: AtomicUsize::new(0),
            delete_notice: true,
            fail_copy: false,
            rename_requests: Mutex::new(vec![]),
            on_bound: Mutex::new(None),
            on_copy: Mutex::new(None),
            last_source: Mutex::new(None),
            on_ack: Mutex::new(None),
        }
    }
}
impl CloudBackend for Backend {
    fn get_metadata(&self, id: &str) -> anyhow::Result<Option<MetadataEntry>> {
        self.metadata_requests.fetch_add(1, Ordering::SeqCst);
        if self.fail_metadata {
            return Err(RequestFailure::new(503, RequestOperation::Graph).into());
        }
        self.inner.get_metadata(id)
    }
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        self.inner.list_all()
    }
    fn list_delta(&self, _: Option<&str>) -> anyhow::Result<DeltaResult> {
        Ok(DeltaResult {
            entries: self.list_all()?,
            deleted_remote_ids: if self.delete_notice {
                vec![CLOUD.into()]
            } else {
                Vec::new()
            },
            delta_link: Some("mock-next".into()),
        })
    }
    fn download(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        self.inner.download(id)
    }
    fn upload(&self, path: &str, bytes: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        self.inner.upload(path, bytes)
    }
    fn create_folder(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        self.inner.create_folder(path)
    }
    fn rename(&self, id: &str, path: &str) -> anyhow::Result<MetadataEntry> {
        if path.contains(':') {
            anyhow::bail!("unsupported OneDrive file name");
        }
        self.rename_requests.lock().unwrap().push(path.into());
        // The shared MockBackend renames one metadata row. Model the cloud's
        // directory move semantics here so ancestor-race assertions include
        // descendants at their actual destination, not only the local index.
        let original = self.inner.get_metadata(id)?.unwrap();
        let descendants = if original.is_dir {
            self.inner
                .list_all()?
                .into_iter()
                .filter(|entry| entry.path.starts_with(&format!("{}/", original.path)))
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        let renamed = self.inner.rename(id, path)?;
        for entry in descendants {
            let suffix = entry.path.strip_prefix(&original.path).unwrap();
            self.inner
                .rename(&entry.remote_id, &format!("{path}{suffix}"))?;
        }
        Ok(renamed)
    }
    fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.inner.delete(id)
    }
    fn upload_file_with_version(
        &self,
        path: &str,
        source: &Path,
        id: Option<&str>,
        _: Option<&str>,
        progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        if path.contains(':') {
            anyhow::bail!("unsupported OneDrive file name");
        }
        if id == Some(CLOUD) && self.reject_bound {
            self.bound_attempts.fetch_add(1, Ordering::SeqCst);
            if let Some(callback) = self.on_bound.lock().unwrap().take() {
                callback();
            }
            return Err(RequestFailure::new(404, self.operation).into());
        }
        if let Some(winner) = self.inject_create_race
            && id.is_none()
            && path == ORIGINAL
        {
            self.inner.upload(path, winner.to_vec())?;
        }
        self.copies.fetch_add(1, Ordering::SeqCst);
        *self.last_source.lock().unwrap() = Some(source.to_owned());
        #[cfg(unix)]
        if id.is_none() {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(source)?.permissions().mode() & 0o777,
                0o400
            );
        }
        if self.fail_copy {
            return Err(RequestFailure::new(503, RequestOperation::Graph).into());
        }
        if let Some(callback) = self.on_copy.lock().unwrap().take() {
            callback();
        }
        let uploaded = self
            .inner
            .upload_file_with_version(path, source, id, None, progress)?;
        let callback = self.on_ack.lock().unwrap().take();
        if let Some(callback) = callback {
            callback(uploaded.clone());
        }
        Ok(uploaded)
    }
}

struct Test {
    root: PathBuf,
    db: Database,
    cache: PathBuf,
    backend: Backend,
}
impl Test {
    fn unbound(name: &str) -> Self {
        let test = Self::new(name);
        test.db.remove_by_remote_id(LOCAL).unwrap();
        test.db
            .create_local_file(LOCAL, ORIGINAL, &test.cache)
            .unwrap();
        test.db
            .mark_dirty_with_size(LOCAL, EDIT.len() as u64)
            .unwrap();
        test.backend.delete(CLOUD).unwrap();
        test
    }
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "td-missing-upload-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db = Database::new(root.join("db"));
        db.init().unwrap();
        let cache = root.join("edit");
        std::fs::write(&cache, EDIT).unwrap();
        db.create_local_file(LOCAL, ORIGINAL, &cache).unwrap();
        db.bind_cloud_identity(LOCAL, CLOUD, "old-etag").unwrap();
        db.mark_dirty_with_size(LOCAL, EDIT.len() as u64).unwrap();
        Self {
            root,
            db,
            cache,
            backend: Backend::new(),
        }
    }
    fn conflict(&self) -> twodrive_core::FileRecord {
        self.db
            .all_records()
            .unwrap()
            .into_iter()
            .find(|r| r.metadata.name.contains("TwoDrive conflict"))
            .expect("local edit must have a conflict copy")
    }
    fn check_copy(&self) {
        let copy = self.conflict();
        assert_eq!(copy.state, FileState::Cached);
        assert_eq!(std::fs::read(copy.cache_path.unwrap()).unwrap(), EDIT);
        assert_eq!(
            self.backend
                .download(copy.cloud_remote_id.as_deref().unwrap())
                .unwrap(),
            EDIT
        );
    }
}
impl Drop for Test {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn cancelled_delta_keeps_the_old_cursor_and_does_not_apply_a_partial_batch() {
    let test = Test::new("cancel-delta");
    test.backend.delete(CLOUD).unwrap();
    test.db.mark_cached(LOCAL, &test.cache).unwrap();
    test.db.set_delta_link("previous").unwrap();
    let mut checks = 0;
    let result = crate::metadata::sync_delta_checked(&test.db, &test.backend, &mut || {
        checks += 1;
        anyhow::ensure!(checks == 1, "delta_cancelled");
        Ok(())
    });
    assert_eq!(result.unwrap_err().to_string(), "delta_cancelled");
    let reopened = Database::new(test.db.path());
    assert_eq!(reopened.delta_link().unwrap().as_deref(), Some("previous"));
    assert_eq!(reopened.all_records().unwrap().len(), 1);
    assert!(reopened.get_by_remote_id(LOCAL).unwrap().is_some());
}

#[test]
fn delta_delete_cannot_detach_a_newly_closed_write() {
    let test = Test::new("delta-close-race");
    test.backend.delete(CLOUD).unwrap();
    std::fs::write(&test.cache, [0; EDIT.len()]).unwrap();
    test.db.mark_cached(LOCAL, &test.cache).unwrap();
    let writer = Database::new(test.db.path());
    let baseline = writer.get_by_remote_id(LOCAL).unwrap().unwrap();
    crate::metadata::sync_delta_inner(&test.db, &test.backend, &mut || Ok(()), || {
        assert!(writer.begin_cached_write(&baseline)?);
        std::fs::write(&test.cache, EDIT)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&test.cache)?
            .sync_all()?;
        writer.mark_dirty_with_size(LOCAL, EDIT.len() as u64)
    })
    .unwrap();
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
    let kept = reopened
        .get_by_remote_id(LOCAL)
        .unwrap()
        .expect("new bytes lost their index after delta");
    assert_eq!(kept.state, FileState::Dirty);
    assert_eq!(kept.cache_path.as_ref(), Some(&test.cache));
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
    test.check_copy();
}

#[test]
fn delta_delete_rechecks_open_writes_moves_rebinds_and_upload_claims() {
    for change in ["open", "move", "rebind", "claim", "clean"] {
        let test = Test::new(&format!("delta-{change}"));
        test.backend.delete(CLOUD).unwrap();
        test.db.mark_cached(LOCAL, &test.cache).unwrap();
        let other = Database::new(test.db.path());
        let before = other.get_by_remote_id(LOCAL).unwrap().unwrap();
        crate::metadata::sync_delta_inner(&test.db, &test.backend, &mut || Ok(()), || {
            match change {
                "open" => assert!(other.begin_cached_write(&before)?),
                "move" => other.move_subtree_and_queue(LOCAL, "/moved.txt")?,
                "rebind" => other.bind_cloud_identity(LOCAL, "another-cloud-id", "new-version")?,
                "claim" => {
                    other.mark_state(LOCAL, FileState::Dirty)?;
                    assert!(other.begin_upload(&other.get_by_remote_id(LOCAL)?.unwrap())?);
                    // The claim is durable even if another path marked the row clean.
                    other.mark_cached(LOCAL, &test.cache)?;
                }
                "clean" => (),
                _ => unreachable!(),
            }
            Ok(())
        })
        .unwrap();
        let db = Database::new(test.db.path());
        db.init().unwrap();
        assert_eq!(db.delta_link().unwrap().as_deref(), Some("mock-next"));
        sync_delta_metadata(&db, &test.backend).unwrap();
        let current = db.get_by_remote_id(LOCAL).unwrap();
        if change == "clean" {
            assert!(current.is_none());
            continue;
        }
        let current = current.expect("protected owner removed");
        assert_eq!(std::fs::read(current.cache_path.unwrap()).unwrap(), EDIT);
        match change {
            "open" => assert_eq!(current.state, FileState::Writing),
            "move" => {
                assert_eq!(current.metadata.path, "/moved.txt");
                assert_eq!(
                    db.pending_metadata_operation(LOCAL).unwrap().unwrap().path,
                    "/moved.txt"
                );
            }
            "rebind" => assert_eq!(current.cloud_remote_id.as_deref(), Some("another-cloud-id")),
            "claim" => assert!(db.settled_delta_deletions().unwrap().is_empty()),
            _ => unreachable!(),
        }
    }
}

#[test]
fn delta_delete_retries_only_after_quiescence_and_confirms_the_current_owner() {
    for restored in [false, true] {
        let mut test = Test::new("delta-replay");
        if !restored {
            test.backend.delete(CLOUD).unwrap();
        }
        // This file is still dirty. Other entries and the cursor should advance.
        sync_delta_metadata(&test.db, &test.backend).unwrap();
        let db = Database::new(test.db.path());
        db.init().unwrap();
        assert!(db.get_by_path("/Documents").unwrap().is_some());
        assert_eq!(db.delta_link().unwrap().as_deref(), Some("mock-next"));
        assert!(db.settled_delta_deletions().unwrap().is_empty());
        db.mark_cached(LOCAL, &test.cache).unwrap();
        assert_eq!(db.settled_delta_deletions().unwrap().len(), 1);

        // Neither a duplicate deletion nor a transient metadata error is proof.
        test.backend.fail_metadata = true;
        sync_delta_metadata(&db, &test.backend).unwrap();
        assert_eq!(db.settled_delta_deletions().unwrap().len(), 1);
        test.backend.fail_metadata = false;
        test.backend.delete_notice = false;
        sync_delta_metadata(&db, &test.backend).unwrap();
        assert!(db.settled_delta_deletions().unwrap().is_empty());
        assert_eq!(db.get_by_remote_id(LOCAL).unwrap().is_some(), restored);
    }
}

#[test]
fn delta_delete_rechecks_the_version_after_deferred_cloud_lookup() {
    let test = Test::new("delta-stale-verification");
    test.backend.delete(CLOUD).unwrap();
    sync_delta_metadata(&test.db, &test.backend).unwrap();
    test.db.mark_cached(LOCAL, &test.cache).unwrap();
    let checked = test.db.settled_delta_deletions().unwrap().pop().unwrap();
    let other = Database::new(test.db.path());
    other
        .bind_cloud_identity(LOCAL, CLOUD, "new-version")
        .unwrap();
    test.db.resolve_delta_deletion(&checked, false).unwrap();
    test.db.resolve_delta_deletion(&checked, true).unwrap();
    assert_eq!(other.settled_delta_deletions().unwrap().len(), 1);
    let newer = other.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(newer.metadata.etag, "new-version");
    assert!(other.begin_cached_write(&newer).unwrap());
    test.db.resolve_delta_deletion(&newer, false).unwrap();
    assert_eq!(
        other.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Writing
    );
}

#[test]
fn delta_delete_does_not_let_a_same_name_import_bypass_an_upload_claim() {
    let test = Test::new("delta-blocked-import");
    test.backend.delete(CLOUD).unwrap();
    test.backend
        .upload(ORIGINAL, b"replacement".to_vec())
        .unwrap();
    let record = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert!(test.db.begin_upload(&record).unwrap());
    test.db.mark_cached(LOCAL, &test.cache).unwrap();
    sync_delta_metadata(&test.db, &test.backend).unwrap();
    let kept = test.db.get_by_path(ORIGINAL).unwrap().unwrap();
    assert_eq!(kept.metadata.remote_id, LOCAL);
    assert_eq!(std::fs::read(kept.cache_path.unwrap()).unwrap(), EDIT);
    assert!(test.db.settled_delta_deletions().unwrap().is_empty());
}

#[test]
fn delta_delete_waits_for_children_and_their_ancestor_move() {
    let test = Test::new("delta-parent");
    let db = &test.db;
    db.upsert_metadata(&MetadataEntry::new_dir("dir", "/dir", 1, "dir-v1"))
        .unwrap();
    db.upsert_metadata(&MetadataEntry::new_file(
        "child",
        "/dir/child",
        5,
        1,
        "child-v1",
    ))
    .unwrap();
    let parent = db.get_by_remote_id("dir").unwrap().unwrap();
    db.apply_delta_deletion(&parent).unwrap();
    assert!(db.get_by_remote_id("dir").unwrap().is_some());
    assert!(db.settled_delta_deletions().unwrap().is_empty());
    db.move_subtree_and_queue("dir", "/moved").unwrap();
    let child = db.get_by_remote_id("child").unwrap().unwrap();
    db.apply_delta_deletion(&child).unwrap();
    assert!(db.get_by_remote_id("child").unwrap().is_some());
    assert!(db.settled_delta_deletions().unwrap().is_empty());
    db.complete_metadata_operation(
        "dir",
        "/moved",
        &MetadataEntry::new_dir("dir", "/moved", 2, "dir-v2"),
    )
    .unwrap();
    let ready = db.settled_delta_deletions().unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].metadata.remote_id, "child");
    db.resolve_delta_deletion(&ready[0], false).unwrap();
    let ready = db.settled_delta_deletions().unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].metadata.remote_id, "dir");
    db.resolve_delta_deletion(&ready[0], true).unwrap();
    assert!(db.settled_delta_deletions().unwrap().is_empty());
    assert!(db.get_by_remote_id("dir").unwrap().is_some());
}

#[cfg(unix)]
#[test]
fn delta_delete_does_not_advance_on_database_failure() {
    let test = Test::new("delta-record-failure");
    test.backend.delete(CLOUD).unwrap();
    test.db.set_delta_link("mock-before").unwrap();
    rusqlite::Connection::open(test.db.path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER deny_deferral BEFORE UPDATE OF pending_delta_delete_id ON files
            BEGIN SELECT RAISE(ABORT,'cannot retain deletion'); END;",
        )
        .unwrap();
    assert!(sync_delta_metadata(&test.db, &test.backend).is_err());
    assert_eq!(
        test.db.delta_link().unwrap().as_deref(),
        Some("mock-before")
    );
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Dirty
    );
}

#[test]
fn missing_upload_target_after_delta_preserves_edits_once_across_restart() {
    let test = Test::new("deleted");
    test.backend.delete(CLOUD).unwrap();
    sync_delta_metadata(&test.db, &test.backend).unwrap();
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Dirty
    );
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    test.check_copy();
    assert!(test.db.get_by_path(ORIGINAL).unwrap().is_none());
    assert!(
        test.backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .is_none()
    );
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.bound_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
}

#[test]
fn missing_upload_target_does_not_overwrite_a_replacement_at_the_same_path() {
    let test = Test::new("replaced");
    test.backend.delete(CLOUD).unwrap();
    let replacement = test
        .backend
        .upload(ORIGINAL, b"new cloud owner".to_vec())
        .unwrap();
    sync_delta_metadata(&test.db, &test.backend).unwrap();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    test.check_copy();
    assert_eq!(
        test.backend.download(&replacement.remote_id).unwrap(),
        b"new cloud owner"
    );
    sync_delta_metadata(&test.db, &test.backend).unwrap();
    assert_eq!(
        test.db
            .get_by_path(ORIGINAL)
            .unwrap()
            .unwrap()
            .cloud_remote_id
            .as_deref(),
        Some(replacement.remote_id.as_str())
    );
}

#[test]
fn conflict_recovery_with_a_deleted_original_does_not_upload_forever() {
    let test = Test::new("conflict");
    test.backend.delete(CLOUD).unwrap();
    test.db.mark_state(LOCAL, FileState::Conflict).unwrap();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    test.check_copy();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.bound_attempts.load(Ordering::SeqCst), 0);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
}

#[test]
fn missing_conflict_completion_keeps_a_newer_local_generation() {
    let test = Test::new("new-generation");
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    let new_cache = test.root.join("new-edit");
    std::fs::write(&new_cache, b"newer local edit").unwrap();
    let new_path = new_cache.clone();
    *test.backend.on_copy.lock().unwrap() = Some(Box::new(move || {
        db.mark_cached(LOCAL, &new_path).unwrap();
        db.mark_dirty_with_size(LOCAL, 16).unwrap();
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    test.check_copy();
    let current = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(current.state, FileState::Dirty);
    assert_eq!(current.cache_path.as_deref(), Some(new_cache.as_path()));
    assert_eq!(
        std::fs::read(current.cache_path.unwrap()).unwrap(),
        b"newer local edit"
    );
    assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
}

#[test]
fn upload_404_does_not_imply_deletion_when_the_bound_item_still_exists() {
    let test = Test::new("still-exists");
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 0);
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Dirty
    );
}

#[test]
fn oauth_404_is_not_treated_as_a_deleted_upload_target() {
    let mut test = Test::new("auth");
    test.backend.delete(CLOUD).unwrap();
    test.backend.operation = RequestOperation::TokenRefresh;
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 0);
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Dirty
    );
}

#[test]
fn missing_upload_failure_does_not_change_a_reopened_writer_into_a_conflict() {
    let test = Test::new("writer-reopened");
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    *test.backend.on_bound.lock().unwrap() = Some(Box::new(move || {
        db.mark_state(LOCAL, FileState::Writing).unwrap();
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Writing
    );
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
}

#[test]
fn unlink_during_missing_conflict_upload_keeps_the_copy_in_deletion_recovery() {
    let test = Test::new("unlink-copy");
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    *test.backend.on_copy.lock().unwrap() = Some(Box::new(move || {
        let record = db.get_by_remote_id(LOCAL).unwrap().unwrap();
        db.queue_pending_delete(&record).unwrap();
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    assert!(test.db.get_by_remote_id(LOCAL).unwrap().is_none());
    assert!(
        test.db
            .all_records()
            .unwrap()
            .iter()
            .all(|r| !r.metadata.name.contains("TwoDrive conflict"))
    );
    crate::recover_pending_deletes(&test.db, &test.backend).unwrap();
    assert!(test.db.pending_deletes().unwrap().is_empty());
    assert!(
        test.backend
            .list_all()
            .unwrap()
            .iter()
            .all(|r| !r.name.contains("TwoDrive conflict"))
    );
}

#[test]
fn late_upload_ack_after_rename_and_delta_alias_must_not_delete_the_active_owner() {
    for renamed in ["/Draft: renamed.txt", "/Draft renamed.txt"] {
        let test = Test::new("late-ack-rename");
        test.db.remove_by_remote_id(LOCAL).unwrap();
        test.db
            .create_local_file(LOCAL, ORIGINAL, &test.cache)
            .unwrap();
        test.db
            .mark_dirty_with_size(LOCAL, EDIT.len() as u64)
            .unwrap();
        test.backend.delete(CLOUD).unwrap();
        let db = test.db.clone();
        *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
            // The PUT has created an object, but its acknowledgement is delayed.
            // Rename before binding, then import the cloud echo at the old name.
            db.move_subtree_and_queue(LOCAL, renamed).unwrap();
            db.upsert_metadata(&uploaded).unwrap();
            // Rename back over that alias: the destination keeps the cloud ID,
            // while the original in-flight local identity ceases to exist.
            db.replace_file_locally(LOCAL, &uploaded.remote_id, ORIGINAL)
                .unwrap();
        }));
        assert!(recover_dirty_uploads(&test.db, &test.backend).is_err());
        let active = test.db.get_by_path(ORIGINAL).unwrap().unwrap();
        assert_eq!(active.state, FileState::Dirty);
        crate::recover_pending_deletes(&test.db, &test.backend).unwrap();
        assert!(
            test.backend
                .get_metadata(active.cloud_remote_id.as_deref().unwrap())
                .unwrap()
                .is_some(),
            "late acknowledgement cleanup deleted the active cloud owner"
        );
        assert!(
            test.db.pending_deletes().unwrap().is_empty(),
            "late acknowledgement queued deletion of the active cloud owner"
        );
        assert_eq!(
            test.backend
                .download(active.cloud_remote_id.as_deref().unwrap())
                .unwrap(),
            EDIT
        );
        assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
        assert_eq!(
            test.db.get_by_path(ORIGINAL).unwrap().unwrap().state,
            FileState::Cached
        );
    }
}

#[test]
fn queued_orphan_cleanup_is_rechecked_if_a_live_record_claims_its_cloud_id() {
    let test = Test::new("cleanup-owner");
    test.db
        .bind_cloud_identity(LOCAL, "other-cloud-id", "etag")
        .unwrap();
    test.db.queue_remote_delete(CLOUD, ORIGINAL).unwrap();
    test.db.bind_cloud_identity(LOCAL, CLOUD, "etag").unwrap();
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    crate::recover_pending_deletes(&reopened, &test.backend).unwrap();
    assert!(
        test.backend.get_metadata(CLOUD).unwrap().is_some(),
        "stale cleanup deleted a cloud ID that has a live local owner"
    );
    assert!(test.db.pending_deletes().unwrap().is_empty());
    assert_eq!(
        test.db
            .get_by_remote_id(LOCAL)
            .unwrap()
            .unwrap()
            .cloud_remote_id
            .as_deref(),
        Some(CLOUD)
    );
}

#[test]
fn an_unuploaded_colon_name_can_be_repaired_after_restart_without_losing_content() {
    let test = Test::unbound("invalid-new-name");
    test.db
        .move_subtree_and_queue(LOCAL, "/Draft: proposal.docx")
        .unwrap();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Error
    );
    assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    reopened
        .move_subtree_and_queue(LOCAL, "/Draft proposal.docx")
        .unwrap();
    assert_eq!(
        reopened.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Dirty
    );
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
    let record = reopened.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(record.state, FileState::Cached);
    assert_eq!(
        test.backend
            .download(record.cloud_remote_id.as_deref().unwrap())
            .unwrap(),
        EDIT
    );
    assert!(reopened.pending_deletes().unwrap().is_empty());
}

#[test]
fn renames_during_initial_upload_replay_only_the_latest_valid_destination() {
    for intermediate in [
        "/Draft: proposal.docx",
        "/Draft proposal.docx",
        "/Draft： proposal.docx",
    ] {
        let test = Test::unbound("rename-before-initial-ack");
        let db = test.db.clone();
        *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |_| {
            db.move_subtree_and_queue(LOCAL, intermediate).unwrap();
            db.move_subtree_and_queue(LOCAL, "/final proposal.docx")
                .unwrap();
        }));
        assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
        let reopened = Database::new(test.db.path());
        reopened.init().unwrap();
        assert_eq!(
            crate::recover_pending_metadata_operations(&reopened, &test.backend).unwrap(),
            1
        );
        assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
        let current = reopened.get_by_remote_id(LOCAL).unwrap().unwrap();
        assert_eq!(current.metadata.path, "/final proposal.docx");
        assert_eq!(current.state, FileState::Cached);
        assert_eq!(
            test.backend
                .download(current.cloud_remote_id.as_deref().unwrap())
                .unwrap(),
            EDIT
        );
        assert_eq!(
            *test.backend.rename_requests.lock().unwrap(),
            ["/final proposal.docx"]
        );
        assert!(reopened.pending_deletes().unwrap().is_empty());
        assert!(reopened.pending_metadata_operations().unwrap().is_empty());
    }
}

#[test]
fn initial_upload_echo_after_rename_is_coalesced_without_an_old_name_duplicate() {
    let test = Test::unbound("rename-echo-before-ack");
    let db = test.db.clone();
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.move_subtree_and_queue(LOCAL, "/Draft: proposal.docx")
            .unwrap();
        db.move_subtree_and_queue(LOCAL, "/final proposal.docx")
            .unwrap();
        db.upsert_metadata(&uploaded).unwrap();
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    assert!(
        test.db.get_by_path(ORIGINAL).unwrap().is_none(),
        "cloud echo left a duplicate at the pre-rename name"
    );
    assert!(
        test.db
            .get_by_remote_id(LOCAL)
            .unwrap()
            .unwrap()
            .cloud_remote_id
            .is_some()
    );
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert_eq!(
        crate::recover_pending_metadata_operations(&reopened, &test.backend).unwrap(),
        1
    );
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
    assert!(
        test.backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .is_none()
    );
    let current = reopened.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(current.metadata.path, "/final proposal.docx");
    assert_eq!(current.state, FileState::Cached);
    assert_eq!(
        test.backend
            .download(current.cloud_remote_id.as_deref().unwrap())
            .unwrap(),
        EDIT
    );
    assert!(reopened.pending_deletes().unwrap().is_empty());
}

#[test]
fn initial_upload_echo_that_has_been_edited_is_not_coalesced_or_deleted() {
    let test = Test::unbound("rename-edited-echo");
    let db = test.db.clone();
    let edited_cache = test.root.join("edited-echo");
    std::fs::write(&edited_cache, b"independent edit at the old name").unwrap();
    let keep_cache = edited_cache.clone();
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.move_subtree_and_queue(LOCAL, "/renamed.txt").unwrap();
        db.upsert_metadata(&uploaded).unwrap();
        db.mark_cached(&uploaded.remote_id, &edited_cache).unwrap();
        db.mark_dirty_with_size(&uploaded.remote_id, 32).unwrap();
    }));
    assert!(recover_dirty_uploads(&test.db, &test.backend).is_err());
    let owner = test.db.get_by_path(ORIGINAL).unwrap().unwrap();
    assert_eq!(owner.state, FileState::Dirty);
    assert_eq!(owner.cache_path.as_deref(), Some(keep_cache.as_path()));
    assert_eq!(
        std::fs::read(&keep_cache).unwrap(),
        b"independent edit at the old name"
    );
    assert!(
        test.db
            .get_by_remote_id(LOCAL)
            .unwrap()
            .unwrap()
            .cloud_remote_id
            .is_none()
    );
    assert!(test.db.pending_deletes().unwrap().is_empty());
    assert!(
        test.backend
            .get_metadata(owner.cloud_remote_id.as_deref().unwrap())
            .unwrap()
            .is_some()
    );
}

#[test]
fn atomic_save_after_invalid_then_valid_rename_finishes_the_cloud_move() {
    let mut test = Test::new("rename-save-move");
    test.backend.reject_bound = false;
    test.db
        .move_subtree_and_queue(LOCAL, "/Draft: proposal.docx")
        .unwrap();
    assert_eq!(
        crate::recover_pending_metadata_operations(&test.db, &test.backend).unwrap(),
        0
    );
    test.db
        .move_subtree_and_queue(LOCAL, "/final proposal.docx")
        .unwrap();
    let new_cache = test.root.join("saved");
    std::fs::write(&new_cache, b"newer saved bytes").unwrap();
    test.db
        .create_local_file("local-upload-save", "/.save-temp", &new_cache)
        .unwrap();
    test.db
        .mark_dirty_with_size("local-upload-save", 17)
        .unwrap();
    test.db
        .replace_file_locally("local-upload-save", LOCAL, "/final proposal.docx")
        .unwrap();
    assert_eq!(
        crate::recover_pending_metadata_operations(&test.db, &test.backend).unwrap(),
        1
    );
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    let current = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(current.state, FileState::Cached);
    assert_eq!(
        test.backend
            .download(current.cloud_remote_id.as_deref().unwrap())
            .unwrap(),
        b"newer saved bytes"
    );
    assert!(
        test.backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .is_none()
    );
    assert!(test.db.pending_metadata_operations().unwrap().is_empty());
}

#[test]
fn failed_missing_target_lookup_keeps_the_upload_and_does_not_infer_deletion() {
    let mut test = Test::new("lookup-outage");
    test.backend.delete(CLOUD).unwrap();
    test.backend.fail_metadata = true;
    assert!(recover_dirty_uploads(&test.db, &test.backend).is_err());
    let kept = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(kept.state, FileState::Uploading);
    assert_eq!(std::fs::read(kept.cache_path.unwrap()).unwrap(), EDIT);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 0);
}

#[test]
fn failed_missing_target_copy_is_durable_and_can_finish_after_restart() {
    let mut test = Test::new("copy-outage");
    test.backend.delete(CLOUD).unwrap();
    test.backend.fail_copy = true;
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(
        test.db.get_by_remote_id(LOCAL).unwrap().unwrap().state,
        FileState::Conflict
    );
    assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    test.backend.fail_copy = false;
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
    test.check_copy();
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
}

fn check_renamed_recovery(test: &Test, destination: &str, moves: usize) {
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    let copy = test
        .db
        .get_by_path(destination)
        .unwrap()
        .expect("upload acknowledgement reverted the recovery copy's local rename");
    assert_eq!(copy.state, FileState::Cached);
    assert_eq!(std::fs::read(copy.cache_path.unwrap()).unwrap(), EDIT);
    assert!(test.db.get_by_remote_id(LOCAL).unwrap().is_none());
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    // Recovery intentionally defers a child while its ancestor is still queued.
    // An older child can be visited first, so model bounded scheduler passes.
    let mut completed = 0;
    for _ in 0..moves {
        completed += crate::recover_pending_metadata_operations(&reopened, &test.backend).unwrap();
        if reopened.pending_metadata_operations().unwrap().is_empty() {
            break;
        }
    }
    assert_eq!(completed, moves);
    assert!(reopened.pending_metadata_operations().unwrap().is_empty());
    let remote = test
        .backend
        .get_metadata_by_path(destination)
        .unwrap()
        .unwrap();
    assert_eq!(test.backend.download(&remote.remote_id).unwrap(), EDIT);
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
}

#[test]
fn recovery_copy_deleted_and_settled_before_upload_ack_is_not_resurrected() {
    let test = Test::new("dot-copy-delete-completed");
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    let deletion_backend = test.backend.inner.clone();
    let copy_id = std::sync::Arc::new(Mutex::new(String::new()));
    let seen = std::sync::Arc::clone(&copy_id);
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.upsert_metadata(&uploaded).unwrap();
        let copy = db
            .get_by_cloud_remote_id(&uploaded.remote_id)
            .unwrap()
            .unwrap();
        db.queue_pending_delete(&copy).unwrap();
        assert_eq!(
            crate::recover_pending_deletes(&db, deletion_backend.as_ref()).unwrap(),
            1
        );
        assert!(db.pending_deletes().unwrap().is_empty());
        assert!(
            deletion_backend
                .get_metadata(&uploaded.remote_id)
                .unwrap()
                .is_none()
        );
        *seen.lock().unwrap() = uploaded.remote_id;
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    let id = copy_id.lock().unwrap().clone();
    assert!(!id.is_empty());
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert!(reopened.get_by_cloud_remote_id(&id).unwrap().is_none());
    assert!(reopened.get_by_remote_id(LOCAL).unwrap().is_none());
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
}

#[test]
fn imported_recovery_copy_deleted_before_ack_finishes_delete_after_restart() {
    let test = Test::new("dot-copy-delete");
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    let copy_id = std::sync::Arc::new(Mutex::new(String::new()));
    let seen = std::sync::Arc::clone(&copy_id);
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.upsert_metadata(&uploaded).unwrap();
        let copy = db
            .get_by_cloud_remote_id(&uploaded.remote_id)
            .unwrap()
            .unwrap();
        db.queue_pending_delete(&copy).unwrap();
        *seen.lock().unwrap() = uploaded.remote_id;
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    let id = copy_id.lock().unwrap().clone();
    assert!(!id.is_empty());
    assert!(test.db.get_by_cloud_remote_id(&id).unwrap().is_none());
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert_eq!(
        crate::recover_pending_deletes(&reopened, &test.backend).unwrap(),
        1
    );
    assert!(test.backend.get_metadata(&id).unwrap().is_none());
    assert!(reopened.pending_deletes().unwrap().is_empty());
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
}

#[test]
fn recovery_copy_rename_before_ack_survives_completion_and_restart() {
    let test = Test::new("dot-copy-rename");
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.upsert_metadata(&uploaded).unwrap();
        db.move_subtree_and_queue(&uploaded.remote_id, "/kept-recovery.txt")
            .unwrap();
    }));
    check_renamed_recovery(&test, "/kept-recovery.txt", 1);
}

#[test]
fn recovery_copy_and_ancestor_moves_before_ack_keep_both_pending_destinations() {
    let test = Test::new("dot-copy-ancestor");
    test.db
        .upsert_metadata(&test.backend.get_metadata("dir-documents").unwrap().unwrap())
        .unwrap();
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.upsert_metadata(&uploaded).unwrap();
        db.move_subtree_and_queue(&uploaded.remote_id, "/Documents/kept-recovery.txt")
            .unwrap();
        db.move_subtree_and_queue("dir-documents", "/Moved Documents")
            .unwrap();
        // Deterministically model the child queued just before a wall-clock
        // second boundary, followed by its ancestor move in the next second.
        assert_eq!(rusqlite::Connection::open(db.path()).unwrap().execute(
            "UPDATE pending_metadata_operations SET queued_unix=CASE WHEN local_id='dir-documents' THEN 2 ELSE 1 END", []
        ).unwrap(), 2);
    }));
    check_renamed_recovery(&test, "/Moved Documents/kept-recovery.txt", 2);
    assert_eq!(
        *test.backend.rename_requests.lock().unwrap(),
        vec!["/Moved Documents", "/Moved Documents/kept-recovery.txt"]
    );
}

#[test]
fn recovery_copy_shared_parent_move_before_ack_retires_only_the_matching_generation() {
    let test = Test::new("dot-shared-parent");
    test.db
        .upsert_metadata(&test.backend.get_metadata("dir-documents").unwrap().unwrap())
        .unwrap();
    test.db
        .move_subtree_and_queue(LOCAL, "/Documents/source.txt")
        .unwrap();
    assert_eq!(
        crate::recover_pending_metadata_operations(&test.db, &test.backend).unwrap(),
        1
    );
    test.backend.delete(CLOUD).unwrap();
    let db = test.db.clone();
    let destination = std::sync::Arc::new(Mutex::new(None));
    let destination_copy = std::sync::Arc::clone(&destination);
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |uploaded| {
        db.upsert_metadata(&uploaded).unwrap();
        db.move_subtree_and_queue("dir-documents", "/Moved Documents")
            .unwrap();
        *destination_copy.lock().unwrap() = Some(format!("/Moved Documents/{}", uploaded.name));
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    let destination = destination.lock().unwrap().clone().unwrap();
    let copy = test
        .db
        .get_by_path(&destination)
        .unwrap()
        .expect("completion reverted a pending parent move");
    assert_eq!(copy.state, FileState::Cached);
    assert!(
        test.db.get_by_remote_id(LOCAL).unwrap().is_none(),
        "parent move left the already-preserved old generation queued forever"
    );
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert_eq!(
        crate::recover_pending_metadata_operations(&reopened, &test.backend).unwrap(),
        1
    );
    assert!(reopened.pending_metadata_operations().unwrap().is_empty());
    let remote = test
        .backend
        .get_metadata_by_path(&destination)
        .unwrap()
        .unwrap();
    assert_eq!(test.backend.download(&remote.remote_id).unwrap(), EDIT);
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
}

#[cfg(unix)]
#[test]
#[ignore = "requires /dev/fuse and fusermount3; isolated mock mount only"]
fn mounted_save_after_remote_deletion_preserves_edits_and_open_readers() {
    use std::{
        io::{Read, Seek, SeekFrom},
        os::unix::fs::MetadataExt,
        sync::Arc,
        time::{Duration, Instant},
    };
    let test = Test::new("mounted");
    let mount = test.root.join("mount");
    std::fs::create_dir(&mount).unwrap();
    let filesystem =
        crate::TwoDriveFs::new(test.db.clone(), test.root.join("cache"), Backend::new()).unwrap();
    let backend = Arc::clone(&filesystem.backend);
    backend.delete(CLOUD).unwrap();
    let session = fuser::spawn_mount2(filesystem, &mount, &[]).unwrap();
    let source = mount.join("README-cloud.txt");
    let mut old_reader = std::fs::File::open(&source).unwrap();
    let new_edit = b"saved through the actual FUSE mount";
    std::fs::write(&source, new_edit).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let copy =
        loop {
            if let Some(copy) = test.db.all_records().unwrap().into_iter().find(|r| {
                r.state == FileState::Cached && r.metadata.name.contains("TwoDrive conflict")
            }) {
                break copy;
            }
            assert!(
                Instant::now() < deadline,
                "mounted save did not finish missing-target recovery"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
    assert_eq!(
        std::fs::read(mount.join(&copy.metadata.name)).unwrap(),
        new_edit
    );
    assert_eq!(
        backend
            .download(copy.cloud_remote_id.as_deref().unwrap())
            .unwrap(),
        new_edit
    );
    let mut old_bytes = Vec::new();
    old_reader.read_to_end(&mut old_bytes).unwrap();
    // A normal in-place write is visible to an existing descriptor. Retiring
    // the old database row must not invalidate that still-open descriptor.
    assert_eq!(old_bytes, new_edit);
    assert!(backend.get_metadata_by_path(ORIGINAL).unwrap().is_none());
    // No directory scan: cached lookup/getattr must retire the old name too.
    // Wait beyond the filesystem attribute TTL before querying the kernel.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(
        !source.exists(),
        "retired source remains visible after recovery"
    );
    assert_eq!(old_reader.metadata().unwrap().nlink(), 0);
    assert_eq!(old_reader.metadata().unwrap().len(), new_edit.len() as u64);
    // Recreating the name must create a separate inode/cache generation. An
    // already-open reader continues to refer to the preserved older bytes.
    let replacement = b"a new file at the original path";
    std::fs::write(&source, replacement).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), replacement);
    assert_ne!(
        source.metadata().unwrap().ino(),
        old_reader.metadata().unwrap().ino()
    );
    old_reader.seek(SeekFrom::Start(0)).unwrap();
    old_bytes.clear();
    old_reader.read_to_end(&mut old_bytes).unwrap();
    assert_eq!(old_bytes, new_edit);
    assert_eq!(old_reader.metadata().unwrap().nlink(), 0);
    assert_eq!(
        std::fs::read(mount.join(&copy.metadata.name)).unwrap(),
        new_edit
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while test.db.get_by_path(ORIGINAL).unwrap().unwrap().state != FileState::Cached {
        assert!(
            Instant::now() < deadline,
            "replacement upload did not finish"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        recover_dirty_uploads(&test.db, backend.as_ref()).unwrap(),
        0
    );
    drop(old_reader);
    session.join();
}
#[test]
fn unbound_name_collision_preserves_both_files_across_restart() {
    let test = Test::unbound("independent-create");
    let remote = test
        .backend
        .upload(ORIGINAL, b"other device".to_vec())
        .unwrap();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    assert_eq!(
        test.backend.download(&remote.remote_id).unwrap(),
        b"other device"
    );
    test.check_copy();
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    sync_delta_metadata(&reopened, &test.backend).unwrap();
    assert_eq!(
        reopened
            .get_by_path(ORIGINAL)
            .unwrap()
            .unwrap()
            .cloud_remote_id
            .as_deref(),
        Some(remote.remote_id.as_str())
    );
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
}

#[test]
fn same_bytes_without_a_create_intent_do_not_confer_ownership() {
    let test = Test::unbound("identical-independent");
    let remote = test.backend.upload(ORIGINAL, EDIT.to_vec()).unwrap();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    test.check_copy();
    assert_ne!(
        test.conflict().cloud_remote_id.as_deref(),
        Some(remote.remote_id.as_str())
    );
    assert_eq!(
        test.backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .unwrap()
            .etag,
        remote.etag
    );
}

#[test]
fn interrupted_create_reconciles_only_matching_bytes_without_another_put() {
    for changed in [false, true] {
        let test = Test::unbound("lost-ack");
        let local = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
        // MockBackend invokes progress after committing the new object.
        assert!(
            !crate::recover_dirty_record(
                &test.db,
                &test.backend,
                local,
                &mut |_, _| anyhow::bail!("lost reply")
            )
            .unwrap()
        );
        let first = test
            .backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .unwrap();
        assert_eq!(test.backend.download(&first.remote_id).unwrap(), EDIT);
        let reopened = Database::new(test.db.path());
        reopened.init().unwrap();
        if changed {
            test.backend.upload(ORIGINAL, vec![7; EDIT.len()]).unwrap();
        }
        assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
        if changed {
            test.check_copy();
            assert_eq!(
                test.backend.download(&first.remote_id).unwrap(),
                vec![7; EDIT.len()]
            );
        } else {
            assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
            let current = reopened.get_by_path(ORIGINAL).unwrap().unwrap();
            assert_eq!(current.metadata.remote_id, LOCAL);
            assert_eq!(current.state, FileState::Cached);
            assert_eq!(
                current.cloud_remote_id.as_deref(),
                Some(first.remote_id.as_str())
            );
            assert_eq!(current.metadata.etag, first.etag);
        }
        assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 0);
    }
}

#[test]
fn occupied_conflict_name_preserves_the_other_copy_and_local_edit() {
    let test = Test::unbound("copy-occupied");
    let local = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    let copy = crate::conflicts::conflict_copy_path(&local, &test.cache);
    let winner = test.backend.upload(ORIGINAL, b"original".to_vec()).unwrap();
    let other = test.backend.upload(&copy, b"unrelated".to_vec()).unwrap();
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    assert_eq!(
        test.backend.download(&winner.remote_id).unwrap(),
        b"original"
    );
    assert_eq!(
        test.backend.download(&other.remote_id).unwrap(),
        b"unrelated"
    );
    let pending = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(pending.state, FileState::Conflict);
    assert_eq!(std::fs::read(pending.cache_path.unwrap()).unwrap(), EDIT);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 0);
}

#[test]
fn lost_conflict_copy_ack_is_reconciled_on_restart() {
    let test = Test::unbound("copy-lost-ack");
    let local = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    test.backend.upload(ORIGINAL, b"cloud".to_vec()).unwrap();
    assert!(
        !crate::recover_dirty_record(&test.db, &test.backend, local, &mut |_, _| anyhow::bail!(
            "lost reply"
        ))
        .unwrap()
    );
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert_eq!(recover_dirty_uploads(&reopened, &test.backend).unwrap(), 1);
    assert_eq!(test.backend.copies.load(Ordering::SeqCst), 1);
    test.check_copy();
}

#[test]
fn name_appearing_after_preflight_is_not_replaced() {
    for bytes in [b"another device won".as_slice(), EDIT] {
        let mut test = Test::unbound("create-race");
        test.backend.inject_create_race = Some(bytes);
        assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
        let winner = test
            .backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .unwrap();
        assert_eq!(test.backend.download(&winner.remote_id).unwrap(), bytes);
        test.check_copy();
    }
}

#[test]
fn deleting_an_unconfirmed_create_does_not_remove_an_independent_remote() {
    let test = Test::unbound("unconfirmed-tombstone");
    let local = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert!(test.db.begin_upload(&local).unwrap());
    test.db.queue_pending_delete(&local).unwrap();
    let winner = test.backend.upload(ORIGINAL, EDIT.to_vec()).unwrap();
    assert_eq!(
        crate::recover_pending_deletes(&test.db, &test.backend).unwrap(),
        0
    );
    assert_eq!(test.backend.download(&winner.remote_id).unwrap(), EDIT);
    assert_eq!(test.db.pending_deletes().unwrap().len(), 1);
    assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
}

fn edit_claimed_cache(cache: &Path) {
    // Windows byte-range locks prevent writing through the second handle.
    // Reuse the same cache name for a newer file while the old handle lives.
    // On Unix exercise the in-place edit that FUSE applications can make.
    #[cfg(windows)]
    std::fs::rename(cache, cache.with_extension("previous")).unwrap();
    std::fs::write(cache, vec![b'X'; EDIT.len()]).unwrap();
}

fn conflict_ack_after_edit(bound: bool, replace: bool) {
    let name = format!("conflict-ack-{bound}-{replace}");
    let test = if bound {
        Test::new(&name)
    } else {
        let test = Test::unbound(&name);
        test.backend
            .upload(ORIGINAL, b"other device".to_vec())
            .unwrap();
        test
    };
    test.db.mark_state(LOCAL, FileState::Conflict).unwrap();
    let db = Database::new(test.db.path());
    let cache = if replace {
        test.root.join("replacement")
    } else {
        test.cache.clone()
    };
    let newer = cache.clone();
    *test.backend.on_ack.lock().unwrap() = Some(Box::new(move |_| {
        if replace {
            std::fs::write(&newer, vec![b'X'; EDIT.len()]).unwrap();
            db.create_local_file("local-upload-source", "/temp", &newer)
                .unwrap();
            db.mark_dirty_with_size("local-upload-source", EDIT.len() as u64)
                .unwrap();
            db.replace_file_locally("local-upload-source", LOCAL, ORIGINAL)
                .unwrap();
        } else {
            let old = db.get_by_remote_id(LOCAL).unwrap().unwrap();
            assert!(db.begin_cached_write(&old).unwrap());
            edit_claimed_cache(&newer);
            db.mark_dirty_with_size(LOCAL, EDIT.len() as u64).unwrap();
        }
    }));
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 1);
    let copy = test.conflict();
    assert_eq!(
        test.backend
            .download(copy.cloud_remote_id.as_deref().unwrap())
            .unwrap(),
        EDIT
    );
    if bound {
        test.db.prune_cache(0).unwrap();
    } else {
        // Explicitly deleting the conflict copy must not unlink the original.
        test.db.queue_pending_delete(&copy).unwrap();
        assert_eq!(
            crate::recover_pending_deletes(&test.db, &test.backend).unwrap(),
            1
        );
    }
    let reopened = Database::new(test.db.path());
    let current = reopened.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert_eq!(current.state, FileState::Dirty);
    assert_eq!(current.cache_path.as_ref(), Some(&cache));
    assert_eq!(std::fs::read(&cache).unwrap(), vec![b'X'; EDIT.len()]);
    assert_ne!(copy.cache_path.as_ref(), Some(&cache));
    assert!(reopened.begin_upload(&current).unwrap());
}

#[test]
fn late_conflict_ack_preserves_reopened_original_during_prune() {
    conflict_ack_after_edit(true, false);
}
#[test]
fn late_conflict_ack_preserves_atomic_replacement() {
    conflict_ack_after_edit(true, true);
}
#[test]
fn late_conflict_ack_never_gives_deletion_the_new_edits_cache() {
    conflict_ack_after_edit(false, false);
}

fn edit_after_intent_before_provider_read(conflict: bool) {
    use sha2::{Digest, Sha256};
    let test = Test::unbound("intent-source");
    if conflict {
        test.backend
            .upload(ORIGINAL, b"independent".to_vec())
            .unwrap();
    }
    let db = Database::new(test.db.path());
    let cache = test.cache.clone();
    *test.backend.on_copy.lock().unwrap() = Some(Box::new(move || {
        let claimed = db.get_by_remote_id(LOCAL).unwrap().unwrap();
        assert!(db.begin_cached_write(&claimed).unwrap());
        edit_claimed_cache(&cache);
        db.mark_dirty_with_size(LOCAL, EDIT.len() as u64).unwrap();
    }));
    let local = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    assert!(
        !crate::recover_dirty_record(&test.db, &test.backend, local, &mut |_, _| anyhow::bail!(
            "lost create receipt"
        ))
        .unwrap()
    );
    let uploaded = test
        .backend
        .list_all()
        .unwrap()
        .into_iter()
        .find(|entry| {
            if conflict {
                entry.name.contains("TwoDrive conflict")
            } else {
                entry.path == ORIGINAL
            }
        })
        .unwrap();
    let sent = test.backend.download(&uploaded.remote_id).unwrap();
    let digest: String = rusqlite::Connection::open(test.db.path())
        .unwrap()
        .query_row(
            "SELECT upload_create_sha256 FROM files WHERE remote_id=?1",
            [LOCAL],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(digest, format!("{:x}", Sha256::digest(&sent)));
    assert_eq!(sent, EDIT);
    let pending = Database::new(test.db.path())
        .get_by_remote_id(LOCAL)
        .unwrap()
        .unwrap();
    assert_eq!(pending.state, FileState::Dirty);
    assert_eq!(
        std::fs::read(pending.cache_path.unwrap()).unwrap(),
        vec![b'X'; EDIT.len()]
    );
    let snapshot = test.backend.last_source.lock().unwrap().clone().unwrap();
    assert_ne!(snapshot, test.cache);
    assert!(!snapshot.exists());
}

#[test]
fn create_intent_matches_sent_bytes_across_edit_and_lost_receipt() {
    edit_after_intent_before_provider_read(false);
}

#[test]
fn conflict_intent_matches_sent_bytes_across_edit_and_lost_receipt() {
    edit_after_intent_before_provider_read(true);
}

#[test]
fn create_intent_removes_private_snapshot_on_success_and_failure() {
    for failed in [false, true] {
        let mut test = Test::unbound("intent-cleanup");
        test.backend.fail_copy = failed;
        assert_eq!(
            recover_dirty_uploads(&test.db, &test.backend).unwrap(),
            usize::from(!failed)
        );
        let snapshot = test.backend.last_source.lock().unwrap().clone().unwrap();
        assert_ne!(snapshot, test.cache);
        assert!(!snapshot.exists());
        assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
    }
}

#[test]
fn persisted_create_intent_does_not_authorize_deleting_identical_content() {
    use sha2::{Digest, Sha256};
    let mut test = Test::unbound("independent-after-intent");
    // The first request fails before the provider commits anything.
    test.backend.fail_copy = true;
    assert_eq!(recover_dirty_uploads(&test.db, &test.backend).unwrap(), 0);
    let digest = format!("{:x}", Sha256::digest(EDIT));
    assert!(
        test.backend
            .get_metadata_by_path(ORIGINAL)
            .unwrap()
            .is_none()
    );
    test.backend.fail_copy = false;
    let other = test.backend.upload(ORIGINAL, EDIT.to_vec()).unwrap();
    let local = test.db.get_by_remote_id(LOCAL).unwrap().unwrap();
    test.db.queue_pending_delete(&local).unwrap();
    let db = Database::new(test.db.path());
    db.init().unwrap();
    assert!(
        db.has_create_intent(LOCAL, ORIGINAL, &test.cache, &digest, true)
            .unwrap()
    );
    for _ in 0..2 {
        db.retry_pending_deletes().unwrap();
        let drained = crate::recover_pending_deletes(&db, &test.backend).unwrap();
        assert_eq!(test.backend.download(&other.remote_id).unwrap(), EDIT);
        assert_eq!(drained, 0);
        let pending = db.pending_delete_for_local_id(LOCAL).unwrap().unwrap();
        assert_eq!(pending.cloud_remote_id, None);
        assert_eq!(std::fs::read(&test.cache).unwrap(), EDIT);
    }
}

#[test]
fn cancelled_delta_stops_after_one_deferred_lookup_and_keeps_the_cursor() {
    for fail in [false, true] {
        let mut test = Test::new("cancel-deferred");
        test.backend.delete_notice = false;
        test.backend.fail_metadata = fail;
        let db = &test.db;
        db.set_delta_link("previous").unwrap();
        let other = test.root.join("other");
        std::fs::write(&other, EDIT).unwrap();
        db.create_local_file("local-upload-other", "/other", &other)
            .unwrap();
        db.bind_cloud_identity("local-upload-other", "another", "v1")
            .unwrap();
        db.mark_dirty_with_size("local-upload-other", EDIT.len() as u64)
            .unwrap();
        for (key, path) in [(LOCAL, &test.cache), ("local-upload-other", &other)] {
            db.apply_delta_deletion(&db.get_by_remote_id(key).unwrap().unwrap())
                .unwrap();
            db.mark_cached(key, path).unwrap();
        }
        assert_eq!(db.settled_delta_deletions().unwrap().len(), 2);
        let calls = &test.backend.metadata_requests;
        let result = crate::metadata::sync_delta_checked(db, &test.backend, &mut || {
            anyhow::ensure!(calls.load(Ordering::SeqCst) == 0, "delta_cancelled");
            Ok(())
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.unwrap_err().to_string(), "delta_cancelled");
        let reopened = Database::new(db.path());
        assert_eq!(reopened.delta_link().unwrap().as_deref(), Some("previous"));
        assert_eq!(reopened.settled_delta_deletions().unwrap().len(), 2);
        assert!(reopened.get_by_path("/Documents").unwrap().is_none());
    }
}
