# RCRemote 使用说明

RCRemote 用于控制 Windows 电脑。Windows 便携版打开后会监听入站连接，退出时会停止监听。点击 × 缩到托盘会继续接受连接。可从「设置 → 关闭窗口时」更改这一行为，或右键单击托盘图标退出。连接码含令牌，只交给你授权的人。

## Linux 和 macOS 主控端

- **Linux x64** 下载并解压 `rcr-client-linux-x64.tar.gz`，在桌面环境下运行 `./rcr-client`。需要 OpenGL 和 glibc 2.35 或更新版本。在 X11 上需要 `libxkbcommon-x11`（Ubuntu 和 Debian 的包名为 `libxkbcommon-x11-0`）。中文字体可使用系统的 `fonts-noto-cjk`。剪贴板需要 X11，或支持 data-control 协议的 Wayland 合成器。
- **Apple Silicon（macOS 12 或更新版本）** 下载 Apple Silicon 的 ZIP，解压后打开 `RCRemote.app`。安装包使用临时签名，尚未经过 Apple 公证。
- **Intel Mac** 已停止更新，v1.5.0 是最后一版。[下载 Intel Mac v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip)
- 主控端首页支持粘贴 Windows 被控端生成的直连或中继连接码。连接后点击画面即可发送键鼠输入，也可同步文本剪贴板和拖入文件。被控端使用 Windows 图形版，音频播放适用于 Windows 主控端。

## 局域网直连

1. 被控端运行 `rcr-windows-x64.exe`，看到“等待连接”后复制连接码。
2. 主控端粘贴连接码并连接。手工输入使用 `地址:端口 令牌`，只有地址无法鉴权。
3. “换新码”保持原监听端口，只更新令牌。旧码不能建立新会话，已经通过鉴权的连接不会因为换码断开。
4. 若 Windows 弹出防火墙提示，只允许你信任的专用网络。新版不自动提升权限、不替你新增或删除防火墙规则；旧版规则也不会被新版改动。

## 图形界面中继

Windows 被控端使用 v1.4.0 或更新版本，在「设置」开启「中继功能」，再从首页进入「中继」。Windows 主控端也可开启同一入口。Linux 和 macOS 主控端直接在首页粘贴中继连接码。支持运行图形界面的 Windows 节点可以用图形版，旧版 Windows 或 Linux 节点可以运行独立中继。

1. **中继节点**填写监听端口和两端能访问的公网地址，然后「启动节点」和「复制接入信息」。例如本机监听 `9100`，公网入口可以是 `relay.example.net:31000`。
2. **被控端**粘贴节点接入信息，点「被控端上线」。出现「已上线 · 等待主控连接」后，复制连接码并交给主控端。网络恢复后程序会重新登记，会话结束后也会重新上线，原连接码随当前登记保留。停止上线或退出后，下一次上线会换新码。
3. **主控端**在「连接远端设备」粘贴连接码并连接。连接时可以取消。连接后在底部查看「中继」和 RTT。

如果本机同时是节点和被控端，在同一个窗口完成前两步即可。v1.4.1 起，本机作为被控端登记到自己启动的节点时走本地监听端口，发给主控的连接码仍使用填写的公网地址。把完整的节点接入信息误填到连接框时，界面会移到被控端栏，供你确认上线。

接入信息允许登记设备，只发给你信任的被控端。远程会话的连接令牌由被控端另行生成，画面和控制数据在两端之间加密。关闭中继功能会停止本机运行的节点和被控端登记。应用会记住配置，重新打开后可手动启动。

### 如何提供公网入口

| 部署位置 | 配置 |
| --- | --- |
| 有公网 IPv4 的云主机 | 在云安全组和系统防火墙放行节点监听的 TCP 端口。公网地址填写实例的公网 IP 或域名和端口。 |
| 有公网 IPv4 的家用网络 | 在路由器把公网 TCP 端口转发到节点电脑的监听端口。公网地址填写路由器的公网 IP 或域名和外部端口。 |
| 没有公网 IPv4，例如运营商 CGNAT | 可以把节点直接放在有公网 IP 的云主机，也可以用 frp 等工具把公网的原始 TCP 端口转发到节点的本地监听端口。公网地址填写穿透服务分配的域名和端口。 |

在另一条网络验证节点地址和端口是否可达。主控和被控均主动连接节点，两端一般无需做入站端口映射。中继延迟主要取决于两端到节点的路径，跨网部署时可用会话状态栏的 RTT 比较不同节点的位置。

## Windows 独立中继

旧版 Windows 或 Windows Server 运行图形版时，如果提示找不到 `SetProcessDpiAwarenessContext`，可以下载 [Windows x64 独立中继](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-windows-x64.exe)。独立版在命令行中运行，可与主控、被控端的图形界面配合使用。

在下载目录打开 PowerShell，将 `relay.example.net:9100` 换成云服务器的公网 IP 或域名及端口。

```powershell
.\rcrrelay-windows-x64.exe --port 9100 --public-address relay.example.net:9100
```

在云安全组和 Windows 防火墙放行入站 TCP 9100。把终端输出的整行 `RCR-NODE …` 粘贴到被控端的「中继」页，点「被控端上线」，再把生成的连接码交给主控端。保留当前目录的 `rcrrelay.key`，重启后可以沿用节点接入信息。

If the desktop app reports a missing DPI entry point on an older Windows Server, use the standalone Windows relay. Run the command above with the server's public host and port, allow inbound TCP on the listening port, and paste the printed `RCR-NODE` invitation into the controlled host's Relay page.

## Linux 与树莓派中继

树莓派 3B+ 可以使用 32 位或 64 位 Raspberry Pi OS。运行 `getconf LONG_BIT` 看系统位数，然后从 [GitHub Releases](https://github.com/Computerization/RCRemote/releases/latest) 下载对应的中继。

| 系统 | 下载文件 |
| --- | --- |
| 树莓派 32 位系统（ARMv7 及以上） | `rcrrelay-linux-armv7` |
| 树莓派 64 位系统或其他 ARM64 Linux | `rcrrelay-linux-arm64` |
| x86-64 Linux | `rcrrelay-linux-x64` |

以 32 位树莓派和 SakuraFrp 为例：

1. 在树莓派上把 SakuraFrp 的 TCP 隧道指向 `127.0.0.1:9100`。记下 SakuraFrp 分配的域名和公网端口。
2. 在下载目录运行下面的命令，把 `relay.example.net:31000` 换成实际入口。若通过公网 IP 或路由器转发接入，填相应的公网地址和端口。

   ```sh
   chmod +x rcrrelay-linux-armv7
   ./rcrrelay-linux-armv7 --port 9100 --public-address relay.example.net:31000
   ```

3. 把终端输出的整行 `RCR-NODE …` 粘贴到 Windows 被控端的「中继」页，点「被控端上线」，再把生成的连接码交给主控端。

程序默认在当前目录生成 `rcrrelay.key`，也可用 `--key-file` 指定路径。保留该文件并使用同一公网入口，重启后可以继续使用原来的节点接入信息。请仅把接入信息发给你授权的被控端。

On Raspberry Pi OS, run `getconf LONG_BIT` and select ARMv7 for 32-bit or ARM64 for 64-bit. For a TCP tunnel on the same Pi, point it at `127.0.0.1:9100` and pass the tunnel’s public host and port to `--public-address`. Use the printed `RCR-NODE` invitation in the Windows host’s Relay page. Keep `rcrrelay.key` to reuse the invitation after restart.

## 旧版命令行中继

旧版命令行模式使用独立协议，适用于可信网络。将中继放在主控端、被控端都能访问的主机上。在中继主机运行：

```powershell
.\rcr-windows-x64.exe --relay-server --port 9100
```

被控端在已登录的桌面会话中运行（地址和令牌为示例，实用时换成长随机令牌）：

```powershell
.\rcr-windows-x64.exe --headless --relay relay.example.net:9100 --room MY-ROOM --token EXAMPLE-REPLACE-ME
```

主控连接框输入 **`relay://relay.example.net:9100/MY-ROOM EXAMPLE-REPLACE-ME`**。也支持 `auto://中继:端口/房间/直连地址:端口 令牌`，先尝试建立直连传输，直连传输不可用时再尝试中继；它不会在鉴权失败后悄悄退到其他目标。中继房间不是鉴权凭证；单次配对会被消费，用完后需重新运行中继模式被控端。不要将中继或被控监听无条件开放给公网。

## 连接后怎么用

- **操作**默认开启文本剪贴板同步。在任一端复制文字，到另一端直接粘贴。菜单内可关闭同步、切换仅观看、播放远端系统声音，或设置断开时锁定被控端。播放远端声音默认关闭。
- **文件**可以选择多个文件，也可以把文件拖进远控窗口。下载前，被控端可从首页「设备」打开本机共享文件夹并放入文件，主控从「文件 → 下载远端共享文件」选择。共享文件夹展示给已连接的主控，放入你希望它们下载的文件即可。收到的文件进入接收文件夹，同名文件保留原件。
- **画面**提供真彩色、刷新画面、帧率和码率目标。**屏幕**可以选单块显示器，或在多屏设备上按系统布局同时查看全部屏幕。两端均使用 v1.3.2 或更新版本时，从「画面 → 远端分辨率」直接选择被控端显示器支持的分辨率。使用全部屏幕时，先选中要调整的显示器。状态栏显示目标帧率、实际接收帧率与往返延迟。4K 和高帧率的效果随两端硬件和网络而变化。
- **全屏**可通过工具栏或 F3 切换，按 Esc 返回。远端支持鼠标长按、拖拽、横向滚轮与键盘输入。
- 首页「设备」可收藏当前连接信息并再次连接。局域网唤醒需要在设备开机时先识别网卡，并在被控端开启 Wake-on-LAN。被控更换连接码或令牌后，重新收藏即可更新连接信息。
- 自动双向剪贴板、远端声音、多屏同看和共享文件下载建议两端使用同一新版。剪贴板当前同步 Unicode 文本，文件通过「文件」菜单传输。
- 数据默认在 exe 同级 `RCRemote-Data/`，目录不可写时使用 `%LOCALAPPDATA%\RCRemote`。Windows 安全桌面上的锁屏和 UAC 需要在被控设备现场操作。

## 排查

- 画面卡顿或操作延迟：复现一小段后，收集两端 `RCRemote-Data/logs/rcr.log`。按会话编号对照采集、编码、发送、接收、解码和绘制耗时，以及会话栏的 RTT、实际帧率和当前码率。
- 本机提示监听失败：查看 `RCRemote-Data/logs/rcr.log` 及 9000–9010 端口占用。旧规则若绑定旧版 exe 的绝对路径，换目录后需在 Windows 防火墙中重新核对。
- 本机有多个网卡：确认连接码代表对方能访问的接口；必要时用实际 IP、端口及明确配置的令牌。
- 中继能连但鉴权失败：检查双方令牌、房间和配对顺序；不要用真实令牌做截图。
- 有连接无画面：两端应使用已登录的交互式 Windows 桌面；不要把 Session 0、锁屏或 UAC 当作正常采集场景。
- `--diag` 会列出本机网卡并查询外部 STUN。独立工具接受 `rcrnet --map <端口>`，会修改网关端口映射。
