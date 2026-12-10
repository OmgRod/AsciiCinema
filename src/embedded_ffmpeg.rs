use anyhow::{Context, Result};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::OnceLock,
};

#[cfg(windows)]
static FFMPEG_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/embedded_ffmpeg.exe"));

#[cfg(not(windows))]
static FFMPEG_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/embedded_ffmpeg"));

static FFMPEG_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn get_ffmpeg_path() -> Result<&'static PathBuf> {
    if let Some(p) = FFMPEG_PATH.get() {
        return Ok(p);
    }

    let bin_name = if cfg!(windows) {
        format!("ascii_cinema_ffmpeg_{}.exe", env!("CARGO_PKG_VERSION"))
    } else {
        format!("ascii_cinema_ffmpeg_{}", env!("CARGO_PKG_VERSION"))
    };

    let target_path = std::env::temp_dir().join(bin_name);
    let needs_write = match fs::metadata(&target_path) {
        Ok(meta) => meta.len() != FFMPEG_BYTES.len() as u64,
        Err(_) => true,
    };

    if needs_write {
        let tmp_write = target_path.with_extension("tmp");
        let mut f = fs::File::create(&tmp_write)
            .context("Failed to create temporary FFmpeg binary")?;
        f.write_all(FFMPEG_BYTES)?;
        f.flush()?;
        drop(f);
        let _ = fs::rename(&tmp_write, &target_path);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&target_path)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&target_path, perms)?;
        }
    }

    let _ = FFMPEG_PATH.set(target_path);
    Ok(FFMPEG_PATH.get().unwrap())
}