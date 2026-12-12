//! TwoDrive FUSE for providers with shallow listings and no reliable delta
//! stream. They cannot safely replay the conditional-upload queue. Each edit
//! goes through the provider's private recovery spool and version checks.
use crate::{
    inodes::{attr_for_metadata, file_type, root_attr},
    read_pool::ReadPool,
};
use fuser::{
    FUSE_ROOT_ID as ROOT, FileAttr, FileType, Filesystem, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow,
};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::File,
    io::{self, Seek},
    os::unix::fs::FileExt,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, SystemTime},
};
use twodrive_core::MetadataEntry;

pub trait IndexedProvider: Send + Sync + 'static {
    fn writable(&self) -> bool;
    fn lookup(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>>;
    fn list(&self, path: &str) -> anyhow::Result<Vec<MetadataEntry>>;
    /// Must verify the current version before exposing any bytes.
    fn open(&self, path: &str) -> anyhow::Result<File>;
    fn size_limit(&self, path: &str) -> u64;
    fn spool(&self, path: &str) -> anyhow::Result<(String, File)>;
    fn commit(&self, id: &str, path: &str, create_only: bool) -> anyhow::Result<()>;
    fn mkdir(&self, path: &str) -> anyhow::Result<()>;
    fn delete(&self, path: &str) -> anyhow::Result<()>;
    fn rename(&self, path: &str, to: &str) -> anyhow::Result<()>;
    /// Cached used and total bytes. Never wait for a remote quota request.
    fn quota(&self) -> Option<(u64, u64)>;
}
const TTL: Duration = Duration::from_secs(1);
const DIRECT: u32 = fuser::consts::FOPEN_DIRECT_IO;
type Result<T> = std::result::Result<T, i32>;
fn io_error<T>(_: T) -> i32 {
    libc::EIO
}
fn empty(reply: ReplyEmpty, result: Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

struct Upload {
    done: mpsc::Receiver<Result<()>>,
    // dup()/fork() can trigger additional flushes before fsync completes.
    // Send the same outcome to every waiter without blocking FUSE dispatch.
    replies: Arc<Mutex<Option<Vec<ReplyEmpty>>>>,
}

struct Edit {
    ino: u64,
    path: String,
    file: File,
    spool: Option<String>,
    create_only: bool,
    failed: bool,
    uploading: Option<Upload>,
}
impl Edit {
    // Only a later operation on this handle must wait for the previous
    // generation. A dropped worker is an ambiguous failure, never a retry.
    fn settle(&mut self) -> Result<()> {
        if let Some(upload) = self.uploading.take() {
            self.failed = !matches!(upload.done.recv(), Ok(Ok(())));
            if !self.failed {
                self.create_only = false;
            }
        }
        if self.failed { Err(libc::EIO) } else { Ok(()) }
    }
    // After flush the successful spool name is gone but its open descriptor
    // remains valid. A subsequent write gets its own durable generation.
    fn stage(&mut self, provider: &dyn IndexedProvider, truncate: bool) -> Result<()> {
        if self.spool.is_none() {
            let (id, mut file) = provider.spool(&self.path).map_err(io_error)?;
            if !truncate {
                self.file.rewind().map_err(io_error)?;
                io::copy(&mut self.file, &mut file).map_err(io_error)?;
            }
            self.spool = Some(id);
            self.file = file;
        }
        Ok(())
    }
    fn commit(&mut self, provider: &dyn IndexedProvider) -> Result<()> {
        self.settle()?;
        if let Some(id) = &self.spool {
            // Never replay an ambiguous response on release or a second flush.
            self.failed = true;
            self.file.sync_all().map_err(io_error)?;
            provider
                .commit(id, &self.path, self.create_only)
                .map_err(io_error)?;
            self.create_only = false;
            self.spool = None;
            self.failed = false;
        }
        Ok(())
    }
}

type Listing = Vec<(u64, FileType, String)>;
pub struct IndexedFs {
    provider: Arc<dyn IndexedProvider>,
    next: u64,
    paths: HashMap<u64, String>,
    ids: HashMap<String, u64>,
    lookups: HashMap<u64, u64>,
    dirs: HashMap<u64, Listing>,
    edits: HashMap<u64, Edit>,
    readers: Arc<Mutex<HashMap<u64, File>>>,
    pool: ReadPool,
    uploads: Option<ReadPool>,
}
impl IndexedFs {
    pub fn new(provider: impl IndexedProvider) -> Self {
        Self {
            uploads: provider.writable().then(|| ReadPool::with_size(1)),
            provider: Arc::new(provider),
            next: ROOT,
            paths: HashMap::from([(ROOT, "/".into())]),
            ids: HashMap::from([("/".into(), ROOT)]),
            lookups: HashMap::new(),
            dirs: HashMap::new(),
            edits: HashMap::new(),
            readers: Arc::default(),
            pool: ReadPool::new(),
        }
    }
    fn allocate(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    fn path(&self, ino: u64) -> Result<&str> {
        self.paths.get(&ino).map(String::as_str).ok_or(libc::ESTALE)
    }
    fn child(&self, parent: u64, name: &OsStr) -> Result<String> {
        let name = name.to_str().ok_or(libc::EINVAL)?;
        if matches!(name, "" | "." | "..") || name.contains(['/', '\\', '\0']) {
            return Err(libc::EINVAL);
        }
        Ok(format!(
            "{}/{}",
            self.path(parent)?.trim_end_matches('/'),
            name
        ))
    }
    fn inode(&mut self, path: &str) -> u64 {
        let id = if let Some(&id) = self.ids.get(path) {
            id
        } else {
            let id = self.allocate();
            self.paths.insert(id, path.into());
            self.ids.insert(path.into(), id);
            id
        };
        *self.lookups.entry(id).or_default() += 1;
        id
    }
    fn retire(&mut self, path: &str) {
        let prefix = format!("{path}/");
        self.ids.retain(|p, id| {
            if p == path || p.starts_with(&prefix) {
                self.paths.remove(id);
                false
            } else {
                true
            }
        });
    }
    fn permit(&self) -> Result<()> {
        if self.provider.writable() {
            Ok(())
        } else {
            Err(libc::EROFS)
        }
    }
    fn idle(&self, path: &str) -> Result<()> {
        let prefix = format!("{path}/");
        if self
            .edits
            .values()
            .any(|h| h.path == path || h.path.starts_with(&prefix))
        {
            Err(libc::EBUSY)
        } else {
            Ok(())
        }
    }
    fn metadata(&self, path: &str) -> Result<MetadataEntry> {
        if let Some(h) = self.edits.values().find(|h| h.path == path) {
            return Ok(MetadataEntry::new_file(
                "",
                path,
                h.file.metadata().map_err(io_error)?.len(),
                twodrive_core::now_unix(),
                "",
            ));
        }
        self.provider
            .lookup(path)
            .map_err(io_error)?
            .ok_or(libc::ENOENT)
    }
    fn attrs(&self, ino: u64) -> Result<FileAttr> {
        if ino == ROOT {
            return Ok(root_attr());
        }
        Ok(attr_for_metadata(ino, &self.metadata(self.path(ino)?)?))
    }
    fn entry(&mut self, path: &str) -> Result<FileAttr> {
        let meta = self.metadata(path)?;
        Ok(attr_for_metadata(self.inode(&meta.path), &meta))
    }
    fn listing(&self, ino: u64) -> Result<Listing> {
        let path = self.path(ino)?;
        let entries = self.provider.list(path).map_err(io_error)?;
        let mut rows = vec![
            (ino, FileType::Directory, ".".into()),
            (
                *self
                    .ids
                    .get(path.rsplit_once('/').map_or("", |p| p.0))
                    .unwrap_or(&ROOT),
                FileType::Directory,
                "..".into(),
            ),
        ];
        for m in entries {
            // readdir does not acquire a kernel lookup reference.
            rows.push((
                self.ids.get(&m.path).copied().unwrap_or(0),
                file_type(&m),
                m.name,
            ));
        }
        for h in self.edits.values().filter(|h| h.create_only) {
            let (parent, name) = h.path.rsplit_once('/').ok_or(libc::EINVAL)?;
            if parent == path.trim_end_matches('/') && !rows.iter().any(|(_, _, n)| n == name) {
                rows.push((h.ino, FileType::RegularFile, name.into()))
            }
        }
        Ok(rows)
    }
    fn begin(&self, ino: u64, truncate: bool) -> Result<Edit> {
        self.permit()?;
        let path = self.path(ino)?;
        self.idle(path)?;
        let (file, spool) = if truncate {
            let (id, file) = self.provider.spool(path).map_err(io_error)?;
            (file, Some(id))
        } else {
            (self.provider.open(path).map_err(io_error)?, None)
        };
        Ok(Edit {
            ino,
            path: path.into(),
            file,
            spool,
            create_only: false,
            failed: false,
            uploading: None,
        })
    }
    fn new_file(&mut self, path: String) -> Result<(FileAttr, u64)> {
        self.permit()?;
        match self.metadata(&path) {
            Err(libc::ENOENT) => {}
            Err(e) => return Err(e),
            Ok(_) => return Err(libc::EEXIST),
        }
        let (id, file) = self.provider.spool(&path).map_err(io_error)?;
        let ino = self.inode(&path);
        let fh = self.allocate();
        self.edits.insert(
            fh,
            Edit {
                ino,
                path,
                file,
                spool: Some(id),
                create_only: true,
                failed: false,
                uploading: None,
            },
        );
        Ok((self.attrs(ino)?, fh))
    }
    fn resize(&mut self, ino: u64, fh: Option<u64>, size: u64) -> Result<()> {
        self.permit()?;
        let mut temporary;
        let edit = if let Some(fh) = fh {
            self.edits.get_mut(&fh).ok_or(libc::EBADF)?
        } else {
            temporary = self.begin(ino, size == 0)?;
            &mut temporary
        };
        edit.settle()?;
        if size > self.provider.size_limit(&edit.path) {
            edit.failed = true;
            return Err(libc::EFBIG);
        }
        edit.stage(&*self.provider, size == 0)?;
        if edit.file.set_len(size).is_err() {
            edit.failed = true;
            return Err(libc::EIO);
        }
        if fh.is_none() {
            edit.commit(&*self.provider)?
        }
        Ok(())
    }
    fn flush_edit(&mut self, fh: u64, reply: ReplyEmpty) {
        let Some(edit) = self.edits.get_mut(&fh) else {
            return reply.ok();
        };
        if let Some(upload) = &edit.uploading
            && let Some(waiters) = upload.replies.lock().unwrap().as_mut()
        {
            waiters.push(reply);
            return;
        }
        if let Err(e) = edit.settle() {
            return reply.error(e);
        }
        let Some(id) = edit.spool.take() else {
            return reply.ok();
        };
        let Some(pool) = &self.uploads else {
            edit.failed = true;
            return reply.error(libc::EROFS);
        };
        let (send, done) = mpsc::channel();
        let replies = Arc::new(Mutex::new(Some(vec![reply])));
        edit.uploading = Some(Upload {
            done,
            replies: replies.clone(),
        });
        let file = edit.file.try_clone();
        let provider = self.provider.clone();
        let path = edit.path.clone();
        let create_only = edit.create_only;
        pool.spawn(move || {
            let result = file
                .and_then(|file| file.sync_all())
                .map_err(io_error)
                .and_then(|()| provider.commit(&id, &path, create_only).map_err(io_error));
            let waiters = replies.lock().unwrap().take().unwrap();
            let _ = send.send(result);
            for waiter in waiters {
                empty(waiter, result)
            }
        });
    }
    fn commit(&mut self, fh: u64) -> Result<()> {
        if let Some(h) = self.edits.get_mut(&fh) {
            h.commit(&*self.provider)?
        }
        Ok(())
    }
    fn remove(&self, parent: u64, name: &OsStr, directory: bool) -> Result<String> {
        self.permit()?;
        let path = self.child(parent, name)?;
        self.idle(&path)?;
        let entry = self.metadata(&path)?;
        if entry.is_dir != directory {
            return Err(if directory {
                libc::ENOTDIR
            } else {
                libc::EISDIR
            });
        }
        self.provider.delete(&entry.path).map_err(io_error)?;
        Ok(entry.path)
    }
}

impl Filesystem for IndexedFs {
    fn init(&mut self, _: &Request<'_>, config: &mut fuser::KernelConfig) -> Result<()> {
        let _ = config.add_capabilities(fuser::consts::FUSE_ATOMIC_O_TRUNC);
        Ok(())
    }
    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        match self.child(parent, name).and_then(|p| self.entry(&p)) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }
    fn forget(&mut self, _: &Request<'_>, ino: u64, n: u64) {
        if ino == ROOT {
            return;
        }
        if let Some(count) = self.lookups.get_mut(&ino) {
            *count = count.saturating_sub(n);
            if *count == 0 {
                self.lookups.remove(&ino);
                if let Some(p) = self.paths.remove(&ino) {
                    self.ids.remove(&p);
                }
            }
        }
    }
    fn getattr(&mut self, _: &Request<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        match self.attrs(ino) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }
    fn setattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        _: Option<TimeOrNow>,
        _: Option<TimeOrNow>,
        _: Option<SystemTime>,
        fh: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u32>,
        reply: ReplyAttr,
    ) {
        if mode.is_some() || uid.is_some() || gid.is_some() {
            return reply.error(libc::EPERM);
        }
        if let Some(size) = size
            && let Err(e) = self.resize(ino, fh, size)
        {
            return reply.error(e);
        }
        self.getattr(req, ino, fh, reply)
    }
    fn opendir(&mut self, _: &Request<'_>, _: u64, _: i32, reply: ReplyOpen) {
        reply.opened(self.allocate(), 0)
    }
    fn readdir(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        if offset < 0 {
            return reply.error(libc::EINVAL);
        }
        if offset == 0 {
            match self.listing(ino) {
                Ok(rows) => {
                    self.dirs.insert(fh, rows);
                }
                Err(e) => return reply.error(e),
            }
        }
        let Some(rows) = self.dirs.get(&fh) else {
            return reply.error(libc::EBADF);
        };
        for (i, (id, kind, name)) in rows.iter().enumerate().skip(offset as usize) {
            if reply.add(*id, (i + 1) as i64, *kind, name) {
                break;
            }
        }
        reply.ok()
    }
    fn releasedir(&mut self, _: &Request<'_>, _: u64, fh: u64, _: i32, reply: ReplyEmpty) {
        self.dirs.remove(&fh);
        reply.ok()
    }
    fn open(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let fh = self.allocate();
        if flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0 {
            return match self.begin(ino, flags & libc::O_TRUNC != 0) {
                Ok(edit) => {
                    self.edits.insert(fh, edit);
                    reply.opened(fh, DIRECT)
                }
                Err(e) => reply.error(e),
            };
        }
        let Ok(path) = self.path(ino) else {
            return reply.error(libc::ESTALE);
        };
        let path = path.to_owned();
        let provider = self.provider.clone();
        let readers = self.readers.clone();
        let local = self
            .edits
            .values()
            .find(|h| h.ino == ino)
            .map(|h| h.file.try_clone().map_err(anyhow::Error::from));
        self.pool.spawn(
            move || match local.unwrap_or_else(|| provider.open(&path)) {
                Ok(file) => {
                    readers.lock().unwrap().insert(fh, file);
                    reply.opened(fh, DIRECT)
                }
                Err(_) => reply.error(libc::EIO),
            },
        );
    }
    fn read(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            return reply.error(libc::EINVAL);
        }
        let readers = self.readers.lock().unwrap();
        let Some(file) = readers
            .get(&fh)
            .or_else(|| self.edits.get(&fh).map(|e| &e.file))
        else {
            return reply.error(libc::EBADF);
        };
        let mut buf = vec![0; size as usize];
        match file.read_at(&mut buf, offset as u64) {
            Ok(n) => reply.data(&buf[..n]),
            Err(_) => reply.error(libc::EIO),
        }
    }
    fn write(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyWrite,
    ) {
        if offset < 0 {
            return reply.error(libc::EINVAL);
        }
        let Some(edit) = self.edits.get_mut(&fh) else {
            return reply.error(libc::EBADF);
        };
        if let Err(e) = edit.settle() {
            return reply.error(e);
        }
        if (offset as u64).saturating_add(data.len() as u64) > self.provider.size_limit(&edit.path)
        {
            edit.failed = true;
            return reply.error(libc::EFBIG);
        }
        if let Err(e) = edit.stage(&*self.provider, false) {
            return reply.error(e);
        }
        if edit.file.write_all_at(data, offset as u64).is_err() {
            edit.failed = true;
            return reply.error(libc::EIO);
        }
        reply.written(data.len() as u32)
    }
    fn create(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _: u32,
        _: u32,
        _: i32,
        reply: ReplyCreate,
    ) {
        match self.child(parent, name).and_then(|p| self.new_file(p)) {
            Ok((attr, fh)) => reply.created(&TTL, &attr, 0, fh, DIRECT),
            Err(e) => reply.error(e),
        }
    }
    fn fsync(&mut self, _: &Request<'_>, _: u64, fh: u64, _: bool, reply: ReplyEmpty) {
        self.flush_edit(fh, reply)
    }
    fn flush(&mut self, _: &Request<'_>, _: u64, fh: u64, _: u64, reply: ReplyEmpty) {
        self.flush_edit(fh, reply)
    }
    fn release(
        &mut self,
        _: &Request<'_>,
        _: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.commit(fh);
        self.edits.remove(&fh);
        self.readers.lock().unwrap().remove(&fh);
        empty(reply, result)
    }
    fn mkdir(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _: u32,
        _: u32,
        reply: ReplyEntry,
    ) {
        let result = self
            .permit()
            .and_then(|_| self.child(parent, name))
            .and_then(|p| {
                self.idle(&p)?;
                self.provider.mkdir(&p).map_err(io_error)?;
                self.entry(&p)
            });
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(e),
        }
    }
    fn unlink(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        empty(
            reply,
            self.remove(parent, name, false)
                .map(|path| self.retire(&path)),
        )
    }
    fn rmdir(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        empty(
            reply,
            self.remove(parent, name, true)
                .map(|path| self.retire(&path)),
        )
    }
    fn rename(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        empty(
            reply,
            (|| {
                self.permit()?;
                if flags & !libc::RENAME_NOREPLACE != 0 {
                    return Err(libc::EINVAL);
                }
                let from = self.child(parent, name)?;
                let to = self.child(newparent, newname)?;
                if from == to {
                    return Ok(());
                }
                self.idle(&from)?;
                self.idle(&to)?;
                match self.metadata(&to) {
                    Ok(_) => return Err(libc::EEXIST),
                    Err(libc::ENOENT) => {}
                    Err(e) => return Err(e),
                }
                self.provider.rename(&from, &to).map_err(io_error)?;
                let prefix = format!("{from}/");
                for (id, path) in &mut self.paths {
                    if *path == from || path.starts_with(&prefix) {
                        self.ids.remove(path);
                        path.replace_range(..from.len(), &to);
                        self.ids.insert(path.clone(), *id);
                    }
                }
                Ok(())
            })(),
        )
    }
    fn statfs(&mut self, _: &Request<'_>, _: u64, reply: ReplyStatfs) {
        let (used, total) = self.provider.quota().unwrap_or((0, 0));
        let free = total.saturating_sub(used) / 4096;
        reply.statfs(total.div_ceil(4096), free, free, 0, 0, 4096, 255, 4096)
    }
}
