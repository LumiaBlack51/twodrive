use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use super::*;

#[test]
fn graph_login_defaults_and_legacy_configs_use_shared_app() {
    let default = Config::default();
    assert_eq!(default.graph.client_id, DEFAULT_GRAPH_CLIENT_ID);
    default.validate_graph_login().unwrap();
    for input in [
        "",
        "[graph]",
        "[graph]\nclient_id = \"\"",
        "[graph]\nclient_id = \"PASTE_AZURE_APP_CLIENT_ID_HERE\"",
        "[graph]\nclient_id = \"YOUR_AZURE_APP_CLIENT_ID\"",
    ] {
        let config: Config = toml::from_str(input).unwrap();
        assert_eq!(config.graph.client_id, DEFAULT_GRAPH_CLIENT_ID);
        config.validate_graph_login().unwrap();
    }
}

#[test]
fn graph_custom_registration_survives_config_round_trip() {
    let config: Config = toml::from_str(
        r#"
            [graph]
            client_id = "11111111-2222-3333-4444-555555555555"
            tenant = "organizations"
            redirect_uri = "http://localhost:54321"
            scopes = ["Files.ReadWrite"]
        "#,
    )
    .unwrap();
    let loaded: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(
        loaded.graph.client_id,
        "11111111-2222-3333-4444-555555555555"
    );
    assert_eq!(loaded.graph.tenant, "organizations");
    assert_eq!(loaded.graph.redirect_uri, "http://localhost:54321");
    assert_eq!(loaded.graph.scopes, ["Files.ReadWrite"]);
}

struct TestDatabase {
    db: Database,
    root: PathBuf,
}

impl TestDatabase {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "twodrive-core-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = Database::new(root.join("test.sqlite3"));
        db.init().unwrap();
        Self { db, root }
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn add_dir(db: &Database, id: &str, path: &str) {
    db.upsert_metadata(&MetadataEntry::new_dir(id, path, 1, "etag"))
        .unwrap();
}

fn add_file(db: &Database, id: &str, path: &str) {
    db.upsert_metadata(&MetadataEntry::new_file(id, path, 4, 1, "etag"))
        .unwrap();
}

#[test]
fn missing_conflict_copy_rejection_keeps_the_original_generation_and_claim() {
    let test = TestDatabase::new("missing-conflict-rollback");
    add_file(&test.db, "old", "/edit.txt");
    let cache = test.root.join("edit");
    fs::write(&cache, b"edit").unwrap();
    test.db.mark_cached("old", &cache).unwrap();
    test.db.mark_state("old", FileState::Conflict).unwrap();
    let original = test.db.get_by_remote_id("old").unwrap().unwrap();
    let copy = MetadataEntry::new_file("copy", "/recovered.txt", 4, 2, "etag-copy");
    assert!(
        test.db
            .begin_conflict_upload(&original, &copy.path, &cache)
            .unwrap()
    );
    let conn = Connection::open(test.db.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_recovery_copy BEFORE INSERT ON files
        WHEN NEW.remote_id = 'copy' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(
        test.db
            .complete_missing_conflict_upload(&original, &copy, &cache)
            .is_err()
    );
    assert!(test.db.get_by_remote_id("copy").unwrap().is_none());
    let kept = test.db.get_by_remote_id("old").unwrap().unwrap();
    assert_eq!(kept.state, FileState::Conflict);
    assert_eq!(kept.cache_path.as_deref(), Some(cache.as_path()));
    let claim: String = conn
        .query_row(
            "SELECT upload_path FROM files WHERE remote_id = 'old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claim, copy.path);
    assert_eq!(fs::read(&cache).unwrap(), b"edit");
    conn.execute_batch("DROP TRIGGER reject_recovery_copy;")
        .unwrap();
    assert!(
        test.db
            .complete_missing_conflict_upload(&original, &copy, &cache)
            .unwrap()
    );
    assert!(test.db.get_by_remote_id("old").unwrap().is_none());
    assert_eq!(
        test.db.get_by_remote_id("copy").unwrap().unwrap().state,
        FileState::Cached
    );
}

#[test]
fn atomic_save_into_a_renamed_file_keeps_the_pending_cloud_move() {
    let test = TestDatabase::new("replace-renamed-target");
    add_file(&test.db, "target", "/old.txt");
    test.db
        .move_subtree_and_queue("target", "/final.txt")
        .unwrap();
    let cache = test.root.join("new-edit");
    fs::write(&cache, b"latest saved bytes").unwrap();
    test.db
        .create_local_file("local-upload-temp", "/.save-temp", &cache)
        .unwrap();
    test.db
        .mark_dirty_with_size("local-upload-temp", 18)
        .unwrap();
    let replaced = test
        .db
        .replace_file_locally("local-upload-temp", "target", "/final.txt")
        .unwrap();
    assert_eq!(replaced.cloud_remote_id.as_deref(), Some("target"));
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    let pending = reopened
        .pending_metadata_operation("target")
        .unwrap()
        .expect("saving a renamed file must not cancel its cloud move");
    assert_eq!(pending.kind, PendingMetadataKind::Move);
    assert_eq!(pending.path, "/final.txt");
    assert_eq!(
        fs::read(replaced.cache_path.unwrap()).unwrap(),
        b"latest saved bytes"
    );
}

#[test]
fn retired_remote_versions_wait_for_references_and_file_locks_across_restart() {
    check_retired_version(|db| {
        db.upsert_metadata(&MetadataEntry::new_file("cloud", "/file", 5, 2, "new-etag"))
            .unwrap();
    });
}

#[test]
fn retired_cache_follows_replacement_even_with_unchanged_size_and_etag() {
    check_retired_version(|db| {
        add_file(db, "new-id", "/file");
        assert!(db.get_by_remote_id("cloud").unwrap().is_none());
    });
}

#[test]
fn retired_cache_follows_delta_deletion_before_recreation() {
    check_retired_version(|db| {
        let record = db.get_by_path("/file").unwrap().unwrap();
        db.apply_delta_deletion(&record).unwrap();
        assert!(db.get_by_path("/file").unwrap().is_none());
        add_file(db, "new-id", "/file");
    });
}

#[test]
fn retired_cache_skips_suspect_bytes_and_protects_same_path_uploads() {
    let test = TestDatabase::new("suspect-cache");
    let cache = test.root.join("suspect");
    fs::write(&cache, b"unexpected size").unwrap();
    add_file(&test.db, "first", "/file");
    test.db.mark_cached("first", &cache).unwrap();
    add_file(&test.db, "second", "/file");
    assert_eq!(test.db.prune_retired_cache(&test.root).unwrap(), 0);
    assert!(cache.exists());
    fs::write(&cache, b"held").unwrap();
    test.db.mark_cached("second", &cache).unwrap();
    let conn = Connection::open(test.db.path()).unwrap();
    conn.execute(
        "UPDATE files SET upload_path=path, upload_cache_path=cache_path",
        [],
    )
    .unwrap();
    add_file(&test.db, "third", "/file");
    assert!(test.db.get_by_remote_id("second").unwrap().is_some());
    assert_eq!(test.db.prune_retired_cache(&test.root).unwrap(), 0);
    assert_eq!(fs::read(&cache).unwrap(), b"held");
}

#[test]
fn retired_cache_insert_failure_rolls_back_removal() {
    let test = TestDatabase::new("retirement-rollback");
    let cache = test.root.join("old");
    fs::write(&cache, b"old!").unwrap();
    add_file(&test.db, "cloud", "/file");
    test.db.mark_cached("cloud", &cache).unwrap();
    let conn = Connection::open(test.db.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER deny_retirement BEFORE INSERT ON retired_cache
        BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )
    .unwrap();
    let record = test.db.get_by_path("/file").unwrap().unwrap();
    assert!(test.db.apply_delta_deletion(&record).is_err());
    assert!(
        test.db
            .upsert_metadata(&MetadataEntry::new_file("new", "/file", 4, 2, "new"))
            .is_err()
    );
    assert_eq!(
        test.db.get_by_path("/file").unwrap().unwrap().cache_path,
        Some(cache)
    );
}

fn check_retired_version(detach: impl FnOnce(&Database)) {
    let test = TestDatabase::new("retired-cache");
    let cache_dir = test.root.join("cache");
    fs::create_dir(&cache_dir).unwrap();
    let old = cache_dir.join("old-version");
    let unknown = cache_dir.join("untracked-recovery");
    fs::write(&old, b"old!").unwrap();
    fs::write(&unknown, b"untracked user content").unwrap();
    add_file(&test.db, "cloud", "/file");
    test.db.mark_cached("cloud", &old).unwrap();
    let guard = fs::File::open(&old).unwrap();
    guard.lock_shared().unwrap();
    detach(&test.db);
    assert!(
        test.db
            .get_by_path("/file")
            .unwrap()
            .unwrap()
            .cache_path
            .is_none()
    );
    let restarted = Database::new(test.db.path());
    restarted.init().unwrap();
    assert_eq!(restarted.prune_retired_cache(&cache_dir).unwrap(), 0);
    drop(guard);
    let conn = Connection::open(test.db.path()).unwrap();
    conn.execute(
        "UPDATE files SET upload_cache_path=?1 WHERE path='/file'",
        [&old.to_string_lossy()],
    )
    .unwrap();
    assert_eq!(restarted.prune_retired_cache(&cache_dir).unwrap(), 0);
    conn.execute("UPDATE files SET upload_cache_path=NULL", [])
        .unwrap();
    conn.execute("INSERT INTO pending_deletes(remote_id,path,cache_path,queued_unix) VALUES ('pending','/pending',?1,1)", [&old.to_string_lossy()]).unwrap();
    assert_eq!(restarted.prune_retired_cache(&cache_dir).unwrap(), 0);
    conn.execute("DELETE FROM pending_deletes", []).unwrap();
    assert_eq!(restarted.prune_retired_cache(&cache_dir).unwrap(), 1);
    assert!(!old.exists());
    assert_eq!(fs::read(&unknown).unwrap(), b"untracked user content");
    assert_eq!(restarted.prune_retired_cache(&cache_dir).unwrap(), 0);
}

#[test]
fn retired_cache_cannot_remove_a_reused_current_generation_or_outside_file() {
    let test = TestDatabase::new("retired-cache-reuse");
    let cache_dir = test.root.join("cache");
    fs::create_dir(&cache_dir).unwrap();
    let cache = cache_dir.join("cache");
    let outside = test.root.join("outside");
    fs::write(&cache, b"data").unwrap();
    fs::write(&outside, b"private").unwrap();
    add_file(&test.db, "current", "/current");
    test.db.mark_cached("current", &cache).unwrap();
    let conn = Connection::open(test.db.path()).unwrap();
    for path in [&cache, &outside] {
        conn.execute(
            "INSERT INTO retired_cache(cache_path) VALUES (?1)",
            [path.to_string_lossy()],
        )
        .unwrap();
    }
    assert_eq!(test.db.prune_retired_cache(&cache_dir).unwrap(), 0);
    assert_eq!(fs::read(&cache).unwrap(), b"data");
    assert_eq!(fs::read(&outside).unwrap(), b"private");
}

#[test]
fn deletion_claim_reads_latest_cloud_binding_and_migrates_idempotently() {
    let test = TestDatabase::new("delete-cloud-binding");
    let cache = test.root.join("cache");
    fs::write(&cache, b"saved").unwrap();
    test.db
        .create_local_file("local-upload-saved", "/saved", &cache)
        .unwrap();
    test.db
        .mark_dirty_with_size("local-upload-saved", 5)
        .unwrap();
    let stale = test.db.get_by_path("/saved").unwrap().unwrap();
    assert!(test.db.begin_upload(&stale).unwrap());
    let uploaded = MetadataEntry::new_file("cloud-saved", "/saved", 5, 1, "etag-saved");
    test.db
        .commit_uploaded("local-upload-saved", "/saved", &uploaded, &cache)
        .unwrap();
    let delete = test.db.queue_pending_delete(&stale).unwrap();
    assert_eq!(delete.remote_id, "local-upload-saved");
    assert_eq!(delete.cloud_remote_id.as_deref(), Some("cloud-saved"));
    assert!(delete.upload_path.is_none());
    // Old schema entries remain readable, including inserts from compatible code.
    Connection::open(test.db.path()).unwrap().execute(
        "INSERT INTO pending_deletes(remote_id, path, queued_unix) VALUES ('legacy-cloud', '/legacy', 1)", [],).unwrap();
    for _ in 0..2 {
        test.db.init().unwrap();
        let deletes = test.db.pending_deletes().unwrap();
        assert_eq!(deletes.len(), 2);
        assert_eq!(
            deletes
                .iter()
                .find(|delete| delete.remote_id == "legacy-cloud")
                .unwrap()
                .cloud_remote_id
                .as_deref(),
            Some("legacy-cloud")
        );
        assert_eq!(
            deletes
                .iter()
                .find(|delete| delete.remote_id == "local-upload-saved")
                .unwrap()
                .cloud_remote_id
                .as_deref(),
            Some("cloud-saved")
        );
    }
}

#[test]
fn late_deleted_upload_acknowledgement_preserves_recreated_file_and_cloud_path_barrier() {
    let test = TestDatabase::new("late-delete-ack");
    let cache = test.root.join("old.cache");
    fs::write(&cache, b"old").unwrap();
    test.db
        .create_local_file("local-upload-old", "/old", &cache)
        .unwrap();
    test.db.mark_dirty_with_size("local-upload-old", 3).unwrap();
    let old = test.db.get_by_path("/old").unwrap().unwrap();
    assert!(test.db.begin_upload(&old).unwrap());
    // The claimed request still targets /old even though the local name changed.
    test.db
        .move_subtree_and_queue("local-upload-old", "/renamed")
        .unwrap();
    let renamed = test.db.get_by_path("/renamed").unwrap().unwrap();
    let delete = test.db.queue_pending_delete(&renamed).unwrap();
    assert_eq!(delete.upload_path.as_deref(), Some("/old"));
    let new_cache = test.root.join("new.cache");
    fs::write(&new_cache, b"new").unwrap();
    test.db
        .create_local_file("local-upload-new", "/old", &new_cache)
        .unwrap();
    test.db.mark_dirty_with_size("local-upload-new", 3).unwrap();
    let new = test.db.get_by_path("/old").unwrap().unwrap();
    assert!(!test.db.begin_upload(&new).unwrap());
    let uploaded = MetadataEntry::new_file("cloud-old", "/old", 3, 1, "etag-old");
    assert!(
        test.db
            .complete_deleted_upload("local-upload-old", &uploaded)
            .unwrap()
    );
    test.db.init().unwrap();
    test.db.upsert_metadata_batch(&[uploaded]).unwrap();
    assert_eq!(
        test.db
            .get_by_path("/old")
            .unwrap()
            .unwrap()
            .metadata
            .remote_id,
        "local-upload-new"
    );
    assert!(test.db.get_by_path("/renamed").unwrap().is_none());
    assert!(!test.db.begin_upload(&new).unwrap());
    let pending = test.db.pending_deletes().unwrap();
    assert_eq!(pending[0].cloud_remote_id.as_deref(), Some("cloud-old"));
    assert_eq!(pending[0].uploaded_path.as_deref(), Some("/old"));
    test.db.remove_pending_delete(&delete.remote_id).unwrap();
    assert!(test.db.begin_upload(&new).unwrap());
}

#[test]
fn local_create_is_atomic_and_can_reuse_a_pending_delete_path() {
    let test = TestDatabase::new("local-create");
    add_file(&test.db, "old-cloud", "/file");
    let old = test.db.get_by_path("/file").unwrap().unwrap();
    test.db.queue_pending_delete(&old).unwrap();
    let cache = test.root.join("new-cache");
    fs::write(&cache, b"").unwrap();
    let record = test
        .db
        .create_local_file("local-upload-new", "/file", &cache)
        .unwrap();
    assert_eq!(record.state, FileState::Writing);
    assert_eq!(record.cache_path, Some(cache.clone()));
    assert!(record.cloud_remote_id.is_none());
    assert!(
        test.db
            .create_local_file("local-upload-collision", "/file", &cache)
            .is_err()
    );
    assert!(
        test.db
            .get_by_remote_id("local-upload-collision")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        test.db
            .get_by_path("/file")
            .unwrap()
            .unwrap()
            .metadata
            .remote_id,
        "local-upload-new"
    );
    assert_eq!(test.db.pending_deletes().unwrap().len(), 1);
}

#[test]
fn release_invalidates_downloads_and_wins_the_completion_race() {
    let test = TestDatabase::new("download-cancellation");
    add_dir(&test.db, "dir", "/folder");
    add_file(&test.db, "file", "/folder/file");
    add_file(&test.db, "sibling", "/folder-other");
    let generation = test.db.download_generation("file").unwrap();
    assert!(test.db.begin_hydration("file", generation).unwrap());
    let tmp = test.root.join("download.tmp");
    let cache = test.root.join("download");
    fs::write(&tmp, b"done").unwrap();
    assert_eq!(test.db.release_path("/folder").unwrap(), 1);
    assert_eq!(test.db.download_generation("sibling").unwrap(), 0);
    assert!(
        !test
            .db
            .finish_hydration("file", generation, &tmp, &cache)
            .unwrap()
    );
    assert!(!cache.exists());
    let reopened = Database::new(test.db.path());
    reopened.init().unwrap();
    assert!(!reopened.begin_hydration("file", generation).unwrap());
    assert_eq!(
        reopened.get_by_remote_id("file").unwrap().unwrap().state,
        FileState::OnlineOnly
    );
    let next = reopened.download_generation("file").unwrap();
    assert!(reopened.begin_hydration("file", next).unwrap());
    assert!(
        reopened
            .finish_hydration("file", next, &tmp, &cache)
            .unwrap()
    );
    assert_eq!(fs::read(cache).unwrap(), b"done");
}

#[test]
fn deferred_release_survives_restart_and_waits_for_latest_upload() {
    let test = TestDatabase::new("deferred-release");
    let id = "local-upload-deferred";
    let cache = test.root.join("content");
    fs::write(&cache, b"latest local contents").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(id, "/paper.pdf", 21, 1, ""))
        .unwrap();
    test.db.mark_cached(id, &cache).unwrap();
    for state in [
        FileState::Writing,
        FileState::Dirty,
        FileState::Uploading,
        FileState::Error,
        FileState::Conflict,
    ] {
        test.db.mark_state(id, state).unwrap();
        assert_eq!(test.db.release_path("/paper.pdf").unwrap(), 0);
        assert!(cache.exists());
    }
    let restarted = Database::new(test.db.path());
    restarted.init().unwrap();
    assert_eq!(restarted.pending_release_count("/").unwrap(), 1);
    restarted.mark_state(id, FileState::Uploading).unwrap();
    restarted
        .commit_uploaded(
            id,
            "/paper.pdf",
            &MetadataEntry::new_file("cloud-paper", "/paper.pdf", 21, 2, "etag"),
            &cache,
        )
        .unwrap();
    assert_eq!(restarted.finish_pending_releases().unwrap(), 1);
    assert!(!cache.exists());
    let record = restarted.get_by_remote_id(id).unwrap().unwrap();
    assert_eq!(record.state, FileState::OnlineOnly);
    assert_eq!(record.cloud_remote_id.as_deref(), Some("cloud-paper"));
    assert_eq!(restarted.pending_release_count("/").unwrap(), 0);
}

#[test]
fn renaming_failed_local_upload_requeues_without_losing_release_request() {
    let test = TestDatabase::new("rename-failed-release");
    let id = "local-upload-invalid";
    let cache = test.root.join("content");
    fs::write(&cache, b"safe").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(id, "/bad:name", 4, 1, ""))
        .unwrap();
    test.db.mark_cached(id, &cache).unwrap();
    test.db.mark_state(id, FileState::Error).unwrap();
    test.db.release_path("/bad:name").unwrap();
    test.db.move_subtree_and_queue(id, "/good-name").unwrap();
    assert_eq!(
        test.db.get_by_path("/good-name").unwrap().unwrap().state,
        FileState::Dirty
    );
    assert_eq!(test.db.pending_release_count("/good-name").unwrap(), 1);
    assert!(cache.exists());
}

#[test]
fn release_rechecks_state_and_preserves_open_or_pinned_cache() {
    let test = TestDatabase::new("release-locks");
    let cache = test.root.join("content");
    fs::write(&cache, b"safe").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file("cloud", "/file", 4, 1, "etag"))
        .unwrap();
    test.db.mark_cached("cloud", &cache).unwrap();
    let stale = test.db.get_by_path("/file").unwrap().unwrap();
    test.db.mark_state("cloud", FileState::Dirty).unwrap();
    assert!(!test.db.release_record(&stale).unwrap());
    test.db.mark_cached("cloud", &cache).unwrap();
    let reader = fs::File::open(&cache).unwrap();
    reader.lock_shared().unwrap();
    test.db.set_explicit_pin("cloud", true).unwrap();
    assert_eq!(test.db.release_path("/file").unwrap(), 0);
    assert_eq!(test.db.pending_release_count("/file").unwrap(), 1);
    test.db.set_explicit_pin("cloud", true).unwrap();
    assert_eq!(test.db.pending_release_count("/file").unwrap(), 0);
    drop(reader);
    assert_eq!(test.db.finish_pending_releases().unwrap(), 0);
    assert!(cache.exists());
    test.db.set_explicit_pin("cloud", false).unwrap();
    assert_eq!(test.db.release_path("/file").unwrap(), 1);
}

#[test]
fn explicit_release_overrides_pin_but_prune_preserves_it() {
    let test = TestDatabase::new("release-pinned");
    add_dir(&test.db, "parent", "/folder");
    add_file(&test.db, "file", "/folder/file");
    add_file(&test.db, "sibling", "/folder/sibling");
    let cache = test.root.join("content");
    fs::write(&cache, b"safe").unwrap();
    test.db.mark_cached("file", &cache).unwrap();
    test.db.set_explicit_pin("parent", true).unwrap();
    test.db.set_explicit_pin("file", true).unwrap();
    assert_eq!(test.db.prune_cache(-1).unwrap(), 0);
    assert!(cache.exists());
    assert_eq!(test.db.release_path("/folder/file").unwrap(), 1);
    test.db.recompute_pin_inheritance().unwrap();
    let released = test.db.get_by_path("/folder/file").unwrap().unwrap();
    assert!(!released.effective_pinned());
    assert!(released.pin_inheritance_blocked);
    assert_eq!(released.state, FileState::OnlineOnly);
    assert!(!cache.exists());
    assert!(
        test.db
            .get_by_path("/folder")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    assert!(
        test.db
            .get_by_path("/folder/sibling")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    test.db.set_explicit_pin("file", true).unwrap();
    assert!(
        test.db
            .get_by_path("/folder/file")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
}

#[cfg(unix)]
#[test]
fn pin_refresh_through_database_symlink_sees_the_original_owner() {
    let test = TestDatabase::new("aliased-hydration");
    add_file(&test.db, "active", "/active");
    let alias = test.root.join("linked.sqlite3");
    std::os::unix::fs::symlink(test.db.path(), &alias).unwrap();
    let secondary = Database::new(alias);
    let _owner = test.db.lock_hydration("active").unwrap();
    assert!(
        test.db
            .begin_hydration("active", test.db.download_generation("active").unwrap())
            .unwrap()
    );
    secondary.recompute_pin_inheritance().unwrap();
    assert_eq!(
        secondary.get_by_path("/active").unwrap().unwrap().state,
        FileState::Hydrating
    );
}

#[test]
fn pin_refresh_clears_abandoned_hydration_without_affecting_another_item() {
    let test = TestDatabase::new("abandoned-hydration");
    add_file(&test.db, "active", "/active");
    add_file(&test.db, "abandoned", "/abandoned");
    let owner = test.db.lock_hydration("active").unwrap();
    for id in ["active", "abandoned"] {
        let generation = test.db.download_generation(id).unwrap();
        assert!(test.db.begin_hydration(id, generation).unwrap());
    }
    test.db.recompute_pin_inheritance().unwrap();
    assert_eq!(
        test.db.get_by_path("/active").unwrap().unwrap().state,
        FileState::Hydrating
    );
    assert_eq!(
        test.db.get_by_path("/abandoned").unwrap().unwrap().state,
        FileState::OnlineOnly
    );
    drop(owner);
    test.db.recompute_pin_inheritance().unwrap();
    assert_eq!(
        test.db.get_by_path("/active").unwrap().unwrap().state,
        FileState::OnlineOnly
    );
}

#[test]
fn folder_release_cancels_nested_pins_and_downloads_but_keeps_dirty_data() {
    let test = TestDatabase::new("release-pinned-folder");
    add_dir(&test.db, "parent", "/folder");
    add_dir(&test.db, "nested", "/folder/nested");
    add_file(&test.db, "file", "/folder/nested/file");
    add_file(&test.db, "dirty", "/folder/dirty");
    add_file(&test.db, "outside", "/folder-other");
    test.db.set_explicit_pin("parent", true).unwrap();
    test.db.set_explicit_pin("nested", true).unwrap();
    test.db.set_explicit_pin("outside", true).unwrap();
    let generation = test.db.download_generation("file").unwrap();
    assert!(test.db.begin_hydration("file", generation).unwrap());
    let cache = test.root.join("dirty");
    fs::write(&cache, b"save").unwrap();
    test.db.mark_cached("dirty", &cache).unwrap();
    test.db.mark_state("dirty", FileState::Dirty).unwrap();
    assert_eq!(test.db.release_path("/folder").unwrap(), 1);
    test.db.recompute_pin_inheritance().unwrap();
    for path in [
        "/folder",
        "/folder/nested",
        "/folder/nested/file",
        "/folder/dirty",
    ] {
        assert!(
            !test
                .db
                .get_by_path(path)
                .unwrap()
                .unwrap()
                .effective_pinned()
        );
    }
    assert!(!test.db.begin_hydration("file", generation).unwrap());
    assert_eq!(test.db.pending_release_count("/folder").unwrap(), 1);
    assert_eq!(test.db.finish_pending_releases().unwrap(), 0);
    assert_eq!(fs::read(&cache).unwrap(), b"save");
    assert!(
        test.db
            .get_by_path("/folder-other")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    test.db.mark_cached("dirty", &cache).unwrap();
    assert_eq!(test.db.finish_pending_releases().unwrap(), 1);
    assert!(!cache.exists());
}

#[test]
fn normalizes_cloud_paths() {
    assert_eq!(normalize_cloud_path(""), "/");
    assert_eq!(normalize_cloud_path("/"), "/");
    assert_eq!(normalize_cloud_path("Documents/a.txt"), "/Documents/a.txt");
    assert_eq!(join_cloud_path("/Documents", "a.txt"), "/Documents/a.txt");
}

#[test]
fn locally_added_items_inherit_an_explicitly_pinned_ancestor() {
    let test = TestDatabase::new("new-inherits");
    add_dir(&test.db, "courses", "/Courses");
    test.db.set_explicit_pin("courses", true).unwrap();

    add_dir(&test.db, "week-1", "/Courses/Week 1");
    add_file(&test.db, "notes", "/Courses/Week 1/notes.txt");

    let week = test.db.get_by_remote_id("week-1").unwrap().unwrap();
    let notes = test.db.get_by_remote_id("notes").unwrap().unwrap();
    assert!(week.effective_pinned());
    assert!(notes.effective_pinned());
    assert_eq!(week.pin_origin_remote_id.as_deref(), Some("courses"));
    assert_eq!(notes.pin_origin_remote_id.as_deref(), Some("courses"));
}

#[test]
fn newly_discovered_cloud_items_stay_online_only() {
    let test = TestDatabase::new("metadata-batch");
    add_dir(&test.db, "courses", "/Courses");
    test.db.set_explicit_pin("courses", true).unwrap();
    add_file(&test.db, "local-draft", "/Courses/draft.txt");
    test.db.mark_state("local-draft", FileState::Dirty).unwrap();

    let entries = vec![
        MetadataEntry::new_dir("week-1", "/Courses/Week 1", 1, "dir-etag"),
        MetadataEntry::new_file("notes", "/Courses/Week 1/notes.txt", 4, 1, "file-etag"),
        MetadataEntry::new_file("remote-draft", "/Courses/draft.txt", 99, 2, "remote-etag"),
    ];
    test.db.upsert_metadata_batch(&entries).unwrap();

    let notes = test.db.get_by_remote_id("notes").unwrap().unwrap();
    assert!(!notes.effective_pinned());
    assert!(notes.pin_inheritance_blocked);
    assert_eq!(notes.pin_origin_remote_id, None);
    assert_eq!(notes.state, FileState::OnlineOnly);
    let draft = test.db.get_by_path("/Courses/draft.txt").unwrap().unwrap();
    assert_eq!(draft.metadata.remote_id, "local-draft");
    assert_eq!(draft.state, FileState::Dirty);

    test.db.set_explicit_pin("courses", true).unwrap();
    let notes = test.db.get_by_remote_id("notes").unwrap().unwrap();
    assert!(notes.effective_pinned());
    assert!(!notes.pin_inheritance_blocked);
    assert_eq!(notes.pin_origin_remote_id.as_deref(), Some("courses"));
}

#[test]
fn moving_a_subtree_recomputes_inherited_pin_policy() {
    let test = TestDatabase::new("move-inheritance");
    add_dir(&test.db, "pinned", "/Pinned");
    add_dir(&test.db, "other", "/Other");
    add_dir(&test.db, "project", "/Other/Project");
    add_file(&test.db, "readme", "/Other/Project/README.md");
    test.db.set_explicit_pin("pinned", true).unwrap();

    test.db.move_subtree("project", "/Pinned/Project").unwrap();
    assert!(
        test.db
            .get_by_remote_id("readme")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );

    test.db.move_subtree("project", "/Other/Project").unwrap();
    assert!(
        !test
            .db
            .get_by_remote_id("readme")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
}

#[test]
fn unpinning_inherited_file_keeps_cache_and_protected_states() {
    for state in [
        FileState::Pinned,
        FileState::LocalOnly,
        FileState::Writing,
        FileState::Dirty,
        FileState::Uploading,
        FileState::Conflict,
        FileState::Error,
    ] {
        let test = TestDatabase::new("unpin-inherited-file");
        add_dir(&test.db, "parent", "/Parent");
        add_file(&test.db, "file", "/Parent/file");
        add_file(&test.db, "sibling", "/Parent/sibling");
        let cache = test.root.join("content");
        fs::write(&cache, b"safe").unwrap();
        test.db.mark_cached("file", &cache).unwrap();
        test.db.mark_pinned("parent").unwrap();
        test.db.mark_state("file", state).unwrap();
        assert!(
            test.db
                .get_by_remote_id("file")
                .unwrap()
                .unwrap()
                .effective_pinned()
        );

        test.db.mark_unpinned("file").unwrap();
        test.db.recompute_pin_inheritance().unwrap();
        let file = test.db.get_by_remote_id("file").unwrap().unwrap();
        assert!(!file.effective_pinned());
        assert!(file.pin_inheritance_blocked);
        assert_eq!(file.cache_path.as_ref(), Some(&cache));
        assert_eq!(
            file.state,
            if state == FileState::Pinned {
                FileState::Cached
            } else {
                state
            }
        );
        assert_eq!(fs::read(&cache).unwrap(), b"safe");
        assert!(
            test.db
                .get_by_remote_id("sibling")
                .unwrap()
                .unwrap()
                .effective_pinned()
        );
        test.db.mark_pinned("file").unwrap();
        assert!(
            test.db
                .get_by_remote_id("file")
                .unwrap()
                .unwrap()
                .effective_pinned()
        );
    }
}

#[test]
fn unpinning_inherited_directory_blocks_ancestors_but_preserves_nested_pins() {
    let test = TestDatabase::new("unpin-inherited-directory");
    add_dir(&test.db, "parent", "/Parent");
    add_dir(&test.db, "selected", "/Parent/Selected");
    add_dir(&test.db, "nested", "/Parent/Selected/Nested");
    add_file(&test.db, "file", "/Parent/Selected/file");
    add_file(&test.db, "independent", "/Parent/Selected/Nested/file");
    add_file(&test.db, "sibling", "/Parent/Selected-other");
    add_dir(&test.db, "case", "/Parent/selected");
    test.db.mark_pinned("parent").unwrap();
    test.db.mark_pinned("nested").unwrap();
    test.db.mark_unpinned("selected").unwrap();

    // Future unblocked entries must not reach through the cancelled directory.
    add_file(&test.db, "new", "/Parent/Selected/new");
    test.db.recompute_pin_inheritance().unwrap();
    for id in ["selected", "file", "new"] {
        assert!(
            !test
                .db
                .get_by_remote_id(id)
                .unwrap()
                .unwrap()
                .effective_pinned(),
            "{id}"
        );
    }
    for id in ["parent", "nested", "independent", "sibling", "case"] {
        assert!(
            test.db
                .get_by_remote_id(id)
                .unwrap()
                .unwrap()
                .effective_pinned(),
            "{id}"
        );
    }
    test.db.mark_unpinned("nested").unwrap();
    assert!(
        !test
            .db
            .get_by_remote_id("independent")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    test.db.mark_pinned("parent").unwrap();
    for id in ["selected", "file", "new", "nested", "independent"] {
        assert!(
            test.db
                .get_by_remote_id(id)
                .unwrap()
                .unwrap()
                .effective_pinned(),
            "{id}"
        );
    }
}

#[test]
fn unpinning_parent_preserves_nested_explicit_pin() {
    let test = TestDatabase::new("nested-explicit");
    add_dir(&test.db, "parent", "/Parent");
    add_dir(&test.db, "nested", "/Parent/Nested");
    add_file(&test.db, "a", "/Parent/a.txt");
    add_file(&test.db, "b", "/Parent/Nested/b.txt");
    test.db.set_explicit_pin("parent", true).unwrap();
    test.db.set_explicit_pin("nested", true).unwrap();

    test.db.set_explicit_pin("parent", false).unwrap();

    assert!(
        !test
            .db
            .get_by_remote_id("a")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    let nested = test.db.get_by_remote_id("nested").unwrap().unwrap();
    let child = test.db.get_by_remote_id("b").unwrap().unwrap();
    assert!(nested.pin_explicit);
    assert!(child.effective_pinned());
    assert_eq!(child.pin_origin_remote_id.as_deref(), Some("nested"));
}

#[test]
fn remote_metadata_does_not_replace_a_dirty_local_generation() {
    let test = TestDatabase::new("dirty-generation");
    add_file(&test.db, "local-generation", "/draft.txt");
    let cache_path = test.root.join("draft.cache");
    fs::write(&cache_path, b"new local data").unwrap();
    test.db
        .mark_cached("local-generation", &cache_path)
        .unwrap();
    test.db
        .mark_state("local-generation", FileState::Dirty)
        .unwrap();

    add_file(&test.db, "remote-generation", "/draft.txt");

    let current = test.db.get_by_path("/draft.txt").unwrap().unwrap();
    assert_eq!(current.metadata.remote_id, "local-generation");
    assert_eq!(current.state, FileState::Dirty);
    assert_eq!(
        fs::read(current.cache_path.unwrap()).unwrap(),
        b"new local data"
    );
}

#[test]
fn remote_metadata_for_same_id_does_not_mutate_a_dirty_generation() {
    let test = TestDatabase::new("dirty-same-id");
    add_file(&test.db, "same-id", "/draft.txt");
    let cache_path = test.root.join("draft.cache");
    fs::write(&cache_path, b"local data").unwrap();
    test.db.mark_cached("same-id", &cache_path).unwrap();
    test.db.mark_state("same-id", FileState::Dirty).unwrap();

    test.db
        .upsert_metadata(&MetadataEntry::new_file(
            "same-id",
            "/draft.txt",
            999,
            1234,
            "remote-etag",
        ))
        .unwrap();

    let current = test.db.get_by_remote_id("same-id").unwrap().unwrap();
    assert_eq!(current.state, FileState::Dirty);
    assert_eq!(current.metadata.size, 4);
    assert_eq!(current.metadata.etag, "etag");
    assert_eq!(current.cache_path.as_deref(), Some(cache_path.as_path()));
}

#[test]
fn pending_delete_hides_item_and_blocks_delta_reappearance_until_recovered() {
    let test = TestDatabase::new("pending-delete");
    add_file(&test.db, "delete-me", "/delete-me.txt");
    let record = test.db.get_by_remote_id("delete-me").unwrap().unwrap();

    test.db.queue_pending_delete(&record).unwrap();
    assert!(test.db.get_by_path("/delete-me.txt").unwrap().is_none());
    assert_eq!(test.db.pending_deletes().unwrap().len(), 1);

    test.db
        .upsert_metadata(&MetadataEntry::new_file(
            "delete-me",
            "/delete-me.txt",
            10,
            2,
            "remote-still-there",
        ))
        .unwrap();
    assert!(test.db.get_by_path("/delete-me.txt").unwrap().is_none());
    assert_eq!(test.db.pending_deletes().unwrap().len(), 1);
}

#[test]
fn pin_ancestry_uses_exact_case_and_path_boundaries() {
    let test = TestDatabase::new("path-boundaries");
    add_dir(&test.db, "foo", "/foo");
    add_dir(&test.db, "foobar", "/foobar");
    add_dir(&test.db, "upper", "/Foo");
    add_file(&test.db, "inside", "/foo/inside.txt");
    add_file(&test.db, "sibling", "/foobar/sibling.txt");
    add_file(&test.db, "case", "/Foo/case.txt");
    test.db.set_explicit_pin("foo", true).unwrap();

    assert!(
        test.db
            .get_by_remote_id("inside")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    assert!(
        !test
            .db
            .get_by_remote_id("sibling")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
    assert!(
        !test
            .db
            .get_by_remote_id("case")
            .unwrap()
            .unwrap()
            .effective_pinned()
    );
}

#[test]
fn legacy_pinned_states_migrate_to_a_single_explicit_root() {
    let root = std::env::temp_dir().join(format!(
        "twodrive-core-migration-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let db_path = root.join("legacy.sqlite3");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        r#"
            CREATE TABLE files (
                remote_id TEXT PRIMARY KEY,
                path TEXT NOT NULL UNIQUE,
                parent_path TEXT NOT NULL,
                name TEXT NOT NULL,
                is_dir INTEGER NOT NULL,
                size INTEGER NOT NULL,
                modified_unix INTEGER NOT NULL,
                etag TEXT NOT NULL,
                state TEXT NOT NULL,
                cache_path TEXT,
                cache_accessed_unix INTEGER
            );
            INSERT INTO files VALUES
                ('root', '/Pinned', '/', 'Pinned', 1, 0, 1, 'e1', 'pinned', NULL, NULL),
                ('child', '/Pinned/a.txt', '/Pinned', 'a.txt', 0, 1, 1, 'e2', 'pinned', '/tmp/a', 1);
            "#,
    )
    .unwrap();
    drop(conn);

    let db = Database::new(&db_path);
    db.init().unwrap();
    let pinned_root = db.get_by_remote_id("root").unwrap().unwrap();
    assert_eq!(pinned_root.local_mode, None);
    assert_eq!(
        db.get_by_remote_id("child").unwrap().unwrap().local_mode,
        None
    );
    db.set_local_mode("child", 0o750).unwrap();
    db.init().unwrap();
    assert_eq!(
        db.get_by_remote_id("child").unwrap().unwrap().local_mode,
        Some(0o750)
    );
    let child = db.get_by_remote_id("child").unwrap().unwrap();
    assert!(pinned_root.pin_explicit);
    assert!(!child.pin_explicit);
    assert_eq!(child.pin_origin_remote_id.as_deref(), Some("root"));
    db.init().unwrap();

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_database_initialization_is_idempotent() {
    let root = std::env::temp_dir().join(format!(
        "twodrive-core-concurrent-init-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let db_path = root.join("concurrent.sqlite3");
    let workers = (0..8)
        .map(|_| {
            let db_path = db_path.clone();
            std::thread::spawn(move || Database::new(db_path).init())
        })
        .collect::<Vec<_>>();
    for worker in workers {
        worker.join().unwrap().unwrap();
    }
    let db = Database::new(db_path);
    db.init().unwrap();
    assert_eq!(
        db.get_state_value("pin_policy_v1_migrated").unwrap(),
        Some("1".to_string())
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_metadata_writers_wait_instead_of_failing_snapshot_upgrade() {
    let root = std::env::temp_dir().join(format!(
        "twodrive-core-concurrent-writes-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let db = Database::new(root.join("concurrent.sqlite3"));
    db.init().unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let workers = (0..8)
        .map(|worker| {
            let db = db.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || -> anyhow::Result<()> {
                barrier.wait();
                for index in 0..20 {
                    let id = format!("worker-{worker}-file-{index}");
                    let started = std::time::Instant::now();
                    db.upsert_metadata(&MetadataEntry::new_file(
                        &id,
                        format!("/{id}.txt"),
                        index,
                        index as i64,
                        format!("etag-{id}"),
                    )).map_err(|error| {
                        let sqlite_code = match error.downcast_ref::<rusqlite::Error>() {
                            Some(rusqlite::Error::SqliteFailure(code, _)) => Some(code.extended_code),
                            _ => None,
                        };
                        anyhow::anyhow!("writer={worker} item={index} elapsed={:?} sqlite_code={sqlite_code:?}: {error:#}", started.elapsed())
                    })?;
                }
                Ok(())
            })
        })
        .collect::<Vec<_>>();

    for worker in workers {
        worker.join().unwrap().unwrap();
    }
    assert_eq!(db.all_records().unwrap().len(), 160);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_metadata_write_does_not_block_another_clone() {
    let test = TestDatabase::new("metadata-admission-error");
    Connection::open(test.db.path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_metadata BEFORE INSERT ON files
             WHEN NEW.remote_id = 'rejected'
             BEGIN SELECT RAISE(ABORT, 'controlled metadata rejection'); END;",
        )
        .unwrap();
    let error = test
        .db
        .upsert_metadata(&MetadataEntry::new_file(
            "rejected",
            "/rejected",
            1,
            1,
            "e1",
        ))
        .unwrap_err();
    assert!(format!("{error:#}").contains("controlled metadata rejection"));

    let db = test.db.clone();
    let (completed, result) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let entry = MetadataEntry::new_file("accepted", "/accepted", 2, 2, "e2");
        completed.send(db.upsert_metadata_batch([&entry])).unwrap();
    });
    result
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("failed metadata write left another clone blocked")
        .unwrap();
    worker.join().unwrap();
    assert!(test.db.get_by_remote_id("rejected").unwrap().is_none());
    assert_eq!(
        test.db
            .get_by_remote_id("accepted")
            .unwrap()
            .unwrap()
            .metadata
            .size,
        2
    );
}

#[cfg(unix)]
fn office_candidates(document: &str, temp: &str, backup: &str, size: u64) -> TestDatabase {
    let test = TestDatabase::new("office-pair");
    let db = &test.db;
    let old = test.root.join("old");
    fs::File::create(&old).unwrap().set_len(size).unwrap();
    db.upsert_metadata(&MetadataEntry::new_file(
        "original", document, size, 1, "v2",
    ))
    .unwrap();
    db.mark_cached("original", &old).unwrap();

    let new = test.root.join("new");
    fs::File::create(&new).unwrap().set_len(size).unwrap();
    db.create_local_file("save", temp, &new).unwrap();
    db.mark_closed_write("save", temp, size).unwrap();
    db.move_subtree_and_queue("original", backup).unwrap();
    // Hold existing timers through the serialized disk-sync stress fixture.
    Connection::open(db.path())
        .unwrap()
        .execute(
            "UPDATE files SET upload_after=?1 WHERE upload_after IS NOT NULL",
            [i64::MAX],
        )
        .unwrap();
    test
}

#[cfg(unix)]
#[test]
fn office_rotation_rejects_unrelated_or_stale_renames() {
    for (document, temp, backup) in [
        ("/a.docx", "/~WRD0000.tmp", "/abcd1234.tmp"),
        ("/a.xlsx", "/ppt1.tmp", "/abcd1234.tmp"),
        ("/a.pptx", "/12345678", "/abcd1234.tmp"),
        ("/a.docx", "/~WRD0000.tmp", "/~WRL001.tmp"),
        ("/a.xlsx", "/1234567G", "/abcd1234.tmp"),
        ("/a.xlsx", "/other/12345678", "/abcd1234.tmp"),
        ("/a.txt", "/12345678", "/abcd1234.tmp"),
    ] {
        let test = office_candidates(document, temp, backup, 5);
        let db = &test.db;
        db.move_subtree_and_queue("save", document).unwrap();
        let old = db.get_by_path(backup).unwrap().unwrap();
        assert!(db.finish_office_backup(&old).unwrap().is_none());
        assert!(!db.upload_settling("save").unwrap());
        assert_eq!(
            db.get_by_path(document).unwrap().unwrap().cloud_remote_id,
            None
        );
        assert!(db.pending_metadata_operation("original").unwrap().is_some());
    }

    for change in ["expired", "claimed", "moved", "ambiguous"] {
        let test = office_candidates("/a.xlsx", "/FC20A003", "/B0953AC2.tmp", 5);
        let db = &test.db;
        let old = db.get_by_remote_id("original").unwrap().unwrap();
        match change {
            "expired" => {
                db.take_due_closed_uploads(i64::MAX).unwrap();
            }
            "claimed" => {
                let conn = Connection::open(db.path()).unwrap();
                conn.execute(
                    "UPDATE files SET upload_after=NULL WHERE remote_id='save'",
                    [],
                )
                .unwrap();
                assert!(
                    db.begin_upload(&db.get_by_remote_id("save").unwrap().unwrap())
                        .unwrap()
                );
            }
            "ambiguous" => {
                let another = test.root.join("another");
                fs::write(&another, b"more").unwrap();
                db.create_local_file("second", "/a.xlsx", &another).unwrap();
                db.mark_closed_write("second", "/a.xlsx", 4).unwrap();
                db.move_subtree_and_queue("second", "/12345678.tmp")
                    .unwrap();
            }
            "moved" => {
                db.move_subtree_and_queue("save", "/a.xlsx").unwrap();
                db.move_subtree_and_queue("save", "/unrelated").unwrap();
            }
            _ => unreachable!(),
        }
        db.move_subtree_and_queue("save", "/a.xlsx").unwrap();
        assert!(db.finish_office_backup(&old).unwrap().is_none(), "{change}");
        assert!(db.pending_metadata_operation("original").unwrap().is_some());
        assert_eq!(
            db.get_by_path("/a.xlsx")
                .unwrap()
                .unwrap()
                .metadata
                .remote_id,
            "save"
        );
    }
}

#[cfg(unix)]
#[test]
fn office_rotation_requires_a_complete_cache_before_retiring_the_original() {
    for (document, temp, backup, size) in [
        ("/a.DOCX", "/~wrd0000.TMP", "/~wrl0001.TMP", 5),
        ("/a.pptx", "/ppt123.tmp", "/123a456b.tmp", 10 * 1024 * 1024),
    ] {
        let test = office_candidates(document, temp, backup, size);
        let db = &test.db;
        let old = db.get_by_remote_id("original").unwrap().unwrap();
        assert!(db.upload_settling("save").unwrap());
        db.move_subtree_and_queue("save", document).unwrap();
        assert!(db.upload_settling("save").unwrap());
        assert!(
            !db.begin_upload(&db.get_by_remote_id("save").unwrap().unwrap())
                .unwrap()
        );
        let cache = test.root.join("new");
        fs::write(&cache, b"cut").unwrap();
        assert!(db.finish_office_backup(&old).is_err());
        assert!(db.pending_metadata_operation("original").unwrap().is_some());
        assert_eq!(
            db.get_by_path(document)
                .unwrap()
                .unwrap()
                .metadata
                .remote_id,
            "save"
        );
        fs::File::create(&cache).unwrap().set_len(size).unwrap();
        let (_, saved) = db.finish_office_backup(&old).unwrap().unwrap();
        assert_eq!(saved.cloud_remote_id.as_deref(), Some("original"));
        assert!(db.pending_metadata_operations().unwrap().is_empty());
    }
}

#[cfg(unix)]
#[test]
fn new_bytes_on_the_same_open_office_handle_supersede_a_failed_checkpoint() {
    let test = TestDatabase::new("open-office-retry");
    let id = "original";
    let size = 12 * 1024 * 1024;
    let cache = test.root.join("open.cache");
    fs::File::create(&cache).unwrap().set_len(size).unwrap();
    add_file(&test.db, id, "/open.pptx");
    test.db.mark_cached(id, &cache).unwrap();
    let clock = test.db.open_write_clock().unwrap();
    for since in [100, 200] {
        clock.note(id, &cache, since).unwrap();
        let writing = test.db.get_by_remote_id(id).unwrap().unwrap();
        assert!(test.db.publish_open_write(&writing, since, size).unwrap());
        let dirty = test.db.get_by_remote_id(id).unwrap().unwrap();
        assert!(test.db.begin_upload(&dirty).unwrap());
        test.db
            .finish_failed_upload(&dirty, FileState::Dirty)
            .unwrap();
        assert!(test.db.upload_settling(id).unwrap());
    }
}

#[cfg(unix)]
#[test]
fn large_office_upload_failure_backs_off_only_the_unchanged_generation() {
    let test = TestDatabase::new("large-upload-backoff");
    let id = "original";
    let size = 12 * 1024 * 1024;
    let cache = test.root.join("source.cache");
    fs::File::create(&cache).unwrap().set_len(size).unwrap();
    add_file(&test.db, id, "/large.pptx");
    test.db.mark_cached(id, &cache).unwrap();
    test.db.mark_dirty_with_size(id, size).unwrap();
    for delay in [30, 60, 120, 240, 480, 900, 900] {
        let db = Database::new(test.db.path());
        let dirty = db.get_by_remote_id(id).unwrap().unwrap();
        assert!(db.begin_upload(&dirty).unwrap());
        let start = crate::now_unix();
        db.finish_failed_upload(&dirty, FileState::Dirty).unwrap();
        assert!(!db.begin_upload(&dirty).unwrap());
        assert!(
            db.take_due_closed_uploads(start + delay - 1)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.take_due_closed_uploads(crate::now_unix() + delay)
                .unwrap(),
            vec![id]
        );
    }
    let old = test.db.get_by_remote_id(id).unwrap().unwrap();
    assert!(test.db.begin_upload(&old).unwrap());
    test.db
        .mark_closed_write(id, "/large.pptx", size + 1)
        .unwrap();
    test.db
        .finish_failed_upload(&old, FileState::Dirty)
        .unwrap();
    assert_eq!(
        test.db
            .take_due_closed_uploads(crate::now_unix() + 10)
            .unwrap(),
        vec![id]
    );
    let new = test.db.get_by_remote_id(id).unwrap().unwrap();
    assert!(test.db.begin_upload(&new).unwrap());
    test.db
        .finish_failed_upload(&new, FileState::Dirty)
        .unwrap();
    assert_eq!(
        test.db
            .take_due_closed_uploads(crate::now_unix() + 30)
            .unwrap(),
        vec![id]
    );
}

#[test]
fn self_replacement_preserves_cached_content_upload_claim_and_pending_move() {
    let test = TestDatabase::new("self-replacement");
    let id = "cloud-source";
    let cache = test.root.join("source.cache");
    fs::write(&cache, b"saved").unwrap();
    add_file(&test.db, id, "/source");
    test.db.mark_cached(id, &cache).unwrap();
    test.db.mark_dirty_with_size(id, 5).unwrap();
    test.db.set_local_mode(id, 0o750).unwrap();
    assert!(
        test.db
            .begin_upload(&test.db.get_by_remote_id(id).unwrap().unwrap())
            .unwrap()
    );
    test.db.move_subtree_and_queue(id, "/moved").unwrap();
    let before = test.db.get_by_remote_id(id).unwrap().unwrap();
    let operation = test.db.pending_metadata_operation(id).unwrap().unwrap();

    let after = test.db.replace_file_locally(id, id, "/moved").unwrap();

    assert_eq!(after.metadata.path, before.metadata.path);
    assert_eq!(after.metadata.size, before.metadata.size);
    assert_eq!(after.metadata.etag, before.metadata.etag);
    assert_eq!(after.cloud_remote_id, before.cloud_remote_id);
    assert_eq!(after.cache_path, before.cache_path);
    assert_eq!(after.state, FileState::Uploading);
    assert_eq!(after.local_mode, Some(0o750));
    let retained = test.db.pending_metadata_operation(id).unwrap().unwrap();
    assert_eq!(retained.kind, operation.kind);
    assert_eq!(retained.path, operation.path);
    assert_eq!(retained.queued_unix, operation.queued_unix);
    let claim: (String, String, String) = Connection::open(test.db.path()).unwrap().query_row(
        "SELECT upload_path, upload_target_id, upload_cache_path FROM files WHERE remote_id = ?1",
        [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(
        claim,
        (
            "/source".into(),
            id.into(),
            cache.to_string_lossy().into_owned()
        )
    );
    assert!(test.db.pending_deletes().unwrap().is_empty());
    assert_eq!(fs::read(&cache).unwrap(), b"saved");
}

#[test]
fn replacement_rejects_a_target_that_has_moved_without_changing_records() {
    let test = TestDatabase::new("replacement-moved-target");
    add_file(&test.db, "source", "/source");
    add_file(&test.db, "target", "/target");
    test.db
        .move_subtree_and_queue("target", "/elsewhere")
        .unwrap();

    assert!(
        test.db
            .replace_file_locally("source", "target", "/target")
            .is_err()
    );

    assert!(test.db.get_by_path("/source").unwrap().is_some());
    assert!(test.db.get_by_path("/elsewhere").unwrap().is_some());
    assert!(test.db.get_by_path("/target").unwrap().is_none());
    assert_eq!(
        test.db
            .pending_metadata_operation("target")
            .unwrap()
            .unwrap()
            .path,
        "/elsewhere"
    );
    assert!(test.db.pending_deletes().unwrap().is_empty());
}

#[test]
fn replacement_rolls_back_source_deletion_when_target_update_is_ignored() {
    let test = TestDatabase::new("replacement-update-ignored");
    add_file(&test.db, "source", "/source");
    let cache = test.root.join("source");
    fs::write(&cache, b"edit").unwrap();
    test.db.mark_cached("source", &cache).unwrap();
    add_file(&test.db, "target", "/target");
    test.db
        .move_subtree_and_queue("source", "/moved-source")
        .unwrap();
    Connection::open(test.db.path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER ignore_target_update BEFORE UPDATE ON files
         WHEN OLD.remote_id = 'target' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap();

    assert!(
        test.db
            .replace_file_locally("source", "target", "/target")
            .is_err()
    );

    assert!(test.db.get_by_path("/moved-source").unwrap().is_some());
    assert!(test.db.get_by_path("/target").unwrap().is_some());
    assert_eq!(
        test.db
            .pending_metadata_operation("source")
            .unwrap()
            .unwrap()
            .path,
        "/moved-source"
    );
    assert!(test.db.pending_deletes().unwrap().is_empty());
}

#[test]
fn local_permissions_survive_cloud_updates_release_and_replacement() {
    let test = TestDatabase::new("local-permissions");
    let cache = test.root.join("program.cache");
    fs::write(&cache, b"program").unwrap();
    let record = test
        .db
        .create_local_file_with_mode("local-upload-program", "/program", &cache, 0o750)
        .unwrap();
    assert_eq!(record.local_mode, Some(0o750));
    test.db
        .set_local_mode(&record.metadata.remote_id, 0o751)
        .unwrap();
    assert_eq!(
        test.db.get_by_path("/program").unwrap().unwrap().state,
        FileState::Writing
    );
    test.db
        .mark_state(&record.metadata.remote_id, FileState::Uploading)
        .unwrap();
    let mut remote = MetadataEntry::new_file("cloud-program", "/program", 7, 2, "v1");
    let uploaded = test
        .db
        .commit_uploaded(&record.metadata.remote_id, "/program", &remote, &cache)
        .unwrap();
    assert_eq!(uploaded.local_mode, Some(0o751));
    remote.etag = "v2".to_string();
    test.db.upsert_metadata(&remote).unwrap();
    remote.etag = "v3".to_string();
    test.db.upsert_metadata_batch([&remote]).unwrap();
    test.db.release_path("/program").unwrap();
    test.db.init().unwrap();
    let released = test.db.get_by_path("/program").unwrap().unwrap();
    assert_eq!(released.local_mode, Some(0o751));
    assert_eq!(released.state, FileState::OnlineOnly);
    assert!(released.cache_path.is_none());
    let replacement_cache = test.root.join("replacement.cache");
    fs::write(&replacement_cache, b"replacement").unwrap();
    test.db
        .create_local_file_with_mode(
            "local-upload-replacement",
            "/replacement",
            &replacement_cache,
            0o640,
        )
        .unwrap();
    let replaced = test
        .db
        .replace_file_locally(
            "local-upload-replacement",
            &record.metadata.remote_id,
            "/program",
        )
        .unwrap();
    assert_eq!(replaced.local_mode, Some(0o640));
    test.db
        .remove_by_remote_id(&record.metadata.remote_id)
        .unwrap();
    test.db.upsert_metadata(&remote).unwrap();
    assert_eq!(
        test.db.get_by_path("/program").unwrap().unwrap().local_mode,
        None
    );
}

#[test]
fn remote_content_updates_detach_cached_bytes_and_cancel_old_downloads() {
    for batch in [false, true] {
        for pinned in [false, true] {
            for (size, etag) in [(3, "v2"), (9, "v2"), (6, "v2"), (3, "v1")] {
                let test = TestDatabase::new("remote-cache-version");
                let original = MetadataEntry::new_file("cloud", "/slides.pptx", 6, 1, "v1");
                test.db.upsert_metadata(&original).unwrap();
                let cache = test.root.join("old.cache");
                fs::write(&cache, b"oldzip").unwrap();
                test.db.mark_cached("cloud", &cache).unwrap();
                test.db.set_explicit_pin("cloud", pinned).unwrap();
                let generation = test.db.download_generation("cloud").unwrap();
                // Echoes and metadata-only moves retain the cache and local mtime.
                let mut moved = original.clone();
                moved.path = "/renamed.pptx".into();
                moved.name = "renamed.pptx".into();
                moved.modified_unix = 2;
                if batch {
                    test.db.upsert_metadata_batch([&moved]).unwrap();
                } else {
                    test.db.upsert_metadata(&moved).unwrap();
                }
                let echoed = test.db.get_by_remote_id("cloud").unwrap().unwrap();
                assert_eq!(echoed.cache_path.as_deref(), Some(cache.as_path()));
                assert_eq!(echoed.metadata.modified_unix, 1);
                assert_eq!(test.db.download_generation("cloud").unwrap(), generation);

                let changed = MetadataEntry::new_file("cloud", "/renamed.pptx", size, 3, etag);
                if batch {
                    test.db.upsert_metadata_batch([&changed]).unwrap();
                } else {
                    test.db.upsert_metadata(&changed).unwrap();
                }
                let current = test.db.get_by_remote_id("cloud").unwrap().unwrap();
                assert!(
                    current.cache_path.is_none(),
                    "new metadata retained old content"
                );
                assert_eq!(current.metadata.size, size);
                assert_eq!(current.effective_pinned(), pinned);
                assert_eq!(fs::read(&cache).unwrap(), b"oldzip");
                assert!(test.db.download_generation("cloud").unwrap() > generation);
                assert!(!test.db.begin_hydration("cloud", generation).unwrap());
            }
        }
    }
}

#[test]
fn remote_update_during_hydration_rejects_late_publication() {
    for batch in [false, true] {
        let test = TestDatabase::new("download-remote-version");
        add_file(&test.db, "cloud", "/file");
        let generation = test.db.download_generation("cloud").unwrap();
        assert!(test.db.begin_hydration("cloud", generation).unwrap());
        let changed = MetadataEntry::new_file("cloud", "/file", 3, 2, "new-etag");
        if batch {
            test.db.upsert_metadata_batch([&changed]).unwrap();
        } else {
            test.db.upsert_metadata(&changed).unwrap();
        }
        let temporary = test.root.join("late.tmp");
        let cache = test.root.join("late.cache");
        fs::write(&temporary, b"old!").unwrap();
        assert!(
            !test
                .db
                .finish_hydration("cloud", generation, &temporary, &cache)
                .unwrap()
        );
        assert!(!cache.exists());
    }
}

#[test]
fn cache_repair_and_remote_import_preserve_pending_local_content() {
    for state in [
        FileState::Writing,
        FileState::Dirty,
        FileState::Uploading,
        FileState::Conflict,
    ] {
        for batch in [false, true] {
            let test = TestDatabase::new("remote-preserve-local");
            add_file(&test.db, "cloud", "/file");
            let cache = test.root.join("cache");
            fs::write(&cache, b"local unsynced content").unwrap();
            test.db.mark_cached("cloud", &cache).unwrap();
            let clean_snapshot = test.db.get_by_remote_id("cloud").unwrap().unwrap();
            test.db.mark_state("cloud", state).unwrap();
            assert!(!test.db.invalidate_cached_snapshot(&clean_snapshot).unwrap());
            let changed = MetadataEntry::new_file("cloud", "/file", 3, 2, "new-etag");
            if batch {
                test.db.upsert_metadata_batch([&changed]).unwrap();
            } else {
                test.db.upsert_metadata(&changed).unwrap();
            }
            let current = test.db.get_by_remote_id("cloud").unwrap().unwrap();
            assert_eq!(current.state, state);
            assert_eq!(current.metadata.size, 4);
            assert_eq!(current.cache_path.as_deref(), Some(cache.as_path()));
            assert_eq!(fs::read(cache).unwrap(), b"local unsynced content");
        }
    }
}

#[test]
fn hydration_never_publishes_a_cache_of_the_wrong_length() {
    let test = TestDatabase::new("hydration-length");
    add_file(&test.db, "cloud", "/file");
    let generation = test.db.download_generation("cloud").unwrap();
    assert!(test.db.begin_hydration("cloud", generation).unwrap());
    let temporary = test.root.join("partial");
    let cache = test.root.join("cache");
    fs::write(&temporary, b"bad").unwrap();
    assert!(
        test.db
            .finish_hydration("cloud", generation, &temporary, &cache)
            .is_err()
    );
    assert!(!cache.exists());
    assert!(
        test.db
            .get_by_remote_id("cloud")
            .unwrap()
            .unwrap()
            .cache_path
            .is_none()
    );
}

#[test]
fn upload_binding_preserves_the_local_identity() {
    let test = TestDatabase::new("stable-local-identity");
    let local_id = "local-upload-stable";
    let cache_path = test.root.join("stable.cache");
    fs::write(&cache_path, b"local data").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(local_id, "/stable.pdf", 10, 1, ""))
        .unwrap();
    test.db.mark_cached(local_id, &cache_path).unwrap();
    test.db.mark_state(local_id, FileState::Uploading).unwrap();

    let uploaded = MetadataEntry::new_file("cloud-stable", "/stable.pdf", 10, 2, "etag-cloud");
    let committed = test
        .db
        .commit_uploaded(local_id, "/stable.pdf", &uploaded, &cache_path)
        .unwrap();

    assert_eq!(committed.metadata.remote_id, local_id);
    assert_eq!(committed.cloud_remote_id.as_deref(), Some("cloud-stable"));
    assert_eq!(committed.state, FileState::Cached);
    assert_eq!(committed.metadata.modified_unix, 1);
    test.db.upsert_metadata(&uploaded).unwrap();
    assert_eq!(
        test.db
            .get_by_remote_id(local_id)
            .unwrap()
            .unwrap()
            .metadata
            .modified_unix,
        1
    );
    test.db.upsert_metadata_batch([&uploaded]).unwrap();
    assert_eq!(
        test.db
            .get_by_remote_id(local_id)
            .unwrap()
            .unwrap()
            .metadata
            .modified_unix,
        1
    );
    let mut remote_edit = uploaded.clone();
    remote_edit.etag = "etag-real-edit".to_string();
    remote_edit.modified_unix = 3;
    test.db.upsert_metadata_batch([&remote_edit]).unwrap();
    assert_eq!(
        test.db
            .get_by_remote_id(local_id)
            .unwrap()
            .unwrap()
            .metadata
            .modified_unix,
        3
    );
    assert!(test.db.get_by_remote_id("cloud-stable").unwrap().is_none());
}

#[test]
fn upload_completion_after_a_local_move_queues_the_remote_move() {
    let test = TestDatabase::new("upload-finished-after-move");
    let local_id = "local-upload-moving";
    let cache_path = test.root.join("moving.cache");
    fs::write(&cache_path, b"local data").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(local_id, "/before.pdf", 10, 1, ""))
        .unwrap();
    test.db.mark_cached(local_id, &cache_path).unwrap();
    test.db.mark_state(local_id, FileState::Uploading).unwrap();
    test.db
        .move_subtree_and_queue(local_id, "/after.pdf")
        .unwrap();

    let uploaded = MetadataEntry::new_file("cloud-moving", "/before.pdf", 10, 2, "etag-cloud");
    let committed = test
        .db
        .commit_uploaded(local_id, "/before.pdf", &uploaded, &cache_path)
        .unwrap();

    assert_eq!(committed.metadata.path, "/after.pdf");
    assert_eq!(committed.cloud_remote_id.as_deref(), Some("cloud-moving"));
    let pending = test
        .db
        .pending_metadata_operation(local_id)
        .unwrap()
        .unwrap();
    assert_eq!(pending.kind, PendingMetadataKind::Move);
    assert_eq!(pending.path, "/after.pdf");
}

#[test]
fn stale_temp_upload_is_discarded_after_replacement() {
    let test = TestDatabase::new("stale-temp-upload-etag");
    let source_id = "local-upload-temp";
    let cache_path = test.root.join("temp.cache");
    fs::write(&cache_path, b"replacement").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(
            source_id,
            "/.target.pdf.tmp",
            11,
            1,
            "",
        ))
        .unwrap();
    test.db.mark_cached(source_id, &cache_path).unwrap();
    test.db.mark_state(source_id, FileState::Uploading).unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(
            "cloud-target",
            "/target.pdf",
            4,
            1,
            "etag-target",
        ))
        .unwrap();
    test.db
        .replace_file_locally(source_id, "cloud-target", "/target.pdf")
        .unwrap();

    let stale_upload =
        MetadataEntry::new_file("cloud-temp", "/.target.pdf.tmp", 11, 2, "etag-temp");
    let error = test
        .db
        .commit_uploaded(source_id, "/.target.pdf.tmp", &stale_upload, &cache_path)
        .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("uploaded local item disappeared")
    );
    let target = test.db.get_by_remote_id("cloud-target").unwrap().unwrap();
    assert_eq!(target.cloud_remote_id.as_deref(), Some("cloud-target"));
    assert_eq!(target.metadata.etag, "etag-target");
    assert_eq!(target.metadata.path, "/target.pdf");
    assert_eq!(target.cache_path.as_deref(), Some(cache_path.as_path()));
}

#[test]
fn replacement_preserves_target_identity_during_inflight_upload() {
    let test = TestDatabase::new("replace-inflight-target");
    let target_id = "local-upload-target";
    let source_id = "local-upload-temp";
    let old_cache = test.root.join("old.cache");
    let new_cache = test.root.join("new.cache");
    fs::write(&old_cache, b"initial generation").unwrap();
    fs::write(&new_cache, b"new generation").unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(
            target_id,
            "/target.pdf",
            18,
            1,
            "",
        ))
        .unwrap();
    test.db.mark_cached(target_id, &old_cache).unwrap();
    test.db.mark_state(target_id, FileState::Uploading).unwrap();
    test.db
        .upsert_metadata(&MetadataEntry::new_file(
            source_id,
            "/.target.pdf.tmp",
            14,
            2,
            "",
        ))
        .unwrap();
    test.db.mark_cached(source_id, &new_cache).unwrap();
    test.db.mark_state(source_id, FileState::Writing).unwrap();

    let replaced = test
        .db
        .replace_file_locally(source_id, target_id, "/target.pdf")
        .unwrap();
    assert_eq!(replaced.metadata.remote_id, target_id);
    assert_eq!(replaced.cache_path.as_deref(), Some(new_cache.as_path()));
    assert_eq!(replaced.state, FileState::Writing);
    assert!(test.db.get_by_remote_id(source_id).unwrap().is_none());

    let initial_upload =
        MetadataEntry::new_file("cloud-target", "/target.pdf", 18, 3, "etag-initial");
    let after_initial = test
        .db
        .commit_uploaded(target_id, "/target.pdf", &initial_upload, &old_cache)
        .unwrap();
    assert_eq!(after_initial.metadata.remote_id, target_id);
    assert_eq!(
        after_initial.cloud_remote_id.as_deref(),
        Some("cloud-target")
    );
    assert_eq!(
        after_initial.cache_path.as_deref(),
        Some(new_cache.as_path())
    );
    assert_eq!(after_initial.metadata.size, 14);
    assert_eq!(after_initial.state, FileState::Writing);

    test.db.mark_dirty_with_size(target_id, 14).unwrap();
    test.db.mark_state(target_id, FileState::Uploading).unwrap();
    let latest_upload =
        MetadataEntry::new_file("cloud-target", "/target.pdf", 14, 4, "etag-latest");
    let committed = test
        .db
        .commit_uploaded(target_id, "/target.pdf", &latest_upload, &new_cache)
        .unwrap();
    assert_eq!(committed.cache_path.as_deref(), Some(new_cache.as_path()));
    assert_eq!(committed.metadata.etag, "etag-latest");
    assert_eq!(committed.state, FileState::Cached);
}

#[test]
fn upload_claim_and_acknowledgement_reject_replaced_cache() {
    let test = TestDatabase::new("upload-claim-replaced-cache");
    let old_cache = test.root.join("empty.cache");
    let new_cache = test.root.join("complete.cache");
    for (id, path, cache, bytes) in [
        (
            "local-upload-target",
            "/target.pdf",
            &old_cache,
            b"".as_slice(),
        ),
        (
            "local-upload-source",
            "/target.part",
            &new_cache,
            b"PDF contents".as_slice(),
        ),
    ] {
        fs::write(cache, bytes).unwrap();
        test.db
            .upsert_metadata(&MetadataEntry::new_file(
                id,
                path,
                bytes.len() as u64,
                1,
                "",
            ))
            .unwrap();
        test.db.mark_cached(id, cache).unwrap();
        test.db
            .mark_dirty_with_size(id, bytes.len() as u64)
            .unwrap();
    }
    let stale = test.db.get_by_path("/target.pdf").unwrap().unwrap();
    test.db
        .mark_state("local-upload-target", FileState::Writing)
        .unwrap();
    assert!(!test.db.begin_upload(&stale).unwrap());
    test.db
        .mark_state("local-upload-target", FileState::Dirty)
        .unwrap();
    assert!(test.db.begin_upload(&stale).unwrap());
    let replaced = test
        .db
        .replace_file_locally("local-upload-source", "local-upload-target", "/target.pdf")
        .unwrap();
    assert!(!test.db.begin_upload(&stale).unwrap());
    assert!(test.db.begin_upload(&replaced).unwrap());
    let old_ack = MetadataEntry::new_file("cloud-target", "/target.pdf", 0, 2, "old-etag");
    let current = test
        .db
        .commit_uploaded("local-upload-target", "/target.pdf", &old_ack, &old_cache)
        .unwrap();
    assert_eq!(current.cache_path.as_ref(), Some(&new_cache));
    assert_eq!(current.metadata.size, 12);
    assert_eq!(current.state, FileState::Uploading);
    assert!(!test.db.begin_upload(&stale).unwrap());
}

#[test]
fn parent_move_retargets_jobs_and_protects_children_from_delta() {
    for batch in [false, true] {
        let test = TestDatabase::new(if batch {
            "parent-move-batch"
        } else {
            "parent-move-single"
        });
        let parent = MetadataEntry::new_dir("folder", "/Old", 1, "dir-etag");
        let child = MetadataEntry::new_file("child", "/Old/paper.pdf", 12, 1, "etag");
        test.db.upsert_metadata(&parent).unwrap();
        test.db.upsert_metadata(&child).unwrap();
        test.db
            .create_local_directory("local-upload-sub", "/Old/sub")
            .unwrap();
        test.db
            .move_subtree_and_queue("child", "/Old/renamed.pdf")
            .unwrap();
        test.db.move_subtree_and_queue("folder", "/New").unwrap();
        assert_eq!(
            test.db
                .pending_metadata_operation("local-upload-sub")
                .unwrap()
                .unwrap()
                .path,
            "/New/sub"
        );
        assert_eq!(
            test.db
                .pending_metadata_operation("child")
                .unwrap()
                .unwrap()
                .path,
            "/New/renamed.pdf"
        );
        // Also protect a child with no operation of its own.
        test.db
            .complete_metadata_operation("child", "/New/renamed.pdf", &child)
            .unwrap();
        if batch {
            test.db.upsert_metadata_batch([&child]).unwrap();
        } else {
            test.db.upsert_metadata(&child).unwrap();
        }
        assert_eq!(
            test.db
                .get_by_remote_id("child")
                .unwrap()
                .unwrap()
                .metadata
                .path,
            "/New/renamed.pdf"
        );
        assert!(
            test.db
                .has_pending_metadata_at_or_above("/New/renamed.pdf")
                .unwrap()
        );
        assert!(
            !test
                .db
                .has_pending_metadata_at_or_above("/Newish/paper.pdf")
                .unwrap()
        );
    }
}

#[test]
fn metadata_operations_are_durable_and_moves_coalesce() {
    let test = TestDatabase::new("durable-metadata-operations");
    let directory = test
        .db
        .create_local_directory("local-upload-folder", "/Draft")
        .unwrap();
    assert!(directory.cloud_remote_id.is_none());
    test.db
        .move_subtree_and_queue("local-upload-folder", "/Final")
        .unwrap();

    let reopened = Database::new(test.db.path().to_path_buf());
    reopened.init().unwrap();
    let operations = reopened.pending_metadata_operations().unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].kind, PendingMetadataKind::CreateFolder);
    assert_eq!(operations[0].path, "/Final");
    assert_eq!(
        reopened
            .get_by_remote_id("local-upload-folder")
            .unwrap()
            .unwrap()
            .metadata
            .path,
        "/Final"
    );
}

#[test]
fn delta_metadata_does_not_undo_a_pending_local_move() {
    let test = TestDatabase::new("pending-move-protection");
    let remote = MetadataEntry::new_file("cloud-move", "/Old.pdf", 12, 1, "etag-1");
    test.db.upsert_metadata(&remote).unwrap();
    test.db
        .move_subtree_and_queue("cloud-move", "/New.pdf")
        .unwrap();

    test.db.upsert_metadata(&remote).unwrap();

    assert!(test.db.get_by_path("/Old.pdf").unwrap().is_none());
    let moved = test.db.get_by_path("/New.pdf").unwrap().unwrap();
    assert_eq!(moved.cloud_remote_id.as_deref(), Some("cloud-move"));
    assert!(
        test.db
            .pending_metadata_operation(&moved.metadata.remote_id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn unchanged_open_write_clock_needs_no_writer_slot_and_rechecks_after_a_checkpoint() {
    use std::sync::mpsc;
    use std::time::Duration;
    let test = TestDatabase::new("write-clock-reader");
    let cache = test.root.join("cache");
    fs::write(&cache, b"one").unwrap();
    test.db
        .create_local_file_with_mode("id", "/doc", &cache, 0o644)
        .unwrap();
    let clock = test.db.open_write_clock().unwrap();
    clock.note("id", &cache, 100).unwrap();
    let mut other = Connection::open(test.db.path()).unwrap();
    let tx = other
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let (send, recv) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let result = clock.note("id", &cache, 101).is_ok();
        send.send(result).ok();
        (clock, cache)
    });
    let independent = recv.recv_timeout(Duration::from_secs(2));
    tx.rollback().unwrap();
    let (clock, cache) = thread.join().unwrap();
    assert_eq!(
        independent,
        Ok(true),
        "an already recorded edit clock waited for another writer"
    );
    assert_eq!(test.db.first_open_write("id").unwrap(), Some(100));
    let r = test.db.get_by_remote_id("id").unwrap().unwrap();
    assert!(test.db.publish_open_write(&r, 100, 3).unwrap());
    clock.note("id", &cache, 102).unwrap();
    assert_eq!(test.db.first_open_write("id").unwrap(), Some(102));
}

#[test]
fn empty_delta_repairs_stale_pins_without_rewriting_unchanged_rows() {
    let test = TestDatabase::new("empty-delta-pins");
    let db = &test.db;
    let conn = Connection::open(db.path()).unwrap();
    conn.execute_batch(
        "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<5000)
         INSERT INTO files(remote_id,cloud_remote_id,path,parent_path,name,is_dir,size,modified_unix,etag,state)
         SELECT 'id'||i,'cloud'||i,'/file'||i,'/','file'||i,0,4,1,'v1','online_only' FROM ids;
         CREATE TABLE pin_writes(id TEXT);
         CREATE TRIGGER log_pin_write AFTER UPDATE OF pin_origin_remote_id ON files
         BEGIN INSERT INTO pin_writes VALUES(NEW.remote_id); END;"
    ).unwrap();
    let count = || {
        conn.query_row("SELECT count(*) FROM pin_writes", [], |r| {
            r.get::<_, u64>(0)
        })
        .unwrap()
    };
    db.upsert_metadata_batch([]).unwrap();
    let empty = count();
    conn.execute("DELETE FROM pin_writes", []).unwrap();
    // Use the conditional deletion API and final batch from the delta worker.
    for i in 1..=8 {
        let r = db.get_by_remote_id(&format!("id{i}")).unwrap().unwrap();
        db.apply_delta_deletion(&r).unwrap();
    }
    let deletes = count();
    db.upsert_metadata_batch([]).unwrap();
    assert_eq!((empty, deletes, count()), (0, 0, 0));

    add_dir(db, "p", "/folder");
    add_file(db, "child", "/folder/child");
    add_file(db, "dirty", "/folder/dirty");
    db.mark_dirty_with_size("dirty", 7).unwrap();
    // Simulate a legacy process stopping between policy commit and repair.
    conn.execute_batch(
        "UPDATE files SET pin_explicit=1 WHERE remote_id='p';
         UPDATE files SET release_pending=1 WHERE remote_id IN ('child','dirty');
         DELETE FROM pin_writes;",
    )
    .unwrap();
    let reopened = Database::new(db.path());
    reopened.upsert_metadata_batch([]).unwrap();
    let child = reopened.get_by_remote_id("child").unwrap().unwrap();
    assert_eq!(child.pin_origin_remote_id.as_deref(), Some("p"));
    assert_eq!(child.state, FileState::Hydrating);
    let dirty = reopened.get_by_remote_id("dirty").unwrap().unwrap();
    assert_eq!(dirty.state, FileState::Dirty);
    assert!(dirty.effective_pinned());
    assert_eq!(reopened.pending_release_count("/folder").unwrap(), 0);
    assert_eq!(count(), 3);
    reopened.upsert_metadata_batch([]).unwrap();
    assert_eq!(count(), 3);
}
