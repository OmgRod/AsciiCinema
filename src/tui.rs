use crate::{
    audio::MasterClock,
    encoder::{encode_with_progress, EncodeProgress, EncodeSummary},
    format::{is_ascv_ext, is_image_ext, is_video_ext, read_compressed_frame, Header},
    renderer::{render_frame_in_box, RenderOptions},
};
use anyhow::{Context, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    style::ResetColor,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
    Terminal,
};
use std::{
    env,
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

struct TuiGuard;
impl Drop for TuiGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, ResetColor, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

#[derive(Clone)]
struct DirEntryItem {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size_bytes: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum EncodeField {
    Width,
    Fps,
    Compression,
    IncludeAudio,
    StartButton,
}

impl EncodeField {
    fn next(self) -> Self {
        match self {
            Self::Width => Self::Fps,
            Self::Fps => Self::Compression,
            Self::Compression => Self::IncludeAudio,
            Self::IncludeAudio => Self::StartButton,
            Self::StartButton => Self::Width,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Width => Self::StartButton,
            Self::Fps => Self::Width,
            Self::Compression => Self::Fps,
            Self::IncludeAudio => Self::Compression,
            Self::StartButton => Self::IncludeAudio,
        }
    }
}

struct EncodeDialog {
    source_path: PathBuf,
    output_path: PathBuf,
    width_input: String,
    fps_input: String,
    compression: i32,
    include_audio: bool,
    focused: EncodeField,
}

enum EncodeJobMsg {
    Progress(EncodeProgress),
    Finished(Result<EncodeSummary, String>),
}

struct ActiveEncodeJob {
    output_path: PathBuf,
    latest: EncodeProgress,
    rx: Receiver<EncodeJobMsg>,
}

struct PlaybackSession {
    title: String,
    path: PathBuf,
    header: Header,
    reader: Option<BufReader<File>>,
    clock: MasterClock,
    comp_buf: Vec<u8>,
    raw_frame: Vec<u8>,
    next_raw_frame: Vec<u8>,
    current_pts_ms: u32,
    next_pts_ms: Option<u32>,
    paused: bool,
    loop_play: bool,
    blocks: bool,
    forced_w: Option<u16>,
    finished: bool,
}

impl PlaybackSession {
    fn open(path: &Path, blocks: bool, loop_play: bool) -> Result<Self> {
        let title = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Media")
            .to_string();

        if is_image_ext(path) {
            let img = image::open(path).context("Failed to open image")?.to_rgb8();
            let (w, h) = img.dimensions();
            let header = Header {
                is_image: true,
                width: w as u16,
                height: h as u16,
                fps_num: 1,
                fps_den: 1,
                sample_rate: 0,
                channels: 0,
                audio_compressed_len: 0,
            };
            let clock = MasterClock::new(None, 0, 0, true)?;
            return Ok(Self {
                title,
                path: path.to_path_buf(),
                header,
                reader: None,
                clock,
                comp_buf: Vec::new(),
                raw_frame: img.into_raw(),
                next_raw_frame: Vec::new(),
                current_pts_ms: 0,
                next_pts_ms: None,
                paused: false,
                loop_play,
                blocks,
                forced_w: None,
                finished: false,
            });
        }

        let file = File::open(path).context("Failed to open .ascv file")?;
        let mut reader = BufReader::new(file);
        let header = Header::read_from(&mut reader)?;

        let compressed_audio = if header.audio_compressed_len > 0 {
            let mut audio_buf = vec![0u8; header.audio_compressed_len as usize];
            reader.read_exact(&mut audio_buf)?;
            Some(audio_buf)
        } else {
            None
        };

        let clock = MasterClock::new(
            compressed_audio.as_deref(),
            header.sample_rate,
            header.channels,
            false,
        )?;

        let mut raw_frame = vec![0u8; header.raw_frame_bytes()];
        let mut next_raw_frame = vec![0u8; header.raw_frame_bytes()];
        let mut comp_buf = Vec::new();
        let first_pts = read_compressed_frame(&mut reader, &mut comp_buf, &mut raw_frame)?
            .context("ASCV file contains 0 video frames — please re-encode")?;
        let next_pts = if header.is_image {
            None
        } else {
            read_compressed_frame(&mut reader, &mut comp_buf, &mut next_raw_frame)?
        };

        Ok(Self {
            title,
            path: path.to_path_buf(),
            header,
            reader: Some(reader),
            clock,
            comp_buf,
            raw_frame,
            next_raw_frame,
            current_pts_ms: first_pts,
            next_pts_ms: next_pts,
            paused: false,
            loop_play,
            blocks,
            forced_w: None,
            finished: false,
        })
    }

    fn restart(&mut self) -> Result<()> {
        let was_muted = self.clock.is_muted();
        let blocks = self.blocks;
        let loop_play = self.loop_play;
        let forced_w = self.forced_w;
        *self = Self::open(&self.path, blocks, loop_play)?;
        self.forced_w = forced_w;
        if was_muted {
            self.clock.toggle_mute();
        }
        Ok(())
    }
}

enum Screen {
    Browser,
    Encoding(ActiveEncodeJob),
    Playing(PlaybackSession),
}

struct App {
    current_dir: PathBuf,
    entries: Vec<DirEntryItem>,
    list_state: ListState,
    show_all_files: bool,
    selected_header: Option<Header>,
    status_banner: String,
    screen: Screen,
    encode_modal: Option<EncodeDialog>,
    default_blocks: bool,
}

impl App {
    fn new(start_path: Option<PathBuf>) -> Result<Self> {
        let initial_dir = match start_path {
            Some(ref p) if p.is_dir() => p.clone(),
            Some(ref p) if p.is_file() => p
                .parent()
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            _ => env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };

        let mut app = Self {
            current_dir: initial_dir,
            entries: Vec::new(),
            list_state: ListState::default(),
            show_all_files: false,
            selected_header: None,
            status_banner: "Ready • Select a video (.mp4/.mov) to encode or .ascv/image to play"
                .into(),
            screen: Screen::Browser,
            encode_modal: None,
            default_blocks: true,
        };
        app.refresh_dir()?;
        Ok(app)
    }

    fn refresh_dir(&mut self) -> Result<()> {
        let mut items = Vec::new();
        if let Some(parent) = self.current_dir.parent() {
            items.push(DirEntryItem {
                name: ".. (Parent Directory)".into(),
                path: parent.to_path_buf(),
                is_dir: true,
                size_bytes: 0,
            });
        }

        let mut dirs = Vec::new();
        let mut files = Vec::new();

        if let Ok(read_dir) = fs::read_dir(&self.current_dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let meta = entry.metadata().ok();
                let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);

                if is_dir {
                    dirs.push(DirEntryItem {
                        name,
                        path,
                        is_dir: true,
                        size_bytes: 0,
                    });
                } else if self.show_all_files
                    || is_ascv_ext(&path)
                    || is_video_ext(&path)
                    || is_image_ext(&path)
                {
                    files.push(DirEntryItem {
                        name,
                        path,
                        is_dir: false,
                        size_bytes,
                    });
                }
            }
        }

        dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        items.extend(dirs);
        items.extend(files);

        self.entries = items;
        if self.entries.is_empty() {
            self.list_state.select(None);
        } else {
            self.list_state.select(Some(0));
        }
        self.inspect_selected();
        Ok(())
    }

    fn selected_entry(&self) -> Option<&DirEntryItem> {
        self.list_state.selected().and_then(|i| self.entries.get(i))
    }

    fn inspect_selected(&mut self) {
        self.selected_header = None;
        if let Some(item) = self.selected_entry() {
            if !item.is_dir && is_ascv_ext(&item.path) {
                if let Ok(file) = File::open(&item.path) {
                    let mut reader = BufReader::new(file);
                    if let Ok(hdr) = Header::read_from(&mut reader) {
                        self.selected_header = Some(hdr);
                    }
                }
            }
        }
    }

    fn open_encode_modal_for_selected(&mut self) {
        if let Some(item) = self.selected_entry() {
            if item.is_dir {
                return;
            }
            if !is_video_ext(&item.path) && !is_image_ext(&item.path) {
                self.status_banner =
                    "Select an .mp4, .mov, .m4v, or image file to encode into .ascv".into();
                return;
            }
            let mut out = item.path.clone();
            out.set_extension("ascv");
            self.encode_modal = Some(EncodeDialog {
                source_path: item.path.clone(),
                output_path: out,
                width_input: String::new(),
                fps_input: String::new(),
                compression: 4,
                include_audio: true,
                focused: EncodeField::Width,
            });
        }
    }

    fn start_encode_job(&mut self) {
        let Some(dlg) = self.encode_modal.take() else {
            return;
        };

        let requested_w = dlg.width_input.trim().parse::<u16>().ok().filter(|&w| w > 0);
        let target_fps = dlg.fps_input.trim().parse::<u16>().ok().filter(|&f| f > 0);
        let level = dlg.compression;
        let no_audio = !dlg.include_audio;
        let input = dlg.source_path;
        let output = dlg.output_path.clone();
        let output_for_state = output.clone();

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let tx_prog = tx.clone();
            let res = encode_with_progress(
                &input,
                &output,
                requested_w,
                target_fps,
                level,
                no_audio,
                move |p| {
                    let _ = tx_prog.send(EncodeJobMsg::Progress(p));
                },
            );
            let msg = match res {
                Ok(summary) => EncodeJobMsg::Finished(Ok(summary)),
                Err(e) => EncodeJobMsg::Finished(Err(format!("{:#}", e))),
            };
            let _ = tx.send(msg);
        });

        self.screen = Screen::Encoding(ActiveEncodeJob {
            output_path: output_for_state,
            latest: EncodeProgress {
                stage: "Initializing encoder...".into(),
                percent: 0.0,
                frames_done: 0,
                width: 0,
                height: 0,
                fps: 0.0,
            },
            rx,
        });
    }
}

pub fn run_tui(start_path: Option<PathBuf>) -> Result<()> {
    let mut stdout = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen, Hide)?;
    let _guard = TuiGuard;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = App::new(start_path)?;
    let mut render_buf = String::with_capacity(256 * 1024);
    let mut viewport_rect = Rect::default();

    loop {
        // 1. Poll background encode progress if active
        if let Screen::Encoding(ref mut job) = app.screen {
            let mut finished_result: Option<Result<EncodeSummary, String>> = None;
            while let Ok(msg) = job.rx.try_recv() {
                match msg {
                    EncodeJobMsg::Progress(p) => job.latest = p,
                    EncodeJobMsg::Finished(res) => finished_result = Some(res),
                }
            }
            if let Some(res) = finished_result {
                let out_path = job.output_path.clone();
                app.screen = Screen::Browser;
                let _ = app.refresh_dir();
                match res {
                    Ok(summary) => {
                        app.status_banner = format!(
                            "Encoded {}x{} @ {:.2} fps ({:.2} MB) -> {}",
                            summary.width,
                            summary.height,
                            summary.fps,
                            summary.total_bytes as f64 / 1_048_576.0,
                            out_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("output.ascv")
                        );
                    }
                    Err(err) => {
                        app.status_banner = format!("Encode failed: {}", err);
                    }
                }
            }
        }

        // 2. Draw Ratatui chrome
        terminal.draw(|f| {
            let size = f.area();
            match &mut app.screen {
                Screen::Browser => draw_browser_ui(f, size, &mut app),
                Screen::Encoding(job) => draw_encoding_ui(f, size, job),
                Screen::Playing(session) => {
                    viewport_rect = draw_player_ui(f, size, session);
                }
            }
        })?;

        // 3. If playing, advance to the next frame only when MasterClock reaches next_pts_ms
        if let Screen::Playing(ref mut session) = app.screen {
            if !session.header.is_image && !session.paused && !session.finished {
                let now_ms = session.clock.elapsed_ms();

                while let Some(next_pts) = session.next_pts_ms {
                    if now_ms < next_pts as u64 {
                        break;
                    }
                    std::mem::swap(&mut session.raw_frame, &mut session.next_raw_frame);
                    session.current_pts_ms = next_pts;

                    if let Some(ref mut reader) = session.reader {
                        match read_compressed_frame(
                            reader,
                            &mut session.comp_buf,
                            &mut session.next_raw_frame,
                        ) {
                            Ok(pts) => session.next_pts_ms = pts,
                            Err(_) => session.next_pts_ms = None,
                        }
                    } else {
                        session.next_pts_ms = None;
                    }
                }

                if session.next_pts_ms.is_none()
                    && now_ms
                        >= session.current_pts_ms as u64
                            + (1000.0 / session.header.fps().max(1.0)) as u64
                {
                    if session.loop_play {
                        let _ = session.restart();
                    } else {
                        session.finished = true;
                    }
                }
            }

            let opts = RenderOptions {
                forced_w: session.forced_w,
                forced_h: None,
                blocks: session.blocks,
            };
            let _ = render_frame_in_box(
                &mut stdout,
                &mut render_buf,
                &session.raw_frame,
                session.header.width,
                session.header.height,
                viewport_rect.x,
                viewport_rect.y,
                viewport_rect.width,
                viewport_rect.height,
                false,
                &opts,
            );
        }

        // 4. Handle keyboard/resize input
        let poll_timeout = match app.screen {
            Screen::Playing(_) => Duration::from_millis(8),
            Screen::Encoding(_) => Duration::from_millis(40),
            Screen::Browser => Duration::from_millis(100),
        };

        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Resize(_, _) => {
                    terminal.clear()?;
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        return Ok(());
                    }

                    if let Some(ref mut dlg) = app.encode_modal {
                        match key.code {
                            KeyCode::Esc => {
                                app.encode_modal = None;
                            }
                            KeyCode::Tab | KeyCode::Down => {
                                dlg.focused = dlg.focused.next();
                            }
                            KeyCode::BackTab | KeyCode::Up => {
                                dlg.focused = dlg.focused.prev();
                            }
                            KeyCode::Backspace => match dlg.focused {
                                EncodeField::Width => {
                                    dlg.width_input.pop();
                                }
                                EncodeField::Fps => {
                                    dlg.fps_input.pop();
                                }
                                _ => {}
                            },
                            KeyCode::Char(c) if c.is_ascii_digit() => match dlg.focused {
                                EncodeField::Width if dlg.width_input.len() < 4 => {
                                    dlg.width_input.push(c);
                                }
                                EncodeField::Fps if dlg.fps_input.len() < 3 => {
                                    dlg.fps_input.push(c);
                                }
                                _ => {}
                            },
                            KeyCode::Left => match dlg.focused {
                                EncodeField::Compression => {
                                    dlg.compression = (dlg.compression - 1).max(1);
                                }
                                EncodeField::IncludeAudio => {
                                    dlg.include_audio = !dlg.include_audio;
                                }
                                _ => {}
                            },
                            KeyCode::Right => match dlg.focused {
                                EncodeField::Compression => {
                                    dlg.compression = (dlg.compression + 1).min(22);
                                }
                                EncodeField::IncludeAudio => {
                                    dlg.include_audio = !dlg.include_audio;
                                }
                                _ => {}
                            },
                            KeyCode::Char(' ') if dlg.focused == EncodeField::IncludeAudio => {
                                dlg.include_audio = !dlg.include_audio;
                            }
                            KeyCode::Enter => {
                                if dlg.focused == EncodeField::StartButton {
                                    app.start_encode_job();
                                    terminal.clear()?;
                                } else {
                                    dlg.focused = dlg.focused.next();
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    match &mut app.screen {
                        Screen::Browser => match key.code {
                            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                            KeyCode::Down | KeyCode::Char('j') => {
                                if !app.entries.is_empty() {
                                    let next = match app.list_state.selected() {
                                        Some(i) => (i + 1) % app.entries.len(),
                                        None => 0,
                                    };
                                    app.list_state.select(Some(next));
                                    app.inspect_selected();
                                }
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                if !app.entries.is_empty() {
                                    let prev = match app.list_state.selected() {
                                        Some(0) | None => app.entries.len() - 1,
                                        Some(i) => i - 1,
                                    };
                                    app.list_state.select(Some(prev));
                                    app.inspect_selected();
                                }
                            }
                            KeyCode::Char('a') => {
                                app.show_all_files = !app.show_all_files;
                                app.refresh_dir()?;
                            }
                            KeyCode::Char('b') => {
                                app.default_blocks = !app.default_blocks;
                            }
                            KeyCode::Char('e') => {
                                app.open_encode_modal_for_selected();
                            }
                            KeyCode::Enter => {
                                if let Some(item) = app.selected_entry().cloned() {
                                    if item.is_dir {
                                        app.current_dir = item.path;
                                        app.refresh_dir()?;
                                    } else if is_ascv_ext(&item.path) || is_image_ext(&item.path) {
                                        match PlaybackSession::open(
                                            &item.path,
                                            app.default_blocks,
                                            true,
                                        ) {
                                            Ok(session) => {
                                                app.screen = Screen::Playing(session);
                                                terminal.clear()?;
                                            }
                                            Err(e) => {
                                                app.status_banner = format!("Play error: {:#}", e);
                                            }
                                        }
                                    } else if is_video_ext(&item.path) {
                                        app.open_encode_modal_for_selected();
                                    }
                                }
                            }
                            _ => {}
                        },
                        Screen::Encoding(_) => {}
                        Screen::Playing(session) => match key.code {
                            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('q') => {
                                app.screen = Screen::Browser;
                                terminal.clear()?;
                            }
                            KeyCode::Char(' ') => {
                                if session.finished {
                                    let _ = session.restart();
                                } else {
                                    session.paused = !session.paused;
                                    session.clock.set_paused(session.paused);
                                }
                            }
                            KeyCode::Char('b') => {
                                session.blocks = !session.blocks;
                            }
                            KeyCode::Char('m') => {
                                session.clock.toggle_mute();
                            }
                            KeyCode::Char('l') => {
                                session.loop_play = !session.loop_play;
                            }
                            KeyCode::Char('r') => {
                                let _ = session.restart();
                            }
                            KeyCode::Char('-') | KeyCode::Char('_') => {
                                let cur = session.forced_w.unwrap_or(session.header.width);
                                session.forced_w = Some(cur.saturating_sub(20).max(20));
                            }
                            KeyCode::Char('+') | KeyCode::Char('=') => {
                                let cur = session.forced_w.unwrap_or(session.header.width);
                                session.forced_w = Some((cur + 20).min(session.header.width));
                            }
                            KeyCode::Char('0') => {
                                session.forced_w = None;
                            }
                            _ => {}
                        },
                    }
                }
                _ => {}
            }
        }
    }
}

fn draw_browser_ui(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(area);

    let mode_badge = if app.default_blocks {
        "HD Half-Blocks (▀)"
    } else {
        "Classic ASCII"
    };
    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            " ✦ ASCII CINEMA STUDIO ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            app.current_dir.display().to_string(),
            Style::default().fg(Color::White),
        ),
        Span::raw("   "),
        Span::styled(
            format!("[Render: {}]", mode_badge),
            Style::default().fg(Color::Yellow),
        ),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, root[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
        .split(root[1]);

    let items: Vec<ListItem> = app
        .entries
        .iter()
        .map(|entry| {
            let (tag, color) = if entry.is_dir {
                ("[DIR] ", Color::Blue)
            } else if is_ascv_ext(&entry.path) {
                ("[ASCV]", Color::Green)
            } else if is_video_ext(&entry.path) {
                ("[VID] ", Color::Magenta)
            } else if is_image_ext(&entry.path) {
                ("[IMG] ", Color::Yellow)
            } else {
                ("[FILE]", Color::DarkGray)
            };

            let size_str = if entry.is_dir {
                String::new()
            } else if entry.size_bytes >= 1_048_576 {
                format!(" ({:.2} MB)", entry.size_bytes as f64 / 1_048_576.0)
            } else {
                format!(" ({:.1} KB)", entry.size_bytes as f64 / 1024.0)
            };

            ListItem::new(Line::from(vec![
                Span::styled(tag, Style::default().fg(color).add_modifier(Modifier::BOLD)),
                Span::raw(" "),
                Span::styled(&entry.name, Style::default().fg(Color::White)),
                Span::styled(size_str, Style::default().fg(Color::DarkGray)),
            ]))
        })
        .collect();

    let file_list = List::new(items)
        .block(
            Block::default()
                .title(" Media Library ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(35, 45, 65))
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    f.render_stateful_widget(file_list, body[0], &mut app.list_state);

    let mut info_lines = Vec::new();
    if let Some(item) = app.selected_entry() {
        info_lines.push(Line::from(vec![
            Span::styled("Selected: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                &item.name,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        info_lines.push(Line::raw(""));

        if let Some(ref hdr) = app.selected_header {
            info_lines.push(Line::styled(
                "ASCV Container Metadata",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ));
            info_lines.push(Line::from(format!(
                " • Grid Resolution : {} × {}",
                hdr.width, hdr.height
            )));
            if hdr.is_image {
                info_lines.push(Line::from(" • Media Type      : Static Image"));
            } else {
                info_lines.push(Line::from(format!(
                    " • Frame Rate      : {:.2} FPS",
                    hdr.fps()
                )));
                if hdr.sample_rate > 0 {
                    info_lines.push(Line::from(format!(
                        " • Synced Audio    : {} Hz ({} ch)",
                        hdr.sample_rate, hdr.channels
                    )));
                } else {
                    info_lines.push(Line::from(" • Synced Audio    : None (Silent)"));
                }
            }
        } else if is_video_ext(&item.path) {
            info_lines.push(Line::styled(
                "Source Video Ready",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ));
            info_lines.push(Line::from("Press [Enter] or [E] to encode into .ascv."));
            info_lines.push(Line::from(
                "Defaults to full native video width & framerate.",
            ));
        } else if is_image_ext(&item.path) {
            info_lines.push(Line::styled(
                "Source Image Ready",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
            info_lines.push(Line::from(" • [Enter] View live in 24-bit RGB"));
            info_lines.push(Line::from(" • [E]     Encode into compact .ascv"));
        }
    }

    info_lines.push(Line::raw(""));
    info_lines.push(Line::styled(
        "Keyboard Shortcuts",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    info_lines.push(Line::from(" ↑/↓ or j/k : Navigate"));
    info_lines.push(Line::from(" Enter      : Play .ascv/img or Encode video"));
    info_lines.push(Line::from(" E          : Open Encode Studio"));
    info_lines.push(Line::from(" B          : Toggle Half-Blocks / ASCII"));
    info_lines.push(Line::from(" A          : Show/Hide non-media files"));
    info_lines.push(Line::from(" Q / Esc    : Quit"));

    let inspector = Paragraph::new(info_lines)
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .title(" Inspector & Controls ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    f.render_widget(inspector, body[1]);

    let footer = Paragraph::new(Line::from(vec![
        Span::styled(" STATUS ", Style::default().fg(Color::Black).bg(Color::Green)),
        Span::raw(" "),
        Span::styled(&app.status_banner, Style::default().fg(Color::White)),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(footer, root[2]);

    if let Some(ref dlg) = app.encode_modal {
        draw_encode_modal(f, area, dlg);
    }
}

fn draw_encode_modal(f: &mut ratatui::Frame, area: Rect, dlg: &EncodeDialog) {
    let popup = centered_rect(64, 55, area);
    f.render_widget(Clear, popup);

    let field_style = |field: EncodeField| {
        if dlg.focused == field {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        }
    };

    let width_display = if dlg.width_input.is_empty() {
        "Native Video Width (type digits to override)".to_string()
    } else {
        format!("{} px/chars", dlg.width_input)
    };

    let fps_display = if dlg.fps_input.is_empty() {
        "Native Video FPS (type digits to override)".to_string()
    } else {
        format!("{} FPS", dlg.fps_input)
    };

    let audio_display = if dlg.include_audio {
        "◀ Included (A/V Synced) ▶"
    } else {
        "◀ Stripped (Silent) ▶"
    };

    let lines = vec![
        Line::from(vec![
            Span::styled("Source: ", Style::default().fg(Color::DarkGray)),
            Span::raw(
                dlg.source_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
            ),
        ]),
        Line::from(vec![
            Span::styled("Output: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                dlg.output_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(""),
                Style::default().fg(Color::Green),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::raw(" Target Width : "),
            Span::styled(format!(" {} ", width_display), field_style(EncodeField::Width)),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::raw(" Target FPS   : "),
            Span::styled(format!(" {} ", fps_display), field_style(EncodeField::Fps)),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::raw(" Zstd Level   : "),
            Span::styled(
                format!(" ◀ {} ▶ (1=fastest, 22=smallest) ", dlg.compression),
                field_style(EncodeField::Compression),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::raw(" Audio Track  : "),
            Span::styled(
                format!(" {} ", audio_display),
                field_style(EncodeField::IncludeAudio),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::raw("                "),
            Span::styled(
                " [ START ENCODING ] ",
                field_style(EncodeField::StartButton),
            ),
        ]),
        Line::raw(""),
        Line::styled(
            " Tab/↑↓: Move • Left/Right: Adjust • Enter: Confirm • Esc: Cancel",
            Style::default().fg(Color::DarkGray),
        ),
    ];

    let modal = Paragraph::new(lines).block(
        Block::default()
            .title(" ⚙ Encode Studio ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    f.render_widget(modal, popup);
}

fn draw_encoding_ui(f: &mut ratatui::Frame, area: Rect, job: &ActiveEncodeJob) {
    let popup = centered_rect(65, 30, area);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(2)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(3),
            Constraint::Length(2),
        ])
        .split(popup);

    f.render_widget(
        Block::default()
            .title(" Encoding ASCV Media ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Magenta)),
        popup,
    );

    let title = Paragraph::new(format!(
        "{} — {}x{} @ {:.2} fps ({} frames)",
        job.latest.stage,
        job.latest.width,
        job.latest.height,
        job.latest.fps,
        job.latest.frames_done
    ))
    .alignment(Alignment::Center);
    f.render_widget(title, chunks[0]);

    let ratio = (job.latest.percent / 100.0).clamp(0.0, 1.0);
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL))
        .gauge_style(Style::default().fg(Color::Cyan).bg(Color::Rgb(30, 30, 45)))
        .ratio(ratio)
        .label(format!("{:.1}%", job.latest.percent));
    f.render_widget(gauge, chunks[1]);
}

fn draw_player_ui(f: &mut ratatui::Frame, area: Rect, session: &PlaybackSession) -> Rect {
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(area);

    let state_label = if session.finished {
        "FINISHED (Space to Replay)"
    } else if session.paused {
        "PAUSED"
    } else {
        "PLAYING"
    };

    let render_mode = if session.blocks {
        "HD Blocks (▀)"
    } else {
        "ASCII"
    };

    let audio_status = if !session.clock.has_audio {
        "No Audio"
    } else if session.clock.is_muted() {
        "Muted (M)"
    } else {
        "Audio Synced"
    };

    let scale_label = match session.forced_w {
        Some(w) => format!("Width: {} (0=Auto)", w),
        None => "Scale: Auto-Fit".into(),
    };

    let top = Paragraph::new(Line::from(vec![
        Span::styled(
            format!(" {} ", state_label),
            Style::default()
                .fg(Color::Black)
                .bg(if session.paused {
                    Color::Yellow
                } else {
                    Color::Green
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            &session.title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  •  {}x{} @ {:.2}fps  •  {}  •  {}  •  {}",
            session.header.width,
            session.header.height,
            session.header.fps(),
            render_mode,
            audio_status,
            scale_label
        )),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(top, layout[0]);

    let viewport_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner_viewport = viewport_block.inner(layout[1]);
    f.render_widget(viewport_block, layout[1]);

    let elapsed_sec = session.current_pts_ms as f64 / 1000.0;
    let mins = (elapsed_sec as u64) / 60;
    let secs = (elapsed_sec as u64) % 60;

    let controls = Paragraph::new(Line::from(vec![
        Span::styled(
            format!(" {:02}:{:02} ", mins, secs),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" │ "),
        Span::raw("[Space] Pause/Play  [B] Blocks/ASCII  [M] Mute  [L] Loop  [+/-] Resize  [R] Restart  [Esc] Back"),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(controls, layout[2]);

    inner_viewport
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}