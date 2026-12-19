# RCRemote

RCRemote 用连接码远程控制 Windows 电脑或已开启共享的 Mac。Windows 桌面版可作主控、被控或中继，Linux 和 macOS 提供图形主控端，Linux X11 也支持经本机确认的只读共享。

RCRemote lets you control a Windows computer or a Mac that has enabled sharing using a connection code. The Windows desktop app can act as a controller, host, or relay. Graphical controllers are available for Linux and macOS. Linux X11 also supports view-only sharing with local consent.

## 亮点 / Highlights

- **开箱即用 / Ready to run** — Windows 被控端打开即可复制连接码。 Open the Windows host to copy a connection code.
- **连接灵活 / Flexible connections** — 同一局域网可加密直连，不同网络可走自建中继。 Connect securely over a LAN or use your own relay across networks.
- **画面随手调 / Adjustable viewing** — 在会话中切换全屏、单屏或全部屏幕，按需开启真彩，查看实时帧率和延迟。 Switch between fullscreen, individual displays, and all displays, enable true color, and check live frame rate and latency.
- **多设备独立窗口 / Separate session windows** — 每个连接打开独立窗口，首页保留设备列表。关闭会话窗口即断开。 Each connection opens its own window while the device list stays available. Close a session window to disconnect.
- **一端复制，另一端粘贴 / Shared clipboard** — 两端均升级后，可双向同步文本和截图。 Copy and paste text or screenshots between updated endpoints.
- **文件和声音 / Files and audio** — 拖入文件即可发送，从远端共享文件夹下载文件。Windows 主控端可播放远端声音。 Drop files into the session to upload and download from the host’s shared folder. The Windows controller can play remote audio.
- **可选 GitHub 登录 / Optional GitHub sign-in** — 从右上角登录，程序会复制验证码并打开 GitHub 授权页。连接码也可匿名使用。 Sign in from the top right. RCRemote copies the device code and opens GitHub for authorization. Connection codes also work without an account.
- **组织自部署 / Self-hosted organization access** — 从右上角菜单输入组织接入码，按组织要求完成授权。在首页「我的设备」查看在线设备，连接时自动选择可用的直连线路或组织中继。 Enter an organization code from the account menu and authorize access. Find online devices under My Devices and connect over an available direct route or a managed relay. [部署指南 / Deployment guide](RCRemote/bins/hub/README.md)

## 下载 / Download

[Windows x64 系统级安装包 / Machine-wide Setup](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe)

**Windows 安装与升级。** 只需下载 `rcr-windows-x64-machine-setup.exe`。如果仍在使用按用户安装的 v1.8.52 或更早版本，请先从托盘退出 RCRemote，再运行上方安装包并确认 Windows 管理员提示，无需先卸载。系统级安装后可继续使用应用内更新。`.sha256` 和 `.manifest` 分别用于校验和自动更新，不需要手动下载。

**Windows installation and updates.** Download only `rcr-windows-x64-machine-setup.exe`. For per-user installations of v1.8.52 or earlier, quit RCRemote from the tray and run the installer above with administrator approval. No prior uninstall is needed. Use in-app updates after migration. The `.sha256` and `.manifest` files are for verification and automatic updates.

桌面客户端 / Desktop clients: [Linux x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-client-linux-x64.tar.gz) · [macOS Apple Silicon](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-client-macos-arm64.zip)

**Intel Mac 版已停止更新。** v1.5.0 是最后一版，仍可下载。[下载 Intel Mac v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip)

**Intel Mac updates have ended.** v1.5.0 is the final Intel Mac release and remains available. [Download Intel Mac v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip)

独立中继 / Standalone relay: [Windows x64（兼容旧版系统 / legacy Windows build）](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-windows-x64.exe)

Linux 中继 / Linux relay: [ARMv7 (32-bit)](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-armv7) · [ARM64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-arm64) · [x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-x64)

组织服务 / Organization service: [Linux x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrhub-linux-x64) · [Windows x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrhub-windows-x64.exe)

## 版本与平台支持 / Versions and platform support

### v1.8.72 当前支持 / Current support

- **Windows 安装目录 / Windows installation folder** 首次运行系统级安装包时，可以保留默认目录，也可以在其他本地固定盘上选择新目录，例如 `D:\RCRemote`。安装程序会检查目录权限。升级会保留原路径，换盘请先卸载再安装。 On a fresh machine-wide install, keep the default folder or choose a new one on another local fixed drive, such as `D:\RCRemote`. Setup checks folder permissions. Upgrades keep the existing location. To switch drives, uninstall and reinstall.

### v1.8.71

- **原窗口恢复 / Same-window recovery** 桌面暂不可用时，RCRemote 保留当前会话并暂停显示统计。正常桌面返回后，画面在原窗口恢复。已移除 v1.8.70 的外部 RDP 入口。 When the desktop is temporarily unavailable, RCRemote keeps the session open and hides stale statistics. Video resumes in the same window. The external RDP option from v1.8.70 has been removed.
- **就绪后连接 / Connect when ready** 组织中同账号设备显示「等待 Windows 登录」时，可以提前打开会话窗口，最多等待五分钟。正常桌面上线后，客户端按常规流程请求连接。关闭窗口即可取消。此功能不会显示受保护的 Windows 登录画面或接受 PIN。 For a same-account device awaiting Windows sign-in, open a session window and wait up to five minutes. Once the regular desktop is online, the app requests a connection through the usual authorization flow. Close the window to cancel. This feature does not show the protected Windows sign-in screen or accept a PIN.

### v1.8.70

- **经典界面 / Classic layout** 恢复 v1.8.65 的双卡主页、设备列表、设置和控制中心，保留松开鼠标时确认点击、拖出取消和安装前自动退出。 The two-card home screen, device list, settings and session controls return to the v1.8.65 layout. Clicks still commit on release, dragging out cancels them and Setup closes the installed client before upgrading.
- **Windows 远程登录 / Windows sign-in** 在等待 Windows 登录的组织设备上，或在非只读会话的桌面暂停期间，可核对目标并打开 Windows 远程桌面。目标需要已启用 RDP、网络直达和有远程登录权限的账号。此入口打开独立窗口，可能锁定本地桌面，不使用 RCRemote 中继，也不操作原会话的登录屏幕或 UAC。 On a Windows controller, check the destination and open Windows Remote Desktop for a device awaiting sign-in or a paused interactive session. This requires an RDP-enabled, directly reachable host and an authorized account. The separate window may lock the local desktop. It does not use RCRemote relays or interact with the original sign-in screen or UAC prompt.

### v1.8.69

- **桌面配色 / Desktop colors** Windows、macOS 和 Linux 客户端恢复了顶栏三色条。亮黄标记主操作，冰蓝标记选中项，薄荷绿标记组织在线，琥珀色提醒本机正在被控制。浅色、深色和跟随系统均保留。 The three-color header strip returns on Windows, macOS and Linux. Yellow highlights primary actions, ice blue indicates selections, mint marks an online organization connection and amber flags active remote control of this device. Light, dark and system modes remain available.

### v1.8.68

- **Windows 安装与升级 / Windows Setup and updates** 安装包会在替换文件前请求当前安装目录中的桌面客户端退出，即使应用已缩到托盘也适用。旧版本若未及时退出，安装程序会强制关闭它，正在使用的远控会话会断开。 Windows Setup asks the installed desktop client to exit before replacing files, including when minimized to the tray. If an older client does not exit in time, Setup closes it forcibly. Active sessions will disconnect.

### v1.8.67

- **连接与设备 / Connections and devices** 主页区分远端连接和本机访问，打开后即可输入连接码。组织主页突出设备状态和可用操作。 The home screen separates outbound connections from access to this device. Enter a code immediately on launch, or check device status and available actions on the organization dashboard.
- **操作反馈 / Interaction feedback** 设置页提供键盘焦点和开关反馈，常用按钮按下后移出再松开即可取消。通知浮在内容上方，并遵循系统的减弱动态偏好。 Settings show keyboard focus and switch feedback. Drag off a pressed button before releasing to cancel. Notifications float above the content and respect the system's reduced motion preference.

### v1.8.65

- **文件传输 / File transfer.** 从文件管理器将普通文件拖入远程窗口，即可发送到 Windows 被控端的接收目录。两端均使用支持该功能的 Windows 客户端、已开启剪贴板同步时，也可以在两端复制和粘贴文件。 Drop regular files from your file manager onto the session window to send them to the Windows host's Received folder. With file clipboard support and clipboard sync enabled on both Windows devices, you can also copy and paste files in either direction.
- **远控数据面板 / Remote session data.** 画面右下角的数据面板可显示线路、帧率、码率和延迟，鼠标点击和滚动直接传到画面。 The lower-right session data panel shows the route, frame rate, bitrate, and latency while passing pointer and scroll input to the remote desktop.

### v1.8.64

- **Apple Silicon 被控 / Apple Silicon hosting.** 可在授予屏幕录制和辅助功能权限后开启 Mac 共享，支持局域网、独立中继和组织会话。组织被控须单独开启，供同一 GitHub 账号下的设备连接。HEVC 被控端减少了输入后的画面更新等待。 Mac hosting is available over LAN, standalone relay, and organization sessions after granting Screen Recording and Accessibility access. Enable organization hosting separately to accept connections from devices using the same GitHub account. HEVC hosts schedule capture to reduce input feedback latency.
- **Windows HEVC 与 AV1 / Windows HEVC and AV1.** 硬件解码后若 D3D11 纹理呈现超时，客户端可从关键帧恢复并改用 NV12 像素读回，保留当前编码和分辨率。AV1 探测必须成功输出测试画面后才会通告支持。 If D3D11 texture presentation times out after hardware decoding, the client can recover from a keyframe using NV12 readback while keeping the selected codec and resolution. AV1 support is advertised only after the decoder successfully produces a test frame.

### v1.8.62

- **退出组织服务 / Leave an organization.** 客户端立即清除本机组织凭据并结束组织会话，保留个人 GitHub 登录。Hub 在线时，客户端会在后台注销原组织会话。 The client clears local organization credentials and ends organization sessions immediately while keeping personal GitHub sign-in. When the Hub is reachable, the client signs out the old organization session in the background.

### v1.8.60

- **Windows 更新恢复 / Windows update recovery.** 安装失败并重新打开旧版时，客户端会提示失败阶段。设置中的更新项提供重新检查和下载安装包两个入口。首次恢复启动会推迟自动检查，定时检查仍会继续。 When Setup fails and reopens the previous version, the app identifies the failed stage. Settings offers a manual check and a Setup download. Automatic checks resume on the regular schedule after recovery.

### v1.8.58

- **组织设备诊断 / Organization device diagnostics.** 在启用组织诊断后，管理员可按设备查看编解码探测阶段、GPU 型号标识、错误码、回退和客户端各级日志记录。Windows、macOS 和 Linux 客户端均支持日志上报，Windows 额外提供 Media Foundation 诊断。需升级 Hub 和客户端。[诊断字段及保留规则](RCRemote/bins/hub/README.md#组织性能诊断)。 When organization diagnostics are enabled, admins can inspect codec probe stages, GPU model identifiers, error codes, fallbacks and log records by device. Log reporting is available on Windows, macOS and Linux, with additional Media Foundation diagnostics on Windows. Update both Hub and clients.

### v1.8.57

- **编码恢复 / Codec recovery.** Windows 主控异步等待 GPU 输出。HEVC、AV1 短暂异常时优先尝试恢复；双方仍支持时，可在控制中心点击已回退的编码重试，无需重新连接。 Windows polls GPU output asynchronously. HEVC and AV1 can recover from transient errors. Retry a supported codec in Control Center without reconnecting.
- **更新排障 / Update troubleshooting.** 若旧版已下载但无法开始安装，请退出 RCRemote，运行[系统级安装包](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe)，无需先卸载。 If an older client downloads an update but Setup never starts, exit RCRemote and run the [machine installer](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe) without uninstalling first.

- **Windows UAC 安全桌面 / Windows UAC secure desktop.** 系统级安装包自动配置服务，设置页只读显示服务和连接状态。服务运行不代表客户端已连接；未连接时需在被控设备上处理 UAC 提示。 Machine-wide Setup configures the service. Settings shows its status and connection separately. A running service does not mean the client is connected. While disconnected, respond to UAC prompts on the host.
- **桌面差分与管理面板 / Desktop updates and administration.** 重复的纯色块可在同批次内复用编码结果。设备列表仅重绘会话计数变化的状态栏；历史统计按时间从新到旧读取，最多显示 500 组。 Repeated solid tiles can reuse encoded data within a batch. The device list refreshes session indicators only when counts change. History loads the newest groups first, up to 500.
- **视频编码 / Video codecs.** 自动模式优先 HEVC，再尝试双方支持的 AV1、H.264，最后回退到桌面差分。无损差分和直连原始像素可保留完整 RGB。 Automatic mode prefers HEVC, then tries AV1 and H.264 when supported by both endpoints, and falls back to desktop deltas. Lossless deltas and direct raw pixels can preserve full RGB.
- **全色度软件视频 / Full-chroma software video.** 会话的「控制中心 → 视频编码」提供 H.264 4:4:4 和 AVC444v2。它们走 CPU 编解码，按需使用另行安装的 FFmpeg。双方目前都需要带 `libx264` 和 H.264 软件解码器的 FFmpeg；6.1.1 是最早实测通过的版本。安装组件后需重启 RCRemote。程序从 `RCREMOTE_FFMPEG` 指定的可执行文件或 `PATH` 查找，并探测两端能力。外部 FFmpeg 仅在普通用户进程中启用。 Optional H.264 4:4:4 and AVC444v2 modes use CPU encoding and decoding via a separately installed FFmpeg executable. Both endpoints currently need FFmpeg with `libx264` and the H.264 software decoder; 6.1.1 is the earliest tested version. Restart RCRemote after installing the dependency. RCRemote probes support using the executable specified by `RCREMOTE_FFMPEG` or found on `PATH`. External FFmpeg is available in standard user processes.
- **AVC444v2 兼容范围 / AVC444v2 scope.** AVC444v2 使用 RDP 定义的色度布局，从两路 H.264 4:2:0 分量重建全色度画面。数据经 RCRemote 自有传输封装发送，RDP 客户端和服务端不能直接连接。 AVC444v2 reconstructs full chroma from two H.264 4:2:0 components using the RDP chroma layout. The components travel over RCRemote's own transport. RDP clients and servers cannot connect directly.
- **Windows GPU.** 兼容配置可使用 D3D11 纹理进行硬件视频编解码和呈现。颜色转换和写入交换链等环节仍需要 GPU 处理或复制，因此没有端到端零拷贝保证。 Compatible configurations can use D3D11 textures for hardware video and presentation. Color conversion and steps such as copying to the swap chain still require GPU work or copies, so end-to-end zero copy is not guaranteed.
- **Linux GPU.** 兼容的 VA-API 解码器可将 NV12 帧导出为 DMA-BUF，由支持导入的 EGL/OpenGL 主控端呈现。无法导出或导入时使用 CPU 像素路径。X11 共享仍通过 CPU 采集，随后可使用受支持的硬件编码器。 Compatible VA-API decoders can export NV12 frames as DMA-BUF for presentation through EGL/OpenGL. The controller uses CPU pixels when export or import is unavailable. X11 sharing still captures on the CPU and can feed a supported hardware encoder.
- **macOS GPU.** Apple Silicon 主控可保留 VideoToolbox 的 IOSurface 帧。支持的 NV12 帧经 Metal 转为 BGRA，再通过 CGL/OpenGL 呈现；BGRA IOSurface 可直接导入 CGL。运行时探测或导入失败时使用 CPU 像素路径。 On Apple Silicon, the controller can retain VideoToolbox IOSurface frames. Metal converts supported NV12 frames to BGRA for CGL/OpenGL presentation, and CGL can import compatible BGRA surfaces directly. The controller uses CPU pixels when the graphics path is unavailable.

## 历史发布 / Release history

### v1.8.52

- 视频编码自动模式优先 HEVC，其次尝试双方可用的 AV1、H.264，再回退桌面差分。控制中心显示实际接收编码、各模式特点及两端能力；24 位真彩色移至「视频编码 → 差分压缩」。
- Windows 接入 AV1 Media Foundation 硬件编码和 D3D11 解码，Linux 插件接入 VA-API / NVENC / NVDEC AV1；需要支持对应编码的显卡与驱动。Apple Silicon 主控接入 VideoToolbox AV1 硬件解码，仅在系统和芯片支持并通过探测时启用；Mac 被控端继续提供 H.264 / HEVC。
- Hub 可按 GitHub 账号授权管理员，管理权限与 VIP 码率等级分开。客户端仅在 Hub 确认管理员或 owner 身份后显示管理面板入口；网页可使用 GitHub 登录，并保留管理密钥入口。
- 管理面板的数据列表超过 5 项时默认收起，可展开其余项目；自动刷新保留展开状态，搜索和分页继续可用。GitHub 管理登录使用独立的 30 分钟会话，锁定面板时撤销凭据。
- Admin-console data lists show five items initially and preserve expansion across refreshes. Search and pagination remain available. GitHub management sessions expire after 30 minutes and are revoked when the console is locked.
- Windows 新增可选的安全桌面服务与授权配置界面。桥接要求受管理员保护的安装路径；当前按用户安装的 Setup 尚未集成这项部署，因此普通安装暂不能直接启用，真实 UAC 远程交互尚待验收。
- Windows includes an optional secure-desktop service and authorization controls. It requires an administrator-protected installation path; the current per-user Setup does not provision it. Live remote UAC interaction remains unverified.
- Automatic video selection prefers HEVC, then compatible AV1 or H.264, with desktop-delta fallback. Codec controls show the active format and endpoint support. AV1 requires compatible hardware and drivers; Mac hosting continues to use H.264 / HEVC. Hub administrators can sign in with GitHub, independently of bandwidth tiers.

硬件视频当前使用 8 位 4:2:0。完整 RGB 可使用无损差分或直连原始像素；这两种模式不是 AVC444。压缩视频原生 4:4:4、RDP AVC444 和全平台端到端 GPU 零拷贝仍未提供。 Hardware video currently uses 8-bit 4:2:0. Lossless RGB and direct raw pixels preserve full color, but are not AVC444. Native compressed 4:4:4, RDP AVC444 and end-to-end GPU zero copy across all platforms are not yet available.

### v1.8.51

- Linux 中继使用批量 UDP 收发、按带宽配置的接收缓冲区和可选多核发送分片；Windows 中继改用非阻塞发送。主控与被控无需同时升级。
- Hub 节点详情新增转发包速率、内核排队峰值、进程 CPU、丢包与限速计数。自动选路参考新鲜的转发质量数据，旧节点继续兼容。详见[中继参数](RCRemote/bins/relay/deploy/linux/README.md)。
- Linux relays batch UDP packets without waiting for a full batch. Hub ranks routes using recent forwarding metrics when available. Older relays remain compatible.

### v1.8.50

- Linux x64 主控和 X11 只读共享接入 H.264 / HEVC 硬件编解码。保留解压目录内的 `.so` 文件；需要兼容的 FFmpeg 库、驱动和 GPU 权限，不满足时自动使用桌面差分。X11 共享支持请求最高 3840×2160、60 fps，仍需本地确认。
- Linux x64 hardware video via VA-API or NVENC/NVDEC requires compatible FFmpeg libraries and GPU drivers. Keep the bundled plugins beside the executable. X11 sharing remains consent-based and view-only.

### v1.8.48

- 连接后打开「控制中心 → 视频编码」，可选自动选择、H.264 硬件编码、HEVC 硬件编码、无损差分压缩或原始像素传输。自动选择优先使用 H.264，只有双方支持的模式可以选择。原始像素仅供直连手动开启，不保存为设备偏好。
- Apple Silicon Mac 已接入 VideoToolbox 硬件编码与解码。Mac 被控支持请求最高 120 fps，实际帧率受刷新率、画面、硬件与网络限制。感谢 [HaoyeShen 的 PR #4](https://github.com/Computerization/RCRemote/pull/4) 提供的原始像素传输、节流与 4K 回环测试。
- Open **Control Center → Video codec** during a session. Automatic selection prefers H.264. HEVC requires compatible hardware and drivers on both ends. Lossless tiles work over direct and relayed sessions. Uncompressed pixels are direct-only, opt-in and never saved. Mac hosts can accept requests up to 120 fps; sustained 4K at 120 fps has not been verified.

### v1.8.47

- Mac 被控：连接后，在主控的「控制中心 → 屏幕与分辨率」直接切换共享画面分辨率，不再需要共享前选择。按 Mac 实际屏幕比例和像素列出可用尺寸，最高长边 3840 像素。不更改 Mac 本机显示设置。
- For Mac hosts, select the stream resolution during the session in **Control Center → Displays**. Available modes follow the display’s aspect ratio and backing pixels, up to a 3840 px long edge. The Mac’s local desktop is unchanged.

### v1.8.46

- Windows：安装版内置独立 Rust 更新助手，负责校验、等待退出、安装、重启和失败回滚。从本版升级到下一版时启用。
- Windows：兼容设备上的 H.264 可直接使用显卡纹理编解码。会话窗口无遮挡时可独立呈现最新帧，打开菜单时切回合成显示。驱动不支持时自动回退。
- Windows Setup now installs a native update helper with rollback support. Compatible GPUs can encode and decode H.264 textures and present the latest frame independently of UI redraws.

- Apple Silicon：在 macOS 12.3+ 首页选择「共享 Mac」，授权屏幕录制和辅助功能后，通过局域网或自建中继共享主屏和键鼠。每次限一台主控，可选画面长边上限 1920、2560（默认）或 3840 像素，主控可请求最高 60 fps，实际帧率取决于画面和带宽。点击「停止共享」结束会话并撤销连接码。感谢 [HaoyeShen 的贡献](https://github.com/Computerization/RCRemote/pull/3)。
- Apple Silicon Macs running macOS 12.3+ can share their main display and accept input from one controller over LAN or a self-hosted relay. Screen Recording and Accessibility permissions are required. Select **Stop Sharing** to end the session and revoke the code. Choose a 1920, 2560 (default) or 3840 px long-edge limit and request up to 60 fps. Actual throughput depends on content and bandwidth. Real-device validation is pending.

### v1.8.44

- Windows 启动后常驻通知区域，左键打开主窗口，右键可隐藏或退出。资源管理器重新启动后会重建图标。隐藏主窗口时暂停主页绘制，保持会话和后台服务运行；检测到新版本时可从系统通知打开确认窗口。
- 改进重复启动时的窗口恢复、画面更新区域计算和 scRGB 缓冲区复用。收到不完整画面时保留上一帧。
- The Windows tray icon stays available until exit and returns after Explorer restarts. Click to open or right-click to hide or quit. The hidden launcher skips painting while sessions continue. Update notifications open the confirmation window. Improved window activation, dirty-region processing and scRGB buffer reuse; incomplete frames no longer replace the last valid picture.

### v1.8.43

- Windows 重复启动会唤回当前主窗口，包括已隐藏到托盘的窗口。可在主窗口中同时连接多台设备。已有窗口时，命令行不会另开客户端，也不会转交新的连接码或令牌。
- 修复旧版自动更新时同一安装目录的多余窗口占用程序文件、导致回滚的问题。更新会关闭这些窗口并中断相关会话。新增安装日志和恢复重试上限。
- Windows reopens the existing desktop window, including from the tray. Use that window for concurrent connections. Additional launches do not forward connection codes or tokens. Updates now close duplicate GUI instances in the same installation, interrupting their sessions, and include setup diagnostics and bounded recovery retries.

### v1.8.42

- Windows 单屏采集临时退回 GDI 后，定期重试 DXGI，无需用户重新连接。强制 GDI 和全部显示器模式不变。修复 H.264 调码率时可能一直等待旧帧的问题，改进组织诊断采样。
- 桌面端统一使用终末地界面，保留深浅色和跟随系统。修复设备名与在线图标重叠。
- Windows single-display capture now retries DXGI after a temporary fallback. H.264 bitrate changes no longer wait indefinitely for stale output. Desktop clients use Endfield with light, dark and system appearance; device names no longer overlap status icons.

### v1.8.41

- 在「我的设备」中从任意桌面客户端发起远程更新。组织服务和目标 Windows 安装版均需升级到 1.8.41 或更高版本，并登录同一 GitHub 账号。只有发现新版并校验通过后才会重启目标 RCRemote，当前连接会断开，电脑不会重启。
- 两套界面共用设备卡片。正在被控制的设备会显示明确提示并禁用重复连接；恢复中的会话仍可打开。
- From My Devices, any desktop client can request a stable update for a Windows installation on the same GitHub account. Requires Hub and target v1.8.41 or later. A verified upgrade restarts RCRemote and disconnects sessions, not the PC. Both layouts show control status and disable duplicate connections.

### v1.8.40

- 组织直连可在普通地址不可达时通过同一个 UDP 套接字尝试 IPv4 NAT 穿透。自动模式支持在直连和中继之间切换，候选线路通过认证并收到画面后才接管。 Managed sessions can attempt authenticated IPv4 UDP hole punching and hand over between direct and relay routes.
- Windows 可以按显示器选择对应的显卡采集，支持将 HDR 桌面映射到 SDR 画面。若驱动不兼容，可设置环境变量 `RCR_HDR_TONEMAP=0` 后重启。 Windows selects the GPU driving each display and can tone-map HDR desktops to SDR. Set `RCR_HDR_TONEMAP=0` to disable this path.
- Windows 设置中可使用合成帧验证本机 HEVC、AV1 硬件编码和解码。远程串流仍使用 H.264 或桌面差分编码。 Windows Settings can verify HEVC and AV1 locally with synthetic frames. Streaming still uses H.264 or desktop deltas.
- Hub 增加只读运维面板、设备筛选与跳页、备机就绪检查以及[备份恢复工具](RCRemote/bins/hub/ops/README.md)。 Hub adds read-only operations access, directory filters, pagination and offline recovery tools.
- Linux X11 可通过终端发起一次性只读共享：`rcr-client --share-x11 --relay HOST:PORT`。默认 1280×720、12 fps，可通过 `RCR_X11_FORMAT=1920x1080@15` 调节。需要 zenity、带 x11grab 的 FFmpeg 和允许私人房间的中继。认证后仍需本地确认。macOS 仍为 Apple Silicon 主控端。 Linux X11 screen sharing requires local consent; macOS remains controller-only.

### v1.8.39

- 组织会话在自动模式下可根据持续多次的延迟探测更换中继；手动选点不受影响。 Automatic managed sessions can move to a better relay after repeated latency measurements. Manual selections stay pinned.
- 组织性能诊断支持查看最近 1–168 小时的历史数据，并可单独授权只读监控。 Organization diagnostics support 1–168 hours of history and separate read-only monitoring credentials.
- 桌面暂停后，画面恢复时单击一次重新启用输入。该次点击不会发给被控端。改进跨会话剪贴板隔离与 Windows 登录前在线服务的重试。 After a desktop interruption, click once to resume input locally. That click is not forwarded. Clipboard isolation and Windows pre-sign-in presence retries have been improved.
- 改进 STUN 映射查询及响应校验。映射检测本身不保证能在不同 NAT 之间直连。 Improved STUN mapping discovery and validation. Mapping discovery alone does not establish connectivity across NATs.

### v1.8.38

- **组织性能诊断 / Organization diagnostics** — 管理员可在 Hub 控制台开启性能统计，默认关闭。新版主控和被控端自动汇总组织会话指标，可在设置中拒绝上传。诊断数据只发往接入的 Hub，保留 7 天。[字段与管理说明](RCRemote/bins/hub/README.md#组织性能诊断)。 Admins can enable performance reporting in the Hub console. It is off by default. Updated controllers and hosts report managed sessions to their own Hub only. Users can opt out in Settings. Summaries expire after seven days.
- 中继 H.264 在发送停顿后重新安排下一帧，入队前再次检查画面是否过期。 H.264 relay sessions recheck stale frames before sending and avoid bursty catch-up after stalls.
- Windows 更新器保留安装前后 SHA-256 校验，并识别安装程序要求重启的情况。 Windows updates verify SHA-256 before and after installation and recognize Setup restart requests.

### v1.8.37

- 组织会话切换中继时，被控端会更快收到候选线路，主控端会提前发送帧率和显示设置。候选线路收到首帧后接管。两端均需更新才能获得完整修复。 During a managed relay switch, hosts check for a replacement route sooner and controllers send the selected frame rate and display settings early. The replacement takes over after its first frame. Update both endpoints for the full fix.
- 修复有足够中继码率的 H.264 会话可能卡在 30 FPS 的问题，保留组织分配的码率上限。 Fixed H.264 relay sessions getting stuck at 30 FPS when the allocated bitrate permits a higher frame rate. Organization bitrate limits still apply.

### v1.8.36

- 组织可配置统一身份签发方，已登录客户端输入组织接入码即可加入。Windows 管理员可部署登录前在线服务。 Organizations can configure a shared identity issuer so signed-in clients can join with a code. Windows administrators can enable pre-sign-in presence. [部署 / Deployment](RCRemote/bins/hub/README.md)
- Windows 在用户登录后启动被控端。UAC 安全桌面上的提示在被控设备上处理。 Windows hosting starts after sign-in. Handle UAC secure desktop prompts on the host device.

### v1.8.35

- Windows 被控端修复横向滚轮。H.264 编码器在画面静止时继续短暂输出，帮助主控端显示最后一次变化。编码失败时会给出更具体的日志。 The Windows host fixes horizontal scrolling and briefly drains H.264 output on a static screen so the controller can show the last change. Encoder failures carry more specific diagnostics.
- H.264 解码失败时回退到桌面差分。支持 H.264 的主控端可在控制中心重试。组织会话断线重连时重新自动选路。会话内可继续手动切换线路。 H.264 decoding failures fall back to desktop delta. Controllers with H.264 support can retry from Control Center. Managed sessions select a route automatically when reconnecting and support manual switching during the session.
- 组织服务支持设备令牌轮换。连接轮换过令牌的设备时，主控端须升级至 v1.8.35 或以上。 Hub supports device token rotation. Connecting to a device with a rotated token requires controller v1.8.35 or later.

### v1.8.34

- 修复 Windows 桌面在恢复期间再次切换后，会话可能一直停在暂停画面的问题。被控端会重新采集并发送恢复关键帧。UAC 安全桌面上的提示需在被控设备上处理。 Fixed a stuck pause when the Windows desktop switches again during recovery. The host rebuilds capture and sends a fresh recovery keyframe. Handle UAC secure desktop prompts on the host device.

### v1.8.33

- Windows、Linux 和 macOS 主控端合并高频鼠标移动，保留按键、点击、滚轮和对应的指针位置。 Windows, Linux, and macOS controllers consolidate high-frequency mouse movement while preserving keystrokes, clicks, scroll events, and their pointer positions.
- Windows 被控端在 DXGI 仅报告光标变化时，用本轮剩余时间继续等待桌面画面。会话日志区分指针更新、采集等待和输入写入耗时。 When DXGI reports a cursor-only update, the Windows host uses the remaining capture budget to wait for desktop pixels. Session logs distinguish cursor updates, capture timeouts, and input write time.
- QUIC 在读取恢复关键帧的确认时同步清理过期的丢帧记录，避免重复恢复。 QUIC reads recovery keyframe acknowledgements together with frame failures to avoid redundant recovery.

### v1.8.32

- Windows H.264 优先在原编码器上应用码率调整，使用实际输出时间戳恢复关键帧。主控端使用异步读回。 Windows H.264 applies supported bitrate changes in place and uses output timestamps to recover keyframes. The Windows viewer reads back frames asynchronously.
- 新版两端将文件和剪贴板流量放到独立的 QUIC 流，键盘与鼠标继续走控制流。候选线路有首帧后才接管会话。 Current peers use a dedicated QUIC stream for file and clipboard traffic. Keyboard and mouse events remain on the control stream. A replacement route takes over after its first frame arrives.
- 修复 Windows 返回普通桌面后偶尔丢失首帧的问题。UAC 安全桌面仍需现场处理。 Fixed a race that could drop the first frame after returning to the regular Windows desktop. UAC prompts on the secure desktop still require local interaction.

### v1.8.31

- 支持的 Windows 会话默认启用 H.264。控制中心的「使用 H.264 编码」可按设备关闭，已有保存设置继续生效。 Supported Windows sessions enable H.264 by default. Use H.264 encoding in Control Center can be turned off per device, and existing choices are preserved.
- H.264 缺帧后，主控保留解码器，被控端优先复用编码器发送关键帧。传输统计显示实际视频编码、色彩格式和往返延迟（RTT）。 After an H.264 frame gap, the controller keeps its decoder and the host tries to send a keyframe with the existing encoder. Transmission stats show the active video codec, color format, and round-trip latency (RTT).

### v1.8.30

- 终末地界面的「本机选项」在完整点击后打开。拖入按钮再松手或按下后拖出都不会触发。 In the Endfield interface, Options opens on a complete click. Releasing after dragging in or out does not activate it.
- Windows GDI 采集直接复制像素，减少缺少回收缓冲时的内存写入。主控端复用差分解码缓冲。 Windows GDI capture copies pixels directly to reduce memory writes when there is no recycled buffer. Controllers reuse desktop delta decoding buffers.
- QUIC 重试可复用已打包的差分。画面发送统一计算时限，乱序恢复保留可解码的帧。 QUIC retries can reuse packed deltas. Video delivery uses a shared deadline and retains decodable frames through reordering recovery.
- 文件发送会检查源文件变化，并减少发送缓冲区扩容。组织中继减少了房间密钥生成时的内存分配。 File senders check for source changes and reduce chunk-buffer reallocations. Managed relays allocate less when generating room keys.

### v1.8.29

- 修复首页「本机选项」在松开鼠标时立即收回的问题。 The home screen’s Local Options menu stays open when you release the mouse button.
- 同一路线和凭据的连接码即使写法不同，也会回到已有会话，不再重复开窗。不同路线或凭据仍会打开独立会话。 Equivalent codes for the same route and credential now focus the existing session instead of opening a duplicate. Different routes or credentials still open separate sessions.

### v1.8.28

- 限速中继可按当前发送额度逐批传输大范围桌面差分，先显示能发出的区域，并保留会话所选分辨率。 On rate-limited relays, large desktop deltas can update the display in batches as bandwidth becomes available, at the selected resolution.
- Windows DXGI 在分散的小变化中合并邻近区域，减少整屏复制。GDI 回退采集复用可直接读取的位图。 Windows DXGI groups nearby changes to reduce full-screen copies. GDI fallback reuses a bitmap that it can read directly.
- 主控复用全屏纹理转换缓冲，文件收发采用更小的数据块，上传时限制堆在控制流前面的文件数据。取消上传后，可在同一会话内重试。 The controller reuses full-screen texture buffers. File transfers use smaller chunks, and uploads limit the data queued ahead of controls. Cancelled uploads can be retried within the same session.
- 会话日志补充画面调度停顿、采集和编码阶段耗时，以及 QUIC 的 RTT 和丢包趋势。 Session logs include frame scheduling stalls, capture and encode timings, and QUIC RTT and loss observations.

### v1.8.26

- 桌面差分会用更小的瓦片传输局部变化，并重用瓦片工作缓冲。 Desktop updates can use smaller tiles for localized changes and reuse tile buffers during encoding.
- Windows 硬编减少 NV12 色度转换的计算量。显示布局变化后，从临时 GDI 回退状态重新尝试 DXGI。 Windows hardware encoding performs less work during NV12 chroma conversion. A display layout change lets the Windows host retry DXGI after a temporary GDI fallback.
- QUIC 保留乱序期间已经可以解码的画面，并修正相邻缺口共用截止时间导致的过早恢复。 QUIC keeps decodable frames during reordering and avoids premature recovery when successive gaps have different deadlines.
- 鼠标和键盘可先于待发送的上传块。组织会话在等待线路准备时短暂加快查询。 Mouse and keyboard input can pass unsent upload chunks. Managed sessions briefly check more frequently while a route is being prepared.

### v1.8.25

- QUIC 视频流暂时没有额度时，Windows 被控端继续采集。桌面差分可用更新的画面替换待发帧。 The Windows host keeps capturing when QUIC video stream credit runs out and can replace a pending desktop update with a newer one.
- Windows DXGI 对分散的小块变化分别复制，跳过变化区域之间的大片静止画面。 Windows DXGI capture copies small, scattered changes separately to avoid copying large unchanged areas between them.
- Windows 被控端在会话暂停或断开后释放该会话按住的键鼠。若桌面暂不可用，恢复后补发释放操作。 The Windows host releases keys and mouse buttons held by a paused or disconnected session. It retries when the regular desktop becomes available again.
- 已写入的剪贴板传输重复到达时，保留被控端后来复制的内容。 A repeated clipboard transfer leaves newer clipboard content on the host intact.
- 会话日志增加帧间隔、各环节耗时的 p90/p99、关键帧与差分流量，以及 QUIC 路径统计。 Session logs include frame intervals, p90 and p99 stage timings, keyframe and delta byte counts, and QUIC path statistics.

### v1.8.24

- Windows 会话绘制由新画面驱动，减少主窗口同步等待造成的掉帧。 Windows submits new session frames without waiting for a synchronized swap of the main window.
- QUIC 收帧发现画面缺口时立即唤醒主控，并请求新的关键帧恢复画面。组织直连日志记录同一会话的连接方式和被控端版本。 When the QUIC receiver detects a gap, it wakes the controller and requests a new keyframe. Managed direct connection logs identify the route and host version.
- Windows 会话画面获得焦点时，将 Win 组合键、Alt+Tab、Ctrl+Esc 等组合转发给被控端。切到控制中心或其他窗口后恢复本机键盘操作。 A focused Windows session canvas forwards Windows-key shortcuts, Alt+Tab, and Ctrl+Esc to the host. Control Center and other windows use local keyboard input.

### v1.8.23

- 控制中心展开时，点远端画面即可关闭面板并把同一次点击传给被控端。 Click the remote picture to close Control Center and send that same click to the host.
- Windows 直连按选定的帧率为目标，日志分别记录目标、采集和发送帧率。 Windows direct sessions keep the selected target, with separate logs for target, capture and send rates.
- Windows 切到安全桌面时，会话显示暂停并等待普通桌面恢复。UAC 仍需在被控设备上处理。 Windows sessions show a pause while the secure desktop is active and resume on the regular desktop. Handle UAC prompts on the remote device.

### v1.8.22

- Windows 在小范围桌面变化时只复制对应的 DXGI 区域，采集端仍输出完整画面。 Windows copies a smaller DXGI region for localized desktop changes while keeping the captured frame complete.
- 主控收到更新的关键帧时，跳过排队的旧画面。若缺失的是后续帧，已收到且可解码的画面仍会显示。 The controller skips queued older pictures when a newer keyframe arrives. It can still show decodable pictures preceding a gap.
- 合并跳帧后重复变化的画面区域，减少重复的纹理上传。 After skipped draws, repeated changes to the same region are combined to reduce texture uploads.
- 主控日志分开记录 QUIC 读取耗时和收完到开始解码的等待。 Controller logs separate the time spent reading QUIC video from the wait before decoding.

### v1.8.21

- QUIC 画面就绪时可立即唤醒主控接收循环。会话窗口开始绘制时读取最新一帧。 A ready QUIC video frame can immediately wake the controller's receive loop. The session window reads the latest frame when drawing begins.
- 修复会话「连接方式」中继条目旁的箭头显示。 Fixed the relay submenu arrow in the session's connection method menu.
- 远程会话通过原生 UDP 套接字传输，组织信令直连服务端。Windows 更新可使用环境变量或系统手动代理。 Remote sessions use native UDP sockets and organization signaling connects directly to the server. Windows updates can use a proxy configured in the environment or Windows manual proxy settings.

### v1.8.20

- Windows 更新支持系统手动代理，GitHub 下载失败时尝试官方发布 API。更新包继续核对版本与 SHA256。 Windows updates honor the system's manual proxy and can use the official GitHub Releases API when the download route fails. Updates still verify the version and SHA256.

### v1.8.19

- 下载取消和超时会先安排发送远端通知，再清理本地未完成文件。 Download cancellation and timeouts queue the notice to the remote device before cleaning up the partial file.
- 下载进度写入中断时按会话故障处理。远端文件读取失败仍会显示下载失败状态。 An interrupted progress write is handled as a session failure. Remote file read errors still show a download failure status.
- Windows H.264 回退到软件解码后，允许下一个关键帧跨过缺帧继续恢复。 After Windows H.264 falls back to software decoding, the next keyframe can resume playback across missing frames.

### v1.8.18

- 主控跳过中间画面时，会在画布基线仍有效的情况下继续局部更新。相隔较远的小块可以分别更新。 The controller can keep applying partial texture updates after it skips a displayed frame, including separate updates for small regions far apart.
- 文件面板显示远端准备下载和校验进度，并在开始传输后显示下载百分比。取消并重试后，界面显示当前任务的进度。 The Files panel shows preparation and checksum progress before switching to the download percentage. Progress follows the current request when you cancel and retry.
- 降低整帧重组、RGB565 差分合成和 QUIC 画面发送的内存开销。 Full-frame assembly, RGB565 tile composition, and QUIC video sending use less memory bandwidth.
- Windows H.264 解码直接写入显示画布，支持 AVX2 像素转换。在回退到软件 H.264 解码时会请求新的关键帧。 Windows H.264 decoding writes directly to the display buffer and supports AVX2 pixel conversion. It requests a fresh keyframe when switching to software H.264 decoding.

### v1.8.17

- 两端均使用新版 Windows 时，会话「画质」可开启 H.264 硬件视频。它适合高动态画面，保留所选分辨率，并按连接带宽设置编码码率。每台设备会记住选择，硬件视频无法启用时自动回到桌面画面传输。 When both endpoints run the updated Windows app, Quality offers optional H.264 hardware video for motion. It preserves the selected resolution and sets an encoding bitrate suited to the connection. The app remembers the choice per device and falls back to desktop streaming when hardware video cannot start.
- QUIC 在短窗口内重排乱序到达的差分画面，积压时优先恢复最新完整画面。 QUIC briefly reorders dependent frames and recovers with a fresh complete image when the video queue backs up.
- 加快画面校验与整帧合成。 Frame validation and full-frame assembly use less CPU work.

### v1.8.16

- 主控端只更新发生变化的纹理区域，跳过画面或切换连接后自动用整帧恢复。整帧解码减少内存复制。 Controllers update changed texture regions and refresh the whole image after skipped frames or a connection switch. Full-frame decoding uses fewer memory copies.
- 被控端优化画面块的打包、压缩和并发。限速会话在额度恢复前缓存最新画面，减少重复编码。 Hosts use less CPU to pack and compress tiles in common desktop scenarios. Rate-limited sessions retain the latest capture while their bandwidth allowance recovers, avoiding repeated encoding.

### v1.8.15

- Windows 被控端在局部画面变化时只比较受影响的画面块，并加快整帧的软件压缩。 The Windows host compares affected tiles for partial screen updates and compresses full frames faster in software.
- 会话「参数浮层」显示采集、编码、发送入队、关键帧等待、QUIC 读取、解码和纹理准备耗时。旧版设备连接时仍显示可取得的数据。 Session stats show capture, encoding, send enqueue, keyframe wait, QUIC read, decoding, and texture preparation times. Sessions with older devices display the available measurements.

### v1.8.14

- 主控端按被控设备记住上次的显示器、分辨率、帧率、画质、码率和会话操作偏好。再次连接会自动恢复，组织中继码率仍按当前账号权限申请。 The controller remembers the last display, resolution, frame rate, quality, bitrate, and session controls for each remote device. Reconnecting restores those preferences, with managed relay bitrate requests subject to current account limits.

### v1.8.13

- 组织管理面板支持用户与设备的服务端分页、按名称或 ID 搜索、在线状态和角色筛选。可查看某位用户的设备、调整 VIP、停用或恢复访问，也可断开设备会话和撤销授权。 The organization console adds server-side pagination, search by name or ID, and presence and role filters. Administrators can inspect a user's devices, manage VIP access, suspend or restore access, disconnect device sessions, and revoke device authorization.
- 中继卡片分别显示网络在线状态和新会话准入。Hub 定时以认证 UDP 探测节点，并显示 RTT、最近一次响应及近期失败率。 Relay cards show network status and session admission separately. The Hub regularly probes each relay over authenticated UDP and displays RTT, the last successful response, and the recent probe failure rate.

### v1.8.12

- 组织管理面板支持在两次确认后删除已启用卸载的 Linux 中继。节点先等待现有会话结束，然后卸载本机中继并清空节点记录。 The organization console can decommission a Linux relay configured for remote removal. After two confirmations, the relay drains existing sessions, uninstalls locally and clears its node records. [部署指南 / Setup guide](RCRemote/bins/relay/deploy/linux/README.md)
- 中继已安排更新时，面板会标记目标版本，避免重复安排。 The relay version picker marks the queued target to prevent scheduling it twice.

### v1.8.11

- 管理面板从 GitHub 读取可用于托管中继更新的正式版本，展开最新版本和发行说明，旧版本可按需展开。选择版本即可安排空闲时更新。 The admin console lists stable releases available for managed relays, shows the latest release and its notes, and folds earlier releases. Select a version to schedule installation when the relay is idle.
- 可查看并断开组织会话、筛选设备、暂停或恢复节点接入，并在面板中调整节点配置和组织带宽策略。 View and end organization sessions, filter devices, pause or resume relay admission, and edit relay settings and bandwidth policies in the console.
- 组织连接使用直接网络请求。启用出口地区识别后，Hub 可用本地 IP 数据库辅助中继排序。 Organization connections use direct network requests. With egress lookup enabled, the Hub can use a local IP database to help rank relays. [部署指南 / Deployment guide](RCRemote/bins/hub/README.md#出口地区识别)

### v1.8.10

- 桌面设置可即时切换简体中文和 English，主题及配色设置移到靠下位置。 Desktop settings switch between Simplified Chinese and English immediately and place theme controls below functional settings.
- 组织中继按大区和国家或地区分组，节点默认显示「地点＋编号」。设备配置的地区优先，无地区时根据实测延迟排序。 Managed relays are grouped by region and country and named by location and number. The configured device region takes priority, with measured latency used when no region is configured.

### v1.8.9

- 同节点调整组织中继码率时，Hub 按旧线路与候选线路中较大的额度预留带宽。两条线路仍各占一个房间，候选失败时保留原连接。 When a managed session changes bitrate on the same relay, Hub reserves the larger of the two bandwidth grants. Each route still takes a room, and a failed candidate leaves the original connection active.

### v1.8.8

- 组织 Hub 内置浏览器管理面板。管理员可查看节点健康、预留带宽和设备在线状态，安排中继更新，撤销设备授权并查阅审计记录。 The organization Hub includes a browser console for relay health and bandwidth reservations, device presence, relay updates, device revocation and audit history. [管理面板 / Admin console](RCRemote/bins/hub/README.md#浏览器管理面板)
- 手机端审计表格可独立横向滚动。 The audit table scrolls horizontally within its own section on narrow screens.

### v1.8.6

- 组织中继的自定义码率上限为普通成员 30 Mbps、VIP 100 Mbps。组织可指定一位 Owner 使用「不限码率」，仍按节点容量分配。节点准入阈值默认 95%，客户端显示服务端实时准入状态。 Managed relays cap ordinary members at 30 Mbps and VIPs at 100 Mbps. A single configured Owner can select Unlimited, subject to relay capacity. The default admission threshold is 95%, and the client follows the server's reported availability. [组织配置 / Organization settings](RCRemote/bins/hub/README.md#带宽与画质策略)
- Linux x64 Hub 发行包改为静态 musl 构建，可在 glibc 较旧的系统上运行。 The Linux x64 Hub release is statically linked with musl for systems with older glibc.

### v1.8.5

- 调整中继码率后自动应用。组织会话需要新额度时会自动申请，候选线路就绪后在原窗口切换。参数浮层分别显示当前码率、已选上限、中继额度与生效上限。 Relay bitrate changes apply automatically. When the session needs a new reservation, it requests one and switches in the same window once the replacement route is ready. The overlay separates measured throughput, selected cap, relay grant and effective cap.
- 中文组字及候选窗留在被控端。Windows 截图粘贴在被控端核对剪贴板写入结果，等待短暂占用解除后再执行。 Text composition and candidate lists stay on the host. Windows screenshot paste waits for brief clipboard contention to clear and verifies the host write before pasting.
- 组织服务会说明手动选点失败的具体原因。被控端区分码率等待、QUIC 排队和关键帧确认，拥塞时仍保留选定分辨率。 The organization server explains why a manually selected relay was rejected. The host distinguishes bitrate waits, QUIC backpressure and keyframe confirmation while preserving the selected resolution under congestion.

### v1.8.4

- 在组织会话的「控制中心 → 高级 → 连接方式 → 中继」中，每个节点同时显示占用率和本机到节点的 UDP 往返延迟（ms）。兼容 v1.8.3 组织服务。 In a managed session, Control Center → Advanced → Connection Method → Relay shows both load and the client's UDP round-trip time (ms) for each node. Works with the v1.8.3 organization server.

### v1.8.3

- 组织会话在「控制中心 → 高级 → 连接方式 → 中继」提供自动选点和手动选点，显示各节点的预留带宽占用率。新连接按所选码率预留，达到 90% 的节点暂停接收新连接。需要新版组织服务。 In a managed session, open Control Center → Advanced → Connection Method → Relay to let the server pick a node or choose one yourself. The menu shows each node’s reserved bandwidth. Reservations follow the selected bitrate and nodes at 90% stop accepting new sessions. Requires an updated organization server. [调度规则 / Scheduling policy](RCRemote/bins/hub/README.md#中继节点配置)

### v1.8.2

- Windows 关闭到托盘时重新确认主窗口和托盘图标注册状态。 Windows verifies the main window and tray icon registration when closing to the tray.
- 自部署组织可以从服务端安排托管中继更新。中继等待会话结束、校验发行包后重启。 Self-hosted organizations can schedule managed relay updates from their server. Relays wait for sessions to finish, verify the release and restart. [配置与命令 / Configuration and commands](RCRemote/bins/hub/README.md#托管中继更新)

### v1.8.1

| 变更 / Change | 中文 | English |
| --- | --- | --- |
| 应用图标 / App icon | 主页左上角显示 RCRemote 图标。Windows 缩到托盘时显示同一图标，点击可恢复主窗口。 | The home screen shows the RCRemote icon at the top left. On Windows, click the same icon in the system tray to restore the main window. |
| 连接方式 / Connection method | 在支持切换的组织设备会话中，打开「控制中心 → 高级 → 连接方式」，可选自动、直连或中继。组织服务端根据两端的探测和节点余量分配中继。新线路通过鉴权后才接替原连接，沿用窗口和会话设置。 | In a managed device session with a compatible organization server, open Control Center → Advanced → Connection Method and choose Auto, Direct or Relay. The server selects a relay using endpoint measurements and available capacity. The original connection stays active until the new route authenticates. The window and session settings carry over. |

普通连接码会话继续自动选路。补丁的双机、公网 NAT、macOS 真机和完整跨版本升级验收待完成。 Standalone connection codes continue to use automatic routing. Two-device sessions, public NAT traversal, testing on Mac hardware and a full cross-version upgrade are pending for this patch.

### v1.8.0 已发布 / Released

| 功能 / Feature | 中文 | English |
| --- | --- | --- |
| 外观 / Appearance | 终末地界面支持浅色、深色和跟随系统。 | Endfield supports light, dark and system appearance. |
| 会话菜单 / Session menu | 将鼠标停在远程控制菜单的任一分类或选项上可看说明。不可用的操作也会解释原因。 | Hover over any category or option in the session menu for help. Disabled actions explain why they are unavailable. |
| 截图粘贴 / Screenshot paste | Windows 可读取 PNG、DIB、DIBV5 和 BMP。两端都支持时，大图分片传输；被控端收齐并写入剪贴板后才执行粘贴。后台会话不会覆盖主控当前的剪贴板。 | Windows reads PNG, DIB, DIBV5 and BMP. When both ends support it, large images travel in chunks. The host pastes after the complete image reaches its clipboard. Background sessions leave the controller’s current clipboard intact. |
| 输入 / Input | Windows 主窗口的关闭确认框独占输入。输入法提交后紧接着键入的字符会按顺序发往远端。 | The Windows close confirmation handles input exclusively. Characters typed immediately after an IME commit reach the host in order. |
| Windows 更新 / Windows updates | 使用新版更新器时，替换失败或新版启动失败会触发自动回滚并重新打开旧版。 | The new Windows updater restores and reopens the previous version if replacement or startup fails. |

双机截图粘贴、微软拼音、Apple Silicon 真机和完整跨版本升级仍待实测。 Two-device screenshot paste, Microsoft Pinyin, Apple Silicon hardware and a full upgrade between released versions still await testing.

下表对应 **v1.8.32**。 The table describes **v1.8.32**.

**v1.6.2 传输变更 / Transport change** — 局域网直连、公网直连和中继会话统一使用 UDP + QUIC。主控、被控和使用的中继节点需一起升级。已有节点可沿用密钥和地址，云安全组、路由器或隧道需要开放同一入口的 UDP。 Remote sessions use UDP + QUIC on all routes. Upgrade both endpoints and any relay together. Keep the relay key and address, and enable UDP on the advertised port.

| 功能 / Feature | Windows x64 | Linux x64 | macOS Apple Silicon |
| --- | --- | --- | --- |
| 被控端（被远程控制）/ Host | 有 / Yes | 无 / No | 主动共享 / Attended sharing (12.3+) |
| 主控端 / Controller | 有 / Yes | 有 / Yes | 有 / Yes |
| 个人 GitHub 登录 / Personal GitHub sign-in | 有 / Yes | 有 / Yes | 有，待真机验证 / Yes, device testing pending |
| 组织接入码与设备发现 / Organization codes and device discovery | 主控与被控 / Both | 主控 / Controller | 主控，待真机验证 / Controller, device testing pending |
| UDP + QUIC 远控 / UDP + QUIC sessions | 主控、被控、中继 / Controller, host, relay | 主控、中继 / Controller, relay | 主控、主动共享 / Controller, attended host |
| 统一界面（egui，三个桌面共用一套实现）/ One shared interface (egui, one implementation for all three desktops) | 有 / Yes | 有 / Yes | 有 / Yes |
| 中继节点 / Relay node | 有 / Yes | 有 / Yes | 无 / No |
| 服务端调度中继更新 / Server-scheduled relay updates | 独立中继 / Standalone relay | 独立中继 / Standalone relay | 无 / No |
| 独立会话窗口 / Separate session windows | 有 / Yes | 有 / Yes | 待真机验证 / Device testing pending |
| 手动选组织中继、占用率与延迟 / Managed relay selection, load and latency | 有 / Yes | 有 / Yes | 有，待真机验证 / Yes, device testing pending |
| H.264 / HEVC 硬件编解码 / Hardware codecs | Media Foundation（HEVC 需驱动及解码组件 / requires compatible drivers and decoder） | VA-API / NVENC / NVDEC | VideoToolbox |
| 无损差分 / Lossless tiles | 主控与被控 / Both | 主控及 X11 共享 / Controller and X11 sharing | 主控与被控 / Both |
| 原始像素 / Raw pixels | 仅直连 / Direct only | 仅直连主控 / Direct controller | 仅直连 / Direct only |
| 自定义帧率 / Frame rate selection | 有 / Yes | 有 / Yes | 待真机验证 / Device testing pending |
| 中继码率档位与自定义 / Relay presets and custom bitrate | 有 / Yes | 有 / Yes | 待真机验证 / Device testing pending |
| 截图剪贴板 / Screenshot clipboard sync | 有 / Yes | X11 已验证 / X11 verified | 待真机验证 / Device testing pending |
| 自适应画质与省流档 / Adaptive quality and data saver | 主控与被控 / Both | 主控 / Controller | 主控，待真机验证 / Controller, device testing pending |
| 参数浮层 / Stats overlay | 有 / Yes | 有 / Yes | 有 / Yes |
| 连接前查看被控端和中继的版本、兼容性 / Host and relay compatibility preview | 有 / Yes | 有 / Yes | 有 / Yes |
| 公网直连（UPnP）/ Public direct access | 有 / Yes | 无 / No | 无 / No |
| 开机自启 / Start at sign-in | 有 / Yes | 无 / No | 无 / No |
| 登录前在线状态 / Pre-sign-in presence | 需部署服务 / Service required | 无 / No | 无 / No |
| UAC 安全桌面状态 / UAC secure desktop status | 可能出现时提示 / Possible UAC reported | 主控显示 / Controller display | 主控显示 / Controller display |
| 自动更新 / Automatic updates | 有 / Yes | 应用内不支持，设置页会说明 / Not available in-app; Settings explains | 应用内不支持，设置页会说明 / Not available in-app; Settings explains |

- **Intel Mac** 自 v1.5.0 起停止更新，仍可下载。
  Intel Mac stopped updating at v1.5.0 and remains downloadable.
- Windows、Linux 和 macOS 共用 egui 主控界面，包括连接页、会话菜单、参数浮层和外观设置。Windows 图形版还提供被控、中继节点、托盘、自启和自动更新。macOS Apple Silicon 继续提供更新。
  Windows, Linux, and macOS share the egui controller interface, including connection setup, session menus, the statistics overlay, and appearance settings. The Windows app also provides hosting, relay setup, the system tray, sign-in startup, and automatic updates. Updates continue for Apple Silicon.
- 直连会话不限码率。组织中继按节点负载和带宽分配额度，由组织提供码率档位。 Direct sessions have no bitrate cap. For managed relays, the organization supplies presets and allocates bandwidth per session.
- Windows 图形版重新打开时会恢复已启用的中继节点和接入，沿用原连接码。
  On launch, the Windows app restores enabled relay nodes and registrations and reuses their access codes.
- 兼容性按连接协议和加密设置判断。收到 UDP 响应后才会显示可识别的对端版本或兼容性。v1.6.1 及更早的 TCP 版本需要与会话另一端和中继一起升级。
  Compatibility depends on the connection protocol and encryption settings. Version and compatibility appear when the peer responds over UDP. Older TCP-only builds require a coordinated upgrade.

## 使用 / Usage

- **中文**　两端打开程序，把被控端的连接码粘贴到主控端。粘贴本机连接码时，主控端会提示更换。[使用说明与中继配置](RCRemote/README.md)
- **English**　Open the app on both PCs and paste the host’s connection code into the controller. If you paste this device’s own code, the app asks for the other device’s code.

首页「设置」可配置开机自启、自动检查更新，也可手动检查更新。Windows x64 图形版默认在启动和运行期间每四小时检查一次。发现新版后由用户确认下载和重启，选择「稍后」后可在设置里更新该版本。[GitHub Releases](https://github.com/Computerization/RCRemote/releases)

Open Settings to configure startup, window closing or update checks. By default, the Windows x64 app checks at launch and every four hours. Confirm an update to download it and restart, or choose Later to install that version from Settings. [GitHub Releases](https://github.com/Computerization/RCRemote/releases)

Windows 首次点 × 时可选择缩到托盘或退出，之后可在「设置 → 关闭窗口时」更改。缩到托盘后仍可接收连接。

Windows 在「设置 → 中继」中选择「中继接入」或「运行中继」。首页点「复制连接码」，选择「局域网」或「独立中继」；已接入组织时，第二项改为「组织服务」。组织设备码仅定位当前账号可访问的在线设备，不授予新权限。复制组织设备码需 Hub 和客户端均为 v1.8.56 或更高版本。[Windows 独立中继](RCRemote/README.md#windows-独立中继) · [Linux 与树莓派中继](RCRemote/README.md#linux-与树莓派中继)

On Windows, open Settings → Relay to join or run a relay. On Home, choose Copy Code → LAN or Standalone Relay. When signed in to a Hub, Organization replaces Standalone Relay. Organization codes only identify online devices already visible to the account and grant no additional access. Copying these codes requires Hub and client v1.8.56 or later. [Windows relay setup](RCRemote/README.md#windows-独立中继) · [Linux and Raspberry Pi setup](RCRemote/README.md#linux-与树莓派中继)

Linux 和 macOS 主控端在首页使用被控端生成的直连或中继连接码。Linux x64 解压后运行 `./rcr-client`，需要桌面环境和 OpenGL。macOS 12 或更新版本解压后打开 `RCRemote.app`。macOS 包使用临时签名，尚未经过 Apple 公证。[跨平台使用说明](RCRemote/README.md#linux-和-macos-主控端)

On Linux or macOS, paste the Windows host’s direct or relay connection code on the home screen. Extract the Linux x64 archive and run `./rcr-client` on a desktop with OpenGL. On macOS 12 or later, extract and open `RCRemote.app`. The macOS app is ad hoc signed and has no Apple notarization.

## 构建 / Build

在 Windows x64 上安装 Rust MSVC 工具链、MSVC Build Tools 和 Windows SDK。

On Windows x64, install the Rust MSVC toolchain, MSVC Build Tools, and the Windows SDK.

自行构建时可设置环境变量 `RCR_GITHUB_CLIENT_ID`，使用自己的 GitHub OAuth 应用。请在应用设置里启用 Device Flow。

Set `RCR_GITHUB_CLIENT_ID` at build time to use your own GitHub OAuth app. Enable Device Flow in that app's settings.

```powershell
cargo build --release --locked -p rcr
```

生成文件 / Output `target/release/rcr.exe`

在 Linux 或 macOS 构建主控端 / Build the controller on Linux or macOS:

```sh
cargo build --release --locked -p rcr-client
```

