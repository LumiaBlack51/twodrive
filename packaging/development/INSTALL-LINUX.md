# TwoDrive Development 0.3.4 — Linux x64

先核对 Release 的 SHA256SUMS，解压完整目录，在 `bundle` 内执行：

```bash
python3 install-dav-desktop.py --bundle . --engine-dir . --gnome-anchor ./gnome-tray-anchor
~/.local/bin/twodrive-dav
```

要求 GTK 3、会话 D-Bus 与托盘宿主；挂载需 FUSE 3。安装到当前用户，不替换稳定 OneDrive 服务，不自动启用自启动。更新前先完成活动写入并退出 dev 客户端。

Linux 挂载统一使用 TwoDrive FUSE。iCloud 和百度采用按目录加载的手动编辑方式，只读配对保持只读。升级时如提示旧挂载缓存仍有待上传或无法识别的数据，请保留缓存，先在原版中确认和恢复编辑内容。iCloud 使用内置协议客户端，首次连接会尝试导入旧版有效会话。授权已过期时请重新登录。

GNOME/Zorin 的 TwoDrive 专用组件提供托盘定位。新组件首次安装可能需下一次登录桌面才加载；不要为了更新强制退出正在进行的工作。启动器在有 DISPLAY 时使用 X11（Wayland 桌面上为 XWayland），使托盘小窗口不进入 Dock/任务栏及窗口切换器。显式 GDK_BACKEND 优先；原生 GTK 3 Wayland 无法应用隐藏任务栏提示，因此显式使用该后端或无 XWayland 时不保证隐藏 Dock 图标。其他 Wayland compositor 尚未验收。

连接页添加 WebDAV/NAS、PC/NAS（分享端运行 TDLink Server）、Google Drive、OneDrive、iCloud Drive 或百度网盘。Google 需用户自备桌面应用凭据 JSON；本包不含任何账号/令牌/用户 client secret。首次 Microsoft/Google 连接打开系统浏览器授权。普通 NAS 可使用它的 WebDAV 服务。详细规范/使用说明在 `docs/`，其中源码链接与历史验证链接请通过 GitHub 同版本源码阅读。

iCloud Drive 连接后默认可编辑：在现有连接表单内完成 Apple 账号、密码和双重认证，再保存并连接，日常登录不需要终端。可选诊断命令为 `twodrive-provider-login --state <该连接的私有登录目录>`。无需设置本机编辑密码，重启后继续恢复已授权的编辑权限。iCloud/百度的手动编辑不具备服务端原子版本覆盖，不因此开放自动备份。Linux 桌面和真实 iCloud 的运行结果需单独验收，参见 `docs/icloud-drive.md`。

分享此电脑：单独打开 TDLink Server，选择目录，点击“启动共享 → 导出连接文件”。另一台电脑在“连接 → 添加连接 → 从 TwoDrive 连接文件添加”中导入并“保存并连接”。默认只读，邀请十分钟单次有效；配对成功后无需重新导入。关闭服务端时确认停止共享，正在传输的文件可能需要重试；重启应用后需再次点击启动。修改目录或读写权限后需重新导出，服务端可撤销设备。验证范围见 `docs/desktop-sharing-validation.md`。

English: Verify SHA256SUMS and keep the whole bundle. Run the command above from `bundle` to install for this user. GNOME's new positioning component may load only on the next desktop login. The launcher prefers X11/XWayland when DISPLAY is available so the tray panel can stay out of the taskbar. Explicit GDK_BACKEND is preserved; GTK 3 native Wayland cannot apply taskbar-hiding hints. Autostart remains unchanged. Credentials are supplied by the user, never bundled. Consult `docs/` and the matching source archive for the provider/auth/upload contract and validation boundaries.

On Linux with nautilus-python installed, the Files context menu offers **Always keep on this device**, **Cancel always keep**, and **Release space** on connected OneDrive, Google Drive, WebDAV and writable peer mounts. The indexed TwoDrive FUSE mounts for iCloud, Baidu and read-only peers do not offer these persistent cache controls. The built-in iCloud client imports valid legacy sessions. Sign in again if the session has expired. Preserve and resolve pending legacy VFS edits before switching. Reopen Files in a new session to load a newly installed extension.
