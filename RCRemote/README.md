# RCRemote 使用说明

RCRemote 用于控制 Windows 电脑。Windows 便携版打开后会监听入站连接，退出时会停止监听。点击 × 缩到托盘会继续接受连接。可从「设置 → 关闭窗口时」更改这一行为，或右键单击托盘图标退出。连接码含令牌，只交给你授权的人。

## Linux 和 macOS 主控端

- **Linux x64** 下载并解压 `rcr-client-linux-x64.tar.gz`，在桌面环境下运行 `./rcr-client`。需要 OpenGL 和 glibc 2.35 或更新版本。在 X11 上需要 `libxkbcommon-x11`（Ubuntu 和 Debian 的包名为 `libxkbcommon-x11-0`）。中文字体可使用系统的 `fonts-noto-cjk`。剪贴板需要 X11，或支持 data-control 协议的 Wayland 合成器。
- **Apple Silicon（macOS 12 或更新版本）** 下载 Apple Silicon 的 ZIP，解压后打开 `RCRemote.app`。安装包使用临时签名，尚未经过 Apple 公证。
- **Intel Mac** 已停止更新，v1.5.0 是最后一版。[下载 Intel Mac v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip)
- 主控端首页支持粘贴 Windows 被控端生成的直连或中继连接码。连接后点击画面即可发送键鼠输入，也可同步文本剪贴板和拖入文件。被控端使用 Windows 图形版，音频播放适用于 Windows 主控端。

## 局域网直连

1. 被控端运行 `rcr-windows-x64.exe`，在首页「本机远程访问 → 局域网直连」复制连接码。
2. 主控端在首页「连接远端设备」粘贴并连接。手工输入使用 `地址:端口 令牌`，只有地址无法鉴权。
3. 本机 IP 和监听端口相同时，重启会沿用原来的局域网连接码。需要撤销旧码时，从「本机选项」手动更换。已连接的会话可以继续使用。
4. 若 Windows 弹出防火墙提示，只允许你信任的专用网络。新版不自动提升权限、不替你新增或删除防火墙规则；旧版规则也不会被新版改动。

## 公网直连

被控端有公网地址时，不需要中继也能直连，两条路都可用：

1. **路由器支持 UPnP**：首页「本机远程访问 → 公网直连」点「开启公网直连」。程序请路由器把监听端口映射到公网，成功后点「复制公网连接码」发给主控端。不再需要时点「关闭」撤回映射。
2. **手动转发**：在路由器把公网 TCP 端口转发到本机监听端口，再把 `公网IP:端口 令牌` 发给主控端。格式与局域网相同，只是地址换成公网地址。

路由器不支持 UPnP 时，界面会说明原因和替代做法。公网直连把监听端口暴露在公网上，只发给信任的人；需要长期稳定或没有公网地址时用中继。

## 图形界面中继

中继不需要单独开启，首页「本机远程访问」里直接有「接入中继」。已经拿到对方中继连接码的主控端，可在首页粘贴并连接。

1. **中继节点**在「设置 → 管理中继节点」填写监听端口和公网地址，启动后复制节点接入信息。旧版 Windows 或 Linux 可运行独立中继。
2. **被控端**从首页「本机远程访问」进入「接入中继」，粘贴节点接入信息，再点「接入中继」。上线后复制中继连接码发给主控端。重启后重新接入同一个节点会沿用保存的连接码，需要撤销旧码时可以点「更换中继连接码」。
3. **主控端**在首页「连接远端设备」粘贴中继连接码。连接时可以取消。连接后在底部查看「中继」和 RTT。

本机接入自己运行的节点时会走本地监听端口，发给主控的连接码仍使用填写的公网地址。在首页连接框填入完整的节点接入信息并点击「连接」，程序会把信息带入接入表单，供你确认。

接入信息允许登记设备，只发给你信任的被控端。远程会话的连接令牌由被控端另行生成，画面和控制数据在两端之间加密。应用会记住配置，重新打开后可手动启动节点。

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

在云安全组和 Windows 防火墙放行入站 TCP 9100。把终端输出的整行 `RCR-NODE …` 粘贴到被控端的「本机远程访问 → 接入中继」，再点「接入中继」，再把生成的连接码交给主控端。保留当前目录的 `rcrrelay.key`，重启后可以沿用节点接入信息。

If the desktop app reports a missing DPI entry point on an older Windows Server, use the standalone Windows relay. Run the command above with the server's public host and port, allow inbound TCP on the listening port, and paste the printed `RCR-NODE` invitation into the relay access screen on the controlled host.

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

3. 把终端输出的整行 `RCR-NODE …` 粘贴到 Windows 被控端的「本机远程访问 → 接入中继」，再点「接入中继」，再把生成的连接码交给主控端。

程序默认在当前目录生成 `rcrrelay.key`，也可用 `--key-file` 指定路径。保留该文件并使用同一公网入口，重启后可以继续使用原来的节点接入信息。请仅把接入信息发给你授权的被控端。

On Raspberry Pi OS, run `getconf LONG_BIT` and select ARMv7 for 32-bit or ARM64 for 64-bit. For a TCP tunnel on the same Pi, point it at `127.0.0.1:9100` and pass the tunnel’s public host and port to `--public-address`. Use the printed `RCR-NODE` invitation in the relay access screen on the Windows host. Keep `rcrrelay.key` to reuse the invitation after restart.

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
- **文件**可以选择多个文件，也可以把文件拖进远控窗口。下载前，被控端可从首页「本机选项」打开本机共享文件夹并放入文件，主控从「文件 → 下载远端共享文件」选择。共享文件夹展示给已连接的主控，放入你希望它们下载的文件即可。收到的文件进入接收文件夹，同名文件保留原件。
- **画质**提供真彩色、刷新画面、帧率和码率目标。**屏幕**可以选单块显示器，或在多屏设备上按系统布局同时查看全部屏幕。被控端使用 v1.3.2 或更新版本时，从工具栏「分辨率」直接选择被控端显示器支持的分辨率。使用全部屏幕时，先选中要调整的显示器。状态栏显示目标帧率、实际接收帧率与往返延迟。4K 和高帧率的效果随两端硬件和网络而变化。
- **全屏**可通过工具栏或 F3 切换，按 Esc 返回。远端支持鼠标长按、拖拽、横向滚轮与键盘输入。
- 首页「收藏设备」可收藏当前连接信息并再次连接。局域网唤醒需要在设备开机时先识别网卡，并在被控端开启 Wake-on-LAN。被控更换连接码或令牌后，重新收藏即可更新连接信息。
- 自动双向剪贴板、远端声音、多屏同看和共享文件下载建议两端使用同一新版。剪贴板当前同步 Unicode 文本，文件通过「文件」菜单传输。
- 数据默认在 exe 同级 `RCRemote-Data/`，目录不可写时使用 `%LOCALAPPDATA%\RCRemote`。Windows 安全桌面上的锁屏和 UAC 需要在被控设备现场操作。

## 外观与说明

外观默认跟随 Windows 的深浅色设置，也可以在「设置 → 外观」固定为浅色或深色。设置页每行右侧的圆形问号会展开该项的说明。系统开启「减少动态效果」时，界面动效全部关闭。

## 排查

- 画面卡顿或操作延迟：复现一小段后，收集两端 `RCRemote-Data/logs/rcr.log`。按会话编号对照采集、编码、发送、接收、解码和绘制耗时，以及会话栏的 RTT、实际帧率和当前码率。
- 本机提示监听失败：查看 `RCRemote-Data/logs/rcr.log` 及 9000–9010 端口占用。旧规则若绑定旧版 exe 的绝对路径，换目录后需在 Windows 防火墙中重新核对。
- 本机有多个网卡：确认连接码代表对方能访问的接口；必要时用实际 IP、端口及明确配置的令牌。
- 中继能连但鉴权失败：检查双方令牌、房间和配对顺序；不要用真实令牌做截图。
- 有连接无画面：两端应使用已登录的交互式 Windows 桌面；不要把 Session 0、锁屏或 UAC 当作正常采集场景。
- `--diag` 会列出本机网卡并查询外部 STUN。独立工具接受 `rcrnet --map <端口>`，会修改网关端口映射。
