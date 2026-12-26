//! Windows WinFsp and Linux read-only peer mounts over the Provider bridge.
use super::*;
use std::path::Component;
#[cfg(windows)]
use std::path::Prefix;
use twodrive_dev::{rclone_drive, readonly_mount::Bridge, state::random_secret};

fn lifecycle(stage: &str) {
    if std::env::var_os("TWODRIVE_MOUNT_TRACE").is_some() {
        eprintln!("mount-lifecycle pid={} {stage}", std::process::id());
    }
}

#[cfg(windows)]
pub(super) fn installed() -> bool {
    ["ProgramFiles(x86)", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .any(|root| {
            PathBuf::from(root)
                .join("WinFsp/bin/winfsp-x64.dll")
                .is_file()
        })
}
#[cfg(windows)]
pub(super) fn support() -> Value {
    json!({"supported":true,"platform":"windows","driver_installed":installed(),"readonly":false,"editable":true,
        "help":"连接后即可编辑，具体操作取决于网盘授权。保存先进入本机缓存，请等待上传完成再卸载。",
        "driver_url":"https://winfsp.dev/rel/"})
}
#[cfg(target_os = "linux")]
pub(super) fn installed() -> bool {
    Path::new("/dev/fuse").exists()
        && std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|p| p.join("fusermount3").is_file())
        })
}
#[cfg(target_os = "linux")]
pub(super) fn support() -> Value {
    json!({"supported":true,"platform":"linux","driver_installed":installed(),"readonly":false,
        "help":"Linux 挂载使用 FUSE 和 fusermount3；连接后即可编辑，具体操作取决于网盘授权。"})
}
fn missing_driver() -> &'static str {
    if cfg!(windows) {
        "请先安装 WinFsp，再重试挂载（https://winfsp.dev/rel/）"
    } else {
        "Linux 挂载需要可用的 /dev/fuse 和 fusermount3，请检查 fuse3 安装与访问权限"
    }
}
pub(super) fn require_owner(profile: &Profile, args: &Value) -> anyhow::Result<()> {
    ensure!(
        args["profile"].as_str() == Some(&profile.id)
            && args["revision"].as_str() == Some(&profile.revision),
        "挂载所属连接或配置已改变，请刷新后重试"
    );
    Ok(())
}
fn validate_target(path: &Path, private: &Path, protected: &[PathBuf]) -> anyhow::Result<()> {
    #[cfg(windows)]
    ensure!(
        path.is_absolute()
            && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            && path
                .components()
                .skip(1)
                .all(|p| matches!(p, Component::RootDir | Component::Normal(_))),
        "挂载目录必须是本机磁盘上的绝对路径"
    );
    #[cfg(windows)]
    ensure!(
        !path.exists() && fs::symlink_metadata(path).is_err(),
        "挂载目录必须是尚不存在的子文件夹，请更换目录"
    );
    #[cfg(target_os = "linux")]
    {
        ensure!(
            path.is_absolute()
                && path.file_name().is_some()
                && path
                    .components()
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
            "挂载目录必须是规范的 Linux 绝对路径"
        );
        ensure!(!is_mount(path)?, "目录已被其他进程挂载");
        if let Ok(meta) = fs::symlink_metadata(path) {
            ensure!(
                meta.is_dir() && !meta.is_symlink() && fs::read_dir(path)?.next().is_none(),
                "Linux 挂载目录必须为空，且不能是链接或文件"
            );
        }
    }
    // Canonicalize the deepest existing ancestor before creating anything.
    let parent = path.parent().context("挂载目录缺少父目录")?;
    let mut ancestor = parent;
    while !ancestor.exists() {
        ancestor = ancestor.parent().context("挂载目录缺少磁盘")?;
    }
    let real = ancestor.canonicalize()?;
    let proposed = real
        .join(parent.strip_prefix(ancestor)?)
        .join(path.file_name().context("invalid mount folder")?);
    for sensitive in std::iter::once(private).chain(protected.iter().map(PathBuf::as_path)) {
        let sensitive = sensitive.canonicalize()?;
        ensure!(
            !proposed.starts_with(&sensitive) && !sensitive.starts_with(&proposed),
            "挂载目录不能覆盖账号、配置或缓存目录"
        );
    }
    fs::create_dir_all(parent)?;
    Ok(())
}
pub(super) fn start(app: &App, p: &Profile, cancel: &AtomicBool) -> anyhow::Result<Process> {
    #[cfg(target_os = "linux")]
    require_linux_bridge_profile(p)?;
    ensure!(installed(), "{}", missing_driver());
    rclone_drive::binary()?;
    validate_target(
        &p.mount_path,
        &app.state.dir,
        &providers::protected_paths(p)?,
    )?;
    ensure!(
        app.cache(p, false)?["legacy_pending"].as_u64().unwrap_or(0) == 0,
        "旧挂载缓存仍有待处理数据，请先恢复原挂载"
    );
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--state")
        .arg(&app.state.dir)
        .arg("--peer-bin")
        .arg(&app.args.peer_bin)
        .arg("--launcher")
        .arg(&app.args.launcher)
        .arg("--mount-worker")
        .arg(&p.id);
    let mut process = spawn_with_input(command, true)?;
    drain_errors(&mut process, app.network.clone());
    let stdout = process.0.stdout.take().context("missing mount response")?;
    let (send, receive) = mpsc::sync_channel(1);
    thread::spawn(move || {
        use std::io::Read;
        let mut line = String::new();
        let _ = BufReader::new(stdout).take(4096).read_line(&mut line);
        let _ = send.send(line);
    });
    let started = Instant::now();
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "挂载已取消");
        ensure!(
            process.0.try_wait()?.is_none(),
            "挂载启动失败，请检查系统挂载组件、空目录和网络状态"
        );
        if let Ok(line) = receive.recv_timeout(Duration::from_millis(50)) {
            let reply: Value = serde_json::from_str(&line).context("挂载组件启动失败")?;
            ensure!(
                reply["ready"] == true
                    && reply["profile"] == p.id
                    && reply["revision"] == p.revision,
                "挂载身份检查失败"
            );
            return Ok(process);
        }
        ensure!(
            started.elapsed() < providers::mount_startup_timeout(p),
            "挂载超时，已回收本次挂载组件"
        );
    }
}
pub(super) fn stop(process: &mut Process) -> anyhow::Result<()> {
    lifecycle("parent-stop-request");
    if process.0.try_wait()?.is_some() {
        return Ok(());
    }
    let input = process.0.stdin.as_mut().context("missing mount control")?;
    input.write_all(b"unmount\n")?;
    input.flush()?;
    let start = Instant::now();
    while process.0.try_wait()?.is_none() {
        ensure!(
            start.elapsed() < Duration::from_secs(12),
            "挂载尚未卸载，请关闭正在打开的文件后重试"
        );
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
struct Control {
    client: reqwest::blocking::Client,
    url: String,
    username: String,
    password: String,
}
impl Control {
    fn call(&self, endpoint: &str, args: Value) -> anyhow::Result<Value> {
        let response = self
            .client
            .post(format!("{}{endpoint}", self.url))
            .timeout(Duration::from_secs(if endpoint == "mount/mount" {
                55
            } else {
                6
            }))
            .basic_auth(&self.username, Some(&self.password))
            .json(&args)
            .send()
            .map_err(|_| anyhow::anyhow!("本机挂载组件暂不可用"))?;
        ensure!(
            response.status().is_success(),
            "本机挂载操作失败，请检查目录或系统挂载组件"
        );
        // Never return arbitrary component errors/logs to public IPC.
        use std::io::Read;
        let mut bytes = Vec::new();
        response.take(65537).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 65536, "mount reply exceeds limit");
        serde_json::from_slice(&bytes).context("invalid local mount response")
    }
}
fn start_component(
    exe: &Path,
    bridge_address: std::net::SocketAddr,
    bridge_token: &str,
    cache_path: &Path,
) -> anyhow::Result<(Process, Control)> {
    let reservation = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = reservation.local_addr()?;
    let control = Control {
        client: reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()?,
        url: format!("http://{address}/"),
        username: random_secret(),
        password: random_secret(),
    };
    let mut command = Command::new(exe);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("RCLONE_")
        {
            command.env_remove(key);
        }
    }
    // Cloud credentials stay exclusively in the Provider. Both authenticated
    // local endpoints use random process-private environment credentials.
    command
        .args([
            "rcd",
            if cfg!(windows) {
                "--config=NUL"
            } else {
                "--config=/dev/null"
            },
            "--ask-password=false",
            "--log-level=ERROR",
            "--stats=0",
            "--retries=1",
            "--low-level-retries=1",
            "--timeout=330s",
            "--contimeout=5s",
        ])
        .env("RCLONE_CACHE_DIR", cache_path)
        .env("RCLONE_RC_ADDR", address.to_string())
        .env("RCLONE_RC_USER", &control.username)
        .env("RCLONE_RC_PASS", &control.password)
        .env("RCLONE_CONFIG_TWODRIVE_TYPE", "webdav")
        .env(
            "RCLONE_CONFIG_TWODRIVE_URL",
            format!("http://{bridge_address}/"),
        )
        .env("RCLONE_CONFIG_TWODRIVE_BEARER_TOKEN", bridge_token)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost");
    drop(reservation);
    let mut component = spawn(command)?;
    // Neither stdout nor stderr is a public channel. Draining prevents pipe
    // backpressure; content (including paths) is deliberately discarded.
    for stream in [
        component
            .0
            .stdout
            .take()
            .map(|v| Box::new(v) as Box<dyn std::io::Read + Send>),
        component
            .0
            .stderr
            .take()
            .map(|v| Box::new(v) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        thread::spawn(move || {
            let _ = std::io::copy(&mut { stream }, &mut std::io::sink());
        });
    }
    let start = Instant::now();
    loop {
        ensure!(component.0.try_wait()?.is_none(), "挂载组件已退出");
        if let Ok(reply) = control.call("core/pid", json!({})) {
            ensure!(
                reply["pid"].as_u64() == Some(component.0.id() as u64),
                "挂载组件身份不匹配"
            );
            break;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(15),
            "挂载组件启动超时"
        );
        thread::sleep(Duration::from_millis(50));
    }
    Ok((component, control))
}

#[cfg(target_os = "linux")]
fn require_linux_bridge_profile(p: &Profile) -> anyhow::Result<()> {
    ensure!(
        providers::uses_readonly_bridge(p),
        "Linux 挂载桥只支持只读设备连接"
    );
    Ok(())
}

const MOUNT_POLL: Duration = Duration::from_millis(200);

fn unmount_ready(
    receive: &mpsc::Receiver<()>,
    requested: &mut bool,
    writable: bool,
    cache: &Path,
    recovery: &Path,
) -> anyhow::Result<bool> {
    if !*requested {
        match receive.recv_timeout(MOUNT_POLL) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => *requested = true,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(false),
        }
    }
    if writable
        && (dirty_cache(cache)? > 0
            || twodrive_dev::mount_write::recovery_status(recovery)?["editor_pending"]
                .as_u64()
                .unwrap_or(0)
                > 0)
    {
        // EOF makes recv_timeout return immediately forever. Once a stop
        // is latched, always pace write checks independently of the pipe.
        thread::sleep(MOUNT_POLL);
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn worker(app: &App, p: &Profile) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    require_linux_bridge_profile(p)?;
    lifecycle("worker-start");
    #[cfg(target_os = "linux")]
    install_worker_termination_handler()?;
    ensure!(installed(), "{}", missing_driver());
    validate_target(
        &p.mount_path,
        &app.state.dir,
        &providers::protected_paths(p)?,
    )?;
    let session = app.state.read(&format!("session-{}.json", p.id))?;
    let (backend, binding) =
        providers::restore_session(p, &session, &app.state.dir.join("paused"))?;
    let cache = State::new(app.mount_state(p).join(if cfg!(windows) {
        "windows-readonly"
    } else {
        "linux-readonly"
    }))?;
    let _lock = cache.run_lock()?;
    let writable = backend.manual_upload_supported();
    #[cfg(target_os = "linux")]
    ensure!(!writable, "Linux 挂载桥不能获得写入权限");
    let persistent = State::new(account_cache(app, p, &binding).join("vfs"))?;
    let recovery = account_cache(app, p, &binding).join("write-recovery");
    if writable && dirty_cache(&persistent.dir)? == 0 {
        twodrive_dev::mount_write::reset_clean_observations(&recovery)?;
    }
    #[cfg(target_os = "linux")]
    let _target = LinuxTarget::prepare(&p.mount_path)?;
    #[cfg(target_os = "linux")]
    let bridge = Bridge::start(backend, &cache.dir)?;
    #[cfg(windows)]
    let bridge = if matches!(p.kind.as_str(), "icloud" | "baidu") {
        Bridge::start_indexed(
            backend,
            &cache.dir,
            writable.then_some(recovery.as_path()),
            p.kind == "icloud",
        )?
    } else if writable {
        Bridge::start_writable(backend, &cache.dir, &recovery)?
    } else {
        Bridge::start(backend, &cache.dir)?
    };
    let (mut component, control) = start_component(
        &rclone_drive::binary()?,
        bridge.address,
        &bridge.token,
        &persistent.dir,
    )?;
    // Linux navigation should not discard a just-loaded read-only directory
    // after a brief visit elsewhere. Edits retain the short coherence window.
    let directory_cache_time = if cfg!(target_os = "linux") && !writable {
        "30s"
    } else {
        "5s"
    };
    let options = json!({"fs":"TWODRIVE:","mountPoint":p.mount_path,"mountOpt":{"VolName":"TwoDrive"},"vfsOpt":{"ReadOnly":!writable,"CacheMode":if writable{3}else{0},"WriteBack":"0s","DirCacheTime":directory_cache_time,"CacheMaxAge":"24h","CachePollInterval":"5s"}});
    #[cfg(target_os = "linux")]
    let options = {
        ensure!(
            !WORKER_TERMINATING.load(Ordering::Relaxed),
            "挂载所属引擎已退出"
        );
        let mut options = options;
        options["mountOpt"]["DeviceName"] = json!(_target.device);
        options
    };
    control.call("mount/mount", options)?;
    println!(
        "{}",
        json!({"ready":true,"profile":p.id,"revision":p.revision})
    );
    std::io::stdout().flush()?;
    lifecycle("worker-ready");
    let receive = unmount_requests();
    let mut unmount_requested = false;
    let mut sample = Instant::now() - Duration::from_secs(2);
    let mut last_write_status = (0, false);
    loop {
        #[cfg(target_os = "linux")]
        if WORKER_TERMINATING.load(Ordering::Relaxed) {
            unmount_requested = true;
        }
        ensure!(component.0.try_wait()?.is_none(), "挂载组件已退出");
        if writable && sample.elapsed() >= Duration::from_secs(1) {
            // vfs/stats walks and locks the entire directory tree. A slow
            // directory can then stall unrelated browsing and the status UI.
            let (pending, error, status_error) =
                sampled_write_status(last_write_status, control.call("vfs/queue", json!({})));
            last_write_status = (pending, error);
            persistent.save(
                "status.json",
                &json!({"pending":pending,"error":error,"status_error":status_error}),
            )?;
            sample = Instant::now();
        }
        if unmount_ready(
            &receive,
            &mut unmount_requested,
            writable,
            &persistent.dir,
            &recovery,
        )? {
            lifecycle("worker-unmount-rpc");
            let mut unmounted = control
                .call("mount/unmount", json!({"mountPoint":p.mount_path}))
                .is_ok();
            // A lost reply may follow an accepted unmount. Only this private,
            // PID-verified component owns its mount table; never detach an
            // arbitrary filesystem or treat an unknown component as success.
            if !unmounted {
                let empty = control
                    .call("mount/listmounts", json!({}))
                    .ok()
                    .is_some_and(|reply| {
                        reply["mountPoints"].as_array().is_some_and(Vec::is_empty)
                    });
                #[cfg(target_os = "linux")]
                let detached = !is_mount(&p.mount_path)?;
                #[cfg(windows)]
                let detached = !p.mount_path.exists();
                unmounted = empty && detached;
            }
            if unmounted {
                persistent.save("status.json", &json!({"pending":0,"error":false}))?;
                lifecycle("worker-unmount-ack");
                let _ = control.call("core/quit", json!({}));
                lifecycle("worker-component-quit-ack");
                break;
            }
            lifecycle("worker-unmount-retry");
            // Keep the request latched. An early Linux unmount can fail while
            // the FUSE mount is settling; waiting for another stdin command
            // would strand the parent until its stop budget expires.
            thread::sleep(MOUNT_POLL);
        }
    }
    drop(component);
    lifecycle("worker-component-dropped");
    drop(bridge);
    lifecycle("worker-bridge-dropped");
    Ok(())
}

fn unmount_requests() -> mpsc::Receiver<()> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            lifecycle("worker-input-line");
            if line.is_ok_and(|line| line == "unmount") && send.send(()).is_err() {
                return;
            }
        }
        let _ = send.send(()); // Parent pipe closed.
    });
    receive
}

#[cfg(target_os = "linux")]
static WORKER_TERMINATING: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
extern "C" fn request_worker_termination(_: libc::c_int) {
    WORKER_TERMINATING.store(true, Ordering::Relaxed);
}
#[cfg(target_os = "linux")]
fn install_worker_termination_handler() -> anyhow::Result<()> {
    // PR_SET_PDEATHSIG must request orderly unmount, not bypass Rust cleanup.
    ensure!(
        unsafe {
            libc::signal(
                libc::SIGTERM,
                request_worker_termination as *const () as libc::sighandler_t,
            )
        } != libc::SIG_ERR,
        "无法安装挂载退出处理"
    );
    Ok(())
}
#[cfg(target_os = "linux")]
struct LinuxTarget {
    path: PathBuf,
    created: bool,
    device: String,
}
#[cfg(target_os = "linux")]
impl LinuxTarget {
    fn prepare(path: &Path) -> anyhow::Result<Self> {
        let created = !path.exists();
        if created {
            fs::create_dir(path)?;
        }
        Ok(Self {
            path: path.into(),
            created,
            device: format!("twodrive-ro-{}", random_secret()),
        })
    }
}
#[cfg(target_os = "linux")]
impl Drop for LinuxTarget {
    fn drop(&mut self) {
        // A dead FUSE can fail stat with ENOTCONN and still be kernel-mounted.
        // Only detach the exact filesystem bearing this worker's random source.
        if linux_mount_info(&self.path).is_ok_and(|entry| {
            entry.is_some_and(|(_, kind, source)| kind == "fuse.rclone" && source == self.device)
        }) {
            let _ = Command::new("fusermount3")
                .arg("-u")
                .arg("--")
                .arg(&self.path)
                .status();
        }
        // Never remove a pre-existing directory or detach an unknown mount.
        if self.created && is_mount(&self.path).is_ok_and(|mounted| !mounted) {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

fn account_cache(app: &App, p: &Profile, binding: &str) -> PathBuf {
    twodrive_dev::mount_write::account_cache(&app.mount_state(p), binding)
}
/// Inspect only our private metadata, including dirty files whose handles have
/// not closed yet. RC upload queues alone do not include those open editors.
pub(super) fn dirty_cache(root: &Path) -> anyhow::Result<u64> {
    let meta = root.join("vfsMeta");
    if !meta.try_exists()? {
        return Ok(0);
    }
    let mut stack = vec![meta];
    let mut pending = 0;
    let mut visited = 0;
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            visited += 1;
            ensure!(visited <= 100000, "本机写入缓存项目过多，请先处理缓存");
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                pending += 1;
            } else if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                if entry.metadata()?.len() > 65536 {
                    pending += 1;
                    continue;
                }
                let value: Option<Value> = fs::read(entry.path())
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
                if value.as_ref().is_none_or(|v| v["Dirty"] == true) {
                    pending += 1;
                }
            }
        }
    }
    Ok(pending)
}

fn sampled_write_status(previous: (u64, bool), reply: anyhow::Result<Value>) -> (u64, bool, bool) {
    let status = reply.and_then(|value| {
        let queue = value["queue"].as_array().context("missing upload queue")?;
        ensure!(queue.len() <= 100000, "upload queue exceeds budget");
        let mut error = false;
        for item in queue {
            let tries = item["tries"].as_u64().context("invalid upload attempts")?;
            let uploading = item["uploading"]
                .as_bool()
                .context("invalid upload state")?;
            error |= tries > 1 || tries > 0 && !uploading;
        }
        Ok((queue.len() as u64, error))
    });
    match status {
        Ok((pending, error)) => (pending, error, false),
        // Preserve a known write problem, but never invent one from a failed
        // status read. Dirty caches and recovery files are checked separately.
        Err(_) => (previous.0, previous.1, true),
    }
}
#[cfg(target_os = "linux")]
fn pending_vfs_writes(mount: &Path, account: &Path) -> anyhow::Result<u64> {
    Ok(dirty_cache(&account.join("vfs"))? + dirty_cache(&mount.join("linux-readonly/vfs"))?)
}

pub(super) fn cache_status(app: &App, p: &Profile) -> anyhow::Result<Value> {
    profile_cache_status(app, p, CacheRequest::Status)
}

pub(super) fn profile_cache_status(
    app: &App,
    p: &Profile,
    request: CacheRequest,
) -> anyhow::Result<Value> {
    // A profile edit invalidates the login revision, not its unsent bytes.
    // Inspect only the last binding for this profile, never use it to log in,
    // mount, clear files or attribute activity to a newly connected account.
    let session =
        if matches!(request, CacheRequest::Inspect) && !app.online(&p.id) && p.kind != "smb" {
            let name = format!("session-{}.json", p.id);
            if app.state.dir.join(&name).try_exists()? {
                let last: Value = app.state.read(&name)?;
                (last["kind"] == p.kind).then_some(last)
            } else {
                None
            }
        } else {
            app.saved_session(p)
        };
    let binding = session
        .as_ref()
        .and_then(|v| v["binding"].as_str())
        .unwrap_or_default();
    let root = account_cache(app, p, binding);
    let vfs = root.join("vfs");
    #[cfg(target_os = "linux")]
    let pending = pending_vfs_writes(&app.mount_state(p), &root)?;
    #[cfg(windows)]
    let pending = dirty_cache(&vfs)?;
    let report: Value = fs::read(vfs.join("status.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!({}));
    let recovery = twodrive_dev::mount_write::recovery_status(&root.join("write-recovery"))?;
    let mut directories = vec![
        app.mount_state(p)
            .join(twodrive_dev::mount_write::account_cache_directory()),
    ];
    if let Ok(d) = providers::descriptor(&p.kind)
        && let Some(key) = d["write_recovery_field"].as_str()
    {
        directories.push(PathBuf::from(p.option(key)).join("recovery"));
    }
    Ok(
        json!({"bytes":recovery["bytes"],"pending":pending + recovery["editor_pending"].as_u64().unwrap_or(0),"write_error":report["error"]==true,"status_error":report["status_error"]==true,
        "recovery_files":recovery["files"],"recovery_directories":directories,"released":0}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disconnected_unmount_waits_for_dirty_files_and_editor_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("vfs");
        let recovery = temp.path().join("recovery");
        fs::create_dir_all(cache.join("vfsMeta")).unwrap();
        fs::create_dir_all(recovery.join("editor-locks")).unwrap();
        let dirty = cache.join("vfsMeta/edited");
        let queue = recovery.join("editor-locks/queue.json");
        fs::write(&dirty, br#"{"Dirty":true}"#).unwrap();
        fs::write(
            &queue,
            br#"[{"id":"job1","path":"/.~lock.test#","size":4,"modified":1,
                "visible":false,"phase":"Pending","remote":null}]"#,
        )
        .unwrap();

        // EOF sends one last unmount and drops the only sender. Keep the
        // reproduction bounded to three passes through the worker's gate.
        let (sender, receive) = mpsc::channel();
        sender.send(()).unwrap();
        drop(sender);
        let mut requested = false;
        let mut check =
            || unmount_ready(&receive, &mut requested, true, &cache, &recovery).unwrap();
        let start = Instant::now();
        assert!(!check());
        fs::write(&dirty, br#"{"Dirty":false}"#).unwrap();
        assert!(!check());
        fs::write(&queue, b"[]").unwrap();
        assert!(check());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= MOUNT_POLL * 2,
            "three metadata scans in {elapsed:?}"
        );
    }

    #[test]
    fn unmount_requires_a_request_and_keeps_it_after_the_channel_disconnects() {
        let temp = tempfile::tempdir().unwrap();
        let (sender, receive) = mpsc::channel();
        let mut requested = false;
        let mut check =
            || unmount_ready(&receive, &mut requested, false, temp.path(), temp.path()).unwrap();
        assert!(!check());
        sender.send(()).unwrap();
        assert!(check());
        drop(sender);
        assert!(check(), "a failed RPC must not require a second request");
    }

    #[test]
    fn upload_status_distinguishes_normal_work_failed_upload_and_unavailable_probe() {
        assert_eq!(
            sampled_write_status((0, false), Ok(json!({"queue":[]}))),
            (0, false, false)
        );
        for (tries, uploading, failed) in [
            (0, false, false),
            (1, true, false),
            (1, false, true),
            (2, true, true),
        ] {
            assert_eq!(
                sampled_write_status(
                    (0, false),
                    Ok(json!({"queue":[{"tries":tries,"uploading":uploading}]}))
                ),
                (1, failed, false)
            );
        }
        assert_eq!(
            sampled_write_status((0, false), Err(anyhow::anyhow!("timeout"))),
            (0, false, true)
        );
        assert_eq!(
            sampled_write_status((2, true), Err(anyhow::anyhow!("timeout"))),
            (2, true, true)
        );
        assert_eq!(
            sampled_write_status((0, false), Ok(json!({"queue":[{}]}))),
            (0, false, true)
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn linux_mount_target_preserves_existing_data_and_owned_empty_directory() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        fs::create_dir(&private).unwrap();
        let saved = root.path().join("keep.txt");
        fs::write(&saved, b"user bytes").unwrap();
        assert!(validate_target(&saved, &private, &[]).is_err());
        assert_eq!(fs::read(&saved).unwrap(), b"user bytes");
        assert!(validate_target(&private.join("nested/mount"), &private, &[]).is_err());
        assert!(!private.join("nested").exists());
        assert!(validate_target(&root.path().join("../escape"), &private, &[]).is_err());
        let linked = root.path().join("linked");
        symlink(&private, &linked).unwrap();
        assert!(validate_target(&linked, &private, &[]).is_err());
        assert!(validate_target(&linked.join("nested/view"), &private, &[]).is_err());
        let occupied = root.path().join("occupied");
        fs::create_dir(&occupied).unwrap();
        fs::write(occupied.join("keep"), b"keep").unwrap();
        assert!(validate_target(&occupied, &private, &[]).is_err());
        let empty = root.path().join("existing-empty");
        fs::create_dir(&empty).unwrap();
        validate_target(&empty, &private, &[]).unwrap();
        drop(LinuxTarget::prepare(&empty).unwrap());
        assert!(empty.is_dir());
        let created = root.path().join("new-view");
        validate_target(&created, &private, &[]).unwrap();
        drop(LinuxTarget::prepare(&created).unwrap());
        assert!(!created.exists());
    }
    #[test]
    #[cfg(windows)]
    fn support_help_describes_default_editable_mounts_without_local_unlock() {
        let metadata = support();
        assert_eq!(metadata["editable"], true);
        assert_eq!(metadata["readonly"], false);
        let help = metadata["help"].as_str().unwrap();
        assert!(help.contains("连接后即可编辑"));
        assert!(help.contains("网盘授权"));
        assert!(help.contains("请等待上传完成再卸载"));
        assert!(!help.contains("写入锁"));
        assert!(!help.contains("解锁"));
    }
    #[test]
    fn unmount_owner_is_bound_to_revision_without_requiring_a_live_backend() {
        let profile: Profile = serde_json::from_value(
            json!({"id":"owner","revision":"r1","kind":"dav","name":"Owner"}),
        )
        .unwrap();
        require_owner(&profile, &json!({"profile":"owner","revision":"r1"})).unwrap();
        assert!(require_owner(&profile, &json!({"profile":"other","revision":"r1"})).is_err());
        assert!(require_owner(&profile, &json!({"profile":"owner","revision":"old"})).is_err());
    }
    #[test]
    #[cfg(windows)]
    fn native_mount_target_never_covers_existing_or_private_data() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        fs::create_dir(&private).unwrap();
        let saved = root.path().join("keep.txt");
        fs::write(&saved, b"user data").unwrap();
        assert!(validate_target(&saved, &private, &[]).is_err());
        assert_eq!(fs::read(saved).unwrap(), b"user data");
        assert!(validate_target(&private.join("nested/mount"), &private, &[]).is_err());
        assert!(!private.join("nested").exists());
        assert!(validate_target(&root.path().join("..\\escape"), &private, &[]).is_err());
        let external = root.path().join("other-account");
        fs::create_dir(&external).unwrap();
        assert!(
            validate_target(
                &external.join("mount"),
                &private,
                std::slice::from_ref(&external)
            )
            .is_err()
        );
        let target = root.path().join("view/readonly");
        validate_target(&target, &private, &[]).unwrap();
        assert!(target.parent().unwrap().is_dir() && !target.exists());
    }
    #[test]
    #[cfg(windows)]
    fn owned_worker_receives_unmount_and_is_reaped() {
        let temp = tempfile::tempdir().unwrap();
        let received = temp.path().join("received");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "desktop::native_mount::tests::unmount_control_fixture",
            "--ignored",
        ]);
        command.env("TWODRIVE_TEST_UNMOUNT_RECEIPT", &received);
        let mut process = spawn_with_input(command, true).unwrap();
        stop(&mut process).unwrap();
        assert!(process.0.try_wait().unwrap().unwrap().success());
        assert_eq!(fs::read(received).unwrap(), b"unmount\n");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "child process for the owned mount control pipe test"]
    fn unmount_control_fixture() {
        let Some(received) = std::env::var_os("TWODRIVE_TEST_UNMOUNT_RECEIPT") else {
            return;
        };
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line, "unmount\n");
        fs::write(received, line).unwrap();
    }
    #[test]
    #[ignore = "requires the pinned official Rclone executable; no driver or cloud account"]
    fn official_local_control_authentication_and_readonly_options() {
        let exe = PathBuf::from(
            std::env::var_os("TWODRIVE_TEST_RCLONE").expect("TWODRIVE_TEST_RCLONE required"),
        );
        let (_component, control) = start_component(
            &exe,
            "127.0.0.1:1".parse().unwrap(),
            "synthetic-bridge-token",
            tempfile::tempdir().unwrap().path(),
        )
        .unwrap();
        assert_eq!(
            control
                .client
                .post(format!("{}core/pid", control.url))
                .json(&json!({}))
                .send()
                .unwrap()
                .status(),
            401
        );
        let mounts = control.call("mount/listmounts", json!({})).unwrap();
        assert!(mounts["mountPoints"].as_array().unwrap().is_empty());
        control.call("options/set",json!({"vfs":{"ReadOnly":true,"CacheMode":0,"DirCacheTime":"5s"},"mount":{"VolName":"TwoDrive"}})).unwrap();
        let options = control.call("options/get", json!({})).unwrap();
        assert_eq!(options["vfs"]["ReadOnly"], true);
        let _ = control.call("core/quit", json!({}));
    }
}

#[cfg(target_os = "linux")]
pub(super) fn ensure_native_migration(mount: &Path, binding: &str) -> anyhow::Result<()> {
    let account = twodrive_dev::mount_write::account_cache(mount, binding);
    ensure!(
        pending_vfs_writes(mount, &account)? == 0,
        "旧挂载缓存仍有未上传内容，请先用原版本完成同步；迁移未开始"
    );
    let recovery = twodrive_dev::mount_write::recovery_status(&account.join("write-recovery"))?;
    ensure!(
        recovery["files"].as_u64() == Some(0) && recovery["editor_pending"].as_u64() == Some(0),
        "旧挂载仍有编辑恢复内容，请先恢复；迁移未开始"
    );
    Ok(())
}
#[cfg(all(test, target_os = "linux"))]
mod migration_tests {
    use super::*;

    #[test]
    fn linux_bridge_only_accepts_supported_read_only_connections() {
        for kind in [
            "baidu", "icloud", "onedrive", "google", "dav", "smb", "peer",
        ] {
            for writable in [false, true] {
                let profile = Profile {
                    kind: kind.into(),
                    writable,
                    ..Default::default()
                };
                let expects_bridge = kind == "peer" && !writable;
                assert_eq!(providers::uses_readonly_bridge(&profile), expects_bridge);
            }
        }
    }

    #[test]
    fn linux_cloud_mounts_cannot_start_the_old_bridge_directly() {
        let root = tempfile::tempdir().unwrap();
        let state = State::new(root.path().join("state")).unwrap();
        let app = App {
            args: Args {
                tdlink_server: false,
                state: state.dir.clone(),
                peer_bin: PathBuf::new(),
                launcher: PathBuf::new(),
                mount_worker: None,
                backup_worker: None,
                native_local_fixture_root: None,
            },
            state,
            config: Config::default(),
            connected: None,
            backend: None,
            gateway: None,
            mounted: None,
            backup: None,
            network: Arc::default(),
            inactive: HashMap::new(),
            jobs: HashMap::new(),
            native_fixture: local_files::NativeFixture::default(),
            native_runtime: cfapi_runtime::Runtime::default(),
        };
        for kind in ["baidu", "icloud"] {
            let profile = Profile {
                kind: kind.into(),
                mount_path: root.path().join("must-not-create/mount"),
                ..Default::default()
            };
            for result in [
                start(&app, &profile, &AtomicBool::new(false)).map(drop),
                worker(&app, &profile),
            ] {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Linux 挂载桥只支持只读设备连接"
                );
            }
            assert!(!profile.mount_path.parent().unwrap().exists());
        }
    }

    #[test]
    fn migration_refuses_dirty_metadata_and_editor_recovery_without_removing_either() {
        let root = tempfile::tempdir().unwrap();
        let mount = root.path();
        let binding = "fixture-account";
        let account = twodrive_dev::mount_write::account_cache(mount, binding);
        fs::create_dir_all(account.join("vfs/vfsMeta/namespace")).unwrap();
        let dirty = account.join("vfs/vfsMeta/namespace/file");
        fs::write(&dirty, b"{\"Dirty\":true}").unwrap();
        assert!(ensure_native_migration(mount, binding).is_err());
        assert_eq!(fs::read(&dirty).unwrap(), b"{\"Dirty\":true}");
        fs::write(&dirty, b"{\"Dirty\":false}").unwrap();
        assert!(ensure_native_migration(mount, binding).is_ok());
        assert_eq!(fs::read(&dirty).unwrap(), b"{\"Dirty\":false}");
        let legacy = mount.join("linux-readonly/vfs/vfsMeta/namespace");
        fs::create_dir_all(&legacy).unwrap();
        let legacy_dirty = legacy.join("file");
        fs::write(&legacy_dirty, b"{\"Dirty\":true}").unwrap();
        assert!(ensure_native_migration(mount, binding).is_err());
        assert_eq!(fs::read(&legacy_dirty).unwrap(), b"{\"Dirty\":true}");
        fs::write(&legacy_dirty, b"{\"Dirty\":false}").unwrap();
        fs::create_dir_all(account.join("write-recovery")).unwrap();
        let edited = account.join("write-recovery/edit.content");
        fs::write(&edited, b"unsynchronized").unwrap();
        assert!(ensure_native_migration(mount, binding).is_err());
        assert_eq!(fs::read(edited).unwrap(), b"unsynchronized");
    }
}
