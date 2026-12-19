use super::{ensure, BgraFrame, Result};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Graphics::Gdi::*;

pub(super) fn snapshot(output: Option<&str>, pixels: &mut Vec<u8>) -> Result<BgraFrame> {
    let name = output.map(|s| s.encode_utf16().chain([0]).collect::<Vec<_>>());
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        ensure!(
            EnumDisplaySettingsW(
                name.as_ref().map_or(null(), |n| n.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode
            ) != 0,
            "display unavailable"
        );
        let origin = mode.Anonymous1.Anonymous2.dmPosition;
        let (width, height) = (mode.dmPelsWidth, mode.dmPelsHeight);
        ensure!((1..=16384).contains(&width) && (1..=16384).contains(&height));
        let (w, h) = (width as i32, height as i32);
        let stride = width as usize * 4;
        pixels.resize(stride * height as usize, 0);
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;

        let screen = GetDC(null_mut());
        ensure!(!screen.is_null());
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        // Keep every fallible operation inside the closure until handles are released.
        let result = (|| -> Result<()> {
            ensure!(!memory.is_null() && !bitmap.is_null());
            let old = SelectObject(memory, bitmap);
            ensure!(!old.is_null());
            let copied = BitBlt(
                memory,
                0,
                0,
                w,
                h,
                screen,
                origin.x,
                origin.y,
                SRCCOPY | CAPTUREBLT,
            );
            SelectObject(memory, old);
            ensure!(copied != 0, "desktop copy failed");
            ensure!(
                GetDIBits(
                    memory,
                    bitmap,
                    0,
                    height,
                    pixels.as_mut_ptr().cast(),
                    &mut info,
                    DIB_RGB_COLORS
                ) == h,
                "incomplete desktop copy"
            );
            Ok(())
        })();
        if !memory.is_null() {
            DeleteDC(memory);
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        ReleaseDC(null_mut(), screen);
        result?;
        Ok(BgraFrame {
            width,
            height,
            stride,
            pixels: std::mem::take(pixels),
        })
    }
}

#[cfg(test)]
#[test]
#[ignore = "reads the unlocked Windows desktop in memory"]
fn snapshot_selected_display() -> Result<()> {
    ensure!(!super::is_desktop_locked());
    let display = super::DxgiCapturer::enumerate_displays()?.remove(0);
    let frame = snapshot(Some(&display.device_name), &mut Vec::new())?;
    assert_eq!((frame.width, frame.height), (display.width, display.height));
    assert!(frame.pixels.chunks_exact(4).any(|p| p[..3] != [0; 3]));
    Ok(())
}
