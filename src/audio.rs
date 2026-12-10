use crate::embedded_ffmpeg::get_ffmpeg_path;
use anyhow::{Context, Result};
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub struct ExtractedAudio {
    pub sample_rate: u32,
    pub channels: u16,
    pub compressed_pcm: Vec<u8>,
}

pub fn extract_and_compress_audio(input: &Path, zstd_level: i32) -> Result<Option<ExtractedAudio>> {
    let ffmpeg = get_ffmpeg_path()?;
    let sample_rate = 24000_u32;
    let channels = 2_u16;

    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-v",
        "error",
        "-i",
    ])
    .arg(input)
    .args([
        "-vn",
        "-acodec",
        "pcm_s16le",
        "-ar",
        "24000",
        "-ac",
        "2",
        "-f",
        "s16le",
        "pipe:1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    let output = cmd
        .output()
        .context("Failed to execute embedded FFmpeg for audio extraction")?;

    if !output.status.success() || output.stdout.is_empty() {
        return Ok(None);
    }

    let compressed_pcm = zstd::bulk::compress(&output.stdout, zstd_level)?;
    Ok(Some(ExtractedAudio {
        sample_rate,
        channels,
        compressed_pcm,
    }))
}

struct ClockedPcmSource {
    samples: Arc<Vec<i16>>,
    pos: usize,
    sample_rate: u32,
    channels: u16,
    played_samples: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
}

impl Iterator for ClockedPcmSource {
    type Item = i16;

    fn next(&mut self) -> Option<Self::Item> {
        if self.paused.load(Ordering::Relaxed) {
            return Some(0);
        }
        if self.pos >= self.samples.len() {
            return None;
        }
        let sample = self.samples[self.pos];
        self.pos += 1;
        self.played_samples.fetch_add(1, Ordering::Relaxed);
        Some(sample)
    }
}

impl Source for ClockedPcmSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        let total_frames = self.samples.len() as u64 / self.channels.max(1) as u64;
        Some(Duration::from_secs_f64(
            total_frames as f64 / self.sample_rate.max(1) as f64,
        ))
    }
}

pub struct MasterClock {
    _stream: Option<OutputStream>,
    _handle: Option<OutputStreamHandle>,
    sink: Option<Sink>,
    played_samples: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    sample_rate: u32,
    channels: u16,
    wall_start: Instant,
    paused_accum: Duration,
    pause_started: Option<Instant>,
    pub has_audio: bool,
    muted: bool,
}

impl MasterClock {
    pub fn new(
        compressed_audio: Option<&[u8]>,
        sample_rate: u32,
        channels: u16,
        mute: bool,
    ) -> Result<Self> {
        let played_samples = Arc::new(AtomicU64::new(0));
        let paused = Arc::new(AtomicBool::new(false));

        if let Some(comp) = compressed_audio {
            if !comp.is_empty() && sample_rate > 0 && channels > 0 {
                let raw_bytes = zstd::stream::decode_all(comp)
                    .context("Failed to decompress embedded audio stream")?;
                let mut samples = Vec::with_capacity(raw_bytes.len() / 2);
                for chunk in raw_bytes.chunks_exact(2) {
                    samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                }

                if let Ok((stream, handle)) = OutputStream::try_default() {
                    if let Ok(sink) = Sink::try_new(&handle) {
                        if mute {
                            sink.set_volume(0.0);
                        }
                        let source = ClockedPcmSource {
                            samples: Arc::new(samples),
                            pos: 0,
                            sample_rate,
                            channels,
                            played_samples: Arc::clone(&played_samples),
                            paused: Arc::clone(&paused),
                        };
                        sink.append(source);
                        sink.play();

                        return Ok(Self {
                            _stream: Some(stream),
                            _handle: Some(handle),
                            sink: Some(sink),
                            played_samples,
                            paused,
                            sample_rate,
                            channels,
                            wall_start: Instant::now(),
                            paused_accum: Duration::ZERO,
                            pause_started: None,
                            has_audio: true,
                            muted: mute,
                        });
                    }
                }
            }
        }

        Ok(Self {
            _stream: None,
            _handle: None,
            sink: None,
            played_samples,
            paused,
            sample_rate: 1,
            channels: 1,
            wall_start: Instant::now(),
            paused_accum: Duration::ZERO,
            pause_started: None,
            has_audio: false,
            muted: mute,
        })
    }

    pub fn elapsed_ms(&self) -> u64 {
        if self.has_audio {
            let total_samples = self.played_samples.load(Ordering::Relaxed);
            let frames = total_samples / self.channels.max(1) as u64;
            (frames * 1000) / self.sample_rate.max(1) as u64
        } else {
            let active_pause = self
                .pause_started
                .map(|t| t.elapsed())
                .unwrap_or(Duration::ZERO);
            self.wall_start
                .elapsed()
                .saturating_sub(self.paused_accum + active_pause)
                .as_millis() as u64
        }
    }

    pub fn set_paused(&mut self, pause: bool) {
        self.paused.store(pause, Ordering::Relaxed);
        if let Some(sink) = &self.sink {
            if pause {
                sink.pause();
            } else {
                sink.play();
            }
        }
        if pause && self.pause_started.is_none() {
            self.pause_started = Some(Instant::now());
        } else if !pause {
            if let Some(started) = self.pause_started.take() {
                self.paused_accum += started.elapsed();
            }
        }
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(sink) = &self.sink {
            sink.set_volume(if self.muted { 0.0 } else { 1.0 });
        }
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }
}