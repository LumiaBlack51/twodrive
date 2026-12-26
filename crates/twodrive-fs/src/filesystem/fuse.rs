use super::*;

impl<B: CloudBackend> Filesystem for TwoDriveFs<B> {
    fn init(
        &mut self,
        _req: &Request<'_>,
        config: &mut fuser::KernelConfig,
    ) -> Result<(), libc::c_int> {
        self.import_directory_events();
        // O_TRUNC belongs to the open writer. Without this capability the
        // kernel first sends a handle-less truncate, which can publish an
        // empty generation before the application's first write/open finishes.
        let _ = config.add_capabilities(fuser::consts::FUSE_ATOMIC_O_TRUNC);
        Ok(())
    }

    fn getxattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        name: &OsStr,
        size: u32,
        reply: fuser::ReplyXattr,
    ) {
        self.import_directory_events();
        if self.refresh_signal.is_none() || name != "user.twodrive.dav-controls" {
            reply.error(libc::ENOTSUP);
        } else if ino != fuser::FUSE_ROOT_ID && self.record_for_ino(ino).is_none() {
            reply.error(libc::ENOENT);
        } else if size == 0 {
            reply.size(1);
        } else {
            reply.data(b"1");
        }
    }

    fn setxattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        position: u32,
        reply: ReplyEmpty,
    ) {
        self.import_directory_events();
        let Some(signal) = &self.refresh_signal else {
            return reply.error(libc::ENOTSUP);
        };
        if name != "user.twodrive.dav-controls" {
            return reply.error(libc::ENOTSUP);
        }
        if req.uid() != unsafe { libc::geteuid() } {
            return reply.error(libc::EACCES);
        }
        if flags != 0 || position != 0 {
            return reply.error(libc::EINVAL);
        }
        if ino == fuser::FUSE_ROOT_ID && value == b"sync" {
            return match signal.try_send(()) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => reply.ok(),
                Err(_) => reply.error(libc::EIO),
            };
        }
        let (target, command) = if ino == ROOT_INO {
            let Some((action, id)) = value
                .iter()
                .position(|b| *b == b':')
                .map(|i| (&value[..i], &value[i + 1..]))
            else {
                return reply.error(libc::EINVAL);
            };
            let Some(target) = std::str::from_utf8(id)
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
            else {
                return reply.error(libc::EINVAL);
            };
            (target, action)
        } else {
            (ino, value)
        };
        let Some(record) = self.record_for_ino(target) else {
            return reply.error(libc::ENOENT);
        };
        use crate::cache_controls::Action;
        let action = match command {
            b"pin" => Action::Pin,
            b"unpin" => Action::Unpin,
            b"release" => Action::Release,
            _ => return reply.error(libc::EINVAL),
        };
        if let Some(controls) = &self.cache_controls {
            controls.submit(record, action, reply);
        } else {
            reply.error(libc::ENOTSUP);
        }
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        self.import_directory_events();
        match filesystem_stats(&self.cache_dir) {
            Ok(stats) => reply.statfs(
                stats.blocks,
                stats.blocks_free,
                stats.blocks_available,
                stats.files,
                stats.files_free,
                stats.block_size,
                stats.name_length,
                stats.fragment_size,
            ),
            Err(err) => {
                eprintln!(
                    "twodrive statfs error for {}: {err}",
                    self.cache_dir.display()
                );
                reply.error(err.raw_os_error().unwrap_or(libc::EIO));
            }
        }
    }

    fn forget(&mut self, _req: &Request<'_>, ino: u64, nlookup: u64) {
        self.import_directory_events();
        self.inodes.forget(ino, nlookup);
    }

    fn lookup(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        self.import_directory_events();
        let Some(parent_path) = self.inodes.path_for_ino(parent) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };

        let path = join_cloud_path(parent_path, name);
        if let Some(refresh) = self.directory_refresh.clone() {
            if self.db.get_by_path(&path).ok().flatten().is_none() {
                let Some(pending) = self
                    .directory_requests
                    .register(req.unique(), DirectoryReply::Lookup(reply))
                else {
                    return;
                };
                let directory = parent_path.to_owned();
                let db = self.db.clone();
                let sender = self.directory_sender.clone();
                let slot = self.inodes.reserve_lookup(parent, &path);
                self.directory_pool.spawn(move || {
                    if !pending.waiting() {
                        return;
                    }
                    let result = refresh
                        .refresh(&directory)
                        .and_then(|()| db.get_by_path(&path));
                    pending.complete(|reply| {
                        let DirectoryReply::Lookup(reply) = reply else {
                            unreachable!("lookup registered a lookup reply");
                        };
                        match result {
                            Ok(Some(record)) => {
                                if !slot.claim(&record.metadata.remote_id) {
                                    reply.error(libc::EAGAIN);
                                    return;
                                }
                                let attr = attr_for_record(slot.ino, &record);
                                if sender.send(DirectoryEvent::Lookup { slot, path }).is_ok() {
                                    reply.entry(&attribute_ttl(&attr), &attr, 0);
                                } else {
                                    reply.error(libc::EIO);
                                }
                            }
                            Ok(None) => reply.error(libc::ENOENT),
                            Err(err) => {
                                eprintln!("twodrive directory lookup deferred: {err:#}");
                                reply.error(libc::EIO);
                            }
                        }
                    });
                });
                return;
            }
            if !refresh.fresh(parent_path) {
                refresh.schedule(&self.directory_pool, parent_path.to_owned());
            }
        }
        // Prefer the current path owner. A retired identity cannot recreate a
        // name just because an open descriptor still has valid attributes.
        let record = match self.db.get_by_path(&path) {
            Ok(Some(record)) => record,
            Ok(None) => {
                // Keep the existing idempotent-rename seam for a live identity
                // moved by delta before the caller submits its own rename.
                // Directory refresh removes that temporary old-name alias.
                if let Some(ino) = self.inodes.ino_for_path(&path)
                    && self.record_for_ino(ino).is_some()
                    && let Some(attr) = self.attr_for_ino(ino)
                {
                    self.inodes.remember_lookup(ino);
                    reply.entry(&attribute_ttl(&attr), &attr, 0);
                    return;
                }
                reply.error(libc::ENOENT);
                return;
            }
            Err(err) => {
                eprintln!("twodrive lookup error: {err:#}");
                reply.error(libc::EIO);
                return;
            }
        };
        let ino = self
            .inodes
            .ino_for_path(&path)
            .filter(|ino| {
                self.inodes
                    .record_for_ino(*ino)
                    .is_some_and(|cached| cached.metadata.remote_id == record.metadata.remote_id)
            })
            .unwrap_or_else(|| self.inodes.insert_or_update(record));

        match self.attr_for_ino(ino) {
            Some(attr) => {
                self.inodes.remember_lookup(ino);
                reply.entry(&attribute_ttl(&attr), &attr, 0);
            }
            None => reply.error(libc::ENOENT),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        self.import_directory_events();
        match self.attr_for_ino(ino) {
            Some(attr) => reply.attr(&attribute_ttl(&attr), &attr),
            None => reply.error(libc::ENOENT),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        self.import_directory_events();
        if let Some(mode) = mode {
            let Some(mut record) = self.record_for_ino(ino) else {
                reply.error(if ino == ROOT_INO {
                    libc::EOPNOTSUPP
                } else {
                    libc::ENOENT
                });
                return;
            };
            if let Err(err) = self.db.set_local_mode(&record.metadata.remote_id, mode) {
                eprintln!("twodrive chmod error: {err:#}");
                reply.error(libc::EIO);
                return;
            }
            record.local_mode = Some((mode & 0o777) as u16);
            self.inodes.replace_ino_record(ino, record);
        }
        if let Some(size) = size {
            let result = if let Some(fh) = fh.filter(|fh| self.write_handles.contains_key(fh)) {
                self.change_handle_bytes(fh, size, None)
            } else {
                self.truncate_without_handle(ino, size)
            };
            match result {
                Ok(()) => self.inodes.replace_size(ino, size),
                Err(err) => {
                    eprintln!("twodrive truncate error: {err}");
                    reply.error(libc::EIO);
                    return;
                }
            }
        }
        match self.attr_for_ino(ino) {
            Some(attr) => reply.attr(&attribute_ttl(&attr), &attr),
            None => reply.error(libc::ENOENT),
        }
    }

    fn opendir(&mut self, req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        self.import_directory_events();
        let Some(path) = self.inodes.path_for_ino(ino).map(str::to_string) else {
            reply.error(libc::ENOENT);
            return;
        };
        if let Some(refresh) = self.directory_refresh.clone() {
            if self.db.has_directory_metadata(&path).unwrap_or(false) {
                if !refresh.fresh(&path) {
                    refresh.schedule(&self.directory_pool, path.clone());
                }
                match self.open_directory_handle(ino) {
                    Some(fh) => reply.opened(fh, 0),
                    None => reply.error(libc::ENOENT),
                }
                return;
            }
            let Some(pending) = self
                .directory_requests
                .register(req.unique(), DirectoryReply::Open(reply))
            else {
                return;
            };
            let fh = self.next_fh;
            self.next_fh += 1;
            let revision = self.inodes.revision;
            let db = self.db.clone();
            let sender = self.directory_sender.clone();
            self.directory_pool.spawn(move || {
                if !pending.waiting() {
                    return;
                }
                let result = refresh
                    .refresh(&path)
                    .or_else(|error| {
                        // A previously complete nonempty snapshot can still be browsed
                        // while offline. It is never used as mutation authority.
                        if !db.list_children(&path)?.is_empty() {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    })
                    .and_then(|()| db.list_children(&path));
                pending.complete(|reply| {
                    let DirectoryReply::Open(reply) = reply else {
                        unreachable!("opendir registered an open reply");
                    };
                    match result {
                        Ok(records) => {
                            if sender
                                .send(DirectoryEvent::Snapshot {
                                    ino,
                                    path,
                                    fh,
                                    revision,
                                    records,
                                })
                                .is_ok()
                            {
                                reply.opened(fh, 0);
                            } else {
                                reply.error(libc::EIO);
                            }
                        }
                        Err(err) => {
                            eprintln!("twodrive directory refresh deferred: {err:#}");
                            reply.error(libc::EIO);
                        }
                    }
                });
            });
            return;
        }
        match self.open_directory_handle(ino) {
            Some(fh) => reply.opened(fh, 0),
            None => reply.error(libc::ENOENT),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        self.import_directory_events();
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let Some(entries) = self.directory_handles.get(&fh) else {
            reply.error(libc::EBADF);
            return;
        };
        for (index, (ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
            if reply.add(*ino, (index + 1) as i64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        self.import_directory_events();
        self.close_directory_handle(fh);
        reply.ok();
    }

    fn open(&mut self, req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        self.import_directory_events();
        match self.record_for_ino(ino) {
            Some(record) if !record.metadata.is_dir => {
                let record = self.refresh_record(&record);
                let record = match reconcile_cached_record(&self.db, &record) {
                    Ok(record) => record,
                    Err(err) => {
                        eprintln!("twodrive cache validation error: {err:#}");
                        reply.error(libc::EIO);
                        return;
                    }
                };
                if flags & libc::O_ACCMODE != libc::O_RDONLY {
                    match self.create_overwrite_upload(record, flags & libc::O_TRUNC != 0) {
                        Ok((_ino, fh, _attr)) => reply.opened(fh, 0),
                        Err(err) => {
                            eprintln!("twodrive open overwrite error: {err:#}");
                            reply.error(libc::EIO);
                        }
                    }
                    return;
                }

                if should_defer_hydration(req, &record)
                    || (!has_existing_cache(&record) && is_gio_metadata_probe(req, flags))
                {
                    reply.error(libc::ENODATA);
                    return;
                }

                if has_existing_cache(&record) {
                    match self.open_read_handle(ino, record.cache_path.unwrap()) {
                        Ok(fh) => reply.opened(fh, 0),
                        Err(err) => {
                            eprintln!("twodrive open cache error: {err:#}");
                            reply.error(libc::EIO);
                        }
                    }
                } else {
                    let generation = match self.db.download_generation(&record.metadata.remote_id) {
                        Ok(generation) => generation,
                        Err(_) => {
                            reply.error(libc::EIO);
                            return;
                        }
                    };
                    let fh = self.next_fh;
                    self.next_fh += 1;
                    self.inodes.open_handle(ino);
                    self.read_handles.insert(
                        fh,
                        ReadHandle {
                            open_attr: attr_for_record(ino, &record),
                            ino,
                            cache_path: download_cache_path(
                                &self.cache_dir,
                                &record.metadata.remote_id,
                                generation,
                            ),
                            _cache_guard: Arc::new(Mutex::new(None)),
                            unlinked: false,
                            deferred_record: Some(record),
                            download_generation: generation,
                            last_cache_touch: AtomicI64::new(0),
                        },
                    );
                    reply.opened(fh, 0);
                }
            }
            Some(_) => reply.error(libc::EISDIR),
            None => reply.error(libc::ENOENT),
        }
    }

    fn read(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        self.import_directory_events();
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }

        if let Some(handle) = self.read_handles.get(&_fh)
            && let Some(record) = &handle.deferred_record
        {
            // A descriptor can be passed to an indexer after another process opens it.
            // Check the reader too, before the deferred handle starts a download.
            let record = self.refresh_record(record);
            if should_defer_hydration(req, &record) {
                reply.error(libc::ENODATA);
                return;
            }
            let reader = request_process_identity(req);
            self.note_read_access(handle);
            let generation = handle.download_generation;
            let guard = Arc::clone(&handle._cache_guard);
            let db = self.db.clone();
            let cache_dir = self.cache_dir.clone();
            let backend = Arc::clone(&self.backend);
            // Reply objects are owned by the worker; the FUSE dispatcher stays available
            // to serve directory listings and unrelated reads/writes during downloads.
            self.read_pool.spawn(move || {
                let result = (|| -> anyhow::Result<Vec<u8>> {
                    let mut guard = guard
                        .lock()
                        .map_err(|_| anyhow::anyhow!("read handle poisoned"))?;
                    if guard.is_none() {
                        if !has_existing_cache(&record) {
                            eprintln!(
                                "twodrive: on-demand read path={:?} reader={} offset={} size={}",
                                record.metadata.path, reader, offset, size
                            );
                        }
                        let path = hydrate_generation(
                            &db,
                            &cache_dir,
                            backend.as_ref(),
                            &record,
                            generation,
                        )?;
                        let file = fs::File::open(path)?;
                        file.lock_shared()?;
                        *guard = Some(file);
                    }
                    use std::os::unix::fs::FileExt;
                    let mut bytes = vec![0; size as usize];
                    let count = guard.as_ref().unwrap().read_at(&mut bytes, offset as u64)?;
                    bytes.truncate(count);
                    Ok(bytes)
                })();
                match result {
                    Ok(bytes) => reply.data(&bytes),
                    Err(err) => {
                        eprintln!("twodrive background read failed: {err:#}");
                        let errno = err
                            .downcast_ref::<io::Error>()
                            .and_then(io::Error::raw_os_error)
                            .unwrap_or(libc::EIO);
                        reply.error(errno);
                    }
                }
            });
            return;
        }

        if self.read_handles.contains_key(&_fh) || self.write_handles.contains_key(&_fh) {
            match self.read_open_handle(_fh, offset as u64, size) {
                Ok(data) => reply.data(&data),
                Err(err) => {
                    eprintln!("twodrive read open handle error: {err:#}");
                    reply.error(libc::EIO);
                }
            }
            return;
        }

        match self.record_for_ino(ino) {
            Some(record) if !record.metadata.is_dir => {
                let record = self.refresh_record(&record);
                if should_defer_hydration(req, &record) {
                    reply.error(libc::ENODATA);
                    return;
                }

                if !has_existing_cache(&record) {
                    eprintln!(
                        "twodrive: on-demand read path={:?} reader={} offset={} size={}",
                        record.metadata.path,
                        request_process_identity(req),
                        offset,
                        size
                    );
                }
                match self.ensure_cached(&record) {
                    Ok(cache_path) => match read_slice(&cache_path, offset as u64, size) {
                        Ok(data) => reply.data(&data),
                        Err(err) => {
                            eprintln!("twodrive read cache error: {err:#}");
                            reply.error(libc::EIO);
                        }
                    },
                    Err(err) => {
                        eprintln!("twodrive read hydrate error: {err:#}");
                        reply.error(libc::EIO);
                    }
                }
            }
            Some(_) => reply.error(libc::EISDIR),
            None => reply.error(libc::ENOENT),
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        self.import_directory_events();
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let Some(handle) = self.write_handles.get(&fh) else {
            reply.error(libc::EBADF);
            return;
        };
        let ino = handle.ino;
        match self.change_handle_bytes(fh, offset as u64, Some(data)) {
            Ok(()) => {
                self.inodes.set_size(ino, offset as u64 + data.len() as u64);
                reply.written(data.len() as u32);
            }
            Err(err) => {
                eprintln!("twodrive write cache error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        self.import_directory_events();
        let result = if self.write_handles.contains_key(&fh) {
            self.sync_handle(fh, false)
        } else if self.read_handles.contains_key(&fh) {
            self.sync_read_handle(fh, false)
        } else {
            self.sync_cached_record(ino, false)
        };
        match result {
            Ok(()) => reply.ok(),
            Err(err) => {
                eprintln!("twodrive local flush error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn fsync(&mut self, _req: &Request<'_>, ino: u64, fh: u64, datasync: bool, reply: ReplyEmpty) {
        self.import_directory_events();
        let result = if self.write_handles.contains_key(&fh) {
            self.sync_handle(fh, datasync)
        } else if self.read_handles.contains_key(&fh) {
            self.sync_read_handle(fh, datasync)
        } else {
            self.sync_cached_record(ino, datasync)
        };
        match result {
            Ok(()) => reply.ok(),
            Err(err) => {
                eprintln!("twodrive fsync error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.import_directory_events();
        if self.read_handles.contains_key(&fh) {
            match self.release_read_handle(fh) {
                Ok(()) => reply.ok(),
                Err(err) => {
                    eprintln!("twodrive read release error: {err:#}");
                    reply.error(libc::EIO);
                }
            }
            return;
        }

        let unlinked_cache = self
            .write_handles
            .get(&fh)
            .and_then(|handle| handle.unlinked.then_some(handle.cache_path.clone()));
        let result = self.queue_upload_handle(fh);
        self.close_write_handle(fh);
        if let Err(err) = self.db.finish_pending_releases() {
            eprintln!("twodrive: deferred release remains queued: {err:#}");
        }
        if let Some(cache_path) = unlinked_cache
            && let Err(err) = self.cleanup_unlinked_cache(&cache_path)
        {
            eprintln!("twodrive unlinked cache cleanup error: {err:#}");
        }
        match result {
            Ok(()) => reply.ok(),
            Err(err) => {
                eprintln!("twodrive upload release deferred after error: {err:#}");
                reply.ok();
            }
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        self.import_directory_events();
        match self.create_directory(parent, name, mode & !umask) {
            Ok((ino, attr)) => {
                self.inodes.remember_lookup(ino);
                reply.entry(&TTL, &attr, 0);
            }
            Err(err) => {
                eprintln!("twodrive create directory error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        self.import_directory_events();
        let Some(parent_path) = self.inodes.path_for_ino(parent) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };

        let path = join_cloud_path(parent_path, name);
        let Some(ino) = self.inodes.ino_for_path(&path) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(record) = self
            .record_for_ino(ino)
            .map(|record| self.refresh_record(&record))
        else {
            reply.error(libc::ENOENT);
            return;
        };
        if record.metadata.is_dir {
            reply.error(libc::EISDIR);
            return;
        }

        match self.unlink_record_with_open_handles(ino, &record) {
            Ok(true) => {
                reply.ok();
                return;
            }
            Ok(false) => {}
            Err(err) => {
                eprintln!("twodrive unlink open file error: {err:#}");
                reply.error(libc::EIO);
                return;
            }
        }

        match self.delete_record(ino, &record) {
            Ok(()) => reply.ok(),
            Err(err) => {
                eprintln!("twodrive delete file error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        self.import_directory_events();
        let Some(parent_path) = self.inodes.path_for_ino(parent) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };

        let path = join_cloud_path(parent_path, name);
        let Some(ino) = self.inodes.ino_for_path(&path) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(record) = self
            .record_for_ino(ino)
            .map(|record| self.refresh_record(&record))
        else {
            reply.error(libc::ENOENT);
            return;
        };
        if !record.metadata.is_dir {
            reply.error(libc::ENOTDIR);
            return;
        }
        if !self.inodes.children_for_ino(ino).is_empty() {
            reply.error(libc::ENOTEMPTY);
            return;
        }

        match self.delete_record(ino, &record) {
            Ok(()) => reply.ok(),
            Err(err) => {
                eprintln!("twodrive delete directory error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        self.import_directory_events();
        match self.rename_record(parent, name, newparent, newname) {
            Ok(()) => reply.ok(),
            Err(err) => {
                eprintln!("twodrive rename error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        self.import_directory_events();
        match self.create_upload_with_mode(parent, name, flags, mode & !umask) {
            Ok((ino, fh, attr)) => {
                self.inodes.remember_lookup(ino);
                reply.created(&attribute_ttl(&attr), &attr, 0, fh, 0);
            }
            Err(err) => {
                eprintln!("twodrive create upload error: {err:#}");
                reply.error(libc::EIO);
            }
        }
    }
}
