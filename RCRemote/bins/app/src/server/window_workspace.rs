use super::SessionState;
use crate::{capture, secure_desktop, window_capture, window_workspace as wire};
use rcremote::net::{ConnReader, ConnWriter};
use rcremote::proto::{Frame, MsgType};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Surface {
    pub(super) epoch: u32,
    pub(super) window: window_capture::Window,
    pub(super) size: (i32, i32),
}

pub(super) fn remove_surface(state: &mut SessionState, id: u32) {
    if let Some(surface) = state.windows.extra_surfaces.remove(&id) {
        if state.windows.input_scope == Some(surface.epoch) {
            state.change_input_scope(None);
        }
    }
}

struct Capture {
    stream: window_capture::Stream,
    paused: bool,
    next_picture: Instant,
}

fn normal_desktop() -> bool {
    !secure_desktop::secure_active() && capture::is_input_desktop().unwrap_or(false)
}

fn send_state(writer: &mut ConnWriter, id: u32, payload: Vec<u8>) -> std::io::Result<()> {
    writer.send(&Frame::new(MsgType::WindowPicture, id, payload))
}

pub(super) fn run(state: Arc<Mutex<SessionState>>, _reader: ConnReader, mut writer: ConnWriter) {
    rcremote::info!("window_workspace_ready");
    if let Err(error) = stream(&state, &mut writer) {
        rcremote::warn2!("window_workspace_closed: {error}");
    }
    let mut state = state.lock().unwrap();
    if state
        .windows
        .extra_surfaces
        .values()
        .any(|surface| state.windows.input_scope == Some(surface.epoch))
    {
        state.change_input_scope(None);
    }
    state.windows.extra_surfaces.clear();
    state.windows.extra.clear();
    state.windows.workspace = false;
    writer.finish_write();
}

fn stream(state: &Mutex<SessionState>, writer: &mut ConnWriter) -> std::io::Result<()> {
    let alive = state.lock().unwrap().alive.clone();
    let mut captures = BTreeMap::<u32, Capture>::new();
    let mut next_epoch = wire::EXTRA_EPOCH_START;
    let interval = Duration::from_millis(42);
    while alive.load(Ordering::Acquire) {
        let tick = Instant::now();
        let (requested, kbps) = {
            let state = state.lock().unwrap();
            (state.windows.extra.clone(), state.workspace_bitrate().1)
        };
        let picture_kbps = (kbps / requested.len().max(1) as u32).max(1);
        captures.retain(|id, _| requested.contains_key(id));
        for (id, root) in requested {
            if !normal_desktop()
                || ((root.minimized() || root.temporarily_hidden()) && captures.contains_key(&id))
            {
                let should_notify = captures.get_mut(&id).is_some_and(|capture| {
                    if capture.paused {
                        return false;
                    }
                    capture.paused = true;
                    capture.stream.suspend();
                    capture.next_picture = tick;
                    true
                });
                remove_surface(&mut state.lock().unwrap(), id);
                if should_notify {
                    send_state(writer, id, vec![0])?;
                }
                continue;
            }
            let capture = captures.entry(id).or_insert_with(|| Capture {
                stream: window_capture::Stream::new(root),
                paused: false,
                next_picture: tick,
            });
            capture.paused = false;
            if tick < capture.next_picture {
                continue;
            }
            let pixels = match capture.stream.grab() {
                Ok(Some(pixels)) => pixels,
                Ok(None) => continue,
                Err(error) => {
                    rcremote::info!("workspace_window_unavailable id={id}: {error}");
                    captures.remove(&id);
                    let mut locked = state.lock().unwrap();
                    locked.windows.extra.remove(&id);
                    remove_surface(&mut locked, id);
                    drop(locked);
                    send_state(writer, id, Vec::new())?;
                    continue;
                }
            };
            let size = (
                pixels.bounds.right - pixels.bounds.left,
                pixels.bounds.bottom - pixels.bounds.top,
            );
            let previous = state
                .lock()
                .unwrap()
                .windows
                .extra_surfaces
                .get(&id)
                .copied();
            let epoch = match previous
                .filter(|surface| surface.window == pixels.window && surface.size == size)
            {
                Some(surface) => surface.epoch,
                None => {
                    let epoch = next_epoch;
                    next_epoch = next_epoch
                        .checked_add(1)
                        .filter(|next| *next < u32::MAX)
                        .unwrap_or(wire::EXTRA_EPOCH_START);
                    epoch
                }
            };
            let picture = wire::encode(id, epoch, [size.0 as u32, size.1 as u32], &pixels.data);
            capture.stream.recycle(pixels.data);
            let Some(picture) = picture.filter(|_| normal_desktop()) else {
                continue;
            };
            let bits = picture.payload.len() as u64 * 8;
            capture.next_picture = tick + Duration::from_millis(bits / u64::from(picture_kbps));
            let mut locked = state.lock().unwrap();
            if locked.windows.extra.get(&id) != Some(&root) {
                continue;
            }
            let surface = Surface {
                epoch,
                window: pixels.window,
                size,
            };
            if previous != Some(surface) {
                rcremote::info!("workspace_window_surface id={id} epoch={epoch} width={} height={} owned_dialog={}",
                    size.0, size.1, pixels.window != root);
                remove_surface(&mut locked, id);
                locked.windows.extra_surfaces.insert(id, surface);
            }
            drop(locked);
            writer.send(&picture)?;
        }
        std::thread::sleep(interval.saturating_sub(tick.elapsed()));
    }
    Ok(())
}
