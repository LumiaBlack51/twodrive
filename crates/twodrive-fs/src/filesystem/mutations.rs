use super::*;

impl<B: CloudBackend> TwoDriveFs<B> {
    pub(super) fn unlink_record_with_open_handles(
        &mut self,
        ino: u64,
        record: &FileRecord,
    ) -> anyhow::Result<bool> {
        let write_fhs = self
            .write_handles
            .iter()
            .filter_map(|(fh, handle)| {
                (handle.record_remote_id == record.metadata.remote_id).then_some(*fh)
            })
            .collect::<Vec<_>>();
        let read_fhs = self
            .read_handles
            .iter()
            .filter_map(|(fh, handle)| (handle.ino == ino).then_some(*fh))
            .collect::<Vec<_>>();
        if write_fhs.is_empty() && read_fhs.is_empty() {
            return Ok(false);
        }

        self.delete_record(ino, record)?;
        for fh in write_fhs {
            if let Some(handle) = self.write_handles.get_mut(&fh) {
                handle.unlinked = true;
            }
        }
        for fh in read_fhs {
            if let Some(handle) = self.read_handles.get_mut(&fh) {
                handle.unlinked = true;
            }
        }
        Ok(true)
    }

    pub(super) fn delete_record(&mut self, ino: u64, record: &FileRecord) -> anyhow::Result<()> {
        if let Some((source_id, updated)) = self.db.finish_office_backup(record)? {
            self.inodes.remove_ino(ino);
            if let Some(source_ino) = self.inodes.ino_for_path(&updated.metadata.path) {
                self.inodes.replace_ino_record(source_ino, updated.clone());
            }
            for handle in self
                .write_handles
                .values_mut()
                .filter(|h| h.record_remote_id == source_id && !h.unlinked)
            {
                handle.record_remote_id = updated.metadata.remote_id.clone();
                handle.base_etag = record_upload_etag(&updated);
                handle.created_new_record = updated.cloud_remote_id.is_none();
            }
            if let Err(err) = self.upload_pool.enqueue(updated.metadata.remote_id) {
                eprintln!("twodrive: folded Office save remains queued: {err:#}");
            }
            if let Some(cache) = &record.cache_path
                && let Err(err) = self.cleanup_unlinked_cache(cache)
            {
                eprintln!("twodrive: Office backup cache retirement deferred: {err:#}");
            }
            return Ok(());
        }
        if record.state == FileState::LocalOnly
            && self.db.remove_local_only_file(&record.metadata.remote_id)?
        {
            self.inodes.remove_ino(ino);
            if let Some(cache) = &record.cache_path {
                self.cleanup_unlinked_cache(cache)?;
            }
            return Ok(());
        }
        // Only acknowledgement publication is serialized here, never network I/O.
        let delete = {
            let _guard = crate::recovery::upload_commit_lock()
                .lock()
                .map_err(|_| anyhow::anyhow!("upload commit lock is poisoned"))?;
            self.db.queue_pending_delete(record)?
        };
        self.inodes.remove_ino(ino);
        if let Err(err) = self.upload_pool.enqueue_delete(delete.remote_id) {
            // The durable queue, rather than this notification, commits the unlink.
            eprintln!("twodrive: deletion remains queued after notification failure: {err:#}");
        }
        Ok(())
    }

    pub(super) fn create_directory(
        &mut self,
        parent: u64,
        name: &OsStr,
        mode: u32,
    ) -> anyhow::Result<(u64, FileAttr)> {
        let parent_path = self
            .inodes
            .path_for_ino(parent)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("parent inode does not exist"))?;
        let name = name
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("directory name is not valid UTF-8"))?;
        if name.is_empty() || name.contains('/') {
            anyhow::bail!("invalid directory name");
        }

        let path = join_cloud_path(&parent_path, name);
        if self.db.get_by_path(&path)?.is_some() {
            anyhow::bail!("path already exists");
        }

        let local_id = format!("local-upload-{}", unique_suffix());
        let record = self
            .db
            .create_local_directory_with_mode(&local_id, &path, mode)?;
        let ino = self.inodes.insert_or_update(record.clone());
        self.upload_pool.enqueue(local_id)?;
        Ok((ino, attr_for_record(ino, &record)))
    }

    pub(super) fn rename_record(
        &mut self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
    ) -> anyhow::Result<()> {
        let parent_path = self
            .inodes
            .path_for_ino(parent)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("source parent inode does not exist"))?;
        let newparent_path = self
            .inodes
            .path_for_ino(newparent)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("target parent inode does not exist"))?;
        let name = name
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("source name is not valid UTF-8"))?;
        let newname = newname
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("target name is not valid UTF-8"))?;
        let path = join_cloud_path(&parent_path, name);
        let new_path = join_cloud_path(&newparent_path, newname);
        if path == new_path {
            return Ok(());
        }

        let ino = self
            .inodes
            .ino_for_path(&path)
            .ok_or_else(|| anyhow::anyhow!("source inode does not exist"))?;
        let mut record = self
            .record_for_ino(ino)
            .map(|record| self.refresh_record(&record))
            .ok_or_else(|| anyhow::anyhow!("source record does not exist"))?;
        if let Some(cache) = &record.cache_path {
            crate::office::sync(cache)?;
        }
        // Keep remote-backed bytes locally before suppressing a rename/upload.
        if !record.metadata.is_dir && self.db.excludes_file_name(newname) {
            self.ensure_cached(&record)?;
        }
        if record.state == FileState::LocalOnly
            && !self.db.excludes_file_name(newname)
            && self.write_handles.values().any(|handle| {
                handle.record_remote_id == record.metadata.remote_id
                    && handle.changed
                    && !handle.uploaded
                    && !handle.unlinked
            })
        {
            self.db
                .mark_state(&record.metadata.remote_id, FileState::Writing)?;
            record.state = FileState::Writing;
        }
        if let Some(target) = self.db.get_by_path(&new_path)? {
            if target.metadata.remote_id == record.metadata.remote_id {
                // A cloud refresh may already have moved this identity while
                // the source directory still exposes its old inode. Refresh
                // the names without replacing the file or unlinking handles.
                self.refresh_child_records(&parent_path);
                self.refresh_child_records(&newparent_path);
                for handle in self.write_handles.values_mut().filter(|handle| {
                    handle.record_remote_id == record.metadata.remote_id && !handle.unlinked
                }) {
                    handle.path = new_path.clone();
                }
                return Ok(());
            }
            if target.metadata.is_dir || record.metadata.is_dir {
                anyhow::bail!("cannot replace directories during rename");
            }
            let target_ino = self
                .inodes
                .ino_for_path(&target.metadata.path)
                .ok_or_else(|| anyhow::anyhow!("target inode does not exist"))?;
            anyhow::ensure!(
                record.metadata.path == path
                    && self
                        .inodes
                        .record_for_ino(target_ino)
                        .is_some_and(|inode| inode.metadata.remote_id == target.metadata.remote_id),
                "replacement path changed since lookup"
            );
            // An online-only rename normally needs no download. Overwriting
            // another identity is different: the source may be deleted first.
            if !has_existing_cache(&record) {
                let cache = self.ensure_cached(&record)?;
                let hydrated = self
                    .db
                    .get_by_remote_id(&record.metadata.remote_id)?
                    .ok_or_else(|| anyhow::anyhow!("replacement source disappeared"))?;
                anyhow::ensure!(
                    hydrated.metadata.path == path
                        && hydrated.cloud_remote_id == record.cloud_remote_id
                        && hydrated.metadata.etag == record.metadata.etag
                        && hydrated.metadata.size == record.metadata.size
                        && hydrated.cache_path.as_ref() == Some(&cache)
                        && matches!(hydrated.state, FileState::Cached | FileState::Pinned),
                    "replacement changed during download"
                );
                record = hydrated;
            }
            let source_cloud_id = record.cloud_remote_id.clone();
            let target_cloud_id = target.cloud_remote_id.clone();
            let updated = self.db.replace_file_from_snapshot(&record, &target)?;
            self.inodes.remove_ino(target_ino);
            self.inodes.replace_ino_record(ino, updated.clone());
            for handle in self
                .write_handles
                .values_mut()
                .filter(|handle| handle.record_remote_id == target.metadata.remote_id)
            {
                handle.unlinked = true;
            }
            for handle in self
                .read_handles
                .values_mut()
                .filter(|handle| handle.ino == target_ino)
            {
                handle.unlinked = true;
            }
            for handle in self
                .write_handles
                .values_mut()
                .filter(|handle| handle.record_remote_id == record.metadata.remote_id)
            {
                handle.path = new_path.clone();
                handle.record_remote_id = target.metadata.remote_id.clone();
                handle.created_new_record = target.cloud_remote_id.is_none();
                if !handle.uploaded {
                    handle.base_etag = record_upload_etag(&target);
                }
            }
            if !self.db.excludes_file_name(newname)
                && let Some(source_cloud_id) = source_cloud_id
                && Some(source_cloud_id.as_str()) != target_cloud_id.as_deref()
            {
                self.upload_pool.enqueue_delete(source_cloud_id)?;
            }
            if !self.db.excludes_upload(&updated) {
                self.upload_pool
                    .enqueue(updated.metadata.remote_id.clone())?;
            }
            if target.cache_path != updated.cache_path
                && let Some(cache) = &target.cache_path
                && let Err(err) = self.cleanup_unlinked_cache(cache)
            {
                // The rename has committed. The durable retirement queue will
                // retry cleanup; never report a completed save as a failure.
                eprintln!("twodrive: superseded cache cleanup deferred: {err:#}");
            }
            return Ok(());
        }

        self.db
            .move_subtree_and_queue(&record.metadata.remote_id, &new_path)?;
        for handle in self.write_handles.values_mut().filter(|handle| {
            handle.record_remote_id == record.metadata.remote_id && !handle.unlinked
        }) {
            handle.path = new_path.clone();
            if record.state == FileState::LocalOnly {
                handle.base_etag = record_upload_etag(&record);
            }
        }
        for updated in std::iter::once(
            self.db
                .get_by_remote_id(&record.metadata.remote_id)?
                .ok_or_else(|| anyhow::anyhow!("locally renamed record disappeared"))?,
        )
        .chain(self.db.list_descendants(&new_path)?)
        {
            if let Some(updated_ino) = self.inodes.ino_for_remote_id(&updated.metadata.remote_id) {
                self.inodes.replace_ino_record(updated_ino, updated);
            }
        }
        let renamed = self
            .db
            .get_by_remote_id(&record.metadata.remote_id)?
            .unwrap();
        if !self.db.excludes_upload(&renamed) {
            self.upload_pool
                .enqueue(record.metadata.remote_id.clone())?;
        }
        Ok(())
    }
}
