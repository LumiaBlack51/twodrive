# TwoDrive Development 0.3.4 — Windows x64

核对 Release 的 SHA256SUMS，解压完整目录后运行 `twodrive_dav.exe`。不要只复制一个 EXE；引擎、DLL 和 `data` 都必须保留。可以使用同目录 `install-desktop-windows.ps1` 安装到当前用户；自启动默认关闭。Development 不采用稳定客户端的登录状态。

连接页支持 WebDAV/NAS、已有或新邀请的 PC/NAS 共享、Google Drive 与 OneDrive。Google 登录需要用户自己的桌面应用凭据 JSON；本包不含账号令牌、用户 client secret 或设备身份。保存后点击“登录并使用”打开系统浏览器授权；“切换使用”选择其他连接，“当前使用”标明活动连接。PC/NAS 共享需对方运行 TDLink Server，并通过可信渠道传递短时单次邀请；发现设备不等于已授权。

iCloud Drive 的登录、双重认证和云端文件操作由 TwoDrive 原生客户端完成。旧会话过期时，请在连接表单重新授权。Windows 文件夹挂载仍通过 WinFsp 使用 `rclone.exe`，请保留组件、文档和校验清单。手动写入没有原子覆盖保证，自动备份关闭。参见 `docs/icloud-drive.md`。

分享此电脑：单独打开 TDLink Server，选择目录，点击“启动共享 → 导出连接文件”。另一台电脑在“连接 → 添加连接 → 从 TwoDrive 连接文件添加”中选择该文件，点“保存并连接”。默认只读，邀请十分钟单次有效；配对后可直接重连。关闭 TDLink Server 会停止共享；下次打开应用需重新点击启动。修改目录或读写权限后需重新导出。服务端可撤销已授权设备。更多范围见 `docs/desktop-sharing-validation.md`。

本版 Windows 支持文件浏览、读写传输、目录备份与托盘；Linux FUSE 功能不等于 Windows 挂载驱动支持。当前验证说明见 Release/verification.json；云端读写、组织盘、桌面缩放/多屏和网络打洞的范围分别说明。未来网盘适配须遵循 `docs/provider-integration-spec.md`；源码链接可通过同版本 GitHub 源码归档阅读。

English: Verify SHA256SUMS, extract every file, and run `twodrive_dav.exe`. The included installer is optional and operates on the current user. Keep the engine, DLLs and data directory together. Credentials are user-supplied; system mounts use WinFsp. Files on demand is available for eligible OneDrive connections. The `docs/` directory includes the future-provider/login/upload design specification and setup guides.

Start **TDLink Server** to share a local folder. The portable command is `twodrive_dav.exe --tdlink-server`. Import the invitation under Connections on the receiving computer.
