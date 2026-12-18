mod device;

pub use device::{AudioCapture, AudioPlayback};

use anyhow::{ensure, Result};
#[cfg(any(target_os = "linux", windows))]
use miryn_proto::write_frame;
use quinn::{RecvStream, SendStream};

use crate::protocol::AudioPacket;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u8 = 2;
const FRAME_BYTES: usize = SAMPLE_RATE as usize / 50 * CHANNELS as usize * 2;
/// Peak absolute PCM amplitude (~-63 dBFS) below which a 20 ms frame is considered silent.
const SILENCE_THRESHOLD_PCM: i32 = 24;
/// Number of 20 ms silent frames (200 ms) transmitted after audio ends so playback tails stay smooth.
const SILENCE_HANGOVER_FRAMES: u8 = 10;

/// Discontinuous Transmission (DTX) silence gate to avoid wasting 1.536 Mbps on idle raw PCM.
#[derive(Default)]
pub struct SilenceGate {
    hangover: u8,
}

impl SilenceGate {
    pub fn should_transmit(&mut self, pcm_i16_le: &[u8]) -> bool {
        let audible = pcm_i16_le.chunks_exact(2).any(|pair| {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            i32::from(sample).abs() >= SILENCE_THRESHOLD_PCM
        });
        if audible {
            self.hangover = SILENCE_HANGOVER_FRAMES;
            true
        } else if self.hangover > 0 {
            self.hangover -= 1;
            true
        } else {
            false
        }
    }

    pub fn reset(&mut self) {
        self.hangover = 0;
    }
}

fn audio_packet(seq: u64, pcm_i16_le: Vec<u8>) -> AudioPacket {
    AudioPacket {
        seq,
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        pcm_i16_le,
    }
}

/// Read one bounded, length-prefixed AudioPacket, reporting a clean stream FIN separately.
pub async fn read_audio_packet(recv: &mut RecvStream) -> Result<Option<AudioPacket>> {
    let mut header = [0; 4];
    if recv.read(&mut header[..1]).await?.is_none() {
        return Ok(None);
    }
    recv.read_exact(&mut header[1..]).await?;
    let len = u32::from_be_bytes(header) as usize;
    ensure!(len <= FRAME_BYTES + 64, "音频帧过大");
    let mut encoded = vec![0; len];
    recv.read_exact(&mut encoded).await?;
    let packet: AudioPacket = bincode::deserialize(&encoded)?;
    ensure!(
        packet.sample_rate == SAMPLE_RATE
            && packet.channels == CHANNELS
            && packet.pcm_i16_le.len() == FRAME_BYTES,
        "无效的远端 PCM 音频帧"
    );
    Ok(Some(packet))
}

/// Convert interleaved native samples to 48 kHz stereo signed little-endian PCM.
pub fn convert_to_48k_stereo_s16le(samples: &[f32], src_rate: u32, src_channels: usize) -> Vec<u8> {
    if src_rate == 0 || src_channels == 0 {
        return Vec::new();
    }
    let frames = samples.len() / src_channels;
    let output_frames = (frames as u64 * u64::from(SAMPLE_RATE) / u64::from(src_rate)) as usize;
    let mut pcm = Vec::with_capacity(output_frames * 4);
    let mut resampler = StereoResampler::new(src_rate, SAMPLE_RATE);
    let mut last = [0.0; 2];
    for frame in samples.chunks_exact(src_channels) {
        last = downmix(frame.iter().copied());
        resampler.push(last, |stereo| append_pcm(&mut pcm, stereo));
    }
    while pcm.len() < output_frames * 4 {
        append_pcm(&mut pcm, last);
    }
    pcm.truncate(output_frames * 4);
    pcm
}

fn downmix(mut frame: impl Iterator<Item = f32>) -> [f32; 2] {
    let left = frame.next().unwrap_or_default();
    let right = frame.next().unwrap_or(left);
    let (sum, weight) = frame.fold((0.0, 1.0), |(sum, weight), channel| {
        (sum + 0.5 * channel, weight + 0.5)
    });
    [(left + sum) / weight, (right + sum) / weight]
}

fn append_pcm(pcm: &mut Vec<u8>, stereo: [f32; 2]) {
    for sample in stereo {
        let value = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        pcm.extend_from_slice(&value.to_le_bytes());
    }
}

struct StereoResampler {
    source_rate: u64,
    output_rate: u64,
    until_next: u64,
    previous: Option<[f32; 2]>,
}

impl StereoResampler {
    fn new(source_rate: u32, output_rate: u32) -> Self {
        Self {
            source_rate: source_rate.into(),
            output_rate: output_rate.into(),
            until_next: 0,
            previous: None,
        }
    }

    fn push(&mut self, current: [f32; 2], mut emit: impl FnMut([f32; 2])) {
        if let Some(previous) = self.previous {
            while self.until_next <= self.output_rate {
                let f = self.until_next as f32 / self.output_rate as f32;
                emit(std::array::from_fn(|i| {
                    previous[i] + f * (current[i] - previous[i])
                }));
                self.until_next += self.source_rate;
            }
            self.until_next -= self.output_rate;
        } else {
            emit(current);
            self.until_next = self.source_rate;
        }
        self.previous = Some(current);
    }
}

pub(crate) async fn serve(mut send: SendStream, mock: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    if !mock {
        linux::stream(&mut send).await?;
    }
    #[cfg(windows)]
    if !mock {
        stream_loopback(&mut send).await?;
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = mock;
    send.finish()?;
    Ok(())
}

#[cfg(windows)]
async fn stream_loopback(send: &mut SendStream) -> Result<()> {
    tokio::select! {
        _ = send.stopped() => Ok(()),
        result = async {
            let mut capture = match AudioCapture::loopback().await {
                Ok(capture) => capture,
                Err(error) => {
                    tracing::debug!(%error, "WASAPI loopback unavailable");
                    return Ok(());
                }
            };
            let mut gate = SilenceGate::default();
            while let Some(packet) = capture.recv().await {
                if miryn_media::desktop_state::is_desktop_locked() {
                    gate.reset();
                    continue;
                }
                if !gate.should_transmit(&packet.pcm_i16_le) {
                    continue;
                }
                write_frame(send, &packet).await?;
            }
            Ok(())
        } => result,
    }
}

pub(crate) async fn receive_mic(mut recv: RecvStream, mock: bool) -> Result<()> {
    if mock {
        while read_audio_packet(&mut recv).await?.is_some() {}
        return Ok(());
    }
    let Some(mut packet) = read_audio_packet(&mut recv).await? else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    let mut linux_output = linux::MicOutput::new().await;
    let mut output = None;
    loop {
        #[cfg(windows)]
        let blocked = miryn_media::desktop_state::is_desktop_locked();
        #[cfg(not(windows))]
        let blocked = false;
        if !blocked {
            #[cfg(target_os = "linux")]
            let played = linux_output.write(&packet.pcm_i16_le).await;
            #[cfg(not(target_os = "linux"))]
            let played = false;
            if !played {
                let output = match &mut output {
                    Some(output) => output,
                    slot => slot.insert(AudioPlayback::host_output().await?),
                };
                output.push(&packet.pcm_i16_le)?;
            }
        }
        match read_audio_packet(&mut recv).await? {
            Some(next) => packet = next,
            None => return Ok(()),
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{collections::VecDeque, process::Stdio, time::Duration};

    use anyhow::{Context, Result};
    use quinn::SendStream;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        process::{Child, ChildStdout, Command},
        time::timeout,
    };

    use super::{audio_packet, write_frame, CHANNELS, FRAME_BYTES, SAMPLE_RATE};
    const SOURCE_TIMEOUT: Duration = Duration::from_secs(3);

    pub(super) async fn stream(send: &mut SendStream) -> Result<()> {
        let stopped = send.stopped();
        tokio::pin!(stopped);
        let recording = async {
            let monitor = default_monitor().await;
            let mut frame = [0; FRAME_BYTES];
            let mut seq = 0;
            let mut gate = super::SilenceGate::default();
            for tool in ["parec", "ffmpeg"] {
                let Ok((_child, mut stdout)) = launch(tool, &monitor) else {
                    continue;
                };
                let mut produced = false;
                while matches!(
                    timeout(SOURCE_TIMEOUT, stdout.read_exact(&mut frame)).await,
                    Ok(Ok(_))
                ) {
                    produced = true;
                    if gate.should_transmit(&frame) {
                        write_frame(send, &audio_packet(seq, frame.to_vec())).await?;
                        seq += 1;
                    }
                }
                if produced {
                    break;
                }
            }
            Ok(())
        };
        tokio::select! {
            result = recording => result,
            _ = &mut stopped => Ok(()),
        }
    }

    async fn default_monitor() -> String {
        let mut pactl = Command::new("pactl");
        pactl
            .arg("get-default-sink")
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Ok(Ok(output)) = timeout(SOURCE_TIMEOUT, pactl.output()).await {
            if output.status.success() {
                let sink = String::from_utf8_lossy(&output.stdout);
                if !sink.trim().is_empty() {
                    return format!("{}.monitor", sink.trim());
                }
            }
        }
        "@DEFAULT_MONITOR@".into()
    }

    fn launch(tool: &str, monitor: &str) -> Result<(Child, ChildStdout)> {
        let mut command = Command::new(tool);
        match tool {
            "parec" => command.args([
                "--raw",
                "--format=s16le",
                &format!("--device={monitor}"),
                &format!("--rate={SAMPLE_RATE}"),
                &format!("--channels={CHANNELS}"),
                "--latency-msec=20",
            ]),
            _ => command.args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "pulse",
                "-i",
                monitor,
                "-ar",
                &SAMPLE_RATE.to_string(),
                "-ac",
                &CHANNELS.to_string(),
                "-f",
                "s16le",
                "pipe:1",
            ]),
        };
        let mut child = command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .context("audio recorder stdout unavailable")?;
        Ok((child, stdout))
    }

    const SINK_PROBE_TIMEOUT: Duration = Duration::from_millis(700);
    const SINK_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

    pub(super) struct MicOutput {
        child: Option<Child>,
        candidates: VecDeque<(&'static str, Option<String>)>,
    }

    impl MicOutput {
        pub(super) async fn new() -> Self {
            let (pulse, pipewire) = tokio::join!(
                sink_query("pactl", &["list", "sinks"]),
                sink_query("pw-dump", &[]),
            );
            let mut candidates = VecDeque::new();
            if let Some(sink) = pulse.as_deref().and_then(pulse_null_sink) {
                candidates.push_back(("pacat", Some(sink.to_owned())));
            }
            if let Some(sink) = pipewire.as_deref().and_then(pipewire_null_sink) {
                candidates.push_back(("pw-cat", Some(sink)));
            }
            candidates.extend([("pacat", None), ("pw-cat", None)]);
            Self {
                child: None,
                candidates,
            }
        }

        pub(super) async fn write(&mut self, pcm: &[u8]) -> bool {
            loop {
                if let Some(child) = &mut self.child {
                    if let Some(stdin) = &mut child.stdin {
                        if matches!(
                            timeout(SINK_WRITE_TIMEOUT, stdin.write_all(pcm)).await,
                            Ok(Ok(()))
                        ) {
                            return true;
                        }
                    }
                    self.child = None;
                }
                let Some((tool, sink)) = self.candidates.pop_front() else {
                    return false;
                };
                if let Ok(mut child) = launch_player(tool, sink.as_deref()) {
                    // A missing server or invalid target may fail just after spawn.
                    if timeout(Duration::from_millis(75), child.wait())
                        .await
                        .is_err()
                    {
                        self.child = Some(child);
                    }
                }
            }
        }
    }

    async fn sink_query(tool: &str, args: &[&str]) -> Option<String> {
        let output = timeout(
            SINK_PROBE_TIMEOUT,
            Command::new(tool)
                .args(args)
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn pulse_null_sink(list: &str) -> Option<&str> {
        list.split("Sink #").find_map(|entry| {
            let name = entry
                .lines()
                .find_map(|line| line.trim().strip_prefix("Name: "))?;
            (entry.contains("module-null-sink") || entry.contains("support.null-audio-sink"))
                .then_some(name)
        })
    }

    fn pipewire_null_sink(list: &str) -> Option<String> {
        let list: Vec<serde_json::Value> = serde_json::from_str(list).ok()?;
        list.iter().find_map(|node| {
            let props = node.get("info")?.get("props")?;
            let property = |name| props.get(name).and_then(serde_json::Value::as_str);
            if property("media.class") == Some("Audio/Sink")
                && (property("factory.name") == Some("support.null-audio-sink")
                    || property("device.class") == Some("abstract"))
            {
                return property("node.name").map(str::to_owned);
            }
            None
        })
    }

    fn launch_player(tool: &str, sink: Option<&str>) -> std::io::Result<Child> {
        let mut command = Command::new(tool);
        if tool == "pacat" {
            command.args([
                "--playback",
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=20",
            ]);
            if let Some(sink) = sink {
                command.arg(format!("--device={sink}"));
            }
        } else {
            command.args([
                "--playback",
                "--format=s16",
                "--rate=48000",
                "--channels=2",
                "--latency=20ms",
            ]);
            if let Some(sink) = sink {
                command.arg(format!("--target={sink}"));
            }
            command.arg("-");
        }
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(pcm: Vec<u8>) -> Vec<i16> {
        pcm.as_chunks::<2>().0.iter()
            .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
            .collect()
    }

    #[test]
    fn converts_mono_with_linear_interpolation_and_duplicates_channels() {
        let pcm = convert_to_48k_stereo_s16le(&[0.0, 0.5], 24_000, 1);
        assert_eq!(decode(pcm), [0, 0, 8192, 8192, 16384, 16384, 16384, 16384]);
    }

    #[test]
    fn downmixes_and_downsamples_multichannel_pcm() {
        let pcm = convert_to_48k_stereo_s16le(
            &[
                0.5, -0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0, -0.5, 0.5, -0.5, -0.5, 0.0, 0.0, 0.0, 0.0,
            ],
            96_000,
            4,
        );
        assert_eq!(decode(pcm), [16384, 0, -16384, 0]);
    }

    #[test]
    fn converts_native_rate_clips_and_ignores_partial_samples() {
        let pcm = convert_to_48k_stereo_s16le(&[-1.5, 1.5, -0.25, 0.25, 1.0], 48_000, 2);
        assert_eq!(decode(pcm), [i16::MIN, i16::MAX, -8192, 8192]);
        assert!(convert_to_48k_stereo_s16le(&[0.0], 0, 1).is_empty());
        assert!(convert_to_48k_stereo_s16le(&[0.0], 48_000, 0).is_empty());
        assert_eq!(
            convert_to_48k_stereo_s16le(&vec![0.0; 882], 44_100, 1).len(),
            FRAME_BYTES
        );
    }

    #[test]
    fn silence_gate_suppresses_idle_pcm_with_hangover_tail() {
        let mut gate = SilenceGate::default();
        let silent = vec![0u8; FRAME_BYTES];
        let mut audible = vec![0u8; FRAME_BYTES];
        audible[100..102].copy_from_slice(&512i16.to_le_bytes());

        // Pure silence is immediately suppressed (0 bps idle).
        assert!(!gate.should_transmit(&silent));
        // Audible frame opens gate immediately.
        assert!(gate.should_transmit(&audible));
        // Exactly SILENCE_HANGOVER_FRAMES silent tail frames are transmitted.
        for _ in 0..SILENCE_HANGOVER_FRAMES {
            assert!(gate.should_transmit(&silent));
        }
        // Subsequent silent frames are suppressed again.
        assert!(!gate.should_transmit(&silent));
    }
}
