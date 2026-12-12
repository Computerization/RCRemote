//! DXGI Desktop Duplication 采集（Win8+）
//!
//! 为什么需要：GDI BitBlt 在 1080p 下实测 28.5ms/帧（≈35fps 上限），
//! 而 DXGI 桌面复制走 GPU 拷贝，通常 1~4ms/帧。
//!
//! 设计：
//! * staging texture 和 CPU 基线保留上一帧，小范围更新时只读取变更区域
//! * 每次成功采集仍输出完整 BGRA 帧
//! * 无更新时返回 false 复用上一帧（不黑屏）
//! * 初始化失败（远程桌面会话/虚拟机/驱动不支持）由调用方回退 GDI

#![cfg(windows)]

mod hdr;

use std::mem::size_of;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

const MAX_DAMAGE_METADATA_BYTES: usize = 64 * 1024;
const MAX_REGION_COPIES: usize = 8;

#[derive(Debug)]
pub(crate) enum GrabError {
    Capture(String),
    Readback(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Update {
    Desktop,
    PointerOnly,
    Timeout,
}

#[derive(Default)]
pub(crate) struct AcquisitionCounts {
    pub pointer_only: u64,
    pub timeouts: u64,
}

fn acquire_desktop(
    timeout_ms: u32,
    mut acquire: impl FnMut(u32) -> Result<Update, GrabError>,
) -> Result<bool, GrabError> {
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut update = acquire(timeout_ms)?;
    if update == Update::PointerOnly {
        // A hardware cursor notification can arrive before the desktop present.
        // Try once more within the same wait budget after releasing that frame.
        let remaining = deadline.saturating_duration_since(Instant::now());
        update = acquire(remaining.as_millis() as u32)?;
    }
    Ok(update == Update::Desktop)
}

#[cfg(test)]
#[test]
fn pointer_only_update_can_be_followed_by_a_desktop_present_within_one_tick() {
    let mut timeouts = Vec::new();
    let mut updates = [Update::PointerOnly, Update::Desktop].into_iter();
    assert!(acquire_desktop(8, |timeout| {
        timeouts.push(timeout);
        Ok(updates.next().unwrap())
    }).unwrap());
    assert_eq!(timeouts[0], 8);
    assert!(timeouts[1] <= 8);
    assert_eq!(timeouts.len(), 2);
}

#[cfg(test)]
#[test]
fn acquire_does_not_poll_repeatedly_without_new_pixels() {
    for (first, expected_calls) in [(Update::Timeout, 1), (Update::PointerOnly, 2)] {
        let mut calls = 0;
        assert!(!acquire_desktop(0, |timeout| {
            assert_eq!(timeout, 0);
            calls += 1;
            Ok(first)
        }).unwrap());
        assert_eq!(calls, expected_calls);
    }
}

impl std::fmt::Display for GrabError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) | Self::Readback(error) => f.write_str(error),
        }
    }
}

pub struct DxgiCapturer {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    // Private GPU snapshot. DXGI duplication textures expire at ReleaseFrame;
    // a static screen may still need several encoder inputs or another IDR.
    retained: Option<ID3D11Texture2D>,
    texture_mode: bool,
    scrgb: bool,
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub buf: Vec<u8>,
    pub origin: (i32, i32),
    pub monitor_index: usize,
    have_frame: bool,
    owns_duplication_frame: bool,
    // 上次桌面已完整存入 staging，且可作为 DXGI 更新元数据的基准。
    damage_base_valid: bool,
    // 仅在局部复制时使用。对外移交的 Vec 可以被改写或延后回收。
    cpu_baseline: Vec<u8>,
    move_rects: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty_rects: Vec<RECT>,
    damage: Vec<[i32; 4]>,
    lost: bool,
    acquisition: AcquisitionCounts,
    /// AcquireNextFrame 的等待上限（毫秒），由上层按目标帧率设置
    timeout_ms: u32,
}

unsafe impl Send for DxgiCapturer {}

#[cfg(test)]
fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    create_device_for(None)
}

fn create_device_for(adapter: Option<&IDXGIAdapter>) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature = D3D_FEATURE_LEVEL_11_0;
        let levels = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if let Err(error) = D3D11CreateDevice(
            adapter,
            if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE },
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature),
            Some(&mut context),
        ) {
            // WARP cannot duplicate an output owned by a physical adapter.
            if adapter.is_some() {
                return Err(format!("D3D11CreateDevice for selected display: {error}"));
            }
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut feature),
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice 失败: {e}"))?;
        }
        match (device, context) {
            (Some(d), Some(c)) => Ok((d, c)),
            _ => Err("D3D11 设备创建为空".into()),
        }
    }
}

impl DxgiCapturer {
    pub fn new(monitor_index: usize) -> Result<Self, String> {
        unsafe {
            let (adapter, output) = pick_output(monitor_index)?;
            let (device, context) = create_device_for(Some(&adapter))?;
            let desc = output.GetDesc().map_err(|e| format!("GetDesc: {e}"))?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                return Err("此输出的旋转模式需使用 GDI 采集".into());
            }
            // Only request FP16 on HDR displays; leave SDR capture and older
            // Windows drivers on their existing BGRA path. Allow opt-out.
            let hdr_output = output.cast::<IDXGIOutput6>().ok().filter(|out| {
                std::env::var_os("RCR_HDR_TONEMAP").as_deref() != Some(std::ffi::OsStr::new("0"))
                    && out.GetDesc1().is_ok_and(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
            });
            let high_precision = hdr_output.and_then(|out| {
                out.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM]).ok()
            });
            let dupl = match high_precision {
                Some(d) => d,
                None => output.cast::<IDXGIOutput1>().and_then(|out| out.DuplicateOutput(&device))
                    .map_err(|e| format!("DuplicateOutput 失败: {e}"))?,
            };
            let format = dupl.GetDesc().ModeDesc.Format;
            let scrgb = format == DXGI_FORMAT_R16G16B16A16_FLOAT;
            if !scrgb && format != DXGI_FORMAT_B8G8R8A8_UNORM {
                return Err("不支持的桌面像素格式".into());
            }
            let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1);
            let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1);
            let staging = create_staging(&device, width, height, format)?;
            let stride = width as usize * 4;

            Ok(DxgiCapturer {
                _device: device,
                context,
                dupl,
                staging,
                retained: None,
                texture_mode: false,
                scrgb,
                width,
                height,
                stride,
                buf: vec![0; stride * height as usize],
                origin: (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top),
                monitor_index,
                have_frame: false,
                owns_duplication_frame: false,
                damage_base_valid: false,
                cpu_baseline: Vec::new(),
                move_rects: Vec::new(),
                dirty_rects: Vec::new(),
                damage: Vec::new(),
                lost: false,
                acquisition: AcquisitionCounts::default(),
                timeout_ms: 30,
            })
        }
    }

    /// 抓一帧。Ok(true)=有新内容，Ok(false)=无更新
    ///
    /// `timeout_ms` 是自己封顶的等待时间。为什么不用 DXGI 自己的无限等待：
    ///   `AcquireNextFrame(INFINITE)` 会一直阻塞到桌面**真的有变化**为止，
    ///   静止桌面下采集线程就卡在那里，界面看起来像死了一样，
    ///   而且改帧率/断开的指令也传不进去。
    ///   这里给一个短超时（默认 30ms），没变化就返回 false 让上层继续循环，
    ///   既保持响应又不会空转烧 CPU。
    ///
    /// 60fps 相关的关键点：
    ///   超时值必须**明显小于帧间隔**。60fps 的间隔是 16.7ms，
    ///   如果超时设 30ms（旧默认 100ms 更糟），一次超时就直接吃掉两帧。
    ///   所以由调用方按当前帧率传入，见 `Capturer::set_grab_timeout`。
    pub fn grab_with_damage(&mut self, collect_damage: bool) -> Result<bool, String> {
        self.grab_frame(collect_damage).map_err(|e| e.to_string())
    }

    pub(crate) fn grab_frame(&mut self, collect_damage: bool) -> Result<bool, GrabError> {
        self.grab_stream(collect_damage, false)
    }

    pub(crate) fn texture(&self) -> Option<&ID3D11Texture2D> {
        self.retained.as_ref()
    }

    pub(crate) fn grab_stream(&mut self, collect_damage: bool, gpu: bool) -> Result<bool, GrabError> {
        self.damage.clear();
        if self.lost {
            return Err(GrabError::Capture("DXGI access lost".into()));
        }
        self.texture_mode = gpu && !self.scrgb;
        if !self.texture_mode {
            if let Some(last) = self.retained.take() {
                // Switching to desktop deltas or recovering from a driver error
                // must also work when no new desktop present arrives.
                self.damage_base_valid = false;
                unsafe {
                    self.context.CopyResource(&self.staging, &last);
                    readback(&self.context, &self.staging, self.stride, self.height as usize,
                        false, &CopyPlan::Full, &mut self.cpu_baseline, &mut self.buf)?;
                }
                return Ok(true);
            }
        }
        acquire_desktop(self.timeout_ms, |timeout_ms| {
            self.acquire_update(timeout_ms, collect_damage)
        })
    }

    fn acquire_update(&mut self, timeout_ms: u32, collect_damage: bool) -> Result<Update, GrabError> {
        unsafe {
            // While the client owns the frame, DXGI can track dirty regions
            // without copying every intervening desktop update to its surface.
            self.release_frame()?;
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let hr = self
                .dupl
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource);

            if let Err(err) = hr {
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    self.acquisition.timeouts += 1;
                    return Ok(Update::Timeout);
                }
                self.invalidate_frame();
                self.lost = err.code() == DXGI_ERROR_ACCESS_LOST;
                return Err(GrabError::Capture(format!("AcquireNextFrame: {err}")));
            }

            self.owns_duplication_frame = true;
            let desktop_updated = frame_info.LastPresentTime != 0;
            if self.have_frame && !desktop_updated && resource.is_some() {
                self.acquisition.pointer_only += 1;
                return Ok(Update::PointerOnly);
            }
            // DXGI 元数据以此前获取的桌面为基准。拿到新桌面后，只有成功读回
            // 才能让下一帧继续用这个基准。
            if let Err(error) = self.read_frame(resource, &frame_info, desktop_updated) {
                self.invalidate_frame();
                self.release_frame()?;
                return Err(error);
            }
            if !collect_damage {
                self.damage.clear();
            }
            self.have_frame = true;
            self.damage_base_valid = desktop_updated && self.retained.is_none();
            Ok(Update::Desktop)
        }
    }

    pub(crate) fn take_acquisition_counts(&mut self) -> AcquisitionCounts {
        std::mem::take(&mut self.acquisition)
    }

    unsafe fn read_frame(
        &mut self,
        resource: Option<IDXGIResource>,
        frame_info: &DXGI_OUTDUPL_FRAME_INFO,
        desktop_updated: bool,
    ) -> Result<(), GrabError> {
        let texture: ID3D11Texture2D = resource
            .ok_or_else(|| GrabError::Capture("AcquireNextFrame returned no resource".into()))?
            .cast()
            .map_err(|e| GrabError::Capture(format!("cast texture: {e}")))?;
        if self.texture_mode {
            if self.retained.is_none() {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_DEFAULT;
                desc.CPUAccessFlags = 0;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                if self._device.CreateTexture2D(&desc, None, Some(&mut self.retained)).is_err() {
                    self.texture_mode = false;
                }
            }
            if let Some(snapshot) = &self.retained {
                self.context.CopyResource(snapshot, &texture);
                return Ok(());
            }
        }
        let known_damage = self.damage_base_valid
            && desktop_updated
            && frame_info.AccumulatedFrames != 0
            && self
                .collect_frame_damage(frame_info.TotalMetadataBufferSize)
                .is_some();
        if !known_damage {
            self.damage.clear();
        }
        // 采集基线独立于发送进度。移动区域从当前纹理取最终像素，
        // staging 和 CPU 缓冲均按相同范围更新。
        let plan = copy_plan(&self.damage, self.width, self.height);
        plan.copy_texture(&self.context, &self.staging, &texture);
        readback(
            &self.context,
            &self.staging,
            self.stride,
            self.height as usize,
            self.scrgb,
            &plan,
            &mut self.cpu_baseline,
            &mut self.buf,
        )
    }

    fn invalidate_frame(&mut self) {
        self.retained = None;
        self.have_frame = false;
        self.damage.clear();
        self.damage_base_valid = false;
        self.cpu_baseline.clear();
    }

    unsafe fn release_frame(&mut self) -> Result<(), GrabError> {
        if !std::mem::take(&mut self.owns_duplication_frame) {
            return Ok(());
        }
        self.dupl.ReleaseFrame().map_err(|error| {
            self.invalidate_frame();
            self.lost = error.code() == DXGI_ERROR_ACCESS_LOST;
            GrabError::Capture(format!("ReleaseFrame: {error}"))
        })
    }

    pub fn damage(&self) -> Option<&[[i32; 4]]> {
        (!self.damage.is_empty()).then_some(self.damage.as_slice())
    }

    unsafe fn collect_frame_damage(&mut self, metadata_bytes: u32) -> Option<()> {
        let total = metadata_bytes as usize;
        if total == 0 || total > MAX_DAMAGE_METADATA_BYTES {
            return None;
        }

        let move_size = size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        let dirty_size = size_of::<RECT>();
        self.move_rects
            .resize(total.div_ceil(move_size), DXGI_OUTDUPL_MOVE_RECT::default());
        self.dirty_rects
            .resize(total.div_ceil(dirty_size), RECT::default());
        let mut move_bytes = 0;
        let mut dirty_bytes = 0;
        self.dupl
            .GetFrameMoveRects(
                metadata_bytes,
                self.move_rects.as_mut_ptr(),
                &mut move_bytes,
            )
            .ok()?;
        self.dupl
            .GetFrameDirtyRects(
                metadata_bytes,
                self.dirty_rects.as_mut_ptr(),
                &mut dirty_bytes,
            )
            .ok()?;

        if move_bytes.checked_add(dirty_bytes) != Some(metadata_bytes)
            || move_bytes as usize % move_size != 0
            || dirty_bytes as usize % dirty_size != 0
        {
            return None;
        }
        let move_count = move_bytes as usize / move_size;
        let dirty_count = dirty_bytes as usize / dirty_size;
        self.damage.reserve(2 * move_count + dirty_count);
        for moved in &self.move_rects[..move_count] {
            let destination = texture_bounds(moved.DestinationRect, self.width, self.height)?;
            let left = moved.SourcePoint.x;
            let top = moved.SourcePoint.y;
            let source = RECT {
                left,
                top,
                right: left.checked_add(destination[2] - destination[0])?,
                bottom: top.checked_add(destination[3] - destination[1])?,
            };
            self.damage
                .push(texture_bounds(source, self.width, self.height)?);
            self.damage.push(destination);
        }
        for &rect in &self.dirty_rects[..dirty_count] {
            self.damage
                .push(texture_bounds(rect, self.width, self.height)?);
        }
        Some(())
    }

    /// 设置抓屏等待超时（毫秒）。调用方应按帧间隔动态调整。
    pub fn set_timeout_ms(&mut self, ms: u32) {
        self.timeout_ms = ms.clamp(1, 500);
    }

    pub fn frame(&self) -> &[u8] {
        &self.buf
    }

    /// 移交完整帧。回收同尺寸缓冲可减少后续分配。
    pub fn take_frame(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    /// 回收同尺寸的内存。下一次成功采集会覆盖所有像素。
    pub fn recycle(&mut self, buf: Vec<u8>) {
        let need = self.stride * self.height as usize;
        if buf.len() == need {
            self.buf = buf;
        }
    }

    pub fn has_frame(&self) -> bool {
        self.have_frame
    }
}

impl Drop for DxgiCapturer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.release_frame();
        }
    }
}

unsafe fn readback(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    stride: usize,
    rows: usize,
    scrgb: bool,
    plan: &CopyPlan<'_>,
    baseline: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<(), GrabError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    context
        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .map_err(|e| GrabError::Readback(format!("Map: {e}")))?;
    let frame = MappedFrame::new(&mapped, stride, rows, scrgb);
    if let Some(frame) = &frame {
        if matches!(plan, CopyPlan::Full) {
            // 高运动时直接写入输出，避免额外整帧拷贝。容量留给下次局部更新。
            baseline.clear();
            frame.copy_full(out);
        } else if baseline.is_empty() {
            frame.copy_full(baseline);
        } else {
            plan.for_each_region(|region| frame.copy_region(region, baseline));
        }
    }
    context.Unmap(staging, 0);
    if frame.is_none() {
        return Err(GrabError::Readback(
            "Map returned an invalid surface".into(),
        ));
    }
    if !baseline.is_empty() {
        // 输出 Vec 的来源和内容未知。用 CPU 内存生成完整帧，避免整帧读取映射内存。
        out.clear();
        out.extend_from_slice(baseline);
    }
    Ok(())
}

struct MappedFrame {
    src: *const u8,
    pitch: usize,
    stride: usize,
    rows: usize,
    scrgb: bool,
}

impl MappedFrame {
    fn new(mapped: &D3D11_MAPPED_SUBRESOURCE, stride: usize, rows: usize, scrgb: bool) -> Option<Self> {
        let src = mapped.pData.cast::<u8>();
        let pitch = mapped.RowPitch as usize;
        (!src.is_null() && pitch >= stride.checked_mul(if scrgb { 2 } else { 1 })? && pitch.checked_mul(rows)? <= isize::MAX as usize)
            .then_some(Self {
                src,
                pitch,
                stride,
                rows,
                scrgb,
            })
    }

    unsafe fn copy_full(&self, out: &mut Vec<u8>) {
        let len = self.stride * self.rows;
        if self.scrgb {
            // Conversion overwrites every pixel, so keep the initialized
            // bytes of a recycled buffer instead of zeroing them again.
            out.resize(len, 0);
            self.convert_rows(0, self.rows, 0, self.stride, out);
            return;
        }
        out.clear();
        if self.pitch == self.stride {
            out.extend_from_slice(std::slice::from_raw_parts(self.src, len));
        } else {
            out.reserve(len);
            for y in 0..self.rows {
                let row = std::slice::from_raw_parts(self.src.add(y * self.pitch), self.stride);
                out.extend_from_slice(row);
            }
        }
    }

    unsafe fn convert_rows(&self, top: usize, bottom: usize, x: usize, len: usize, out: &mut [u8]) {
        for y in top..bottom {
            let start = y * self.stride + x;
            let src = std::slice::from_raw_parts(self.src.add(y * self.pitch + x * 2), len * 2);
            hdr::row(src, &mut out[start..start + len]);
        }
    }

    unsafe fn copy_region(&self, region: D3D11_BOX, out: &mut [u8]) {
        let x = region.left as usize * 4;
        let len = region.right as usize * 4 - x;
        let top = region.top as usize;
        let bottom = region.bottom as usize;
        if self.scrgb {
            self.convert_rows(top, bottom, x, len, out);
        } else if len == self.stride && self.pitch == self.stride {
            let range = top * self.stride..bottom * self.stride;
            let src = std::slice::from_raw_parts(self.src.add(range.start), range.len());
            out[range].copy_from_slice(src);
        } else {
            for y in top..bottom {
                let start = y * self.stride + x;
                let src = std::slice::from_raw_parts(self.src.add(y * self.pitch + x), len);
                out[start..start + len].copy_from_slice(src);
            }
        }
    }
}

fn texture_bounds(rect: RECT, width: i32, height: i32) -> Option<[i32; 4]> {
    let RECT {
        left,
        top,
        right,
        bottom,
    } = rect;
    (0 <= left && left < right && right <= width && 0 <= top && top < bottom && bottom <= height)
        .then_some([left, top, right, bottom])
}

enum CopyPlan<'a> {
    Full,
    Bounds(D3D11_BOX),
    Regions(&'a [[i32; 4]]),
    Groups([Option<[i32; 4]>; 4]),
}

impl CopyPlan<'_> {
    fn for_each_region(&self, mut copy: impl FnMut(D3D11_BOX)) {
        match self {
            Self::Full => {}
            Self::Bounds(region) => copy(*region),
            Self::Regions(regions) => regions.iter().for_each(|&rect| copy(copy_box(rect))),
            Self::Groups(groups) => groups
                .iter()
                .flatten()
                .for_each(|&rect| copy(copy_box(rect))),
        }
    }

    unsafe fn copy_texture(
        &self,
        context: &ID3D11DeviceContext,
        staging: &ID3D11Texture2D,
        texture: &ID3D11Texture2D,
    ) {
        if matches!(self, Self::Full) {
            context.CopyResource(staging, texture);
        } else {
            self.for_each_region(|region| {
                context.CopySubresourceRegion(
                    staging,
                    0,
                    region.left,
                    region.top,
                    0,
                    texture,
                    0,
                    Some(&region),
                );
            });
        }
    }
}

fn copy_plan(damage: &[[i32; 4]], width: i32, height: i32) -> CopyPlan<'_> {
    // collect_frame_damage has validated these rectangles against the surface.
    let Some(bounds) = damage.iter().copied().reduce(enclose) else {
        return CopyPlan::Full;
    };
    let area =
        |[left, top, right, bottom]: [i32; 4]| i64::from(right - left) * i64::from(bottom - top);
    let budget = i64::from(width) * i64::from(height) / 8;
    let bounded = area(bounds);
    if (2..=MAX_REGION_COPIES).contains(&damage.len()) {
        let total = damage.iter().copied().map(area).sum::<i64>();
        if total <= budget && (bounded > budget || bounded > total * 2) {
            return CopyPlan::Regions(damage);
        }
    }
    if bounded <= budget {
        return CopyPlan::Bounds(copy_box(bounds));
    }
    if damage.len() <= MAX_REGION_COPIES {
        return CopyPlan::Full;
    }

    // A wide bounding box can still contain a few tight groups of updates.
    // Keep each rectangle intact so a move source or destination can straddle a split.
    let mid_x = midpoint(bounds[0], bounds[2]);
    let mid_y = midpoint(bounds[1], bounds[3]);
    let mut groups = [None; 4];
    for &rect in damage {
        let column = usize::from(midpoint(rect[0], rect[2]) >= mid_x);
        let row = usize::from(midpoint(rect[1], rect[3]) >= mid_y);
        let group = &mut groups[row * 2 + column];
        *group = Some(group.map_or(rect, |previous| enclose(previous, rect)));
    }
    if groups.iter().flatten().copied().map(area).sum::<i64>() <= budget {
        CopyPlan::Groups(groups)
    } else {
        CopyPlan::Full
    }
}

fn midpoint(start: i32, end: i32) -> i32 {
    start + (end - start) / 2
}

fn enclose(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn copy_box([left, top, right, bottom]: [i32; 4]) -> D3D11_BOX {
    D3D11_BOX {
        left: left as u32,
        top: top as u32,
        front: 0,
        right: right as u32,
        bottom: bottom as u32,
        back: 1,
    }
}

#[cfg(test)]
#[test]
fn distant_small_regions_do_not_force_a_full_surface_copy() {
    let size = (1920, 1080);
    let far = [[0, 0, 64, 64], [1856, 1016, 1920, 1080]];
    assert!(
        matches!(copy_plan(&far, size.0, size.1), CopyPlan::Regions(regions) if regions == far)
    );
    let adjacent = [[0, 0, 64, 64], [64, 0, 128, 64]];
    assert!(
        matches!(copy_plan(&adjacent, size.0, size.1), CopyPlan::Bounds(region) if region.right == 128)
    );
    assert!(matches!(
        copy_plan(&[[0, 0, 1920, 1080]], size.0, size.1),
        CopyPlan::Full
    ));
}

#[cfg(test)]
#[test]
fn many_small_updates_can_use_grouped_copies() {
    let mut damage = Vec::new();
    for (x, y) in [(0, 0), (1808, 0), (0, 968), (1808, 968)] {
        for offset in [0, 40, 80] {
            damage.push([x + offset, y + offset, x + offset + 32, y + offset + 32]);
        }
    }
    // This update spans the vertical split and must be copied in full.
    damage.push([950, 32, 990, 64]);

    let CopyPlan::Groups(groups) = copy_plan(&damage, 1920, 1080) else {
        panic!("sparse updates should use grouped copies");
    };
    assert_eq!(
        groups,
        [
            Some([0, 0, 112, 112]),
            Some([950, 0, 1920, 112]),
            Some([0, 968, 112, 1080]),
            Some([1808, 968, 1920, 1080]),
        ],
    );

    damage.push([0, 0, 1920, 1080]);
    assert!(matches!(copy_plan(&damage, 1920, 1080), CopyPlan::Full));
    assert!(matches!(copy_plan(&[], 1920, 1080), CopyPlan::Full));
}

// The monitor list is in desktop order, not adapter order. On hybrid graphics
// systems a dock or an external monitor may be driven by a different GPU.
fn pick_output(monitor_index: usize) -> Result<(IDXGIAdapter, IDXGIOutput), String> {
    let monitors = crate::capture::enumerate_monitor_infos();
    let target = monitors.get(monitor_index).ok_or("找不到指定的显示器")?;
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| format!("DXGI factory: {e}"))?;
        for gpu in 0.. {
            let adapter = match factory.EnumAdapters1(gpu) {
                Ok(adapter) => adapter,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(format!("EnumAdapters1: {e}")),
            };
            for index in 0.. {
                let Ok(output) = adapter.EnumOutputs(index) else { break };
                let Ok(desc) = output.GetDesc() else { continue };
                if matches_monitor(&desc, target) {
                    return Ok((adapter.cast().map_err(|e| format!("IDXGIAdapter: {e}"))?, output));
                }
            }
        }
    }
    Err("显示输出已变更或不可用".into())
}

fn matches_monitor(desc: &DXGI_OUTPUT_DESC, target: &crate::capture::MonitorInfo) -> bool {
    let pos = desc.DesktopCoordinates;
    let name = desc.DeviceName.split(|&unit| unit == 0).next().unwrap_or_default();
    desc.AttachedToDesktop.as_bool()
        && String::from_utf16_lossy(name).eq_ignore_ascii_case(&target.name)
        && (pos.left, pos.top, pos.right, pos.bottom)
            == (target.x, target.y, target.x + target.width, target.y + target.height)
}

#[test]
fn monitor_match_requires_active_device_name_and_current_geometry() {
    let monitor = crate::capture::MonitorInfo {
        name: "DISPLAY2".into(), x: -1920, y: 0, width: 1920, height: 1080, primary: false,
    };
    let mut desc = DXGI_OUTPUT_DESC::default();
    desc.DesktopCoordinates = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
    desc.AttachedToDesktop = TRUE;
    assert!(!matches_monitor(&desc, &monitor));
    for (unit, value) in desc.DeviceName.iter_mut().zip("display2".encode_utf16()) { *unit = value; }
    assert!(matches_monitor(&desc, &monitor));
    desc.DesktopCoordinates.bottom = 1440;
    assert!(!matches_monitor(&desc, &monitor));
    desc.DesktopCoordinates.bottom = 1080;
    desc.AttachedToDesktop = FALSE;
    assert!(!matches_monitor(&desc, &monitor));
}

fn create_staging(
    device: &ID3D11Device,
    width: i32,
    height: i32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, String> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| format!("CreateTexture2D: {e}"))?;
        tex.ok_or_else(|| "staging texture 创建失败".into())
    }
}

#[cfg(test)]
mod readback_tests {
    use super::*;

    #[test]
    #[ignore = "requires hardware D3D11 video processor and MF H.264 encoder/decoder"]
    fn native_texture_round_trip_preserves_red_and_blue() {
        texture_round_trip(rcremote::proto::VIDEO_CODEC_H264);
    }

    #[test]
    #[ignore = "requires HEVC hardware encode and D3D11 decode"]
    fn native_texture_round_trip_hevc() {
        assert!(crate::hardware_video::hevc_available(), "no HEVC encoder");
        texture_round_trip(rcremote::proto::VIDEO_CODEC_HEVC);
    }

    #[test]
    #[ignore = "requires AV1 hardware encode and D3D11 decode"]
    fn native_texture_round_trip_av1() {
        assert!(crate::hardware_video::av1_available(), "no AV1 encoder");
        texture_round_trip(rcremote::proto::VIDEO_CODEC_AV1);
    }

    fn texture_round_trip(codec: u8) {
        use std::ffi::c_void;
        use crate::hardware_video::Encoder;
        unsafe extern "C" {
            fn rcr_mf_decoder_new_av1_gpu(w: u32, h: u32, device: *mut c_void) -> *mut c_void;
            fn rcr_mf_decoder_new_hevc_gpu(w: u32, h: u32, device: *mut c_void) -> *mut c_void;
            fn rcr_mf_decoder_new_gpu(w: u32, h: u32, device: *mut c_void) -> *mut c_void;
            fn rcr_mf_decoder_push_gpu(ctx: *mut c_void, input: *const u8, len: usize,
                pts: i64, out: *mut *mut c_void, output_pts: *mut i64) -> i32;
            fn rcr_mf_decoder_free(ctx: *mut c_void);
        }
        struct Decoder(*mut c_void);
        impl Drop for Decoder {
            fn drop(&mut self) { unsafe { rcr_mf_decoder_free(self.0) }; }
        }
        let (device, _) = create_device().unwrap();
        let (w, h) = (1920, 1080);
        let mut pixels = vec![0u8; w * h * 4];
        for (i, px) in pixels.chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(if i % w < w / 2 { &[0,0,255,255] } else { &[255,0,0,255] });
        }
        let source = upload(&device, w as i32, h as i32, &pixels);
        let mut encoder = Encoder::with_video_codec(w as u32, h as u32, 60, 12000, codec).unwrap();
        let create = match codec {
            rcremote::proto::VIDEO_CODEC_AV1 => rcr_mf_decoder_new_av1_gpu,
            rcremote::proto::VIDEO_CODEC_HEVC => rcr_mf_decoder_new_hevc_gpu,
            _ => rcr_mf_decoder_new_gpu,
        };
        let decoder = Decoder(unsafe { create(w as u32, h as u32, std::ptr::null_mut()) });
        assert!(!decoder.0.is_null(), "GPU decoder unavailable");
        let mut decoded = 0;
        let mut encoded = 0;
        let mut last = None;
        let mut timings = Vec::new();
        for n in 0..72 {
            let start = std::time::Instant::now();
            let (_, unit) = encoder.submit(&[], 0, Some(&source), false).unwrap();
            if n >= 12 { timings.push(start.elapsed().as_micros()); }
            let Some(unit) = unit else { continue };
            encoded += 1;
            let mut raw = std::ptr::null_mut();
            let mut pts = -1;
            let status = unsafe { rcr_mf_decoder_push_gpu(decoder.0, unit.bytes.as_ptr(),
                unit.bytes.len(), unit.pts, &mut raw, &mut pts) };
            if status == 0 { continue; }
            assert_eq!(status, 1, "GPU decoder failure {status:#x}");
            assert!(!raw.is_null());
            assert!((0..=unit.pts).contains(&pts));
            last = Some(unsafe { ID3D11Texture2D::from_raw(raw) });
            decoded += 1;
        }
        timings.sort_unstable();
        println!("GPU 1080p codec={codec}: encoded={encoded} decoded={decoded} submit_us_p50={} p95={}", timings[29], timings[56]);
        assert!(decoded >= 60);
        // Only the test reads back the last image to verify color and channel order.
        let texture = last.unwrap();
        let device = unsafe { texture.GetDevice().unwrap() };
        let ctx = unsafe { device.GetImmediateContext().unwrap() };
        let staging = create_staging(&device, w as i32, h as i32, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
        let mut out = Vec::new();
        unsafe {
            ctx.CopyResource(&staging, &texture);
            readback(&ctx, &staging, w*4, h, false, &CopyPlan::Full, &mut Vec::new(), &mut out).unwrap();
        }
        for x in [w/4, w*3/4] {
            let pos = (h/2*w+x)*4;
            let px = &out[pos..pos+3];
            assert!(px.iter().zip(&pixels[pos..pos+3]).all(|(a,b)| a.abs_diff(*b)<24), "BGRA at {x}: {px:?}");
        }
    }

    #[test]
    fn scrgb_full_readback_overwrites_a_recycled_buffer_with_padded_rows() {
        let mut source = [0u8; 32];
        source[16..24].copy_from_slice(&[0, 0x3c, 0, 0x38, 0, 0x34, 0, 0x3c]);
        let mapped = D3D11_MAPPED_SUBRESOURCE {
            pData: source.as_mut_ptr().cast(),
            RowPitch: 16,
            ..Default::default()
        };
        let frame = MappedFrame::new(&mapped, 4, 2, true).unwrap();
        let mut expected = [0u8; 8];
        hdr::row(&source[..8], &mut expected[..4]);
        hdr::row(&source[16..24], &mut expected[4..]);

        for len in [4, 8, 12] {
            let mut out = Vec::with_capacity(12);
            out.resize(len, 0xA5);
            let allocation = out.as_ptr();
            unsafe { frame.copy_full(&mut out) };
            assert_eq!(out, expected);
            assert_eq!(out.as_ptr(), allocation);
        }
    }

    fn upload(device: &ID3D11Device, width: i32, height: i32, pixels: &[u8]) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width as u32,
            Height: height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width as u32 * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))
                .unwrap()
        };
        texture.unwrap()
    }

    #[test]
    fn offscreen_readback_patches_the_private_baseline_across_stale_and_missing_recycle() {
        let (device, context) = create_device().unwrap();
        let (width, height) = (1937, 192);
        let stride = width as usize * 4;
        let staging = create_staging(&device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM).unwrap();
        let mut pixels: Vec<_> = (0..stride * height as usize)
            .map(|i| (i ^ (i >> 9)) as u8)
            .collect();
        let mut baseline = Vec::new();
        let mut out = Vec::new();

        let sparse = [
            [7, 5, 23, 19],
            [1810, 131, 1826, 145],
            [1800, 155, 1809, 165],
        ];
        let groups: Vec<_> = [4, width - 60]
            .into_iter()
            .flat_map(|x| {
                [6, 145].into_iter().flat_map(move |y| {
                    [0, 12, 24]
                        .into_iter()
                        .map(move |d| [x + d, y + d, x + d + 8, y + d + 8])
                })
            })
            .collect();
        let full = [[0, 0, width, height]];
        let scroll = [[1, 0, width, height - 10], [1, 10, width, height]];
        for (i, (changes, metadata)) in [
            (&full[..], &[][..]),
            (&sparse, &sparse[..]),
            (&groups, &groups[..]),
            (&sparse, &sparse[..]),
            (&scroll, &[][..]), // no usable metadata after missed frames or a layout reset
            (&sparse, &sparse[..]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut changes = changes;
            if i == 3 {
                let [left, top, right, bottom] = sparse[0];
                let [dest_x, dest_y, ..] = sparse[1];
                for y in 0..(bottom - top) as usize {
                    let src = (top as usize + y) * stride + left as usize * 4;
                    let dst = (dest_y as usize + y) * stride + dest_x as usize * 4;
                    pixels.copy_within(src..src + (right - left) as usize * 4, dst);
                }
                changes = &sparse[2..];
            }
            if i == 4 {
                pixels.copy_within(..(height as usize - 10) * stride, 10 * stride);
            }
            for &[left, top, right, bottom] in changes {
                for y in top as usize..bottom as usize {
                    for pixel in
                        &mut pixels[y * stride + left as usize * 4..y * stride + right as usize * 4]
                    {
                        *pixel ^= 0x39;
                    }
                }
            }
            if i == 2 {
                out.fill(0xa5); // same-size modified recycle
            }
            if i == 3 {
                out = Vec::new(); // released by the caller without recycling
            }
            let allocation = (out.capacity() >= pixels.len()).then(|| out.as_ptr());
            let texture = upload(&device, width, height, &pixels);
            let plan = copy_plan(metadata, width, height);
            unsafe {
                plan.copy_texture(&context, &staging, &texture);
                readback(
                    &context,
                    &staging,
                    stride,
                    height as usize,
                    false,
                    &plan,
                    &mut baseline,
                    &mut out,
                )
                .unwrap();
            }
            assert_eq!(out, pixels, "frame {i}");
            if let Some(allocation) = allocation {
                assert_eq!(out.as_ptr(), allocation);
            }
        }
    }

    #[test]
    fn a_failed_map_is_a_readback_error() {
        let (device, context) = create_device().unwrap();
        let pixels = vec![0; 16 * 16 * 4];
        // A GPU-only default texture cannot be mapped for CPU read access.
        let texture = upload(&device, 16, 16, &pixels);
        let mut out = pixels;
        let result = unsafe {
            readback(
                &context,
                &texture,
                16 * 4,
                16,
                false,
                &CopyPlan::Full,
                &mut Vec::new(),
                &mut out,
            )
        };
        assert!(matches!(result, Err(GrabError::Readback(_))));
    }
}
