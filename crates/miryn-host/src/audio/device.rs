use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc as thread_channel, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig, SupportedStreamConfig,
};
use tokio::sync::{mpsc, oneshot};

use super::{append_pcm, audio_packet, downmix, StereoResampler, FRAME_BYTES, SAMPLE_RATE};
use crate::protocol::AudioPacket;

const AUDIO_QUEUE_PACKETS: usize = 4;
const DEVICE_TIMEOUT: Duration = Duration::from_secs(3);

// CPAL's Stream need not be Send. Open, play and drop it on one dedicated thread.
struct AudioWorker {
    stop: thread_channel::Sender<()>,
    thread: thread::JoinHandle<()>,
}

impl AudioWorker {
    async fn start<T: Send + 'static>(
        init: impl FnOnce(thread_channel::Sender<()>) -> Result<(Stream, T)> + Send + 'static,
    ) -> Result<(Self, T)> {
        let (stop, stopped) = thread_channel::channel();
        let signal = stop.clone();
        let (ready, started) = oneshot::channel();
        let thread =
            thread::Builder::new()
                .name("miryn-audio".into())
                .spawn(move || {
                    match init(signal).and_then(|(stream, info)| {
                        stream.play()?;
                        Ok((stream, info))
                    }) {
                        Ok((_stream, info)) => {
                            if ready.send(Ok(info)).is_ok() {
                                let _ = stopped.recv();
                            }
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error));
                        }
                    }
                })?;
        let worker = Self { stop, thread };
        let info = tokio::time::timeout(DEVICE_TIMEOUT, started)
            .await
            .context("打开音频设备超时")??;
        Ok((worker, info?))
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

fn device_error(stop: thread_channel::Sender<()>) -> impl FnMut(cpal::StreamError) + Send {
    move |error| {
        tracing::debug!(%error, "audio device stopped");
        let _ = stop.send(());
    }
}

/// Captures native device samples as 20 ms PCM packets.
pub struct AudioCapture {
    packets: mpsc::Receiver<AudioPacket>,
    _worker: AudioWorker,
}

impl AudioCapture {
    pub async fn microphone() -> Result<Self> {
        Self::start(false).await
    }

    #[cfg(windows)]
    pub(super) async fn loopback() -> Result<Self> {
        Self::start(true).await
    }

    async fn start(loopback: bool) -> Result<Self> {
        let (send, packets) = mpsc::channel(AUDIO_QUEUE_PACKETS);
        let (worker, ()) = AudioWorker::start(move |stop| {
            let host = cpal::default_host();
            let (device, config) = if loopback {
                // WASAPI enables LOOPBACK when building input from a render endpoint.
                let device = host
                    .default_output_device()
                    .context("没有可用的默认音频输出设备")?;
                let config = device.default_output_config()?;
                (device, config)
            } else {
                let device = host
                    .default_input_device()
                    .context("没有可用的默认麦克风")?;
                let config = device.default_input_config()?;
                (device, config)
            };
            Ok((capture_stream(&device, config, send, stop)?, ()))
        })
        .await?;
        Ok(Self {
            packets,
            _worker: worker,
        })
    }

    pub async fn recv(&mut self) -> Option<AudioPacket> {
        self.packets.recv().await
    }
}

fn capture_stream(
    device: &Device,
    supported: SupportedStreamConfig,
    send: mpsc::Sender<AudioPacket>,
    stop: thread_channel::Sender<()>,
) -> Result<Stream> {
    let config = supported.config();
    match supported.sample_format() {
        SampleFormat::F32 => capture::<f32>(device, config, send, stop),
        SampleFormat::F64 => capture::<f64>(device, config, send, stop),
        SampleFormat::I16 => capture::<i16>(device, config, send, stop),
        SampleFormat::U16 => capture::<u16>(device, config, send, stop),
        SampleFormat::I32 => capture::<i32>(device, config, send, stop),
        SampleFormat::U32 => capture::<u32>(device, config, send, stop),
        SampleFormat::I8 => capture::<i8>(device, config, send, stop),
        SampleFormat::U8 => capture::<u8>(device, config, send, stop),
        SampleFormat::I64 => capture::<i64>(device, config, send, stop),
        SampleFormat::U64 => capture::<u64>(device, config, send, stop),
        format => bail!("不支持的音频输入格式：{format}"),
    }
}

fn capture<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    send: mpsc::Sender<AudioPacket>,
    stop: thread_channel::Sender<()>,
) -> Result<Stream>
where
    f32: FromSample<T>,
{
    ensure!(
        config.channels != 0 && config.sample_rate.0 != 0,
        "无效的音频输入配置"
    );
    let mut resampler = StereoResampler::new(config.sample_rate.0, SAMPLE_RATE);
    let channels = usize::from(config.channels);
    let mut pcm = Vec::with_capacity(FRAME_BYTES);
    let mut seq = 0;
    Ok(device.build_input_stream(
        &config,
        move |samples: &[T], _| {
            for frame in samples.chunks_exact(channels) {
                resampler.push(
                    downmix(frame.iter().map(|sample| sample.to_sample::<f32>())),
                    |stereo| {
                        append_pcm(&mut pcm, stereo);
                        if pcm.len() == FRAME_BYTES {
                            if let Ok(permit) = send.try_reserve() {
                                permit.send(audio_packet(
                                    seq,
                                    std::mem::replace(&mut pcm, Vec::with_capacity(FRAME_BYTES)),
                                ));
                            } else {
                                pcm.clear();
                            }
                            seq += 1;
                        }
                    },
                );
            }
        },
        device_error(stop),
        None,
    )?)
}

type PlaybackQueue = Arc<Mutex<VecDeque<[f32; 2]>>>;

/// Plays network PCM through a bounded queue, dropping the oldest unplayed samples on overflow.
pub struct AudioPlayback {
    queue: PlaybackQueue,
    capacity: usize,
    resampler: StereoResampler,
    converted: Vec<[f32; 2]>,
    worker: AudioWorker,
}

impl AudioPlayback {
    pub async fn default_output(enabled: Arc<AtomicBool>) -> Result<Self> {
        Self::start(false, enabled).await
    }

    pub(super) async fn host_output() -> Result<Self> {
        Self::start(cfg!(windows), Arc::new(AtomicBool::new(true))).await
    }

    async fn start(prefer_virtual: bool, enabled: Arc<AtomicBool>) -> Result<Self> {
        let queue = PlaybackQueue::default();
        let callback_queue = queue.clone();
        let (worker, rate) = AudioWorker::start(move |stop| {
            let host = cpal::default_host();
            if prefer_virtual {
                if let Ok(devices) = host.output_devices() {
                    for device in devices {
                        let virtual_output = device.name().is_ok_and(|name| {
                            let name = name.to_lowercase();
                            name.contains("virtual") || name.contains("cable")
                        });
                        if virtual_output {
                            match playback_stream(
                                &device,
                                callback_queue.clone(),
                                enabled.clone(),
                                stop.clone(),
                            ) {
                                Ok(stream) => return Ok(stream),
                                Err(error) => {
                                    tracing::debug!(%error, "virtual audio output unavailable")
                                }
                            }
                        }
                    }
                }
            }
            let output = host
                .default_output_device()
                .context("没有可用的默认音频输出设备")?;
            playback_stream(&output, callback_queue, enabled, stop)
        })
        .await?;
        let capacity = (rate as usize / 50).max(1) * AUDIO_QUEUE_PACKETS;
        Ok(Self {
            queue,
            capacity,
            resampler: StereoResampler::new(SAMPLE_RATE, rate),
            converted: Vec::new(),
            worker,
        })
    }

    pub fn push(&mut self, pcm: &[u8]) -> Result<()> {
        ensure!(!self.worker.thread.is_finished(), "音频播放设备已关闭");
        let converted = &mut self.converted;
        converted.clear();
        for frame in pcm.as_chunks::<4>().0 {
            let left = i16::from_le_bytes([frame[0], frame[1]]) as f32 / 32768.0;
            let right = i16::from_le_bytes([frame[2], frame[3]]) as f32 / 32768.0;
            self.resampler
                .push([left, right], |stereo| converted.push(stereo));
        }
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        let incoming = &converted[converted.len().saturating_sub(self.capacity)..];
        let overflow = (queue.len() + incoming.len()).saturating_sub(self.capacity);
        queue.drain(..overflow);
        queue.extend(incoming.iter().copied());
        Ok(())
    }
}

fn playback_stream(
    device: &Device,
    queue: PlaybackQueue,
    enabled: Arc<AtomicBool>,
    stop: thread_channel::Sender<()>,
) -> Result<(Stream, u32)> {
    let supported = device.default_output_config()?;
    let config = supported.config();
    let rate = config.sample_rate.0;
    ensure!(config.channels != 0 && rate != 0, "无效的音频输出配置");
    let stream = match supported.sample_format() {
        SampleFormat::F32 => playback::<f32>(device, config, queue, enabled, stop),
        SampleFormat::F64 => playback::<f64>(device, config, queue, enabled, stop),
        SampleFormat::I16 => playback::<i16>(device, config, queue, enabled, stop),
        SampleFormat::U16 => playback::<u16>(device, config, queue, enabled, stop),
        SampleFormat::I32 => playback::<i32>(device, config, queue, enabled, stop),
        SampleFormat::U32 => playback::<u32>(device, config, queue, enabled, stop),
        SampleFormat::I8 => playback::<i8>(device, config, queue, enabled, stop),
        SampleFormat::U8 => playback::<u8>(device, config, queue, enabled, stop),
        SampleFormat::I64 => playback::<i64>(device, config, queue, enabled, stop),
        SampleFormat::U64 => playback::<u64>(device, config, queue, enabled, stop),
        format => bail!("不支持的音频输出格式：{format}"),
    }?;
    Ok((stream, rate))
}

fn playback<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    queue: PlaybackQueue,
    enabled: Arc<AtomicBool>,
    stop: thread_channel::Sender<()>,
) -> Result<Stream> {
    let channels = usize::from(config.channels);
    Ok(device.build_output_stream(
        &config,
        move |samples: &mut [T], _| {
            samples.fill(T::EQUILIBRIUM);
            let Ok(mut queue) = queue.try_lock() else {
                return;
            };
            if !enabled.load(Ordering::Relaxed) {
                queue.clear();
                return;
            }
            for frame in samples.chunks_exact_mut(channels) {
                let Some([left, right]) = queue.pop_front() else {
                    break;
                };
                if channels == 1 {
                    frame[0] = T::from_sample((left + right) * 0.5);
                } else {
                    frame[0] = T::from_sample(left);
                    frame[1] = T::from_sample(right);
                }
            }
        },
        device_error(stop),
        None,
    )?)
}
