use super::*;

const PATH: &str = "/incomplete.bin";

fn interrupted(name: &str) -> (TestFs, u64, PathBuf) {
    let mut test = TestFs::new(name);
    let (_, fh, _) = test
        .fs
        .create_upload(ROOT_INO, OsStr::new("incomplete.bin"), 0)
        .unwrap();
    let cache = test.fs.write_handles[&fh].cache_path.clone();
    test.fs.change_handle_bytes(fh, 0, Some(b"abcdef")).unwrap();
    test.fs.change_handle_bytes(fh, 0, Some(b"XY")).unwrap();
    // A real failed write after an accepted prefix. Linux cannot extend a
    // regular file past off_t::MAX. No large file or full disk is required.
    assert!(
        test.fs
            .change_handle_bytes(fh, i64::MAX as u64, Some(b"z"))
            .is_err()
    );
    assert_eq!(fs::read(&cache).unwrap(), b"XYcdef");
    (test, fh, cache)
}

#[test]
fn claimed_overwrite_cannot_upload_a_later_failed_save() {
    let mut test = TestFs::new("failed-overwrite-during-upload");
    let db = Database::new(test.fs.db.path());
    let id = "file-readme";
    let row = db.get_by_remote_id(id).unwrap().unwrap();
    let cache = test.fs.ensure_cached(&row).unwrap();
    fs::write(&cache, b"abcdef").unwrap();
    db.mark_dirty_with_size(id, 6).unwrap();
    let saved = db.get_by_remote_id(id).unwrap().unwrap();
    assert_eq!(saved.cloud_remote_id.as_deref(), Some(id));
    let (backend, release) = ConcurrentBackend::with_blocked_first_upload();
    thread::scope(|scope| {
        let worker =
            scope.spawn(|| recover_dirty_record(&db, &backend, saved, &mut |_, _| Ok(())).unwrap());
        // The provider has the source path but has not read a byte yet.
        backend.wait_for_upload();
        let current = db.get_by_remote_id(id).unwrap().unwrap();
        assert_eq!(current.state, FileState::Uploading);
        let (_, fh, _) = test.fs.create_overwrite_upload(current, false).unwrap();
        test.fs.change_handle_bytes(fh, 0, Some(b"XY")).unwrap();
        assert!(
            test.fs
                .change_handle_bytes(fh, i64::MAX as u64, Some(b"z"))
                .is_err()
        );
        test.fs.queue_upload_handle(fh).unwrap();
        test.fs.write_handles.remove(&fh);
        assert_eq!(
            db.get_by_remote_id(id).unwrap().unwrap().state,
            FileState::Incomplete
        );
        release.send(()).unwrap();
        assert!(worker.join().unwrap());
    });
    assert_eq!(backend.download(id).unwrap(), b"abcdef");
    assert_eq!(fs::read(&cache).unwrap(), b"XYcdef");
    assert_eq!(
        db.get_by_remote_id(id).unwrap().unwrap().state,
        FileState::Incomplete
    );
}

#[test]
fn overwrite_snapshot_rechecks_the_generation_and_removes_staging_files() {
    let test = TestFs::new("reopened-before-snapshot");
    let db = &test.fs.db;
    let id = "file-readme";
    let row = db.get_by_remote_id(id).unwrap().unwrap();
    let cache = test.fs.ensure_cached(&row).unwrap();
    fs::write(&cache, b"abcdef").unwrap();
    db.mark_dirty_with_size(id, 6).unwrap();
    let saved = db.get_by_remote_id(id).unwrap().unwrap();
    assert!(db.begin_upload(&saved).unwrap());
    let source = fs::File::open(&cache).unwrap();
    let stage = || crate::create_upload::overwrite_snapshot(db, &saved, &cache, &source);
    let entries = || fs::read_dir(cache.parent().unwrap()).unwrap().count();
    let count = entries();
    let snapshot = stage().unwrap();
    assert_eq!(
        fs::metadata(&snapshot).unwrap().modified().unwrap(),
        source.metadata().unwrap().modified().unwrap()
    );
    assert!(db.begin_cached_write(&saved).unwrap());
    fs::write(&cache, b"ABCDEF").unwrap();
    assert_eq!(fs::read(&snapshot).unwrap(), b"abcdef");
    drop(snapshot);
    assert_eq!(entries(), count);
    // The next attempted copy sees stable bytes of the same length, but
    // they now belong to the open writer, not to the claimed generation.
    assert!(stage().is_err());
    assert_eq!(entries(), count);
    assert_eq!(
        db.get_by_remote_id(id).unwrap().unwrap().state,
        FileState::Writing
    );
}

#[test]
fn explicit_write_error_survives_successful_sync_and_last_close() {
    let (mut test, fh, cache) = interrupted("failed-close");
    test.fs.sync_handle(fh, false).unwrap();
    test.fs.queue_upload_handle(fh).unwrap();
    test.fs.write_handles.remove(&fh);
    let row = test.fs.db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(row.state.as_str(), "incomplete");
    assert_eq!(row.metadata.size, 6);
    assert_eq!(row.cache_path.as_ref(), Some(&cache));
    assert!(
        test.fs
            .backend
            .get_metadata_by_path(PATH)
            .unwrap()
            .is_none()
    );
}

#[test]
fn explicit_write_error_survives_restart_without_close() {
    let (mut test, fh, cache) = interrupted("failed-restart");
    test.fs.write_handles.remove(&fh);
    let db = Database::new(test.fs.db.path());
    recover_interrupted_writes(&db).unwrap();
    let count = recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap();
    assert_eq!(
        count, 0,
        "must not upload bytes after an explicit write failure"
    );
    assert_eq!(db.release_path(PATH).unwrap(), 0);
    assert_eq!(db.prune_cache(0).unwrap(), 0);
    assert_eq!(fs::read(&cache).unwrap(), b"XYcdef");
    assert!(
        test.fs
            .backend
            .get_metadata_by_path(PATH)
            .unwrap()
            .is_none()
    );
}

#[test]
fn only_a_new_generation_releases_the_failed_save() {
    let (mut test, fh, cache) = interrupted("repair-after-error");
    let db = Database::new(test.fs.db.path());
    let record = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(test.fs.ensure_cached(&record).unwrap(), cache);
    let (ino, other, _) = test.fs.create_overwrite_upload(record, false).unwrap();
    test.fs.change_handle_bytes(other, 1, Some(b"Z")).unwrap();
    test.fs.queue_upload_handle(fh).unwrap();
    test.fs.write_handles.remove(&fh);
    test.fs.queue_upload_handle(other).unwrap();
    test.fs.write_handles.remove(&other);
    test.fs.truncate_without_handle(ino, 4).unwrap();
    assert_eq!(fs::read(&cache).unwrap(), b"XZcd");
    let row = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(row.state, FileState::Incomplete);
    assert!(!db.begin_upload(&row).unwrap());
    let (_, new_fh, _) = test.fs.create_overwrite_upload(row, true).unwrap();
    test.fs
        .change_handle_bytes(new_fh, 0, Some(b"new"))
        .unwrap();
    test.fs.sync_handle(new_fh, false).unwrap();
    // No failed write in this revision. Startup may recover it after fsync
    // without a close, even when a previous generation had an error.
    test.fs.write_handles.remove(&new_fh);
    recover_interrupted_writes(&db).unwrap();
    assert_eq!(
        recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
        1
    );
    let repaired = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(
        test.fs
            .backend
            .download(repaired.cloud_remote_id.as_ref().unwrap())
            .unwrap(),
        b"new"
    );
}

#[test]
fn explicit_empty_file_replaces_incomplete_bytes() {
    for by_handle in [true, false] {
        let (mut test, fh, cache) = interrupted(&format!("empty-reset-{by_handle}"));
        let ino = test.fs.write_handles[&fh].ino;
        if by_handle {
            test.fs.change_handle_bytes(fh, 0, None).unwrap();
        } else {
            test.fs.truncate_without_handle(ino, 0).unwrap();
        }
        assert_eq!(fs::read(&cache).unwrap(), b"");
        test.fs.write_handles.remove(&fh);
        let db = Database::new(test.fs.db.path());
        recover_interrupted_writes(&db).unwrap();
        assert_eq!(
            recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
            1
        );
        let restored = db.get_by_path(PATH).unwrap().unwrap();
        assert_eq!(restored.metadata.size, 0);
        assert_eq!(restored.state, FileState::Cached);
    }
}

#[test]
fn renamed_incomplete_cache_resists_delta_and_cannot_replace_a_file() {
    let (mut test, fh, cache) = interrupted("rename-incomplete");
    test.fs.queue_upload_handle(fh).unwrap();
    test.fs.write_handles.remove(&fh);
    let db = Database::new(test.fs.db.path());
    db.upsert_metadata(&MetadataEntry::new_file(
        "other",
        PATH,
        64,
        now_unix(),
        "v2",
    ))
    .unwrap();
    let failed = db.get_by_path(PATH).unwrap().unwrap();
    let target = db.get_by_path("/README-cloud.txt").unwrap().unwrap();
    assert!(db.replace_file_from_snapshot(&failed, &target).is_err());
    assert_eq!(
        db.get_by_path("/README-cloud.txt")
            .unwrap()
            .unwrap()
            .metadata
            .remote_id,
        target.metadata.remote_id
    );
    db.move_subtree_and_queue(&failed.metadata.remote_id, "/~$paused")
        .unwrap();
    recover_interrupted_writes(&db).unwrap();
    db.move_subtree_and_queue(&failed.metadata.remote_id, "/restored")
        .unwrap();
    recover_interrupted_writes(&db).unwrap();
    let recovered = db.get_by_path("/restored").unwrap().unwrap();
    assert_eq!(recovered.state, FileState::Incomplete);
    assert_eq!(recovered.cache_path.as_ref(), Some(&cache));
    assert_eq!(fs::read(&cache).unwrap(), b"XYcdef");
    assert_eq!(
        recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
        0
    );
    assert!(db.pending_deletes().unwrap().is_empty());
}

#[test]
fn transient_database_error_cannot_erase_the_failed_revision() {
    for action in ["close", "restart", "truncate", "ftruncate", "open-truncate"] {
        let mut test = TestFs::new(&format!("failed-db-{action}"));
        let (_, fh, _) = test
            .fs
            .create_upload(ROOT_INO, OsStr::new("incomplete.bin"), 0)
            .unwrap();
        let cache = test.fs.write_handles[&fh].cache_path.clone();
        test.fs.change_handle_bytes(fh, 0, Some(b"prefix")).unwrap();
        let db = Database::new(test.fs.db.path());
        let conn = rusqlite::Connection::open(db.path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_failure BEFORE UPDATE OF state ON files
            WHEN NEW.state='incomplete' BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
        )
        .unwrap();
        assert!(
            test.fs
                .change_handle_bytes(fh, i64::MAX as u64, Some(b"z"))
                .is_err()
        );
        let marker = cache.with_added_extension("twodrive-incomplete");
        assert!(marker.exists());
        conn.execute_batch("DROP TRIGGER reject_failure").unwrap();
        let repair = match action {
            "close" => {
                test.fs.queue_upload_handle(fh).unwrap();
                None
            }
            "restart" => None,
            "truncate" => {
                test.fs
                    .truncate_without_handle(test.fs.write_handles[&fh].ino, 0)
                    .unwrap();
                Some(fh)
            }
            "ftruncate" => {
                test.fs.change_handle_bytes(fh, 0, None).unwrap();
                Some(fh)
            }
            _ => {
                let record = db.get_by_path(PATH).unwrap().unwrap();
                let (_, replacement, _) = test.fs.create_overwrite_upload(record, true).unwrap();
                Some(replacement)
            }
        };
        if let Some(writer) = repair {
            test.fs
                .change_handle_bytes(writer, 0, Some(b"fixed"))
                .unwrap();
            test.fs.write_handles.remove(&writer);
        }
        test.fs.write_handles.remove(&fh);
        recover_interrupted_writes(&db).unwrap();
        assert!(!marker.exists());
        if repair.is_some() {
            assert_eq!(
                recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
                1
            );
            let row = db.get_by_path(PATH).unwrap().unwrap();
            assert_eq!(
                test.fs
                    .backend
                    .download(row.cloud_remote_id.as_ref().unwrap())
                    .unwrap(),
                b"fixed"
            );
            continue;
        }
        assert_eq!(
            db.get_by_path(PATH).unwrap().unwrap().state,
            FileState::Incomplete
        );
        assert_eq!(
            recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
            0
        );
        assert_eq!(fs::read(cache).unwrap(), b"prefix");
    }
}

#[test]
fn interrupted_without_an_error_still_recovers_the_actual_bytes() {
    let mut test = TestFs::new("interrupted-without-error");
    let (_, fh, _) = test
        .fs
        .create_upload(ROOT_INO, OsStr::new("incomplete.bin"), 0)
        .unwrap();
    test.fs.change_handle_bytes(fh, 0, Some(b"prefix")).unwrap();
    // No flush, fsync, or close and no reported write error.
    test.fs.write_handles.remove(&fh);
    let db = Database::new(test.fs.db.path());
    recover_interrupted_writes(&db).unwrap();
    assert_eq!(
        recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
        1
    );
    let row = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(row.metadata.size, 6);
    assert_eq!(
        test.fs
            .backend
            .download(row.cloud_remote_id.as_ref().unwrap())
            .unwrap(),
        b"prefix"
    );
}
