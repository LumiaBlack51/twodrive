use super::*;
use crate::filesystem::writes::ResizeStep;

const PATH: &str = "/README-cloud.txt";

fn dirty_file(name: &str) -> (TestFs, u64, Database, PathBuf) {
    let test = TestFs::new(name);
    let db = Database::new(test.fs.db.path());
    let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
    let record = db.get_by_path(PATH).unwrap().unwrap();
    let cache = test.fs.ensure_cached(&record).unwrap();
    fs::write(&cache, b"NEW!!extra").unwrap();
    db.mark_dirty_with_size(&record.metadata.remote_id, 10)
        .unwrap();
    let remote = test
        .fs
        .backend
        .download(record.cloud_remote_id.as_ref().unwrap())
        .unwrap();
    assert!(!remote.starts_with(b"NEW!!"));
    (test, ino, db, cache)
}

#[test]
fn path_resize_release_before_commit_keeps_unuploaded_prefix() {
    let (mut test, ino, db, cache) = dirty_file("resize-release");
    let id = db.get_by_path(PATH).unwrap().unwrap().metadata.remote_id;
    let lock = crate::locks::item_sync_lock(&id);
    let worker = lock.lock().unwrap();
    let mut released = None;
    test.fs
        .resize_path(ino, 5, |step| {
            if step == ResizeStep::BeforeCommit {
                released = Some(db.release_path(PATH)?);
            }
            Ok(())
        })
        .unwrap();
    let reopened = Database::new(db.path());
    let row = reopened.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(
        released,
        Some(0),
        "after release: {:?} size={} cache={:?} exists={}",
        row.state,
        row.metadata.size,
        row.cache_path,
        cache.exists()
    );
    assert_eq!(row.metadata.size, 5);
    assert_eq!(row.cache_path.as_ref(), Some(&cache));
    assert_eq!(row.state, FileState::Dirty);
    assert_eq!(fs::read(&cache).unwrap(), b"NEW!!");
    assert_eq!(db.finish_pending_releases().unwrap(), 0);
    assert_eq!(db.pending_release_count(PATH).unwrap(), 1);
    drop(worker);
    let deadline = Instant::now() + Duration::from_secs(10);
    while db.pending_release_count(PATH).unwrap() != 0 {
        assert!(Instant::now() < deadline, "release not retried after ACK");
        thread::sleep(Duration::from_millis(10));
    }
    let saved = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(saved.state, FileState::OnlineOnly);
    assert!(!cache.exists());
    assert_eq!(
        test.fs
            .backend
            .download(saved.cloud_remote_id.as_ref().unwrap())
            .unwrap(),
        b"NEW!!"
    );
}

#[test]
fn path_resize_recovery_never_evicts_an_unconfirmed_generation() {
    for stop in [
        ResizeStep::Claimed,
        ResizeStep::Resized,
        ResizeStep::BeforeCommit,
        ResizeStep::Committed,
    ] {
        let (mut test, ino, db, cache) = dirty_file(&format!("resize-stop-{stop:?}"));
        // Unwind past the error handler to model losing the mount, distinct
        // from a catchable I/O error with the same mount still running.
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            test.fs.resize_path(ino, 5, |step| {
                if step == stop {
                    assert!(matches!(
                        fs::File::open(&cache)?.try_lock(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                    std::panic::panic_any(stop);
                }
                Ok(())
            })
        }))
        .unwrap_err();
        assert_eq!(interrupted.downcast_ref::<ResizeStep>(), Some(&stop));
        let reopened = Database::new(db.path());
        assert_eq!(reopened.release_path(PATH).unwrap(), 0);
        assert_eq!(reopened.prune_cache(0).unwrap(), 0);
        recover_interrupted_writes(&reopened).unwrap();
        assert_eq!(reopened.finish_pending_releases().unwrap(), 0);
        let restored = reopened.get_by_path(PATH).unwrap().unwrap();
        let expected: &[u8] = if stop == ResizeStep::Claimed {
            b"NEW!!extra"
        } else {
            b"NEW!!"
        };
        assert_eq!(restored.state, FileState::Dirty);
        assert_eq!(restored.metadata.size, expected.len() as u64);
        assert_eq!(fs::read(restored.cache_path.unwrap()).unwrap(), expected);
    }
}

#[test]
fn path_resize_rejects_replaced_inode_or_metadata() {
    for at in [ResizeStep::Opened, ResizeStep::BeforeCommit] {
        let (mut test, ino, db, cache) = dirty_file(&format!("resize-stale-{at:?}"));
        let other = test.root.join("replacement");
        fs::write(&other, b"replacement").unwrap();
        let id = db.get_by_path(PATH).unwrap().unwrap().metadata.remote_id;
        let result = test.fs.resize_path(ino, 5, |step| {
            if step == at {
                if at == ResizeStep::Opened {
                    fs::rename(&other, &cache)?;
                } else {
                    db.mark_cached(&id, &other)?;
                }
            }
            Ok(())
        });
        assert!(result.is_err());
        let current = db.get_by_path(PATH).unwrap().unwrap();
        assert!(!cache.with_added_extension("twodrive-incomplete").exists());
        assert!(!other.with_added_extension("twodrive-incomplete").exists());
        assert_eq!(
            fs::read(current.cache_path.unwrap()).unwrap(),
            b"replacement"
        );
        assert_eq!(current.metadata.size, 10);
    }
}

#[test]
fn path_resize_preserves_excluded_and_open_writer_ownership() {
    let (mut test, ino, db, cache) = dirty_file("resize-excluded");
    test.fs.db = db.clone().with_name_exclusions(
        twodrive_core::NameExclusions::new(vec!["^README-cloud".into()]).unwrap(),
    );
    test.fs.truncate_without_handle(ino, 5).unwrap();
    assert_eq!(
        db.get_by_path(PATH).unwrap().unwrap().state,
        FileState::LocalOnly
    );
    assert_eq!(db.release_path(PATH).unwrap(), 0);
    assert_eq!(fs::read(cache).unwrap(), b"NEW!!");

    let (mut test, ino, db, cache) = dirty_file("resize-writer");
    let record = db.get_by_path(PATH).unwrap().unwrap();
    let (_, fh, _) = test.fs.create_overwrite_upload(record, false).unwrap();
    test.fs.change_handle_bytes(fh, 0, Some(b"fresh")).unwrap();
    test.fs.truncate_without_handle(ino, 5).unwrap();
    assert_eq!(
        db.get_by_path(PATH).unwrap().unwrap().state,
        FileState::Writing
    );
    assert_eq!(fs::read(cache).unwrap(), b"fresh");
    test.fs.upload_handle(fh).unwrap();
    assert_eq!(
        db.get_by_path(PATH).unwrap().unwrap().state,
        FileState::Cached
    );
}

#[test]
fn path_resize_old_upload_ack_does_not_clean_resized_bytes() {
    let (mut test, ino, db, cache) = dirty_file("resize-ack");
    let old = db.get_by_path(PATH).unwrap().unwrap();
    assert!(db.begin_upload(&old).unwrap());
    let mut receipt = old.metadata.clone();
    receipt.remote_id = old.cloud_remote_id.clone().unwrap();
    receipt.etag = "older-upload".into();
    let err = test
        .fs
        .resize_path(ino, 5, |step| {
            if step == ResizeStep::Resized {
                db.commit_uploaded(&old.metadata.remote_id, PATH, &receipt, &cache)?;
                assert_eq!(db.release_path(PATH)?, 0);
            }
            if step == ResizeStep::Committed {
                anyhow::bail!("before queue");
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(err.to_string(), "before queue");
    let pending = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(pending.state, FileState::Dirty);
    assert_eq!(pending.metadata.etag, receipt.etag);
    assert_eq!(pending.metadata.size, 5);
    assert_eq!(fs::read(cache).unwrap(), b"NEW!!");
}

#[test]
fn path_resize_hydrates_before_nonzero_change_and_respects_pin() {
    let mut test = TestFs::new("resize-cold");
    let db = Database::new(test.fs.db.path());
    let row = db.get_by_path(PATH).unwrap().unwrap();
    let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
    assert!(row.cache_path.is_none());
    db.mark_pinned(&row.metadata.remote_id).unwrap();
    let err = test
        .fs
        .resize_path(ino, 5, |step| {
            if step == ResizeStep::Committed {
                anyhow::bail!("before queue");
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(err.to_string(), "before queue");
    let pending = db.get_by_path(PATH).unwrap().unwrap();
    assert!(pending.effective_pinned());
    assert_eq!(pending.state, FileState::Dirty);
    assert!(!db.release_record(&pending).unwrap());
    let original = test
        .fs
        .backend
        .download(row.cloud_remote_id.as_ref().unwrap())
        .unwrap();
    assert_eq!(
        fs::read(pending.cache_path.unwrap()).unwrap(),
        &original[..5]
    );
}

#[test]
fn path_resize_syncs_office_map_and_retains_closed_upload_deadline() {
    verify_office_resize(false);
}

#[test]
fn path_resize_failed_office_sync_pauses_logical_bytes() {
    verify_office_resize(true);
}

fn verify_office_resize(fail: bool) {
    let (mut test, ino, db, cache) = dirty_file(&format!("resize-office-{fail}"));
    let id = db.get_by_path(PATH).unwrap().unwrap().metadata.remote_id;
    db.move_subtree_and_queue(&id, "/report.pptx").unwrap();
    assert!(db.get_by_path("/report.pptx").unwrap().is_some());
    let fixture = crate::office::tests::Fixture::new();
    fs::copy(&fixture.original, &cache).unwrap();
    let old_size = cache.metadata().unwrap().len();
    db.mark_dirty_with_size(&id, old_size).unwrap();
    let mut map = crate::office::Office::enroll(&cache, &cache, true)
        .unwrap()
        .unwrap();
    map.write(0, b"NEW!!").unwrap();
    drop(map);
    if fail {
        let err = test
            .fs
            .resize_path(ino, old_size - 5, |step| {
                if step == ResizeStep::Resized {
                    anyhow::bail!("Office sync unavailable");
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(err.to_string(), "Office sync unavailable");
        let row = db.get_by_remote_id(&id).unwrap().unwrap();
        assert_eq!(row.state, FileState::Incomplete);
        assert_eq!(row.metadata.size, old_size - 5);
    }
    test.fs.truncate_without_handle(ino, old_size - 5).unwrap();
    assert_eq!(cache.metadata().unwrap().len(), old_size);
    assert_eq!(crate::office::logical_size(&cache).unwrap(), old_size - 5);
    assert_eq!(crate::cache_io::read_slice(&cache, 0, 5).unwrap(), b"NEW!!");
    assert_eq!(db.upload_settling(&id).unwrap(), !fail);
    assert_eq!(
        db.get_by_remote_id(&id).unwrap().unwrap().state,
        if fail {
            FileState::Incomplete
        } else {
            FileState::Dirty
        }
    );
}

#[test]
fn path_resize_errors_distinguish_unchanged_and_modified_bytes() {
    for fail_at in [
        ResizeStep::Claimed,
        ResizeStep::Resized,
        ResizeStep::BeforeCommit,
    ] {
        let (mut test, ino, db, cache) = dirty_file(&format!("resize-io-{fail_at:?}"));
        let id = db.get_by_path(PATH).unwrap().unwrap().metadata.remote_id;
        let err = test
            .fs
            .resize_path(ino, 5, |step| {
                if step == fail_at {
                    return Err(io::Error::from_raw_os_error(libc::EIO).into());
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(libc::EIO)
        );
        let unchanged = fail_at == ResizeStep::Claimed;
        let expected: &[u8] = if unchanged { b"NEW!!extra" } else { b"NEW!!" };
        let row = db.get_by_remote_id(&id).unwrap().unwrap();
        assert_eq!(
            row.state,
            if unchanged {
                FileState::Dirty
            } else {
                FileState::Incomplete
            }
        );
        assert_eq!(row.metadata.size, expected.len() as u64);
        assert_eq!(db.release_path(PATH).unwrap(), 0);
        assert_eq!(fs::read(&cache).unwrap(), expected);
        assert_eq!(
            recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
            usize::from(unchanged)
        );
        let saved = db.get_by_remote_id(&id).unwrap().unwrap();
        let content = test
            .fs
            .backend
            .download(saved.cloud_remote_id.as_ref().unwrap())
            .unwrap();
        if unchanged {
            assert_eq!(content, expected);
        } else {
            assert!(!content.starts_with(b"NEW!!"));
        }
    }
}

#[test]
fn failed_path_sync_never_publishes_the_changed_prefix() {
    check_failed_path_sync("prefix", 5, false, false);
}

#[test]
fn failed_path_sync_never_unblocks_an_incomplete_reset() {
    check_failed_path_sync("reset", 0, true, false);
}

#[test]
fn failed_path_sync_keeps_the_unchanged_pending_revision() {
    check_failed_path_sync("unchanged", 10, false, false);
}

#[test]
fn failed_path_sync_cannot_be_undone_by_writer_close() {
    check_failed_path_sync("writer", 5, false, true);
}

fn check_failed_path_sync(case: &str, size: u64, incomplete: bool, open: bool) {
    let name = format!("resize-failed-sync-{case}");
    let (mut test, ino, db, cache) = dirty_file(&name);
    test.fs
        .upload_pool
        .sender
        .pending
        .lock()
        .unwrap()
        .insert("upload:file-readme".into(), false);

    // Make an accidental republish of unchanged content observable even
    // when all test operations happen in the same wall-clock second.
    rusqlite::Connection::open(db.path())
        .unwrap()
        .execute(
            "UPDATE files SET modified_unix=81 WHERE remote_id='file-readme'",
            [],
        )
        .unwrap();
    if incomplete {
        db.mark_incomplete_write("file-readme", &cache, Some(10))
            .unwrap();
    }
    let before = db.get_by_path(PATH).unwrap().unwrap();
    let remote = test
        .fs
        .backend
        .download(before.cloud_remote_id.as_ref().unwrap())
        .unwrap();
    let writer = open.then(|| {
        let (_, fh, _) = test
            .fs
            .create_overwrite_upload(before.clone(), false)
            .unwrap();
        test.fs.begin_handle_write(fh).unwrap();
        fh
    });
    let error = test
        .fs
        .resize_path(ino, size, |step| {
            if step == ResizeStep::Resized {
                return Err(io::Error::from_raw_os_error(libc::EIO).into());
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(libc::EIO)
    );
    if let Some(fh) = writer {
        test.fs.queue_upload_handle(fh).unwrap();
        test.fs.write_handles.remove(&fh);
    }
    let row = db.get_by_path(PATH).unwrap().unwrap();
    let changed = size != before.metadata.size;
    assert_eq!(
        row.state,
        if changed {
            FileState::Incomplete
        } else {
            before.state
        }
    );
    assert_eq!(row.metadata.size, size);
    assert_eq!(row.cache_path.as_ref(), Some(&cache));
    assert_eq!(db.release_path(PATH).unwrap(), 0);
    assert_eq!(fs::read(&cache).unwrap(), &b"NEW!!extra"[..size as usize]);
    if changed {
        assert!(!test.fs.upload_pool.sender.pending.lock().unwrap()["upload:file-readme"]);
        assert_eq!(
            recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
            0
        );
        let restarted = Database::new(db.path());
        recover_interrupted_writes(&restarted).unwrap();
        assert_eq!(
            recover_dirty_uploads(&restarted, test.fs.backend.as_ref()).unwrap(),
            0
        );
        assert_eq!(
            restarted.get_by_path(PATH).unwrap().unwrap().state,
            FileState::Incomplete
        );
        assert_eq!(
            test.fs
                .backend
                .download(row.cloud_remote_id.as_ref().unwrap())
                .unwrap(),
            remote
        );
    } else {
        assert_eq!(row.metadata.modified_unix, before.metadata.modified_unix);
        assert_eq!(
            recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
            1
        );
        let uploaded = test.fs.backend.get_metadata_by_path(PATH).unwrap().unwrap();
        assert_eq!(
            test.fs.backend.download(&uploaded.remote_id).unwrap(),
            b"NEW!!extra"
        );
    }
}

#[test]
fn failed_path_sync_does_not_replace_a_cloud_file_with_a_fresh_empty_cache() {
    let mut test = TestFs::new("resize-cold-failed-sync");
    let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
    let before = test.fs.record_for_ino(ino).unwrap();
    assert!(before.cache_path.is_none());
    test.fs
        .upload_pool
        .sender
        .pending
        .lock()
        .unwrap()
        .insert("upload:file-readme".into(), false);
    let error = test
        .fs
        .resize_path(ino, 0, |step| {
            if step == ResizeStep::Resized {
                return Err(io::Error::from_raw_os_error(libc::EIO).into());
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(libc::EIO)
    );
    let db = Database::new(test.fs.db.path());
    recover_interrupted_writes(&db).unwrap();
    let after = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(after.state, before.state);
    assert_eq!(after.metadata.size, before.metadata.size);
    assert_eq!(after.cache_path, None);
    assert_eq!(
        recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
        0
    );
    assert!(!test.fs.upload_pool.sender.pending.lock().unwrap()["upload:file-readme"]);
}

#[test]
fn failed_resize_publication_preserves_online_file() {
    check_resize_publication(true, false, false);
}

#[test]
fn failed_resize_publication_cannot_upload_after_restart() {
    check_resize_publication(false, false, false);
}

#[test]
fn failed_resize_publication_cannot_upload_on_writer_close() {
    check_resize_publication(false, true, false);
}

#[test]
fn failed_resize_publication_survives_unavailable_rollback_and_failure_record() {
    check_resize_publication(true, false, true);
    check_resize_publication(false, false, true);
    check_resize_publication(false, true, true);
}

fn check_resize_publication(cold: bool, open: bool, reject_all: bool) {
    let mut test = TestFs::new(&format!("publish-{cold}-{open}-{reject_all}"));
    let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
    let db = Database::new(test.fs.db.path());
    let original = db.get_by_path(PATH).unwrap().unwrap();
    let remote = test.fs.backend.download("file-readme").unwrap();
    assert!(original.cache_path.is_none());
    let expected: &[u8] = if cold { b"" } else { b"NEW!!" };
    if !cold {
        let cache = test.fs.ensure_cached(&original).unwrap();
        fs::write(cache, b"NEW!!extra").unwrap();
        db.mark_dirty_with_size("file-readme", 10).unwrap();
    }
    test.fs
        .upload_pool
        .sender
        .pending
        .lock()
        .unwrap()
        .insert("upload:file-readme".into(), false);
    let writer = open.then(|| {
        let row = db.get_by_path(PATH).unwrap().unwrap();
        let (_, fh, _) = test.fs.create_overwrite_upload(row, false).unwrap();
        test.fs.change_handle_bytes(fh, 0, Some(b"NEW!!")).unwrap();
        fh
    });
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    let condition = if reject_all {
        "NEW.size != OLD.size OR NEW.state != OLD.state"
    } else {
        "NEW.size != OLD.size AND NEW.state != 'incomplete'"
    };
    conn.execute_batch(&format!(
        "CREATE TRIGGER reject_resize BEFORE UPDATE ON files
         WHEN OLD.remote_id='file-readme' AND OLD.state='writing' AND ({condition})
         BEGIN SELECT RAISE(ABORT, 'resize publication failed'); END;"
    ))
    .unwrap();
    let err = test
        .fs
        .truncate_without_handle(ino, expected.len() as u64)
        .unwrap_err();
    assert!(format!("{err:#}").contains("resize publication failed"));
    conn.execute_batch("DROP TRIGGER reject_resize").unwrap();
    let failed = db.get_by_path(PATH).unwrap().unwrap();
    let marker = failed
        .cache_path
        .map(|cache| cache.with_added_extension("twodrive-incomplete"));
    assert_eq!(
        marker.as_ref().is_some_and(|path| path.exists()),
        reject_all
    );
    if let Some(fh) = writer {
        test.fs.queue_upload_handle(fh).unwrap();
        test.fs.write_handles.remove(&fh);
    }
    let reopened = Database::new(db.path());
    recover_interrupted_writes(&reopened).unwrap();
    assert_eq!(
        recover_dirty_uploads(&reopened, test.fs.backend.as_ref()).unwrap(),
        0
    );
    assert_eq!(test.fs.backend.download("file-readme").unwrap(), remote);
    assert!(!test.fs.upload_pool.sender.pending.lock().unwrap()["upload:file-readme"]);
    assert!(!marker.is_some_and(|path| path.exists()));
    let row = reopened.get_by_path(PATH).unwrap().unwrap();
    if cold && !reject_all {
        assert_eq!(row.state, original.state);
        assert_eq!(row.metadata.size, original.metadata.size);
        assert_eq!(row.metadata.etag, original.metadata.etag);
        assert!(row.cache_path.is_none());
        return;
    }
    assert_eq!(row.state, FileState::Incomplete);
    assert_eq!(row.metadata.size, expected.len() as u64);
    assert_eq!(reopened.prune_cache(0).unwrap(), 0);
    assert_eq!(
        fs::read(row.cache_path.as_ref().unwrap()).unwrap(),
        expected
    );
    let (_, fh, _) = test.fs.create_overwrite_upload(row, true).unwrap();
    test.fs
        .change_handle_bytes(fh, 0, Some(b"complete"))
        .unwrap();
    test.fs.queue_upload_handle(fh).unwrap();
    test.fs.write_handles.remove(&fh);
    assert_eq!(
        recover_dirty_uploads(&reopened, test.fs.backend.as_ref()).unwrap(),
        1
    );
    assert_eq!(
        test.fs.backend.download("file-readme").unwrap(),
        b"complete"
    );
}

#[test]
fn failed_resize_publication_without_byte_changes_preserves_the_prior_edit() {
    let (mut test, ino, db, _) = dirty_file("publish-noop");
    test.fs
        .upload_pool
        .sender
        .pending
        .lock()
        .unwrap()
        .insert("upload:file-readme".into(), false);
    // A successful SQL execution affecting no rows is not a publication.
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER ignore_resize BEFORE UPDATE OF size ON files
         WHEN OLD.remote_id='file-readme' AND OLD.state='writing'
         BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(test.fs.truncate_without_handle(ino, 10).is_err());
    conn.execute_batch("DROP TRIGGER ignore_resize").unwrap();
    assert_eq!(
        db.get_by_path(PATH).unwrap().unwrap().state,
        FileState::Dirty
    );
    assert_eq!(
        recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
        1
    );
    assert_eq!(
        test.fs.backend.download("file-readme").unwrap(),
        b"NEW!!extra"
    );
}
