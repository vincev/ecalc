//! Full-screen stack, a rounded prompt, and a shortcut bar.
//!
//! The live terminal keeps its own background. Foregrounds are the GrokNight
//! palette on a dark terminal, and dark text on a light one. The headless
//! screen test paints the GrokNight canvas.

use crate::app::{App, CONST_COLUMN, Key, Overlay, VAR_COLUMN, max_hscroll};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use std::io;
use std::time::Duration;

/// Main background, `#141414`.
const BG: Color = Color::Rgb(20, 20, 20);
/// Primary text, `#e1e1e1`.
const FG: Color = Color::Rgb(225, 225, 225);
/// Secondary text and shortcut keys, `#c8c8c8`.
const FG_SECONDARY: Color = Color::Rgb(200, 200, 200);
/// Muted labels, `#6c6c6c`.
const GRAY: Color = Color::Rgb(108, 108, 108);
/// Dim chrome, `#585858`.
const GRAY_DIM: Color = Color::Rgb(88, 88, 88);
/// Focused prompt border, `#505058`.
const PROMPT_BORDER: Color = Color::Rgb(80, 80, 88);
/// Error text, `#f7768e`.
const ERROR: Color = Color::Rgb(247, 118, 142);
/// Dark text used when the terminal background is light.
const LIGHT_FG: Color = Color::Rgb(20, 20, 20);
/// Secondary text on a light terminal.
const LIGHT_FG_SECONDARY: Color = Color::Rgb(58, 58, 66);
/// Error text on a light terminal, `#b02030`.
const LIGHT_ERROR: Color = Color::Rgb(176, 32, 48);

/// One set of colors for a frame. `bg` is the terminal default in the live UI.
#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    fg: Color,
    fg_secondary: Color,
    gray: Color,
    gray_dim: Color,
    prompt_border: Color,
    error: Color,
}

/// Painted canvas for the headless screen test, which has no terminal background.
const GROK_NIGHT: Palette = Palette {
    bg: BG,
    fg: FG,
    fg_secondary: FG_SECONDARY,
    gray: GRAY,
    gray_dim: GRAY_DIM,
    prompt_border: PROMPT_BORDER,
    error: ERROR,
};

/// GrokNight foregrounds on the terminal's own background.
const ON_DARK_TERMINAL: Palette = Palette {
    bg: Color::Reset,
    ..GROK_NIGHT
};

/// Dark text on the terminal's own background.
const ON_LIGHT_TERMINAL: Palette = Palette {
    bg: Color::Reset,
    fg: LIGHT_FG,
    fg_secondary: LIGHT_FG_SECONDARY,
    error: LIGHT_ERROR,
    ..GROK_NIGHT
};

/// How long to wait for the background reply. A terminal that answers the
/// device-attributes request returns sooner.
const BG_QUERY_TIMEOUT: Duration = Duration::from_millis(200);

/// Ask the terminal for its background and choose foregrounds. No answer keeps
/// the dark foregrounds, still without painting a background.
fn terminal_palette() -> Palette {
    if terminal_is_light() == Some(true) {
        ON_LIGHT_TERMINAL
    } else {
        ON_DARK_TERMINAL
    }
}

/// `Some(true)` when black text is the more readable choice.
fn terminal_is_light() -> Option<bool> {
    if let Some(rgb) = query_background() {
        return Some(background_is_light(rgb));
    }
    std::env::var("COLORFGBG")
        .ok()
        .and_then(|value| colorfgbg_is_light(&value))
}

fn background_is_light((r, g, b): (u8, u8, u8)) -> bool {
    let bg = luminance(r, g, b);
    contrast(0.0, bg) > contrast(1.0, bg)
}

fn luminance(r: u8, g: u8, b: u8) -> f64 {
    0.2126 * channel_linear(r) + 0.7152 * channel_linear(g) + 0.0722 * channel_linear(b)
}

fn channel_linear(channel: u8) -> f64 {
    let s = f64::from(channel) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn contrast(fg: f64, bg: f64) -> f64 {
    let (hi, lo) = if fg > bg { (fg, bg) } else { (bg, fg) };
    (hi + 0.05) / (lo + 0.05)
}

/// `COLORFGBG` is `fg;bg` or `fg;xpm;bg`. Indexes 0–6 and 8 are dark.
fn colorfgbg_is_light(value: &str) -> Option<bool> {
    let bg = value.split(';').next_back()?.trim();
    let index: u16 = bg.parse().ok()?;
    if index > 15 {
        return None;
    }
    Some(!(index <= 6 || index == 8))
}

/// OSC 11, then a primary device attributes request so a terminal that ignores
/// the color query still ends the read.
#[cfg(unix)]
fn query_background() -> Option<(u8, u8, u8)> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return None;
    }
    let _raw = RawMode::enter().ok()?;
    let mut out = std::io::stdout();
    out.write_all(b"\x1b]11;?\x07\x1b[c").ok()?;
    out.flush().ok()?;
    let bytes = read_tty_reply(BG_QUERY_TIMEOUT).ok()?;
    parse_background(&bytes)
}

/// Windows does not ask for the background, so the dark foregrounds stay.
#[cfg(not(unix))]
fn query_background() -> Option<(u8, u8, u8)> {
    None
}

#[cfg(unix)]
struct RawMode;

#[cfg(unix)]
impl RawMode {
    fn enter() -> io::Result<Self> {
        ratatui::crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = ratatui::crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(unix)]
fn read_tty_reply(timeout: Duration) -> io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let fd = std::io::stdin().as_raw_fd();
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 256];
    loop {
        if has_device_attributes(&got) || got.len() > 2048 {
            break;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || !wait_readable(fd, left)? {
            break;
        }
        match read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(got)
}

#[cfg(unix)]
fn wait_readable(fd: i32, timeout: Duration) -> io::Result<bool> {
    let mut fds = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    loop {
        // Safety: `fd` is this process's stdin, and `fds` points at one pollfd.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) };
        if rc >= 0 {
            return Ok((fds[0].revents & libc::POLLIN) != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(unix)]
fn read_fd(fd: i32, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // Safety: `buf` is a live writable slice and `fd` is this process's stdin.
        // Reading the fd directly keeps the reply out of Rust's stdin buffer.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(usize::try_from(n).unwrap_or(0));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// True when `data` contains a primary device attributes reply, `ESC [ … c`.
fn has_device_attributes(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0x1b && data[i + 1] == b'[' {
            let mut j = i + 2;
            if j < data.len() && data[j] == b'?' {
                j += 1;
            }
            while j < data.len() && (data[j].is_ascii_digit() || data[j] == b';') {
                j += 1;
            }
            if j < data.len() && data[j] == b'c' {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// The color from an OSC 11 reply anywhere in `data`.
fn parse_background(data: &[u8]) -> Option<(u8, u8, u8)> {
    let mut i = 0;
    while i + 5 <= data.len() {
        if data[i] == 0x1b && data[i + 1] == b']' && data[i + 2..].starts_with(b"11;") {
            let rest = &data[i + 5..];
            let end = rest
                .iter()
                .position(|&byte| byte == 0x07)
                .or_else(|| rest.windows(2).position(|pair| pair == b"\x1b\\"));
            let raw = end.map(|end| &rest[..end]).unwrap_or(rest);
            if let Some(rgb) = parse_osc_color(raw) {
                return Some(rgb);
            }
        }
        i += 1;
    }
    None
}

fn parse_osc_color(raw: &[u8]) -> Option<(u8, u8, u8)> {
    let value = raw.trim_ascii();
    if value.is_empty() {
        return None;
    }
    if let Some(hex) = value.strip_prefix(b"#") {
        return parse_hash(hex);
    }
    let value = strip_color_prefix(value, b"rgba:")
        .or_else(|| strip_color_prefix(value, b"rgb:"))
        .unwrap_or(value);
    let mut parts = value.split(|&byte| byte == b'/');
    let r = scale_channel(parts.next()?)?;
    let g = scale_channel(parts.next()?)?;
    let b = scale_channel(parts.next()?)?;
    Some((r, g, b))
}

fn strip_color_prefix<'a>(value: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if value.len() >= prefix.len() && value[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&value[prefix.len()..])
    } else {
        None
    }
}

fn parse_hash(hex: &[u8]) -> Option<(u8, u8, u8)> {
    match hex.len() {
        6 => Some((
            scale_channel(&hex[0..2])?,
            scale_channel(&hex[2..4])?,
            scale_channel(&hex[4..6])?,
        )),
        12 => Some((
            scale_channel(&hex[0..4])?,
            scale_channel(&hex[4..8])?,
            scale_channel(&hex[8..12])?,
        )),
        _ => None,
    }
}

/// Scale a 1–4 digit hex channel onto 0–255, rounding to the nearest value.
fn scale_channel(channel: &[u8]) -> Option<u8> {
    if channel.is_empty() || channel.len() > 4 {
        return None;
    }
    let text = std::str::from_utf8(channel).ok()?;
    let value = u32::from_str_radix(text, 16).ok()?;
    let max = (1u32 << (channel.len() * 4)) - 1;
    let scaled = (u64::from(value) * 255 + u64::from(max) / 2) / u64::from(max);
    u8::try_from(scaled).ok()
}

/// Columns kept clear of the screen edge, matching Grok Build's outer padding.
const SIDE_PAD: u16 = 2;
/// Blank columns between the prompt border and the text being typed.
const PROMPT_INNER: u16 = 1;
/// Spaces before each stack value, so the first digit sits on the typed character in `❯ x`.
/// That is the left border, the inner pad, and the `❯ ` prefix.
const STACK_INDENT: usize = 1 + PROMPT_INNER as usize + 2;

pub fn run() -> io::Result<()> {
    let palette = terminal_palette();
    let mut app = App::new();
    ratatui::run(|terminal| {
        loop {
            let size = terminal.size()?;
            let (cols, rows) = help_size(size.width, size.height);
            app.set_help_layout(cols, rows);
            terminal.draw(|frame| draw(frame, &app, palette))?;
            if wait_for_redraw(&mut app)? {
                break;
            }
        }
        Ok(())
    })
}

/// Blocks until a key or a resize. Idle time does not redraw the stack.
/// Returns true when the app should quit.
fn wait_for_redraw(app: &mut App) -> io::Result<bool> {
    loop {
        match event::read()? {
            Event::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if let Some(mapped) = map_key(&key) {
                    app.press(mapped);
                }
                return Ok(app.should_quit());
            }
            Event::Resize(_, _) => return Ok(false),
            _ => {}
        }
    }
}

fn draw(frame: &mut Frame, app: &App, palette: Palette) {
    let area = frame.area();
    frame
        .buffer_mut()
        .set_style(area, Style::default().fg(palette.fg).bg(palette.bg));

    // Prompt, then a blank row, the shortcuts, and a blank row at the screen edge.
    let chunks = screen_chunks(area);

    let cut = draw_stack(frame.buffer_mut(), chunks[0], app, palette);
    draw_prompt(frame.buffer_mut(), chunks[1], app, palette);
    draw_shortcuts(frame.buffer_mut(), chunks[3], app, cut, palette);
    match app.overlay() {
        Some(Overlay::Help { .. }) => draw_help(
            frame.buffer_mut(),
            area,
            above_prompt(area, chunks[1]),
            app,
            palette,
        ),
        Some(Overlay::Docs { .. }) => draw_docs(frame.buffer_mut(), area, app, palette),
        Some(Overlay::Variables { .. }) => draw_variables(frame.buffer_mut(), area, app, palette),
        Some(Overlay::Constants { .. }) => draw_constants(frame.buffer_mut(), area, app, palette),
        Some(Overlay::Trail { .. }) => draw_trail(
            frame.buffer_mut(),
            area,
            above_prompt(area, chunks[1]),
            app,
            palette,
        ),
        None => {}
    }
}

/// The five vertical bands: stack, prompt, gap, shortcuts, and bottom gap.
fn screen_chunks(area: Rect) -> [Rect; 5] {
    let chunks = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(inset_sides(area));
    [chunks[0], chunks[1], chunks[2], chunks[3], chunks[4]]
}

/// The input's width, from the top of the window down to the prompt border.
fn above_prompt(window: Rect, prompt: Rect) -> Rect {
    Rect {
        x: prompt.x,
        y: window.y,
        width: prompt.width,
        height: prompt.y.saturating_sub(window.y),
    }
}

/// Pull content in from the left and right edges. A too-narrow area collapses to nothing.
fn inset_sides(area: Rect) -> Rect {
    let pad = SIDE_PAD.min(area.width / 2);
    Rect {
        x: area.x + pad,
        y: area.y,
        width: area.width.saturating_sub(pad.saturating_mul(2)),
        height: area.height,
    }
}

/// Draws the stack. True when a row shown is cut with `$`, so the
/// shortcut bar offers the scroll keys.
fn draw_stack(buf: &mut Buffer, area: Rect, app: &App, palette: Palette) -> bool {
    if area.height == 0 || area.width == 0 {
        return false;
    }
    let (lines, cut) = stack_lines(app, area.height as usize, area.width as usize, palette);
    Paragraph::new(lines).render(area, buf);
    cut
}

fn stack_lines(
    app: &App,
    rows: usize,
    width: usize,
    palette: Palette,
) -> (Vec<Line<'static>>, bool) {
    if rows == 0 {
        return (Vec::new(), false);
    }
    let room = rows - 1;
    let content_width = width.saturating_sub(STACK_INDENT);
    app.set_stack_view(content_width, room);
    let shown = app.engine().last_stack_lines(room);
    let longest = shown
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    let offset = app.hscroll().min(max_hscroll(longest, content_width));
    let cut = longest > content_width;
    let pad = room - shown.len();
    let mut lines = Vec::with_capacity(rows);
    let blank = Style::default().bg(palette.bg);
    for _ in 0..pad {
        lines.push(Line::from(Span::styled(" ", blank)));
    }
    let value = Style::default().fg(palette.fg).bg(palette.bg);
    let indent = " ".repeat(STACK_INDENT);
    for text in &shown {
        let row = hscroll_row(text, offset, content_width);
        lines.push(Line::from(Span::styled(format!("{indent}{row}"), value)));
    }
    lines.push(Line::from(Span::styled(
        format!("{indent}."),
        Style::default()
            .fg(palette.fg)
            .bg(palette.bg)
            .add_modifier(Modifier::BOLD),
    )));
    (lines, cut)
}

/// `width` columns of `text` from character `offset`, as Emacs shows a line
/// it does not wrap: `$` in the first column when text is hidden to the
/// left, and in the last column when more follows. A row scrolled past its
/// whole text is a lone `$`.
fn hscroll_row(text: &str, offset: usize, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let len = text.chars().count();
    let mut row: Vec<char> = text.chars().skip(offset).take(width).collect();
    if offset > 0 && len > 0 {
        match row.first_mut() {
            Some(first) => *first = '$',
            None => row.push('$'),
        }
    }
    if len > offset + width {
        row[width - 1] = '$';
    }
    row.into_iter().collect()
}

fn draw_prompt(buf: &mut Buffer, area: Rect, app: &App, palette: Palette) {
    if area.height < 3 || area.width < 4 {
        return;
    }
    let border = Style::default().fg(palette.prompt_border).bg(palette.bg);
    let last_x = area.x + area.width - 1;
    let top = area.y;
    let mid = area.y + 1;
    let bottom = area.y + 2;

    for x in area.x..area.x + area.width {
        let (top_ch, bot_ch) = if x == area.x {
            ('╭', '╰')
        } else if x == last_x {
            ('╮', '╯')
        } else {
            ('─', '─')
        };
        paint_char(buf, x, top, top_ch, border);
        paint_char(buf, x, bottom, bot_ch, border);
        if x == area.x || x == last_x {
            paint_char(buf, x, mid, '│', border);
        } else {
            paint_char(
                buf,
                x,
                mid,
                ' ',
                Style::default().fg(palette.fg).bg(palette.bg),
            );
        }
    }

    let text_start = area.x + 1 + PROMPT_INNER;
    let text_end = last_x.saturating_sub(PROMPT_INNER);
    let mut x = text_start;
    x = paint_str(buf, x, mid, text_end, "❯ ", arrow_style(palette));
    let typed = app.composer_text();
    x = paint_str(buf, x, mid, text_end, &typed, text_style(palette));
    if x < text_end {
        paint_char(
            buf,
            x,
            mid,
            ' ',
            text_style(palette).add_modifier(Modifier::REVERSED),
        );
    }

    paint_info(buf, area, bottom, app, palette);
}

fn paint_info(buf: &mut Buffer, area: Rect, y: u16, app: &App, palette: Palette) {
    let last_x = area.x + area.width - 1;
    let caption = format!("{} ", app.mode_line().join(" · "));
    let pad_style = Style::default().bg(palette.bg);
    // One blank cell inside the left corner, so the mode line does not sit on it.
    paint_char(buf, area.x + 1, y, ' ', pad_style);

    let message = app.engine().message();
    // The corner stays `─╯`. A message leaves one blank cell to the left of that dash.
    // With no message the border runs unbroken into the corner.
    let msg_end = if message.is_empty() {
        last_x
    } else {
        let pad_x = last_x.saturating_sub(PROMPT_INNER + 1);
        paint_char(buf, pad_x, y, ' ', pad_style);
        pad_x
    };
    let msg = if message.is_empty() {
        String::new()
    } else {
        format!(" {message}")
    };
    let msg_style = if app.engine().is_error() {
        Style::default().fg(palette.error).bg(palette.bg)
    } else {
        Style::default().fg(palette.gray).bg(palette.bg)
    };

    let msg_room = (msg_end as usize).saturating_sub(area.x as usize + 1 + PROMPT_INNER as usize);
    let msg_text: String = msg.chars().take(msg_room).collect();
    let msg_w = msg_text.chars().count() as u16;
    let msg_x = msg_end.saturating_sub(msg_w);

    let caption_end = if msg_text.is_empty() {
        msg_end
    } else {
        msg_x.saturating_sub(1)
    };
    let caption_x = area.x + 1 + PROMPT_INNER;
    if caption_end > caption_x {
        paint_str(
            buf,
            caption_x,
            y,
            caption_end,
            &caption,
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    }
    if !msg_text.is_empty() && msg_x < msg_end {
        paint_str(buf, msg_x, y, msg_end, &msg_text, msg_style);
    }
}

/// Rows inside the help box below the title border, before the footer.
const HELP_V_PAD: u16 = 1;
/// Columns inside the help box on each side of the text.
const HELP_H_PAD: u16 = 2;
/// Blank row plus the close hints, above the bottom border.
const HELP_FOOTER: u16 = 2;
/// How many shortcut columns to aim for. Narrow terminals use fewer.
const HELP_COLS: usize = 3;
/// Blank columns between shortcut columns.
const HELP_GAP: usize = 2;
/// Narrowest column that still fits `S-Tab` plus the longest label.
const HELP_COL_MIN: usize = 15;
/// Shortcut box. Three columns of [`HELP_COL_MIN`] fit, including the frame.
const HELP_DIALOG_W: u16 = 55;
/// Command, variable, and constant boxes.
const DIALOG_W: u16 = 68;

/// Gray `┌┐` frame shared by the shortcuts, variable, and constant boxes.
struct Dialog {
    rect: Rect,
    inner_x: u16,
    text_w: u16,
    content_y: u16,
    content_h: u16,
    palette: Palette,
}

impl Dialog {
    fn open(
        buf: &mut Buffer,
        area: Rect,
        content_rows: u16,
        width: u16,
        palette: Palette,
    ) -> Option<Self> {
        let chrome_y = 2 + HELP_V_PAD + HELP_FOOTER;
        let width = width.min(area.width);
        let inner_w = width.saturating_sub(2 + HELP_H_PAD * 2);
        if inner_w < 8 || area.height < chrome_y {
            return None;
        }
        let height = (content_rows + chrome_y).min(area.height);
        let rect = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };

        let fill = Style::default().bg(palette.bg);
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                paint_char(buf, x, y, ' ', fill);
            }
        }

        let border = Style::default().fg(palette.gray_dim).bg(palette.bg);
        let last_x = rect.x + rect.width - 1;
        let last_y = rect.y + rect.height - 1;
        for x in rect.x..rect.x + rect.width {
            let (top_ch, bot_ch) = if x == rect.x {
                ('┌', '└')
            } else if x == last_x {
                ('┐', '┘')
            } else {
                ('─', '─')
            };
            paint_char(buf, x, rect.y, top_ch, border);
            paint_char(buf, x, last_y, bot_ch, border);
        }
        for y in rect.y + 1..last_y {
            paint_char(buf, rect.x, y, '│', border);
            paint_char(buf, last_x, y, '│', border);
        }

        Some(Self {
            rect,
            inner_x: rect.x + 1 + HELP_H_PAD,
            text_w: rect.width.saturating_sub(2 + HELP_H_PAD * 2),
            content_y: rect.y + 1 + HELP_V_PAD,
            content_h: rect.height.saturating_sub(chrome_y),
            palette,
        })
    }

    fn title(&self, buf: &mut Buffer, title: &str) {
        let border = Style::default()
            .fg(self.palette.gray_dim)
            .bg(self.palette.bg);
        let last_x = self.rect.x + self.rect.width - 1;
        let title_end = last_x.saturating_sub(8);
        let mut title_x = self.rect.x + 1;
        title_x = paint_str(buf, title_x, self.rect.y, title_end, "─ ", border);
        title_x = paint_str(
            buf,
            title_x,
            self.rect.y,
            title_end,
            title,
            Style::default()
                .fg(self.palette.fg)
                .bg(self.palette.bg)
                .add_modifier(Modifier::BOLD),
        );
        paint_str(buf, title_x, self.rect.y, title_end, " ─", border);

        let close = " [x] ";
        let close_x = self.rect.x + self.rect.width - close.chars().count() as u16 - 2;
        if close_x > title_x + 1 {
            paint_str(
                buf,
                close_x,
                self.rect.y,
                last_x,
                close,
                Style::default().fg(self.palette.gray).bg(self.palette.bg),
            );
        }
    }

    /// Note on the left, `page/pages` on the right when there is another page.
    fn note_page(
        &self,
        buf: &mut Buffer,
        note: &str,
        note_style: Style,
        page: usize,
        pages: usize,
    ) {
        let page_text = if pages > 1 {
            format!("{}/{}", page + 1, pages)
        } else {
            String::new()
        };
        let page_w = page_text.chars().count() as u16;
        let page_x = self.inner_x + self.text_w.saturating_sub(page_w);
        let note_end = if page_w == 0 {
            self.inner_x + self.text_w
        } else {
            page_x.saturating_sub(1)
        };
        paint_str(
            buf,
            self.inner_x,
            self.rect.y + 1,
            note_end,
            note,
            note_style,
        );
        if page_w > 0 {
            paint_str(
                buf,
                page_x,
                self.rect.y + 1,
                self.inner_x + self.text_w,
                &page_text,
                Style::default().fg(self.palette.gray).bg(self.palette.bg),
            );
        }
    }

    fn footer(&self, buf: &mut Buffer, hints: &[(&str, &str)]) {
        let y = self.rect.y + self.rect.height - 2;
        // The hints use the full width inside the frame, including the side pad.
        let x = self.rect.x + 1;
        let width = self.rect.width.saturating_sub(2);
        draw_centered_hints(buf, x, y, width, hints, self.palette);
    }
}

/// Shortcuts box above the input. The frame is centered on the input's width,
/// with the same number of rows above the frame as between the frame and the
/// prompt. An odd leftover row sits between the frame and the prompt. A
/// terminal too short for that band uses the whole window.
fn draw_help(buf: &mut Buffer, window: Rect, above: Rect, app: &App, palette: Palette) {
    let chrome = 2 + HELP_V_PAD + HELP_FOOTER;
    let area = if above.width >= 10 && above.height >= chrome {
        above
    } else {
        window
    };
    let width = HELP_DIALOG_W.min(area.width);
    let inner_w = width.saturating_sub(2 + HELP_H_PAD * 2);
    if inner_w < 8 {
        return;
    }
    let lines = app.help_grid();
    // Every page gets the box of the fullest one.
    let grid_rows = app.help_grid_rows() as u16;
    let Some(dialog) = Dialog::open(buf, area, grid_rows, width, palette) else {
        return;
    };
    let cols = app.help_cols().max(1);
    let gaps = (cols - 1) * HELP_GAP;
    let col_w = (dialog.text_w as usize)
        .saturating_sub(gaps)
        .saturating_div(cols)
        .max(1);
    dialog.title(buf, "Shortcuts");
    dialog.note_page(
        buf,
        "? for a description",
        Style::default().fg(palette.gray).bg(palette.bg),
        app.help_page(),
        app.help_pages(),
    );
    if dialog.content_h > 0 {
        let content = Rect {
            x: dialog.inner_x,
            y: dialog.content_y,
            width: dialog.text_w,
            height: dialog.content_h,
        };
        draw_help_grid(buf, content, &lines, col_w, dialog.content_h, palette);
    }
    let hints = help_footer(app);
    dialog.footer(buf, &hints);
}

/// Hints inside the shortcut box. `q` stays on the window bar.
fn help_footer(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut hints = Vec::new();
    if app.help_pages() > 1 {
        hints.push((crate::docs::keys_named("swap"), "next"));
        hints.push((crate::docs::keys_named("roll"), "prev"));
    }
    hints.push(("?", "docs"));
    hints.push(("esc", "close"));
    hints
}

fn help_bar(app: &App) -> Vec<(&'static str, &'static str)> {
    let mut hints = help_footer(app);
    hints.push(("q", "quit"));
    hints
}

fn docs_hints() -> Vec<(&'static str, &'static str)> {
    vec![
        ("↑↓", "move"),
        (crate::docs::keys_named("swap"), "next"),
        ("esc", "close"),
        ("?", "list"),
    ]
}

/// Rows of command text inside the reference, before the dialog chrome.
const DOCS_CONTENT_ROWS: u16 = 16;

/// Searchable command pages. One match fills the box. Several matches keep a
/// short list and the selected page under it.
fn draw_docs(buf: &mut Buffer, area: Rect, app: &App, palette: Palette) {
    let Some(dialog) = Dialog::open(buf, area, DOCS_CONTENT_ROWS, DIALOG_W, palette) else {
        return;
    };
    dialog.title(buf, "Commands");
    let matches = app.docs_matches();
    let cursor = app.docs_cursor();
    draw_docs_query(
        &dialog,
        buf,
        app.docs_query(),
        cursor,
        matches.len(),
        palette,
    );
    let split = docs_split(dialog.content_h, matches.len());
    let mut y = dialog.content_y;
    if split.list > 0 {
        let start = docs_window(cursor, matches.len(), split.list as usize);
        for row in 0..split.list as usize {
            let Some(entry) = matches.get(start + row) else {
                break;
            };
            draw_docs_row(
                buf,
                dialog.inner_x,
                y,
                dialog.inner_x + dialog.text_w,
                entry,
                start + row == cursor,
                palette,
            );
            y += 1;
        }
    }
    if split.rule {
        paint_rule(buf, dialog.inner_x, y, dialog.text_w, palette);
        y += 1;
    }
    if split.article > 0 {
        if let Some(entry) = matches.get(cursor) {
            draw_docs_article(
                buf,
                dialog.inner_x,
                y,
                dialog.inner_x + dialog.text_w,
                split.article,
                entry,
                palette,
            );
        } else {
            paint_str(
                buf,
                dialog.inner_x,
                y,
                dialog.inner_x + dialog.text_w,
                "no match",
                Style::default().fg(palette.gray).bg(palette.bg),
            );
        }
    }
    let hints = docs_hints();
    dialog.footer(buf, &hints);
}

struct DocsSplit {
    list: u16,
    rule: bool,
    article: u16,
}

fn docs_split(content_h: u16, matches: usize) -> DocsSplit {
    if matches <= 1 || content_h < 4 {
        return DocsSplit {
            list: 0,
            rule: false,
            article: content_h,
        };
    }
    let list = (matches as u16).min(6).min(content_h - 4).max(1);
    DocsSplit {
        list,
        rule: true,
        article: content_h - list - 1,
    }
}

fn docs_window(cursor: usize, matches: usize, rows: usize) -> usize {
    if matches <= rows {
        return 0;
    }
    cursor.saturating_sub(rows / 2).min(matches - rows)
}

fn draw_docs_query(
    dialog: &Dialog,
    buf: &mut Buffer,
    query: &str,
    cursor: usize,
    total: usize,
    palette: Palette,
) {
    let y = dialog.rect.y + 1;
    let end = dialog.inner_x + dialog.text_w;
    let page = if total == 0 {
        String::new()
    } else {
        format!("{}/{}", cursor + 1, total)
    };
    let page_w = page.chars().count() as u16;
    let text_end = if page_w == 0 {
        end
    } else {
        end.saturating_sub(page_w + 1)
    };
    let mut col = paint_str(buf, dialog.inner_x, y, text_end, "❯ ", arrow_style(palette));
    if query.is_empty() {
        paint_str(
            buf,
            col,
            y,
            text_end,
            "type to search",
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    } else {
        col = paint_str(buf, col, y, text_end, query, text_style(palette));
        if col < text_end {
            paint_char(buf, col, y, '▍', arrow_style(palette));
        }
    }
    if page_w > 0 {
        paint_str(
            buf,
            end - page_w,
            y,
            end,
            &page,
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    }
}

fn draw_docs_row(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end: u16,
    entry: &crate::docs::Binding,
    selected: bool,
    palette: Palette,
) {
    let key_style = Style::default()
        .fg(if selected {
            palette.fg
        } else {
            palette.fg_secondary
        })
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let name_style = if selected {
        Style::default()
            .fg(palette.fg)
            .bg(palette.bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.gray).bg(palette.bg)
    };
    let summary_style = Style::default()
        .fg(if selected { palette.fg } else { palette.gray })
        .bg(palette.bg);
    let mut col = paint_str(
        buf,
        x,
        y,
        end,
        if selected { "❯ " } else { "  " },
        if selected {
            arrow_style(palette)
        } else {
            Style::default().bg(palette.bg)
        },
    );
    col = paint_field(
        buf,
        col,
        y,
        end,
        entry.keys,
        crate::docs::KEY_WIDTH as u16,
        key_style,
        palette,
    );
    col = paint_gap(buf, col, y, end, 2, palette);
    col = paint_field(buf, col, y, end, entry.name, 10, name_style, palette);
    col = paint_gap(buf, col, y, end, 2, palette);
    paint_str(buf, col, y, end, entry.summary, summary_style);
}

#[allow(clippy::too_many_arguments)]
fn paint_field(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end: u16,
    text: &str,
    width: u16,
    style: Style,
    palette: Palette,
) -> u16 {
    let field_end = x.saturating_add(width).min(end);
    let mut col = paint_str(buf, x, y, field_end, text, style);
    while col < field_end {
        paint_char(buf, col, y, ' ', Style::default().bg(palette.bg));
        col += 1;
    }
    col
}

fn paint_gap(buf: &mut Buffer, x: u16, y: u16, end: u16, width: u16, palette: Palette) -> u16 {
    let gap_end = x.saturating_add(width).min(end);
    let mut col = x;
    while col < gap_end {
        paint_char(buf, col, y, ' ', Style::default().bg(palette.bg));
        col += 1;
    }
    col
}

fn paint_rule(buf: &mut Buffer, x: u16, y: u16, width: u16, palette: Palette) {
    let style = Style::default().fg(palette.gray_dim).bg(palette.bg);
    for col in x..x.saturating_add(width) {
        paint_char(buf, col, y, '─', style);
    }
}

fn draw_docs_article(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end: u16,
    rows: u16,
    entry: &crate::docs::Binding,
    palette: Palette,
) {
    if rows == 0 || end <= x {
        return;
    }
    let head = format!("{}  {}", entry.keys, entry.name);
    paint_str(
        buf,
        x,
        y,
        end,
        &head,
        Style::default()
            .fg(palette.fg)
            .bg(palette.bg)
            .add_modifier(Modifier::BOLD),
    );
    if rows == 1 {
        return;
    }
    paint_str(
        buf,
        x,
        y + 1,
        end,
        entry.summary,
        Style::default().fg(palette.gray).bg(palette.bg),
    );
    if rows <= 2 {
        return;
    }
    let gap = u16::from(rows >= 5);
    let body_y = y + 2 + gap;
    let body_rows = rows - 2 - gap;
    let width = (end - x) as usize;
    for (row, line) in wrap_words(entry.body, width)
        .into_iter()
        .take(body_rows as usize)
        .enumerate()
    {
        paint_str(
            buf,
            x,
            body_y + row as u16,
            end,
            &line,
            Style::default().fg(palette.fg).bg(palette.bg),
        );
    }
}

fn wrap_words(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if word.chars().count() > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            for ch in word.chars() {
                if line.chars().count() >= width {
                    lines.push(std::mem::take(&mut line));
                }
                line.push(ch);
            }
            continue;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Columns and rows the shortcut box can show in a window of this size.
fn help_size(width: u16, height: u16) -> (usize, usize) {
    let window = Rect::new(0, 0, width, height);
    let chunks = screen_chunks(window);
    let above = above_prompt(window, chunks[1]);
    let chrome = 2 + HELP_V_PAD + HELP_FOOTER;
    let area = if above.width >= 10 && above.height >= chrome {
        above
    } else {
        window
    };
    let rows = usize::from(area.height.saturating_sub(chrome)).clamp(1, crate::docs::HELP_ROWS);
    (help_column_count_for_width(area.width), rows)
}

/// Shortcut columns that fit an area that is already inset from the edges.
fn help_column_count_for_width(area_width: u16) -> usize {
    let dialog_w = HELP_DIALOG_W.min(area_width);
    let inner = dialog_w.saturating_sub(2 + HELP_H_PAD * 2);
    help_layout(inner).0
}

/// `(columns, column width)` for the shortcut grid. Prefers three columns.
fn help_layout(width: u16) -> (usize, usize) {
    let width = width as usize;
    let mut cols = HELP_COLS.max(1);
    while cols > 1 && cols * HELP_COL_MIN + (cols - 1) * HELP_GAP > width {
        cols -= 1;
    }
    let gaps = cols.saturating_sub(1) * HELP_GAP;
    let col_w = width.saturating_sub(gaps) / cols;
    (cols, col_w.max(1))
}

fn draw_help_grid(
    buf: &mut Buffer,
    area: Rect,
    lines: &[crate::docs::HelpLine],
    col_w: usize,
    rows_fit: u16,
    palette: Palette,
) {
    let key_style = Style::default()
        .fg(palette.fg_secondary)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(palette.gray).bg(palette.bg);
    let heading_style = Style::default()
        .fg(palette.prompt_border)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let pad_style = Style::default().bg(palette.bg);
    let right = area.x + area.width;
    for (row, line) in lines.iter().enumerate().take(rows_fit as usize) {
        let y = area.y + row as u16;
        match line {
            crate::docs::HelpLine::Heading(title) => {
                paint_str(buf, area.x, y, right, title, heading_style);
            }
            crate::docs::HelpLine::Keys(cells) => {
                for (col, (key, label)) in cells.iter().enumerate() {
                    let x = area.x + (col * (col_w + HELP_GAP)) as u16;
                    let end = (x + col_w as u16).min(right);
                    let mut cursor = paint_str(buf, x, y, end, key, key_style);
                    let label_at = x + crate::docs::KEY_WIDTH as u16 + 1;
                    while cursor < label_at.min(end) {
                        paint_char(buf, cursor, y, ' ', pad_style);
                        cursor += 1;
                    }
                    if label_at < end {
                        paint_str(buf, label_at, y, end, label, label_style);
                    }
                }
            }
        }
    }
}

/// `key label` groups, centered, separated by `  |  `.
fn draw_centered_hints(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    width: u16,
    hints: &[(&str, &str)],
    palette: Palette,
) {
    let sep = "  |  ";
    let total = hints
        .iter()
        .map(|(key, label)| key.chars().count() + 1 + label.chars().count())
        .sum::<usize>()
        + sep.chars().count() * hints.len().saturating_sub(1);
    if total > width as usize {
        return;
    }
    let mut col = x + (width as usize - total) as u16 / 2;
    let end = x + width;
    let key_style = Style::default()
        .fg(palette.fg_secondary)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(palette.gray).bg(palette.bg);
    for (i, (key, label)) in hints.iter().enumerate() {
        if i > 0 {
            col = paint_str(
                buf,
                col,
                y,
                end,
                sep,
                Style::default().fg(palette.gray_dim).bg(palette.bg),
            );
        }
        col = paint_str(buf, col, y, end, key, key_style);
        col = paint_str(buf, col, y, end, " ", label_style);
        col = paint_str(buf, col, y, end, label, label_style);
    }
}

/// Stored variables, ten to a page: five down the left column, five down the right.
fn draw_variables(buf: &mut Buffer, area: Rect, app: &App, palette: Palette) {
    let rows = app.variable_rows();
    let grid_rows = if rows.is_empty() {
        1
    } else {
        let left = rows.len().min(VAR_COLUMN);
        let right = rows.len().saturating_sub(VAR_COLUMN);
        left.max(right) as u16
    };
    let Some(dialog) = Dialog::open(buf, area, grid_rows, DIALOG_W, palette) else {
        return;
    };
    dialog.title(buf, "Variables");
    let note = if app.var_note().is_empty() {
        "letter or digit recalls"
    } else {
        app.var_note()
    };
    let note_style = if app.var_note().is_empty() {
        Style::default().fg(palette.gray).bg(palette.bg)
    } else {
        Style::default().fg(palette.error).bg(palette.bg)
    };
    dialog.note_page(buf, note, note_style, app.var_page(), app.var_pages());

    if rows.is_empty() {
        paint_str(
            buf,
            dialog.inner_x,
            dialog.content_y,
            dialog.inner_x + dialog.text_w,
            "nothing stored",
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    } else if dialog.content_h > 0 {
        let col_w = (dialog.text_w as usize - HELP_GAP) / 2;
        for (index, (name, value)) in rows.iter().enumerate() {
            let col = index / VAR_COLUMN;
            let row = index % VAR_COLUMN;
            if col > 1 || row >= dialog.content_h as usize || col_w == 0 {
                continue;
            }
            let x = dialog.inner_x + (col * (col_w + HELP_GAP)) as u16;
            paint_var_cell(
                buf,
                x,
                dialog.content_y + row as u16,
                x + col_w as u16,
                name,
                value,
                palette,
            );
        }
    }

    let hints = var_footer_hints(app);
    dialog.footer(buf, &hints);
}

/// Most trail rows shown at once. The list scrolls with the selection.
const TRAIL_ROWS: u16 = 12;
/// Width of the label column in the trail: the longest visible label,
/// from 8 up to 16 columns. A longer label ends in `..`.
const TRAIL_LABEL_MIN: usize = 8;
const TRAIL_LABEL_MAX: usize = 16;

fn trail_hints() -> Vec<(&'static str, &'static str)> {
    vec![
        ("↑↓", "move"),
        ("←→", "scroll"),
        ("ret", "push"),
        ("esc", "close"),
    ]
}

/// `t y`. The trail, newest at the bottom like the stack, with a search
/// field on the note row. The text comes from the dialog's state, formatted
/// once when it opened. It sits above the prompt, or uses the whole window
/// when that band is too short.
fn draw_trail(buf: &mut Buffer, window: Rect, above: Rect, app: &App, palette: Palette) {
    let chrome = 2 + HELP_V_PAD + HELP_FOOTER;
    let area = if above.width >= 10 && above.height > chrome {
        above
    } else {
        window
    };
    let Some(view) = app.trail_view() else {
        return;
    };
    let matches = &view.matches;
    let rows = (matches.len() as u16).clamp(1, TRAIL_ROWS);
    let Some(dialog) = Dialog::open(buf, area, rows, DIALOG_W, palette) else {
        return;
    };
    dialog.title(buf, "Trail");
    let cursor = view.cursor.min(matches.len().saturating_sub(1));
    draw_docs_query(&dialog, buf, &view.query, cursor, matches.len(), palette);
    let end = dialog.inner_x + dialog.text_w;
    if matches.is_empty() {
        let text = if view.rows.is_empty() {
            "the trail is empty"
        } else {
            "no match"
        };
        paint_str(
            buf,
            dialog.inner_x,
            dialog.content_y,
            end,
            text,
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    } else {
        let shown = (dialog.content_h as usize).min(matches.len());
        let start = docs_window(cursor, matches.len(), shown);
        let visible = &matches[start..start + shown];
        let label_w = visible
            .iter()
            .map(|&index| view.rows[index].label.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(TRAIL_LABEL_MIN, TRAIL_LABEL_MAX);
        // The prefix, the label, and the gap before the value.
        let value_w = (dialog.text_w as usize).saturating_sub(2 + label_w + 2);
        app.set_trail_width(value_w);
        for (row, &index) in visible.iter().enumerate() {
            let item = &view.rows[index];
            let selected = start + row == cursor;
            let offset = if selected {
                view.scroll
                    .min(max_hscroll(item.text.chars().count(), value_w))
            } else {
                0
            };
            draw_trail_row(
                buf,
                dialog.inner_x,
                dialog.content_y + row as u16,
                end,
                (&item.label, label_w),
                (&item.text, offset),
                selected,
                palette,
            );
        }
    }
    let hints = trail_hints();
    dialog.footer(buf, &hints);
}

/// `❯ label   value`. A value wider than the row is cut with `$`, as on the
/// stack, from character `offset`.
#[allow(clippy::too_many_arguments)]
fn draw_trail_row(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end: u16,
    (label, label_w): (&str, usize),
    (value, offset): (&str, usize),
    selected: bool,
    palette: Palette,
) {
    let label_style = Style::default()
        .fg(if selected {
            palette.fg
        } else {
            palette.fg_secondary
        })
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let value_style = Style::default()
        .fg(if selected { palette.fg } else { palette.gray })
        .bg(palette.bg);
    let mut col = paint_str(
        buf,
        x,
        y,
        end,
        if selected { "❯ " } else { "  " },
        if selected {
            arrow_style(palette)
        } else {
            Style::default().bg(palette.bg)
        },
    );
    if label.chars().count() > label_w {
        let field_end = col.saturating_add(label_w as u16).min(end);
        let head: String = label.chars().take(label_w.saturating_sub(2)).collect();
        col = paint_str(buf, col, y, field_end, &head, label_style);
        col = paint_str(
            buf,
            col,
            y,
            field_end,
            "..",
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    } else {
        col = paint_field(
            buf,
            col,
            y,
            end,
            label,
            label_w as u16,
            label_style,
            palette,
        );
    }
    col = paint_gap(buf, col, y, end, 2, palette);
    if col >= end {
        return;
    }
    let room = (end - col) as usize;
    paint_str(
        buf,
        col,
        y,
        end,
        &hscroll_row(value, offset, room),
        value_style,
    );
}

/// Physics constants, sixteen to a page: eight down each column.
fn draw_constants(buf: &mut Buffer, area: Rect, app: &App, palette: Palette) {
    let rows = app.const_rows();
    let left = rows.len().min(CONST_COLUMN);
    let right = rows.len().saturating_sub(CONST_COLUMN);
    let grid_rows = left.max(right) as u16;
    if grid_rows == 0 {
        return;
    }
    let Some(dialog) = Dialog::open(buf, area, grid_rows, DIALOG_W, palette) else {
        return;
    };
    dialog.title(buf, "Constants");
    let note = if app.const_note().is_empty() {
        "0-F inserts"
    } else {
        app.const_note()
    };
    let note_style = if app.const_note().is_empty() {
        Style::default().fg(palette.gray).bg(palette.bg)
    } else {
        Style::default().fg(palette.error).bg(palette.bg)
    };
    dialog.note_page(buf, note, note_style, app.const_page(), app.const_pages());

    if dialog.content_h > 0 {
        let col_w = (dialog.text_w as usize - HELP_GAP) / 2;
        for (index, (key, symbol, name)) in rows.iter().enumerate() {
            let col = index / CONST_COLUMN;
            let row = index % CONST_COLUMN;
            if col > 1 || row >= dialog.content_h as usize || col_w == 0 {
                continue;
            }
            let x = dialog.inner_x + (col * (col_w + HELP_GAP)) as u16;
            paint_const_cell(
                buf,
                x,
                dialog.content_y + row as u16,
                x + col_w as u16,
                *key,
                symbol,
                name,
                palette,
            );
        }
    }

    let hints = const_footer_hints(app);
    dialog.footer(buf, &hints);
}

fn var_footer_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    page_hints(app.var_pages())
}

fn const_footer_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    page_hints(app.const_pages())
}

fn page_hints(pages: usize) -> Vec<(&'static str, &'static str)> {
    let mut hints = Vec::new();
    if pages > 1 {
        hints.push((crate::docs::keys_named("swap"), "next"));
        hints.push((crate::docs::keys_named("roll"), "prev"));
    }
    hints.push(("esc", "close"));
    hints
}

/// `0 c     light`, cutting the name with `..` when the cell is too narrow.
#[allow(clippy::too_many_arguments)]
fn paint_const_cell(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end: u16,
    key: char,
    symbol: &str,
    name: &str,
    palette: Palette,
) {
    if end <= x {
        return;
    }
    let key_style = Style::default()
        .fg(palette.fg_secondary)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let symbol_style = Style::default()
        .fg(palette.fg)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let name_style = Style::default().fg(palette.fg).bg(palette.bg);
    let punct = Style::default().fg(palette.gray).bg(palette.bg);
    let mut col = paint_str(buf, x, y, end, &key.to_string(), key_style);
    if col >= end {
        return;
    }
    col = paint_str(buf, col, y, end, " ", punct);
    col = paint_str(buf, col, y, end, symbol, symbol_style);
    let gap = 5usize.saturating_sub(symbol.chars().count()) + 1;
    col = paint_str(buf, col, y, end, &" ".repeat(gap), punct);
    if col >= end {
        return;
    }
    let room = (end - col) as usize;
    if name.chars().count() <= room {
        paint_str(buf, col, y, end, name, name_style);
        return;
    }
    let keep = room.saturating_sub(2);
    let head: String = name.chars().take(keep).collect();
    col = paint_str(buf, col, y, end, &head, name_style);
    paint_str(buf, col, y, end, "..", punct);
}

/// `name: value`, cutting the value with `..` when the cell is too narrow.
fn paint_var_cell(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    end: u16,
    name: &str,
    value: &str,
    palette: Palette,
) {
    if end <= x {
        return;
    }
    let width = (end - x) as usize;
    let name_style = Style::default()
        .fg(palette.fg_secondary)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let punct = Style::default().fg(palette.gray).bg(palette.bg);
    let value_style = Style::default().fg(palette.fg).bg(palette.bg);
    let name_len = name.chars().count();
    if name_len + 2 >= width {
        let keep = width.saturating_sub(2);
        let head: String = name.chars().take(keep).collect();
        let col = paint_str(buf, x, y, end, &head, name_style);
        paint_str(buf, col, y, end, "..", punct);
        return;
    }
    let mut col = paint_str(buf, x, y, end, name, name_style);
    col = paint_str(buf, col, y, end, ": ", punct);
    let room = (end - col) as usize;
    if value.chars().count() <= room {
        paint_str(buf, col, y, end, value, value_style);
        return;
    }
    let keep = room.saturating_sub(2);
    let head: String = value.chars().take(keep).collect();
    col = paint_str(buf, col, y, end, &head, value_style);
    paint_str(buf, col, y, end, "..", punct);
}

/// The bar under the prompt. `cut` adds the scroll keys before `?` while a
/// stack row is cut with `$`.
fn draw_shortcuts(buf: &mut Buffer, area: Rect, app: &App, cut: bool, palette: Palette) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let y = area.y;
    let end = area.x + area.width;
    for x in area.x..end {
        paint_char(
            buf,
            x,
            y,
            ' ',
            Style::default().fg(palette.gray).bg(palette.bg),
        );
    }

    let var_hints = var_footer_hints(app);
    let const_hints = const_footer_hints(app);
    let help_hints = help_bar(app);
    let docs = docs_hints();
    let trail = trail_hints();
    let mut bar = crate::docs::shortcuts();
    if cut {
        let at = bar
            .iter()
            .position(|(key, _)| *key == "?")
            .unwrap_or(bar.len());
        bar.insert(at, ("←→", "scroll"));
    }
    let hints: &[(&str, &str)] = match app.overlay() {
        Some(Overlay::Docs { .. }) => &docs,
        Some(Overlay::Help { .. }) => &help_hints,
        Some(Overlay::Variables { .. }) => &var_hints,
        Some(Overlay::Constants { .. }) => &const_hints,
        Some(Overlay::Trail { .. }) => &trail,
        None => &bar,
    };
    let key_style = Style::default()
        .fg(palette.fg_secondary)
        .bg(palette.bg)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(palette.gray).bg(palette.bg);
    let sep_style = Style::default().fg(palette.gray_dim).bg(palette.bg);

    let mut x = area.x;
    for (i, (key, label)) in hints.iter().enumerate() {
        let sep = if i > 0 { 5 } else { 0 };
        let piece = key.chars().count() + 1 + label.chars().count();
        if x as usize + sep + piece > end as usize {
            break;
        }
        if sep > 0 {
            x = paint_str(buf, x, y, end, "  │  ", sep_style);
        }
        x = paint_str(buf, x, y, end, key, key_style);
        x = paint_str(buf, x, y, end, ":", label_style);
        x = paint_str(buf, x, y, end, label, label_style);
    }
}

fn arrow_style(palette: Palette) -> Style {
    Style::default().fg(palette.fg_secondary).bg(palette.bg)
}

fn text_style(palette: Palette) -> Style {
    Style::default().fg(palette.fg).bg(palette.bg)
}

fn paint_char(buf: &mut Buffer, x: u16, y: u16, ch: char, style: Style) {
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_char(ch);
        cell.set_style(style);
    }
}

fn paint_str(buf: &mut Buffer, x: u16, y: u16, end: u16, text: &str, style: Style) -> u16 {
    let mut col = x;
    for ch in text.chars() {
        if col >= end {
            break;
        }
        paint_char(buf, col, y, ch, style);
        col += 1;
    }
    col
}

fn map_key(key: &KeyEvent) -> Option<Key> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Backspace | KeyCode::Delete => Some(Key::Backspace),
        KeyCode::BackTab => Some(Key::ShiftTab),
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => Some(Key::ShiftTab),
        KeyCode::Tab => Some(Key::Tab),
        KeyCode::Esc => Some(Key::Esc),
        KeyCode::Up => Some(Key::Up),
        KeyCode::Down => Some(Key::Down),
        KeyCode::Left => Some(Key::Left),
        KeyCode::Right => Some(Key::Right),
        KeyCode::Home => Some(Key::Home),
        KeyCode::End => Some(Key::End),
        KeyCode::Char(c) if ctrl => Some(Key::Ctrl(normalize_ctrl(c))),
        KeyCode::Char(c) => Some(Key::Char(c)),
        _ => None,
    }
}

fn normalize_ctrl(c: char) -> char {
    if c.is_ascii_control() {
        let letter = b'a' + c as u8 - 1;
        letter as char
    } else {
        c.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render(app: &mut App, width: u16, height: u16) -> Buffer {
        let (cols, rows) = help_size(width, height);
        app.set_help_layout(cols, rows);
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app, GROK_NIGHT)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn col(row: &str, ch: char) -> usize {
        row.chars().position(|c| c == ch).expect("column")
    }

    fn row_text(row: &str, from: usize) -> String {
        row.chars()
            .skip(from)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        lines(&render(app, width, height))
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn lines(buffer: &Buffer) -> Vec<String> {
        let width = buffer.area.width as usize;
        let height = buffer.area.height as usize;
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x as u16, y as u16)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn level_one_sits_above_the_dot() {
        let mut app = App::new();
        app.keys("1\n2\n3\n");
        let buffer = render(&mut app, 40, 12);
        let rows = lines(&buffer);
        let shown: Vec<&str> = rows.iter().map(|row| row.trim()).collect();
        let dot = shown
            .iter()
            .position(|row| *row == ".")
            .expect("dot marker");
        let top = shown.iter().position(|row| *row == "3").expect("top value");
        let oldest = shown
            .iter()
            .position(|row| *row == "1")
            .expect("oldest value");
        assert!(oldest < top);
        assert!(top < dot);
        assert!(shown.contains(&"2"));
        let prompt = rows.iter().find(|row| row.contains('❯')).expect("prompt");
        let typed_at = col(prompt, '❯') + 2;
        assert_eq!(col(&rows[top], '3'), typed_at);
        assert_eq!(col(&rows[oldest], '1'), typed_at);
        assert_eq!(col(&rows[dot], '.'), typed_at);
        let marker = &buffer[(typed_at as u16, dot as u16)];
        assert_eq!(marker.symbol(), ".");
        assert_eq!(marker.fg, FG);
        assert!(marker.modifier.contains(Modifier::BOLD));
        assert!(!rows.iter().any(|row| row.contains('\\')));
        assert!(
            rows.iter()
                .any(|row| row.contains("prec 12") && row.contains("deg"))
        );
    }

    #[test]
    fn hscroll_row_marks_hidden_text_with_dollars() {
        assert_eq!(hscroll_row("12345", 0, 5), "12345");
        assert_eq!(hscroll_row("123456", 0, 5), "1234$");
        assert_eq!(hscroll_row("123456789", 3, 5), "$567$");
        assert_eq!(hscroll_row("123456789", 4, 5), "$6789");
        assert_eq!(hscroll_row("12", 4, 5), "$");
        assert_eq!(hscroll_row("", 4, 5), "");
        assert_eq!(hscroll_row("123", 0, 0), "");
    }

    /// The value columns of each stack row above the `.`, trimmed.
    fn stack_rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let rows = lines(&render(app, width, height));
        let prompt = rows.iter().find(|row| row.contains('❯')).expect("prompt");
        let typed_at = col(prompt, '❯') + 2;
        let dot = rows.iter().position(|row| row.trim() == ".").expect("dot");
        rows[..dot]
            .iter()
            .map(|row| row_text(row, typed_at))
            .filter(|row| !row.is_empty())
            .collect()
    }

    #[test]
    fn a_long_value_is_one_row_cut_with_a_dollar() {
        let mut app = App::new();
        app.keys("2\n100\n!");
        let full = app.engine().stack_lines().pop().expect("factorial");
        // 40 columns less two of padding on each side and the indent.
        let width = 40 - 2 * SIDE_PAD as usize - STACK_INDENT;
        assert!(full.len() > 2 * width);

        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0], "2");
        assert_eq!(shown[1].chars().count(), width);
        assert!(shown[1].ends_with('$'));
        assert_eq!(&shown[1][..width - 1], &full[..width - 1]);

        // Right moves one character: the `$` covers the first, and the
        // next character comes in before the closing `$`.
        app.press(Key::Right);
        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown[0], "$", "a short value scrolled away");
        assert_eq!(shown[1], format!("${}$", &full[2..width]));
        app.press(Key::Ctrl('f'));
        assert_eq!(
            stack_rows(&mut app, 40, 12)[1],
            format!("${}$", &full[3..width + 1])
        );
        app.press(Key::Left);
        app.press(Key::Ctrl('b'));
        assert!(stack_rows(&mut app, 40, 12)[1].starts_with(&full[..5]));

        // `>` and `<` move a screen less the two `$` columns.
        app.press(Key::Char('>'));
        let shown = stack_rows(&mut app, 40, 12);
        let page = width - 2;
        assert_eq!(shown[1], format!("${}$", &full[page + 1..page + width - 1]));
        app.press(Key::Char('<'));
        assert!(stack_rows(&mut app, 40, 12)[1].starts_with(&full[..5]));

        app.press(Key::Ctrl('e'));
        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown[1], format!("${}", &full[full.len() - width + 1..]));
        app.press(Key::Right);
        assert_eq!(stack_rows(&mut app, 40, 12)[1], shown[1]);

        app.press(Key::Ctrl('a'));
        assert!(stack_rows(&mut app, 40, 12)[1].starts_with(&full[..5]));

        app.press(Key::End);
        app.keys("1");
        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown[0], "2", "typing returns to the start");
    }

    #[test]
    fn the_bar_offers_scrolling_while_a_row_is_cut() {
        let bar = |app: &mut App| {
            lines(&render(app, 90, 12))
                .into_iter()
                .find(|row| row.contains("ret:push"))
                .expect("shortcut bar")
        };
        let mut app = App::new();
        app.keys("12\n!");
        assert!(!bar(&mut app).contains("scroll"));
        app.keys("\n100\n!");
        let row = bar(&mut app);
        assert!(row.contains("u:undo  │  ←→:scroll  │  ?:help"), "{row}");
        assert!(row.contains("q:quit"), "the whole bar fits at 90 columns");
    }

    #[test]
    fn a_long_vector_scrolls_like_a_long_number() {
        let mut app = App::new();
        app.keys("200vx");
        let full = app.engine().stack_lines().pop().expect("vector");
        let width = 40 - 2 * SIDE_PAD as usize - STACK_INDENT;
        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].chars().count(), width);
        assert!(shown[0].ends_with('$'));
        assert!(full.starts_with(shown[0].trim_end_matches('$')));
        app.press(Key::End);
        let end = stack_rows(&mut app, 40, 12).remove(0);
        assert!(end.starts_with('$'));
        assert!(end.ends_with("199, 200]"), "{end}");
        let bar = lines(&render(&mut app, 90, 12))
            .into_iter()
            .find(|row| row.contains("ret:push"))
            .expect("shortcut bar");
        assert!(bar.contains("←→:scroll"));
    }

    #[test]
    fn a_matrix_takes_a_row_for_each_of_its_rows() {
        let mut app = App::new();
        app.keys("7\n[[1,200],[30,4]]\nv/");
        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown, ["7", "[[ 1, 200],", " [30,   4]]"]);
    }

    #[test]
    fn every_value_keeps_one_row_under_a_huge_one() {
        let mut app = App::new();
        app.keys("7\n8\n1000\n!");
        let shown = stack_rows(&mut app, 40, 12);
        assert_eq!(shown.len(), 3);
        assert_eq!(&shown[..2], ["7", "8"]);
    }

    #[test]
    fn the_selected_trail_row_scrolls() {
        let mut app = App::new();
        app.keys("700\n!");
        let full = app.engine().stack_lines().pop().expect("factorial");
        assert!(full.len() > 512, "past the cut the trail keeps");
        app.keys("ty");
        let row_of = |app: &mut App| -> String {
            let rows = lines(&render(app, 80, 30));
            let row = rows
                .iter()
                .find(|row| row.contains("❯ !"))
                .expect("selected")
                .clone();
            row.split_whitespace().nth(3).expect("value").to_string()
        };
        let start = row_of(&mut app);
        assert!(start.ends_with('$'));
        assert!(full.starts_with(start.trim_end_matches('$')));
        app.press(Key::Ctrl('e'));
        let end = row_of(&mut app);
        assert!(end.starts_with('$'));
        assert!(full.ends_with(end.trim_start_matches('$')));
        app.press(Key::Up);
        app.press(Key::Down);
        assert_eq!(row_of(&mut app), start, "moving resets the scroll");
    }

    #[test]
    fn prompt_and_shortcuts_use_groknight_colors() {
        let mut app = App::new();
        app.keys("12");
        let buffer = render(&mut app, 60, 12);
        let rows = lines(&buffer);
        let prompt = rows
            .iter()
            .find(|row| row.contains('❯'))
            .expect("prompt row");
        assert!(prompt.contains("12"));

        let border_y = rows
            .iter()
            .position(|row| row.contains('╭'))
            .expect("prompt border");
        let border_x = col(&rows[border_y], '╭');
        assert_eq!(border_x, SIDE_PAD as usize);
        let right = col(&rows[border_y], '╮');
        assert_eq!(right, buffer.area.width as usize - SIDE_PAD as usize - 1);
        let border = &buffer[(border_x as u16, border_y as u16)];
        assert_eq!(border.fg, PROMPT_BORDER);
        assert_eq!(border.bg, BG);

        let prompt_y = rows
            .iter()
            .position(|row| row.contains('❯'))
            .expect("prompt row");
        let pipe = col(&rows[prompt_y], '│');
        let arrow = col(&rows[prompt_y], '❯');
        assert_eq!(arrow, pipe + 1 + PROMPT_INNER as usize);

        let bar = rows
            .iter()
            .position(|row| row.contains("ret:push"))
            .expect("shortcuts");
        assert!(rows[bar - 1].trim().is_empty(), "blank row above shortcuts");
        assert_eq!(bar + 1, rows.len() - 1, "one blank row under the shortcuts");
        assert!(rows[bar + 1].trim().is_empty());
        assert!(rows[bar].contains("u:undo"));
        let key = &buffer[(SIDE_PAD, bar as u16)];
        assert_eq!(key.symbol(), "r");
        assert_eq!(key.fg, FG_SECONDARY);
        assert_eq!(key.bg, BG);
        assert!(key.modifier.contains(Modifier::BOLD));

        let label = rows[bar].find(":push").expect("label");
        let colon = &buffer[(label as u16, bar as u16)];
        assert_eq!(colon.symbol(), ":");
        assert_eq!(colon.fg, GRAY);
        assert!(!colon.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn error_and_help_are_visible() {
        let mut app = App::new();
        app.keys("+");
        let rows = lines(&render(&mut app, 40, 12));
        assert!(rows.iter().any(|row| row.contains("too few arguments")));
        let info = rows
            .iter()
            .position(|row| row.contains('╰'))
            .expect("prompt bottom");
        let corner = col(&rows[info], '╯');
        let info_chars: Vec<char> = rows[info].chars().collect();
        assert_eq!(info_chars[corner - 1], '─');
        assert_eq!(
            info_chars[corner - 2],
            ' ',
            "one blank cell left of the dash"
        );
        assert_eq!(info_chars[corner - 3], 's');

        let mut idle_app = App::new();
        let idle = lines(&render(&mut idle_app, 40, 12));
        let idle_y = idle
            .iter()
            .position(|row| row.contains('╰'))
            .expect("prompt bottom");
        let idle_corner = col(&idle[idle_y], '╯');
        let idle_chars: Vec<char> = idle[idle_y].chars().collect();
        assert_eq!(idle_chars[idle_corner - 1], '─');
        assert_eq!(idle_chars[idle_corner], '╯');

        app.keys("?");
        let buffer = render(&mut app, 80, 40);
        let rows = lines(&buffer);
        assert!(rows.iter().any(|row| row.contains("negate")));
        assert!(rows.iter().any(|row| row.contains("Arithmetic")));
        assert!(rows.iter().any(|row| row.contains("Shortcuts")));
        assert!(rows.iter().any(|row| row.contains("esc close")));
        let frame_y = rows
            .iter()
            .position(|row| row.contains('┌'))
            .expect("help box");
        let corner = col(&rows[frame_y], '┌');
        let cell = &buffer[(corner as u16, frame_y as u16)];
        assert_eq!(cell.symbol(), "┌");
        assert_eq!(cell.fg, GRAY_DIM);
        assert_eq!(cell.bg, BG);
    }

    #[test]
    fn help_layout_follows_the_window() {
        assert_eq!(help_size(90, 40), (3, 15));
        assert_eq!(help_size(80, 40), (3, 15));
        assert_eq!(help_size(55, 40), (2, 15));
        assert_eq!(help_size(40, 40), (1, 15));
        assert_eq!(help_size(80, 24), (3, 13));
        assert_eq!(help_size(40, 24), (1, 13));
    }

    #[test]
    fn shortcut_list_fits_an_80x24_terminal() {
        let mut app = App::new();
        app.keys("?");
        let _ = screen(&mut app, 80, 24);
        let pages = app.help_pages();
        assert!(pages > 1);

        let mut text = String::new();
        for page in 0..pages {
            text.push_str(&screen(&mut app, 80, 24));
            text.push(' ');
            if page + 1 < pages {
                app.press(Key::Tab);
            }
        }
        for (keys, name) in crate::docs::help_entries() {
            assert!(
                text.contains(&format!("{keys} {name}")),
                "{keys} ({name}) is missing on 80x24"
            );
        }
    }

    #[test]
    fn help_is_centered_above_the_input() {
        let mut app = App::new();
        app.keys("?");
        let buffer = render(&mut app, 80, 40);
        let rows = lines(&buffer);
        let top = rows
            .iter()
            .position(|row| row.contains('┌'))
            .expect("help top");
        let bottom = rows
            .iter()
            .rposition(|row| row.contains('└'))
            .expect("help bottom");
        let prompt = rows
            .iter()
            .position(|row| row.contains('╭'))
            .expect("input");
        let above = top;
        let below = prompt - bottom - 1;
        assert!(
            below.abs_diff(above) <= 1,
            "rows above the box and above the input differ by more than one"
        );
        assert!(
            below >= above,
            "an odd leftover row sits between the box and the input"
        );
        assert!(prompt > bottom, "the box stays above the input");

        let help_left = col(&rows[top], '┌');
        let help_right = col(&rows[top], '┐');
        let input_left = col(&rows[prompt], '╭');
        let input_right = col(&rows[prompt], '╮');
        let left_gap = help_left - input_left;
        let right_gap = input_right - help_right;
        assert!(
            right_gap.abs_diff(left_gap) <= 1,
            "the box is centered on the input"
        );
        assert!(
            right_gap >= left_gap,
            "an odd leftover column sits on the right"
        );
    }

    #[test]
    fn help_shows_the_shift_tab_label() {
        let mut app = App::new();
        app.keys("?");
        let text = screen(&mut app, 90, 40);
        assert!(text.contains("S-Tab"));
        assert!(text.contains("undo"));
        assert!(!text.contains("TAB"));
    }

    #[test]
    fn command_reference_searches() {
        let mut app = App::new();
        app.keys("??");
        let text = screen(&mut app, 80, 30);
        assert!(text.contains("Commands"));
        assert!(text.contains("type to search"));
        assert!(text.contains("duplicates the top"));
        assert!(!app.should_quit());

        app.press(Key::Down);
        let text = screen(&mut app, 80, 30);
        assert!(text.contains("erases the last typed character"));
        app.press(Key::Up);
        assert_eq!(app.docs_cursor(), 0);

        app.keys("isqrt");
        assert!(!app.should_quit());
        assert_eq!(app.docs_query(), "isqrt");
        let text = screen(&mut app, 80, 30);
        assert!(text.contains("integer square root"));
        assert!(text.contains("10 f Q is 3"));
        assert!(text.contains("1/1"));
        assert!(!text.contains("type to search"));
        assert!(!text.contains("Shortcuts"));

        app.keys("\u{7f}\u{7f}\u{7f}\u{7f}\u{7f}zzz");
        let text = screen(&mut app, 80, 30);
        assert!(text.contains("no match"));

        app.press(Key::Esc);
        assert!(!app.docs_open());
        assert!(!app.help_open());

        app.keys("???");
        assert!(app.help_open());
        assert!(!app.docs_open());
        let text = screen(&mut app, 80, 30);
        assert!(text.contains("Shortcuts"));
        assert!(text.contains("? for a description"));
    }

    #[test]
    fn shortcut_box_keeps_its_size_on_every_page() {
        // The top and bottom border rows and the box's columns, per page.
        let frame = |app: &mut App, width: u16, height: u16| {
            let rows = lines(&render(app, width, height));
            let top = rows
                .iter()
                .position(|row| row.contains("Shortcuts"))
                .unwrap();
            let bottom = rows.iter().rposition(|row| row.contains('┘')).unwrap();
            let left = rows[top].chars().position(|c| c == '┌').unwrap();
            let right = rows[top].chars().position(|c| c == '┐').unwrap();
            (top, bottom, left, right)
        };
        for (width, height) in [(90, 40), (80, 24)] {
            let mut app = App::new();
            app.keys("?");
            let first = frame(&mut app, width, height);
            for _ in 1..app.help_pages() {
                app.press(Key::Tab);
                assert_eq!(frame(&mut app, width, height), first, "{width}x{height}");
            }
        }
    }

    #[test]
    fn shortcut_list_pages_in_three_columns() {
        let mut app = App::new();
        app.keys("?");
        let rows = lines(&render(&mut app, 90, 40));
        assert!(rows.iter().any(|row| row.contains("1/6")));
        // A heading, then three keys to a row.
        let stack = rows.iter().position(|row| row.contains("Stack")).unwrap();
        let first = &rows[stack + 1];
        assert!(first.contains("ret") && first.contains("pop") && first.contains("swap"));
        assert!(rows.iter().any(|row| row.contains("Arithmetic")));
        assert!(rows.iter().any(|row| row.contains("scroll")));
        assert!(rows.iter().any(|row| row.contains("tab next")));
        let footer = rows.iter().find(|row| row.contains("esc close")).unwrap();
        assert!(!footer.contains("quit"));
        assert!(rows.iter().any(|row| row.contains("q:quit")));
        assert!(app.help_open());

        app.press(Key::Tab);
        assert!(app.help_open());
        let rows = lines(&render(&mut app, 90, 40));
        assert!(rows.iter().any(|row| row.contains("2/6")));
        let rounding = rows
            .iter()
            .position(|row| row.contains("Rounding"))
            .unwrap();
        assert!(rows[rounding + 1].contains("floor") && rows[rounding + 1].contains("ceil"));
        assert!(rows.iter().any(|row| row.contains("ftrunc")));
        assert!(rows.iter().any(|row| row.contains("antilog")));

        app.press(Key::Tab);
        let rows = lines(&render(&mut app, 90, 40));
        assert!(rows.iter().any(|row| row.contains("3/6")));
        let row = rows.iter().find(|row| row.contains("stirling1")).unwrap();
        assert!(row.contains("stirling2"), "Stirling numbers share a row");

        app.press(Key::Tab);
        let rows = lines(&render(&mut app, 90, 40));
        assert!(rows.iter().any(|row| row.contains("4/6")));
        // The longest label of the last cell is not cut at the border.
        let row = rows.iter().find(|row| row.contains("nthprime")).unwrap();
        let label_end = row.find("nthprime").unwrap() + "nthprime".len();
        let border = row.rfind('│').unwrap();
        assert!(row[label_end..border].chars().all(|c| c == ' '));
        assert!(rows.iter().any(|row| row.contains("histogram")));
        assert!(rows.iter().any(|row| row.contains("trail")));

        // Then matrices, precision, modes, and display.
        app.press(Key::Tab);
        let text = screen(&mut app, 90, 40);
        assert!(text.contains("5/6"));
        assert!(text.contains("identity"));
        assert!(text.contains("Modes"));
        assert!(text.contains("fractions"));
        assert!(text.contains("prec"));
        assert!(text.contains("radix"));

        // The last page: the bit keys.
        app.press(Key::Tab);
        let text = screen(&mut app, 90, 40);
        assert!(text.contains("6/6"));
        assert!(text.contains("Bits"));

        // Tab wraps to the first page, and Shift-Tab back to the last.
        app.press(Key::Tab);
        let text = screen(&mut app, 90, 40);
        assert!(text.contains("1/6"));
        assert!(text.contains("undo"));

        app.press(Key::ShiftTab);
        let text = screen(&mut app, 90, 40);
        assert!(text.contains("6/6"));

        app.press(Key::Char('x'));
        assert!(!app.help_open());
        assert!(!app.should_quit());
    }

    #[test]
    fn variable_list_is_two_columns() {
        let mut app = App::new();
        for name in 'a'..='j' {
            app.keys(&format!("1\nss{name}\n"));
        }
        app.keys("11\nssk\nsl");
        let rows = lines(&render(&mut app, 64, 20));
        assert!(
            rows.iter()
                .any(|row| row.contains("a:") && row.contains("f:")),
            "five names down each column"
        );
        assert!(rows.iter().any(|row| row.contains("Variables")));
        assert!(rows.iter().any(|row| row.contains("1/2")));
        assert!(rows.iter().any(|row| row.contains("tab:next")));
        assert!(rows.iter().any(|row| row.contains("S-Tab:prev")));
        assert!(rows.iter().all(|row| !row.contains("k:")));
        assert!(rows.iter().all(|row| !row.contains("ret:push")));

        app.press(Key::Tab);
        let rows = lines(&render(&mut app, 64, 20));
        assert!(rows.iter().any(|row| row.contains("k:")));
        assert!(rows.iter().any(|row| row.contains("2/2")));
        assert!(rows.iter().any(|row| row.contains("tab:next")));
        assert!(rows.iter().any(|row| row.contains("S-Tab:prev")));
        assert!(rows.iter().all(|row| !row.contains("a:")));

        let mut app = App::new();
        app.keys("2\n100^ssa\nsl");
        let rows = lines(&render(&mut app, 64, 20));
        assert!(
            rows.iter()
                .any(|row| row.contains("a:") && row.contains("..")),
            "a long value is cut"
        );

        let mut app = App::new();
        app.keys("sl");
        let rows = lines(&render(&mut app, 64, 20));
        assert!(rows.iter().any(|row| row.contains("nothing stored")));
        assert!(rows.iter().all(|row| !row.contains("tab:next")));
    }

    #[test]
    fn trail_shows_labels_and_the_selection() {
        let mut app = App::new();
        app.keys("3 4+ty");
        let rows = lines(&render(&mut app, 80, 30));
        assert!(rows.iter().any(|row| row.contains("Trail")));
        assert!(rows.iter().any(|row| row.contains("3/3")));
        let selected = rows.iter().find(|row| row.contains("❯ +")).unwrap();
        assert!(selected.contains('7'));
        assert!(rows.iter().any(|row| row.contains("ret:push")));

        app.keys("zz");
        let rows = lines(&render(&mut app, 80, 30));
        assert!(rows.iter().any(|row| row.contains("no match")));

        let mut app = App::new();
        app.keys("ty");
        let rows = lines(&render(&mut app, 80, 30));
        assert!(rows.iter().any(|row| row.contains("the trail is empty")));

        // A long label widens its column up to 16, then ends in `..`.
        let mut app = App::new();
        app.keys("5ssab\nsrab\n7ssabcdefghijklmnop\nsrabcdefghijklmnop\nty");
        let rows = lines(&render(&mut app, 80, 30));
        assert!(rows.iter().any(|row| row.contains("rcl ab            5")));
        assert!(rows.iter().any(|row| row.contains("rcl abcdefghij..  7")));
    }

    #[test]
    fn constants_list_is_two_columns() {
        let mut app = App::new();
        app.keys("K");
        let rows = lines(&render(&mut app, 64, 24));
        assert!(rows.iter().any(|row| row.contains("Constants")));
        assert!(rows.iter().any(|row| row.contains("1/3")));
        assert!(rows.iter().any(|row| row.contains("0-F inserts")));
        assert!(
            rows.iter()
                .any(|row| row.contains("c") && row.contains("light") && row.contains("mp")),
            "eight names down each column"
        );
        assert!(rows.iter().any(|row| row.contains("tab:next")));
        assert!(rows.iter().any(|row| row.contains("S-Tab:prev")));
        assert!(rows.iter().all(|row| !row.contains("ret:push")));
        assert!(rows.iter().all(|row| !row.contains("eps0")));

        app.press(Key::Tab);
        app.press(Key::Tab);
        let rows = lines(&render(&mut app, 64, 24));
        assert!(rows.iter().any(|row| row.contains("3/3")));
        assert!(rows.iter().any(|row| row.contains("tab:next")));
        assert!(rows.iter().any(|row| row.contains("S-Tab:prev")));
        assert!(
            rows.iter()
                .any(|row| row.contains("alpha") && row.contains("fine") && row.contains("Me")),
            "the last page keeps alpha beside Earth mass"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("AU") && row.contains("astronomical"))
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("Mm") && row.contains("Moon"))
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("dm") && row.contains("distance"))
        );
        assert!(rows.iter().all(|row| !row.contains("light")));
    }

    fn contrast_ratio(fg: Color, bg: (u8, u8, u8)) -> f64 {
        let Color::Rgb(r, g, b) = fg else {
            panic!("expected an rgb color");
        };
        contrast(luminance(r, g, b), luminance(bg.0, bg.1, bg.2))
    }

    #[test]
    fn reported_background_selects_the_text() {
        assert!(background_is_light((255, 255, 255)));
        assert!(background_is_light((232, 232, 232)));
        assert!(background_is_light((128, 128, 128)));
        assert!(!background_is_light((20, 20, 20)));
        assert!(!background_is_light((0, 0, 0)));
        let white = (255, 255, 255);
        assert!(contrast_ratio(LIGHT_FG, white) >= 4.5);
        assert!(contrast_ratio(LIGHT_FG_SECONDARY, white) >= 4.5);
        assert!(contrast_ratio(LIGHT_ERROR, white) >= 4.5);
        assert!(contrast_ratio(FG, (20, 20, 20)) >= 4.5);
    }

    #[test]
    fn osc11_replies_parse() {
        assert_eq!(
            parse_background(b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?1;2c"),
            Some((255, 255, 255))
        );
        assert_eq!(
            parse_background(b"\x1b]11;rgb:1414/1414/1414\x1b\\"),
            Some((20, 20, 20))
        );
        assert_eq!(
            parse_background(b"\x1b]11;rgb:e8e8/e8e8/e8e8\x07"),
            Some((232, 232, 232))
        );
        assert_eq!(
            parse_background(b"\x1b]11;#ffffff\x07"),
            Some((255, 255, 255))
        );
        assert_eq!(
            parse_background(b"\x1b]11;#ffffffffffff\x1b\\"),
            Some((255, 255, 255))
        );
        assert_eq!(
            parse_background(b"\x1b]11;rgba:ff/00/00/ff\x07"),
            Some((255, 0, 0))
        );
        assert_eq!(parse_background(b"\x1b[?1;2c"), None);
        assert_eq!(parse_background(b"\x1b]11;rgb:zz/00/00\x07"), None);
        assert!(has_device_attributes(b"\x1b[?1;2c"));
        assert!(has_device_attributes(
            b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?64;1;2c"
        ));
        assert!(!has_device_attributes(b"\x1b]11;rgb:ffff/ffff/ffff\x07"));
    }

    #[test]
    fn colorfgbg_uses_the_background_index() {
        assert_eq!(colorfgbg_is_light("15;0"), Some(false));
        assert_eq!(colorfgbg_is_light("0;15"), Some(true));
        assert_eq!(colorfgbg_is_light("default;8"), Some(false));
        assert_eq!(colorfgbg_is_light("15;7"), Some(true));
        assert_eq!(colorfgbg_is_light("default"), None);
    }

    #[test]
    fn light_terminal_keeps_the_default_background() {
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &App::new(), ON_LIGHT_TERMINAL))
            .unwrap();
        let cell = &terminal.backend().buffer()[(0, 0)];
        assert_eq!(cell.bg, Color::Reset);
        assert_eq!(cell.fg, LIGHT_FG);

        terminal
            .draw(|frame| draw(frame, &App::new(), ON_DARK_TERMINAL))
            .unwrap();
        let cell = &terminal.backend().buffer()[(0, 0)];
        assert_eq!(cell.bg, Color::Reset);
        assert_eq!(cell.fg, FG);
    }
}
