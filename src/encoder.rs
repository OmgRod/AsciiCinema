use crate::{
    audio::extract_and_compress_audio,
    embedded_ffmpeg::get_ffmpeg_path,
    format::{is_image_ext, write_compressed_frame, Header, HEADER_SIZE},
};
use anyhow::{bail, Context, Result};
use image::imageops::FilterType;
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Clone, Debug)]
pub struct EncodeProgress {
    pub stage: String,
    pub percent: f64,
    pub frames_done: u64,
    pub width: u16,
    pub height: u16,
    pub fps: f64,
}

#[derive(Clone, Debug)]
pub struct EncodeSummary {
    pub duration_sec: f64,
    pub fps: f64,
    pub frames: u64,
    pub width: u16,
    pub height: u16,
    pub total_bytes: u64,
}

pub fn encode_cli(
    input: &Path,
    output: &Path,
    requested_w: Option<u16>,
    target_fps: Option<u16>,
    level: i32,
    no_audio: bool,
) -> Result<()> {
    let summary = encode_with_progress(
        input,
        output,
        requested_w,
        target_fps,
        level,
        no_audio,
        |prog| {
            print!(
                "\r{} ({:.2} fps @ {}x{}): {:.1}% ({} frames)...",
                prog.stage, prog.fps, prog.width, prog.height, prog.percent, prog.frames_done
            );
            let _ = io::stdout().flush();
        },
    )?;

    println!(
        "\nDone! {:.1}s @ {:.2} fps ({} frames at {}x{}) -> {} ({:.2} MB)",
        summary.duration_sec,
        summary.fps,
        summary.frames,
        summary.width,
        summary.height,
        output.display(),
        summary.total_bytes as f64 / 1_048_576.0
    );
    Ok(())
}

pub fn encode_with_progress<F>(
    input: &Path,
    output: &Path,
    requested_w: Option<u16>,
    target_fps: Option<u16>,
    level: i32,
    no_audio: bool,
    mut on_progress: F,
) -> Result<EncodeSummary>
where
    F: FnMut(EncodeProgress),
{
    let out_file = File::create(output).context("Failed to create output file")?;
    let mut writer = BufWriter::with_capacity(512 * 1024, out_file);

    if is_image_ext(input) {
        encode_image(input, &mut writer, requested_w, level, &mut on_progress)
    } else {
        encode_video(
            input,
            writer,
            requested_w,
            target_fps,
            level,
            no_audio,
            &mut on_progress,
        )
    }
}

fn calc_grid_dims(orig_w: u32, orig_h: u32, requested_w: Option<u16>) -> (u16, u16) {
    match requested_w {
        None | Some(0) => {
            let w = orig_w.min(8192) as u16;
            let raw_h = orig_h.min(8192) as u16;
            let h = (raw_h + (raw_h % 2)).max(2);
            (w.max(2), h)
        }
        Some(req) => {
            let w = req.min(orig_w as u16).max(2);
            let raw_h = ((orig_h as f64 / orig_w as f64) * w as f64)
                .round()
                .max(2.0) as u16;
            let h = raw_h + (raw_h % 2);
            (w, h)
        }
    }
}

fn encode_image<W: Write, F: FnMut(EncodeProgress)>(
    input: &Path,
    writer: &mut W,
    requested_w: Option<u16>,
    level: i32,
    on_progress: &mut F,
) -> Result<EncodeSummary> {
    let img = image::open(input).context("Failed to open image")?.to_rgb8();
    let (orig_w, orig_h) = img.dimensions();
    let (target_w, target_h) = calc_grid_dims(orig_w, orig_h, requested_w);

    on_progress(EncodeProgress {
        stage: "Encoding image".into(),
        percent: 50.0,
        frames_done: 0,
        width: target_w,
        height: target_h,
        fps: 1.0,
    });

    let resized = if target_w as u32 == orig_w && target_h as u32 == orig_h {
        img
    } else {
        image::imageops::resize(&img, target_w as u32, target_h as u32, FilterType::Lanczos3)
    };

    let header = Header {
        is_image: true,
        width: target_w,
        height: target_h,
        fps_num: 1,
        fps_den: 1,
        sample_rate: 0,
        channels: 0,
        audio_compressed_len: 0,
    };
    header.write_to(writer)?;

    let frame_bytes = write_compressed_frame(writer, 0, resized.as_raw(), level)?;
    writer.flush()?;

    on_progress(EncodeProgress {
        stage: "Complete".into(),
        percent: 100.0,
        frames_done: 1,
        width: target_w,
        height: target_h,
        fps: 1.0,
    });

    Ok(EncodeSummary {
        duration_sec: 0.0,
        fps: 1.0,
        frames: 1,
        width: target_w,
        height: target_h,
        total_bytes: (HEADER_SIZE + frame_bytes) as u64,
    })
}

struct ProbedVideoInfo {
    width: u32,
    height: u32,
    fps_num: u16,
    fps_den: u16,
    duration_sec: f64,
}

fn probe_video_with_ffmpeg(ffmpeg: &Path, input: &Path) -> Result<ProbedVideoInfo> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-i"])
        .arg(input)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let out = cmd.output().context("Failed to probe video with FFmpeg")?;
    let stderr = String::from_utf8_lossy(&out.stderr);

    let mut width = 0_u32;
    let mut height = 0_u32;
    let mut fps = 24.0_f64;
    let mut duration_sec = 0.0_f64;

    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Duration:") {
            // Duration: 00:02:01.45, start: ...
            if let Some(dur_part) = trimmed.strip_prefix("Duration:") {
                if let Some(ts) = dur_part.split(',').next() {
                    duration_sec = parse_ffmpeg_timestamp(ts.trim());
                }
            }
        } else if trimmed.contains("Video:") {
            for token in trimmed.split(',') {
                let t = token.trim();
                // Resolution token e.g. "3840x2160" or "3840x2160 [SAR 1:1 DAR 16:9]"
                if width == 0 {
                    if let Some(dim_word) = t.split_whitespace().next() {
                        if let Some((w_str, h_str)) = dim_word.split_once('x') {
                            if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                                if w >= 16 && h >= 16 {
                                    width = w;
                                    height = h;
                                }
                            }
                        }
                    }
                }
                // FPS token e.g. "23.98 fps" or "24 fps" or "60 fps"
                if let Some(fps_str) = t.strip_suffix(" fps") {
                    if let Ok(parsed) = fps_str.trim().parse::<f64>() {
                        if parsed > 0.0 {
                            fps = parsed;
                        }
                    }
                }
            }
        }
    }

    if width == 0 || height == 0 {
        bail!("Could not detect video stream dimensions in {}", input.display());
    }

    let (fps_num, fps_den) = if (fps - 23.976).abs() < 0.05 || (fps - 23.98).abs() < 0.05 {
        (24000, 1001)
    } else if (fps - 29.97).abs() < 0.05 {
        (30000, 1001)
    } else if (fps - 59.94).abs() < 0.05 {
        (60000, 1001)
    } else {
        (fps.round().max(1.0) as u16, 1)
    };

    Ok(ProbedVideoInfo {
        width,
        height,
        fps_num,
        fps_den,
        duration_sec,
    })
}

fn parse_ffmpeg_timestamp(ts: &str) -> f64 {
    let parts: Vec<&str> = ts.split(':').collect();
    if parts.len() != 3 {
        return 0.0;
    }
    let h = parts[0].parse::<f64>().unwrap_or(0.0);
    let m = parts[1].parse::<f64>().unwrap_or(0.0);
    let s = parts[2].parse::<f64>().unwrap_or(0.0);
    h * 3600.0 + m * 60.0 + s
}

fn encode_video<W: Write + Send + 'static, F: FnMut(EncodeProgress)>(
    input: &Path,
    mut writer: W,
    requested_w: Option<u16>,
    target_fps: Option<u16>,
    level: i32,
    no_audio: bool,
    on_progress: &mut F,
) -> Result<EncodeSummary> {
    let ffmpeg = get_ffmpeg_path()?;

    let audio_data = if no_audio {
        None
    } else {
        on_progress(EncodeProgress {
            stage: "Extracting audio".into(),
            percent: 2.0,
            frames_done: 0,
            width: 0,
            height: 0,
            fps: 0.0,
        });
        extract_and_compress_audio(input, level)?
    };

    let info = probe_video_with_ffmpeg(ffmpeg, input)?;
    let (target_w, target_h) = calc_grid_dims(info.width, info.height, requested_w);

    let (fps_num, fps_den, effective_fps) = match target_fps {
        None | Some(0) => (
            info.fps_num,
            info.fps_den,
            info.fps_num as f64 / info.fps_den.max(1) as f64,
        ),
        Some(fps) => (fps, 1, fps as f64),
    };

    let (sample_rate, channels, audio_compressed_len) = match &audio_data {
        Some(a) => (a.sample_rate, a.channels, a.compressed_pcm.len() as u64),
        None => (0, 0, 0),
    };

    let header = Header {
        is_image: false,
        width: target_w,
        height: target_h,
        fps_num,
        fps_den,
        sample_rate,
        channels,
        audio_compressed_len,
    };
    header.write_to(&mut writer)?;

    if let Some(a) = audio_data {
        writer.write_all(&a.compressed_pcm)?;
    }

    let (tx, rx) = mpsc::sync_channel::<(u32, Vec<u8>)>(24);
    let writer_handle = thread::spawn(move || -> Result<(u64, usize)> {
        let mut count = 0_u64;
        let mut total_bytes = 0_usize;
        while let Ok((pts_ms, raw_rgb)) = rx.recv() {
            total_bytes += write_compressed_frame(&mut writer, pts_ms, &raw_rgb, level)?;
            count += 1;
        }
        writer.flush()?;
        Ok((count, total_bytes))
    });

    // Build FFmpeg filter chain (scale if requested, resample FPS if requested)
    let mut vf_parts = Vec::new();
    if target_w as u32 != info.width || target_h as u32 != info.height {
        vf_parts.push(format!("scale={}:{}:flags=lanczos", target_w, target_h));
    }
    if let Some(fps) = target_fps.filter(|&f| f > 0) {
        vf_parts.push(format!("fps={}", fps));
    }

    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-i"]).arg(input);
    if !vf_parts.is_empty() {
        cmd.args(["-vf", &vf_parts.join(",")]);
    }
    cmd.args([
        "-pix_fmt",
        "rgb24",
        "-f",
        "rawvideo",
        "pipe:1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let mut child = cmd
        .spawn()
        .context("Failed to spawn embedded FFmpeg decoder")?;
    let stdout = child.stdout.take().context("Failed to capture FFmpeg stdout")?;
    let mut stderr_pipe = child.stderr.take();
    let mut reader = BufReader::with_capacity(2 * 1024 * 1024, stdout);

    let frame_bytes = (target_w as usize) * (target_h as usize) * 3;
    let est_total_frames = (info.duration_sec * effective_fps).round().max(1.0);
    let mut frame_idx = 0_u64;
    let mut last_pts_ms = 0_u32;

    loop {
        let mut frame_buf = vec![0u8; frame_bytes];
        match reader.read_exact(&mut frame_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }

        let pts_ms = ((frame_idx as f64 * 1000.0) / effective_fps).round() as u32;
        last_pts_ms = pts_ms;

        if tx.send((pts_ms, frame_buf)).is_err() {
            break;
        }
        frame_idx += 1;

        if frame_idx % 15 == 0 {
            let pct = ((frame_idx as f64 / est_total_frames) * 100.0).clamp(0.0, 99.9);
            on_progress(EncodeProgress {
                stage: "Encoding video".into(),
                percent: pct,
                frames_done: frame_idx,
                width: target_w,
                height: target_h,
                fps: effective_fps,
            });
        }
    }

    let status = child.wait()?;
    if frame_idx == 0 {
        let mut err_msg = String::new();
        if let Some(ref mut err_reader) = stderr_pipe {
            let _ = err_reader.read_to_string(&mut err_msg);
        }
        bail!(
            "FFmpeg produced 0 video frames (exit {}): {}",
            status,
            err_msg.trim()
        );
    }

    on_progress(EncodeProgress {
        stage: "Finalizing".into(),
        percent: 100.0,
        frames_done: frame_idx,
        width: target_w,
        height: target_h,
        fps: effective_fps,
    });

    drop(tx);
    let (encoded_frames, video_bytes) = writer_handle
        .join()
        .map_err(|_| anyhow::anyhow!("Compression worker thread panicked"))??;

    let total_bytes = HEADER_SIZE as u64 + audio_compressed_len + video_bytes as u64;
    Ok(EncodeSummary {
        duration_sec: last_pts_ms as f64 / 1000.0,
        fps: effective_fps,
        frames: encoded_frames,
        width: target_w,
        height: target_h,
        total_bytes,
    })
}