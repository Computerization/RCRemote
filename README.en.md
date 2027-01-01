# RCRemote

[简体中文](README.md) · **English**

Use RCRemote on Windows, Linux, or macOS to control a Windows PC or a Mac with sharing enabled. Enter a connection code without creating an account. Connect over an encrypted LAN link or use your own relay across networks.

[Download](#download) · [Quick start](#quick-start) · [User guide](RCRemote/README.en.md) · [Release notes](CHANGELOG.en.md) · [Build from source](#build-from-source)

**RC family** · [RCU](https://github.com/RulerCor/RCU) · [RCFRP](https://github.com/RulerCor/RCFRP) · [RCPROXY](https://github.com/RulerCor/RCPROXY)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/rcremote-en-dark.webp">
  <img src="docs/images/rcremote-en-light.webp" alt="RCRemote for Linux with the connection code field on the left and local access status on the right" width="100%">
</picture>

## Download

| Platform | Download | Supported roles |
| --- | --- | --- |
| Windows x64 | **[Machine-wide installer](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe)** | Controller, host, and relay |
| Linux x64 | [Desktop app](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-client-linux-x64.tar.gz) | Controller and view-only X11 sharing with local consent |
| macOS · Apple Silicon | [Desktop app](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-client-macos-arm64.zip) | Controller and Mac host with screen sharing and remote input |
| macOS · Intel | [v1.5.0](https://github.com/Computerization/RCRemote/releases/download/v1.5.0/rcr-client-macos-x64.zip) | Final Intel release. Updates have ended. |

**Windows install location** — Starting with [v1.8.72](https://github.com/Computerization/RCRemote/releases/tag/v1.8.72), a fresh installation lets you keep the default `Program Files\RCRemote` folder or choose a new one on another local fixed drive, such as `D:\RCRemote`. Setup checks folder permissions. Upgrades keep the existing location. To change drives, uninstall and reinstall. [Setup options and folder requirements](RCRemote/README.en.md#windows-installation-folder)

**Upgrading an older installation** — Download only `rcr-windows-x64-machine-setup.exe`. For per-user installs of v1.8.52 or earlier, quit RCRemote from the tray, run the installer, and approve the administrator prompt. You can keep the old installation in place until Setup runs. After migration, use in-app updates. RCRemote uses the `.sha256` and `.manifest` files for verification and automatic updates.

On Linux x64, extract the archive and run `./rcr-client` on a desktop with OpenGL. On Apple Silicon, extract and open `RCRemote.app` on macOS 12 or later. The app is ad hoc signed and has yet to be notarized by Apple. [System requirements and video acceleration](RCRemote/README.en.md#linux-and-macos-controllers)

## Deploy with RCU

[RCU CORE](https://github.com/RulerCor/RCU/blob/main/docs/deployment.en.md) manages the `rcremote` desktop client, `rcremote-hub` organization service and `rcremote-relay` standalone relay. One multi-host plan can install and start the server roles on the CORE host and enrolled RCU nodes. Starting with RCRemote v1.9.8, dedicated organization servers and relays require RCU v0.2.0 or newer at launch. RCU can also stage the desktop installer.

```sh
rcu up
rcu install rcremote
rcu open
```

On Windows x64 select **Launch Setup** or run `rcu setup rcremote` and approve the Windows prompts. Removing Setup in RCU keeps the installed client. On Linux x64 and macOS ARM64, run `rcu start rcremote` in a graphical session. Prepare server configuration before starting a service.

[Descriptor](https://github.com/Computerization/RCRemote/blob/main/rcu.json) · [Disabled desktop plan](https://github.com/Computerization/RCRemote/blob/main/rcu.plan.json) · [Organization service and relays](RCRemote/bins/hub/README.md)

## Quick start

1. On the Windows PC you want to control, open RCRemote and select **Copy Code → LAN**. Across networks, [set up a relay](RCRemote/README.en.md#relay-setup-in-the-app) and choose **Standalone Relay**. On a Mac, select **Share Mac**, grant the requested permissions, and [start sharing](RCRemote/README.en.md#share-a-mac-display).
2. On your other computer, paste the code into **Connect to a Device** and select **Connect**. If you paste this computer’s own code, RCRemote prompts you for the other device’s code.
3. Click the remote desktop to send keyboard and mouse input. Each session opens in a separate window so you can connect to other devices from Home. Close a session window to disconnect.

**Connection codes contain access tokens. Share them only with people you authorize.** The first time you close the main window on Windows, choose whether to quit or minimize to the tray. The app still accepts connections in the tray. Change this behavior in Settings.

## Session features

- **Windows secure desktop** — View the lock screen, sign-in screen, and UAC in the existing session window. The host needs machine-wide Setup v1.8.75 or later and must run under the enrolled account. Handover after Windows sign-in may briefly disconnect the session. [Setup, status, and limitations](RCRemote/README.en.md#windows-lock-screen-sign-in-and-uac)
- **Displays and video** — Switch to full screen or view one or all displays. Adjust frame rate, codec, and true color in **Controls**. Open **Input → Remote session data** to see frame rate, bitrate, and latency.
- **Clipboard, files, and audio** — Copy text and screenshots in either direction when both devices support it. Drop files into a session to save them on the updated host’s desktop with automatic numbering for duplicates. On Windows, copy and paste files between devices. Windows controllers can play remote audio.
- **Devices and accounts** — Sign in with GitHub from the top right if you want to use an account. RCRemote copies the device code and opens the authorization page. After joining an organization, choose an online device in **My Devices** to connect directly or through a managed relay.
- **Appearance and updates** — All three desktops share an egui interface with light, dark, and system themes. On Windows, manage startup and updates in Settings. The app checks for updates at launch and every four hours by default. Confirm to download and restart, or choose **Later** to update from Settings.

## Relays and organizations

| Component | Download | Setup |
| --- | --- | --- |
| Standalone Windows relay | [Windows x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-windows-x64.exe) | [Legacy Windows support](RCRemote/README.en.md#standalone-windows-relay) |
| Standalone Linux relay | [x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-x64) · [ARM64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-arm64) · [ARMv7 (32-bit)](https://github.com/Computerization/RCRemote/releases/latest/download/rcrrelay-linux-armv7) | [Linux and Raspberry Pi](RCRemote/README.en.md#linux-and-raspberry-pi-relays) |
| Organization Hub | [Linux x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrhub-linux-x64) · [Windows x64](https://github.com/Computerization/RCRemote/releases/latest/download/rcrhub-windows-x64.exe) | [Deployment guide in Chinese](RCRemote/bins/hub/README.md) |

On Windows, open **Settings → Relay** and select **Relay Access** or **Run Relay**. RCRemote restores enabled nodes and registrations on launch and reuses their codes. Direct sessions have no bitrate cap. Organizations set bitrate presets and allocate relay bandwidth based on node load and capacity.

Enter a shared RCU organization code or a native RCRemote join code in **Organization**, then authorize access. **Organization** then replaces **Standalone Relay** under **Copy Code**. Organization device codes identify online devices your account can already access. They grant no new permissions. Copying device codes requires Hub and client v1.8.56 or later. [Publish a shared RCU organization code](https://github.com/RulerCor/RCU/blob/main/docs/deployment.en.md#publish-a-shared-organization-code)

**Network compatibility** — Since v1.6.2, LAN, public direct, and relay sessions all use UDP + QUIC. Upgrade older TCP controllers, hosts, and relays together. Keep your relay key and address and allow UDP on the advertised port in your cloud firewall, router, or tunnel. Once a peer replies over UDP, RCRemote can show its version and assess compatibility using the protocol and encryption settings.

## Build from source

The desktop build links precompiled RCRemote video components in `RCRemote/bins/app/native/core`. These include motion estimation, interpolation, frame scheduling and workload selection. The repository includes the binaries for Windows x64 (MSVC), Linux x64 (GNU) and macOS (Apple Silicon and Intel). Building requires no private repository access. AMD FSR 1 retains its original license.

On Windows x64, install the Rust MSVC toolchain, MSVC Build Tools, and the Windows SDK. The build produces `target/release/rcr.exe`.

```powershell
cargo build --release --locked -p rcr
```

Use this command to build the controller on Linux or macOS.

```sh
cargo build --release --locked -p rcr-client
```

Set `RCR_GITHUB_CLIENT_ID` at build time to use your own GitHub OAuth app. Enable Device Flow in that app's settings.

[Full release notes](CHANGELOG.en.md) · [All releases](https://github.com/Computerization/RCRemote/releases)
