use crate::{
    audio::MasterClock,
    format::{is_image_ext, read_compressed_frame, Header},
    renderer::{render_frame, RenderOptions},
};
use anyhow::{Context, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    style::ResetColor,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
    time::Duration,
};

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, ResetColor, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

enum InputAction {
    Continue,
    Quit,
    Redraw,
}

pub fn play(
    input: &Path,
    forced_w: Option<u16>,
    forced_h: Option<u16>,
    loop_play: bool,
    blocks: bool,
    mute: bool,
) -> Result<()> {
    let opts = RenderOptions {
        forced_w,
        forced_h,
        blocks,
    };

    if is_image_ext(input) {
        return play_direct_image(input, &opts);
    }

    let mut stdout = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
    let _guard = TerminalGuard;

    let mut render_buf = String::with_capacity(256 * 1024);

    loop {
        let file = File::open(input).context("Failed to open input file")?;
        let mut reader = BufReader::new(file);
        let header = Header::read_from(&mut reader)?;

        let compressed_audio = if header.audio_compressed_len > 0 {
            let mut audio_buf = vec![0u8; header.audio_compressed_len as usize];
            reader.read_exact(&mut audio_buf)?;
            Some(audio_buf)
        } else {
            None
        };

        let mut clock = MasterClock::new(
            compressed_audio.as_deref(),
            header.sample_rate,
            header.channels,
            mute,
        )?;

        let mut comp_buf = Vec::new();
        let mut raw_frame = vec![0u8; header.raw_frame_bytes()];

        while let Some(pts_ms) = read_compressed_frame(&mut reader, &mut comp_buf, &mut raw_frame)? {
            if matches!(poll_playback_input(&mut clock)?, InputAction::Quit) {
                return Ok(());
            }

            if header.is_image {
                render_frame(
                    &mut stdout,
                    &mut render_buf,
                    &raw_frame,
                    header.width,
                    header.height,
                    &opts,
                )?;
                return wait_static_image(
                    &mut stdout,
                    &mut render_buf,
                    &raw_frame,
                    header.width,
                    header.height,
                    &opts,
                );
            }

            let target_ms = pts_ms as u64;
            let now_ms = clock.elapsed_ms();

            if now_ms > target_ms + 60 {
                continue;
            }

            if target_ms > now_ms {
                let wait_ms = target_ms - now_ms;
                if wait_ms > 2 {
                    std::thread::sleep(Duration::from_millis(wait_ms - 1));
                }
                while clock.elapsed_ms() < target_ms {
                    std::hint::spin_loop();
                }
            }

            render_frame(
                &mut stdout,
                &mut render_buf,
                &raw_frame,
                header.width,
                header.height,
                &opts,
            )?;
        }

        if !loop_play {
            break;
        }
    }

    Ok(())
}

fn play_direct_image(input: &Path, opts: &RenderOptions) -> Result<()> {
    let img = image::open(input).context("Failed to open image")?.to_rgb8();
    let (w, h) = img.dimensions();

    let mut stdout = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen, Hide, Clear(ClearType::All))?;
    let _guard = TerminalGuard;

    let mut render_buf = String::with_capacity(256 * 1024);
    let raw = img.into_raw();

    render_frame(&mut stdout, &mut render_buf, &raw, w as u16, h as u16, opts)?;
    wait_static_image(&mut stdout, &mut render_buf, &raw, w as u16, h as u16, opts)
}

fn wait_static_image(
    stdout: &mut io::Stdout,
    render_buf: &mut String,
    raw_frame: &[u8],
    src_w: u16,
    src_h: u16,
    opts: &RenderOptions,
) -> Result<()> {
    loop {
        match read_blocking_input()? {
            InputAction::Quit => return Ok(()),
            InputAction::Redraw => {
                render_frame(stdout, render_buf, raw_frame, src_w, src_h, opts)?;
            }
            InputAction::Continue => {}
        }
    }
}

fn is_quit_key(code: KeyCode, modifiers: KeyModifiers) -> bool {
    matches!(code, KeyCode::Char('q') | KeyCode::Esc)
        || (code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL))
}

fn poll_playback_input(clock: &mut MasterClock) -> Result<InputAction> {
    while event::poll(Duration::ZERO)? {
        if let Event::Key(key) = event::read()? {
            if is_quit_key(key.code, key.modifiers) {
                return Ok(InputAction::Quit);
            }
            if key.code == KeyCode::Char(' ') {
                clock.set_paused(true);
                loop {
                    if let Event::Key(k) = event::read()? {
                        if k.code == KeyCode::Char(' ') {
                            clock.set_paused(false);
                            break;
                        }
                        if is_quit_key(k.code, k.modifiers) {
                            return Ok(InputAction::Quit);
                        }
                    }
                }
            }
        }
    }
    Ok(InputAction::Continue)
}

fn read_blocking_input() -> Result<InputAction> {
    match event::read()? {
        Event::Key(k) if is_quit_key(k.code, k.modifiers) => Ok(InputAction::Quit),
        Event::Resize(_, _) => Ok(InputAction::Redraw),
        _ => Ok(InputAction::Continue),
    }
}