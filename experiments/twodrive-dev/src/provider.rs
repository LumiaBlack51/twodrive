//! Provider-independent desktop storage contract. Paths select entries; opaque
//! remote IDs select objects. In-place backup updates require conditional writes.
//! Providers can also save independent versions through the backup-only API.
use crate::model::{CloudBackend, DeltaResult, MetadataEntry};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

pub type Progress = Arc<dyn Fn(u64, u64) -> anyhow::Result<()> + Send + Sync>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageUsage {
    pub total: Option<u64>,
    pub used: Option<u64>,
    pub free: Option<u64>,
    /// Account quota can include other services; it is not a folder-size sum.
    pub scope: String,
}
impl StorageUsage {
    pub fn account(total: Option<u64>, used: Option<u64>, free: Option<u64>) -> Option<Self> {
        if total.is_none() && used.is_none() && free.is_none() {
            return None;
        }
        Some(Self {
            total,
            used,
            free: free.or_else(|| total.zip(used).map(|(t, u)| t.saturating_sub(u))),
            scope: "account".into(),
        })
    }
}

/// Attached before a data mutation: Backend's local checks or the pinned native
/// account's read-only authority check. Data-request and progress failures never
/// receive this marker.
#[derive(Debug)]
pub(crate) struct TransferNotStarted;
impl std::fmt::Display for TransferNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("transfer rejected before provider invocation")
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub upload: bool,
    pub mkdir: bool,
    pub rename: bool,
    pub delete: bool,
    pub conditional_upload: bool,
}
impl Capabilities {
    pub fn backup(self) -> bool {
        self.upload && self.mkdir && self.conditional_upload
    }
}

pub trait Provider: CloudBackend {
    fn empty_directory_version_bound(
        &self,
        _entry: &MetadataEntry,
        _parent_id: &str,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        anyhow::bail!("content-conditional empty-directory recycle unavailable")
    }
    fn create_directory_bound(
        &self,
        _parent: &MetadataEntry,
        _path: &str,
    ) -> anyhow::Result<MetadataEntry> {
        Err(
            anyhow::anyhow!("conditional namespace creation unavailable")
                .context(TransferNotStarted),
        )
    }
    fn move_bound(
        &self,
        _entry: &MetadataEntry,
        _parent: &MetadataEntry,
        _path: &str,
    ) -> anyhow::Result<MetadataEntry> {
        Err(anyhow::anyhow!("conditional namespace move unavailable").context(TransferNotStarted))
    }
    fn delete_bound(&self, _entry: &MetadataEntry) -> anyhow::Result<()> {
        Err(
            anyhow::anyhow!("conditional namespace deletion unavailable")
                .context(TransferNotStarted),
        )
    }
    /// Optional protocol process control, used by bounded desktop operations.
    fn set_operation_cancel(&self, _cancel: Arc<std::sync::atomic::AtomicBool>) {}
    /// Adapters without a persistent version/cache contract may forbid mounts.
    fn supports_mount(&self) -> bool {
        true
    }
    /// Materialize a mount entry obtained from a live lookup into an empty
    /// private file. An adapter that implements this must cap the bytes and
    /// confirm the same object and version again before returning success.
    /// Return None only when the bridge should use its default read path.
    fn download_mount_snapshot(
        &self,
        _entry: &MetadataEntry,
        _destination: &mut File,
        _progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }
    fn capabilities(&self) -> Capabilities;
    fn recoverable_backup(&self) -> bool {
        false
    }
    /// Journaled replacements require their staged object identity on retry;
    /// matching bytes alone cannot acknowledge an unrelated target object.
    fn backup_replacement_requires_identity(&self) -> bool {
        false
    }
    fn versioned_backup(&self) -> bool {
        false
    }
    /// Publish at a freshly allocated path. The worker never submits an
    /// existing version path again, including after an uncertain response.
    fn upload_backup_version(
        &self,
        _path: &str,
        _source: &Path,
        _progress: Progress,
    ) -> anyhow::Result<()> {
        anyhow::bail!("此连接不支持保留备份版本")
    }
    /// The backup journal has already verified the source against its saved
    /// intent digest. Resume only the original owned create-only session;
    /// returning None must not mutate or adopt an existing remote object.
    fn resume_create_upload(
        &self,
        _path: &str,
        _source: &Path,
        _progress: Progress,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        Ok(None)
    }
    /// This provider resolves item metadata through a shallow parent listing.
    /// The mount can share that listing across display requests.
    fn browse_parent_metadata(&self) -> bool {
        false
    }
    fn storage_usage(
        &self,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<StorageUsage>> {
        check()?;
        Ok(None)
    }
    /// Optional complete root listing already validated by this connection.
    /// Only a mount display seed: never evidence for file contents or writes.
    fn initial_directory_listing(&self) -> Option<(Instant, Vec<MetadataEntry>)> {
        None
    }
    fn list_directory(&self, path: &str) -> anyhow::Result<Vec<MetadataEntry>>;
    fn list_directory_checked(
        &self,
        path: &str,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Vec<MetadataEntry>> {
        check()?;
        let entries = self.list_directory(path)?;
        check()?;
        Ok(entries)
    }
    /// No version means atomic create-only; a version requires atomic comparison.
    /// remote_id is an opaque provider ID, never a UI path. Implementations must
    /// stream with bounded memory and stop when the progress callback fails.
    /// Explicit user writes with recovery, without claiming an atomic CAS.
    fn manual_upload_supported(&self) -> bool {
        false
    }
    /// Resume only a matching durable replacement intent, before checking a
    /// fresh target pathname which may be absent during that replacement.
    /// Returning None must perform no mutation or adopt any remote content.
    fn resume_manual_upload(
        &self,
        _path: &str,
        _source: &Path,
        _version: Option<&str>,
        _progress: Progress,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        Ok(None)
    }
    fn manual_upload(
        &self,
        _path: &str,
        _source: &Path,
        _id: Option<&str>,
        _version: Option<&str>,
        _progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        anyhow::bail!("此网盘未提供手动写入")
    }
    /// Check the observed source and create-only destination using fresh data.
    /// Adapters may coalesce lookups, but must not use display caches or weaken
    /// version/type checks. Manual providers do not gain atomic CAS semantics.
    fn rename_snapshot(
        &self,
        path: &str,
        to: &str,
        id: &str,
        version: &str,
        directory: bool,
    ) -> anyhow::Result<MetadataEntry> {
        let current = self.get_metadata_by_path(path)?.context("源文件不存在")?;
        ensure!(
            current.remote_id == id && current.etag == version && current.is_dir == directory,
            "云端版本已改变，未重命名"
        );
        ensure!(
            self.get_metadata_by_path(to)?.is_none(),
            "目标已存在，拒绝覆盖"
        );
        self.rename_checked(&current, to)
    }
    /// Keep the checked source through the final request. Adapters with
    /// conditional namespace operations can bind the source version there.
    /// The default preserves the existing opaque-ID contract for manual APIs.
    fn rename_checked(&self, source: &MetadataEntry, to: &str) -> anyhow::Result<MetadataEntry> {
        self.rename(&source.remote_id, to)
    }
    fn delete_checked(&self, source: &MetadataEntry) -> anyhow::Result<()> {
        self.delete(&source.remote_id)
    }
    fn upload_controlled(
        &self,
        path: &str,
        source: &Path,
        remote_id: Option<&str>,
        version: Option<&str>,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry>;
}

#[derive(Clone)]
pub struct Backend {
    inner: Arc<dyn Provider>,
    paused: Option<PathBuf>,
    writable: bool,
    mount_writes: bool,
    write_guard: Option<(PathBuf, String)>,
    policy: Arc<crate::sync_policy::SyncPolicy>,
}
impl Backend {
    pub fn empty_directory_version_bound(
        &self,
        entry: &MetadataEntry,
        parent_id: &str,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        self.check_pause()?;
        ensure!(
            entry.is_dir && entry.path != "/" && !parent_id.is_empty(),
            "invalid directory recycle scope"
        );
        self.inner.empty_directory_version_bound(entry, parent_id)
    }
    pub fn create_directory_bound(
        &self,
        parent: &MetadataEntry,
        path: &str,
    ) -> anyhow::Result<MetadataEntry> {
        (|| {
            self.check_pause()?;
            self.check_write()?;
            valid_path(path)?;
            ensure!(parent.is_dir, "namespace parent is not a directory");
            Ok::<_, anyhow::Error>(())
        })()
        .context(TransferNotStarted)?;
        self.inner.create_directory_bound(parent, path)
    }
    pub fn move_bound(
        &self,
        entry: &MetadataEntry,
        parent: &MetadataEntry,
        path: &str,
    ) -> anyhow::Result<MetadataEntry> {
        (|| {
            self.check_pause()?;
            self.check_write()?;
            valid_path(path)?;
            ensure!(
                !entry.etag.is_empty() && parent.is_dir && entry.path != "/",
                "conditional namespace move lacks a version"
            );
            Ok::<_, anyhow::Error>(())
        })()
        .context(TransferNotStarted)?;
        self.inner.move_bound(entry, parent, path)
    }
    pub fn delete_bound(&self, entry: &MetadataEntry) -> anyhow::Result<()> {
        (|| {
            self.check_pause()?;
            self.check_write()?;
            ensure!(
                !entry.etag.is_empty() && entry.path != "/",
                "conditional namespace delete lacks a version"
            );
            Ok::<_, anyhow::Error>(())
        })()
        .context(TransferNotStarted)?;
        self.inner.delete_bound(entry)
    }
    pub fn new(provider: impl Provider) -> Self {
        Self {
            inner: Arc::new(provider),
            paused: None,
            writable: true,
            mount_writes: false,
            write_guard: None,
            policy: Arc::default(),
        }
    }
    /// Use provider-specific recovery for writes made through TwoDriveFS.
    /// This does not advertise atomic conditional writes to other clients.
    pub fn for_mount(mut self) -> Self {
        self.mount_writes = self.inner.uses_directory_metadata();
        self
    }
    pub fn with_pause_file(mut self, path: PathBuf) -> Self {
        self.paused = Some(path);
        self
    }
    pub fn with_sync_policy(mut self, policy: crate::sync_policy::SyncPolicy) -> Self {
        self.policy = Arc::new(policy);
        self
    }
    pub fn sync_policy(&self) -> &crate::sync_policy::SyncPolicy {
        &self.policy
    }
    pub(crate) fn check_local_write(&self) -> anyhow::Result<()> {
        self.check_write()
    }
    pub fn with_write_access(mut self, writable: bool, guard: Option<(PathBuf, String)>) -> Self {
        self.writable = writable;
        self.write_guard = guard;
        self
    }
    fn check_write(&self) -> anyhow::Result<()> {
        ensure!(self.writable, "此连接未获写入权限");
        ensure!(
            self.write_guard.as_ref().is_none_or(|(path, token)| {
                crate::provider_guard::write_permit_allowed(path, token)
            }),
            "写入已锁定，请在客户端解锁"
        );
        self.check_pause()
    }
    fn check_pause(&self) -> anyhow::Result<()> {
        ensure!(
            !self.paused.as_ref().is_some_and(|p| p.exists()),
            "同步已暂停；待传输数据保留在本机"
        );
        Ok(())
    }
    pub fn supports_mount(&self) -> bool {
        self.inner.supports_mount()
    }
    pub fn set_operation_cancel(&self, cancel: Arc<std::sync::atomic::AtomicBool>) {
        self.inner.set_operation_cancel(cancel);
    }
    pub fn capabilities(&self) -> Capabilities {
        if self.writable
            && self.write_guard.as_ref().is_none_or(|(path, token)| {
                crate::provider_guard::write_permit_allowed(path, token)
            })
        {
            self.inner.capabilities()
        } else {
            Capabilities::default()
        }
    }
    pub fn versioned_backup(&self) -> bool {
        let caps = self.capabilities();
        caps.upload && caps.mkdir && self.inner.versioned_backup()
    }
    pub fn backup_supported(&self) -> bool {
        self.backup_replace_supported() || self.versioned_backup()
    }
    pub fn backup_replace_supported(&self) -> bool {
        self.capabilities().backup()
            || (self.capabilities().upload
                && self.capabilities().mkdir
                && self.inner.recoverable_backup())
    }
    pub fn backup_replacement_requires_identity(&self) -> bool {
        self.inner.backup_replacement_requires_identity()
    }
    pub fn upload_backup_path(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        self.upload_backup_path_with_intent(path, source, version, progress, || Ok(()))
    }
    /// A rejected pathname check must not leave a new ambiguous write in
    /// the backup manifest. An existing provider journal owns its own replay.
    pub fn upload_backup_path_with_intent(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
        save_intent: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        self.upload_backup_path_checked(path, source, version, progress, |_| save_intent())
    }
    /// Give the manifest the exact target passed to the provider. A second
    /// lookup could substitute an unrelated object with the same ETag.
    pub fn upload_backup_path_checked(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
        save_intent: impl FnOnce(Option<&MetadataEntry>) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        ensure!(self.backup_replace_supported(), "此连接不支持原路径备份");
        self.manual_upload_with_intent(path, source, version, progress, save_intent)
    }
    pub fn upload_backup_version(
        &self,
        path: &str,
        source: &Path,
        progress: Progress,
    ) -> anyhow::Result<()> {
        valid_path(path)?;
        self.check_pause()?;
        self.check_write()?;
        ensure!(
            path != "/" && self.versioned_backup(),
            "此连接不支持保留备份版本"
        );
        let owner = self.clone();
        self.inner.upload_backup_version(
            path,
            source,
            Arc::new(move |done, total| {
                owner.check_pause()?;
                owner.check_write()?;
                progress(done, total)
            }),
        )
    }
    pub fn storage_usage(
        &self,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<StorageUsage>> {
        self.inner.storage_usage(check)
    }
    pub fn initial_directory_listing(&self) -> Option<(Instant, Vec<MetadataEntry>)> {
        self.inner.initial_directory_listing()
    }
    pub fn list_directory(&self, path: &str) -> anyhow::Result<Vec<MetadataEntry>> {
        self.check_pause()?;
        valid_path(path)?;
        self.inner.list_directory(path)
    }
    pub(crate) fn browse_parent_metadata(&self) -> bool {
        self.inner.browse_parent_metadata()
    }
    pub(crate) fn check_read_access(&self) -> anyhow::Result<()> {
        self.check_pause()
    }
    pub fn list_directory_checked(
        &self,
        path: &str,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Vec<MetadataEntry>> {
        self.check_pause()?;
        valid_path(path)?;
        self.inner.list_directory_checked(path, check)
    }
    pub fn entry(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        valid_path(path)?;
        self.get_metadata_by_path(path)?
            .context("远端文件不存在，请刷新后重试")
    }
    pub fn download_path_to(
        &self,
        path: &str,
        writer: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let entry = self.entry(path)?;
        ensure!(!entry.is_dir, "不能下载目录");
        self.download_to(&entry.remote_id, writer, progress)
    }
    pub(crate) fn download_mount_snapshot(
        &self,
        entry: &MetadataEntry,
        destination: &mut File,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<u64>> {
        self.check_pause()?;
        self.inner
            .download_mount_snapshot(entry, destination, &mut |done| {
                self.check_pause()?;
                progress(done)
            })
    }
    pub fn rename_path(&self, path: &str, to: &str) -> anyhow::Result<MetadataEntry> {
        valid_path(to)?;
        ensure!(path != "/", "不能重命名共享根目录");
        self.rename(&self.entry(path)?.remote_id, to)
    }
    pub fn rename_snapshot(
        &self,
        path: &str,
        to: &str,
        id: &str,
        version: &str,
        directory: bool,
    ) -> anyhow::Result<MetadataEntry> {
        self.check_write()?;
        ensure!(self.capabilities().rename, "此连接不支持重命名");
        valid_path(path)?;
        valid_path(to)?;
        ensure!(
            path != "/" && to != "/" && path != to && !to.starts_with(&format!("{path}/")),
            "无效的移动目标"
        );
        self.inner.rename_snapshot(path, to, id, version, directory)
    }
    pub(crate) fn delete_checked(&self, source: &MetadataEntry) -> anyhow::Result<()> {
        self.check_write()?;
        ensure!(self.capabilities().delete, "此连接不支持删除");
        valid_path(&source.path)?;
        ensure!(source.path != "/", "不能删除共享根目录");
        self.inner.delete_checked(source)
    }
    pub fn delete_path(&self, path: &str) -> anyhow::Result<()> {
        ensure!(path != "/", "不能删除共享根目录");
        self.delete(&self.entry(path)?.remote_id)
    }
    pub fn manual_upload_supported(&self) -> bool {
        self.capabilities().upload
            && (self.capabilities().conditional_upload || self.inner.manual_upload_supported())
    }
    pub fn manual_upload_path(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        self.manual_upload_with_intent(path, source, version, progress, |_| Ok(()))
    }
    fn manual_upload_with_intent(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
        save_intent: impl FnOnce(Option<&MetadataEntry>) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        if self.capabilities().conditional_upload {
            return self.upload_with_intent(path, source, version, progress, save_intent);
        }
        self.check_write()?;
        valid_path(path)?;
        ensure!(self.manual_upload_supported(), "此连接不支持手动写入");
        let guard = self.clone();
        let progress: Progress = Arc::new(move |done, total| {
            guard.check_write()?;
            progress(done, total)
        });
        if let Some(recovered) =
            self.inner
                .resume_manual_upload(path, source, version, progress.clone())?
        {
            return Ok(recovered);
        }
        let current = self.get_metadata_by_path(path)?;
        crate::provider_guard::snapshot(
            self,
            path,
            current.as_ref().map(|m| m.remote_id.as_str()),
            version,
        )?;
        save_intent(current.as_ref())?;
        self.inner.manual_upload(
            path,
            source,
            current.as_ref().map(|m| m.remote_id.as_str()),
            version,
            progress,
        )
    }
    pub fn manual_upload_snapshot(
        &self,
        path: &str,
        source: &Path,
        id: &str,
        version: &str,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        if self.capabilities().conditional_upload {
            return self.upload_snapshot(path, source, id, version, progress);
        }
        self.check_write()?;
        ensure!(self.manual_upload_supported(), "此连接不支持手动写入");
        let guard = self.clone();
        let progress: Progress = Arc::new(move |done, total| {
            guard.check_write()?;
            progress(done, total)
        });
        self.inner
            .manual_upload(path, source, Some(id), Some(version), progress)
    }
    pub fn resume_create_upload(
        &self,
        path: &str,
        source: &Path,
        progress: Progress,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        valid_path(path)?;
        self.check_pause()?;
        self.check_write()?;
        ensure!(self.capabilities().backup(), "此连接不支持安全的文件夹备份");
        let owner = self.clone();
        self.inner.resume_create_upload(
            path,
            source,
            Arc::new(move |done, total| {
                owner.check_pause()?;
                owner.check_write()?;
                progress(done, total)
            }),
        )
    }
    pub fn upload_path(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        self.upload_with_intent(path, source, version, progress, |_| Ok(()))
    }
    fn upload_with_intent(
        &self,
        path: &str,
        source: &Path,
        version: Option<&str>,
        progress: Progress,
        save_intent: impl FnOnce(Option<&MetadataEntry>) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        valid_path(path)?;
        self.check_pause()?;
        self.check_write()?;
        let caps = self.capabilities();
        ensure!(
            caps.upload && caps.conditional_upload,
            "此连接不支持安全的条件上传"
        );
        let entry = self.get_metadata_by_path(path)?;
        if let Some(entry) = &entry {
            ensure!(!entry.is_dir, "上传目标是目录");
            ensure!(
                version.is_some_and(|v| !v.is_empty() && v == entry.etag),
                "远端版本发生冲突，未覆盖；请刷新后重试"
            );
        } else {
            ensure!(version.is_none(), "远端文件已移除，未重新创建");
        }
        save_intent(entry.as_ref())?;
        let paused = self.paused.clone();
        let write_owner = self.clone();
        self.inner.upload_controlled(
            path,
            source,
            entry.as_ref().map(|e| e.remote_id.as_str()),
            version,
            Arc::new(move |done, total| {
                write_owner.check_write()?;
                ensure!(!paused.as_ref().is_some_and(|p| p.exists()), "同步已暂停");
                progress(done, total)
            }),
        )
    }
}

impl Backend {
    /// No object/version means the Provider's atomic create-only contract.
    /// Do not perform a check-then-unconditional-write fallback.
    pub fn create_snapshot(
        &self,
        path: &str,
        source: &Path,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        (|| {
            valid_path(path)?;
            self.check_pause()?;
            self.check_write()?;
            let caps = self.capabilities();
            ensure!(
                caps.upload && caps.conditional_upload,
                "atomic creation unavailable"
            );
            Ok::<_, anyhow::Error>(())
        })()
        .context(TransferNotStarted)?;
        let paused = self.paused.clone();
        let write_owner = self.clone();
        self.inner.upload_controlled(
            path,
            source,
            None,
            None,
            Arc::new(move |done, total| {
                write_owner.check_write()?;
                ensure!(
                    !paused.as_ref().is_some_and(|path| path.exists()),
                    "synchronization paused"
                );
                progress(done, total)
            }),
        )
    }
    /// A journal claim owns an opaque object/version snapshot. Do not select a
    /// potentially replaced object by path again at transfer time.
    pub fn upload_snapshot(
        &self,
        path: &str,
        source: &Path,
        id: &str,
        version: &str,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        (|| {
            valid_path(path)?;
            self.check_pause()?;
            self.check_write()?;
            let caps = self.capabilities();
            ensure!(
                caps.upload && caps.conditional_upload && !id.is_empty() && !version.is_empty(),
                "versioned conditional upload unavailable"
            );
            Ok::<_, anyhow::Error>(())
        })()
        .context(TransferNotStarted)?;
        let paused = self.paused.clone();
        let write_owner = self.clone();
        self.inner.upload_controlled(
            path,
            source,
            Some(id),
            Some(version),
            Arc::new(move |done, total| {
                write_owner.check_write()?;
                ensure!(
                    !paused.as_ref().is_some_and(|path| path.exists()),
                    "synchronization paused"
                );
                progress(done, total)
            }),
        )
    }
}

pub fn valid_path(path: &str) -> anyhow::Result<()> {
    ensure!(
        path.starts_with('/')
            && path.trim() == path
            && !path.contains(['\\', '\0'])
            && (path == "/"
                || path[1..]
                    .split('/')
                    .all(|p| !p.is_empty() && p != "." && p != "..")),
        "invalid resource path"
    );
    Ok(())
}

impl CloudBackend for Backend {
    fn uses_directory_metadata(&self) -> bool {
        self.inner.uses_directory_metadata()
    }
    fn directory_metadata(&self, path: &str) -> anyhow::Result<Vec<MetadataEntry>> {
        self.check_pause()?;
        valid_path(path)?;
        // Startup listings are display seeds, not a newly fetched snapshot.
        self.inner.directory_metadata(path)
    }

    fn is_conflict_error(&self, e: &anyhow::Error) -> bool {
        self.inner.is_conflict_error(e)
    }
    fn same_file_identity(&self, previous: &str, current: &str) -> bool {
        self.inner.same_file_identity(previous, current)
    }
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        self.check_pause()?;
        self.inner.list_all()
    }
    fn list_delta(&self, cursor: Option<&str>) -> anyhow::Result<DeltaResult> {
        self.check_pause()?;
        self.inner.list_delta(cursor)
    }
    fn get_metadata(&self, id: &str) -> anyhow::Result<Option<MetadataEntry>> {
        self.check_pause()?;
        self.inner.get_metadata(id)
    }
    fn metadata_for_download(
        &self,
        remote_id: &str,
        known: &MetadataEntry,
    ) -> anyhow::Result<Option<MetadataEntry>> {
        self.check_pause()?;
        self.inner.metadata_for_download(remote_id, known)
    }
    fn get_metadata_by_path(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>> {
        self.check_pause()?;
        valid_path(path)?;
        self.inner.get_metadata_by_path(path)
    }
    fn download(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        self.check_pause()?;
        self.inner.download(id)
    }
    fn download_to(
        &self,
        id: &str,
        writer: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        self.check_pause()?;
        self.inner.download_to(id, writer, &mut |done| {
            self.check_pause()?;
            progress(done)
        })
    }
    fn download_sized_to(
        &self,
        id: &str,
        size: u64,
        writer: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        self.check_pause()?;
        self.inner.download_sized_to(id, size, writer, &mut |done| {
            self.check_pause()?;
            progress(done)
        })
    }
    fn upload(&self, path: &str, bytes: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        self.upload_with_etag(path, bytes, None)
    }
    fn upload_with_etag(
        &self,
        path: &str,
        bytes: Vec<u8>,
        version: Option<&str>,
    ) -> anyhow::Result<MetadataEntry> {
        self.check_pause()?;
        ensure!(
            self.capabilities().upload && self.capabilities().conditional_upload,
            "此连接不支持安全的条件上传"
        );
        self.check_write()?;
        self.inner.upload_with_etag(path, bytes, version)
    }
    fn upload_file_with_version(
        &self,
        path: &str,
        source: &Path,
        id: Option<&str>,
        version: Option<&str>,
        progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        if self.mount_writes && !self.capabilities().conditional_upload {
            return upload_for_mount(self, path, source, id, version, progress);
        }
        self.check_pause()?;
        ensure!(
            self.capabilities().upload && self.capabilities().conditional_upload,
            "此连接不支持安全的条件上传"
        );
        self.check_write()?;
        self.inner
            .upload_file_with_version(path, source, id, version, &mut |done, total| {
                self.check_write()?;
                progress(done, total)
            })
    }
    fn create_folder(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        self.check_pause()?;
        valid_path(path)?;
        ensure!(self.capabilities().mkdir, "此连接不支持创建目录");
        self.check_write()?;
        self.inner.create_folder(path)
    }
    fn rename(&self, id: &str, path: &str) -> anyhow::Result<MetadataEntry> {
        self.check_pause()?;
        valid_path(path)?;
        ensure!(self.capabilities().rename, "此连接不支持重命名");
        self.check_write()?;
        self.inner.rename(id, path)
    }
    fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.check_pause()?;
        ensure!(self.capabilities().delete, "此连接不支持删除");
        self.check_write()?;
        self.inner.delete(id)
    }
}

/// Bridge the filesystem's borrowed progress callback to provider adapters without
/// buffering content or allowing callback failures to be ignored.
fn upload_for_mount(
    backend: &Backend,
    path: &str,
    source: &Path,
    id: Option<&str>,
    version: Option<&str>,
    on_progress: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
) -> anyhow::Result<MetadataEntry> {
    enum Event {
        Progress(u64, u64, std::sync::mpsc::SyncSender<Result<(), String>>),
        Done(anyhow::Result<MetadataEntry>),
    }
    let backend = backend.clone();
    let path = path.to_owned();
    let source = source.to_path_buf();
    let id = id.map(str::to_owned);
    let version = version.map(str::to_owned);
    let (send, receive) = std::sync::mpsc::sync_channel(0);
    let worker = std::thread::spawn(move || {
        let progress_send = send.clone();
        let progress = Arc::new(move |done, total| {
            let (ack, result) = std::sync::mpsc::sync_channel(0);
            progress_send.send(Event::Progress(done, total, ack))?;
            result.recv()?.map_err(anyhow::Error::msg)
        });
        let result = match (id.as_deref(), version.as_deref()) {
            (Some(id), Some(version)) => {
                backend.manual_upload_snapshot(&path, &source, id, version, progress)
            }
            (None, None) => backend.manual_upload_path(&path, &source, None, progress),
            _ => anyhow::bail!("incomplete mount upload identity"),
        };
        let _ = send.send(Event::Done(result));
        Ok(())
    });
    let result = loop {
        match receive.recv() {
            Ok(Event::Progress(done, total, ack)) => {
                let _ = ack.send(on_progress(done, total).map_err(|e| e.to_string()));
            }
            Ok(Event::Done(result)) => break result,
            Err(_) => {
                break Err(anyhow::anyhow!(
                    "mount upload worker stopped; local edit retained"
                ));
            }
        }
    };
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("mount upload worker panicked"))??;
    result
}
