//! Media Foundation H.264 encoding with NV12 input and Annex-B output.

use anyhow::{ensure, Context, Result};

/// Converts a BGRA desktop surface to limited-range BT.709 NV12.
pub fn bgra_to_nv12(
    bgra: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    output: &mut [u8],
) -> Result<()> {
    let (width, height) = (width as usize, height as usize);
    ensure!(
        width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0,
        "NV12 requires positive even dimensions"
    );
    let row = width.checked_mul(4).context("BGRA row overflow")?;
    let source_len = stride
        .checked_mul(height - 1)
        .and_then(|n| n.checked_add(row))
        .context("BGRA size overflow")?;
    let plane = width.checked_mul(height).context("NV12 plane overflow")?;
    let nv12_len = plane.checked_add(plane / 2).context("NV12 size overflow")?;
    ensure!(
        stride >= row && bgra.len() >= source_len && output.len() >= nv12_len,
        "truncated BGRA or NV12 buffer"
    );
    let (luma, chroma) = output[..nv12_len].split_at_mut(plane);
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let avx2 = std::arch::is_x86_feature_detected!("avx2");
    for (y, (rows, chroma)) in luma
        .chunks_exact_mut(width * 2)
        .zip(chroma.chunks_exact_mut(width))
        .enumerate()
    {
        let offset = y * 2 * stride;
        let top = &bgra[offset..offset + row];
        let bottom = &bgra[offset + stride..offset + stride + row];
        let (luma_top, luma_bottom) = rows.split_at_mut(width);
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let converted = if avx2 {
            // Runtime dispatch checks the CPU and all five rows were sized above.
            unsafe { nv12_rows_avx2(top, bottom, luma_top, luma_bottom, chroma) }
        } else {
            0
        };
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
        let converted = 0;
        nv12_rows_scalar(
            &top[converted * 4..],
            &bottom[converted * 4..],
            &mut luma_top[converted..],
            &mut luma_bottom[converted..],
            &mut chroma[converted..],
        );
    }
    Ok(())
}

fn nv12_rows_scalar(
    top: &[u8],
    bottom: &[u8],
    luma_top: &mut [u8],
    luma_bottom: &mut [u8],
    chroma: &mut [u8],
) {
    let blocks = top.as_chunks::<8>().0.iter().zip(bottom.as_chunks::<8>().0);
    let luma_rows = luma_top
        .as_chunks_mut::<2>().0.iter_mut()
        .zip(luma_bottom.as_chunks_mut::<2>().0);
    let bgr = |pixel: &[u8]| {
        [
            i32::from(pixel[0]),
            i32::from(pixel[1]),
            i32::from(pixel[2]),
        ]
    };
    let luma = |[b, g, r]: [i32; 3]| (16 + ((16 * b + 157 * g + 47 * r + 128) >> 8)) as u8;
    for (((top, bottom), (y_top, y_bottom)), uv) in
        blocks.zip(luma_rows).zip(chroma.as_chunks_mut::<2>().0)
    {
        let a = bgr(top);
        let b = bgr(&top[4..]);
        let c = bgr(bottom);
        let d = bgr(&bottom[4..]);
        y_top.copy_from_slice(&[luma(a), luma(b)]);
        y_bottom.copy_from_slice(&[luma(c), luma(d)]);
        let [b, g, r] = std::array::from_fn(|i| a[i] + b[i] + c[i] + d[i]);
        uv[0] = (128 + ((112 * b - 86 * g - 26 * r + 512) >> 10)) as u8;
        uv[1] = (128 + ((112 * r - 102 * g - 10 * b + 512) >> 10)) as u8;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn nv12_rows_avx2(
    top: &[u8],
    bottom: &[u8],
    luma_top: &mut [u8],
    luma_bottom: &mut [u8],
    chroma: &mut [u8],
) -> usize {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let ones = _mm256_set1_epi16(1);
    let weights = |b, g, r| _mm256_set1_epi32(i32::from_le_bytes([b, g, r, 0]));
    // maddubs takes signed coefficients, so the 157 green weight is split in two.
    let y_weights = weights(16, 78, 47);
    let y_green = weights(0, 79, 0);
    let u_weights = weights(112, (-86i8) as u8, (-26i8) as u8);
    let v_weights = weights((-10i8) as u8, (-102i8) as u8, 112);
    let low_bytes = _mm256_setr_epi8(
        0, 4, 8, 12, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, 0, 4, 8, 12, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1,
    );
    let uv_bytes = _mm256_setr_epi8(
        0, 8, 4, 12, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, 0, 8, 4, 12, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1,
    );
    let dot = |pixels, weights| _mm256_madd_epi16(_mm256_maddubs_epi16(pixels, weights), ones);
    let luma = |pixels| {
        let dot = _mm256_add_epi32(dot(pixels, y_weights), dot(pixels, y_green));
        let rounded = _mm256_srli_epi32::<8>(_mm256_add_epi32(dot, _mm256_set1_epi32(128)));
        _mm256_shuffle_epi8(_mm256_add_epi32(rounded, _mm256_set1_epi32(16)), low_bytes)
    };
    let store8 = |words, out: &mut [u8]| {
        out[..4].copy_from_slice(&_mm_cvtsi128_si32(_mm256_castsi256_si128(words)).to_le_bytes());
        out[4..8].copy_from_slice(
            &_mm_cvtsi128_si32(_mm256_extracti128_si256::<1>(words)).to_le_bytes(),
        );
    };
    let converted = luma_top.len() / 8 * 8;
    for x in (0..converted).step_by(8) {
        let a = _mm256_loadu_si256(top.as_ptr().add(x * 4).cast());
        let b = _mm256_loadu_si256(bottom.as_ptr().add(x * 4).cast());
        store8(luma(a), &mut luma_top[x..x + 8]);
        store8(luma(b), &mut luma_bottom[x..x + 8]);
        let u = _mm256_add_epi32(dot(a, u_weights), dot(b, u_weights));
        let v = _mm256_add_epi32(dot(a, v_weights), dot(b, v_weights));
        let sum = _mm256_hadd_epi32(u, v);
        let rounded = _mm256_srai_epi32::<10>(_mm256_add_epi32(sum, _mm256_set1_epi32(512)));
        let interleaved =
            _mm256_shuffle_epi8(_mm256_add_epi32(rounded, _mm256_set1_epi32(128)), uv_bytes);
        store8(interleaved, &mut chroma[x..x + 8]);
    }
    converted
}

pub struct AccessUnit {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

#[derive(Default)]
struct AnnexB {
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    length_size: Option<usize>,
}

impl AnnexB {
    fn update_headers(&mut self, headers: &[u8]) -> Result<()> {
        if let Some(units) = annex_b_units(headers) {
            self.remember(&units);
        } else {
            ensure!(
                headers.len() >= 7 && headers[0] == 1,
                "invalid AVC decoder configuration"
            );
            let mut position = 6;
            let mut units = Vec::new();
            for _ in 0..headers[5] & 31 {
                units.push(read_nal(headers, &mut position, 2)?);
            }
            let count = *headers.get(position).context("missing AVC PPS count")?;
            position += 1;
            for _ in 0..count {
                units.push(read_nal(headers, &mut position, 2)?);
            }
            self.length_size = Some(usize::from((headers[4] & 3) + 1));
            self.remember(&units);
        }
        Ok(())
    }

    fn remember(&mut self, units: &[&[u8]]) {
        let collect = |kind| {
            units
                .iter()
                .filter(|nal| nal[0] & 31 == kind)
                .map(|nal| nal.to_vec())
                .collect::<Vec<_>>()
        };
        let sps = collect(7);
        let pps = collect(8);
        if !sps.is_empty() {
            self.sps = sps;
        }
        if !pps.is_empty() {
            self.pps = pps;
        }
    }

    fn access_unit(&mut self, bytes: &[u8]) -> Result<Option<AccessUnit>> {
        let units = if let Some(length_size) = self.length_size {
            match length_prefixed_units(bytes, length_size) {
                Ok(units) => units,
                Err(error) => annex_b_units(bytes).ok_or(error)?,
            }
        } else {
            match annex_b_units(bytes) {
                Some(units) => units,
                None => length_prefixed_units(bytes, 4)?,
            }
        };
        self.remember(&units);
        let has_kind = |kind| units.iter().any(|nal| nal[0] & 31 == kind);
        let keyframe = has_kind(5);
        if !keyframe && !has_kind(1) {
            return Ok(None);
        }
        let mut data = Vec::with_capacity(bytes.len() + 128);
        let mut append = |nal: &[u8]| {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(nal);
        };
        if keyframe {
            ensure!(
                !self.sps.is_empty() && !self.pps.is_empty(),
                "H.264 IDR is missing SPS/PPS"
            );
            // Keep an access unit delimiter first when the encoder emits one.
            if let Some(aud) = units.first().filter(|nal| nal[0] & 31 == 9) {
                append(aud);
            }
            for nal in self.sps.iter().chain(&self.pps) {
                append(nal);
            }
        }
        for (index, nal) in units.into_iter().enumerate() {
            if !keyframe || !matches!(nal[0] & 31, 7 | 8) && (index != 0 || nal[0] & 31 != 9) {
                append(nal);
            }
        }
        Ok(Some(AccessUnit { data, keyframe }))
    }
}

fn annex_b_units(data: &[u8]) -> Option<Vec<&[u8]>> {
    let starts = data
        .windows(3)
        .enumerate()
        .filter_map(|(index, bytes)| (bytes == [0, 0, 1]).then_some(index));
    let mut starts = starts.peekable();
    if data.get(..*starts.peek()?)?.iter().any(|byte| *byte != 0) {
        return None;
    }
    let mut units = Vec::new();
    while let Some(index) = starts.next() {
        let nal = &data[index + 3..starts.peek().copied().unwrap_or(data.len())];
        if let Some(last) = nal.iter().rposition(|byte| *byte != 0) {
            units.push(&nal[..=last]);
        }
    }
    Some(units)
}

fn length_prefixed_units(data: &[u8], length_size: usize) -> Result<Vec<&[u8]>> {
    let mut units = Vec::new();
    let mut position = 0;
    while position < data.len() {
        units.push(read_nal(data, &mut position, length_size)?);
    }
    Ok(units)
}

fn read_nal<'a>(data: &'a [u8], position: &mut usize, length_size: usize) -> Result<&'a [u8]> {
    let size_end = *position + length_size;
    let size = data
        .get(*position..size_end)
        .context("truncated NAL length")?
        .iter()
        .fold(0usize, |size, byte| (size << 8) | usize::from(*byte));
    let end = size_end.checked_add(size).context("NAL length overflow")?;
    let nal = data
        .get(size_end..end)
        .filter(|nal| !nal.is_empty())
        .context("invalid NAL length")?;
    *position = end;
    Ok(nal)
}

#[cfg(target_os = "windows")]
mod native;
#[cfg(target_os = "windows")]
pub use native::MfH264Encoder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_padded_bgra_to_nv12_with_averaged_chroma() -> Result<()> {
        let black = [0, 0, 0, 255];
        let white = [255, 255, 255, 0];
        let red = [0, 0, 255, 255];
        let padding = [42; 4];
        let bytes = [black, white, padding, red, red].concat();
        let mut output = [0; 6];
        bgra_to_nv12(&bytes, 12, 2, 2, &mut output)?;
        assert_eq!(output, [16, 235, 63, 63, 115, 184]);
        assert!(bgra_to_nv12(&bytes, 12, 2, 1, &mut output).is_err());
        assert!(bgra_to_nv12(&bytes[..19], 12, 2, 2, &mut output).is_err());
        Ok(())
    }

    #[test]
    fn nv12_vector_blocks_and_scalar_tail_match_scalar_rows() -> Result<()> {
        let width = 26;
        let stride = width * 4 + 12;
        let bgra: Vec<_> = (0..stride * 2)
            .map(|index| (index * 73 % 251) as u8)
            .collect();
        let mut expected = vec![0; width * 3];
        let (a, rest) = expected.split_at_mut(width);
        let (b, uv) = rest.split_at_mut(width);
        nv12_rows_scalar(
            &bgra[..width * 4],
            &bgra[stride..stride + width * 4],
            a,
            b,
            uv,
        );
        let mut output = vec![0; expected.len()];
        bgra_to_nv12(&bgra, stride, width as u32, 2, &mut output)?;
        assert_eq!(output, expected);
        Ok(())
    }

    #[test]
    fn normalizes_length_prefixes_and_attaches_annex_b_headers_to_idr() -> Result<()> {
        let mut annex = AnnexB::default();
        annex.update_headers(&[1, 77, 0, 42, 255, 225, 0, 2, 0x67, 9, 1, 0, 2, 0x68, 8])?;
        let idr = annex
            .access_unit(&[0, 0, 0, 2, 0x65, 7])?
            .context("missing IDR")?;
        assert!(idr.keyframe);
        assert_eq!(
            idr.data,
            [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 8, 0, 0, 0, 1, 0x65, 7]
        );
        let delta = annex
            .access_unit(&[0, 0, 1, 0x41, 6])?
            .context("missing delta")?;
        assert!(!delta.keyframe);
        assert_eq!(delta.data, [0, 0, 0, 1, 0x41, 6]);
        Ok(())
    }
}
