use anyhow::{bail, Result};
use std::{
    io::{self, Read, Write},
    path::Path,
};

pub const MAGIC: &[u8; 4] = b"ASCV";
pub const VERSION: u8 = 2;
pub const HEADER_SIZE: usize = 30;

#[derive(Clone, Debug)]
pub struct Header {
    pub is_image: bool,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
    pub fps_den: u16,
    pub sample_rate: u32,
    pub channels: u16,
    pub audio_compressed_len: u64,
}

impl Header {
    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<()> {
        w.write_all(MAGIC)?;
        w.write_all(&[VERSION])?;
        w.write_all(&[if self.is_image { 1 } else { 0 }])?;
        w.write_all(&self.width.to_le_bytes())?;
        w.write_all(&self.height.to_le_bytes())?;
        w.write_all(&self.fps_num.to_le_bytes())?;
        w.write_all(&self.fps_den.to_le_bytes())?;
        w.write_all(&self.sample_rate.to_le_bytes())?;
        w.write_all(&self.channels.to_le_bytes())?;
        w.write_all(&[0u8, 0u8])?;
        w.write_all(&self.audio_compressed_len.to_le_bytes())?;
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Self> {
        let mut buf = [0u8; HEADER_SIZE];
        r.read_exact(&mut buf)?;
        if &buf[0..4] != MAGIC {
            bail!("Invalid file format: missing ASCV header");
        }
        if buf[4] != VERSION {
            bail!(
                "Unsupported ASCV version: {} (expected {}). Re-encode the source file.",
                buf[4],
                VERSION
            );
        }

        let width = u16::from_le_bytes([buf[6], buf[7]]);
        let height = u16::from_le_bytes([buf[8], buf[9]]);
        let audio_compressed_len = u64::from_le_bytes([
            buf[22], buf[23], buf[24], buf[25], buf[26], buf[27], buf[28], buf[29],
        ]);

        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            bail!("Corrupt ASCV header dimensions: {}x{}", width, height);
        }
        if audio_compressed_len > 512 * 1024 * 1024 {
            bail!(
                "Corrupt or legacy ASCV file (audio block size {} bytes exceeds 512 MB). Please re-encode.",
                audio_compressed_len
            );
        }

        Ok(Self {
            is_image: buf[5] == 1,
            width,
            height,
            fps_num: u16::from_le_bytes([buf[10], buf[11]]),
            fps_den: u16::from_le_bytes([buf[12], buf[13]]),
            sample_rate: u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]),
            channels: u16::from_le_bytes([buf[18], buf[19]]),
            audio_compressed_len,
        })
    }

    pub fn raw_frame_bytes(&self) -> usize {
        (self.width as usize) * (self.height as usize) * 3
    }

    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den.max(1) as f64
    }
}

pub fn write_compressed_frame<W: Write>(
    w: &mut W,
    pts_ms: u32,
    raw_rgb: &[u8],
    level: i32,
) -> Result<usize> {
    let compressed = zstd::bulk::compress(raw_rgb, level)?;
    w.write_all(&pts_ms.to_le_bytes())?;
    w.write_all(&(compressed.len() as u32).to_le_bytes())?;
    w.write_all(&compressed)?;
    Ok(compressed.len() + 8)
}

/// Returns `Ok(Some(pts_ms))` if a frame was read, or `Ok(None)` on clean EOF.
pub fn read_compressed_frame<R: Read>(
    r: &mut R,
    comp_buf: &mut Vec<u8>,
    raw_out: &mut [u8],
) -> Result<Option<u32>> {
    let mut meta = [0u8; 8];
    match r.read_exact(&mut meta) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let pts_ms = u32::from_le_bytes([meta[0], meta[1], meta[2], meta[3]]);
    let comp_len = u32::from_le_bytes([meta[4], meta[5], meta[6], meta[7]]) as usize;
    if comp_len > 128 * 1024 * 1024 {
        bail!("Corrupt frame size ({} bytes)", comp_len);
    }
    comp_buf.resize(comp_len, 0);
    r.read_exact(comp_buf)?;
    zstd::bulk::decompress_to_buffer(comp_buf, raw_out)?;
    Ok(Some(pts_ms))
}

pub fn is_image_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tiff")
    )
}

pub fn is_video_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase())
            .as_deref(),
        Some("mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "wmv" | "flv" | "ts")
    )
}

pub fn is_ascv_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase())
            .as_deref(),
        Some("ascv")
    )
}