use super::{timestamp_us, RawFrame, ScreenCapturer};
use anyhow::{anyhow, ensure, Context, Result};
use windows::{
    core::Interface,
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN},
            Direct3D11::*,
            Dxgi::{
                Common::*, CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1,
                IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
            },
        },
    },
};

#[derive(Debug, thiserror::Error)]
#[error("DXGI has not produced a desktop frame yet")]
pub struct DxgiFramePending;

pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct DxgiDisplayInfo {
    pub device_name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutputDuplication,
    rotation: DXGI_MODE_ROTATION,
    dimensions: (u32, u32),
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    last_frame: Option<RawFrame>,
}

impl DxgiCapturer {
    pub fn new() -> Result<Self> {
        Self::open(None)
    }

    pub fn enumerate_displays() -> Result<Vec<DxgiDisplayInfo>> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let mut displays = Vec::new();
        for adapter in (0..).map_while(|index| unsafe { factory.EnumAdapters1(index).ok() }) {
            for output in (0..).map_while(|index| unsafe { adapter.EnumOutputs(index).ok() }) {
                let Ok(desc) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let rect = desc.DesktopCoordinates;
                let width = rect.right.saturating_sub(rect.left).max(1) as u32;
                let height = rect.bottom.saturating_sub(rect.top).max(1) as u32;
                let end = desc
                    .DeviceName
                    .iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(desc.DeviceName.len());
                let device_name = String::from_utf16_lossy(&desc.DeviceName[..end]);
                if device_name.is_empty()
                    || displays
                        .iter()
                        .any(|item: &DxgiDisplayInfo| item.device_name == device_name)
                {
                    continue;
                }
                let primary = rect.left == 0 && rect.top == 0;
                displays.push(DxgiDisplayInfo {
                    device_name,
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    primary,
                });
            }
        }
        displays.sort_by_key(|item| (!item.primary, item.x, item.y));
        if !displays.is_empty() && !displays.iter().any(|item| item.primary) {
            displays[0].primary = true;
        }
        Ok(displays)
    }

    pub fn for_output(name: &str) -> Result<Self> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        let name = name.encode_utf16().chain([0]).collect::<Vec<_>>();
        for adapter in (0..).map_while(|index| unsafe { factory.EnumAdapters1(index).ok() }) {
            for output in (0..).map_while(|index| unsafe { adapter.EnumOutputs(index).ok() }) {
                let desc = unsafe { output.GetDesc()? };
                if desc.AttachedToDesktop.as_bool() && desc.DeviceName.starts_with(&name) {
                    return Self::open(Some((adapter.cast()?, output)));
                }
            }
        }
        Err(anyhow!("requested DXGI display output was not found"))
    }

    fn open(target: Option<(IDXGIAdapter, IDXGIOutput)>) -> Result<Self> {
        let (mut device, mut context) = (None, None);
        // All COM pointers are obtained from D3D11 and the immediate context
        // is only used by capture_frame, which has exclusive ownership.
        unsafe {
            D3D11CreateDevice(
                target.as_ref().map(|(adapter, _)| adapter),
                if target.is_some() {
                    D3D_DRIVER_TYPE_UNKNOWN
                } else {
                    D3D_DRIVER_TYPE_HARDWARE
                },
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .context("create D3D11 device")?;
        let device = device.context("D3D11 returned no device")?;
        let context = context.context("D3D11 returned no immediate context")?;
        let output = match target {
            Some((_, output)) => output,
            None => {
                let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()? };
                unsafe { adapter.EnumOutputs(0) }
                    .context("no DXGI output on the desktop adapter")?
            }
        };
        let output: IDXGIOutput1 = output.cast()?;
        let output = unsafe { output.DuplicateOutput(&device) }
            .context("duplicate DXGI desktop output in the interactive session")?;
        let desc = unsafe { output.GetDesc() };
        let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        let dimensions = match desc.Rotation {
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (height, width),
            _ => (width, height),
        };
        RawFrame::layout(dimensions.0, dimensions.1)?;
        Ok(Self {
            device,
            context,
            output,
            rotation: desc.Rotation,
            dimensions,
            staging: None,
            last_frame: None,
        })
    }

    fn copy_frame(&mut self, resource: IDXGIResource, bgra: &mut Vec<u8>) -> Result<BgraFrame> {
        let texture: ID3D11Texture2D = resource.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        ensure!(
            desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
            "unexpected DXGI desktop pixel format"
        );
        let (width, height) = (desc.Width, desc.Height);
        let (source_stride, _) = RawFrame::layout(width, height)?;
        if self
            .staging
            .as_ref()
            .is_none_or(|(_, w, h)| (*w, *h) != (width, height))
        {
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            let mut staging = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut staging))?
            };
            self.staging = Some((
                staging.context("D3D11 returned no staging texture")?,
                width,
                height,
            ));
        }
        let (staging, _, _) = self
            .staging
            .as_ref()
            .context("missing DXGI staging texture")?;
        let (out_width, out_height) = match self.rotation {
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (height, width),
            _ => (width, height),
        };
        let (stride, len) = RawFrame::layout(out_width, out_height)?;
        let rotated = matches!(
            self.rotation,
            DXGI_MODE_ROTATION_ROTATE90
                | DXGI_MODE_ROTATION_ROTATE180
                | DXGI_MODE_ROTATION_ROTATE270
        );
        if rotated {
            bgra.resize(len, 0);
        } else {
            bgra.clear();
            bgra.reserve(len);
        }
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context.CopyResource(staging, &texture);
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
        }
        let pitch = map.RowPitch as usize;
        if map.pData.is_null() || pitch < source_stride {
            unsafe { self.context.Unmap(staging, 0) };
            return Err(anyhow!("invalid D3D11 staging texture mapping"));
        }
        let (width, height) = (width as usize, height as usize);
        for y in 0..height {
            // The mapped texture has height rows with RowPitch bytes each.
            let row = unsafe {
                std::slice::from_raw_parts(map.pData.cast::<u8>().add(y * pitch), source_stride)
            };
            if !rotated {
                bgra.extend_from_slice(row);
                continue;
            }
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                let (dest_x, dest_y) = match self.rotation {
                    DXGI_MODE_ROTATION_ROTATE90 => (height - 1 - y, x),
                    DXGI_MODE_ROTATION_ROTATE180 => (width - 1 - x, height - 1 - y),
                    DXGI_MODE_ROTATION_ROTATE270 => (y, width - 1 - x),
                    _ => (x, y),
                };
                let offset = dest_y * stride + dest_x * 4;
                bgra[offset..offset + 4].copy_from_slice(pixel);
            }
        }
        unsafe { self.context.Unmap(staging, 0) };
        self.dimensions = (out_width, out_height);
        Ok(BgraFrame {
            width: out_width,
            height: out_height,
            stride,
            pixels: std::mem::take(bgra),
        })
    }

    /// Nonblocking DXGI poll. An unchanged desktop has no frame to copy.
    pub fn capture_changed_bgra(&mut self) -> Result<Option<BgraFrame>> {
        self.capture_changed_bgra_timeout(0)
    }

    /// Event-driven DXGI acquire: wakes immediately when DWM presents a new frame,
    /// or returns `Ok(None)` after `timeout_ms` if the desktop did not change.
    pub fn capture_changed_bgra_timeout(&mut self, timeout_ms: u32) -> Result<Option<BgraFrame>> {
        self.capture_changed_bgra_reusing(timeout_ms, &mut Vec::new())
    }

    /// Takes the caller's pixel buffer only when a desktop frame is captured.
    pub fn capture_changed_bgra_reusing(
        &mut self,
        timeout_ms: u32,
        pixels: &mut Vec<u8>,
    ) -> Result<Option<BgraFrame>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        match unsafe {
            self.output
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            result => result.context("acquire DXGI desktop frame")?,
        }
        let frame = if info.LastPresentTime == 0 {
            // Pointer-only updates do not change the duplicated desktop image.
            Ok(None)
        } else {
            resource
                .context("DXGI returned no desktop resource")
                .and_then(|resource| self.copy_frame(resource, pixels))
                .map(Some)
        };
        let released = unsafe { self.output.ReleaseFrame() }.context("release DXGI desktop frame");
        let frame = frame?;
        released?;
        Ok(frame)
    }
}

impl ScreenCapturer for DxgiCapturer {
    fn backend_name(&self) -> &'static str {
        "dxgi-desktop-duplication"
    }

    fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    fn capture_frame(&mut self) -> Result<RawFrame> {
        let Some(mut frame) = self.capture_changed_bgra()? else {
            let mut frame = self.last_frame.clone().ok_or(DxgiFramePending)?;
            frame.timestamp_us = timestamp_us();
            return Ok(frame);
        };
        for pixel in frame.pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        let frame = RawFrame {
            width: frame.width,
            height: frame.height,
            stride: frame.stride,
            timestamp_us: timestamp_us(),
            rgba: frame.pixels,
        };
        self.last_frame = Some(frame.clone());
        Ok(frame)
    }
}
