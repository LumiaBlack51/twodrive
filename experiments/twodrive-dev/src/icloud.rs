//! Native Apple web sign-in and iCloud Drive provider.
use crate::{
    model::{CloudBackend, DeltaResult, MetadataEntry},
    provider::{Capabilities, Progress, Provider, valid_path},
    state::{State, random_secret},
};
use anyhow::{Context, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
mod auth;
mod credentials;
mod drive;
mod quota;
mod srp;
mod times;
mod transport;
mod write;
pub use auth::{configure, gui_auth};
pub use credentials::{Auth, sign_out};
use transport::{Http, Session};
const MANIFEST: &str = "auth.json";
fn field<'a>(value: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 65536)
        .context("iCloud 缺少有效字段")
}
fn check_cancel(cancel: &AtomicBool) -> anyhow::Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "已取消 iCloud 请求");
    Ok(())
}
fn private_lock(state: &State, name: &str) -> anyhow::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let path = state.dir.join(name);
    if path.exists() {
        ensure!(
            !fs::symlink_metadata(&path)?.is_symlink(),
            "拒绝链接形式的登录锁"
        );
    }
    Ok(options.open(path)?)
}

fn wait_for_operation(
    state: &State,
    timeout: Duration,
    mut check: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<File> {
    let lock = private_lock(state, "operation.lock")?;
    let start = Instant::now();
    loop {
        check()?;
        match lock.try_lock_exclusive() {
            Ok(()) => return Ok(lock),
            // fs2 returns ERROR_LOCK_VIOLATION (33) on Windows, whose Rust
            // ErrorKind is Uncategorized, not WouldBlock. Compare the native
            // contention error supplied by this library on each platform.
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                ensure!(start.elapsed() < timeout, "账号操作等待超时，请稍后重试");
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => bail!("无法锁定账号操作（系统错误 {:?}）", e.raw_os_error()),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Snapshot {
    binding: String,
    id: String,
    path: String,
    size: u64,
    version: String,
    directory: bool,
}
impl Snapshot {
    fn encode(&self) -> anyhow::Result<String> {
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?))
    }
    fn decode(id: &str, binding: &str) -> anyhow::Result<Self> {
        ensure!(id.len() <= 32768, "invalid object snapshot");
        let snapshot: Self = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(id)?)?;
        valid_path(&snapshot.path)?;
        ensure!(
            snapshot.binding == binding && !snapshot.id.is_empty(),
            "文件属于其他账号或旧登录，请刷新"
        );
        Ok(snapshot)
    }
}

pub struct ICloudDrive {
    state: State,
    http: Http,
    session: Session,
    pub binding: String,
    initial_root: Vec<MetadataEntry>,
    root_checked: Instant,
    writable: bool,
    created_times: times::CreationTimes,
    _account_lock: File,
}
fn initial_root<T>(
    mut read: impl FnMut() -> anyhow::Result<T>,
    mut wait: impl FnMut(Duration) -> anyhow::Result<()>,
) -> anyhow::Result<T> {
    let mut delays = [2, 5, 10].into_iter();
    loop {
        let result = read();
        if result
            .as_ref()
            .is_err_and(|e| e.is::<transport::Temporary>())
            && let Some(seconds) = delays.next()
        {
            wait(Duration::from_secs(seconds))?;
        } else {
            return result;
        }
    }
}
impl ICloudDrive {
    pub fn connect(state: State, route: &str, cancel: &AtomicBool) -> anyhow::Result<Self> {
        Self::connect_with(state, Http::new(route)?, cancel)
    }
    fn connect_with(state: State, http: Http, cancel: &AtomicBool) -> anyhow::Result<Self> {
        check_cancel(cancel)?;
        let lock = private_lock(&state, "auth.lock")?;
        FileExt::try_lock_shared(&lock).context("iCloud 授权正在进行")?;
        let _op = wait_for_operation(&state, Duration::from_secs(45), || check_cancel(cancel))?;
        let mut session = credentials::load(&state)?;
        auth::validate(&http, &mut session, false)?;
        check_cancel(cancel)?;
        let mut backend = Self {
            state,
            http,
            binding: session.binding.clone(),
            session,
            initial_root: vec![],
            root_checked: Instant::now(),
            writable: false,
            created_times: Default::default(),
            _account_lock: lock,
        };
        backend.initial_root = initial_root(
            || backend.children("/", &mut || check_cancel(cancel)),
            |delay| {
                let start = Instant::now();
                while let Some(left) = delay.checked_sub(start.elapsed()) {
                    check_cancel(cancel)?;
                    thread::sleep(left.min(Duration::from_millis(50)));
                }
                Ok(())
            },
        )?;
        backend.root_checked = Instant::now();
        check_cancel(cancel)?;
        credentials::save(&backend.state, &backend.session)?;
        Ok(backend)
    }
    fn children(
        &self,
        path: &str,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Vec<MetadataEntry>> {
        drive::list(&self.http, &self.session, path, check)?
            .into_iter()
            .map(|m| {
                if m.is_dir && m.created_unix.is_none() {
                    let snapshot = Snapshot::decode(&m.remote_id, &self.binding)?;
                    self.with_created_time(m, &snapshot.id)
                } else {
                    Ok(m)
                }
            })
            .collect()
    }
}
impl Provider for ICloudDrive {
    fn download_mount_snapshot(
        &self,
        entry: &MetadataEntry,
        destination: &mut File,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<u64>> {
        let snapshot = Snapshot::decode(&entry.remote_id, &self.binding)?;
        ensure!(
            !snapshot.directory
                && !entry.is_dir
                && snapshot.path == entry.path
                && snapshot.version == entry.etag
                && snapshot.size == entry.size,
            "挂载文件版本无效"
        );
        let done = self.download_snapshot_bytes(&snapshot, destination, progress)?;
        ensure!(
            done == snapshot.size && self.get_metadata(&entry.remote_id)?.is_some(),
            "下载期间文件变化，未发布下载"
        );
        Ok(Some(done))
    }
    fn initial_directory_listing(&self) -> Option<(Instant, Vec<MetadataEntry>)> {
        Some((self.root_checked, self.initial_root.clone()))
    }
    fn browse_parent_metadata(&self) -> bool {
        true
    }
    fn storage_usage(
        &self,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<crate::provider::StorageUsage>> {
        quota::read(self, check)
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            upload: self.writable,
            mkdir: self.writable,
            rename: self.writable,
            delete: self.writable,
            conditional_upload: false,
        }
    }
    fn manual_upload_supported(&self) -> bool {
        self.writable
    }
    fn manual_upload(
        &self,
        path: &str,
        source: &Path,
        id: Option<&str>,
        version: Option<&str>,
        progress: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        self.put_manual(path, source, id, version, progress)
    }
    fn list_directory(&self, path: &str) -> anyhow::Result<Vec<MetadataEntry>> {
        self.list_directory_checked(path, &mut || Ok(()))
    }
    fn list_directory_checked(
        &self,
        path: &str,
        check: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<Vec<MetadataEntry>> {
        self.children(path, check)
    }
    fn rename_snapshot(
        &self,
        path: &str,
        to: &str,
        id: &str,
        version: &str,
        directory: bool,
    ) -> anyhow::Result<MetadataEntry> {
        let observed = Snapshot::decode(id, &self.binding)?;
        ensure!(
            observed.path == path && observed.version == version && observed.directory == directory,
            "源文件版本记录不匹配"
        );
        self.rename_manual(id, to)
    }
    fn upload_controlled(
        &self,
        _: &str,
        _: &Path,
        _: Option<&str>,
        _: Option<&str>,
        _: Progress,
    ) -> anyhow::Result<MetadataEntry> {
        bail!("iCloud 不支持原子条件写入")
    }
}

impl CloudBackend for ICloudDrive {
    fn is_conflict_error(&self, _: &anyhow::Error) -> bool {
        false
    }
    fn list_all(&self) -> anyhow::Result<Vec<MetadataEntry>> {
        let mut out = Vec::new();
        let mut queue = VecDeque::from(["/".to_owned()]);
        let mut seen = HashSet::new();
        while let Some(path) = queue.pop_front() {
            ensure!(
                seen.insert(path.clone()) && seen.len() <= 10000,
                "目录遍历超出预算"
            );
            for entry in self.list_directory(&path)? {
                if entry.is_dir {
                    queue.push_back(entry.path.clone());
                }
                out.push(entry);
                ensure!(out.len() <= 100000, "文件索引超出预算，未发布不完整结果");
            }
        }
        Ok(out)
    }
    fn list_delta(&self, _: Option<&str>) -> anyhow::Result<DeltaResult> {
        bail!("iCloud 适配器未提供可靠增量流，请重新读取完整索引")
    }
    fn get_metadata_by_path(&self, path: &str) -> anyhow::Result<Option<MetadataEntry>> {
        self.metadata(path)
    }
    fn get_metadata(&self, id: &str) -> anyhow::Result<Option<MetadataEntry>> {
        let snapshot = Snapshot::decode(id, &self.binding)?;
        let current = self.get_metadata_by_path(&snapshot.path)?;
        ensure!(
            current.as_ref().is_none_or(|m| m.remote_id == id),
            "远端文件已替换或更新，请刷新"
        );
        Ok(current)
    }
    fn download_to(
        &self,
        id: &str,
        writer: &mut dyn Write,
        progress: &mut dyn FnMut(u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<u64> {
        let snapshot = Snapshot::decode(id, &self.binding)?;
        ensure!(
            !snapshot.directory && self.get_metadata(id)?.is_some(),
            "文件已不存在或是目录"
        );
        let done = self.download_snapshot_bytes(&snapshot, writer, progress)?;
        ensure!(
            done == snapshot.size && self.get_metadata(id)?.is_some(),
            "下载期间文件变化，未发布下载"
        );
        Ok(done)
    }
    fn download(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        let snapshot = Snapshot::decode(id, &self.binding)?;
        ensure!(snapshot.size <= 16 * 1024 * 1024, "大文件请使用流式下载");
        let mut bytes = Vec::new();
        self.download_to(id, &mut bytes, &mut |_| Ok(()))?;
        Ok(bytes)
    }
    fn upload(&self, _: &str, _: Vec<u8>) -> anyhow::Result<MetadataEntry> {
        bail!("iCloud 不提供原子条件上传")
    }
    fn upload_with_etag(
        &self,
        _: &str,
        _: Vec<u8>,
        _: Option<&str>,
    ) -> anyhow::Result<MetadataEntry> {
        bail!("iCloud 不提供原子条件上传")
    }
    fn upload_file_with_version(
        &self,
        _: &str,
        _: &Path,
        _: Option<&str>,
        _: Option<&str>,
        _: &mut dyn FnMut(u64, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<MetadataEntry> {
        bail!("iCloud 不提供原子条件上传")
    }
    fn create_folder(&self, path: &str) -> anyhow::Result<MetadataEntry> {
        self.mkdir_manual(path)
    }
    fn rename(&self, id: &str, path: &str) -> anyhow::Result<MetadataEntry> {
        self.rename_manual(id, path)
    }
    fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.delete_manual(id)
    }
}

#[cfg(test)]
mod tests;
