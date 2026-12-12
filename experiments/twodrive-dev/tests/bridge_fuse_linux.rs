//! Native TwoDrive FUSE with the indexed provider; synthetic metadata/bytes only.
#![cfg(all(target_os = "linux", feature = "mount"))]
#[path = "support/opaque_provider.rs"]
mod opaque;
use opaque::OpaqueProvider;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use twodrive_dev::{model::CloudBackend, provider::Backend, readonly_mount::mount_indexed};
struct Mount {
    target: PathBuf,
    worker: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}
impl Drop for Mount {
    fn drop(&mut self) {
        let _ = Command::new("fusermount3")
            .arg("-u")
            .arg(&self.target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn mounted(path: &Path) -> bool {
    std::fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .any(|line| line.split_whitespace().nth(4) == path.to_str())
}
fn wait(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "synthetic FUSE operation timed out"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
#[test]
#[ignore = "requires Linux /dev/fuse; synthetic provider only"]
fn editable_indexed_fuse_lists_reads_writes_renames_deletes_and_keeps_other_account() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mount");
    std::fs::create_dir(&target).unwrap();
    let mut provider = OpaqueProvider::default().with_caps(twodrive_dev::provider::Capabilities {
        upload: true,
        conditional_upload: false,
        mkdir: true,
        rename: true,
        delete: true,
    });
    provider.manual_only = true;
    provider.upload("/file.txt", b"original".to_vec()).unwrap();
    let other = OpaqueProvider::default();
    other
        .upload("/file.txt", b"other account".to_vec())
        .unwrap();
    let mut mount = start(&dir, &target, &provider, false);
    assert!(mounted(&target));
    assert!(
        std::fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .any(|line| line.split_whitespace().nth(4) == target.to_str()
                && line.contains(" - fuse twodrive-native-fixture "))
    );
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
    assert_eq!(std::fs::read(target.join("file.txt")).unwrap(), b"original");
    std::fs::write(target.join("file.txt"), b"edited through native FUSE").unwrap();
    wait(|| {
        provider
            .get_metadata_by_path("/file.txt")
            .unwrap()
            .is_some_and(|m| {
                provider.download(&m.remote_id).unwrap() == b"edited through native FUSE"
            })
    });
    std::fs::write(target.join("new.txt"), b"new fixture bytes").unwrap();
    wait(|| provider.get_metadata_by_path("/new.txt").unwrap().is_some());
    std::fs::rename(target.join("new.txt"), target.join("renamed.txt")).unwrap();
    wait(|| {
        provider
            .get_metadata_by_path("/renamed.txt")
            .unwrap()
            .is_some()
    });
    std::fs::remove_file(target.join("renamed.txt")).unwrap();
    wait(|| {
        provider
            .get_metadata_by_path("/renamed.txt")
            .unwrap()
            .is_none()
    });
    std::fs::create_dir(target.join("folder")).unwrap();
    wait(|| provider.get_metadata_by_path("/folder").unwrap().is_some());
    std::fs::remove_dir(target.join("folder")).unwrap();
    wait(|| provider.get_metadata_by_path("/folder").unwrap().is_none());
    assert_eq!(
        other
            .download(
                &other
                    .get_metadata_by_path("/file.txt")
                    .unwrap()
                    .unwrap()
                    .remote_id
            )
            .unwrap(),
        b"other account"
    );
    let status = Command::new("fusermount3")
        .arg("-u")
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success());
    wait(|| !mounted(&target));
    mount.worker.take().unwrap().join().unwrap().unwrap();
    assert_eq!(
        twodrive_dev::mount_write::recovery_status(&dir.path().join("recovery")).unwrap()["files"],
        0
    );
}

fn start(
    dir: &tempfile::TempDir,
    target: &Path,
    provider: &OpaqueProvider,
    local_locks: bool,
) -> Mount {
    let mut session = mount_indexed(
        Backend::new(provider.clone()),
        dir.path(),
        Some(&dir.path().join("recovery")),
        local_locks,
        target,
        "twodrive-native-fixture".into(),
    )
    .unwrap();
    Mount {
        target: target.into(),
        worker: Some(std::thread::spawn(move || session.run())),
    }
}

#[test]
#[ignore = "requires Linux /dev/fuse; synthetic provider only"]
fn repeated_fsync_preserves_random_edits_and_a_conflict_keeps_both_versions() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mount");
    std::fs::create_dir(&target).unwrap();
    let recovery = dir.path().join("recovery");
    let mut provider = OpaqueProvider::default().with_parent_browsing();
    provider.caps.conditional_upload = false;
    provider.manual_only = true;
    let initial = provider.upload("/sample", b"abcdef".to_vec()).unwrap();
    let _mount = start(&dir, &target, &provider, true);
    let path = target.join("sample");
    let edit = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    edit.write_all_at(b"12", 1).unwrap();
    assert_eq!(
        twodrive_dev::mount_write::recovery_status(&recovery).unwrap()["active"],
        1
    );
    edit.sync_all().unwrap();
    assert_eq!(provider.download(&initial.remote_id).unwrap(), b"a12def");
    edit.set_len(5).unwrap();
    edit.write_all_at(b"3", 3).unwrap();
    edit.sync_all().unwrap();
    assert_eq!(provider.download(&initial.remote_id).unwrap(), b"a123e");
    let latest = provider.get_metadata(&initial.remote_id).unwrap().unwrap();
    provider
        .upload_with_etag("/sample", b"remote revision".to_vec(), Some(&latest.etag))
        .unwrap();
    edit.write_all_at(b"X", 0).unwrap();
    assert!(edit.sync_all().is_err());
    assert!(edit.sync_all().is_err());
    drop(edit);
    assert_eq!(
        provider.download(&initial.remote_id).unwrap(),
        b"remote revision"
    );
    // FUSE release follows close asynchronously.
    wait(|| twodrive_dev::mount_write::recovery_status(&recovery).unwrap()["active"] == 0);
    let status = twodrive_dev::mount_write::recovery_status(&recovery).unwrap();
    assert_eq!(status["files"], 1);
    assert_eq!(status["active"], 0);
    let copy = std::fs::read_dir(&recovery)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "content"))
        .unwrap();
    assert_eq!(std::fs::read(copy).unwrap(), b"X123e");
    assert_eq!(std::fs::read(&path).unwrap(), b"remote revision");
}

#[test]
#[ignore = "requires Linux /dev/fuse; synthetic provider only"]
fn new_file_does_not_overwrite_a_remote_creation_observed_during_edit() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mount");
    std::fs::create_dir(&target).unwrap();
    let mut provider = OpaqueProvider::default();
    provider.caps.conditional_upload = false;
    provider.manual_only = true;
    let _mount = start(&dir, &target, &provider, false);
    let mut edit = std::fs::File::create_new(target.join("race")).unwrap();
    edit.write_all(b"pending local").unwrap();
    let other = provider
        .upload("/race", b"concurrent remote".to_vec())
        .unwrap();
    // Invalidate and reload the display index, including the competing name.
    std::fs::create_dir(target.join("other")).unwrap();
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 2);
    assert!(edit.sync_all().is_err());
    drop(edit);
    assert_eq!(
        provider.download(&other.remote_id).unwrap(),
        b"concurrent remote"
    );
    let recovery = dir.path().join("recovery");
    let copy = std::fs::read_dir(recovery)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "content"))
        .unwrap();
    assert_eq!(std::fs::read(copy).unwrap(), b"pending local");
}

#[test]
#[ignore = "requires Linux /dev/fuse; synthetic provider only"]
fn stalled_cloud_commit_allows_unrelated_directory_navigation() {
    use std::{
        io::Write,
        sync::{Arc, Mutex, mpsc},
    };
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mount");
    std::fs::create_dir(&target).unwrap();
    let gate = Arc::new(Mutex::new(()));
    let mut provider = OpaqueProvider::default();
    provider.mutation_gate = Some(gate.clone());
    provider.create_folder("/browse").unwrap();
    let _mount = start(&dir, &target, &provider, false);
    let browse = target.join("browse");
    assert_eq!(std::fs::read_dir(&browse).unwrap().count(), 0);
    let mut edit = std::fs::File::create(target.join("pending")).unwrap();
    edit.write_all(b"pending").unwrap();
    let lock = gate.lock().unwrap();
    provider.metadata_lookups.lock().unwrap().clear();
    let duplicate = edit.try_clone().unwrap();
    let upload = std::thread::spawn(move || edit.sync_all());
    wait(|| !provider.metadata_lookups.lock().unwrap().is_empty());
    let close = std::thread::spawn(move || drop(duplicate));
    std::thread::sleep(Duration::from_millis(50));
    let (tx, rx) = mpsc::channel();
    let probe = std::thread::spawn(move || {
        let _ = tx.send(std::fs::read_dir(browse).unwrap().count());
    });
    let result = rx.recv_timeout(Duration::from_secs(2));
    drop(lock);
    upload.join().unwrap().unwrap();
    close.join().unwrap();
    probe.join().unwrap();
    assert_eq!(result, Ok(0));
}
