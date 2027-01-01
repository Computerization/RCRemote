#![cfg(windows)]

use super::mode;
use crate::secure_desktop::{log_line, wide};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const INSTANCE_ID: &str = r"SWD\RCRemote\VirtualDisplay";
const MONITOR_CLASS: &str = "{4D36E96E-E325-11CE-BFC1-08002BE10318}";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const ADD_DELAY: Duration = Duration::from_secs(4);
const REMOVE_DELAY: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const INITIAL_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(60);

const SW_DEVICE_CAPABILITIES_SILENT_INSTALL: u32 = 0x2;
const SW_DEVICE_CAPABILITIES_DRIVER_REQUIRED: u32 = 0x8;
const CR_SUCCESS: u32 = 0;
const CR_NO_SUCH_DEVNODE: u32 = 0x0d;
const CM_GETIDLIST_FILTER_PRESENT: u32 = 0x100;
const CM_GETIDLIST_FILTER_CLASS: u32 = 0x200;
const DN_STARTED: u32 = 0x8;
const DN_HAS_PROBLEM: u32 = 0x400;
const MAX_DEVICE_ID_LEN: usize = 200;

type SwDevice = *mut c_void;
type DevInst = u32;
type CreationResult = Result<Vec<u16>, String>;
type CreateCallback = unsafe extern "system" fn(SwDevice, i32, *mut c_void, *const u16);

#[repr(C)]
struct SwDeviceCreateInfo {
    size: u32,
    instance_id: *const u16,
    hardware_ids: *const u16,
    compatible_ids: *const u16,
    container_id: *const c_void,
    capabilities: u32,
    description: *const u16,
    location: *const u16,
    security_descriptor: *const c_void,
}

#[link(name = "swdevice")]
extern "system" {
    fn SwDeviceCreate(
        enumerator: *const u16,
        parent: *const u16,
        info: *const SwDeviceCreateInfo,
        property_count: u32,
        properties: *const c_void,
        callback: CreateCallback,
        context: *mut c_void,
        handle: *mut SwDevice,
    ) -> i32;
    fn SwDeviceClose(handle: SwDevice);
}

#[link(name = "cfgmgr32")]
extern "system" {
    fn CM_Get_Device_ID_List_SizeW(size: *mut u32, filter: *const u16, flags: u32) -> u32;
    fn CM_Get_Device_ID_ListW(filter: *const u16, buffer: *mut u16, size: u32, flags: u32) -> u32;
    fn CM_Locate_DevNodeW(node: *mut DevInst, instance_id: *const u16, flags: u32) -> u32;
    fn CM_Get_Parent(parent: *mut DevInst, child: DevInst, flags: u32) -> u32;
    fn CM_Get_DevNode_Status(status: *mut u32, problem: *mut u32, node: DevInst, flags: u32)
        -> u32;
}

struct Device {
    handle: SwDevice,
    _callback_context: Arc<mpsc::Sender<CreationResult>>,
    callback_result: mpsc::Receiver<CreationResult>,
    instance_id: Option<Vec<u16>>,
    unready_since: Option<Instant>,
}

impl Device {
    fn create() -> Result<Self, String> {
        let enumerator = wide("RCRemote");
        let parent = wide(r"HTREE\ROOT\0");
        let instance_id = wide("VirtualDisplay");
        let hardware_ids = wide("MttVDD\0");
        let description = wide("RCRemote Virtual Display");
        let info = SwDeviceCreateInfo {
            size: size_of::<SwDeviceCreateInfo>() as u32,
            instance_id: instance_id.as_ptr(),
            hardware_ids: hardware_ids.as_ptr(),
            compatible_ids: null(),
            container_id: null(),
            capabilities: SW_DEVICE_CAPABILITIES_SILENT_INSTALL
                | SW_DEVICE_CAPABILITIES_DRIVER_REQUIRED,
            description: description.as_ptr(),
            location: null(),
            security_descriptor: null(),
        };
        let (sender, callback_result) = mpsc::channel();
        // The callback can run before SwDeviceCreate returns. Keep its context
        // alive from before that call until SwDeviceClose returns.
        let callback_context = Arc::new(sender);
        let mut handle = null_mut();
        let result = unsafe {
            SwDeviceCreate(
                enumerator.as_ptr(),
                parent.as_ptr(),
                &info,
                0,
                null(),
                created,
                Arc::as_ptr(&callback_context).cast_mut().cast(),
                &mut handle,
            )
        };
        if result < 0 {
            return Err(format!("SwDeviceCreate HRESULT 0x{:08X}", result as u32));
        }
        // The default SWDeviceLifetimeHandle ties enumeration to this handle.
        Ok(Self {
            handle,
            _callback_context: callback_context,
            callback_result,
            instance_id: None,
            unready_since: Some(Instant::now()),
        })
    }

    fn poll_creation(&mut self) -> Result<(), String> {
        if let Ok(result) = self.callback_result.try_recv() {
            self.instance_id = Some(result?);
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Windows drains creation callbacks before returning from SwDeviceClose.
        unsafe { SwDeviceClose(self.handle) };
    }
}

unsafe extern "system" fn created(
    _: SwDevice,
    result: i32,
    context: *mut c_void,
    instance_id: *const u16,
) {
    let sender = unsafe { &*context.cast::<mpsc::Sender<CreationResult>>() };
    let completion = if result < 0 {
        Err(format!("设备枚举 HRESULT 0x{:08X}", result as u32))
    } else {
        // The instance ID is owned by Windows and is only valid in this callback.
        let mut id = Vec::new();
        if !instance_id.is_null() {
            for index in 0..MAX_DEVICE_ID_LEN {
                let unit = unsafe { *instance_id.add(index) };
                id.push(unit);
                if unit == 0 {
                    break;
                }
            }
        }
        if id.len() > 1 && id.last() == Some(&0) {
            Ok(id)
        } else {
            Err("设备枚举未提供有效实例 ID".into())
        }
    };
    let _ = sender.send(completion);
}

fn locate(instance_id: *const u16) -> Result<Option<DevInst>, ()> {
    let mut node = 0;
    match unsafe { CM_Locate_DevNodeW(&mut node, instance_id, 0) } {
        CR_SUCCESS => Ok(Some(node)),
        CR_NO_SUCH_DEVNODE => Ok(None),
        _ => Err(()),
    }
}

fn started(node: DevInst) -> Option<bool> {
    let (mut status, mut problem) = (0, 0);
    let result = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) };
    (result == CR_SUCCESS).then_some(status & (DN_STARTED | DN_HAS_PROBLEM) == DN_STARTED)
}

fn descends_from(mut node: DevInst, adapter: DevInst, root: DevInst) -> Option<bool> {
    while node != root {
        if node == adapter {
            return Some(true);
        }
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS || parent == node {
            return None;
        }
        node = parent;
    }
    Some(false)
}

#[derive(Default)]
struct Monitors {
    own: bool,
    other: bool,
}

fn present_monitors(adapter: Option<DevInst>) -> Option<Monitors> {
    let filter = wide(MONITOR_CLASS);
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let mut size = 0;
    if unsafe { CM_Get_Device_ID_List_SizeW(&mut size, filter.as_ptr(), flags) } != CR_SUCCESS
        || size == 0
    {
        return None;
    }
    let mut ids = vec![0u16; size as usize];
    // If the list grows between these calls, the next poll takes a new snapshot.
    if unsafe { CM_Get_Device_ID_ListW(filter.as_ptr(), ids.as_mut_ptr(), size, flags) }
        != CR_SUCCESS
    {
        return None;
    }
    let mut monitors = Monitors::default();
    if let Some(adapter) = adapter {
        let root = locate(null()).ok()??;
        for id in ids.split_inclusive(|&unit| unit == 0) {
            if id == [0] {
                break;
            }
            if id.last() != Some(&0) {
                return None;
            }
            let node = locate(id.as_ptr()).ok()??;
            if descends_from(node, adapter, root)? {
                monitors.own = true;
            } else {
                monitors.other = true;
            }
        }
    } else {
        monitors.other = ids[0] != 0;
    }
    Some(monitors)
}

/// PnP readiness is visible across sessions, including to a GUI process.
pub(crate) fn active() -> bool {
    let Ok(Some(adapter)) = locate(wide(INSTANCE_ID).as_ptr()) else {
        return false;
    };
    started(adapter) == Some(true) && present_monitors(Some(adapter)).is_some_and(|m| m.own)
}

#[derive(Default)]
struct AutoMode {
    sample: Option<(bool, Instant)>,
}

impl AutoMode {
    fn target(&mut self, other: Option<bool>, now: Instant) -> Option<bool> {
        let Some(other) = other else {
            self.sample = None;
            return None;
        };
        if let Some((previous, since)) = self.sample {
            if previous == other {
                let delay = if other { REMOVE_DELAY } else { ADD_DELAY };
                return (now.duration_since(since) >= delay).then_some(!other);
            }
        }
        self.sample = Some((other, now));
        None
    }
}

struct Worker {
    device: Option<Device>,
    auto: AutoMode,
    retry_at: Instant,
    retry_delay: Duration,
}

impl Worker {
    fn tick(&mut self, mode: u32) {
        if mode != 1 {
            self.auto.sample = None;
        }
        if !matches!(mode, 1 | 2) {
            self.release();
            return;
        }

        if let Some(device) = &mut self.device {
            if let Err(error) = device.poll_creation() {
                self.failed(&error);
                return;
            }
        }
        let requested_id = wide(INSTANCE_ID);
        let instance_id = self
            .device
            .as_ref()
            .and_then(|device| device.instance_id.as_deref())
            .unwrap_or(&requested_id);
        let adapter = locate(instance_id.as_ptr());
        let monitors = adapter.ok().and_then(present_monitors);
        let now = Instant::now();
        let target = if mode == 1 {
            self.auto.target(monitors.as_ref().map(|m| m.other), now)
        } else {
            Some(true)
        };
        if target == Some(false) {
            self.release();
            return;
        }

        if let Some(device) = &mut self.device {
            let ready = match (device.instance_id.is_some(), adapter) {
                (false, _) | (true, Ok(None)) => Some(false),
                (true, Ok(Some(node))) => started(node)
                    .zip(monitors)
                    .map(|(started, m)| started && m.own),
                (_, Err(())) => None,
            };
            match ready {
                Some(true) => {
                    device.unready_since = None;
                    self.retry_delay = INITIAL_RETRY;
                }
                Some(false) => {
                    let since = *device.unready_since.get_or_insert(now);
                    if now.duration_since(since) >= READY_TIMEOUT {
                        self.failed("等待虚拟显示器就绪超时");
                    }
                }
                None => device.unready_since = None,
            }
        } else if target == Some(true) && now >= self.retry_at {
            match Device::create() {
                Ok(device) => self.device = Some(device),
                Err(error) => self.failed(&error),
            }
        }
    }

    fn release(&mut self) {
        self.device = None;
        self.retry_at = Instant::now();
        self.retry_delay = INITIAL_RETRY;
    }

    fn failed(&mut self, error: &str) {
        log_line(&format!(
            "虚拟显示器失败: {error}，{} 秒后重试",
            self.retry_delay.as_secs()
        ));
        self.device = None;
        self.retry_at = Instant::now() + self.retry_delay;
        self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY);
    }
}

/// The service owns the stop sender and drops it before waiting for this worker.
pub(crate) fn run(stop: mpsc::Receiver<()>) {
    let mut worker = Worker {
        device: None,
        auto: AutoMode::default(),
        retry_at: Instant::now(),
        retry_delay: INITIAL_RETRY,
    };
    while matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) {
        worker.tick(mode());
        if !matches!(
            stop.recv_timeout(POLL_INTERVAL),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_requires_stable_samples_in_both_directions() {
        let mut auto = AutoMode::default();
        let now = Instant::now();
        assert_eq!(auto.target(Some(false), now), None);
        assert_eq!(auto.target(Some(false), now + ADD_DELAY), Some(true));
        let transition = now + ADD_DELAY + POLL_INTERVAL;
        assert_eq!(auto.target(Some(true), transition), None);
        assert_eq!(auto.target(Some(false), transition + POLL_INTERVAL), None);
        let reconnect = transition + POLL_INTERVAL * 2;
        assert_eq!(auto.target(Some(true), reconnect), None);
        assert_eq!(
            auto.target(Some(true), reconnect + REMOVE_DELAY),
            Some(false)
        );
    }

    #[test]
    fn unknown_topology_clears_pending_auto_switch() {
        let mut auto = AutoMode::default();
        let now = Instant::now();
        assert_eq!(auto.target(Some(true), now), None);
        assert_eq!(auto.target(None, now + REMOVE_DELAY), None);
        assert_eq!(auto.target(Some(true), now + REMOVE_DELAY * 2), None);
        assert_eq!(auto.target(Some(true), now + REMOVE_DELAY * 3), Some(false));
    }

    #[test]
    fn creation_callback_copies_instance_id() {
        let (sender, receiver) = mpsc::channel::<CreationResult>();
        let mut instance_id = wide(INSTANCE_ID);
        let context = (&sender as *const mpsc::Sender<CreationResult>)
            .cast_mut()
            .cast();
        unsafe { created(null_mut(), 0, context, instance_id.as_ptr()) };
        instance_id.fill(0);
        assert_eq!(receiver.try_recv().unwrap().unwrap(), wide(INSTANCE_ID));
    }
}
