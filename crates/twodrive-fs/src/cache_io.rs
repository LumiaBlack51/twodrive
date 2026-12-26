use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use twodrive_core::{Database, FileRecord, FileState};

pub(crate) fn read_slice(path: &Path, offset: u64, size: u32) -> anyhow::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; size as usize];
    let read = file.read(&mut data)?;
    data.truncate(read);
    Ok(data)
}

pub(crate) fn write_slice(path: &Path, offset: u64, data: &[u8]) -> anyhow::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)?;
    Ok(())
}

pub(crate) fn has_existing_cache(record: &FileRecord) -> bool {
    matches!(
        record.state,
        FileState::LocalOnly
            | FileState::Cached
            | FileState::Pinned
            | FileState::Writing
            | FileState::Incomplete
            | FileState::Dirty
            | FileState::Uploading
    ) && record.cache_path.as_deref().is_some_and(|path| {
        fs::metadata(path).is_ok_and(|metadata| {
            !matches!(record.state, FileState::Cached | FileState::Pinned)
                || metadata.len() == record.metadata.size
        })
    })
}

pub(crate) fn reconcile_cached_record(
    db: &Database,
    record: &FileRecord,
) -> anyhow::Result<FileRecord> {
    if matches!(record.state, FileState::Cached | FileState::Pinned)
        && let Some(path) = &record.cache_path
        && fs::metadata(path).is_ok_and(|metadata| metadata.len() != record.metadata.size)
    {
        db.invalidate_cached_snapshot(record)?;
        return db
            .get_by_remote_id(&record.metadata.remote_id)?
            .ok_or_else(|| anyhow::anyhow!("cache record disappeared"));
    }
    Ok(record.clone())
}

pub(crate) fn download_cache_path(
    cache_dir: &Path,
    remote_id: &str,
    generation: i64,
) -> std::path::PathBuf {
    cache_dir.join(format!(
        "{}-download-{generation}",
        sanitize_cache_name(remote_id)
    ))
}

pub(crate) fn sanitize_cache_name(remote_id: &str) -> String {
    // Snapshot IDs can include an entire encoded cloud path. Reserve room
    // for generation and staging suffixes and never alias two escaped IDs.
    // Existing cache paths remain authoritative in SQLite.
    if !remote_id.is_empty()
        && remote_id.len() <= 128
        && remote_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        remote_id.to_owned()
    } else {
        // '~' cannot occur in a legacy sanitized name or a pass-through ID.
        format!("~{:x}", Sha256::digest(remote_id.as_bytes()))
    }
}

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(unix)]
pub(crate) fn current_gid() -> u32 {
    unsafe { libc::getgid() }
}

pub(crate) fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{nanos}-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_fit_long_snapshots_and_keep_generations_distinct() {
        let path = |id: &str, generation| download_cache_path(Path::new(""), id, generation);
        let long = "a".repeat(1024);
        let key = path(&long, i64::MAX);
        assert!(key.with_extension("tmp").as_os_str().len() <= 255);
        assert_ne!(key, path(&long, 0));
        assert_ne!(key, path(&format!("{long}b"), i64::MAX));
        assert_ne!(path("a/b", 1), path("a_b", 1));
        assert_ne!(path("a:b", 1), path("a/b", 1));
        assert_eq!(path("local-123_x", 1), Path::new("local-123_x-download-1"));
    }
}
