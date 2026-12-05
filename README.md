# RCRemote

RCRemote 是 Windows 便携远程桌面。一个可执行文件可作主控、被控或自建中继节点。打开后用连接码连到另一台 Windows 电脑。

RCRemote is a portable Windows remote desktop app. One executable can act as a controller, controlled host, or self-hosted relay. Open it on both PCs and connect with a code.

## 亮点 / Highlights

- **开箱即用 / Ready to run** — 双击即可使用，两端共用同一个程序。 Run the same portable app on both PCs, with no installer required.
- **连接灵活 / Flexible connections** — 同一局域网可加密直连，不同网络可走自建中继。 Connect securely over a LAN or use your own relay across networks.
- **画面随手调 / Adjustable viewing** — 在会话中切换全屏、单屏或全部屏幕，按需开启真彩，查看实时帧率和延迟。 Switch between fullscreen, individual displays, and all displays, enable true color, and check live frame rate and latency.
- **一端复制，另一端粘贴 / Shared clipboard** — 双向自动同步文本，复制后可直接在另一端粘贴。 Copy text on either PC and paste it on the other.
- **文件和声音 / Files and audio** — 拖入文件即可发送，从远端共享文件夹下载文件，并在本机播放远端声音。 Drop files into the session to upload, download from the host’s shared folder, and listen to its system audio.
- **收藏设备 / Device favorites** — 保存常用连接，支持为已配置的局域网设备发送唤醒请求。 Save frequently used connections and wake configured devices on your LAN.

## 下载 / Download

[下载 Windows x64 便携版 / Download for Windows x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64.exe)

独立中继 / Standalone relay: [Windows x64（兼容旧版系统 / legacy Windows build）](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-windows-x64.exe)

Linux 中继 / Linux relay: [ARMv7 (32-bit)](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-armv7) · [ARM64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-arm64) · [x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-x64)

## 使用 / Usage

- **中文**　两端打开程序，把被控端的连接码粘贴到主控端。[使用说明与中继配置](RCRemote/README.md)
- **English**　Open the app on both PCs and paste the host’s connection code into the controller.

首页「设置」可配置登录 Windows 后自动启动 RCRemote，也可手动检查更新并查看版本。Windows x64 图形版默认在打开时检查更新，下载校验完成后在正常退出时安装，并自动重新打开。[GitHub Releases](https://github.com/Computerization/RCRemote/releases)

Open Settings from the home screen to start RCRemote at Windows sign-in, check for updates manually, or see the current version. The Windows x64 app checks at launch by default and installs verified updates when you close it, then reopens automatically. [GitHub Releases](https://github.com/Computerization/RCRemote/releases)

跨网络连接时，Windows 主控端和被控端使用 v1.4.0 或更新版本，并在「设置」开启「中继功能」。节点可以运行在 Windows、Linux 或树莓派上。被控端粘贴节点接入信息并上线，再把生成的连接码交给主控端。[Windows 独立中继](RCRemote/README.md#windows-独立中继) · [Linux 与树莓派中继](RCRemote/README.md#linux-与树莓派中继)

For internet connections, enable **Relay** in Settings on both Windows PCs running v1.4.0 or newer. Run the node on Windows, Linux, or a Raspberry Pi. Paste its invitation on the controlled host, then share the host’s connection code with the controller. [Windows relay setup](RCRemote/README.md#windows-独立中继) · [Linux and Raspberry Pi setup](RCRemote/README.md#linux-与树莓派中继)

## 构建 / Build

在 Windows x64 上安装 Rust MSVC 工具链、MSVC Build Tools 和 Windows SDK。

On Windows x64, install the Rust MSVC toolchain, MSVC Build Tools, and the Windows SDK.

```powershell
cargo build --release --locked -p rcr
```

生成文件 / Output `target/release/rcr.exe`
