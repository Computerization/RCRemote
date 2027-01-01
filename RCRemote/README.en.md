# RCRemote user guide

[简体中文](README.md) · **English** · [Project home](../README.en.md)

[Install](#windows-installation-folder) · [LAN](#lan-connections) · [Public access](#public-direct-connections) · [Relays](#relay-setup-in-the-app) · [Session controls](#using-a-session) · [Troubleshooting](#troubleshooting)

RCRemote controls Windows PCs and Macs that have enabled sharing. The Windows app listens for connections while running, including when minimized to the tray. Change the close behavior in Settings or right-click the tray icon to quit. **Connection codes contain tokens. Share them only with people you authorize.**

Windows x64 supports controller, host and relay roles. Linux x64 and macOS on Apple Silicon provide graphical controllers. Linux also has standalone relay builds. The final Intel Mac release is v1.5.0.

[RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

## Use RCU

Install [RCU](https://github.com/RulerCor/RCU/releases/latest), then run `rcu up` and `rcu open`. Choose a role under **Modules → RCRemote** on the target host.

- On Windows, get the official machine installer and select **Launch Setup**. Installation and upgrades require Windows approval and may interrupt active sessions. Open a registered client from RCU. Use Windows apps settings for machine removal. Removing Setup or rolling back an RCU plan leaves the system installation in place.
- Linux x64 and macOS ARM64 clients need a graphical session and platform permissions. Start and stop the installed module in RCU.
- Organization services and relays use separate configurations. Keep invitations, connection codes and keys out of plans. Prepare and back up native configuration on the target.

[RCU deployment guide](https://github.com/RulerCor/RCU/blob/main/docs/deployment.en.md) · [Desktop plan](https://github.com/Computerization/RCRemote/blob/main/rcu.plan.json)

## Frozen picture on a Windows controller

Update the controller to v1.8.79 or later. If the toolbar still works, select Quality → Recover picture. This clears the old picture and uses adaptive desktop delta for this connection. Your saved codec preference applies on reconnect.

If clicks fail only in elevated windows, install machine Setup v1.8.84 or later on the host and check for “Ready · Elevated-window control” in Settings.

## Windows interpolation and upscaling

Windows controllers select interpolation and upscaling automatically based on host encoding time, local decoding and presentation. Both effects run on the controller, while the network carries the encoded source video. For full-desktop hardware video, use **Control Center → Input** to override either effect or restore automatic behavior. Motion interpolation supports steady low-rate sources up to 4K and delays the latest picture by about 17 ms at 30 FPS. FSR 1 applies when the controller window enlarges the picture, up to a 4K output. The **Frame rate** page shows the remote display refresh rate and the rate of new captures when the host reports them.

For presentation alone, try **Low-latency direct presentation**, which sends full-desktop hardware-decoded video through a dedicated presentation thread. Move the pointer to the floating button or press `Ctrl+Alt+Space` to open Control Center. Unavailable modes are disabled. Hover over one to see why.

With a presentation option enabled, move the pointer to the Control Center button to reveal it, or press `Ctrl+Alt+Space` to open the controls. Opening the menu, showing the statistics panel, or displaying a notification returns the picture to standard presentation.

## Windows idle sleep and locking

Starting in v1.8.78, the desktop app and headless host request that Windows keep the system and display awake to avoid idle sleep and the lock that can follow it. This works without a connection and while minimized to the tray. Quitting releases the request without editing the power plan. Staying awake increases power use. Press Win + L to lock the PC when stepping away. Manual sleep, closing the lid, enforced lock policies, separate screen savers and lock on disconnect can still put the PC to sleep or lock it.

## Windows installation folder

Starting with v1.8.72, the Windows machine-wide installer lets you choose a folder on first install. The default is `Program Files\RCRemote`. To use another local fixed drive, enter a new folder such as `D:\RCRemote` or pass `/DIR="D:\RCRemote"`. Setup creates a protected directory for the secure desktop bridge and rejects network paths, links and folders that ordinary users can replace. Upgrades reuse the installed folder. Uninstall and reinstall to switch drives. User settings remain in `%LOCALAPPDATA%\RCRemote`.

## Windows Setup options

- **Windows seamless control** — Starting with v1.8.84, a normal launch supports Explorer drag/drop, clipboard, external FFmpeg and in-app updates. The installed service handles keyboard and mouse input for elevated windows and secure desktops, without switching launch permissions. All authorized controllers can operate elevated windows through the service.
- **FFmpeg** — Interactive installs and upgrades select FFmpeg Essentials by default when the options page first opens. You can clear it. Silent updates skip WinGet. External FFmpeg and the built-in updater still require a non-elevated session.

Upgrading retires the previous startup elevation preference and removes the separate “standard permissions” shortcut while preserving user settings and sign-in startup. Use machine Setup to update both the desktop app and service; portable copies do not install the service. Manually choosing Run as administrator still imposes Windows cross-integrity drag/drop restrictions.

## Windows lock screen, sign-in, and UAC

The v1.8.84 service automatically routes input between the ordinary desktop, elevated windows, and UAC/lock screens without quitting or reconnecting. Normal desktop capture continues through the existing capture path. Rerun machine Setup to repair a disconnected service; manual administrator restart in the tray remains a fallback when the service is unavailable.

Machine Setup configures the secure desktop service to stream the lock screen, Windows sign-in screen, and UAC administrator prompts in the existing remote session window. **Install the machine-wide Setup for v1.8.75 or later on the host.** Version 1.8.75 fixes bridge startup for desktop-app direct and organization connections, bridge connection failures under standard user permissions, and competing secure desktop frame readers across multiple windows. Updating only the controller does not fix an older host's bridge.

After installation, open RCRemote as the Windows account enrolled during Setup and check the secure desktop status in Settings:

- **Ready · Elevated-window control**: the normal-desktop input bridge is ready; the GUI can remain non-elevated.
- **Connected**: the desktop app is connected to the bridge service and awaiting desktop state.
- **Streaming secure desktop (lock / sign-in / UAC)**: the bridge is supplying secure desktop frames.
- **Service running · Disconnected**: the service has started, but the desktop app is not connected to the bridge. This does not confirm that video is available.
- **Service not installed / Service stopped / Enrollment unverified**: check that machine-wide installation completed, the service is running, and the current Windows account is the enrolled account.

Sign in with the enrolled account and open RCRemote once to publish its connection code and device identity for the Windows sign-in screen. Organization access also requires signing in to the organization service under that account. Before sign-in, sessions provide video and keyboard/mouse only; file transfer, clipboard, and audio are unavailable. After sign-in, the bridge attempts to hand the port back to the desktop app. The connection may briefly disconnect; reconnect if needed. Before relying on unattended access, verify startup sign-in, lock and unlock, and UAC interaction on the target device. An uninterrupted connection during sign-in handover is not guaranteed.

## Linux and macOS controllers

- **Linux x64** — Extract `rcr-client-linux-x64.tar.gz` and run `./rcr-client` in a desktop environment with OpenGL and glibc 2.35 or later. X11 requires `libxkbcommon-x11` (`libxkbcommon-x11-0` on Ubuntu and Debian). Use `fonts-noto-cjk` for Chinese text. Clipboard sync requires X11 or a Wayland compositor that supports the data-control protocol.
- **Apple Silicon on macOS 12 or later** — Extract the Apple Silicon ZIP and open `RCRemote.app`. The app is ad hoc signed and has yet to be notarized by Apple.
- **Intel Mac** — Updates ended with [v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip).
- Paste a Windows host’s direct or relay code on Home. Click the remote picture to send keyboard and mouse input. You can also sync text and drag files into the session. Remote audio playback is available on Windows controllers.

**Linux video acceleration** — For v1.8.50 and later, keep `librcr-video-v1-*.so` beside the executable. Install system FFmpeg libraries (libavcodec 58–62, libavutil, and libswscale) and GPU drivers. Make sure your account can use the GPU. For multiple GPUs, set `RCR_VAAPI_DEVICE=/dev/dri/renderD128` to select a render device. Desktop delta remains available without a compatible GPU or plugin. To build from source, run `cc -O2 -shared -fPIC linux_encoder.c linux_decoder.c -lavcodec -lavutil -lswscale -ldl -o librcr-video-v1-local.so` in `RCRemote/bins/app/native` and place the output beside the executable.

**View-only X11 sharing** — Run `RCR_X11_FORMAT=1920x1080@60 ./rcr-client --share-x11 --relay HOST:PORT` with zenity, FFmpeg with x11grab, and a relay that allows private rooms. The capture limit is 3840×2160 at 60 fps. The controller can select a codec and adjust the frame rate within the capture limit. Sharing requires local confirmation. Remote input and native Wayland capture are unavailable.

## Share a Mac display

Sign in on an Apple Silicon Mac running macOS 12.3 or later. Choose **Share Mac** on Home, select **LAN** or **Self-Hosted Relay**, then **Start Sharing**. Grant Screen Recording and Accessibility permissions and reopen the app if prompted. For a relay, enter a standalone node’s `RCR-NODE` invitation or the address of a relay that allows private rooms.

Copy the connection code to a Windows, Linux, or Mac controller. One controller at a time can view the primary display and send input. During a session, open **Controls → Displays** to choose a stream resolution. Options follow the original display’s pixel count and aspect ratio, with a default long-edge limit of 2560 pixels and a maximum of 3840. RCRemote keeps the Mac’s display settings and avoids upscaling. You can request up to 120 fps. Actual performance depends on refresh rate, content, video hardware, and bandwidth.

Closing the sharing panel keeps sharing active. Anyone with the LAN code can reconnect while sharing is on. Select **Stop Sharing** to disconnect and revoke the code. Starting a new relay share generates a new code. Mac hosting requires a signed-in desktop. For organization devices on the same GitHub account, choose **Enable Organization Hosting** separately under **Organization**.

## LAN connections

1. Open RCRemote on the host and select **Copy Code → LAN** on Home.
2. On the controller, paste the code into **Connect to a Device** and select **Connect**. For manual entry, use `address:port token`. The address alone cannot authenticate the session.
3. The LAN code persists after a restart when the local IP and listening port stay the same. Keep it private. To stop accepting connections immediately, quit RCRemote from the tray.
4. If Windows Firewall prompts you, allow only trusted private networks. RCRemote leaves firewall rules, including rules from earlier versions, unchanged and does not request elevation to modify them.

## Public direct connections

Controllers, hosts, and relays must support QUIC. For personal use, paste any supported connection code on the controller’s home screen.

If the host has a public address, you can connect directly using either UPnP or manual forwarding.

1. **UPnP** — Under **Remote Access → Public Direct** on Home, choose **Enable Direct**. RCRemote asks the router to map the listening port. Choose **Copy** to share the public code. Choose **Close** to remove the mapping when finished.
2. **Manual forwarding** — Forward the router’s public UDP port to the host’s listening port. Send `public-IP:port token` to the controller.

If the router lacks UPnP, the app explains the problem and suggests an alternative. Public direct access exposes the listening port to the internet. Share the code only with trusted people. Consider a relay for a stable endpoint or when you lack a public address.

## Relay setup in the app

A controller with a relay connection code can paste it directly on Home. Hosts can join a node from **Settings → Relay**.

1. **Relay operator** — Under **Settings → Relay → Run Relay**, enter the listening port and public address. Start the node and copy its invitation. A standalone relay works on older Windows systems and Linux.
2. **Host** — Under **Settings → Relay → Relay Access**, paste the invitation and select **Join Relay**. Once online, copy the relay connection code for the controller. Choose **Renew Code** to revoke an old relay code.
3. **Controller** — Paste the code under **Connect to a Device** on Home. You can cancel while connecting. Once connected, open **Controls → Input → Remote session data** to see the route and round-trip time in the lower right.

Windows restores enabled nodes and registrations when RCRemote starts and reuses existing codes. Operators can choose **Stop Node**. Hosts can choose **Leave Relay** in Relay Access.

A host joining its own node connects through the local listening port. The connection code still uses the configured public address. You can also paste a full node invitation on the Windows home screen and confirm to join. Codes generated since v1.6.3 omit spaces. The client still accepts v1.6.2 codes.

Invitations allow devices to register. Share them only with trusted hosts. The host generates a separate session token. Display and input data are encrypted between endpoints.

### Public endpoints

| Deployment | Configuration |
| --- | --- |
| Cloud VM with public IPv4 | Allow the node’s UDP port in the cloud security group and OS firewall. Use the public IP or DNS name and port of the instance. |
| Home network with public IPv4 | Forward a public UDP port to the relay computer’s listening port. Use the router’s public IP or DNS name and the external port. |
| No public IPv4, including carrier-grade NAT | Run the node on a cloud VM with a public IP or use a UDP tunnel to the node. Use the public hostname and UDP port assigned by the tunnel. |

Check reachability from a different network. Both endpoints initiate connections to the relay, so they usually need no inbound mapping. Latency depends on both paths to the node. Compare round-trip times during a session to evaluate relay locations.

## Standalone Windows relay

Deploy `rcremote-relay` through RCU CORE to an enrolled Windows x64 node. Omit `--host` when deploying to the CORE machine. [RCU deployment guide](https://github.com/RulerCor/RCU/blob/main/docs/deployment.en.md)

## Linux and Raspberry Pi relays

Install RCU on Linux x64, ARM64 or ARMv7. Run these commands from CORE.

```sh
rcu --host edge install rcremote-relay --as relay host=relay.example.net port=9100
rcu --host edge start relay
```

Allow UDP 9100 in the firewall. To migrate, stop the previous service, save the existing key as `relay.key` in the instance directory and keep the public endpoint.

## Temporary command-line relay

Temporary mode forwards QUIC sessions over UDP on trusted networks. Choose a relay computer reachable from both endpoints. In its RCRemote installation directory, run the following command.

```powershell
.\rcr.exe --relay-server --port 9100
```

On a signed-in host desktop, run the following command in the installation directory. Replace the example address and use a long random token.

```powershell
.\rcr.exe --headless --relay relay.example.net:9100 --room MY-ROOM --token EXAMPLE-REPLACE-ME
```

On the controller, enter **`relay://relay.example.net:9100/MY-ROOM EXAMPLE-REPLACE-ME`** with the corresponding address, room, and token. The `auto://relay:port/room/direct-address:port token` format tries direct QUIC first and falls back to a UDP relay. For public deployments, use a standalone relay with a node key.

## Using a session

- **Input** enables clipboard sync by default. Copy on one computer and paste on the other. The menu also offers view-only mode, remote audio playback, and locking the host on disconnect. Remote audio is off by default.
- **Direct transfers** — Drop files into the session to save them on the updated host's desktop. Duplicate names receive a number. The receipt shows the final name after verification. If no desktop is available, files go to Received.
- **Copy and paste** — With clipboard sync enabled on both Windows devices, copy files on one and paste at the destination on the other. Files shows the last transfer status and loads legacy shares on demand. For a specific folder, press Ctrl+C on the source and Ctrl+V at the destination. Update both devices to see the final name. Older hosts still save to Received.
- **Controls** lets you change quality and bitrate. **Displays** lists host display modes and lets you choose one or all monitors. **Input → Remote session data** shows the route, frame rate, bitrate, and round-trip time.
- Move the pointer to the top center of the picture to reveal the floating controls. Toggle full screen with **Full screen** or Ctrl+Alt+F11. Open Controls with Ctrl+Alt+Space. Closing the session window disconnects it.
- **Window mode** — Update the controller and a Windows host with Windows Graphics Capture to v1.9.1, then open **Windows** from the floating controls and select a running app. A teal outline identifies the remote window. Drag its local edges to resize the app within the limits it supports, and use the controller's input method to compose Pinyin and choose candidates. Select another app to open an independent view. One session supports up to four apps. **Close view** on an additional window closes that view. Use **Remote desktop** for system prompts, certain floating menus, and route changes. Windows and applications can restrict capture of protected content.
- Clipboard sync supports Unicode text and, when supported by both endpoints, screenshots. You can also send files through the **Files** menu.
- **Local data** — Windows machine-wide installs use `%LOCALAPPDATA%\RCRemote`. Portable builds use `RCRemote-Data/` beside the executable when writable, falling back to the Windows user directory above. Linux defaults to `~/.local/share/RCRemote` and accepts `XDG_DATA_HOME` as its parent. macOS uses `~/Library/Application Support/RCRemote`.

After connecting from **My Devices**, open **Controls → Routing** to see the current route. If the organization service is online and supports switching, wait for file transfers to finish before choosing direct or relay. The new route takes over the same window after authentication. A failed switch leaves the original route active.

## Controls → Video codec

- **Automatic** tries supported codecs in order of H.264, HEVC, then AV1, and falls back to desktop delta. The label shows the codec of the most recently displayed frame. If initialization or decoding fails, you can retry a supported codec without reconnecting.
- **Adaptive desktop delta** sends changed regions. Turn on 24-bit true color in the submenu. RCRemote saves this preference per device.
- **H.264, HEVC, and AV1 hardware encoding** suit motion and scrolling. Windows uses Media Foundation. Linux uses VA-API or NVIDIA NVENC/NVDEC. Macs use VideoToolbox for H.264 and HEVC encoding and AV1 decoding on compatible chips. Availability depends on the host encoder and controller decoder. Windows HEVC and AV1 controllers also need D3D11 texture presentation.
- **Lossless full RGB** preserves 24-bit color in changed regions. It works well for text, diagrams, and static screens. Rapid changes can require more bandwidth.
- **Raw pixel streaming** is an opt-in mode for a single direct session. Uncompressed 4K motion can require substantial bandwidth.

Choose a codec to switch during the session. Hover over unavailable choices for details. Check the actual stream format in transfer statistics. Desktop delta is the fallback when hardware video is unavailable.

**Video codec → Delta compression → 24-bit true color** affects adaptive desktop delta only. Hardware video uses 8-bit 4:2:0. For full color, use **Lossless full RGB** or try the H.264 4:4:4 and AVC444v2 software modes. These software modes require FFmpeg with `libx264` and an H.264 software decoder on both devices. Restart the app after installing FFmpeg. RCRemote checks `RCREMOTE_FFMPEG` or `PATH` for the executable. AVC444v2 uses RCRemote transport and cannot connect directly to RDP. Hardware acceleration can still involve data copies.

## Organization administrators

Set `admin_github_users` on the Hub to numeric GitHub account IDs. Admin access is independent of member and VIP bitrate tiers. The organization retains a single owner. Once an authenticated Hub heartbeat confirms admin or owner access, **Organization** shows **Open Management Console**. The web console uses an organization code and GitHub device authorization. The API independently checks identity, authorization expiry, and account status. The client hides the link when you leave the organization, authorization expires, or the service disconnects.

The console shows the first five items in each list. Expand or collapse longer lists as needed. Refreshes preserve the selection, and search and pagination remain available. The app shows the console link after the organization confirms admin or owner access. GitHub management sessions last 30 minutes and end when you lock the console.

## Troubleshooting

- **Lag or stuttering** — Reproduce the issue briefly and collect `logs/rcr.log` from each device’s data directory. Match session IDs and compare capture, encoding, send, receive, decoding, and texture preparation times. Check round-trip time, received frame rate, and bitrate in **Remote session data**.
- **Listener failed** — Check `logs/rcr.log` and whether ports 9000–9010 are busy. After moving installations, review Windows Firewall rules tied to an old executable path.
- **Multiple network adapters** — Make sure the connection code points to a reachable interface. If needed, enter the actual IP, port, and explicitly configured token.
- **Relay authentication failed** — Check the token, room, and pairing order at both ends. Keep real tokens out of screenshots.
- **Waiting for desktop during lock or UAC** — Confirm that the host has the machine-wide Setup for v1.8.75 or later, reopen RCRemote as the enrolled account, and check the [secure desktop status](#windows-lock-screen-sign-in-and-uac) for a bridge connection. **Service running · Disconnected** does not mean video is available. If the picture remains unavailable, note the time and status and collect `logs/rcr.log` from both devices for troubleshooting.
- **Disconnected after Windows sign-in** — Handover from the pre-sign-in bridge to the desktop app may briefly disconnect the session. Reconnect after RCRemote starts under the enrolled account. Organization connections also need the organization service connection to come back online.
- `--diag` lists local adapters and queries external STUN. The standalone `rcrnet --map <port>` command changes the gateway’s port mapping.

<details>
<summary>Archived v1.8.1 instructions</summary>

## Using v1.8.1

**Restore from the tray**

On Windows, choose the tray option when closing the main window. Click the RCRemote icon in the notification area to reopen it. The home screen shows the same app icon at the top left.

**Switch routes during a session**

After connecting to an organization device from My Devices, open Control Center → Advanced → Connection Method in the session window. The panel shows the current route. You can switch when the organization server is online and supports switching. Wait for any file transfer to finish first.

| Choice | Behavior |
| --- | --- |
| Auto | Tries a direct route first and requests a managed relay if needed. |
| Direct | Tries only reachable direct QUIC addresses and reports when none is available. |
| Relay | The organization server chooses a relay using measurements from both endpoints, node load and available bandwidth. No node address is needed. |

Keep using the original connection while the new route is being set up, or choose Cancel Switch. Once authenticated, the new route takes over the same window with the selected display, frame rate, quality and clipboard settings. Cancelling or a failed attempt leaves the original route active. Standalone code sessions and older organization servers use automatic routing.

| Page | What you can do |
| --- | --- |
| My Devices | Find your devices in the organization, connect to one or return to its open session. |
| Connect | Enter or paste a code, review the detected destination and connect. |
| This Device | Open local file folders. On Windows, also copy the host code and manage public direct access or relay registration. |

Two-device sessions, public NAT traversal, use on Mac hardware and a full cross-version upgrade still await validation for this patch.

## New in v1.8.1

**Appearance** — Desktop clients use a Material-inspired interface with light, dark and system themes. Click a device preview to enter its desktop. The three-dot menu contains device details, remote update and removal. Removing a device also revokes its sign-in.

**Virtual display on Windows x64** — On the host, open Settings and choose Configure Virtual Display. Setup includes the driver package. The first activation needs administrator approval and Windows may ask for driver approval. Off is the default. Auto adds a display when no monitor is present. A dummy plug counts as a monitor, so use the separate display mode if you plan to keep it. In Control Center, select the virtual display, then choose a resolution and target frame rate. The app matches an available refresh rate. Display refresh, captured frames and network delivery can differ. The app leaves the physical display's EDID unchanged.

**Menu help** — Open Control Center in the session window and hover over any category or option. Disabled controls explain why they are unavailable. In Quality, choose one of the first three profiles at a time.

| Option | When to use it |
| --- | --- |
| Balanced | Balances frame rate and color. |
| Data Saver | Uses standard color by default to save bandwidth. |
| Prefer Clarity | Preserves color detail and can lower frame rate when bandwidth is tight. |
| True Color | A separate switch requests richer color. Check the stats overlay for the active color mode. |
| Refresh Screen | Requests one full frame to clear stale or missing areas. |

**Paste a screenshot** — Enable clipboard sync under Operations, take a screenshot on the controller, focus the target session and paste into an app that accepts images. This also works with a screenshot copied before connecting. Windows reads PNG, DIB, DIBV5 and BMP clipboard data. Peers that both support chunking transfer large images losslessly. The host waits until the complete image is on its clipboard before pasting. If the clipboard stays busy, it skips that paste. Each background session keeps its pending copy separate from the controller’s current clipboard.

**Input and updates** — The Windows close confirmation takes exclusive input. Clicking its backdrop or pressing Esc dismisses the dialog without activating the page behind it. Typing directly after an IME commit preserves both inputs in order, including a Chinese character followed by `a`. With the new Windows updater, a failed replacement or failed startup automatically restores and reopens the previous version.

Two-device screenshot paste, Microsoft Pinyin, macOS hardware and a full cross-version upgrade still await testing.

</details>

[Project home](../README.en.md) · [Release notes](../CHANGELOG.en.md)
