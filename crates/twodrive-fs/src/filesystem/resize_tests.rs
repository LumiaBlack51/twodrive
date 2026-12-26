use super::*;
use crate::filesystem::writes::ResizeStep;

const PATH: &str = "/README-cloud.txt";

fn offline_edit(name: &str) -> (TestFs, u64, PathBuf) {
    let test = TestFs::new(name);
    let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
    let record = test.fs.record_for_ino(ino).unwrap();
    let cache = test.fs.ensure_cached(&record).unwrap();
    fs::write(&cache, b"NEW!!extra").unwrap();
    test.fs
        .db
        .mark_dirty_with_size(&record.metadata.remote_id, 10)
        .unwrap();
    // Keep this upload pending until the test explicitly runs the worker.
    test.fs
        .upload_pool
        .sender
        .pending
        .lock()
        .unwrap()
        .insert(format!("upload:{}", record.metadata.remote_id), false);
    (test, ino, cache)
}

#[test]
fn path_truncate_defers_release_until_new_bytes_are_confirmed() {
    let (mut test, ino, cache) = offline_edit("resize-release");
    let db = Database::new(test.fs.db.path());
    let mut released = None;
    test.fs
        .resize_path(ino, 5, |step| {
            if step == ResizeStep::Synced {
                released = Some(db.release_path(PATH)?);
            }
            Ok(())
        })
        .unwrap();
    let row = db.get_by_path(PATH).unwrap().unwrap();
    assert_eq!(
        (
            released,
            row.state,
            row.metadata.size,
            row.cache_path.as_ref(),
            cache.exists()
        ),
        (Some(0), FileState::Dirty, 5, Some(&cache), true)
    );
    assert_eq!(fs::read(&cache).unwrap(), b"NEW!!");
    assert!(
        !test
            .fs
            .backend
            .download(row.cloud_remote_id.as_deref().unwrap())
            .unwrap()
            .starts_with(b"NEW!!")
    );
    assert_eq!(db.pending_release_count(PATH).unwrap(), 1);
    assert_eq!(db.finish_pending_releases().unwrap(), 0);
    let reader = fs::File::open(&cache).unwrap();
    reader.lock_shared().unwrap();
    assert!(recover_dirty_record(&db, test.fs.backend.as_ref(), row, &mut |_, _| Ok(())).unwrap());
    let uploaded = test.fs.backend.get_metadata_by_path(PATH).unwrap().unwrap();
    assert_eq!(
        test.fs.backend.download(&uploaded.remote_id).unwrap(),
        b"NEW!!"
    );
    assert_eq!(db.finish_pending_releases().unwrap(), 0);
    drop(reader);
    assert_eq!(db.finish_pending_releases().unwrap(), 1);
    assert!(!cache.exists());
    assert_eq!(
        db.get_by_path(PATH).unwrap().unwrap().state,
        FileState::OnlineOnly
    );
}

#[test]
fn path_truncate_interruption_keeps_unconfirmed_bytes_across_restart() {
    use ResizeStep::*;
    for step in [Claimed, Resized, Synced, Published] {
        let (mut test, ino, cache) = offline_edit(&format!("resize-stop-{step:?}"));
        let db = Database::new(test.fs.db.path());
        let result = test.fs.resize_path(ino, 5, |at| {
            if at == step {
                anyhow::bail!("injected interruption");
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "injected interruption");
        let expected = if step == Claimed {
            &b"NEW!!extra"[..]
        } else {
            b"NEW!!"
        };
        assert_eq!(
            db.get_by_path(PATH).unwrap().unwrap().state,
            if step == Published {
                FileState::Dirty
            } else {
                FileState::Writing
            }
        );
        // Returning an error closed the descriptor. File locks no longer help.
        assert_eq!(db.release_path(PATH).unwrap(), 0);
        assert_eq!(db.prune_cache(0).unwrap(), 0);
        recover_interrupted_writes(&db).unwrap();
        let row = db.get_by_path(PATH).unwrap().unwrap();
        assert_eq!(row.state, FileState::Dirty);
        assert_eq!(row.metadata.size, expected.len() as u64);
        assert_eq!(row.cache_path.as_ref(), Some(&cache));
        assert_eq!(db.finish_pending_releases().unwrap(), 0);
        assert_eq!(fs::read(&cache).unwrap(), expected);
    }
}

#[test]
fn path_truncate_rejects_released_or_replaced_cache_after_open() {
    for replace in [false, true] {
        let mut test = TestFs::new(&format!("resize-lost-{replace}"));
        let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
        let record = test.fs.record_for_ino(ino).unwrap();
        let cache = test.fs.ensure_cached(&record).unwrap();
        let db = Database::new(test.fs.db.path());
        let old = cache.with_extension("original");
        let result = test.fs.resize_path(ino, 5, |step| {
            if step == ResizeStep::Opened {
                if replace {
                    fs::rename(&cache, &old)?;
                    fs::write(&cache, b"replacement")?;
                } else {
                    assert_eq!(db.release_path(PATH)?, 1);
                }
            }
            Ok(())
        });
        assert!(result.is_err());
        let row = db.get_by_path(PATH).unwrap().unwrap();
        assert_eq!(row.metadata.size, record.metadata.size);
        if replace {
            assert_eq!(fs::read(&cache).unwrap(), b"replacement");
            assert_eq!(fs::metadata(&old).unwrap().len(), record.metadata.size);
        } else {
            assert_eq!(row.state, FileState::OnlineOnly);
            assert!(row.cache_path.is_none());
            assert!(!cache.exists());
        }
    }
}

#[test]
fn path_truncate_rechecks_name_before_claim_and_publication() {
    for stop in [ResizeStep::Opened, ResizeStep::Synced] {
        let (mut test, ino, cache) = offline_edit(&format!("resize-rename-{stop:?}"));
        let db = Database::new(test.fs.db.path());
        let result = test.fs.resize_path(ino, 5, |step| {
            if step == stop {
                db.move_subtree_and_queue("file-readme", "/moved.txt")?;
            }
            Ok(())
        });
        assert!(result.is_err());
        let moved = db.get_by_path("/moved.txt").unwrap().unwrap();
        assert_eq!(moved.cache_path.as_ref(), Some(&cache));
        assert_eq!(db.release_path("/moved.txt").unwrap(), 0);
        if stop == ResizeStep::Opened {
            assert_eq!(moved.metadata.size, 10);
            assert_eq!(fs::read(cache).unwrap(), b"NEW!!extra");
        } else {
            // The publication refused the stale path, but the same identity
            // and cache now own the failed revision at their new name.
            assert_eq!(moved.metadata.size, 5);
            assert_eq!(moved.state, FileState::Incomplete);
            assert_eq!(fs::read(cache).unwrap(), b"NEW!!");
            recover_interrupted_writes(&db).unwrap();
            assert_eq!(
                recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
                0
            );
        }
    }
}

#[test]
fn path_truncate_survives_an_older_upload_and_preserves_pin() {
    let (mut test, ino, cache) = offline_edit("resize-ack");
    let db = Database::new(test.fs.db.path());
    db.mark_pinned("file-readme").unwrap();
    let old = db.get_by_path(PATH).unwrap().unwrap();
    test.fs
        .resize_path(ino, 5, |step| {
            if step == ResizeStep::Opened {
                assert!(db.begin_upload(&old)?);
            }
            if step == ResizeStep::Claimed || step == ResizeStep::Published {
                assert!(matches!(
                    fs::File::open(&cache)?.try_lock(),
                    Err(fs::TryLockError::WouldBlock)
                ));
            }
            Ok(())
        })
        .unwrap();
    let mut ack = old.metadata;
    ack.etag = "earlier-upload".into();
    let current = db
        .commit_uploaded("file-readme", PATH, &ack, &cache)
        .unwrap();
    assert_eq!(current.state, FileState::Dirty);
    assert_eq!(current.metadata.size, 5);
    assert!(current.effective_pinned());
    assert!(!db.release_record(&current).unwrap());
    assert_eq!(fs::read(&cache).unwrap(), b"NEW!!");
}

#[test]
fn path_truncate_waits_for_an_open_writer_and_keeps_exclusions_local() {
    for excluded in [false, true] {
        let (mut test, ino, cache) = offline_edit(&format!("resize-writer-{excluded}"));
        if excluded {
            test.fs.db = test.fs.db.clone().with_name_exclusions(
                twodrive_core::NameExclusions::new(vec!["README-cloud".into()]).unwrap(),
            );
        }
        let row = test.fs.record_for_ino(ino).unwrap();
        let (_, fh, _) = test.fs.create_overwrite_upload(row, false).unwrap();
        test.fs.begin_handle_write(fh).unwrap();
        test.fs.truncate_without_handle(ino, 5).unwrap();
        let db = &test.fs.db;
        assert_eq!(
            db.get_by_path(PATH).unwrap().unwrap().state,
            if excluded {
                FileState::LocalOnly
            } else {
                FileState::Writing
            }
        );
        assert!(!test.fs.upload_pool.sender.pending.lock().unwrap()["upload:file-readme"]);
        test.fs.queue_upload_handle(fh).unwrap();
        assert_eq!(
            test.fs.db.get_by_path(PATH).unwrap().unwrap().state,
            if excluded {
                FileState::LocalOnly
            } else {
                FileState::Dirty
            }
        );
        assert_eq!(
            test.fs.upload_pool.sender.pending.lock().unwrap()["upload:file-readme"],
            !excluded
        );
        assert_eq!(fs::read(cache).unwrap(), b"NEW!!");
    }
}

#[test]
fn path_truncate_cold_file_only_hydrates_for_nonzero_prefix() {
    for size in [0, 5] {
        let mut test = TestFs::new(&format!("resize-cold-{size}"));
        let ino = test.fs.inodes.ino_for_path(PATH).unwrap();
        // An explicit zero truncate must also work when no download is possible.
        if size == 0 {
            test.fs.backend.delete("file-readme").unwrap();
        }
        test.fs
            .upload_pool
            .sender
            .pending
            .lock()
            .unwrap()
            .insert("upload:file-readme".into(), false);
        test.fs.truncate_without_handle(ino, size).unwrap();
        let row = test.fs.db.get_by_path(PATH).unwrap().unwrap();
        assert_eq!(row.state, FileState::Dirty);
        assert_eq!(row.metadata.size, size);
        assert_eq!(
            fs::read(row.cache_path.unwrap()).unwrap(),
            &b"Welco"[..size as usize]
        );
    }
}

#[test]
fn path_truncate_failed_set_len_restores_pending_upload_without_restart() {
    let (mut test, ino, cache) = offline_edit("resize-failed-len");
    let before = test.fs.record_for_ino(ino).unwrap();
    // u64::MAX cannot be represented by off_t, so this never allocates space.
    let err = test.fs.truncate_without_handle(ino, u64::MAX).unwrap_err();
    assert!(err.is::<io::Error>());
    let row = test.fs.record_for_ino(ino).unwrap();
    assert_eq!(row.state, FileState::Dirty);
    assert_eq!(row.metadata, before.metadata);
    assert_eq!(row.cache_path, before.cache_path);
    assert_eq!(test.fs.db.release_path(PATH).unwrap(), 0);
    assert_eq!(fs::read(&cache).unwrap(), b"NEW!!extra");
    assert!(test.fs.upload_pool.sender.pending.lock().unwrap()["upload:file-readme"]);
    assert!(
        recover_dirty_record(&test.fs.db, test.fs.backend.as_ref(), row, &mut |_, _| Ok(
            ()
        ))
        .unwrap()
    );
    let uploaded = test.fs.backend.get_metadata_by_path(PATH).unwrap().unwrap();
    assert_eq!(
        test.fs.backend.download(&uploaded.remote_id).unwrap(),
        b"NEW!!extra"
    );
}

#[test]
fn revision_restart_only_queues_moves_for_renames_and_promoted_exclusions() {
    for case in ["content", "renamed", "promoted"] {
        let (test, ino, cache) = offline_edit(&format!("restart-{case}"));
        let original = test.fs.record_for_ino(ino).unwrap();
        assert!(test.fs.db.begin_cached_write(&original).unwrap());
        fs::write(&cache, b"new prefix").unwrap();
        match case {
            "renamed" => test
                .fs
                .db
                .move_subtree_and_queue("file-readme", "/renamed.txt")
                .unwrap(),
            "promoted" => test
                .fs
                .db
                .mark_state("file-readme", FileState::LocalOnly)
                .unwrap(),
            _ => {}
        }
        for _ in 0..2 {
            let db = Database::new(test.fs.db.path());
            recover_interrupted_writes(&db).unwrap();
            let row = db.get_by_remote_id("file-readme").unwrap().unwrap();
            assert_eq!(row.state, FileState::Dirty);
            assert_eq!(fs::read(row.cache_path.unwrap()).unwrap(), b"new prefix");
            let jobs = db.pending_metadata_operations().unwrap();
            if case == "content" {
                assert!(jobs.is_empty(), "ordinary edits must not schedule a move");
            } else {
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].local_id, "file-readme");
                assert_eq!(
                    jobs[0].path,
                    if case == "renamed" {
                        "/renamed.txt"
                    } else {
                        PATH
                    }
                );
                assert_eq!(jobs[0].kind, twodrive_core::PendingMetadataKind::Move);
            }
        }
        let row = test.fs.record_for_ino(ino).unwrap();
        assert_eq!(test.fs.db.begin_upload(&row).unwrap(), case == "content");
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
    let (mut test, ino, cache) = offline_edit(&name);
    let db = Database::new(test.fs.db.path());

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
            if step == ResizeStep::Sync {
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
            if step == ResizeStep::Sync {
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
        assert_eq!(row.metadata, original.metadata);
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
    let (mut test, ino, _) = offline_edit("publish-noop");
    let db = Database::new(test.fs.db.path());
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
