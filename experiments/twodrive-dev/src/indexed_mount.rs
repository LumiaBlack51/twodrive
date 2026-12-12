//! The Linux frontend uses the same shallow index and verified writer as
//! the private Windows bridge, without starting either HTTP service.
use super::*;
use fuser::{MountOption, Session};
use twodrive_fs::indexed::{IndexedFs, IndexedProvider};

pub fn mount_indexed(
    backend: Backend,
    cache: &Path,
    spool: Option<&Path>,
    local_editor_locks: bool,
    target: &Path,
    source: String,
) -> anyhow::Result<Session<IndexedFs>> {
    let writer = spool
        .map(|path| {
            crate::mount_write::Writer::new_with_editor_locks(
                backend.clone(),
                path,
                local_editor_locks,
            )
        })
        .transpose()?;
    let mut options = vec![
        MountOption::FSName(source),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    if writer.is_none() {
        options.push(MountOption::RO)
    }
    let index = MountIndex::new(backend, cache, writer, true)?;
    Ok(Session::new(IndexedFs::new(index), target, &options)?)
}
impl MountIndex {
    fn writer(&self) -> anyhow::Result<&crate::mount_write::Writer> {
        self.fs.0.writer.as_deref().context("read-only mount")
    }
}
impl IndexedProvider for MountIndex {
    fn writable(&self) -> bool {
        self.fs.0.writer.is_some()
    }
    fn lookup(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>> {
        valid_path(path)?;
        match DISPLAY_METADATA_ONLY.sync_scope(true, || self.fs.metadata_entry(path)) {
            Ok(entry) => Ok(Some(entry)),
            Err(FsError::NotFound) => Ok(None),
            Err(_) => anyhow::bail!("mount lookup failed"),
        }
    }
    fn list(&self, path: &str) -> anyhow::Result<Vec<MetadataEntry>> {
        let entries = self
            .fs
            .directory_snapshot(path)
            .map_err(|_| anyhow::anyhow!("directory unavailable"))?;
        Ok(self
            .fs
            .with_local_entries(path, &entries)
            .map_err(|_| anyhow::anyhow!("local entries unavailable"))?
            .into_values()
            .collect())
    }
    fn open(&self, path: &str) -> anyhow::Result<File> {
        let entry = self
            .fs
            .metadata_entry(path)
            .map_err(|_| anyhow::anyhow!("file unavailable"))?;
        ensure!(!entry.is_dir, "cannot open directory");
        Ok(self.fs.materialize(entry)?.file.reopen()?)
    }
    fn spool(&self, path: &str) -> anyhow::Result<(String, File)> {
        self.fs.0.backend.check_local_write()?;
        let (id, file) = self.writer()?.spool(path)?;
        fs2::FileExt::try_lock_exclusive(&file)?;
        Ok((id, file))
    }
    fn size_limit(&self, path: &str) -> u64 {
        self.writer().map_or(0, |w| w.size_limit(path))
    }
    fn commit(&self, id: &str, path: &str, create_only: bool) -> anyhow::Result<()> {
        let result = self.writer()?.commit(id, path, create_only);
        if !matches!(result, Ok(true)) {
            self.fs.invalidate_display()
        }
        result.map(|_| ())
    }
    fn mkdir(&self, path: &str) -> anyhow::Result<()> {
        let result = self.writer()?.mkdir(path);
        self.fs.invalidate_display();
        result
    }
    fn delete(&self, path: &str) -> anyhow::Result<()> {
        let result = self.writer()?.delete(path);
        if !matches!(result, Ok(true)) {
            self.fs.invalidate_display()
        }
        result.map(|_| ())
    }
    fn rename(&self, path: &str, to: &str) -> anyhow::Result<()> {
        let result = self.writer()?.rename(path, to);
        self.fs.invalidate_display();
        result
    }
    fn quota(&self) -> Option<(u64, u64)> {
        let (used, total) = self.fs.quota_snapshot().ok()?;
        Some((used, total?))
    }
}
