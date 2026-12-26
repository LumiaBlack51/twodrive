use super::state::{FileSnapshot, KnownFolderRoot, KnownFolderState, KnownFolderUploadJob};
use super::uploads::process_known_folder_uploads;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use twodrive_backend::CloudBackend;
use twodrive_core::{
    AppPaths, Config, Database, KnownFolderSourceState, inspect_known_folder_source,
    join_cloud_path, known_folder_sources, normalize_cloud_path,
};

pub(super) fn configured_known_folders(
    config: &Config,
    paths: &AppPaths,
) -> anyhow::Result<Vec<KnownFolderRoot>> {
    let mut roots = Vec::new();
    for diagnostic in known_folder_sources(config, paths)? {
        for warning in &diagnostic.warnings {
            eprintln!("twodrive: known folder {}: {warning}", diagnostic.remote);
        }
        if diagnostic.state != KnownFolderSourceState::Ready {
            eprintln!(
                "twodrive: known folder {} source {}: {}",
                diagnostic.remote,
                diagnostic.state.as_str(),
                diagnostic.message
            );
            continue;
        }
        if config.known_folders.folders[diagnostic.index]
            .remote
            .trim()
            .is_empty()
        {
            continue;
        }
        roots.push(KnownFolderRoot {
            local: diagnostic.local,
            remote: diagnostic.remote,
        });
    }
    Ok(roots)
}

pub(super) fn sync_known_folder_paths<B: CloudBackend>(
    paths: &AppPaths,
    backend: &B,
    db: &Database,
    config: &Config,
    roots: &[KnownFolderRoot],
    pending: &HashSet<PathBuf>,
    state: &mut KnownFolderState,
) -> anyhow::Result<()> {
    let mut jobs = Vec::new();
    let mut removed = false;
    // A source may have gone offline during debounce. A stale notification
    // must not discard jobs just because its entire root has disappeared.
    let ready = configured_known_folders(config, paths)?;
    for path in pending {
        for root in roots.iter().filter(|root| path.starts_with(&root.local)) {
            if !ready
                .iter()
                .any(|r| r.local == root.local && r.remote == root.remote)
            {
                continue;
            }
            match source_entry(root, path) {
                Ok(Some(_)) => {
                    Scan::new(config, root, state, Some(&mut jobs)).visit(path, None, true)?
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    state.clear_scan_error(root, path);
                    state.remove_path(root, path);
                    removed = true;
                }
                Ok(None) => {}
                Err(err) => state.record_scan_error(root, path, None, err),
            }
        }
    }
    for root in roots.iter().filter(|r| ready.contains(r)) {
        if pending.iter().any(|path| path.starts_with(&root.local)) {
            state.retire_obsolete_scan_errors(root, config);
        }
    }
    process_known_folder_uploads(paths, backend, db, config, jobs, state)?;
    if removed {
        state.save(&paths.data_dir)
    } else {
        state.save_scan_progress(&paths.data_dir)
    }
}

pub(super) fn sync_known_folder_root<B: CloudBackend>(
    paths: &AppPaths,
    backend: &B,
    db: &Database,
    config: &Config,
    root: &KnownFolderRoot,
    state: &mut KnownFolderState,
) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    let source_state = inspect_known_folder_source(&root.local, &home, &paths.mount_dir);
    if source_state != KnownFolderSourceState::Ready {
        eprintln!(
            "twodrive: known folder {} source {}: {}",
            root.remote,
            source_state.as_str(),
            source_state.message()
        );
        return Ok(());
    }
    let mut jobs = Vec::new();
    collect_local_path(config, root, &root.local, state, &mut jobs)?;
    state.retire_obsolete_scan_errors(root, config);
    process_known_folder_uploads(paths, backend, db, config, jobs, state)?;
    state.save_scan_progress(&paths.data_dir)
}

pub(super) fn baseline_known_folder_path(
    config: &Config,
    root: &KnownFolderRoot,
    state: &mut KnownFolderState,
) -> anyhow::Result<()> {
    let start_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos()
        .try_into()?;
    Scan::new(config, root, state, None).visit(&root.local, Some(start_ns), false)
}

pub(super) fn collect_local_path(
    config: &Config,
    root: &KnownFolderRoot,
    path: &Path,
    state: &mut KnownFolderState,
    jobs: &mut Vec<KnownFolderUploadJob>,
) -> anyhow::Result<()> {
    Scan::new(config, root, state, Some(jobs)).visit(path, None, false)
}

// Retry only the failed paths of still-active mappings. A full scan may be
// disabled, and an old failure must not grant access to a retired source.
pub(super) fn retry_failed_scans<B: CloudBackend>(
    paths: &AppPaths,
    backend: &B,
    db: &Database,
    config: &Config,
    roots: &[KnownFolderRoot],
    state: &mut KnownFolderState,
) -> anyhow::Result<()> {
    if state.scan_errors.is_empty() {
        return Ok(());
    }
    let ready = configured_known_folders(config, paths)?;
    for root in roots.iter().filter(|r| ready.contains(r)) {
        state.retire_obsolete_scan_errors(root, config);
    }
    let mut jobs = Vec::new();
    for (root, path) in state.scan_errors.keys().cloned().collect::<Vec<_>>() {
        if !roots.contains(&root)
            || !ready.contains(&root)
            || !state
                .scan_errors
                .contains_key(&(root.clone(), path.clone()))
        {
            continue;
        }
        match source_entry(&root, &path) {
            Ok(Some(_)) => collect_local_path(config, &root, &path, state, &mut jobs)?,
            Err(err) if err.kind() == ErrorKind::NotFound => state.clear_scan_error(&root, &path),
            _ => {}
        }
    }
    process_known_folder_uploads(paths, backend, db, config, jobs, state)?;
    state.save_scan_progress(&paths.data_dir)
}

impl KnownFolderState {
    // Normal traversal never visits descendants of a removed, excluded or
    // symlinked directory. Reconcile their diagnostics separately from uploads.
    fn retire_obsolete_scan_errors(&mut self, root: &KnownFolderRoot, config: &Config) {
        if self.scan_errors.is_empty() {
            return;
        }
        let Ok(metadata) = fs::symlink_metadata(&root.local) else {
            return;
        };
        if !metadata.is_dir() {
            return;
        }
        let mut retired_baseline = false;
        self.scan_errors.retain(|(mapping, path), baseline| {
            if mapping != root {
                return true;
            }
            let excluded = path
                .strip_prefix(&root.local)
                .is_ok_and(|relative| should_skip(relative, config));
            let obsolete = excluded
                || match descendant_entry(root, path, metadata.clone()) {
                    Ok(None) => true,
                    Err(err) => {
                        matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                    }
                    Ok(Some(_)) => false,
                };
            if obsolete {
                self.scan_errors_changed = true;
                retired_baseline |= baseline.is_some();
            }
            !obsolete
        });
        if retired_baseline {
            self.baseline_initialized = !self.scan_errors.values().any(Option::is_some);
        }
    }

    fn record_scan_error(
        &mut self,
        root: &KnownFolderRoot,
        path: &Path,
        initial: Option<i64>,
        err: std::io::Error,
    ) {
        let key = (root.clone(), path.to_owned());
        let baseline = self.scan_errors.get(&key).copied().flatten().or(initial);
        if self.scan_errors.insert(key, baseline) != Some(baseline) {
            eprintln!(
                "twodrive: known folder scan incomplete, will retry {}: {err}",
                path.display()
            );
            self.scan_errors_changed = true;
        }
        if baseline.is_some() {
            self.baseline_initialized = false;
        }
    }

    fn clear_scan_error(&mut self, root: &KnownFolderRoot, path: &Path) {
        if !self.scan_errors.is_empty()
            && let Some(baseline) = self.scan_errors.remove(&(root.clone(), path.to_owned()))
        {
            self.scan_errors_changed = true;
            if baseline.is_some() {
                self.baseline_initialized = !self.scan_errors.values().any(Option::is_some);
            }
        }
    }
}

fn changed_since(metadata: &fs::Metadata, cutoff: i64) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata
            .ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.ctime_nsec())
            > cutoff
    }
    #[cfg(not(unix))]
    {
        metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_none_or(|d| d.as_nanos() > cutoff as u128)
    }
}

// Share traversal and failure handling between the first baseline, startup,
// periodic scans and watch events. Only local I/O failures are recoverable here.
// Configuration, path computation and database errors must still propagate.
struct Scan<'a> {
    config: &'a Config,
    root: &'a KnownFolderRoot,
    state: &'a mut KnownFolderState,
    jobs: Option<&'a mut Vec<KnownFolderUploadJob>>,
    queued: Option<HashSet<String>>,
}

impl<'a> Scan<'a> {
    fn new(
        config: &'a Config,
        root: &'a KnownFolderRoot,
        state: &'a mut KnownFolderState,
        jobs: Option<&'a mut Vec<KnownFolderUploadJob>>,
    ) -> Self {
        Self {
            config,
            root,
            state,
            jobs,
            queued: None,
        }
    }

    fn visit(
        &mut self,
        path: &Path,
        initial: Option<i64>,
        direct_event: bool,
    ) -> anyhow::Result<()> {
        if should_skip(path.strip_prefix(&self.root.local)?, self.config) {
            self.state.clear_scan_error(self.root, path);
            return Ok(());
        }
        let initial = if self.state.scan_errors.is_empty() {
            initial
        } else {
            self.state
                .scan_errors
                .get(&(self.root.clone(), path.to_owned()))
                .copied()
                .unwrap_or(initial)
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.state.clear_scan_error(self.root, path);
                return Ok(());
            }
            Err(err) => {
                self.state.record_scan_error(self.root, path, initial, err);
                return Ok(());
            }
        };
        if metadata.is_symlink() {
            return Ok(());
        }
        if metadata.is_dir() {
            let entries = match fs::read_dir(path) {
                Ok(entries) => entries,
                Err(err) => {
                    self.state.record_scan_error(self.root, path, initial, err);
                    return Ok(());
                }
            };
            let mut complete = true;
            for entry in entries {
                match entry {
                    Ok(entry) => self.visit(&entry.path(), initial, false)?,
                    Err(err) => {
                        // An iterator error has no child name. Retry this directory.
                        complete = false;
                        self.state.record_scan_error(self.root, path, initial, err);
                    }
                }
            }
            if complete
                && !self.state.scan_errors.is_empty()
                && self
                    .state
                    .scan_errors
                    .contains_key(&(self.root.clone(), path.to_owned()))
            {
                self.state.clear_scan_error(self.root, path);
                self.state
                    .watch_repairs
                    .insert((self.root.clone(), path.to_owned()));
            }
            return Ok(());
        }
        self.state.clear_scan_error(self.root, path);
        if !metadata.is_file() {
            return Ok(());
        }

        let snapshot = FileSnapshot::from_metadata(&metadata);
        let remote_path = remote_path_for(self.root, path)?;
        let key = (path.to_string_lossy().into_owned(), remote_path.clone());
        let previous = self.state.files.get(&key);
        // A newly accessible subtree can contain files saved after startup.
        // Baseline only its unseen history, not edits or explicit notifications.
        if let Some(cutoff) = initial
            && !direct_event
            && previous.is_none()
            && (self.jobs.is_none() || !changed_since(&metadata, cutoff))
        {
            let queued = self.queued.get_or_insert_with(|| {
                self.state
                    .pending
                    .keys()
                    .map(|(local, _)| local.clone())
                    .collect()
            });
            if !queued.contains(&key.0) {
                self.state.adopted.insert(key.clone());
                self.state.files.insert(key, snapshot);
                return Ok(());
            }
        }
        let Some(jobs) = &mut self.jobs else {
            return Ok(());
        };
        // A direct change notification outweighs the old, ambiguous signature.
        // Scans, in contrast, learn the extra evidence without re-uploading
        // unchanged history. A new baseline never replaces a saved job.
        if let Some(old) = previous {
            if old == &snapshot && (!direct_event || old.change_stamp.is_some()) {
                return Ok(());
            }
            if !direct_event && old.matches_legacy(&snapshot) {
                self.state.adopted.insert(key.clone());
                self.state.files.insert(key, snapshot);
                return Ok(());
            }
        }
        jobs.push(KnownFolderUploadJob {
            local_path: path.to_path_buf(),
            remote_path,
            snapshot,
        });
        Ok(())
    }
}

pub(super) fn remote_path_for(root: &KnownFolderRoot, path: &Path) -> anyhow::Result<String> {
    let relative = path.strip_prefix(&root.local)?;
    anyhow::ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
        "invalid relative known-folder path"
    );
    let mut remote = root.remote.clone();
    for part in relative.components() {
        let value = part.as_os_str().to_string_lossy();
        if !value.is_empty() {
            remote = join_cloud_path(&remote, &value);
        }
    }
    Ok(normalize_cloud_path(&remote))
}

pub(super) fn parent_cloud_path(path: &str) -> Option<String> {
    let path = normalize_cloud_path(path);
    let (parent, _) = path.rsplit_once('/')?;
    if parent.is_empty() {
        Some("/".to_string())
    } else {
        Some(parent.to_string())
    }
}

pub(super) fn should_skip(path: &Path, config: &Config) -> bool {
    path.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|name| skip_name(name, config))
    })
}

pub(super) fn matching_root<'a>(
    roots: &'a [KnownFolderRoot],
    local: &Path,
    remote: &str,
) -> Option<&'a KnownFolderRoot> {
    roots
        .iter()
        .filter(|root| {
            local.starts_with(&root.local)
                && remote_path_for(root, local).is_ok_and(|path| path == remote)
        })
        .max_by_key(|root| root.local.components().count())
}

// Check each ancestor before descending, just like a recursive scan. A queued
// path may have been replaced by a link while the daemon was stopped.
pub(super) fn source_metadata(
    root: &KnownFolderRoot,
    path: &Path,
) -> std::io::Result<Option<fs::Metadata>> {
    Ok(source_entry(root, path)?.filter(fs::Metadata::is_file))
}

pub(super) fn source_entry(
    root: &KnownFolderRoot,
    path: &Path,
) -> std::io::Result<Option<fs::Metadata>> {
    let Ok(metadata) = fs::symlink_metadata(&root.local) else {
        return Ok(None);
    };
    if !metadata.is_dir() {
        return Ok(None);
    }
    descendant_entry(root, path, metadata)
}

// Unlike source_entry, None below a verified directory means the relative
// path is outside the scan scope. Permission and other I/O errors propagate.
fn descendant_entry(
    root: &KnownFolderRoot,
    path: &Path,
    mut metadata: fs::Metadata,
) -> std::io::Result<Option<fs::Metadata>> {
    let mut current = root.local.clone();
    for part in path
        .strip_prefix(&root.local)
        .map_err(std::io::Error::other)?
        .components()
    {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Ok(None);
        }
        current.push(part);
        metadata = fs::symlink_metadata(&current)?;
        if metadata.is_symlink() {
            return Ok(None);
        }
    }
    Ok(Some(metadata))
}

fn skip_name(name: &str, config: &Config) -> bool {
    if config
        .known_folders
        .exclude_names
        .iter()
        .any(|excluded| name == excluded)
    {
        return true;
    }
    if matches!(name, "." | "..") {
        return true;
    }
    if name.starts_with(".") && name != "." {
        return true;
    }
    if config.sync.exclude_name_regexes.matches(name)
        || name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swo")
        || name.ends_with(".swx")
        || matches!(name, "Thumbs.db" | "desktop.ini" | ".DS_Store")
    {
        return true;
    }
    config
        .known_folders
        .exclude_suffixes
        .iter()
        .any(|suffix| name.ends_with(suffix))
}
