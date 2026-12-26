use fuser::MountOption;
use std::fs::{self};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self};
use std::thread::{self};
use std::time::Duration;
use twodrive_backend::{CloudBackend, GraphBackend, MockBackend};
use twodrive_core::{AppPaths, Config, Database};

use crate::directory_requests::DirectoryRequests;
use crate::filesystem::TwoDriveFs;
use crate::metadata::{sync_delta_checked, sync_metadata};
use crate::recovery::{enqueue_recovery, recover_interrupted_writes};

pub fn mount_mock(paths: AppPaths) -> anyhow::Result<()> {
    cleanup_stale_mountpoint(&paths.mount_dir);
    paths.ensure()?;
    let config = Config::load_or_create(&paths)?;
    let db = Database::new(paths.db_path.clone())
        .with_name_exclusions(config.sync.exclude_name_regexes.clone());
    db.init()?;
    let backend = MockBackend::new();
    let config = Config::load_or_create(&paths)?;
    let upload_concurrency = config.power.ac_upload_concurrency.max(1) as usize;
    let count = sync_metadata(&db, &backend)?;
    println!("twodrive: loaded {count} mock metadata entries");
    println!("twodrive: database {}", db.path().display());
    println!("twodrive: cache {}", paths.cache_dir.display());
    println!("twodrive: mounting {}", paths.mount_dir.display());

    mount_backend_with_retention(
        paths.mount_dir.clone(),
        db,
        paths.cache_dir.clone(),
        backend,
        upload_concurrency,
        config.cache_retain_seconds()?,
        None,
    )?;
    Ok(())
}

pub fn mount_graph(paths: AppPaths) -> anyhow::Result<()> {
    cleanup_stale_mountpoint(&paths.mount_dir);
    paths.ensure()?;
    let config = Config::load_or_create(&paths)?;
    let db = Database::new(paths.db_path.clone())
        .with_name_exclusions(config.sync.exclude_name_regexes.clone());
    db.init()?;
    let backend = GraphBackend::from_paths(&paths)?;
    let config = Config::load_or_create(&paths)?;
    let upload_concurrency = config.power.ac_upload_concurrency.max(1) as usize;
    println!("twodrive: database {}", db.path().display());
    println!("twodrive: cache {}", paths.cache_dir.display());
    println!("twodrive: mounting {}", paths.mount_dir.display());

    mount_backend_with_retention(
        paths.mount_dir.clone(),
        db,
        paths.cache_dir.clone(),
        backend,
        upload_concurrency,
        config.cache_retain_seconds()?,
        None,
    )
}

pub fn mount_backend<B: CloudBackend>(
    mount_dir: PathBuf,
    db: Database,
    cache_dir: PathBuf,
    backend: B,
    upload_concurrency: usize,
) -> anyhow::Result<()> {
    mount_backend_with_directory_requests(
        mount_dir,
        db,
        cache_dir,
        backend,
        upload_concurrency,
        DirectoryRequests::default(),
    )
}

pub fn mount_backend_with_directory_requests<B: CloudBackend>(
    mount_dir: PathBuf,
    db: Database,
    cache_dir: PathBuf,
    backend: B,
    upload_concurrency: usize,
    requests: DirectoryRequests,
) -> anyhow::Result<()> {
    mount_backend_with_retention(
        mount_dir,
        db,
        cache_dir,
        backend,
        upload_concurrency,
        Config::default().cache_retain_seconds()?,
        Some(requests),
    )
}

fn mount_backend_with_retention<B: CloudBackend>(
    mount_dir: PathBuf,
    db: Database,
    cache_dir: PathBuf,
    backend: B,
    upload_concurrency: usize,
    retain_seconds: i64,
    directory_requests: Option<DirectoryRequests>,
) -> anyhow::Result<()> {
    // No live handles exist yet; reconcile the durable local cache before serving requests.
    recover_interrupted_writes(&db)?;
    let recovery_cache = cache_dir.clone();
    let mut fs =
        TwoDriveFs::new_with_upload_concurrency(db, cache_dir, backend, upload_concurrency)?;
    let (signal_tx, signal_rx) = mpsc::sync_channel(1);
    let desktop_controls = directory_requests.is_some();
    if let Some(requests) = directory_requests {
        fs = fs.with_directory_requests(requests);
        fs.cache_controls = Some(crate::cache_controls::CacheControls::new(
            fs.db.clone(),
            recovery_cache.clone(),
            fs.backend.clone(),
        ));
        fs.refresh_signal = Some(signal_tx.clone());
    }
    let recovery_db = fs.db.clone();
    let recovery_backend = Arc::clone(&fs.backend);
    let sender = fs.upload_pool.sender.clone();
    let stopping = Arc::new(AtomicBool::new(false));
    let stop_check = Arc::clone(&stopping);
    let recovery = thread::spawn(move || {
        loop {
            // Replay via the normal workers so recovery and new saves share item locks.
            if let Err(err) = enqueue_recovery(&recovery_db, &sender, !desktop_controls) {
                eprintln!("twodrive: recovery scan failed: {err:#}");
            }
            let result = sync_delta_checked(&recovery_db, recovery_backend.as_ref(), &mut || {
                anyhow::ensure!(!stop_check.load(Ordering::Relaxed), "delta_cancelled");
                Ok(())
            });
            if stop_check.load(Ordering::Relaxed) {
                break;
            }
            if let Err(err) = result {
                eprintln!("twodrive: metadata refresh deferred: {err:#}");
            }
            if let Err(err) = maintain_cache(&recovery_db, &recovery_cache, retain_seconds) {
                eprintln!("twodrive: cache maintenance deferred: {err:#}");
            }
            match signal_rx.recv_timeout(Duration::from_secs(60)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                _ => break,
            }
        }
    });
    let options = [
        MountOption::FSName("twodrive".to_string()),
        MountOption::DefaultPermissions,
    ];
    let result = fuser::mount2(fs, &mount_dir, &options);
    stopping.store(true, Ordering::Relaxed);
    drop(signal_tx);
    let _ = recovery.join();
    result?;
    Ok(())
}

fn maintain_cache(db: &Database, cache: &Path, retain_seconds: i64) -> anyhow::Result<()> {
    db.prune_cache(retain_seconds)?;
    db.prune_retired_cache(cache)?;
    Ok(())
}

pub(crate) fn cleanup_stale_mountpoint(mount_dir: &Path) {
    match fs::metadata(mount_dir) {
        Ok(_) => {}
        Err(err) if err.raw_os_error() == Some(libc::ENOTCONN) => {
            let _ = Command::new("fusermount3")
                .arg("-uz")
                .arg(mount_dir)
                .status();
        }
        Err(_) => {}
    }
}
