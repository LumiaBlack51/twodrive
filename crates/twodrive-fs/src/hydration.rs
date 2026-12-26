use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use twodrive_backend::CloudBackend;
use twodrive_core::{Database, FileRecord, normalize_cloud_path};

use crate::activity::ActivityGuard;
use crate::cache_io::{download_cache_path, has_existing_cache, reconcile_cached_record};
use crate::locks::item_sync_lock;

pub fn hydrate_pending_pins<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
) -> anyhow::Result<usize> {
    let records = db
        .all_records()?
        .into_iter()
        .filter(|record| {
            !record.metadata.is_dir && record.effective_pinned() && !has_existing_cache(record)
        })
        .collect::<Vec<_>>();
    let mut hydrated = 0;
    for record in records {
        match hydrate_pinned_record(db, cache_dir, backend, &record) {
            Ok(_) => hydrated += 1,
            Err(err) => {
                eprintln!(
                    "twodrive: pinned hydration remains queued for {}: {err:#}",
                    record.metadata.path
                );
            }
        }
    }
    Ok(hydrated)
}

pub fn hydrate_record<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
    record: &FileRecord,
) -> anyhow::Result<PathBuf> {
    hydrate_current(db, cache_dir, backend, record, false)
}

pub(crate) fn hydrate_pinned_record<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
    record: &FileRecord,
) -> anyhow::Result<PathBuf> {
    hydrate_current(db, cache_dir, backend, record, true)
}

fn hydrate_current<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
    record: &FileRecord,
    require_pin: bool,
) -> anyhow::Result<PathBuf> {
    let current = db.get_by_remote_id(&record.metadata.remote_id)?;
    let record = reconcile_cached_record(db, current.as_ref().unwrap_or(record))?;
    let generation = db.download_generation(&record.metadata.remote_id)?;
    hydrate_version(db, cache_dir, backend, &record, generation, require_pin)
}

pub(crate) fn hydrate_generation<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
    record: &FileRecord,
    generation: i64,
) -> anyhow::Result<PathBuf> {
    hydrate_version(db, cache_dir, backend, record, generation, false)
}

fn hydrate_version<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
    record: &FileRecord,
    generation: i64,
    require_pin: bool,
) -> anyhow::Result<PathBuf> {
    if record.metadata.is_dir {
        anyhow::bail!("cannot hydrate a directory");
    }
    let lock = item_sync_lock(&format!("hydrate:{}", record.metadata.remote_id));
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("hydration lock poisoned"))?;
    let refreshed = db.get_by_remote_id(&record.metadata.remote_id)?;
    // Recheck after selecting the cache. A replacement between these reads
    // must invalidate an old deferred open before the cache fast path.
    check_download_generation(db, &record.metadata.remote_id, generation)?;
    let record = refreshed.as_ref().unwrap_or(record);

    if has_existing_cache(record)
        && let Some(cache_path) = &record.cache_path
    {
        db.mark_cache_accessed(&record.metadata.remote_id)?;
        return Ok(cache_path.clone());
    }

    anyhow::ensure!(
        record.state != twodrive_core::FileState::LocalOnly,
        "local-only content is unavailable; preserve its metadata for recovery"
    );
    if !db.claim_download(&record.metadata.remote_id, generation, require_pin)? {
        return Err(hydration_cancelled().into());
    }
    fs::create_dir_all(cache_dir)?;

    let mut activity = ActivityGuard::start(
        cache_dir,
        "download",
        &record.metadata.path,
        &record.metadata.name,
        Some(record.metadata.size),
    );
    let cache_path = download_cache_path(cache_dir, &record.metadata.remote_id, generation);
    let tmp_path = cache_path.with_extension("tmp");
    let mut tmp_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)?;
    let cloud_remote_id = record
        .cloud_remote_id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("local-only file has no cloud content to hydrate"))?;
    let mut last_check = std::time::Instant::now();
    let result = verify_remote_version(db, backend, record).and_then(|_| {
        backend.download_sized_to(
            cloud_remote_id,
            record.metadata.size,
            &mut tmp_file,
            &mut |bytes_done| {
                if last_check.elapsed() >= Duration::from_millis(100) {
                    check_download_generation(db, &record.metadata.remote_id, generation)?;
                    last_check = std::time::Instant::now();
                }
                activity.set_progress(bytes_done, Some(record.metadata.size));
                Ok(())
            },
        )
    });
    drop(tmp_file);
    let result = result.and_then(|count| {
        anyhow::ensure!(
            count == record.metadata.size,
            "download returned an unexpected length"
        );
        verify_remote_version(db, backend, record)?;
        check_download_generation(db, &record.metadata.remote_id, generation)
    });
    let result = result.and_then(|_| {
        if db.finish_hydration(
            &record.metadata.remote_id,
            generation,
            &tmp_path,
            &cache_path,
        )? {
            Ok(cache_path)
        } else {
            Err(hydration_cancelled().into())
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
        let _ = db.fail_hydration(&record.metadata.remote_id, generation);
    }
    result
}

// A cloud edit can race a ranged download before the next delta poll. Do not
// publish bytes (including same-size edits) under an older version's metadata.
fn verify_remote_version<B: CloudBackend>(
    db: &Database,
    backend: &B,
    record: &FileRecord,
) -> anyhow::Result<()> {
    let cloud_id = record
        .cloud_remote_id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("local-only file has no cloud content"))?;
    let remote = backend
        .metadata_for_download(cloud_id, &record.metadata)?
        .ok_or_else(|| anyhow::anyhow!("cloud file no longer exists"))?;
    if remote.size != record.metadata.size || remote.etag != record.metadata.etag {
        db.upsert_metadata(&remote)?;
        return Err(hydration_cancelled().into());
    }
    Ok(())
}

pub(crate) fn check_download_generation(
    db: &Database,
    id: &str,
    generation: i64,
) -> anyhow::Result<()> {
    if db.download_generation(id)? != generation {
        return Err(hydration_cancelled().into());
    }
    Ok(())
}

pub fn pin_path<B: CloudBackend>(
    db: &Database,
    cache_dir: &Path,
    backend: &B,
    path: &str,
) -> anyhow::Result<usize> {
    let Some(record) = db.get_by_path(path)? else {
        anyhow::bail!(
            "path is not in twodrive metadata: {}",
            normalize_cloud_path(path)
        );
    };

    db.set_explicit_pin(&record.metadata.remote_id, true)?;
    if !record.metadata.is_dir {
        let updated = db
            .get_by_remote_id(&record.metadata.remote_id)?
            .unwrap_or(record);
        hydrate_pinned_record(db, cache_dir, backend, &updated)?;
        return Ok(1);
    }

    let mut count = 0;
    for child in db.list_descendants(&record.metadata.path)? {
        if !child.metadata.is_dir && child.effective_pinned() {
            let updated = db
                .get_by_remote_id(&child.metadata.remote_id)?
                .unwrap_or(child);
            hydrate_pinned_record(db, cache_dir, backend, &updated)?;
            count += 1;
        }
    }
    Ok(count)
}

pub fn unpin_path(db: &Database, path: &str) -> anyhow::Result<usize> {
    let Some(record) = db.get_by_path(path)? else {
        anyhow::bail!(
            "path is not in twodrive metadata: {}",
            normalize_cloud_path(path)
        );
    };

    db.set_explicit_pin(&record.metadata.remote_id, false)?;
    if !record.metadata.is_dir {
        return Ok(1);
    }

    Ok(db.list_descendants(&record.metadata.path)?.len())
}

fn hydration_cancelled() -> io::Error {
    #[cfg(unix)]
    {
        io::Error::from_raw_os_error(libc::ECANCELED)
    }
    #[cfg(windows)]
    {
        io::Error::from_raw_os_error(995)
    }
}
