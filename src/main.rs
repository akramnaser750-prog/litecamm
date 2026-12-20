use std::ffi::c_void;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use windows::{
    core::{IUnknown, Interface, Result, HSTRING},
    Win32::Foundation::*,
    Win32::Graphics::Direct3D::*,
    Win32::Graphics::Direct3D10::ID3D10Multithread,
    Win32::Graphics::Direct3D11::*,
    Win32::Graphics::Dxgi::Common::*,
    Win32::Graphics::Dxgi::*,
    Win32::Graphics::Gdi::*,
    Win32::Media::MediaFoundation::*,
    Win32::System::Com::*,
    Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_F9},
};

#[inline]
fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

fn next_output_filename() -> String {
    let mut i = 1;
    loop {
        let name = format!("litecam_{}.mp4", i);
        if !Path::new(&name).exists() {
            return name;
        }
        i += 1;
    }
}

fn is_key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

fn create_d3d_device(
    adapter: Option<&IDXGIAdapter>,
    driver_type: D3D_DRIVER_TYPE,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_9_3,
    ];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    let res = unsafe {
        match adapter {
            Some(ad) => D3D11CreateDevice(
                ad,
                driver_type,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ),
            None => D3D11CreateDevice(
                None,
                driver_type,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ),
        }
    };

    if res.is_err() {
        unsafe {
            match adapter {
                Some(ad) => D3D11CreateDevice(
                    ad,
                    driver_type,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?,
                None => D3D11CreateDevice(
                    None,
                    driver_type,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?,
            }
        }
    }

    Ok((
        device.expect("No D3D11 device"),
        context.expect("No D3D11 context"),
    ))
}

struct GdiCapturer {
    screen_dc: HDC,
    mem_dc: HDC,
    hbitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut c_void,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

impl GdiCapturer {
    fn new(left: i32, top: i32, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // صورة مستقيمة غير مقلوبة
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            };
            let mut bits_ptr: *mut c_void = std::ptr::null_mut();
            let hbitmap = CreateDIBSection(
                mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_ptr,
                HANDLE::default(),
                0,
            )?;
            let old_obj = SelectObject(mem_dc, HGDIOBJ::from(hbitmap));
            Ok(Self {
                screen_dc,
                mem_dc,
                hbitmap,
                old_obj,
                bits_ptr,
                left,
                top,
                width,
                height,
            })
        }
    }

    fn capture_to_texture(&self, context: &ID3D11DeviceContext, tex: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                self.screen_dc,
                self.left,
                self.top,
                SRCCOPY,
            )?;
            context.UpdateSubresource(tex, 0, None, self.bits_ptr, self.width * 4, 0);
        }
        Ok(())
    }
}

impl Drop for GdiCapturer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ::from(self.hbitmap));
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(HWND::default(), self.screen_dc);
        }
    }
}

enum CaptureBackend {
    Dxgi {
        output1: IDXGIOutput1,
        duplication: IDXGIOutputDuplication,
    },
    Gdi(GdiCapturer),
}

struct CaptureEngine {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    device_manager: IMFDXGIDeviceManager,
    backend: CaptureBackend,
    adapter_name: String,
    width: u32,
    height: u32,
}

impl CaptureEngine {
    fn new() -> Result<Self> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };

        let mut selected: Option<(
            ID3D11Device,
            ID3D11DeviceContext,
            IDXGIOutput1,
            IDXGIOutputDuplication,
            String,
            u32,
            u32,
        )> = None;

        let mut fallback_info: Option<(String, i32, i32, u32, u32)> = None;

        let mut adapter_idx = 0u32;
        while let Ok(adapter1) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            adapter_idx += 1;
            let adapter_desc = unsafe { adapter1.GetDesc1()? };
            let name = String::from_utf16_lossy(&adapter_desc.Description)
                .trim_end_matches('\0')
                .to_string();

            let adapter_base: IDXGIAdapter = adapter1.cast()?;
            let dev_pair = create_d3d_device(Some(&adapter_base), D3D_DRIVER_TYPE_UNKNOWN);

            let mut out_idx = 0u32;
            while let Ok(output) = unsafe { adapter1.EnumOutputs(out_idx) } {
                out_idx += 1;
                let desc = unsafe { output.GetDesc()? };
                let left = desc.DesktopCoordinates.left;
                let top = desc.DesktopCoordinates.top;
                let width = (desc.DesktopCoordinates.right - left) as u32;
                let height = (desc.DesktopCoordinates.bottom - top) as u32;

                if fallback_info.is_none() && width > 0 && height > 0 {
                    fallback_info = Some((name.clone(), left, top, width, height));
                }

                if let Ok((ref device, ref context)) = dev_pair {
                    if let Ok(output1) = output.cast::<IDXGIOutput1>() {
                        if let Ok(duplication) = unsafe { output1.DuplicateOutput(device) } {
                            selected = Some((
                                device.clone(),
                                context.clone(),
                                output1,
                                duplication,
                                name.clone(),
                                width,
                                height,
                            ));
                            break;
                        }
                    }
                }
            }
            if selected.is_some() {
                break;
            }
        }

        let (device, context, backend, adapter_name, width, height) =
            if let Some((device, context, output1, duplication, name, width, height)) = selected {
                (
                    device,
                    context,
                    CaptureBackend::Dxgi {
                        output1,
                        duplication,
                    },
                    name,
                    width,
                    height,
                )
            } else {
                // وضع التوافق التلقائي في حال عدم دعم DXGI Desktop Duplication
                let (name, left, top, width, height) = fallback_info.unwrap_or_else(|| {
                    ("Default Display".to_string(), 0, 0, 1920, 1080)
                });
                let (device, context) = create_d3d_device(None, D3D_DRIVER_TYPE_HARDWARE)
                    .or_else(|_| create_d3d_device(None, D3D_DRIVER_TYPE_WARP))?;
                let gdi = GdiCapturer::new(left, top, width, height)?;
                (device, context, CaptureBackend::Gdi(gdi), name, width, height)
            };

        let multithread: ID3D10Multithread = device.cast()?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }

        let mut reset_token = 0u32;
        let mut device_manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut device_manager)? };
        let device_manager = device_manager.expect("No DXGI device manager");
        unsafe { device_manager.ResetDevice(&device, reset_token)? };

        Ok(Self {
            device,
            context,
            device_manager,
            backend,
            adapter_name,
            width,
            height,
        })
    }

    fn mode_name(&self) -> &'static str {
        match self.backend {
            CaptureBackend::Dxgi { .. } => "DXGI GPU Zero-Copy (فائق الخفة)",
            CaptureBackend::Gdi(_) => "GDI Compatibility + D3D11 (وضع التوافق)",
        }
    }

    fn create_frame_texture(&self) -> Result<ID3D11Texture2D> {
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: self.width,
            Height: self.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&tex_desc, None, Some(&mut tex))? };
        Ok(tex.expect("Failed to create frame texture"))
    }

    fn record(&mut self, output_path: &str, fps: u32) -> Result<()> {
        let mut attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs, 3)? };
        let attrs = attrs.expect("Failed to create MF attributes");
        unsafe {
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &self.device_manager)?;
        }

        let out_hstring = HSTRING::from(output_path);
        let sink_writer = unsafe { MFCreateSinkWriterFromURL(&out_hstring, None, &attrs)? };

        let out_type = unsafe { MFCreateMediaType()? };
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, 12_000_000)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(self.width, self.height))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        }
        let stream_index = unsafe { sink_writer.AddStream(&out_type)? };

        let in_type = unsafe { MFCreateMediaType()? };
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_ARGB32)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(self.width, self.height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            in_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            sink_writer.SetInputMediaType(stream_index, &in_type, None)?;
            sink_writer.BeginWriting()?;
        }

        let frame_tex = self.create_frame_texture()?;
        let mut has_valid_frame = false;
        let frame_duration_100ns = 10_000_000i64 / fps as i64;
        let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);

        let start = Instant::now();
        let mut frame_index: i64 = 0;
        let mut was_f9_down = true;

        println!("[REC] جاري التسجيل -> {} ({}x{} @ {}fps)", output_path, self.width, self.height, fps);
        println!("اضغط F9 لإيقاف وحفظ الفيديو...");

        loop {
            let f9_down = is_key_down(VK_F9.0 as i32);
            if f9_down && !was_f9_down {
                break;
            }
            was_f9_down = f9_down;

            match &mut self.backend {
                CaptureBackend::Dxgi {
                    output1,
                    duplication,
                } => {
                    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut resource: Option<IDXGIResource> = None;
                    let acquire_res = unsafe {
                        duplication.AcquireNextFrame(5, &mut frame_info, &mut resource)
                    };

                    match acquire_res {
                        Ok(()) => {
                            if let Some(res) = resource {
                                if frame_info.LastPresentTime != 0 || !has_valid_frame {
                                    let tex: ID3D11Texture2D = res.cast()?;
                                    unsafe { self.context.CopyResource(&frame_tex, &tex) };
                                    if frame_info.LastPresentTime != 0 {
                                        has_valid_frame = true;
                                    }
                                }
                            }
                            unsafe {
                                let _ = duplication.ReleaseFrame();
                            }
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                        Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                            thread::sleep(Duration::from_millis(50));
                            if let Ok(new_dup) = unsafe { output1.DuplicateOutput(&self.device) } {
                                *duplication = new_dup;
                            }
                            continue;
                        }
                        Err(e) => return Err(e),
                    }

                    if !has_valid_frame {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                }
                CaptureBackend::Gdi(gdi) => {
                    let target_time = frame_interval * (frame_index as u32);
                    let elapsed = start.elapsed();
                    if elapsed < target_time {
                        let wait = target_time - elapsed;
                        if wait > Duration::from_millis(2) {
                            thread::sleep(wait - Duration::from_millis(1));
                        }
                        continue;
                    }
                    gdi.capture_to_texture(&self.context, &frame_tex)?;
                }
            }

            if matches!(self.backend, CaptureBackend::Dxgi { .. }) {
                let target_time = frame_interval * (frame_index as u32);
                let elapsed = start.elapsed();
                if elapsed < target_time {
                    let wait = target_time - elapsed;
                    if wait > Duration::from_millis(2) {
                        thread::sleep(wait - Duration::from_millis(1));
                    }
                    continue;
                }
            }

            let surface_unk: IUnknown = frame_tex.cast()?;
            let buffer = unsafe {
                MFCreateDXGISurfaceBuffer(
                    &ID3D11Texture2D::IID,
                    &surface_unk,
                    0,
                    false,
                )?
            };
            let buf2d: IMF2DBuffer = buffer.cast()?;
            let len = unsafe { buf2d.GetContiguousLength()? };
            unsafe { buffer.SetCurrentLength(len)? };

            let sample = unsafe { MFCreateSample()? };
            unsafe {
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(frame_index * frame_duration_100ns)?;
                sample.SetSampleDuration(frame_duration_100ns)?;
                sink_writer.WriteSample(stream_index, &sample)?;
            }

            frame_index += 1;
        }

        unsafe { sink_writer.Finalize()? };
        println!("[OK] تم الحفظ بنجاح: {} ({} فريم)\n", output_path, frame_index);
        Ok(())
    }
}

fn run() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }

    let mut engine = CaptureEngine::new()?;
    println!("=========================================");
    println!("  LiteCam (Rust GPU Screen Recorder)");
    println!("  الكرت: {}", engine.adapter_name);
    println!("  الوضع: {}", engine.mode_name());
    println!("  الدقة: {}x{}", engine.width, engine.height);
    println!("  اضغط F9 لبدء/إيقاف التصوير");
    println!("  اضغط ESC للخروج");
    println!("=========================================");

    let mut was_f9_down = false;
    loop {
        let f9_down = is_key_down(VK_F9.0 as i32);
        if f9_down && !was_f9_down {
            let filename = next_output_filename();
            engine.record(&filename, 60)?;
            while is_key_down(VK_F9.0 as i32) {
                thread::sleep(Duration::from_millis(20));
            }
        }
        was_f9_down = f9_down;

        if is_key_down(VK_ESCAPE.0 as i32) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("حدث خطأ: {:?}", e);
        println!("اضغط Enter للخروج...");
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
    }
}
