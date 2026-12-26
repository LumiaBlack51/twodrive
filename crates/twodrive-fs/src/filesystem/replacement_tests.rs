use super::*;

const SOURCE: &str = "/source.txt";
const TARGET: &str = "/target.txt";

fn pair(name: &str, bytes: &[u8]) -> (TestFs, MetadataEntry, MetadataEntry) {
    let mut test = TestFs::new(name);
    let source = test.fs.backend.upload(SOURCE, bytes.to_vec()).unwrap();
    let target = test.fs.backend.upload(TARGET, b"old".to_vec()).unwrap();
    assert_ne!(source.remote_id, target.remote_id);
    test.fs.db.upsert_metadata(&source).unwrap();
    test.fs.db.upsert_metadata(&target).unwrap();
    test.fs.refresh_child_records("/");
    (test, source, target)
}

fn replace(test: &mut TestFs) -> anyhow::Result<()> {
    // Keep both jobs out of the worker pool so recovery can run delete first.
    let (hold, _rx) = mpsc::channel();
    let sender = std::mem::replace(&mut test.fs.upload_pool.sender.sender, hold);
    let result = test.fs.rename_record(
        ROOT_INO,
        OsStr::new("source.txt"),
        ROOT_INO,
        OsStr::new("target.txt"),
    );
    test.fs.upload_pool.sender.sender = sender;
    result
}

#[test]
fn replacement_keeps_cold_source_after_delete_first_and_restart() {
    for (i, bytes) in [b"UNIQUE-S".as_slice(), b""].into_iter().enumerate() {
        let (mut test, source, target) = pair(&format!("replace-cold-{i}"), bytes);
        let row = test.fs.db.get_by_path(SOURCE).unwrap().unwrap();
        assert_eq!(row.state, FileState::OnlineOnly);
        assert!(row.cache_path.is_none());
        replace(&mut test).unwrap();

        let db = Database::new(test.fs.db.path());
        let remote = test.fs.backend.as_ref();
        assert!(db.get_by_path(SOURCE).unwrap().is_none());
        assert_eq!(recover_pending_deletes(&db, remote).unwrap(), 1);
        assert!(remote.download(&source.remote_id).is_err());
        assert_eq!(remote.download(&target.remote_id).unwrap(), b"old");

        let db = Database::new(db.path());
        recover_interrupted_writes(&db).unwrap();
        let current = db.get_by_path(TARGET).unwrap().unwrap();
        assert_eq!(current.state, FileState::Dirty);
        assert_eq!(current.cloud_remote_id.as_ref(), Some(&target.remote_id));
        assert_eq!(current.metadata.size, bytes.len() as u64);
        assert_eq!(
            fs::read(
                current
                    .cache_path
                    .expect("source deleted without replacement bytes")
            )
            .unwrap(),
            bytes
        );
        assert_eq!(db.release_path(TARGET).unwrap(), 0);
        assert_eq!(recover_dirty_uploads(&db, remote).unwrap(), 1);
        assert_eq!(remote.download(&target.remote_id).unwrap(), bytes);
        assert_eq!(recover_pending_deletes(&db, remote).unwrap(), 0);
        assert_eq!(recover_dirty_uploads(&db, remote).unwrap(), 0);
    }
}

#[test]
fn replacement_without_a_cache_is_rejected_by_the_database() {
    let (test, source, target) = pair("replace-null-cache", b"UNIQUE-S");
    let db = &test.fs.db;
    assert!(
        db.replace_file_locally(&source.remote_id, &target.remote_id, TARGET)
            .is_err()
    );
    assert_eq!(
        db.get_by_path(SOURCE).unwrap().unwrap().metadata.remote_id,
        source.remote_id
    );
    assert_eq!(
        db.get_by_path(TARGET).unwrap().unwrap().state,
        FileState::OnlineOnly
    );
    assert!(db.pending_deletes().unwrap().is_empty());
}

#[test]
fn replacement_does_not_follow_a_stale_source_or_target() {
    for change in [
        "move-source",
        "move-target",
        "edit-target",
        "swap-cache",
        "short",
        "gone",
        "busy",
    ] {
        let (test, source, target) = pair(&format!("replace-{change}"), b"UNIQUE-S");
        let db = &test.fs.db;
        let cache = test
            .fs
            .ensure_cached(&db.get_by_path(SOURCE).unwrap().unwrap())
            .unwrap();
        let old_source = db.get_by_path(SOURCE).unwrap().unwrap();
        let old_target = db.get_by_path(TARGET).unwrap().unwrap();
        let concurrent = Database::new(db.path());
        let guard = fs::File::open(&cache).unwrap();
        match change {
            "move-source" => concurrent
                .move_subtree_and_queue(&source.remote_id, "/elsewhere")
                .unwrap(),
            "move-target" => concurrent
                .move_subtree_and_queue(&target.remote_id, "/elsewhere")
                .unwrap(),
            "edit-target" => {
                let mut changed = target.clone();
                changed.etag.push_str("-v2");
                concurrent.upsert_metadata(&changed).unwrap();
            }
            "swap-cache" => {
                let new = test.root.join("different-cache");
                fs::write(&new, b"otherNEW").unwrap();
                concurrent.mark_cached(&source.remote_id, &new).unwrap();
            }
            "short" => fs::write(&cache, b"short").unwrap(),
            "gone" => fs::remove_file(&cache).unwrap(),
            "busy" => guard.lock().unwrap(),
            _ => unreachable!(),
        }
        assert!(
            db.replace_file_from_snapshot(&old_source, &old_target)
                .is_err(),
            "{change}"
        );
        assert!(db.get_by_remote_id(&source.remote_id).unwrap().is_some());
        assert!(db.get_by_remote_id(&target.remote_id).unwrap().is_some());
        assert!(db.pending_deletes().unwrap().is_empty());
        assert_eq!(
            test.fs.backend.download(&source.remote_id).unwrap(),
            b"UNIQUE-S"
        );
        assert_eq!(test.fs.backend.download(&target.remote_id).unwrap(), b"old");
    }
}

#[test]
fn replacement_stops_on_short_download_or_changed_remote_version() {
    for wrong_length in [true, false] {
        let root = test_root("replacement-download");
        fs::create_dir_all(&root).unwrap();
        let db = Database::new(root.join("db"));
        db.init().unwrap();
        let backend = EditingDownloadBackend {
            inner: MockBackend::new(),
            revision: AtomicUsize::new(0),
            wrong_length,
        };
        let source = backend.upload(SOURCE, b"UNIQUE-S".to_vec()).unwrap();
        let target = backend.upload(TARGET, b"old".to_vec()).unwrap();
        db.upsert_metadata(&backend.get_metadata(&source.remote_id).unwrap().unwrap())
            .unwrap();
        db.upsert_metadata(&target).unwrap();
        let mut fuse = TwoDriveFs::new(db.clone(), root.join("cache"), backend).unwrap();
        assert!(
            fuse.rename_record(
                ROOT_INO,
                OsStr::new("source.txt"),
                ROOT_INO,
                OsStr::new("target.txt")
            )
            .is_err()
        );
        assert!(
            db.get_by_path(SOURCE)
                .unwrap()
                .unwrap()
                .cache_path
                .is_none()
        );
        assert_eq!(
            db.get_by_path(TARGET).unwrap().unwrap().state,
            FileState::OnlineOnly
        );
        assert!(db.pending_deletes().unwrap().is_empty());
        assert_eq!(
            fuse.backend.inner.download(&source.remote_id).unwrap(),
            b"UNIQUE-S"
        );
        assert_eq!(
            fuse.backend.inner.download(&target.remote_id).unwrap(),
            b"old"
        );
        drop(fuse);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn replacement_detaches_old_target_writer_and_keeps_hot_source_bytes() {
    let (mut test, _, target) = pair("replace-hot-with-writer", b"UNIQUE-S");
    let db = test.fs.db.clone();
    let source_cache = test
        .fs
        .ensure_cached(&db.get_by_path(SOURCE).unwrap().unwrap())
        .unwrap();
    let (_, fh, _) = test
        .fs
        .create_overwrite_upload(db.get_by_path(TARGET).unwrap().unwrap(), false)
        .unwrap();
    test.fs.begin_handle_write(fh).unwrap();
    let old = test.fs.write_handles[&fh].cache_path.clone();
    replace(&mut test).unwrap();
    assert!(test.fs.write_handles[&fh].unlinked);
    write_slice(&old, 0, b"stale").unwrap();
    test.fs.queue_upload_handle(fh).unwrap();
    test.fs.write_handles.remove(&fh);
    assert_eq!(fs::read(source_cache).unwrap(), b"UNIQUE-S");
    assert_eq!(
        recover_dirty_uploads(&db, test.fs.backend.as_ref()).unwrap(),
        1
    );
    assert_eq!(
        test.fs.backend.download(&target.remote_id).unwrap(),
        b"UNIQUE-S"
    );
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3; isolated mock mount only"]
fn mounted_cold_replacement_keeps_source_bytes_and_target_cloud_id() {
    let root = test_root("mounted-replace-cold");
    let mount = root.join("mount");
    fs::create_dir_all(&mount).unwrap();
    let db = Database::new(root.join("db"));
    db.init().unwrap();
    let backend = MockBackend::new();
    let source = backend.upload(SOURCE, b"UNIQUE-S".to_vec()).unwrap();
    let target = backend.upload(TARGET, b"old".to_vec()).unwrap();
    sync_metadata(&db, &backend).unwrap();
    let fuse = TwoDriveFs::new(db.clone(), root.join("cache"), backend).unwrap();
    let remote = Arc::clone(&fuse.backend);
    let session = fuser::spawn_mount2(fuse, &mount, &[]).unwrap();
    assert!(
        db.get_by_path(SOURCE)
            .unwrap()
            .unwrap()
            .cache_path
            .is_none()
    );
    fs::rename(mount.join("source.txt"), mount.join("target.txt")).unwrap();
    assert_eq!(fs::read(mount.join("target.txt")).unwrap(), b"UNIQUE-S");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !db.pending_deletes().unwrap().is_empty()
        || db.get_by_path(TARGET).unwrap().unwrap().state != FileState::Cached
    {
        assert!(Instant::now() < deadline, "replacement failed to settle");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(remote.download(&source.remote_id).is_err());
    assert_eq!(remote.download(&target.remote_id).unwrap(), b"UNIQUE-S");
    session.join();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn replacement_invalidates_a_deferred_read_before_its_first_download() {
    let (mut test, _, _) = pair("replace-deferred-target", b"UNIQUE-S");
    let db = test.fs.db.clone();
    let target = db.get_by_path(TARGET).unwrap().unwrap();
    assert!(target.cache_path.is_none());
    let id = &target.metadata.remote_id;
    // A deferred open stores this generation before any bytes are read.
    let generation = db.download_generation(id).unwrap();
    replace(&mut test).unwrap();
    let current = test.fs.refresh_record(&target);
    assert_eq!(&current.metadata.remote_id, id);
    let read = |generation| {
        hydrate_generation(
            &db,
            &test.fs.cache_dir,
            test.fs.backend.as_ref(),
            &current,
            generation,
        )
    };
    let error = read(generation).unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error),
        Some(libc::ECANCELED)
    );
    let new_path = read(db.download_generation(id).unwrap()).unwrap();
    assert_eq!(fs::read(new_path).unwrap(), b"UNIQUE-S");
}
