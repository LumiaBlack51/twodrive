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
    )
}

pub fn mount_backend<B: CloudBackend>(
    mount_dir: PathBuf,
    db: Database,
    cache_dir: PathBuf,
    backend: B,
    upload_concurrency: usize,
) -> anyhow::Result<()> {
    mount_backend_with_retention(
        mount_dir,
        db,
        cache_dir,
        backend,
        upload_concurrency,
        Config::default().cache_retain_seconds()?,
    )
}

fn mount_backend_with_retention<B: CloudBackend>(
    mount_dir: PathBuf,
    db: Database,
    cache_dir: PathBuf,
    backend: B,
    upload_concurrency: usize,
    retain_seconds: i64,
) -> anyhow::Result<()> {
    // No live handles exist yet; reconcile the durable local cache before serving requests.
    recover_interrupted_writes(&db)?;
    let recovery_cache = cache_dir.clone();
    let fs = TwoDriveFs::new_with_upload_concurrency(db, cache_dir, backend, upload_concurrency)?;
    let (stop_tx, stop_rx) = mpsc::channel();
    let recovery_db = fs.db.clone();
    let recovery_backend = Arc::clone(&fs.backend);
    let sender = fs.upload_pool.sender.clone();
    let (timer_stop, timer_wait) = mpsc::channel();
    let timer_db = recovery_db.clone();
    let timer_queue = sender.clone();
    let timer = thread::spawn(move || {
        while timer_wait.recv_timeout(Duration::from_secs(5))
            == Err(mpsc::RecvTimeoutError::Timeout)
        {
            if let Err(err) = crate::recovery::enqueue_due_checkpoints(&timer_db, &timer_queue) {
                eprintln!("twodrive: open-file upload scan deferred: {err:#}");
            }
        }
    });
    let stopping = Arc::new(AtomicBool::new(false));
    let stop_check = Arc::clone(&stopping);
    let recovery = thread::spawn(move || {
        loop {
            // Replay via the normal workers so recovery and new saves share item locks.
            if let Err(err) = enqueue_recovery(&recovery_db, &sender) {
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
            match stop_rx.recv_timeout(Duration::from_secs(60)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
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
    let _ = stop_tx.send(());
    let _ = timer_stop.send(());
    let _ = timer.join();
    let _ = recovery.join();
    result?;
    Ok(())
}

fn maintain_cache(db: &Database, cache: &Path, retain_seconds: i64) -> anyhow::Result<()> {
    db.prune_cache(retain_seconds)?;
    db.prune_retired_cache(cache)?;
    crate::snapshot::prune_abandoned(cache)?;
    crate::office::maintain(cache, db)?;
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
