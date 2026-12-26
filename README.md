# RCRemote

**简体中文** · [English](README.en.md)

用一个连接码，从 Windows、Linux 或 macOS 远程控制 Windows 电脑或已开启共享的 Mac。无需注册账号，局域网内可加密直连，跨网络可使用自建中继。

[下载](#下载) · [快速上手](#快速上手) · [使用说明](RCRemote/README.md) · [版本记录](CHANGELOG.md) · [从源码构建](#从源码构建)

**RC 系列**　[RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/rcremote-zh-CN-dark.webp">
  <img src="docs/images/rcremote-zh-CN-light.webp" alt="RCRemote 的 Linux 主控端首页，左侧输入连接码，右侧显示本机远程访问状态" width="100%">
</picture>

## 下载

| 平台 | 下载 | 支持的用途 |
| --- | --- | --- |
| Windows x64 | **[系统级安装包](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe)** | 主控、被控、运行中继 |
| Linux x64 | [桌面客户端](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-client-linux-x64.tar.gz) | 主控、经本机确认的 X11 只读共享 |
| macOS · Apple Silicon | [桌面客户端](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-client-macos-arm64.zip) | 主控、主动共享 Mac 主屏和键鼠 |
| macOS · Intel | [v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip) | 最后一个 Intel 版本，已停止更新 |

**Windows 安装目录**　从 [v1.8.72](https://github.com/Computerization/RCRemote/releases/tag/v1.8.72) 起，首次安装可保留默认的 `Program Files\RCRemote`，也可在其他本地固定盘选择新目录，例如 `D:\RCRemote`。安装程序会检查目录权限。升级沿用原路径，换盘请先卸载再安装。[安装参数与目录要求](RCRemote/README.md#windows-安装目录)

**从旧版升级**　只需下载 `rcr-windows-x64-machine-setup.exe`。使用按用户安装的 v1.8.52 或更早版本时，先从托盘退出 RCRemote，再运行安装包并确认管理员提示，无需提前卸载。迁移后可使用应用内更新。`.sha256` 和 `.manifest` 分别用于校验和自动更新，无需手动下载。

Linux x64 解压后在支持 OpenGL 的桌面环境运行 `./rcr-client`。Apple Silicon Mac 需要 macOS 12 或更新版本，解压后打开 `RCRemote.app`。应用使用临时签名，尚未经过 Apple 公证。[系统要求与视频加速](RCRemote/README.md#linux-和-macos-主控端)

## 用 RCU 统一部署

[RCU CORE](https://github.com/RulerCor/RCU/blob/main/docs/deployment.md) 可以管理桌面客户端 `rcremote`、组织服务 `rcremote-hub` 和独立中继 `rcremote-relay`。同一份多主机方案可以在 CORE 所在机器或已登记的普通 RCU 节点上安装并启动服务器角色。RCRemote 仍可按下文直接安装。通过 RCU 获取桌面版时，先在目标平台运行以下命令。

```sh
rcu up
rcu install rcremote
rcu open
```

Windows x64 在管理台选择「运行安装包」，或执行 `rcu setup rcremote` 后按系统提示确认。删除 RCU 内的安装包会保留系统客户端。Linux x64 和 macOS ARM64 在图形会话中执行 `rcu start rcremote`。服务器角色请先准备各自的配置。

[模块描述](https://github.com/Computerization/RCRemote/blob/main/rcu.json) · [桌面版停用方案](https://github.com/Computerization/RCRemote/blob/main/rcu.plan.json) · [组织服务与中继](RCRemote/bins/hub/README.md)

## 快速上手

1. 在要控制的 Windows 电脑上打开 RCRemote，点「复制连接码 → 局域网」。跨网络使用时，先[配置中继](RCRemote/README.md#图形界面中继)，再选择「独立中继」。在 Mac 上点「共享 Mac」，按提示授权后[开始共享](RCRemote/README.md#共享-mac-主屏)。
2. 在另一台电脑的「连接远端设备」中粘贴对方的连接码，点「连接」。如果误粘贴本机连接码，应用会提示更换。
3. 点击远端画面即可使用键鼠。每个会话都有独立窗口，首页仍可选择其他设备。关闭会话窗口即可断开。

**连接码含访问令牌，只发给你授权的人。** Windows 首次关闭主窗口时可选择缩到托盘或退出。缩到托盘后仍能接收连接，可在「设置 → 关闭窗口时」更改。

## 会话功能

- **Windows 安全桌面**　在现有会话窗口中显示锁屏、登录界面与 UAC。被控端需要安装 v1.8.75 或更新版本的系统级安装包，并用登记账号运行；开机登录后的交接可能短暂断开。[配置、状态与限制](RCRemote/README.md#windows-锁屏登录界面与-uac)
- **屏幕与画质**　在会话窗口顶部切换全屏，在「控制中心」选择单屏或全部屏幕，调整帧率、编码和真彩色。打开「操作 → 远控数据面板」查看实际帧率、码率和延迟。
- **剪贴板与文件**　两端均支持时，可双向复制文字和截图。将文件拖进会话即可保存到新版被控端的桌面。同名自动编号，Windows 两端也可复制文件到指定位置粘贴。Windows 主控端可播放远端声音。
- **设备与账号**　右上角可选用 GitHub 登录，应用会复制验证码并打开授权页。接入组织后，可在「我的设备」中选择在线设备，自动使用可用的直连线路或组织中继。
- **桌面与更新**　三端共用 egui 界面，支持浅色、深色和跟随系统。Windows 可在设置中管理开机自启和更新，默认在启动时及运行期间每四小时检查一次。确认后才会下载并重启应用，选「稍后」可回到设置手动更新。

## 中继与组织服务

| 组件 | 下载 | 配置 |
| --- | --- | --- |
| Windows 独立中继 | [Windows x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-windows-x64.exe) | [兼容旧版 Windows](RCRemote/README.md#windows-独立中继) |
| Linux 独立中继 | [x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-x64) · [ARM64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-arm64) · [ARMv7（32 位）](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-armv7) | [Linux 与树莓派](RCRemote/README.md#linux-与树莓派中继) |
| 组织服务 Hub | [Linux x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrhub-linux-x64) · [Windows x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrhub-windows-x64.exe) | [部署指南](RCRemote/bins/hub/README.md) |

Windows 在「设置 → 中继」中选择「中继接入」或「运行中继」。重新打开应用会恢复已启用的节点和接入状态，沿用原连接码。直连不限码率，组织中继按节点负载和带宽分配额度，码率档位由组织提供。

在右上角菜单输入组织接入码并完成授权后，「复制连接码」中的「独立中继」会变为「组织服务」。组织设备码只能定位当前账号有权访问的在线设备，不会授予新权限。复制组织设备码需要 Hub 和客户端均为 v1.8.56 或更高版本。

**网络兼容性**　自 v1.6.2 起，局域网、公网直连和中继会话都使用 UDP + QUIC。请将旧版 TCP 主控、被控和中继一起升级。已有中继可沿用密钥和地址，在云安全组、路由器或隧道开放同一入口的 UDP。应用收到 UDP 响应后会显示可识别的对端版本，并按协议和加密设置判断兼容性。

## 从源码构建

Windows x64 需要 Rust MSVC 工具链、MSVC Build Tools 和 Windows SDK。构建后生成 `target/release/rcr.exe`。

```powershell
cargo build --release --locked -p rcr
```

在 Linux 或 macOS 上构建主控端。

```sh
cargo build --release --locked -p rcr-client
```

自行构建时可设置环境变量 `RCR_GITHUB_CLIENT_ID`，使用自己的 GitHub OAuth 应用。请在应用设置里启用 Device Flow。

[完整版本记录](CHANGELOG.md) · [全部发行包](https://github.com/Computerization/RCRemote/releases)

