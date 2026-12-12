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
    let (mut test, ino, db, cache) = dirty_file("resize-office");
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
    assert!(db.upload_settling(&id).unwrap());
    assert_eq!(
        db.get_by_remote_id(&id).unwrap().unwrap().metadata.size,
        old_size - 5
    );
    test.fs.truncate_without_handle(ino, old_size - 5).unwrap();
    assert_eq!(cache.metadata().unwrap().len(), old_size);
    assert_eq!(crate::office::logical_size(&cache).unwrap(), old_size - 5);
    assert_eq!(crate::cache_io::read_slice(&cache, 0, 5).unwrap(), b"NEW!!");
    assert!(db.upload_settling(&id).unwrap());
    assert_eq!(
        db.get_by_remote_id(&id).unwrap().unwrap().state,
        FileState::Dirty
    );
}

#[test]
fn path_resize_io_errors_keep_pending_edits_recoverable_without_restart() {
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
        let expected: &[u8] = if fail_at == ResizeStep::Claimed {
            b"NEW!!extra"
        } else {
            b"NEW!!"
        };
        let row = db.get_by_remote_id(&id).unwrap().unwrap();
        assert_eq!(row.state, FileState::Dirty);
        assert_eq!(row.metadata.size, expected.len() as u64);
        assert_eq!(db.release_path(PATH).unwrap(), 0);
        assert_eq!(fs::read(&cache).unwrap(), expected);
        assert_eq!(
            recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
            1
        );
        let saved = db.get_by_remote_id(&id).unwrap().unwrap();
        assert_eq!(
            test.fs
                .backend
                .download(saved.cloud_remote_id.as_ref().unwrap())
                .unwrap(),
            expected
        );
    }
}
