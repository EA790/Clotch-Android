use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIDevice1, IDXGIFactory1,
    IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, DXGI_ADAPTER_DESC1,
    DXGI_ERROR_MORE_DATA, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, DXGI_OUTPUT_DESC,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};

#[derive(Clone, Debug, Default)]
pub struct CursorState {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub shape_type: i32,
    pub shape: Vec<u8>,
}

pub struct DxgiDuplicator {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video_device: Option<ID3D11VideoDevice>,
    pub video_context: Option<ID3D11VideoContext>,
    pub duplication: Option<IDXGIOutputDuplication>,
    pub adapter: IDXGIAdapter1,
    pub monitor: HMONITOR,
    pub output: IDXGIOutput,
    pub vendor_id: u32,
    pub adapter_name: String,
    pub driver_version: String,
    pub src_width: u32,
    pub src_height: u32,
    pub cursor: CursorState,
}

fn duplicate_output_for_device(
    device: &ID3D11Device,
    output: &IDXGIOutput,
) -> Result<(IDXGIOutputDuplication, HMONITOR, u32, u32), windows::core::Error> {
    let output1: IDXGIOutput1 = output.cast()?;
    let duplication = output1
        .cast::<IDXGIOutput5>()
        .ok()
        .and_then(|o5| {
            let fmts = [DXGI_FORMAT_B8G8R8A8_UNORM];
            unsafe { o5.DuplicateOutput1(device, 0, &fmts) }.ok()
        })
        .ok_or_else(windows::core::Error::from_win32)
        .or_else(|_| unsafe { output1.DuplicateOutput(device) })?;
    let d = unsafe { output.GetDesc()? };
    let src_width = (d.DesktopCoordinates.right - d.DesktopCoordinates.left).max(64) as u32;
    let src_height = (d.DesktopCoordinates.bottom - d.DesktopCoordinates.top).max(64) as u32;
    Ok((duplication, d.Monitor, src_width, src_height))
}

impl DxgiDuplicator {
    fn try_create_from_device(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        target_monitor: Option<HMONITOR>,
        require_exact_monitor: bool,
    ) -> Result<Self, String> {
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let video_device: Option<ID3D11VideoDevice> = device.cast().ok();
        let video_context: Option<ID3D11VideoContext> = context.cast().ok();

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("cast IDXGIDevice: {e}"))?;
        unsafe {
            if let Ok(dxgi_dev1) = device.cast::<IDXGIDevice1>() {
                let _ = dxgi_dev1.SetMaximumFrameLatency(1);
            }
        }
        let dxgi_adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .map_err(|e| format!("IDXGIDevice::GetAdapter: {e}"))?
        };
        let adapter1: IDXGIAdapter1 = dxgi_adapter
            .cast()
            .map_err(|e| format!("cast IDXGIAdapter1: {e}"))?;
        let adapter_desc: DXGI_ADAPTER_DESC1 = unsafe {
            adapter1
                .GetDesc1()
                .map_err(|e| format!("GetDesc1: {e}"))?
        };

        let mut outputs: Vec<(IDXGIOutput, DXGI_OUTPUT_DESC)> = Vec::new();
        let mut out_idx = 0u32;
        while let Ok(out) = unsafe { dxgi_adapter.EnumOutputs(out_idx) } {
            out_idx += 1;
            if let Ok(desc) = unsafe { out.GetDesc() } {
                if desc.AttachedToDesktop.as_bool() {
                    if let Some(target_hmon) = target_monitor {
                        if desc.Monitor == target_hmon {
                            outputs.insert(0, (out, desc));
                            continue;
                        } else if require_exact_monitor {
                            continue;
                        }
                    }
                    outputs.push((out, desc));
                }
            }
        }

        let mut last_err = String::from("no attached outputs on adapter");
        for (output, _out_desc) in outputs {
            match duplicate_output_for_device(&device, &output) {
                Ok((duplication, monitor, src_width, src_height)) => {
                    let desc_len = adapter_desc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(adapter_desc.Description.len());
                    let adapter_name = String::from_utf16_lossy(
                        &adapter_desc.Description[..desc_len],
                    )
                    .trim()
                    .to_string();
                    let umd_ver = unsafe {
                        adapter1
                            .CheckInterfaceSupport(&IDXGIDevice::IID)
                            .unwrap_or(0) as u64
                    };
                    let driver_version = if umd_ver != 0 {
                        format!(
                            "{}.{}.{}.{}",
                            (umd_ver >> 48) & 0xFFFF,
                            (umd_ver >> 32) & 0xFFFF,
                            (umd_ver >> 16) & 0xFFFF,
                            umd_ver & 0xFFFF
                        )
                    } else {
                        format!("rev_{}", adapter_desc.Revision)
                    };
                    return Ok(Self {
                        device,
                        context,
                        video_device,
                        video_context,
                        duplication: Some(duplication),
                        adapter: adapter1,
                        monitor,
                        output,
                        vendor_id: adapter_desc.VendorId,
                        adapter_name,
                        driver_version,
                        src_width,
                        src_height,
                        cursor: CursorState::default(),
                    });
                }
                Err(e) => {
                    last_err = format!("DuplicateOutput failed: {e}");
                }
            }
        }

        Err(last_err)
    }

    pub fn new_for_window(target_hwnd: Option<HWND>) -> Result<Self, String> {
        let target_monitor: Option<HMONITOR> = target_hwnd.and_then(|hwnd| {
            if hwnd.0.is_null() {
                None
            } else {
                let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                if hmon.0.is_null() {
                    None
                } else {
                    Some(hmon)
                }
            }
        });

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut last_error = String::new();
        let video_bgra_flags = windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG(
            D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | 0x800,
        );

        let passes: &[bool] = if target_monitor.is_some() {
            &[true, false]
        } else {
            &[false]
        };

        for &require_exact in passes {
            let mut hw_dev: Option<ID3D11Device> = None;
            let mut hw_ctx: Option<ID3D11DeviceContext> = None;
            let mut hr = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    video_bgra_flags,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut hw_dev),
                    None,
                    Some(&mut hw_ctx),
                )
            };
            if hr.is_err() {
                hr = unsafe {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_HARDWARE,
                        None,
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&feature_levels),
                        D3D11_SDK_VERSION,
                        Some(&mut hw_dev),
                        None,
                        Some(&mut hw_ctx),
                    )
                };
            }
            if hr.is_ok() {
                if let (Some(dev), Some(ctx)) = (hw_dev, hw_ctx) {
                    match Self::try_create_from_device(
                        dev,
                        ctx,
                        target_monitor,
                        require_exact,
                    ) {
                        Ok(dupl) => return Ok(dupl),
                        Err(e) => last_error = e,
                    }
                }
            }

            if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
                let mut adapter_idx = 0u32;
                while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                    adapter_idx += 1;
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    let mut hr = unsafe {
                        D3D11CreateDevice(
                            &adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            None,
                            video_bgra_flags,
                            Some(&feature_levels),
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )
                    };
                    if hr.is_err() {
                        hr = unsafe {
                            D3D11CreateDevice(
                                &adapter,
                                D3D_DRIVER_TYPE_UNKNOWN,
                                None,
                                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                Some(&feature_levels),
                                D3D11_SDK_VERSION,
                                Some(&mut device),
                                None,
                                Some(&mut context),
                            )
                        };
                    }
                    if hr.is_ok() {
                        if let (Some(dev), Some(ctx)) = (device, context) {
                            match Self::try_create_from_device(
                                dev,
                                ctx,
                                target_monitor,
                                require_exact,
                            ) {
                                Ok(dupl) => return Ok(dupl),
                                Err(e) => last_error = e,
                            }
                        }
                    }
                }
            }
        }

        Err(if last_error.is_empty() {
            "failed to initialize DXGI desktop duplication".to_string()
        } else {
            last_error
        })
    }

    pub fn reinitialize_duplication(&mut self) -> Result<(), String> {
        self.reinitialize_for_window(None)
    }

    pub fn reinitialize_for_window(&mut self, target_hwnd: Option<HWND>) -> Result<(), String> {
        self.duplication = None;
        if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
            if let Ok(fresh) = Self::new_for_window(target_hwnd) {
                *self = fresh;
                return Ok(());
            }
            return Err(format!(
                "DXGI device removed: 0x{:08x}",
                reason.code().0 as u32
            ));
        }

        let desired_monitor: Option<HMONITOR> = target_hwnd.and_then(|hwnd| {
            if hwnd.0.is_null() {
                None
            } else {
                let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                (!hmon.0.is_null()).then_some(hmon)
            }
        });
        let target_hmon = desired_monitor.unwrap_or(self.monitor);
        let same_output = desired_monitor.map_or(true, |m| m == self.monitor);

        if same_output {
            if let Ok((dupl, hmon, w, h)) = duplicate_output_for_device(&self.device, &self.output) {
                self.video_device = self.device.cast().ok();
                self.video_context = self.context.cast().ok();
                self.monitor = hmon;
                self.src_width = w;
                self.src_height = h;
                self.duplication = Some(dupl);
                self.cursor = CursorState::default();
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }

        let dxgi_device: IDXGIDevice = self
            .device
            .cast()
            .map_err(|e| format!("cast IDXGIDevice: {e}"))?;
        let dxgi_adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .map_err(|e| format!("GetAdapter: {e}"))?
        };
        let mut matched_output: Option<IDXGIOutput> = None;
        let mut fallback_output: Option<IDXGIOutput> = None;
        let mut out_idx = 0u32;
        while let Ok(cand) = unsafe { dxgi_adapter.EnumOutputs(out_idx) } {
            out_idx += 1;
            if let Ok(desc) = unsafe { cand.GetDesc() } {
                if desc.AttachedToDesktop.as_bool() {
                    if fallback_output.is_none() {
                        fallback_output = Some(cand.clone());
                    }
                    if !target_hmon.0.is_null() && desc.Monitor == target_hmon {
                        matched_output = Some(cand);
                        break;
                    }
                }
            }
        }
        if matched_output.is_none() && desired_monitor.is_some() {
            let fresh = Self::new_for_window(target_hwnd)?;
            *self = fresh;
            return Ok(());
        }
        let output = matched_output
            .or(fallback_output)
            .ok_or_else(|| "no attached output available on adapter".to_string())?;
        let (dupl, hmon, w, h) = duplicate_output_for_device(&self.device, &output)
            .map_err(|e| format!("re-DuplicateOutput failed: 0x{:08x} ({e})", e.code().0 as u32))?;
        self.video_device = self.device.cast().ok();
        self.video_context = self.context.cast().ok();
        self.monitor = hmon;
        self.src_width = w;
        self.src_height = h;
        self.output = output;
        self.duplication = Some(dupl);
        self.cursor = CursorState::default();
        Ok(())
    }

    pub fn update_cursor(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> bool {
        if info.LastMouseUpdateTime == 0 {
            return false;
        }
        let vis = info.PointerPosition.Visible.as_bool();
        let x = info.PointerPosition.Position.x;
        let y = info.PointerPosition.Position.y;
        let mut changed =
            vis != self.cursor.visible || (vis && (x != self.cursor.x || y != self.cursor.y));
        self.cursor.visible = vis;
        self.cursor.x = x;
        self.cursor.y = y;

        if info.PointerShapeBufferSize > 0 {
            if let Some(ref dupl) = self.duplication {
                let cap = (info.PointerShapeBufferSize as usize).min(16 * 1024 * 1024);
                if cap > 0 {
                    self.cursor.shape.resize(cap, 0);
                    let mut req = 0u32;
                    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    let mut res = unsafe {
                        dupl.GetFramePointerShape(
                            cap as u32,
                            self.cursor.shape.as_mut_ptr() as *mut _,
                            &mut req,
                            &mut shape_info,
                        )
                    };
                    if let Err(ref e) = res {
                        if e.code() == DXGI_ERROR_MORE_DATA
                            && req > 0
                            && (req as usize) <= 16 * 1024 * 1024
                        {
                            let need = req as usize;
                            self.cursor.shape.resize(need, 0);
                            res = unsafe {
                                dupl.GetFramePointerShape(
                                    need as u32,
                                    self.cursor.shape.as_mut_ptr() as *mut _,
                                    &mut req,
                                    &mut shape_info,
                                )
                            };
                        }
                    }
                    if res.is_ok() {
                        let used = (req as usize).min(self.cursor.shape.len());
                        self.cursor.shape.truncate(used);
                        self.cursor.width = shape_info.Width;
                        self.cursor.height = shape_info.Height;
                        self.cursor.pitch = shape_info.Pitch;
                        self.cursor.hot_x = shape_info.HotSpot.x;
                        self.cursor.hot_y = shape_info.HotSpot.y;
                        self.cursor.shape_type = shape_info.Type as i32;
                        changed = true;
                    } else {
                        self.cursor.shape.clear();
                        self.cursor.width = 0;
                        self.cursor.height = 0;
                    }
                }
            }
        }

        changed
    }
}

pub fn normalize_video_input_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt.0 {
        87 | 90 | 91 => DXGI_FORMAT(87),
        88 | 92 | 93 => DXGI_FORMAT(88),
        27 | 28 | 29 => DXGI_FORMAT(28),
        23 | 24 => DXGI_FORMAT(24),
        9 | 10 => DXGI_FORMAT(10),
        0 => DXGI_FORMAT(87),
        _ => fmt,
    }
}

pub struct GpuColorConverter {
    _processor_enum: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    processor_configured: AtomicBool,
    clean_tex: ID3D11Texture2D,
    clean_res: ID3D11Resource,
    has_clean_frame: AtomicBool,
    cursor_stage:
        std::cell::RefCell<Option<(u32, u32, DXGI_FORMAT, ID3D11Texture2D, Vec<u8>)>>,
    pub src_copy_tex: ID3D11Texture2D,
    pub src_copy_res: ID3D11Resource,
    input_view: Option<ID3D11VideoProcessorInputView>,
    pub nv12_gpu_tex: ID3D11Texture2D,
    nv12_staging_pair: std::cell::RefCell<Option<(ID3D11Texture2D, ID3D11Texture2D)>>,
    pub staging_flip: AtomicUsize,
    pub staging_primed: AtomicBool,
    pub staging_pts_ms: [std::sync::atomic::AtomicU64; 2],
    output_view: Option<ID3D11VideoProcessorOutputView>,
    pub src_width: u32,
    pub src_height: u32,
    pub dst_width: u32,
    pub dst_height: u32,
    pub raw_src_format: DXGI_FORMAT,
    pub source_rect: windows::Win32::Foundation::RECT,
    pub dest_rect: windows::Win32::Foundation::RECT,
    pub output_target_rect: windows::Win32::Foundation::RECT,
    pub letterbox: bool,
}

impl GpuColorConverter {
    pub fn new(
        device: &ID3D11Device,
        video_device: &Option<ID3D11VideoDevice>,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
    ) -> Result<Self, String> {
        Self::new_with_format(
            device,
            video_device,
            src_w,
            src_h,
            dst_w,
            dst_h,
            fps,
            DXGI_FORMAT(87),
        )
    }

    pub fn clamp_resolution_for_vram(
        device: &ID3D11Device,
        req_w: u32,
        req_h: u32,
    ) -> (u32, u32) {
        let capped_w = (req_w.max(64)) & !1;
        let capped_h = (req_h.max(64)) & !1;
        if capped_w <= 1920 && capped_h <= 1080 {
            return (capped_w, capped_h);
        }
        let vram_mb = unsafe {
            device
                .cast::<IDXGIDevice>()
                .ok()
                .and_then(|dxgi| dxgi.GetAdapter().ok())
                .and_then(|adap| adap.cast::<IDXGIAdapter1>().ok())
                .and_then(|adap1| adap1.GetDesc1().ok())
                .map(|desc| (desc.DedicatedVideoMemory as u64) / (1024 * 1024))
                .unwrap_or(0)
        };
        if vram_mb > 0 && vram_mb <= 4500 {
            let scale = (1920.0 / capped_w.max(1) as f64)
                .min(1080.0 / capped_h.max(1) as f64)
                .min(1.0);
            let w = (((capped_w as f64 * scale).round() as u32).max(64)) & !1;
            let h = (((capped_h as f64 * scale).round() as u32).max(64)) & !1;
            (w, h)
        } else {
            (capped_w, capped_h)
        }
    }

    pub fn new_with_format(
        device: &ID3D11Device,
        video_device: &Option<ID3D11VideoDevice>,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
        raw_src_format: DXGI_FORMAT,
    ) -> Result<Self, String> {
        let (clamped_w, clamped_h) = Self::clamp_resolution_for_vram(device, dst_w, dst_h);
        let plan = crate::recorder::engine::geometry::plan_output(
            crate::recorder::engine::geometry::Size::new(src_w, src_h),
            crate::recorder::engine::geometry::Size::new(clamped_w, clamped_h),
            crate::recorder::engine::geometry::ScaleMode::PreserveAspectFit,
            2,
        );
        let dst_w = plan.encode.width;
        let dst_h = plan.encode.height;
        let source_rect = windows::Win32::Foundation::RECT {
            left: plan.source_rect.x,
            top: plan.source_rect.y,
            right: plan.source_rect.right(),
            bottom: plan.source_rect.bottom(),
        };
        let dest_rect = windows::Win32::Foundation::RECT {
            left: plan.dest_rect.x,
            top: plan.dest_rect.y,
            right: plan.dest_rect.right(),
            bottom: plan.dest_rect.bottom(),
        };
        let output_target_rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
        let letterbox = plan.letterbox;
        let norm_fmt = normalize_video_input_format(raw_src_format);
        let src_copy_desc = D3D11_TEXTURE2D_DESC {
            Width: src_w,
            Height: src_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: norm_fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let gpu_tex_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut clean_tex: Option<ID3D11Texture2D> = None;
        let mut src_copy_tex: Option<ID3D11Texture2D> = None;
        let mut nv12_gpu_tex: Option<ID3D11Texture2D> = None;

        unsafe {
            device
                .CreateTexture2D(&src_copy_desc, None, Some(&mut clean_tex))
                .map_err(|e| format!("CreateTexture2D clean: {e}"))?;
            device
                .CreateTexture2D(&src_copy_desc, None, Some(&mut src_copy_tex))
                .map_err(|e| format!("CreateTexture2D src_copy: {e}"))?;
            device
                .CreateTexture2D(&gpu_tex_desc, None, Some(&mut nv12_gpu_tex))
                .map_err(|e| format!("CreateTexture2D NV12 GPU: {e}"))?;
        }

        let clean_tex = clean_tex.ok_or("null clean texture")?;
        let clean_res: ID3D11Resource = clean_tex
            .cast()
            .map_err(|e| format!("cast clean ID3D11Resource: {e}"))?;
        let src_copy_tex = src_copy_tex.ok_or("null src_copy texture")?;
        let src_copy_res: ID3D11Resource = src_copy_tex
            .cast()
            .map_err(|e| format!("cast src_copy ID3D11Resource: {e}"))?;
        let nv12_gpu_tex = nv12_gpu_tex.ok_or("null NV12 GPU texture")?;
        let nv12_gpu_res: ID3D11Resource = nv12_gpu_tex
            .cast()
            .map_err(|e| format!("cast ID3D11Resource: {e}"))?;

        let mut processor_enum_opt = None;
        let mut processor_opt = None;
        let mut input_view_opt = None;
        let mut output_view_opt = None;

        if let Some(ref vd) = video_device {
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_USAGE(0),
            };

            if let Ok(pe) = unsafe { vd.CreateVideoProcessorEnumerator(&content_desc) } {
                if let Ok(proc) = unsafe { vd.CreateVideoProcessor(&pe, 0) } {
                    let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: 0,
                            },
                        },
                    };
                    let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPOV { MipSlice: 0 },
                        },
                    };
                    let mut iv: Option<ID3D11VideoProcessorInputView> = None;
                    let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
                    let iv_ok = unsafe {
                        vd.CreateVideoProcessorInputView(
                            &src_copy_res,
                            &pe,
                            &in_view_desc,
                            Some(&mut iv),
                        )
                        .is_ok()
                    };
                    let ov_ok = unsafe {
                        vd.CreateVideoProcessorOutputView(
                            &nv12_gpu_res,
                            &pe,
                            &out_view_desc,
                            Some(&mut ov),
                        )
                        .is_ok()
                    };
                    if iv_ok && ov_ok && iv.is_some() && ov.is_some() {
                        processor_enum_opt = Some(pe);
                        processor_opt = Some(proc);
                        input_view_opt = iv;
                        output_view_opt = ov;
                    }
                }
            }
        }

        Ok(Self {
            _processor_enum: processor_enum_opt,
            processor: processor_opt,
            processor_configured: AtomicBool::new(false),
            clean_tex,
            clean_res,
            has_clean_frame: AtomicBool::new(false),
            cursor_stage: std::cell::RefCell::new(None),
            src_copy_tex,
            src_copy_res,
            input_view: input_view_opt,
            nv12_gpu_tex,
            nv12_staging_pair: std::cell::RefCell::new(None),
            staging_flip: AtomicUsize::new(0),
            staging_primed: AtomicBool::new(false),
            staging_pts_ms: [
                std::sync::atomic::AtomicU64::new(0),
                std::sync::atomic::AtomicU64::new(0),
            ],
            output_view: output_view_opt,
            src_width: src_w,
            src_height: src_h,
            dst_width: dst_w,
            dst_height: dst_h,
            raw_src_format,
            source_rect,
            dest_rect,
            output_target_rect,
            letterbox,
        })
    }

    pub fn has_hardware_processor(&self) -> bool {
        self.processor.is_some() && self.input_view.is_some() && self.output_view.is_some()
    }

    pub fn has_clean_frame(&self) -> bool {
        self.has_clean_frame.load(Ordering::Acquire)
    }

    pub fn ensure_src_format(
        &mut self,
        device: &ID3D11Device,
        video_device: &Option<ID3D11VideoDevice>,
        raw_fmt: DXGI_FORMAT,
    ) -> Result<(), String> {
        let cur_norm = normalize_video_input_format(self.raw_src_format);
        let new_norm = normalize_video_input_format(raw_fmt);
        if cur_norm == new_norm {
            if self.raw_src_format != raw_fmt {
                self.raw_src_format = raw_fmt;
                self.processor_configured.store(false, Ordering::Release);
            }
            return Ok(());
        }

        let src_copy_desc = D3D11_TEXTURE2D_DESC {
            Width: self.src_width,
            Height: self.src_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: new_norm,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut clean_opt: Option<ID3D11Texture2D> = None;
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&src_copy_desc, None, Some(&mut clean_opt))
                .map_err(|e| format!("CreateTexture2D clean: {e}"))?;
            device
                .CreateTexture2D(&src_copy_desc, None, Some(&mut tex_opt))
                .map_err(|e| format!("CreateTexture2D src_copy: {e}"))?;
        }
        let clean = clean_opt.ok_or("null clean texture")?;
        let clean_res: ID3D11Resource = clean
            .cast()
            .map_err(|e| format!("cast clean ID3D11Resource: {e}"))?;
        let tex = tex_opt.ok_or("null src_copy texture")?;
        let res: ID3D11Resource = tex
            .cast()
            .map_err(|e| format!("cast src_copy ID3D11Resource: {e}"))?;

        let mut iv_opt = None;
        if let (Some(ref vd), Some(ref pe)) = (video_device, &self._processor_enum) {
            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut iv: Option<ID3D11VideoProcessorInputView> = None;
            if unsafe { vd.CreateVideoProcessorInputView(&res, pe, &in_view_desc, Some(&mut iv)) }
                .is_ok()
            {
                iv_opt = iv;
            }
        }
        if self.processor.is_some() && iv_opt.is_none() {
            return Err(format!("CreateVideoProcessorInputView failed for fmt {}", new_norm.0));
        }

        self.clean_tex = clean;
        self.clean_res = clean_res;
        self.has_clean_frame.store(false, Ordering::Release);
        *self.cursor_stage.borrow_mut() = None;
        self.src_copy_tex = tex;
        self.src_copy_res = res;
        self.input_view = iv_opt;
        self.raw_src_format = raw_fmt;
        self.processor_configured.store(false, Ordering::Release);
        Ok(())
    }

    pub fn stage_desktop_frame(
        &self,
        device_context: &ID3D11DeviceContext,
        bgra_tex: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            bgra_tex.GetDesc(&mut tex_desc);
        }
        let expected_fmt = normalize_video_input_format(self.raw_src_format);
        let actual_fmt = normalize_video_input_format(tex_desc.Format);
        if tex_desc.Width != self.src_width
            || tex_desc.Height != self.src_height
            || actual_fmt != expected_fmt
        {
            return Err(format!(
                "staging mismatch: {}x{} fmt {} != {}x{} fmt {}",
                tex_desc.Width,
                tex_desc.Height,
                tex_desc.Format.0,
                self.src_width,
                self.src_height,
                expected_fmt.0
            ));
        }
        let bgra_res: ID3D11Resource = bgra_tex
            .cast()
            .map_err(|e| format!("bgra cast ID3D11Resource: {e}"))?;
        unsafe {
            device_context.CopyResource(&self.clean_res, &bgra_res);
            device_context.CopyResource(&self.src_copy_res, &self.clean_res);
        }
        self.has_clean_frame.store(true, Ordering::Release);
        Ok(())
    }

    pub fn composite_cursor(
        &self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        cursor: &CursorState,
    ) -> Result<(), String> {
        if !self.has_clean_frame() {
            return Err("no clean desktop frame staged".to_string());
        }
        unsafe {
            device_context.CopyResource(&self.src_copy_res, &self.clean_res);
        }
        let cursor_h = if cursor.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
            cursor.height / 2
        } else {
            cursor.height
        };
        if !cursor.visible
            || cursor.width == 0
            || cursor_h == 0
            || cursor.pitch == 0
            || cursor.shape.is_empty()
        {
            return Ok(());
        }

        let x0 = cursor.x.max(0);
        let y0 = cursor.y.max(0);
        let x1 = (cursor.x as i64 + cursor.width as i64).clamp(0, self.src_width as i64) as i32;
        let y1 = (cursor.y as i64 + cursor_h as i64).clamp(0, self.src_height as i64) as i32;
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }

        let clip_w = (x1 - x0) as u32;
        let clip_h = (y1 - y0) as u32;
        let src_off_x = (x0 - cursor.x) as usize;
        let src_off_y = (y0 - cursor.y) as usize;

        let norm_fmt = normalize_video_input_format(self.raw_src_format);
        let bpp = format_bpp(norm_fmt);
        let row_bytes = (clip_w as usize) * bpp;
        let needed_bytes = row_bytes * (clip_h as usize);

        let mut slot = self.cursor_stage.borrow_mut();
        let need_alloc = match *slot {
            Some((sw, sh, fmt, _, _)) => sw < clip_w || sh < clip_h || fmt != norm_fmt,
            None => true,
        };
        if need_alloc {
            let alloc_w = clip_w.max(128).min(self.src_width);
            let alloc_h = clip_h.max(128).min(self.src_height);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: alloc_w,
                Height: alloc_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: norm_fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut stg_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut stg_opt))
                    .map_err(|e| format!("CreateTexture2D cursor_stage: {e}"))?;
            }
            let stg = stg_opt.ok_or("null cursor_stage texture")?;
            *slot = Some((alloc_w, alloc_h, norm_fmt, stg, Vec::new()));
        }

        let (_, _, _, ref stg_tex, ref mut scratch) = slot.as_mut().unwrap();
        let stg_res: ID3D11Resource = stg_tex
            .cast()
            .map_err(|e| format!("cast cursor_stage ID3D11Resource: {e}"))?;

        let region_box = D3D11_BOX {
            left: x0 as u32,
            top: y0 as u32,
            front: 0,
            right: x1 as u32,
            bottom: y1 as u32,
            back: 1,
        };

        scratch.resize(needed_bytes, 0);
        unsafe {
            device_context.CopySubresourceRegion(
                &stg_res,
                0,
                0,
                0,
                0,
                &self.clean_res,
                0,
                Some(&region_box),
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            device_context
                .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map cursor_stage: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            if !mapped.pData.is_null() && pitch >= row_bytes {
                let src_slice = std::slice::from_raw_parts(
                    mapped.pData as *const u8,
                    pitch * (clip_h as usize),
                );
                for row in 0..(clip_h as usize) {
                    let s = row * pitch;
                    let d = row * row_bytes;
                    scratch[d..d + row_bytes].copy_from_slice(&src_slice[s..s + row_bytes]);
                }
            } else {
                device_context.Unmap(&stg_res, 0);
                return Err("invalid mapped cursor staging buffer".to_string());
            }
            device_context.Unmap(&stg_res, 0);
        }

        blend_cursor_patch(
            scratch,
            row_bytes,
            clip_w as usize,
            clip_h as usize,
            src_off_x,
            src_off_y,
            norm_fmt.0,
            cursor,
        );

        unsafe {
            device_context.UpdateSubresource(
                &self.src_copy_res,
                0,
                Some(&region_box),
                scratch.as_ptr() as *const _,
                row_bytes as u32,
                0,
            );
        }
        Ok(())
    }

    pub fn get_or_init_nv12_staging_pair(
        &self,
        device: &ID3D11Device,
    ) -> Result<(ID3D11Texture2D, ID3D11Texture2D), String> {
        let mut slot = self.nv12_staging_pair.borrow_mut();
        if let Some((ref a, ref b)) = *slot {
            return Ok((a.clone(), b.clone()));
        }
        let staging_tex_desc = D3D11_TEXTURE2D_DESC {
            Width: self.dst_width,
            Height: self.dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut a: Option<ID3D11Texture2D> = None;
        let mut b: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&staging_tex_desc, None, Some(&mut a))
                .map_err(|e| format!("CreateTexture2D NV12 staging: {e}"))?;
            device
                .CreateTexture2D(&staging_tex_desc, None, Some(&mut b))
                .map_err(|e| format!("CreateTexture2D NV12 staging alt: {e}"))?;
        }
        let a = a.ok_or("null NV12 staging texture")?;
        let b = b.ok_or("null NV12 staging alt texture")?;
        *slot = Some((a.clone(), b.clone()));
        Ok((a, b))
    }

    pub fn convert_staged_to_nv12(
        &self,
        _device_context: &ID3D11DeviceContext,
        video_context: &Option<ID3D11VideoContext>,
    ) -> Result<&ID3D11Texture2D, String> {
        if let (Some(ref vc), Some(ref proc), Some(ref iv), Some(ref ov)) = (
            video_context,
            &self.processor,
            &self.input_view,
            &self.output_view,
        ) {
            if !self
                .processor_configured
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                unsafe {
                    vc.VideoProcessorSetStreamAutoProcessingMode(proc, 0, BOOL(0));
                    vc.VideoProcessorSetStreamSourceRect(proc, 0, BOOL(1), Some(&self.source_rect));
                    vc.VideoProcessorSetStreamDestRect(proc, 0, BOOL(1), Some(&self.dest_rect));
                    vc.VideoProcessorSetOutputTargetRect(
                        proc,
                        BOOL(1),
                        Some(if self.letterbox {
                            &self.output_target_rect
                        } else {
                            &self.dest_rect
                        }),
                    );
                    if self.letterbox {
                        let black = windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR {
                            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR_0 {
                                YCbCr: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR_YCbCrA {
                                    Y: 0.0625,
                                    Cb: 0.5,
                                    Cr: 0.5,
                                    A: 1.0,
                                },
                            },
                        };
                        vc.VideoProcessorSetOutputBackgroundColor(proc, BOOL(1), &black);
                    }
                    if let Ok(vc1) = vc.cast::<ID3D11VideoContext1>() {
                        let in_cs = match self.raw_src_format.0 {
                            10 => DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                            24 => DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                            _ => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                        };
                        vc1.VideoProcessorSetStreamColorSpace1(proc, 0, in_cs);
                        vc1.VideoProcessorSetOutputColorSpace1(
                            proc,
                            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                        );
                    }
                }
            }

            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(iv.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };

            let streams = [stream];
            let blt_res = unsafe { vc.VideoProcessorBlt(proc, ov, 0, &streams) };

            let [mut stream_cleanup] = streams;
            unsafe {
                let _ = ManuallyDrop::take(&mut stream_cleanup.pInputSurface);
            }

            if blt_res.is_ok() {
                return Ok(&self.nv12_gpu_tex);
            }
            self.processor_configured.store(false, Ordering::Release);
            return Err(format!("VideoProcessorBlt failed: {:?}", blt_res.err()));
        }

        Err("hardware D3D11 video processor unavailable".to_string())
    }

    pub fn convert_bgra_to_nv12(
        &self,
        device_context: &ID3D11DeviceContext,
        _video_device: &Option<ID3D11VideoDevice>,
        video_context: &Option<ID3D11VideoContext>,
        bgra_tex: &ID3D11Texture2D,
    ) -> Result<&ID3D11Texture2D, String> {
        self.stage_desktop_frame(device_context, bgra_tex)?;
        self.convert_staged_to_nv12(device_context, video_context)
    }
}

fn format_bpp(fmt: DXGI_FORMAT) -> usize {
    match fmt.0 {
        9 | 10 => 8,
        _ => 4,
    }
}

fn f16_to_u8(bits: u16) -> u8 {
    let sign = (bits >> 15) & 1;
    if sign != 0 {
        return 0;
    }
    let exp = (bits >> 10) & 0x1F;
    let mant = bits & 0x3FF;
    let val = if exp == 0 {
        (mant as f32) * (1.0 / ((1 << 24) as f32))
    } else if exp == 31 {
        1.0
    } else {
        ((1024 + mant) as f32) * 2.0f32.powi((exp as i32) - 25)
    };
    (val.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn u8_to_f16(v: u8) -> u16 {
    if v == 0 {
        return 0;
    }
    let f = (v as f32) / 255.0;
    let bits = f.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    let mant = (bits >> 13) & 0x3FF;
    if exp <= 0 {
        0
    } else if exp >= 31 {
        0x7C00
    } else {
        ((exp as u16) << 10) | (mant as u16)
    }
}

fn read_px_rgb(row: &[u8], col: usize, fmt: i32) -> Option<[u8; 3]> {
    let bpp = if fmt == 9 || fmt == 10 { 8 } else { 4 };
    let off = col.checked_mul(bpp)?;
    let px = row.get(off..off + bpp)?;
    Some(match fmt {
        27 | 28 | 29 => [px[0], px[1], px[2]],
        23 | 24 => {
            let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let r = (((v & 0x3FF) * 255 + 511) / 1023) as u8;
            let g = ((((v >> 10) & 0x3FF) * 255 + 511) / 1023) as u8;
            let b = ((((v >> 20) & 0x3FF) * 255 + 511) / 1023) as u8;
            [r, g, b]
        }
        9 | 10 => [
            f16_to_u8(u16::from_le_bytes([px[0], px[1]])),
            f16_to_u8(u16::from_le_bytes([px[2], px[3]])),
            f16_to_u8(u16::from_le_bytes([px[4], px[5]])),
        ],
        _ => [px[2], px[1], px[0]],
    })
}

fn write_px_rgb(row: &mut [u8], col: usize, fmt: i32, rgb: [u8; 3]) {
    let bpp = if fmt == 9 || fmt == 10 { 8 } else { 4 };
    let Some(off) = col.checked_mul(bpp) else {
        return;
    };
    let Some(px) = row.get_mut(off..off + bpp) else {
        return;
    };
    match fmt {
        27 | 28 | 29 => {
            px[0] = rgb[0];
            px[1] = rgb[1];
            px[2] = rgb[2];
            px[3] = 255;
        }
        23 | 24 => {
            let r = ((rgb[0] as u32) * 1023 + 127) / 255;
            let g = ((rgb[1] as u32) * 1023 + 127) / 255;
            let b = ((rgb[2] as u32) * 1023 + 127) / 255;
            let v = r | (g << 10) | (b << 20) | (3 << 30);
            px.copy_from_slice(&v.to_le_bytes());
        }
        9 | 10 => {
            px[0..2].copy_from_slice(&u8_to_f16(rgb[0]).to_le_bytes());
            px[2..4].copy_from_slice(&u8_to_f16(rgb[1]).to_le_bytes());
            px[4..6].copy_from_slice(&u8_to_f16(rgb[2]).to_le_bytes());
            px[6..8].copy_from_slice(&0x3C00u16.to_le_bytes());
        }
        _ => {
            px[0] = rgb[2];
            px[1] = rgb[1];
            px[2] = rgb[0];
            px[3] = 255;
        }
    }
}

pub fn blend_cursor_patch(
    bg: &mut [u8],
    bg_pitch: usize,
    clip_w: usize,
    clip_h: usize,
    src_off_x: usize,
    src_off_y: usize,
    fmt: i32,
    cursor: &CursorState,
) {
    let c_w = cursor.width as usize;
    let c_pitch = cursor.pitch as usize;
    if c_w == 0 || c_pitch == 0 || bg_pitch == 0 {
        return;
    }

    if cursor.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
        let mono_h = (cursor.height / 2) as usize;
        if mono_h == 0 {
            return;
        }
        for row in 0..clip_h {
            let sy = src_off_y + row;
            if sy >= mono_h {
                break;
            }
            let Some(dst_row) = bg.get_mut(row * bg_pitch..(row + 1) * bg_pitch) else {
                break;
            };
            let and_row_off = sy.saturating_mul(c_pitch);
            let xor_row_off = (sy + mono_h).saturating_mul(c_pitch);
            for col in 0..clip_w {
                let sx = src_off_x + col;
                if sx >= c_w {
                    break;
                }
                let byte_idx = sx >> 3;
                let mask = 0x80u8 >> (sx & 7);
                let Some(&and_byte) = cursor.shape.get(and_row_off + byte_idx) else {
                    continue;
                };
                let Some(&xor_byte) = cursor.shape.get(xor_row_off + byte_idx) else {
                    continue;
                };
                let and_bit = (and_byte & mask) != 0;
                let xor_bit = (xor_byte & mask) != 0;
                match (and_bit, xor_bit) {
                    (false, false) => write_px_rgb(dst_row, col, fmt, [0, 0, 0]),
                    (false, true) => write_px_rgb(dst_row, col, fmt, [255, 255, 255]),
                    (true, false) => {}
                    (true, true) => {
                        if let Some(d) = read_px_rgb(dst_row, col, fmt) {
                            write_px_rgb(dst_row, col, fmt, [!d[0], !d[1], !d[2]]);
                        }
                    }
                }
            }
        }
    } else if cursor.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0
        || cursor.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0
    {
        let c_h = cursor.height as usize;
        let is_masked = cursor.shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0;
        for row in 0..clip_h {
            let sy = src_off_y + row;
            if sy >= c_h {
                break;
            }
            let Some(dst_row) = bg.get_mut(row * bg_pitch..(row + 1) * bg_pitch) else {
                break;
            };
            let src_row_off = sy.saturating_mul(c_pitch);
            for col in 0..clip_w {
                let sx = src_off_x + col;
                if sx >= c_w {
                    break;
                }
                let Some(px_off) = sx.checked_mul(4).and_then(|x| src_row_off.checked_add(x))
                else {
                    break;
                };
                let Some(sp) = cursor.shape.get(px_off..px_off + 4) else {
                    continue;
                };
                let (sb, sg, sr, sa) = (sp[0], sp[1], sp[2], sp[3]);
                if is_masked {
                    if sa == 0 {
                        write_px_rgb(dst_row, col, fmt, [sr, sg, sb]);
                    } else if let Some(d) = read_px_rgb(dst_row, col, fmt) {
                        write_px_rgb(dst_row, col, fmt, [d[0] ^ sr, d[1] ^ sg, d[2] ^ sb]);
                    }
                } else if sa == 255 {
                    write_px_rgb(dst_row, col, fmt, [sr, sg, sb]);
                } else if sa > 0 {
                    if let Some(d) = read_px_rgb(dst_row, col, fmt) {
                        let a = sa as u16;
                        let inv = 255 - a;
                        let r = ((sr as u16 * a + d[0] as u16 * inv + 127) / 255) as u8;
                        let g = ((sg as u16 * a + d[1] as u16 * inv + 127) / 255) as u8;
                        let b = ((sb as u16 * a + d[2] as u16 * inv + 127) / 255) as u8;
                        write_px_rgb(dst_row, col, fmt, [r, g, b]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    fn create_test_d3d11() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let flags = windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG(
            D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | 0x800,
        );
        for drv in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut dev = None;
            let mut ctx = None;
            let hr = unsafe {
                D3D11CreateDevice(
                    None,
                    drv,
                    None,
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            };
            if hr.is_ok() {
                if let (Some(d), Some(c)) = (dev, ctx) {
                    return Some((d, c));
                }
            }
        }
        None
    }

    #[test]
    fn normalize_video_input_format_preserves_88_and_87_groups() {
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(87)).0, 87);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(90)).0, 87);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(91)).0, 87);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(88)).0, 88);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(92)).0, 88);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(93)).0, 88);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(29)).0, 28);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(24)).0, 24);
        assert_eq!(normalize_video_input_format(DXGI_FORMAT(10)).0, 10);
    }

    #[test]
    fn stage_rejects_mismatched_format_and_ensure_src_format_recovers() {
        let Some((dev, ctx)) = create_test_d3d11() else {
            return;
        };
        let vd: Option<ID3D11VideoDevice> = dev.cast().ok();
        let mut conv =
            GpuColorConverter::new_with_format(&dev, &vd, 128, 128, 128, 128, 30, DXGI_FORMAT(87))
                .expect("create converter");

        let desc_88 = D3D11_TEXTURE2D_DESC {
            Width: 128,
            Height: 128,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT(88),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex_88: Option<ID3D11Texture2D> = None;
        unsafe {
            dev.CreateTexture2D(&desc_88, None, Some(&mut tex_88))
                .expect("create xrgb tex");
        }
        let tex_88 = tex_88.unwrap();

        assert!(conv.stage_desktop_frame(&ctx, &tex_88).is_err());

        conv.ensure_src_format(&dev, &vd, DXGI_FORMAT(88))
            .expect("switch src format to 88");
        conv.stage_desktop_frame(&ctx, &tex_88)
            .expect("stage 88 after format switch");
    }

    #[test]
    fn letterbox_background_outputs_studio_black_in_nv12() {
        let Some((dev, ctx)) = create_test_d3d11() else {
            return;
        };
        let vd: Option<ID3D11VideoDevice> = dev.cast().ok();
        let vc: Option<ID3D11VideoContext> = ctx.cast().ok();
        let Ok(mut conv) = GpuColorConverter::new_with_format(
            &dev,
            &vd,
            160,
            128,
            160,
            128,
            30,
            DXGI_FORMAT(87),
        ) else {
            return;
        };
        if !conv.has_hardware_processor() || vc.is_none() {
            return;
        }
        conv.source_rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: 160,
            bottom: 80,
        };
        conv.dest_rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 24,
            right: 160,
            bottom: 104,
        };
        conv.output_target_rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: 160,
            bottom: 128,
        };
        conv.letterbox = true;

        let pixels = vec![255u8; 160 * 128 * 4];
        let init = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr() as *const _,
            SysMemPitch: 160 * 4,
            SysMemSlicePitch: 0,
        };
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: 160,
            Height: 128,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT(87),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex = None;
        unsafe {
            dev.CreateTexture2D(&src_desc, Some(&init), Some(&mut src_tex))
                .expect("create white src");
        }
        let src_tex = src_tex.unwrap();
        conv.stage_desktop_frame(&ctx, &src_tex).expect("stage");
        let nv12_tex = conv
            .convert_staged_to_nv12(&ctx, &vc)
            .expect("convert letterbox");
        let (stg, _) = conv.get_or_init_nv12_staging_pair(&dev).expect("staging");
        unsafe {
            let dst_res: ID3D11Resource = stg.cast().unwrap();
            let src_res: ID3D11Resource = nv12_tex.cast().unwrap();
            ctx.CopyResource(&dst_res, &src_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map nv12");
            let pitch = mapped.RowPitch as usize;
            let buf = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * 192);
            let top_y = buf[80];
            let top_u = buf[pitch * 128 + 80];
            let top_v = buf[pitch * 128 + 81];
            ctx.Unmap(&dst_res, 0);
            assert!((12..=24).contains(&top_y), "expected studio black Y~16, got {top_y}");
            assert!((120..=136).contains(&top_u), "expected neutral U~128, got {top_u}");
            assert!((120..=136).contains(&top_v), "expected neutral V~128, got {top_v}");
        }
    }

    #[test]
    fn blend_cursor_patch_handles_monochrome_color_masked_and_bounds() {
        let mut bg = vec![100u8; 4 * 4 * 4];
        let mono = CursorState {
            visible: true,
            x: -1,
            y: 0,
            width: 4,
            height: 4,
            pitch: 1,
            hot_x: 0,
            hot_y: 0,
            shape_type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0,
            shape: vec![
                0b0011_0000,
                0b1111_0000,
                0b0101_0000,
                0b0100_0000,
            ],
        };
        blend_cursor_patch(&mut bg, 16, 3, 2, 1, 0, 87, &mono);
        assert_eq!(&bg[0..4], &[255, 255, 255, 255]);
        assert_eq!(&bg[4..8], &[100, 100, 100, 100]);
        assert_eq!(&bg[8..12], &[155, 155, 155, 255]);
        assert_eq!(&bg[16..20], &[155, 155, 155, 255]);
        assert_eq!(&bg[20..24], &[100, 100, 100, 100]);

        let mut bg_color = vec![100u8; 2 * 2 * 4];
        let color = CursorState {
            visible: true,
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            pitch: 8,
            hot_x: 0,
            hot_y: 0,
            shape_type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0,
            shape: vec![0, 0, 200, 255, 0, 200, 0, 128],
        };
        blend_cursor_patch(&mut bg_color, 8, 2, 1, 0, 0, 87, &color);
        assert_eq!(&bg_color[0..4], &[0, 0, 200, 255]);
        assert!((148..=152).contains(&bg_color[5]));

        let mut bg_masked = vec![0x12u8; 2 * 1 * 4];
        let masked = CursorState {
            visible: true,
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            pitch: 8,
            hot_x: 0,
            hot_y: 0,
            shape_type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0,
            shape: vec![0xAA, 0xBB, 0xCC, 0x00, 0xFF, 0x00, 0xFF, 0xFF],
        };
        blend_cursor_patch(&mut bg_masked, 8, 2, 1, 0, 0, 87, &masked);
        assert_eq!(&bg_masked[0..4], &[0xAA, 0xBB, 0xCC, 255]);
        assert_eq!(&bg_masked[4..8], &[0x12 ^ 0xFF, 0x12 ^ 0x00, 0x12 ^ 0xFF, 255]);

        let truncated = CursorState {
            visible: true,
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            pitch: 256,
            hot_x: 0,
            hot_y: 0,
            shape_type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0,
            shape: vec![1, 2, 3],
        };
        blend_cursor_patch(&mut bg_masked, 8, 2, 1, 0, 0, 87, &truncated);
    }

    #[test]
    fn composite_cursor_clears_previous_cursor_when_moved_on_static_frame() {
        let Some((dev, ctx)) = create_test_d3d11() else {
            return;
        };
        let vd: Option<ID3D11VideoDevice> = dev.cast().ok();
        let conv =
            GpuColorConverter::new_with_format(&dev, &vd, 64, 64, 64, 64, 30, DXGI_FORMAT(87))
                .expect("conv");

        let bg_pixels = vec![40u8; 64 * 64 * 4];
        let init = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
            pSysMem: bg_pixels.as_ptr() as *const _,
            SysMemPitch: 64 * 4,
            SysMemSlicePitch: 0,
        };
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: 64,
            Height: 64,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT(87),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex = None;
        unsafe {
            dev.CreateTexture2D(&tex_desc, Some(&init), Some(&mut src_tex))
                .expect("src_tex");
        }
        let src_tex = src_tex.unwrap();
        conv.stage_desktop_frame(&ctx, &src_tex).expect("stage");

        let mut cursor = CursorState {
            visible: true,
            x: 8,
            y: 8,
            width: 2,
            height: 2,
            pitch: 8,
            hot_x: 0,
            hot_y: 0,
            shape_type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0,
            shape: [0u8, 0, 250, 255].repeat(4),
        };
        conv.composite_cursor(&dev, &ctx, &cursor).expect("composite 1");

        cursor.x = 24;
        cursor.y = 24;
        conv.composite_cursor(&dev, &ctx, &cursor).expect("composite 2");

        let read_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..tex_desc
        };
        let mut read_tex = None;
        unsafe {
            dev.CreateTexture2D(&read_desc, None, Some(&mut read_tex))
                .expect("read_tex");
            let r_res: ID3D11Resource = read_tex.as_ref().unwrap().cast().unwrap();
            ctx.CopyResource(&r_res, &conv.src_copy_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&r_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("map");
            let pitch = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * 64);
            let old_pos = &data[8 * pitch + 8 * 4..8 * pitch + 8 * 4 + 4];
            let new_pos = &data[24 * pitch + 24 * 4..24 * pitch + 24 * 4 + 4];
            assert_eq!(old_pos, &[40, 40, 40, 40]);
            assert_eq!(new_pos, &[0, 0, 250, 255]);
            ctx.Unmap(&r_res, 0);
        }
    }
}
