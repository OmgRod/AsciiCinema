use anyhow::Result;
use crossterm::terminal;
use std::{
    fmt::Write as FmtWrite,
    io::{self, Write},
};

const ASCII_RAMP: &[u8] =
    b" .'`^\",:;Il!i><~+_-?][}{1)(|\\/tfjrxnuvczXYUJCLQ0OZmwqpdbkhao*#MW&8%B@$";

#[derive(Clone, Copy)]
pub struct RenderOptions {
    pub forced_w: Option<u16>,
    pub forced_h: Option<u16>,
    pub blocks: bool,
}

#[inline]
fn color_close(a: (u8, u8, u8), b: (u8, u8, u8)) -> bool {
    a.0.abs_diff(b.0) <= 3 && a.1.abs_diff(b.1) <= 3 && a.2.abs_diff(b.2) <= 3
}

pub fn render_frame(
    stdout: &mut io::Stdout,
    buf: &mut String,
    rgb: &[u8],
    src_w: u16,
    src_h: u16,
    opts: &RenderOptions,
) -> Result<()> {
    let (term_w, term_h) = terminal::size()?;
    render_frame_in_box(stdout, buf, rgb, src_w, src_h, 0, 0, term_w, term_h, true, opts)
}

/// Renders an RGB24 frame inside a specific terminal bounding rectangle `(box_x, box_y, box_w, box_h)`.
/// Centers the video inside the box and leaves surrounding TUI borders untouched.
#[allow(clippy::too_many_arguments)]
pub fn render_frame_in_box(
    stdout: &mut io::Stdout,
    buf: &mut String,
    rgb: &[u8],
    src_w: u16,
    src_h: u16,
    box_x: u16,
    box_y: u16,
    box_w: u16,
    box_h: u16,
    clear_below: bool,
    opts: &RenderOptions,
) -> Result<()> {
    if box_w == 0 || box_h == 0 || src_w == 0 || src_h == 0 {
        return Ok(());
    }

    let max_w = opts.forced_w.unwrap_or(box_w).min(box_w).max(1);
    let max_h = opts.forced_h.unwrap_or(box_h).min(box_h).max(1);

    let display_src_h = (src_h as f32 * 0.5).max(1.0);
    let scale_w = max_w as f32 / src_w as f32;
    let scale_h = max_h as f32 / display_src_h;
    let scale = scale_w.min(scale_h);

    let dst_w = ((src_w as f32 * scale).floor() as u16).max(1).min(max_w);
    let dst_h = ((display_src_h * scale).floor() as u16).max(1).min(max_h);

    // Center inside the viewport box
    let start_col = box_x + (box_w.saturating_sub(dst_w)) / 2;
    let start_row = box_y + (box_h.saturating_sub(dst_h)) / 2;

    buf.clear();

    // Clear empty rows above/below inside the box if centered
    for r in box_y..start_row {
        let _ = write!(
            buf,
            "\x1b[{};{}H\x1b[0m{:width$}",
            r + 1,
            box_x + 1,
            "",
            width = box_w as usize
        );
    }

    let mut last_fg: Option<(u8, u8, u8)> = None;
    let mut last_bg: Option<(u8, u8, u8)> = None;
    let left_pad = (start_col.saturating_sub(box_x)) as usize;
    let right_pad = (box_x + box_w).saturating_sub(start_col + dst_w) as usize;

    for y in 0..dst_h {
        let _ = write!(buf, "\x1b[{};{}H\x1b[0m", start_row + y + 1, box_x + 1);
        if left_pad > 0 {
            let _ = write!(buf, "{:width$}", "", width = left_pad);
        }

        if opts.blocks {
            render_half_block_row(
                buf,
                rgb,
                src_w,
                src_h,
                dst_w,
                dst_h,
                y,
                &mut last_fg,
                &mut last_bg,
            );
        } else {
            render_ascii_row(buf, rgb, src_w, src_h, dst_w, dst_h, y, &mut last_fg);
        }

        let _ = write!(buf, "\x1b[0m");
        if right_pad > 0 {
            let _ = write!(buf, "{:width$}", "", width = right_pad);
        }
        last_fg = None;
        last_bg = None;
    }

    for r in (start_row + dst_h)..(box_y + box_h) {
        let _ = write!(
            buf,
            "\x1b[{};{}H\x1b[0m{:width$}",
            r + 1,
            box_x + 1,
            "",
            width = box_w as usize
        );
    }

    if clear_below {
        let _ = write!(buf, "\x1b[J");
    }

    stdout.write_all(buf.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_half_block_row(
    buf: &mut String,
    rgb: &[u8],
    src_w: u16,
    src_h: u16,
    dst_w: u16,
    dst_h: u16,
    y: u16,
    last_fg: &mut Option<(u8, u8, u8)>,
    last_bg: &mut Option<(u8, u8, u8)>,
) {
    let sy_top = ((y as u32 * 2 * src_h as u32) / (dst_h as u32 * 2)) as usize;
    let sy_bot = (((y as u32 * 2 + 1) * src_h as u32) / (dst_h as u32 * 2))
        .min(src_h as u32 - 1) as usize;

    for x in 0..dst_w {
        let sx = ((x as u32 * src_w as u32) / dst_w as u32) as usize;
        let idx_top = (sy_top * src_w as usize + sx) * 3;
        let idx_bot = (sy_bot * src_w as usize + sx) * 3;

        let fg = (rgb[idx_top], rgb[idx_top + 1], rgb[idx_top + 2]);
        let bg = (rgb[idx_bot], rgb[idx_bot + 1], rgb[idx_bot + 2]);

        if !last_fg.is_some_and(|prev| color_close(prev, fg)) {
            let _ = write!(buf, "\x1b[38;2;{};{};{}m", fg.0, fg.1, fg.2);
            *last_fg = Some(fg);
        }
        if !last_bg.is_some_and(|prev| color_close(prev, bg)) {
            let _ = write!(buf, "\x1b[48;2;{};{};{}m", bg.0, bg.1, bg.2);
            *last_bg = Some(bg);
        }
        buf.push('▀');
    }
}

#[allow(clippy::too_many_arguments)]
fn render_ascii_row(
    buf: &mut String,
    rgb: &[u8],
    src_w: u16,
    src_h: u16,
    dst_w: u16,
    dst_h: u16,
    y: u16,
    last_fg: &mut Option<(u8, u8, u8)>,
) {
    let sy = ((y as u32 * src_h as u32) / dst_h as u32) as usize;
    for x in 0..dst_w {
        let sx = ((x as u32 * src_w as u32) / dst_w as u32) as usize;
        let idx = (sy * src_w as usize + sx) * 3;
        let (r, g, b) = (rgb[idx], rgb[idx + 1], rgb[idx + 2]);

        let luma = (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) as usize;
        let char_idx = (luma * (ASCII_RAMP.len() - 1)) / 255;
        let ch = ASCII_RAMP[char_idx] as char;

        if !last_fg.is_some_and(|prev| color_close(prev, (r, g, b))) {
            let _ = write!(buf, "\x1b[38;2;{};{};{}m", r, g, b);
            *last_fg = Some((r, g, b));
        }
        buf.push(ch);
    }
}