use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let dest_name = if cfg!(windows) {
        "embedded_ffmpeg.exe"
    } else {
        "embedded_ffmpeg"
    };
    let dest_path = out_dir.join(dest_name);

    // Already cached in OUT_DIR from a previous build
    if dest_path.exists() && fs::metadata(&dest_path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        return;
    }

    // Download static FFmpeg build for the current target OS/arch into OUT_DIR
    let download_url = ffmpeg_sidecar::download::ffmpeg_download_url()
        .expect("Unsupported target OS/architecture for static FFmpeg");
    let archive_path = ffmpeg_sidecar::download::download_ffmpeg_package(download_url, &out_dir)
        .expect("Failed to download static FFmpeg archive during build");
    ffmpeg_sidecar::download::unpack_ffmpeg(&archive_path, &out_dir)
        .expect("Failed to unpack static FFmpeg binary");

    let unpacked_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let unpacked_path = out_dir.join(unpacked_name);
    fs::rename(&unpacked_path, &dest_path)
        .or_else(|_| fs::copy(&unpacked_path, &dest_path).map(|_| ()))
        .expect("Failed to stage embedded FFmpeg binary");
}