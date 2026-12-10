mod audio;
mod embedded_ffmpeg;
mod encoder;
mod format;
mod player;
mod renderer;
mod tui;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "ascii_cinema",
    about = "Self-Contained 24-bit RGB ASCII Video & Audio Studio (TUI + CLI)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the interactive Terminal UI (default when no subcommand is given)
    Tui {
        /// Optional file or directory to open directly in the TUI
        path: Option<PathBuf>,
    },
    /// Convert a video (.mp4/.mov/.m4v) or image into a compact .ascv file
    Encode {
        /// Input video (.mp4, .mov, .m4v) or image (.png, .jpg, .webp, .gif)
        input: PathBuf,
        /// Output .ascv file path
        output: PathBuf,
        /// Optional target character width (omit to preserve exact native video/image width)
        #[arg(short, long)]
        width: Option<u16>,
        /// Optional target FPS for videos (omit to preserve exact native framerate)
        #[arg(short, long)]
        fps: Option<u16>,
        /// Zstd compression level (1-22; 3 is fast, 6 is balanced, 15 is ultra-tight)
        #[arg(short, long, default_value_t = 4)]
        compression: i32,
        /// Strip audio track when encoding video
        #[arg(long)]
        no_audio: bool,
    },
    /// Play an .ascv file (or view a standard image directly) in full-screen terminal mode
    Play {
        /// Input .ascv file (or direct png/jpg/webp image)
        input: PathBuf,
        /// Force specific playback width (defaults to fitting terminal)
        #[arg(short, long)]
        width: Option<u16>,
        /// Force specific playback height (defaults to fitting terminal)
        #[arg(short, long)]
        height: Option<u16>,
        /// Loop playback continuously
        #[arg(short, long)]
        loop_play: bool,
        /// Use solid half-blocks (▀) instead of ASCII characters for 2x vertical resolution
        #[arg(short, long)]
        blocks: bool,
        /// Mute audio during playback
        #[arg(short, long)]
        mute: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => tui::run_tui(None),
        Some(Commands::Tui { path }) => tui::run_tui(path),
        Some(Commands::Encode {
            input,
            output,
            width,
            fps,
            compression,
            no_audio,
        }) => encoder::encode_cli(&input, &output, width, fps, compression, no_audio),
        Some(Commands::Play {
            input,
            width,
            height,
            loop_play,
            blocks,
            mute,
        }) => player::play(&input, width, height, loop_play, blocks, mute),
    }
}