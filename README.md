# RCRemote

RCRemote 是 Windows 便携远程桌面。一个可执行文件同时支持主控和被控，打开后用连接码连到另一台 Windows 电脑。

RCRemote is a portable Windows remote desktop app. One executable serves as both host and controller. Open it on both PCs and connect with a code.

## 亮点 / Highlights

- **开箱即用 / Ready to run** — 双击即可使用，两端共用同一个程序。 Run the same portable app on both PCs, with no installer required.
- **连接灵活 / Flexible connections** — 同一局域网可加密直连，不同网络可走自建中继。 Connect securely over a LAN or use your own relay across networks.
- **按需调整 / Adjustable viewing** — 控制台集中提供全屏、切屏、画质和带宽调节，并显示实际帧率和延迟。 The console brings fullscreen, display switching, and stream settings together with live frame rate and latency.
- **日常远程操作 / Everyday controls** — 支持键盘、鼠标拖拽、横向滚轮和双向文本剪贴板。 Use your keyboard, mouse drag and horizontal scroll, and exchange clipboard text.

## 使用 / Usage

- **中文**　两端打开程序，把被控端的连接码粘贴到主控端。[使用说明与中继配置](RCRemote/README.md)
- **English**　Open the app on both PCs and paste the host’s connection code into the controller.

## 构建 / Build

在 Windows x64 上安装 Rust MSVC 工具链、MSVC Build Tools 和 Windows SDK。

On Windows x64, install the Rust MSVC toolchain, MSVC Build Tools, and the Windows SDK.

```powershell
cargo build --release --locked -p rcr
```

生成文件 / Output `target/release/rcr.exe`
