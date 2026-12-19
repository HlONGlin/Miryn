use std::{
    mem::size_of,
    ptr::null_mut,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
    },
    UI::WindowsAndMessaging::{
        GetCursorInfo, GetIconInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, HCURSOR, ICONINFO,
        IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_PERSON,
        IDC_PIN, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW,
        IDC_WAIT,
    },
};

use crate::protocol::{CursorShape, MAX_CURSOR_PNG_BYTES};

const MAX_CURSOR_DIM: u32 = 64;
const CUSTOM_EXTRACT_MIN_INTERVAL: Duration = Duration::from_millis(50);

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DeleteObject(self.0.cast());
            }
        }
    }
}

pub(super) struct WindowsCursorTracker {
    standard: Vec<(isize, &'static str)>,
    last_visible: Option<bool>,
    last_handle: isize,
    last_emitted_hash: Option<[u8; 32]>,
    last_custom_extract: Option<Instant>,
}

impl WindowsCursorTracker {
    pub(super) fn new() -> Self {
        let specs: &[(windows_sys::core::PCWSTR, &'static str)] = &[
            (IDC_ARROW, "default"),
            (IDC_IBEAM, "text"),
            (IDC_WAIT, "wait"),
            (IDC_CROSS, "crosshair"),
            (IDC_UPARROW, "n-resize"),
            (IDC_SIZENWSE, "nwse-resize"),
            (IDC_SIZENESW, "nesw-resize"),
            (IDC_SIZEWE, "ew-resize"),
            (IDC_SIZENS, "ns-resize"),
            (IDC_SIZEALL, "move"),
            (IDC_NO, "not-allowed"),
            (IDC_HAND, "pointer"),
            (IDC_APPSTARTING, "progress"),
            (IDC_HELP, "help"),
            (IDC_PIN, "pointer"),
            (IDC_PERSON, "pointer"),
        ];
        let mut standard = Vec::with_capacity(specs.len());
        for &(id, css) in specs {
            let handle = unsafe { LoadCursorW(null_mut(), id) };
            if !handle.is_null() {
                standard.push((handle as isize, css));
            }
        }
        Self {
            standard,
            last_visible: None,
            last_handle: 0,
            last_emitted_hash: None,
            last_custom_extract: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.last_visible = None;
        self.last_handle = 0;
        self.last_emitted_hash = None;
        self.last_custom_extract = None;
    }

    /// Polls the active Windows cursor on the calling thread's current desktop.
    /// Returns `Some(CursorShape)` only when the visible cursor shape changes.
    pub(super) fn poll(&mut self) -> Option<CursorShape> {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut info) } == 0 {
            return None;
        }
        let visible = (info.flags & CURSOR_SHOWING) != 0;
        let handle = info.hCursor as isize;
        if self.last_visible == Some(visible) && (!visible || self.last_handle == handle) {
            return None;
        }

        if !visible {
            self.last_visible = Some(false);
            self.last_handle = 0;
            return self.commit(CursorShape::standard("none"));
        }

        if let Some(&(_, css)) = self.standard.iter().find(|&&(std_h, _)| std_h == handle) {
            self.last_visible = Some(true);
            self.last_handle = handle;
            return self.commit(CursorShape::standard(css));
        }

        if self
            .last_custom_extract
            .is_some_and(|at| at.elapsed() < CUSTOM_EXTRACT_MIN_INTERVAL)
        {
            return None;
        }
        self.last_custom_extract = Some(Instant::now());
        self.last_visible = Some(true);
        self.last_handle = handle;

        let shape = extract_custom_cursor(info.hCursor)
            .unwrap_or_else(|| CursorShape::standard("default"));
        self.commit(shape)
    }

    fn commit(&mut self, shape: CursorShape) -> Option<CursorShape> {
        let mut hasher = Sha256::new();
        hasher.update(shape.css.as_bytes());
        hasher.update(shape.width.to_le_bytes());
        hasher.update(shape.height.to_le_bytes());
        hasher.update(shape.hotspot_x.to_le_bytes());
        hasher.update(shape.hotspot_y.to_le_bytes());
        hasher.update(&shape.png);
        let digest: [u8; 32] = hasher.finalize().into();
        if self.last_emitted_hash == Some(digest) {
            return None;
        }
        self.last_emitted_hash = Some(digest);
        Some(shape)
    }
}

fn extract_custom_cursor(hcursor: HCURSOR) -> Option<CursorShape> {
    if hcursor.is_null() {
        return None;
    }
    let mut icon = ICONINFO::default();
    if unsafe { GetIconInfo(hcursor, &mut icon) } == 0 {
        return None;
    }
    let _mask_guard = BitmapGuard(icon.hbmMask);
    let _color_guard = BitmapGuard(icon.hbmColor);

    let (raw_w, raw_h, mut rgba) = if !icon.hbmColor.is_null() {
        read_color_cursor(icon.hbmColor, icon.hbmMask)?
    } else {
        read_monochrome_cursor(icon.hbmMask)?
    };
    if raw_w == 0 || raw_h == 0 || raw_w > 512 || raw_h > 512 {
        return None;
    }

    let (w, h, hotspot_x, hotspot_y) = if raw_w > MAX_CURSOR_DIM || raw_h > MAX_CURSOR_DIM {
        let scale_w = MAX_CURSOR_DIM as f32 / raw_w as f32;
        let scale_h = MAX_CURSOR_DIM as f32 / raw_h as f32;
        let scale = scale_w.min(scale_h);
        let dst_w = ((raw_w as f32 * scale).round() as u32).clamp(1, MAX_CURSOR_DIM);
        let dst_h = ((raw_h as f32 * scale).round() as u32).clamp(1, MAX_CURSOR_DIM);
        rgba = downscale_rgba_nearest(&rgba, raw_w, raw_h, dst_w, dst_h);
        let hx = ((icon.xHotspot as f32 * scale).round() as u32).min(dst_w.saturating_sub(1));
        let hy = ((icon.yHotspot as f32 * scale).round() as u32).min(dst_h.saturating_sub(1));
        (dst_w, dst_h, hx as u16, hy as u16)
    } else {
        let hx = icon.xHotspot.min(raw_w.saturating_sub(1)) as u16;
        let hy = icon.yHotspot.min(raw_h.saturating_sub(1)) as u16;
        (raw_w, raw_h, hx, hy)
    };

    let png = encode_rgba_png(w, h, &rgba)?;
    if png.len() > MAX_CURSOR_PNG_BYTES {
        return None;
    }
    Some(CursorShape {
        css: "auto".into(),
        png,
        hotspot_x,
        hotspot_y,
        width: w as u16,
        height: h as u16,
    })
}

fn read_bitmap_bgra(hbm: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    if hbm.is_null() {
        return None;
    }
    let mut bmp = BITMAP::default();
    let got = unsafe { GetObjectW(hbm.cast(), size_of::<BITMAP>() as i32, (&mut bmp as *mut BITMAP).cast()) };
    if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight == 0 {
        return None;
    }
    let width = bmp.bmWidth as u32;
    let height = bmp.bmHeight.unsigned_abs();
    if width > 512 || height > 1024 {
        return None;
    }
    let mut info = BITMAPINFO::default();
    info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width as i32;
    info.bmiHeader.biHeight = -(height as i32); // top-down
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB;

    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    let hdc = unsafe { GetDC(null_mut()) };
    if hdc.is_null() {
        return None;
    }
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            height,
            pixels.as_mut_ptr().cast(),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    unsafe {
        ReleaseDC(null_mut(), hdc);
    }
    if lines == 0 {
        return None;
    }
    Some((width, height, pixels))
}

fn read_color_cursor(color: HBITMAP, mask: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    let (w, h, bgra) = read_bitmap_bgra(color)?;
    let mask_bgra = read_bitmap_bgra(mask).and_then(|(mw, mh, px)| {
        (mw == w && mh >= h).then_some(px)
    });
    let rgba = color_bgra_to_rgba(&bgra, mask_bgra.as_deref());
    Some((w, h, rgba))
}

fn read_monochrome_cursor(mask: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    let (w, total_h, bgra) = read_bitmap_bgra(mask)?;
    if total_h < 2 || total_h % 2 != 0 {
        return None;
    }
    let h = total_h / 2;
    let rgba = monochrome_mask_to_rgba(w, h, &bgra);
    Some((w, h, rgba))
}

fn color_bgra_to_rgba(bgra: &[u8], mask_bgra: Option<&[u8]>) -> Vec<u8> {
    let has_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
    let mut rgba = Vec::with_capacity(bgra.len());
    for (idx, p) in bgra.chunks_exact(4).enumerate() {
        let alpha = if has_alpha {
            p[3]
        } else if let Some(mask) = mask_bgra {
            let offset = idx * 4;
            // In 32-bit DIB expansion of 1-bpp AND mask, white (0xFF) is transparent, black (0x00) is opaque.
            let is_transparent = mask.get(offset).copied().unwrap_or(0) > 127;
            if is_transparent { 0 } else { 255 }
        } else {
            255
        };
        rgba.extend_from_slice(&[p[2], p[1], p[0], alpha]);
    }
    rgba
}

fn monochrome_mask_to_rgba(width: u32, height: u32, mask_bgra: &[u8]) -> Vec<u8> {
    let plane_pixels = width as usize * height as usize;
    let plane_bytes = plane_pixels * 4;
    let mut rgba = vec![0u8; plane_bytes];
    for i in 0..plane_pixels {
        let and_bit = mask_bgra.get(i * 4).copied().unwrap_or(255) > 127;
        let xor_bit = mask_bgra.get(plane_bytes + i * 4).copied().unwrap_or(0) > 127;
        let pixel = match (and_bit, xor_bit) {
            (true, false) => [0, 0, 0, 0],         // transparent
            (false, false) => [0, 0, 0, 255],      // black
            (false, true) => [255, 255, 255, 255], // white
            (true, true) => [32, 32, 32, 255],     // XOR invert fallback (visible dark)
        };
        rgba[i * 4..i * 4 + 4].copy_from_slice(&pixel);
    }
    rgba
}

fn downscale_rgba_nearest(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w as usize * dst_h as usize * 4];
    for y in 0..dst_h {
        let sy = (u64::from(y) * u64::from(src_h) / u64::from(dst_h)) as usize;
        for x in 0..dst_w {
            let sx = (u64::from(x) * u64::from(src_w) / u64::from(dst_w)) as usize;
            let si = (sy * src_w as usize + sx) * 4;
            let di = (y as usize * dst_w as usize + x as usize) * 4;
            dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    dst
}

/// Encodes an RGBA image into a valid PNG using stored zlib blocks (zero extra crate dependencies).
pub(crate) fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let row_bytes = width.checked_mul(4)? as usize;
    let expected = row_bytes.checked_mul(height as usize)?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return None;
    }

    let raw_len = (row_bytes + 1).checked_mul(height as usize)?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0); // filter type 0 (None)
        raw.extend_from_slice(row);
    }

    let mut zlib = Vec::with_capacity(raw.len() + 16);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no preset dict, check bits (0x7801 % 31 == 0)
    let mut pos = 0;
    while pos < raw.len() {
        let end = (pos + 65_535).min(raw.len());
        let len = (end - pos) as u16;
        let is_final = u8::from(end == raw.len());
        zlib.push(is_final);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = 6; // RGBA color type
    ihdr[10] = 0; // deflate compression
    ihdr[11] = 0; // adaptive filtering
    ihdr[12] = 0; // no interlace
    write_png_chunk(&mut png, *b"IHDR", &ihdr);
    write_png_chunk(&mut png, *b"IDAT", &zlib);
    write_png_chunk(&mut png, *b"IEND", &[]);
    Some(png)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_rgba_png_with_expected_chunks() {
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 0];
        let png = encode_rgba_png(2, 2, &rgba).expect("png bytes");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert_eq!(&png[png.len() - 12..png.len() - 4], b"\x00\x00\x00\x00IEND");
    }

    #[test]
    fn converts_color_cursor_without_alpha_using_mask() {
        let bgra = vec![
            10, 20, 30, 0, // pixel 0
            40, 50, 60, 0, // pixel 1
        ];
        let mask = vec![
            0, 0, 0, 0,       // opaque
            255, 255, 255, 0, // transparent
        ];
        let rgba = color_bgra_to_rgba(&bgra, Some(&mask));
        assert_eq!(rgba, vec![30, 20, 10, 255, 60, 50, 40, 0]);
    }

    #[test]
    fn converts_monochrome_and_xor_masks_to_rgba() {
        // 2x1 monochrome cursor: pixel 0 = AND=1,XOR=0 (transparent); pixel 1 = AND=0,XOR=1 (white)
        let mask = vec![
            255, 255, 255, 0, 0, 0, 0, 0, // AND plane
            0, 0, 0, 0, 255, 255, 255, 0, // XOR plane
        ];
        let rgba = monochrome_mask_to_rgba(2, 1, &mask);
        assert_eq!(rgba, vec![0, 0, 0, 0, 255, 255, 255, 255]);
    }

    #[test]
    fn tracker_loads_standard_system_cursors() {
        let tracker = WindowsCursorTracker::new();
        assert!(!tracker.standard.is_empty());
        assert!(tracker.standard.iter().any(|&(_, css)| css == "default"));
        assert!(tracker.standard.iter().any(|&(_, css)| css == "text"));
        assert!(tracker.standard.iter().any(|&(_, css)| css == "pointer"));
    }
}
