use super::*;
#[cfg(test)]
use crate::conflicts::preserve_conflict_copy;
use std::os::unix::fs::FileExt;

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResizeStep {
    Opened,
    Claimed,
    Resized,
    BeforeCommit,
    Committed,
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
                office: None,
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
            let gate = crate::snapshot::CacheGate::acquire(&cache_path)?;
            gate.preserve(&cache_path, 0, u64::MAX)?;
            if !self.db.begin_truncated_write(&record, &cache_path)? {
                anyhow::bail!("truncate target changed since open; reopen before writing");
            }
            let result = crate::office::Office::open(&cache_path).and_then(|office| match office {
                Some(mut o) => o.truncate(0),
                None => cache_guard.set_len(0).map_err(Into::into),
            });
            if let Err(err) = result {
                self.db.mark_incomplete_write(
                    &record.metadata.remote_id,
                    &cache_path,
                    crate::office::logical_size(&cache_path).ok(),
                )?;
                return Err(err);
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
                office: None,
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
        if !self.db.claim_open_write(
            &handle.record_remote_id,
            &handle.cache_path,
            handle.base_etag.as_deref(),
        )? {
            anyhow::bail!("write target changed since open; reopen before writing");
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
        // Keep the byte gate until a failed write has been made ineligible
        // for the periodic uploader, including after an accepted short write.
        let gate = match self.prepare_write_gate(fh, offset, data) {
            Ok(gate) => gate,
            Err(err) => return self.finish_write_io(fh, Err(err), false),
        };
        let result = self.write_under_gate(fh, offset, data, &gate);
        self.finish_write_io(fh, result, data.is_none() && offset == 0)
    }

    fn prepare_write_gate(
        &self,
        fh: u64,
        offset: u64,
        data: Option<&[u8]>,
    ) -> anyhow::Result<crate::snapshot::CacheGate> {
        let handle = self
            .write_handles
            .get(&fh)
            .ok_or_else(|| anyhow::anyhow!("unknown write handle"))?;
        // Save-as-replace writers can use arbitrary temporary names. Probe only
        // on the first signature write, before taking the destination stripe.
        if offset == 0
            && data.is_some_and(|b| b.starts_with(b"PK\x03\x04"))
            && handle.office.is_none()
            && handle._cache_guard.metadata()?.len() == 0
            && let Some(source) = self.db.office_save_basis(&handle.path)?
            && source != handle.cache_path
        {
            let _gates = crate::snapshot::CacheGate::pair(&source, &handle.cache_path)?;
            if let Some(basis) = crate::office::Office::open(&source)?
                && basis.is_frozen()?
            {
                crate::office::Office::enroll(&handle.cache_path, &source, false)?;
            }
        }
        Ok(crate::snapshot::CacheGate::acquire(&handle.cache_path)?)
    }

    fn write_under_gate(
        &mut self,
        fh: u64,
        offset: u64,
        data: Option<&[u8]>,
        gate: &crate::snapshot::CacheGate,
    ) -> anyhow::Result<()> {
        let handle = &self.write_handles[&fh];
        let end = match data {
            Some(bytes) => offset
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| anyhow::anyhow!("offset overflow"))?,
            None => u64::MAX,
        };
        if data.is_some_and(|bytes| bytes.is_empty()) {
            return Ok(());
        }
        // A mapped write changes only the SQLite views; the raw basis that an
        // upload reads remains untouched. Flat writes still preserve its blocks.
        if handle.office.is_none() {
            gate.preserve(&handle.cache_path, offset, end)?;
        }
        self.begin_handle_write(fh)?;
        let handle = self.write_handles.get_mut(&fh).unwrap();
        if handle.office.is_none() {
            handle.office = crate::office::Office::open(&handle.cache_path)?;
        }
        if !handle.unlinked {
            self.write_clock.note(
                &handle.record_remote_id,
                &handle.cache_path,
                twodrive_core::now_unix(),
            )?;
        }
        if let Some(o) = &mut handle.office {
            return match data {
                Some(bytes) => o.write(offset, bytes),
                None => o.truncate(offset),
            };
        }
        match data {
            Some(bytes) => Ok(handle._cache_guard.write_all_at(bytes, offset)?),
            None => Ok(handle._cache_guard.set_len(offset)?),
        }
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
                let size = crate::office::handle_size(
                    &handle.cache_path,
                    &handle._cache_guard,
                    handle.office.as_ref(),
                )
                .ok();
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
            self.sync_handle(fh, false)?;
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
        let _gate = crate::snapshot::CacheGate::acquire(&handle.cache_path)?;
        self.finish_write_io(fh, self.sync_handle_bytes(fh, false), false)?;
        let handle = self.write_handles.get_mut(&fh).unwrap();
        self.db
            .recover_write_failure(&handle.record_remote_id, &handle.cache_path)?;
        if self
            .db
            .finish_checkpointed_handle(&handle.record_remote_id, &handle.cache_path)?
        {
            handle.uploaded = true;
            handle.activity.take();
            return Ok(());
        }
        let size = crate::office::logical_size(&handle.cache_path)?;
        self.db
            .mark_closed_write(&handle.record_remote_id, &handle.path, size)?;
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
        let handle = self
            .write_handles
            .get(&fh)
            .ok_or_else(|| anyhow::anyhow!("write handle does not exist"))?;
        let _gate = crate::snapshot::CacheGate::acquire(&handle.cache_path)?;
        let result = self.sync_handle_bytes(fh, datasync);
        self.finish_write_io(fh, result, false)
    }

    fn sync_handle_bytes(&self, fh: u64, datasync: bool) -> anyhow::Result<()> {
        let handle = self
            .write_handles
            .get(&fh)
            .ok_or_else(|| anyhow::anyhow!("write handle does not exist"))?;
        if let Some(o) = crate::office::Office::open(&handle.cache_path)? {
            o.sync()?;
        }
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
        crate::office::sync(&cache_path)?;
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
        #[cfg(test)] mut step: impl FnMut(ResizeStep) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let mut original = self
            .record_for_ino(ino)
            .ok_or_else(|| anyhow::anyhow!("truncate record does not exist"))?;
        if let Some(cache) = &original.cache_path
            && self
                .db
                .recover_write_failure(&original.metadata.remote_id, cache)?
        {
            original = self
                .db
                .get_by_remote_id(&original.metadata.remote_id)?
                .ok_or_else(|| anyhow::anyhow!("truncate target disappeared"))?;
        }
        anyhow::ensure!(!original.metadata.is_dir, "cannot truncate a directory");
        let fresh = size == 0 && original.cache_path.is_none();
        let cache_path = if size != 0 {
            self.ensure_cached(&original)?
        } else if let Some(cache) = &original.cache_path {
            cache.clone()
        } else {
            fs::create_dir_all(&self.cache_dir)?;
            self.cache_dir.join(format!("resize-{}", unique_suffix()))
        };
        // Never recreate a released or replaced cache as an empty file.
        let file = OpenOptions::new()
            .create_new(fresh)
            .read(true)
            .write(true)
            .open(&cache_path)?;
        #[cfg(test)]
        step(ResizeStep::Opened)?;
        file.lock_shared()?;
        let gate = crate::snapshot::CacheGate::acquire(&cache_path)?;
        let check_file = || -> anyhow::Result<()> {
            let opened = file.metadata()?;
            let current = fs::symlink_metadata(&cache_path)?;
            anyhow::ensure!(
                (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
                "truncate cache was replaced"
            );
            Ok(())
        };
        check_file()?;
        // Hydration may legitimately change the cache binding and state, but
        // may not silently switch the requested path or content version.
        let record = self
            .db
            .get_by_remote_id(&original.metadata.remote_id)?
            .ok_or_else(|| anyhow::anyhow!("truncate target disappeared"))?;
        anyhow::ensure!(
            record.metadata.path == original.metadata.path
                && record.cloud_remote_id == original.cloud_remote_id
                && record.metadata.etag == original.metadata.etag
                && record.metadata.size == original.metadata.size
                && record.metadata.modified_unix == original.metadata.modified_unix
                && original
                    .cache_path
                    .as_ref()
                    .is_none_or(|old| old == &cache_path)
                && (record.cache_path.as_ref() == Some(&cache_path)
                    || (fresh && record.cache_path.is_none())),
            "truncate target changed during hydration"
        );
        gate.preserve(&cache_path, size, u64::MAX)?;
        if fresh {
            fs::File::open(&self.cache_dir)?.sync_all()?;
        }
        let mut office = crate::office::Office::open(&cache_path)?;
        let before = crate::office::handle_size(&cache_path, &file, office.as_ref())?;
        let claim = match self.db.claim_path_resize(&record, &cache_path, size) {
            Ok(claim) => claim,
            Err(err) => {
                if fresh && check_file().is_ok() {
                    drop(file);
                    let _ = self.db.remove_unreferenced_cache(&cache_path);
                }
                return Err(err);
            }
        };
        let result = (|| -> anyhow::Result<()> {
            #[cfg(test)]
            step(ResizeStep::Claimed)?;
            if let Some(o) = &mut office {
                o.truncate(size)?;
            } else {
                file.set_len(size)?;
            }
            #[cfg(test)]
            step(ResizeStep::Resized)?;
            if let Some(o) = &office {
                o.sync()?;
            }
            file.sync_all()?;
            #[cfg(test)]
            step(ResizeStep::BeforeCommit)?;
            Ok(())
        })();
        check_file()?;
        let writer_open = self.write_handles.values().any(|h| {
            h.record_remote_id == record.metadata.remote_id
                && h.cache_path == cache_path
                && h.changed
                && !h.unlinked
                && !h.uploaded
        });
        // A synced cache is still a failed save if publishing its metadata
        // fails. Keep the cache and snapshot locks through failure handling.
        if let Err(err) = result.and_then(|()| claim.finish(writer_open)) {
            check_file()?;
            // Both set_len and the Office transaction only change bytes if the
            // logical length changes. A fresh zero cache has no previous local
            // content and must not replace an online-only file on failure.
            let current = crate::office::handle_size(&cache_path, &file, office.as_ref()).ok();
            if current == Some(before) {
                let restored = claim.restore();
                if fresh && restored.is_err() {
                    // An attached empty cache would look like an interrupted
                    // save at startup. Block it even if rollback also failed.
                    self.db.mark_incomplete_write(
                        &record.metadata.remote_id,
                        &cache_path,
                        current,
                    )?;
                }
                restored?;
                if fresh {
                    drop(file);
                    let _ = self.db.remove_unreferenced_cache(&cache_path);
                }
            } else {
                // Never publish the failed revision, even transiently. The
                // gate also prevents a checkpoint from claiming these bytes.
                self.db
                    .mark_incomplete_write(&record.metadata.remote_id, &cache_path, current)?;
                if let Some(current) = current {
                    self.inodes.replace_size(ino, current);
                }
            }
            return Err(err);
        }
        self.inodes.replace_size(ino, size);
        #[cfg(test)]
        step(ResizeStep::Committed)?;
        if !writer_open && !self.db.excludes_upload(&record) {
            self.upload_pool.enqueue(record.metadata.remote_id)?;
        }
        Ok(())
    }
}
