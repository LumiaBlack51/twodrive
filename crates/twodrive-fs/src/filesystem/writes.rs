use super::*;
#[cfg(test)]
use crate::conflicts::preserve_conflict_copy;
use std::os::unix::fs::MetadataExt;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResizeStep {
    Opened,
    Claimed,
    Resized,
    Sync,
    Synced,
    Published,
}

impl<B: CloudBackend> TwoDriveFs<B> {
    #[cfg(test)]
    pub(super) fn create_upload(
        &mut self,
        parent: u64,
        name: &OsStr,
        flags: i32,
    ) -> anyhow::Result<(u64, u64, FileAttr)> {
        self.create_upload_with_mode(parent, name, flags, 0o644)
    }

    pub(super) fn create_upload_with_mode(
        &mut self,
        parent: u64,
        name: &OsStr,
        flags: i32,
        mode: u32,
    ) -> anyhow::Result<(u64, u64, FileAttr)> {
        let parent_path = self
            .inodes
            .path_for_ino(parent)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("parent inode does not exist"))?;
        let parent_record = if parent == ROOT_INO {
            None
        } else {
            self.record_for_ino(parent)
        };
        if parent_record
            .as_ref()
            .is_some_and(|record| !record.metadata.is_dir)
        {
            anyhow::bail!("parent is not a directory");
        }
        let name = name
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("file name is not valid UTF-8"))?;
        if name.is_empty() || name.contains('/') {
            anyhow::bail!("invalid file name");
        }

        let path = join_cloud_path(&parent_path, name);
        if let Some(existing) = self.db.get_by_path(&path)? {
            if flags & libc::O_EXCL != 0 {
                anyhow::bail!("path already exists");
            }
            return self.create_overwrite_upload(existing, flags & libc::O_TRUNC != 0);
        }

        fs::create_dir_all(&self.cache_dir)?;
        let temporary_remote_id = format!("local-upload-{}", unique_suffix());
        let cache_path = self
            .cache_dir
            .join(sanitize_cache_name(&temporary_remote_id));
        let cache_guard = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&cache_path)?;
        cache_guard.lock_shared()?;

        let record = match self.db.create_local_file_with_mode(
            &temporary_remote_id,
            &path,
            &cache_path,
            mode,
        ) {
            Ok(record) => record,
            Err(err) => {
                if let Err(cleanup_err) = self.db.remove_by_remote_id(&temporary_remote_id) {
                    eprintln!(
                        "twodrive: failed to roll back upload metadata for {path}: {cleanup_err:#}"
                    );
                }
                let _ = fs::remove_file(&cache_path);
                return Err(err);
            }
        };
        let ino = self.inodes.insert_or_update(record.clone());
        let fh = self.next_fh;
        self.next_fh += 1;
        self.inodes.open_handle(ino);
        self.write_handles.insert(
            fh,
            WriteHandle {
                _cache_guard: cache_guard,
                ino,
                path,
                record_remote_id: temporary_remote_id,
                cache_path,
                activity: None,
                uploaded: false,
                changed: true,
                created_new_record: true,
                unlinked: false,
                base_etag: None,
            },
        );

        Ok((ino, fh, attr_for_record(ino, &record)))
    }

    pub(super) fn create_overwrite_upload(
        &mut self,
        record: FileRecord,
        truncate: bool,
    ) -> anyhow::Result<(u64, u64, FileAttr)> {
        if record.metadata.is_dir {
            anyhow::bail!("cannot overwrite a directory as a file");
        }
        anyhow::ensure!(
            self.inodes.ino_for_path(&record.metadata.path).is_some(),
            "existing inode disappeared"
        );

        fs::create_dir_all(&self.cache_dir)?;
        let cache_path = if truncate {
            record.cache_path.clone().unwrap_or_else(|| {
                self.cache_dir
                    .join(sanitize_cache_name(&record.metadata.remote_id))
            })
        } else {
            self.ensure_cached(&record)?
        };
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        let cache_guard = options.open(&cache_path)?;
        cache_guard.lock_shared()?;
        // A release may have won before the shared lock. Never write to an
        // unlinked cache inode and then claim the save succeeded.
        if !cache_path.exists() {
            anyhow::bail!("cache was released while opening; retry the save");
        }
        if truncate {
            if !self.db.begin_truncated_write(&record, &cache_path)? {
                anyhow::bail!("truncate target changed since open; reopen before writing");
            }
            let result = cache_guard.set_len(0);
            if let Err(err) = result {
                self.db.mark_incomplete_write(
                    &record.metadata.remote_id,
                    &cache_path,
                    cache_guard.metadata().ok().map(|m| m.len()),
                )?;
                return Err(err.into());
            }
            self.db.reset_incomplete_write(
                &record.metadata.remote_id,
                &record.metadata.path,
                &cache_path,
            )?;
        }
        let updated = self
            .db
            .get_by_remote_id(&record.metadata.remote_id)?
            .ok_or_else(|| anyhow::anyhow!("overwrite record disappeared"))?;
        // A CREATE for an existing file may race ahead of the directory
        // refresh that would have detached the former owner of this path.
        let ino = self.inodes.insert_or_update(updated.clone());
        let base_etag = record_upload_etag(&record);

        let fh = self.next_fh;
        self.next_fh += 1;
        self.inodes.open_handle(ino);
        self.write_handles.insert(
            fh,
            WriteHandle {
                _cache_guard: cache_guard,
                ino,
                path: record.metadata.path,
                record_remote_id: record.metadata.remote_id,
                cache_path,
                activity: None,
                uploaded: false,
                changed: truncate,
                created_new_record: false,
                unlinked: false,
                base_etag,
            },
        );
        Ok((ino, fh, attr_for_record(ino, &updated)))
    }

    pub(super) fn begin_handle_write(&mut self, fh: u64) -> anyhow::Result<()> {
        let handle = self
            .write_handles
            .get_mut(&fh)
            .ok_or_else(|| anyhow::anyhow!("write handle does not exist"))?;
        if handle.changed || handle.unlinked {
            return Ok(());
        }
        let record = self
            .db
            .get_by_remote_id(&handle.record_remote_id)?
            .ok_or_else(|| anyhow::anyhow!("write target disappeared"))?;
        if record.cache_path.as_ref() != Some(&handle.cache_path)
            || (record.state != FileState::LocalOnly
                && record_upload_etag(&record) != handle.base_etag)
        {
            anyhow::bail!("write target changed since open; reopen before writing");
        }
        if !self.db.begin_cached_write(&record)? {
            anyhow::bail!(
                "write target changed while claiming its baseline; reopen before writing"
            );
        }
        handle.changed = true;
        Ok(())
    }

    pub(super) fn change_handle_bytes(
        &mut self,
        fh: u64,
        offset: u64,
        data: Option<&[u8]>,
    ) -> anyhow::Result<()> {
        if data.is_some_and(<[u8]>::is_empty) {
            return Ok(());
        }
        self.begin_handle_write(fh)?;
        let handle = &self.write_handles[&fh];
        let result = match data {
            Some(bytes) => write_slice(&handle.cache_path, offset, bytes),
            None => handle._cache_guard.set_len(offset).map_err(Into::into),
        };
        self.finish_write_io(fh, result, data.is_none() && offset == 0)
    }

    fn finish_write_io(
        &self,
        fh: u64,
        result: anyhow::Result<()>,
        reset: bool,
    ) -> anyhow::Result<()> {
        if (result.is_err() || reset)
            && let Some(handle) = self.write_handles.get(&fh)
            && handle.changed
            && !handle.unlinked
        {
            if result.is_err() {
                let size = handle._cache_guard.metadata().ok().map(|m| m.len());
                self.db.mark_incomplete_write(
                    &handle.record_remote_id,
                    &handle.cache_path,
                    size,
                )?;
            } else {
                self.db.reset_incomplete_write(
                    &handle.record_remote_id,
                    &handle.path,
                    &handle.cache_path,
                )?;
            }
        }
        result
    }

    #[cfg(test)]
    pub(super) fn upload_handle(&mut self, fh: u64) -> anyhow::Result<()> {
        let Some(handle) = self.write_handles.get_mut(&fh) else {
            return Ok(());
        };
        if handle.uploaded {
            return Ok(());
        }
        if !handle.changed {
            return Ok(());
        }
        if handle.unlinked {
            handle.uploaded = true;
            handle.activity.take();
            return Ok(());
        }

        if self
            .db
            .get_by_remote_id(&handle.record_remote_id)?
            .as_ref()
            .is_some_and(|record| self.db.excludes_upload(record))
        {
            return self.queue_upload_handle(fh);
        }
        handle.activity = Some(ActivityGuard::start(
            &self.cache_dir,
            "upload",
            &handle.path,
            Path::new(&handle.path)
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or(""),
            None,
        ));

        if let Ok(Some(record)) = self.db.get_by_remote_id(&handle.record_remote_id) {
            let _ = self
                .db
                .mark_state(&record.metadata.remote_id, FileState::Uploading);
        }

        let remote_id = self
            .db
            .get_by_remote_id(&handle.record_remote_id)?
            .and_then(|record| record.cloud_remote_id);
        let uploaded = match self.backend.upload_file_with_version(
            &handle.path,
            &handle.cache_path,
            remote_id.as_deref(),
            handle.base_etag.as_deref(),
            &mut |bytes_done, bytes_total| {
                if let Some(activity) = &mut handle.activity {
                    activity.set_progress(bytes_done, Some(bytes_total));
                }
                Ok(())
            },
        ) {
            Ok(uploaded) => uploaded,
            Err(err) if self.backend.is_conflict_error(&err) => {
                self.db
                    .mark_state(&handle.record_remote_id, FileState::Conflict)?;
                let record = self
                    .db
                    .get_by_remote_id(&handle.record_remote_id)?
                    .ok_or_else(|| anyhow::anyhow!("conflicting upload record disappeared"))?;
                let conflict = preserve_conflict_copy(
                    &self.db,
                    self.backend.as_ref(),
                    &record,
                    &handle.cache_path,
                    &mut |bytes_done, bytes_total| {
                        if let Some(activity) = &mut handle.activity {
                            activity.set_progress(bytes_done, Some(bytes_total));
                        }
                        Ok(())
                    },
                )?;
                let original = self
                    .db
                    .get_by_remote_id(&handle.record_remote_id)?
                    .ok_or_else(|| anyhow::anyhow!("original conflict record disappeared"))?;
                self.inodes.replace_ino_record(handle.ino, original);
                let conflict_record = self
                    .db
                    .get_by_remote_id(&conflict.remote_id)?
                    .ok_or_else(|| anyhow::anyhow!("conflict copy record disappeared"))?;
                self.inodes.insert_or_update(conflict_record);
                handle.uploaded = true;
                handle.activity.take();
                return Ok(());
            }
            Err(err) => {
                let _ = self
                    .db
                    .mark_state(&handle.record_remote_id, FileState::Dirty);
                return Err(err);
            }
        };
        let record = match self.db.commit_uploaded(
            &handle.record_remote_id,
            &handle.path,
            &uploaded,
            &handle.cache_path,
        ) {
            Ok(record) => record,
            Err(err) => {
                if !self
                    .db
                    .complete_deleted_upload(&handle.record_remote_id, &uploaded)?
                {
                    self.db
                        .queue_remote_delete(&uploaded.remote_id, &handle.path)?;
                }
                return Err(err);
            }
        };
        if record.cloud_remote_id.as_deref() != Some(uploaded.remote_id.as_str()) {
            self.db
                .queue_remote_delete(&uploaded.remote_id, &handle.path)?;
        }
        self.inodes.replace_ino_record(handle.ino, record);
        handle.uploaded = true;
        handle.activity.take();
        Ok(())
    }

    pub(super) fn queue_upload_handle(&mut self, fh: u64) -> anyhow::Result<()> {
        if let Some(current) = self.write_handles.get(&fh)
            && current.changed
            && !current.unlinked
            && self.write_handles.iter().any(|(other_fh, other)| {
                *other_fh != fh
                    && other.record_remote_id == current.record_remote_id
                    && other.changed
                    && !other.uploaded
                    && !other.unlinked
            })
        {
            self.finish_write_io(
                fh,
                current._cache_guard.sync_all().map_err(Into::into),
                false,
            )?;
            self.write_handles.get_mut(&fh).unwrap().uploaded = true;
            return Ok(());
        }
        let Some(handle) = self.write_handles.get_mut(&fh) else {
            return Ok(());
        };
        if handle.uploaded {
            return Ok(());
        }
        if !handle.changed {
            return Ok(());
        }
        if handle.unlinked {
            handle.uploaded = true;
            handle.activity.take();
            return Ok(());
        }
        self.sync_handle(fh, false)?;
        let handle = self.write_handles.get_mut(&fh).unwrap();
        self.db
            .recover_write_failure(&handle.record_remote_id, &handle.cache_path)?;
        let size = fs::metadata(&handle.cache_path)?.len();
        self.db
            .mark_dirty_with_size(&handle.record_remote_id, size)?;
        // Publish the completed local generation before an editor can reopen
        // it. A later directory refresh must not reveal a different mtime.
        let record = self
            .db
            .get_by_remote_id(&handle.record_remote_id)?
            .ok_or_else(|| anyhow::anyhow!("closed upload record disappeared"))?;
        let excluded = record.state == FileState::Incomplete || self.db.excludes_upload(&record);
        self.inodes.replace_ino_record(handle.ino, record);
        if !excluded {
            self.upload_pool.enqueue(handle.record_remote_id.clone())?;
        }
        handle.uploaded = true;
        handle.activity.take();
        Ok(())
    }

    pub(super) fn sync_handle(&self, fh: u64, datasync: bool) -> anyhow::Result<()> {
        let result = self.sync_handle_bytes(fh, datasync);
        self.finish_write_io(fh, result, false)
    }

    fn sync_handle_bytes(&self, fh: u64, datasync: bool) -> anyhow::Result<()> {
        let handle = self
            .write_handles
            .get(&fh)
            .ok_or_else(|| anyhow::anyhow!("write handle does not exist"))?;
        let file = &handle._cache_guard;
        if datasync {
            file.sync_data()?;
        } else {
            file.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn sync_cached_record(&self, ino: u64, datasync: bool) -> anyhow::Result<()> {
        let record = self
            .record_for_ino(ino)
            .map(|record| self.refresh_record(&record))
            .ok_or_else(|| anyhow::anyhow!("file record does not exist"))?;
        let cache_path = record
            .cache_path
            .ok_or_else(|| anyhow::anyhow!("file has no local cache to sync"))?;
        let file = fs::File::open(cache_path)?;
        if datasync {
            file.sync_data()?;
        } else {
            file.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn truncate_without_handle(&mut self, ino: u64, size: u64) -> anyhow::Result<()> {
        self.resize_path(
            ino,
            size,
            #[cfg(test)]
            |_| Ok(()),
        )
    }

    pub(super) fn resize_path(
        &mut self,
        ino: u64,
        size: u64,
        #[cfg(test)] mut checkpoint: impl FnMut(ResizeStep) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut record = self
            .record_for_ino(ino)
            .ok_or_else(|| anyhow::anyhow!("truncate record does not exist"))?;
        if let Some(cache) = &record.cache_path
            && self
                .db
                .recover_write_failure(&record.metadata.remote_id, cache)?
        {
            record = self
                .db
                .get_by_remote_id(&record.metadata.remote_id)?
                .ok_or_else(|| anyhow::anyhow!("truncate target disappeared"))?;
        }
        anyhow::ensure!(!record.metadata.is_dir, "cannot truncate a directory");
        fs::create_dir_all(&self.cache_dir)?;
        let fresh = size == 0 && record.cache_path.is_none();
        let cache_path = if size == 0 {
            record
                .cache_path
                .clone()
                .unwrap_or_else(|| self.cache_dir.join(format!("truncate-{}", unique_suffix())))
        } else {
            let cache = self.ensure_cached(&record)?;
            // Hydration may attach a cache. It must not silently substitute a
            // different version, a replacement path or a different identity.
            let current = self
                .db
                .get_by_remote_id(&record.metadata.remote_id)?
                .ok_or_else(|| anyhow::anyhow!("truncate target disappeared"))?;
            anyhow::ensure!(
                current.metadata == record.metadata
                    && current.cloud_remote_id == record.cloud_remote_id
                    && current.cache_path.as_ref() == Some(&cache)
                    && record.cache_path.as_ref().is_none_or(|old| old == &cache),
                "truncate target changed during hydration"
            );
            record = current;
            cache
        };
        // Never recreate a released non-empty cache as a zero-filled prefix.
        let file = OpenOptions::new()
            .create_new(fresh)
            .read(true)
            .write(true)
            .open(&cache_path)?;
        #[cfg(test)]
        checkpoint(ResizeStep::Opened)?;
        file.lock_shared()?;
        let check_identity = || -> anyhow::Result<u64> {
            let opened = file.metadata()?;
            let current = fs::symlink_metadata(&cache_path)?;
            anyhow::ensure!(
                (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
                "truncate cache was replaced"
            );
            Ok(opened.len())
        };
        let previous_len = check_identity()?;
        if fresh {
            // The claim will make the new name a persistent recovery reference.
            fs::File::open(&self.cache_dir)?.sync_all()?;
        }
        // Coordinate only local publication with a returning upload. In
        // particular, an older acknowledgement can change the claimed ETag.
        let _guard = crate::recovery::upload_commit_lock()
            .lock()
            .map_err(|_| anyhow::anyhow!("upload commit lock is poisoned"))?;
        if !self.db.begin_path_resize(&record, &cache_path, size)? {
            if fresh && check_identity().is_ok() {
                drop(file);
                let _ = self.db.remove_unreferenced_cache(&cache_path);
            }
            anyhow::bail!("truncate target changed before the write");
        }
        #[cfg(test)]
        checkpoint(ResizeStep::Claimed)?;
        let resize = file.set_len(size).map_err(anyhow::Error::from);
        #[cfg(test)]
        if resize.is_ok() {
            // A simulated interruption bypasses normal I/O error handling.
            checkpoint(ResizeStep::Resized)?;
        }
        let result = resize.and_then(|()| {
            #[cfg(test)]
            checkpoint(ResizeStep::Sync)?;
            Ok(file.sync_all()?)
        });
        #[cfg(test)]
        if result.is_ok() {
            checkpoint(ResizeStep::Synced)?;
        }
        let actual_size = check_identity()?;
        let writer_open = self.write_handles.values().any(|handle| {
            handle.record_remote_id == record.metadata.remote_id
                && handle.cache_path == cache_path
                && handle.changed
                && !handle.uploaded
                && !handle.unlinked
        });
        // A synced cache is still a failed save if publishing its metadata
        // fails. Keep the cache and upload commit locks through failure handling.
        if let Err(err) = result.and_then(|()| {
            anyhow::ensure!(actual_size == size, "unexpected length after truncate");
            self.db
                .finish_path_resize(&record, &cache_path, actual_size, writer_open)
        }) {
            let actual_size = check_identity()?;
            if actual_size == previous_len {
                // No bytes changed. Restore the earlier revision, including
                // an online-only item whose new zero cache failed to sync.
                let restored = self.db.cancel_path_resize(&record, &cache_path);
                if fresh && restored.is_err() {
                    // An attached empty cache would look like an interrupted
                    // save at startup. Block it even if rollback also failed.
                    self.db.mark_incomplete_write(
                        &record.metadata.remote_id,
                        &cache_path,
                        Some(actual_size),
                    )?;
                }
                restored?;
                if fresh {
                    drop(file);
                    let _ = self.db.remove_unreferenced_cache(&cache_path);
                }
                if matches!(record.state, FileState::Dirty | FileState::Uploading)
                    && !self.db.excludes_upload(&record)
                {
                    self.upload_pool.enqueue(record.metadata.remote_id)?;
                }
            } else {
                self.db.mark_incomplete_write(
                    &record.metadata.remote_id,
                    &cache_path,
                    Some(actual_size),
                )?;
                self.inodes.replace_size(ino, actual_size);
            }
            return Err(err);
        }
        #[cfg(test)]
        checkpoint(ResizeStep::Published)?;
        self.inodes.replace_size(ino, actual_size);
        if !writer_open && !self.db.excludes_upload(&record) {
            self.upload_pool.enqueue(record.metadata.remote_id)?;
        }
        Ok(())
    }
}
