use super::state::{FileSnapshot, KnownFolderRoot, KnownFolderState, KnownFolderUploadJob};
use super::uploads::process_known_folder_uploads;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use twodrive_backend::CloudBackend;
use twodrive_core::{
    AppPaths, Config, Database, KnownFolderSourceState, inspect_known_folder_source,
    join_cloud_path, known_folder_diagnostics, normalize_cloud_path,
};

pub(super) fn configured_known_folders(
    config: &Config,
    paths: &AppPaths,
) -> anyhow::Result<Vec<KnownFolderRoot>> {
    let mut roots = Vec::new();
    for diagnostic in known_folder_diagnostics(config, paths)? {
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
                Ok(Some(_)) => collect_local_path(config, root, path, state, &mut jobs)?,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    state.remove_path(root, path);
                    removed = true;
                }
                Ok(None) => {}
                Err(err) => eprintln!("twodrive: cannot inspect known folder event: {err}"),
            }
        }
    }
    process_known_folder_uploads(paths, backend, db, config, jobs, state)?;
    if removed {
        state.save(&paths.data_dir)?;
    }
    Ok(())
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
    process_known_folder_uploads(paths, backend, db, config, jobs, state)
}

pub(super) fn baseline_known_folder_path(
    config: &Config,
    root: &KnownFolderRoot,
    state: &mut KnownFolderState,
) -> anyhow::Result<()> {
    let queued = state
        .pending
        .keys()
        .map(|(local, _)| local.clone())
        .collect();
    baseline_path(config, root, &root.local, state, &queued)
}

fn baseline_path(
    config: &Config,
    root: &KnownFolderRoot,
    path: &Path,
    state: &mut KnownFolderState,
    queued: &HashSet<String>,
) -> anyhow::Result<()> {
    if should_skip(path.strip_prefix(&root.local)?, config) {
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            baseline_path(config, root, &entry?.path(), state, queued)?;
        }
    } else if metadata.is_file() && !queued.contains(path.to_string_lossy().as_ref()) {
        state
            .files
            .entry((
                path.to_string_lossy().into_owned(),
                remote_path_for(root, path)?,
            ))
            .or_insert_with(|| FileSnapshot::from_metadata(&metadata));
    }
    Ok(())
}

pub(super) fn collect_local_path(
    config: &Config,
    root: &KnownFolderRoot,
    path: &Path,
    state: &KnownFolderState,
    jobs: &mut Vec<KnownFolderUploadJob>,
) -> anyhow::Result<()> {
    if should_skip(path.strip_prefix(&root.local)?, config) {
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            collect_local_path(config, root, &entry.path(), state, jobs)?;
        }
        return Ok(());
    }
    if !metadata.is_file() {
        return Ok(());
    }

    let snapshot = FileSnapshot::from_metadata(&metadata);
    let remote_path = remote_path_for(root, path)?;
    let key = (path.to_string_lossy().into_owned(), remote_path.clone());
    if state.files.get(&key) == Some(&snapshot) {
        return Ok(());
    }

    jobs.push(KnownFolderUploadJob {
        local_path: path.to_path_buf(),
        remote_path,
        snapshot,
    });
    Ok(())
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

fn source_entry(root: &KnownFolderRoot, path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    let mut current = root.local.clone();
    let Ok(mut metadata) = fs::symlink_metadata(&current) else {
        return Ok(None);
    };
    if !metadata.is_dir() {
        return Ok(None);
    }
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
