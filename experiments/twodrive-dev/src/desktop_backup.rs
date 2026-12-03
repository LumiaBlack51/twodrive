//! Upload-only folder backups. Sources and completed remote files are never deleted.
use super::{Profile, State};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use twodrive_dev::{model::CloudBackend, provider::Backend};

#[derive(Clone, Serialize, Deserialize)]
pub struct Folder {
    pub local: PathBuf,
    pub remote: String,
    pub enabled: bool,
}
#[derive(Default, Serialize, Deserialize)]
struct Record {
    hash: String,
    etag: Option<String>,
    intent: Option<String>,
    #[serde(default)]
    fingerprint: String,
}
#[derive(Default, Serialize, Deserialize)]
struct Manifest {
    binding: String,
    files: BTreeMap<String, Record>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directories: Option<BTreeSet<String>>,
}

impl Manifest {
    fn initialize_directories(&mut self) {
        self.directories.get_or_insert_with(|| {
            let mut directories = BTreeSet::new();
            for (path, record) in &self.files {
                if record.hash.is_empty() || record.intent.is_some() {
                    continue;
                }
                let mut child = path.as_str();
                while let Some((directory, _)) = child.rsplit_once('/') {
                    if directory.is_empty() || !directories.insert(directory.to_owned()) {
                        break;
                    }
                    child = directory;
                }
            }
            directories
        });
    }

    fn remember_directories(&mut self, visited: BTreeSet<String>, completed: bool) -> bool {
        let Some(directories) = &mut self.directories else {
            return false;
        };
        if completed {
            if *directories == visited {
                return false;
            }
            *directories = visited;
            return true;
        }
        let previous_count = directories.len();
        directories.extend(visited);
        directories.len() != previous_count
    }
}

const DIRECTORY_RECHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const DIRECTORY_RECHECKS_PER_ROUND: usize = 8;
const DIRECTORY_CHECKS_FILE: &str = "directory-checks.json";

fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn directory_recheck_deadline() -> u64 {
    epoch_seconds() + DIRECTORY_RECHECK_INTERVAL.as_secs()
}

#[derive(Default, Serialize, Deserialize)]
struct DirectoryChecks {
    binding: String,
    due: BTreeMap<String, u64>,
}

impl DirectoryChecks {
    fn load(state: &State, manifest: &Manifest) -> anyhow::Result<Self> {
        let mut checks = state
            .read::<Self>(DIRECTORY_CHECKS_FILE)
            .ok()
            .filter(|checks| checks.binding == manifest.binding)
            .unwrap_or_else(|| Self {
                binding: manifest.binding.clone(),
                ..Default::default()
            });
        let previous_count = checks.due.len();
        let deadline = directory_recheck_deadline();
        for path in manifest.directories.iter().flatten() {
            // Older confirmations have no timestamp. Give them one recheck
            // interval, then let the round budget spread out the migration.
            checks.due.entry(path.clone()).or_insert(deadline);
        }
        if checks.due.len() != previous_count {
            state.save(DIRECTORY_CHECKS_FILE, &checks)?;
        }
        Ok(checks)
    }

    fn due_paths(&self, now: u64) -> BTreeSet<&str> {
        let mut due: Vec<_> = self
            .due
            .iter()
            .filter_map(|(path, &deadline)| (deadline <= now).then_some((deadline, path.as_str())))
            .collect();
        due.sort_unstable();
        due.into_iter()
            .take(DIRECTORY_RECHECKS_PER_ROUND)
            .map(|(_, path)| path)
            .collect()
    }

    fn save_round(
        &mut self,
        state: &State,
        manifest: &Manifest,
        checked: BTreeMap<String, u64>,
    ) -> anyhow::Result<()> {
        let Some(directories) = &manifest.directories else {
            return Ok(());
        };
        let previous_count = self.due.len();
        self.due.retain(|path, _| directories.contains(path));
        let mut changed = self.due.len() != previous_count;
        for (path, deadline) in checked {
            if directories.contains(&path) {
                changed |= self.due.insert(path, deadline) != Some(deadline);
            }
        }
        if changed {
            state.save(DIRECTORY_CHECKS_FILE, self)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct BackupFailure {
    binding: String,
    message: String,
}

fn last_error(state: &State, binding: &str) -> Option<String> {
    state
        .read::<BackupFailure>("last-error.json")
        .ok()
        .filter(|failure| failure.binding == binding)
        .map(|failure| failure.message)
}

struct ScanProgress {
    directories: usize,
    entries: usize,
    reported: Instant,
}

impl ScanProgress {
    fn update(&self, status: &mut Value) {
        status["scanned_directories"] = json!(self.directories);
        status["scanned_entries"] = json!(self.entries);
    }

    fn publish(&mut self, state: &State, status: &mut Value, force: bool) -> anyhow::Result<()> {
        if force || self.reported.elapsed() >= Duration::from_millis(500) {
            self.update(status);
            state.save("report.json", status)?;
            self.reported = Instant::now();
        }
        Ok(())
    }
}
fn directory(state: &State, p: &Profile) -> anyhow::Result<State> {
    State::new(state.dir.join(format!("backup-{}", p.id)))
}
pub fn folders(state: &State, p: &Profile) -> anyhow::Result<Vec<Folder>> {
    let s = directory(state, p)?;
    if s.dir.join("folders.json").exists() {
        s.read("folders.json")
    } else {
        Ok(vec![])
    }
}
pub fn save_folders(state: &State, p: &Profile, folders: &[Folder]) -> anyhow::Result<()> {
    directory(state, p)?.save("folders.json", &folders)
}
pub fn prepare_worker(state: &State, p: &Profile) -> anyhow::Result<bool> {
    let count = folders(state, p)?.iter().filter(|f| f.enabled).count();
    let enabled = count > 0;
    let phase = if enabled { "starting" } else { "idle" };
    let backup = directory(state, p)?;
    let session = enabled
        .then(|| state.read::<Value>(&format!("session-{}.json", p.id)).ok())
        .flatten();
    let previous_error = session
        .as_ref()
        .and_then(|session| session["binding"].as_str())
        .and_then(|binding| last_error(&backup, binding));
    backup.save(
        "report.json",
        &json!({"state":phase,"active":[],"recent":[],"folders":count,"completed_scan":false,
            "last_error":previous_error}),
    )?;
    Ok(enabled)
}
pub fn cleanup_spool(state: &State, p: &Profile) -> anyhow::Result<()> {
    let file = directory(state, p)?.dir.join("snapshot");
    if file.exists() {
        fs::remove_file(file)?;
    }
    Ok(())
}
pub fn validate(
    folders: &[Folder],
    p: &Profile,
    state: &State,
    protected: &[PathBuf],
) -> anyhow::Result<()> {
    ensure!(folders.len() <= 32, "最多选择 32 个备份文件夹");
    let home = PathBuf::from(
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .context("home missing")?,
    );
    let mut roots: Vec<(PathBuf, String)> = vec![];
    for folder in folders {
        if !folder.enabled {
            continue;
        }
        let source =
            twodrive_core::inspect_known_folder_source(&folder.local, &home, &p.mount_path);
        ensure!(
            source == twodrive_core::KnownFolderSourceState::Ready,
            "请选择可访问的本地文件夹；不能选择主目录、挂载目录或符号链接"
        );
        ensure!(
            !is_link(&fs::symlink_metadata(&folder.local)?),
            "不备份符号链接或重解析点"
        );
        let local = folder.local.canonicalize()?;
        ensure!(local.parent().is_some(), "不能备份整个磁盘根目录");
        let private = state.dir.canonicalize()?;
        ensure!(
            !local.starts_with(&private) && !private.starts_with(&local),
            "备份目录不能包含应用的私有状态"
        );
        for peer in protected {
            ensure!(
                !local.starts_with(peer) && !peer.starts_with(&local),
                "备份目录不能包含配对身份"
            );
        }
        let remote = &folder.remote;
        ensure!(
            remote.starts_with('/')
                && remote != "/"
                && !remote.ends_with('/')
                && !remote.contains(['\\', '\0'])
                && remote.trim() == remote
                && remote[1..]
                    .split('/')
                    .all(|v| !v.is_empty() && v != "." && v != ".."),
            "远端备份目录必须是有效的非根目录绝对路径"
        );
        for (a, b) in &roots {
            ensure!(
                !local.starts_with(a) && !a.starts_with(&local),
                "备份源不能互相包含"
            );
            ensure!(
                remote != b
                    && !remote.starts_with(&format!("{b}/"))
                    && !b.starts_with(&format!("{remote}/")),
                "远端备份目录不能互相包含"
            );
        }
        roots.push((local, remote.clone()));
    }
    Ok(())
}
pub fn report(state: &State, p: &Profile) -> anyhow::Result<Value> {
    let s = directory(state, p)?;
    Ok(s.read("report.json")
        .unwrap_or(json!({"state":"idle","active":[],"recent":[],"completed_scan":false})))
}
struct HashWriter(Sha256);
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}
fn snapshot(source: &Path, target: &Path, paused: &Path) -> anyhow::Result<String> {
    let mut source_options = fs::OpenOptions::new();
    source_options.read(true);
    let mut target_options = fs::OpenOptions::new();
    target_options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        source_options.custom_flags(libc::O_NOFOLLOW);
        target_options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        source_options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
        target_options.custom_flags(0x00200000);
    }
    let mut input = source_options.open(source)?;
    let before = input.metadata()?;
    ensure!(before.is_file() && !before.is_symlink(), "仅备份普通文件");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(before.file_attributes() & 0x400 == 0, "不备份重解析点");
    }
    let mut output = target_options.open(target)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        ensure!(!paused.exists(), "同步已暂停");
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        output.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
    }
    output.sync_all()?;
    let after = input.metadata()?;
    ensure!(
        before.len() == after.len() && before.modified()? == after.modified()?,
        "文件正在修改，将在下一轮重试"
    );
    Ok(format!("{:x}", hash.finalize()))
}
fn ensure_directory(
    backend: &Backend,
    path: &str,
    checked: &mut BTreeMap<String, u64>,
) -> anyhow::Result<()> {
    let mut current = String::new();
    for part in path.trim_matches('/').split('/') {
        current.push('/');
        current.push_str(part);
        if checked.contains_key(&current) {
            continue;
        }
        match backend.get_metadata_by_path(&current)? {
            Some(m) => ensure!(m.is_dir, "远端路径已存在同名文件"),
            None => {
                backend.create_folder(&current)?;
            }
        }
        checked.insert(current.clone(), directory_recheck_deadline());
    }
    Ok(())
}
fn reconcile_intent(
    backend: &Backend,
    dest: &str,
    record: &mut Record,
    paused: &Path,
) -> anyhow::Result<()> {
    if let Some(intent) = &record.intent {
        // The previous process may have died after the provider committed upload.
        if let Some(meta) = backend.get_metadata_by_path(dest)?
            && Some(&meta.etag) != record.etag.as_ref()
        {
            let mut digest = HashWriter(Sha256::new());
            backend.download_path_to(dest, &mut digest, &mut |_| {
                ensure!(!paused.exists(), "同步已暂停");
                Ok(())
            })?;
            ensure!(
                &format!("{:x}", digest.0.finalize()) == intent,
                "远端版本发生冲突，未覆盖；请检查备份目标"
            );
            record.hash = intent.clone();
            record.etag = Some(meta.etag);
        }
        record.intent = None;
    }
    Ok(())
}

fn resume_matching_create(
    record: &Record,
    source_hash: &str,
    resume: impl FnOnce() -> anyhow::Result<Option<twodrive_dev::model::MetadataEntry>>,
) -> anyhow::Result<Option<twodrive_dev::model::MetadataEntry>> {
    if record.etag.is_none() && record.intent.as_deref() == Some(source_hash) {
        resume()
    } else {
        Ok(None)
    }
}
pub fn run(
    state: &State,
    p: &Profile,
    backend: Backend,
    binding: String,
    protected: Vec<PathBuf>,
) -> anyhow::Result<()> {
    run_rounds(state, p, backend, binding, protected, || {
        thread::sleep(Duration::from_secs(10));
        true
    })
}

fn run_rounds(
    state: &State,
    p: &Profile,
    backend: Backend,
    binding: String,
    protected: Vec<PathBuf>,
    mut next_round: impl FnMut() -> bool,
) -> anyhow::Result<()> {
    ensure!(
        backend.capabilities().backup(),
        "此连接不支持安全的文件夹备份"
    );
    let s = directory(state, p)?;
    let _lock = s.run_lock()?;
    let paused = state.dir.join("paused");
    let incremental = p.kind == "onedrive";
    let mut manifest: Manifest = if s.dir.join("manifest.json").exists() {
        s.read("manifest.json")?
    } else {
        Manifest::default()
    };
    ensure!(
        manifest.binding.is_empty() || manifest.binding == binding,
        "备份记录属于另一个服务器，不能重用"
    );
    manifest.binding = binding;
    if incremental && manifest.directories.is_none() {
        manifest.initialize_directories();
        s.save("manifest.json", &manifest)?;
    }
    let mut recent: Vec<Value> = vec![];
    let mut scanned = false;
    let mut previous_error = last_error(&s, &manifest.binding);
    let mut directory_checks = if incremental {
        DirectoryChecks::load(&s, &manifest)?
    } else {
        DirectoryChecks::default()
    };
    loop {
        let mut selected = folders(state, p)?;
        let count = selected.iter().filter(|f| f.enabled).count();
        let mut status = json!({"state":"scanning","active":[],"recent":recent,"folders":count,
            "completed_scan":scanned,"last_error":previous_error});
        let mut scan = ScanProgress {
            directories: 0,
            entries: 0,
            reported: Instant::now(),
        };
        let mut visited = BTreeSet::new();
        let mut checked_directories = BTreeMap::new();
        let rechecks = directory_checks.due_paths(epoch_seconds());
        let result = (|| -> anyhow::Result<()> {
            if paused.exists() {
                status["state"] = json!("paused");
                return Ok(());
            }
            let policy = backend.sync_policy();
            let mut excluded = policy.canonical_backup_exclusions();
            excluded.extend(policy.exclude_directory_paths.iter().cloned());
            let is_excluded = |path: &Path| excluded.iter().any(|dir| path.starts_with(dir));
            status["unavailable_exclusion_paths"] = json!(
                policy
                    .exclude_directory_paths
                    .iter()
                    .filter(|p| !p.is_dir())
                    .collect::<Vec<_>>()
            );
            selected.retain(|f| {
                f.enabled && !is_excluded(&twodrive_dev::sync_policy::backup_path_key(&f.local))
            });
            validate(&selected, p, state, &protected)?;
            scan.publish(&s, &mut status, true)?;
            for folder in &selected {
                let root = folder.local.canonicalize()?;
                if is_excluded(&root) {
                    continue;
                }
                let mut queue = vec![(root.clone(), folder.remote.clone())];
                while let Some((local, remote)) = queue.pop() {
                    ensure!(!paused.exists(), "同步已暂停");
                    scan.publish(&s, &mut status, false)?;
                    let already_known = incremental
                        && manifest
                            .directories
                            .as_ref()
                            .is_some_and(|dirs| dirs.contains(&remote));
                    let recheck = already_known
                        && rechecks.contains(remote.as_str())
                        && !checked_directories.contains_key(&remote);
                    if !already_known || recheck {
                        ensure_directory(&backend, &remote, &mut checked_directories)?;
                    }
                    if incremental {
                        visited.insert(remote.clone());
                    }
                    for item in fs::read_dir(&local)? {
                        let item = item?;
                        let kind = item.file_type()?;
                        if kind.is_symlink() || is_link(&fs::symlink_metadata(item.path())?) {
                            continue;
                        }
                        scan.entries += 1;
                        ensure!(
                            scan.entries <= 100_000,
                            "单轮备份超过 100000 项，请缩小备份范围"
                        );
                        scan.publish(&s, &mut status, false)?;
                        let name = item
                            .file_name()
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("文件名不是 UTF-8"))?;
                        if backend
                            .sync_policy()
                            .excludes_backup_entry(&name, kind.is_dir())
                        {
                            continue;
                        }
                        ensure!(!name.contains(['\\', '\0']), "文件名不能映射到远端路径");
                        let source = item.path().canonicalize()?;
                        ensure!(source.starts_with(&root), "备份路径离开所选目录");
                        if is_excluded(&source) {
                            continue;
                        }
                        let dest = format!("{remote}/{name}");
                        if kind.is_dir() {
                            queue.push((source, dest));
                            continue;
                        }
                        if !kind.is_file() {
                            continue;
                        }
                        let info = fs::metadata(&source)?;
                        let fingerprint = format!("{}:{:?}", info.len(), info.modified()?);
                        if manifest
                            .files
                            .get(&dest)
                            .is_some_and(|r| r.fingerprint == fingerprint && r.intent.is_none())
                        {
                            continue;
                        }
                        if incremental {
                            // The saved directory list only skips checks during traversal.
                            // Writes still require fresh confirmation within this round.
                            ensure_directory(&backend, &remote, &mut checked_directories)?;
                        }
                        let spool = s.dir.join("snapshot");
                        let hash = snapshot(&source, &spool, &paused)?;
                        let record = manifest.files.entry(dest.clone()).or_default();
                        let report_path = s.dir.clone();
                        let pause_path = paused.clone();
                        scan.update(&mut status);
                        let mut active_status = status.clone();
                        active_status["recent"] = json!(recent);
                        let last = std::sync::Mutex::new(Instant::now() - Duration::from_secs(1));
                        let display = name.clone();
                        active_status["state"] = json!("uploading");
                        let progress: twodrive_dev::provider::Progress = Arc::new(
                            move |done, total| {
                                ensure!(!pause_path.exists(), "同步已暂停");
                                let mut last = last.lock().unwrap();
                                if done == 0
                                    || done == total
                                    || last.elapsed() > Duration::from_millis(200)
                                {
                                    let mut report = active_status.clone();
                                    report["active"] = json!([{"name":display,"kind":"upload","bytes_done":done,"bytes_total":total}]);
                                    State::new(report_path.clone())?
                                        .save("report.json", &report)?;
                                    *last = Instant::now();
                                }
                                Ok(())
                            },
                        );
                        let mut uploaded = resume_matching_create(record, &hash, || {
                            backend.resume_create_upload(&dest, &spool, progress.clone())
                        })?;
                        if uploaded.is_none() {
                            reconcile_intent(&backend, &dest, record, &paused)?;
                            if record.hash != hash {
                                let etag = record.etag.clone();
                                record.intent = Some(hash.clone());
                                s.save("manifest.json", &manifest)?;
                                uploaded = Some(backend.upload_path(
                                    &dest,
                                    &spool,
                                    etag.as_deref(),
                                    progress,
                                )?);
                            }
                        }
                        if let Some(uploaded) = uploaded {
                            let record = manifest.files.get_mut(&dest).unwrap();
                            record.hash = hash;
                            record.etag = Some(uploaded.etag);
                            record.intent = None;
                            recent.insert(0, json!({"name":name,"kind":"upload","state":"已备份","bytes_done":uploaded.size,"bytes_total":uploaded.size}));
                            recent.truncate(20);
                        }
                        manifest.files.get_mut(&dest).unwrap().fingerprint = fingerprint;
                        s.save("manifest.json", &manifest)?;
                        fs::remove_file(spool)?;
                        status["recent"] = json!(recent);
                        scan.publish(&s, &mut status, true)?;
                    }
                    scan.directories += 1;
                }
            }
            scanned = true;
            status["state"] = json!("idle");
            Ok(())
        })();
        status["active"] = json!([]);
        status["recent"] = json!(recent);
        status["completed_scan"] = json!(scanned);
        scan.update(&mut status);
        if let Err(error) = result {
            if paused.exists() {
                status["state"] = json!("paused");
                status["error"] = json!("同步已暂停");
            } else {
                let message = error.to_string();
                s.save(
                    "last-error.json",
                    &BackupFailure {
                        binding: manifest.binding.clone(),
                        message: message.clone(),
                    },
                )?;
                previous_error = Some(message.clone());
                status["state"] = json!("error");
                status["error"] = json!(message);
                status["last_error"] = json!(previous_error);
            }
        }
        if incremental && manifest.remember_directories(visited, status["state"] == "idle") {
            s.save("manifest.json", &manifest)?;
        }
        if incremental {
            directory_checks.save_round(&s, &manifest, checked_directories)?;
        }
        s.save("report.json", &status)?;
        cleanup_spool(state, p)?;
        if !next_round() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_provider::OpaqueProvider;
    use super::*;
    #[test]
    fn disabled_backup_stays_idle_on_connect_and_when_the_last_source_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let profile = Profile {
            id: "fixture".into(),
            ..Default::default()
        };
        let mut source = Folder {
            local: temp.path().join("source"),
            remote: "/saved".into(),
            enabled: false,
        };
        for sources in [vec![], vec![source.clone()]] {
            save_folders(&state, &profile, &sources).unwrap();
            assert!(!prepare_worker(&state, &profile).unwrap());
            let idle = report(&state, &profile).unwrap();
            assert_eq!(idle["state"], "idle");
            assert_eq!(idle["folders"], 0);
        }
        source.enabled = true;
        save_folders(&state, &profile, &[source]).unwrap();
        assert!(prepare_worker(&state, &profile).unwrap());
        assert_eq!(report(&state, &profile).unwrap()["state"], "starting");
        save_folders(&state, &profile, &[]).unwrap();
        assert!(!prepare_worker(&state, &profile).unwrap());
        assert_eq!(report(&state, &profile).unwrap()["state"], "idle");
    }

    #[test]
    fn non_onedrive_scan_checks_each_remote_directory_once_per_round() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let profile = Profile {
            id: "directory-lookups".into(),
            mount_path: temp.path().join("mount"),
            ..Default::default()
        };
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("shared/left/empty")).unwrap();
        fs::create_dir_all(source.join("shared/right/empty")).unwrap();
        save_folders(
            &state,
            &profile,
            &[Folder {
                local: source.clone(),
                remote: "/backup".into(),
                enabled: true,
            }],
        )
        .unwrap();
        let dir = directory(&state, &profile).unwrap();
        let provider = OpaqueProvider::default();
        provider.create_folder("/backup").unwrap();
        provider.create_folder("/backup/shared").unwrap();
        provider.create_folder("/backup/shared/left").unwrap();
        let unchanged = source.join("shared/left/unchanged.txt");
        fs::write(&unchanged, b"unchanged").unwrap();
        let info = fs::metadata(&unchanged).unwrap();
        let entry = provider
            .upload("/backup/shared/left/unchanged.txt", b"unchanged".to_vec())
            .unwrap();
        let manifest = Manifest {
            binding: "fixture".into(),
            files: BTreeMap::from([(
                entry.path,
                Record {
                    hash: format!("{:x}", Sha256::digest(b"unchanged")),
                    etag: Some(entry.etag),
                    fingerprint: format!("{}:{:?}", info.len(), info.modified().unwrap()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        dir.save("manifest.json", &manifest).unwrap();

        let backend = Backend::new(provider.clone());
        let worker =
            thread::spawn(move || run(&state, &profile, backend, "fixture".into(), vec![]));
        let report_path = dir.dir.join("report.json");
        let wait_for_round = |after| {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let report = fs::File::open(&report_path).ok().and_then(|file| {
                    let modified = file.metadata().ok()?.modified().ok()?;
                    let report = serde_json::from_reader::<_, Value>(file).ok()?;
                    Some((report, modified))
                });
                if let Some((value, modified)) = report
                    && modified > after
                    && matches!(value["state"].as_str(), Some("idle" | "error"))
                {
                    break (value, modified);
                }
                if worker.is_finished() || Instant::now() >= deadline {
                    break (Value::Null, after);
                }
                thread::sleep(Duration::from_millis(10));
            }
        };
        let (first, first_finished) = wait_for_round(std::time::UNIX_EPOCH);
        let mut first_lookups = std::mem::take(&mut *provider.metadata_lookups.lock().unwrap());
        let empty = "/backup/shared/left/empty";
        let moved = provider
            .list_all()
            .unwrap()
            .into_iter()
            .find(|entry| entry.path == empty);
        if let Some(entry) = &moved {
            provider
                .rename(&entry.remote_id, "/backup/moved-empty")
                .unwrap();
        }
        let (second, _) = wait_for_round(first_finished);
        fs::write(dir.dir.join("folders.json"), b"stop disposable worker").unwrap();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(first["state"], "idle", "{first}");
        assert_eq!(second["state"], "idle", "{second}");

        let expected = [
            "/backup",
            "/backup/shared",
            "/backup/shared/left",
            "/backup/shared/left/empty",
            "/backup/shared/right",
            "/backup/shared/right/empty",
        ];
        first_lookups.sort();
        assert_eq!(first_lookups, expected);
        let mut second_lookups = provider.metadata_lookups.lock().unwrap().clone();
        second_lookups.sort();
        assert_eq!(second_lookups, expected);
        let remote = provider.list_all().unwrap();
        assert!(expected.iter().all(|path| {
            remote
                .iter()
                .any(|entry| entry.is_dir && entry.path.as_str() == *path)
        }));
        let recovered = remote.iter().find(|entry| entry.path == empty).unwrap();
        assert_ne!(recovered.remote_id, moved.unwrap().remote_id);
    }

    #[test]
    fn onedrive_scan_uses_existing_records_and_only_rechecks_new_or_changed_paths() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let profile = Profile {
            id: "incremental-onedrive".into(),
            kind: "onedrive".into(),
            mount_path: temp.path().join("mount"),
            ..Default::default()
        };
        let source = temp.path().join("source");
        let provider = OpaqueProvider::default();
        provider.create_folder("/backup").unwrap();
        let mut manifest = Manifest {
            binding: "incremental-test".into(),
            ..Default::default()
        };
        for folder in ["changed", "unchanged"] {
            fs::create_dir_all(source.join(folder)).unwrap();
            let local = source.join(folder).join("file.txt");
            fs::write(&local, b"original").unwrap();
            let meta = fs::metadata(local).unwrap();
            let remote = format!("/backup/{folder}");
            provider.create_folder(&remote).unwrap();
            let entry = provider
                .upload(&format!("{remote}/file.txt"), b"original".to_vec())
                .unwrap();
            manifest.files.insert(
                entry.path,
                Record {
                    hash: format!("{:x}", Sha256::digest(b"original")),
                    etag: Some(entry.etag),
                    fingerprint: format!("{}:{:?}", meta.len(), meta.modified().unwrap()),
                    ..Default::default()
                },
            );
        }
        let dir = directory(&state, &profile).unwrap();
        dir.save("manifest.json", &manifest).unwrap();
        save_folders(
            &state,
            &profile,
            &[Folder {
                local: source.clone(),
                remote: "/backup".into(),
                enabled: true,
            }],
        )
        .unwrap();
        let backend = Backend::new(provider.clone());
        let mut rounds = 0;
        run_rounds(
            &state,
            &profile,
            backend,
            "incremental-test".into(),
            vec![],
            || {
                rounds += 1;
                if rounds == 2 {
                    return false;
                }
                let first: Value = dir.read("report.json").unwrap();
                assert_eq!(first["state"], "idle", "{first}");
                assert_eq!(first["scanned_directories"], 3);
                assert_eq!(first["scanned_entries"], 4);
                let lookups = provider.metadata_lookups.lock().unwrap();
                assert!(lookups.is_empty(), "{lookups:?}");
                fs::create_dir(source.join("new-empty")).unwrap();
                fs::write(source.join("changed/file.txt"), b"local update").unwrap();
                true
            },
        )
        .unwrap();
        assert_eq!(rounds, 2);
        let second: Value = dir.read("report.json").unwrap();
        assert_eq!(second["state"], "idle", "{second}");
        assert_eq!(second["scanned_directories"], 4);
        assert_eq!(second["scanned_entries"], 5);
        let mut folders: Vec<_> = provider
            .metadata_lookups
            .lock()
            .unwrap()
            .iter()
            .filter(|path| !path.ends_with("/file.txt"))
            .cloned()
            .collect();
        folders.sort();
        assert_eq!(folders, ["/backup", "/backup/changed", "/backup/new-empty"]);
        assert!(
            provider
                .list_all()
                .unwrap()
                .iter()
                .any(|entry| entry.is_dir && entry.path == "/backup/new-empty")
        );
        let changed = provider
            .get_metadata_by_path("/backup/changed/file.txt")
            .unwrap()
            .unwrap();
        assert_eq!(
            provider.download(&changed.remote_id).unwrap(),
            b"local update"
        );
        let refreshed: Manifest = dir.read("manifest.json").unwrap();
        assert_eq!(refreshed.directories.unwrap().len(), 4);
    }

    #[test]
    fn onedrive_recheck_budget_prioritizes_the_oldest_deadlines() {
        let paths: Vec<_> = (0..DIRECTORY_RECHECKS_PER_ROUND + 2)
            .map(|index| format!("/backup/{index:02}"))
            .collect();
        let first_deadline = 100;
        let mut checks = DirectoryChecks {
            due: paths
                .iter()
                .cloned()
                .map(|path| (path, first_deadline))
                .collect(),
            ..Default::default()
        };
        assert!(checks.due_paths(first_deadline - 1).is_empty());
        let (first, tail) = paths.split_at(DIRECTORY_RECHECKS_PER_ROUND);
        assert_eq!(
            checks.due_paths(first_deadline),
            first.iter().map(String::as_str).collect()
        );

        let next_deadline = first_deadline + DIRECTORY_RECHECK_INTERVAL.as_secs();
        for path in first {
            checks.due.insert(path.clone(), next_deadline);
        }
        let selected = checks.due_paths(next_deadline);
        assert_eq!(selected.len(), DIRECTORY_RECHECKS_PER_ROUND);
        assert!(tail.iter().all(|path| selected.contains(path.as_str())));
    }

    #[test]
    fn onedrive_rechecks_expired_directory_without_a_local_change() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let profile = Profile {
            id: "onedrive-directory-expiry".into(),
            kind: "onedrive".into(),
            mount_path: temp.path().join("mount"),
            ..Default::default()
        };
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("empty")).unwrap();
        let folders = [Folder {
            local: source,
            remote: "/backup".into(),
            enabled: true,
        }];
        let provider = OpaqueProvider::default();
        provider.create_folder("/backup").unwrap();
        let target = "/backup/empty";
        let original = provider.create_folder(target).unwrap();
        let dir = directory(&state, &profile).unwrap();
        let known = BTreeSet::from(["/backup".into(), target.into()]);
        let manifest = Manifest {
            binding: "fixture".into(),
            directories: Some(known.clone()),
            ..Default::default()
        };
        dir.save("manifest.json", &manifest).unwrap();
        let future = directory_recheck_deadline();
        let mut checks = DirectoryChecks {
            binding: "fixture".into(),
            due: known.into_iter().map(|path| (path, future)).collect(),
        };
        dir.save(DIRECTORY_CHECKS_FILE, &checks).unwrap();

        let run_round = || {
            save_folders(&state, &profile, &folders).unwrap();
            dir.save("report.json", &json!({"state":"starting"}))
                .unwrap();
            let state = State::new(state.dir.clone()).unwrap();
            let profile = profile.clone();
            let backend = Backend::new(provider.clone());
            let worker =
                thread::spawn(move || run(&state, &profile, backend, "fixture".into(), vec![]));
            let deadline = Instant::now() + Duration::from_secs(5);
            let result = loop {
                let report = dir.read::<Value>("report.json").unwrap_or_default();
                if matches!(report["state"].as_str(), Some("idle" | "error"))
                    || worker.is_finished()
                    || Instant::now() >= deadline
                {
                    break report;
                }
                thread::sleep(Duration::from_millis(10));
            };
            fs::write(dir.dir.join("folders.json"), b"stop disposable worker").unwrap();
            assert!(worker.join().unwrap().is_err());
            result
        };

        let first = run_round();
        assert_eq!(first["state"], "idle", "{first}");
        assert!(provider.metadata_lookups.lock().unwrap().is_empty());
        let recorded: DirectoryChecks = dir.read(DIRECTORY_CHECKS_FILE).unwrap();
        assert_eq!(
            recorded.due, checks.due,
            "a local scan changed the recheck deadline"
        );

        provider
            .rename(&original.remote_id, "/retained-empty")
            .unwrap();
        checks.due.insert(target.into(), 0);
        dir.save(DIRECTORY_CHECKS_FILE, &checks).unwrap();
        let second = run_round();
        assert_eq!(second["state"], "idle", "{second}");
        assert_eq!(
            *provider.metadata_lookups.lock().unwrap(),
            ["/backup", target]
        );
        let entries = provider.list_all().unwrap();
        let recreated = entries.iter().find(|entry| entry.path == target).unwrap();
        assert_ne!(recreated.remote_id, original.remote_id);
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == "/retained-empty"
                    && entry.remote_id == original.remote_id)
        );
        let recorded: DirectoryChecks = dir.read(DIRECTORY_CHECKS_FILE).unwrap();
        assert!(recorded.due[target] > epoch_seconds());
    }

    #[test]
    fn backup_failure_remains_visible_after_retry_and_worker_restart() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::new(temp.path().join("state")).unwrap();
        let profile = Profile {
            id: "failed-directory-lookup".into(),
            kind: "onedrive".into(),
            mount_path: temp.path().join("mount"),
            ..Default::default()
        };
        let folders = [Folder {
            local: temp.path().join("source"),
            remote: "/backup".into(),
            enabled: true,
        }];
        fs::create_dir(&folders[0].local).unwrap();
        save_folders(&state, &profile, &folders).unwrap();
        let dir = directory(&state, &profile).unwrap();
        let provider = OpaqueProvider::default();
        let conflict = provider.upload("/backup", b"remote file".to_vec()).unwrap();
        let worker_state = State::new(state.dir.clone()).unwrap();
        let worker_profile = profile.clone();
        let backend = Backend::new(provider.clone());
        let worker = thread::spawn(move || {
            run(
                &worker_state,
                &worker_profile,
                backend,
                "fixture".into(),
                vec![],
            )
        });
        let wait_for_status = |expected| {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let report = dir.read::<Value>("report.json").unwrap_or_default();
                if report["state"].as_str() == Some(expected)
                    || worker.is_finished()
                    || Instant::now() >= deadline
                {
                    break report;
                }
                thread::sleep(Duration::from_millis(10));
            }
        };
        let failed = wait_for_status("error");
        provider
            .rename(&conflict.remote_id, "/retained-file")
            .unwrap();
        let completed = wait_for_status("idle");
        fs::write(dir.dir.join("folders.json"), b"stop disposable worker").unwrap();
        assert!(worker.join().unwrap().is_err());

        let reason = "远端路径已存在同名文件";
        assert_eq!(failed["state"], "error", "{failed}");
        assert_eq!(failed["error"], reason);
        assert_eq!(failed["last_error"], reason);
        assert_eq!(completed["state"], "idle", "{completed}");
        assert_eq!(completed["last_error"], reason);

        save_folders(&state, &profile, &folders).unwrap();
        let session = format!("session-{}.json", profile.id);
        state.save(&session, &json!({"binding":"fixture"})).unwrap();
        assert!(prepare_worker(&state, &profile).unwrap());
        assert_eq!(report(&state, &profile).unwrap()["last_error"], reason);
        state.save(&session, &json!({"binding":"other"})).unwrap();
        assert!(prepare_worker(&state, &profile).unwrap());
        assert!(report(&state, &profile).unwrap()["last_error"].is_null());
    }

    #[test]
    fn only_unchanged_create_intents_can_resume_the_owned_session() {
        let record = Record {
            intent: Some("original-digest".into()),
            ..Default::default()
        };
        let entry = twodrive_dev::model::MetadataEntry {
            remote_id: "opaque-resumed".into(),
            path: "/backup/file".into(),
            parent_path: "/backup".into(),
            name: "file".into(),
            is_dir: false,
            size: 4,
            modified_unix: 0,
            created_unix: None,
            etag: "completed".into(),
        };
        assert!(
            resume_matching_create(&record, "original-digest", || Ok(Some(entry)))
                .unwrap()
                .is_some()
        );
        for (record, digest) in [
            (record, "changed-source"),
            (
                Record {
                    intent: Some("original-digest".into()),
                    etag: Some("old-version".into()),
                    ..Default::default()
                },
                "original-digest",
            ),
            (Record::default(), "original-digest"),
        ] {
            assert!(
                resume_matching_create(&record, digest, || panic!(
                    "unverified source/version resumed"
                ))
                .unwrap()
                .is_none()
            );
        }
    }
    #[test]
    fn backup_recovery_uses_opaque_ids_and_preserves_conflicts() {
        let p = OpaqueProvider::default();
        let entry = p.upload("/backup/file", b"committed".to_vec()).unwrap();
        let backend = Backend::new(p);
        let temp = tempfile::tempdir().unwrap();
        let pause = temp.path().join("paused");
        let hash = format!("{:x}", Sha256::digest(b"committed"));
        let mut record = Record {
            intent: Some(hash.clone()),
            etag: Some("old".into()),
            ..Default::default()
        };
        reconcile_intent(&backend, "/backup/file", &mut record, &pause).unwrap();
        assert_eq!(record.hash, hash);
        assert_eq!(record.etag.as_deref(), Some(entry.etag.as_str()));
        assert!(record.intent.is_none());
        record.intent = Some(format!("{:x}", Sha256::digest(b"uncommitted")));
        record.etag = Some("old".into());
        assert!(reconcile_intent(&backend, "/backup/file", &mut record, &pause).is_err());
        assert!(record.intent.is_some());
        assert_eq!(backend.download(&entry.remote_id).unwrap(), b"committed");
    }
}
