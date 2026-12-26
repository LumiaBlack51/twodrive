use twodrive_backend::CloudBackend;
use twodrive_core::Database;

pub fn sync_metadata<B: CloudBackend>(db: &Database, backend: &B) -> anyhow::Result<usize> {
    let entries = backend.list_all()?;
    let count = entries.len();
    db.upsert_metadata_batch(&entries)?;
    Ok(count)
}

pub fn sync_delta_metadata<B: CloudBackend>(db: &Database, backend: &B) -> anyhow::Result<usize> {
    sync_delta_checked(db, backend, &mut || Ok(()))
}

pub(crate) fn sync_delta_checked<B: CloudBackend>(
    db: &Database,
    backend: &B,
    check: &mut dyn FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    sync_delta_inner(
        db,
        backend,
        check,
        #[cfg(test)]
        || Ok(()),
    )
}

pub(crate) fn sync_delta_inner<B: CloudBackend>(
    db: &Database,
    backend: &B,
    check: &mut dyn FnMut() -> anyhow::Result<()>,
    #[cfg(test)] mut before_delete: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    if backend.uses_directory_metadata() {
        return Ok(0);
    }
    let delta = backend.list_delta_checked(db.delta_link()?.as_deref(), check)?;
    // An interrupted write must not hold back unrelated delta pages. Retry
    // older notices independently, without a database lock across network I/O.
    check()?;
    let deferred = db.settled_delta_deletions()?;
    for remote_id in &delta.deleted_remote_ids {
        check()?;
        if let Some(record) = db.get_by_cloud_remote_id(remote_id)? {
            #[cfg(test)]
            before_delete()?;
            db.apply_delta_deletion(&record)?;
        }
    }
    for record in deferred {
        if let Some(cloud) = record.cloud_remote_id.as_deref() {
            // A single lookup may block until its own timeout. Do not start a
            // second one or settle a deletion once shutdown is requested.
            check()?;
            let result = backend.get_metadata(cloud);
            check()?;
            match result {
                Ok(remote) => db.resolve_delta_deletion(&record, remote.is_some())?,
                Err(_) => eprintln!("twodrive: remote deletion verification deferred"),
            }
        }
    }

    check()?;
    let count = delta.entries.len();
    db.upsert_metadata_batch(&delta.entries)?;
    check()?;
    if let Some(delta_link) = delta.delta_link {
        db.set_delta_link(&delta_link)?;
    }
    Ok(count)
}
