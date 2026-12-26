use super::activity::unique_suffix;
use super::scan::baseline_known_folder_path;
use super::state::{
    FileSnapshot, KnownFolderRoot, KnownFolderUploadJob, LegacyState, PendingKnownFolderUpload,
};
use super::uploads::process_known_folder_uploads;
use super::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;
use twodrive_backend::CloudBackend;
use twodrive_backend::{DeltaResult, MockBackend};
use twodrive_core::{AppPaths, Config, Database};
use twodrive_core::{FileRecord, MetadataEntry};

#[derive(Debug)]
struct DelayedBackend {
    inner: MockBackend,
    active: AtomicUsize,
    attempts: AtomicUsize,
    max_active: AtomicUsize,
    replace_on_success: AtomicBool,
    slow_release: Option<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    overlap: Option<(std::sync::Mutex<usize>, std::sync::Condvar)>,
}

impl DelayedBackend {
    fn new() -> Self {
        Self {
            inner: MockBackend::new(),
            active: AtomicUsize::new(0),
            attempts: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            replace_on_success: AtomicBool::new(false),
            slow_release: None,
            overlap: None,
        }
    }
}

impl CloudBackend for DelayedBackend {
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        self.inner.list_all()
    }

    fn list_delta(&self, delta_link: Option<&str>) -> anyhow::Result<DeltaResult> {
        self.inner.list_delta(delta_link)
    }

    fn download(&self, remote_id: &str) -> anyhow::Result<Vec<u8>> {
        self.inner.download(remote_id)
    }

    fn upload(&self, path: &str, content: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        self.inner.upload(path, content)
    }

    fn upload_file_with_version(
        &self,
        path: &str,
        source_path: &Path,
        remote_id: Option<&str>,
        if_match: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        if path.contains("slow")
            && let Some(release) = &self.slow_release
        {
            release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))?;
        }
        if let Some((entered, ready)) = &self.overlap {
            let mut count = entered.lock().unwrap();
            *count += 1;
            ready.notify_all();
            let (count, _) = ready
                .wait_timeout_while(count, Duration::from_secs(15), |count| *count < 2)
                .unwrap();
            anyhow::ensure!(*count >= 2, "second upload worker never entered");
        } else {
            thread::sleep(if path.contains("slow") {
                Duration::from_millis(800)
            } else {
                Duration::from_millis(100)
            });
        }
        let result = self.inner.upload_file_with_version(
            path,
            source_path,
            remote_id,
            if_match,
            on_progress,
        );
        if result.is_ok() && self.replace_on_success.swap(false, Ordering::SeqCst) {
            fs::rename(source_path.with_extension("tmp"), source_path)?;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }

    fn create_folder(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        self.inner.create_folder(path)
    }

    fn rename(&self, remote_id: &str, new_path: &str) -> anyhow::Result<MetadataEntry> {
        self.inner.rename(remote_id, new_path)
    }

    fn delete(&self, remote_id: &str) -> anyhow::Result<()> {
        self.inner.delete(remote_id)
    }
}

pub(super) fn test_paths(name: &str) -> (PathBuf, AppPaths) {
    let root = std::env::temp_dir().join(format!(
        "twodrive-daemon-{name}-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let paths = AppPaths {
        config_dir: root.join("config"),
        config_path: root.join("config/config.toml"),
        data_dir: root.join("data"),
        cache_dir: root.join("data/cache"),
        db_path: root.join("data/test.sqlite3"),
        mount_dir: root.join("mount"),
        token_path: root.join("config/tokens.json"),
    };
    (root, paths)
}

// Exercise exclusions relative to the synthetic source, even with a hidden TMPDIR.
fn source_config(source: &Path, remote: &str) -> Config {
    let mut config = Config::default();
    config.known_folders.folders = vec![twodrive_core::KnownFolderConfig {
        local: source.to_str().unwrap().to_owned(),
        remote: remote.to_owned(),
    }];
    config
}

#[test]
fn restart_retries_changed_backup_without_caching_or_propagating_deletion() {
    let (root, paths) = test_paths("retry-changed-backup");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = twodrive_backend::MockBackend::new();
    let source = root.join("source");
    fs::create_dir_all(&source).unwrap();
    let config = source_config(&source, "/Pictures");
    let file = source.join("photo.bin");
    fs::write(&file, b"old").unwrap();
    let mut state = KnownFolderState::default();
    state.pending.insert(
        (
            file.to_string_lossy().into_owned(),
            "/Pictures/photo.bin".into(),
        ),
        FileSnapshot::from_metadata(&fs::metadata(&file).unwrap()),
    );
    state.save(&paths.data_dir).unwrap();
    fs::write(&file, b"new content after interruption").unwrap();
    let mut state = KnownFolderState::load(
        &paths.data_dir,
        &configured_known_folders(&config, &paths).unwrap(),
    )
    .unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert!(state.pending.is_empty());
    let record = db.get_by_path("/Pictures/photo.bin").unwrap().unwrap();
    assert_eq!(
        backend
            .download(record.cloud_remote_id.as_deref().unwrap())
            .unwrap(),
        b"new content after interruption"
    );
    assert!(record.cache_path.is_none());
    assert_eq!(fs::read_dir(&paths.cache_dir).unwrap().count(), 0);
    fs::remove_file(&file).unwrap();
    sync_known_folder_root(
        &paths,
        &backend,
        &db,
        &config,
        &KnownFolderRoot {
            local: source,
            remote: "/Pictures".into(),
        },
        &mut state,
    )
    .unwrap();
    assert!(
        backend
            .get_metadata_by_path("/Pictures/photo.bin")
            .unwrap()
            .is_some()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn known_folder_state_persists_pending_uploads() {
    let (root, paths) = test_paths("pending-state");
    let mut state = KnownFolderState::default();
    let key = ("/local/a.txt".to_string(), "/remote/a.txt".to_string());
    state.pending.insert(
        key.clone(),
        FileSnapshot {
            size: 12,
            modified_unix: 34,
            modified_nanos: 0,
            change_stamp: None,
        },
    );
    state.save(&paths.data_dir).unwrap();
    let loaded = KnownFolderState::load(&paths.data_dir, &[]).unwrap();
    assert_eq!(loaded.pending.get(&key).unwrap().size, 12);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn mount_source_is_not_uploaded_into_itself() {
    let (root, paths) = test_paths("mount-source");
    paths.ensure().unwrap();
    fs::write(
        paths.mount_dir.join("photo.bin"),
        b"do not upload a mounted copy",
    )
    .unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    let mut state = KnownFolderState::default();
    sync_known_folder_root(
        &paths,
        &backend,
        &db,
        &Config::default(),
        &KnownFolderRoot {
            local: paths.mount_dir.clone(),
            remote: "/Pictures".into(),
        },
        &mut state,
    )
    .unwrap();
    assert!(
        backend
            .get_metadata_by_path("/Pictures/photo.bin")
            .unwrap()
            .is_none()
    );
    assert!(state.files.is_empty());
    assert!(state.pending.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_pending_known_folder_file_is_pruned() {
    let (root, paths) = test_paths("missing-pending");
    paths.ensure().unwrap();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let config = source_config(&source, "/Known");
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let missing = source.join("no-longer-present.txt");
    let key = (
        missing.to_string_lossy().into_owned(),
        "/Known/no-longer-present.txt".into(),
    );
    let mut state = KnownFolderState::default();
    let snapshot = FileSnapshot {
        size: 5,
        modified_unix: 10,
        modified_nanos: 0,
        change_stamp: None,
    };
    state.files.insert(key.clone(), snapshot.clone());
    state.pending.insert(key.clone(), snapshot);
    state.save(&paths.data_dir).unwrap();
    retry_known_folder_uploads(&paths, &MockBackend::new(), &db, &config, &mut state).unwrap();
    assert!(!state.pending.contains_key(&key));
    assert!(!state.files.contains_key(&key));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn first_start_baseline_preserves_tracked_snapshots_and_adds_history() {
    let (root, _paths) = test_paths("baseline");
    let source = root.join("source");
    fs::create_dir_all(&source).unwrap();
    let tracked = source.join("tracked.txt");
    let historical = source.join("historical.txt");
    fs::write(&tracked, b"changed since last upload").unwrap();
    fs::write(&historical, b"old local history").unwrap();

    let mut config = Config::default();
    config.known_folders.exclude_suffixes = vec![".tmp".to_string()];
    let mut state = KnownFolderState::default();
    let old_snapshot = FileSnapshot {
        size: 3,
        modified_unix: 4,
        modified_nanos: 0,
        change_stamp: None,
    };
    state.files.insert(
        (
            tracked.to_string_lossy().into_owned(),
            "/Test/tracked.txt".into(),
        ),
        old_snapshot.clone(),
    );

    baseline_known_folder_path(
        &config,
        &KnownFolderRoot {
            local: source,
            remote: "/Test".into(),
        },
        &mut state,
    )
    .unwrap();

    assert_eq!(
        state.files.get(&(
            tracked.to_string_lossy().into_owned(),
            "/Test/tracked.txt".into()
        )),
        Some(&old_snapshot)
    );
    assert_eq!(
        state.files.get(&(
            historical.to_string_lossy().into_owned(),
            "/Test/historical.txt".into()
        )),
        Some(&FileSnapshot::from_metadata(
            &fs::metadata(&historical).unwrap()
        ))
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn known_folder_small_files_upload_concurrently() {
    let (root, paths) = test_paths("parallel");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let mut backend = DelayedBackend::new();
    // Observe two actual concurrent calls, independent of CI scheduling and
    // SQLite fsync latency; a serial implementation times out and fails.
    backend.overlap = Some((std::sync::Mutex::new(0), std::sync::Condvar::new()));
    let source_dir = root.join(".source");
    let mut config = source_config(&source_dir, "/Parallel");
    config.power.ac_upload_concurrency = 4;
    let mut state = KnownFolderState::default();
    fs::create_dir_all(&source_dir).unwrap();
    let mut jobs = Vec::new();
    for index in 0..4 {
        let local_path = source_dir.join(format!("small-{index}.txt"));
        fs::write(&local_path, format!("small-{index}")).unwrap();
        jobs.push(KnownFolderUploadJob {
            snapshot: FileSnapshot::from_metadata(&fs::metadata(&local_path).unwrap()),
            local_path,
            remote_path: format!("/Parallel/small-{index}.txt"),
        });
    }

    process_known_folder_uploads(&paths, &backend, &db, &config, jobs, &mut state).unwrap();

    assert!(state.pending.is_empty());
    assert_eq!(state.files.len(), 4);
    assert!(backend.max_active.load(Ordering::SeqCst) >= 2);
    for index in 0..4 {
        let record: FileRecord = db
            .get_by_path(&format!("/Parallel/small-{index}.txt"))
            .unwrap()
            .unwrap();
        assert_eq!(record.metadata.size, format!("small-{index}").len() as u64);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn completed_known_folder_job_is_persisted_while_slower_job_runs() {
    let (root, paths) = test_paths("incremental-results");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let source_dir = root.join("source");
    let mut config = source_config(&source_dir, "/Parallel");
    config.power.ac_upload_concurrency = 2;
    fs::create_dir_all(&source_dir).unwrap();
    let fast_path = source_dir.join("fast.txt");
    let slow_path = source_dir.join("slow.txt");
    fs::write(&fast_path, b"fast").unwrap();
    fs::write(&slow_path, b"slow").unwrap();
    let jobs = vec![
        KnownFolderUploadJob {
            snapshot: FileSnapshot::from_metadata(&fs::metadata(&fast_path).unwrap()),
            local_path: fast_path.clone(),
            remote_path: "/Parallel/fast.txt".to_string(),
        },
        KnownFolderUploadJob {
            snapshot: FileSnapshot::from_metadata(&fs::metadata(&slow_path).unwrap()),
            local_path: slow_path.clone(),
            remote_path: "/Parallel/slow.txt".to_string(),
        },
    ];
    let worker_paths = paths.clone();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        // Deliberately exceed the old 500ms polling window to model a busy CI runner.
        thread::sleep(Duration::from_millis(600));
        let mut backend = DelayedBackend::new();
        backend.slow_release = Some(std::sync::Mutex::new(release_rx));
        let mut state = KnownFolderState::default();
        process_known_folder_uploads(&worker_paths, &backend, &db, &config, jobs, &mut state)
            .map(|()| state)
    });

    let fast_key = (
        fast_path.to_string_lossy().into_owned(),
        "/Parallel/fast.txt".into(),
    );
    let slow_key = (
        slow_path.to_string_lossy().into_owned(),
        "/Parallel/slow.txt".into(),
    );
    let mut observed_incremental_commit = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if let Ok(state) = KnownFolderState::load(&paths.data_dir, &[])
            && state.files.contains_key(&fast_key)
            && !state.pending.contains_key(&fast_key)
            && state.pending.contains_key(&slow_key)
        {
            observed_incremental_commit = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Release and join even when the observation failed; never leave a detached upload thread.
    let _ = release_tx.send(());
    let final_state = worker.join().unwrap().unwrap();
    assert!(
        observed_incremental_commit,
        "the fast result should be durable before the slow upload finishes"
    );
    assert!(final_state.pending.is_empty());
    assert_eq!(final_state.files.len(), 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dependency_subtree_is_excluded_from_scan_events_and_old_queue() {
    let (root, paths) = test_paths("excluded-dependencies");
    paths.ensure().unwrap();
    let source = root.join("source");
    let dependency = source.join("app/node_modules/pkg/index.js");
    fs::create_dir_all(dependency.parent().unwrap()).unwrap();
    fs::write(&dependency, b"dependency").unwrap();
    let source_file = source.join("app/index.js");
    fs::write(&source_file, b"source").unwrap();
    let config = source_config(&source, "/Code");
    let mapping = KnownFolderRoot {
        local: source,
        remote: "/Code".into(),
    };
    let mut state = KnownFolderState::default();
    let mut jobs = Vec::new();
    super::scan::collect_local_path(&config, &mapping, &mapping.local, &mut state, &mut jobs)
        .unwrap();
    assert_eq!(
        jobs.len(),
        1,
        "recursive scan must prune dependency subtrees"
    );
    assert_eq!(jobs[0].local_path, source_file);
    let event = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
        .add_path(dependency.clone());
    let mut pending = HashSet::new();
    assert!(!queue_addition_event(
        &event,
        &[mapping],
        &config,
        &mut pending
    ));
    let snapshot = FileSnapshot::from_metadata(&fs::metadata(&dependency).unwrap());
    state.pending.insert(
        (
            dependency.to_string_lossy().into_owned(),
            "/Code/app/node_modules/pkg/index.js".into(),
        ),
        snapshot,
    );
    state.save(&paths.data_dir).unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert!(
        backend
            .get_metadata_by_path("/Code/app/node_modules/pkg/index.js")
            .unwrap()
            .is_none(),
        "legacy queued exclusions must not upload"
    );
    assert!(dependency.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hidden_ancestor_event_cannot_bypass_scan_filter() {
    let mapping = KnownFolderRoot {
        local: "/source".into(),
        remote: "/Code".into(),
    };
    let event = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
        .add_path("/source/app/.git/objects/abc".into());
    assert!(!queue_addition_event(
        &event,
        &[mapping],
        &Config::default(),
        &mut HashSet::new()
    ));
}

#[test]
fn event_burst_coalesces_and_has_a_fixed_pending_bound() {
    let mappings = [KnownFolderRoot {
        local: "/source".into(),
        remote: "/Code".into(),
    }];
    let mut pending = HashSet::new();
    for index in 0..4096 {
        let event = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
            .add_path(format!("/source/app/{index}.txt").into());
        queue_addition_event(&event, &mappings, &Config::default(), &mut pending);
        assert!(pending.len() <= 1024, "pending events must be bounded");
    }
    let event = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::Folder))
        .add_path("/source".into());
    queue_addition_event(&event, &mappings, &Config::default(), &mut pending);
    assert_eq!(pending, HashSet::from([PathBuf::from("/source")]));
}

#[derive(Debug)]
struct ExistingDirectoryBackend {
    inner: MockBackend,
    creates: AtomicUsize,
    lookups: AtomicUsize,
}

impl CloudBackend for ExistingDirectoryBackend {
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        self.inner.list_all()
    }
    fn download(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        self.inner.download(id)
    }
    fn upload(&self, path: &str, data: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        self.inner.upload(path, data)
    }
    fn create_folder(&self, _path: &str) -> anyhow::Result<MetadataEntry> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("HTTP 409 code=nameAlreadyExists");
    }
    fn get_metadata_by_path(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        self.inner.get_metadata_by_path(path)
    }
    fn rename(&self, id: &str, path: &str) -> anyhow::Result<MetadataEntry> {
        self.inner.rename(id, path)
    }
    fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.inner.delete(id)
    }
}

#[test]
fn existing_remote_directory_is_resolved_once_and_file_is_rejected() {
    let (root, paths) = test_paths("existing-remote-directory");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = ExistingDirectoryBackend {
        inner: MockBackend::new(),
        creates: AtomicUsize::new(0),
        lookups: AtomicUsize::new(0),
    };
    backend.inner.create_folder("/Code").unwrap();
    for _ in 0..8 {
        super::uploads::ensure_remote_dir(&backend, &db, "/Code").unwrap();
    }
    assert_eq!(backend.lookups.load(Ordering::SeqCst), 1);
    assert!(backend.creates.load(Ordering::SeqCst) <= 1);
    backend.inner.upload("/occupied", b"file".to_vec()).unwrap();
    assert!(super::uploads::ensure_remote_dir(&backend, &db, "/occupied/child").is_err());
    assert!(db.get_by_path("/occupied/child").unwrap().is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_state_migration_and_incremental_completion_preserve_unrelated_rows() {
    let (root, paths) = test_paths("state-migration");
    paths.ensure().unwrap();
    let mut legacy = LegacyState {
        baseline_initialized: true,
        ..LegacyState::default()
    };
    for index in 0..1000 {
        legacy.files.insert(
            format!("/source/old-{index}"),
            FileSnapshot {
                size: 10,
                modified_unix: 20,
                modified_nanos: 0,
                change_stamp: None,
            },
        );
    }
    let local = "/source/new".to_string();
    let snapshot = FileSnapshot {
        size: 30,
        modified_unix: 40,
        modified_nanos: 0,
        change_stamp: None,
    };
    legacy.pending.insert(
        local.clone(),
        PendingKnownFolderUpload {
            remote_path: "/remote/new".into(),
            snapshot: snapshot.clone(),
        },
    );
    let original = serde_json::to_vec(&legacy).unwrap();
    fs::write(paths.data_dir.join("known-folders-state.json"), &original).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &[]).unwrap();
    assert!(state.baseline_initialized);
    assert_eq!(state.files.len(), 1000);
    let local = (local, "/remote/new".into());
    let before = state.storage.as_ref().unwrap().total_changes();
    state
        .complete_upload(local.clone(), snapshot.clone())
        .unwrap();
    let changed = state.storage.as_ref().unwrap().total_changes() - before;
    assert_eq!(
        changed, 2,
        "completion must change only its snapshot and queue row"
    );
    assert_eq!(
        fs::read(paths.data_dir.join("known-folders-state.json")).unwrap(),
        original
    );
    drop(state);
    let state = KnownFolderState::load(&paths.data_dir, &[]).unwrap();
    assert_eq!(state.files.get(&local), Some(&snapshot));
    assert!(state.pending.is_empty());
    assert_eq!(state.files.len(), 1001);
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rate_limited_uploads_survive_restart_and_retry_latest_source() {
    let (root, paths) = test_paths("deferred-upload-rate");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let mut config = source_config(&source, "/Downloads/project");
    config.known_folders.max_project_uploads_per_window = 2;
    let mut state = KnownFolderState::default();
    config.known_folders.upload_rate_roots = vec![root.to_string_lossy().into_owned()];
    for generation in 0..3 {
        let mut jobs = Vec::new();
        for index in 0..4 {
            let local = source.join(format!("{index}.txt"));
            fs::write(&local, vec![b'a'; 8 + generation]).unwrap();
            jobs.push(KnownFolderUploadJob {
                snapshot: FileSnapshot::from_metadata(&fs::metadata(&local).unwrap()),
                local_path: local,
                remote_path: format!("/Downloads/project/{index}.txt"),
            });
        }
        process_known_folder_uploads(&paths, &backend, &db, &config, jobs, &mut state).unwrap();
        if generation < 2 {
            assert!(
                state.pending.is_empty(),
                "first uploads and ordinary first edits must remain unrestricted"
            );
        }
    }
    assert_eq!(state.files.len(), 4);
    assert_eq!(state.pending.len(), 2);
    assert_eq!(
        KnownFolderState::load(&paths.data_dir, &[])
            .unwrap()
            .pending
            .len(),
        2
    );
    let (local, remote) = state
        .pending
        .iter()
        .next()
        .map(|(key, _)| key.clone())
        .unwrap();
    fs::write(&local, b"latest contents while deferred").unwrap();
    // Reload the durable queue rather than depending on runner disk speed and
    // a one-second wall-clock window. Sliding expiry is tested with virtual time.
    drop(state);
    let mut state = KnownFolderState::load(
        &paths.data_dir,
        &configured_known_folders(&config, &paths).unwrap(),
    )
    .unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert!(state.pending.is_empty());
    let uploaded = backend.get_metadata_by_path(&remote).unwrap().unwrap();
    assert_eq!(
        backend.download(&uploaded.remote_id).unwrap(),
        b"latest contents while deferred"
    );
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn same_second_same_size_changes_have_distinct_snapshots() {
    let (root, paths) = test_paths("subsecond-save");
    paths.ensure().unwrap();
    let local = root.join("code.txt");
    let mut snapshots = Vec::new();
    for nanos in [100_000_000, 200_000_000] {
        fs::write(&local, b"same size").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&local)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + Duration::new(1_790_000_000, nanos)),
            )
            .unwrap();
        snapshots.push(FileSnapshot::from_metadata(&fs::metadata(&local).unwrap()));
    }
    assert_eq!(
        (snapshots[0].size, snapshots[0].modified_unix),
        (snapshots[1].size, snapshots[1].modified_unix)
    );
    assert_ne!(snapshots[0], snapshots[1]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn watcher_ingress_drops_exclusions_and_marks_both_overflow_kinds() {
    use super::events::{MAX_PENDING_PATHS, enqueue_watch_event};
    use std::sync::atomic::AtomicBool;
    let config = Config::default();
    let roots = [KnownFolderRoot {
        local: "/source".into(),
        remote: "/Code".into(),
    }];
    let (tx, rx) = std::sync::mpsc::sync_channel(MAX_PENDING_PATHS);
    let overflow = AtomicBool::new(false);
    let create = |path: PathBuf| {
        notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
            .add_path(path)
    };
    enqueue_watch_event(
        &tx,
        &overflow,
        &roots,
        &config,
        Ok(create("/source/node_modules/pkg/index.js".into())),
    );
    assert!(rx.try_recv().is_err());
    for index in 0..MAX_PENDING_PATHS + 1 {
        enqueue_watch_event(
            &tx,
            &overflow,
            &roots,
            &config,
            Ok(create(format!("/source/{index}").into())),
        );
    }
    assert!(overflow.swap(false, Ordering::AcqRel));
    assert_eq!(rx.try_iter().count(), MAX_PENDING_PATHS);
    enqueue_watch_event(
        &tx,
        &overflow,
        &roots,
        &config,
        Ok(notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan)),
    );
    assert!(overflow.load(Ordering::Acquire));
    let save = notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Content,
    )))
    .add_path("/source/code.rs".into());
    assert!(queue_addition_event(
        &save,
        &roots,
        &config,
        &mut HashSet::new()
    ));
}

#[test]
fn regex_filename_is_excluded_from_scan_events_and_old_queue() {
    let (root, paths) = test_paths("excluded-regex");
    paths.ensure().unwrap();
    let source = root.join("source");
    let dependency = source.join("app/notes.SCRATCH");
    fs::create_dir_all(dependency.parent().unwrap()).unwrap();
    fs::write(&dependency, b"dependency").unwrap();
    let source_file = source.join("app/index.js");
    fs::write(&source_file, b"source").unwrap();
    let mut config = source_config(&source, "/Code");
    config.sync.exclude_name_regexes =
        twodrive_core::NameExclusions::new(vec![r"(?i)\.scratch$".into()]).unwrap();
    let mapping = KnownFolderRoot {
        local: source,
        remote: "/Code".into(),
    };
    let mut state = KnownFolderState::default();
    let mut jobs = Vec::new();
    super::scan::collect_local_path(&config, &mapping, &mapping.local, &mut state, &mut jobs)
        .unwrap();
    assert_eq!(
        jobs.len(),
        1,
        "recursive scan must prune dependency subtrees"
    );
    assert_eq!(jobs[0].local_path, source_file);
    let event = notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File))
        .add_path(dependency.clone());
    let mut pending = HashSet::new();
    assert!(!queue_addition_event(
        &event,
        &[mapping],
        &config,
        &mut pending
    ));
    let snapshot = FileSnapshot::from_metadata(&fs::metadata(&dependency).unwrap());
    state.pending.insert(
        (
            dependency.to_string_lossy().into_owned(),
            "/Code/app/notes.SCRATCH".into(),
        ),
        snapshot,
    );
    state.save(&paths.data_dir).unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert!(
        backend
            .get_metadata_by_path("/Code/app/notes.SCRATCH")
            .unwrap()
            .is_none(),
        "legacy queued exclusions must not upload"
    );
    assert!(dependency.exists());
    fs::remove_dir_all(root).unwrap();
}

fn check_mapping_after_restart(new_source: bool, destination: &str, completed: bool) {
    let (root, paths) = test_paths("mapping-restart");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    let a = root.join("A");
    let b = root.join("B");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let file = a.join("report.txt");
    fs::write(&file, b"v1").unwrap();
    let mut state = KnownFolderState {
        baseline_initialized: true,
        ..Default::default()
    };
    let job = KnownFolderUploadJob {
        local_path: file.clone(),
        remote_path: "/Old/report.txt".into(),
        snapshot: FileSnapshot::from_metadata(&fs::metadata(&file).unwrap()),
    };
    if completed {
        process_known_folder_uploads(
            &paths,
            &backend,
            &db,
            &source_config(&a, "/Old"),
            vec![job],
            &mut state,
        )
        .unwrap();
    } else {
        state.queue_uploads(&paths.data_dir, &[job]).unwrap();
        fs::write(&file, b"v2 after remap").unwrap();
    }
    drop(state);
    let config = source_config(if new_source { &b } else { &a }, destination);
    let roots = configured_known_folders(&config, &paths).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    let read = |name: &str| {
        backend
            .get_metadata_by_path(name)
            .unwrap()
            .map(|entry| backend.download(&entry.remote_id).unwrap())
    };
    let expected = if completed {
        Some(b"v1".to_vec())
    } else if !new_source && destination == "/Old" {
        Some(b"v2 after remap".to_vec())
    } else {
        None
    };
    let old = read("/Old/report.txt");
    let mut jobs = Vec::new();
    super::scan::collect_local_path(&config, &roots[0], &roots[0].local, &mut state, &mut jobs)
        .unwrap();
    let retarget = !new_source && destination == "/New";
    assert_eq!((old, jobs.len()), (expected, usize::from(retarget)));
    process_known_folder_uploads(&paths, &backend, &db, &config, jobs, &mut state).unwrap();
    if retarget {
        assert_eq!(read("/New/report.txt"), Some(fs::read(&file).unwrap()));
    }
    drop(state);
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert_eq!(
        state.pending.len(),
        usize::from(!completed && (retarget || new_source))
    );
    let mut jobs = Vec::new();
    super::scan::collect_local_path(&config, &roots[0], &roots[0].local, &mut state, &mut jobs)
        .unwrap();
    assert!(jobs.is_empty());
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn mapping_restart_changed_source_pauses_old_job() {
    check_mapping_after_restart(true, "/Old", false);
}

#[test]
fn mapping_restart_changed_destination_scans_new_target() {
    check_mapping_after_restart(false, "/New", false);
}

#[test]
fn mapping_restart_unchanged_retries_latest_once() {
    check_mapping_after_restart(false, "/Old", false);
}

#[test]
fn mapping_restart_completed_snapshot_does_not_mask_new_target() {
    check_mapping_after_restart(false, "/New", true);
}

#[test]
fn mapping_restart_migrates_legacy_sqlite_once_and_keeps_paused_work() {
    let (root, paths) = test_paths("legacy-mapping");
    paths.ensure().unwrap();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let file = source.join("queued");
    let history = source.join("history");
    fs::write(&file, b"same signature").unwrap();
    fs::write(&history, b"old history").unwrap();
    let conn =
        rusqlite::Connection::open(paths.data_dir.join("known-folders-state.sqlite3")).unwrap();
    conn.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value INTEGER);
        INSERT INTO settings VALUES ('baseline',1);
        CREATE TABLE files(local TEXT PRIMARY KEY,size INTEGER,modified INTEGER,nanos INTEGER);
        CREATE TABLE pending(local TEXT PRIMARY KEY,remote TEXT,size INTEGER,modified INTEGER,nanos INTEGER);").unwrap();
    for path in [&file, &history] {
        let snap = FileSnapshot::from_metadata(&fs::metadata(path).unwrap());
        conn.execute(
            "INSERT INTO files VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![
                path.to_string_lossy(),
                snap.size,
                snap.modified_unix,
                snap.modified_nanos
            ],
        )
        .unwrap();
    }
    conn.execute("INSERT INTO pending SELECT local, '/Old/queued',size,modified,nanos FROM files WHERE local=?1",[file.to_string_lossy()]).unwrap();
    drop(conn);
    let config = source_config(&source, "/New");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state).unwrap();
    assert!(
        backend
            .get_metadata_by_path("/New/queued")
            .unwrap()
            .is_some()
    );
    assert!(
        backend
            .get_metadata_by_path("/Old/queued")
            .unwrap()
            .is_none()
    );
    assert!(
        backend
            .get_metadata_by_path("/New/history")
            .unwrap()
            .is_none()
    );
    drop(state);
    let config = source_config(&source, "/Old");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    assert_eq!(state.pending.len(), 1);
    assert_eq!(state.files.len(), 3);
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert!(state.pending.is_empty());
    assert!(
        backend
            .get_metadata_by_path("/Old/queued")
            .unwrap()
            .is_some()
    );
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[cfg(unix)]
fn mapping_restart_does_not_follow_replaced_ancestor_or_prune_disconnected_source() {
    let (root, paths) = test_paths("paused-retry");
    paths.ensure().unwrap();
    let source = root.join("source");
    let sub = source.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let file = sub.join("file");
    fs::write(&file, b"original").unwrap();
    let config = source_config(&source, "/Old");
    let mut state = KnownFolderState::default();
    let job = KnownFolderUploadJob {
        local_path: file.clone(),
        remote_path: "/Old/sub/file".into(),
        snapshot: FileSnapshot::from_metadata(&fs::metadata(&file).unwrap()),
    };
    state.queue_uploads(&paths.data_dir, &[job]).unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    fs::rename(&sub, root.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), &sub).unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert_eq!(state.pending.len(), 1);
    let watched = configured_known_folders(&config, &paths).unwrap();
    fs::rename(&source, root.join("detached")).unwrap();
    let events = HashSet::from([file]);
    sync_known_folder_paths(
        &paths, &backend, &db, &config, &watched, &events, &mut state,
    )
    .unwrap();
    drop(state);
    let mut state = KnownFolderState::load(&paths.data_dir, &[]).unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    assert_eq!(state.pending.len(), 1);
    assert!(
        backend
            .get_metadata_by_path("/Old/sub/file")
            .unwrap()
            .is_none()
    );
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_seconds_wait_for_ready_source_without_masking_a_precise_change() {
    let (root, paths) = test_paths("deferred-precision");
    paths.ensure().unwrap();
    let source = root.join("restored");
    let history = source.join("old");
    let precise = source.join("precise");
    let data = serde_json::json!({
        "baseline_initialized":true,
        "files":{
            history.to_str().unwrap(): {"size":1,"modified_unix":1_790_000_000},
            precise.to_str().unwrap(): {"size":1,"modified_unix":1_790_000_000,"modified_nanos":0}
        }
    });
    fs::write(
        paths.data_dir.join("known-folders-state.json"),
        data.to_string(),
    )
    .unwrap();
    drop(KnownFolderState::load(&paths.data_dir, &[]).unwrap());
    fs::create_dir(&source).unwrap();
    for file in [&history, &precise] {
        fs::write(file, b"x").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(file)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(
                    std::time::UNIX_EPOCH + Duration::new(1_790_000_000, 100_000_000),
                ),
            )
            .unwrap();
    }
    let config = source_config(&source, "/Restored");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    let mut jobs = Vec::new();
    super::scan::collect_local_path(&config, &roots[0], &source, &mut state, &mut jobs).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].local_path, precise);
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn overlapping_watch_roots_dispatch_each_destination_once() {
    let (root, paths) = test_paths("overlapping-roots");
    paths.ensure().unwrap();
    let source = root.join("A");
    let sub = source.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let file = sub.join("file");
    fs::write(&file, b"contents").unwrap();
    let mut config = source_config(&source, "/Old");
    for remote in ["/Old/sub", "/New"] {
        config
            .known_folders
            .folders
            .push(twodrive_core::KnownFolderConfig {
                local: sub.to_string_lossy().into_owned(),
                remote: remote.into(),
            });
    }
    let roots = configured_known_folders(&config, &paths).unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = DelayedBackend::new();
    let mut state = KnownFolderState::default();
    sync_known_folder_paths(
        &paths,
        &backend,
        &db,
        &config,
        &roots,
        &HashSet::from([file]),
        &mut state,
    )
    .unwrap();
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(state.files.len(), 2);
    assert!(state.pending.is_empty());
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
fn save_with_fixed_time(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + Duration::new(1_750_000_000, 123_456_789)),
        )
        .unwrap();
}

#[cfg(unix)]
#[test]
fn preserved_time_replacement_and_in_place_edit_reach_events_and_restart_scan() {
    use std::os::unix::fs::MetadataExt;
    let (root, paths) = test_paths("preserved-time");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = DelayedBackend::new();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let config = source_config(&source, "/Reports");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let file = source.join("report.txt");
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    let mut observed = Vec::new();
    for (data, replace, event) in [
        (b"old", false, false),
        (b"one", true, true),
        (b"two", true, false),
        (b"new", false, false),
    ] {
        if replace {
            let temp = source.join("replacement");
            save_with_fixed_time(&temp, data);
            assert_ne!(
                fs::metadata(&file).unwrap().ino(),
                fs::metadata(&temp).unwrap().ino()
            );
            fs::rename(temp, &file).unwrap();
        } else {
            save_with_fixed_time(&file, data);
        }
        if event {
            sync_known_folder_paths(
                &paths,
                &backend,
                &db,
                &config,
                &roots,
                &HashSet::from([file.clone()]),
                &mut state,
            )
            .unwrap();
            assert_eq!(
                backend.attempts.load(Ordering::SeqCst),
                2,
                "the event alone must upload the replacement"
            );
        }
        drop(state);
        let mut loaded = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
        sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut loaded).unwrap();
        let id = backend
            .get_metadata_by_path("/Reports/report.txt")
            .unwrap()
            .unwrap()
            .remote_id;
        observed.push((
            backend.attempts.load(Ordering::SeqCst),
            backend.download(&id).unwrap(),
        ));
        state = loaded;
    }
    drop(state);
    fs::remove_dir_all(root).unwrap();
    assert_eq!(
        observed,
        vec![
            (1, b"old".to_vec()),
            (2, b"one".to_vec()),
            (3, b"two".to_vec()),
            (4, b"new".to_vec())
        ]
    );
}

#[cfg(unix)]
#[test]
fn unreadable_subtree_does_not_stop_baseline_scan_or_event_dispatch() {
    use std::os::unix::fs::PermissionsExt;
    let (root, paths) = test_paths("partial-scan");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = DelayedBackend::new();
    let source = root.join("source");
    let second = root.join("second");
    let sub = source.join("unreadable");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir(&second).unwrap();
    let file = source.join("report.txt");
    let other = second.join("other.txt");
    fs::write(&file, b"history").unwrap();
    let mut config = source_config(&source, "/Reports");
    config
        .known_folders
        .folders
        .push(twodrive_core::KnownFolderConfig {
            local: second.to_string_lossy().into_owned(),
            remote: "/Other".to_owned(),
        });
    let roots = configured_known_folders(&config, &paths).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&sub).is_ok() {
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(root).unwrap();
        eprintln!("permission test requires an unprivileged user");
        return;
    }
    let baseline = baseline_known_folder_path(&config, &roots[0], &mut state);
    let baseline_files = state.files.len();
    fs::write(&file, b"first edit").unwrap();
    let full = sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state);
    fs::write(&file, b"next change").unwrap();
    fs::write(&other, b"another source").unwrap();
    let events = sync_known_folder_paths(
        &paths,
        &backend,
        &db,
        &config,
        &roots,
        &HashSet::from([sub.clone(), file, other]),
        &mut state,
    );
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    drop(state);
    fs::remove_dir_all(root).unwrap();
    assert_eq!(
        (
            baseline.is_ok(),
            baseline_files,
            full.is_ok(),
            events.is_ok(),
            backend.attempts.load(Ordering::SeqCst)
        ),
        (true, 1, true, true, 3),
    );
}

#[cfg(unix)]
#[test]
fn unreadable_subtree_resumes_partial_baseline_without_swallowing_changes_or_jobs() {
    use std::os::unix::fs::PermissionsExt;
    let (root, paths) = test_paths("resume-scan");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = MockBackend::new();
    let source = root.join("source");
    let sub = source.join("blocked");
    fs::create_dir_all(&sub).unwrap();
    let history = sub.join("history");
    let queued = sub.join("queued");
    let edit = sub.join("edit");
    for file in [&history, &queued, &edit] {
        save_with_fixed_time(file, b"old");
    }
    let config = source_config(&source, "/Reports");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    state
        .queue_uploads(
            &paths.data_dir,
            &[KnownFolderUploadJob {
                local_path: queued.clone(),
                remote_path: "/Reports/blocked/queued".into(),
                snapshot: FileSnapshot::from_metadata(&fs::metadata(&queued).unwrap()),
            }],
        )
        .unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&sub).is_ok() {
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(root).unwrap();
        eprintln!("permission test requires an unprivileged user");
        return;
    }
    initialize_baseline(&paths, &config, &roots, &mut state).unwrap();
    drop(state);
    let added = source.join("new");
    fs::write(&added, b"new").unwrap();
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    initialize_baseline(&paths, &config, &roots, &mut state).unwrap();
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    scan::retry_failed_scans(&paths, &backend, &db, &config, &roots, &mut state).unwrap();
    let warnings = || {
        twodrive_core::known_folder_diagnostics(&config, &paths).unwrap()[0]
            .warnings
            .iter()
            .any(|w| w.contains("Incomplete scan"))
    };
    let before = (
        state.baseline_initialized,
        state.files.len(),
        state.pending.len(),
        warnings(),
    );
    let mut watcher = notify::recommended_watcher(|_| {}).unwrap();
    let watched = watch_known_folder(&mut watcher, &roots[0].local);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(before, (false, 0, 1, true));
    #[cfg(target_os = "linux")]
    assert!(!watched);
    assert!(watch_known_folder(&mut watcher, &roots[0].local));
    drop(watcher);
    save_with_fixed_time(&edit, b"new");
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    scan::retry_failed_scans(&paths, &backend, &db, &config, &roots, &mut state).unwrap();
    assert!(state.baseline_initialized);
    let mut watcher = notify::recommended_watcher(|_| {}).unwrap();
    assert_eq!(
        repair_watches(&mut watcher, &roots, &mut state),
        HashSet::from([sub])
    );
    assert!(state.watch_repairs.is_empty());
    assert!(!warnings());
    assert!(state.pending.is_empty());
    assert_eq!(state.files.len(), 3);
    drop(state);
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state).unwrap();
    let read = |path: &str| {
        backend
            .get_metadata_by_path(path)
            .unwrap()
            .map(|entry| backend.download(&entry.remote_id).unwrap())
    };
    assert_eq!(read("/Reports/blocked/history"), None);
    assert_eq!(read("/Reports/blocked/queued"), Some(b"old".to_vec()));
    assert_eq!(read("/Reports/new"), Some(b"new".to_vec()));
    assert_eq!(read("/Reports/blocked/edit"), Some(b"new".to_vec()));
    drop(watcher);
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn preserved_time_migration_learns_unmodified_v1_rows_but_trusts_explicit_events() {
    let (root, paths) = test_paths("new-stamp");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = DelayedBackend::new();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let config = source_config(&source, "/Reports");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let changed = source.join("changed");
    let stable = source.join("stable");
    let conn =
        rusqlite::Connection::open(paths.data_dir.join("known-folders-state.sqlite3")).unwrap();
    conn.execute_batch("PRAGMA user_version=1;
        CREATE TABLE settings(key TEXT PRIMARY KEY, value INTEGER);
        INSERT INTO settings VALUES ('baseline', 1);
        CREATE TABLE files(local TEXT, remote TEXT, size INTEGER, modified INTEGER, nanos INTEGER, PRIMARY KEY(local,remote));
        CREATE TABLE pending(local TEXT, remote TEXT, size INTEGER, modified INTEGER, nanos INTEGER, PRIMARY KEY(local,remote));").unwrap();
    for path in [&changed, &stable] {
        save_with_fixed_time(path, b"old");
        let snap = FileSnapshot::from_metadata(&fs::metadata(path).unwrap());
        conn.execute(
            "INSERT INTO files VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![
                path.to_string_lossy(),
                scan::remote_path_for(&roots[0], path).unwrap(),
                snap.size,
                snap.modified_unix,
                snap.modified_nanos
            ],
        )
        .unwrap();
    }
    drop(conn);
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    assert!(state.files.values().all(|s| s.change_stamp.is_none()));
    save_with_fixed_time(&changed, b"new");
    sync_known_folder_paths(
        &paths,
        &backend,
        &db,
        &config,
        &roots,
        &HashSet::from([changed]),
        &mut state,
    )
    .unwrap();
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state).unwrap();
    drop(state);
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    assert!(state.files.values().all(|s| s.change_stamp.is_some()));
    sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state).unwrap();
    assert_eq!(backend.attempts.load(Ordering::SeqCst), 1);
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn preserved_time_replacement_during_upload_retries_with_committed_etag() {
    let (root, paths) = test_paths("version-after-replacement");
    paths.ensure().unwrap();
    let db = Database::new(paths.db_path.clone());
    db.init().unwrap();
    let backend = DelayedBackend::new();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let config = source_config(&source, "/Reports");
    let roots = configured_known_folders(&config, &paths).unwrap();
    let file = source.join("report.txt");
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    save_with_fixed_time(&file, b"v0");
    sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state).unwrap();
    save_with_fixed_time(&file, b"v1");
    save_with_fixed_time(&file.with_extension("tmp"), b"v2");
    backend.replace_on_success.store(true, Ordering::SeqCst);
    sync_known_folder_paths(
        &paths,
        &backend,
        &db,
        &config,
        &roots,
        &HashSet::from([file]),
        &mut state,
    )
    .unwrap();
    let committed = backend
        .get_metadata_by_path("/Reports/report.txt")
        .unwrap()
        .unwrap();
    assert_eq!(backend.download(&committed.remote_id).unwrap(), b"v1");
    assert_eq!(state.pending.len(), 1);
    drop(state);
    let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
    let etag = db
        .get_by_path("/Reports/report.txt")
        .unwrap()
        .unwrap()
        .metadata
        .etag;
    retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
    let latest = backend.download(&committed.remote_id).unwrap();
    let remaining = state.pending.len();
    drop(state);
    fs::remove_dir_all(root).unwrap();
    assert_eq!(
        (etag, latest, remaining),
        (committed.etag, b"v2".to_vec(), 0)
    );
}

#[cfg(unix)]
#[test]
fn stale_scan_errors_disappear_when_a_subtree_leaves_scope_but_jobs_stay_paused() {
    use std::os::unix::fs::symlink;
    for mode in ["retry", "full", "event"] {
        let (root, paths) = test_paths("obsolete-scan-errors");
        paths.ensure().unwrap();
        let source = root.join("source");
        let sub = source.join("blocked");
        let child = sub.join("nested");
        let file = child.join("old");
        fs::create_dir_all(&child).unwrap();
        fs::write(&file, b"private").unwrap();
        let config = source_config(&source, "/Reports");
        let roots = configured_known_folders(&config, &paths).unwrap();
        let backend = MockBackend::new();
        let db = Database::new(paths.db_path.clone());
        db.init().unwrap();
        let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
        state
            .queue_uploads(
                &paths.data_dir,
                &[KnownFolderUploadJob {
                    local_path: file.clone(),
                    remote_path: "/Reports/blocked/nested/old".into(),
                    snapshot: FileSnapshot::from_metadata(&fs::metadata(&file).unwrap()),
                }],
            )
            .unwrap();
        // Model the durable errors left by a partial baseline and a later event.
        for path in [&sub, &child] {
            state
                .scan_errors
                .insert((roots[0].clone(), path.clone()), Some(0));
        }
        state.save(&paths.data_dir).unwrap();
        let offline = root.join("offline");
        fs::rename(&source, &offline).unwrap();
        scan::retry_failed_scans(&paths, &backend, &db, &config, &roots, &mut state).unwrap();
        assert_eq!(state.scan_errors.len(), 2);
        assert!(!state.baseline_initialized);
        fs::rename(&offline, &source).unwrap();
        fs::rename(&sub, &offline).unwrap();
        symlink(&offline, &sub).unwrap();
        match mode {
            "retry" => scan::retry_failed_scans(&paths, &backend, &db, &config, &roots, &mut state)
                .unwrap(),
            "full" => sync_known_folder_root(&paths, &backend, &db, &config, &roots[0], &mut state)
                .unwrap(),
            _ => sync_known_folder_paths(
                &paths,
                &backend,
                &db,
                &config,
                &roots,
                &HashSet::from([sub]),
                &mut state,
            )
            .unwrap(),
        }
        drop(state);
        let mut state = KnownFolderState::load(&paths.data_dir, &roots).unwrap();
        retry_known_folder_uploads(&paths, &backend, &db, &config, &mut state).unwrap();
        let warning = twodrive_core::known_folder_diagnostics(&config, &paths).unwrap()[0]
            .warnings
            .iter()
            .any(|w| w.contains("Incomplete scan"));
        let status = (
            state.scan_errors.len(),
            state.baseline_initialized,
            warning,
            state.pending.len(),
            state.files.len(),
        );
        assert!(
            backend
                .get_metadata_by_path("/Reports/blocked/nested/old")
                .unwrap()
                .is_none()
        );
        drop(state);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(status, (0, true, false, 1, 0), "{mode}");
    }
}
