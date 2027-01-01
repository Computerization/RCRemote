# RCRemote release notes

[简体中文](CHANGELOG.md) · **English** · [Project home](README.en.md)

Each entry describes the features and limitations at the time of release. See the [user guide](RCRemote/README.en.md) for current behavior.

## v1.9.26

- Controls now separate video effects, session settings and file transfers. The performance overlay is under Frame rate.
- Windows controllers enable motion interpolation and FSR 1 upscaling by default. Unavailable controls explain their requirements.
- Send files and open the received files folder directly. Clipboard and manual transfers coordinate access, clean up cancelled downloads and report more specific errors.

## v1.9.25

- Fixed Windows virtual display flicker when automatic interpolation changes the stream rate. With both ends updated, the display follows the selected refresh rate while streaming can adapt independently.

## v1.9.24

- The device home shows two columns of desktop previews. Select a preview to connect, or use the menu beside its name and status.
- Windows desktop and app streams report standard cursor shapes, including text, link and resize pointers. Mac sharing excludes the cursor from video and reports common cursor shapes where available.
- Scroll over an inactive remote view when the OS delivers hover scrolling. Keyboard, IME and clipboard follow focus. View-only sessions block remote input.
- Windows app capture recovers static content after resizing and checks texture bounds.

## v1.9.23

- The home screen separates connecting to another device from sharing this computer. Desktop previews and direct connection actions stay together.
- Settings group general, remote access and interface controls on larger windows. Compact layouts retain full control widths.
- The desktop build now uses precompiled motion and video scheduling components.

## v1.9.22

- **Desktop interface**　Material-inspired navigation, connection forms, settings, administration and Control Center with consistent focus and selection states in light and dark modes.
- **Devices**　Enter the desktop directly from a landscape preview. Device actions, account menus and Control Center use full-row choices with icons.
- **Windows x64 virtual display**　Setup includes an optional driver. Choose Off, Auto when headless or Always add a separate display. First use requires administrator rights and Windows driver approval. The selected virtual display follows the resolution and target frame rate within available modes.

## v1.9.21

- **Windows motion interpolation.** Preserve whole pixels for integer motion and resample confirmed half-pixel translations. Check neighboring motion and color agreement. Occlusions and uncertain matches fall back to the latest real picture to reduce ghosting during window drags.
- **Presentation and load.** Recheck incoming frames and deadlines before presenting synthetic frames. Reduce motion-search overhead on HD inputs. Interpolation stays on the viewer. Very slow motion can advance in one-pixel steps.

## v1.9.20

- **Device tiles.** The full wallpaper keeps its aspect ratio. The monitor icon and name sit at the upper left. Offline tiles turn gray. Click a tile to connect or use the three-dot menu for device information, remote updates and removal.
- **Device information.** Account and software version now appear in a larger, higher-contrast dialog. Removal has a separate confirmation.
- **HD wallpapers.** Updated Windows hosts, Hub and viewers support previews up to 960 pixels on the long edge. Older versions retain a smaller preview. Only the wallpaper is shared, never the contents of open windows.

## v1.9.19

- **Device management.** Open Manage on an online or offline device card to check the device ID, last activity, system, CPU, GPU, memory and hosting capability. Windows also reports its display mode.
- **Remove and sign out.** Confirm the specific registration to revoke its organization access. Updated clients sign out of the matching RCRemote account on their next sync. A presence change requires a fresh confirmation. The current device and other accounts are protected.
- **Compatibility.** Management requires Hub v1.9.19 or later. Clients report a hardware summary to the organization service. Offline cards use the last stored configuration. Removed legacy clients lose organization access.

## v1.9.18

- **Controls.** The menu adapts to window size and dock position, with compact rows and scrolling for small windows.
- **Windows motion interpolation.** The statistics overlay now works with direct presentation. Steady low-rate streams can generate up to three frames per pair using a shared motion field. The panel separates received, submitted and generated frame rates. Visible results depend on refresh rate, motion and GPU load.
- **Desktop transitions.** The controller briefly retains the last ordinary desktop picture while switching to UAC. Input stays suspended during the transition and Windows still handles consent on its secure desktop.
- **Host updates.** With both ends updated, an in-app Windows installation signals the controller to hold the picture and show an animated notice. Eligible connections can wait up to three minutes for the host to return.

## v1.9.17

- **Automatic video workload.** Windows controllers use negotiated hardware video, host encoding time and local presentation to schedule interpolation and upscaling. Sustained host encoder pressure can temporarily lower the send target so a capable controller can interpolate. Both effects allow manual overrides.
- **Windows motion interpolation.** You can enable it during remote input with sources up to 4K. It presents real frames directly when the incoming cadence is too fast or irregular to interpolate.
- **Windows source cadence.** Single-display hardware video follows the remote display's refresh rate when it is below the target, reducing repeated frames. The Frame rate page shows remote refresh and new captures per second.
- **Windows DXGI capture.** During a display mode change, the capture dimensions and texture are validated before encoding.
- **FSR 1 upscaling.** Control Center explains when upscaling applies and how a lower remote resolution and a larger controller window can make it available.

## v1.9.16

- **Window drag.** Dragging the center seam below a custom title bar moves the local window. The press, movement, and release stay on the controller.
- **Windowed typing on Windows controllers.** Text follows the controller's keyboard layout and IME. Only committed text is sent to the remote window. Backspace, arrow keys, shortcuts, and clipboard actions remain available.

## v1.9.15

- **Control Center.** The floating button is larger and has a bright ring with a dark outline. Video modes such as motion interpolation and upscaling are disabled when unavailable in the current session. Hover over a disabled mode to see why.
- **Windows low-latency direct presentation.** The Input section can send full-desktop hardware-decoded video through a dedicated presentation thread. It is off by default. Opening Control Center or showing a notification returns to standard presentation.

## v1.9.14

- **Windows motion interpolation.** In **View only**, generate intermediate frames for steady low-frame-rate hardware video up to 1440p. Interpolation starts fresh after a long gap or screen change.
- **Windows FSR 1 upscaling.** AMD FidelityFX Super Resolution 1 enlarges hardware-decoded video up to 4K. Both features are off by default and pause while session controls or notifications are visible.

## v1.9.12

- **Windows frame pacing.** The capture thread uses its own high-resolution timer. After a stall, video resumes at its configured interval to avoid sending frames too close together.
- **Windows display modes.** Resolution changes favor refresh rates that meet the session frame-rate target. Reselecting the current resolution can also raise its refresh rate. The viewer updates its viewport once capture produces a frame at the requested size.
- **Windows hardware presentation.** The viewer waits for a swap-chain slot and presents the latest available frame. **View only** offers **Sync to display refresh**. Local logs now include capture intervals, reuse counts, and presentation intervals.

## v1.9.11

- Join from **Organization** with the same RCU organization code as RCFRP. Complete the usual GitHub sign-in and organization authorization.

## v1.9.10

- **My Devices**　The Windows wallpaper fills the right half of each device card inside its border. Offline devices stay in place and are dimmed. Wallpaper sharing requires the updated organization service and is limited to devices on the same GitHub account.
- **Notifications**　Connection progress, organization outages, and relay feedback appear above the interface without moving controls or intercepting clicks.

## v1.9.9

- **My Devices.** Devices on the same GitHub account stay in the list and appear dimmed when offline. Update the Hub and clients, then enable primary-display previews in the Windows host's device profile. The preview fills the right half of the card.
- **Organization service.** The device list shows an error when the organization service fails to respond and hides the connection status when the service is reachable.

## v1.9.8

- The dedicated organization Hub and relay start through RCU CORE 0.2.0 or later. Deploy them to the CORE host or an enrolled node.

## v1.9.7

- **Windows background updates.** The secure desktop service can use the enrolled user's Windows proxy to verify the GitHub release manifest. It reuses the staged installer after checking its SHA-256, avoiding a second download. If an older client cannot complete this background update, run the official installer in place.
- **Organization management.** The native management page shares the organization sync HTTPS connection pool. This reduces failures when opening management while the organization is online.

## v1.9.6

- **Organization management.** Administrators on Windows, macOS, and Linux can manage members, devices, sessions, relays, policies, and diagnostics using their current organization sign-in. The new Hub removes the web console. Update both the client and the Hub to use the native management page.
- **Windows AV1 self-test.** The probe follows the encoder's input stride and buffer requirements. It grows the output buffer and retries when the media transform needs more space.

## v1.9.5

- **Move windows.** Drag from the lower half of the app title bar's center to move its local view. App menus, caption buttons, and the floating controls stay usable.
- **Resize windows.** The controller sends the latest size while you drag and checks the resulting picture after you release. If the app constrains its size, the view adjusts its frame to the actual picture.
- **Restore windows.** Additional views pause when the remote app temporarily hides and resume when it reappears. Untitled transient popups stay off the mirrored view while the main window remains interactive.

## v1.9.4

- **Organization management.** Windows and macOS clients show an in-app console in the account menu and organization page for online administrators. After GitHub admin authorization, administrators can manage users, devices, relays, sessions, policies, and audit records inside RCRemote. The Linux client opens the console in a browser.
- **Windows updates.** The machine-installed client stays open while the update is prepared in the background. Setup closes it when ready, and the update helper verifies the new version and reopens RCRemote.

## v1.9.3

- **Move windows.** Drag the middle of an app's title bar to move its view on the controller. The app menus and caption buttons at either end remain usable.
- **Resize windows.** Drag a view's edge to resize the app on the host. A maximized app restores to a regular window before matching the requested size. This works in both the main view and additional windows.
- **Window video and clicks.** Hardware video aligns odd window dimensions for encoders such as HEVC while using the actual window size for input. Fixed a timing issue that could drop a click before the Windows input service finished moving the pointer.

## v1.9.2

- **Window cursors** — With both devices updated, a remote app can change the controller cursor to a resize arrow, text caret, hand, wait indicator, or other standard shape, even while the mouse is stationary. Local window edges indicate the resize direction during a drag.
- **System prompts** — Window mode opens a separate secure desktop window for Windows UAC and sign-in, then returns to the remote app. The host needs the installed RCRemote secure desktop service.
- **Windows automatic updates** — Once this version is installed and automatic updates are enabled, the machine installation can use its installed service for later updates, including startup checks and rollback. Upgrading an older installation to this version still requires administrator approval once.

## v1.9.1

- **Window controls** — A teal outline identifies the remote app, which keeps its own title bar. Drag a local window edge to request a resize on the host. The window picture shows the controller pointer.
- **Chinese input** — Window mode uses the controller's input method. Pinyin and candidates appear near the insertion point, and confirmed text goes to the remote app.
- **Multiple windows** — With both devices updated, one session can show up to four Windows apps at once. Additional windows have independent local views that can be resized or closed individually.
- **Session controls** — The draggable controls stay visible. The collapsed icon identifies the desktop, an app window, or a waiting state. Open it to switch windows or enter full screen.

## v1.9.0

- Session video fills the window. Controls, window selection, and full screen share an auto-hiding dock at the top center. Closing the session window disconnects it.
- With an updated Windows host that supports Windows Graphics Capture, open Windows and select a running app. Use it in the standalone session window with mouse, keyboard, and clipboard, and return to the full desktop from the same menu.

## v1.8.82

- **Video recovery** — The Windows controller keeps the last good picture during a gap in the current screen's video stream and resumes when the recovery keyframe arrives.
- **File paste** — With both Windows devices updated, the controller can resend files during the same paste if the remote clipboard entry expired. It sends the paste shortcut after the host confirms the clipboard is ready.
- **File drag and drop** — Windows Machine Setup adds a Start menu shortcut named “RCRemote (standard permissions)” for dragging files from File Explorer. When running as administrator, choose files through “Files → Send to remote desktop…”.

## v1.8.81

- **Video codec** — Automatic selection prefers H.264, then falls back to HEVC, AV1, and desktop delta in that order.

## v1.8.80

- **Windows administrator access** — Machine Setup selects the startup UAC prompt by default. When an administrator with a split token opens the desktop app normally, approving UAC lets all authorized controllers interact with elevated windows. Cancel to run with normal permissions.
- **FFmpeg** — Interactive installs and upgrades select FFmpeg Essentials by default when the options page first opens. You can clear it. Silent updates skip WinGet. External FFmpeg and the built-in updater still require a non-elevated session.

## v1.8.79

- **Windows controller** — Clear the previous image when switching desktops, even at the same resolution. Monitor completed presentations and recover from H.264 texture timeouts, stalled readback and missed refresh notifications.
- **Manual recovery** — If the toolbar responds but the picture stops updating, select Quality → Recover picture. This requests a fresh image and switches the current connection to adaptive desktop delta without reconnecting.
- **Installer windows** — On the normal desktop, the host can warn the controller when a click targets an elevated window while RCRemote runs without elevation. RCRemote does not elevate automatically.

## v1.8.78

- **Stay awake while idle** — The Windows desktop app and headless host request that the PC and display stay awake, including while minimized to the tray. The request ends on exit. Manual locking and enforced Windows lock policies still apply.
- **Video recovery** — After standby or a desktop switch, the host tries GDI if DXGI fails to deliver a first frame within 1.2 seconds, even without mouse activity. The controller switches only once a new frame is available.

## v1.8.77

- **Elevated windows** — On Windows machine installs, administrators with a split UAC token can choose “Restart as administrator” in the tray. Approval disconnects current sessions. All authorized users can control elevated windows after reconnecting. Quit and launch normally when done.
- **Input feedback** — The controller warns when Windows rejects input. Separate messages identify decoder stalls and capture recovery.
- **Capture recovery** — When the Windows cursor moves continuously during remote control but DXGI returns neither desktop nor pointer updates, the host tries GDI temporarily and retries DXGI.

## v1.8.76

- **Direct transfers** — Drop files into the session to save them on the updated host's desktop. Duplicate names receive a number. The receipt shows the final name after verification. If no desktop is available, files go to Received.
- **Copy and paste** — With clipboard sync enabled on both Windows devices, copy files on one and paste at the destination on the other. Files shows the last transfer status and loads legacy shares on demand.
- **Video recovery** — When a Windows hardware encoder rejects a texture, the host restarts desktop capture and signals a new video epoch to the controller.

## v1.8.75

- **Sign-in screen and UAC** — Fixed secure-desktop bridge startup for desktop-app direct connections and organization connections, which could remain on “Waiting for desktop” during lock screens or administrator prompts. Install this version's machine-wide Setup on the host and run the app as the enrolled Windows account.
- **Standard-user connections** — Query the SYSTEM bridge's session through its named pipe so ordinary users are not rejected for lacking access to the system process. SYSTEM ownership and Windows session checks remain enforced.
- **Multiple views** — Each remote view reads secure-desktop frames independently, so controllers and monitor windows no longer consume one another's screen updates.

## v1.8.74

- **HEVC and AV1** — Codec switches retain the decodable frame sequence and allow time for out-of-order video packets to arrive. When video keeps arriving without decoded output, Windows can retry the same codec with pixel readback. If output still stalls, the app follows the session's codec fallback policy.
- **Organization video diagnostics** — An updated Hub can correlate codec switches, keyframe delivery, and decoding across both endpoints. Reports include incoming packets before the first picture, queue recovery causes, and native error codes. Older Hubs continue to receive the numeric fields they support.

## v1.8.73

- **Windows secure desktop** — After machine installation and one launch by the enrolled account, try connecting to the Windows pre-login screen, lock screen and UAC. Before sign-in, only video and keyboard/mouse are available. Handover may briefly disconnect; verify on the target device.

## v1.8.72

- **Windows installation folder** — On a fresh machine-wide install, keep the default folder or choose a new one on another local fixed drive, such as `D:\RCRemote`. Setup checks folder permissions. Upgrades keep the existing location. To switch drives, uninstall and reinstall.

## v1.8.71

- **Same-window recovery** — When the desktop is temporarily unavailable, RCRemote keeps the session open and hides stale statistics. Video resumes in the same window. The external RDP option from v1.8.70 has been removed.
- **Connect when ready** — For a same-account device awaiting Windows sign-in, open a session window and wait up to five minutes. Once the regular desktop is online, the app requests a connection through the usual authorization flow. Close the window to cancel. This feature does not show the protected Windows sign-in screen or accept a PIN.

## v1.8.70

- **Classic layout** — The two-card home screen, device list, settings and session controls return to the v1.8.65 layout. Clicks still commit on release, dragging out cancels them and Setup closes the installed client before upgrading.
- **Windows sign-in** — On a Windows controller, check the destination and open Windows Remote Desktop for a device awaiting sign-in or a paused interactive session. This requires an RDP-enabled, directly reachable host and an authorized account. The separate window may lock the local desktop. It does not use RCRemote relays or interact with the original sign-in screen or UAC prompt.

## v1.8.69

- **Desktop colors** — The three-color header strip returns on Windows, macOS and Linux. Yellow highlights primary actions, ice blue indicates selections, mint marks an online organization connection and amber flags active remote control of this device. Light, dark and system modes remain available.

## v1.8.68

- **Windows Setup and updates** — Windows Setup asks the installed desktop client to exit before replacing files, including when minimized to the tray. If an older client does not exit in time, Setup closes it forcibly. Active sessions will disconnect.

## v1.8.67

- **Connections and devices** — The home screen separates outbound connections from access to this device. Enter a code immediately on launch, or check device status and available actions on the organization dashboard.
- **Interaction feedback** — Settings show keyboard focus and switch feedback. Drag off a pressed button before releasing to cancel. Notifications float above the content and respect the system's reduced motion preference.

## v1.8.65

- **File transfer** — Drop regular files from your file manager onto the session window to send them to the Windows host's Received folder. With file clipboard support and clipboard sync enabled on both Windows devices, you can also copy and paste files in either direction.
- **Remote session data** — The lower-right session data panel shows the route, frame rate, bitrate, and latency while passing pointer and scroll input to the remote desktop.

## v1.8.64

- **Apple Silicon hosting** — Mac hosting is available over LAN, standalone relay, and organization sessions after granting Screen Recording and Accessibility access. Enable organization hosting separately to accept connections from devices using the same GitHub account. HEVC hosts schedule capture to reduce input feedback latency.
- **Windows HEVC and AV1** — If D3D11 texture presentation times out after hardware decoding, the client can recover from a keyframe using NV12 readback while keeping the selected codec and resolution. AV1 support is advertised only after the decoder successfully produces a test frame.

## v1.8.62

- **Leave an organization** — The client clears local organization credentials and ends organization sessions immediately while keeping personal GitHub sign-in. When the Hub is reachable, the client signs out the old organization session in the background.

## v1.8.60

- **Windows update recovery** — When Setup fails and reopens the previous version, the app identifies the failed stage. Settings offers a manual check and a Setup download. Automatic checks resume on the regular schedule after recovery.

## v1.8.58

- **Organization device diagnostics** — When organization diagnostics are enabled, admins can inspect codec probe stages, GPU model identifiers, error codes, fallbacks and log records by device. Log reporting is available on Windows, macOS and Linux, with additional Media Foundation diagnostics on Windows. Update both Hub and clients. [Diagnostic fields and retention](RCRemote/bins/hub/README.md#组织性能诊断)

## v1.8.57

- **Codec recovery** — Windows polls GPU output asynchronously. HEVC and AV1 can recover from transient errors. Retry a supported codec in Control Center without reconnecting.
- **Update troubleshooting** — If an older client downloads an update but Setup never starts, exit RCRemote and run the [machine installer](https://github.com/Computerization/RCRemote/releases/latest/download/rcr-windows-x64-machine-setup.exe) without uninstalling first.
- **Windows UAC secure desktop** — Machine-wide Setup configures the service. Settings shows its status and connection separately. A running service does not mean the client is connected. While disconnected, respond to UAC prompts on the host.
- **Desktop updates and administration** — Repeated solid tiles can reuse encoded data within a batch. The device list refreshes session indicators only when counts change. History loads the newest groups first, up to 500.
- **Video codecs** — Automatic mode prefers HEVC, then tries AV1 and H.264 when supported by both endpoints, and falls back to desktop deltas. Lossless deltas and direct raw pixels can preserve full RGB.
- **Full-chroma software video** — Optional H.264 4:4:4 and AVC444v2 modes use CPU encoding and decoding via a separately installed FFmpeg executable. Both endpoints currently need FFmpeg with `libx264` and the H.264 software decoder. 6.1.1 is the earliest tested version. Restart RCRemote after installing the dependency. RCRemote probes support using the executable specified by `RCREMOTE_FFMPEG` or found on `PATH`. External FFmpeg is available in standard user processes.
- **AVC444v2 scope** — AVC444v2 reconstructs full chroma from two H.264 4:2:0 components using the RDP chroma layout. The components travel over RCRemote's own transport. RDP clients and servers cannot connect directly.
- **Windows GPU** — Compatible configurations can use D3D11 textures for hardware video and presentation. Color conversion and steps such as copying to the swap chain still require GPU work or copies, so end-to-end zero copy is not guaranteed.
- **Linux GPU** — Compatible VA-API decoders can export NV12 frames as DMA-BUF for presentation through EGL/OpenGL. The controller uses CPU pixels when export or import is unavailable. X11 sharing still captures on the CPU and can feed a supported hardware encoder.
- **macOS GPU** — On Apple Silicon, the controller can retain VideoToolbox IOSurface frames. Metal converts supported NV12 frames to BGRA for CGL/OpenGL presentation, and CGL can import compatible BGRA surfaces directly. The controller uses CPU pixels when the graphics path is unavailable.

## v1.8.52

- Automatic video selection prefers HEVC, then compatible AV1 or H.264, with desktop-delta fallback. Control Center shows the active codec, format descriptions and endpoint support. The 24-bit true color option moved to **Video codec → Delta compression**.
- Windows supports AV1 hardware encoding through Media Foundation and D3D11 decoding. The Linux plugin supports AV1 via VA-API, NVENC and NVDEC. Both require compatible hardware and drivers. Apple Silicon controllers enable VideoToolbox AV1 decoding after a successful probe on compatible hardware and software. Mac hosting continues to use H.264 and HEVC.
- Hub can assign administrator access to GitHub accounts independently of VIP bandwidth tiers. The client shows the console link once Hub confirms admin or owner access. The console supports GitHub sign-in and the existing management key.
- Admin-console data lists show five items initially and preserve expansion across refreshes. Search and pagination remain available. GitHub management sessions expire after 30 minutes and are revoked when the console is locked.
- Windows includes an optional secure-desktop service and authorization controls. It requires an administrator-protected installation path. The current per-user Setup does not provision it. Live remote UAC interaction remains unverified.

Hardware video currently uses 8-bit 4:2:0. Lossless RGB and direct raw pixels preserve full color, but are not AVC444. Native compressed 4:4:4, RDP AVC444 and end-to-end GPU zero copy across all platforms are not yet available.

## v1.8.51

- Linux relays batch UDP packets without waiting for a full batch. They size receive buffers by bandwidth and optionally split sending across cores. Windows relays use nonblocking sends. The two endpoints can upgrade independently.
- Hub shows packet forwarding rates, peak kernel queue size, process CPU usage, drops and rate-limit counters. Route selection uses recent forwarding metrics when available. Older relays remain compatible. [Relay settings](RCRemote/bins/relay/deploy/linux/README.md)

## v1.8.50

- Linux x64 hardware video via VA-API or NVENC/NVDEC requires compatible FFmpeg libraries and GPU drivers. Keep the bundled plugins beside the executable. X11 sharing remains consent-based and view-only. X11 can request up to 3840×2160 at 60 fps. The controller and X11 sharing use H.264 or HEVC when available and fall back to desktop deltas if required libraries or GPU permissions are missing.

## v1.8.48

- Open **Control Center → Video codec** during a session. Automatic selection prefers H.264. HEVC requires compatible hardware and drivers on both ends. Lossless tiles work over direct and relayed sessions. Uncompressed pixels are direct-only, opt-in and never saved. Mac hosts can accept requests up to 120 fps. Sustained 4K at 120 fps has not been verified. Apple Silicon uses VideoToolbox for encoding and decoding. Thanks to [HaoyeShen in PR #4](https://github.com/Computerization/RCRemote/pull/4) for raw pixel streaming, pacing and 4K loopback tests.

## v1.8.47

- For Mac hosts, select the stream resolution during the session in **Control Center → Displays**. Available modes follow the display’s aspect ratio and backing pixels, up to a 3840 px long edge. The Mac’s local desktop is unchanged.

## v1.8.46

- Windows Setup now installs a native update helper with rollback support. Compatible GPUs can encode and decode H.264 textures and present the latest frame independently of UI redraws.
- Apple Silicon Macs running macOS 12.3+ can share their main display and accept input from one controller over LAN or a self-hosted relay. Screen Recording and Accessibility permissions are required. Select **Stop Sharing** to end the session and revoke the code. Choose a 1920, 2560 (default) or 3840 px long-edge limit and request up to 60 fps. Actual throughput depends on content and bandwidth. Real-device validation is pending. Thanks to [HaoyeShen in PR #3](https://github.com/Computerization/RCRemote/pull/3).

## v1.8.44

- The Windows tray icon stays available until exit and returns after Explorer restarts. Click to open or right-click to hide or quit. The hidden launcher skips painting while sessions continue. Update notifications open the confirmation window. Improved window activation, dirty-region processing and scRGB buffer reuse. Incomplete frames no longer replace the last valid picture.

## v1.8.43

- Windows reopens the existing desktop window, including from the tray. Use that window for concurrent connections. Additional launches do not forward connection codes or tokens. Updates now close duplicate GUI instances in the same installation, interrupting their sessions, and include setup diagnostics and bounded recovery retries.

## v1.8.42

- Windows single-display capture now retries DXGI after a temporary fallback. H.264 bitrate changes no longer wait indefinitely for stale output. Desktop clients use Endfield with light, dark and system appearance. Device names no longer overlap status icons.

## v1.8.41

- From My Devices, any desktop client can request a stable update for a Windows installation on the same GitHub account. Requires Hub and target v1.8.41 or later. A verified upgrade restarts RCRemote and disconnects sessions, not the PC. Both layouts show control status and disable duplicate connections.

## v1.8.40

- Managed sessions can attempt authenticated IPv4 UDP hole punching and hand over between direct and relay routes.
- Windows selects the GPU driving each display and can tone-map HDR desktops to SDR. Set `RCR_HDR_TONEMAP=0` to disable this path.
- Windows Settings can verify HEVC and AV1 locally with synthetic frames. Streaming still uses H.264 or desktop deltas.
- Hub adds read-only operations access, device filters, pagination, standby readiness checks and [backup and recovery tools](RCRemote/bins/hub/ops/README.md).
- On Linux X11, use `rcr-client --share-x11 --relay HOST:PORT` for one-time, view-only sharing. The default is 1280×720 at 12 fps. Set `RCR_X11_FORMAT=1920x1080@15` to change it. Sharing requires zenity, FFmpeg with x11grab, a relay with private rooms and local consent after authentication. At this release, macOS supported Apple Silicon controllers only.

## v1.8.39

- Automatic managed sessions can move to a better relay after repeated latency measurements. Manual selections stay pinned.
- Organization diagnostics support 1–168 hours of history and separate read-only monitoring credentials.
- After a desktop interruption, click once to resume input locally. That click is not forwarded. Clipboard isolation and Windows pre-sign-in presence retries have been improved.
- Improved STUN mapping discovery and validation. Mapping discovery alone does not establish connectivity across NATs.

## v1.8.38

- **Organization diagnostics** — Admins can enable performance reporting in the Hub console. It is off by default. Updated controllers and hosts report managed sessions to their own Hub only. Users can opt out in Settings. Summaries expire after seven days. [Fields and administration](RCRemote/bins/hub/README.md#组织性能诊断)
- H.264 relay sessions recheck stale frames before sending and avoid bursty catch-up after stalls.
- Windows updates verify SHA-256 before and after installation and recognize Setup restart requests.

## v1.8.37

- During a managed relay switch, hosts check for a replacement route sooner and controllers send the selected frame rate and display settings early. The replacement takes over after its first frame. Update both endpoints for the full fix.
- Fixed H.264 relay sessions getting stuck at 30 FPS when the allocated bitrate permits a higher frame rate. Organization bitrate limits still apply.

## v1.8.36

- Organizations can configure a shared identity issuer so signed-in clients can join with a code. Windows administrators can enable pre-sign-in presence. [Deployment](RCRemote/bins/hub/README.md)
- Windows hosting starts after sign-in. Handle UAC secure desktop prompts on the host device.

## v1.8.35

- The Windows host fixes horizontal scrolling and briefly drains H.264 output on a static screen so the controller can show the last change. Encoder failures carry more specific diagnostics.
- H.264 decoding failures fall back to desktop delta. Controllers with H.264 support can retry from Control Center. Managed sessions select a route automatically when reconnecting and support manual switching during the session.
- Hub supports device token rotation. Connecting to a device with a rotated token requires controller v1.8.35 or later.

## v1.8.34

- Fixed a stuck pause when the Windows desktop switches again during recovery. The host rebuilds capture and sends a fresh recovery keyframe. Handle UAC secure desktop prompts on the host device.

## v1.8.33

- Windows, Linux, and macOS controllers consolidate high-frequency mouse movement while preserving keystrokes, clicks, scroll events, and their pointer positions.
- When DXGI reports a cursor-only update, the Windows host uses the remaining capture budget to wait for desktop pixels. Session logs distinguish cursor updates, capture timeouts, and input write time.
- QUIC reads recovery keyframe acknowledgements together with frame failures to avoid redundant recovery.

## v1.8.32

- Windows H.264 applies supported bitrate changes in place and uses output timestamps to recover keyframes. The Windows viewer reads back frames asynchronously.
- Current peers use a dedicated QUIC stream for file and clipboard traffic. Keyboard and mouse events remain on the control stream. A replacement route takes over after its first frame arrives.
- Fixed a race that could drop the first frame after returning to the regular Windows desktop. UAC prompts on the secure desktop still require local interaction.

[See the v1.8.32 platform matrix](#v1832-platform-matrix)

## v1.8.31

- Supported Windows sessions enable H.264 by default. Use H.264 encoding in Control Center can be turned off per device, and existing choices are preserved.
- After an H.264 frame gap, the controller keeps its decoder and the host tries to send a keyframe with the existing encoder. Transmission stats show the active video codec, color format, and round-trip latency (RTT).

## v1.8.30

- In the Endfield interface, Options opens on a complete click. Releasing after dragging in or out does not activate it.
- Windows GDI capture copies pixels directly to reduce memory writes when there is no recycled buffer. Controllers reuse desktop delta decoding buffers.
- QUIC retries can reuse packed deltas. Video delivery uses a shared deadline and retains decodable frames through reordering recovery.
- File senders check for source changes and reduce chunk-buffer reallocations. Managed relays allocate less when generating room keys.

## v1.8.29

- The home screen’s Local Options menu stays open when you release the mouse button.
- Equivalent codes for the same route and credential now focus the existing session instead of opening a duplicate. Different routes or credentials still open separate sessions.

## v1.8.28

- On rate-limited relays, large desktop deltas can update the display in batches as bandwidth becomes available, at the selected resolution.
- Windows DXGI groups nearby changes to reduce full-screen copies. GDI fallback reuses a bitmap that it can read directly.
- The controller reuses full-screen texture buffers. File transfers use smaller chunks, and uploads limit the data queued ahead of controls. Cancelled uploads can be retried within the same session.
- Session logs include frame scheduling stalls, capture and encode timings, and QUIC RTT and loss observations.

## v1.8.26

- Desktop updates can use smaller tiles for localized changes and reuse tile buffers during encoding.
- Windows hardware encoding performs less work during NV12 chroma conversion. A display layout change lets the Windows host retry DXGI after a temporary GDI fallback.
- QUIC keeps decodable frames during reordering and avoids premature recovery when successive gaps have different deadlines.
- Mouse and keyboard input can pass unsent upload chunks. Managed sessions briefly check more frequently while a route is being prepared.

## v1.8.25

- The Windows host keeps capturing when QUIC video stream credit runs out and can replace a pending desktop update with a newer one.
- Windows DXGI capture copies small, scattered changes separately to avoid copying large unchanged areas between them.
- The Windows host releases keys and mouse buttons held by a paused or disconnected session. It retries when the regular desktop becomes available again.
- A repeated clipboard transfer leaves newer clipboard content on the host intact.
- Session logs include frame intervals, p90 and p99 stage timings, keyframe and delta byte counts, and QUIC path statistics.

## v1.8.24

- Windows submits new session frames without waiting for a synchronized swap of the main window.
- When the QUIC receiver detects a gap, it wakes the controller and requests a new keyframe. Managed direct connection logs identify the route and host version.
- A focused Windows session canvas forwards Windows-key shortcuts, Alt+Tab, and Ctrl+Esc to the host. Control Center and other windows use local keyboard input.

## v1.8.23

- Click the remote picture to close Control Center and send that same click to the host.
- Windows direct sessions keep the selected target, with separate logs for target, capture and send rates.
- Windows sessions show a pause while the secure desktop is active and resume on the regular desktop. Handle UAC prompts on the remote device.

## v1.8.22

- Windows copies a smaller DXGI region for localized desktop changes while keeping the captured frame complete.
- The controller skips queued older pictures when a newer keyframe arrives. It can still show decodable pictures preceding a gap.
- After skipped draws, repeated changes to the same region are combined to reduce texture uploads.
- Controller logs separate the time spent reading QUIC video from the wait before decoding.

## v1.8.21

- A ready QUIC video frame can immediately wake the controller's receive loop. The session window reads the latest frame when drawing begins.
- Fixed the relay submenu arrow in the session's connection method menu.
- Remote sessions use native UDP sockets and organization signaling connects directly to the server. Windows updates can use a proxy configured in the environment or Windows manual proxy settings.

## v1.8.20

- Windows updates honor the system's manual proxy and can use the official GitHub Releases API when the download route fails. Updates still verify the version and SHA256.

## v1.8.19

- Download cancellation and timeouts queue the notice to the remote device before cleaning up the partial file.
- An interrupted progress write is handled as a session failure. Remote file read errors still show a download failure status.
- After Windows H.264 falls back to software decoding, the next keyframe can resume playback across missing frames.

## v1.8.18

- The controller can keep applying partial texture updates after it skips a displayed frame, including separate updates for small regions far apart.
- The Files panel shows preparation and checksum progress before switching to the download percentage. Progress follows the current request when you cancel and retry.
- Full-frame assembly, RGB565 tile composition, and QUIC video sending use less memory bandwidth.
- Windows H.264 decoding writes directly to the display buffer and supports AVX2 pixel conversion. It requests a fresh keyframe when switching to software H.264 decoding.

## v1.8.17

- When both endpoints run the updated Windows app, Quality offers optional H.264 hardware video for motion. It preserves the selected resolution and sets an encoding bitrate suited to the connection. The app remembers the choice per device and falls back to desktop streaming when hardware video cannot start.
- QUIC briefly reorders dependent frames and recovers with a fresh complete image when the video queue backs up.
- Frame validation and full-frame assembly use less CPU work.

## v1.8.16

- Controllers update changed texture regions and refresh the whole image after skipped frames or a connection switch. Full-frame decoding uses fewer memory copies.
- Hosts use less CPU to pack and compress tiles in common desktop scenarios. Rate-limited sessions retain the latest capture while their bandwidth allowance recovers, avoiding repeated encoding.

## v1.8.15

- The Windows host compares affected tiles for partial screen updates and compresses full frames faster in software.
- Session stats show capture, encoding, send enqueue, keyframe wait, QUIC read, decoding, and texture preparation times. Sessions with older devices display the available measurements.

## v1.8.14

- The controller remembers the last display, resolution, frame rate, quality, bitrate, and session controls for each remote device. Reconnecting restores those preferences, with managed relay bitrate requests subject to current account limits.

## v1.8.13

- The organization console adds server-side pagination, search by name or ID, and presence and role filters. Administrators can inspect a user's devices, manage VIP access, suspend or restore access, disconnect device sessions, and revoke device authorization.
- Relay cards show network status and session admission separately. The Hub regularly probes each relay over authenticated UDP and displays RTT, the last successful response, and the recent probe failure rate.

## v1.8.12

- The organization console can decommission a Linux relay configured for remote removal. After two confirmations, the relay drains existing sessions, uninstalls locally and clears its node records. [Setup guide](RCRemote/bins/relay/deploy/linux/README.md)
- The relay version picker marks the queued target to prevent scheduling it twice.

## v1.8.11

- The admin console lists stable releases available for managed relays, shows the latest release and its notes, and folds earlier releases. Select a version to schedule installation when the relay is idle.
- View and end organization sessions, filter devices, pause or resume relay admission, and edit relay settings and bandwidth policies in the console.
- Organization connections use direct network requests. With egress lookup enabled, the Hub can use a local IP database to help rank relays. [Deployment guide](RCRemote/bins/hub/README.md#出口地区识别)

## v1.8.10

- Desktop settings switch between Simplified Chinese and English immediately and place theme controls below functional settings.
- Managed relays are grouped by region and country and named by location and number. The configured device region takes priority, with measured latency used when no region is configured.

## v1.8.9

- When a managed session changes bitrate on the same relay, Hub reserves the larger of the two bandwidth grants. Each route still takes a room, and a failed candidate leaves the original connection active.

## v1.8.8

- The organization Hub includes a browser console for relay health and bandwidth reservations, device presence, relay updates, device revocation and audit history. [Admin console](RCRemote/bins/hub/README.md#浏览器管理面板)
- The audit table scrolls horizontally within its own section on narrow screens.

## v1.8.6

- Managed relays cap ordinary members at 30 Mbps and VIPs at 100 Mbps. A single configured Owner can select Unlimited, subject to relay capacity. The default admission threshold is 95%, and the client follows the server's reported availability. [Organization settings](RCRemote/bins/hub/README.md#带宽与画质策略)
- The Linux x64 Hub release is statically linked with musl for systems with older glibc.

## v1.8.5

- Relay bitrate changes apply automatically. When the session needs a new reservation, it requests one and switches in the same window once the replacement route is ready. The overlay separates measured throughput, selected cap, relay grant and effective cap.
- Text composition and candidate lists stay on the host. Windows screenshot paste waits for brief clipboard contention to clear and verifies the host write before pasting.
- The organization server explains why a manually selected relay was rejected. The host distinguishes bitrate waits, QUIC backpressure and keyframe confirmation while preserving the selected resolution under congestion.

## v1.8.4

- In a managed session, Control Center → Advanced → Connection Method → Relay shows both load and the client's UDP round-trip time (ms) for each node. Works with the v1.8.3 organization server.

## v1.8.3

- In a managed session, open Control Center → Advanced → Connection Method → Relay to let the server pick a node or choose one yourself. The menu shows each node’s reserved bandwidth. Reservations follow the selected bitrate and nodes at 90% stop accepting new sessions. Requires an updated organization server. [Scheduling policy](RCRemote/bins/hub/README.md#中继节点配置)

## v1.8.2

- Windows verifies the main window and tray icon registration when closing to the tray.
- Self-hosted organizations can schedule managed relay updates from their server. Relays wait for sessions to finish, verify the release and restart. [Configuration and commands](RCRemote/bins/hub/README.md#托管中继更新)

## v1.8.1

| Change | Details |
| --- | --- |
| App icon | The home screen shows the RCRemote icon at the top left. On Windows, click the same icon in the system tray to restore the main window. |
| Connection method | In a managed device session with a compatible organization server, open Control Center → Advanced → Connection Method and choose Auto, Direct or Relay. The server selects a relay using endpoint measurements and available capacity. The original connection stays active until the new route authenticates. The window and session settings carry over. |

Standalone connection codes continue to use automatic routing. Two-device sessions, public NAT traversal, testing on Mac hardware and a full cross-version upgrade are pending for this patch.

## v1.8.0

| Feature | Details |
| --- | --- |
| Appearance | Endfield supports light, dark and system appearance. |
| Session menu | Hover over any category or option in the session menu for help. Disabled actions explain why they are unavailable. |
| Screenshot paste | Windows reads PNG, DIB, DIBV5 and BMP. When both ends support it, large images travel in chunks. The host pastes after the complete image reaches its clipboard. Background sessions leave the controller’s current clipboard intact. |
| Input | The Windows close confirmation handles input exclusively. Characters typed immediately after an IME commit reach the host in order. |
| Windows updates | The new Windows updater restores and reopens the previous version if replacement or startup fails. |

Two-device screenshot paste, Microsoft Pinyin, Apple Silicon hardware and a full upgrade between released versions still await testing.

## v1.8.32 platform matrix

This table covers the v1.8.32 release only.

| Feature | Windows x64 | Linux x64 | macOS Apple Silicon |
| --- | --- | --- | --- |
| Host | Yes | No | Attended sharing (12.3+) |
| Controller | Yes | Yes | Yes |
| Personal GitHub sign-in | Yes | Yes | Yes, device testing pending |
| Organization codes and device discovery | Both | Controller | Controller, device testing pending |
| UDP + QUIC sessions | Controller, host, relay | Controller, relay | Controller, attended host |
| One shared interface (egui, one implementation for all three desktops) | Yes | Yes | Yes |
| Relay node | Yes | Yes | No |
| Server-scheduled relay updates | Standalone relay | Standalone relay | No |
| Separate session windows | Yes | Yes | Device testing pending |
| Managed relay selection, load and latency | Yes | Yes | Yes, device testing pending |
| H.264 / HEVC hardware codecs | Media Foundation (HEVC requires compatible drivers and a decoder) | VA-API / NVENC / NVDEC | VideoToolbox |
| Lossless tiles | Both | Controller and X11 sharing | Both |
| Raw pixels | Direct only | Direct controller | Direct only |
| Frame rate selection | Yes | Yes | Device testing pending |
| Relay presets and custom bitrate | Yes | Yes | Device testing pending |
| Screenshot clipboard sync | Yes | X11 verified | Device testing pending |
| Adaptive quality and data saver | Both | Controller | Controller, device testing pending |
| Stats overlay | Yes | Yes | Yes |
| Host and relay compatibility preview | Yes | Yes | Yes |
| Public direct access (UPnP) | Yes | No | No |
| Start at sign-in | Yes | No | No |
| Pre-sign-in presence | Service required | No | No |
| UAC secure desktop status | Possible UAC reported | Controller display | Controller display |
| Automatic updates | Yes | Not available in-app. See Settings. | Not available in-app. See Settings. |

## v1.6.2 transport change

Remote sessions use UDP + QUIC on all routes. Upgrade both endpoints and any relay together. Keep the relay key and address, and enable UDP on the advertised port.

[Project home](README.en.md)
