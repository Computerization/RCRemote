//! DXGI Desktop Duplication 采集（Win8+）
//!
//! 为什么需要：GDI BitBlt 在 1080p 下实测 28.5ms/帧（≈35fps 上限），
//! 而 DXGI 桌面复制走 GPU 拷贝，通常 1~4ms/帧。
//!
//! 设计：
//! * staging texture 保留上一帧，小范围更新时只从 GPU 拷贝变更区域
//! * 每次成功采集仍输出完整 BGRA 帧
//! * 无更新时返回 false 复用上一帧（不黑屏）
//! * 初始化失败（远程桌面会话/虚拟机/驱动不支持）由调用方回退 GDI

#![cfg(windows)]

use std::mem::size_of;
use windows::core::Interface;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

const MAX_DAMAGE_METADATA_BYTES: usize = 64 * 1024;
const MAX_REGION_COPIES: usize = 8;

pub struct DxgiCapturer {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    pub width: i32,
    pub height: i32,
    pub stride: usize,
    pub buf: Vec<u8>,
    pub origin: (i32, i32),
    pub monitor_index: usize,
    have_frame: bool,
    // 上次桌面已完整存入 staging，且可作为 DXGI 更新元数据的基准。
    damage_base_valid: bool,
    move_rects: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty_rects: Vec<RECT>,
    damage: Vec<[i32; 4]>,
    lost: bool,
    /// AcquireNextFrame 的等待上限（毫秒），由上层按目标帧率设置
    timeout_ms: u32,
}

unsafe impl Send for DxgiCapturer {}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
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
        if D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature),
            Some(&mut context),
        )
        .is_err()
        {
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
            let (device, context) = create_device()?;
            let dxgi_device: IDXGIDevice =
                device.cast().map_err(|e| format!("IDXGIDevice: {e}"))?;
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("GetAdapter: {e}"))?;
            let output = pick_output(&adapter, monitor_index)?;
            let desc = output.GetDesc().map_err(|e| format!("GetDesc: {e}"))?;
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                return Err("此输出的旋转模式需使用 GDI 采集".into());
            }
            let out1: IDXGIOutput1 = output.cast().map_err(|e| format!("IDXGIOutput1: {e}"))?;
            let dupl = out1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput 失败: {e}"))?;

            let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1);
            let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1);
            let staging = create_staging(&device, width, height)?;
            let stride = width as usize * 4;

            Ok(DxgiCapturer {
                _device: device,
                context,
                dupl,
                staging,
                width,
                height,
                stride,
                buf: vec![0u8; stride * height as usize],
                origin: (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top),
                monitor_index,
                have_frame: false,
                damage_base_valid: false,
                move_rects: Vec::new(),
                dirty_rects: Vec::new(),
                damage: Vec::new(),
                lost: false,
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
        self.damage.clear();
        if self.lost {
            return Err("DXGI access lost".into());
        }
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let hr = self
                .dupl
                .AcquireNextFrame(self.timeout_ms, &mut frame_info, &mut resource);

            if let Err(err) = hr {
                let code = err.code().0 as u32;
                if code == DXGI_ERROR_WAIT_TIMEOUT.0 as u32 {
                    return Ok(false);
                }
                self.damage_base_valid = false;
                if code == DXGI_ERROR_ACCESS_LOST.0 as u32 {
                    self.lost = true;
                    return Err("DXGI access lost（分辨率/会话切换）".into());
                }
                return Err(format!("AcquireNextFrame: {err}"));
            }

            let desktop_updated = frame_info.LastPresentTime != 0;
            if self.have_frame && !desktop_updated {
                self.release_frame()?;
                return Ok(false);
            }
            // DXGI 元数据以此前获取的桌面为基准。拿到新桌面后，只有成功读回
            // 才能让下一帧继续用这个基准。
            let can_compare = std::mem::take(&mut self.damage_base_valid);
            let res = match resource {
                Some(r) => r,
                None => {
                    self.release_frame()?;
                    return Ok(false);
                }
            };
            let texture: ID3D11Texture2D = match res.cast() {
                Ok(t) => t,
                Err(e) => {
                    self.release_frame()?;
                    return Err(format!("cast texture: {e}"));
                }
            };
            let known_damage = collect_damage
                && can_compare
                && desktop_updated
                && frame_info.AccumulatedFrames != 0
                && self
                    .collect_frame_damage(frame_info.TotalMetadataBufferSize)
                    .is_some();
            let copy = if known_damage {
                copy_plan(&self.damage, self.width, self.height)
            } else {
                CopyPlan::Full
            };
            // The staging texture retains the baseline regardless of which CPU
            // buffer recycle returned. All regions come from the same new image.
            match copy {
                CopyPlan::Full => self.context.CopyResource(&self.staging, &texture),
                CopyPlan::Bounds(region) => self.copy_region(&texture, &region),
                CopyPlan::Regions(regions) => {
                    for &rect in regions {
                        self.copy_region(&texture, &copy_box(rect));
                    }
                }
                CopyPlan::Groups(groups) => {
                    for rect in groups.into_iter().flatten() {
                        self.copy_region(&texture, &copy_box(rect));
                    }
                }
            }
            let ok = self.readback();
            self.release_frame()?;
            if !known_damage || !ok {
                self.damage.clear();
            }
            if ok {
                self.have_frame = true;
                self.damage_base_valid = desktop_updated;
            }
            Ok(ok)
        }
    }

    unsafe fn copy_region(&self, texture: &ID3D11Texture2D, region: &D3D11_BOX) {
        self.context.CopySubresourceRegion(
            &self.staging, 0, region.left, region.top, 0, texture, 0, Some(region),
        );
    }

    unsafe fn release_frame(&mut self) -> Result<(), String> {
        self.dupl.ReleaseFrame().map_err(|error| {
            self.damage.clear();
            self.damage_base_valid = false;
            self.lost = error.code() == DXGI_ERROR_ACCESS_LOST;
            format!("ReleaseFrame: {error}")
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

    unsafe fn readback(&mut self) -> bool {
        let need = self.stride * self.height as usize;
        // 自愈：缓冲被 take 走后如果调用方没还回来（或还原了错的长度），
        // 这里补上。少了这一步，take/recycle 的配错会直接写越界 → 进程 abort，
        // 而 panic=abort 下连日志都留不下，极难排查。
        if self.buf.len() != need {
            self.buf = vec![0u8; need];
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if self
            .context
            .Map(
                &self.staging,
                0,
                D3D11_MAP_READ,
                0,
                Some(&mut mapped as *mut _),
            )
            .is_err()
        {
            return false;
        }
        let src = mapped.pData as *const u8;
        let src_pitch = mapped.RowPitch as usize;
        let dst_pitch = self.stride;
        let rows = self.height as usize;
        if src.is_null() || src_pitch < dst_pitch {
            self.context.Unmap(&self.staging, 0);
            return false;
        }
        if src_pitch == dst_pitch {
            std::ptr::copy_nonoverlapping(src, self.buf.as_mut_ptr(), dst_pitch * rows);
        } else {
            for (y, row) in self.buf.chunks_exact_mut(dst_pitch).enumerate() {
                std::ptr::copy_nonoverlapping(src.add(y * src_pitch), row.as_mut_ptr(), dst_pitch);
            }
        }
        self.context.Unmap(&self.staging, 0);
        true
    }

    pub fn frame(&self) -> &[u8] {
        &self.buf
    }

    /// 把缓冲 swap 出去交给调用方，自己留一个空的
    ///
    /// 这样调用方拿到的是原缓冲（零拷贝），下一帧 `readback` 之前
    /// 必须通过 `recycle` 把等长缓冲还回来，否则 `readback` 会写越界。
    /// 所以 `readback` 里也做了尺寸自愈，见那段注释。
    pub fn take_frame(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    /// 回收缓冲
    ///
    /// 接受任何长度 —— 只要和当前分辨率匹配就用，否则丢弃。
    /// 旧实现写成 `if buf.len() == need && self.buf.len() != need`，
    /// take 之后 self.buf 长度为 0，条件永远成立，
    /// 但如果调用方 recycle 了错误长度的缓冲（比如分辨率刚变），
    /// 下一次 readback 就会踩越界，最终进程 abort。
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

fn copy_plan(damage: &[[i32; 4]], width: i32, height: i32) -> CopyPlan<'_> {
    // collect_frame_damage has validated these rectangles against the surface.
    let Some(bounds) = damage.iter().copied().reduce(enclose) else {
        return CopyPlan::Full;
    };
    let area = |[left, top, right, bottom]: [i32; 4]| i64::from(right - left) * i64::from(bottom - top);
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
    assert!(matches!(copy_plan(&far, size.0, size.1), CopyPlan::Regions(regions) if regions == far));
    let adjacent = [[0, 0, 64, 64], [64, 0, 128, 64]];
    assert!(matches!(copy_plan(&adjacent, size.0, size.1), CopyPlan::Bounds(region) if region.right == 128));
    assert!(matches!(copy_plan(&[[0, 0, 1920, 1080]], size.0, size.1), CopyPlan::Full));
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

fn pick_output(adapter: &IDXGIAdapter, monitor_index: usize) -> Result<IDXGIOutput, String> {
    let monitors = crate::capture::enumerate_monitor_infos();
    let target = monitors.get(monitor_index).ok_or("找不到指定的显示器")?;
    unsafe {
        let mut index = 0;
        while let Ok(output) = adapter.EnumOutputs(index) {
            let desc = output.GetDesc().map_err(|error| error.to_string())?;
            let position = desc.DesktopCoordinates;
            if desc.AttachedToDesktop.as_bool()
                && (position.left, position.top, position.right, position.bottom)
                    == (
                        target.x,
                        target.y,
                        target.x + target.width,
                        target.y + target.height,
                    )
            {
                return Ok(output);
            }
            index += 1;
        }
    }
    Err("当前图形适配器没有指定的显示输出".into())
}

fn create_staging(
    device: &ID3D11Device,
    width: i32,
    height: i32,
) -> Result<ID3D11Texture2D, String> {
    unsafe {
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
