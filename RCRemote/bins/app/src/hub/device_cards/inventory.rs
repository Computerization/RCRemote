//! Collect display-only hardware descriptions off the heartbeat thread.
// Never report serial numbers, network addresses, user names or file paths.
use rcremote::hub::DeviceHardware;

pub(super) fn collect() -> DeviceHardware {
    let mut info = DeviceHardware {
        platform: format!("{} · {}", std::env::consts::OS, std::env::consts::ARCH),
        ..Default::default()
    };
    platform(&mut info);
    for field in [&mut info.platform, &mut info.cpu, &mut info.gpu, &mut info.display] {
        *field = field.split_whitespace().collect::<Vec<_>>().join(" ");
        while field.len() > 256 { field.pop(); }
    }
    info
}

#[cfg(windows)]
fn platform(info: &mut DeviceHardware) {
    use std::os::windows::process::CommandExt;
    let Some(root) = std::env::var_os("SystemRoot") else { return };
    let shell = std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = r#"
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $cards = Get-CimInstance Win32_VideoController
        $mode = $cards | Where-Object CurrentHorizontalResolution | Select-Object -First 1
        $display = ''
        if ($mode) { $display = '{0} × {1} · {2} Hz' -f $mode.CurrentHorizontalResolution,$mode.CurrentVerticalResolution,$mode.CurrentRefreshRate }
        [pscustomobject]@{
            platform = [string](Get-CimInstance Win32_OperatingSystem).Caption + ' · ' + $env:PROCESSOR_ARCHITECTURE
            cpu = [string](Get-CimInstance Win32_Processor | Select-Object -First 1).Name
            gpu = ($cards.Name -join ' / ')
            memory_mib = [long]((Get-CimInstance Win32_PhysicalMemory | Measure-Object -Property Capacity -Sum).Sum / 1MB)
            display = $display
        } | ConvertTo-Json -Compress
    "#;
    if let Ok(out) = std::process::Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(0x08000000).output()
    {
        if let Ok(data) = serde_json::from_slice(&out.stdout) { *info = data; }
    }
}

#[cfg(target_os = "linux")]
fn platform(info: &mut DeviceHardware) {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let cpu = read("/proc/cpuinfo");
    info.cpu = cpu.lines().find_map(|s| s.strip_prefix("model name")?.split_once(':').map(|p| p.1.to_owned())).unwrap_or_default();
    info.memory_mib = read("/proc/meminfo").lines()
        .find_map(|s| s.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) / 1024;
    if let Ok(out) = std::process::Command::new("/usr/bin/lspci").output() {
        info.gpu = String::from_utf8_lossy(&out.stdout).lines()
            .filter(|s| s.contains("VGA compatible controller") || s.contains("3D controller") || s.contains("Display controller"))
            .filter_map(|s| s.split_once(": ").map(|p| p.1)).collect::<Vec<_>>().join(" / ");
    }
}

#[cfg(target_os = "macos")]
fn platform(info: &mut DeviceHardware) {
    let sysctl = |key: &str| std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", key]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
    info.cpu = sysctl("machdep.cpu.brand_string");
    info.memory_mib = sysctl("hw.memsize").parse::<u64>().unwrap_or_default() / (1024 * 1024);
    if let Ok(out) = std::process::Command::new("/usr/sbin/system_profiler").args(["SPDisplaysDataType", "-json"]).output() {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            info.gpu = v["SPDisplaysDataType"][0]["sppci_model"].as_str().unwrap_or_default().into();
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn platform(_: &mut DeviceHardware) {}
