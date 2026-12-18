use std::{
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use windows::{
    core::{Interface, VARIANT},
    Win32::{
        Foundation::E_NOTIMPL,
        Media::MediaFoundation::*,
        System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
    },
};

use super::{bgra_to_nv12, AccessUnit, AnnexB};

struct Runtime(PhantomData<Rc<()>>);

impl Runtime {
    fn start() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            unsafe { CoUninitialize() };
            return Err(error.into());
        }
        Ok(Self(PhantomData))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

struct ActivatedMft(IMFActivate);

impl Drop for ActivatedMft {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ShutdownObject() };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Hardware,
    Software,
}

impl Tier {
    fn flags(self) -> MFT_ENUM_FLAG {
        let kind = match self {
            Self::Hardware => MFT_ENUM_FLAG_HARDWARE,
            Self::Software => MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT,
        };
        kind | MFT_ENUM_FLAG_SORTANDFILTER
    }
}

struct EncoderMft {
    tier: Tier,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    input_id: u32,
    output_id: u32,
    input_info: MFT_INPUT_STREAM_INFO,
    reusable_input: Option<IMFSample>,
    output_info: MFT_OUTPUT_STREAM_INFO,
    input_credits: u32,
    annex: AnnexB,
    _activation: ActivatedMft,
}

/// This encoder is thread-affine. Create, use and drop it on the encoding worker.
pub struct MfH264Encoder {
    mft: EncoderMft,
    dimensions: (u32, u32),
    fps: u32,
    bitrate_bps: u32,
    nv12: Vec<u8>,
    started: Instant,
    previous_time: Option<i64>,
    _runtime: Runtime,
}

impl MfH264Encoder {
    /// Prefer a hardware transform and fall back to the built-in software encoder.
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        let bitrate = default_bitrate_bps(width, height, fps);
        Self::new_with_bitrate(width, height, fps, bitrate)
    }

    /// Open the Media Foundation H.264 encoder with an explicit target bitrate in bps.
    pub fn new_with_bitrate(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        let bitrate = bitrate_bps.clamp(500_000, 50_000_000);
        Self::open(width, height, fps, bitrate, &[Tier::Hardware, Tier::Software])
    }

    /// Dynamically adjust the encoder target bitrate without restarting the MFT.
    /// Returns `true` if the encoder accepted the updated bitrate.
    pub fn set_bitrate_bps(&mut self, bitrate_bps: u32) -> bool {
        let target = bitrate_bps.clamp(500_000, 50_000_000);
        let delta = target.abs_diff(self.bitrate_bps);
        if delta < (self.bitrate_bps / 20).max(50_000) {
            return true;
        }
        let Some(codec) = &self.mft.codec else {
            return false;
        };
        let ok = unsafe {
            codec
                .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(target))
                .is_ok()
        };
        if ok {
            self.bitrate_bps = target;
            tracing::trace!(target_bps = target, "updated Media Foundation H.264 bitrate");
        }
        ok
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    fn open(width: u32, height: u32, fps: u32, bitrate: u32, tiers: &[Tier]) -> Result<Self> {
        ensure!(
            width.is_multiple_of(2) && height.is_multiple_of(2) && width > 0 && height > 0,
            "H.264 requires positive even dimensions"
        );
        ensure!(
            (1..=120).contains(&fps),
            "H.264 frame rate must be 1–120 Hz"
        );
        let len = width
            .checked_mul(height)
            .and_then(|plane| plane.checked_add(plane / 2))
            .context("NV12 sample size overflow")?;
        let runtime = Runtime::start()?;
        let mut failure = None;
        for &tier in tiers {
            match EncoderMft::find(tier, width, height, fps, bitrate) {
                Ok(mft) => {
                    tracing::debug!(
                        ?tier,
                        width,
                        height,
                        fps,
                        bitrate,
                        "opened Media Foundation H.264 encoder"
                    );
                    return Ok(Self {
                        mft,
                        dimensions: (width, height),
                        fps,
                        bitrate_bps: bitrate,
                        nv12: vec![0; len as usize],
                        started: Instant::now(),
                        previous_time: None,
                        _runtime: runtime,
                    });
                }
                Err(error) => {
                    tracing::debug!(?tier, %error, "Media Foundation H.264 tier unavailable");
                    failure = Some(error);
                }
            }
        }
        Err(failure.unwrap_or_else(|| anyhow::anyhow!("no Media Foundation H.264 encoder found")))
    }

    pub fn encode(
        &mut self,
        bgra: &[u8],
        stride: usize,
        force_keyframe: bool,
    ) -> Result<AccessUnit> {
        let (width, height) = self.dimensions;
        bgra_to_nv12(bgra, stride, width, height, &mut self.nv12)?;
        let result = self.encode_nv12(force_keyframe);
        let mut error = match result {
            Ok(unit) => return Ok(unit),
            Err(error) => error,
        };
        let tier = self.mft.tier;
        // Some transforms only support an IDR immediately after initialization.
        if force_keyframe && self.previous_time.is_some() {
            match self.restart(tier).and_then(|()| self.encode_nv12(true)) {
                Ok(unit) => return Ok(unit),
                Err(restart_error) => error = restart_error,
            }
        }
        if tier == Tier::Hardware {
            tracing::debug!(%error, "hardware H.264 encode failed; trying software MFT");
            self.restart(Tier::Software)?;
            return self.encode_nv12(true);
        }
        Err(error)
    }

    fn restart(&mut self, tier: Tier) -> Result<()> {
        let (width, height) = self.dimensions;
        let replacement = EncoderMft::find(tier, width, height, self.fps, self.bitrate_bps)?;
        self.mft = replacement;
        self.previous_time = None;
        Ok(())
    }

    fn encode_nv12(&mut self, force_keyframe: bool) -> Result<AccessUnit> {
        let first = self.previous_time.is_none();
        let wait = if first {
            Duration::from_millis(250)
        } else {
            Duration::from_millis(80)
        };
        self.mft
            .wait_for(METransformNeedInput, Instant::now() + wait)
            .context("wait for Media Foundation input")?;
        if force_keyframe && !first {
            let codec = self
                .mft
                .codec
                .as_ref()
                .context("Media Foundation encoder cannot force an IDR")?;
            unsafe { codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) }?;
        }

        let len = self.nv12.len() as u32;
        let sample = self.mft.input_sample(len)?;
        let input = unsafe { sample.GetBufferByIndex(0)? };
        BufferMapping::new(&input)?.write(&self.nv12)?;
        let duration = 10_000_000 / i64::from(self.fps);
        let now = (self.started.elapsed().as_nanos() / 100) as i64;
        let time = self.previous_time.map_or(0, |last| now.max(last + 1));
        unsafe {
            input.SetCurrentLength(len)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            self.mft
                .transform
                .ProcessInput(self.mft.input_id, &sample, 0)?;
        }
        self.previous_time = Some(time);
        let deadline = Instant::now() + wait;
        loop {
            self.mft
                .wait_for(METransformHaveOutput, deadline)
                .context("wait for Media Foundation H.264 output")?;
            if let Some(unit) = self.mft.read_output()? {
                ensure!(
                    !(force_keyframe || first) || unit.keyframe,
                    "Media Foundation encoder did not emit a requested IDR"
                );
                return Ok(unit);
            }
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for an H.264 access unit"
            );
        }
    }
}

impl EncoderMft {
    fn find(tier: Tier, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        let mut failure = None;
        for device in enumerate_encoders(tier)? {
            match Self::open(device, tier, width, height, fps, bitrate) {
                Ok(mft) => return Ok(mft),
                Err(error) => failure = Some(error),
            }
        }
        Err(failure
            .unwrap_or_else(|| anyhow::anyhow!("no {tier:?} Media Foundation H.264 encoder found")))
    }

    fn open(
        device: IMFActivate,
        tier: Tier,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        let activation = ActivatedMft(device);
        let transform: IMFTransform = unsafe { activation.0.ActivateObject()? };
        let events = match unsafe { transform.GetAttributes() } {
            Ok(attributes) => unsafe {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
                if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    Some(transform.cast()?)
                } else {
                    None
                }
            },
            Err(error) if tier == Tier::Software && error.code() == E_NOTIMPL => None,
            Err(error) => return Err(error.into()),
        };
        let codec = transform.cast::<ICodecAPI>().ok();
        if let Some(codec) = &codec {
            set_low_delay(codec);
            unsafe {
                let _ = codec.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 2));
            }
        }
        let (mut input_id, mut output_id) = (0, 0);
        if let Err(error) = unsafe {
            transform.GetStreamIDs(
                std::slice::from_mut(&mut input_id),
                std::slice::from_mut(&mut output_id),
            )
        } {
            if error.code() != E_NOTIMPL {
                return Err(error.into());
            }
        }
        let bitrate = bitrate.clamp(500_000, 50_000_000);
        let output = media_type(width, height, fps, true)?;
        let input = media_type(width, height, fps, false)?;
        let mut input_info = MFT_INPUT_STREAM_INFO::default();
        let output_info = unsafe {
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
            transform.SetOutputType(output_id, &output, 0)?;
            transform.SetInputType(input_id, &input, 0)?;
            if let Some(codec) = &codec {
                set_low_delay(codec);
            }
            transform.GetInputStreamInfo(input_id, &mut input_info)?;
            let info = transform.GetOutputStreamInfo(output_id)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            info
        };
        let mut mft = Self {
            tier,
            transform,
            events,
            codec,
            input_id,
            output_id,
            input_info,
            reusable_input: None,
            output_info,
            input_credits: 0,
            annex: AnnexB::default(),
            _activation: activation,
        };
        mft.read_sequence_header();
        Ok(mft)
    }

    fn input_sample(&mut self, len: u32) -> Result<IMFSample> {
        if let Some(sample) = &self.reusable_input {
            return Ok(sample.clone());
        }
        let buffer = new_buffer(len.max(self.input_info.cbSize), self.input_info.cbAlignment)?;
        let sample = unsafe { MFCreateSample()? };
        unsafe { sample.AddBuffer(&buffer)? };
        // Transforms may keep references to submitted samples after ProcessInput.
        if self.input_info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 != 0 {
            self.reusable_input = Some(sample.clone());
        }
        Ok(sample)
    }

    fn wait_for(&mut self, wanted: MF_EVENT_TYPE, deadline: Instant) -> Result<()> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        if wanted == METransformNeedInput && self.input_credits > 0 {
            self.input_credits -= 1;
            return Ok(());
        }
        while Instant::now() < deadline {
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => unsafe {
                    event.GetStatus()?.ok()?;
                    let kind = event.GetType()?;
                    if kind == wanted.0 as u32 {
                        return Ok(());
                    }
                    if kind == METransformNeedInput.0 as u32 {
                        self.input_credits = self.input_credits.saturating_add(1);
                    } else if kind == METransformHaveOutput.0 as u32 {
                        bail!("unexpected Media Foundation encoder event {kind}");
                    }
                },
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => thread::yield_now(),
                Err(error) => return Err(error.into()),
            }
        }
        bail!("Media Foundation encoder did not respond in time")
    }

    fn read_sequence_header(&mut self) {
        let result = (|| unsafe {
            let output = self.transform.GetOutputCurrentType(self.output_id)?;
            let size = output.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)?;
            ensure!(size <= 64 * 1024, "H.264 sequence header too large");
            let mut bytes = vec![0; size as usize];
            output.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None)?;
            self.annex.update_headers(&bytes)
        })();
        if let Err(error) = result {
            tracing::trace!(%error, "looking for parameter sets in H.264 samples");
        }
    }

    fn read_output(&mut self) -> Result<Option<AccessUnit>> {
        for _ in 0..2 {
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let sample = if self.output_info.dwFlags & provides == 0 {
                let buffer = new_buffer(
                    self.output_info.cbSize.max(64 * 1024),
                    self.output_info.cbAlignment,
                )?;
                let sample = unsafe { MFCreateSample()? };
                unsafe { sample.AddBuffer(&buffer)? };
                Some(sample)
            } else {
                None
            };
            let mut buffer = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(sample),
                ..Default::default()
            };
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut 0)
            };
            let sample = ManuallyDrop::into_inner(buffer.pSample);
            drop(ManuallyDrop::into_inner(buffer.pEvents));
            match result {
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                    let output = self.transform.GetOutputAvailableType(self.output_id, 0)?;
                    self.transform.SetOutputType(self.output_id, &output, 0)?;
                    self.output_info = self.transform.GetOutputStreamInfo(self.output_id)?;
                    self.read_sequence_header();
                },
                result => {
                    result?;
                    let sample =
                        sample.context("Media Foundation encoder returned no H.264 sample")?;
                    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
                    let mapping = BufferMapping::new(&buffer)?;
                    // Some transforms populate the type only after emitting their first sample.
                    if self.annex.sps.is_empty() || self.annex.pps.is_empty() {
                        self.read_sequence_header();
                    }
                    return self.annex.access_unit(mapping.readable());
                }
            }
        }
        bail!("Media Foundation H.264 output type failed to stabilize")
    }
}

impl Drop for EncoderMft {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, self.input_id as usize);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn set_low_delay(codec: &ICodecAPI) {
    unsafe {
        let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
        let _ = codec.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(0u32));
        let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
    }
}

fn enumerate_encoders(tier: Tier) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let (mut devices, mut count) = (ptr::null_mut(), 0);
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            tier.flags(),
            Some(&input),
            Some(&output),
            &mut devices,
            &mut count,
        )?;
        if devices.is_null() {
            return Ok(Vec::new());
        }
        let activations = (0..count as usize)
            .filter_map(|index| ptr::read(devices.add(index)))
            .filter(|device| {
                tier == Tier::Hardware
                    || device.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) == Ok(CMSH264EncoderMFT)
            })
            .collect();
        CoTaskMemFree(Some(devices.cast()));
        Ok(activations)
    }
}

fn media_type(width: u32, height: u32, fps: u32, encoded: bool) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(
            &MF_MT_SUBTYPE,
            if encoded {
                &MFVideoFormat_H264
            } else {
                &MFVideoFormat_NV12
            },
        )?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            u64::from(width) << 32 | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, u64::from(fps) << 32 | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        Ok(media)
    }
}

fn new_buffer(size: u32, alignment: u32) -> Result<IMFMediaBuffer> {
    Ok(unsafe {
        if alignment == 0 {
            MFCreateMemoryBuffer(size)?
        } else {
            MFCreateAlignedMemoryBuffer(size, alignment)?
        }
    })
}

struct BufferMapping<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: ptr::NonNull<u8>,
    capacity: usize,
    len: usize,
}

impl<'a> BufferMapping<'a> {
    fn new(buffer: &'a IMFMediaBuffer) -> Result<Self> {
        let (mut ptr, mut capacity, mut len) = (ptr::null_mut(), 0, 0);
        unsafe { buffer.Lock(&mut ptr, Some(&mut capacity), Some(&mut len))? };
        if let Some(ptr) = ptr::NonNull::new(ptr).filter(|_| len <= capacity) {
            Ok(Self {
                buffer,
                ptr,
                capacity: capacity as usize,
                len: len as usize,
            })
        } else {
            let _ = unsafe { buffer.Unlock() };
            bail!("invalid Media Foundation buffer mapping")
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() <= self.capacity,
            "Media Foundation buffer is too small"
        );
        // Lock supplies exclusive writable memory, which need not be initialized.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.as_ptr(), data.len());
        }
        Ok(())
    }

    fn readable(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for BufferMapping<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.buffer.Unlock() };
    }
}

fn default_bitrate_bps(width: u32, height: u32, fps: u32) -> u32 {
    (u64::from(width) * u64::from(height) * u64::from(fps) / 24)
        .clamp(1_000_000, 40_000_000) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mf_h264::annex_b_units;

    fn p_slice(nal: &[u8]) -> bool {
        // The first VCL NAL begins with first_mb_in_slice = 0, then slice_type.
        let mut bits = nal[1..]
            .iter()
            .flat_map(|byte| (0..8).rev().map(move |shift| (byte >> shift) & 1));
        if bits.next() != Some(1) {
            return false;
        }
        let Some(zeros) = bits.by_ref().take(4).position(|bit| bit == 1) else {
            return false;
        };
        let code = bits.take(zeros).fold(1, |code, bit| (code << 1) | bit);
        matches!(code - 1, 0 | 5)
    }

    fn verify_annex_b(encoder: &mut MfH264Encoder) -> Result<()> {
        let (width, height) = encoder.dimensions;
        let stride = width as usize * 4;
        let mut bgra = vec![70; stride * height as usize];
        let first = encoder.encode(&bgra, stride, true)?;
        assert!(first.keyframe);
        let units = annex_b_units(&first.data).context("expected Annex-B")?;
        let kinds: Vec<_> = units.iter().map(|nal| nal[0] & 31).collect();
        assert!(kinds.contains(&7) && kinds.contains(&8) && kinds.contains(&5));
        bgra[..stride * 20].fill(180);
        let delta = encoder.encode(&bgra, stride, false)?;
        assert!(!delta.keyframe);
        let delta_nals = annex_b_units(&delta.data).context("expected Annex-B P-frame")?;
        let slice = delta_nals
            .iter()
            .find(|nal| nal[0] & 31 == 1)
            .context("missing non-IDR slice")?;
        assert!(p_slice(slice));
        bgra[..stride * 40].fill(140);
        assert!(encoder.encode(&bgra, stride, true)?.keyframe);
        Ok(())
    }

    #[test]
    fn microsoft_software_encoder_produces_1080p_idr_and_delta() -> Result<()> {
        for fps in [60, 120] {
            let mut encoder = MfH264Encoder::open(
                1920,
                1080,
                fps,
                default_bitrate_bps(1920, 1080, fps),
                &[Tier::Software],
            )?;
            verify_annex_b(&mut encoder)?;
            assert_eq!(encoder.mft.tier, Tier::Software);
        }
        Ok(())
    }

    #[test]
    fn dynamic_bitrate_adjustment_keeps_encoding_without_restart() -> Result<()> {
        let mut encoder = MfH264Encoder::open(1280, 720, 60, 4_000_000, &[Tier::Software])?;
        assert_eq!(encoder.bitrate_bps(), 4_000_000);
        let stride = 1280 * 4;
        let bgra = vec![96u8; stride * 720];
        assert!(encoder.encode(&bgra, stride, true)?.keyframe);
        let _ = encoder.set_bitrate_bps(2_000_000);
        let delta = encoder.encode(&bgra, stride, false)?;
        assert!(!delta.keyframe);
        Ok(())
    }

    #[test]
    fn hardware_encoder_produces_1080p_idr_and_delta_when_present() -> Result<()> {
        let mut encoder = match MfH264Encoder::open(
            1920,
            1080,
            60,
            default_bitrate_bps(1920, 1080, 60),
            &[Tier::Hardware],
        ) {
            Ok(encoder) => encoder,
            Err(error) => {
                eprintln!("1080p hardware encoder unavailable: {error:#}");
                return Ok(());
            }
        };
        verify_annex_b(&mut encoder)?;
        assert_eq!(encoder.mft.tier, Tier::Hardware);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Media Foundation hardware H.264 encoder supporting UHD 120 fps"]
    fn hardware_encoder_produces_uhd_idr_and_delta() -> Result<()> {
        let mut encoder = MfH264Encoder::open(
            3840,
            2160,
            120,
            default_bitrate_bps(3840, 2160, 120),
            &[Tier::Hardware],
        )?;
        verify_annex_b(&mut encoder)?;
        assert_eq!(encoder.mft.tier, Tier::Hardware);
        Ok(())
    }
}
